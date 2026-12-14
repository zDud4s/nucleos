//! The (request, head) pairs the resolver refused, kept in the durable backoff store (kind
//! `resolver`, key `<request_id>/<head>`) so a restart does not forget them.
//!
//! A refusal has no retry delay: a pair is refused for good, and a new head (the agent resumed and
//! committed again) is a new key. It is stored as one failed attempt whose `next_allowed_at` is far
//! enough away to read as "never" until `clear`ed. The empty head is the key of "its run ended with
//! nothing the queue could land".

use chrono::{Duration, Utc};
use sqlx::SqlitePool;

use crate::backoff_store::{self, KIND_RESOLVER};

/// How long a refusal holds: long enough to be for good.
const REFUSED_FOR: Duration = Duration::days(365 * 100);

fn key(request_id: i64, head: &str) -> String {
    format!("{request_id}/{head}")
}

/// The pairs this process knows are refused, so a repeated read or write never reaches the database.
/// A refusal holds for 100 years and nothing clears one, so a remembered pair never goes stale.
#[derive(Default)]
pub(super) struct RefusalCache {
    refused: std::collections::HashSet<(i64, String)>,
}

impl RefusalCache {
    pub(super) fn contains(&self, request_id: i64, head: &str) -> bool {
        // Allocates only on a lookup; the sets are tiny and ticks are seconds apart.
        self.refused.contains(&(request_id, head.to_owned()))
    }

    fn remember(&mut self, request_id: i64, head: &str) {
        self.refused.insert((request_id, head.to_owned()));
    }
}

/// Whether the pair was refused, by this process or an earlier one. A store that cannot be read says
/// no: the pair is judged again, and `announce_once` and the queue's own checks keep that harmless.
/// A pair found refused is remembered, so it is read from the database once.
pub(super) async fn is_refused(
    pool: &SqlitePool,
    cache: &mut RefusalCache,
    request_id: i64,
    head: &str,
) -> bool {
    if cache.contains(request_id, head) {
        return true;
    }
    match backoff_store::get(pool, KIND_RESOLVER, &key(request_id, head)).await {
        Ok(state) => {
            let refused = state.is_some_and(|s| s.backing_off(Utc::now()));
            if refused {
                cache.remember(request_id, head);
            }
            refused
        }
        Err(error) => {
            tracing::warn!(%error, request_id, "resolver: cannot read a refusal");
            false
        }
    }
}

/// Records the refusal and says whether the pair was new, in one statement: the upsert only touches
/// a row whose refusal has lapsed, and `RETURNING` yields a row exactly when it inserted or renewed
/// one, i.e. when the pair was not already refused. A pair already in the cache costs no statement.
pub(super) async fn mark_refused(
    pool: &SqlitePool,
    cache: &mut RefusalCache,
    request_id: i64,
    head: &str,
) -> bool {
    if cache.contains(request_id, head) {
        return false;
    }
    let now = Utc::now();
    let written: sqlx::Result<Option<(i64,)>> = sqlx::query_as(
        "INSERT INTO backoff_state (kind, key, attempts, next_allowed_at) \
         VALUES (?1, ?2, 1, ?3) \
         ON CONFLICT (kind, key) DO UPDATE SET \
         attempts = excluded.attempts, next_allowed_at = excluded.next_allowed_at \
         WHERE julianday(backoff_state.next_allowed_at) <= julianday(?4) \
         RETURNING attempts",
    )
    .bind(KIND_RESOLVER)
    .bind(key(request_id, head))
    .bind((now + REFUSED_FOR).to_rfc3339())
    .bind(now.to_rfc3339())
    .fetch_optional(pool)
    .await;
    // Remembered even when the write failed, as the resolver's in-memory set always was.
    cache.remember(request_id, head);
    match written {
        Ok(row) => row.is_some(),
        Err(error) => {
            tracing::warn!(%error, request_id, "resolver: cannot record a refusal");
            true
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_pair_is_new_once_and_a_new_head_is_a_new_pair() {
        let pool = crate::testdb::fresh_pool().await;
        let mut c = RefusalCache::default();
        assert!(!is_refused(&pool, &mut c, 7, "abc").await);
        assert!(mark_refused(&pool, &mut c, 7, "abc").await);
        assert!(
            !mark_refused(&pool, &mut c, 7, "abc").await,
            "not new the second time"
        );
        assert!(is_refused(&pool, &mut c, 7, "abc").await);
        assert!(!is_refused(&pool, &mut c, 7, "def").await, "another head");
        assert!(
            !is_refused(&pool, &mut c, 8, "abc").await,
            "another request"
        );
    }

    /// Without the cache (a second process, or a restart) the upsert alone decides "new", and it
    /// leaves a standing refusal untouched.
    #[tokio::test]
    async fn the_upsert_alone_decides_new_and_keeps_a_standing_row() {
        let pool = crate::testdb::fresh_pool().await;
        assert!(mark_refused(&pool, &mut RefusalCache::default(), 7, "abc").await);
        let before = backoff_store::get(&pool, KIND_RESOLVER, "7/abc")
            .await
            .unwrap()
            .unwrap();
        assert!(!mark_refused(&pool, &mut RefusalCache::default(), 7, "abc").await);
        let after = backoff_store::get(&pool, KIND_RESOLVER, "7/abc")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(after, before);
        assert!(is_refused(&pool, &mut RefusalCache::default(), 7, "abc").await);
    }

    /// A lapsed row is not a refusal: it reads as not refused and is new again, like before.
    #[tokio::test]
    async fn a_lapsed_refusal_is_new_again() {
        let pool = crate::testdb::fresh_pool().await;
        backoff_store::record_failure(
            &pool,
            KIND_RESOLVER,
            "7/abc",
            1,
            Utc::now() - Duration::minutes(1),
        )
        .await
        .unwrap();
        assert!(!is_refused(&pool, &mut RefusalCache::default(), 7, "abc").await);
        assert!(mark_refused(&pool, &mut RefusalCache::default(), 7, "abc").await);
        assert!(is_refused(&pool, &mut RefusalCache::default(), 7, "abc").await);
    }

    /// A cached pair answers without the database: even a dropped table does not change the answer.
    #[tokio::test]
    async fn a_cached_pair_is_answered_without_the_database() {
        let pool = crate::testdb::fresh_pool().await;
        let mut c = RefusalCache::default();
        assert!(mark_refused(&pool, &mut c, 7, "abc").await);
        sqlx::query("DELETE FROM backoff_state")
            .execute(&pool)
            .await
            .unwrap();
        assert!(is_refused(&pool, &mut c, 7, "abc").await);
        assert!(!mark_refused(&pool, &mut c, 7, "abc").await);
    }

    /// A restart is a new handle on the same database: the refusal and its time are still there.
    #[tokio::test]
    async fn a_refusal_survives_a_restart() {
        let pool = crate::testdb::fresh_shared_pool().await;
        assert!(mark_refused(&pool, &mut RefusalCache::default(), 7, "abc").await);
        assert!(mark_refused(&pool, &mut RefusalCache::default(), 7, "").await);
        let before = backoff_store::get(&pool, KIND_RESOLVER, "7/abc")
            .await
            .unwrap()
            .unwrap();

        let file: String =
            sqlx::query_scalar("SELECT file FROM pragma_database_list WHERE name = 'main'")
                .fetch_one(&pool)
                .await
                .unwrap();
        let reopened = SqlitePool::connect(&format!("sqlite://{file}"))
            .await
            .unwrap();

        let mut c = RefusalCache::default();
        assert!(is_refused(&reopened, &mut c, 7, "abc").await);
        assert!(is_refused(&reopened, &mut c, 7, "").await);
        let after = backoff_store::get(&reopened, KIND_RESOLVER, "7/abc")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            after, before,
            "the same count and the same next-allowed time"
        );
        assert_eq!(after.attempts, 1);
        assert!(
            !mark_refused(&reopened, &mut RefusalCache::default(), 7, "abc").await,
            "not new after the restart"
        );
        reopened.close().await;
    }
}
