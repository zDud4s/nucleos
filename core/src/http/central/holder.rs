//! `POST /central/holder/move`: the compare-and-swap that names the machine holding a project. A
//! bound node device may only name its own machine (it is taking the project); the control token
//! (the central's own app, or the central's own `take`) may name any bound machine. Thin over
//! `crate::central::holder`.

use super::*;

use crate::auth::RemoteDevice;
use crate::central::holder::{self as domain, MoveError};

pub(super) fn routes() -> Router<AppState> {
    Router::new().route(
        "/central/holder/move",
        post(post_holder_move).layer(DefaultBodyLimit::max(MOVE_BODY_LIMIT)),
    )
}

/// Two ids and an epoch: well under this.
const MOVE_BODY_LIMIT: usize = 4 * 1024;

#[derive(Deserialize)]
struct MoveBody {
    project_uid: String,
    to_machine_id: String,
    expected_epoch: i64,
}

/// `POST /central/holder/move {project_uid, to_machine_id, expected_epoch}`: 200 with the new
/// `HolderView`; 409 `stale_epoch` with the current holder; 409 `not_central`; 403
/// `own_machine_only` for a node device naming another machine; 404 `unknown_project`; 400
/// `unknown_machine` for a target no device is bound to.
async fn post_holder_move(
    State(state): State<AppState>,
    Extension(scope): Extension<Scope>,
    device: Option<Extension<RemoteDevice>>,
    Json(body): Json<MoveBody>,
) -> impl IntoResponse {
    match device {
        Some(Extension(device)) if device.node => match device.machine_id.as_deref() {
            None => return refusal(StatusCode::FORBIDDEN, "not_bound").into_response(),
            Some(own) if own != body.to_machine_id => {
                return refusal(StatusCode::FORBIDDEN, "own_machine_only").into_response();
            }
            Some(_) => {}
        },
        _ => {
            if let Err(denied) = require_control(&scope) {
                return denied.into_response();
            }
        }
    }
    let moved = domain::move_to(
        &state.pool,
        &body.project_uid,
        &body.to_machine_id,
        body.expected_epoch,
    )
    .await;
    match moved {
        Ok(holder) => Json(holder).into_response(),
        Err(MoveError::StaleEpoch(current)) => (
            StatusCode::CONFLICT,
            Json(serde_json::json!({ "refusal": "stale_epoch", "holder": current })),
        )
            .into_response(),
        Err(MoveError::NotCentral) => refusal(StatusCode::CONFLICT, "not_central").into_response(),
        Err(MoveError::UnknownProject) => {
            refusal(StatusCode::NOT_FOUND, "unknown_project").into_response()
        }
        Err(MoveError::UnknownMachine) => {
            refusal(StatusCode::BAD_REQUEST, "unknown_machine").into_response()
        }
        Err(MoveError::Storage(error)) => storage_failure(error).into_response(),
    }
}
