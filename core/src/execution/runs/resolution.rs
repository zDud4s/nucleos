//! A merge conflict handed to an agent, and the settling of one whose target branch is gone.

use super::*;

/// A conflict the daemon is about to hand an agent: which escalated request it came from, and the
/// two branches that would not merge.
///
/// It travels as a struct rather than as a closure taking the fresh worktree, because the two things
/// it changes about a run happen at two different moments — where the tree is BORN (on the target)
/// and what is staged in it before the agent exists (the conflict) — and a hook at one of those
/// moments cannot reach the other.
pub struct Resolution {
    /// The escalated `vcs_requests` row. Claimed by writing this run's id into its
    /// `resolution_run_id`, which is what makes the attempt happen once and never again.
    pub request_id: i64,
    pub source: String,
    pub target: String,
}

/// Settles a conflict whose resolution tree cannot be born because its TARGET branch does not exist.
///
/// Returns whether it did. Only a ref git positively says is absent counts (exit 1 of
/// `rev-parse --verify`); a git that could not be asked leaves the failure transient, counted by
/// the caller. The request and every open twin of it (same project, same stored operation) are
/// settled with reason `target-gone` (the resolver's own word for it), so the merge asked again does not buy a fresh set of
/// attempts, and `next_conflict` skips settled rows.
pub(super) async fn settle_missing_target(
    state: &AppState,
    project_id: Option<&str>,
    project_root: &str,
    resolution: &Resolution,
) -> bool {
    let missing = crate::execution::worktree::git()
        .arg("-C")
        .arg(project_root)
        .args(["rev-parse", "--verify", "--quiet"])
        .arg(format!("{}^{{commit}}", resolution.target))
        .output()
        .await
        .is_ok_and(|output| output.status.code() == Some(1));
    if !missing {
        return false;
    }
    let twins: Vec<i64> = sqlx::query_scalar(
        "SELECT twin.id FROM vcs_requests AS twin
           JOIN vcs_requests AS asked ON asked.id = ?
          WHERE twin.project_id = asked.project_id AND twin.args = asked.args
            AND twin.status = 'escalated' AND twin.settled_at IS NULL",
    )
    .bind(resolution.request_id)
    .fetch_all(&state.pool)
    .await
    .unwrap_or_default();
    let mut ids = twins;
    if !ids.contains(&resolution.request_id) {
        ids.push(resolution.request_id);
    }
    let mut settled_any = false;
    for id in ids {
        settled_any |= crate::execution::vcs::settle(&state.pool, id, "target-gone")
            .await
            .unwrap_or(false);
    }
    if !settled_any {
        tracing::warn!(
            vcs_request_id = resolution.request_id,
            project_id = project_id.unwrap_or(""),
            "resolver: target branch is missing but no request could be settled"
        );
    }
    settled_any
}
