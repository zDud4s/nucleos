//! The one point through which persistent directories are created and registered.
//!
//! `ensure_dir` is sync and needs no database handle: it creates the directory and queues a
//! `SiteSpec` in a process-global list that the resource service drains into the ledger with
//! `flush`. This file holds the single sanctioned `create_dir_all` for managed prefixes.

use std::path::PathBuf;
use std::sync::Mutex;

use sqlx::SqlitePool;

use crate::resources::kinds::SiteSpec;
use crate::resources::ledger;

/// Registrations waiting for the next flush, at most one per normalised path.
static PENDING: Mutex<Vec<SiteSpec>> = Mutex::new(Vec::new());

fn pending() -> std::sync::MutexGuard<'static, Vec<SiteSpec>> {
    // A panic while holding the lock leaves a valid Vec behind, so a poisoned lock is still usable.
    PENDING
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn key(spec: &SiteSpec) -> String {
    ledger::normalize_path(&spec.path.to_string_lossy())
}

/// Queues a spec unless one for the same path is already waiting.
fn enqueue(spec: SiteSpec) {
    let mut queue = pending();
    let path = key(&spec);
    if !queue.iter().any(|queued| key(queued) == path) {
        queue.push(spec);
    }
}

/// Creates the directory (and its parents) and queues its registration; idempotent.
/// Nothing is queued when the directory cannot be created.
pub fn ensure_dir(spec: SiteSpec) -> std::io::Result<PathBuf> {
    std::fs::create_dir_all(&spec.path)?;
    let path = spec.path.clone();
    enqueue(spec);
    Ok(path)
}

/// Queues the registration of a path that already exists (or that a tool creates itself).
/// Creates nothing.
pub fn register_path(spec: SiteSpec) {
    enqueue(spec);
}

/// Takes every queued registration.
pub fn drain_pending() -> Vec<SiteSpec> {
    std::mem::take(&mut *pending())
}

/// Writes the queued registrations to the ledger and returns how many. On a database error the
/// specs not yet written go back on the queue for the next flush.
pub async fn flush(pool: &SqlitePool, now: i64) -> sqlx::Result<usize> {
    let specs = drain_pending();
    let total = specs.len();
    let mut left = specs.into_iter();
    while let Some(spec) = left.next() {
        if let Err(err) = ledger::register(pool, &spec, now).await {
            enqueue(spec);
            left.for_each(enqueue);
            return Err(err);
        }
    }
    Ok(total)
}

#[cfg(test)]
mod tests {
    use super::*;

    use crate::resources::kinds::{Creator, Owner, OwnerKind, SiteKind};

    /// The queue is process-global: tests that drain it run one at a time and only look at
    /// their own paths.
    static SERIAL: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

    fn spec(path: PathBuf) -> SiteSpec {
        SiteSpec {
            kind: SiteKind::Scratch,
            path,
            project_id: None,
            owner: Owner {
                kind: OwnerKind::System,
                id: None,
            },
            created_by: Creator::Nucleos,
            cap_bytes: SiteKind::Scratch.default_cap_bytes(),
            retention: SiteKind::Scratch.default_retention(),
        }
    }

    fn drained_under(root: &std::path::Path) -> Vec<SiteSpec> {
        drain_pending()
            .into_iter()
            .filter(|s| s.path.starts_with(root))
            .collect()
    }

    #[tokio::test]
    async fn ensure_dir_creates_and_queues_once() {
        let _serial = SERIAL.lock().await;
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("a").join("b");
        assert_eq!(ensure_dir(spec(dir.clone())).unwrap(), dir);
        assert_eq!(ensure_dir(spec(dir.clone())).unwrap(), dir);
        assert!(dir.is_dir());
        let queued = drained_under(tmp.path());
        assert_eq!(queued.len(), 1);
        assert_eq!(queued[0].path, dir);
    }

    #[tokio::test]
    async fn ensure_dir_failure_queues_nothing() {
        let _serial = SERIAL.lock().await;
        let tmp = tempfile::tempdir().unwrap();
        let file = tmp.path().join("a-file");
        std::fs::write(&file, b"x").unwrap();
        assert!(ensure_dir(spec(file.clone())).is_err());
        assert!(ensure_dir(spec(file.join("child"))).is_err());
        assert!(drained_under(tmp.path()).is_empty());
    }

    #[tokio::test]
    async fn register_path_does_not_create_the_directory() {
        let _serial = SERIAL.lock().await;
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("made-by-a-tool");
        register_path(spec(dir.clone()));
        register_path(spec(dir.clone()));
        assert!(!dir.exists());
        let queued = drained_under(tmp.path());
        assert_eq!(queued.len(), 1);
        assert_eq!(queued[0].path, dir);
    }

    #[tokio::test]
    async fn flush_registers_pending_specs_idempotently() {
        let _serial = SERIAL.lock().await;
        let pool = crate::testdb::fresh_pool().await;
        let tmp = tempfile::tempdir().unwrap();
        let one = tmp.path().join("one");
        let two = tmp.path().join("two");
        ensure_dir(spec(one.clone())).unwrap();
        register_path(spec(two.clone()));
        assert!(flush(&pool, 10).await.unwrap() >= 2);
        // The same directories again: the ledger keeps one row each.
        ensure_dir(spec(one.clone())).unwrap();
        register_path(spec(two.clone()));
        flush(&pool, 20).await.unwrap();
        assert!(drained_under(tmp.path()).is_empty());

        let rows = ledger::list(&pool, &ledger::SiteFilter::default(), 100)
            .await
            .unwrap();
        let ours: Vec<_> = rows
            .iter()
            .filter(|r| {
                r.path
                    .starts_with(&ledger::normalize_path(&tmp.path().to_string_lossy()))
            })
            .collect();
        assert_eq!(ours.len(), 2);
        assert!(ours.iter().all(|r| r.created_at == 10));
    }
}
