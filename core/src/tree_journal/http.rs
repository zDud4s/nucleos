//! Read-only routes of the tree journal.
//!
//! - `GET /trees/{id}/journal?since_seq=&since=&limit=` answers `{tree_job_id, entries}` for the tree.
//! - `GET /trees/{id}/branches/{branch}/journal?...` answers the same for one branch.
//!
//! Entries come oldest first; `since_seq` is a poll cursor (the last `seq` seen), `since` an RFC 3339
//! time. An unknown tree is a 404.

use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::routing::get;
use axum::{Json, Router};
use serde::Deserialize;
use serde_json::{Value, json};

use super::{Filter, list};
use crate::state::AppState;

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/trees/{id}/journal", get(get_tree_journal))
        .route(
            "/trees/{id}/branches/{branch}/journal",
            get(get_branch_journal),
        )
}

#[derive(Debug, Deserialize)]
struct Params {
    since_seq: Option<i64>,
    since: Option<String>,
    limit: Option<i64>,
}

type Refusal = (StatusCode, Json<Value>);

fn refuse(status: StatusCode, message: String) -> Refusal {
    (status, Json(json!({ "error": message })))
}

async fn get_tree_journal(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Query(params): Query<Params>,
) -> Result<Json<Value>, Refusal> {
    read(&state, &id, None, params).await
}

async fn get_branch_journal(
    State(state): State<AppState>,
    Path((id, branch)): Path<(String, String)>,
    Query(params): Query<Params>,
) -> Result<Json<Value>, Refusal> {
    read(&state, &id, Some(&branch), params).await
}

async fn read(
    state: &AppState,
    id: &str,
    branch: Option<&str>,
    params: Params,
) -> Result<Json<Value>, Refusal> {
    let internal =
        |error: sqlx::Error| refuse(StatusCode::INTERNAL_SERVER_ERROR, error.to_string());
    let exists: Option<i64> = sqlx::query_scalar("SELECT 1 FROM tree_jobs WHERE id = ?")
        .bind(id)
        .fetch_optional(&state.pool)
        .await
        .map_err(internal)?;
    if exists.is_none() {
        return Err(refuse(
            StatusCode::NOT_FOUND,
            format!("tree job {id} not found"),
        ));
    }
    let filter = Filter {
        branch,
        since_seq: params.since_seq,
        since_at: params.since.as_deref(),
        limit: params.limit.filter(|limit| *limit > 0),
    };
    let entries = list(&state.pool, id, &filter).await.map_err(internal)?;
    Ok(Json(json!({ "tree_job_id": id, "entries": entries })))
}
