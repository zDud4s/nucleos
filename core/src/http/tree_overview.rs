//! `GET /trees/overview`: the read-only trees overview for the shell's Trees screen. The data is
//! built by `crate::tree_overview`; this file only routes it. Owner-only by omission from every
//! scoped route table in `auth.rs`.

use super::*;

pub(super) fn routes() -> Router<AppState> {
    Router::new().route("/trees/overview", get(get_overview))
}

/// `{ "trees": [TreeOverview] }`, see `crate::tree_overview` for the shape.
async fn get_overview(State(state): State<AppState>) -> impl IntoResponse {
    match crate::tree_overview::build(&state.pool, chrono::Utc::now()).await {
        Ok(trees) => Json(serde_json::json!({ "trees": trees })).into_response(),
        Err(error) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({ "error": error.to_string() })),
        )
            .into_response(),
    }
}
