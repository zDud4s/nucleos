//! A daemon-wide brake on claude runs: a pause while the subscription's plan limit is hit, and an
//! hourly cap on launches. Both are read by [`gate`] at the automated launch paths that call it
//! (see `core/MODULE_MAP.md` for which are gated and which are not yet).

use chrono::{DateTime, Duration, Utc};
use sqlx::SqlitePool;

/// `schema_meta` key holding the end of the current plan-limit pause (RFC 3339).
pub const PAUSE_KEY: &str = "claude_limit_pause";
/// `schema_meta` key holding the end of the current failure-breaker pause (RFC 3339). Apart from
/// [`PAUSE_KEY`] so a successful turn (which ends a plan-limit pause) cannot undo a breaker trip.
pub const BREAKER_PAUSE_KEY: &str = "claude_breaker_paused_until";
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

/// The end of the pause a claude run's final output asks for, or `None` when it did not hit a plan
/// limit. The reset the message names (`usage_limit_reset`), else `now` plus 60 minutes. A time-only
/// reset more than [`ROLLED_OVER_HOURS`] away (rolled to tomorrow though it just passed) pauses for
/// [`ROLLED_OVER_PAUSE_MINUTES`] instead.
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
    if read_pause_key(pool, PAUSE_KEY)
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

/// Clears both stored pauses, the plan-limit one and the failure breaker's (the explicit reset).
pub async fn clear_pause(pool: &SqlitePool) -> Result<(), sqlx::Error> {
    sqlx::query("DELETE FROM schema_meta WHERE key IN (?, ?)")
        .bind(PAUSE_KEY)
        .bind(BREAKER_PAUSE_KEY)
        .execute(pool)
        .await?;
    Ok(())
}

/// Clears only the plan-limit pause (a claude turn succeeded, so the limit is over). A standing
/// failure-breaker pause is left alone: one success does not end it.
pub async fn clear_plan_pause(pool: &SqlitePool) -> Result<(), sqlx::Error> {
    sqlx::query("DELETE FROM schema_meta WHERE key = ?")
        .bind(PAUSE_KEY)
        .execute(pool)
        .await?;
    Ok(())
}

async fn read_pause_key(
    pool: &SqlitePool,
    key: &str,
) -> Result<Option<DateTime<Utc>>, sqlx::Error> {
    let stored: Option<String> = sqlx::query_scalar("SELECT value FROM schema_meta WHERE key = ?")
        .bind(key)
        .fetch_optional(pool)
        .await?;
    Ok(stored
        .and_then(|text| DateTime::parse_from_rfc3339(&text).ok())
        .map(|moment| moment.with_timezone(&Utc)))
}

/// The end of the stored pause, whether or not it has passed: the later of the plan-limit pause and
/// the failure breaker's.
pub async fn paused_until(pool: &SqlitePool) -> Result<Option<DateTime<Utc>>, sqlx::Error> {
    let plan = read_pause_key(pool, PAUSE_KEY).await?;
    let breaker = read_pause_key(pool, BREAKER_PAUSE_KEY).await?;
    Ok(plan.max(breaker))
}

/// The pause standing at `now` and what to call it in a refusal: the later of the two keys, named
/// for the breaker only when that is the one in force (a tie names the plan limit).
async fn active_pause(
    pool: &SqlitePool,
    now: DateTime<Utc>,
) -> Result<Option<(DateTime<Utc>, &'static str)>, sqlx::Error> {
    let plan = read_pause_key(pool, PAUSE_KEY)
        .await?
        .filter(|until| *until > now);
    let breaker = read_pause_key(pool, BREAKER_PAUSE_KEY)
        .await?
        .filter(|until| *until > now);
    Ok(match (plan, breaker) {
        (Some(plan), Some(breaker)) if breaker > plan => Some((breaker, "failure breaker")),
        (Some(plan), _) => Some((plan, "plan limit")),
        (None, Some(breaker)) => Some((breaker, "failure breaker")),
        (None, None) => None,
    })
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

/// Whether the brake gates `engine`: an engine whose adapter opts out is never gated; one outside
/// the account pool (no adapter) is gated as before.
fn brake_applies(engine: &str) -> bool {
    crate::accounts::adapters::adapter_for(engine).is_none_or(|adapter| adapter.run_brake_applies())
}

/// `Ok` when a run on `engine` may start at `now`; else the refusal text (starting "try later").
/// Codex is never gated. Consumes no attempt and writes no run row. Fails open: a database error
/// lets the run through.
pub async fn gate(
    pool: &SqlitePool,
    now: DateTime<Utc>,
    engine: &str,
    max_per_hour: u32,
) -> Result<(), String> {
    if !brake_applies(engine) {
        return Ok(());
    }
    let max_per_day = crate::accounts::settings::current().max_claude_runs_per_day;
    match check(pool, now, max_per_hour, max_per_day).await {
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
    max_per_day: u32,
) -> Result<Result<(), String>, sqlx::Error> {
    if let Some((until, label)) = active_pause(pool, now).await? {
        let subject = format!("pause:{}", until.to_rfc3339());
        feed_once(
            pool,
            now,
            &subject,
            &format!("claude runs paused until {} ({label})", until.to_rfc3339()),
            None,
        )
        .await?;
        return Ok(Err(format!(
            "try later: claude runs are paused until {} ({label})",
            until.to_rfc3339()
        )));
    }
    if max_per_day > 0 {
        let window_start = now - Duration::hours(24);
        let launched = launches_since(pool, window_start).await?;
        if launched >= i64::from(max_per_day) {
            feed_once(
                pool,
                now,
                DAILY_CAP_SUBJECT,
                &format!(
                    "claude exec daily cap reached: {launched} execs in the last day (limit {max_per_day})"
                ),
                Some(window_start),
            )
            .await?;
            return Ok(Err(format!(
                "try later: {launched} claude execs in the last day reached the cap of {max_per_day}"
            )));
        }
    }
    if max_per_hour == 0 {
        return Ok(Ok(()));
    }
    let window_start = now - Duration::hours(1);
    // `created_at` is stored as RFC3339 text (`Utc::now().to_rfc3339()`), so a direct text compare
    // is equivalent and lets `runs_by_created (created_at, id)` (migration 0198) serve the range
    // instead of scanning the table.
    // A queued row has not launched, nor has one that left the queue without starting (its
    // `queued_reason` is still there). `status` is read first: `queued_reason` sits after the large
    // columns.
    let recent: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM runs
          WHERE COALESCE(runner, 'claude') != 'codex' AND created_at > ?
            AND status != 'queued'
            AND (status NOT IN ('cancelled', 'failed') OR queued_reason IS NULL)",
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

/// The two ceilings the exec gate enforces on automated claude execs; 0 = off.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Limits {
    pub max_per_hour: u32,
    pub max_per_day: u32,
}

static INSTALLED_POOL: std::sync::OnceLock<SqlitePool> = std::sync::OnceLock::new();

tokio::task_local! {
    static USER_TURN: bool;
    static OWNER_APPROVAL: bool;
    #[cfg(test)]
    static TEST_POOL: SqlitePool;
}

/// Installs the process-wide pool the exec gate reads. Uninstalled = fail open.
pub fn install_pool(pool: SqlitePool) {
    let _ = INSTALLED_POOL.set(pool);
}

/// The pool the exec gate uses: a test's injected one first, else the installed one.
pub fn installed_pool() -> Option<SqlitePool> {
    #[cfg(test)]
    {
        if let Ok(pool) = TEST_POOL.try_with(Clone::clone) {
            return Some(pool);
        }
    }
    INSTALLED_POOL.get().cloned()
}

/// Runs `fut` with `pool` as the exec gate's pool (tests only).
#[cfg(test)]
pub(crate) async fn with_test_pool<F: std::future::Future>(pool: SqlitePool, fut: F) -> F::Output {
    TEST_POOL.scope(pool, fut).await
}

/// Runs `fut` as a turn the user typed: exempt from caps and pause, but still recorded.
pub async fn as_user_turn<F: std::future::Future>(fut: F) -> F::Output {
    USER_TURN.scope(true, fut).await
}

/// Whether the current task runs under [`as_user_turn`]; `false` outside any scope.
pub fn is_user_turn() -> bool {
    USER_TURN.try_with(|flag| *flag).unwrap_or(false)
}

/// Runs `launch` under the owner's own decision on a refused action when `owner` is set: exempt
/// from the hourly and daily caps, never from a pause or the breaker. Unlike [`as_user_turn`] it
/// leaves the CLI arguments and the ledger row as an automated exec's.
pub async fn as_owner_approval<F: std::future::Future>(owner: bool, launch: F) -> F::Output {
    OWNER_APPROVAL.scope(owner, launch).await
}

/// [`as_owner_approval`] for the synchronous hand-over to a spawned launch task.
pub fn in_owner_approval<R>(hand_over: impl FnOnce() -> R) -> R {
    OWNER_APPROVAL.sync_scope(true, hand_over)
}

/// Whether the current task runs under an owner approval; `false` outside any scope. A task-local
/// does not cross `tokio::spawn`: read it before spawning.
pub fn is_owner_approval() -> bool {
    OWNER_APPROVAL.try_with(|flag| *flag).unwrap_or(false)
}

/// The brake on an owner approval: [`gate`] without the caps. Fails open like it.
pub async fn gate_owner_approval(
    pool: &SqlitePool,
    now: DateTime<Utc>,
    engine: &str,
) -> Result<(), String> {
    if !brake_applies(engine) {
        return Ok(());
    }
    match standing_refusal(pool, now).await {
        Ok(refusal) => refusal.map_or(Ok(()), Err),
        Err(error) => {
            tracing::warn!(%error, "claude launch brake could not be read; letting the launch through");
            Ok(())
        }
    }
}

/// The refusals only a user turn passes: a standing pause, else a breaker trip.
async fn standing_refusal(
    pool: &SqlitePool,
    now: DateTime<Utc>,
) -> Result<Option<String>, sqlx::Error> {
    if let Some((until, label)) = active_pause(pool, now).await? {
        feed_once(
            pool,
            now,
            &format!("pause:{}", until.to_rfc3339()),
            &format!("claude runs paused until {} ({label})", until.to_rfc3339()),
            None,
        )
        .await?;
        return Ok(Some(format!(
            "try later: claude runs are paused until {} ({label})",
            until.to_rfc3339()
        )));
    }
    breaker_trip(pool, now).await
}

/// `schema_meta` key: the newest ledger id a breaker trip consumed; only later rows count
/// afterwards.
const BREAKER_MARKER_KEY: &str = "claude_breaker_after_id";
/// The breaker looks at this many of the latest finished automated execs.
const BREAKER_STREAK: i64 = 10;
/// ... and trips only when the oldest of them is newer than this many minutes.
const BREAKER_WINDOW_MINUTES: i64 = 15;
/// How long a trip pauses automated execs.
const BREAKER_PAUSE_MINUTES: i64 = 15;
/// `feed.subject` of the daily-cap line; one per window.
const DAILY_CAP_SUBJECT: &str = "daily-cap";

/// A ledger timestamp: fixed-width RFC 3339 UTC seconds.
fn ledger_stamp(moment: DateTime<Utc>) -> String {
    moment.to_rfc3339_opts(chrono::SecondsFormat::Secs, false)
}

/// Admits one claude exec at `now`: `Ok(Some(id))` with its new ledger row, `Ok(None)` for an
/// engine that is never gated (codex), or the refusal text (starting "try later") with no ledger
/// row. A turn run under [`as_user_turn`] is recorded with `user_turn = 1` and never refused; one
/// under [`as_owner_approval`] is refused only by a pause or the breaker. Fails open: a database error admits the exec without a ledger row.
pub async fn admit(
    pool: &SqlitePool,
    now: DateTime<Utc>,
    engine: &str,
    limits: Limits,
) -> Result<Option<i64>, String> {
    if !brake_applies(engine) {
        return Ok(None);
    }
    let user_turn = USER_TURN.try_with(|flag| *flag).unwrap_or(false);
    match admit_checked(pool, now, engine, limits, user_turn).await {
        Ok(verdict) => verdict,
        Err(error) => {
            tracing::warn!(%error, "claude exec ledger could not be read; letting the exec through");
            Ok(None)
        }
    }
}

async fn insert_launch(
    pool: &SqlitePool,
    now: DateTime<Utc>,
    engine: &str,
    user_turn: bool,
) -> Result<i64, sqlx::Error> {
    let done = sqlx::query("INSERT INTO claude_launches (at, engine, user_turn) VALUES (?, ?, ?)")
        .bind(ledger_stamp(now))
        .bind(engine)
        .bind(i64::from(user_turn))
        .execute(pool)
        .await?;
    let id = done.last_insert_rowid();
    if id % 500 == 0 {
        prune_ledger(pool, now).await;
    }
    Ok(id)
}

/// Ledger rows older than this are deleted.
const RETENTION_DAYS: i64 = 7;

/// Deletes ledger rows older than [`RETENTION_DAYS`]. Cheap (the `at` index); run on every 500th
/// id.
async fn prune_ledger(pool: &SqlitePool, now: DateTime<Utc>) {
    if let Err(error) = sqlx::query("DELETE FROM claude_launches WHERE at < ?")
        .bind(ledger_stamp(now - Duration::days(RETENTION_DAYS)))
        .execute(pool)
        .await
    {
        tracing::warn!(%error, "claude exec ledger could not be pruned");
    }
}

async fn launches_since(pool: &SqlitePool, since: DateTime<Utc>) -> Result<i64, sqlx::Error> {
    // `at` is fixed-width ([`ledger_stamp`]), so a plain string compare orders by time and keeps
    // the index on `at` usable.
    sqlx::query_scalar("SELECT COUNT(*) FROM claude_launches WHERE at > ?")
        .bind(ledger_stamp(since))
        .fetch_one(pool)
        .await
}

async fn admit_checked(
    pool: &SqlitePool,
    now: DateTime<Utc>,
    engine: &str,
    limits: Limits,
    user_turn: bool,
) -> Result<Result<Option<i64>, String>, sqlx::Error> {
    if user_turn {
        return Ok(Ok(Some(insert_launch(pool, now, engine, true).await?)));
    }
    if let Some(refusal) = standing_refusal(pool, now).await? {
        return Ok(Err(refusal));
    }
    if is_owner_approval() {
        return Ok(Ok(Some(insert_launch(pool, now, engine, false).await?)));
    }
    if limits.max_per_hour > 0 {
        let window_start = now - Duration::hours(1);
        let recent = launches_since(pool, window_start).await?;
        if recent >= i64::from(limits.max_per_hour) {
            feed_once(
                pool,
                now,
                CAP_SUBJECT,
                &format!(
                    "claude exec cap reached: {recent} execs in the last hour (limit {})",
                    limits.max_per_hour
                ),
                Some(window_start),
            )
            .await?;
            return Ok(Err(format!(
                "try later: {recent} claude execs in the last hour reached the cap of {}",
                limits.max_per_hour
            )));
        }
    }
    if limits.max_per_day > 0 {
        let window_start = now - Duration::hours(24);
        let recent = launches_since(pool, window_start).await?;
        if recent >= i64::from(limits.max_per_day) {
            feed_once(
                pool,
                now,
                DAILY_CAP_SUBJECT,
                &format!(
                    "claude exec daily cap reached: {recent} execs in the last day (limit {})",
                    limits.max_per_day
                ),
                Some(window_start),
            )
            .await?;
            return Ok(Err(format!(
                "try later: {recent} claude execs in the last day reached the cap of {}",
                limits.max_per_day
            )));
        }
    }
    Ok(Ok(Some(insert_launch(pool, now, engine, false).await?)))
}

/// The refusal text when the last [`BREAKER_STREAK`] finished automated execs (newer than the
/// marker) all errored inside [`BREAKER_WINDOW_MINUTES`]; the trip pauses launches, writes one feed
/// line (the same subject as the pause line, so the refusals that follow add none) and moves the
/// marker to the newest of those rows so they cannot trip it again.
async fn breaker_trip(
    pool: &SqlitePool,
    now: DateTime<Utc>,
) -> Result<Option<String>, sqlx::Error> {
    let marker: Option<String> = sqlx::query_scalar("SELECT value FROM schema_meta WHERE key = ?")
        .bind(BREAKER_MARKER_KEY)
        .fetch_optional(pool)
        .await?;
    let after = marker
        .and_then(|text| text.parse::<i64>().ok())
        .unwrap_or(0);
    let rows: Vec<(i64, String, String)> = sqlx::query_as(
        "SELECT id, at, outcome FROM claude_launches
          WHERE user_turn = 0 AND outcome IS NOT NULL AND id > ?
          ORDER BY id DESC LIMIT ?",
    )
    .bind(after)
    .bind(BREAKER_STREAK)
    .fetch_all(pool)
    .await?;
    if i64::try_from(rows.len()).unwrap_or(0) < BREAKER_STREAK
        || rows.iter().any(|(_, _, outcome)| outcome != "error")
    {
        return Ok(None);
    }
    // The oldest by time, not by id: ids need not follow `at` (an unparsable stamp never trips).
    let oldest = rows
        .iter()
        .map(|(_, at, _)| {
            DateTime::parse_from_rfc3339(at)
                .ok()
                .map(|moment| moment.with_timezone(&Utc))
        })
        .collect::<Option<Vec<_>>>()
        .and_then(|moments| moments.into_iter().min());
    if !oldest.is_some_and(|oldest| oldest > now - Duration::minutes(BREAKER_WINDOW_MINUTES)) {
        return Ok(None);
    }
    let until = now + Duration::minutes(BREAKER_PAUSE_MINUTES);
    sqlx::query(
        "INSERT INTO schema_meta (key, value) VALUES (?, ?)
         ON CONFLICT(key) DO UPDATE SET value = excluded.value",
    )
    .bind(BREAKER_PAUSE_KEY)
    .bind(until.to_rfc3339())
    .execute(pool)
    .await?;
    feed_once(
        pool,
        now,
        &format!("pause:{}", until.to_rfc3339()),
        &format!(
            "claude runs paused until {} ({BREAKER_STREAK} automated execs in a row failed)",
            until.to_rfc3339()
        ),
        None,
    )
    .await?;
    sqlx::query(
        "INSERT INTO schema_meta (key, value) VALUES (?, ?)
         ON CONFLICT(key) DO UPDATE SET value = excluded.value",
    )
    .bind(BREAKER_MARKER_KEY)
    .bind(rows[0].0.to_string())
    .execute(pool)
    .await?;
    Ok(Some(format!(
        "try later: the last {BREAKER_STREAK} automated claude execs failed; paused until {} (failure breaker)",
        until.to_rfc3339()
    )))
}

/// Writes the outcome of the exec whose ledger row is `id`.
pub async fn finish(pool: &SqlitePool, id: i64, errored: bool) {
    let outcome = if errored { "error" } else { "ok" };
    if let Err(error) = sqlx::query("UPDATE claude_launches SET outcome = ? WHERE id = ?")
        .bind(outcome)
        .bind(id)
        .execute(pool)
        .await
    {
        tracing::warn!(%error, id, "claude exec outcome could not be recorded");
    }
}

/// Records outcome `error` for an admitted exec whose future is dropped before
/// [`LaunchGuard::finish`] (the wall-clock timeout, a cancel or an abort drop it mid-way), so no
/// ledger row stays running.
pub struct LaunchGuard {
    pool: SqlitePool,
    id: i64,
    armed: bool,
}

impl LaunchGuard {
    pub fn new(pool: SqlitePool, id: i64) -> Self {
        Self {
            pool,
            id,
            armed: true,
        }
    }

    /// Writes the outcome and disarms the guard.
    pub async fn finish(mut self, errored: bool) {
        self.armed = false;
        finish(&self.pool, self.id, errored).await;
    }
}

impl Drop for LaunchGuard {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        // No runtime (process teardown): nothing can write, and the row stays unfinished.
        let Ok(handle) = tokio::runtime::Handle::try_current() else {
            return;
        };
        let pool = self.pool.clone();
        let id = self.id;
        handle.spawn(async move {
            finish(&pool, id, true).await;
        });
    }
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

    #[tokio::test]
    async fn hourly_count_uses_created_at_index() {
        use sqlx::Row;
        let pool = crate::testdb::fresh_pool().await;
        let rows = sqlx::query(
            "EXPLAIN QUERY PLAN SELECT COUNT(*) FROM runs
              WHERE COALESCE(runner, 'claude') != 'codex' AND created_at > ?
                AND status != 'queued'
                AND (status NOT IN ('cancelled', 'failed') OR queued_reason IS NULL)",
        )
        .bind(at(2026, 7, 1, 11, 0).to_rfc3339())
        .fetch_all(&pool)
        .await
        .unwrap();
        let plan: Vec<String> = rows.iter().map(|r| r.get::<String, _>("detail")).collect();
        let joined = plan.join("\n");
        assert!(
            joined.contains("runs_by_created") || joined.contains("runs_search_cover"),
            "hourly count must use a created_at index: {joined}"
        );
        assert!(
            !plan.iter().any(|d| d.trim() == "SCAN runs"),
            "hourly count must not scan the table: {joined}"
        );
    }

    #[tokio::test]
    async fn hourly_cap_counts_fractional_second_stamps_by_text_order() {
        let pool = crate::testdb::fresh_pool().await;
        let now = at(2026, 7, 1, 12, 0);
        let window_start = now - Duration::hours(1);
        // Real stamps come from `to_rfc3339()` and may carry a fraction.
        let inside = window_start + Duration::seconds(1) + Duration::milliseconds(500);
        let outside = window_start - Duration::seconds(1) + Duration::milliseconds(500);
        for moment in [inside, outside] {
            sqlx::query(
                "INSERT INTO runs (prompt, status, mode, runner, created_at)
                 VALUES ('p', 'completed', 'real', 'claude', ?)",
            )
            .bind(moment.to_rfc3339())
            .execute(&pool)
            .await
            .unwrap();
        }
        // Only the inside row counts: cap 2 passes, cap 1 refuses.
        assert_eq!(gate(&pool, now, "claude", 2).await, Ok(()));
        assert!(gate(&pool, now, "claude", 1).await.is_err());
    }

    // --- the exec ledger (claude_launches) ---

    const OFF: Limits = Limits {
        max_per_hour: 0,
        max_per_day: 0,
    };

    /// One ledger row; `outcome` None = still running.
    async fn seed_launch(
        pool: &SqlitePool,
        at: DateTime<Utc>,
        user_turn: bool,
        outcome: Option<&str>,
    ) {
        sqlx::query(
            "INSERT INTO claude_launches (at, engine, user_turn, outcome) VALUES (?, 'claude', ?, ?)",
        )
        .bind(stamp(at))
        .bind(i64::from(user_turn))
        .bind(outcome)
        .execute(pool)
        .await
        .unwrap();
    }

    async fn ledger_rows(pool: &SqlitePool) -> i64 {
        count(pool, "claude_launches").await
    }

    #[tokio::test]
    async fn user_turn_is_exempt_but_recorded() {
        let pool = crate::testdb::fresh_pool().await;
        let now = at(2026, 7, 1, 12, 0);
        record_pause(&pool, now + Duration::hours(1)).await.unwrap();
        for minutes in [1, 2, 3] {
            seed_launch(&pool, now - Duration::minutes(minutes), false, Some("ok")).await;
        }
        let limits = Limits {
            max_per_hour: 1,
            max_per_day: 1,
        };

        // An automated exec is refused in this state ...
        assert!(admit(&pool, now, "claude", limits).await.is_err());
        // ... and a user turn is not, though it still leaves a row.
        let id = as_user_turn(admit(&pool, now, "claude", limits))
            .await
            .expect("a user turn is never refused")
            .expect("a claude exec gets a ledger row");

        let user_rows: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM claude_launches WHERE id = ? AND user_turn = 1",
        )
        .bind(id)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(user_rows, 1);
        assert_eq!(ledger_rows(&pool).await, 4);
    }

    #[tokio::test]
    async fn automated_exec_refused_while_paused() {
        let pool = crate::testdb::fresh_pool().await;
        let now = at(2026, 7, 1, 12, 0);
        record_pause(&pool, now + Duration::minutes(30))
            .await
            .unwrap();

        let refusal = admit(&pool, now, "claude", OFF).await.unwrap_err();

        assert!(refusal.starts_with("try later"), "{refusal}");
        assert_eq!(ledger_rows(&pool).await, 0);
    }

    #[tokio::test]
    async fn ledger_counts_execs_without_a_runs_row() {
        let pool = crate::testdb::fresh_pool().await;
        let now = at(2026, 7, 1, 12, 0);
        // Older than an hour: never counts.
        for _ in 0..5 {
            seed_launch(&pool, now - Duration::hours(2), false, Some("ok")).await;
        }
        for minutes in [10, 20, 30] {
            seed_launch(&pool, now - Duration::minutes(minutes), false, Some("ok")).await;
        }
        assert_eq!(count(&pool, "runs").await, 0, "no runs row anywhere");
        let hourly = Limits {
            max_per_hour: 3,
            max_per_day: 0,
        };

        let refusal = admit(&pool, now, "claude", hourly).await.unwrap_err();

        assert!(refusal.starts_with("try later"), "{refusal}");
        assert_eq!(ledger_rows(&pool).await, 8, "a refusal writes no row");
    }

    #[tokio::test]
    async fn daily_cap_refuses() {
        let pool = crate::testdb::fresh_pool().await;
        let now = at(2026, 7, 1, 12, 0);
        for hours in [2, 3, 4] {
            seed_launch(&pool, now - Duration::hours(hours), false, Some("ok")).await;
        }
        let daily = Limits {
            max_per_hour: 0,
            max_per_day: 3,
        };

        let refusal = admit(&pool, now, "claude", daily).await.unwrap_err();
        assert!(refusal.starts_with("try later"), "{refusal}");
        assert_eq!(ledger_rows(&pool).await, 3);

        // Cap 0 is off.
        assert!(admit(&pool, now, "claude", OFF).await.unwrap().is_some());
    }

    #[tokio::test]
    async fn failure_breaker_trips_at_10_of_10_and_resets_after_id() {
        let now = at(2026, 7, 1, 12, 0);

        // 10 errored of the last 10, all inside 15 minutes: trips a 15 minute pause, one feed line.
        let pool = crate::testdb::fresh_pool().await;
        for minutes in 1..=10 {
            seed_launch(
                &pool,
                now - Duration::minutes(minutes),
                false,
                Some("error"),
            )
            .await;
        }
        let refusal = admit(&pool, now, "claude", OFF).await.unwrap_err();
        assert!(refusal.starts_with("try later"), "{refusal}");
        assert_eq!(
            paused_until(&pool).await.unwrap(),
            Some(now + Duration::minutes(15))
        );
        assert_eq!(feed_lines(&pool).await, 1);
        assert_eq!(ledger_rows(&pool).await, 10, "the refusal writes no row");

        // The same failures do not re-trip once the pause is over (a success clears it here).
        clear_pause(&pool).await.unwrap();
        assert!(admit(&pool, now, "claude", OFF).await.unwrap().is_some());
        assert_eq!(paused_until(&pool).await.unwrap(), None);

        // 9 errored of 10 does not trip.
        let nine = crate::testdb::fresh_pool().await;
        seed_launch(&nine, now - Duration::minutes(11), false, Some("ok")).await;
        for minutes in 1..=9 {
            seed_launch(
                &nine,
                now - Duration::minutes(minutes),
                false,
                Some("error"),
            )
            .await;
        }
        assert!(admit(&nine, now, "claude", OFF).await.is_ok());

        // 10 of 10 spread over more than 15 minutes does not trip.
        let spread = crate::testdb::fresh_pool().await;
        for minutes in [2, 4, 6, 8, 10, 12, 14, 16, 18, 20] {
            seed_launch(
                &spread,
                now - Duration::minutes(minutes),
                false,
                Some("error"),
            )
            .await;
        }
        assert!(admit(&spread, now, "claude", OFF).await.is_ok());
    }

    #[tokio::test]
    async fn breaker_pause_survives_a_plan_pause_clear() {
        let pool = crate::testdb::fresh_pool().await;
        let now = at(2026, 7, 1, 12, 0);
        for minutes in 1..=10 {
            seed_launch(
                &pool,
                now - Duration::minutes(minutes),
                false,
                Some("error"),
            )
            .await;
        }
        let refusal = admit(&pool, now, "claude", OFF).await.unwrap_err();
        assert!(refusal.contains("failure breaker"), "{refusal}");
        assert!(!refusal.contains("plan limit"), "{refusal}");

        // The UsageOk path clears only the plan key: the breaker keeps its pause.
        clear_plan_pause(&pool).await.unwrap();

        let until = now + Duration::minutes(15);
        assert_eq!(paused_until(&pool).await.unwrap(), Some(until));
        let again = admit(&pool, now, "claude", OFF).await.unwrap_err();
        assert!(again.contains("failure breaker"), "{again}");
        assert!(gate(&pool, now, "claude", 0).await.is_err());

        // The later of the two wins and names itself.
        record_pause(&pool, now + Duration::hours(2)).await.unwrap();
        let plan = admit(&pool, now, "claude", OFF).await.unwrap_err();
        assert!(plan.contains("plan limit"), "{plan}");
        clear_plan_pause(&pool).await.unwrap();
        assert_eq!(paused_until(&pool).await.unwrap(), Some(until));
    }

    #[tokio::test]
    async fn gate_refuses_at_the_daily_ledger_cap() {
        let pool = crate::testdb::fresh_pool().await;
        let now = at(2026, 7, 1, 12, 0);
        for hours in [2, 3, 4] {
            seed_launch(&pool, now - Duration::hours(hours), false, Some("ok")).await;
        }
        // An older row does not count.
        seed_launch(&pool, now - Duration::hours(30), false, Some("ok")).await;

        assert_eq!(check(&pool, now, 0, 4).await.unwrap(), Ok(()));
        let refusal = check(&pool, now, 0, 3).await.unwrap().unwrap_err();
        assert!(refusal.starts_with("try later"), "{refusal}");
        // Cap 0 is off.
        assert_eq!(check(&pool, now, 0, 0).await.unwrap(), Ok(()));
    }

    #[tokio::test]
    async fn launches_since_uses_the_stamp_order_and_retention_prunes() {
        let pool = crate::testdb::fresh_pool().await;
        let now = at(2026, 7, 10, 12, 0);
        seed_launch(&pool, now - Duration::days(8), false, Some("ok")).await;
        seed_launch(&pool, now - Duration::minutes(30), false, Some("ok")).await;
        seed_launch(&pool, now - Duration::hours(2), false, Some("ok")).await;
        assert_eq!(
            launches_since(&pool, now - Duration::hours(1))
                .await
                .unwrap(),
            1
        );

        prune_ledger(&pool, now).await;

        assert_eq!(ledger_rows(&pool).await, 2, "only the 8 day old row goes");
    }

    #[tokio::test]
    async fn dropped_launch_guard_records_an_error_outcome() {
        let pool = crate::testdb::fresh_pool().await;
        let now = at(2026, 7, 1, 12, 0);
        let id = admit(&pool, now, "claude", OFF).await.unwrap().unwrap();

        drop(LaunchGuard::new(pool.clone(), id));

        let mut outcome: Option<String> = None;
        for _ in 0..50 {
            outcome = sqlx::query_scalar("SELECT outcome FROM claude_launches WHERE id = ?")
                .bind(id)
                .fetch_one(&pool)
                .await
                .unwrap();
            if outcome.is_some() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        assert_eq!(outcome.as_deref(), Some("error"));

        // A finished guard does not overwrite its outcome on drop.
        let id = admit(&pool, now, "claude", OFF).await.unwrap().unwrap();
        LaunchGuard::new(pool.clone(), id).finish(false).await;
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        let outcome: Option<String> =
            sqlx::query_scalar("SELECT outcome FROM claude_launches WHERE id = ?")
                .bind(id)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(outcome.as_deref(), Some("ok"));
    }

    #[tokio::test]
    async fn codex_and_uninstalled_pool_fail_open() {
        let pool = crate::testdb::fresh_pool().await;
        let now = at(2026, 7, 1, 12, 0);
        record_pause(&pool, now + Duration::hours(1)).await.unwrap();
        let tight = Limits {
            max_per_hour: 1,
            max_per_day: 1,
        };

        // Codex is never gated and gets no ledger row.
        assert_eq!(admit(&pool, now, "codex", tight).await, Ok(None));
        assert_eq!(ledger_rows(&pool).await, 0);

        // Nothing installed and nothing injected: the exec gate has no pool, so it admits.
        assert!(installed_pool().is_none());
    }
}
