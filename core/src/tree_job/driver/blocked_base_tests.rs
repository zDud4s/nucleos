//! Test-only: a leaf that reports `blocked` on a stale base is caught up by the daemon and started
//! again, decided from git state. Real git repository, real VCS queue.

#![allow(clippy::await_holding_lock)]

use super::catchup_tests::move_master;
use super::tests::{FakeGate, Fixture, code_branch, git_in};

const JOB: &str = "drv-blocked-base";
const NODE: &str = "api-node";

/// A job with one `building` branch whose node's run ended `blocked`.
async fn blocked_job(fx: &Fixture) {
    fx.seed_job(JOB, vec![code_branch("api", "building", Some(NODE))], None)
        .await;
    fx.add_node(JOB, NODE, "orchestrator").await;
    fx.save_launch(NODE).await;
    fx.run_ended(NODE, Some("blocked")).await;
}

/// The integration branch moved after the tree opened: the blocked leaf is caught up through the
/// queue (master into the feature branch, then the feature branch into the leaf), the node starts
/// again, no rescue is spent and no decision opens.
#[tokio::test]
async fn a_blocked_leaf_behind_the_base_is_caught_up_and_relaunched() {
    let fx = Fixture::new().await;
    move_master(&fx);
    blocked_job(&fx).await;
    let gate = FakeGate::answering(vec![]);

    fx.tick(JOB, &gate).await;
    assert_eq!(
        fx.requests().await,
        1,
        "master is merged into the feature branch"
    );
    fx.drain().await;
    fx.tick(JOB, &gate).await;
    assert_eq!(
        fx.requests().await,
        2,
        "the feature branch is merged into the leaf"
    );
    fx.drain().await;
    for _ in 0..3 {
        fx.tick(JOB, &gate).await;
    }

    assert_eq!(
        fx.launches(NODE, "base-catchup-").await,
        1,
        "the node started again"
    );
    assert_eq!(fx.launches(NODE, "rescue-").await, 0, "no rescue was spent");
    assert!(
        fx.open_questions(JOB, NODE).await.is_empty(),
        "no decision opened"
    );
    assert_eq!(fx.branch(JOB, "api").await.state, "building");
    assert!(git_in(
        &fx.repo,
        &["merge-base", "--is-ancestor", "master", "tree/api"]
    ));
}

/// A blocked leaf that is not behind anything still gets its rescue and then the owner's question.
#[tokio::test]
async fn a_blocked_leaf_that_is_not_behind_still_gets_the_rescue_then_a_decision() {
    let fx = Fixture::new().await;
    blocked_job(&fx).await;
    let gate = FakeGate::answering(vec![]);

    fx.tick(JOB, &gate).await;

    assert_eq!(fx.requests().await, 0, "nothing was merged");
    assert_eq!(fx.launches(NODE, "base-catchup-").await, 0);
    assert_eq!(fx.launches(NODE, "rescue-").await, 1);

    fx.relaunched_run_reports(NODE, "blocked").await;
    for _ in 0..3 {
        fx.tick(JOB, &gate).await;
    }
    assert_eq!(fx.open_questions(JOB, NODE).await.len(), 1);
}

/// A second blocked report on the same integration sha does not catch up again: it goes on to the
/// rescue.
#[tokio::test]
async fn a_second_blocked_report_on_the_same_base_sha_does_not_catch_up_again() {
    let fx = Fixture::new().await;
    move_master(&fx);
    blocked_job(&fx).await;
    let gate = FakeGate::answering(vec![]);
    fx.tick(JOB, &gate).await;
    fx.drain().await;
    fx.tick(JOB, &gate).await;
    fx.drain().await;
    for _ in 0..3 {
        fx.tick(JOB, &gate).await;
    }
    assert_eq!(fx.launches(NODE, "base-catchup-").await, 1);
    let spent = fx.requests().await;

    // The leaf is behind again by the feature branch alone (master did not move): same sha.
    fx.relaunched_run_reports(NODE, "blocked").await;
    for _ in 0..3 {
        fx.tick(JOB, &gate).await;
    }

    assert_eq!(fx.requests().await, spent, "no further merge was queued");
    assert_eq!(fx.launches(NODE, "base-catchup-").await, 1);
    assert_eq!(
        fx.launches(NODE, "rescue-").await,
        1,
        "the normal path took over"
    );
}
