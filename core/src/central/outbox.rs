//! The node's outbox: the queue of replicated row changes waiting to be pushed to the central.
//!
//! Rows are queued by triggers (migration 0322) inside the writer's own transaction; this module
//! only reads and settles the queue. A row is identified by `(kind, source_id)` and carries a `seq`
//! that grows on every change, so an ack of an older push never deletes a newer change.

use sqlx::SqlitePool;

/// One queued change: which source row, and the change counter it had when it was read.
#[derive(Debug, Clone, PartialEq, Eq, sqlx::FromRow)]
pub struct Pending {
    pub kind: String,
    pub source_id: String,
    pub seq: i64,
}

/// The oldest queued rows, at most `max_rows`.
pub async fn next_batch(pool: &SqlitePool, max_rows: i64) -> sqlx::Result<Vec<Pending>> {
    sqlx::query_as::<_, Pending>(
        "SELECT kind, source_id, seq FROM outbox ORDER BY enqueued_at, rowid LIMIT ?",
    )
    .bind(max_rows)
    .fetch_all(pool)
    .await
}

/// Removes the rows the central accepted. A row whose `seq` moved on since it was read stays: it
/// changed again and must be pushed again. Returns how many rows were removed.
pub async fn ack(pool: &SqlitePool, acked: &[Pending]) -> sqlx::Result<u64> {
    let mut tx = pool.begin().await?;
    let mut removed = 0;
    for row in acked {
        removed += sqlx::query("DELETE FROM outbox WHERE kind = ? AND source_id = ? AND seq = ?")
            .bind(&row.kind)
            .bind(&row.source_id)
            .bind(row.seq)
            .execute(&mut *tx)
            .await?
            .rows_affected();
    }
    tx.commit().await?;
    Ok(removed)
}

/// Records a failed push of these rows: one more attempt and the error. A row that changed since it
/// was read (a newer `seq`) is left alone, its attempts having been reset by the change.
pub async fn fail(pool: &SqlitePool, rows: &[Pending], error: &str) -> sqlx::Result<()> {
    let mut tx = pool.begin().await?;
    for row in rows {
        sqlx::query(
            "UPDATE outbox SET attempts = attempts + 1, last_error = ?
             WHERE kind = ? AND source_id = ? AND seq = ?",
        )
        .bind(error)
        .bind(&row.kind)
        .bind(&row.source_id)
        .bind(row.seq)
        .execute(&mut *tx)
        .await?;
    }
    tx.commit().await?;
    Ok(())
}

/// Queues the rows that already exist, once, when the node joins: the triggers only see changes made
/// after the join. `INSERT OR IGNORE`, so a second call (or a row a trigger already queued) adds
/// nothing. Covers the four replicated tables and `quota_history`. Returns how many rows it queued.
pub async fn enqueue_history(pool: &SqlitePool) -> sqlx::Result<u64> {
    let mut tx = pool.begin().await?;
    let mut queued = 0;
    queued += sqlx::query(
        "INSERT OR IGNORE INTO outbox (kind, source_id, seq, enqueued_at)
         SELECT 'runs', CAST(id AS TEXT), 1, strftime('%Y-%m-%dT%H:%M:%fZ', 'now') FROM runs",
    )
    .execute(&mut *tx)
    .await?
    .rows_affected();
    queued += sqlx::query(
        "INSERT OR IGNORE INTO outbox (kind, source_id, seq, enqueued_at)
         SELECT 'devtime_sessions', session_id, 1, strftime('%Y-%m-%dT%H:%M:%fZ', 'now')
         FROM devtime_sessions",
    )
    .execute(&mut *tx)
    .await?
    .rows_affected();
    queued += sqlx::query(
        "INSERT OR IGNORE INTO outbox (kind, source_id, seq, enqueued_at)
         SELECT 'quota_readings', provider || '|' || window_name, 1,
                strftime('%Y-%m-%dT%H:%M:%fZ', 'now')
         FROM quota_readings",
    )
    .execute(&mut *tx)
    .await?
    .rows_affected();
    queued += sqlx::query(
        "INSERT OR IGNORE INTO outbox (kind, source_id, seq, enqueued_at)
         SELECT 'workflow_records', CAST(id AS TEXT), 1, strftime('%Y-%m-%dT%H:%M:%fZ', 'now')
         FROM workflow_records",
    )
    .execute(&mut *tx)
    .await?
    .rows_affected();
    queued += sqlx::query(
        "INSERT OR IGNORE INTO outbox (kind, source_id, seq, enqueued_at)
         SELECT 'quota_history', provider || '|' || window_name || '|' || recorded_at, 1,
                strftime('%Y-%m-%dT%H:%M:%fZ', 'now')
         FROM quota_history",
    )
    .execute(&mut *tx)
    .await?
    .rows_affected();
    tx.commit().await?;
    Ok(queued)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::central::{meta_set, payload, LINK_KEY};

    async fn join(pool: &SqlitePool) {
        meta_set(pool, LINK_KEY, "{}").await.unwrap();
    }

    async fn insert_run(pool: &SqlitePool) -> i64 {
        sqlx::query("INSERT INTO runs (prompt, status, created_at) VALUES ('p', 'running', 't')")
            .execute(pool)
            .await
            .unwrap()
            .last_insert_rowid()
    }

    async fn outbox_count(pool: &SqlitePool) -> i64 {
        sqlx::query_scalar("SELECT COUNT(*) FROM outbox")
            .fetch_one(pool)
            .await
            .unwrap()
    }

    async fn insert_quota_reading(pool: &SqlitePool, used: f64) {
        sqlx::query(
            "INSERT INTO quota_readings
                 (provider, window_name, used_fraction, resets_at, fidelity, stale, read_at)
             VALUES ('anthropic', '5h', ?, NULL, 'official', 0, 't')
             ON CONFLICT (provider, window_name) DO UPDATE SET
                 used_fraction = excluded.used_fraction, resets_at = excluded.resets_at,
                 fidelity = excluded.fidelity, stale = excluded.stale, read_at = excluded.read_at",
        )
        .bind(used)
        .execute(pool)
        .await
        .unwrap();
    }

    async fn insert_quota_history(pool: &SqlitePool) {
        sqlx::query(
            "INSERT INTO quota_history
                 (recorded_at, provider, window_name, used_fraction, resets_at, fidelity, stale)
             VALUES ('2026-11-21T10:00:00.000Z', 'anthropic', '5h', 0.5, NULL, 'official', 0)
             ON CONFLICT (provider, window_name, recorded_at) DO UPDATE SET
                 used_fraction = excluded.used_fraction",
        )
        .execute(pool)
        .await
        .unwrap();
    }

    async fn insert_session(pool: &SqlitePool) {
        sqlx::query(
            "INSERT INTO devtime_sessions (session_id, project_id, worktree, parser_version, updated_at)
             VALUES ('s1', 'proj', 'C:/secret/wt', 1, 't')",
        )
        .execute(pool)
        .await
        .unwrap();
    }

    async fn insert_record(pool: &SqlitePool) -> i64 {
        sqlx::query(
            "INSERT INTO workflow_records (project_id, worktree, kind, task_id, created_at, payload)
             VALUES ('proj', 'C:/secret/wt', 'metric', 't1', 't', '{}')",
        )
        .execute(pool)
        .await
        .unwrap()
        .last_insert_rowid()
    }

    #[tokio::test]
    async fn nothing_is_enqueued_before_the_node_has_joined() {
        let pool = crate::testdb::fresh_pool().await;
        insert_run(&pool).await;
        insert_session(&pool).await;
        insert_quota_reading(&pool, 0.1).await;
        insert_quota_history(&pool).await;
        insert_record(&pool).await;
        assert_eq!(outbox_count(&pool).await, 0);
    }

    #[tokio::test]
    async fn a_write_after_joining_enqueues_in_the_same_transaction() {
        let pool = crate::testdb::fresh_pool().await;
        join(&pool).await;

        let mut tx = pool.begin().await.unwrap();
        sqlx::query("INSERT INTO runs (prompt, status, created_at) VALUES ('p', 'running', 't')")
            .execute(&mut *tx)
            .await
            .unwrap();
        tx.rollback().await.unwrap();
        assert_eq!(outbox_count(&pool).await, 0);

        let mut tx = pool.begin().await.unwrap();
        sqlx::query("INSERT INTO runs (prompt, status, created_at) VALUES ('p', 'running', 't')")
            .execute(&mut *tx)
            .await
            .unwrap();
        tx.commit().await.unwrap();
        assert_eq!(outbox_count(&pool).await, 1);
        let batch = next_batch(&pool, 10).await.unwrap();
        assert_eq!(batch[0].kind, "runs");
        assert_eq!(batch[0].seq, 1);
    }

    #[tokio::test]
    async fn an_update_after_the_first_push_re_enqueues_with_a_higher_seq() {
        let pool = crate::testdb::fresh_pool().await;
        join(&pool).await;
        let id = insert_run(&pool).await;

        let first = next_batch(&pool, 10).await.unwrap();
        assert_eq!(first.len(), 1);
        assert_eq!(first[0].seq, 1);

        sqlx::query("UPDATE runs SET status = 'completed' WHERE id = ?")
            .bind(id)
            .execute(&pool)
            .await
            .unwrap();

        // The ack of the push that carried seq 1 must not delete the newer change.
        assert_eq!(ack(&pool, &first).await.unwrap(), 0);
        let second = next_batch(&pool, 10).await.unwrap();
        assert_eq!(second.len(), 1);
        assert_eq!(second[0].seq, 2);
        assert_eq!(ack(&pool, &second).await.unwrap(), 1);
        assert_eq!(outbox_count(&pool).await, 0);
    }

    #[tokio::test]
    async fn the_outbox_survives_a_restart_of_the_same_db() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("nucleos.db");
        std::fs::write(&path, crate::testdb::migrated_image().await).unwrap();
        let open = || async {
            let options = sqlx::sqlite::SqliteConnectOptions::new().filename(&path);
            SqlitePool::connect_with(options).await.unwrap()
        };
        let first_pool = open().await;
        join(&first_pool).await;
        insert_run(&first_pool).await;
        first_pool.close().await;

        let second_pool = open().await;
        let batch = next_batch(&second_pool, 10).await.unwrap();
        assert_eq!(batch.len(), 1);
        assert_eq!(batch[0].kind, "runs");
        second_pool.close().await;
    }

    #[tokio::test]
    async fn streaming_columns_do_not_re_enqueue() {
        let pool = crate::testdb::fresh_pool().await;
        join(&pool).await;
        let id = insert_run(&pool).await;
        sqlx::query("UPDATE runs SET stdout = 'out', stderr = 'err', thought = 'hm' WHERE id = ?")
            .bind(id)
            .execute(&pool)
            .await
            .unwrap();
        let batch = next_batch(&pool, 10).await.unwrap();
        assert_eq!(batch.len(), 1);
        assert_eq!(batch[0].seq, 1);
    }

    #[tokio::test]
    async fn a_deleted_source_row_builds_no_payload() {
        let pool = crate::testdb::fresh_pool().await;
        join(&pool).await;
        let id = insert_run(&pool).await;
        let batch = next_batch(&pool, 10).await.unwrap();
        assert!(payload::build(&pool, &batch[0]).await.unwrap().is_some());
        sqlx::query("DELETE FROM runs WHERE id = ?")
            .bind(id)
            .execute(&pool)
            .await
            .unwrap();
        assert!(payload::build(&pool, &batch[0]).await.unwrap().is_none());
    }

    #[tokio::test]
    async fn the_run_payload_carries_every_column_the_analytics_reads() {
        let pool = crate::testdb::fresh_pool().await;
        join(&pool).await;
        let id = insert_run(&pool).await;
        let batch = next_batch(&pool, 10).await.unwrap();
        let json = payload::build(&pool, &batch[0]).await.unwrap().unwrap();
        let object = json.as_object().unwrap();
        // `analytics::sessions::RunRow`, plus `account_id` and `imported_at` (analytics::accounts).
        for key in [
            "id",
            "project_id",
            "mode",
            "session_id",
            "created_at",
            "completed_at",
            "cost_usd",
            "input_tokens",
            "cache_read_tokens",
            "cache_creation_tokens",
            "output_tokens",
            "gate_status",
            "model_watch",
            "model_requested_at",
            "account_id",
            "imported_at",
            "status",
            "model",
            "runner",
        ] {
            assert!(object.contains_key(key), "run payload lacks {key}");
        }
        assert_eq!(json["id"], id);
        assert_eq!(json["mode"], "real");
    }

    #[tokio::test]
    async fn a_quota_history_point_is_enqueued_once_and_never_re_enqueued() {
        let pool = crate::testdb::fresh_pool().await;
        join(&pool).await;
        insert_quota_history(&pool).await;
        // `quota::record` upserts history on its unique key: that is an UPDATE, not a new point.
        insert_quota_history(&pool).await;
        sqlx::query("UPDATE quota_history SET used_fraction = 0.9")
            .execute(&pool)
            .await
            .unwrap();
        let batch = next_batch(&pool, 10).await.unwrap();
        assert_eq!(batch.len(), 1);
        assert_eq!(batch[0].kind, "quota_history");
        assert_eq!(batch[0].source_id, "anthropic|5h|2026-11-21T10:00:00.000Z");
        assert_eq!(batch[0].seq, 1);
        let json = payload::build(&pool, &batch[0]).await.unwrap().unwrap();
        assert_eq!(json["used_fraction"], 0.9);
    }

    #[tokio::test]
    async fn a_quota_reading_update_re_enqueues() {
        let pool = crate::testdb::fresh_pool().await;
        join(&pool).await;
        insert_quota_reading(&pool, 0.1).await;
        let first = next_batch(&pool, 10).await.unwrap();
        assert_eq!(first[0].source_id, "anthropic|5h");
        assert_eq!(first[0].seq, 1);
        // The way `quota::record` writes the next reading: an upsert on the same window.
        insert_quota_reading(&pool, 0.4).await;
        let second = next_batch(&pool, 10).await.unwrap();
        assert_eq!(second.len(), 1);
        assert_eq!(second[0].seq, 2);
    }

    #[tokio::test]
    async fn payload_never_carries_a_local_path() {
        let pool = crate::testdb::fresh_pool().await;
        join(&pool).await;
        sqlx::query(
            "INSERT INTO runs (prompt, status, created_at, cwd) \
             VALUES ('secret prompt', 'running', 't', 'C:/secret/cwd')",
        )
        .execute(&pool)
        .await
        .unwrap();
        insert_session(&pool).await;
        insert_record(&pool).await;
        let batch = next_batch(&pool, 10).await.unwrap();
        assert_eq!(batch.len(), 3);
        for pending in &batch {
            let json = payload::build(&pool, pending).await.unwrap().unwrap();
            let object = json.as_object().unwrap();
            for key in ["cwd", "worktree", "prompt", "stdout", "stderr", "thought"] {
                assert!(!object.contains_key(key), "{} payload has {key}", pending.kind);
            }
            assert!(!json.to_string().contains("C:/secret"), "{} leaks a path", pending.kind);
        }
    }

    #[tokio::test]
    async fn history_is_enqueued_once() {
        let pool = crate::testdb::fresh_pool().await;
        insert_run(&pool).await;
        insert_session(&pool).await;
        insert_quota_reading(&pool, 0.1).await;
        insert_quota_history(&pool).await;
        insert_record(&pool).await;
        assert_eq!(outbox_count(&pool).await, 0);

        join(&pool).await;
        assert_eq!(enqueue_history(&pool).await.unwrap(), 5);
        assert_eq!(enqueue_history(&pool).await.unwrap(), 0);
        assert_eq!(outbox_count(&pool).await, 5);
        let kinds: Vec<String> = sqlx::query_scalar("SELECT kind FROM outbox ORDER BY kind")
            .fetch_all(&pool)
            .await
            .unwrap();
        assert_eq!(
            kinds,
            [
                "devtime_sessions",
                "quota_history",
                "quota_readings",
                "runs",
                "workflow_records"
            ]
        );
    }

    #[tokio::test]
    async fn a_span_across_midnight_splits_into_two_day_rows() {
        let pool = crate::testdb::fresh_pool().await;
        join(&pool).await;
        insert_session(&pool).await;
        sqlx::query(
            "INSERT INTO devtime_spans (session_id, lane, kind, started_at, ended_at, confidence,
                                        parser_version)
             VALUES ('s1', 'main', 'tool', '2026-11-20T23:30:00.000Z', '2026-11-21T00:30:00.000Z',
                     'exact', 1)",
        )
        .execute(&pool)
        .await
        .unwrap();
        let batch = next_batch(&pool, 10).await.unwrap();
        let pending = batch.iter().find(|p| p.kind == "devtime_sessions").unwrap();
        let value = payload::build(&pool, pending).await.unwrap().unwrap();
        let mut spans: Vec<(String, i64)> = value["day_rows"]["spans"]
            .as_array()
            .unwrap()
            .iter()
            .map(|row| {
                (
                    row["day"].as_str().unwrap().to_owned(),
                    row["ms"].as_i64().unwrap(),
                )
            })
            .collect();
        spans.sort();
        assert_eq!(
            spans,
            [
                ("2026-11-20".to_owned(), 1_800_000),
                ("2026-11-21".to_owned(), 1_800_000)
            ]
        );
    }

    #[tokio::test]
    async fn message_day_rows_carry_the_same_bucket_as_the_local_read() {
        let pool = crate::testdb::fresh_pool().await;
        join(&pool).await;
        insert_session(&pool).await;
        for (id, prompt) in [("m1", 500_i64), ("m2", 600), ("m3", 1000), ("m4", 1500)] {
            sqlx::query(
                "INSERT INTO devtime_messages (session_id, lane, message_id, first_at, last_at,
                     model, input_tokens, cache_read_tokens, cache_creation_tokens, output_tokens,
                     parser_version)
                 VALUES ('s1', 'main', ?, '2026-11-21T10:00:00.000Z', '2026-11-21T10:00:00.000Z',
                         'm', ?, 0, 0, 7, 1)",
            )
            .bind(id)
            .bind(prompt)
            .execute(&pool)
            .await
            .unwrap();
        }
        let batch = next_batch(&pool, 10).await.unwrap();
        let pending = batch.iter().find(|p| p.kind == "devtime_sessions").unwrap();
        let value = payload::build(&pool, pending).await.unwrap().unwrap();
        let threshold = 1000_i64;
        let mut sent: std::collections::BTreeMap<(String, i64), (i64, i64, i64)> =
            Default::default();
        for row in value["day_rows"]["messages"].as_array().unwrap() {
            let bucket = i64::from(row["prompt"].as_i64().unwrap() >= threshold);
            let entry = sent
                .entry((row["day"].as_str().unwrap().to_owned(), bucket))
                .or_default();
            entry.0 += row["input"].as_i64().unwrap();
            entry.1 += row["output"].as_i64().unwrap();
            entry.2 += row["messages"].as_i64().unwrap();
        }
        let local: std::collections::BTreeMap<(String, i64), (i64, i64, i64)> =
            crate::devtime::store::message_day_rows(
                &pool,
                None,
                "2026-11-21T00:00:00.000Z",
                "2026-11-22T00:00:00.000Z",
                &[threshold as u64],
            )
            .await
            .unwrap()
            .into_iter()
            .map(|row| ((row.day, row.bucket), (row.input, row.output, row.messages)))
            .collect();
        assert_eq!(local.len(), 2);
        assert_eq!(sent, local);
    }

    #[tokio::test]
    async fn fail_counts_the_attempt_and_a_change_resets_it() {
        let pool = crate::testdb::fresh_pool().await;
        join(&pool).await;
        let id = insert_run(&pool).await;
        let batch = next_batch(&pool, 10).await.unwrap();
        fail(&pool, &batch, "boom").await.unwrap();
        let (attempts, error): (i64, Option<String>) =
            sqlx::query_as("SELECT attempts, last_error FROM outbox")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!((attempts, error.as_deref()), (1, Some("boom")));
        sqlx::query("UPDATE runs SET status = 'failed' WHERE id = ?")
            .bind(id)
            .execute(&pool)
            .await
            .unwrap();
        let attempts: i64 = sqlx::query_scalar("SELECT attempts FROM outbox")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(attempts, 0);
    }
}
