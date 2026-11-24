//! A daemon-wide brake on claude runs: a pause while the subscription's plan limit is hit, and an
//! hourly cap on launches. Both are read by [`gate`] at the automated launch paths that call it
//! (see `core/MODULE_MAP.md` for which are gated and which are not yet).

use chrono::{DateTime, Duration, Utc};
use sqlx::SqlitePool;

/// `schema_meta` key holding the end of the current plan-limit pause (RFC 3339).
pub const PAUSE_KEY: &str = "claude_limit_pause";
/// `feed.kind` of the one line written per pause and per cap trip.
pub const FEED_KIND: &str = "claude_run_limit";

/// How long a limit message that names no reset pauses launches.
const FALLBACK_PAUSE_MINUTES: i64 = 60;
/// A time-only reset further than this from now has rolled over to tomorrow.
const ROLLED_OVER_HOURS: i64 = 20;
/// The pause for a reset that has just passed: long enough to avoid a launch storm, short enough
/// that the next launch finds the limit gone.
const ROLLED_OVER_PAUSE_MINUTES: i64 = 5;
/// A cutoff earlier than any line, in a form SQLite's `datetime()` reads.
const EPOCH: &str = "1970-01-01T00:00:00+00:00";
/// `feed.subject` of the cap line; one per hourly window.
const CAP_SUBJECT: &str = "cap";

/// The end of the pause a claude run's final output asks for, or `None` when it did not hit a
/// plan limit. The reset the message names (`usage_limit_reset`), else `now` plus 60 minutes.
///
/// A time-only reset ("resets 5:10pm") names the first such time after `now`. When the run ended in
/// the very minute after it, that rolls to tomorrow though the limit has just reset, so a time-only
/// reset more than [`ROLLED_OVER_HOURS`] away pauses for [`ROLLED_OVER_PAUSE_MINUTES`] instead.
pub fn pause_until(stdout: &str, now: DateTime<Utc>) -> Option<DateTime<Utc>> {
    let reset = crate::execution::runner::usage_limit_reset(stdout, now)?;
    let Some(reset) = reset else {
        return Some(now + Duration::minutes(FALLBACK_PAUSE_MINUTES));
    };
    if reset - now > Duration::hours(ROLLED_OVER_HOURS) && is_time_only(stdout, now, reset) {
        return Some(now + Duration::minutes(ROLLED_OVER_PAUSE_MINUTES));
    }
    Some(reset)
}

/// Whether the reset the message names carries no date or weekday. Read the parse's own way: ask
/// again one day later; only a time-only reset moves by a day (a date or weekday stays put or jumps
/// by a week or a year).
fn is_time_only(stdout: &str, now: DateTime<Utc>, reset: DateTime<Utc>) -> bool {
    crate::execution::runner::usage_limit_reset(stdout, now + Duration::days(1))
        .flatten()
        .is_some_and(|later| {
            let shift = later - reset;
            shift >= Duration::hours(23) && shift <= Duration::hours(25)
        })
}

/// Persists a pause until `until` in `schema_meta`. `true` only when it newly started the pause (a
/// later or equal call inside the same pause returns `false`), so the caller writes one line.
pub async fn record_pause(pool: &SqlitePool, until: DateTime<Utc>) -> Result<bool, sqlx::Error> {
    if paused_until(pool)
        .await?
        .is_some_and(|stored| stored >= until)
    {
        return Ok(false);
    }
    sqlx::query(
        "INSERT INTO schema_meta (key, value) VALUES (?, ?)
         ON CONFLICT(key) DO UPDATE SET value = excluded.value",
    )
    .bind(PAUSE_KEY)
    .bind(until.to_rfc3339())
    .execute(pool)
    .await?;
    Ok(true)
}

/// Clears the stored pause (a claude turn succeeded, so the limit is over).
pub async fn clear_pause(pool: &SqlitePool) -> Result<(), sqlx::Error> {
    sqlx::query("DELETE FROM schema_meta WHERE key = ?")
        .bind(PAUSE_KEY)
        .execute(pool)
        .await?;
    Ok(())
}

/// The end of the stored pause, whether or not it has passed.
pub async fn paused_until(pool: &SqlitePool) -> Result<Option<DateTime<Utc>>, sqlx::Error> {
    let stored: Option<String> = sqlx::query_scalar("SELECT value FROM schema_meta WHERE key = ?")
        .bind(PAUSE_KEY)
        .fetch_optional(pool)
        .await?;
    Ok(stored
        .and_then(|text| DateTime::parse_from_rfc3339(&text).ok())
        .map(|moment| moment.with_timezone(&Utc)))
}

/// Writes one [`FEED_KIND`] line unless a line with the same `subject` already stands within
/// `since` (an RFC 3339 cutoff; `None` = ever).
async fn feed_once(
    pool: &SqlitePool,
    now: DateTime<Utc>,
    subject: &str,
    summary: &str,
    since: Option<DateTime<Utc>>,
) -> Result<(), sqlx::Error> {
    let cutoff = since.map_or_else(|| EPOCH.to_owned(), |moment| moment.to_rfc3339());
    sqlx::query(
        "INSERT INTO feed (kind, summary, subject, created_at)
         SELECT ?1, ?2, ?3, ?4
         WHERE NOT EXISTS (
             SELECT 1 FROM feed
              WHERE kind = ?1 AND subject = ?3 AND datetime(created_at) > datetime(?5)
         )",
    )
    .bind(FEED_KIND)
    .bind(summary)
    .bind(subject)
    .bind(now.to_rfc3339())
    .bind(cutoff)
    .execute(pool)
    .await?;
    Ok(())
}

/// `Ok` when a run on `engine` may start at `now`; else the refusal text (starting "try later").
/// Codex is never gated. Claude is refused during a pause, and when `max_per_hour` (0 = off) claude
/// runs were already created in the last hour. Consumes no attempt and writes no run row; one
/// [`FEED_KIND`] line per pause and per cap window.
///
/// Fails open: a database error is logged and lets the run through, so the brake never becomes the
/// reason nothing launches.
pub async fn gate(
    pool: &SqlitePool,
    now: DateTime<Utc>,
    engine: &str,
    max_per_hour: u32,
) -> Result<(), String> {
    if engine == "codex" {
        return Ok(());
    }
    match check(pool, now, max_per_hour).await {
        Ok(verdict) => verdict,
        Err(error) => {
            tracing::warn!(%error, "limit brake could not be read; letting the run through");
            Ok(())
        }
    }
}

async fn check(
    pool: &SqlitePool,
    now: DateTime<Utc>,
    max_per_hour: u32,
) -> Result<Result<(), String>, sqlx::Error> {
    if let Some(until) = paused_until(pool).await?.filter(|until| *until > now) {
        let subject = format!("pause:{}", until.to_rfc3339());
        feed_once(
            pool,
            now,
            &subject,
            &format!(
                "claude runs paused until {} (plan limit)",
                until.to_rfc3339()
            ),
            None,
        )
        .await?;
        return Ok(Err(format!(
            "try later: claude runs are paused until {} (plan limit)",
            until.to_rfc3339()
        )));
    }
    if max_per_hour == 0 {
        return Ok(Ok(()));
    }
    let window_start = now - Duration::hours(1);
    let recent: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM runs
          WHERE COALESCE(runner, 'claude') != 'codex' AND datetime(created_at) > datetime(?)",
    )
    .bind(window_start.to_rfc3339())
    .fetch_one(pool)
    .await?;
    if recent < i64::from(max_per_hour) {
        return Ok(Ok(()));
    }
    feed_once(
        pool,
        now,
        CAP_SUBJECT,
        &format!("claude run cap reached: {recent} runs in the last hour (limit {max_per_hour})"),
        Some(window_start),
    )
    .await?;
    Ok(Err(format!(
        "try later: {recent} claude runs in the last hour reached the cap of {max_per_hour}"
    )))
}

#[cfg(test)]
mod tests {
    use chrono::{Duration, TimeZone};

    use super::*;

    fn at(y: i32, mo: u32, d: u32, h: u32, mi: u32) -> DateTime<Utc> {
        Utc.with_ymd_and_hms(y, mo, d, h, mi, 0).unwrap()
    }

    /// A claude stream whose last event is an error result with `text`.
    fn limit_stream(text: &str) -> String {
        format!(
            "{}\n{}\n",
            r#"{"type":"system","subtype":"init"}"#,
            serde_json::json!({ "type": "result", "is_error": true, "result": text })
        )
    }

    #[test]
    fn pause_until_parses_resets_clock_time_with_zone() {
        // July: Lisbon is UTC+1, so 08:20 there is 07:20 UTC, still ahead of 06:00 UTC that day.
        let now = at(2026, 7, 1, 6, 0);
        let stream = limit_stream("You've hit your limit · resets 8:20am (Europe/Lisbon)");

        assert_eq!(pause_until(&stream, now), Some(at(2026, 7, 1, 7, 20)));
    }

    #[test]
    fn pause_until_parses_bare_clock_time() {
        // No zone means UTC; 13:20 is later than 06:00 the same day.
        let now = at(2026, 7, 1, 6, 0);
        let stream = limit_stream("You've hit your limit · resets 1:20pm");

        assert_eq!(pause_until(&stream, now), Some(at(2026, 7, 1, 13, 20)));
    }

    #[test]
    fn pause_until_parses_weekly_limit_message() {
        let now = at(2026, 11, 10, 12, 0);
        let weekly =
            limit_stream("You've hit your weekly limit · resets Nov 14, 9am (Europe/Lisbon)");
        // November: Lisbon is UTC+0.
        assert_eq!(pause_until(&weekly, now), Some(at(2026, 11, 14, 9, 0)));

        // A limit message that names no reset pauses for the 60-minute fallback.
        let unnamed = limit_stream("You've hit your usage limit");
        assert_eq!(
            pause_until(&unnamed, now),
            Some(now + Duration::minutes(60))
        );

        // Anything else is no limit: an ordinary error, a success, and non-JSON text.
        assert_eq!(pause_until(&limit_stream("Tool failed: exit 1"), now), None);
        let success = format!(
            "{}\n",
            r#"{"type":"result","is_error":false,"result":"You've hit your limit"}"#
        );
        assert_eq!(pause_until(&success, now), None);
        assert_eq!(pause_until("You've hit your limit", now), None);
    }

    #[test]
    fn pause_until_just_after_the_reset_minute_is_short_not_tomorrow() {
        // 17:10:05 Lisbon (UTC+1 in July) is 16:10:05 UTC; "resets 5:10pm" just passed.
        let now = Utc.with_ymd_and_hms(2026, 7, 1, 16, 10, 5).unwrap();
        let stream = limit_stream("You've hit your 5-hour limit · resets 5:10pm (Europe/Lisbon)");

        let until = pause_until(&stream, now).expect("a limit message");

        assert!(until <= now + Duration::minutes(10), "paused until {until}");
    }

    #[tokio::test]
    async fn a_successful_claude_turn_clears_the_pause() {
        let pool = crate::testdb::fresh_pool().await;
        let now = at(2026, 7, 1, 6, 0);
        record_pause(&pool, now + Duration::hours(48))
            .await
            .unwrap();
        assert!(gate(&pool, now, "claude", 150).await.is_err());

        clear_pause(&pool).await.unwrap();

        assert_eq!(gate(&pool, now, "claude", 150).await, Ok(()));
        assert_eq!(paused_until(&pool).await.unwrap(), None);
    }

    async fn feed_lines(pool: &SqlitePool) -> i64 {
        sqlx::query_scalar("SELECT COUNT(*) FROM feed WHERE kind = ?")
            .bind(FEED_KIND)
            .fetch_one(pool)
            .await
            .unwrap()
    }

    async fn count(pool: &SqlitePool, table: &'static str) -> i64 {
        // `AssertSqlSafe`: `table` is a literal chosen by this test.
        sqlx::query_scalar(sqlx::AssertSqlSafe(format!("SELECT COUNT(*) FROM {table}")))
            .fetch_one(pool)
            .await
            .unwrap()
    }

    fn stamp(moment: DateTime<Utc>) -> String {
        moment.to_rfc3339_opts(chrono::SecondsFormat::Secs, false)
    }

    async fn seed_run(pool: &SqlitePool, runner: &str, created: DateTime<Utc>) {
        sqlx::query(
            "INSERT INTO runs (prompt, status, mode, runner, created_at)
             VALUES ('p', 'completed', 'real', ?, ?)",
        )
        .bind(runner)
        .bind(stamp(created))
        .execute(pool)
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn pause_blocks_launch_with_try_later_and_no_attempts_consumed() {
        let pool = crate::testdb::fresh_pool().await;
        let now = at(2026, 7, 1, 6, 0);
        assert!(
            record_pause(&pool, now + Duration::minutes(60))
                .await
                .unwrap()
        );

        for _ in 0..2 {
            let refusal = gate(&pool, now, "claude", 150).await.unwrap_err();
            assert!(refusal.starts_with("try later"), "{refusal}");
        }

        // No run row, no transition row, and one line for the pause however often it refused.
        assert_eq!(count(&pool, "runs").await, 0);
        assert_eq!(count(&pool, "tree_transitions").await, 0);
        assert_eq!(feed_lines(&pool).await, 1);
    }

    #[tokio::test]
    async fn pause_expires_and_launch_resumes() {
        let pool = crate::testdb::fresh_pool().await;
        let now = at(2026, 7, 1, 6, 0);
        let until = now + Duration::minutes(30);
        record_pause(&pool, until).await.unwrap();
        assert!(gate(&pool, now, "claude", 150).await.is_err());

        assert_eq!(
            gate(&pool, until + Duration::minutes(1), "claude", 150).await,
            Ok(())
        );
    }

    #[tokio::test]
    async fn pause_persists_across_fresh_state_load() {
        let pool = crate::testdb::fresh_pool().await;
        let until = at(2026, 7, 1, 7, 20);
        assert!(record_pause(&pool, until).await.unwrap());
        // The same pause again inside the window is not a new one.
        assert!(!record_pause(&pool, until).await.unwrap());

        // A second handle on the same database reads it back; nothing lives in the process.
        let reopened = pool.clone();
        assert_eq!(paused_until(&reopened).await.unwrap(), Some(until));
        let stored: String = sqlx::query_scalar("SELECT value FROM schema_meta WHERE key = ?")
            .bind(PAUSE_KEY)
            .fetch_one(&reopened)
            .await
            .unwrap();
        let parsed = DateTime::parse_from_rfc3339(&stored).unwrap();
        assert_eq!(parsed.with_timezone(&Utc), until);
        assert!(
            gate(&reopened, until - Duration::minutes(5), "claude", 150)
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn hourly_cap_refuses_the_nth_plus_one_launch() {
        let pool = crate::testdb::fresh_pool().await;
        let now = at(2026, 7, 1, 12, 0);
        // Runs older than an hour never count, however many there are.
        for _ in 0..5 {
            seed_run(&pool, "claude", now - Duration::hours(2)).await;
        }
        for minutes in [10, 20] {
            seed_run(&pool, "claude", now - Duration::minutes(minutes)).await;
        }
        assert_eq!(
            gate(&pool, now, "claude", 3).await,
            Ok(()),
            "2 in the hour, cap 3"
        );

        seed_run(&pool, "claude", now - Duration::minutes(5)).await;
        let refusal = gate(&pool, now, "claude", 3).await.unwrap_err();
        assert!(refusal.starts_with("try later"), "{refusal}");
        // A second refusal in the same window writes no second line.
        assert!(gate(&pool, now, "claude", 3).await.is_err());
        assert_eq!(feed_lines(&pool).await, 1);

        // Codex is neither blocked by the cap nor counted into it.
        assert_eq!(gate(&pool, now, "codex", 3).await, Ok(()));
        for _ in 0..5 {
            seed_run(&pool, "codex", now - Duration::minutes(1)).await;
        }
        assert_eq!(gate(&pool, now, "codex", 3).await, Ok(()));
        // The limit is off at 0.
        assert_eq!(gate(&pool, now, "claude", 0).await, Ok(()));
        // The cap is a ceiling on the claude count alone: three claude runs, cap 4, passes.
        assert_eq!(gate(&pool, now, "claude", 4).await, Ok(()));
    }
}
