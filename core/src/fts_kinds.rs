//! Purge of the `run_events_fts` entries of kinds no search uses (migration 0365 stops indexing
//! them; this removes what was indexed before). A background backfill, never a migration.

use sqlx::SqlitePool;

/// Name of the backfill's done marker.
pub const BACKFILL_NAME: &str = "fts_kinds_purge";

/// Rows handled per batch.
const BATCH: i64 = 500;

/// Registers the purge with the background backfill runner.
pub fn register() {
    crate::backfill::register(
        BACKFILL_NAME,
        |pool| async move { purge_batch(&pool).await },
    );
}

/// One bounded, idempotent batch: removes from the index up to [`BATCH`] events of an unindexed
/// kind that the index still holds (found through the fts5 docsize table, so a row is never
/// 'delete'd twice, which would corrupt the index). Returns how many it removed; `0` = done.
pub async fn purge_batch(pool: &SqlitePool) -> Result<u64, sqlx::Error> {
    let mut tx = crate::storage::begin_write(pool).await?;
    let rows: Vec<(i64, String)> = sqlx::query_as(
        "SELECT e.id, e.payload FROM run_events e
         WHERE e.kind IN ('system', 'stream_event', 'rate_limit_event')
           AND EXISTS (SELECT 1 FROM run_events_fts_docsize d WHERE d.id = e.id)
         LIMIT ?",
    )
    .bind(BATCH)
    .fetch_all(&mut *tx)
    .await?;
    for (id, payload) in &rows {
        sqlx::query(
            "INSERT INTO run_events_fts (run_events_fts, rowid, payload) VALUES ('delete', ?, ?)",
        )
        .bind(id)
        .bind(payload)
        .execute(&mut *tx)
        .await?;
    }
    tx.commit().await?;
    Ok(rows.len() as u64)
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn event(pool: &SqlitePool, run: i64, seq: i64, kind: &str, payload: &str) -> i64 {
        sqlx::query_scalar(
            "INSERT INTO run_events (run_id, seq, kind, payload, created_at)
             VALUES (?, ?, ?, ?, '2026-01-01T00:00:00+00:00') RETURNING id",
        )
        .bind(run)
        .bind(seq)
        .bind(kind)
        .bind(payload)
        .fetch_one(pool)
        .await
        .unwrap()
    }

    async fn hits(pool: &SqlitePool, term: &str) -> i64 {
        sqlx::query_scalar("SELECT COUNT(*) FROM run_events_fts WHERE run_events_fts MATCH ?")
            .bind(term)
            .fetch_one(pool)
            .await
            .unwrap()
    }

    async fn run(pool: &SqlitePool) -> i64 {
        sqlx::query_scalar(
            "INSERT INTO runs (project_id, cwd, prompt, status, created_at)
             VALUES ('p', '/tmp', 'x', 'completed', '2026-01-01T00:00:00+00:00') RETURNING id",
        )
        .fetch_one(pool)
        .await
        .unwrap()
    }

    #[tokio::test]
    async fn an_unused_kind_is_not_indexed_and_a_used_one_is() {
        let pool = crate::testdb::fresh_pool().await;
        let r = run(&pool).await;
        event(&pool, r, 0, "stream_event", "zebrafish delta").await;
        event(&pool, r, 1, "system", "zebrafish init").await;
        event(&pool, r, 2, "assistant", "narwhal said this").await;
        assert_eq!(hits(&pool, "zebrafish").await, 0);
        assert_eq!(hits(&pool, "narwhal").await, 1);
    }

    #[tokio::test]
    async fn deleting_an_unindexed_event_leaves_the_index_sound() {
        let pool = crate::testdb::fresh_pool().await;
        let r = run(&pool).await;
        event(&pool, r, 0, "system", "zebrafish init").await;
        event(&pool, r, 1, "assistant", "narwhal said this").await;
        sqlx::query("DELETE FROM run_events WHERE kind = 'system'")
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query("INSERT INTO run_events_fts (run_events_fts) VALUES ('integrity-check')")
            .execute(&pool)
            .await
            .unwrap();
        assert_eq!(hits(&pool, "narwhal").await, 1);
    }

    #[tokio::test]
    async fn the_purge_removes_old_entries_in_batches_and_is_idempotent() {
        let pool = crate::testdb::fresh_pool().await;
        let r = run(&pool).await;
        let keep = event(&pool, r, 0, "assistant", "narwhal said this").await;
        // Simulate rows indexed before 0365: put them in the index by hand.
        for i in 1..=3 {
            let id = event(&pool, r, i, "stream_event", "zebrafish old").await;
            sqlx::query("INSERT INTO run_events_fts (rowid, payload) VALUES (?, 'zebrafish old')")
                .bind(id)
                .execute(&pool)
                .await
                .unwrap();
        }
        assert_eq!(hits(&pool, "zebrafish").await, 3);
        let mut total = 0;
        loop {
            let n = purge_batch(&pool).await.unwrap();
            if n == 0 {
                break;
            }
            total += n;
        }
        assert_eq!(total, 3);
        assert_eq!(hits(&pool, "zebrafish").await, 0);
        assert_eq!(hits(&pool, "narwhal").await, 1);
        assert_eq!(purge_batch(&pool).await.unwrap(), 0);
        let _ = keep;
        sqlx::query("INSERT INTO run_events_fts (run_events_fts) VALUES ('integrity-check')")
            .execute(&pool)
            .await
            .unwrap();
    }
}
