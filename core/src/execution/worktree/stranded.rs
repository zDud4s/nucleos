//! Releasing a parked run nobody can resume.
//!
//! A run in `awaiting_approval` is resumed by an approve, and the resume starts in the run's own
//! `cwd`. When that directory is gone (the tree was removed under a run that was woken after it
//! ended) the approval cannot be acted on, yet its pending proposal keeps counting against the
//! project's approval queue and the run keeps holding a slot. Such a run goes through the same
//! release a person's `POST /worktrees/{id}/release` takes: the run is cancelled and its pending
//! approval expired.
//!
//! The test is the directory and nothing else, so a run whose directory exists, with a pending
//! proposal or not, is never touched here. A parked run with no proposal at all is not swept live:
//! `reconcile_stranded_approvals` reads that shape as stranded, but the pause writes the run's
//! status before its proposal, so a live pass could cancel a pause that is still being recorded.

use super::*;

/// Releases every `awaiting_approval` run whose `cwd` is missing. Returns how many runs were
/// released. One indexed read of the parked runs, then a directory probe per row; a probe that
/// fails for any reason other than "not found" leaves the run alone.
pub(super) async fn release_runs_without_a_directory(pool: &SqlitePool) -> sqlx::Result<u64> {
    let parked: Vec<(i64, Option<String>, String)> = sqlx::query_as(
        "SELECT id, project_id, cwd FROM runs
         WHERE status = 'awaiting_approval' AND cwd IS NOT NULL AND cwd != ''",
    )
    .fetch_all(pool)
    .await?;
    let mut released = 0;
    for (run_id, project_id, cwd) in parked {
        if !matches!(tokio::fs::try_exists(&cwd).await, Ok(false)) {
            continue;
        }
        if matches!(release(pool, run_id).await?, ReleaseOutcome::Released) {
            released += 1;
            tracing::warn!(run_id, cwd, "released a parked run whose directory is gone");
            let _ = feed::append(
                pool,
                project_id.as_deref(),
                "worktree_released",
                "released a run waiting for approval: its directory no longer exists",
                Some(run_id),
                Some(&feed::run_subject(pool, run_id).await),
            )
            .await;
        }
    }
    Ok(released)
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn parked_run(pool: &SqlitePool, cwd: &Path) -> i64 {
        let run_id = sqlx::query(
            "INSERT INTO runs (project_id, prompt, status, mode, cwd, created_at)
             VALUES ('p', 'parked', 'awaiting_approval', 'worktree', ?, '2026-07-20T00:00:00Z')",
        )
        .bind(cwd.to_string_lossy().as_ref())
        .execute(pool)
        .await
        .unwrap()
        .last_insert_rowid();
        crate::proposals::create_action_approval(
            pool,
            run_id,
            Some("s"),
            Some("p"),
            "Bash",
            "why",
            None,
        )
        .await
        .unwrap();
        run_id
    }

    async fn run_and_proposal_status(pool: &SqlitePool, run_id: i64) -> (String, String) {
        let run: String = sqlx::query_scalar("SELECT status FROM runs WHERE id = ?")
            .bind(run_id)
            .fetch_one(pool)
            .await
            .unwrap();
        let proposal: String = sqlx::query_scalar(
            "SELECT status FROM proposals WHERE run_id = ? AND kind = 'action-approval'",
        )
        .bind(run_id)
        .fetch_one(pool)
        .await
        .unwrap();
        (run, proposal)
    }

    #[tokio::test]
    async fn a_parked_run_whose_worktree_is_gone_is_released_by_the_live_sweep() {
        let db = crate::storage::TempDb::new().await;
        let pool = db.pool.clone();
        let dir = tempfile::tempdir().unwrap();
        let run_id = parked_run(&pool, &dir.path().join("removed-tree")).await;

        let released = release_runs_without_a_directory(&pool).await.unwrap();

        assert_eq!(released, 1);
        let (run, proposal) = run_and_proposal_status(&pool, run_id).await;
        assert_eq!(run, "cancelled");
        assert_eq!(proposal, "expired");
        db.close().await;
    }

    #[tokio::test]
    async fn a_parked_run_whose_worktree_exists_and_has_a_pending_proposal_is_left_alone() {
        let db = crate::storage::TempDb::new().await;
        let pool = db.pool.clone();
        let dir = tempfile::tempdir().unwrap();
        let run_id = parked_run(&pool, dir.path()).await;

        let released = release_runs_without_a_directory(&pool).await.unwrap();

        assert_eq!(released, 0);
        let (run, proposal) = run_and_proposal_status(&pool, run_id).await;
        assert_eq!(run, "awaiting_approval");
        assert_eq!(proposal, "pending");
        db.close().await;
    }
}
