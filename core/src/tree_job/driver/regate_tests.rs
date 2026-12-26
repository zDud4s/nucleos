//! Test-only: a new head on a red branch is gated again, once per head. Real git repository.

#![allow(clippy::await_holding_lock)]

use super::tests::{FakeGate, Fixture, code_branch, commit_file, git_in, red, wait_calls};

const NODE: &str = "api-node";

/// A branch gated red through the gate task, its node's run over.
async fn gated_red(fx: &Fixture, job: &str, gate: &FakeGate) {
    fx.seed_job(job, vec![code_branch("api", "gating", Some(NODE))], None)
        .await;
    fx.add_node(job, NODE, "orchestrator").await;
    fx.run_ended(NODE, Some("done")).await;
    fx.tick(job, gate).await;
    fx.wait_branch_state(job, "api", "red").await;
}

fn push_commit(fx: &Fixture) {
    assert!(git_in(&fx.repo, &["checkout", "-q", "tree/api"]));
    commit_file(&fx.repo, "api.txt", "pushed by the owner\n", "owner fix");
    assert!(git_in(&fx.repo, &["checkout", "-q", "feat/tree"]));
}

#[tokio::test]
async fn a_new_head_on_a_red_branch_is_gated_again_once() {
    const JOB: &str = "drv-regate-new-head";
    let fx = Fixture::new().await;
    let gate = FakeGate::answering(vec![red("boom"), red("still boom")]);
    gated_red(&fx, JOB, &gate).await;

    push_commit(&fx);
    fx.tick(JOB, &gate).await;
    assert_eq!(fx.branch(JOB, "api").await.state, "gating");
    fx.tick(JOB, &gate).await;
    wait_calls(&gate, 2).await;
    fx.wait_branch_state(JOB, "api", "red").await;

    // The same head is left to the fix ladder.
    fx.tick(JOB, &gate).await;
    assert_ne!(fx.branch(JOB, "api").await.state, "gating");
    assert_eq!(gate.calls().len(), 2);
}

#[tokio::test]
async fn a_new_head_waits_for_the_nodes_live_run() {
    const JOB: &str = "drv-regate-live-run";
    let fx = Fixture::new().await;
    let gate = FakeGate::answering(vec![red("boom")]);
    gated_red(&fx, JOB, &gate).await;
    fx.run_live(NODE).await;

    push_commit(&fx);
    fx.tick(JOB, &gate).await;

    assert_eq!(fx.branch(JOB, "api").await.state, "fixing");
    assert_eq!(gate.calls().len(), 1);
}
