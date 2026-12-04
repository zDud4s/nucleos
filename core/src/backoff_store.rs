//! Durable backoff state, generic over what is backing off.
//!
//! A backoff that lives in memory is lost on every daemon restart, so a failing thing is retried at
//! once after a boot. This module keeps the streak in `backoff_state` (migration 0334), one row per
//! `(kind, key)`. It owns that table's SQL and nothing else: the delay math stays with each caller,
//! which computes `attempts` and `next_allowed_at` and records them.
//!
//! Kinds in use: [`KIND_SPEC_BACKLOG`] (key: project id), [`KIND_RESOLVER`] (key:
//! `<request_id>/<head>`, a refused resolution), [`KIND_FIX`] (key: `<project_id>/<fix_branch>`),
//! [`KIND_SPEC_RESUME`] (key: spec id, a tree that would not resume).
//!
//! API (kept small and stable):
//! - [`get`]: the row for `(kind, key)`, if any.
//! - [`record_failure`]: upsert `attempts` and `next_allowed_at` (wall-clock, UTC).
//! - [`clear`]: delete the row (a success, or a streak given up).
//! - [`BackoffState::backing_off`]: whether `now` is still before `next_allowed_at`.
//!
//! The streak after one more failure is `get(..).map_or(0, |s| s.attempts) + 1`.

use chrono::{DateTime, Utc};
use sqlx::SqlitePool;

pub const KIND_SPEC_BACKLOG: &str = "spec_backlog";
pub const KIND_RESOLVER: &str = "resolver";
pub const KIND_FIX: &str = "fix";
pub const KIND_SPEC_RESUME: &str = "spec_resume";

/// One stored backoff: the failure streak and the first instant a retry is allowed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BackoffState {
    pub attempts: u32,
    pub next_allowed_at: DateTime<Utc>,
}

impl BackoffState {
    /// True while `now` is before `next_allowed_at`.
    pub fn backing_off(&self, now: DateTime<Utc>) -> bool {
        now < self.next_allowed_at
    }
}

/// The stored backoff for `(kind, key)`, or None when it is not backing off.
pub async fn get(pool: &SqlitePool, kind: &str, key: &str) -> sqlx::Result<Option<BackoffState>> {
    let row: Option<(i64, String)> = sqlx::query_as(
        "SELECT attempts, next_allowed_at FROM backoff_state WHERE kind = ?1 AND key = ?2",
    )
    .bind(kind)
    .bind(key)
    .fetch_optional(pool)
    .await?;
    row.map(|(attempts, at)| {
        let next_allowed_at = DateTime::parse_from_rfc3339(&at)
            .map_err(|e| sqlx::Error::Decode(Box::new(e)))?
            .with_timezone(&Utc);
        Ok(BackoffState {
            attempts: u32::try_from(attempts.max(0)).unwrap_or(u32::MAX),
            next_allowed_at,
        })
    })
    .transpose()
}

/// Upserts the backoff for `(kind, key)`.
pub async fn record_failure(
    pool: &SqlitePool,
    kind: &str,
    key: &str,
    attempts: u32,
    next_allowed_at: DateTime<Utc>,
) -> sqlx::Result<()> {
    sqlx::query(
        "INSERT INTO backoff_state (kind, key, attempts, next_allowed_at) \
         VALUES (?1, ?2, ?3, ?4) \
         ON CONFLICT (kind, key) DO UPDATE SET \
         attempts = excluded.attempts, next_allowed_at = excluded.next_allowed_at",
    )
    .bind(kind)
    .bind(key)
    .bind(i64::from(attempts))
    .bind(next_allowed_at.to_rfc3339())
    .execute(pool)
    .await?;
    Ok(())
}

/// Removes the backoff for `(kind, key)`; absent is not an error.
pub async fn clear(pool: &SqlitePool, kind: &str, key: &str) -> sqlx::Result<()> {
    sqlx::query("DELETE FROM backoff_state WHERE kind = ?1 AND key = ?2")
        .bind(kind)
        .bind(key)
        .execute(pool)
        .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Duration;

    #[tokio::test]
    async fn a_backoff_survives_a_restart_and_clear_removes_it() {
        let pool = crate::testdb::fresh_shared_pool().await;
        let at = Utc::now() + Duration::minutes(5);
        record_failure(&pool, KIND_FIX, "k", 3, at).await.unwrap();

        // A new handle on the same database file: the daemon after a restart.
        let file: String =
            sqlx::query_scalar("SELECT file FROM pragma_database_list WHERE name = 'main'")
                .fetch_one(&pool)
                .await
                .unwrap();
        let reopened = SqlitePool::connect(&format!("sqlite://{file}"))
            .await
            .unwrap();

        let state = get(&reopened, KIND_FIX, "k").await.unwrap().unwrap();
        assert_eq!(state.attempts, 3);
        assert_eq!(state.next_allowed_at, at);
        assert!(state.backing_off(Utc::now()));
        assert!(!state.backing_off(at + Duration::seconds(1)));

        clear(&reopened, KIND_FIX, "k").await.unwrap();
        assert!(get(&reopened, KIND_FIX, "k").await.unwrap().is_none());
        reopened.close().await;
    }

    #[tokio::test]
    async fn record_upserts_and_kinds_do_not_collide() {
        let pool = crate::testdb::fresh_pool().await;
        let at = Utc::now();
        record_failure(&pool, KIND_RESOLVER, "k", 1, at)
            .await
            .unwrap();
        record_failure(&pool, KIND_FIX, "k", 7, at).await.unwrap();
        record_failure(&pool, KIND_RESOLVER, "k", 2, at)
            .await
            .unwrap();

        let resolver = get(&pool, KIND_RESOLVER, "k").await.unwrap().unwrap();
        assert_eq!(resolver.attempts, 2);
        let fix = get(&pool, KIND_FIX, "k").await.unwrap().unwrap();
        assert_eq!(fix.attempts, 7);
        assert!(get(&pool, KIND_SPEC_BACKLOG, "k").await.unwrap().is_none());
        clear(&pool, KIND_SPEC_BACKLOG, "k").await.unwrap();
    }
}
