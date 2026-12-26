//! Before a branch's gate starts: a branch that reuses a declared unique key (`unique_keys`, e.g. a
//! migration version) the integration branch already holds can only fail, and the full test run would
//! hold a broker slot for hours. The collision is answered as a red gate instead, so the branch's fix
//! run renames the file. Fail-open: any git or database error lets the gate start as before.

use std::path::Path;
use std::time::Instant;

use crate::execution::git_exec::{self, OPERATION_TIMEOUT};

/// The message to answer instead of gating `worktree`, against the project's integration branch, or
/// `None` when there is no collision or the job, its project or the branch cannot be read.
pub(super) async fn refusal(
    pool: &sqlx::SqlitePool,
    job_id: &str,
    worktree: &str,
) -> Option<String> {
    let job = super::store::load(pool, job_id).await.ok()??;
    let project = job.project_id.as_deref()?;
    let root = job.manifest.project_root.clone();
    let target = crate::execution::land::integration_branch(
        pool,
        project,
        Path::new(&root),
        Instant::now() + OPERATION_TIMEOUT,
    )
    .await
    .ok()?;
    git_exec::key_refusal(Path::new(&root), Path::new(worktree), target.as_str()).await
}
