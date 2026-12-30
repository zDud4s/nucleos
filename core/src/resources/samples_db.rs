//! The separate `resources.db` that holds size samples; losing it loses no ledger state.
//!
//! It is not part of `core/migrations`: `open` creates its tables with `IF NOT EXISTS`. The
//! telemetry table `resource_samples` is read and written by [`super::telemetry`].

use std::path::Path;
use std::time::Duration;

use sqlx::SqlitePool;
use sqlx::sqlite::{SqliteConnectOptions, SqliteJournalMode, SqlitePoolOptions, SqliteSynchronous};

const FIVE_MIN: i64 = 5 * 60;
const DAY: i64 = 24 * 60 * 60;
/// Samples younger than this keep 5-minute resolution.
const FINE_FOR: i64 = 14 * DAY;
/// Samples older than this are dropped; between the two, one per site and day is kept.
const KEEP_FOR: i64 = 180 * DAY;

/// Opens (creating if missing) `<data_dir>/resources.db` and its tables.
/// The data directory itself must already exist.
pub async fn open(data_dir: &Path) -> sqlx::Result<SqlitePool> {
    let options = SqliteConnectOptions::new()
        .filename(data_dir.join("resources.db"))
        .create_if_missing(true)
        .journal_mode(SqliteJournalMode::Wal)
        .synchronous(SqliteSynchronous::Normal)
        .busy_timeout(Duration::from_secs(10));
    let pool = SqlitePoolOptions::new()
        .max_connections(2)
        .connect_with(options)
        .await?;
    sqlx::query(
        "CREATE TABLE IF NOT EXISTS write_site_samples (site_id INTEGER, at INTEGER, \
         bytes INTEGER, files INTEGER, PRIMARY KEY (site_id, at))",
    )
    .execute(&pool)
    .await?;
    // `value` is the average of `n` readings; `layer` is the bucket width in seconds. The primary
    // key is the (series, scope, at) index, without storing those columns a second time.
    sqlx::query(
        "CREATE TABLE IF NOT EXISTS resource_samples (at INTEGER NOT NULL, \
         series TEXT NOT NULL, scope TEXT NOT NULL, layer INTEGER NOT NULL, value REAL NOT NULL, \
         min_value REAL NOT NULL, max_value REAL NOT NULL, n INTEGER NOT NULL, \
         PRIMARY KEY (series, scope, at, layer)) WITHOUT ROWID",
    )
    .execute(&pool)
    .await?;
    Ok(pool)
}

/// Stores one size sample; a second sample of the same site at the same instant replaces it.
pub async fn add_sample(
    p: &SqlitePool,
    site_id: i64,
    at: i64,
    bytes: i64,
    files: i64,
) -> sqlx::Result<()> {
    sqlx::query(
        "INSERT OR REPLACE INTO write_site_samples (site_id, at, bytes, files) \
         VALUES (?1, ?2, ?3, ?4)",
    )
    .bind(site_id)
    .bind(at)
    .bind(bytes)
    .bind(files)
    .execute(p)
    .await?;
    Ok(())
}

/// Thins the series: within 14 days one sample per site and 5-minute bucket, from 14 to 180 days
/// one per site and day (the latest of each bucket survives), older ones are dropped.
/// Returns how many rows were removed.
pub async fn downsample(p: &SqlitePool, now: i64) -> sqlx::Result<u64> {
    let fine_cut = now - FINE_FOR;
    let mut removed = sqlx::query("DELETE FROM write_site_samples WHERE at < ?1")
        .bind(now - KEEP_FOR)
        .execute(p)
        .await?
        .rows_affected();
    // A sample goes when a later sample of the same site shares its bucket and its age band
    // (?3 = 1 selects the fine band, 0 the daily one).
    let thin = "DELETE FROM write_site_samples WHERE (at >= ?1) = ?3 AND EXISTS (\
                SELECT 1 FROM write_site_samples AS o \
                WHERE o.site_id = write_site_samples.site_id \
                AND o.at > write_site_samples.at AND (o.at >= ?1) = ?3 \
                AND o.at / ?2 = write_site_samples.at / ?2)";
    for (fine, bucket) in [(true, FIVE_MIN), (false, DAY)] {
        removed += sqlx::query(thin)
            .bind(fine_cut)
            .bind(bucket)
            .bind(fine)
            .execute(p)
            .await?
            .rows_affected();
    }
    Ok(removed)
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn count(p: &SqlitePool) -> i64 {
        sqlx::query_scalar("SELECT COUNT(*) FROM write_site_samples")
            .fetch_one(p)
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn open_creates_db_file() {
        let tmp = tempfile::tempdir().unwrap();
        let pool = open(tmp.path()).await.unwrap();
        assert!(tmp.path().join("resources.db").is_file());
        add_sample(&pool, 1, 100, 10, 1).await.unwrap();
        assert_eq!(count(&pool).await, 1);
        pool.close().await;
        // Opening again keeps the existing table and rows.
        let pool = open(tmp.path()).await.unwrap();
        assert_eq!(count(&pool).await, 1);
        pool.close().await;
    }

    #[tokio::test]
    async fn downsample_keeps_5min_for_14_days_then_one_per_day_and_drops_past_180() {
        let tmp = tempfile::tempdir().unwrap();
        let pool = open(tmp.path()).await.unwrap();
        // Day-aligned so every bucket boundary is predictable.
        let now = 200 * DAY;
        let recent = [now - 3 * FIVE_MIN, now - 2 * FIVE_MIN, now - FIVE_MIN];
        // Two samples inside one 5-minute bucket: only the later survives.
        let same_bucket = [now - DAY + 10, now - DAY + 20];
        // Three samples of one day 20 days ago and one 30 days ago.
        let day20 = [
            now - 20 * DAY + 100,
            now - 20 * DAY + 400,
            now - 20 * DAY + 900,
        ];
        let day30 = now - 30 * DAY + 50;
        let too_old = now - 181 * DAY;
        for at in recent
            .iter()
            .chain(&same_bucket)
            .chain(&day20)
            .chain([&day30, &too_old])
        {
            add_sample(&pool, 1, *at, 1, 1).await.unwrap();
        }
        // Another site's sample in the same day bucket is untouched by site 1's.
        add_sample(&pool, 2, now - 20 * DAY + 200, 1, 1)
            .await
            .unwrap();

        assert_eq!(downsample(&pool, now).await.unwrap(), 1 + 1 + 2);
        let left: Vec<(i64, i64)> =
            sqlx::query_as("SELECT site_id, at FROM write_site_samples ORDER BY site_id, at")
                .fetch_all(&pool)
                .await
                .unwrap();
        let mut expected = vec![
            (1, day20[2]),
            (1, day30),
            (1, same_bucket[1]),
            (1, recent[0]),
            (1, recent[1]),
            (1, recent[2]),
            (2, now - 20 * DAY + 200),
        ];
        expected.sort();
        assert_eq!(left, expected);
        // A second pass finds nothing more to thin.
        assert_eq!(downsample(&pool, now).await.unwrap(), 0);
        pool.close().await;
    }
}
