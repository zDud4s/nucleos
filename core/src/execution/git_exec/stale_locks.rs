//! Removing the lock files a killed git left in a daemon-owned worktree's admin directory, in the
//! common directory's loose refs, and on the common `packed-refs` and `config` (`packed-refs.lock`,
//! `config.lock` and `packed-refs.new`, by name: the rest of the common directory, the main
//! checkout's `index.lock` included, is not swept).
//!
//! A leftover `packed-refs.new` makes every later `pack-refs` fail with "File exists". Git writes it
//! only while holding `packed-refs.lock`, so it is kept for as long as that lock survives the sweep.
//!
//! A stale `HEAD.lock` made every merge into the integration worktree fail with "is a worktree but is
//! not usable" for hours (114 consecutive failures, 2026-11-19): `reset --hard` cannot move HEAD past
//! it, and nothing ever removed it. `transport::remove_stale_index_lock` covers only the lock of a git
//! the daemon itself just killed; this covers the ones a previous daemon, a crash or an indexer left.
//!
//! While a git of ours is in flight the admin directory is left alone and only common-directory files
//! older than `ABANDONED_LOCK_AGE` go: a busy repository must not keep a dead git's `packed-refs.lock`
//! for ever. A removal that fails is logged.

use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

/// A lock younger than this may belong to a git that is still working.
pub(super) const STALE_LOCK_AGE: Duration = Duration::from_secs(120);

/// A common-directory lock this old goes even while a git of ours is in flight. The longest deadline
/// the daemon gives a git is 600s (`sandbox::repo`'s `STEP_TIMEOUT`; `OPERATION_TIMEOUT`, 300s, for
/// the queue's), so no git of ours can still hold a lock three times that old.
pub(super) const ABANDONED_LOCK_AGE: Duration = Duration::from_secs(30 * 60);

/// The worktree's admin directory (`.git/worktrees/<name>`), read from its `.git` file.
fn admin_dir(worktree: &Path) -> Option<PathBuf> {
    let text = std::fs::read_to_string(worktree.join(".git")).ok()?;
    let dir = text.trim().strip_prefix("gitdir:")?.trim();
    let dir = Path::new(dir);
    Some(if dir.is_absolute() {
        dir.to_path_buf()
    } else {
        worktree.join(dir)
    })
}

/// The repository's common directory, from the admin directory's `commondir` file.
fn common_dir(admin: &Path) -> Option<PathBuf> {
    let text = std::fs::read_to_string(admin.join("commondir")).ok()?;
    let dir = Path::new(text.trim());
    Some(if dir.is_absolute() {
        dir.to_path_buf()
    } else {
        admin.join(dir)
    })
}

fn is_stale(path: &Path, min_age: Duration) -> bool {
    std::fs::metadata(path)
        .and_then(|meta| meta.modified())
        .ok()
        .and_then(|modified| SystemTime::now().duration_since(modified).ok())
        .is_some_and(|age| age >= min_age)
}

/// Removes `path` if it is older than `min_age`, and says whether it did. A stale lock that cannot
/// be removed is logged; one that vanished meanwhile is not a failure.
fn remove_if_stale(path: &Path, min_age: Duration) -> bool {
    if !is_stale(path, min_age) {
        return false;
    }
    match std::fs::remove_file(path) {
        Ok(()) => true,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => false,
        Err(error) => {
            tracing::warn!(path = %path.display(), %error, "could not remove a stale git lock");
            false
        }
    }
}

/// Removes every `*.lock` file under `dir` older than `min_age`; `recurse` walks sub-directories
/// (the loose refs). Returns what it removed. Best effort: anything unreadable is left alone.
pub(super) fn sweep_locks(dir: &Path, min_age: Duration, recurse: bool) -> Vec<PathBuf> {
    let mut removed = Vec::new();
    let Ok(entries) = std::fs::read_dir(dir) else {
        return removed;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(kind) = entry.file_type() else {
            continue;
        };
        if kind.is_dir() {
            if recurse {
                removed.extend(sweep_locks(&path, min_age, true));
            }
        } else if path.extension().is_some_and(|ext| ext == "lock")
            && remove_if_stale(&path, min_age)
        {
            removed.push(path);
        }
    }
    removed
}

/// Sweeps the stale locks of `worktree`: its admin directory (`HEAD.lock`, `index.lock`), the
/// common directory's loose refs, and the common `packed-refs.lock`, `config.lock` and
/// `packed-refs.new` (the last only once no `packed-refs.lock` is left). While a git of ours runs
/// against the worktree or the project, a live sibling's lock is not stale: the admin directory is
/// skipped and a common file must be older than `ABANDONED_LOCK_AGE`.
pub(super) async fn clear_stale_worktree_locks(project_root: &Path, worktree: &Path) {
    use super::transport::in_flight;
    let busy = in_flight::any(worktree) || in_flight::any(project_root);
    let worktree = worktree.to_path_buf();
    let removed = tokio::task::spawn_blocking(move || {
        let Some(admin) = admin_dir(&worktree) else {
            return Vec::new();
        };
        let (mut removed, common_age) = if busy {
            (Vec::new(), ABANDONED_LOCK_AGE)
        } else {
            (sweep_locks(&admin, STALE_LOCK_AGE, false), STALE_LOCK_AGE)
        };
        if let Some(common) = common_dir(&admin) {
            removed.extend(sweep_locks(&common.join("refs"), common_age, true));
            removed.extend(
                ["packed-refs.lock", "config.lock"]
                    .into_iter()
                    .map(|name| common.join(name))
                    .filter(|path| remove_if_stale(path, common_age)),
            );
            // After the locks: a `packed-refs.lock` still there may have a writer behind it.
            let packed_new = common.join("packed-refs.new");
            if matches!(common.join("packed-refs.lock").try_exists(), Ok(false))
                && remove_if_stale(&packed_new, common_age)
            {
                removed.push(packed_new);
            }
        }
        removed
    })
    .await
    .unwrap_or_default();
    for path in removed {
        tracing::warn!(path = %path.display(), "removed a stale git lock before using the worktree");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lock_aged(path: &Path, age: Duration) {
        let file = std::fs::File::create(path).expect("lock file");
        file.set_modified(SystemTime::now() - age).expect("mtime");
    }

    #[test]
    fn an_old_lock_is_removed_and_a_fresh_one_kept() {
        let dir = tempfile::tempdir().expect("tempdir");
        lock_aged(&dir.path().join("HEAD.lock"), Duration::from_secs(600));
        lock_aged(&dir.path().join("index.lock"), Duration::from_secs(5));
        std::fs::write(dir.path().join("HEAD"), "ref").expect("head");

        let removed = sweep_locks(dir.path(), STALE_LOCK_AGE, false);

        assert_eq!(removed, vec![dir.path().join("HEAD.lock")]);
        assert!(dir.path().join("index.lock").exists());
        assert!(dir.path().join("HEAD").exists(), "only *.lock goes");
    }

    #[test]
    fn ref_locks_are_found_in_sub_directories_only_when_recursing() {
        let dir = tempfile::tempdir().expect("tempdir");
        let heads = dir.path().join("heads").join("fix");
        std::fs::create_dir_all(&heads).expect("dirs");
        lock_aged(&heads.join("ticket-1.lock"), Duration::from_secs(600));

        assert!(sweep_locks(dir.path(), STALE_LOCK_AGE, false).is_empty());
        assert_eq!(sweep_locks(dir.path(), STALE_LOCK_AGE, true).len(), 1);
    }

    #[tokio::test]
    async fn a_worktrees_admin_head_lock_is_cleared_before_use() {
        let root = tempfile::tempdir().expect("tempdir");
        let admin = root
            .path()
            .join("repo")
            .join("worktrees")
            .join("integration-x");
        std::fs::create_dir_all(&admin).expect("admin");
        lock_aged(&admin.join("HEAD.lock"), Duration::from_secs(900));
        let worktree = root.path().join("wt");
        std::fs::create_dir_all(&worktree).expect("wt");
        std::fs::write(
            worktree.join(".git"),
            format!("gitdir: {}\n", admin.display()),
        )
        .expect("gitfile");

        clear_stale_worktree_locks(root.path(), &worktree).await;

        assert!(!admin.join("HEAD.lock").exists());
    }

    #[tokio::test]
    async fn old_common_locks_are_cleared_by_name_only() {
        let root = tempfile::tempdir().expect("tempdir");
        let common = root.path().join("repo");
        let admin = common.join("worktrees").join("integration-x");
        std::fs::create_dir_all(&admin).expect("admin");
        std::fs::write(admin.join("commondir"), "../..\n").expect("commondir");
        let worktree = root.path().join("wt");
        std::fs::create_dir_all(&worktree).expect("wt");
        std::fs::write(
            worktree.join(".git"),
            format!("gitdir: {}\n", admin.display()),
        )
        .expect("gitfile");
        let old = Duration::from_secs(900);
        lock_aged(&common.join("packed-refs.lock"), old);
        lock_aged(&common.join("config.lock"), old);
        lock_aged(&common.join("index.lock"), old);

        clear_stale_worktree_locks(root.path(), &worktree).await;

        assert!(!common.join("packed-refs.lock").exists());
        assert!(!common.join("config.lock").exists());
        assert!(common.join("index.lock").exists(), "not swept");

        lock_aged(&common.join("config.lock"), Duration::from_secs(5));
        clear_stale_worktree_locks(root.path(), &worktree).await;

        assert!(common.join("config.lock").exists(), "fresh lock kept");
    }

    #[tokio::test]
    async fn a_leftover_packed_refs_new_goes_only_when_old_and_unlocked() {
        let root = tempfile::tempdir().expect("tempdir");
        let common = root.path().join("repo");
        let admin = common.join("worktrees").join("integration-x");
        std::fs::create_dir_all(&admin).expect("admin");
        std::fs::write(admin.join("commondir"), "../..\n").expect("commondir");
        let worktree = root.path().join("wt");
        std::fs::create_dir_all(&worktree).expect("wt");
        std::fs::write(
            worktree.join(".git"),
            format!("gitdir: {}\n", admin.display()),
        )
        .expect("gitfile");
        let packed_new = common.join("packed-refs.new");
        let packed_lock = common.join("packed-refs.lock");
        let old = Duration::from_secs(900);
        let fresh = Duration::from_secs(5);

        lock_aged(&packed_new, old);
        clear_stale_worktree_locks(root.path(), &worktree).await;
        assert!(!packed_new.exists(), "old and unlocked");

        lock_aged(&packed_new, fresh);
        clear_stale_worktree_locks(root.path(), &worktree).await;
        assert!(packed_new.exists(), "fresh file kept");

        lock_aged(&packed_new, old);
        lock_aged(&packed_lock, fresh);
        clear_stale_worktree_locks(root.path(), &worktree).await;
        assert!(packed_lock.exists(), "fresh lock kept");
        assert!(packed_new.exists(), "its holder may be writing it");

        lock_aged(&packed_lock, old);
        clear_stale_worktree_locks(root.path(), &worktree).await;
        assert!(!packed_lock.exists(), "stale lock removed");
        assert!(!packed_new.exists(), "removed in the same sweep");
    }

    #[tokio::test]
    async fn a_git_in_flight_spares_all_but_abandoned_common_locks() {
        use crate::execution::git_exec::transport::in_flight;

        let root = tempfile::tempdir().expect("tempdir");
        let common = root.path().join("repo");
        let admin = common.join("worktrees").join("integration-x");
        let heads = common.join("refs").join("heads");
        std::fs::create_dir_all(&admin).expect("admin");
        std::fs::create_dir_all(&heads).expect("heads");
        std::fs::write(admin.join("commondir"), "../..\n").expect("commondir");
        let worktree = root.path().join("wt");
        std::fs::create_dir_all(&worktree).expect("wt");
        std::fs::write(
            worktree.join(".git"),
            format!("gitdir: {}\n", admin.display()),
        )
        .expect("gitfile");
        let abandoned = ABANDONED_LOCK_AGE + Duration::from_secs(60);
        let common_locks = [
            heads.join("ticket-1.lock"),
            common.join("packed-refs.lock"),
            common.join("config.lock"),
            // Last, so it is re-aged with the lock that guards it.
            common.join("packed-refs.new"),
        ];

        for busy_path in [root.path(), worktree.as_path()] {
            let _git = in_flight::Guard::enter(busy_path);
            for lock in &common_locks {
                lock_aged(lock, Duration::from_secs(900));
            }
            lock_aged(&admin.join("HEAD.lock"), abandoned);
            lock_aged(&common.join("index.lock"), abandoned);

            clear_stale_worktree_locks(root.path(), &worktree).await;

            for lock in &common_locks {
                assert!(lock.exists(), "may still be held: {}", lock.display());
            }

            for lock in &common_locks {
                lock_aged(lock, abandoned);
            }
            clear_stale_worktree_locks(root.path(), &worktree).await;

            for lock in &common_locks {
                assert!(!lock.exists(), "abandoned: {}", lock.display());
            }
            // With no lock beside it, only its age spares a `packed-refs.new`.
            let packed_new = common.join("packed-refs.new");
            lock_aged(&packed_new, Duration::from_secs(900));
            clear_stale_worktree_locks(root.path(), &worktree).await;
            assert!(packed_new.exists(), "may still be written");
            assert!(admin.join("HEAD.lock").exists(), "admin dir kept");
            assert!(common.join("index.lock").exists(), "not swept");
        }
    }
}
