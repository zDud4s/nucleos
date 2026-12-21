//! What answering a "final report that nothing acted on" decision does.
//!
//! The watchdog asks that question for a running branch top whose run ended with a `done`,
//! `blocked` or `failed` report and whose branch no driver step was moving. Starting the node again
//! only makes it report `done` again, so an answer acts on the recorded report instead: a red branch
//! is gated again, a branch that may close has its node closed from the report, and any other state
//! is the driver's to move on its next pass.

use super::decisions::Decision;
use super::engine::{apply_transition, branch_node_may_close};
use super::{driver, store};
use crate::state::AppState;

/// The part of the watchdog's question that names this case; the answer handler matches on it.
pub(super) const FINAL_REPORT_MARK: &str = "ended with a final report that nothing acted on";

/// Acts on the standing `done` report of the node a final-report decision is about. `true` when
/// the decision is that kind and the report was acted on, so the caller starts no agent.
pub(super) async fn act_on_standing_report(state: &AppState, decision: &Decision) -> bool {
    if !decision.question.contains(FINAL_REPORT_MARK) {
        return false;
    }
    let (Some(tree_id), Some(node_id)) = (decision.tree_id.as_deref(), decision.node_id.as_deref())
    else {
        return false;
    };
    let pool = &state.pool;
    if !matches!(
        driver::has_standing_done_report(pool, node_id).await,
        Ok(true)
    ) {
        return false;
    }
    let lock = super::http::job_lock(tree_id);
    let _guard = lock.lock().await;
    let Ok(Some(mut job)) = store::load(pool, tree_id).await else {
        return false;
    };
    let Some(branch) = job
        .manifest
        .branches
        .values_mut()
        .find(|branch| branch.node_id.as_deref() == Some(node_id))
    else {
        return false;
    };
    if branch_node_may_close(branch) {
        // Closed by the driver's own path, from the report and the handoff file the run left.
        if let Err(error) = driver::close_with_report(pool, node_id).await {
            tracing::warn!(node = node_id, %error, "could not close the node from its report");
        }
    } else if branch.state == "red" {
        if apply_transition(branch, "gating").is_err() {
            return false;
        }
        job.updated_at = driver::now();
        if let Err(error) = store::update(pool, &job).await {
            tracing::warn!(node = node_id, %error, "could not send the reported branch to its gate");
            return false;
        }
    }
    crate::conductor::sweep::wake();
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tree_job::model::{Branch, Manifest};
    use crate::tree_job::store::TreeJob;

    const JOB: &str = "frep-job";
    const NODE: &str = "frep-node";
    const ROOT: &str = "frep-root";
    const AT: &str = "2026-10-31T00:00:00+00:00";

    async fn state() -> AppState {
        let (state, runner) = crate::execution::runs::testkit::test_state_with_runner(
            Some(std::time::Duration::from_secs(60)),
            std::time::Duration::from_secs(600),
        )
        .await;
        runner.canned.lock().unwrap().as_mut().unwrap().session_id = None;
        state
    }

    async fn seed(state: &AppState, branch_state: &str, report: Option<&str>) -> String {
        let pool = &state.pool;
        let mut manifest = Manifest::new(JOB, "feat/frep", "Report it", "C:/nowhere", &[]);
        let mut branch = Branch::new("branch", &["core/src/**".to_owned()], "core", None);
        branch.state = branch_state.to_owned();
        branch.node_id = Some(NODE.to_owned());
        manifest.branches.insert(branch.name.clone(), branch);
        store::save(
            pool,
            &TreeJob {
                id: JOB.to_owned(),
                root_node_id: ROOT.to_owned(),
                project_id: None,
                feature_branch: Some("feat/frep".to_owned()),
                goal: "Report it".to_owned(),
                state: "open".to_owned(),
                manifest,
                contract: None,
                created_at: AT.to_owned(),
                updated_at: AT.to_owned(),
            },
        )
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO runs (id, prompt, status, created_at, completed_at) \
             VALUES (81, 'p', 'completed', ?, ?)",
        )
        .bind(AT)
        .bind(AT)
        .execute(pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO work_nodes (id, root_id, depth, kind, title, goal, status, run_id, \
                                     tree_job_id, created_at, updated_at) \
             VALUES (?, ?, 1, 'orchestrator', 'title', 'goal', 'running', '81', ?, ?, ?)",
        )
        .bind(NODE)
        .bind(ROOT)
        .bind(JOB)
        .bind(AT)
        .bind(AT)
        .execute(pool)
        .await
        .unwrap();
        if let Some(report) = report {
            sqlx::query(
                "INSERT INTO tree_transitions (node_id, transition, key, result, created_at) \
                 VALUES (?, 'report', '81', ?, ?)",
            )
            .bind(NODE)
            .bind(report)
            .bind(AT)
            .execute(pool)
            .await
            .unwrap();
        }
        let question = format!(
            "Node {NODE} was still running but its run 81 {FINAL_REPORT_MARK}, and the node was \
             never closed. The watchdog left it; decide how to continue."
        );
        sqlx::query(
            "INSERT INTO decisions (id, tree_id, node_id, question, answer, origin, at, status) \
             VALUES ('d-frep', ?, ?, ?, NULL, 'agent', ?, 'open')",
        )
        .bind(JOB)
        .bind(NODE)
        .bind(question)
        .bind(AT)
        .execute(pool)
        .await
        .unwrap();
        "d-frep".to_owned()
    }

    async fn branch_state(state: &AppState) -> String {
        let job = store::load(&state.pool, JOB).await.unwrap().unwrap();
        job.manifest.branches["branch"].state.clone()
    }

    #[tokio::test]
    async fn answering_regates_a_red_branch_whose_done_report_stands() {
        let state = state().await;
        let id = seed(&state, "red", Some("done")).await;

        let answered = crate::tree_job::relaunch::answer_and_relaunch(
            &state,
            &id,
            "Nothing to do: your done report is recorded",
            "owner",
        )
        .await
        .unwrap();

        assert_eq!(
            answered.relaunched, None,
            "no agent is started over a report"
        );
        assert_eq!(branch_state(&state).await, "gating");
    }

    #[tokio::test]
    async fn a_decision_without_a_standing_done_report_is_left_to_the_old_path() {
        let state = state().await;
        let id = seed(&state, "red", Some("blocked")).await;
        let decision = crate::tree_job::decisions::get(&state.pool, &id)
            .await
            .unwrap()
            .unwrap();

        assert!(!act_on_standing_report(&state, &decision).await);
        assert_eq!(branch_state(&state).await, "red");
    }

    #[tokio::test]
    async fn another_question_is_not_a_final_report_decision() {
        let state = state().await;
        let id = seed(&state, "red", Some("done")).await;
        let mut decision = crate::tree_job::decisions::get(&state.pool, &id)
            .await
            .unwrap()
            .unwrap();
        decision.question = "which way?".to_owned();

        assert!(!act_on_standing_report(&state, &decision).await);
        assert_eq!(branch_state(&state).await, "red");
    }
}
