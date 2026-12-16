//! Removes a reclaimed site from disk without ever following a link.
//!
//! A junction or symlink is taken off first and only the link goes, never its target (10.1 #7): on
//! Windows both `git worktree remove` and a naive recursive delete follow a junction and would empty
//! the directory it points at. A site of 1 GiB or more is renamed to `<site>.reclaiming` before the
//! slow deletion, so its name is free at once and a crash mid-delete leaves a marker that
//! `resume_reclaiming` finishes (10.1 #6).

use std::ffi::OsString;
use std::io;
use std::path::{Path, PathBuf};

/// From this size on, a site is renamed before it is deleted.
pub const MOVE_FIRST_BYTES: u64 = 1 << 30;

const RECLAIMING_SUFFIX: &str = ".reclaiming";

#[derive(Debug, PartialEq, Eq)]
pub struct Deleted {
    pub bytes_freed: u64,
    pub moved_to: Option<PathBuf>,
}

/// True for a symlink and, on Windows, a junction or any other reparse point.
fn is_link(meta: &std::fs::Metadata) -> bool {
    crate::central::context::paths::is_link(meta)
}

/// Removes a link or junction only, never the target. Anything that is not a link is refused.
pub fn unlink(path: &Path) -> io::Result<()> {
    let meta = std::fs::symlink_metadata(path)?;
    if !is_link(&meta) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("{} is not a link", path.display()),
        ));
    }
    std::fs::remove_dir(path).or_else(|_| std::fs::remove_file(path))
}

fn remove_file_forced(path: &Path) -> io::Result<()> {
    std::fs::remove_file(path).or_else(|first| {
        // Read-only files (git objects on Windows) refuse removal until the flag is cleared.
        let mut perms = std::fs::metadata(path)?.permissions();
        #[allow(clippy::permissions_set_readonly_false)]
        perms.set_readonly(false);
        std::fs::set_permissions(path, perms)?;
        std::fs::remove_file(path).map_err(|_| first)
    })
}

/// Deletes `path` and everything below it; every link met on the way is unlinked, not entered.
fn delete_tree(path: &Path) -> io::Result<()> {
    let meta = match std::fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error),
    };
    if is_link(&meta) {
        return unlink(path);
    }
    if !meta.is_dir() {
        return remove_file_forced(path);
    }
    for entry in std::fs::read_dir(path)? {
        delete_tree(&entry?.path())?;
    }
    std::fs::remove_dir(path)
}

fn reclaiming_name(path: &Path) -> PathBuf {
    let mut name: OsString = path.as_os_str().to_owned();
    name.push(RECLAIMING_SUFFIX);
    PathBuf::from(name)
}

async fn blocking_delete(path: PathBuf) -> io::Result<()> {
    tokio::task::spawn_blocking(move || delete_tree(&path))
        .await
        .map_err(io::Error::other)?
}

/// Removes the site at `path`. `links` are known links inside it (a project's `node_modules`
/// junction); they are unlinked before anything else. A missing path is not an error.
pub async fn remove_site(path: &Path, bytes: u64, links: &[PathBuf]) -> io::Result<Deleted> {
    let meta = match std::fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return Ok(Deleted {
                bytes_freed: 0,
                moved_to: None,
            });
        }
        Err(error) => return Err(error),
    };
    if is_link(&meta) {
        // The verdict applies to the link itself: nothing behind it is freed or touched.
        unlink(path)?;
        return Ok(Deleted {
            bytes_freed: 0,
            moved_to: None,
        });
    }
    for link in links {
        if matches!(std::fs::symlink_metadata(link), Ok(m) if is_link(&m)) {
            unlink(link)?;
        }
    }
    if bytes >= MOVE_FIRST_BYTES {
        let target = reclaiming_name(path);
        // A marker left by an earlier attempt must be gone before the name is taken again.
        blocking_delete(target.clone()).await?;
        std::fs::rename(path, &target)?;
        blocking_delete(target.clone()).await?;
        return Ok(Deleted {
            bytes_freed: bytes,
            moved_to: Some(target),
        });
    }
    blocking_delete(path.to_path_buf()).await?;
    Ok(Deleted {
        bytes_freed: bytes,
        moved_to: None,
    })
}

/// Finishes the `*.reclaiming` directories a crashed delete left directly under `parent`.
/// Returns how many were removed; one that still fails stays for the next pass.
pub async fn resume_reclaiming(parent: &Path) -> usize {
    let Ok(entries) = std::fs::read_dir(parent) else {
        return 0;
    };
    let leftovers: Vec<PathBuf> = entries
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|path| {
            path.file_name()
                .is_some_and(|name| name.to_string_lossy().ends_with(RECLAIMING_SUFFIX))
        })
        .collect();
    let mut done = 0;
    for path in leftovers {
        match blocking_delete(path.clone()).await {
            Ok(()) => done += 1,
            Err(error) => {
                tracing::warn!(path = %path.display(), %error, "reclaiming leftover not removed");
            }
        }
    }
    done
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A junction on Windows (no privilege needed), a symlink elsewhere.
    fn make_link(target: &Path, link: &Path) {
        #[cfg(windows)]
        {
            let status = std::process::Command::new("cmd")
                .args(["/C", "mklink", "/J"])
                .arg(link)
                .arg(target)
                .output()
                .expect("cmd should start");
            assert!(status.status.success(), "mklink failed");
        }
        #[cfg(not(windows))]
        std::os::unix::fs::symlink(target, link).unwrap();
    }

    fn tree_with_file(dir: &Path) {
        std::fs::create_dir_all(dir.join("sub")).unwrap();
        std::fs::write(dir.join("sub").join("a.txt"), "a").unwrap();
        std::fs::write(dir.join("b.txt"), "b").unwrap();
    }

    #[tokio::test]
    async fn junction_is_unlinked_not_followed() {
        let root = tempfile::tempdir().unwrap();
        let target = root.path().join("target");
        tree_with_file(&target);
        let site = root.path().join("site");
        std::fs::create_dir(&site).unwrap();
        std::fs::write(site.join("own.txt"), "x").unwrap();
        let link = site.join("node_modules");
        make_link(&target, &link);

        remove_site(&site, 10, std::slice::from_ref(&link))
            .await
            .unwrap();
        assert!(!site.exists());
        assert!(target.join("sub").join("a.txt").exists());
        assert!(target.join("b.txt").exists());

        // A link met during the walk (not listed) is unlinked too.
        let site2 = root.path().join("site2");
        std::fs::create_dir(&site2).unwrap();
        make_link(&target, &site2.join("hidden"));
        remove_site(&site2, 10, &[]).await.unwrap();
        assert!(!site2.exists());
        assert!(target.join("b.txt").exists());

        // The path itself being a link removes only the link.
        let direct = root.path().join("direct");
        make_link(&target, &direct);
        remove_site(&direct, 10, &[]).await.unwrap();
        assert!(!direct.exists());
        assert!(target.join("b.txt").exists());
    }

    #[test]
    fn unlink_refuses_a_plain_directory() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("plain");
        tree_with_file(&dir);
        assert!(unlink(&dir).is_err());
        assert!(dir.join("b.txt").exists());
    }

    #[tokio::test]
    async fn large_site_is_renamed_before_deletion() {
        let root = tempfile::tempdir().unwrap();
        let site = root.path().join("big");
        tree_with_file(&site);
        let deleted = remove_site(&site, MOVE_FIRST_BYTES, &[]).await.unwrap();
        assert!(!site.exists());
        let moved = deleted.moved_to.expect("a large site is moved first");
        assert_eq!(moved, root.path().join("big.reclaiming"));
        assert_eq!(deleted.bytes_freed, MOVE_FIRST_BYTES);
        assert!(!moved.exists());
    }

    #[tokio::test]
    async fn resume_reclaiming_finishes_a_leftover() {
        let root = tempfile::tempdir().unwrap();
        let leftover = root.path().join("old.reclaiming");
        tree_with_file(&leftover);
        let keep = root.path().join("keep");
        tree_with_file(&keep);
        assert_eq!(resume_reclaiming(root.path()).await, 1);
        assert!(!leftover.exists());
        assert!(keep.join("b.txt").exists());
    }

    #[tokio::test]
    async fn remove_site_on_a_missing_path_is_ok() {
        let root = tempfile::tempdir().unwrap();
        let deleted = remove_site(&root.path().join("nope"), 5, &[])
            .await
            .unwrap();
        assert_eq!(
            deleted,
            Deleted {
                bytes_freed: 0,
                moved_to: None
            }
        );
    }
}
