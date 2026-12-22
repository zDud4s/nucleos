//! A paused project's trees hold, and a run the pause cut comes back losslessly after the unpause.

use std::time::Duration as StdDuration;

use chrono::{Duration, Utc};

use crate::governance::project_pause::{clear_paused, set_paused};
use crate::state::AppState;
use crate::tree_job::driver::tests::{Fixture, code_branch};
use crate::tree_job::model::{Branch, Manifest};
use crate::tree_job::open::{self, StoredLaunch};
use crate::tree_job::store::{self, TreeJob};
use crate::tree_job::{pause, stalled, watchdog, wrap};

const JOB: &str = "pause-job";
const ROOT: &str = "pause-root";
const TOP: &str = "pause-top";
const PROJECT: &str = "p1";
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

/// One open job of `job_project` whose top node `TOP` runs `run_id` (ended `status` two hours ago),
/// with a stored launch for `launch_project`.
async fn seed(
    state: &AppState,
    job_project: Option<&str>,
    launch_project: Option<&str>,
    run_id: i64,
    status: &str,
) {
    let mut manifest = Manifest::new(JOB, "feat/pause", "Hold while paused", "C:/nowhere", &[]);
    manifest.state = "open".to_owned();
    let mut branch = Branch::new("branch", &["core/src/**".to_owned()], "core", None);
    branch.state = "building".to_owned();
    branch.node_id = Some(TOP.to_owned());
    manifest.branches.insert(branch.name.clone(), branch);
    store::save(
        &state.pool,
        &TreeJob {
            id: JOB.to_owned(),
            root_node_id: ROOT.to_owned(),
            project_id: job_project.map(str::to_owned),
            feature_branch: Some("feat/pause".to_owned()),
            goal: "Hold while paused".to_owned(),
            state: "open".to_owned(),
            manifest,
            contract: None,
            created_at: OLD.to_owned(),
            updated_at: OLD.to_owned(),
        },
    )
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO work_nodes (id, root_id, depth, kind, title, goal, status, run_id, \
                                 tree_job_id, handoff_path, created_at, updated_at) \
         VALUES (?, ?, 1, 'orchestrator', 't', 'g', 'running', ?, ?, 'C:/h.md', ?, ?)",
    )
    .bind(TOP)
    .bind(ROOT)
    .bind(run_id.to_string())
    .bind(JOB)
    .bind(OLD)
    .bind(OLD)
    .execute(&state.pool)
    .await
    .unwrap();
    let ended = (Utc::now() - Duration::hours(2)).to_rfc3339();
    sqlx::query(
        "INSERT INTO runs (id, prompt, status, created_at, completed_at) VALUES (?, 'p', ?, ?, ?)",
    )
    .bind(run_id)
    .bind(status)
    .bind(&ended)
    .bind(&ended)
    .execute(&state.pool)
    .await
    .unwrap();
    open::save_launch(
        &state.pool,
        &StoredLaunch {
            node_id: TOP.to_owned(),
            key: "initial".to_owned(),
            prompt: "original prompt".to_owned(),
            project_id: launch_project.map(str::to_owned),
            cwd: None,
            mode: "shadow".to_owned(),
        },
    )
    .await
    .unwrap();
    sqlx::query("UPDATE tree_launches SET created_at = ? WHERE node_id = ?")
        .bind(OLD)
        .bind(TOP)
        .execute(&state.pool)
        .await
        .unwrap();
}

async fn pass(state: &AppState) {
    wrap::tick(state).await;
    watchdog::sweep(state).await;
}

async fn launches(state: &AppState, prefix: &str) -> i64 {
    sqlx::query_scalar(
        "SELECT COUNT(*) FROM tree_transitions \
         WHERE node_id = ? AND transition = 'launch' AND key LIKE ?",
    )
    .bind(TOP)
    .bind(format!("{prefix}%"))
    .fetch_one(&state.pool)
    .await
    .unwrap()
}

async fn decisions_of_job(state: &AppState) -> i64 {
    sqlx::query_scalar("SELECT COUNT(*) FROM decisions WHERE tree_id = ?")
        .bind(JOB)
        .fetch_one(&state.pool)
        .await
        .unwrap()
}

async fn failures_of_node(state: &AppState) -> i64 {
    sqlx::query_scalar("SELECT COUNT(*) FROM node_watchdog WHERE node_id = ? AND failures > 0")
        .bind(TOP)
        .fetch_one(&state.pool)
        .await
        .unwrap()
}

#[tokio::test]
async fn a_node_of_a_paused_project_is_not_relaunched_nor_counted_against_the_died_cap() {
    let state = state().await;
    seed(&state, Some(PROJECT), None, 41, "completed").await;
    set_paused(&state.pool, PROJECT, None).await.unwrap();

    for _ in 0..3 {
        pass(&state).await;
    }

    assert_eq!(launches(&state, "").await, 0, "nothing is relaunched");
    assert_eq!(decisions_of_job(&state).await, 0, "nobody is asked");
    assert_eq!(failures_of_node(&state).await, 0);

    // The death was never answered, so its first link is still the first one of the died chain.
    clear_paused(&state.pool, PROJECT).await.unwrap();
    pass(&state).await;
    assert_eq!(launches(&state, "died-41").await, 1);
}

#[tokio::test]
async fn a_pause_cut_run_is_relaunched_after_unpause_without_a_restart_decision() {
    let state = state().await;
    seed(&state, Some(PROJECT), None, 41, "interrupted").await;
    // The cut run itself began as a restart relaunch: a second restart cut would ask the owner.
    sqlx::query(
        "INSERT INTO tree_transitions (node_id, transition, key, result, created_at) \
         VALUES (?, 'launch', 'resume-40', '41', ?)",
    )
    .bind(TOP)
    .bind(OLD)
    .execute(&state.pool)
    .await
    .unwrap();
    pause::mark_paused_runs(&state.pool, &[41]).await.unwrap();
    assert!(pause::cut_by_pause(&state.pool, TOP, "41").await);
    set_paused(&state.pool, PROJECT, None).await.unwrap();

    for _ in 0..3 {
        pass(&state).await;
    }
    assert_eq!(launches(&state, "pause-").await, 0, "held while paused");
    assert_eq!(decisions_of_job(&state).await, 0);

    clear_paused(&state.pool, PROJECT).await.unwrap();
    pass(&state).await;
    pass(&state).await;

    assert_eq!(launches(&state, "pause-41").await, 1);
    assert_eq!(
        launches(&state, "died-").await,
        0,
        "the died cap is untouched"
    );
    assert_eq!(decisions_of_job(&state).await, 0, "no restart decision");
}

#[tokio::test]
async fn a_paused_tree_raises_no_stall_decision() {
    let fx = Fixture::new().await;
    fx.seed_job(JOB, vec![code_branch("api", "green", None)], None)
        .await;
    sqlx::query("UPDATE tree_jobs SET project_id = ? WHERE id = ?")
        .bind(PROJECT)
        .bind(JOB)
        .execute(&fx.state.pool)
        .await
        .unwrap();
    set_paused(&fx.state.pool, PROJECT, None).await.unwrap();
    let stalled_lines = || async {
        sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM feed WHERE kind = 'work_tree_stalled'")
            .fetch_one(&fx.state.pool)
            .await
            .unwrap()
    };

    let far = Utc::now() + Duration::hours(6);
    stalled::check(&fx.state, JOB, far).await.unwrap();
    assert_eq!(stalled_lines().await, 0);

    // The same tree, once unpaused, is a stalled one.
    clear_paused(&fx.state.pool, PROJECT).await.unwrap();
    stalled::check(&fx.state, JOB, far).await.unwrap();
    assert_eq!(stalled_lines().await, 1);
}

#[tokio::test]
async fn a_paused_create_error_records_no_failure() {
    let state = state().await;
    // The job is not paused, but the project its node launches into is: the create refuses.
    seed(&state, None, Some(PROJECT), 41, "completed").await;
    set_paused(&state.pool, PROJECT, None).await.unwrap();

    for _ in 0..3 {
        pass(&state).await;
    }

    assert_eq!(failures_of_node(&state).await, 0, "no failure recorded");
    assert_eq!(decisions_of_job(&state).await, 0);
    assert_eq!(launches(&state, "").await, 0, "the key is given back");

    clear_paused(&state.pool, PROJECT).await.unwrap();
    pass(&state).await;
    assert_eq!(launches(&state, "died-41").await, 1);
}
