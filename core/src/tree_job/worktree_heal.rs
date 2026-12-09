//! A node's worktree that is gone when its run is launched.
//!
//! A relaunch reuses the cwd stored with the node. When the directory was removed meanwhile (a
//! sweep of a finished tree, a manual cleanup) spawning in it fails with Windows `os error 267`
//! and burns an attempt. `ensure` checks the directory first and, when it is missing, makes it
//! again: from the node's git branch when that still exists, else from the tree's feature branch.

use std::path::Path;

use super::open::{git, make_link, project_tree_config, safe_relative};

/// Makes sure `worktree` is a directory, re-creating it when it is not. Returns an error text when
/// it could not be made, so the launch fails with a cause instead of a spawn error.
pub(super) async fn ensure(
    project_root: &str,
    worktree: &str,
    git_branch: Option<&str>,
    feature_branch: &str,
) -> Result<(), String> {
    if Path::new(worktree).is_dir() {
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
    link_project_dirs(project_root, Path::new(worktree)).await;
    tracing::warn!(
        worktree,
        "re-created a node worktree that was gone at launch"
    );
    Ok(())
}

/// Gives a remade worktree the project's links, as its first open did. Best effort: a link that
/// cannot be made is logged, and the node's gate then reports what is missing.
async fn link_project_dirs(project_root: &str, worktree: &Path) {
    let (_, links) = project_tree_config(project_root).await;
    for name in links.iter().filter(|name| safe_relative(name)) {
        let source = Path::new(project_root).join(name);
        if source.exists()
            && let Err(error) = make_link(&source, &worktree.join(name))
        {
            tracing::warn!(link = %name, %error, "remade worktree: link not made");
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

    #[tokio::test]
    async fn a_missing_worktree_with_no_branch_is_an_error_naming_the_cause() {
        let repo = repo();
        let root = repo.path().to_string_lossy().into_owned();
        let missing = repo.path().join("nowhere").to_string_lossy().into_owned();
        let error = ensure(&root, &missing, None, "main").await.unwrap_err();
        assert!(error.contains("is missing"), "{error}");
    }
}
