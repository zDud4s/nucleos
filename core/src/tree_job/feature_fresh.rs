//! A feature branch that already exists when a tree opens a branch may have fallen behind the
//! integration branch (a spec branch reused days later). Building on it would redo work the integration
//! branch already has and end in add/add conflicts, so it is brought up to date first: a fast-forward
//! when it has no commits of its own, else a merge of the integration branch made with `merge-tree` and
//! `commit-tree`, on refs only, so no checkout is touched.

use std::process::Stdio;

use super::open::{BaseConflict, git};

/// Why a feature branch could not be brought up to date.
#[derive(Debug)]
pub(super) enum Behind {
    /// The merge of the two tips conflicts: the outcome of that pair of commits, whoever asks again.
    Conflict(Box<BaseConflict>),
    /// git failed for any other reason, which may clear by itself.
    Git(String),
}

impl From<String> for Behind {
    fn from(reason: String) -> Self {
        Behind::Git(reason)
    }
}

/// `git merge-tree --write-tree` of two commits: the merged tree's id, or `Err` with the conflicted
/// files (exit 1) or with git's own failure.
async fn merge_tree(
    root: &str,
    ours: &str,
    theirs: &str,
) -> Result<Result<String, String>, String> {
    let output = tokio::process::Command::new("git")
        .args(["-c", "core.fsmonitor="])
        .arg("-C")
        .arg(root)
        .args(["merge-tree", "--write-tree", "--name-only", ours, theirs])
        .env("GIT_TERMINAL_PROMPT", "0")
        .stdin(Stdio::null())
        .kill_on_drop(true)
        .output()
        .await
        .map_err(|error| format!("git merge-tree: {error}"))?;
    let out = String::from_utf8_lossy(&output.stdout);
    let mut lines = out.lines();
    let tree = lines.next().unwrap_or_default().to_owned();
    match output.status.code() {
        Some(0) => Ok(Ok(tree)),
        Some(1) => Ok(Err(lines
            .take_while(|line| !line.is_empty())
            .collect::<Vec<_>>()
            .join(", "))),
        _ => Err(format!(
            "git merge-tree {ours} {theirs} failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        )),
    }
}

async fn is_ancestor(root: &str, ancestor: &str, of: &str) -> bool {
    git(root, &["merge-base", "--is-ancestor", ancestor, of])
        .await
        .is_ok()
}

/// Brings `refs/heads/<feature>` up to date with `refs/heads/<base>`. `Ok(())` when it already contains
/// the base tip, or now does; `Err` when the merge conflicts or git fails (nothing is changed).
pub(super) async fn bring_up_to_date(root: &str, feature: &str, base: &str) -> Result<(), Behind> {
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
    let new = if is_ancestor(root, &old, &base_sha).await {
        base_sha.clone()
    } else {
        let tree = match merge_tree(root, &old, &base_sha).await? {
            Ok(tree) => tree,
            Err(files) => {
                return Err(Behind::Conflict(Box::new(BaseConflict {
                    reason: format!(
                        "the feature branch {feature} is behind {base} and does not merge \
                         cleanly: conflicts in {files}"
                    ),
                    feature: feature.to_owned(),
                    base: base.to_owned(),
                    feature_sha: old,
                    base_sha,
                })));
            }
        };
        let message = format!("Merge {base} into {feature}");
        git(
            root,
            &[
                "-c",
                "user.name=nucleos",
                "-c",
                "user.email=nucleos@localhost",
                "commit-tree",
                &tree,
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
        let Behind::Conflict(conflict) = error else {
            panic!("a conflict, not {error:?}");
        };
        assert!(
            conflict.reason.contains("does not merge cleanly"),
            "{}",
            conflict.reason
        );
        assert!(conflict.reason.contains("same.txt"), "{}", conflict.reason);
        assert_eq!(conflict.feature_sha, before);
        assert_eq!(conflict.base_sha, sh(p, &["rev-parse", "master"]));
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
