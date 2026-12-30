//! Telemetry store (spec 13.1-13.2): the in-memory ring of probe samples and its downsampled,
//! capped persistence in `resources.db`.
//!
//! # Public surface
//!
//! The caller owns one [`Telemetry`] and the pool from [`super::samples_db::open`]. Nothing here
//! spawns a task or keeps a timer; every time-dependent call takes `now` (Unix seconds).
//!
//! * [`Telemetry::restore`]: once at startup, reloads the last hour from the persisted minutes.
//!   It never fails; missing or unreadable data leaves the ring as it was.
//! * [`Telemetry::push`]: after each probe read. In memory only. A sample with no value is not
//!   stored, so "unknown" is a gap, never a zero.
//! * [`Telemetry::flush`]: every 60 s. Writes the finished minutes (min/avg/max) in one
//!   transaction; after an error the same minutes are retried by the next call, while the ring
//!   still holds them. A sample pushed for an already flushed minute is not persisted.
//! * [`compact`]: every hour. Moves expired minutes to the coarser layers and applies the size
//!   cap ([`DEFAULT_CAP_BYTES`]).
//! * [`Telemetry::query`]: the data of `GET /resources/series`.

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::sync::{Mutex, MutexGuard, PoisonError};

use serde::{Deserialize, Serialize};
use sqlx::{Row, SqlitePool};

use super::probe::{Sample, SeriesId, series};
use crate::storage::begin_write;

const MINUTE: i64 = 60;
const QUARTER: i64 = 15 * MINUTE;
const HOUR: i64 = 60 * MINUTE;
const DAY: i64 = 24 * HOUR;
const M1_KEEP: i64 = 7 * DAY;
const M15_KEEP: i64 = 90 * DAY;
const D1_KEEP: i64 = 2 * 365 * DAY;

/// The hard cap of the persisted telemetry (spec 13.2).
pub const DEFAULT_CAP_BYTES: u64 = 64 * 1024 * 1024;
/// The most points one query returns; the newest ones win.
pub const MAX_POINTS: usize = 2000;
/// Estimated bytes of one row besides its series and scope text.
const ROW_OVERHEAD: i64 = 48;
/// The series the size cap gives up last; every other one is optional.
const CORE_SERIES: [&str; 5] = [
    series::RAM_FREE_MB,
    series::COMMIT_USED_MB,
    series::COMMIT_LIMIT_MB,
    series::CPU_PCT,
    series::DISK_FREE_GB,
];

/// One ring entry: a live reading (`n` = 1) or a restored minute.
#[derive(Clone, Copy)]
struct Point {
    at: i64,
    min: f64,
    avg: f64,
    max: f64,
    n: i64,
}

#[derive(Default)]
struct Ring {
    series: HashMap<SeriesId, VecDeque<Point>>,
    /// Minutes before this instant are already in the database.
    persisted_until: i64,
}

/// The resolution of a query.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Resolution {
    /// The in-memory samples of the last hour, at native cadence.
    Ring,
    M1,
    M15,
    D1,
}

/// What to read. `scope` absent means every scope; `to` defaults to `now`, `from` to one hour
/// before `to`; `resolution` defaults to the finest one that covers `from` within [`MAX_POINTS`].
#[derive(Clone, Debug)]
pub struct SeriesQuery {
    pub series: String,
    pub scope: Option<String>,
    pub from: Option<i64>,
    pub to: Option<i64>,
    pub resolution: Option<Resolution>,
}

/// One point; `at` is the sample time (ring) or the start of its bucket.
#[derive(Clone, PartialEq, Debug, Serialize)]
pub struct SeriesPoint {
    pub at: i64,
    pub scope: String,
    pub min: f64,
    pub avg: f64,
    pub max: f64,
}

/// The answer to a query, points in ascending `at` order.
#[derive(Clone, Debug, Serialize)]
pub struct SeriesResult {
    pub resolution: Resolution,
    pub points: Vec<SeriesPoint>,
    /// Older points were left out to respect [`MAX_POINTS`].
    pub truncated: bool,
}

/// The ring and the persistence watermark.
#[derive(Default)]
pub struct Telemetry {
    ring: Mutex<Ring>,
}

impl Telemetry {
    pub fn new() -> Self {
        Self::default()
    }

    fn lock(&self) -> MutexGuard<'_, Ring> {
        // Every update leaves the ring usable, so a poisoned lock is not a reason to stop.
        self.ring.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Adds a reading to the ring and drops what of its series is now over an hour old.
    pub fn push(&self, sample: &Sample) {
        let Some(value) = sample.value.filter(|v| v.is_finite()) else {
            return;
        };
        let mut ring = self.lock();
        let points = ring.series.entry(sample.series.clone()).or_default();
        while points.front().is_some_and(|p| p.at <= sample.at - HOUR) {
            points.pop_front();
        }
        points.push_back(Point {
            at: sample.at,
            min: value,
            avg: value,
            max: value,
            n: 1,
        });
    }

    /// Persists every minute that ended before `now`. Returns how many rows were written.
    pub async fn flush(&self, pool: &SqlitePool, now: i64) -> sqlx::Result<usize> {
        let end = now - now.rem_euclid(MINUTE);
        let rows = {
            let mut ring = self.lock();
            // The clock went back: carry on from the new time.
            ring.persisted_until = ring.persisted_until.min(end);
            let start = ring.persisted_until;
            let mut rows: BTreeMap<(i64, SeriesId), Point> = BTreeMap::new();
            for (id, points) in &ring.series {
                for p in points.iter().filter(|p| p.at >= start && p.at < end) {
                    let at = p.at - p.at.rem_euclid(MINUTE);
                    rows.entry((at, id.clone()))
                        .and_modify(|row| {
                            let n = row.n + p.n;
                            row.avg = (row.avg * row.n as f64 + p.avg * p.n as f64) / n as f64;
                            row.min = row.min.min(p.min);
                            row.max = row.max.max(p.max);
                            row.n = n;
                        })
                        .or_insert(Point { at, ..*p });
                }
            }
            rows
        };
        if !rows.is_empty() {
            let mut tx = begin_write(pool).await?;
            for ((at, id), p) in &rows {
                // Replace, not merge: writing a minute twice must not count it twice.
                sqlx::query(
                    "INSERT OR REPLACE INTO resource_samples \
                     (at, series, scope, layer, value, min_value, max_value, n) \
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
                )
                .bind(at)
                .bind(id.name.as_ref())
                .bind(&id.scope)
                .bind(MINUTE)
                .bind(p.avg)
                .bind(p.min)
                .bind(p.max)
                .bind(p.n)
                .execute(&mut *tx)
                .await?;
            }
            tx.commit().await?;
        }
        self.lock().persisted_until = end;
        Ok(rows.len())
    }

    /// Reloads the persisted minutes of the hour before `now` into the ring. Unreadable rows are
    /// skipped and a failing database restores nothing. Returns how many points were added.
    pub async fn restore(&self, pool: &SqlitePool, now: i64) -> usize {
        let from = now - HOUR;
        let rows = sqlx::query(
            "SELECT at, series, scope, value, min_value, max_value, n FROM resource_samples \
             WHERE layer = ?1 AND at >= ?2 AND at <= ?3 ORDER BY at",
        )
        .bind(MINUTE)
        .bind(from - from.rem_euclid(MINUTE))
        .bind(now)
        .fetch_all(pool)
        .await;
        let rows = match rows {
            Ok(rows) => rows,
            Err(err) => {
                tracing::warn!(error = %err, "resources: telemetry not restored");
                return 0;
            }
        };
        let decode = |row: &sqlx::sqlite::SqliteRow| -> sqlx::Result<(SeriesId, Point)> {
            let id = SeriesId::scoped(
                row.try_get::<String, _>("series")?,
                row.try_get::<String, _>("scope")?,
            );
            let point = Point {
                at: row.try_get("at")?,
                min: row.try_get("min_value")?,
                avg: row.try_get("value")?,
                max: row.try_get("max_value")?,
                n: row.try_get("n")?,
            };
            Ok((id, point))
        };
        let mut restored: HashMap<SeriesId, Vec<Point>> = HashMap::new();
        for (id, p) in rows.iter().filter_map(|row| decode(row).ok()) {
            if p.n > 0 && [p.min, p.avg, p.max].iter().all(|v| v.is_finite()) {
                restored.entry(id).or_default().push(p);
            }
        }
        let mut added = 0;
        let mut ring = self.lock();
        for (id, older) in restored {
            if let Some(last) = older.last() {
                ring.persisted_until = ring.persisted_until.max(last.at + MINUTE);
            }
            let points = ring.series.entry(id).or_default();
            let first_live = points.front().map_or(i64::MAX, |p| p.at);
            for p in older.into_iter().rev().filter(|p| p.at < first_live) {
                points.push_front(p);
                added += 1;
            }
        }
        added
    }

    /// Reads one series. The persisted resolutions include finer rows not yet compacted, and do
    /// not include the minute still being collected.
    pub async fn query(
        &self,
        pool: &SqlitePool,
        query: &SeriesQuery,
        now: i64,
    ) -> sqlx::Result<SeriesResult> {
        let to = query.to.unwrap_or(now);
        let from = query.from.unwrap_or_else(|| to.saturating_sub(HOUR));
        let resolution = query
            .resolution
            .unwrap_or_else(|| default_resolution(from, to, now));
        let width = match resolution {
            Resolution::Ring => None,
            Resolution::M1 => Some(MINUTE),
            Resolution::M15 => Some(QUARTER),
            Resolution::D1 => Some(DAY),
        };
        // Newest first until the bound is applied.
        let mut points = match width {
            None => self.ring_points(query, from.max(now - HOUR), to),
            Some(width) => sqlx::query(
                "SELECT at / ?1 * ?1 AS bucket, scope, MIN(min_value) AS low, \
                     SUM(value * n) / SUM(n) AS mean, MAX(max_value) AS high \
                     FROM resource_samples \
                     WHERE series = ?2 AND (?3 IS NULL OR scope = ?3) AND layer <= ?1 \
                     AND at >= ?4 AND at <= ?5 \
                     GROUP BY scope, bucket ORDER BY bucket DESC, scope LIMIT ?6",
            )
            .bind(width)
            .bind(&query.series)
            .bind(query.scope.as_deref())
            .bind(from.saturating_sub(from.rem_euclid(width)))
            .bind(to)
            .bind(MAX_POINTS as i64 + 1)
            .fetch_all(pool)
            .await?
            .iter()
            .map(|row| {
                Ok(SeriesPoint {
                    at: row.try_get("bucket")?,
                    scope: row.try_get("scope")?,
                    min: row.try_get("low")?,
                    avg: row.try_get("mean")?,
                    max: row.try_get("high")?,
                })
            })
            .collect::<sqlx::Result<Vec<_>>>()?,
        };
        let truncated = points.len() > MAX_POINTS;
        points.truncate(MAX_POINTS);
        points.reverse();
        Ok(SeriesResult {
            resolution,
            points,
            truncated,
        })
    }

    /// The ring's points of a query, newest first.
    fn ring_points(&self, query: &SeriesQuery, from: i64, to: i64) -> Vec<SeriesPoint> {
        let mut found = Vec::new();
        for (id, points) in &self.lock().series {
            if id.name != query.series.as_str()
                || query.scope.as_ref().is_some_and(|s| *s != id.scope)
            {
                continue;
            }
            found.extend(
                points
                    .iter()
                    .filter(|p| p.at >= from && p.at <= to)
                    .map(|p| SeriesPoint {
                        at: p.at,
                        scope: id.scope.clone(),
                        min: p.min,
                        avg: p.avg,
                        max: p.max,
                    }),
            );
        }
        found.sort_by(|a, b| b.at.cmp(&a.at).then_with(|| a.scope.cmp(&b.scope)));
        found
    }
}

fn default_resolution(from: i64, to: i64, now: i64) -> Resolution {
    let fits = |width: i64| to.saturating_sub(from) / width < MAX_POINTS as i64;
    if from >= now - HOUR {
        Resolution::Ring
    } else if from >= now - M1_KEEP && fits(MINUTE) {
        Resolution::M1
    } else if from >= now - M15_KEEP && fits(QUARTER) {
        Resolution::M15
    } else {
        Resolution::D1
    }
}

/// What one [`compact`] pass removed.
#[derive(Clone, Copy, Default, PartialEq, Eq, Debug)]
pub struct Compacted {
    /// Rows past their layer's retention (the finer ones were aggregated first).
    pub expired: u64,
    /// Rows cut to get under the size cap.
    pub capped: u64,
}

/// Aggregates minutes older than 7 days into 15-minute rows and those older than 90 days into
/// daily rows, drops daily rows older than 2 years, then enforces `cap_bytes`. Only whole
/// buckets move, each aggregated and deleted in one transaction, so repeating a pass is safe.
pub async fn compact(pool: &SqlitePool, now: i64, cap_bytes: u64) -> sqlx::Result<Compacted> {
    let mut done = Compacted::default();
    let mut tx = begin_write(pool).await?;
    for (fine, coarse, keep) in [(MINUTE, QUARTER, M1_KEEP), (QUARTER, DAY, M15_KEEP)] {
        let cut = (now - keep) - (now - keep).rem_euclid(coarse);
        sqlx::query(
            "INSERT INTO resource_samples \
             (at, series, scope, layer, value, min_value, max_value, n) \
             SELECT at / ?2 * ?2, series, scope, ?2, SUM(value * n) / SUM(n), \
                    MIN(min_value), MAX(max_value), SUM(n) \
             FROM resource_samples WHERE layer = ?1 AND at < ?3 \
             GROUP BY series, scope, at / ?2 \
             ON CONFLICT (series, scope, at, layer) DO UPDATE SET \
                 value = (value * n + excluded.value * excluded.n) / (n + excluded.n), \
                 min_value = MIN(min_value, excluded.min_value), \
                 max_value = MAX(max_value, excluded.max_value), \
                 n = n + excluded.n",
        )
        .bind(fine)
        .bind(coarse)
        .bind(cut)
        .execute(&mut *tx)
        .await?;
        done.expired += sqlx::query("DELETE FROM resource_samples WHERE layer = ?1 AND at < ?2")
            .bind(fine)
            .bind(cut)
            .execute(&mut *tx)
            .await?
            .rows_affected();
    }
    done.expired += sqlx::query("DELETE FROM resource_samples WHERE layer = ?1 AND at < ?2")
        .bind(DAY)
        .bind(now - D1_KEEP)
        .execute(&mut *tx)
        .await?
        .rows_affected();
    tx.commit().await?;
    done.capped = enforce_cap(pool, cap_bytes).await?;
    Ok(done)
}

/// The estimated bytes and the row count of the telemetry table.
async fn usage(pool: &SqlitePool) -> sqlx::Result<(i64, i64)> {
    sqlx::query_as(
        "SELECT COALESCE(SUM(LENGTH(series) + LENGTH(scope) + ?1), 0), COUNT(*) \
         FROM resource_samples",
    )
    .bind(ROW_OVERHEAD)
    .fetch_one(pool)
    .await
}

/// Deletes the oldest rows until the estimate fits: minute rows first, then optional series,
/// and only then whatever is left.
async fn enforce_cap(pool: &SqlitePool, cap_bytes: u64) -> sqlx::Result<u64> {
    let cap = i64::try_from(cap_bytes).unwrap_or(i64::MAX);
    let core = CORE_SERIES.map(|name| format!("'{name}'")).join(", ");
    let tiers = [
        format!("layer = {MINUTE}"),
        format!("series NOT IN ({core})"),
        "1".to_string(),
    ];
    let mut removed = 0;
    for tier in tiers {
        let sql = format!(
            "DELETE FROM resource_samples WHERE (series, scope, at, layer) IN (\
             SELECT series, scope, at, layer FROM resource_samples WHERE {tier} \
             ORDER BY at LIMIT ?1)"
        );
        loop {
            let (bytes, rows) = usage(pool).await?;
            if bytes <= cap || rows == 0 {
                return Ok(removed);
            }
            let average = (bytes / rows).max(1);
            let excess = (bytes - cap + average - 1) / average;
            let cut = sqlx::query(sqlx::AssertSqlSafe(sql.clone()))
                .bind(excess)
                .execute(pool)
                .await?
                .rows_affected();
            if cut == 0 {
                break;
            }
            removed += cut;
        }
    }
    Ok(removed)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::resources::samples_db;

    /// Day-aligned, so every bucket boundary is predictable.
    const NOW: i64 = 1000 * DAY;

    async fn db() -> (tempfile::TempDir, SqlitePool) {
        let dir = tempfile::tempdir().unwrap();
        let pool = samples_db::open(dir.path()).await.unwrap();
        (dir, pool)
    }

    fn reading(name: &'static str, value: f64, at: i64) -> Sample {
        Sample::known(SeriesId::global(name), value, at, "test")
    }

    fn ask(name: &str, from: i64, resolution: Resolution) -> SeriesQuery {
        SeriesQuery {
            series: name.to_string(),
            scope: None,
            from: Some(from),
            to: None,
            resolution: Some(resolution),
        }
    }

    async fn rows(pool: &SqlitePool) -> Vec<(String, i64, i64, f64, f64, f64, i64)> {
        sqlx::query_as(
            "SELECT series, layer, at, min_value, value, max_value, n FROM resource_samples \
             ORDER BY series, layer, at",
        )
        .fetch_all(pool)
        .await
        .unwrap()
    }

    #[tokio::test]
    async fn unknown_readings_are_never_stored_as_zero() {
        let (_dir, pool) = db().await;
        let telemetry = Telemetry::new();
        let id = SeriesId::global(series::CPU_PCT);
        telemetry.push(&Sample::unknown(id, NOW - 120, "test", "no counter"));
        telemetry.push(&reading(series::CPU_PCT, 40.0, NOW - 115));
        assert_eq!(telemetry.flush(&pool, NOW).await.unwrap(), 1);
        for resolution in [Resolution::Ring, Resolution::M1] {
            let query = ask(series::CPU_PCT, NOW - HOUR, resolution);
            let found = telemetry.query(&pool, &query, NOW).await.unwrap();
            assert_eq!(found.points.len(), 1);
            assert_eq!(found.points[0].min, 40.0);
        }
        pool.close().await;
    }

    #[tokio::test]
    async fn flush_writes_each_finished_minute_once() {
        let (_dir, pool) = db().await;
        let telemetry = Telemetry::new();
        for (offset, value) in [(-120, 1.0), (-90, 5.0), (0, 9.0)] {
            telemetry.push(&reading(series::CPU_PCT, value, NOW + offset));
        }
        assert_eq!(telemetry.flush(&pool, NOW + 1).await.unwrap(), 1);
        assert_eq!(telemetry.flush(&pool, NOW + 2).await.unwrap(), 0);
        let name = series::CPU_PCT.to_string();
        assert_eq!(
            rows(&pool).await,
            vec![(name, MINUTE, NOW - 120, 1.0, 3.0, 5.0, 2)]
        );
        pool.close().await;
    }

    #[tokio::test]
    async fn compaction_weights_the_average_and_is_idempotent() {
        let (_dir, pool) = db().await;
        let old = NOW - 8 * DAY;
        let telemetry = Telemetry::new();
        for (offset, value) in [(0, 2.0), (10, 4.0), (20, 6.0), (60, 20.0)] {
            telemetry.push(&reading(series::CPU_PCT, value, old + offset));
        }
        telemetry.flush(&pool, old + 2 * MINUTE).await.unwrap();

        let first = compact(&pool, NOW, DEFAULT_CAP_BYTES).await.unwrap();
        assert_eq!(first.expired, 2);
        let name = series::CPU_PCT.to_string();
        let expected = vec![(name.clone(), QUARTER, old, 2.0, 8.0, 20.0, 4)];
        assert_eq!(rows(&pool).await, expected);
        let again = compact(&pool, NOW, DEFAULT_CAP_BYTES).await.unwrap();
        assert_eq!(again, Compacted::default());
        assert_eq!(rows(&pool).await, expected);

        compact(&pool, NOW + M15_KEEP, DEFAULT_CAP_BYTES)
            .await
            .unwrap();
        assert_eq!(rows(&pool).await, vec![(name, DAY, old, 2.0, 8.0, 20.0, 4)]);
        compact(&pool, NOW + D1_KEEP, DEFAULT_CAP_BYTES)
            .await
            .unwrap();
        assert!(rows(&pool).await.is_empty());
        pool.close().await;
    }

    #[tokio::test]
    async fn the_cap_cuts_minutes_then_optional_series() {
        let (_dir, pool) = db().await;
        let telemetry = Telemetry::new();
        let old = NOW - 8 * DAY;
        for name in [series::CPU_PCT, series::NET_IN_MBPS] {
            telemetry.push(&reading(name, 1.0, old));
        }
        telemetry.flush(&pool, old + MINUTE).await.unwrap();
        compact(&pool, NOW, DEFAULT_CAP_BYTES).await.unwrap();
        for minute in 1..=4 {
            telemetry.push(&reading(series::CPU_PCT, 1.0, NOW - minute * MINUTE));
        }
        telemetry.flush(&pool, NOW).await.unwrap();
        let (bytes, count) = usage(&pool).await.unwrap();
        assert_eq!(count, 6);

        // One row too many: the oldest minute goes, both older 15-minute rows stay.
        let done = compact(&pool, NOW, bytes as u64 - 1).await.unwrap();
        assert_eq!(done.capped, 1);
        assert_eq!(rows(&pool).await.len(), 5);

        // Room for one row only: minutes go, then the optional series; the core one survives.
        let one = series::CPU_PCT.len() as u64 + ROW_OVERHEAD as u64;
        compact(&pool, NOW, one).await.unwrap();
        let left = rows(&pool).await;
        assert_eq!(left.len(), 1);
        assert_eq!((left[0].0.as_str(), left[0].1), (series::CPU_PCT, QUARTER));
        pool.close().await;
    }

    #[tokio::test]
    async fn restart_restores_the_last_hour() {
        let (_dir, pool) = db().await;
        let telemetry = Telemetry::new();
        for at in [NOW - 2 * HOUR, NOW - 30 * MINUTE] {
            telemetry.push(&reading(series::CPU_PCT, 7.0, at));
            telemetry.flush(&pool, at + MINUTE).await.unwrap();
        }

        let restarted = Telemetry::new();
        assert_eq!(restarted.restore(&pool, NOW).await, 1);
        let query = ask(series::CPU_PCT, NOW - HOUR, Resolution::Ring);
        let found = restarted.query(&pool, &query, NOW).await.unwrap();
        assert_eq!(found.points.len(), 1);
        assert_eq!(found.points[0].at, NOW - 30 * MINUTE);
        // What was restored is not written again.
        assert_eq!(restarted.flush(&pool, NOW).await.unwrap(), 0);
        pool.close().await;
    }

    #[tokio::test]
    async fn restore_of_bad_or_missing_data_starts_empty() {
        let (_dir, pool) = db().await;
        sqlx::query(
            "INSERT INTO resource_samples \
             (at, series, scope, layer, value, min_value, max_value, n) \
             VALUES (?1, 'cpu_pct', '', 60, 'garbage', 'x', 'y', 1)",
        )
        .bind(NOW - MINUTE)
        .execute(&pool)
        .await
        .unwrap();
        assert_eq!(Telemetry::new().restore(&pool, NOW).await, 0);
        sqlx::query("DROP TABLE resource_samples")
            .execute(&pool)
            .await
            .unwrap();
        assert_eq!(Telemetry::new().restore(&pool, NOW).await, 0);
        pool.close().await;
    }

    #[tokio::test]
    async fn queries_pick_a_resolution_and_bound_the_result() {
        let (_dir, pool) = db().await;
        assert_eq!(default_resolution(NOW - HOUR, NOW, NOW), Resolution::Ring);
        assert_eq!(default_resolution(NOW - DAY, NOW, NOW), Resolution::M1);
        assert_eq!(default_resolution(NOW - 7 * DAY, NOW, NOW), Resolution::M15);
        assert_eq!(
            default_resolution(NOW - 200 * DAY, NOW, NOW),
            Resolution::D1
        );

        let telemetry = Telemetry::new();
        for i in 0..=MAX_POINTS as i64 {
            telemetry.push(&reading(series::CPU_PCT, 1.0, NOW - i));
        }
        let query = ask(series::CPU_PCT, NOW - HOUR, Resolution::Ring);
        let found = telemetry.query(&pool, &query, NOW).await.unwrap();
        assert!(found.truncated);
        assert_eq!(found.points.len(), MAX_POINTS);
        assert_eq!(found.points.last().unwrap().at, NOW);
        pool.close().await;
    }
}
