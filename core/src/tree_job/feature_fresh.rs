//! A feature branch that already exists when a tree opens a branch may have fallen behind the
//! integration branch (a spec branch reused days later). Building on it would redo work the integration
//! branch already has and end in add/add conflicts, so it is brought up to date first: a fast-forward
//! when it has no commits of its own, else a merge of the integration branch made with `merge-tree` and
//! `commit-tree`, on refs only, so no checkout is touched.

use super::open::git;

async fn is_ancestor(root: &str, ancestor: &str, of: &str) -> bool {
    git(root, &["merge-base", "--is-ancestor", ancestor, of])
        .await
        .is_ok()
}

/// Brings `refs/heads/<feature>` up to date with `refs/heads/<base>`. `Ok(())` when it already contains
/// the base tip, or now does; `Err(reason)` when the merge conflicts or git fails (nothing is changed).
pub(super) async fn bring_up_to_date(root: &str, feature: &str, base: &str) -> Result<(), String> {
    let feature_ref = format!("refs/heads/{feature}");
    let base_ref = format!("refs/heads/{base}");
    let Ok(base_sha) = git(root, &["rev-parse", "--verify", "--quiet", &base_ref]).await else {
        return Ok(());
    };
    if is_ancestor(root, &base_sha, &feature_ref).await {
        return Ok(());
    }
    let old = git(root, &["rev-parse", "--verify", &feature_ref]).await?;
    // Moving a ref under a checkout would leave that checkout's files and index behind it.
    let worktrees = git(root, &["worktree", "list", "--porcelain"]).await?;
    if worktrees
        .lines()
        .any(|line| line.strip_prefix("branch ") == Some(feature_ref.as_str()))
    {
        tracing::warn!(
            feature,
            base,
            "the feature branch is behind the integration branch but checked out: left as it is"
        );
        return Ok(());
    }
    let behind = |why: String| {
        format!("the feature branch {feature} is behind {base} and does not merge cleanly: {why}")
    };
    let new = if is_ancestor(root, &old, &base_sha).await {
        base_sha.clone()
    } else {
        let tree = git(
            root,
            &["merge-tree", "--write-tree", &feature_ref, &base_sha],
        )
        .await
        .map_err(behind)?;
        let message = format!("Merge {base} into {feature}");
        git(
            root,
            &[
                "-c",
                "user.name=nucleos",
                "-c",
                "user.email=nucleos@localhost",
                "commit-tree",
                tree.lines().next().unwrap_or_default(),
                "-p",
                &old,
                "-p",
                &base_sha,
                "-m",
                &message,
            ],
        )
        .await?
    };
    git(root, &["update-ref", &feature_ref, &new, &old]).await?;
    tracing::info!(
        feature,
        base,
        "the feature branch was behind the integration branch: brought up to date"
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sh(dir: &std::path::Path, args: &[&str]) -> String {
        let out = std::process::Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(args)
            .output()
            .unwrap();
        assert!(out.status.success(), "git {args:?}: {out:?}");
        String::from_utf8_lossy(&out.stdout).trim().to_owned()
    }

    fn commit(dir: &std::path::Path, file: &str, text: &str) {
        std::fs::write(dir.join(file), text).unwrap();
        sh(dir, &["add", "-A"]);
        sh(dir, &["commit", "-q", "-m", file]);
    }

    /// `master` with one file, and `feat` branched from it; the checkout stays on `master`.
    fn repo() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path();
        sh(p, &["init", "-q", "-b", "master"]);
        sh(p, &["config", "user.email", "t@t"]);
        sh(p, &["config", "user.name", "t"]);
        commit(p, "base.txt", "base\n");
        sh(p, &["branch", "feat"]);
        dir
    }

    fn root(dir: &tempfile::TempDir) -> String {
        dir.path().to_string_lossy().replace('\\', "/")
    }

    #[tokio::test]
    async fn a_feature_branch_without_own_commits_is_fast_forwarded() {
        let dir = repo();
        let p = dir.path();
        commit(p, "landed.txt", "landed\n");
        bring_up_to_date(&root(&dir), "feat", "master")
            .await
            .unwrap();
        assert_eq!(
            sh(p, &["rev-parse", "feat"]),
            sh(p, &["rev-parse", "master"])
        );
    }

    #[tokio::test]
    async fn a_feature_branch_with_own_commits_gets_the_integration_branch_merged() {
        let dir = repo();
        let p = dir.path();
        sh(p, &["checkout", "-q", "feat"]);
        commit(p, "own.txt", "own\n");
        sh(p, &["checkout", "-q", "master"]);
        commit(p, "landed.txt", "landed\n");
        bring_up_to_date(&root(&dir), "feat", "master")
            .await
            .unwrap();
        let files = sh(p, &["ls-tree", "-r", "--name-only", "feat"]);
        assert!(
            files.contains("own.txt") && files.contains("landed.txt"),
            "{files}"
        );
        sh(p, &["merge-base", "--is-ancestor", "master", "feat"]);
    }

    #[tokio::test]
    async fn a_conflicting_feature_branch_is_refused_and_left_alone() {
        let dir = repo();
        let p = dir.path();
        sh(p, &["checkout", "-q", "feat"]);
        commit(p, "same.txt", "feature\n");
        let before = sh(p, &["rev-parse", "feat"]);
        sh(p, &["checkout", "-q", "master"]);
        commit(p, "same.txt", "master\n");
        let error = bring_up_to_date(&root(&dir), "feat", "master")
            .await
            .unwrap_err();
        assert!(error.contains("does not merge cleanly"), "{error}");
        assert_eq!(sh(p, &["rev-parse", "feat"]), before);
    }

    #[tokio::test]
    async fn a_feature_branch_already_containing_the_base_is_untouched() {
        let dir = repo();
        let p = dir.path();
        let before = sh(p, &["rev-parse", "feat"]);
        bring_up_to_date(&root(&dir), "feat", "master")
            .await
            .unwrap();
        assert_eq!(sh(p, &["rev-parse", "feat"]), before);
    }
}
