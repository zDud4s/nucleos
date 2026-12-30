//! Which escalated merge a branch answers, when a conflict resolver opened it: what landing asks.

/// Whether the branch a worktree is asking to land was produced by a conflict resolver.
///
/// **It reads the run out of the BRANCH and then asks the database about that run.** Joining
/// `worktrees` to `vcs_requests` on the tree's current owner is wrong once a resolution run pauses
/// for approval: the resume is a NEW run id and the `worktrees` row is rewritten to it, so the tree
/// does not name the run the escalation recorded, and the landing would be published unverified.
/// The branch is opened once and never renamed, so it is the durable half; the answer also
/// survives the GC collecting the tree.
///
/// **The run the branch names is not always the run the escalation records.** A resolution that
/// paused for approval resumes as a successor (`runs.rs` moves `resolution_run_id` and the worktree
/// row to it) while the branch keeps the ORIGINAL run's name, so the lookup also matches the run
/// that currently owns the worktree on this branch.
///
/// Scoped to the project, or two projects' branch names would decide each other's.
pub async fn landing_is_a_resolution(
    pool: &sqlx::SqlitePool,
    project_id: &str,
    branch: &str,
) -> bool {
    // A branch this daemon did not open cannot be a resolution's output, and every resolution's is
    // one it opened.
    let Some(run) = crate::execution::worktree::run_behind_branch(branch) else {
        return false;
    };
    let found: sqlx::Result<bool> = sqlx::query_scalar(
        "SELECT EXISTS (
             SELECT 1 FROM vcs_requests
              WHERE project_id = ? AND (resolution_run_id = ? OR resolution_run_id IN (
                        SELECT owner_id FROM worktrees WHERE owner_kind = 'run' AND branch = ?))
         )",
    )
    .bind(project_id)
    .bind(run)
    .bind(branch)
    .fetch_one(pool)
    .await;
    match found {
        Ok(found) => found,
        // Fails toward verifying. A landing wrongly treated as a resolution is refused if its tip has
        // one parent, which costs an ordinary session one escalation it can answer; a resolution
        // wrongly treated as ordinary is published without anything having checked that it kept both
        // sides, which is the loss this whole mechanism exists to prevent.
        Err(error) => {
            tracing::warn!(
                project_id,
                branch,
                %error,
                "could not tell whether a landing came out of a conflict resolution; verifying it"
            );
            true
        }
    }
}

/// The escalated request a resolution's landing answers, if `branch` is one.
///
/// The same lookup `landing_is_a_resolution` makes, minus the boolean collapse — `land.rs` needs
/// the ROW, to link `vcs_requests.resolved_by` at the moment the resolution is admitted, so the
/// session still waiting on the original ticket follows the link instead of reading a terminal
/// `escalated` and stopping.
///
/// `None` on anything that keeps `landing_is_a_resolution` from answering `true` for the same
/// branch — a branch this daemon never opened, one whose run never escalated anything, or a
/// database read that failed. Fails toward NOT linking rather than guessing: a resolution admitted
/// without a link still lands and still tells `/wait` the truth eventually, once its own row goes
/// terminal and the caller polls it directly; a wrong link would point a person at the wrong row.
pub async fn escalated_request_id(
    pool: &sqlx::SqlitePool,
    project_id: &str,
    branch: &str,
) -> Option<i64> {
    let run = crate::execution::worktree::run_behind_branch(branch)?;
    let found: sqlx::Result<Option<i64>> = sqlx::query_scalar(
        "SELECT id FROM vcs_requests
          WHERE project_id = ? AND (resolution_run_id = ? OR resolution_run_id IN (
                    SELECT owner_id FROM worktrees WHERE owner_kind = 'run' AND branch = ?))
          ORDER BY id
          LIMIT 1",
    )
    .bind(project_id)
    .bind(run)
    .bind(branch)
    .fetch_optional(pool)
    .await;
    match found {
        Ok(id) => id,
        Err(error) => {
            tracing::warn!(
                project_id,
                branch,
                %error,
                "could not look up the escalation a resolution answers; landing it unlinked"
            );
            None
        }
    }
}

/// The target of the escalated merge a resolution's landing answers, if `branch` is one.
///
/// What `land::resolve_target` admits a resolution's landing onto when the project's landing-target
/// table does not name it. The authority is the escalated row, not the caller: that merge was queued,
/// admitted and run before it conflicted, so its target was chosen then. A caller cannot widen it by
/// asking — a resolution naming any other branch gets the ordinary answer.
///
/// `None` on anything `escalated_request_id` answers `None` for, and on a row that is not a merge.
/// Fails toward refusing the landing, never toward admitting a target nobody recorded.
pub async fn escalated_target(
    pool: &sqlx::SqlitePool,
    project_id: &str,
    branch: &str,
) -> Option<String> {
    let id = escalated_request_id(pool, project_id, branch).await?;
    let stored: sqlx::Result<(String, String)> =
        sqlx::query_as("SELECT op, args FROM vcs_requests WHERE id = ?")
            .bind(id)
            .fetch_one(pool)
            .await;
    let (op, args) = match stored {
        Ok(row) => row,
        Err(error) => {
            tracing::warn!(
                project_id,
                branch,
                %error,
                "could not read the escalation a resolution answers; refusing its target"
            );
            return None;
        }
    };
    match crate::execution::vcs::Op::from_stored(&op, &args) {
        Ok(crate::execution::vcs::Op::Merge { target, .. }) => Some(target.as_str().to_owned()),
        _ => None,
    }
}
