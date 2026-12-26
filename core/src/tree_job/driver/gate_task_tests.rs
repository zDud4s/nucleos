use std::time::Duration;

use super::super::tests::{FakeGate, Fixture, code_branch, wait_calls};
use super::*;

const NODE: &str = "api-node";

async fn gated_job(fx: &Fixture, job: &str, waiting_since: Option<u64>) {
    let mut branch = code_branch("api", "building", Some(NODE));
    if let Some(since) = waiting_since {
        branch.extra.insert(WAIT_SINCE.to_owned(), since.into());
    }
    fx.seed_job(job, vec![branch], None).await;
    fx.add_node(job, NODE, "orchestrator").await;
    fx.run_ended(NODE, Some("done")).await;
}

async fn stored_since(fx: &Fixture, job: &str) -> Option<u64> {
    let branch = fx.branch(job, "api").await;
    branch.extra.get(WAIT_SINCE).and_then(|v| v.as_u64())
}

/// Lets the gate task end, so the next tick may start another.
async fn settled(job: &str) {
    let deadline = std::time::Instant::now() + Duration::from_secs(60);
    while in_flight(job, "api") && std::time::Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(!in_flight(job, "api"), "the gate task of {job} never ended");
}

#[tokio::test]
async fn the_wait_start_survives_a_still_running_answer_and_goes_with_the_verdict() {
    const JOB: &str = "drv-gate-age";
    let fx = Fixture::new().await;
    // A wait that started before this process did, as after a daemon restart.
    gated_job(&fx, JOB, Some(1_000)).await;
    let gate = FakeGate::scripted(vec![
        Err(NotMeasured::Running("ticket 7 is still running".to_owned())),
        Ok(GateVerdict::Green),
    ]);

    fx.tick(JOB, &gate).await;
    wait_calls(&gate, 1).await;
    settled(JOB).await;
    assert_eq!(stored_since(&fx, JOB).await, Some(1_000));

    fx.tick(JOB, &gate).await;
    wait_calls(&gate, 2).await;
    settled(JOB).await;
    assert_eq!(stored_since(&fx, JOB).await, None);
}

#[tokio::test]
async fn a_first_wait_is_stamped_with_the_time_it_started() {
    const JOB: &str = "drv-gate-stamp";
    let fx = Fixture::new().await;
    gated_job(&fx, JOB, None).await;
    let before = gate_queue::now_secs();
    let gate = FakeGate::scripted(Vec::new());

    fx.tick(JOB, &gate).await;
    wait_calls(&gate, 1).await;
    settled(JOB).await;

    let since = stored_since(&fx, JOB).await.expect("the start is stored");
    assert!(
        (before..=gate_queue::now_secs()).contains(&since),
        "{since}"
    );
}
