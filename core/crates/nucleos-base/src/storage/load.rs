//! What the database is being asked to do, measured in the process: who holds the write lock and
//! for how long, how long callers wait for a connection, and which call sites hit "database is
//! locked" or a pool timeout.
//!
//! Spec `bd-forma-da-carga-design`, Fase 0 (M1, M3, M4, M5). Everything here is
//! best-effort bookkeeping: a failure to measure never fails the write it measures, and nothing
//! here holds a lock across an `.await`.
//!
//! Call sites are keyed by `file:line` of the caller (`#[track_caller]`), so a log line or a metric
//! names the code that asked, not the helper that ran.

use std::collections::BTreeMap;
use std::future::Future;
use std::panic::Location;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use serde::Serialize;
use sqlx::sqlite::SqlitePool;

/// A write transaction (or an autocommit write through a measured helper) that takes longer than
/// this is logged at WARN with its caller.
pub const LOCK_HOLD_WARN: Duration = Duration::from_millis(250);

/// A pool acquire (or a `begin_write`, which includes the wait for the write lock) that takes longer
/// than this is logged at WARN with its caller.
pub const ACQUIRE_WAIT_WARN: Duration = Duration::from_secs(1);

/// A read wrapped in [`tagged_read`] that takes longer than this is logged at WARN with its caller.
pub const SLOW_READ_WARN: Duration = Duration::from_secs(5);

/// How many distinct call sites the metrics keep. Sites past it are folded into [`OVERFLOW_SITE`],
/// so the map cannot grow without bound.
pub const MAX_SITES: usize = 256;

/// The key that call sites past [`MAX_SITES`] share.
pub const OVERFLOW_SITE: &str = "other";

/// The pseudo-pool that autocommit writes through `retry_write`/`settle_write` are counted under:
/// those helpers do not see the pool.
pub const AUTOCOMMIT_POOL: &str = "autocommit";

/// The key a call site goes by: `file:line`, with forward slashes whatever the host.
pub fn site_key(site: &Location<'_>) -> String {
    format!("{}:{}", site.file().replace('\\', "/"), site.line())
}

/// A name for a pool in the metrics. The shared pool is the only one with more than one connection;
/// the single-connection ones (background ingest, maintenance) are told apart by nothing else the
/// pool knows about itself, so they share a label.
pub fn pool_label(pool: &SqlitePool) -> &'static str {
    if pool.options().get_max_connections() > 1 {
        "shared"
    } else {
        "single"
    }
}

fn unix_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// Minutes since the Unix epoch, the bucket of the writes-per-minute counter.
pub fn now_minute() -> u64 {
    unix_secs() / 60
}

/// Days since the Unix epoch (UTC), the bucket of the "today" counters.
pub fn now_day() -> u64 {
    unix_secs() / 86_400
}

/// How long callers waited for a connection (or, for `begin_write`, for the write lock too).
/// Buckets are exclusive upper bounds; `timeout` counts waits that ended in `PoolTimedOut` and is
/// not also counted in a time bucket.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize)]
pub struct WaitHistogram {
    pub lt_10ms: u64,
    pub lt_100ms: u64,
    pub lt_1s: u64,
    pub lt_3s: u64,
    pub ge_3s: u64,
    pub timeout: u64,
}

impl WaitHistogram {
    pub fn observe(&mut self, waited: Duration) {
        let ms = waited.as_millis();
        let slot = if ms < 10 {
            &mut self.lt_10ms
        } else if ms < 100 {
            &mut self.lt_100ms
        } else if ms < 1_000 {
            &mut self.lt_1s
        } else if ms < 3_000 {
            &mut self.lt_3s
        } else {
            &mut self.ge_3s
        };
        *slot += 1;
    }

    pub fn observe_timeout(&mut self) {
        self.timeout += 1;
    }

    pub fn total(&self) -> u64 {
        self.lt_10ms + self.lt_100ms + self.lt_1s + self.lt_3s + self.ge_3s + self.timeout
    }
}

/// Per-pool counters.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize)]
pub struct PoolStats {
    pub acquire_wait: WaitHistogram,
    pub writes_total: u64,
    pub writes_this_minute: u64,
    pub writes_previous_minute: u64,
    #[serde(skip)]
    minute: u64,
}

impl PoolStats {
    /// Moves the per-minute counters to `minute`: the running one becomes the previous one if it
    /// was the minute just before, and is dropped if more time than that went by.
    fn roll(&mut self, minute: u64) {
        if minute == self.minute {
            return;
        }
        self.writes_previous_minute = if minute == self.minute + 1 {
            self.writes_this_minute
        } else {
            0
        };
        self.writes_this_minute = 0;
        self.minute = minute;
    }

    fn note_write(&mut self, minute: u64) {
        self.roll(minute);
        self.writes_this_minute += 1;
        self.writes_total += 1;
    }
}

/// Per-call-site counters.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize)]
pub struct SiteStats {
    pub locked_today: u64,
    pub pool_timeouts_today: u64,
    pub locked_total: u64,
    pub pool_timeouts_total: u64,
    /// Writes (transactions or autocommit statements) that held the lock past [`LOCK_HOLD_WARN`].
    pub holds_over_threshold: u64,
    pub longest_hold_ms: u64,
    #[serde(skip)]
    day: u64,
}

impl SiteStats {
    fn roll(&mut self, day: u64) {
        if day != self.day {
            self.locked_today = 0;
            self.pool_timeouts_today = 0;
            self.day = day;
        }
    }
}

/// What kind of transient database failure a call site hit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ErrorKind {
    /// SQLite's "database is locked" (SQLITE_BUSY).
    Locked,
    /// `sqlx::Error::PoolTimedOut`.
    PoolTimeout,
}

/// Which transient failure `error` is, or `None` for any other error.
pub fn classify(error: &sqlx::Error) -> Option<ErrorKind> {
    if matches!(error, sqlx::Error::PoolTimedOut) {
        Some(ErrorKind::PoolTimeout)
    } else if super::is_busy(error) {
        Some(ErrorKind::Locked)
    } else {
        None
    }
}

/// The last daily sample of the database's size (M5), kept for the health API.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct DbSample {
    pub taken_at_unix: u64,
    pub page_count: i64,
    pub freelist_count: i64,
    pub page_size: i64,
    pub db_bytes: u64,
    pub wal_bytes: u64,
    pub reclaimable_bytes: u64,
}

impl DbSample {
    pub fn from_stats(stats: &super::DatabaseStats) -> Self {
        Self {
            taken_at_unix: unix_secs(),
            page_count: stats.page_count,
            freelist_count: stats.freelist_count,
            page_size: stats.page_size,
            db_bytes: stats.db_bytes,
            wal_bytes: stats.wal_bytes,
            reclaimable_bytes: stats.reclaimable_bytes,
        }
    }
}

struct Inner {
    pools: BTreeMap<String, PoolStats>,
    sites: BTreeMap<String, SiteStats>,
    db_sample: Option<DbSample>,
}

/// The JSON the health API serves.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct LoadSnapshot {
    pub uptime_secs: u64,
    pub hold_warn_ms: u64,
    pub pools: BTreeMap<String, PoolStats>,
    pub sites: BTreeMap<String, SiteStats>,
    pub db_sample: Option<DbSample>,
}

/// The in-process counters. One lives for the whole process ([`global`]); tests build their own.
pub struct LoadMetrics {
    started: Instant,
    inner: Mutex<Inner>,
}

impl Default for LoadMetrics {
    fn default() -> Self {
        Self::new()
    }
}

impl LoadMetrics {
    pub fn new() -> Self {
        Self {
            started: Instant::now(),
            inner: Mutex::new(Inner {
                pools: BTreeMap::new(),
                sites: BTreeMap::new(),
                db_sample: None,
            }),
        }
    }

    /// Never held across an `.await` and never poisoned in practice; a poisoned lock is read
    /// through, because counters are not worth a panic.
    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    pub fn record_wait(&self, pool: &str, waited: Duration, timed_out: bool) {
        let mut inner = self.lock();
        let stats = inner.pools.entry(pool.to_string()).or_default();
        if timed_out {
            stats.acquire_wait.observe_timeout();
        } else {
            stats.acquire_wait.observe(waited);
        }
    }

    pub fn record_write(&self, pool: &str, minute: u64) {
        let mut inner = self.lock();
        inner
            .pools
            .entry(pool.to_string())
            .or_default()
            .note_write(minute);
    }

    fn with_site<R>(&self, key: &str, day: u64, f: impl FnOnce(&mut SiteStats) -> R) -> R {
        let mut inner = self.lock();
        let key = if inner.sites.contains_key(key) || inner.sites.len() < MAX_SITES {
            key
        } else {
            OVERFLOW_SITE
        };
        let stats = inner.sites.entry(key.to_string()).or_default();
        stats.roll(day);
        f(stats)
    }

    pub fn record_error(&self, site: &str, kind: ErrorKind, day: u64) {
        self.with_site(site, day, |stats| match kind {
            ErrorKind::Locked => {
                stats.locked_today += 1;
                stats.locked_total += 1;
            }
            ErrorKind::PoolTimeout => {
                stats.pool_timeouts_today += 1;
                stats.pool_timeouts_total += 1;
            }
        });
    }

    /// Records how long `site` held the write lock; `over` says it passed the threshold in force.
    pub fn record_hold(&self, site: &str, held: Duration, over: bool) {
        self.with_site(site, now_day(), |stats| {
            if over {
                stats.holds_over_threshold += 1;
            }
            stats.longest_hold_ms = stats.longest_hold_ms.max(held.as_millis() as u64);
        });
    }

    pub fn set_db_sample(&self, sample: DbSample) {
        self.lock().db_sample = Some(sample);
    }

    /// The counters as of `minute` and `day`, with the rolling ones brought up to date.
    pub fn snapshot_at(&self, minute: u64, day: u64) -> LoadSnapshot {
        let inner = self.lock();
        let pools = inner
            .pools
            .iter()
            .map(|(name, stats)| {
                let mut stats = stats.clone();
                stats.roll(minute);
                (name.clone(), stats)
            })
            .collect();
        let sites = inner
            .sites
            .iter()
            .map(|(name, stats)| {
                let mut stats = stats.clone();
                stats.roll(day);
                (name.clone(), stats)
            })
            .collect();
        LoadSnapshot {
            uptime_secs: self.started.elapsed().as_secs(),
            hold_warn_ms: LOCK_HOLD_WARN.as_millis() as u64,
            pools,
            sites,
            db_sample: inner.db_sample.clone(),
        }
    }

    pub fn snapshot_now(&self) -> LoadSnapshot {
        self.snapshot_at(now_minute(), now_day())
    }
}

/// The process-wide counters.
pub fn global() -> &'static LoadMetrics {
    static GLOBAL: OnceLock<LoadMetrics> = OnceLock::new();
    GLOBAL.get_or_init(LoadMetrics::new)
}

/// The process-wide counters as the JSON the health API serves.
pub fn snapshot_json() -> serde_json::Value {
    serde_json::to_value(global().snapshot_now()).unwrap_or(serde_json::Value::Null)
}

/// Counts `error` against `site` when it is a lock or pool-timeout failure; any other error is
/// ignored. For callers that handle their own retries.
pub fn note_error(site: &Location<'_>, error: &sqlx::Error) {
    if let Some(kind) = classify(error) {
        global().record_error(&site_key(site), kind, now_day());
    }
}

/// [`note_error`] with the caller's own location.
#[track_caller]
pub fn note_error_here(error: &sqlx::Error) {
    note_error(Location::caller(), error);
}

/// Records one wait for a connection (or for a write transaction) and warns when it was long.
pub(crate) fn note_wait(
    pool: &'static str,
    site: &Location<'_>,
    waited: Duration,
    error: Option<&sqlx::Error>,
) {
    let timed_out = matches!(error, Some(sqlx::Error::PoolTimedOut));
    global().record_wait(pool, waited, timed_out);
    if let Some(error) = error {
        note_error(site, error);
    }
    if waited > ACQUIRE_WAIT_WARN {
        tracing::warn!(
            pool,
            caller = %site_key(site),
            waited_ms = waited.as_millis() as u64,
            timed_out,
            "storage: slow wait for a database connection"
        );
    }
}

/// [`SqlitePool::acquire`] that records the wait per pool, counts timeouts per caller and warns on
/// a wait past [`ACQUIRE_WAIT_WARN`], naming the caller. Use it where a long-lived connection is
/// taken by hand.
#[track_caller]
pub fn acquire_tracked(
    pool: &SqlitePool,
) -> impl Future<Output = Result<sqlx::pool::PoolConnection<sqlx::Sqlite>, sqlx::Error>> {
    acquire_at(pool, Location::caller())
}

async fn acquire_at(
    pool: &SqlitePool,
    site: &'static Location<'static>,
) -> Result<sqlx::pool::PoolConnection<sqlx::Sqlite>, sqlx::Error> {
    let started = Instant::now();
    let result = pool.acquire().await;
    note_wait(
        pool_label(pool),
        site,
        started.elapsed(),
        result.as_ref().err(),
    );
    result
}

/// Logs at WARN, with the caller, when dropped after `threshold` or more: whether the wrapped
/// future finished or was cancelled, so a read that hangs and is then abandoned still leaves a line.
struct SlowWatch {
    site: &'static Location<'static>,
    started: Instant,
    threshold: Duration,
}

impl Drop for SlowWatch {
    fn drop(&mut self) {
        let elapsed = self.started.elapsed();
        if elapsed > self.threshold {
            tracing::warn!(
                caller = %site_key(self.site),
                elapsed_ms = elapsed.as_millis() as u64,
                "storage: slow read"
            );
        }
    }
}

/// Runs `fut`, and warns with `site` when it ran longer than `threshold`.
pub async fn watched<F: Future>(
    site: &'static Location<'static>,
    threshold: Duration,
    fut: F,
) -> F::Output {
    let _watch = SlowWatch {
        site,
        started: Instant::now(),
        threshold,
    };
    fut.await
}

/// Wraps a read so that, past [`SLOW_READ_WARN`], the slow-statement log carries the caller (the
/// sqlx warning names the SQL, not the code that issued it).
///
/// `tagged_read(sqlx::query_scalar(SQL).fetch_one(&pool)).await`
#[track_caller]
pub fn tagged_read<F: Future>(fut: F) -> impl Future<Output = F::Output> {
    watched(Location::caller(), SLOW_READ_WARN, fut)
}

/// Runs one autocommit write, records how long it took against `site`, and warns past `threshold`.
/// A lock or pool-timeout failure is counted against `site` too.
pub(crate) async fn measured_write<T>(
    site: &'static Location<'static>,
    threshold: Duration,
    fut: impl Future<Output = Result<T, sqlx::Error>>,
) -> Result<T, sqlx::Error> {
    let started = Instant::now();
    let result = fut.await;
    let held = started.elapsed();
    let over = held > threshold;
    crate::write_latency::record(held);
    let metrics = global();
    metrics.record_write(AUTOCOMMIT_POOL, now_minute());
    metrics.record_hold(&site_key(site), held, over);
    if over {
        tracing::warn!(
            caller = %site_key(site),
            held_ms = held.as_millis() as u64,
            "storage: autocommit write held the write lock past the threshold"
        );
    }
    if let Err(error) = &result {
        note_error(site, error);
    }
    result
}

/// How a measured write transaction ended.
const ENDED_BY_COMMIT: &str = "commit";
const ENDED_BY_ROLLBACK: &str = "rollback";

fn finish_hold(
    ended: &AtomicBool,
    started: Instant,
    site: &'static Location<'static>,
    threshold: Duration,
    pool: &'static str,
    how: &'static str,
) {
    // The hooks stay on the connection after the transaction they were set for; only the first
    // one to fire is that transaction's end.
    if ended.swap(true, Ordering::AcqRel) {
        return;
    }
    let held = started.elapsed();
    let over = held > threshold;
    crate::write_latency::record(held);
    global().record_hold(&site_key(site), held, over);
    if over {
        tracing::warn!(
            pool,
            caller = %site_key(site),
            held_ms = held.as_millis() as u64,
            ended_by = how,
            "storage: write transaction held the write lock past the threshold"
        );
    }
}

/// Starts measuring how long `tx` holds the write lock, from now until SQLite commits or rolls it
/// back. SQLite's commit and rollback hooks do the stopping, so it covers `commit`, `rollback` and
/// the rollback a dropped transaction queues, with no wrapper type for callers to see.
///
/// The commit hook runs just before the commit completes, so the measure leaves out the commit's
/// own write. Best effort: if the hooks cannot be set the transaction is simply not measured.
/// Cancellation-safe: the one `.await` comes after `BEGIN`, and a drop there rolls back as ever.
pub(crate) async fn arm_hold(
    tx: &mut sqlx::Transaction<'static, sqlx::Sqlite>,
    pool: &'static str,
    site: &'static Location<'static>,
    threshold: Duration,
) {
    let started = Instant::now();
    let ended = Arc::new(AtomicBool::new(false));
    let on_commit = {
        let ended = Arc::clone(&ended);
        move || {
            finish_hold(&ended, started, site, threshold, pool, ENDED_BY_COMMIT);
            // sqlx maps `true` to "let the commit through".
            true
        }
    };
    let on_rollback = move || {
        finish_hold(&ended, started, site, threshold, pool, ENDED_BY_ROLLBACK);
    };
    match tx.lock_handle().await {
        Ok(mut handle) => {
            handle.set_commit_hook(on_commit);
            handle.set_rollback_hook(on_rollback);
        }
        Err(error) => {
            tracing::debug!(%error, "storage: could not arm the write-lock hold measure");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_histogram_puts_each_wait_in_its_bucket() {
        let mut histogram = WaitHistogram::default();
        for ms in [0, 9, 10, 99, 100, 999, 1_000, 2_999, 3_000, 60_000] {
            histogram.observe(Duration::from_millis(ms));
        }
        histogram.observe_timeout();
        assert_eq!(
            histogram,
            WaitHistogram {
                lt_10ms: 2,
                lt_100ms: 2,
                lt_1s: 2,
                lt_3s: 2,
                ge_3s: 2,
                timeout: 1,
            }
        );
        assert_eq!(histogram.total(), 11);
    }

    #[test]
    fn a_timed_out_wait_counts_only_as_a_timeout() {
        let metrics = LoadMetrics::new();
        metrics.record_wait("shared", Duration::from_secs(3), true);
        metrics.record_wait("shared", Duration::from_millis(5), false);
        let snapshot = metrics.snapshot_at(0, 0);
        let histogram = &snapshot.pools["shared"].acquire_wait;
        assert_eq!(histogram.timeout, 1);
        assert_eq!(histogram.lt_10ms, 1);
        assert_eq!(histogram.ge_3s, 0);
    }

    #[test]
    fn writes_per_minute_roll_over() {
        let metrics = LoadMetrics::new();
        metrics.record_write("shared", 100);
        metrics.record_write("shared", 100);
        metrics.record_write("shared", 101);
        let at_101 = metrics.snapshot_at(101, 0);
        assert_eq!(at_101.pools["shared"].writes_this_minute, 1);
        assert_eq!(at_101.pools["shared"].writes_previous_minute, 2);
        assert_eq!(at_101.pools["shared"].writes_total, 3);
        // A quiet stretch: nothing is left to call "the previous minute".
        let at_200 = metrics.snapshot_at(200, 0);
        assert_eq!(at_200.pools["shared"].writes_this_minute, 0);
        assert_eq!(at_200.pools["shared"].writes_previous_minute, 0);
        assert_eq!(at_200.pools["shared"].writes_total, 3);
    }

    #[test]
    fn errors_are_counted_per_site_and_the_daily_count_resets() {
        let metrics = LoadMetrics::new();
        metrics.record_error("a.rs:1", ErrorKind::Locked, 10);
        metrics.record_error("a.rs:1", ErrorKind::Locked, 10);
        metrics.record_error("a.rs:1", ErrorKind::PoolTimeout, 10);
        metrics.record_error("b.rs:2", ErrorKind::Locked, 10);
        let same_day = metrics.snapshot_at(0, 10);
        assert_eq!(same_day.sites["a.rs:1"].locked_today, 2);
        assert_eq!(same_day.sites["a.rs:1"].pool_timeouts_today, 1);
        assert_eq!(same_day.sites["b.rs:2"].locked_today, 1);
        let next_day = metrics.snapshot_at(0, 11);
        assert_eq!(next_day.sites["a.rs:1"].locked_today, 0);
        assert_eq!(next_day.sites["a.rs:1"].locked_total, 2);
        assert_eq!(next_day.sites["a.rs:1"].pool_timeouts_total, 1);
    }

    #[test]
    fn sites_past_the_cap_share_one_entry() {
        let metrics = LoadMetrics::new();
        for n in 0..(MAX_SITES + 10) {
            metrics.record_error(&format!("s.rs:{n}"), ErrorKind::Locked, 1);
        }
        let snapshot = metrics.snapshot_at(0, 1);
        assert_eq!(snapshot.sites.len(), MAX_SITES + 1);
        assert_eq!(snapshot.sites[OVERFLOW_SITE].locked_total, 10);
    }

    #[test]
    fn holds_keep_the_longest_and_count_the_ones_over_the_threshold() {
        let metrics = LoadMetrics::new();
        metrics.record_hold("a.rs:1", Duration::from_millis(30), false);
        metrics.record_hold("a.rs:1", Duration::from_millis(900), true);
        metrics.record_hold("a.rs:1", Duration::from_millis(300), true);
        let snapshot = metrics.snapshot_at(0, now_day());
        assert_eq!(snapshot.sites["a.rs:1"].longest_hold_ms, 900);
        assert_eq!(snapshot.sites["a.rs:1"].holds_over_threshold, 2);
    }

    #[test]
    fn the_snapshot_json_has_the_documented_shape() {
        let metrics = LoadMetrics::new();
        metrics.record_wait("shared", Duration::from_millis(50), false);
        metrics.record_write("shared", 5);
        metrics.record_error("a.rs:1", ErrorKind::Locked, 3);
        metrics.set_db_sample(DbSample {
            taken_at_unix: 1,
            page_count: 2,
            freelist_count: 3,
            page_size: 4096,
            db_bytes: 5,
            wal_bytes: 6,
            reclaimable_bytes: 7,
        });
        let json = serde_json::to_value(metrics.snapshot_at(5, 3)).unwrap();
        assert_eq!(json["hold_warn_ms"], 250);
        assert!(json["uptime_secs"].is_u64());
        assert_eq!(json["pools"]["shared"]["acquire_wait"]["lt_100ms"], 1);
        assert_eq!(json["pools"]["shared"]["acquire_wait"]["timeout"], 0);
        assert_eq!(json["pools"]["shared"]["writes_this_minute"], 1);
        assert_eq!(json["pools"]["shared"]["writes_total"], 1);
        assert_eq!(json["sites"]["a.rs:1"]["locked_today"], 1);
        assert_eq!(json["sites"]["a.rs:1"]["pool_timeouts_total"], 0);
        assert_eq!(json["db_sample"]["page_size"], 4096);
        // The bookkeeping fields stay out of the JSON.
        assert!(json["pools"]["shared"].get("minute").is_none());
        assert!(json["sites"]["a.rs:1"].get("day").is_none());
        // An empty registry still has every top-level key.
        let empty = serde_json::to_value(LoadMetrics::new().snapshot_at(0, 0)).unwrap();
        assert!(empty["pools"].as_object().unwrap().is_empty());
        assert!(empty["db_sample"].is_null());
    }

    #[test]
    fn classify_tells_a_pool_timeout_from_other_errors() {
        assert_eq!(
            classify(&sqlx::Error::PoolTimedOut),
            Some(ErrorKind::PoolTimeout)
        );
        assert_eq!(classify(&sqlx::Error::RowNotFound), None);
    }

    #[test]
    fn site_keys_use_forward_slashes() {
        let site = Location::caller();
        let key = site_key(site);
        assert!(!key.contains('\\'), "{key}");
        assert!(key.ends_with(&format!(":{}", site.line())), "{key}");
    }

    #[tokio::test]
    async fn a_slow_autocommit_write_is_recorded_against_its_caller() {
        let site = Location::caller();
        let key = site_key(site);
        let result: Result<u8, sqlx::Error> =
            measured_write(site, Duration::from_millis(1), async {
                tokio::time::sleep(Duration::from_millis(20)).await;
                Ok(7)
            })
            .await;
        assert_eq!(result.unwrap(), 7);
        let snapshot = global().snapshot_now();
        assert_eq!(snapshot.sites[&key].holds_over_threshold, 1);
        assert!(snapshot.sites[&key].longest_hold_ms >= 1);

        let quick: Result<u8, sqlx::Error> =
            measured_write(site, Duration::from_secs(60), async { Ok(1) }).await;
        assert_eq!(quick.unwrap(), 1);
        assert_eq!(
            global().snapshot_now().sites[&key].holds_over_threshold,
            1,
            "a write under the threshold is not counted as over it"
        );
    }

    #[tokio::test]
    async fn a_pool_timeout_in_a_measured_write_is_counted_for_its_caller() {
        let site = Location::caller();
        let key = site_key(site);
        let result: Result<(), sqlx::Error> = measured_write(site, LOCK_HOLD_WARN, async {
            Err(sqlx::Error::PoolTimedOut)
        })
        .await;
        assert!(result.is_err());
        let snapshot = global().snapshot_now();
        assert_eq!(snapshot.sites[&key].pool_timeouts_total, 1);
        assert_eq!(snapshot.sites[&key].locked_total, 0);
    }
}
