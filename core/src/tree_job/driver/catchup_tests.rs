//! Test-only: a red branch catches up with the feature branch instead of being fixed, and a red
//! that repeats outside the fix's diff is parked. Real git repository, real VCS queue.

#![allow(clippy::await_holding_lock)]

use serde_json::json;

use super::tests::{FakeGate, Fixture, code_branch, commit_file, git_in};
use crate::tree_job::model::Branch;

const NODE: &str = "api-node";
const STAMP: &str = "2026-10-31T10:00:00+00:00";
const FAILING: &str = "tree_job::checks::tests::boom";

/// A `red` branch whose last gate failed `FAILING`, with the run that produced it over.
fn red_branch() -> Branch {
    let mut branch = code_branch("api", "red", Some(NODE));
    branch.gates.push(json!({
        "at": STAMP, "verdict": "red", "exit": 1,
        "log_tail": "FAIL core: test\n  boom",
    }));
    branch
        .extra
        .insert("gate_red_tests".to_owned(), json!({ "core": [FAILING] }));
    branch
}

async fn seed(fx: &Fixture, job: &str, branch: Branch) {
    fx.seed_job(job, vec![branch], None).await;
    fx.add_node(job, NODE, "orchestrator").await;
    fx.run_ended(NODE, Some("done")).await;
    fx.save_launch(NODE).await;
}

fn git_out(fx: &Fixture, args: &[&str]) -> String {
    let output = std::process::Command::new("git")
        .arg("-C")
        .arg(&fx.repo)
        .args(args)
        .output()
        .expect("git should start");
    String::from_utf8_lossy(&output.stdout).trim().to_owned()
}

/// A sibling's fix lands on the feature branch after `tree/api` was opened: the branch's red is
/// answered by a catch-up merge through the queue, not by a fix run, and the fix counter stays put.
#[tokio::test]
async fn a_red_branch_behind_the_feature_branch_catches_up_instead_of_being_fixed() {
    const JOB: &str = "drv-catchup";
    let fx = Fixture::new().await;
    commit_file(
        &fx.repo,
        "sibling-fix.txt",
        "fixed upstream\n",
        "sibling fix",
    );
    seed(&fx, JOB, red_branch()).await;
    let gate = FakeGate::answering(vec![]);

    fx.tick(JOB, &gate).await;

    let queued = fx.branch(JOB, "api").await;
    assert_eq!(queued.state, "red", "the branch waits for the merge");
    assert_eq!(fx.requests().await, 1, "one catch-up merge was queued");
    assert!(queued.extra.contains_key("catchup_request_id"));
    assert_eq!(fx.launches(NODE, "fix-").await, 0, "no fix was started");

    fx.drain().await;
    fx.tick(JOB, &gate).await;

    let caught_up = fx.branch(JOB, "api").await;
    assert_eq!(caught_up.state, "fixing", "the branch is re-gated next");
    assert!(!caught_up.extra.contains_key("catchup_request_id"));
    assert_eq!(
        fx.launches(NODE, "fix-").await,
        0,
        "the fix counter is unchanged"
    );
    assert!(
        git_in(
            &fx.repo,
            &["merge-base", "--is-ancestor", "feat/tree", "tree/api"]
        ),
        "tree/api now holds the feature branch's head"
    );
}

/// A branch behind the feature branch whose build broke with `log_tail`: it is fixed with the
/// compiler's output in the prompt, not merged. The test ids of an earlier red are still on record.
async fn a_build_red_is_fixed(job: &str, log_tail: &str) {
    let fx = Fixture::new().await;
    commit_file(&fx.repo, "sibling.txt", "moved\n", "sibling work");
    let mut branch = red_branch();
    branch.gates = vec![json!({
        "at": STAMP, "verdict": "red", "exit": 101,
        "log_tail": log_tail, "failed_tests": [],
    })];
    seed(&fx, job, branch).await;
    let gate = FakeGate::answering(vec![]);

    fx.tick(job, &gate).await;

    assert_eq!(fx.requests().await, 0, "no catch-up merge was queued");
    assert_eq!(fx.launches(NODE, "fix-").await, 1, "a fix was started");
    assert_eq!(fx.branch(job, "api").await.state, "fixing");
    let prompt = fx.prompt_of(fx.current_run(NODE).await).await;
    assert!(prompt.contains(log_tail), "{prompt}");
}

#[tokio::test]
async fn a_test_only_compile_error_is_fixed_instead_of_caught_up() {
    a_build_red_is_fixed(
        "drv-build-red",
        "error[E0308]: mismatched types\n  --> src/a.rs:9:5\n\
         error: could not compile `nucleos-core` (lib test) due to 1 previous error",
    )
    .await;
}

#[tokio::test]
async fn a_clippy_lint_is_fixed_instead_of_caught_up() {
    a_build_red_is_fixed(
        "drv-clippy-red",
        "FAIL core: clippy\n  error: this `MutexGuard` is held across an await point\n  \
         = note: `-D clippy::await-holding-lock` implied by `-D warnings`\n  \
         error: could not compile `nucleos-core` (lib test) due to 1 previous error",
    )
    .await;
}

/// The same failed tests twice in a row, outside the diff of the fix between them, on a branch that
/// is already caught up: the owner is asked and no further fix is launched.
#[tokio::test]
async fn the_same_failed_tests_outside_the_fix_diff_park_instead_of_a_third_fix() {
    const JOB: &str = "drv-repeat";
    let fx = Fixture::new().await;
    let mut branch = red_branch();
    // The previous red was measured at the feature branch's head; the fix since touched `api.txt`.
    branch
        .extra
        .insert("red_signature".to_owned(), json!(FAILING));
    branch.extra.insert(
        "red_signature_head".to_owned(),
        json!(git_out(&fx, &["rev-parse", "feat/tree"])),
    );
    seed(&fx, JOB, branch).await;
    let gate = FakeGate::answering(vec![]);

    fx.tick(JOB, &gate).await;

    assert_eq!(fx.branch(JOB, "api").await.state, "parked");
    assert_eq!(
        fx.launches(NODE, "fix-").await,
        0,
        "no further fix was spent"
    );
    assert_eq!(fx.requests().await, 0, "the branch was already caught up");
    let questions = fx.open_questions(JOB, NODE).await;
    assert_eq!(questions.len(), 1, "the owner is asked once: {questions:?}");
    assert!(
        questions[0].contains("the same tests failed again and they are outside your diff")
            && questions[0].contains(FAILING),
        "{questions:?}"
    );
}

/// An integration branch with no ref cannot be merged from: the branch is not "behind" it, so no
/// catch-up from a nonexistent source is queued and the fix path is left open.
#[tokio::test]
async fn a_feature_branch_with_no_ref_is_not_behind() {
    const JOB: &str = "drv-no-feature-ref";
    let fx = Fixture::new().await;
    seed(&fx, JOB, red_branch()).await;
    let mut job = fx.job(JOB).await;
    let branch = job.manifest.branches["api"].clone();
    job.manifest.feature_branch = "spec/does-not-exist".to_owned();
    assert!(!super::catchup::behind_feature(&job, &branch).await);
}

/// Makes `master` the tree's integration branch and commits on it after the tree opened, leaving the
/// main checkout on `feat/tree`.
pub(super) fn move_master(fx: &Fixture) {
    // The main checkout stands on `feat/tree`, which would read as the integration branch.
    let workflow = fx.repo.join(".nucleos/workflow");
    std::fs::create_dir_all(&workflow).unwrap();
    std::fs::write(
        workflow.join("speed.yaml"),
        "tree:\n  base_branch: master\n",
    )
    .unwrap();
    // `commit_file` stages everything: without this the config would be committed on master and
    // vanish from the working tree on the checkout back, or collide with the later merge.
    let exclude = fx.repo.join(".git/info/exclude");
    std::fs::create_dir_all(exclude.parent().unwrap()).unwrap();
    std::fs::write(&exclude, "/.nucleos/\n").unwrap();
    assert!(git_in(&fx.repo, &["checkout", "-q", "master"]));
    commit_file(
        &fx.repo,
        "master-fix.txt",
        "fixed on master\n",
        "master fix",
    );
    assert!(git_in(&fx.repo, &["checkout", "-q", "feat/tree"]));
}

/// A green branch needs nothing from the integration branch: it is submitted as it is, and reads as
/// landed on the feature branch.
#[tokio::test]
async fn a_green_branch_is_merged_without_master_being_synced_in() {
    const JOB: &str = "drv-green-no-sync";
    let fx = Fixture::new().await;
    move_master(&fx);
    seed(&fx, JOB, code_branch("api", "green", Some(NODE))).await;
    let gate = FakeGate::answering(vec![]);

    fx.tick(JOB, &gate).await;
    fx.drain().await;

    assert_eq!(
        fx.requests().await,
        1,
        "only the leaf's own merge is queued"
    );
    assert!(git_in(
        &fx.repo,
        &["merge-base", "--is-ancestor", "tree/api", "feat/tree"]
    ));
    assert!(!git_in(
        &fx.repo,
        &["merge-base", "--is-ancestor", "master", "feat/tree"]
    ));
}

/// A fix lands on the integration branch after the tree opened: the feature branch lacks it, and a
/// leaf cannot merge it itself. The catch-up first merges the integration branch into the feature
/// branch through the queue, then the feature branch into the leaf, and no fix is counted.
#[tokio::test]
async fn a_master_commit_made_after_the_tree_started_reaches_the_leaf_on_catch_up() {
    const JOB: &str = "drv-catchup-base";
    let fx = Fixture::new().await;
    move_master(&fx);
    seed(&fx, JOB, red_branch()).await;
    let gate = FakeGate::answering(vec![]);

    fx.tick(JOB, &gate).await;
    assert_eq!(
        fx.requests().await,
        1,
        "master is merged into the feature branch first"
    );
    assert_eq!(fx.launches(NODE, "fix-").await, 0, "no fix was started");
    fx.drain().await;
    assert!(
        git_in(
            &fx.repo,
            &["merge-base", "--is-ancestor", "master", "feat/tree"]
        ),
        "the feature branch now holds master's head"
    );

    fx.tick(JOB, &gate).await;
    assert_eq!(
        fx.requests().await,
        2,
        "the feature branch is then merged into the leaf"
    );
    fx.drain().await;
    fx.tick(JOB, &gate).await;

    assert_eq!(fx.branch(JOB, "api").await.state, "gating");
    assert_eq!(
        fx.launches(NODE, "fix-").await,
        0,
        "the fix counter is unchanged"
    );
    assert!(
        git_in(
            &fx.repo,
            &["merge-base", "--is-ancestor", "master", "tree/api"]
        ),
        "tree/api holds the master commit"
    );

    // The same red after the merge is the branch's own: no further base merge.
    let mut job = fx.job(JOB).await;
    job.manifest.branches.get_mut("api").unwrap().state = "red".to_owned();
    crate::tree_job::store::update(&fx.state.pool, &job)
        .await
        .unwrap();
    fx.tick(JOB, &gate).await;
    assert_eq!(fx.requests().await, 2, "no second base merge");
}

#[tokio::test]
async fn a_conflicting_integration_merge_goes_to_the_resolver() {
    const JOB: &str = "drv-catchup-base-conflict";
    let fx = Fixture::new().await;
    move_master(&fx);
    assert!(git_in(&fx.repo, &["checkout", "-q", "master"]));
    commit_file(&fx.repo, "feature.txt", "from master\n", "clash");
    assert!(git_in(&fx.repo, &["checkout", "-q", "feat/tree"]));
    seed(&fx, JOB, red_branch()).await;
    let gate = FakeGate::answering(vec![]);

    fx.tick(JOB, &gate).await;
    fx.drain().await;
    fx.tick(JOB, &gate).await;
    fx.tick(JOB, &gate).await;

    assert_eq!(fx.launches(NODE, "resolve-").await, 1);
    assert_eq!(fx.branch(JOB, "api").await.state, "fixing");
    assert!(
        gate.calls().is_empty(),
        "not gated on the stale feature branch"
    );
}
