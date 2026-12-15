//! The maintenance lock: one maintenance task (backup, compaction, incremental vacuum, pruning,
//! lazy blob migration) runs at a time in the process, and the scheduled ones start a step only
//! while the shared pool is idle.
//!
//! The pieces a maintenance task needs:
//! - its own connection, outside the shared pool: [`storage::open_background`] (one connection,
//!   long busy_timeout; every call opens a new one), so a long step never takes a pool slot;
//! - the idle predicate [`storage::pool_is_idle`], checked before each step;
//! - the guard from this module, so backup and compaction never overlap.
//!
//! The guard is owned (`'static`): take it BEFORE spawning the task and move it in, so an aborted
//! task still releases it when its captured state drops (core/AGENTS.md, cancellation safety).

pub mod vacuum;

use crate::storage;
use sqlx::SqlitePool;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};
use tokio::sync::{Mutex, OwnedMutexGuard};

/// The process's one maintenance lock. Cloning shares the same lock.
#[derive(Clone, Debug, Default)]
pub struct MaintenanceLock {
    inner: Arc<Mutex<()>>,
}

/// Held while one maintenance task runs; dropping it lets the next one start.
#[derive(Debug)]
pub struct MaintenanceGuard {
    _held: OwnedMutexGuard<()>,
}

impl MaintenanceLock {
    pub fn new() -> Self {
        Self::default()
    }

    /// Waits for the lock: for work that must run, such as the owner-requested compaction at
    /// startup or a backup the owner asked for.
    pub async fn acquire(&self) -> MaintenanceGuard {
        MaintenanceGuard {
            _held: self.inner.clone().lock_owned().await,
        }
    }

    /// Takes the lock only if no other maintenance task holds it; never waits.
    pub fn try_acquire(&self) -> Option<MaintenanceGuard> {
        self.inner
            .clone()
            .try_lock_owned()
            .ok()
            .map(|held| MaintenanceGuard { _held: held })
    }

    /// Takes the lock only if the shared `pool` is idle right now and no other maintenance task
    /// holds it: the gate a scheduled step (auto backup, incremental vacuum, pruning, lazy
    /// migration) passes before it starts. `None` means "skip this tick", not an error.
    pub fn try_acquire_when_idle(&self, pool: &SqlitePool) -> Option<MaintenanceGuard> {
        if !storage::pool_is_idle(pool) {
            return None;
        }
        self.try_acquire()
    }

    /// Whether a maintenance task holds the lock right now. A snapshot only.
    pub fn is_held(&self) -> bool {
        self.inner.try_lock().is_err()
    }
}

/// The lock every maintenance task of the daemon shares.
pub fn global() -> &'static MaintenanceLock {
    static LOCK: OnceLock<MaintenanceLock> = OnceLock::new();
    LOCK.get_or_init(MaintenanceLock::new)
}

static STARTUP_SETTLED: AtomicBool = AtomicBool::new(false);

/// Records that startup's own work (resuming what the last process left open) has finished.
/// Nothing unsets it.
pub fn mark_startup_settled() {
    STARTUP_SETTLED.store(true, Ordering::Release);
}

/// Whether [`mark_startup_settled`] has been called in this process. Scheduled maintenance that is
/// heavy, such as the automatic backup, does not start before it.
pub fn startup_settled() -> bool {
    STARTUP_SETTLED.load(Ordering::Acquire)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::TempDb;
    use std::time::Duration;

    #[tokio::test]
    async fn only_one_maintenance_task_holds_the_lock_at_a_time() {
        let lock = MaintenanceLock::new();
        let first = lock.try_acquire().expect("a free lock is taken");
        assert!(lock.is_held());
        assert!(lock.try_acquire().is_none(), "a second task is refused");
        drop(first);
        assert!(!lock.is_held());
        assert!(lock.try_acquire().is_some(), "free again once dropped");
    }

    #[tokio::test]
    async fn acquire_waits_for_the_running_task_to_finish() {
        let lock = MaintenanceLock::new();
        let first = lock.acquire().await;
        let waiter = {
            let lock = lock.clone();
            tokio::spawn(async move { lock.acquire().await })
        };
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(!waiter.is_finished(), "the second task waits");
        drop(first);
        let second = tokio::time::timeout(Duration::from_secs(5), waiter)
            .await
            .expect("the waiter gets the lock once it is free")
            .unwrap();
        assert!(lock.is_held());
        drop(second);
    }

    #[tokio::test]
    async fn an_aborted_task_releases_the_guard_it_captured() {
        let lock = MaintenanceLock::new();
        let guard = lock.try_acquire().unwrap();
        let task = tokio::spawn(async move {
            let _guard = guard;
            std::future::pending::<()>().await;
        });
        task.abort();
        let _ = task.await;
        assert!(!lock.is_held(), "the aborted task's guard was dropped");
    }

    #[tokio::test]
    async fn a_scheduled_step_starts_only_while_the_shared_pool_is_idle() {
        let db = TempDb::new().await;
        let lock = MaintenanceLock::new();
        let mut idle = false;
        for _ in 0..200 {
            if storage::pool_is_idle(&db.pool) {
                idle = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(idle, "the fresh pool settles idle");
        {
            let _busy = db.pool.acquire().await.unwrap();
            assert!(
                lock.try_acquire_when_idle(&db.pool).is_none(),
                "a checked-out connection skips the step"
            );
            assert!(!lock.is_held(), "a skipped step takes no lock");
        }
        let mut guard = None;
        for _ in 0..200 {
            guard = lock.try_acquire_when_idle(&db.pool);
            if guard.is_some() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(guard.is_some(), "an idle pool lets the step start");
        assert!(
            lock.try_acquire_when_idle(&db.pool).is_none(),
            "never two maintenance steps at once"
        );
        drop(guard);
        db.close().await;
    }

    // The only test that marks the process-wide flag, so it can see it unset first.
    #[test]
    fn startup_is_not_settled_until_marked_and_stays_so() {
        assert!(!startup_settled());
        mark_startup_settled();
        assert!(startup_settled());
        mark_startup_settled();
        assert!(startup_settled());
    }

    #[test]
    fn the_global_lock_is_one_lock() {
        assert!(Arc::ptr_eq(&global().inner, &global().inner));
    }
}
