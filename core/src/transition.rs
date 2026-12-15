//! The single log of state changes (diagramas vivos §4.1): `record` appends one row to
//! `state_transitions`, `list_since` reads what came after a `seq`.
//!
//! `record` takes any executor, so a CAS site calls it on the same transaction as its `UPDATE`:
//! the row exists if and only if the change committed. The wake bump fires on write, before a
//! surrounding transaction commits; a reader that wakes early finds nothing and the next bump (or
//! its own fallback) catches up, which is late, never lost.

use nucleos_base::wake::{self, Topic};

#[derive(Debug, Clone, PartialEq, Eq, sqlx::FromRow)]
pub struct Transition {
    pub seq: i64,
    pub at: String,
    pub entity_kind: String,
    pub entity_id: String,
    pub from_state: Option<String>,
    pub to_state: String,
    pub cause: String,
    pub run_id: Option<i64>,
}

/// Appends one transition and returns its `seq`. `from` is `None` for an entity's first state.
pub async fn record<'e, E: sqlx::SqliteExecutor<'e>>(
    executor: E,
    entity_kind: &str,
    id: impl std::fmt::Display,
    from: Option<&str>,
    to: &str,
    cause: &str,
    run_id: Option<i64>,
) -> sqlx::Result<i64> {
    let seq: i64 = sqlx::query_scalar(
        "INSERT INTO state_transitions (at, entity_kind, entity_id, from_state, to_state, cause, run_id)
         VALUES (?, ?, ?, ?, ?, ?, ?) RETURNING seq",
    )
    .bind(chrono::Utc::now().to_rfc3339())
    .bind(entity_kind)
    .bind(id.to_string())
    .bind(from)
    .bind(to)
    .bind(cause)
    .bind(run_id)
    .fetch_one(executor)
    .await?;
    wake::bump(Topic::Transitions);
    Ok(seq)
}

/// Up to `limit` transitions with `seq` greater than `after`, oldest first.
pub async fn list_since<'e, E: sqlx::SqliteExecutor<'e>>(
    executor: E,
    after: i64,
    limit: i64,
) -> sqlx::Result<Vec<Transition>> {
    sqlx::query_as(
        "SELECT seq, at, entity_kind, entity_id, from_state, to_state, cause, run_id
           FROM state_transitions WHERE seq > ? ORDER BY seq LIMIT ?",
    )
    .bind(after)
    .bind(limit)
    .fetch_all(executor)
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn pool() -> sqlx::SqlitePool {
        crate::testdb::fresh_pool().await
    }

    #[tokio::test]
    async fn record_assigns_increasing_seq_and_list_since_pages() {
        let pool = pool().await;
        let a = record(&pool, "vcs_request", 7, None, "queued", "admit", None)
            .await
            .unwrap();
        let b = record(
            &pool,
            "vcs_request",
            7,
            Some("queued"),
            "running",
            "claim",
            Some(3),
        )
        .await
        .unwrap();
        assert!(b > a);
        let all = list_since(&pool, 0, 10).await.unwrap();
        assert_eq!(all.len(), 2);
        assert_eq!(all[0].entity_id, "7");
        assert_eq!(all[0].from_state, None);
        assert_eq!(all[1].from_state.as_deref(), Some("queued"));
        assert_eq!(all[1].run_id, Some(3));
        let after = list_since(&pool, a, 10).await.unwrap();
        assert_eq!(after.len(), 1);
        assert_eq!(after[0].seq, b);
        assert_eq!(list_since(&pool, 0, 1).await.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn a_rolled_back_transaction_leaves_no_row() {
        let pool = pool().await;
        let mut tx = crate::storage::begin_write(&pool).await.unwrap();
        record(
            &mut *tx,
            "run",
            1,
            Some("running"),
            "awaiting_approval",
            "x",
            None,
        )
        .await
        .unwrap();
        drop(tx);
        assert!(list_since(&pool, 0, 10).await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn record_wakes_the_transitions_topic() {
        let pool = pool().await;
        let rx = wake::subscribe(Topic::Transitions);
        record(&pool, "run", 1, None, "running", "start", None)
            .await
            .unwrap();
        assert!(rx.has_changed().unwrap());
    }
}
