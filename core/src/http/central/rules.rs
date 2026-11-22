//! `/central/rules`: the rules the central publishes. `PUT` is the control token only; `GET` is also
//! open to a bound node device (kind `node`), which is how a node refreshes its copy. Only
//! meaningful while this daemon is the central.

use super::*;

use crate::auth::RemoteDevice;

use crate::central::rules::{self as domain, Authored};

pub(super) fn routes() -> Router<AppState> {
    Router::new().route(
        "/central/rules",
        get(get_rules)
            .put(put_rules)
            .layer(DefaultBodyLimit::max(RULES_BODY_LIMIT)),
    )
}

/// A protocol window and a bundle name: well under this.
const RULES_BODY_LIMIT: usize = 8 * 1024;

/// The refusal for a daemon that is not the central, or the storage failure reading its role.
async fn ensure_central(state: &AppState) -> Result<(), (StatusCode, Json<serde_json::Value>)> {
    match role::get(&state.pool).await {
        Ok(Role::Central) => Ok(()),
        Ok(_) => Err(refusal(StatusCode::CONFLICT, "not_central")),
        Err(error) => Err(storage_failure(error)),
    }
}

/// `GET /central/rules`: what this central publishes. The control token, or a node device already
/// bound to a machine by its hello; a browser or any other device is refused as before.
async fn get_rules(
    State(state): State<AppState>,
    Extension(scope): Extension<Scope>,
    device: Option<Extension<RemoteDevice>>,
) -> impl IntoResponse {
    let bound_node = device.is_some_and(|Extension(d)| d.node && d.machine_id.is_some());
    if !bound_node {
        if let Err(denied) = require_control(&scope) {
            return denied.into_response();
        }
    }
    if let Err(refused) = ensure_central(&state).await {
        return refused.into_response();
    }
    match domain::current(&state.pool).await {
        Ok(rules) => Json(rules).into_response(),
        Err(error) => storage_failure(error).into_response(),
    }
}

/// `PUT /central/rules {min_protocol, max_protocol, workflow_bundle?}`: replaces the authored rules.
async fn put_rules(
    State(state): State<AppState>,
    Extension(scope): Extension<Scope>,
    Json(body): Json<Authored>,
) -> impl IntoResponse {
    if let Err(denied) = require_control(&scope) {
        return denied.into_response();
    }
    if let Err(refused) = ensure_central(&state).await {
        return refused.into_response();
    }
    if body.min_protocol > body.max_protocol {
        return refusal(StatusCode::BAD_REQUEST, "invalid_window").into_response();
    }
    if let Err(error) = domain::store_authored(&state.pool, &body).await {
        return storage_failure(error).into_response();
    }
    match domain::current(&state.pool).await {
        Ok(rules) => Json(rules).into_response(),
        Err(error) => storage_failure(error).into_response(),
    }
}
