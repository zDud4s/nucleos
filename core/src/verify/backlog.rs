//! How much verify work is still waiting to be admitted.

use sqlx::SqlitePool;

use crate::verify::runs::STATUS_QUEUED;

/// Verify units queued and not yet admitted.
pub async fn queued_units(pool: &SqlitePool) -> sqlx::Result<usize> {
    let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM verify_runs WHERE status = ?")
        .bind(STATUS_QUEUED)
        .fetch_one(pool)
        .await?;
    Ok(usize::try_from(count).unwrap_or(0))
}
