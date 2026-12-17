use chrono::{TimeDelta, Utc};
use serde_json::json;

use super::{ESCALATED, PAUSED, RESUMED, sweep_at};
use crate::tree_job::decisions;
use crate::tree_job::driver::tests::{Fixture, code_branch, root_node_of};
use crate::tree_job::model::Branch;
use crate::tree_job::store;

const JOB: &str = "idle-job";
const NODE: &str = "idle-api";
const SPEED: &str = "tree:\n  base_branch: master\n  floor_gb: 0\n";

fn speed(fx: &Fixture, text: &str) {
    // Two levels of a throwaway repo, either of which may be there already.
    let workflow = fx.repo.join(".nucleos").join("workflow");
    let _ = std::fs::create_dir(fx.repo.join(".nucleos"));
    let _ = std::fs::create_dir(&workflow);
    std::fs::write(workflow.join("speed.yaml"), text).unwrap();
}

/// A sweep two hours from now, well past the default 30 stale minutes.
async fn sweep_later(fx: &Fixture) {
    sweep_at(&fx.state, Utc::now() + TimeDelta::hours(2)).await;
}

/// The branch `api` in `state` on a node whose only run has ended.
async fn idle_api(fx: &Fixture, state: &str) {
    speed(fx, SPEED);
    fx.seed_job(JOB, vec![code_branch("api", state, Some(NODE))], None)
        .await;
    fx.add_node(JOB, NODE, "leaf").await;
    fx.run_ended(NODE, None).await;
    fx.save_launch(NODE).await;
}

async fn rows(fx: &Fixture, transition: &str) -> i64 {
    sqlx::query_scalar("SELECT COUNT(*) FROM tree_transitions WHERE transition = ?")
        .bind(transition)
        .fetch_one(&fx.state.pool)
        .await
        .unwrap()
}

async fn decisions_of(fx: &Fixture, node: &str) -> i64 {
    sqlx::query_scalar("SELECT COUNT(*) FROM decisions WHERE node_id = ?")
        .bind(node)
        .fetch_one(&fx.state.pool)
        .await
        .unwrap()
}

async fn answer(fx: &Fixture, id: &str) {
    sqlx::query(
        "UPDATE decisions SET status = 'answered', answer = 'carry on', origin = 'owner', \
         answered_at = ? WHERE id = ?",
    )
    .bind(Utc::now().to_rfc3339())
    .bind(id)
    .execute(&fx.state.pool)
    .await
    .unwrap();
}

#[tokio::test]
async fn an_answered_decision_with_no_run_since_is_resumed() {
    let fx = Fixture::new().await;
    idle_api(&fx, "fixing").await;
    let asked = decisions::ask_pending(&fx.state.pool, JOB, NODE, "which way?")
        .await
        .unwrap();
    answer(&fx, &asked.id).await;
    let mut job = fx.job(JOB).await;
    let branch = job.manifest.branches.get_mut("api").unwrap();
    branch.state = "parked".to_owned();
    branch.park = Some(json!({ "decision_id": asked.id, "prev_state": "fixing" }));
    store::update(&fx.state.pool, &job).await.unwrap();

    sweep_later(&fx).await;

    let prefix = format!("decision-{}", asked.id);
    assert_eq!(fx.launches(NODE, &prefix).await, 1);
    assert_eq!(fx.branch(JOB, "api").await.state, "fixing");
    assert_eq!(rows(&fx, RESUMED).await, 1);
}

#[tokio::test]
async fn a_fixing_branch_with_no_live_run_gets_its_next_fix_run() {
    let fx = Fixture::new().await;
    idle_api(&fx, "fixing").await;

    sweep_later(&fx).await;

    assert_eq!(fx.launches(NODE, "fix-").await, 1);
    assert_eq!(rows(&fx, RESUMED).await, 1);
}

#[tokio::test]
async fn a_wait_on_a_parked_chain_is_escalated_once() {
    let fx = Fixture::new().await;
    speed(&fx, SPEED);
    let waiting = |name: &str, on: Option<&str>| -> Branch {
        let mut branch = code_branch(name, "parked", Some(&format!("n-{name}")));
        branch.park = Some(match on {
            Some(on) => json!({ "prev_state": "fixing", "waits_for": on }),
            None => json!({ "prev_state": "fixing" }),
        });
        branch
    };
    let branches = vec![
        waiting("w04", Some("w07")),
        waiting("w07", Some("w02")),
        waiting("w02", None),
    ];
    fx.seed_job(JOB, branches, None).await;
    for name in ["w04", "w07", "w02"] {
        fx.add_node(JOB, &format!("n-{name}"), "leaf").await;
    }

    sweep_later(&fx).await;

    let (id, question): (String, String) =
        sqlx::query_as("SELECT id, question FROM decisions WHERE node_id = 'n-w04'")
            .fetch_one(&fx.state.pool)
            .await
            .unwrap();
    assert!(
        question.starts_with("w04 waits on w07, which waits on w02, which is parked"),
        "{question}"
    );

    // Answered and still waiting: no second question.
    answer(&fx, &id).await;
    sweep_later(&fx).await;
    assert_eq!(decisions_of(&fx, "n-w04").await, 1);
    assert_eq!(decisions_of(&fx, "n-w02").await, 0);
    assert_eq!(rows(&fx, ESCALATED).await, 2);
}

#[tokio::test]
async fn a_start_still_waiting_on_a_free_slot_is_started() {
    let fx = Fixture::new().await;
    speed(&fx, SPEED);
    fx.seed_job(JOB, Vec::new(), None).await;
    let mut job = fx.job(JOB).await;
    job.manifest.extra.insert(
        "pending_starts".to_owned(),
        json!({ "late": {
            "queued_at": Utc::now().to_rfc3339(),
            "caller": root_node_of(JOB),
            "goal": "Do the work",
            "prompt": "Do not run.",
            "paths": ["late/**"],
            "layer": "backend",
            "base": null,
        }}),
    );
    store::update(&fx.state.pool, &job).await.unwrap();

    sweep_later(&fx).await;

    assert!(fx.job(JOB).await.manifest.branches.contains_key("late"));
    assert_eq!(rows(&fx, RESUMED).await, 1);
}

#[tokio::test]
async fn a_cap_of_zero_leaves_one_paused_note() {
    let fx = Fixture::new().await;
    idle_api(&fx, "fixing").await;
    speed(&fx, "tree:\n  max_live_branches_global: 0\n");

    sweep_later(&fx).await;
    sweep_later(&fx).await;

    assert_eq!(rows(&fx, PAUSED).await, 1);
}

#[tokio::test]
async fn nothing_fires_when_the_caps_are_zero() {
    let fx = Fixture::new().await;
    idle_api(&fx, "fixing").await;
    speed(
        &fx,
        "tree:\n  max_live_branches: 0\n  max_live_branches_global: 0\n",
    );

    sweep_later(&fx).await;

    assert_eq!(fx.launches(NODE, "fix-").await, 0);
    assert_eq!(rows(&fx, RESUMED).await, 0);
    assert_eq!(rows(&fx, ESCALATED).await, 0);
    assert_eq!(decisions_of(&fx, NODE).await, 0);
}

#[tokio::test]
async fn a_branch_with_a_live_run_is_never_touched() {
    let fx = Fixture::new().await;
    idle_api(&fx, "fixing").await;
    fx.run_live(NODE).await;

    sweep_later(&fx).await;

    assert_eq!(fx.launches(NODE, "fix-").await, 0);
    assert_eq!(rows(&fx, RESUMED).await, 0);
    assert_eq!(rows(&fx, ESCALATED).await, 0);
    assert_eq!(fx.branch(JOB, "api").await.state, "fixing");
}
