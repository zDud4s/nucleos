//! The copy behind every backup: SQLite's online backup API, a few pages at a time, on a
//! connection outside the shared pool, with `VACUUM INTO` over that same pool of one as the way
//! out when concurrent writes keep restarting it.
//!
//! Never `fs::copy`: the live database is in WAL mode, so the newest commits can exist only in
//! `nucleos.db-wal`.

use super::{BackupError, remove_if_exists};
use sqlx::sqlite::{SqliteConnectOptions, SqliteConnection};
use sqlx::{ConnectOptions, Connection, SqlitePool};
use std::ffi::{CStr, OsString};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

/// The part of SQLite's C API sqlx does not wrap. The symbols come from the SQLite that sqlx
/// already links; the signatures are those of `sqlite3.h`.
mod ffi {
    use std::ffi::{c_char, c_int, c_void};

    /// An opaque `sqlite3` connection.
    pub type Db = c_void;
    /// An opaque `sqlite3_backup`.
    pub type Backup = c_void;

    pub const SQLITE_OK: c_int = 0;
    pub const SQLITE_BUSY: c_int = 5;
    pub const SQLITE_LOCKED: c_int = 6;
    pub const SQLITE_DONE: c_int = 101;

    unsafe extern "C" {
        pub fn sqlite3_backup_init(
            target: *mut Db,
            target_name: *const c_char,
            source: *mut Db,
            source_name: *const c_char,
        ) -> *mut Backup;
        pub fn sqlite3_backup_step(backup: *mut Backup, pages: c_int) -> c_int;
        pub fn sqlite3_backup_finish(backup: *mut Backup) -> c_int;
        pub fn sqlite3_backup_remaining(backup: *mut Backup) -> c_int;
        pub fn sqlite3_backup_pagecount(backup: *mut Backup) -> c_int;
        pub fn sqlite3_errmsg(db: *mut Db) -> *const c_char;
        pub fn sqlite3_errstr(code: c_int) -> *const c_char;
    }
}

/// How the copy is throttled, and when it gives up on converging.
#[derive(Debug, Clone, Copy)]
pub(super) struct Pace {
    pub pages_per_step: i32,
    pub pause: Duration,
    /// A commit by another connection between two steps makes SQLite start the copy over.
    pub max_restarts: u32,
    pub time_limit: Duration,
}

pub(super) const PACE: Pace = Pace {
    pages_per_step: 256,
    pause: Duration::from_millis(25),
    max_restarts: 5,
    time_limit: Duration::from_secs(10 * 60),
};

/// Which of the two ways produced the copy.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Method {
    Online,
    Vacuum,
}

/// What a copy is called until it is complete and verified: not a backup name, so a half-written
/// file is never listed, restored or counted by retention.
const PARTIAL_SUFFIX: &str = ".partial";

pub(super) fn partial_path(path: &Path) -> PathBuf {
    with_suffix(path, PARTIAL_SUFFIX)
}

/// Whether `file_name` is an unfinished copy or one of its SQLite sidecars.
pub(super) fn is_partial(file_name: &str) -> bool {
    file_name.contains(".db.partial")
}

/// Removes a copy and whatever SQLite left beside it.
pub(super) fn remove_copy(path: &Path) -> Result<(), BackupError> {
    remove_if_exists(path)?;
    for sidecar in ["-journal", "-wal", "-shm"] {
        remove_if_exists(&with_suffix(path, sidecar))?;
    }
    Ok(())
}

fn with_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut name = OsString::from(path.as_os_str());
    name.push(suffix);
    PathBuf::from(name)
}

/// Copies the database behind `source` into `destination`, which must not exist.
///
/// `source` is a pool of the caller's own (`storage::open_background`), never the shared one.
pub(super) async fn copy_database(
    source: &SqlitePool,
    destination: &Path,
    pace: Pace,
) -> Result<Method, BackupError> {
    if destination.exists() {
        return Err(BackupError::ExistingTarget(destination.to_path_buf()));
    }
    if online_copy(source, destination, pace).await? {
        return Ok(Method::Online);
    }
    tracing::warn!("backup: the online copy did not converge; falling back to VACUUM INTO");
    remove_copy(destination)?;
    sqlx::query("VACUUM INTO ?")
        .bind(destination.to_string_lossy().into_owned())
        .execute(source)
        .await?;
    Ok(Method::Vacuum)
}

/// Tells the copying thread to stop when the future waiting for it is dropped.
#[derive(Default)]
struct CancelOnDrop(Arc<AtomicBool>);

impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Relaxed);
    }
}

/// `Ok(false)` means the copy did not converge within `pace`, leaving an unusable destination.
async fn online_copy(
    source: &SqlitePool,
    destination: &Path,
    pace: Pace,
) -> Result<bool, BackupError> {
    let mut from = source.acquire().await?.detach();
    let mut to = SqliteConnectOptions::new()
        .filename(destination)
        .create_if_missing(true)
        .connect()
        .await?;

    let cancel = CancelOnDrop::default();
    let cancelled = cancel.0.clone();
    let runtime = tokio::runtime::Handle::current();
    // Every step is blocking I/O, so the whole loop and its pauses run off the async workers.
    let (from, mut to, outcome) = tokio::task::spawn_blocking(move || {
        let outcome = runtime.block_on(locked_copy(&mut from, &mut to, pace, &cancelled));
        (from, to, outcome)
    })
    .await
    .map_err(|error| BackupError::Io(std::io::Error::other(error)))?;

    // The pages carry the source's WAL flag. A backup is one standalone file, so it goes back to a
    // rollback journal: otherwise verifying it read-only leaves `-wal`/`-shm` files beside it.
    let outcome = match outcome {
        Ok(true) => sqlx::query("PRAGMA journal_mode = DELETE")
            .execute(&mut to)
            .await
            .map(|_| true)
            .map_err(BackupError::Database),
        other => other,
    };
    let closed = to.close().await;
    from.close().await?;
    closed?;
    outcome
}

async fn locked_copy(
    from: &mut SqliteConnection,
    to: &mut SqliteConnection,
    pace: Pace,
    cancelled: &AtomicBool,
) -> Result<bool, BackupError> {
    let mut source = from.lock_handle().await?;
    let mut target = to.lock_handle().await?;
    // SAFETY: both handles are open, and their locks keep sqlx's workers off them until this
    // function returns.
    unsafe {
        step_to_the_end(
            source.as_raw_handle().as_ptr().cast(),
            target.as_raw_handle().as_ptr().cast(),
            pace,
            cancelled,
        )
    }
}

/// # Safety
///
/// `source` and `target` must be open connections that nothing else uses until this returns.
unsafe fn step_to_the_end(
    source: *mut ffi::Db,
    target: *mut ffi::Db,
    pace: Pace,
    cancelled: &AtomicBool,
) -> Result<bool, BackupError> {
    // SAFETY: the handles are valid per this function's contract; the names are NUL-terminated.
    let backup =
        unsafe { ffi::sqlite3_backup_init(target, c"main".as_ptr(), source, c"main".as_ptr()) };
    if backup.is_null() {
        // SAFETY: `target` is open; the message is copied before anything else touches it.
        let message = unsafe { CStr::from_ptr(ffi::sqlite3_errmsg(target)) };
        return Err(failed(&message.to_string_lossy()));
    }

    let started = Instant::now();
    let mut restarts = 0;
    let mut copied_before = 0;
    let verdict = loop {
        if cancelled.load(Ordering::Relaxed) {
            break Err(failed("cancelled"));
        }
        // SAFETY: `backup` is non-null and not yet finished.
        let code = unsafe { ffi::sqlite3_backup_step(backup, pace.pages_per_step) };
        match code {
            ffi::SQLITE_DONE => break Ok(true),
            ffi::SQLITE_OK => {
                // SAFETY: as above.
                let copied = unsafe {
                    ffi::sqlite3_backup_pagecount(backup) - ffi::sqlite3_backup_remaining(backup)
                };
                // A step that left no more pages copied than the one before started over.
                if copied <= copied_before {
                    restarts += 1;
                }
                copied_before = copied;
            }
            ffi::SQLITE_BUSY | ffi::SQLITE_LOCKED => {}
            code => {
                // SAFETY: `sqlite3_errstr` returns a static string for any code.
                let message = unsafe { CStr::from_ptr(ffi::sqlite3_errstr(code)) };
                break Err(failed(&message.to_string_lossy()));
            }
        }
        if restarts > pace.max_restarts || started.elapsed() >= pace.time_limit {
            break Ok(false);
        }
        std::thread::sleep(pace.pause);
    };

    // SAFETY: `backup` is finished exactly once, here, and not used afterwards.
    let finished = unsafe { ffi::sqlite3_backup_finish(backup) };
    match verdict {
        Ok(true) if finished != ffi::SQLITE_OK => {
            Err(failed(&format!("finish returned code {finished}")))
        }
        verdict => verdict,
    }
}

fn failed(reason: &str) -> BackupError {
    BackupError::Io(std::io::Error::other(format!(
        "online backup failed: {reason}"
    )))
}

#[cfg(test)]
mod tests {
    use super::super::{
        BackupKind, apply_pending_compaction, list_backup_files, snapshot, take_backup,
        verify_backup,
    };
    use super::*;
    use crate::storage::{self, TempDb};

    #[tokio::test]
    async fn the_copy_holds_no_shared_pool_connection() {
        let db = TempDb::new().await;
        let db_path = db.path().join("nucleos.db");
        let mut held = Vec::new();
        for _ in 0..db.pool.options().get_max_connections() {
            held.push(db.pool.acquire().await.unwrap());
        }

        let (_, path) = tokio::time::timeout(
            Duration::from_secs(60),
            snapshot(&db_path, BackupKind::Auto),
        )
        .await
        .expect("the copy never waits for a shared-pool connection")
        .unwrap();

        assert!(!partial_path(&path).exists());
        drop(held);
        verify_backup(&db.pool, &path).await.unwrap();
        db.close().await;
    }

    #[tokio::test]
    async fn a_copy_that_does_not_converge_falls_back_to_vacuum_into() {
        let db = TempDb::new().await;
        let source = storage::open_background(&db.path().join("nucleos.db"))
            .await
            .unwrap();

        let online = db.path().join("online.db");
        let method = copy_database(&source, &online, PACE).await.unwrap();
        assert_eq!(method, Method::Online);
        verify_backup(&db.pool, &online).await.unwrap();

        let hopeless = Pace {
            pages_per_step: 1,
            pause: Duration::ZERO,
            max_restarts: 0,
            time_limit: Duration::ZERO,
        };
        let vacuumed = db.path().join("vacuumed.db");
        let method = copy_database(&source, &vacuumed, hopeless).await.unwrap();
        assert_eq!(method, Method::Vacuum);
        verify_backup(&db.pool, &vacuumed).await.unwrap();

        source.close().await;
        db.close().await;
    }

    #[tokio::test]
    async fn a_backup_and_a_compaction_wait_for_the_maintenance_lock() {
        let db = TempDb::new().await;
        let db_path = db.path().join("nucleos.db");
        let held = crate::maintenance::global().acquire().await;

        let compaction = {
            let db_path = db_path.clone();
            tokio::spawn(async move {
                apply_pending_compaction(&db_path, |_: &Path| Ok(u64::MAX)).await
            })
        };
        let backup = {
            let pool = db.pool.clone();
            tokio::spawn(async move { take_backup(&pool, 5).await })
        };
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert!(!compaction.is_finished(), "compaction waits its turn");
        assert!(!backup.is_finished(), "so does a backup");
        assert!(list_backup_files(&db_path).unwrap().is_empty());

        drop(held);
        compaction.await.unwrap().unwrap();
        backup.await.unwrap().unwrap();
        db.close().await;
    }

    #[test]
    fn an_unfinished_copy_is_not_a_backup_name() {
        let name = "auto-nucleos-20260101T000000.000000000Z-0000.db";
        let partial = partial_path(Path::new(name));
        let partial = partial.to_string_lossy();
        assert!(is_partial(&partial));
        assert!(!is_partial(name));
        assert!(super::super::split_name(&partial).is_err());
    }
}
