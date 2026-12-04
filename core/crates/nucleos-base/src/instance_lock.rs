//! One process per data directory: an exclusive OS lock on `<data_dir>\nucleos.lock`, taken before anything that
//! rewrites or opens the database (a pending restore, a compaction, `storage::open`) by the daemon and by the
//! offline CLIs that edit it (`settings_cli`, `sandbox_cli`). The port probe only sees a daemon on the SAME port.
//!
//! It is an OS lock (`LockFileEx` / `flock`, through `std::fs::File::try_lock`) and not a marker: the kernel
//! releases it when the process dies in any way, so the file a crash leaves behind blocks nobody. The file is never
//! written to or removed (removing it would let two processes lock two different files of the same name). `std`
//! opens it non-inheritable (close-on-exec off Windows), so a child that outlives its parent never keeps it.

use crate::supervise::EXIT_PORT_BUSY;
use std::fs::{File, OpenOptions, TryLockError};
use std::path::{Path, PathBuf};
use std::time::Duration;

/// The lock file inside a data directory.
pub const LOCK_FILE: &str = "nucleos.lock";

/// How long a starting daemon waits for its predecessor to finish exiting (a restart). Longer than the 10 s exit
/// watchdog `main` arms when it is asked to stop: the listener closes first, so the port probe already passes.
pub const DAEMON_WAIT: Duration = Duration::from_secs(15);

const RETRY_EVERY: Duration = Duration::from_millis(100);

/// The held lock. Dropping it releases it.
#[derive(Debug)]
pub struct InstanceLock {
    file: File,
}

#[derive(Debug)]
pub enum LockError {
    /// Another holder has the lock on this file.
    Busy(PathBuf),
    /// The file could not be created, opened or locked at all.
    Io(PathBuf, std::io::Error),
}

impl LockError {
    /// The exit code of a daemon refused by this error: "another daemon is up" (which the supervisor does not
    /// restart) when busy, else a panic's code, an ordinary failure.
    pub fn daemon_exit_code(&self) -> i32 {
        match self {
            Self::Busy(_) => EXIT_PORT_BUSY,
            Self::Io(..) => 101,
        }
    }
}

impl std::fmt::Display for LockError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Busy(path) => write!(
                f,
                "another NucleOS process holds {}; leaving without touching its data",
                path.display()
            ),
            Self::Io(path, error) => write!(f, "cannot lock {}: {error}", path.display()),
        }
    }
}

impl InstanceLock {
    /// Takes the lock of `data_dir` or answers at once. Creates the directory and the file when missing.
    pub fn try_acquire(data_dir: &Path) -> Result<Self, LockError> {
        let path = data_dir.join(LOCK_FILE);
        let opened = std::fs::create_dir_all(data_dir).and_then(|()| {
            OpenOptions::new()
                .read(true)
                .write(true)
                .create(true)
                .truncate(false)
                .open(&path)
        });
        let file = match opened {
            Ok(file) => file,
            Err(error) => return Err(LockError::Io(path, error)),
        };
        match file.try_lock() {
            Ok(()) => Ok(Self { file }),
            Err(TryLockError::WouldBlock) => Err(LockError::Busy(path)),
            Err(TryLockError::Error(error)) => Err(LockError::Io(path, error)),
        }
    }

    /// [`Self::try_acquire`], retrying while the lock is busy for at most `wait`.
    pub async fn acquire_within(data_dir: &Path, wait: Duration) -> Result<Self, LockError> {
        let deadline = tokio::time::Instant::now() + wait;
        loop {
            match Self::try_acquire(data_dir) {
                Err(LockError::Busy(_)) if tokio::time::Instant::now() < deadline => {
                    tokio::time::sleep(RETRY_EVERY).await;
                }
                outcome => return outcome,
            }
        }
    }

    /// Never releases: the OS does when the process ends. For the daemon, whose runtime still has tasks on the
    /// database after `main`'s locals are gone.
    pub fn hold_until_exit(self) {
        std::mem::forget(self);
    }
}

impl Drop for InstanceLock {
    fn drop(&mut self) {
        // Explicit: Windows releases the lock of a merely closed handle "eventually".
        let _ = self.file.unlock();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn is_busy(outcome: Result<InstanceLock, LockError>) -> bool {
        matches!(outcome, Err(LockError::Busy(_)))
    }

    #[test]
    fn a_second_holder_is_refused_with_the_busy_exit_code() {
        let dir = tempfile::tempdir().expect("tempdir");
        let _held = InstanceLock::try_acquire(dir.path()).expect("first holder");

        let refused = InstanceLock::try_acquire(dir.path()).expect_err("second holder");

        assert!(matches!(refused, LockError::Busy(_)), "{refused}");
        assert_eq!(refused.daemon_exit_code(), EXIT_PORT_BUSY);
    }

    #[test]
    fn dropping_the_holder_releases_the_lock() {
        let dir = tempfile::tempdir().expect("tempdir");
        drop(InstanceLock::try_acquire(dir.path()).expect("first holder"));

        InstanceLock::try_acquire(dir.path()).expect("the lock is free again");
    }

    #[test]
    fn a_leftover_lock_file_does_not_block() {
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::write(dir.path().join(LOCK_FILE), b"left by a crash").expect("leftover");

        InstanceLock::try_acquire(dir.path()).expect("nobody holds the leftover file");
    }

    #[test]
    fn a_missing_data_directory_is_created() {
        let dir = tempfile::tempdir().expect("tempdir");
        let data_dir = dir.path().join("not-yet");

        let _held = InstanceLock::try_acquire(&data_dir).expect("lock");

        assert!(data_dir.join(LOCK_FILE).is_file());
    }

    #[tokio::test]
    async fn the_wait_takes_a_lock_the_predecessor_releases() {
        let dir = tempfile::tempdir().expect("tempdir");
        let held = InstanceLock::try_acquire(dir.path()).expect("predecessor");
        let leaving = tokio::spawn(async move {
            tokio::time::sleep(RETRY_EVERY * 3).await;
            drop(held);
        });

        InstanceLock::acquire_within(dir.path(), DAEMON_WAIT)
            .await
            .expect("taken once the predecessor is gone");
        leaving.await.expect("predecessor task");
    }

    #[tokio::test]
    async fn the_wait_is_bounded() {
        let dir = tempfile::tempdir().expect("tempdir");
        let _held = InstanceLock::try_acquire(dir.path()).expect("holder");

        assert!(is_busy(
            InstanceLock::acquire_within(dir.path(), RETRY_EVERY * 2).await
        ));
    }

    #[cfg(windows)]
    #[test]
    fn a_child_process_cannot_inherit_the_lock_handle() {
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::Foundation::{GetHandleInformation, HANDLE_FLAG_INHERIT};
        let dir = tempfile::tempdir().expect("tempdir");
        let held = InstanceLock::try_acquire(dir.path()).expect("lock");
        let mut flags = 0u32;

        // SAFETY: the handle is open for as long as `held`, and `flags` is a valid out pointer.
        let ok = unsafe { GetHandleInformation(held.file.as_raw_handle() as _, &mut flags) };

        assert_ne!(ok, 0, "GetHandleInformation failed");
        assert_eq!(flags & HANDLE_FLAG_INHERIT, 0);
    }
}
