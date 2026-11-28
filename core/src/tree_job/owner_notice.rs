//! Tells the owner a tree is waiting for them.
//!
//! `decisions::park*` writes the decision and a feed line of its own kind, but nothing announces
//! it through the notification path (`integrations::notify`), which is what honours the calendar
//! and what the forwarders read. The driver calls `announce_park` once per newly created decision.

use sqlx::SqlitePool;

/// Feed kind of the notice.
pub(super) const TREE_PARKED_KIND: &str = "tree_needs_owner";

/// The summary is cut to this many characters.
const SUMMARY_MAX_CHARS: usize = 300;

/// Announces that `tree_id` is waiting for the owner. Never fails: an error is logged only, as the
/// decision itself is already stored and the notice must not undo the park.
pub(super) async fn announce_park(pool: &SqlitePool, tree_id: &str, question: &str) {
    let summary = summary_of(tree_id, question);
    if let Err(error) =
        crate::integrations::notify::deliver_or_defer(pool, TREE_PARKED_KIND, &summary).await
    {
        tracing::warn!(tree = tree_id, %error, "could not announce a tree waiting for the owner");
    }
    // The session that launched the tree is told too; the scan picks the decision up once it has
    // stayed open past the settle delay (an auto-answered one is not an owner matter).
    super::session_wake::kick();
}

/// `tree <id> is waiting for you: <question>`, cut on a char boundary.
fn summary_of(tree_id: &str, question: &str) -> String {
    format!("tree {tree_id} is waiting for you: {question}")
        .chars()
        .take(SUMMARY_MAX_CHARS)
        .collect()
}

#[cfg(test)]
mod tests {
    use chrono::{Duration, NaiveDateTime, Utc};

    use super::*;

    async fn count(pool: &SqlitePool, sql: &'static str) -> i64 {
        sqlx::query_scalar(sql).fetch_one(pool).await.unwrap()
    }

    #[tokio::test]
    async fn a_park_notice_reaches_the_feed() {
        let pool = crate::testdb::fresh_pool().await;

        announce_park(&pool, "t1", "land failed 5 times").await;

        let rows: Vec<String> =
            sqlx::query_scalar("SELECT summary FROM feed WHERE kind = 'tree_needs_owner'")
                .fetch_all(&pool)
                .await
                .unwrap();
        assert_eq!(rows.len(), 1, "{rows:?}");
        assert!(rows[0].contains("t1"), "{rows:?}");
        assert!(rows[0].contains("land failed 5 times"), "{rows:?}");
    }

    #[tokio::test]
    async fn a_long_question_is_truncated() {
        let pool = crate::testdb::fresh_pool().await;

        announce_park(&pool, "t1", &"é".repeat(2000)).await;

        let summary: String =
            sqlx::query_scalar("SELECT summary FROM feed WHERE kind = 'tree_needs_owner'")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert!(
            summary.chars().count() <= 300,
            "{}",
            summary.chars().count()
        );
    }

    #[tokio::test]
    async fn a_busy_calendar_defers_the_notice() {
        let pool = crate::testdb::fresh_pool().await;
        let lisbon = chrono_tz::Europe::Lisbon;
        let local: NaiveDateTime = Utc::now()
            .with_timezone(&lisbon)
            .naive_local()
            .checked_sub_signed(Duration::minutes(30))
            .expect("half an hour ago");
        crate::integrations::calendar::insert_event(
            &pool,
            "in a meeting",
            local,
            120,
            lisbon,
            "human",
            None,
            None,
        )
        .await
        .expect("the event to insert");

        announce_park(&pool, "t1", "q").await;

        assert_eq!(
            count(&pool, "SELECT COUNT(*) FROM pending_notifications").await,
            1
        );
        assert_eq!(
            count(
                &pool,
                "SELECT COUNT(*) FROM feed WHERE kind = 'tree_needs_owner'"
            )
            .await,
            0
        );
    }
}
