//! The owner's per-project pause switch (`/projects/{id}/pause`, `/projects/{id}/unpause`,
//! `/projects/paused`). Admin by being in no table in `auth.rs`: it stops a project's work.

use super::*;

use crate::governance::project_pause;

pub(super) fn routes() -> Router<AppState> {
    Router::new()
        // A literal segment: it wins over `/projects/{id}` for the same path.
        .route("/projects/paused", get(get_paused_projects))
        // Pauses the project and cuts its live runs; its running verify units go back to the queue.
        .route("/projects/{id}/pause", post(post_project_pause))
        // Lifts the project's pause and wakes the loops that held its work.
        .route("/projects/{id}/unpause", post(post_project_unpause))
}

#[derive(Deserialize, Default)]
pub(super) struct PauseRequest {
    #[serde(default)]
    reason: Option<String>,
}

/// Pauses the project and cuts what it has in flight. 404 for a project nobody registered.
pub(super) async fn post_project_pause(
    State(state): State<AppState>,
    Path(id): Path<String>,
    body: Option<Json<PauseRequest>>,
) -> Result<Json<serde_json::Value>, StatusCode> {
    let known: i64 =
        sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM autopilot_state WHERE project_id = ?)")
            .bind(&id)
            .fetch_one(&state.pool)
            .await
            .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    if known == 0 {
        return Err(StatusCode::NOT_FOUND);
    }
    let reason = body.and_then(|Json(request)| request.reason);
    let applied = project_pause::apply(&state, &id, reason.as_deref())
        .await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    Ok(Json(serde_json::json!({
        "project_id": id,
        "paused": true,
        "cut_runs": applied.cut_runs,
        "requeued_verify": applied.requeued_verify,
    })))
}

/// Clears the pause; the wake it bumps reaches the loops that were holding the project's work.
pub(super) async fn post_project_unpause(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<Json<serde_json::Value>, StatusCode> {
    project_pause::clear_paused(&state.pool, &id)
        .await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    Ok(Json(
        serde_json::json!({ "project_id": id, "paused": false }),
    ))
}

/// Every paused project with when and why.
pub(super) async fn get_paused_projects(
    State(state): State<AppState>,
) -> Result<Json<serde_json::Value>, StatusCode> {
    let paused = project_pause::list_paused(&state.pool)
        .await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    Ok(Json(serde_json::Value::Array(
        paused
            .into_iter()
            .map(|p| {
                serde_json::json!({
                    "project_id": p.project_id,
                    "paused_at": p.paused_at,
                    "reason": p.reason,
                })
            })
            .collect(),
    )))
}

#[cfg(test)]
mod project_pause_tests;
