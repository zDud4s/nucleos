//! `POST /central/hello`: a node daemon, authenticated by its own device session, introduces
//! itself. The first hello binds the device to the machine id; a different id later is refused.

use super::*;

use crate::auth::RemoteDevice;
use crate::central::rules as domain;

pub(super) fn routes() -> Router<AppState> {
    Router::new().route(
        "/central/hello",
        post(post_hello).layer(DefaultBodyLimit::max(HELLO_BODY_LIMIT)),
    )
}

/// A machine id and a protocol number: well under this.
const HELLO_BODY_LIMIT: usize = 4 * 1024;

#[derive(Deserialize)]
struct HelloBody {
    machine_id: String,
    // Read by the protocol check of the ingest task; accepted here so the node can announce it.
    #[allow(dead_code)]
    protocol: u32,
}

/// `POST /central/hello {machine_id, protocol}`: binds the calling node device to `machine_id` once
/// (409 `machine_mismatch` for another id afterwards) and answers the rules this central publishes.
async fn post_hello(
    State(state): State<AppState>,
    device: Option<Extension<RemoteDevice>>,
    Json(body): Json<HelloBody>,
) -> impl IntoResponse {
    let Some(Extension(device)) = device.filter(|Extension(device)| device.node) else {
        return refusal(StatusCode::FORBIDDEN, "node_only").into_response();
    };
    let machine_id = body.machine_id.trim();
    if machine_id.is_empty() || machine_id.len() > 128 {
        return refusal(StatusCode::BAD_REQUEST, "invalid_machine_id").into_response();
    }
    match role::get(&state.pool).await {
        Ok(Role::Central) => {}
        Ok(_) => return refusal(StatusCode::CONFLICT, "not_central").into_response(),
        Err(error) => return storage_failure(error).into_response(),
    }
    // One conditional UPDATE: binds an unbound device, accepts the same id again, and matches no
    // row for a different one, with no read-then-write window.
    let bound = sqlx::query(
        "UPDATE remote_devices SET machine_id = ? \
         WHERE id = ? AND kind = 'node' AND (machine_id IS NULL OR machine_id = ?)",
    )
    .bind(machine_id)
    .bind(device.device_id)
    .bind(machine_id)
    .execute(&state.pool)
    .await;
    match bound {
        Ok(done) if done.rows_affected() == 1 => {}
        Ok(_) => return refusal(StatusCode::CONFLICT, "machine_mismatch").into_response(),
        Err(error) => return storage_failure(error).into_response(),
    }
    match domain::current(&state.pool).await {
        Ok(rules) => Json(rules).into_response(),
        Err(error) => storage_failure(error).into_response(),
    }
}
