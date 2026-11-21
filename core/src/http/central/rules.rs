//! `/central/rules`: the rules the central publishes. Control token only here; node devices read
//! them through their own route (the link task). Only meaningful while this daemon is the central.

use super::*;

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

/// `GET /central/rules`: what this central publishes.
async fn get_rules(
    State(state): State<AppState>,
    Extension(scope): Extension<Scope>,
) -> impl IntoResponse {
    if let Err(denied) = require_control(&scope) {
        return denied.into_response();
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
