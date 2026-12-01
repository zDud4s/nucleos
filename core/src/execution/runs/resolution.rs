//! A merge conflict handed to an agent, and the settling of one whose target branch is gone.

use super::*;

/// A conflict the daemon is about to hand an agent: which escalated request it came from, and the
/// two branches that would not merge.
pub struct Resolution {
    /// The escalated `vcs_requests` row, claimed by writing this run's id into its
    /// `resolution_run_id` so the attempt happens once.
    pub request_id: i64,
    pub source: String,
    pub target: String,
}

/// Settles a conflict whose resolution tree cannot be born because its TARGET branch does not
/// exist. Returns whether it did. Only a ref git positively says is absent counts; a git that could
/// not be asked leaves the failure transient. The request and its open twins are settled with
/// reason `target-gone`.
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
