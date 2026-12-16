//! The triage rule `stale_park_landed`: closes the open `stale-park-*` decision of a tree whose
//! feature branch has already landed on the project's integration branch. Anything it cannot prove
//! (job, branch, project root or git) leaves the row open.

use std::collections::HashMap;
use std::path::Path;
use std::time::Instant;

use sqlx::SqlitePool;

use super::store::StoreError;
use super::triage_rules::{Reason, close_decision_by_rule};
use crate::execution::git_exec::{self, OPERATION_TIMEOUT, branch_exists};
use crate::execution::land::{IntegrationBranch, integration_branch_reading};
use crate::tree_job::store;

/// Closes every open, never reopened `stale-park-*` decision whose tree's feature branch tip has
/// landed on the integration branch. Git is asked once per distinct (project, feature branch).
/// Returns how many rows it closed.
pub(super) async fn close_landed(pool: &SqlitePool, run_id: &str) -> Result<usize, StoreError> {
    let ids: Vec<String> = sqlx::query_scalar(
        "SELECT id FROM decisions WHERE status = 'open' AND reopened_at IS NULL \
         AND id LIKE 'stale-park-%' ORDER BY at, id",
    )
    .fetch_all(pool)
    .await?;
    let mut checked: HashMap<(String, String), bool> = HashMap::new();
    let mut closed = 0;
    for id in ids {
        let Some(job_id) = id.strip_prefix("stale-park-") else {
            continue;
        };
        let job = match store::load(pool, job_id).await {
            Ok(Some(job)) => job,
            Ok(None) => continue,
            Err(error) => {
                tracing::warn!(job = job_id, %error, "could not read the job of a decision");
                continue;
            }
        };
        let Some(project) = job.project_id.clone() else {
            continue;
        };
        let feature = job.manifest.feature_branch.clone();
        if feature.trim().is_empty() {
            continue;
        }
        let key = (project, feature);
        let landed = match checked.get(&key) {
            Some(landed) => *landed,
            None => {
                let landed = is_landed(pool, &key.0, &key.1).await;
                checked.insert(key, landed);
                landed
            }
        };
        if landed && close_decision_by_rule(pool, run_id, &id, Reason::TreeWorkLanded).await? {
            closed += 1;
        }
    }
    Ok(closed)
}

/// Whether the local branch `feature` of `project` has landed on its integration branch. `false`
/// on any doubt. The integration branch is only read, never recorded.
async fn is_landed(pool: &SqlitePool, project: &str, feature: &str) -> bool {
    let Ok(Some(root)) = crate::inspect::project_root(pool, project).await else {
        return false;
    };
    let root = Path::new(&root);
    if !root.is_dir() {
        return false;
    }
    let deadline = Instant::now() + OPERATION_TIMEOUT;
    let target = match integration_branch_reading(pool, project, deadline).await {
        Ok(IntegrationBranch::Declared { branch } | IntegrationBranch::Derived { branch }) => {
            branch
        }
        _ => return false,
    };
    // The integration branch is trivially its own ancestor and proves nothing.
    if feature == target || !matches!(branch_exists(root, feature, deadline).await, Ok(true)) {
        return false;
    }
    // Full refs, so a tag of the same name is never read instead of the branch.
    matches!(
        git_exec::is_landed(
            root,
            &format!("refs/heads/{feature}"),
            &format!("refs/heads/{target}"),
            deadline,
        )
        .await,
        Ok(true)
    )
}

#[cfg(test)]
mod tests {
    use sqlx::SqlitePool;

    use crate::spec_backlog::triage_rules::{reopen, run_rules};
    use crate::tree_job::driver::tests::{Fixture, code_branch, git_in};

    const JOB: &str = "job-landed";
    const PARK: &str = "stale-park-job-landed";

    /// A job on `feat/tree` (one commit ahead of `master`) with one parked branch and its stale park.
    async fn parked_tree() -> Fixture {
        let fx = Fixture::new().await;
        fx.seed_job(JOB, vec![code_branch("a", "parked", None)], None)
            .await;
        sqlx::query(
            "INSERT INTO decisions (id, tree_id, question, origin, at, status) \
             VALUES (?, ?, 'Parked.', 'agent', '2026-01-01T00:00:00Z', 'open')",
        )
        .bind(PARK)
        .bind(JOB)
        .execute(&fx.state.pool)
        .await
        .unwrap();
        fx
    }

    fn merge_into_master(fx: &Fixture) {
        assert!(git_in(&fx.repo, &["branch", "-f", "master", "feat/tree"]));
    }

    #[tokio::test]
    async fn a_squash_landed_feature_branch_closes_its_stale_park() {
        let fx = parked_tree().await;
        let output = std::process::Command::new("git")
            .arg("-C")
            .arg(&fx.repo)
            .args(["rev-parse", "feat/tree"])
            .output()
            .unwrap();
        let tip = String::from_utf8(output.stdout).unwrap();
        let message =
            crate::execution::git_exec::landing_message("land", &[], "feat/tree", tip.trim());
        assert!(git_in(&fx.repo, &["checkout", "-q", "master"]));
        assert!(git_in(&fx.repo, &["merge", "-q", "--squash", "feat/tree"]));
        assert!(git_in(&fx.repo, &["commit", "-q", "-m", &message]));

        let report = run_rules(&fx.state.pool, false).await.unwrap();

        assert_eq!(report.closed.get("tree_work_landed"), Some(&1));
    }

    async fn row(pool: &SqlitePool) -> (String, Option<String>, Option<String>) {
        sqlx::query_as("SELECT status, closed_reason, closed_by FROM decisions WHERE id = ?")
            .bind(PARK)
            .fetch_one(pool)
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn a_merged_feature_branch_closes_its_stale_park() {
        let fx = parked_tree().await;
        merge_into_master(&fx);

        let report = run_rules(&fx.state.pool, false).await.unwrap();

        assert_eq!(report.closed.get("tree_work_landed"), Some(&1));
        assert_eq!(
            row(&fx.state.pool).await,
            (
                "closed".to_owned(),
                Some("tree_work_landed".to_owned()),
                Some("rule:stale_park_landed".to_owned())
            )
        );
    }

    #[tokio::test]
    async fn an_unmerged_feature_branch_keeps_its_stale_park_open() {
        let fx = parked_tree().await;

        let report = run_rules(&fx.state.pool, false).await.unwrap();

        assert_eq!(report.closed.get("tree_work_landed"), None);
        assert_eq!(row(&fx.state.pool).await.0, "open");
    }

    #[tokio::test]
    async fn a_missing_feature_branch_keeps_its_stale_park_open() {
        let fx = parked_tree().await;
        merge_into_master(&fx);
        assert!(git_in(
            &fx.repo,
            &["branch", "-m", "feat/tree", "feat/gone"]
        ));

        run_rules(&fx.state.pool, false).await.unwrap();

        assert_eq!(row(&fx.state.pool).await.0, "open");
    }

    #[tokio::test]
    async fn a_reopened_stale_park_is_not_closed_again() {
        let fx = parked_tree().await;
        merge_into_master(&fx);
        run_rules(&fx.state.pool, false).await.unwrap();
        reopen(&fx.state.pool, PARK, "owner").await.unwrap();

        let report = run_rules(&fx.state.pool, false).await.unwrap();

        assert_eq!(report.closed.get("tree_work_landed"), None);
        assert_eq!(row(&fx.state.pool).await.0, "open");
    }
}
