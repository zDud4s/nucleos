//! The exam's two conditions run on one recorded launch configuration: the real `RunExamRunner`
//! and `run_pairs` against a fake CLI, asserting on what the runner received and what the rows keep.

use std::sync::Arc;

use super::*;
use crate::execution::runner::FakeCommandRunner;
use crate::state::AppState;

const MARKER: &str = "SEEDED-MACHINE-KNOWLEDGE-MARKER";
const TASK: &str = "Answer the task X";

fn principle(id: i64) -> Principle {
    Principle {
        id,
        title: "Cite the source".into(),
        body: "Quote the exact line you rely on.".into(),
    }
}

/// What one call handed the runner, apart from the prompt.
#[derive(Debug, PartialEq)]
struct Config {
    model: Option<Option<String>>,
    effort: Option<Option<String>>,
    tool_policy: Option<crate::execution::runner::ToolPolicy>,
    denied_tools: Option<Vec<String>>,
    append_system_prompt: Option<Option<String>>,
}

fn config(runner: &FakeCommandRunner) -> Config {
    Config {
        model: runner.last_model.lock().unwrap().clone(),
        effort: runner.last_effort.lock().unwrap().clone(),
        tool_policy: *runner.last_tool_policy.lock().unwrap(),
        denied_tools: runner.last_denied_tools.lock().unwrap().clone(),
        append_system_prompt: runner.last_append_system_prompt.lock().unwrap().clone(),
    }
}

fn prompt(runner: &FakeCommandRunner) -> String {
    runner
        .last_prompt
        .lock()
        .unwrap()
        .clone()
        .expect("no prompt reached the runner")
}

/// A state whose runner is a fake, with a package subject of the research area and seeded knowledge
/// that a normal run would inject.
async fn state_with_package_subject() -> (AppState, Arc<FakeCommandRunner>) {
    crate::project::rules::testing::hold_shared();
    let mut state = crate::channels::testkit::state().await;
    let runner = Arc::new(FakeCommandRunner::default());
    state.runner = runner.clone();
    // A user agent: a package agent needs an installed `name@X.Y.Z` on disk, which a fake state has
    // none of. Its capabilities still carry a real tool policy, which is what these tests compare.
    sqlx::query(
        "INSERT INTO agents
           (id, name, speciality, prompt, engine, capabilities, source, package_ref, area, created_at, updated_at)
         VALUES ('subject', 'subject', 's', 'p', NULL, '[\"fs.read\",\"mcp.nucleos\"]', 'user', NULL, 'research', 't', 't')",
    )
    .execute(&state.pool)
    .await
    .unwrap();
    for (kind, id) in [
        ("agent", "subject"),
        ("machine", "machine"),
        ("area", "research"),
    ] {
        sqlx::query(
            "INSERT INTO knowledge
               (layer, scope_kind, scope_id, source, kind, title, body, fingerprint, status, trial, created_at, folder_id)
             VALUES ('procedural', ?, ?, 'owner', 'memory', ?, ?, ?, 'active', 0, '2026-11-30T00:00:00+00:00',
                     (SELECT id FROM brain_folders WHERE kind = 'inbox'))",
        )
        .bind(kind)
        .bind(id)
        .bind(format!("{MARKER} {kind}"))
        .bind(format!("{MARKER} body {kind}"))
        .bind(crate::knowledge::title_fingerprint(&format!("{MARKER} {kind}")))
        .execute(&state.pool)
        .await
        .unwrap();
    }
    (state, runner)
}

// Guards: the router chose freely per condition, so the two conditions could run on different engines.
#[tokio::test]
async fn both_conditions_run_with_the_same_engine_model_effort_and_tools() {
    let (state, runner) = state_with_package_subject().await;
    let exam = RunExamRunner { state: &state };

    exam.run("subject", Some(&principle(1)), TASK)
        .await
        .unwrap();
    let with = config(&runner);
    exam.run("subject", None, TASK).await.unwrap();
    let without = config(&runner);

    assert_eq!(
        with.tool_policy,
        Some(crate::execution::runner::ToolPolicy::Unrestricted),
        "the agent's tool policy never reached the runner"
    );
    assert_eq!(
        with, without,
        "the conditions ran on different configurations"
    );
}

// Guards: the "without" run was routed freely instead of being pinned to the engine of its pair.
#[tokio::test]
async fn the_second_condition_is_pinned_to_the_engine_the_first_used() {
    let (state, runner) = state_with_package_subject().await;
    let exam = RunExamRunner { state: &state };

    let first = exam
        .run("subject", Some(&principle(1)), TASK)
        .await
        .unwrap()
        .audit
        .expect("the real runner records an audit");
    let pin = PairPin {
        runner: first.runner.clone().expect("the audit names the engine"),
        model: first.model.clone(),
        effort: first.effort.clone(),
    };
    let second = exam
        .run_pinned("subject", None, TASK, Some(&pin))
        .await
        .unwrap()
        .audit
        .expect("the real runner records an audit");

    assert_eq!(first.runner, second.runner);
    assert_eq!(first.model, second.model);
    assert_eq!(first.effort, second.effort);
    assert!(runner.last_launch.lock().unwrap().is_some());
}

// Guards: the machine briefing and knowledge injection reached an exam run and varied between runs.
#[tokio::test]
async fn exam_runs_carry_no_seeded_machine_knowledge() {
    let (state, runner) = state_with_package_subject().await;
    let exam = RunExamRunner { state: &state };

    exam.run("subject", Some(&principle(1)), TASK)
        .await
        .unwrap();
    let with = prompt(&runner);
    let with_system = config(&runner).append_system_prompt;
    exam.run("subject", None, TASK).await.unwrap();
    let without = prompt(&runner);
    let without_system = config(&runner).append_system_prompt;

    for text in [&with, &without] {
        assert!(
            !text.contains(MARKER),
            "seeded knowledge reached the prompt: {text}"
        );
    }
    for system in [with_system, without_system]
        .into_iter()
        .flatten()
        .flatten()
    {
        assert!(
            !system.contains(MARKER),
            "seeded knowledge reached the system prompt"
        );
    }
    assert!(with.contains("Principle: Cite the source."));
    assert!(!without.contains("Principle:"));
}

// Guards: the principle entered the context hash, so no pair could show an identical context.
#[tokio::test]
async fn both_arms_of_a_pair_share_one_context_hash() {
    let (state, runner) = state_with_package_subject().await;
    let exam = RunExamRunner { state: &state };

    let with = exam
        .run("subject", Some(&principle(1)), TASK)
        .await
        .unwrap()
        .audit
        .expect("the real runner records an audit");
    let without = exam
        .run("subject", None, TASK)
        .await
        .unwrap()
        .audit
        .expect("the real runner records an audit");

    assert_eq!(with.context_hash, without.context_hash);
    assert_ne!(with.prompt_hash, without.prompt_hash);
    assert_eq!(with.context_hash, context_hash(&prompt(&runner)));
}

// Guards: a briefing or project context was added around the exam prompt, in one arm or both.
#[tokio::test]
async fn exam_prompt_carries_neither_briefing_nor_project_context() {
    let (state, runner) = state_with_package_subject().await;
    let exam = RunExamRunner { state: &state };

    exam.run("subject", Some(&principle(1)), TASK)
        .await
        .unwrap();
    let with = prompt(&runner);
    exam.run("subject", None, TASK).await.unwrap();
    let without = prompt(&runner);

    assert!(without.starts_with(TASK), "{without}");
    assert!(!with.contains(MARKER) && !without.contains(MARKER));
    assert!(with.starts_with(&without), "{with}");
    assert_eq!(with[without.len()..].trim(), principle(1).line());
    assert!(!without.contains("Principle"));
}

// Guards: the context hash was a constant and could never expose a skewed pair.
#[tokio::test]
async fn a_different_task_prompt_changes_the_context_hash() {
    let (state, _runner) = state_with_package_subject().await;
    let exam = RunExamRunner { state: &state };

    let mut hashes = Vec::new();
    for task in [TASK, "Answer the task Y"] {
        let out = exam.run("subject", None, task).await.unwrap();
        hashes.push(out.audit.expect("an audit").context_hash);
    }
    assert_ne!(hashes[0], hashes[1]);
}

// Guards: result rows could not show that a pair differed only by the principle.
#[tokio::test]
async fn result_rows_carry_the_launch_audit_and_the_pair_shares_one_engine() {
    let (state, _runner) = state_with_package_subject().await;
    let k = trial_row(&state.pool, "research", "Cite the source").await;
    super::kit::seed_probe_set(&state.pool, "research", k, EXAM_K, "research").await;

    let out = run_pairs(
        &state.pool,
        &RunExamRunner { state: &state },
        &FakeExec::panicking(),
        "research",
        k,
        EXAM_K,
    )
    .await
    .unwrap();
    assert_eq!(out, PairBatchOutcome::Ran { pairs: EXAM_K });

    type Row = (
        i64,
        String,
        Option<String>,
        Option<i64>,
        Option<String>,
        Option<String>,
        Option<String>,
        Option<String>,
        Option<String>,
    );
    let rows: Vec<Row> = sqlx::query_as(
        "SELECT task_id, condition, subject_agent_id, principle_knowledge_id, principle_hash,
                runner, model, effort, prompt_hash
         FROM area_exam_results WHERE knowledge_id = ? ORDER BY round, condition",
    )
    .bind(k)
    .fetch_all(&state.pool)
    .await
    .unwrap();
    assert_eq!(rows.len(), EXAM_K * 2);
    for pair in rows.chunks(2) {
        let (with, without) = (&pair[0], &pair[1]);
        assert_eq!((with.1.as_str(), without.1.as_str()), ("with", "without"));
        assert_eq!(with.2.as_deref(), Some("subject"));
        assert_eq!(without.2.as_deref(), Some("subject"));
        assert_eq!(with.3, Some(k));
        assert!(with.4.is_some(), "the with row lost the principle hash");
        assert_eq!((without.3, &without.4), (Some(k), &None));
        assert!(with.5.is_some(), "the engine was not recorded");
        assert_eq!(with.5, without.5);
        assert_eq!(with.6, without.6);
        assert_eq!(with.7, without.7);
        assert!(with.8.is_some() && without.8.is_some());
        assert_ne!(with.8, without.8, "the prompts were identical");
    }
}
