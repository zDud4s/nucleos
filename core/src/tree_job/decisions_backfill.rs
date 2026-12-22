//! The background fill of `decisions.created_at` on the rows that predate the column (migration
//! `20261222030000`). A backfill, never a migration.

use sqlx::SqlitePool;

/// Name of the backfill in `crate::backfill`'s registry.
pub const CREATED_AT_BACKFILL: &str = "decisions_created_at_fill";

/// Rows handled per batch.
const BATCH: i64 = 500;

/// Registers the fill with the background backfill runner.
pub fn register_backfill() {
    crate::backfill::register(CREATED_AT_BACKFILL, |pool| async move {
        fill_created_at_batch(&pool).await
    });
}

/// One bounded, idempotent batch: copies `at` into `created_at` for up to [`BATCH`] rows that have
/// none and were not answered (an answer overwrote `at`, so those keep NULL). Returns how many it
/// filled; 0 means done.
pub async fn fill_created_at_batch(pool: &SqlitePool) -> Result<u64, sqlx::Error> {
    let mut tx = crate::storage::begin_write(pool).await?;
    let done = sqlx::query(
        "UPDATE decisions SET created_at = at WHERE rowid IN (
             SELECT rowid FROM decisions
             WHERE created_at IS NULL AND status <> 'answered' ORDER BY rowid LIMIT ?)",
    )
    .bind(BATCH)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(done.rows_affected())
}

#[cfg(test)]
mod tests {
    use super::*;

    const AT: &str = "2026-01-01T00:00:00+00:00";

    async fn created_at(pool: &SqlitePool, id: &str) -> Option<String> {
        sqlx::query_scalar("SELECT created_at FROM decisions WHERE id = ?")
            .bind(id)
            .fetch_one(pool)
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn fill_covers_unanswered_rows_only_and_is_idempotent() {
        let pool = crate::testdb::fresh_pool().await;
        for (id, status) in [("d-o", "open"), ("d-b", "obsolete"), ("d-a", "answered")] {
            sqlx::query(
                "INSERT INTO decisions (id, question, origin, at, status) VALUES (?, 'q', 'agent', ?, ?)",
            )
            .bind(id)
            .bind(AT)
            .bind(status)
            .execute(&pool)
            .await
            .unwrap();
        }
        sqlx::query("UPDATE decisions SET created_at = NULL")
            .execute(&pool)
            .await
            .unwrap();
        assert_eq!(fill_created_at_batch(&pool).await.unwrap(), 2);
        assert_eq!(fill_created_at_batch(&pool).await.unwrap(), 0);
        assert_eq!(created_at(&pool, "d-o").await.as_deref(), Some(AT));
        assert_eq!(created_at(&pool, "d-b").await.as_deref(), Some(AT));
        assert_eq!(created_at(&pool, "d-a").await, None);
    }
}
