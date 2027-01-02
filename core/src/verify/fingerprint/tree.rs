//! The content hash of a git tree, for comparing code between machines.
//!
//! The hash of a worktree reads the bytes on disk, so a checkout with CRLF and one with LF differ
//! over the same commit. This one reads what git stored. The two never match each other: a marker
//! opens this one.

use std::ffi::OsStr;
use std::path::Path;

use sha2::{Digest, Sha256};

use super::{LIST_TIMEOUT, PIN_FILES, hex};
use crate::tests_map;

/// The content hash of `tree` (a full object id) as a group reads it. A group that reads ignored
/// files has none, because a tree does not hold them: the caller runs that group where it is.
pub async fn tree_content_hash(
    repo: &Path,
    tree: &str,
    reads: Option<&[String]>,
    include_ignored: bool,
    environment: &str,
) -> Result<String, String> {
    if include_ignored {
        return Err("a group that reads ignored files has no git tree hash".to_string());
    }
    if !matches!(tree.len(), 40 | 64) || !tree.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err(format!("not a full object id: {tree:?}"));
    }
    let args = ["ls-tree", "-r", "-z", "--full-tree", tree].map(OsStr::new);
    let result = crate::execution::git_exec::run_git(repo, &args, LIST_TIMEOUT).await?;
    if !result.succeeded() {
        return Err(format!(
            "git ls-tree failed ({:?}): {}",
            result.exit_code, result.output_tail
        ));
    }
    // Each entry is `<mode> <type> <id>\t<path>`.
    let mut entries: Vec<(&str, &str)> = Vec::new();
    for entry in result.stdout.split('\0').filter(|entry| !entry.is_empty()) {
        let (object, path) = entry
            .split_once('\t')
            .ok_or_else(|| format!("git ls-tree printed an entry without a path: {entry:?}"))?;
        entries.push((path, object));
    }
    entries.sort_unstable();

    let mut hasher = Sha256::new();
    hasher.update(format!("git-tree\0environment\0{environment}\0pins\0").as_bytes());
    for name in PIN_FILES {
        let object = entries
            .iter()
            .find(|(path, _)| *path == name)
            .map_or("-", |(_, object)| *object);
        hasher.update(format!("{name}\0{object}\0").as_bytes());
    }
    hasher.update(b"files\0");
    for (path, object) in &entries {
        let read = reads.is_none_or(|reads| {
            reads
                .iter()
                .any(|pattern| tests_map::matches(pattern, path))
        });
        if read {
            hasher.update(format!("{path}\0{object}\0").as_bytes());
        }
    }
    Ok(hex(hasher))
}

#[cfg(test)]
mod tests {
    use super::super::content_hash_with;
    use super::*;

    fn git(dir: &Path, args: &[&str]) -> String {
        let output = std::process::Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(["-c", "user.name=t", "-c", "user.email=t@t"])
            .args(args)
            .output()
            .unwrap();
        assert!(output.status.success(), "git {args:?}: {output:?}");
        String::from_utf8(output.stdout).unwrap().trim().to_string()
    }

    fn write(dir: &Path, path: &str, text: &str) {
        let full = dir.join(path);
        std::fs::create_dir_all(full.parent().unwrap()).unwrap();
        std::fs::write(full, text).unwrap();
    }

    fn commit(dir: &Path) -> String {
        git(dir, &["add", "-A"]);
        git(dir, &["commit", "-q", "--allow-empty", "-m", "x"]);
        git(dir, &["rev-parse", "HEAD^{tree}"])
    }

    fn repo() -> (tempfile::TempDir, String) {
        let dir = tempfile::tempdir().unwrap();
        git(dir.path(), &["init", "-q"]);
        write(dir.path(), ".gitattributes", "* text=auto\n");
        write(dir.path(), "core/a.rs", "fn a() {}\n");
        write(dir.path(), "docs/b.md", "# b\n");
        let tree = commit(dir.path());
        (dir, tree)
    }

    async fn hash(dir: &Path, tree: &str, reads: &[String]) -> String {
        tree_content_hash(dir, tree, Some(reads), false, "env")
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn tree_hash_ignores_line_endings_on_disk() {
        let (dir, tree) = repo();
        let reads = vec!["core/".to_string()];
        let of_tree = hash(dir.path(), &tree, &reads).await;
        let on_disk = content_hash_with(dir.path(), Some(&reads), false, "env")
            .await
            .unwrap();
        write(dir.path(), "core/a.rs", "fn a() {}\r\n");
        let crlf_tree = commit(dir.path());
        let crlf_on_disk = content_hash_with(dir.path(), Some(&reads), false, "env")
            .await
            .unwrap();
        assert_eq!(of_tree, hash(dir.path(), &crlf_tree, &reads).await);
        assert_ne!(on_disk, crlf_on_disk);
        assert_ne!(of_tree, on_disk, "the two kinds never match");
    }

    #[tokio::test]
    async fn tree_hash_follows_reads_pins_and_environment() {
        let (dir, tree) = repo();
        let reads = vec!["core/".to_string()];
        let first = hash(dir.path(), &tree, &reads).await;
        write(dir.path(), "docs/b.md", "# other\n");
        let outside = commit(dir.path());
        assert_ne!(tree, outside);
        assert_eq!(first, hash(dir.path(), &outside, &reads).await);
        write(dir.path(), ".nvmrc", "27\n");
        let pinned = commit(dir.path());
        assert_ne!(first, hash(dir.path(), &pinned, &reads).await);
        write(dir.path(), "core/a.rs", "fn b() {}\n");
        let inside = commit(dir.path());
        assert_ne!(
            hash(dir.path(), &pinned, &reads).await,
            hash(dir.path(), &inside, &reads).await
        );
        let other_environment = tree_content_hash(dir.path(), &tree, Some(&reads), false, "other")
            .await
            .unwrap();
        assert_ne!(first, other_environment);
    }

    #[tokio::test]
    async fn ignored_files_and_anything_but_an_object_id_are_refused() {
        let (dir, tree) = repo();
        let ignored = tree_content_hash(dir.path(), &tree, None, true, "env").await;
        assert!(ignored.is_err());
        let option = tree_content_hash(dir.path(), "--help", None, false, "env").await;
        assert!(option.is_err());
    }
}
