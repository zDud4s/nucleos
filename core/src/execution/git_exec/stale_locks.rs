//! Removing the lock files a killed git left in a daemon-owned worktree's admin directory, in the
//! common directory's loose refs, and on the common `packed-refs` and `config` (those two by name:
//! the rest of the common directory, the main checkout's `index.lock` included, is not swept).
//!
//! A stale `HEAD.lock` made every merge into the integration worktree fail with "is a worktree but is
//! not usable" for hours (114 consecutive failures, 2026-11-19): `reset --hard` cannot move HEAD past
//! it, and nothing ever removed it. `transport::remove_stale_index_lock` covers only the lock of a git
//! the daemon itself just killed; this covers the ones a previous daemon, a crash or an indexer left.

use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

/// A lock younger than this may belong to a git that is still working.
pub(super) const STALE_LOCK_AGE: Duration = Duration::from_secs(120);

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

/// Removes `path` if it is older than `min_age`, and says whether it did.
fn remove_if_stale(path: &Path, min_age: Duration) -> bool {
    is_stale(path, min_age) && std::fs::remove_file(path).is_ok()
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
/// common directory's loose refs, and the common `packed-refs.lock` and `config.lock`. Does nothing
/// while a git of ours runs against the worktree or the project, since a live sibling's lock is not
/// stale.
pub(super) async fn clear_stale_worktree_locks(project_root: &Path, worktree: &Path) {
    use super::transport::in_flight;
    if in_flight::any(worktree) || in_flight::any(project_root) {
        return;
    }
    let worktree = worktree.to_path_buf();
    let removed = tokio::task::spawn_blocking(move || {
        let Some(admin) = admin_dir(&worktree) else {
            return Vec::new();
        };
        let mut removed = sweep_locks(&admin, STALE_LOCK_AGE, false);
        if let Some(common) = common_dir(&admin) {
            removed.extend(sweep_locks(&common.join("refs"), STALE_LOCK_AGE, true));
            removed.extend(
                ["packed-refs.lock", "config.lock"]
                    .into_iter()
                    .map(|name| common.join(name))
                    .filter(|path| remove_if_stale(path, STALE_LOCK_AGE)),
            );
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
}
