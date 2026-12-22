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

/// The worktree a resolution session worked in, handed to `new_run` instead of a fresh one: the
/// session is resumed there, so the CLI finds it and the earlier edits are still in the tree.
///
/// Ownership of the `worktrees` row (its path and branch stay) moves to the new run, as a resume
/// child takes a tree over, so exactly one live owner points at the directory. An error says the
/// tree is gone, and the run then fails to start rather than resuming a session in the wrong place.
pub(super) async fn adopt_prior_tree(
    pool: &sqlx::SqlitePool,
    session_id: &str,
    new_run: i64,
) -> std::io::Result<crate::execution::worktree::WorktreeInfo> {
    let row: Option<(i64, String, String)> = sqlx::query_as(
        "SELECT w.owner_id, w.path, w.branch
           FROM runs AS r
           JOIN worktrees AS w
             ON w.owner_kind = 'run' AND w.removed_at IS NULL AND w.path = r.cwd
          WHERE r.session_id = ?
          ORDER BY r.id DESC, w.owner_id DESC LIMIT 1",
    )
    .bind(session_id)
    .fetch_optional(pool)
    .await
    .map_err(std::io::Error::other)?;
    let (owner, path, branch) = row.ok_or_else(|| {
        std::io::Error::other("the worktree of the session to continue is no longer recorded")
    })?;
    if !std::path::Path::new(&path).join(".git").exists() {
        return Err(std::io::Error::other(format!(
            "the worktree of the session to continue is gone: {path}"
        )));
    }
    sqlx::query(
        "UPDATE worktrees SET owner_id = ?
          WHERE owner_kind = 'run' AND owner_id = ? AND removed_at IS NULL",
    )
    .bind(new_run)
    .bind(owner)
    .execute(pool)
    .await
    .map_err(std::io::Error::other)?;
    Ok(crate::execution::worktree::WorktreeInfo {
        path: path.into(),
        branch,
        base_sha: None,
    })
}

/// Brings the target's new commits into a continued resolution's worktree. Unlike
/// `worktree::stage_conflict`, a clean merge is not an error: the earlier resolution simply holds
/// the new commits as well, and the agent is told so and only checks them. A tree that stopped with
/// its merge still open (`MERGE_HEAD` set; the resolver checked it is the same merge) is left as it
/// is: the retry carries on from the partial resolution, and a second merge could not start anyway.
pub(super) async fn stage_new_commits(
    worktree: &std::path::Path,
    target: &str,
) -> std::io::Result<()> {
    let merging = crate::execution::worktree::git()
        .arg("-C")
        .arg(worktree)
        .args(["rev-parse", "-q", "--verify", "MERGE_HEAD"])
        .output()
        .await
        .is_ok_and(|output| output.status.success());
    if merging {
        return Ok(());
    }
    crate::execution::worktree::catch_up(worktree, target)
        .await
        .map(|_| ())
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
