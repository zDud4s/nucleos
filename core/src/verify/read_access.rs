//! Who may read a ticket's verdict, and the record that a run has read one.

use sqlx::SqlitePool;

use super::Caller;
use crate::verify::plan::Ticket;

/// The tree gate files its tickets as `job:<scope_caller_id(tree_job_id)>`, not as the run that
/// launched it, so `may_read` alone would hide a tree's own gate verdict from the node's run. A run
/// reads such a row when a tree its work nodes belong to is the one the label names; another
/// tree's gate, or any other `job:` row, stays unreadable.
pub(super) async fn run_reads_tree_gate(
    pool: &SqlitePool,
    caller: Caller,
    row_caller: &str,
) -> bool {
    let Caller::Run(run_id) = caller else {
        return false;
    };
    if !row_caller.starts_with("job:") {
        return false;
    }
    let trees: Vec<Option<String>> = match sqlx::query_scalar(
        "SELECT tree_job_id FROM work_nodes WHERE run_id = CAST(? AS TEXT)",
    )
    .bind(run_id)
    .fetch_all(pool)
    .await
    {
        Ok(trees) => trees,
        Err(error) => {
            tracing::warn!(%error, run_id, "could not look up the tree of a run");
            return false;
        }
    };
    trees.into_iter().flatten().any(|tree| {
        Caller::Job(crate::tree_job::landing::scope_caller_id(&tree)).label() == row_caller
    })
}

/// Whether a row's caller label is the gate of a tree job the daemon knows. The id range alone does
/// not tell: other scope labels (`spec_backlog`) share it, so the label is matched against the tree
/// jobs themselves. It grants nothing here; `POST /verify/status` reports it so that a box holding
/// a reader to its own worktree can let its repository's tree gate through.
pub(super) async fn is_tree_gate(pool: &SqlitePool, row_caller: &str) -> bool {
    let scoped = row_caller
        .strip_prefix("job:")
        .and_then(|id| id.parse::<i64>().ok())
        .is_some_and(|id| id > i64::from(u32::MAX));
    if !scoped {
        return false;
    }
    let trees: Vec<String> = match sqlx::query_scalar("SELECT id FROM tree_jobs")
        .fetch_all(pool)
        .await
    {
        Ok(trees) => trees,
        Err(error) => {
            tracing::warn!(%error, "could not look up the tree jobs of a gate ticket");
            return false;
        }
    };
    trees.iter().any(|tree| {
        Caller::Job(crate::tree_job::landing::scope_caller_id(tree)).label() == row_caller
    })
}

/// A finished ticket handed back to the run that asked for it is a verdict that run has seen, so
/// the daemon does not wake it for that ticket (`seen_at`, read by `verify_wake::deliver`).
pub(super) async fn mark_seen(pool: &SqlitePool, caller: Caller, ticket: &Ticket) {
    if !ticket.done || !matches!(caller, Caller::Run(_)) {
        return;
    }
    if let Err(error) =
        sqlx::query("UPDATE verify_requests SET seen_at = ? WHERE id = ? AND seen_at IS NULL")
            .bind(chrono::Utc::now().to_rfc3339())
            .bind(ticket.ticket)
            .execute(pool)
            .await
    {
        tracing::warn!(%error, ticket = ticket.ticket, "could not record that a verdict was read");
    }
}
