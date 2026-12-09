//! `POST /central/ingest`: a node device pushes a batch of its metric rows, and `GET /central/totals`
//! (control token) sums native and replicated runs. Thin over `crate::central::ingest`.

use super::*;

use crate::auth::RemoteDevice;
use crate::central::ingest::{self as domain, Item, PushReply};
use crate::central::rules as rules_domain;

pub(super) fn routes() -> Router<AppState> {
    Router::new()
        .route(
            "/central/ingest",
            post(post_ingest).layer(DefaultBodyLimit::max(INGEST_BODY_LIMIT)),
        )
        .route("/central/totals", get(get_totals))
}

/// A batch of slim projections: the sender caps it well under this.
const INGEST_BODY_LIMIT: usize = 2 * 1024 * 1024;

#[derive(Deserialize)]
struct IngestBody {
    protocol: u32,
    items: Vec<Item>,
}

/// `POST /central/ingest {protocol, items}`: answers `{accepted:[Ack]}`. 400 `not_bound` before the
/// device said hello; 409 `protocol_outdated` (with the rules) or `self_addressed`.
async fn post_ingest(
    State(state): State<AppState>,
    device: Option<Extension<RemoteDevice>>,
    Json(body): Json<IngestBody>,
) -> impl IntoResponse {
    let Some(Extension(device)) = device.filter(|Extension(device)| device.node) else {
        return refusal(StatusCode::FORBIDDEN, "node_only").into_response();
    };
    let Some(machine_id) = device.machine_id.as_deref() else {
        return refusal(StatusCode::BAD_REQUEST, "not_bound").into_response();
    };
    match role::get(&state.pool).await {
        Ok(Role::Central) => {}
        Ok(_) => return refusal(StatusCode::CONFLICT, "not_central").into_response(),
        Err(error) => return storage_failure(error).into_response(),
    }
    let rules = match rules_domain::current(&state.pool).await {
        Ok(rules) => rules,
        Err(error) => return storage_failure(error).into_response(),
    };
    match domain::apply(&state.pool, &rules, machine_id, body.protocol, &body.items).await {
        Ok(accepted) => Json(PushReply {
            accepted,
            refusal: None,
        })
        .into_response(),
        Err(domain::IngestError::Outdated) => (
            StatusCode::CONFLICT,
            Json(serde_json::json!({ "refusal": "protocol_outdated", "rules": rules })),
        )
            .into_response(),
        Err(domain::IngestError::SelfAddressed) => {
            refusal(StatusCode::CONFLICT, "self_addressed").into_response()
        }
        Err(domain::IngestError::UnknownKind(_)) => {
            refusal(StatusCode::BAD_REQUEST, "unknown_kind").into_response()
        }
        Err(domain::IngestError::Storage(error)) => storage_failure(error).into_response(),
    }
}

#[derive(Deserialize)]
struct TotalsQuery {
    machine_id: Option<String>,
}

/// `GET /central/totals?machine_id=`: runs and cost over the unified view, optionally for one machine.
async fn get_totals(
    State(state): State<AppState>,
    Extension(scope): Extension<Scope>,
    Query(query): Query<TotalsQuery>,
) -> impl IntoResponse {
    if let Err(denied) = require_control(&scope) {
        return denied.into_response();
    }
    match domain::totals(&state.pool, query.machine_id.as_deref()).await {
        Ok(totals) => Json(totals).into_response(),
        Err(error) => storage_failure(error).into_response(),
    }
}
