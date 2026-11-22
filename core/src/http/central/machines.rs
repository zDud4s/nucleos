//! `GET /central/machines` (control token): the machines the metrics screens can filter by, this
//! daemon first and then every bound node, each by its own name. Thin over `crate::central::metrics`.

use super::*;

pub(super) fn routes() -> Router<AppState> {
    Router::new().route("/central/machines", get(get_machines))
}

async fn get_machines(
    State(state): State<AppState>,
    Extension(scope): Extension<Scope>,
) -> impl IntoResponse {
    if let Err(denied) = require_control(&scope) {
        return denied.into_response();
    }
    match crate::central::metrics::machines(&state.pool).await {
        Ok(machines) => Json(serde_json::json!({ "machines": machines })).into_response(),
        Err(error) => storage_failure(error).into_response(),
    }
}
