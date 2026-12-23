//! The owner's per-project pause: a row in `project_pauses` means no new work starts for that
//! project. Separate from the scoped kill switch, which is the emergency stop; clearing a pause
//! never touches a kill. Call sites fail closed: a read that errors counts as paused.

use sqlx::SqlitePool;

/// One paused project, as `list_paused` returns it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PausedProject {
    pub project_id: String,
    pub paused_at: String,
    pub reason: Option<String>,
}

/// Whether the project is paused. Callers use `.unwrap_or(true)` so an unreadable flag holds work.
pub async fn project_paused(pool: &SqlitePool, project_id: &str) -> sqlx::Result<bool> {
    let row: Option<i64> = sqlx::query_scalar("SELECT 1 FROM project_pauses WHERE project_id = ?")
        .bind(project_id)
        .fetch_optional(pool)
        .await?;
    Ok(row.is_some())
}

/// Pause the project. Pausing a paused project keeps its original time and takes the new reason.
pub async fn set_paused(
    pool: &SqlitePool,
    project_id: &str,
    reason: Option<&str>,
) -> sqlx::Result<()> {
    sqlx::query(
        "INSERT INTO project_pauses (project_id, paused_at, reason) VALUES (?, ?, ?)
         ON CONFLICT(project_id) DO UPDATE SET reason = excluded.reason",
    )
    .bind(project_id)
    .bind(chrono::Utc::now().to_rfc3339())
    .bind(reason)
    .execute(pool)
    .await?;
    Ok(())
}

/// Unpause the project and wake the loops that were holding its work. Returns whether it was
/// paused.
pub async fn clear_paused(pool: &SqlitePool, project_id: &str) -> sqlx::Result<bool> {
    let result = sqlx::query("DELETE FROM project_pauses WHERE project_id = ?")
        .bind(project_id)
        .execute(pool)
        .await?;
    nucleos_base::wake::bump(nucleos_base::wake::Topic::Kill);
    Ok(result.rows_affected() > 0)
}

/// Every paused project, ordered by id.
pub async fn list_paused(pool: &SqlitePool) -> sqlx::Result<Vec<PausedProject>> {
    let rows: Vec<(String, String, Option<String>)> = sqlx::query_as(
        "SELECT project_id, paused_at, reason FROM project_pauses ORDER BY project_id",
    )
    .fetch_all(pool)
    .await?;
    Ok(rows
        .into_iter()
        .map(|(project_id, paused_at, reason)| PausedProject {
            project_id,
            paused_at,
            reason,
        })
        .collect())
}

/// What `apply` ended: the runs it cut and the verify units it put back in the queue.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Applied {
    pub cut_runs: Vec<i64>,
    pub requeued_verify: Vec<i64>,
}

/// Pauses the project and stops what it has in flight, in this order: the flag is written; the
/// project's live runs are marked as cut by the pause (so their nodes come back after the unpause);
/// each is ended as `interrupted` through the cancel path, which kills its process; its running
/// verify units go back to `queued` and only then are signalled, so the unit's own finish finds no
/// `running` row to overwrite. A paused project has nothing live left, so a second call cuts nothing.
pub async fn apply(
    state: &crate::state::AppState,
    project_id: &str,
    reason: Option<&str>,
) -> sqlx::Result<Applied> {
    let pool = &state.pool;
    set_paused(pool, project_id, reason).await?;

    let live: Vec<i64> = sqlx::query_scalar(
        "SELECT id FROM runs WHERE project_id = ? AND status IN ('running', 'awaiting_approval') \
         ORDER BY id",
    )
    .bind(project_id)
    .fetch_all(pool)
    .await?;
    crate::tree_job::pause::mark_paused_runs(pool, &live).await?;
    let mut cut_runs = Vec::new();
    for id in live {
        // With no task handle in this process (a run left from before a restart) the termination is
        // a no-op, so the row is closed directly: first writer wins.
        let ended = if crate::execution::runs::finalize_termination(state, id, "interrupted").await
        {
            true
        } else {
            let written = sqlx::query(
                "UPDATE runs SET status = 'interrupted', completed_at = ? \
                 WHERE id = ? AND status = 'running'",
            )
            .bind(chrono::Utc::now().to_rfc3339())
            .bind(id)
            .execute(pool)
            .await?;
            crate::transition::run_ended(pool, &written, id, "interrupted").await;
            if written.rows_affected() > 0 {
                true
            } else {
                let written = sqlx::query(
                    "UPDATE runs SET status = 'interrupted', completed_at = ? \
                     WHERE id = ? AND status = 'awaiting_approval'",
                )
                .bind(chrono::Utc::now().to_rfc3339())
                .bind(id)
                .execute(pool)
                .await?;
                crate::transition::record_query(
                    pool,
                    &written,
                    id,
                    "awaiting_approval",
                    "interrupted",
                )
                .await;
                written.rows_affected() > 0
            }
        };
        if ended {
            cut_runs.push(id);
        }
    }

    let units: Vec<i64> = sqlx::query_scalar(
        "SELECT id FROM verify_runs WHERE project_id = ? AND status = 'running' ORDER BY id",
    )
    .bind(project_id)
    .fetch_all(pool)
    .await?;
    let executor = crate::verify::installed();
    let mut requeued_verify = Vec::new();
    for id in units {
        if crate::verify::runs::requeue_paused(pool, id).await? {
            if let Some(executor) = &executor {
                crate::verify::cancel::signal_unit(executor, id);
            }
            requeued_verify.push(id);
        }
    }
    Ok(Applied {
        cut_runs,
        requeued_verify,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_paused_project_reads_paused_and_others_do_not() {
        let pool = crate::testdb::fresh_pool().await;
        assert!(!project_paused(&pool, "p1").await.unwrap());
        set_paused(&pool, "p1", Some("holiday")).await.unwrap();
        assert!(project_paused(&pool, "p1").await.unwrap());
        assert!(!project_paused(&pool, "p2").await.unwrap());
        let listed = list_paused(&pool).await.unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].project_id, "p1");
        assert_eq!(listed[0].reason.as_deref(), Some("holiday"));
    }

    #[tokio::test]
    async fn unpause_clears_the_row() {
        let pool = crate::testdb::fresh_pool().await;
        set_paused(&pool, "p1", None).await.unwrap();
        let rx = nucleos_base::wake::subscribe(nucleos_base::wake::Topic::Kill);
        let before = *rx.borrow();
        assert!(clear_paused(&pool, "p1").await.unwrap());
        assert!(!project_paused(&pool, "p1").await.unwrap());
        assert!(!clear_paused(&pool, "p1").await.unwrap());
        assert!(rx.borrow().wrapping_sub(before) >= 1);
    }

    #[tokio::test]
    async fn unpause_leaves_a_scoped_kill_alone() {
        let pool = crate::testdb::fresh_pool().await;
        crate::governance::autopilot::set_scoped_kill(&pool, "project", "p1", true)
            .await
            .unwrap();
        set_paused(&pool, "p1", None).await.unwrap();
        clear_paused(&pool, "p1").await.unwrap();
        assert!(
            crate::governance::autopilot::scoped_kill_engaged(&pool, "project", "p1")
                .await
                .unwrap()
        );
    }
}
