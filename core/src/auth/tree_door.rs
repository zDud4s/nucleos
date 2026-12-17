//! The tree-run door `require_token` opens from the database: the tree and node routes a run key
//! bound to a tree node may use.

use super::Scope;
use axum::http::Method;

/// The id in `{id}` of `/<head>/{id}<tail>`, read off the real request path. `None` when the path
/// has another shape, or the id is empty or percent-encoded: the door only admits what it can read
/// back exactly.
pub(super) fn tree_route_id<'a>(path: &'a str, head: &str, tail: &str) -> Option<&'a str> {
    let id = path.strip_prefix(head)?.strip_suffix(tail)?;
    (!id.is_empty() && !id.contains(['/', '%'])).then_some(id)
}

/// Whether a run key bound to a tree node may use a tree or node route. Admits exactly
/// `POST /trees/{id}/branch_start`, `GET /trees/{id}` and `GET /trees/{id}/cost` for its own tree,
/// `PATCH /nodes/{id}` and `POST /nodes/{id}/close` for the node it is bound to
/// (`work_nodes.run_id`, text), and `POST /nodes` when that node is an orchestrator (the handler
/// then requires `parent_id` to be that node). Everything else, every error and a run bound to no
/// node is refused: the binding is the credential. `permits` stays pure.
pub(super) async fn tree_run_admits(
    pool: &sqlx::SqlitePool,
    scope: &Scope,
    method: &Method,
    matched: &str,
    path: &str,
) -> bool {
    let Scope::Run(run_id) = scope else {
        return false;
    };
    // For a route decided by which tree the run belongs to: what follows `{id}` in it.
    let tree_tail = match matched {
        "/trees/{id}/branch_start" if *method == Method::POST => Some("/branch_start"),
        "/trees/{id}/merge-base" if *method == Method::POST => Some("/merge-base"),
        "/trees/{id}" if *method == Method::GET => Some(""),
        "/trees/{id}/cost" if *method == Method::GET => Some("/cost"),
        _ => None,
    };
    let update_route = *method == Method::PATCH && matched == "/nodes/{id}";
    let close_route = *method == Method::POST && matched == "/nodes/{id}/close";
    let open_route = *method == Method::POST && matched == "/nodes";
    if !(tree_tail.is_some() || update_route || close_route || open_route) {
        return false;
    }
    let bound: Result<Vec<(String, String, String)>, sqlx::Error> =
        sqlx::query_as("SELECT id, root_id, kind FROM work_nodes WHERE run_id = ?")
            .bind(run_id.to_string())
            .fetch_all(pool)
            .await;
    let Ok(bound) = bound else {
        return false;
    };
    if open_route {
        return bound
            .iter()
            .any(|(_, _, kind)| kind == crate::work_nodes::KIND_ORCHESTRATOR);
    }
    if let Some(tail) = tree_tail {
        let Some(tree) = tree_route_id(path, "/trees/", tail) else {
            return false;
        };
        for (_, root_id, _) in &bound {
            let owns: Result<Option<i64>, sqlx::Error> =
                sqlx::query_scalar("SELECT 1 FROM tree_jobs WHERE id = ? AND root_node_id = ?")
                    .bind(tree)
                    .bind(root_id)
                    .fetch_optional(pool)
                    .await;
            if matches!(owns, Ok(Some(_))) {
                return true;
            }
        }
        return false;
    }
    let node = if update_route {
        tree_route_id(path, "/nodes/", "")
    } else {
        tree_route_id(path, "/nodes/", "/close")
    };
    node.is_some_and(|node| bound.iter().any(|(id, _, _)| id == node))
}
