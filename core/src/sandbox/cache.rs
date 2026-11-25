//! Per-tree target dir and caches (sandbox plan D4, Phase 2d).
//!
//! A tree gets its own cache folders, outside the working tree, started as a copy of the owner's
//! seed (the owner's own `target`, `cargo-home`, ...) so the first build is not cold. The tree's
//! profile grants these folders writable and nothing of the owner's; the copy is one-way. When the
//! job ends the caches are removed and the tree itself stays.
//!
//! The folder names are the ones `clean_env` maps to environment variables
//! (`target` -> `CARGO_TARGET_DIR`, and so on): a name outside [`CACHE_NAMES`] gets no variable.

use std::io;
use std::path::{Path, PathBuf};

/// The cache folder names the sandbox environment knows how to point a tool at.
pub const CACHE_NAMES: [&str; 5] = ["target", "cargo-home", "rustup", "gomodcache", "npm-cache"];

/// Written into a caches root when it is made, and required before one is removed: the removal
/// only ever deletes a folder this module created.
const MARKER: &str = ".nucleos-tree-caches";

/// The caches of one tree, living in `root` (outside the tree's working folder).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TreeCaches {
    root: PathBuf,
}

impl TreeCaches {
    /// The caches rooted at `root`. Pure: nothing is created.
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    /// The folders to put in `RunScope::tree_caches`, in [`CACHE_NAMES`] order.
    pub fn paths(&self) -> Vec<PathBuf> {
        CACHE_NAMES.iter().map(|n| self.root.join(n)).collect()
    }

    /// Creates the root and every cache folder, each one a copy of `seed/<name>` when the owner
    /// has one. Symlinks in the seed are skipped: a link could point out of the seed, and the
    /// tree must never reach the owner's files through its own cache. Returns how many seeds
    /// were copied.
    pub fn prepare(&self, seed: Option<&Path>) -> io::Result<usize> {
        std::fs::create_dir_all(&self.root)?;
        std::fs::write(self.root.join(MARKER), b"")?;
        let mut copied = 0;
        for name in CACHE_NAMES {
            let dest = self.root.join(name);
            match seed.map(|s| s.join(name)).filter(|p| is_real_dir(p)) {
                Some(from) => {
                    copy_tree(&from, &dest)?;
                    copied += 1;
                }
                None => std::fs::create_dir_all(&dest)?,
            }
        }
        Ok(copied)
    }

    /// Removes the caches at job end. The tree's own folder is not touched: only a root this
    /// module made (it carries the marker) is deleted, so a wrong path removes nothing.
    pub fn remove(&self) -> io::Result<()> {
        if !self.root.join(MARKER).is_file() {
            return Ok(());
        }
        std::fs::remove_dir_all(&self.root)
    }
}

fn is_real_dir(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_ok_and(|m| m.is_dir())
}

fn copy_tree(from: &Path, to: &Path) -> io::Result<()> {
    std::fs::create_dir_all(to)?;
    for entry in std::fs::read_dir(from)? {
        let entry = entry?;
        let kind = entry.file_type()?;
        let dest = to.join(entry.file_name());
        if kind.is_symlink() {
            continue;
        }
        if kind.is_dir() {
            copy_tree(&entry.path(), &dest)?;
        } else if kind.is_file() {
            std::fs::copy(entry.path(), &dest)?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_tree_caches_start_as_a_copy_of_the_owner_seed() {
        let scratch = tempfile::TempDir::new().unwrap();
        let seed = scratch.path().join("owner-seed");
        std::fs::create_dir_all(seed.join("target/debug")).unwrap();
        std::fs::write(seed.join("target/debug/dep.rlib"), b"built").unwrap();
        std::fs::create_dir_all(seed.join("cargo-home")).unwrap();
        std::fs::write(seed.join("cargo-home/registry"), b"index").unwrap();

        let caches = TreeCaches::new(scratch.path().join("trees-caches").join("tree-1"));
        assert_eq!(caches.prepare(Some(&seed)).unwrap(), 2);

        // A copy: same content, different files.
        let copied = caches.root().join("target/debug/dep.rlib");
        assert_eq!(std::fs::read(&copied).unwrap(), b"built");
        std::fs::write(&copied, b"tree-only").unwrap();
        assert_eq!(
            std::fs::read(seed.join("target/debug/dep.rlib")).unwrap(),
            b"built",
            "the tree wrote through to the owner seed"
        );
        // Every named cache exists, seeded or not, and is what `tree_caches` should carry.
        for path in caches.paths() {
            assert!(path.is_dir(), "{}", path.display());
        }
        assert!(caches.paths().iter().all(|p| p.starts_with(caches.root())));
    }

    #[test]
    fn the_target_dir_is_removed_when_the_job_ends_and_the_tree_stays() {
        let scratch = tempfile::TempDir::new().unwrap();
        let tree = scratch.path().join("trees").join("tree-1");
        std::fs::create_dir_all(&tree).unwrap();
        std::fs::write(tree.join("work.rs"), b"fn main() {}").unwrap();
        let caches = TreeCaches::new(scratch.path().join("caches").join("tree-1"));
        caches.prepare(None).unwrap();
        std::fs::write(caches.root().join("target/obj"), b"x").unwrap();

        caches.remove().unwrap();

        assert!(!caches.root().exists());
        assert!(tree.join("work.rs").is_file(), "the tree must stay");
        // Removing again, or a folder this module never made, is a no-op.
        caches.remove().unwrap();
        let foreign = TreeCaches::new(tree.clone());
        foreign.remove().unwrap();
        assert!(tree.join("work.rs").is_file());
    }
}
