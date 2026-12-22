//! A running node whose bound run ended and that nothing closed always ends in an action: the
//! watchdog relaunches it, fails it, or asks the owner (ticket: leaf 3064ede6 stayed `running` 47h
//! after its run completed).

use std::time::Duration as StdDuration;

use chrono::{Duration, Utc};

use crate::state::AppState;
use crate::tree_job::decisions;
use crate::tree_job::final_report_answer;
use crate::tree_job::model::{Branch, Manifest};
use crate::tree_job::open::{self, StoredLaunch};
use crate::tree_job::store::{self, TreeJob};
use crate::tree_job::watchdog::sweep;

const JOB: &str = "odr-job";
const ROOT: &str = "odr-root";
const TOP: &str = "odr-top";
const LEAF: &str = "odr-leaf";
const OLD: &str = "2026-10-31T00:00:00+00:00";

async fn state() -> AppState {
    let (state, runner) = crate::execution::runs::testkit::test_state_with_runner(
        Some(StdDuration::from_secs(60)),
        StdDuration::from_secs(600),
    )
    .await;
    runner.canned.lock().unwrap().as_mut().unwrap().session_id = None;
    state
}

async fn seed_job(state: &AppState) {
    seed_job_in(state, "building").await;
}

async fn seed_job_in(state: &AppState, branch_state: &str) {
    let mut manifest = Manifest::new(JOB, "feat/odr", "Sweep dead runs", "C:/nowhere", &[]);
    manifest.state = "open".to_owned();
    let mut branch = Branch::new("branch", &["core/src/**".to_owned()], "core", None);
    branch.state = branch_state.to_owned();
    branch.node_id = Some(TOP.to_owned());
    manifest.branches.insert(branch.name.clone(), branch);
    store::save(
        &state.pool,
        &TreeJob {
            id: JOB.to_owned(),
            root_node_id: ROOT.to_owned(),
            project_id: None,
            feature_branch: Some("feat/odr".to_owned()),
            goal: "Sweep dead runs".to_owned(),
            state: "open".to_owned(),
            manifest,
            contract: None,
            created_at: OLD.to_owned(),
            updated_at: OLD.to_owned(),
        },
    )
    .await
    .unwrap();
}

/// A run that ended (`completed`) `ago` before now.
async fn seed_dead_run(state: &AppState, id: i64, ago: Duration) {
    let ended = (Utc::now() - ago).to_rfc3339();
    sqlx::query(
        "INSERT INTO runs (id, prompt, status, created_at, completed_at) \
         VALUES (?, 'p', 'completed', ?, ?)",
    )
    .bind(id)
    .bind(&ended)
    .bind(&ended)
    .execute(&state.pool)
    .await
    .unwrap();
}

async fn seed_node(
    state: &AppState,
    id: &str,
    parent: Option<&str>,
    job: Option<&str>,
    root: &str,
    run_id: i64,
) {
    sqlx::query(
        "INSERT INTO work_nodes (id, root_id, parent_id, depth, kind, title, goal, status, run_id, \
                                 tree_job_id, handoff_path, created_at, updated_at) \
         VALUES (?, ?, ?, 1, 'orchestrator', 't', 'g', 'running', ?, ?, 'C:/h.md', ?, ?)",
    )
    .bind(id)
    .bind(root)
    .bind(parent)
    .bind(run_id.to_string())
    .bind(job)
    .bind(OLD)
    .bind(OLD)
    .execute(&state.pool)
    .await
    .unwrap();
}

async fn seed_launch(state: &AppState, node_id: &str) {
    open::save_launch(
        &state.pool,
        &StoredLaunch {
            node_id: node_id.to_owned(),
            key: "initial".to_owned(),
            prompt: "original prompt".to_owned(),
            project_id: None,
            cwd: None,
            mode: "shadow".to_owned(),
        },
    )
    .await
    .unwrap();
    // The stored launch is old: a link younger than the hold is `wrap`'s to space out.
    sqlx::query("UPDATE tree_launches SET created_at = ? WHERE node_id = ?")
        .bind(OLD)
        .bind(node_id)
        .execute(&state.pool)
        .await
        .unwrap();
}

async fn seed_report(state: &AppState, node_id: &str, run_id: i64, result: &str) {
    sqlx::query(
        "INSERT INTO tree_transitions (node_id, transition, key, result, created_at) \
         VALUES (?, 'report', ?, ?, ?)",
    )
    .bind(node_id)
    .bind(run_id.to_string())
    .bind(result)
    .bind(OLD)
    .execute(&state.pool)
    .await
    .unwrap();
}

async fn status_of(state: &AppState, id: &str) -> String {
    sqlx::query_scalar("SELECT status FROM work_nodes WHERE id = ?")
        .bind(id)
        .fetch_one(&state.pool)
        .await
        .unwrap()
}

async fn run_of(state: &AppState, id: &str) -> Option<String> {
    sqlx::query_scalar("SELECT run_id FROM work_nodes WHERE id = ?")
        .bind(id)
        .fetch_one(&state.pool)
        .await
        .unwrap()
}

async fn open_decisions(state: &AppState) -> i64 {
    sqlx::query_scalar("SELECT COUNT(*) FROM decisions WHERE status = ?")
        .bind(decisions::STATUS_OPEN)
        .fetch_one(&state.pool)
        .await
        .unwrap()
}

async fn launches_under(state: &AppState, node_id: &str, key: &str) -> i64 {
    sqlx::query_scalar(
        "SELECT COUNT(*) FROM tree_transitions WHERE node_id = ? AND transition = 'launch' AND key = ?",
    )
    .bind(node_id)
    .bind(key)
    .fetch_one(&state.pool)
    .await
    .unwrap()
}

#[tokio::test]
async fn a_leaf_with_a_dead_run_past_grace_is_failed_and_asks() {
    let state = state().await;
    seed_job(&state).await;
    seed_dead_run(&state, 61, Duration::hours(2)).await;
    seed_node(&state, LEAF, None, Some(JOB), ROOT, 61).await;

    sweep(&state).await;

    assert_eq!(status_of(&state, LEAF).await, "failed");
    assert_eq!(open_decisions(&state).await, 1);
}

#[tokio::test]
async fn a_branch_top_node_with_a_dead_run_and_a_blocked_report_is_parked_and_asked() {
    let state = state().await;
    // "red": a state nothing acts on. In "building" the driver gates a final report itself, so the
    // watchdog stays silent there.
    seed_job_in(&state, "red").await;
    seed_launch(&state, TOP).await;
    seed_dead_run(&state, 62, Duration::hours(2)).await;
    seed_node(&state, TOP, None, Some(JOB), ROOT, 62).await;
    // Only a `done` report is acted on without a question.
    seed_report(&state, TOP, 62, "blocked").await;

    sweep(&state).await;

    assert_eq!(open_decisions(&state).await, 1);
    let job = store::load(&state.pool, JOB).await.unwrap().unwrap();
    assert_eq!(job.manifest.branches["branch"].state, "parked");
}

#[tokio::test]
async fn a_red_branch_top_node_with_a_dead_run_and_a_done_report_is_gated_without_a_question() {
    let state = state().await;
    seed_job_in(&state, "red").await;
    seed_launch(&state, TOP).await;
    seed_dead_run(&state, 67, Duration::hours(2)).await;
    seed_node(&state, TOP, None, Some(JOB), ROOT, 67).await;
    seed_report(&state, TOP, 67, "done").await;

    sweep(&state).await;

    assert_eq!(open_decisions(&state).await, 0);
    let job = store::load(&state.pool, JOB).await.unwrap().unwrap();
    assert_eq!(job.manifest.branches["branch"].state, "gating");
    assert!(
        final_report_answer::is_settled(&state.pool, TOP, "67")
            .await
            .unwrap(),
        "the run is recorded as settled"
    );
}

#[tokio::test]
async fn a_branch_top_node_with_a_dead_run_and_no_report_is_relaunched_once() {
    let state = state().await;
    seed_job(&state).await;
    seed_launch(&state, TOP).await;
    seed_dead_run(&state, 63, Duration::hours(2)).await;
    seed_node(&state, TOP, None, Some(JOB), ROOT, 63).await;

    sweep(&state).await;
    let after_first = run_of(&state, TOP).await;
    sweep(&state).await;

    assert_ne!(after_first.as_deref(), Some("63"), "the node got a new run");
    assert_eq!(launches_under(&state, TOP, "orphan-dead-63").await, 1);
    assert_eq!(status_of(&state, TOP).await, "running");
}

#[tokio::test]
async fn a_node_whose_run_ended_inside_the_grace_is_left_alone() {
    let state = state().await;
    seed_job(&state).await;
    seed_dead_run(&state, 64, Duration::seconds(30)).await;
    seed_node(&state, LEAF, None, Some(JOB), ROOT, 64).await;

    sweep(&state).await;

    assert_eq!(status_of(&state, LEAF).await, "running");
    assert_eq!(open_decisions(&state).await, 0);
}

#[tokio::test]
async fn a_second_sweep_over_the_same_dead_run_acts_once() {
    let state = state().await;
    // "red": a state nothing acts on. In "building" the driver gates a final report itself, so the
    // watchdog stays silent there.
    seed_job_in(&state, "red").await;
    seed_dead_run(&state, 65, Duration::hours(2)).await;
    seed_node(&state, TOP, None, Some(JOB), ROOT, 65).await;
    seed_report(&state, TOP, 65, "blocked").await;

    sweep(&state).await;
    sweep(&state).await;

    assert_eq!(open_decisions(&state).await, 1);
}

#[tokio::test]
async fn a_node_with_null_tree_job_id_and_a_dead_run_is_not_left_running() {
    let state = state().await;
    seed_job(&state).await;
    seed_dead_run(&state, 66, Duration::hours(2)).await;
    // Its root has a job: the node is bound to it, then settled as a leaf.
    seed_node(&state, "odr-bound", None, None, ROOT, 66).await;
    // Its root has none: it fails outright.
    seed_node(&state, "odr-ghost", None, None, "odr-no-such-root", 66).await;

    sweep(&state).await;
    sweep(&state).await;

    assert_eq!(status_of(&state, "odr-bound").await, "failed");
    assert_eq!(status_of(&state, "odr-ghost").await, "failed");
}

/// The shape of leaf 3064ede6 (tree ticket-858-1): a leaf of a job, still `running` 47 hours after
/// its run completed, with no report and nothing waiting on it.
#[tokio::test]
async fn a_leaf_running_47_hours_after_its_run_completed_is_settled() {
    let state = state().await;
    seed_job(&state).await;
    seed_dead_run(&state, 31529, Duration::hours(47)).await;
    seed_node(&state, LEAF, None, Some(JOB), ROOT, 31529).await;

    sweep(&state).await;

    assert_ne!(status_of(&state, LEAF).await, "running");
    assert_eq!(open_decisions(&state).await, 1);
}
