//! `POST`/`DELETE /central/join`: this daemon joins a central as a node with a pairing code, or
//! leaves it. Control token only; the work is `crate::central::link`.

use super::*;

use crate::central::link::{self, JoinError, NodeCredentials, StoreCredentials};
use crate::central::{LINK_KEY, RULES_COPY_KEY, SESSION_REFUSED_KEY};

pub(super) fn routes() -> Router<AppState> {
    Router::new().route(
        "/central/join",
        post(post_join)
            .delete(delete_join)
            .layer(DefaultBodyLimit::max(JOIN_BODY_LIMIT)),
    )
}

/// An origin and a pairing code: well under this.
const JOIN_BODY_LIMIT: usize = 4 * 1024;

#[derive(Deserialize)]
struct JoinBody {
    origin: String,
    code: String,
}

fn join_refusal(error: &JoinError) -> (StatusCode, Json<serde_json::Value>) {
    // The answer names the step that failed and never carries the session, the code or the URL.
    tracing::warn!("joining the central failed: {error}");
    match error {
        JoinError::InvalidOrigin => refusal(StatusCode::BAD_REQUEST, "invalid_origin"),
        JoinError::Unreachable(_) => refusal(StatusCode::BAD_GATEWAY, "central_unreachable"),
        JoinError::PairingRefused(_) => refusal(StatusCode::UNAUTHORIZED, "pairing_refused"),
        JoinError::NoSession => refusal(StatusCode::BAD_GATEWAY, "no_session"),
        JoinError::HelloRefused(_) => refusal(StatusCode::BAD_GATEWAY, "hello_refused"),
        JoinError::Credentials(_) => {
            refusal(StatusCode::INTERNAL_SERVER_ERROR, "credentials_failed")
        }
        JoinError::Storage(_) => refusal(StatusCode::INTERNAL_SERVER_ERROR, "storage_failed"),
    }
}

/// `POST /central/join {origin, code}`: pairs with the central, says hello, takes the `node` role.
async fn post_join(
    State(state): State<AppState>,
    Extension(scope): Extension<Scope>,
    Json(body): Json<JoinBody>,
) -> impl IntoResponse {
    if let Err(denied) = require_control(&scope) {
        return denied.into_response();
    }
    match role::get(&state.pool).await {
        Ok(Role::Central) => {
            return refusal(StatusCode::CONFLICT, "central_cannot_join").into_response();
        }
        Ok(_) => {}
        Err(error) => return storage_failure(error).into_response(),
    }
    let http = match link::client() {
        Ok(http) => http,
        Err(error) => {
            tracing::warn!("{error}");
            return refusal(StatusCode::INTERNAL_SERVER_ERROR, "client_failed").into_response();
        }
    };
    let creds = StoreCredentials(state.secrets.as_ref());
    match link::join(&state.pool, &creds, &http, &body.origin, &body.code).await {
        Ok(outcome) => Json(serde_json::json!({
            "origin": outcome.origin,
            "rules": outcome.rules,
        }))
        .into_response(),
        Err(error) => join_refusal(&error).into_response(),
    }
}

/// `DELETE /central/join`: forgets the credential, the link and the rules copy, and drops the
/// `node` role back to `unset`. 204 also when there was nothing to forget.
async fn delete_join(
    State(state): State<AppState>,
    Extension(scope): Extension<Scope>,
) -> impl IntoResponse {
    if let Err(denied) = require_control(&scope) {
        return denied.into_response();
    }
    if let Err(error) = StoreCredentials(state.secrets.as_ref()).forget() {
        tracing::warn!("could not forget the node link: {error}");
        return refusal(StatusCode::INTERNAL_SERVER_ERROR, "credentials_failed").into_response();
    }
    let cleared = sqlx::query("DELETE FROM schema_meta WHERE key IN (?, ?, ?)")
        .bind(LINK_KEY)
        .bind(SESSION_REFUSED_KEY)
        .bind(RULES_COPY_KEY)
        .execute(&state.pool)
        .await;
    if let Err(error) = cleared {
        return storage_failure(error).into_response();
    }
    match role::get(&state.pool).await {
        Ok(Role::Node) => {
            if let Err(error) = role::set(&state.pool, Role::Unset).await {
                return storage_failure(error).into_response();
            }
        }
        Ok(_) => {}
        Err(error) => return storage_failure(error).into_response(),
    }
    StatusCode::NO_CONTENT.into_response()
}
