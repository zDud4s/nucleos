//! `POST /trees/{id}/merge-base`: merges the current base of any live tree branch into it through
//! the VCS queue, as the daemon. 409 only for a finished job, a merged or dropped branch, a held
//! branch with no git ref, or a branch that already contains its base. A leaf calls it (MCP `tree_merge_base`) instead of running `git merge`,
//! which the VCS-queue hook stops. The merge itself is `driver::resync::resync`; this is its door.
//!
//! Calling it again while the merge is in the queue (or after it was queued for this base) answers
//! the same request with `replayed: true` and queues nothing.

use axum::extract::rejection::JsonRejection;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::routing::post;
use axum::{Json, Router};
use serde::Deserialize;
use serde_json::{Value, json};

use super::driver::resync::{Resync, queued_request, resync};
use super::http::{Refusal, refuse};
use super::model::JOB_TERMINAL_STATE;
use super::store;
use crate::state::AppState;

pub(super) fn routes() -> Router<AppState> {
    Router::new().route("/trees/{id}/merge-base", post(post_merge_base))
}

#[derive(Debug, Deserialize)]
struct MergeBody {
    branch: Option<String>,
}

async fn post_merge_base(
    State(state): State<AppState>,
    Path(id): Path<String>,
    body: Result<Json<MergeBody>, JsonRejection>,
) -> Result<Json<Value>, Refusal> {
    let Json(body) = body.map_err(|error| refuse(error.status(), error.body_text()))?;
    let branch = body
        .branch
        .filter(|branch| !branch.trim().is_empty())
        .ok_or_else(|| {
            refuse(
                StatusCode::UNPROCESSABLE_ENTITY,
                "`branch` is required".to_owned(),
            )
        })?;
    crate::door::uncancellable(async move { merge_base(&state, &id, &branch).await })
        .await
        .map_err(|status| refuse(status, "the merge did not finish".to_owned()))?
        .map(Json)
}

async fn merge_base(state: &AppState, id: &str, branch: &str) -> Result<Value, Refusal> {
    let internal = |error: String| refuse(StatusCode::INTERNAL_SERVER_ERROR, error);
    let Some(job) = store::load(&state.pool, id)
        .await
        .map_err(|error| internal(error.to_string()))?
    else {
        return Err(refuse(StatusCode::NOT_FOUND, format!("no tree job {id}")));
    };
    if job.state == JOB_TERMINAL_STATE {
        return Err(refuse(
            StatusCode::CONFLICT,
            format!("tree job {id} is already finished"),
        ));
    }
    let Some(held) = job.manifest.branches.get(branch) else {
        return Err(refuse(
            StatusCode::NOT_FOUND,
            format!("branch {branch} is not in tree job {id}"),
        ));
    };
    let queued_before = queued_request(held);
    match resync(state, id, branch).await.map_err(|error| {
        let status = if error.contains("has no git branch") || error.contains("nothing to merge") {
            StatusCode::CONFLICT
        } else {
            StatusCode::INTERNAL_SERVER_ERROR
        };
        refuse(status, error)
    })? {
        Resync::Queued(request_id) => Ok(json!({
            "id": id, "branch": branch, "request_id": request_id,
            "replayed": queued_before == Some(request_id),
        })),
        Resync::Contained { released: true } => Ok(json!({
            "id": id, "branch": branch, "contained": true,
            "note": "the branch already contains its base; it is gated again",
        })),
        Resync::Contained { released: false } => Err(refuse(
            StatusCode::CONFLICT,
            format!(
                "branch {branch} already contains its base: there is nothing to merge here. \
                 Do not run `git merge` yourself."
            ),
        )),
    }
}
