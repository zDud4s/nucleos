//! Deferred notification delivery: the one module that knows a feed row IS a notification.
//!
//! The channel hub (`channels::routing`) announces new `feed` rows by cursor and has no queue of
//! its own, so DEFERRING a notification means **not writing the feed row yet**: this module is the
//! feed's waiting room, not a second channel.
//!
//! `channels::routing` answers WHETHER a kind is wanted at all, per channel (`notify_policy` merged
//! with `channel_notify_policy` overrides; never in a sidecar); this module answers WHEN a wanted
//! one is written, for every channel at once. The selection deliberately stays out of this module.
//!
//! `feed.rs` is purely observational and `calendar.rs` knows nothing about notifications; this
//! module is the only place the two meet.
//!
//! NOT deferred: everything that is not mail (spec 2026-08-01-calendario-local-design D14) —
//! proposals, kill-switch and budget alerts, tree-parked notices, failed-resolution notices and
//! efficiency alerts all write the feed row directly. The choice is made per call site, not by a list of
//! kinds here, so "does this wait?" is visible where the notification is written.

use axum::extract::State;
use axum::http::StatusCode;
use axum::response::IntoResponse;
use chrono::Utc;
use serde::Serialize;

use crate::state::AppState;

/// How often the waiting room is checked; the interval bounds how late a held notification can be.
const FLUSH_INTERVAL_SECONDS: u64 = 30;

#[derive(Debug, Clone, Serialize, sqlx::FromRow)]
pub struct PendingNotification {
    pub id: i64,
    pub kind: String,
    pub summary: String,
    pub queued_at: String,
    pub delivered_at: Option<String>,
}

/// Writes the feed row now, or parks it until the calendar says the person is free.
///
/// Returns `true` when the notification went out immediately.
pub async fn deliver_or_defer(
    pool: &sqlx::SqlitePool,
    kind: &str,
    summary: &str,
) -> sqlx::Result<bool> {
    // `busy_at` fails OPEN: an unreadable calendar answers "free", and the notification goes out.
    // See calendar.rs: failing open is correct here because the failure guarded against is silence.
    if !crate::integrations::calendar::busy_at(pool, Utc::now()).await {
        crate::feed::append(pool, None, kind, summary, None, None).await?;
        return Ok(true);
    }

    sqlx::query("INSERT INTO pending_notifications (kind, summary, queued_at) VALUES (?, ?, ?)")
        .bind(kind)
        .bind(summary)
        .bind(Utc::now().to_rfc3339())
        .execute(pool)
        .await?;

    tracing::info!(
        kind,
        "notification held: the calendar says this is not a good moment"
    );
    Ok(false)
}

/// Delivers everything waiting, oldest first, if the calendar has opened.
///
/// Returns how many went out. Called on the tick and once at startup, in case the daemon was off
/// when the meeting ended.
pub async fn flush_due(pool: &sqlx::SqlitePool) -> sqlx::Result<usize> {
    if crate::integrations::calendar::busy_at(pool, Utc::now()).await {
        return Ok(0);
    }

    let waiting: Vec<(i64, String, String)> = sqlx::query_as(
        "SELECT id, kind, summary FROM pending_notifications
          WHERE delivered_at IS NULL
          ORDER BY queued_at ASC, id ASC",
    )
    .fetch_all(pool)
    .await?;

    let mut delivered = 0;
    for (id, kind, summary) in waiting {
        // The feed row and the delivered mark commit together: a crash re-delivers nothing and
        // loses nothing, and a row that fails rolls back whole and is retried on the next tick.
        // One bad row is logged and skipped rather than stalling every notification behind it.
        match deliver_one(pool, id, &kind, &summary).await {
            Ok(()) => delivered += 1,
            Err(error) => {
                tracing::warn!(%error, id, "notify: delivering a held notification failed; will retry");
            }
        }
    }

    if delivered > 0 {
        tracing::info!(
            delivered,
            "the calendar opened; held notifications delivered"
        );
    }
    Ok(delivered)
}

async fn deliver_one(
    pool: &sqlx::SqlitePool,
    id: i64,
    kind: &str,
    summary: &str,
) -> sqlx::Result<()> {
    let mut tx = pool.begin().await?;
    crate::feed::append_on(&mut tx, None, kind, summary, None, None).await?;
    sqlx::query("UPDATE pending_notifications SET delivered_at = ? WHERE id = ?")
        .bind(Utc::now().to_rfc3339())
        .bind(id)
        .execute(&mut *tx)
        .await?;
    tx.commit().await
}

/// The 30-second tick that empties the waiting room. Sibling of the scheduler and the worktree GC.
pub async fn run_flush_loop(state: AppState) {
    let mut tick = tokio::time::interval(std::time::Duration::from_secs(FLUSH_INTERVAL_SECONDS));
    loop {
        tick.tick().await;
        if let Err(error) = flush_due(&state.pool).await {
            tracing::warn!(%error, "notify: flushing held notifications failed; will retry");
        }
    }
}

/// `GET /notifications/pending` — what is being held, and what was held and later delivered.
///
/// Delivered rows are kept and shown on purpose, to answer "did the calendar swallow something?".
pub async fn list_pending(State(state): State<AppState>) -> impl IntoResponse {
    let rows: Result<Vec<PendingNotification>, _> = sqlx::query_as(
        "SELECT id, kind, summary, queued_at, delivered_at FROM pending_notifications
          ORDER BY queued_at DESC, id DESC LIMIT 200",
    )
    .fetch_all(&state.pool)
    .await;

    match rows {
        Ok(rows) => axum::Json(rows).into_response(),
        Err(error) => {
            tracing::warn!(%error, "notify: reading held notifications failed");
            (StatusCode::INTERNAL_SERVER_ERROR, "database error").into_response()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::{Duration, NaiveDateTime};

    const LISBON: chrono_tz::Tz = chrono_tz::Europe::Lisbon;

    async fn test_pool() -> sqlx::SqlitePool {
        crate::testdb::fresh_pool().await
    }

    /// Books an event covering `now`, so the calendar reports busy for this test's duration.
    async fn book_around_now(pool: &sqlx::SqlitePool) {
        let local: NaiveDateTime = Utc::now()
            .with_timezone(&LISBON)
            .naive_local()
            .checked_sub_signed(Duration::minutes(30))
            .expect("half an hour ago");
        crate::integrations::calendar::insert_event(
            pool,
            "in a meeting",
            local,
            120,
            LISBON,
            "human",
            None,
            None,
        )
        .await
        .expect("the event to insert");
    }

    async fn feed_count(pool: &sqlx::SqlitePool) -> i64 {
        sqlx::query_scalar("SELECT COUNT(*) FROM feed")
            .fetch_one(pool)
            .await
            .expect("the feed to be countable")
    }

    async fn undelivered_count(pool: &sqlx::SqlitePool) -> i64 {
        sqlx::query_scalar("SELECT COUNT(*) FROM pending_notifications WHERE delivered_at IS NULL")
            .fetch_one(pool)
            .await
            .expect("the queue to be countable")
    }

    #[tokio::test]
    async fn one_row_that_fails_does_not_stall_the_rows_behind_it() {
        let pool = test_pool().await;
        book_around_now(&pool).await;
        for summary in ["first", "poison", "third"] {
            deliver_or_defer(&pool, "email_urgent", summary)
                .await
                .expect("the hold to succeed");
        }
        sqlx::query(
            "CREATE TRIGGER refuse_poison BEFORE INSERT ON feed
             WHEN NEW.summary = 'poison' BEGIN SELECT RAISE(ABORT, 'poison'); END",
        )
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query("DELETE FROM calendar_events")
            .execute(&pool)
            .await
            .unwrap();

        let delivered = flush_due(&pool).await.expect("the flush not to fail whole");

        assert_eq!(delivered, 2);
        assert_eq!(feed_count(&pool).await, 2);
        assert_eq!(
            undelivered_count(&pool).await,
            1,
            "the failed row stays queued, and has no half-written feed row"
        );
    }

    /// The retry half of "one row that fails": the row left behind is not abandoned, the next tick
    /// delivers it once whatever refused it is gone. The cursor is the row's state, not memory.
    #[tokio::test]
    async fn a_failed_delivery_goes_out_on_the_next_flush() {
        let pool = test_pool().await;
        book_around_now(&pool).await;
        deliver_or_defer(&pool, "email_urgent", "poison")
            .await
            .expect("the hold to succeed");
        sqlx::query(
            "CREATE TRIGGER refuse_poison BEFORE INSERT ON feed
             WHEN NEW.summary = 'poison' BEGIN SELECT RAISE(ABORT, 'poison'); END",
        )
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query("DELETE FROM calendar_events")
            .execute(&pool)
            .await
            .unwrap();

        assert_eq!(flush_due(&pool).await.expect("the first flush"), 0);
        assert_eq!(undelivered_count(&pool).await, 1);

        sqlx::query("DROP TRIGGER refuse_poison")
            .execute(&pool)
            .await
            .unwrap();

        assert_eq!(flush_due(&pool).await.expect("the retry"), 1);
        assert_eq!(feed_count(&pool).await, 1);
        assert_eq!(undelivered_count(&pool).await, 0);
    }

    /// D13 seen from the caller: a calendar that cannot be read answers "free", so the notification
    /// is written now instead of being held behind a busy check that will never succeed.
    #[tokio::test]
    async fn an_unreadable_calendar_still_delivers_the_notification() {
        let pool = test_pool().await;
        sqlx::query("DROP TABLE calendar_exceptions")
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query("DROP TABLE calendar_events")
            .execute(&pool)
            .await
            .unwrap();

        let delivered = deliver_or_defer(&pool, "email_urgent", "the roof is on fire")
            .await
            .expect("the write to succeed");

        assert!(delivered, "a read error must notify, never hold");
        assert_eq!(feed_count(&pool).await, 1);
        assert_eq!(undelivered_count(&pool).await, 0);
    }

    #[tokio::test]
    async fn a_free_calendar_writes_the_feed_row_immediately() {
        let pool = test_pool().await;

        let delivered = deliver_or_defer(&pool, "email_urgent", "the roof is on fire")
            .await
            .expect("the write to succeed");

        assert!(delivered);
        assert_eq!(feed_count(&pool).await, 1);
        assert_eq!(undelivered_count(&pool).await, 0);
    }

    #[tokio::test]
    async fn a_busy_calendar_holds_the_notification_instead_of_writing_it() {
        let pool = test_pool().await;
        book_around_now(&pool).await;

        let delivered = deliver_or_defer(&pool, "email_urgent", "the roof is on fire")
            .await
            .expect("the write to succeed");

        assert!(!delivered);
        assert_eq!(feed_count(&pool).await, 0, "nothing reaches a channel yet");
        assert_eq!(undelivered_count(&pool).await, 1);
    }

    #[tokio::test]
    async fn a_flush_while_still_busy_delivers_nothing() {
        let pool = test_pool().await;
        book_around_now(&pool).await;
        deliver_or_defer(&pool, "email_urgent", "held")
            .await
            .expect("the write to succeed");

        assert_eq!(flush_due(&pool).await.expect("the flush to run"), 0);
        assert_eq!(feed_count(&pool).await, 0);
    }

    #[tokio::test]
    async fn the_queue_empties_in_arrival_order_once_the_calendar_opens() {
        let pool = test_pool().await;
        book_around_now(&pool).await;
        deliver_or_defer(&pool, "email_urgent", "first")
            .await
            .expect("the write to succeed");
        deliver_or_defer(&pool, "email_action", "second")
            .await
            .expect("the write to succeed");

        // The meeting is over: with no events at all, the calendar is open.
        sqlx::query("DELETE FROM calendar_events")
            .execute(&pool)
            .await
            .expect("the meeting to end");

        assert_eq!(flush_due(&pool).await.expect("the flush to run"), 2);

        let summaries: Vec<String> = sqlx::query_scalar("SELECT summary FROM feed ORDER BY id ASC")
            .fetch_all(&pool)
            .await
            .expect("the feed to be readable");
        assert_eq!(summaries, vec!["first", "second"]);
        assert_eq!(undelivered_count(&pool).await, 0);
    }

    #[tokio::test]
    async fn a_second_flush_does_not_deliver_the_same_notification_twice() {
        let pool = test_pool().await;
        book_around_now(&pool).await;
        deliver_or_defer(&pool, "email_urgent", "once")
            .await
            .expect("the write to succeed");
        sqlx::query("DELETE FROM calendar_events")
            .execute(&pool)
            .await
            .expect("the meeting to end");

        assert_eq!(flush_due(&pool).await.expect("the first flush"), 1);
        assert_eq!(flush_due(&pool).await.expect("the second flush"), 0);
        assert_eq!(feed_count(&pool).await, 1);
    }

    /// A delivered row stays, to answer "did the calendar hold anything back, and did it arrive".
    #[tokio::test]
    async fn a_delivered_notification_is_kept_rather_than_deleted() {
        let pool = test_pool().await;
        book_around_now(&pool).await;
        deliver_or_defer(&pool, "email_urgent", "held then sent")
            .await
            .expect("the write to succeed");
        sqlx::query("DELETE FROM calendar_events")
            .execute(&pool)
            .await
            .expect("the meeting to end");
        flush_due(&pool).await.expect("the flush to run");

        let total: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM pending_notifications")
            .fetch_one(&pool)
            .await
            .expect("the queue to be countable");
        assert_eq!(total, 1);

        let delivered_at: Option<String> =
            sqlx::query_scalar("SELECT delivered_at FROM pending_notifications")
                .fetch_one(&pool)
                .await
                .expect("the row to be readable");
        assert!(delivered_at.is_some(), "and it records when it went out");
    }
}
