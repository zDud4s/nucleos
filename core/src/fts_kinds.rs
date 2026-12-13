//! G7: the contentless `run_events_fts` index (migration 0402) and its background fill.
//!
//! The index no longer holds the payload: it holds the terms of a bounded searchable text
//! ([`search_text_sql`]) so its size follows what a person can search, not the size of the stdout.
//! New events are indexed by the migration's triggers; this module fills the index for the events
//! recorded before it, then drops the old external-content index (`run_events_fts_old`). A
//! background backfill, never a migration.

use std::sync::Arc;
use std::sync::atomic::{AtomicI64, Ordering};

use sqlx::SqlitePool;

/// Name of the backfill's done marker.
pub const BACKFILL_NAME: &str = "fts_search_text_fill";

/// Rows handled per batch.
const BATCH: i64 = 500;

/// Longest text one JSON string value contributes, and longest text one event contributes.
const VALUE_CAP: u32 = 1000;
const TEXT_CAP: u32 = 4000;

/// Registers the fill with the background backfill runner.
pub fn register() {
    let cursor = Arc::new(AtomicI64::new(0));
    crate::backfill::register(BACKFILL_NAME, move |pool| {
        let cursor = Arc::clone(&cursor);
        async move { fill_batch(&pool, &cursor).await }
    });
}

/// The SQL expression that turns the payload column `col` into its searchable text. Must stay equal
/// to the one in the triggers of migration 0402 (a test pins the two against each other).
pub fn search_text_sql(col: &str) -> String {
    format!(
        "CASE WHEN json_valid({col}) THEN substr(COALESCE((SELECT group_concat(substr(t.value, 1, {VALUE_CAP}), ' ') \
         FROM json_tree({col}) t WHERE t.type = 'text' AND COALESCE(t.key, '') NOT IN \
         ('signature', 'data', 'id', 'tool_use_id', 'uuid', 'session_id')), ''), 1, {TEXT_CAP}) \
         ELSE substr({col}, 1, {TEXT_CAP}) END"
    )
}

/// One bounded, idempotent batch: indexes up to [`BATCH`] events (kinds a search uses) that the new
/// index does not hold yet, walking ids upward from `cursor`. Returns how many it indexed; `0` =
/// done, and at that point the old index is dropped.
pub async fn fill_batch(pool: &SqlitePool, cursor: &AtomicI64) -> Result<u64, sqlx::Error> {
    let mut tx = crate::storage::begin_write(pool).await?;
    let ids: Vec<i64> = sqlx::query_scalar(
        "SELECT e.id FROM run_events e
         WHERE e.id > ? AND e.kind NOT IN ('system', 'stream_event', 'rate_limit_event')
           AND NOT EXISTS (SELECT 1 FROM run_events_fts_docsize d WHERE d.id = e.id)
         ORDER BY e.id LIMIT ?",
    )
    .bind(cursor.load(Ordering::Relaxed))
    .bind(BATCH)
    .fetch_all(&mut *tx)
    .await?;
    let (Some(&first), Some(&last)) = (ids.first(), ids.last()) else {
        sqlx::query("DROP TABLE IF EXISTS run_events_fts_old")
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        return Ok(0);
    };
    let sql = format!(
        "INSERT INTO run_events_fts (rowid, payload)
         SELECT e.id, {} FROM run_events e
         WHERE e.id BETWEEN ? AND ? AND e.kind NOT IN ('system', 'stream_event', 'rate_limit_event')
           AND NOT EXISTS (SELECT 1 FROM run_events_fts_docsize d WHERE d.id = e.id)",
        search_text_sql("e.payload")
    );
    // Audited: `sql` interpolates only `search_text_sql`, a constant expression over a fixed column.
    sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(first)
        .bind(last)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    cursor.store(last, Ordering::Relaxed);
    Ok(ids.len() as u64)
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

    fn assistant(text: &str) -> String {
        serde_json::json!({"type": "assistant", "message": {"content": [{"type": "text", "text": text}]}})
            .to_string()
    }

    #[tokio::test]
    async fn an_unused_kind_is_not_indexed_and_a_used_one_is() {
        let pool = crate::testdb::fresh_pool().await;
        let r = run(&pool).await;
        event(&pool, r, 0, "stream_event", "zebrafish delta").await;
        event(&pool, r, 1, "system", "zebrafish init").await;
        event(&pool, r, 2, "assistant", &assistant("narwhal said this")).await;
        assert_eq!(hits(&pool, "zebrafish").await, 0);
        assert_eq!(hits(&pool, "narwhal").await, 1);
    }

    #[tokio::test]
    async fn the_index_holds_text_values_not_keys_ids_or_a_tail_past_the_cap() {
        let pool = crate::testdb::fresh_pool().await;
        let r = run(&pool).await;
        let long = format!("{} lateword", "filler ".repeat(1000));
        let payload = serde_json::json!({
            "type": "assistant", "uuid": "uuidzzz",
            "message": {"content": [{"type": "text", "text": "narwhal"}, {"type": "thinking", "signature": "sigqqq", "thinking": long}]}
        })
        .to_string();
        event(&pool, r, 0, "assistant", &payload).await;
        assert_eq!(hits(&pool, "narwhal").await, 1);
        assert_eq!(hits(&pool, "filler").await, 1);
        assert_eq!(hits(&pool, "lateword").await, 0, "bounded text");
        assert_eq!(hits(&pool, "uuid").await, 0, "keys are not indexed");
        assert_eq!(hits(&pool, "uuidzzz").await, 0);
        assert_eq!(hits(&pool, "sigqqq").await, 0);
        // A payload that is not JSON is indexed by its head.
        event(&pool, r, 1, "unknown", "plain walrus line").await;
        assert_eq!(hits(&pool, "walrus").await, 1);
    }

    #[tokio::test]
    async fn delete_and_update_keep_the_index_in_step() {
        let pool = crate::testdb::fresh_pool().await;
        let r = run(&pool).await;
        let a = event(&pool, r, 0, "assistant", &assistant("narwhal")).await;
        event(&pool, r, 1, "system", "zebrafish init").await;
        sqlx::query("DELETE FROM run_events WHERE kind = 'system'")
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query("UPDATE run_events SET payload = ? WHERE id = ?")
            .bind(assistant("axolotl"))
            .bind(a)
            .execute(&pool)
            .await
            .unwrap();
        assert_eq!(hits(&pool, "narwhal").await, 0);
        assert_eq!(hits(&pool, "axolotl").await, 1);
        sqlx::query("DELETE FROM run_events WHERE id = ?")
            .bind(a)
            .execute(&pool)
            .await
            .unwrap();
        assert_eq!(hits(&pool, "axolotl").await, 0);
    }

    #[tokio::test]
    async fn the_fill_matches_the_triggers_and_drops_the_old_index() {
        let pool = crate::testdb::fresh_pool().await;
        let r = run(&pool).await;
        let payload = assistant("narwhal and more");
        event(&pool, r, 0, "assistant", &payload).await;
        event(&pool, r, 1, "stream_event", "zebrafish delta").await;
        // Simulate events recorded before 0402: not in the new index.
        sqlx::query("INSERT INTO run_events_fts (run_events_fts) VALUES ('delete-all')")
            .execute(&pool)
            .await
            .unwrap();
        assert_eq!(hits(&pool, "narwhal").await, 0);
        let cursor = AtomicI64::new(0);
        assert_eq!(fill_batch(&pool, &cursor).await.unwrap(), 1);
        assert_eq!(hits(&pool, "narwhal").await, 1);
        assert_eq!(hits(&pool, "zebrafish").await, 0);
        // Done: nothing left, the old index goes, and it is idempotent.
        assert_eq!(fill_batch(&pool, &cursor).await.unwrap(), 0);
        let old: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM sqlite_master WHERE name = 'run_events_fts_old'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(old, 0);
        assert_eq!(fill_batch(&pool, &AtomicI64::new(0)).await.unwrap(), 0);
        assert_eq!(hits(&pool, "narwhal").await, 1);
    }
}
