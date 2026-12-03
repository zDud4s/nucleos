//! The real `RunExamRunner` against a fake CLI: what the exam's two conditions actually hand the
//! runner. A scripted runner bypasses prompt construction, so only this path can see the prompt.

use std::sync::Arc;

use super::*;
use crate::execution::runner::FakeCommandRunner;
use crate::state::AppState;

const OWN_PROMPT: &str = "You are a careful researcher.";
const TASK: &str = "Answer the task X";

fn principle() -> Principle {
    Principle {
        id: 1,
        title: "Cite the source".into(),
        body: "Quote the exact line you rely on.".into(),
    }
}

/// A state whose runner is a fake we keep a handle on, plus a non-package subject with its own prompt.
async fn state_with_subject() -> (AppState, Arc<FakeCommandRunner>) {
    crate::project::rules::testing::hold_shared();
    let mut state = crate::channels::testkit::state().await;
    let runner = Arc::new(FakeCommandRunner::default());
    state.runner = runner.clone();
    sqlx::query(
        "INSERT INTO agents
           (id, name, speciality, prompt, engine, capabilities, source, package_ref, area, created_at, updated_at)
         VALUES ('subject', 'subject', 's', ?, NULL, '[]', 'user', NULL, 'research', 't', 't')",
    )
    .bind(OWN_PROMPT)
    .execute(&state.pool)
    .await
    .unwrap();
    (state, runner)
}

fn last_prompt(runner: &FakeCommandRunner) -> String {
    runner
        .last_prompt
        .lock()
        .unwrap()
        .clone()
        .expect("no prompt reached the runner")
}

// Guards: the principle on trial was appended to `agent.prompt`, which the launch never reads.
#[tokio::test]
async fn exam_with_condition_delivers_the_principle_to_the_runner() {
    let (state, runner) = state_with_subject().await;
    RunExamRunner { state: &state }
        .run("subject", Some(&principle()), TASK)
        .await
        .unwrap();
    let prompt = last_prompt(&runner);
    assert!(
        prompt.contains("Principle: Cite the source."),
        "the principle never reached the runner: {prompt}"
    );
}

// Guards the other side: the "without" condition carries the task and no principle line.
#[tokio::test]
async fn exam_without_condition_omits_the_principle() {
    let (state, runner) = state_with_subject().await;
    RunExamRunner { state: &state }
        .run("subject", None, TASK)
        .await
        .unwrap();
    let prompt = last_prompt(&runner);
    assert!(
        !prompt.contains("Principle:"),
        "unexpected principle: {prompt}"
    );
    assert!(prompt.contains(TASK), "the task was lost: {prompt}");
}

// Guards: both conditions got identical prompts, so the exam compared a run with itself.
#[tokio::test]
async fn exam_conditions_differ_only_by_the_principle() {
    let (state, runner) = state_with_subject().await;
    let exam = RunExamRunner { state: &state };
    exam.run("subject", Some(&principle()), TASK).await.unwrap();
    let with = last_prompt(&runner);
    exam.run("subject", None, TASK).await.unwrap();
    let without = last_prompt(&runner);

    assert_ne!(with, without, "the two conditions got the same prompt");
    let line = "Principle: Cite the source. Quote the exact line you rely on.";
    let stripped = with
        .replace(&format!("\n\n{line}"), "")
        .replace(&format!("{line}\n\n"), "");
    assert_eq!(
        stripped, without,
        "the conditions differ by more than the principle"
    );
}
