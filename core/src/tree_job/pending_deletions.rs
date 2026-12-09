//! The deletions a leaf asked for (its handoff's `## Pending deletions`), carried out by the daemon
//! in the branch worktree before the branch's checkpoint commit (ticket #761).
//!
//! A leaf may not delete files, so it lists them. Without this step the checkpoint's `git add -A`
//! commits the very leftovers the leaf meant to have removed. Only relative paths inside the
//! branch's owned paths are touched; everything else is skipped with a reason, and nothing here ever
//! fails the checkpoint.

use std::path::Path;

use sqlx::SqlitePool;

use super::docs_paths::owns;
use super::model::Branch;
use super::report::parse_report;

/// What [`apply`] did: the paths it deleted, and each entry it left alone with the reason.
#[derive(Debug, Default, PartialEq)]
pub(super) struct Applied {
    pub deleted: Vec<String>,
    pub skipped: Vec<(String, String)>,
}

/// Carries out the pending deletions of the handoff the branch's node recorded. Every problem is
/// logged and swallowed: a deletion that cannot run must not stop the branch from being gated.
pub(super) async fn apply_for_branch(pool: &SqlitePool, branch: &Branch) {
    let (Some(worktree), Some(node_id)) = (&branch.worktree, &branch.node_id) else {
        return;
    };
    let handoff = match crate::work_nodes::get(pool, node_id).await {
        Ok(node) => node.handoff_path,
        Err(error) => {
            tracing::warn!(node = %node_id, %error, "could not read the node to find its pending deletions");
            return;
        }
    };
    let Some(handoff) = handoff else {
        return;
    };
    let Ok(text) = tokio::fs::read_to_string(&handoff).await else {
        return;
    };
    let list = parse_report(&text).pending_deletions;
    if list.is_empty() {
        return;
    }
    let applied = apply(Path::new(worktree), &branch.paths, &list).await;
    for (entry, reason) in &applied.skipped {
        tracing::warn!(branch = %branch.name, node = %node_id, entry = %entry, reason = %reason, "pending deletion skipped");
    }
    if !applied.deleted.is_empty() {
        tracing::info!(branch = %branch.name, node = %node_id, deleted = ?applied.deleted, "pending deletions carried out");
    }
}

/// Deletes each entry of `list` in `worktree`, if it is a relative path inside `owned`: a tracked
/// path through `git rm -r`, an untracked one from disk. Never fails; refusals land in `skipped`.
pub(super) async fn apply(worktree: &Path, owned: &[String], list: &[String]) -> Applied {
    let mut applied = Applied::default();
    let root = worktree.to_string_lossy().into_owned();
    for entry in list {
        let path = match normalise(entry) {
            Ok(path) => path,
            Err(reason) => {
                applied.skipped.push((entry.clone(), reason));
                continue;
            }
        };
        if !owned.iter().any(|glob| owns(glob, &path)) {
            applied
                .skipped
                .push((entry.clone(), "outside the branch's owned paths".to_owned()));
            continue;
        }
        let tracked = match super::driver::git(&root, &["ls-files", "--", &path]).await {
            Ok(listed) => !listed.is_empty(),
            Err(error) => {
                applied.skipped.push((entry.clone(), error));
                continue;
            }
        };
        if tracked
            && let Err(error) =
                super::driver::git(&root, &["rm", "-r", "-q", "--ignore-unmatch", "--", &path])
                    .await
        {
            applied.skipped.push((entry.clone(), error));
            continue;
        }
        // Whatever `git rm` left (an untracked file, or untracked files in a tracked directory).
        let on_disk = worktree.join(&path);
        let removed = match tokio::fs::symlink_metadata(&on_disk).await {
            Ok(meta) if meta.is_dir() => tokio::fs::remove_dir_all(&on_disk).await.map(|_| true),
            Ok(_) => tokio::fs::remove_file(&on_disk).await.map(|_| true),
            Err(_) => Ok(false),
        };
        match removed {
            Ok(removed) if tracked || removed => applied.deleted.push(path),
            Ok(_) => applied
                .skipped
                .push((entry.clone(), "nothing there to delete".to_owned())),
            Err(error) => applied
                .skipped
                .push((entry.clone(), format!("could not delete it: {error}"))),
        }
    }
    applied
}

/// The relative path an entry names: bullets and backticks stripped, the leading path token taken.
/// `Err` carries why the entry is not deleted (prose, absolute, `..`, the `.git` dir).
fn normalise(entry: &str) -> Result<String, String> {
    let line = entry.trim();
    let line = line
        .strip_prefix("- ")
        .or_else(|| line.strip_prefix("* "))
        .unwrap_or(line)
        .trim();
    let token = line.split_whitespace().next().unwrap_or_default();
    let token = token
        .trim_matches(|c: char| matches!(c, '`' | '"' | '\''))
        .trim_end_matches([',', ';', ':'])
        .trim_matches(|c: char| matches!(c, '`' | '"' | '\''))
        .replace('\\', "/");
    if token.is_empty() {
        return Err("not a path".to_owned());
    }
    if token.starts_with('/') || token.contains(':') {
        return Err("absolute path refused".to_owned());
    }
    let token = token.strip_prefix("./").unwrap_or(&token);
    let path = token.trim_end_matches('/');
    let segments: Vec<&str> = path.split('/').collect();
    if segments.contains(&"..") {
        return Err("`..` refused".to_owned());
    }
    if segments.first() == Some(&".git") {
        return Err("the .git directory is refused".to_owned());
    }
    let path_chars = path
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '/' | '.' | '_' | '-' | '@' | '+'));
    if path.is_empty()
        || !path_chars
        || !(path.contains('/') || path.contains('.'))
        || segments.iter().any(|s| s.is_empty() || *s == ".")
    {
        return Err("not a relative path (prose)".to_owned());
    }
    Ok(path.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;

    fn run_git(dir: &Path, args: &[&str]) {
        let status = Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(args)
            .status()
            .unwrap();
        assert!(status.success(), "git {args:?}");
    }

    /// A repo with one committed file `core/a.rs`, one committed dir `core/old/`, and one committed
    /// file outside the owned paths, `docs/keep.md`.
    fn repo() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        run_git(root, &["init", "-q"]);
        run_git(root, &["config", "user.email", "t@example.invalid"]);
        run_git(root, &["config", "user.name", "t"]);
        std::fs::create_dir_all(root.join("core/old")).unwrap();
        std::fs::create_dir_all(root.join("docs")).unwrap();
        std::fs::write(root.join("core/a.rs"), "a").unwrap();
        std::fs::write(root.join("core/old/b.rs"), "b").unwrap();
        std::fs::write(root.join("docs/keep.md"), "k").unwrap();
        run_git(root, &["add", "-A"]);
        run_git(root, &["commit", "-q", "-m", "init"]);
        dir
    }

    fn owned() -> Vec<String> {
        vec!["core/**".to_owned()]
    }

    fn tracked(root: &Path, path: &str) -> bool {
        let out = Command::new("git")
            .arg("-C")
            .arg(root)
            .args(["ls-files", "--", path])
            .output()
            .unwrap();
        !out.stdout.is_empty()
    }

    #[tokio::test]
    async fn a_tracked_file_and_a_tracked_dir_are_removed_through_git() {
        let dir = repo();
        let root = dir.path();
        let list = vec![
            "`core/a.rs`".to_owned(),
            "core/old/ (the old module)".to_owned(),
        ];

        let applied = apply(root, &owned(), &list).await;

        assert_eq!(applied.deleted, vec!["core/a.rs", "core/old"]);
        assert!(applied.skipped.is_empty(), "{:?}", applied.skipped);
        assert!(!root.join("core/a.rs").exists());
        assert!(!root.join("core/old").exists());
        assert!(!tracked(root, "core/a.rs"));
        assert!(!tracked(root, "core/old"));
    }

    #[tokio::test]
    async fn an_untracked_file_and_dir_are_removed_from_disk() {
        let dir = repo();
        let root = dir.path();
        std::fs::write(root.join("core/stray.rs"), "s").unwrap();
        std::fs::create_dir_all(root.join("core/scratch/deep")).unwrap();
        std::fs::write(root.join("core/scratch/deep/x.txt"), "x").unwrap();
        let list = vec!["core/stray.rs".to_owned(), "- core/scratch/".to_owned()];

        let applied = apply(root, &owned(), &list).await;

        assert_eq!(applied.deleted, vec!["core/stray.rs", "core/scratch"]);
        assert!(!root.join("core/stray.rs").exists());
        assert!(!root.join("core/scratch").exists());
    }

    #[tokio::test]
    async fn a_path_outside_the_owned_paths_is_skipped_and_kept() {
        let dir = repo();
        let root = dir.path();

        let applied = apply(root, &owned(), &["docs/keep.md".to_owned()]).await;

        assert!(applied.deleted.is_empty());
        assert_eq!(applied.skipped.len(), 1);
        assert!(
            applied.skipped[0].1.contains("outside"),
            "{:?}",
            applied.skipped
        );
        assert!(root.join("docs/keep.md").exists());
        assert!(tracked(root, "docs/keep.md"));
    }

    #[tokio::test]
    async fn parent_traversal_absolute_and_prose_entries_are_skipped() {
        let dir = repo();
        let root = dir.path();
        let absolute = root.join("core/a.rs").to_string_lossy().into_owned();
        let list = vec![
            "core/../docs/keep.md".to_owned(),
            "../outside.rs".to_owned(),
            "/core/a.rs".to_owned(),
            absolute,
            "C:\\core\\a.rs".to_owned(),
            "Remove the old module once it is unused".to_owned(),
        ];

        let applied = apply(root, &owned(), &list).await;

        assert!(applied.deleted.is_empty(), "{:?}", applied.deleted);
        assert_eq!(applied.skipped.len(), list.len());
        let reasons: Vec<&str> = applied.skipped.iter().map(|(_, r)| r.as_str()).collect();
        assert!(reasons[0].contains(".."), "{reasons:?}");
        assert!(reasons[1].contains(".."), "{reasons:?}");
        assert!(reasons[2].contains("absolute"), "{reasons:?}");
        assert!(reasons[3].contains("absolute"), "{reasons:?}");
        assert!(reasons[4].contains("absolute"), "{reasons:?}");
        assert!(reasons[5].contains("prose"), "{reasons:?}");
        assert!(root.join("core/a.rs").exists());
        assert!(root.join("docs/keep.md").exists());
    }

    #[test]
    fn normalise_takes_the_leading_path_token() {
        assert_eq!(normalise("- `core/a.rs` (dead)").unwrap(), "core/a.rs");
        assert_eq!(normalise("* ./core/old/").unwrap(), "core/old");
        assert_eq!(normalise("core\\win\\x.rs,").unwrap(), "core/win/x.rs");
        assert!(normalise(".git/config").is_err());
        assert!(normalise("none").is_err());
    }
}
