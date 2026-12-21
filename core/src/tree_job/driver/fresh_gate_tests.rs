//! Test-only: a branch is brought up to the last green integration branch before its gate, once per
//! integration sha. Real git repository, real VCS queue.

#![allow(clippy::await_holding_lock)]

use serde_json::json;

use super::fresh_gate::before_gate;
use super::tests::{Fixture, code_branch, commit_file, git_in};
use crate::execution::git_exec::testkit::space_free_tempdir;
use crate::tree_job::model::Branch;

fn git_out(fx: &Fixture, args: &[&str]) -> String {
    let output = std::process::Command::new("git")
        .arg("-C")
        .arg(&fx.repo)
        .args(args)
        .output()
        .expect("git should start");
    String::from_utf8_lossy(&output.stdout).trim().to_owned()
}

/// Makes `master` the integration branch and turns the setting on or off. The main checkout stands on
/// `feat/tree`, which would otherwise read as the integration branch.
fn configure(fx: &Fixture, fresh: bool) {
    let workflow = fx.repo.join(".nucleos/workflow");
    // `configure` may run again on the same repository.
    for dir in [fx.repo.join(".nucleos"), workflow.clone()] {
        let _ = std::fs::create_dir(dir);
    }
    std::fs::write(
        workflow.join("speed.yaml"),
        format!("tree:\n  base_branch: master\n  fresh_before_gate: {fresh}\n"),
    )
    .unwrap();
    // `commit_file` stages everything: the config must not travel into a commit.
    let exclude = fx.repo.join(".git/info/exclude");
    std::fs::write(&exclude, "/.nucleos/\n").unwrap();
}

/// A commit on master after the tree opened; returns the new tip.
fn master_commit(fx: &Fixture, file: &str, text: &str) -> String {
    assert!(git_in(&fx.repo, &["checkout", "-q", "master"]));
    commit_file(&fx.repo, file, text, "master fix");
    assert!(git_in(&fx.repo, &["checkout", "-q", "feat/tree"]));
    git_out(fx, &["rev-parse", "master"])
}

/// Records `sha` as the post-land gate's last green sha, with no red recorded.
async fn green_at(fx: &Fixture, sha: &str) {
    sqlx::query("DELETE FROM postgate_state")
        .execute(&fx.state.pool)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO postgate_state (project_id, target, last_green_sha) VALUES ('alpha', 'master', ?)",
    )
    .bind(sha)
    .execute(&fx.state.pool)
    .await
    .unwrap();
}

async fn seed(fx: &Fixture, job: &str, branch: Branch) {
    fx.seed_job(job, vec![branch], None).await;
}

fn gating_branch() -> Branch {
    code_branch("api", "gating", None)
}

/// One call of the hook, on the stored job.
async fn run(fx: &Fixture, job: &str) -> bool {
    let mut stored = fx.job(job).await;
    before_gate(&fx.state, &mut stored, "api", &mut Vec::new())
        .await
        .expect("the hook answers")
}

fn contains_master(fx: &Fixture, branch: &str) -> bool {
    git_in(&fx.repo, &["merge-base", "--is-ancestor", "master", branch])
}

#[tokio::test]
async fn before_gate_off_by_config_changes_nothing() {
    const JOB: &str = "fresh-off";
    let fx = Fixture::new().await;
    configure(&fx, false);
    let tip = master_commit(&fx, "master-fix.txt", "fixed on master\n");
    green_at(&fx, &tip).await;
    seed(&fx, JOB, gating_branch()).await;

    assert!(!run(&fx, JOB).await);

    assert_eq!(fx.requests().await, 0);
    assert!(
        !fx.branch(JOB, "api")
            .await
            .extra
            .contains_key("pregate_sha")
    );
}

#[tokio::test]
async fn before_gate_merges_base_once_per_master_sha() {
    const JOB: &str = "fresh-once";
    let fx = Fixture::new().await;
    configure(&fx, true);
    let tip = master_commit(&fx, "master-fix.txt", "fixed on master\n");
    green_at(&fx, &tip).await;
    seed(&fx, JOB, gating_branch()).await;

    assert!(
        run(&fx, JOB).await,
        "master is merged into the feature branch first"
    );
    assert_eq!(fx.requests().await, 1);
    fx.drain().await;
    assert!(contains_master(&fx, "feat/tree"));

    assert!(
        run(&fx, JOB).await,
        "then the feature branch into the branch"
    );
    assert_eq!(fx.requests().await, 2);
    fx.drain().await;

    assert!(!run(&fx, JOB).await, "the gate starts on the fresh head");
    let branch = fx.branch(JOB, "api").await;
    assert_eq!(branch.extra.get("pregate_sha"), Some(&json!(tip)));
    assert!(!branch.extra.contains_key("pregate_request_id"));
    assert!(contains_master(&fx, "tree/api"));

    assert!(!run(&fx, JOB).await);
    assert_eq!(fx.requests().await, 2, "the same master sha queues nothing");
}

#[tokio::test]
async fn before_gate_waits_while_master_is_red_or_ahead_of_last_green() {
    const JOB: &str = "fresh-red";
    let fx = Fixture::new().await;
    configure(&fx, true);
    let old = git_out(&fx, &["rev-parse", "master"]);
    let tip = master_commit(&fx, "master-fix.txt", "fixed on master\n");
    seed(&fx, JOB, gating_branch()).await;

    assert!(!run(&fx, JOB).await, "no post-land state at all");
    green_at(&fx, &old).await;
    assert!(
        !run(&fx, JOB).await,
        "master is ahead of its last green sha"
    );
    green_at(&fx, &tip).await;
    sqlx::query("UPDATE postgate_state SET red_since_sha = 'abc123', red_groups = '[\"core\"]'")
        .execute(&fx.state.pool)
        .await
        .unwrap();
    assert!(!run(&fx, JOB).await, "master is red");

    assert_eq!(fx.requests().await, 0);
    let branch = fx.branch(JOB, "api").await;
    assert!(
        !branch.extra.contains_key("pregate_sha"),
        "looked at again later"
    );

    green_at(&fx, &tip).await;
    assert!(run(&fx, JOB).await, "green at the tip: the merge is queued");
    assert_eq!(fx.requests().await, 1);
}

#[tokio::test]
async fn before_gate_conflict_skips_and_the_gate_runs() {
    const JOB: &str = "fresh-conflict";
    let fx = Fixture::new().await;
    configure(&fx, true);
    // `tree/api` adds `api.txt` too: master and the branch cannot merge.
    let tip = master_commit(&fx, "api.txt", "master version\n");
    green_at(&fx, &tip).await;
    seed(&fx, JOB, gating_branch()).await;

    assert!(!run(&fx, JOB).await);

    assert_eq!(fx.requests().await, 0, "nothing was queued");
    let branch = fx.branch(JOB, "api").await;
    assert_eq!(branch.extra.get("pregate_sha"), Some(&json!(tip)));
    let reason = branch.extra["pregate_skipped"].as_str().unwrap();
    assert!(
        reason.contains("conflict") && !reason.contains('\n'),
        "{reason}"
    );
    assert!(!run(&fx, JOB).await);
    assert_eq!(fx.requests().await, 0, "not tried again at the same sha");
}

#[tokio::test]
async fn before_gate_skips_a_dirty_worktree() {
    const JOB: &str = "fresh-dirty";
    let fx = Fixture::new().await;
    configure(&fx, true);
    let tip = master_commit(&fx, "master-fix.txt", "fixed on master\n");
    green_at(&fx, &tip).await;
    let container = space_free_tempdir("nucleos-fresh-wt-");
    let worktree = container.path().join("api");
    let path = worktree.to_string_lossy().into_owned();
    assert!(git_in(
        &fx.repo,
        &["worktree", "add", "-q", path.as_str(), "tree/api"]
    ));
    std::fs::write(worktree.join("scratch.txt"), "not committed\n").unwrap();
    let mut branch = gating_branch();
    branch.worktree = Some(path);
    seed(&fx, JOB, branch).await;

    assert!(!run(&fx, JOB).await);

    assert_eq!(fx.requests().await, 0);
    let branch = fx.branch(JOB, "api").await;
    assert_eq!(branch.extra.get("pregate_sha"), Some(&json!(tip)));
    assert_eq!(
        branch.extra.get("pregate_skipped"),
        Some(&json!("the worktree has uncommitted changes"))
    );
}

#[tokio::test]
async fn before_gate_spends_one_catchup_toward_max_catchups() {
    let fx = Fixture::new().await;
    configure(&fx, true);
    // The feature branch gets a commit `tree/api` lacks; master has nothing the feature lacks.
    commit_file(
        &fx.repo,
        "sibling-fix.txt",
        "fixed upstream\n",
        "sibling fix",
    );
    let tip = git_out(&fx, &["rev-parse", "master"]);
    green_at(&fx, &tip).await;

    let mut spent = gating_branch();
    spent.extra.insert("catchup_attempts".to_owned(), json!(3));
    seed(&fx, "fresh-spent", spent).await;
    assert!(!run(&fx, "fresh-spent").await, "no allowance left");
    assert_eq!(fx.requests().await, 0);
    let skipped = fx.branch("fresh-spent", "api").await;
    assert_eq!(skipped.extra.get("pregate_sha"), Some(&json!(tip)));
    assert!(skipped.extra.contains_key("pregate_skipped"));

    let mut last = gating_branch();
    last.extra.insert("catchup_attempts".to_owned(), json!(2));
    seed(&fx, "fresh-last", last).await;
    assert!(run(&fx, "fresh-last").await);
    assert_eq!(fx.requests().await, 1);
    let queued = fx.branch("fresh-last", "api").await;
    assert_eq!(queued.extra.get("catchup_attempts"), Some(&json!(3)));
    assert!(queued.extra.contains_key("pregate_request_id"));
    assert!(!queued.extra.contains_key("catchup_request_id"));
}
