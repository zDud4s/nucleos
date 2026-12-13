//! A node's worktree that is gone when its run is launched.
//!
//! A relaunch reuses the cwd stored with the node. When the directory was removed meanwhile (a
//! sweep of a finished tree, a manual cleanup) spawning in it fails with Windows `os error 267`
//! and burns an attempt. `ensure` checks the directory first and, when it is missing, makes it
//! again: from the node's git branch when that still exists, else from the tree's feature branch.
//! A worktree that is there but lacks one of the project's links gets it back (`restore_links`),
//! at launch and before its branch is gated.

use std::path::Path;

use super::open::{git, make_link, project_tree_config, safe_relative};

/// Makes sure `worktree` is a directory with the project's links, re-creating it when it is not.
/// Returns an error text when it could not be made, so the launch fails with a cause instead of a
/// spawn error.
pub(super) async fn ensure(
    project_root: &str,
    worktree: &str,
    git_branch: Option<&str>,
    feature_branch: &str,
) -> Result<(), String> {
    if Path::new(worktree).is_dir() {
        restore_links(project_root, Path::new(worktree)).await;
        return Ok(());
    }
    // A registration that points at the missing directory would make `worktree add` refuse.
    let _ = git(project_root, &["worktree", "prune"]).await;
    let path = worktree.replace('\\', "/");
    let existing = match git_branch {
        Some(branch) => {
            let reference = format!("refs/heads/{branch}");
            git(
                project_root,
                &["rev-parse", "--verify", "--quiet", &reference],
            )
            .await
            .is_ok()
        }
        None => false,
    };
    let added = match (git_branch, existing) {
        (Some(branch), true) => git(project_root, &["worktree", "add", &path, branch]).await,
        (Some(branch), false) => {
            git(
                project_root,
                &["worktree", "add", "-b", branch, &path, feature_branch],
            )
            .await
        }
        (None, _) => {
            return Err(format!(
                "the worktree {worktree} is missing and the node has no git branch to remake it from"
            ));
        }
    };
    added.map_err(|error| {
        format!("the worktree {worktree} is missing and could not be remade: {error}")
    })?;
    restore_links(project_root, Path::new(worktree)).await;
    tracing::warn!(
        worktree,
        "re-created a node worktree that was gone at launch"
    );
    Ok(())
}

/// Gives `worktree` the project's links it lacks, as its first open did. Whatever is already at a
/// link's path stays. A missing worktree and the project root itself are left alone. Best effort: a
/// link that cannot be made is logged, and the node's gate then reports what is missing.
pub(super) async fn restore_links(project_root: &str, worktree: &Path) {
    let root = Path::new(project_root);
    if !worktree.is_dir()
        || matches!(
            (root.canonicalize(), worktree.canonicalize()),
            (Ok(root), Ok(tree)) if root == tree
        )
    {
        return;
    }
    let (_, links) = project_tree_config(project_root).await;
    for name in links.iter().filter(|name| safe_relative(name)) {
        let source = root.join(name);
        let link = worktree.join(name);
        if link.symlink_metadata().is_err()
            && source.exists()
            && let Err(error) = make_link(&source, &link)
        {
            tracing::warn!(link = %name, %error, "worktree link not made");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(dir: &Path, args: &[&str]) {
        let status = std::process::Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(args)
            .status()
            .unwrap();
        assert!(status.success(), "git {args:?}");
    }

    fn repo() -> tempfile::TempDir {
        let dir = crate::execution::git_exec::testkit::space_free_tempdir("nucleos-heal-");
        run(dir.path(), &["init", "-q", "-b", "main"]);
        run(dir.path(), &["config", "user.email", "t@t"]);
        run(dir.path(), &["config", "user.name", "t"]);
        run(dir.path(), &["commit", "-q", "--allow-empty", "-m", "init"]);
        dir
    }

    #[tokio::test]
    async fn a_present_worktree_is_left_alone() {
        let repo = repo();
        let root = repo.path().to_string_lossy().into_owned();
        assert!(ensure(&root, &root, None, "main").await.is_ok());
    }

    #[tokio::test]
    async fn a_missing_worktree_is_remade_from_its_existing_branch() {
        let repo = repo();
        let root = repo.path().to_string_lossy().into_owned();
        let wt = repo.path().join(".claude").join("worktrees").join("tree-a");
        let text = wt.to_string_lossy().replace('\\', "/");
        run(
            repo.path(),
            &["worktree", "add", "-q", "-b", "tree/a", &text],
        );
        std::fs::remove_dir_all(&wt).unwrap();
        assert!(!wt.is_dir());

        ensure(&root, &text, Some("tree/a"), "main").await.unwrap();

        assert!(wt.is_dir());
    }

    #[tokio::test]
    async fn a_missing_worktree_and_branch_are_remade_from_the_feature_branch() {
        let repo = repo();
        let root = repo.path().to_string_lossy().into_owned();
        let wt = repo.path().join(".claude").join("worktrees").join("tree-b");
        let text = wt.to_string_lossy().replace('\\', "/");

        ensure(&root, &text, Some("tree/b"), "main").await.unwrap();

        assert!(wt.is_dir());
    }

    #[tokio::test]
    async fn a_remade_worktree_gets_the_projects_links_and_linking_again_is_accepted() {
        let repo = repo();
        let root = repo.path().to_string_lossy().into_owned();
        let workflow = repo.path().join(".nucleos/workflow");
        std::fs::create_dir_all(&workflow).unwrap();
        std::fs::write(workflow.join("speed.yaml"), "tree:\n  links: [deps]\n").unwrap();
        let source = repo.path().join("deps");
        std::fs::create_dir_all(&source).unwrap();
        std::fs::write(source.join("kept.txt"), "x").unwrap();
        let wt = repo.path().join(".claude").join("worktrees").join("tree-c");
        let text = wt.to_string_lossy().replace('\\', "/");

        ensure(&root, &text, Some("tree/c"), "main").await.unwrap();

        assert!(wt.join("deps/kept.txt").exists());
        make_link(&source, &wt.join("deps")).expect("the same link again");
        assert!(crate::tree_job::open::no_links_left(&wt));
        assert!(wt.join("deps").symlink_metadata().is_err());
        assert!(source.join("kept.txt").exists());
    }

    /// A repo that configures the link `deps` (holding `kept.txt`), with a worktree opened
    /// without it.
    fn unlinked_worktree() -> (tempfile::TempDir, std::path::PathBuf) {
        let repo = repo();
        let workflow = repo.path().join(".nucleos/workflow");
        std::fs::create_dir_all(&workflow).unwrap();
        std::fs::write(workflow.join("speed.yaml"), "tree:\n  links: [deps]\n").unwrap();
        std::fs::create_dir_all(repo.path().join("deps")).unwrap();
        std::fs::write(repo.path().join("deps/kept.txt"), "x").unwrap();
        let wt = repo.path().join(".claude").join("worktrees").join("tree-d");
        let text = wt.to_string_lossy().replace('\\', "/");
        run(
            repo.path(),
            &["worktree", "add", "-q", "-b", "tree/d", &text],
        );
        (repo, wt)
    }

    #[tokio::test]
    async fn an_existing_worktree_lacking_a_configured_link_gets_it() {
        let (repo, wt) = unlinked_worktree();
        let root = repo.path().to_string_lossy().into_owned();
        let text = wt.to_string_lossy().replace('\\', "/");
        assert!(wt.join("deps").symlink_metadata().is_err());

        ensure(&root, &text, Some("tree/d"), "main").await.unwrap();

        let seen = std::fs::read_to_string(wt.join("deps/kept.txt"));
        assert!(crate::tree_job::open::no_links_left(&wt));
        assert_eq!(seen.unwrap(), "x");
        assert!(repo.path().join("deps/kept.txt").exists());
    }

    #[tokio::test]
    async fn whatever_is_already_at_a_link_path_is_left_untouched() {
        let (repo, wt) = unlinked_worktree();
        let root = repo.path().to_string_lossy().into_owned();
        let own = wt.join("deps");
        std::fs::create_dir_all(&own).unwrap();
        std::fs::write(own.join("own.txt"), "mine").unwrap();

        restore_links(&root, &wt).await;

        assert!(!own.symlink_metadata().unwrap().file_type().is_symlink());
        assert_eq!(
            std::fs::read_to_string(own.join("own.txt")).unwrap(),
            "mine"
        );
        assert!(!own.join("kept.txt").exists());

        std::fs::remove_dir_all(&own).unwrap();
        std::fs::write(&own, "a file").unwrap();

        restore_links(&root, &wt).await;

        assert_eq!(std::fs::read_to_string(&own).unwrap(), "a file");
    }

    #[tokio::test]
    async fn restoring_links_does_not_make_a_missing_worktree() {
        let (repo, _) = unlinked_worktree();
        let root = repo.path().to_string_lossy().into_owned();
        let missing = repo.path().join("nowhere");

        restore_links(&root, &missing).await;

        assert!(missing.symlink_metadata().is_err());
    }

    #[tokio::test]
    async fn a_missing_worktree_with_no_branch_is_an_error_naming_the_cause() {
        let repo = repo();
        let root = repo.path().to_string_lossy().into_owned();
        let missing = repo.path().join("nowhere").to_string_lossy().into_owned();
        let error = ensure(&root, &missing, None, "main").await.unwrap_err();
        assert!(error.contains("is missing"), "{error}");
    }
}
