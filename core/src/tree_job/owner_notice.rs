//! Tells the owner a tree is waiting for them.
//!
//! `decisions::park*` writes the decision and a feed line of its own kind, but not the notice for
//! the owner. The notice is written straight to the feed, which is what the forwarders read: only
//! mail notifications wait for the calendar (spec 2026-08-01-calendario-local-design D14). The
//! driver calls `announce_park` once per newly created decision.

use sqlx::SqlitePool;

/// Feed kind of the notice.
pub(super) const TREE_PARKED_KIND: &str = "tree_needs_owner";

/// The summary is cut to this many characters.
const SUMMARY_MAX_CHARS: usize = 300;

/// Announces that `tree_id` is waiting for the owner. Never fails: an error is logged only, as the
/// decision itself is already stored and the notice must not undo the park.
pub(super) async fn announce_park(pool: &SqlitePool, tree_id: &str, question: &str) {
    let name = tree_name(pool, tree_id).await;
    let summary = summary_of(&name, question);
    if announced_recently(pool, &name, &summary).await {
        return;
    }
    if let Err(error) =
        crate::feed::append(pool, None, TREE_PARKED_KIND, &summary, None, None).await
    {
        tracing::warn!(tree = tree_id, %error, "could not announce a tree waiting for the owner");
    }
    // The session that launched the tree is told too; the scan picks the decision up once it has
    // stayed open past the settle delay (an auto-answered one is not an owner matter).
    super::session_wake::kick();
}

/// The tree's short name ([`super::store::short_name`]); a job that cannot be read is named by its
/// id, so the notice still goes out.
async fn tree_name(pool: &SqlitePool, tree_id: &str) -> String {
    match super::store::load(pool, tree_id).await {
        Ok(Some(job)) => super::store::short_name(pool, &job).await,
        _ => tree_id.to_owned(),
    }
}

/// Whether a notice of the same cause (the summary with its digits removed) for this tree is on
/// the feed from the last hour. Read from the feed, so a restart does not forget it. A failed read
/// says no: a repeated notice is better than a lost one.
async fn announced_recently(pool: &SqlitePool, name: &str, summary: &str) -> bool {
    let since =
        chrono::Utc::now() - chrono::Duration::minutes(super::decisions::ANNOUNCE_DEDUP_MINUTES);
    let rows: Result<Vec<(String, String)>, _> = sqlx::query_as(
        "SELECT summary, created_at FROM feed WHERE kind = ? AND summary LIKE ?          ORDER BY id DESC LIMIT 200",
    )
    .bind(TREE_PARKED_KIND)
    .bind(format!("{}%", lead_of(name)))
    .fetch_all(pool)
    .await;
    let key = super::decisions::cause_key(summary);
    rows.is_ok_and(|rows| {
        rows.into_iter().any(|(old, at)| {
            super::decisions::cause_key(&old) == key
                && chrono::DateTime::parse_from_rfc3339(&at)
                    .is_ok_and(|created| created.with_timezone(&chrono::Utc) > since)
        })
    })
}

/// The fixed start of a notice about the tree `name`.
fn lead_of(name: &str) -> String {
    format!("tree «{name}» is waiting for you: ")
}

/// `tree «<name>» is waiting for you: <question>` on one line, cut on a char boundary.
fn summary_of(name: &str, question: &str) -> String {
    let question = question.split_whitespace().collect::<Vec<_>>().join(" ");
    format!("{}{question}", lead_of(name))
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
    async fn the_same_cause_is_announced_once_an_hour_per_tree() {
        let pool = crate::testdb::fresh_pool().await;

        announce_park(&pool, "t1", "land failed 5 times").await;
        // Only a number differs: the same cause.
        announce_park(&pool, "t1", "land failed 6 times").await;
        // Another tree and another cause are new.
        announce_park(&pool, "t2", "land failed 5 times").await;
        announce_park(&pool, "t1", "gate is red").await;

        assert_eq!(
            count(
                &pool,
                "SELECT COUNT(*) FROM feed WHERE kind = 'tree_needs_owner'"
            )
            .await,
            3
        );
        // Past the hour the cause is announced again.
        sqlx::query("UPDATE feed SET created_at = ?")
            .bind((Utc::now() - Duration::minutes(61)).to_rfc3339())
            .execute(&pool)
            .await
            .unwrap();
        announce_park(&pool, "t1", "land failed 5 times").await;
        assert_eq!(
            count(
                &pool,
                "SELECT COUNT(*) FROM feed WHERE kind = 'tree_needs_owner'"
            )
            .await,
            4
        );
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
    async fn a_busy_calendar_does_not_hold_the_notice() {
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
            count(
                &pool,
                "SELECT COUNT(*) FROM feed WHERE kind = 'tree_needs_owner'"
            )
            .await,
            1
        );
        assert_eq!(
            count(&pool, "SELECT COUNT(*) FROM pending_notifications").await,
            0
        );
    }
}
