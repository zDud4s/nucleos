//! The tree-run vcs door: the check `require_token` makes, against the database, before a tree
//! node's run key may queue a merge or read a ticket. The fixed scope tables in the parent know
//! nothing of it (`POST /vcs/requests` is Admin's there).

use axum::http::Method;

use super::{Scope, tree_route_id};

pub(super) const VCS_REQUESTS_ROUTE: &str = "/vcs/requests";
pub(super) const VCS_TICKET_ROUTE: &str = "/vcs/requests/{id}";
/// A queued operation is a few hundred bytes; anything past this is not one.
pub(super) const VCS_DOOR_BODY_LIMIT: usize = 64 * 1024;

/// Whether a run key bound to a tree node may use the vcs queue: the `vcs_request` / `vcs_ticket`
/// tools of an unattended tree run. Admits exactly
/// - `POST /vcs/requests` whose operation is a `merge` of the run's OWN worktree branch
///   (`worktrees` row owned by the run, not removed) in that worktree's own project, and
/// - `GET /vcs/requests/{id}` for a ticket this same run submitted (`origin = 'run'`, `run_id`).
///
/// Any other operation (push, rebase, tag, delete, another branch or project), any other vcs route,
/// a run bound to no work node and every error stay refused: the node binding and the worktree are
/// the credential; `grants` stays pure and lists none of this.
pub(super) async fn vcs_tree_run_admits(
    pool: &sqlx::SqlitePool,
    scope: &Scope,
    method: &Method,
    matched: &str,
    path: &str,
    body: &[u8],
) -> bool {
    let Scope::Run(run_id) = scope else {
        return false;
    };
    let post = *method == Method::POST && matched == VCS_REQUESTS_ROUTE;
    let get = *method == Method::GET && matched == VCS_TICKET_ROUTE;
    if !(post || get) {
        return false;
    }
    let bound: Result<Option<i64>, sqlx::Error> =
        sqlx::query_scalar("SELECT 1 FROM work_nodes WHERE run_id = ? LIMIT 1")
            .bind(run_id.to_string())
            .fetch_optional(pool)
            .await;
    if !matches!(bound, Ok(Some(_))) {
        return false;
    }
    if get {
        let Some(id) =
            tree_route_id(path, "/vcs/requests/", "").and_then(|id| id.parse::<i64>().ok())
        else {
            return false;
        };
        let own: Result<Option<i64>, sqlx::Error> = sqlx::query_scalar(
            "SELECT 1 FROM vcs_requests WHERE id = ? AND origin = 'run' AND run_id = ?",
        )
        .bind(id)
        .bind(run_id)
        .fetch_optional(pool)
        .await;
        return matches!(own, Ok(Some(_)));
    }
    let Ok(body) = serde_json::from_slice::<serde_json::Value>(body) else {
        return false;
    };
    let operation = &body["operation"];
    let (Some(project), Some(source)) = (body["project_id"].as_str(), operation["source"].as_str())
    else {
        return false;
    };
    if operation["op"].as_str() != Some("merge") {
        return false;
    }
    let own: Result<Option<i64>, sqlx::Error> = sqlx::query_scalar(
        "SELECT 1 FROM worktrees
         WHERE owner_kind = 'run' AND owner_id = ? AND removed_at IS NULL
           AND project_id = ? AND branch = ?",
    )
    .bind(run_id)
    .bind(project)
    .bind(source)
    .fetch_optional(pool)
    .await;
    matches!(own, Ok(Some(_)))
}
