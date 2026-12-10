//! The sibling branches the owner approved a tree leaf to merge in, per ticket (#691). Written only
//! by the owner's `approve-merges` route; read by the PreToolUse leaf-merge admission. Nothing an
//! agent writes on a ticket reaches this table.

use chrono::{DateTime, Utc};
use sqlx::SqlitePool;

/// Replaces the approved source branches of ticket `task_id` with `branches` (already validated).
/// An empty list revokes. `false` when `project_id` has no live ticket of that id.
pub async fn replace(
    pool: &SqlitePool,
    project_id: &str,
    task_id: i64,
    branches: &[String],
    now: DateTime<Utc>,
) -> sqlx::Result<bool> {
    let live = super::store::list_live(pool, project_id, now).await?;
    if !live.iter().any(|row| row.id == task_id) {
        return Ok(false);
    }
    let mut tx = crate::storage::begin_write(pool).await?;
    sqlx::query("DELETE FROM task_approved_merges WHERE task_id = ?")
        .bind(task_id)
        .execute(&mut *tx)
        .await?;
    for branch in branches {
        sqlx::query(
            "INSERT OR IGNORE INTO task_approved_merges (task_id, branch, approved_at)
             VALUES (?, ?, ?)",
        )
        .bind(task_id)
        .bind(branch)
        .bind(now.to_rfc3339())
        .execute(&mut *tx)
        .await?;
    }
    tx.commit().await?;
    Ok(true)
}

/// The tickets of `project_id` that approved `branch`, live or not: the caller checks liveness and
/// binding.
pub async fn tickets_approving(
    pool: &SqlitePool,
    project_id: &str,
    branch: &str,
) -> sqlx::Result<Vec<i64>> {
    sqlx::query_scalar(
        "SELECT a.task_id FROM task_approved_merges a
           JOIN task_claims t ON t.id = a.task_id
          WHERE t.project_id = ? AND a.branch = ?",
    )
    .bind(project_id)
    .bind(branch)
    .fetch_all(pool)
    .await
}
