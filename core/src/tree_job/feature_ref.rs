//! A live tree's feature branch has to exist before the driver merges into it, catches a branch up
//! from it or prompts a resolve-conflict run to merge it.
//!
//! The ref can vanish while the tree is live (a landed spec branch whose cleanup deleted it, a manual
//! delete). Without it a catch-up fails open ("not behind") and a merge fails with a conflict-looking
//! reason that starts a resolve-conflict run against a branch that does not exist. `ensure` recreates
//! it from the integration branch when that loses nothing, and otherwise says why it cannot, so the
//! caller parks naming the missing ref. It is idempotent (every sibling branch of the job may call it)
//! and a finished job recreates nothing.

use super::driver::git;
use super::model::JOB_TERMINAL_STATE;
use super::open::project_tree_config;
use super::store::TreeJob;

async fn exists(root: &str, name: &str) -> bool {
    git(
        root,
        &[
            "rev-parse",
            "--verify",
            "--quiet",
            &format!("refs/heads/{name}"),
        ],
    )
    .await
    .is_ok()
}

/// `Ok(())` when the job's feature branch exists afterwards (or the job is finished, or has none),
/// `Err(reason)` naming the missing ref when it is gone and cannot be recreated safely.
pub(super) async fn ensure(job: &TreeJob) -> Result<(), String> {
    let feature = job.manifest.feature_branch.as_str();
    if feature.is_empty() || job.state == JOB_TERMINAL_STATE {
        return Ok(());
    }
    let root = job.manifest.project_root.as_str();
    if exists(root, feature).await {
        return Ok(());
    }
    let missing =
        |why: &str| format!("the feature branch `{feature}` of this tree no longer exists: {why}");
    let (base, _) = project_tree_config(root).await;
    if base == feature || !exists(root, &base).await {
        return Err(missing(&format!(
            "the integration branch `{base}` cannot stand in for it"
        )));
    }
    // Recreating from the integration branch loses nothing only when every commit already merged into
    // the feature branch is in the integration branch too (as after a land of the whole branch).
    for branch in job
        .manifest
        .branches
        .values()
        .filter(|b| b.state == "merged")
    {
        let Some(git_branch) = branch.git_branch.as_deref() else {
            continue;
        };
        if !exists(root, git_branch).await {
            continue;
        }
        let in_base = git(
            root,
            &[
                "merge-base",
                "--is-ancestor",
                &format!("refs/heads/{git_branch}"),
                &format!("refs/heads/{base}"),
            ],
        )
        .await
        .is_ok();
        if !in_base {
            return Err(missing(&format!(
                "merged branch {} is not in `{base}`, so recreating it from there would lose work",
                branch.name
            )));
        }
    }
    match git(root, &["branch", feature, &format!("refs/heads/{base}")]).await {
        Ok(_) => {
            tracing::warn!(job = %job.id, feature, base = %base, "the feature branch was missing: recreated from the integration branch");
            Ok(())
        }
        // A sibling got there first.
        Err(_) if exists(root, feature).await => Ok(()),
        Err(error) => Err(missing(&format!(
            "recreating it from `{base}` failed: {error}"
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tree_job::model::Manifest;
    use crate::tree_job::store::TreeJob;

    fn sh(dir: &std::path::Path, args: &[&str]) -> bool {
        std::process::Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(args)
            .output()
            .is_ok_and(|o| o.status.success())
    }

    fn repo() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path();
        assert!(sh(p, &["init", "-q", "-b", "master"]));
        assert!(sh(p, &["config", "user.email", "t@t"]));
        assert!(sh(p, &["config", "user.name", "t"]));
        assert!(sh(p, &["commit", "-q", "--allow-empty", "-m", "base"]));
        dir
    }

    fn job(dir: &std::path::Path, state: &str) -> TreeJob {
        let manifest = Manifest::new("job-1", "feat/tree", "Ship", &dir.to_string_lossy(), &[]);
        TreeJob {
            id: "job-1".to_owned(),
            root_node_id: "root-1".to_owned(),
            project_id: None,
            feature_branch: Some("feat/tree".to_owned()),
            goal: "Ship".to_owned(),
            state: state.to_owned(),
            manifest,
            contract: None,
            created_at: String::new(),
            updated_at: String::new(),
        }
    }

    #[tokio::test]
    async fn a_missing_feature_branch_is_recreated_from_the_integration_branch_once() {
        let dir = repo();
        let job = job(dir.path(), "running");
        ensure(&job).await.unwrap();
        assert!(sh(
            dir.path(),
            &["rev-parse", "--verify", "refs/heads/feat/tree"]
        ));
        // Idempotent: a second sibling finds it present.
        ensure(&job).await.unwrap();
    }

    #[tokio::test]
    async fn a_finished_job_recreates_nothing() {
        let dir = repo();
        let job = job(dir.path(), JOB_TERMINAL_STATE);
        ensure(&job).await.unwrap();
        assert!(!sh(
            dir.path(),
            &["rev-parse", "--verify", "--quiet", "refs/heads/feat/tree"]
        ));
    }

    #[tokio::test]
    async fn merged_work_missing_from_the_integration_branch_parks_naming_the_missing_ref() {
        let dir = repo();
        let p = dir.path();
        assert!(sh(p, &["checkout", "-q", "-b", "tree/a"]));
        assert!(sh(p, &["commit", "-q", "--allow-empty", "-m", "work"]));
        assert!(sh(p, &["checkout", "-q", "master"]));
        let mut job = job(p, "running");
        let mut branch = crate::tree_job::model::Branch::new("a", &[], "L1", None);
        branch.state = "merged".to_owned();
        branch.git_branch = Some("tree/a".to_owned());
        job.manifest.branches.insert("a".to_owned(), branch);
        let reason = ensure(&job).await.unwrap_err();
        assert!(reason.contains("`feat/tree`"), "{reason}");
        assert!(reason.contains("lose work"), "{reason}");
        assert!(!sh(
            p,
            &["rev-parse", "--verify", "--quiet", "refs/heads/feat/tree"]
        ));
    }
}
