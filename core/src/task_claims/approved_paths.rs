//! The paths the owner approved for a ticket (#483). Written only by the owner's route; read by the
//! PreToolUse approved-ticket gate. Nothing an agent writes on a ticket reaches this table.

use chrono::{DateTime, Utc};
use sqlx::SqlitePool;

/// Replaces the approved paths of ticket `task_id` with `paths` (already validated, relative to the
/// worktree root, `/`-separated). An empty list revokes. `false` when `project_id` has no live
/// ticket of that id.
pub async fn replace(
    pool: &SqlitePool,
    project_id: &str,
    task_id: i64,
    paths: &[String],
    now: DateTime<Utc>,
) -> sqlx::Result<bool> {
    let live = super::store::list_live(pool, project_id, now).await?;
    if !live.iter().any(|row| row.id == task_id) {
        return Ok(false);
    }
    let mut tx = crate::storage::begin_write(pool).await?;
    sqlx::query("DELETE FROM task_approved_paths WHERE task_id = ?")
        .bind(task_id)
        .execute(&mut *tx)
        .await?;
    for path in paths {
        sqlx::query(
            "INSERT OR IGNORE INTO task_approved_paths (task_id, path, approved_at)
             VALUES (?, ?, ?)",
        )
        .bind(task_id)
        .bind(path)
        .bind(now.to_rfc3339())
        .execute(&mut *tx)
        .await?;
    }
    tx.commit().await?;
    Ok(true)
}

/// Every `(ticket id, approved path)` of the tickets of `project_id`, live or not: the caller
/// checks liveness.
pub async fn of_project(pool: &SqlitePool, project_id: &str) -> sqlx::Result<Vec<(i64, String)>> {
    sqlx::query_as(
        "SELECT a.task_id, a.path FROM task_approved_paths a
           JOIN task_claims t ON t.id = a.task_id
          WHERE t.project_id = ?",
    )
    .bind(project_id)
    .fetch_all(pool)
    .await
}
