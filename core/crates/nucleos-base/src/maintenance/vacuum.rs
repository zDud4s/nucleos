//! Incremental vacuum in small slices (spec item G12).
//!
//! The one full `VACUUM` that switches the file to `auto_vacuum = INCREMENTAL` runs only through the
//! owner-requested compact-pending marker (`backup::apply_pending_compaction`), never from here.
//! Once the file is in that mode, each retention tick hands back [`INCREMENTAL_VACUUM_PAGES`] free
//! pages, and only while the shared pool is idle, under the maintenance lock, on a connection of its
//! own (`storage::open_background`) so it never takes a pool slot.

use super::MaintenanceLock;
use crate::storage;
use sqlx::SqlitePool;

/// Free pages returned per retention tick.
pub const INCREMENTAL_VACUUM_PAGES: u32 = 1000;

/// What one tick did.
#[derive(Debug, PartialEq, Eq)]
pub enum VacuumStep {
    /// The pool was busy or another maintenance task held the lock; nothing was touched.
    Skipped,
    /// The file is not in incremental mode (no compaction has switched it yet).
    NotIncremental,
    /// Nothing on the freelist.
    NothingFree,
    /// Pages the freelist lost.
    Freed(u64),
}

/// One slice on the process-wide lock: see [`incremental_vacuum_step_with`].
pub async fn incremental_vacuum_step(shared: &SqlitePool) -> Result<VacuumStep, sqlx::Error> {
    incremental_vacuum_step_with(super::global(), shared, INCREMENTAL_VACUUM_PAGES).await
}

/// Returns up to `pages` free pages to the filesystem if `shared` is idle and `lock` is free.
/// The guard is held to the end, so a backup or compaction never overlaps the slice.
pub async fn incremental_vacuum_step_with(
    lock: &MaintenanceLock,
    shared: &SqlitePool,
    pages: u32,
) -> Result<VacuumStep, sqlx::Error> {
    let Some(_guard) = lock.try_acquire_when_idle(shared) else {
        return Ok(VacuumStep::Skipped);
    };
    let path = shared.connect_options().get_filename().to_owned();
    let background = storage::open_background(&path).await?;
    let result = slice(&background, pages).await;
    background.close().await;
    result
}

async fn slice(pool: &SqlitePool, pages: u32) -> Result<VacuumStep, sqlx::Error> {
    let mode: i64 = sqlx::query_scalar("PRAGMA auto_vacuum")
        .fetch_one(pool)
        .await?;
    if mode != 2 {
        return Ok(VacuumStep::NotIncremental);
    }
    let before: i64 = sqlx::query_scalar("PRAGMA freelist_count")
        .fetch_one(pool)
        .await?;
    if before == 0 {
        return Ok(VacuumStep::NothingFree);
    }
    // The pragma is stepped to completion by `fetch_all`; `pages` is a number, not user input.
    sqlx::query(sqlx::AssertSqlSafe(format!(
        "PRAGMA incremental_vacuum({pages})"
    )))
    .fetch_all(pool)
    .await?;
    let after: i64 = sqlx::query_scalar("PRAGMA freelist_count")
        .fetch_one(pool)
        .await?;
    Ok(VacuumStep::Freed((before - after).max(0) as u64))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::TempDb;

    async fn freelist(pool: &SqlitePool) -> i64 {
        sqlx::query_scalar("PRAGMA freelist_count")
            .fetch_one(pool)
            .await
            .unwrap()
    }

    /// Switches the file to incremental mode the way the compaction does (one connection), then
    /// leaves a big freelist behind.
    async fn with_freelist(db: &TempDb) {
        let mut conn = db.pool.acquire().await.unwrap();
        sqlx::query("PRAGMA auto_vacuum = INCREMENTAL")
            .execute(&mut *conn)
            .await
            .unwrap();
        sqlx::query("VACUUM").execute(&mut *conn).await.unwrap();
        sqlx::query("CREATE TABLE scratch_vac (v BLOB)")
            .execute(&mut *conn)
            .await
            .unwrap();
        for _ in 0..200 {
            sqlx::query("INSERT INTO scratch_vac VALUES (zeroblob(8000))")
                .execute(&mut *conn)
                .await
                .unwrap();
        }
        sqlx::query("DROP TABLE scratch_vac")
            .execute(&mut *conn)
            .await
            .unwrap();
    }

    /// A connection just handed back reaches the idle count a moment later, so wait for the tick to
    /// stop skipping before judging what it did.
    async fn step_when_idle(lock: &MaintenanceLock, pool: &SqlitePool) -> VacuumStep {
        for _ in 0..100 {
            let step = incremental_vacuum_step_with(lock, pool, 10).await.unwrap();
            if step != VacuumStep::Skipped {
                return step;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        VacuumStep::Skipped
    }

    #[tokio::test]
    async fn the_freelist_shrinks_by_the_slice_and_only_in_incremental_mode() {
        let db = TempDb::new().await;
        // Not switched yet: the tick leaves the file alone.
        let lock = MaintenanceLock::new();
        assert_eq!(
            step_when_idle(&lock, &db.pool).await,
            VacuumStep::NotIncremental
        );
        with_freelist(&db).await;
        let before = freelist(&db.pool).await;
        assert!(before > 50, "setup left {before} free pages");
        let step = step_when_idle(&lock, &db.pool).await;
        assert_eq!(step, VacuumStep::Freed(10));
        assert_eq!(freelist(&db.pool).await, before - 10);
        db.close().await;
    }

    #[tokio::test]
    async fn the_tick_skips_while_the_pool_is_busy_or_the_lock_is_held() {
        let db = TempDb::new().await;
        with_freelist(&db).await;
        let before = freelist(&db.pool).await;
        let lock = MaintenanceLock::new();
        {
            let _busy = db.pool.acquire().await.unwrap();
            assert_eq!(
                incremental_vacuum_step_with(&lock, &db.pool, 10)
                    .await
                    .unwrap(),
                VacuumStep::Skipped
            );
        }
        let _held = lock.try_acquire().unwrap();
        assert_eq!(
            incremental_vacuum_step_with(&lock, &db.pool, 10)
                .await
                .unwrap(),
            VacuumStep::Skipped
        );
        assert_eq!(freelist(&db.pool).await, before);
        db.close().await;
    }
}
