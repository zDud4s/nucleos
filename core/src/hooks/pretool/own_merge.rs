//! A tree leaf bringing its tree's feature branch, or the project's integration branch, into its
//! OWN worktree branch.
//!
//! A leaf whose gate is red only because its branch lacks fixes already on the base has exactly one
//! cure: merge the base in. Without this grant nothing queues that merge (it parks, or git's own
//! hook refuses it) and a person would have to merge by hand through the queue.
//!
//! This is an implicit grant, narrower than a declared `merge` and independent of it, and it still
//! goes THROUGH the queue: the caller submits the merge as a declared one, so the run is refused the
//! command and told the ticket. Every one of these must hold, or the merge keeps its verdict:
//!
//! - the run is a node of a tree job (`work_nodes.tree_job_id`);
//! - the merge's checkout is the run's own worktree;
//! - the source is the tree's feature branch or the project's integration branch, or (#691) a
//!   sibling branch of the SAME tree job (a manifest branch's `git_branch`) that the owner approved
//!   on a live ticket bound to the run or its tree (`task_approved_merges`, written only by the
//!   owner's `approve-merges` route; any lookup error leaves the verdict);
//! - the target is neither the feature nor the integration branch, so a leaf can never merge into a
//!   shared branch.
//!
//! A merge into any other branch, a push, a deploy and a tag are not this and keep requiring approval.
//! An allowed merge outside this grant that git's own hook would refuse is denied up front
//! (`queued_git`).

use std::path::Path;
use std::time::Instant;

use sqlx::SqlitePool;

use super::approved_ticket;
use crate::task_claims::approved_merges;

/// Whether the run is a node of a tree job. A lookup that fails is a no.
pub(super) async fn is_tree_leaf(pool: &SqlitePool, run_id: i64) -> bool {
    tree_job_of(pool, run_id).await.is_some()
}

async fn tree_job_of(pool: &SqlitePool, run_id: i64) -> Option<String> {
    sqlx::query_scalar::<_, Option<String>>(
        "SELECT tree_job_id FROM work_nodes WHERE run_id = ? LIMIT 1",
    )
    .bind(run_id.to_string())
    .fetch_optional(pool)
    .await
    .ok()
    .flatten()
    .flatten()
}

/// Whether the merge `source` -> `target`, run in `merge_root`, is a tree leaf's own sync.
pub(super) async fn is_leaf_sync_merge(
    pool: &SqlitePool,
    run_id: i64,
    project_id: &str,
    run_cwd: &Path,
    merge_root: &Path,
    source: &str,
    target: &str,
) -> bool {
    let deadline = Instant::now() + crate::execution::git_exec::OPERATION_TIMEOUT;
    let Ok(own) = crate::execution::git_exec::toplevel(run_cwd, deadline).await else {
        return false;
    };
    match (
        tokio::fs::canonicalize(&own).await,
        tokio::fs::canonicalize(merge_root).await,
    ) {
        (Ok(own), Ok(root)) if own == root => {}
        _ => return false,
    }

    let Some(job_id) = tree_job_of(pool, run_id).await else {
        return false;
    };
    let Ok(Some(job)) = crate::tree_job::store::load(pool, &job_id).await else {
        return false;
    };
    let feature = job.feature_branch.filter(|name| !name.trim().is_empty());

    let integration = match crate::inspect::project_root(pool, project_id).await {
        Ok(Some(root)) => {
            crate::execution::land::integration_branch(pool, project_id, Path::new(&root), deadline)
                .await
                .ok()
        }
        _ => None,
    };
    let integration = integration.as_ref().map(|branch| branch.as_str());

    let shared = |name: &str| feature.as_deref() == Some(name) || integration == Some(name);
    if shared(target) {
        return false;
    }
    if shared(source) {
        return true;
    }

    // A sibling's branch: only the same tree's, only to the branch the owner approved, and only
    // while a ticket bound to the run or its tree carries that approval.
    let is_sibling = source != target
        && job
            .manifest
            .branches
            .values()
            .any(|branch| branch.git_branch.as_deref() == Some(source));
    if !is_sibling {
        return false;
    }
    match approved_sibling(pool, run_id, project_id, source).await {
        Ok(approved) => approved,
        Err(error) => {
            tracing::warn!(run_id, %error, "sibling-merge approval lookup failed: not queued");
            false
        }
    }
}

/// Whether the owner approved merging `source` on a live ticket bound to the run or its tree.
async fn approved_sibling(
    pool: &SqlitePool,
    run_id: i64,
    project_id: &str,
    source: &str,
) -> Result<bool, Box<dyn std::error::Error + Send + Sync>> {
    let listed = approved_merges::tickets_approving(pool, project_id, source).await?;
    Ok(
        approved_ticket::bound_ticket(pool, run_id, project_id, &listed)
            .await?
            .is_some(),
    )
}
