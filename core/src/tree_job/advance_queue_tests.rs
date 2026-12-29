//! A job advances on the event it waits for, with no sweep tick, and two passes over one job never
//! overlap.

use std::time::Duration;

use super::*;
use crate::tree_job::driver::tests::{FakeGate, Fixture, code_branch};
use crate::tree_job::driver::{GateVerdict, advance_job_with_gate};

const WAIT: Duration = Duration::from_secs(30);

fn consumer(fx: &Fixture, gate: &FakeGate) -> JoinHandle<()> {
    let gate = gate.clone();
    spawn_with(fx.state.clone(), move |state, id| {
        let gate = gate.gate();
        Box::pin(async move { advance_job_with_gate(&state, &id, gate).await })
    })
}

async fn wait_requests(fx: &Fixture, expected: i64) {
    let reached = tokio::time::timeout(WAIT, async {
        while fx.requests().await != expected {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await;
    assert!(reached.is_ok(), "never reached {expected} VCS requests");
}

async fn wait_state(fx: &Fixture, job: &str, branch: &str, expected: &str) {
    let reached = tokio::time::timeout(WAIT, async {
        while fx.branch(job, branch).await.state != expected {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await;
    assert!(reached.is_ok(), "branch {branch} never became {expected}");
}

#[test]
fn an_id_waits_once_and_an_event_during_its_pass_causes_one_more() {
    let mut pending = Pending::default();
    pending.push("a".to_owned());
    pending.push("a".to_owned());
    assert_eq!(pending.next().as_deref(), Some("a"));
    assert_eq!(pending.next(), None);

    pending.push("a".to_owned());
    pending.push("a".to_owned());
    pending.push("b".to_owned());
    assert_eq!(pending.next().as_deref(), Some("b"), "a busy job waits");
    assert_eq!(pending.next(), None);

    pending.done("a");
    assert_eq!(pending.next().as_deref(), Some("a"));
    pending.done("a");
    assert_eq!(pending.next(), None);
}

#[tokio::test]
async fn a_run_end_a_green_gate_and_a_finished_merge_advance_the_job_without_a_tick() {
    const JOB: &str = "events-end-to-end";
    let fx = Fixture::new().await;
    fx.seed_job(
        JOB,
        vec![code_branch("api", "building", Some("events-api-node"))],
        None,
    )
    .await;
    fx.add_node(JOB, "events-api-node", "leaf").await;
    let gate = FakeGate::answering(vec![GateVerdict::Green]);
    let consumer = consumer(&fx, &gate);

    let run = fx.run_ended("events-api-node", Some("done")).await;
    run_ended(&fx.state.pool, run);
    // The run end starts the gate; the gate's verdict queues the merge.
    wait_requests(&fx, 1).await;
    // The queue's terminal write is what records the merge.
    fx.drain().await;
    wait_state(&fx, JOB, "api", "merged").await;

    assert_eq!(fx.requests().await, 1);
    consumer.abort();
}

#[tokio::test]
async fn an_event_and_a_sweep_on_one_job_submit_one_merge() {
    const JOB: &str = "events-and-sweep";
    let fx = Fixture::new().await;
    fx.seed_job(JOB, vec![code_branch("api", "green", None)], None)
        .await;
    let gate = FakeGate::answering(vec![GateVerdict::Green]);
    let consumer = consumer(&fx, &gate);

    enqueue(JOB);
    tokio::join!(
        advance_job_with_gate(&fx.state, JOB, gate.gate()),
        advance_job_with_gate(&fx.state, JOB, gate.gate()),
    );
    wait_requests(&fx, 1).await;
    // Room for the consumer's pass to run too.
    tokio::time::sleep(Duration::from_millis(500)).await;

    assert_eq!(fx.requests().await, 1);
    consumer.abort();
}

#[tokio::test]
async fn a_pass_waits_for_the_whole_of_the_one_before_it() {
    const JOB: &str = "events-one-at-a-time";
    let fx = Fixture::new().await;
    fx.seed_job(JOB, vec![code_branch("api", "green", None)], None)
        .await;
    let gate = FakeGate::answering(vec![GateVerdict::Green]);
    let lock = advance_lock(JOB);
    let held = lock.lock().await;

    let state = fx.state.clone();
    let scripted = gate.gate();
    let pass = tokio::spawn(async move { advance_job_with_gate(&state, JOB, scripted).await });
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(fx.requests().await, 0);
    assert!(!pass.is_finished());

    drop(held);
    pass.await.unwrap();
    assert_eq!(fx.requests().await, 1);
}
