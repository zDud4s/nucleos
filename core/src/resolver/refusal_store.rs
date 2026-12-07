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

/// Whether the pair was refused, by this process or an earlier one. A store that cannot be read says
/// no: the pair is judged again, and `announce_once` and the queue's own checks keep that harmless.
pub(super) async fn is_refused(pool: &SqlitePool, request_id: i64, head: &str) -> bool {
    match backoff_store::get(pool, KIND_RESOLVER, &key(request_id, head)).await {
        Ok(state) => state.is_some_and(|s| s.backing_off(Utc::now())),
        Err(error) => {
            tracing::warn!(%error, request_id, "resolver: cannot read a refusal");
            false
        }
    }
}

/// Records the refusal and says whether the pair was new.
pub(super) async fn mark_refused(pool: &SqlitePool, request_id: i64, head: &str) -> bool {
    let already = is_refused(pool, request_id, head).await;
    if let Err(error) = backoff_store::record_failure(
        pool,
        KIND_RESOLVER,
        &key(request_id, head),
        1,
        Utc::now() + REFUSED_FOR,
    )
    .await
    {
        tracing::warn!(%error, request_id, "resolver: cannot record a refusal");
    }
    !already
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_pair_is_new_once_and_a_new_head_is_a_new_pair() {
        let pool = crate::testdb::fresh_pool().await;
        assert!(!is_refused(&pool, 7, "abc").await);
        assert!(mark_refused(&pool, 7, "abc").await);
        assert!(
            !mark_refused(&pool, 7, "abc").await,
            "not new the second time"
        );
        assert!(is_refused(&pool, 7, "abc").await);
        assert!(!is_refused(&pool, 7, "def").await, "another head");
        assert!(!is_refused(&pool, 8, "abc").await, "another request");
    }

    /// A restart is a new handle on the same database: the refusal and its time are still there.
    #[tokio::test]
    async fn a_refusal_survives_a_restart() {
        let pool = crate::testdb::fresh_shared_pool().await;
        assert!(mark_refused(&pool, 7, "abc").await);
        assert!(mark_refused(&pool, 7, "").await);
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

        assert!(is_refused(&reopened, 7, "abc").await);
        assert!(is_refused(&reopened, 7, "").await);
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
            !mark_refused(&reopened, 7, "abc").await,
            "not new after the restart"
        );
        reopened.close().await;
    }
}
