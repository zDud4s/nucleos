//! The owner's `area` switches over the exam: with the effective exam setting off, `run_due` does
//! nothing at all, and with it on the verdict applies behind the A/A gate.

use std::sync::Arc;

use super::kit::{seed_aa_pass, seed_probe_set};
use super::*;
use crate::area::settings::testing::scoped;
use crate::execution::runner::FakeCommandRunner;
use crate::state::AppState;

/// A state whose runner is a fake we keep a handle on, with one research row that has a ready probe
/// set and a passed A/A check: with the switches on, `run_due` would reach the model.
async fn state_with_winnable_row() -> (AppState, Arc<FakeCommandRunner>, i64) {
    crate::project::rules::testing::hold_shared();
    let mut state = crate::channels::testkit::state().await;
    let runner = Arc::new(FakeCommandRunner::default());
    state.runner = runner.clone();
    seed_agent(&state.pool, "subject", Some("research"), "user").await;
    let id = trial_row(&state.pool, "research", "Cite the source").await;
    seed_probe_set(&state.pool, "research", id, 20, "research").await;
    seed_aa_pass(&state.pool, "research").await;
    (state, runner, id)
}

async fn results(pool: &sqlx::SqlitePool) -> i64 {
    sqlx::query_scalar("SELECT COUNT(*) FROM area_exam_results")
        .fetch_one(pool)
        .await
        .unwrap()
}

async fn assert_no_exam_work(study: bool, exam: bool) {
    let (state, runner, id) = state_with_winnable_row().await;
    let before = results(&state.pool).await;
    let _guard = scoped(study, exam);
    let report = run_due(&state).await.unwrap();
    assert_eq!(report, ExamReport::default(), "study={study} exam={exam}");
    assert!(
        runner.last_prompt.lock().unwrap().is_none(),
        "a model was called with study={study} exam={exam}"
    );
    assert_eq!(results(&state.pool).await, before);
    assert_eq!(row_state(&state.pool, id).await, ("active".to_string(), 1));
}

#[tokio::test]
async fn both_off_run_due_makes_no_model_call() {
    assert_no_exam_work(false, false).await;
}

#[tokio::test]
async fn study_on_with_the_exam_off_runs_no_exam_work() {
    assert_no_exam_work(true, false).await;
}

#[tokio::test]
async fn study_off_with_the_exam_on_still_runs_no_exam_work() {
    assert_no_exam_work(false, true).await;
}
