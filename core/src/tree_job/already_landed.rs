//! A tree whose work reached the integration branch another way (a manual merge, a land outside
//! the tree's own queue request), so nothing is left to land, is finished as landed instead of
//! waiting for a root or a landing that will never come.

use std::path::Path;
use std::time::Instant;

use serde_json::json;

use super::driver::git;
use super::landing::{check_may_land, finish_landed};
use super::retry::{LAND_ATTEMPTS_KEY, LAND_GONE_FREE_KEY};
use super::store::TreeJob;
use crate::execution::git_exec::{OPERATION_TIMEOUT, is_landed, landing_of};
use crate::state::AppState;

/// Finishes `job` as landed when it is an integration tree whose branches are all settled with at
/// least one merged (`check_may_land`) and whose feature branch already landed on the
/// integration branch (a squash landing naming it, or its tip an ancestor). The landing commit
/// (the integration tip, when the feature is there by ancestry alone) is recorded as `land_sha`,
/// the landing attempts are dropped and the `Estado:` files are written. `Ok(false)` when the
/// tree is left as it was: work not on the integration branch yet, or git cannot tell.
pub(super) async fn finish_if_already_landed(
    state: &AppState,
    job: &mut TreeJob,
) -> Result<bool, String> {
    let pool = &state.pool;
    if job.manifest.extra.get("landing").and_then(|v| v.as_str()) != Some("integration")
        || check_may_land(&job.manifest).is_err()
    {
        return Ok(false);
    }
    let Some(project) = job.project_id.clone() else {
        return Ok(false);
    };
    let root = job.manifest.project_root.clone();
    let Ok(target) = crate::execution::land::integration_branch(
        pool,
        &project,
        Path::new(&root),
        Instant::now() + OPERATION_TIMEOUT,
    )
    .await
    else {
        return Ok(false);
    };
    let target = target.as_str().to_owned();
    let feature = job.manifest.feature_branch.clone();
    let deadline = Instant::now() + OPERATION_TIMEOUT;
    if feature == target
        || is_landed(Path::new(&root), &feature, &target, deadline).await != Ok(true)
    {
        return Ok(false);
    }
    let sha = match landing_of(Path::new(&root), &feature, &target, deadline).await {
        Ok(Some(landing)) => landing,
        // Landed by ancestry alone: no commit names it, so the target's tip stands in.
        Ok(None) => match git(&root, &["rev-parse", &target]).await {
            Ok(tip) => tip,
            Err(_) => return Ok(false),
        },
        Err(_) => return Ok(false),
    };

    job.manifest
        .extra
        .insert("landed_elsewhere".to_owned(), json!(true));
    job.manifest.extra.remove(LAND_ATTEMPTS_KEY);
    job.manifest.extra.remove(LAND_GONE_FREE_KEY);
    finish_landed(pool, job, Some(&sha))
        .await
        .map_err(|e| e.to_string())?;
    super::land_conflict::close_ticket_on(pool, job, &project, &target).await;
    let machine_root = state.machine_config_root.as_deref();
    crate::spec_backlog::estado::write_landed_files(pool, machine_root, &job.id).await;
    Ok(true)
}

#[cfg(test)]
mod tests {
    // The process-wide env guard is held across awaits on purpose, as in the driver tests.
    #![allow(clippy::await_holding_lock)]

    use serde_json::json;

    use crate::execution::git_exec::landing_message;
    use crate::execution::git_exec::tests::sha_of;
    use crate::tree_job::driver::tests::{FakeGate, Fixture, commit_file, git_in, merged_branch};

    /// A squash landing made outside the tree's own queue request finishes the tree, and
    /// `land_sha` is that landing commit rather than whatever master's tip has become since.
    #[tokio::test]
    async fn a_squash_landed_tree_records_the_landing_commit() {
        const JOB: &str = "drv-squash-landed";
        let fx = Fixture::new().await;
        let tip = sha_of(&fx.repo, "feat/tree");
        assert!(git_in(&fx.repo, &["checkout", "-q", "master"]));
        assert!(git_in(&fx.repo, &["merge", "-q", "--squash", "feat/tree"]));
        let message = landing_message("land feat/tree", &[], "feat/tree", &tip);
        assert!(git_in(&fx.repo, &["commit", "-q", "-m", &message]));
        let landing = sha_of(&fx.repo, "master");
        commit_file(&fx.repo, "later.txt", "unrelated\n", "later work");
        fx.seed_job(JOB, vec![merged_branch("api", None)], Some("integration"))
            .await;
        let gate = FakeGate::answering(vec![]);

        fx.tick(JOB, &gate).await;

        let job = fx.job(JOB).await;
        assert_eq!(job.state, "finished");
        assert_eq!(job.manifest.extra.get("land_sha"), Some(&json!(landing)));
        assert_eq!(fx.requests().await, 0, "nothing is queued");
    }
}
