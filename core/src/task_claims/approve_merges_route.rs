//! `POST /projects/{id}/tasks/{task}/approve-merges` (#691): the owner approves the sibling branches
//! (`tree/<job>/<other>`) a tree leaf bound to the ticket may merge into its own worktree branch.
//! The record lands in `task_approved_merges`, which nothing an agent writes reaches; `auth` leaves
//! the route to the owner's scopes and the handler refuses anything else again.

use axum::extract::{Extension, State};
use axum::http::StatusCode;
use axum::routing::post;
use axum::{Json, Router};
use serde::Deserialize;
use serde_json::{Value, json};

use super::approved_merges;
use crate::auth::{ApiTokenLevel, Scope};
use crate::state::AppState;

type Fail = (StatusCode, String);

pub fn routes() -> Router<AppState> {
    Router::new().route(
        "/projects/{id}/tasks/{task}/approve-merges",
        post(post_project_approve_merges),
    )
}

#[derive(Deserialize)]
struct ApproveMergesBody {
    branches: Vec<String>,
}

/// Replaces the approved list; an empty one revokes.
async fn post_project_approve_merges(
    State(state): State<AppState>,
    Extension(scope): Extension<Scope>,
    axum::extract::Path((id, task)): axum::extract::Path<(String, i64)>,
    Json(body): Json<ApproveMergesBody>,
) -> Result<Json<Value>, Fail> {
    if !matches!(
        scope,
        Scope::Control | Scope::ApiToken(ApiTokenLevel::Admin)
    ) {
        return Err((
            StatusCode::FORBIDDEN,
            "only the owner approves a ticket's merges".to_owned(),
        ));
    }
    let mut branches = Vec::with_capacity(body.branches.len());
    for branch in &body.branches {
        let branch = branch.trim();
        if !branch.starts_with("tree/") || branch.contains(char::is_whitespace) {
            return Err((
                StatusCode::BAD_REQUEST,
                format!("{branch}: only a tree branch (tree/<job>/<name>) can be approved"),
            ));
        }
        branches.push(branch.to_owned());
    }
    let found = approved_merges::replace(&state.pool, &id, task, &branches, chrono::Utc::now())
        .await
        .map_err(|error| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("task claims: {error}"),
            )
        })?;
    if !found {
        return Err((
            StatusCode::NOT_FOUND,
            format!("there is no ticket #{task} in this project"),
        ));
    }
    let _ = crate::feed::append(
        &state.pool,
        Some(&id),
        "action_authorized",
        &format!(
            "the owner approved {} sibling merge(s) for ticket #{task}",
            branches.len()
        ),
        None,
        None,
    )
    .await;
    Ok(Json(json!({ "id": task, "branches": branches })))
}
