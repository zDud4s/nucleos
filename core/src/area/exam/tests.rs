use super::*;
use chrono::{TimeZone, Utc};
use serde_json::json;

#[tokio::test]
async fn add_task_rejects_every_malformed_key() {
    let pool = crate::testdb::fresh_pool().await;
    for (kind, key) in [
        (TaskKind::Coding, json!({"tests": [], "language": "python"})),
        (
            TaskKind::Coding,
            json!({"tests": [{"input": "1", "expected": "1"}], "language": "rust"}),
        ),
        (
            TaskKind::Coding,
            json!({"tests": [{"input": "1"}], "language": "python"}),
        ),
        (TaskKind::Review, json!({"seeded": []})),
        (
            TaskKind::Review,
            json!({"seeded": [{"id": "d1", "match": "("}]}),
        ),
        (TaskKind::Research, json!({"answers": [], "quote": "x"})),
        (TaskKind::Research, json!({"answers": ["  "], "quote": "x"})),
        (TaskKind::Research, json!({"answers": ["a"]})),
        (TaskKind::Research, json!("not an object")),
    ] {
        let t = NewTask {
            kind,
            prompt: "p".into(),
            answer_key: key,
            source_ref: None,
        };
        assert_eq!(add_task(&pool, "coding", &t).await.unwrap(), None);
    }
    let n: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM area_exam_tasks")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(n, 0);
}

#[tokio::test]
async fn add_task_refuses_a_review_pattern_that_matches_the_empty_string() {
    let pool = crate::testdb::fresh_pool().await;
    let t = NewTask {
        kind: TaskKind::Review,
        prompt: "p".into(),
        answer_key: json!({"seeded": [{"id": "d1", "match": "(?i)x*"}]}),
        source_ref: None,
    };
    assert_eq!(add_task(&pool, "review", &t).await.unwrap(), None);
}

#[tokio::test]
async fn add_task_refuses_a_research_answer_shorter_than_three_characters() {
    let pool = crate::testdb::fresh_pool().await;
    let t = NewTask {
        kind: TaskKind::Research,
        prompt: "p".into(),
        answer_key: json!({"answers": ["1998", " a  "], "quote": "q"}),
        source_ref: None,
    };
    assert_eq!(add_task(&pool, "research", &t).await.unwrap(), None);
}

#[tokio::test]
async fn add_task_stores_a_valid_key_and_live_tasks_hides_retired() {
    let pool = crate::testdb::fresh_pool().await;
    let t = NewTask {
        kind: TaskKind::Research,
        prompt: "p".into(),
        answer_key: json!({"answers": ["1998"], "quote": "Founded in 1998."}),
        source_ref: None,
    };
    let id = add_task(&pool, "research", &t).await.unwrap().unwrap();
    assert_eq!(live_tasks(&pool, "research").await.unwrap(), vec![id]);
    retire_task(&pool, id, "broken_key").await.unwrap();
    assert!(live_tasks(&pool, "research").await.unwrap().is_empty());
}

#[test]
fn research_score_is_case_and_whitespace_insensitive_cited_match() {
    let key = json!({"answers": ["Paris  France"], "quote": "q"});
    assert_eq!(
        score(TaskKind::Research, &key, "It is  PARIS\nfrance."),
        1.0
    );
    assert_eq!(score(TaskKind::Research, &key, "Lyon"), 0.0);
}

#[test]
fn review_score_is_found_over_seeded() {
    let key = json!({"seeded": [{"id":"d1","match":"off-by-one"},{"id":"d2","match":"(?i)null deref"},{"id":"d3","match":"leak"}]});
    assert!(
        (score(
            TaskKind::Review,
            &key,
            "Found an off-by-one and a NULL deref"
        ) - 2.0 / 3.0)
            .abs()
            < 1e-9
    );
    assert_eq!(score(TaskKind::Review, &key, ""), 0.0);
}

#[test]
fn coding_pure_score_is_zero_never_a_judge() {
    assert_eq!(score(TaskKind::Coding, &json!({}), "print(1)"), 0.0);
}

/// A scripted [`CodeExec`]: replies, fails, records the dir it was given, or panics when called.
struct FakeExec {
    reply: Option<Result<String, String>>,
    seen: std::sync::Mutex<Option<std::path::PathBuf>>,
    unavailable: bool,
}

impl FakeExec {
    fn panicking() -> Self {
        Self {
            reply: None,
            seen: Default::default(),
            unavailable: false,
        }
    }
    fn replying(text: &str) -> Self {
        Self {
            reply: Some(Ok(text.to_string())),
            seen: Default::default(),
            unavailable: false,
        }
    }
    fn failing(why: &str) -> Self {
        Self {
            reply: Some(Err(why.to_string())),
            seen: Default::default(),
            unavailable: false,
        }
    }
    /// An exec whose sandboxed run is unavailable on this platform; `run` must never be reached.
    fn unavailable() -> Self {
        Self {
            unavailable: true,
            ..Self::panicking()
        }
    }
    fn recording_dir() -> Self {
        Self::replying("{\"passed\":1,\"total\":1}")
    }
    fn seen_dir(&self) -> Option<std::path::PathBuf> {
        self.seen.lock().unwrap().clone()
    }
}

#[async_trait::async_trait]
impl CodeExec for FakeExec {
    async fn run(
        &self,
        dir: &std::path::Path,
        _timeout: std::time::Duration,
    ) -> Result<String, String> {
        *self.seen.lock().unwrap() = Some(dir.to_path_buf());
        self.reply.clone().expect("run() must not be called")
    }
    fn available(&self) -> bool {
        !self.unavailable
    }
}

#[test]
fn extract_code_takes_the_first_fenced_block() {
    assert_eq!(
        extract_code("x\n```python\nprint(1)\n```\ny\n```\nno\n```").as_deref(),
        Some("print(1)\n")
    );
    assert_eq!(extract_code("no code here"), None);
}

#[test]
fn the_harness_is_started_with_the_platform_interpreter() {
    let argv = harness_argv();
    assert_eq!(argv[0], crate::governance::autopilot::HOOK_INTERPRETER);
    assert_eq!(&argv[1..], ["-I", "harness.py"]);
}

#[test]
fn the_harness_deletes_the_tests_before_running_the_candidate() {
    let src = harness_source();
    let delete = src.find("os.remove(name)").expect("deletes the test file");
    let run = src.find("subprocess.run").expect("runs the candidate");
    assert!(
        delete < run,
        "tests.json is removed before the first candidate run"
    );
    assert!(src.contains("\"tests.json\", \"harness.py\""));
    assert!(!src.contains("__"), "every placeholder is filled");
}

#[test]
fn the_harness_budget_fits_inside_the_outer_timeout() {
    const { assert!(HARNESS_BUDGET_SECS + 5 <= CODING_TASK_TIMEOUT_SECS) };
    let src = harness_source();
    assert!(src.contains(&format!("time.monotonic() + {HARNESS_BUDGET_SECS}")));
    assert!(src.contains("min(5, remaining)"));
}

#[tokio::test]
async fn a_missing_code_block_scores_zero_without_running_anything() {
    let key = json!({"tests":[{"input":"1","expected":"1"}],"language":"python"});
    let exec = FakeExec::panicking();
    assert!(
        matches!(score_coding(&key, "I think the answer is 1", &exec).await, Scored::Score(s) if s == 0.0)
    );
}

#[tokio::test]
async fn harness_result_line_becomes_passed_over_total() {
    let key = json!({"tests":[{"input":"1","expected":"1"},{"input":"2","expected":"2"}],"language":"python"});
    let exec = FakeExec::replying("noise\n{\"passed\":1,\"total\":2}");
    assert!(
        matches!(score_coding(&key, "```python\nx\n```", &exec).await, Scored::Score(s) if (s - 0.5).abs() < 1e-9)
    );
}

#[tokio::test]
async fn an_infra_failure_is_never_a_score() {
    let key = json!({"tests":[{"input":"1","expected":"1"}],"language":"python"});
    for exec in [
        FakeExec::failing("no interpreter"),
        FakeExec::replying("harness crashed, no result line"),
    ] {
        assert!(matches!(
            score_coding(&key, "```python\nx\n```", &exec).await,
            Scored::Infra(_)
        ));
    }
}

#[tokio::test]
async fn a_broken_key_is_infra_not_zero() {
    let exec = FakeExec::panicking();
    let key = json!({"tests":[],"language":"python"});
    assert!(matches!(
        score_coding(&key, "```python\nx\n```", &exec).await,
        Scored::Infra(_)
    ));
}

#[tokio::test]
async fn the_work_dir_is_removed_and_lives_under_the_os_temp_dir() {
    let key = json!({"tests":[{"input":"1","expected":"1"}],"language":"python"});
    let exec = FakeExec::recording_dir();
    let _ = score_coding(&key, "```python\nx\n```", &exec).await;
    let dir = exec.seen_dir().unwrap();
    assert!(dir.starts_with(std::env::temp_dir().join("nucleos-exam")));
    assert!(!dir.exists(), "removed after scoring");
}

#[tokio::test]
async fn real_python_passes_a_correct_solution_when_available() {
    // Skips (Infra) when no interpreter is on PATH or the door cannot drive the child.
    let key = json!({"tests":[{"input":"3\n","expected":"6"}],"language":"python"});
    let out = "```python\nn=int(input())\nprint(n*2)\n```";
    match score_coding(&key, out, &SandboxPython).await {
        Scored::Score(s) => assert_eq!(s, 1.0),
        Scored::Infra(_) => {}
    }
}

#[tokio::test]
async fn real_python_candidate_cannot_read_the_expected_answers() {
    // Skips (Infra) when no interpreter is on PATH or the door cannot drive the child.
    let key = json!({"tests":[{"input":"1","expected":"SECRET"}],"language":"python"});
    let out = "```python
import os
print(open('tests.json').read() if os.path.exists('tests.json') else 'nope')
```";
    match score_coding(&key, out, &SandboxPython).await {
        Scored::Score(s) => assert_eq!(s, 0.0),
        Scored::Infra(_) => {}
    }
}

// ---- round runner -------------------------------------------------------------------------------

async fn seed_agent(pool: &sqlx::SqlitePool, id: &str, area: Option<&str>, source: &str) {
    sqlx::query(
        "INSERT INTO agents
           (id, name, speciality, prompt, engine, capabilities, source, package_ref, area, created_at, updated_at)
         VALUES (?, ?, 's', 'p', NULL, '[]', ?, ?, ?, 't', 't')",
    )
    .bind(id)
    .bind(id)
    .bind(source)
    .bind((source == "package").then(|| format!("pkg/{id}")))
    .bind(area)
    .execute(pool)
    .await
    .unwrap();
}

/// `n` runs of `agent`, counted through `run_loadout`.
async fn seed_runs_for_agent(pool: &sqlx::SqlitePool, agent: &str, n: usize) {
    for _ in 0..n {
        let run_id = sqlx::query(
            "INSERT INTO runs (prompt, status, created_at) VALUES ('p', 'completed', 't')",
        )
        .execute(pool)
        .await
        .unwrap()
        .last_insert_rowid();
        sqlx::query("INSERT INTO run_loadout (run_id, agent_id, tools, resolved_at) VALUES (?, ?, '[]', 't')")
            .bind(run_id)
            .bind(agent)
            .execute(pool)
            .await
            .unwrap();
    }
}

/// An active trial row in the area's scope; returns its id.
async fn trial_row(pool: &sqlx::SqlitePool, area: &str, title: &str) -> i64 {
    sqlx::query(
        "INSERT INTO knowledge
           (layer, scope_kind, scope_id, source, kind, title, body, fingerprint, status, trial, created_at)
         VALUES ('procedural', 'area', ?, 'owner', 'memory', ?, 'a body', ?, 'active', 1, '2026-11-30T00:00:00+00:00')",
    )
    .bind(area)
    .bind(title)
    .bind(crate::knowledge::title_fingerprint(title))
    .execute(pool)
    .await
    .unwrap()
    .last_insert_rowid()
}

/// `n` research tasks: prompt "question i", key "answer i".
async fn seed_research_tasks(pool: &sqlx::SqlitePool, n: usize) {
    for i in 0..n {
        let t = NewTask {
            kind: TaskKind::Research,
            prompt: format!("question {i}"),
            answer_key: json!({"answers": [format!("answer {i}")], "quote": "q"}),
            source_ref: None,
        };
        add_task(pool, "research", &t).await.unwrap().unwrap();
    }
}

/// A research area with a subject agent, `n` tasks and one trial row; returns (pool, the row's id).
async fn setup_area_with_tasks(n: usize) -> (sqlx::SqlitePool, i64) {
    let pool = crate::testdb::fresh_pool().await;
    seed_agent(&pool, "subject", Some("research"), "package").await;
    seed_research_tasks(&pool, n).await;
    let k = trial_row(&pool, "research", "Cite the source").await;
    (pool, k)
}

async fn setup_area_with_tasks_no_subject(n: usize) -> (sqlx::SqlitePool, i64) {
    let pool = crate::testdb::fresh_pool().await;
    seed_research_tasks(&pool, n).await;
    let k = trial_row(&pool, "research", "Cite the source").await;
    (pool, k)
}

enum Script {
    /// "question i" is answered right only with the principle for the listed rows; for every other row
    /// it is answered right in both conditions when `i` is even and wrong in both when odd, so such a
    /// row has an informative round and a gain of exactly 0.
    OnlyFor(Vec<i64>),
    Panic,
    CorrectOnlyWithPrinciple,
    FailOnNthCall(usize),
    /// Every call answers this text, whatever the task and the condition.
    Always(String),
}

/// A scripted [`ExamRunner`]: "question i" is answered "answer i" only when the principle is present.
struct ScriptedRunner {
    script: Script,
    calls: std::sync::atomic::AtomicUsize,
    seen: std::sync::Mutex<Vec<(Option<i64>, String)>>,
    /// The row of the last "with" call: the "without" call of a pair follows it and has no row of its own.
    last_with: std::sync::Mutex<Option<i64>>,
}

impl ScriptedRunner {
    fn new(script: Script) -> Self {
        Self {
            script,
            calls: Default::default(),
            seen: Default::default(),
            last_with: Default::default(),
        }
    }
    fn always(text: &str) -> Self {
        Self::new(Script::Always(text.to_string()))
    }
    fn panicking() -> Self {
        Self::new(Script::Panic)
    }
    fn answering_correctly_only_with_principle() -> Self {
        Self::new(Script::CorrectOnlyWithPrinciple)
    }
    fn correct_only_with_principle_of(rows: &[i64]) -> Self {
        Self::new(Script::OnlyFor(rows.to_vec()))
    }
    fn recording() -> Self {
        Self::answering_correctly_only_with_principle()
    }
    fn failing_on_nth_call(n: usize) -> Self {
        Self::new(Script::FailOnNthCall(n))
    }
    fn calls(&self) -> usize {
        self.calls.load(std::sync::atomic::Ordering::SeqCst)
    }
    fn seen(&self) -> Vec<(Option<i64>, String)> {
        self.seen.lock().unwrap().clone()
    }
}

#[async_trait::async_trait]
impl ExamRunner for ScriptedRunner {
    async fn run(
        &self,
        _subject: &str,
        principle: Option<&Principle>,
        task_prompt: &str,
    ) -> Result<ExamOutput, String> {
        let nth = self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
        self.seen
            .lock()
            .unwrap()
            .push((principle.map(|p| p.id), task_prompt.to_string()));
        let text = match self.script {
            Script::Panic => panic!("no agent run was expected"),
            Script::Always(ref text) => text.clone(),
            Script::FailOnNthCall(n) if nth == n => return Err("the run broke".into()),
            Script::OnlyFor(ref winners) => {
                let index: i64 = task_prompt.trim_start_matches("question ").parse().unwrap();
                let owner = match principle {
                    Some(p) => {
                        *self.last_with.lock().unwrap() = Some(p.id);
                        Some(p.id)
                    }
                    None => *self.last_with.lock().unwrap(),
                };
                let winner = owner.is_some_and(|id| winners.contains(&id));
                let right = if winner {
                    principle.is_some()
                } else {
                    index % 2 == 0
                };
                if right {
                    task_prompt.replace("question", "answer")
                } else {
                    "no idea".to_string()
                }
            }
            _ if principle.is_some() => task_prompt.replace("question", "answer"),
            _ => "no idea".to_string(),
        };
        Ok(ExamOutput { text, run_id: None })
    }
}

#[tokio::test]
async fn subject_is_the_most_used_package_agent_of_the_area() {
    let pool = crate::testdb::fresh_pool().await;
    seed_agent(&pool, "c1", Some("coding"), "package").await;
    seed_agent(&pool, "c2", Some("coding"), "package").await;
    seed_agent(&pool, "u1", Some("coding"), "user").await;
    seed_runs_for_agent(&pool, "c2", 3).await;
    seed_runs_for_agent(&pool, "c1", 1).await;
    assert_eq!(
        exam_subject(&pool, "coding").await.unwrap().as_deref(),
        Some("c2")
    );
    assert_eq!(exam_subject(&pool, "review").await.unwrap(), None);
}

#[tokio::test]
async fn in_flight_is_the_oldest_three_and_a_fourth_waits() {
    let pool = crate::testdb::fresh_pool().await;
    let ids = [
        trial_row(&pool, "coding", "a").await,
        trial_row(&pool, "coding", "b").await,
        trial_row(&pool, "coding", "c").await,
        trial_row(&pool, "coding", "d").await,
    ];
    assert_eq!(in_flight(&pool, "coding").await.unwrap(), ids[..3].to_vec());
    // the waiting row is still an active trial row, not discarded
    assert_eq!(crate::area::trial_rows(&pool, "coding").await.unwrap(), 4);
}

#[tokio::test]
async fn a_round_uses_the_same_k_tasks_in_both_conditions_and_writes_2k_rows() {
    let (pool, k) = setup_area_with_tasks(5).await;
    let runner = ScriptedRunner::answering_correctly_only_with_principle();
    let out = run_round(&pool, &runner, &FakeExec::panicking(), "research", k)
        .await
        .unwrap();
    assert!(matches!(out, RoundOutcome::Finished { round: 1 }));
    let rows: Vec<(i64, String, f64)> = sqlx::query_as(
        "SELECT task_id, condition, score FROM area_exam_results WHERE knowledge_id = ? AND round = 1 ORDER BY task_id, condition",
    )
    .bind(k)
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(rows.len(), 10);
    for pair in rows.chunks(2) {
        assert_eq!(pair[0].0, pair[1].0);
        assert_eq!(
            (pair[0].1.as_str(), pair[1].1.as_str()),
            ("with", "without")
        );
    }
    assert!(rows.iter().filter(|r| r.1 == "with").all(|r| r.2 == 1.0));
    assert!(rows.iter().filter(|r| r.1 == "without").all(|r| r.2 == 0.0));
}

#[tokio::test]
async fn fewer_than_k_live_tasks_or_no_subject_means_waiting_and_nothing_runs() {
    let (pool, k) = setup_area_with_tasks(4).await;
    assert!(matches!(
        run_round(
            &pool,
            &ScriptedRunner::panicking(),
            &FakeExec::panicking(),
            "research",
            k
        )
        .await
        .unwrap(),
        RoundOutcome::Waiting
    ));
    let (pool2, k2) = setup_area_with_tasks_no_subject(5).await;
    assert!(matches!(
        run_round(
            &pool2,
            &ScriptedRunner::panicking(),
            &FakeExec::panicking(),
            "research",
            k2
        )
        .await
        .unwrap(),
        RoundOutcome::Waiting
    ));
}

#[tokio::test]
async fn a_failed_run_leaves_the_round_unfinished_and_a_retry_runs_only_the_missing_pairs() {
    let (pool, k) = setup_area_with_tasks(5).await;
    let runner = ScriptedRunner::failing_on_nth_call(7);
    assert!(matches!(
        run_round(&pool, &runner, &FakeExec::panicking(), "research", k)
            .await
            .unwrap(),
        RoundOutcome::Infra(_)
    ));
    let n: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM area_exam_results WHERE knowledge_id = ?")
            .bind(k)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(n, 6);
    let runner2 = ScriptedRunner::answering_correctly_only_with_principle();
    assert!(matches!(
        run_round(&pool, &runner2, &FakeExec::panicking(), "research", k)
            .await
            .unwrap(),
        RoundOutcome::Finished { round: 1 }
    ));
    assert_eq!(runner2.calls(), 4, "only the 4 missing pairs ran");
}

#[tokio::test]
async fn the_second_round_prefers_tasks_the_row_has_not_seen() {
    let (pool, k) = setup_area_with_tasks(10).await;
    let r = ScriptedRunner::answering_correctly_only_with_principle();
    run_round(&pool, &r, &FakeExec::panicking(), "research", k)
        .await
        .unwrap();
    run_round(&pool, &r, &FakeExec::panicking(), "research", k)
        .await
        .unwrap();
    let distinct: i64 = sqlx::query_scalar(
        "SELECT COUNT(DISTINCT task_id) FROM area_exam_results WHERE knowledge_id = ?",
    )
    .bind(k)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(distinct, 10);
}

#[tokio::test]
async fn the_without_condition_never_carries_the_principle_and_with_carries_only_it() {
    let (pool, k) = setup_area_with_tasks(5).await;
    // another row on trial in the same area must never reach a run
    trial_row(&pool, "research", "Another principle").await;
    let r = ScriptedRunner::recording();
    run_round(&pool, &r, &FakeExec::panicking(), "research", k)
        .await
        .unwrap();
    let seen = r.seen();
    assert_eq!(seen.len(), 10);
    assert!(seen.iter().all(|(p, _)| p.is_none_or(|id| id == k)));
    assert_eq!(seen.iter().filter(|(p, _)| p.is_some()).count(), 5);
    assert_eq!(seen.iter().filter(|(p, _)| p.is_none()).count(), 5);
}

// ---- verdict ------------------------------------------------------------------------------------

async fn setup_n_trial_rows_with_tasks(rows: usize, tasks: usize) -> (sqlx::SqlitePool, Vec<i64>) {
    let pool = crate::testdb::fresh_pool().await;
    seed_agent(&pool, "subject", Some("research"), "package").await;
    seed_research_tasks(&pool, tasks).await;
    let mut ids = Vec::new();
    for i in 0..rows {
        ids.push(trial_row(&pool, "research", &format!("Principle {i}")).await);
    }
    (pool, ids)
}

async fn setup_two_trial_rows_with_tasks(tasks: usize) -> (sqlx::SqlitePool, i64, i64) {
    let (pool, rows) = setup_n_trial_rows_with_tasks(2, tasks).await;
    (pool, rows[0], rows[1])
}

/// One round of `(with, without)` scores over the area's first live tasks.
async fn seed_results(
    pool: &sqlx::SqlitePool,
    knowledge_id: i64,
    round: i64,
    pairs: &[(f64, f64)],
) {
    let tasks = live_tasks(pool, "research").await.unwrap();
    for (task, (with, without)) in tasks.iter().zip(pairs) {
        for (condition, score) in [("with", with), ("without", without)] {
            sqlx::query(
                "INSERT INTO area_exam_results (knowledge_id, task_id, round, condition, score, run_id, created_at)
                 VALUES (?, ?, ?, ?, ?, NULL, 't')",
            )
            .bind(knowledge_id)
            .bind(task)
            .bind(round)
            .bind(condition)
            .bind(score)
            .execute(pool)
            .await
            .unwrap();
        }
    }
}

async fn row_state(pool: &sqlx::SqlitePool, id: i64) -> (String, i64) {
    sqlx::query_as("SELECT status, trial FROM knowledge WHERE id = ?")
        .bind(id)
        .fetch_one(pool)
        .await
        .unwrap()
}

async fn row_status(pool: &sqlx::SqlitePool, id: i64) -> String {
    row_state(pool, id).await.0
}

#[test]
fn decide_promotes_after_two_consecutive_winning_rounds() {
    let r = |round, gain| RoundGain {
        round,
        gain,
        informative: true,
    };
    assert_eq!(decide(&[r(1, 0.2), r(2, 0.4)]), Decision::Promote);
    assert_eq!(decide(&[r(1, 0.4)]), Decision::Continue);
    assert_eq!(
        decide(&[r(1, 0.4), r(2, 0.0), r(3, 0.4)]),
        Decision::Continue
    ); // not consecutive
}

#[test]
fn decide_margin_is_exactly_one_task_in_five_despite_float_error() {
    let g = 0.6_f64 - 0.4_f64; // 0.19999999999999996
    assert!(g < EXAM_MARGIN);
    let r = |round| RoundGain {
        round,
        gain: g,
        informative: true,
    };
    assert_eq!(decide(&[r(1), r(2)]), Decision::Promote);
}

#[test]
fn decide_expires_when_two_informative_rounds_never_gained_and_at_the_round_ceiling() {
    let r = |round, gain| RoundGain {
        round,
        gain,
        informative: true,
    };
    assert_eq!(decide(&[r(1, 0.0), r(2, -0.2)]), Decision::Expire);
    assert_eq!(
        decide(&[r(1, 0.2), r(2, 0.0), r(3, 0.0), r(4, 0.0)]),
        Decision::Expire
    ); // EXAM_MAX_ROUNDS
    assert_eq!(decide(&[r(1, 0.2), r(2, 0.0)]), Decision::Continue); // had a gain once
}

#[test]
fn uninformative_rounds_never_promote_or_expire() {
    let u = |round| RoundGain {
        round,
        gain: 0.0,
        informative: false,
    };
    assert_eq!(decide(&[u(1), u(2), u(3)]), Decision::Continue);
}

#[tokio::test]
async fn gain_of_is_mean_with_minus_mean_without_of_the_newest_finished_round() {
    let (pool, k) = setup_area_with_tasks(5).await;
    seed_results(&pool, k, 1, &[(1.0, 0.0); 5]).await; // (with, without) per task -> gain 1.0
    seed_results(
        &pool,
        k,
        2,
        &[(1.0, 1.0), (1.0, 1.0), (1.0, 0.0), (0.0, 0.0), (1.0, 0.0)],
    )
    .await;
    let g = gain_of(&pool, k).await.unwrap().unwrap();
    assert_eq!((g.rounds, g.knowledge_id), (2, k));
    assert!((g.last_gain.unwrap() - 0.4).abs() < 1e-9);
    assert!(gain_of(&pool, 99_999).await.unwrap().is_none());
}

#[tokio::test]
async fn gain_of_agrees_with_the_display_sql_on_finished_rounds() {
    let (pool, k) = setup_area_with_tasks(5).await;
    seed_results(&pool, k, 1, &[(1.0, 0.0); 5]).await;
    seed_results(
        &pool,
        k,
        2,
        &[(1.0, 1.0), (1.0, 1.0), (1.0, 0.0), (0.0, 0.0), (1.0, 0.0)],
    )
    .await;
    let sql = format!(
        "SELECT {} FROM knowledge k WHERE k.id = ?",
        crate::area::GAIN_SQL
    );
    let shown: Option<f64> = sqlx::query_scalar(sqlx::AssertSqlSafe(sql))
        .bind(k)
        .fetch_one(&pool)
        .await
        .unwrap();
    let g = gain_of(&pool, k).await.unwrap().unwrap();
    assert!((g.last_gain.unwrap() - shown.unwrap()).abs() < 1e-9);
}

#[tokio::test]
async fn an_unfinished_round_is_not_a_gain() {
    let (pool, k) = setup_area_with_tasks(5).await;
    seed_results(&pool, k, 1, &[(1.0, 0.0); 3]).await; // 6 of 10 rows
    assert!(gain_of(&pool, k).await.unwrap().is_none());
}

#[tokio::test]
async fn confirm_trial_noted_records_the_exam_note_not_the_owner() {
    let pool = crate::testdb::fresh_pool().await;
    let id = trial_row(&pool, "coding", "x").await;
    assert!(
        crate::knowledge::confirm_trial_noted(&pool, id, "exam: gain 0.4 over 2 rounds")
            .await
            .unwrap()
    );
    assert!(
        !crate::knowledge::confirm_trial_noted(&pool, id, "again")
            .await
            .unwrap()
    ); // second call no-op
    let note: String = sqlx::query_scalar(
        "SELECT note FROM knowledge_events WHERE knowledge_id = ? ORDER BY id DESC LIMIT 1",
    )
    .bind(id)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(note, "exam: gain 0.4 over 2 rounds");
}

#[tokio::test]
async fn run_due_promotes_a_row_that_wins_two_rounds_and_expires_one_that_never_gains() {
    let (pool, winner, loser) = setup_two_trial_rows_with_tasks(10).await;
    let runner = ScriptedRunner::correct_only_with_principle_of(&[winner]); // the loser's principle changes nothing
    let now = Utc.with_ymd_and_hms(2026, 11, 30, 0, 0, 0).unwrap();
    for _ in 0..2 {
        run_due_with(&pool, &runner, &FakeExec::panicking(), now, &|_| true)
            .await
            .unwrap();
    }
    assert_eq!(row_state(&pool, winner).await, ("active".to_string(), 0)); // (status, trial)
    assert_eq!(row_status(&pool, loser).await, "expired");
    let note: String = sqlx::query_scalar(
        "SELECT note FROM knowledge_events WHERE knowledge_id = ? AND to_status = 'expired'",
    )
    .bind(loser)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert!(note.starts_with("exam:"));
}

#[tokio::test]
async fn run_due_runs_at_most_one_round_per_row_per_call_and_only_for_the_in_flight_rows() {
    let (pool, rows) = setup_n_trial_rows_with_tasks(4, 10).await; // 4 rows: 4th waits
    let runner = ScriptedRunner::recording();
    let report = run_due_with(&pool, &runner, &FakeExec::panicking(), Utc::now(), &|_| {
        true
    })
    .await
    .unwrap();
    assert_eq!(report.rounds_run, 3);
    assert!(
        runner
            .seen()
            .iter()
            .all(|(p, _)| p.is_none_or(|id| id != rows[3]))
    );
}

#[tokio::test]
async fn run_due_with_no_exam_possible_changes_nothing() {
    let (pool, k) = setup_area_with_tasks(2).await; // < EXAM_K tasks
    let report = run_due_with(
        &pool,
        &ScriptedRunner::panicking(),
        &FakeExec::panicking(),
        Utc::now(),
        &|_| true,
    )
    .await
    .unwrap();
    assert_eq!(
        (report.rounds_run, report.promoted, report.expired),
        (0, 0, 0)
    );
    assert_eq!(row_state(&pool, k).await, ("active".to_string(), 1));
}

#[tokio::test]
async fn run_due_is_idempotent_per_round() {
    let (pool, k) = setup_area_with_tasks(10).await;
    let r = ScriptedRunner::answering_correctly_only_with_principle();
    run_due_with(&pool, &r, &FakeExec::panicking(), Utc::now(), &|_| true)
        .await
        .unwrap();
    let before = r.calls();
    // a second concurrent call must not duplicate the round
    let exec = FakeExec::panicking();
    let (a, b) = tokio::join!(
        run_due_with(&pool, &r, &exec, Utc::now(), &|_| true),
        run_due_with(&pool, &r, &exec, Utc::now(), &|_| true)
    );
    a.unwrap();
    b.unwrap();
    let rows: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM area_exam_results WHERE knowledge_id = ? AND round = 2",
    )
    .bind(k)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(rows, 10, "round 2 exists exactly once");
    assert!(r.calls() >= before);
}

/// Results of `scores` for one row on one task: alternating with / without, two per round.
async fn seed_task_scores(pool: &sqlx::SqlitePool, knowledge_id: i64, task: i64, scores: &[f64]) {
    for (i, score) in scores.iter().enumerate() {
        sqlx::query(
            "INSERT INTO area_exam_results (knowledge_id, task_id, round, condition, score, run_id, created_at)
             VALUES (?, ?, ?, ?, ?, NULL, 't')",
        )
        .bind(knowledge_id)
        .bind(task)
        .bind((i / 2 + 1) as i64)
        .bind(if i % 2 == 0 { "with" } else { "without" })
        .bind(score)
        .execute(pool)
        .await
        .unwrap();
    }
}

async fn retired_reason(pool: &sqlx::SqlitePool, task: i64) -> Option<String> {
    sqlx::query_scalar("SELECT retired_reason FROM area_exam_tasks WHERE id = ?")
        .bind(task)
        .fetch_one(pool)
        .await
        .unwrap()
}

/// A `coding` area with a subject, a trial row and five coding tasks whose key is malformed,
/// inserted raw so `add_task` never sees them.
async fn setup_area_with_raw_coding_task(key: &str) -> (sqlx::SqlitePool, i64) {
    let pool = crate::testdb::fresh_pool().await;
    seed_agent(&pool, "coder", Some("coding"), "package").await;
    for i in 0..5 {
        sqlx::query(
            "INSERT INTO area_exam_tasks (area, kind, prompt, answer_key, created_at)
             VALUES ('coding', 'coding', ?, ?, 't')",
        )
        .bind(format!("write f{i}"))
        .bind(key)
        .execute(&pool)
        .await
        .unwrap();
    }
    let k = trial_row(&pool, "coding", "Test first").await;
    (pool, k)
}

#[tokio::test]
async fn a_task_whose_scores_are_all_equal_over_four_results_is_retired_as_non_discriminating() {
    let (pool, k) = setup_area_with_tasks(5).await;
    let t = live_tasks(&pool, "research").await.unwrap()[0];
    seed_task_scores(&pool, k, t, &[1.0, 1.0, 1.0, 1.0]).await;
    assert_eq!(retire_flat_tasks(&pool, "research").await.unwrap(), 1);
    assert_eq!(
        retired_reason(&pool, t).await.as_deref(),
        Some("non_discriminating")
    );
}

#[tokio::test]
async fn a_task_nobody_ever_passes_is_retired_as_a_broken_key() {
    let (pool, k) = setup_area_with_tasks(5).await;
    let t = live_tasks(&pool, "research").await.unwrap()[0];
    seed_task_scores(&pool, k, t, &[0.0, 0.0, 0.0, 0.0]).await;
    retire_flat_tasks(&pool, "research").await.unwrap();
    assert_eq!(
        retired_reason(&pool, t).await.as_deref(),
        Some("broken_key")
    );
}

#[tokio::test]
async fn a_discriminating_task_and_a_task_with_too_few_results_are_kept() {
    let (pool, k) = setup_area_with_tasks(5).await;
    let ids = live_tasks(&pool, "research").await.unwrap();
    seed_task_scores(&pool, k, ids[0], &[1.0, 0.0, 1.0, 0.0]).await;
    seed_task_scores(&pool, k, ids[1], &[1.0, 1.0]).await;
    assert_eq!(retire_flat_tasks(&pool, "research").await.unwrap(), 0);
}

#[tokio::test]
async fn a_round_of_identical_scores_does_not_promote_or_expire_and_retires_nothing_yet() {
    // every task scores 0.0 in both conditions: a wrong key set. One round is uninformative.
    let (pool, k) = setup_area_with_tasks(5).await;
    let r = ScriptedRunner::always("wrong answer");
    run_due_with(&pool, &r, &FakeExec::panicking(), Utc::now(), &|_| true)
        .await
        .unwrap();
    assert_eq!(row_state(&pool, k).await, ("active".to_string(), 1));
    assert_eq!(
        live_tasks(&pool, "research").await.unwrap().len(),
        5,
        "two results per task is too few"
    );
}

#[tokio::test]
async fn broken_keys_across_rounds_retire_all_tasks_and_the_row_still_waits_alive() {
    let (pool, k) = setup_area_with_tasks(5).await;
    let r = ScriptedRunner::always("wrong answer");
    for _ in 0..3 {
        run_due_with(&pool, &r, &FakeExec::panicking(), Utc::now(), &|_| true)
            .await
            .unwrap();
    }
    assert!(
        live_tasks(&pool, "research").await.unwrap().is_empty(),
        "all five 0/0 tasks retired once flat"
    );
    assert_eq!(
        row_state(&pool, k).await,
        ("active".to_string(), 1),
        "no exam -> the trial waits, neither promoted nor expired"
    );
    let again = run_due_with(
        &pool,
        &ScriptedRunner::panicking(),
        &FakeExec::panicking(),
        Utc::now(),
        &|_| true,
    )
    .await
    .unwrap();
    assert_eq!(again.rounds_run, 0);
}

#[tokio::test]
async fn a_malformed_coding_key_that_slipped_in_scores_infra_and_never_writes_a_result() {
    let (pool, k) = setup_area_with_raw_coding_task(r#"{"tests":"nope"}"#).await;
    let out = run_round(
        &pool,
        &ScriptedRunner::always("```python\nprint(1)\n```"),
        &FakeExec::panicking(),
        "coding",
        k,
    )
    .await
    .unwrap();
    assert!(matches!(out, RoundOutcome::Infra(_)));
    let n: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM area_exam_results")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(n, 0);
}

#[tokio::test]
async fn an_unavailable_exec_with_coding_tasks_waits_before_any_agent_run() {
    let (pool, k) = setup_area_with_raw_coding_task(
        r#"{"tests":[{"input":"1","expected":"1"}],"language":"python"}"#,
    )
    .await;
    let runner = ScriptedRunner::always("```python\nprint(1)\n```");
    let out = run_round(&pool, &runner, &FakeExec::unavailable(), "coding", k)
        .await
        .unwrap();
    assert!(matches!(out, RoundOutcome::Waiting));
    assert_eq!(runner.calls(), 0);
    let n: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM area_exam_results")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(n, 0);
}

#[tokio::test]
async fn a_row_that_is_not_due_is_skipped_and_a_due_row_runs() {
    let (pool, rows) = setup_n_trial_rows_with_tasks(2, 10).await;
    let runner = ScriptedRunner::recording();
    let not_due = rows[0];
    let report = run_due_with(&pool, &runner, &FakeExec::panicking(), Utc::now(), &|id| {
        id != not_due
    })
    .await
    .unwrap();
    assert_eq!(report.rounds_run, 1);
    assert!(
        runner
            .seen()
            .iter()
            .all(|(p, _)| p.is_none_or(|id| id != not_due))
    );
    assert_eq!(
        runner.calls(),
        2 * EXAM_K,
        "only the due row spent agent runs"
    );
}

#[test]
fn the_attempt_clock_allows_one_attempt_per_row_per_day() {
    let clock = AttemptClock::default();
    let t0 = std::time::Instant::now();
    let hours = |h: i64| std::time::Duration::from_secs(h as u64 * 3600);
    assert!(clock.try_take(7, t0));
    assert!(!clock.try_take(7, t0 + hours(EXAM_RETRY_MIN_HOURS - 1)));
    assert!(clock.try_take(8, t0), "another row is independent");
    assert!(clock.try_take(7, t0 + hours(EXAM_RETRY_MIN_HOURS)));
}

#[tokio::test]
async fn an_exam_expired_area_row_is_tombstoned_for_the_whole_area_through_chunk_02s_function() {
    let pool = crate::testdb::fresh_pool().await;
    let k = trial_row(&pool, "coding", "Name things well").await;
    crate::knowledge::expire_trial(
        &pool,
        k,
        &Utc::now().to_rfc3339(),
        "exam: no gain over 2 rounds",
    )
    .await
    .unwrap();
    let coding = crate::knowledge::Scope::Area("coding".into());
    let review = crate::knowledge::Scope::Area("review".into());
    assert!(
        crate::distill::tombstoned_in_scope(&pool, &coding, "Name things well")
            .await
            .unwrap()
            .is_some()
    );
    assert!(
        crate::distill::tombstoned_in_scope(&pool, &review, "Name things well")
            .await
            .unwrap()
            .is_none()
    );
}

// ---- area expiry --------------------------------------------------------------------------------

/// An active trial row of the area that entered its trial at `started`.
async fn trial_row_at(pool: &sqlx::SqlitePool, area: &str, title: &str, started: &str) -> i64 {
    let id = trial_row(pool, area, title).await;
    sqlx::query("UPDATE knowledge SET trial_started_at = ? WHERE id = ?")
        .bind(started)
        .bind(id)
        .execute(pool)
        .await
        .unwrap();
    id
}

/// `n` real runs of `agent` in `project`, created after every fixture trial start.
async fn seed_area_runs(pool: &sqlx::SqlitePool, agent: &str, n: usize, project: &str) {
    for _ in 0..n {
        let run_id = sqlx::query(
            "INSERT INTO runs (project_id, prompt, status, created_at)
             VALUES (?, 'p', 'completed', '2026-11-10T00:00:00+00:00')",
        )
        .bind(project)
        .execute(pool)
        .await
        .unwrap()
        .last_insert_rowid();
        sqlx::query("INSERT INTO run_loadout (run_id, agent_id, tools, resolved_at) VALUES (?, ?, '[]', 't')")
            .bind(run_id)
            .bind(agent)
            .execute(pool)
            .await
            .unwrap();
    }
}

/// `n` runs with no `team_items` / `run_loadout` link: what exam runs look like.
async fn seed_plain_runs(pool: &sqlx::SqlitePool, n: usize) {
    for _ in 0..n {
        sqlx::query("INSERT INTO runs (prompt, status, created_at) VALUES ('p', 'completed', '2026-11-10T00:00:00+00:00')")
            .execute(pool)
            .await
            .unwrap();
    }
}

async fn set_shown_count(pool: &sqlx::SqlitePool, id: i64, shown: i64) {
    sqlx::query("UPDATE knowledge SET shown_count = ? WHERE id = ?")
        .bind(shown)
        .bind(id)
        .execute(pool)
        .await
        .unwrap();
}

async fn set_counts(pool: &sqlx::SqlitePool, id: i64, shown: i64, outcomes: i64, green: i64) {
    sqlx::query(
        "UPDATE knowledge SET shown_count = ?, outcome_count = ?, green_count = ? WHERE id = ?",
    )
    .bind(shown)
    .bind(outcomes)
    .bind(green)
    .bind(id)
    .execute(pool)
    .await
    .unwrap();
}

/// A confirmed (`trial = 0`) area row with `outcomes` outcomes, `green` of them green.
async fn permanent_area_row(
    pool: &sqlx::SqlitePool,
    area: &str,
    title: &str,
    outcomes: i64,
    green: i64,
) -> i64 {
    let id = trial_row(pool, area, title).await;
    sqlx::query("UPDATE knowledge SET trial = 0, outcome_count = ?, green_count = ? WHERE id = ?")
        .bind(outcomes)
        .bind(green)
        .bind(id)
        .execute(pool)
        .await
        .unwrap();
    id
}

#[tokio::test]
async fn an_in_flight_row_never_shown_in_100_area_runs_expires_counting_all_projects_and_teams() {
    let pool = crate::testdb::fresh_pool().await;
    seed_agent(&pool, "c1", Some("coding"), "package").await;
    let k = trial_row_at(&pool, "coding", "x", "2026-11-01T00:00:00+00:00").await;
    seed_area_runs(&pool, "c1", 60, "projA").await;
    seed_area_runs(&pool, "c1", 40, "projB").await;
    let now = Utc.with_ymd_and_hms(2026, 11, 20, 0, 0, 0).unwrap();
    assert_eq!(expire_area_trials(&pool, now).await.unwrap(), 1);
    assert_eq!(row_status(&pool, k).await, "expired");
}

#[tokio::test]
async fn ninety_nine_area_runs_do_not_expire_it_and_a_shown_row_is_exempt_from_idleness() {
    let pool = crate::testdb::fresh_pool().await;
    seed_agent(&pool, "c1", Some("coding"), "package").await;
    let idle = trial_row_at(&pool, "coding", "x", "2026-11-01T00:00:00+00:00").await;
    seed_area_runs(&pool, "c1", 99, "projA").await;
    let now = Utc.with_ymd_and_hms(2026, 11, 20, 0, 0, 0).unwrap();
    assert_eq!(expire_area_trials(&pool, now).await.unwrap(), 0);
    assert_eq!(row_status(&pool, idle).await, "active");
    let shown = trial_row_at(&pool, "coding", "y", "2026-11-01T00:00:00+00:00").await;
    set_shown_count(&pool, shown, 1).await;
    seed_area_runs(&pool, "c1", 5, "projB").await; // 104 runs total
    expire_area_trials(&pool, now).await.unwrap();
    assert_eq!(row_status(&pool, shown).await, "active");
    assert_eq!(row_status(&pool, idle).await, "expired"); // 104 >= 100 and never shown
}

#[tokio::test]
async fn exam_runs_do_not_count_as_area_runs() {
    let pool = crate::testdb::fresh_pool().await;
    seed_agent(&pool, "c1", Some("coding"), "package").await;
    let k = trial_row_at(&pool, "coding", "x", "2026-11-01T00:00:00+00:00").await;
    seed_plain_runs(&pool, 150).await;
    assert_eq!(
        area_runs_since(&pool, "coding", "2026-11-01T00:00:00+00:00")
            .await
            .unwrap(),
        0
    );
    assert_eq!(
        expire_area_trials(&pool, Utc.with_ymd_and_hms(2026, 11, 20, 0, 0, 0).unwrap())
            .await
            .unwrap(),
        0
    );
    assert_eq!(row_status(&pool, k).await, "active");
}

#[tokio::test]
async fn age_expires_in_flight_rows_at_60_days_and_waiting_rows_only_at_180() {
    let pool = crate::testdb::fresh_pool().await;
    let old = "2026-08-01T00:00:00+00:00"; // ~121 days before `now`
    let rows = [
        trial_row_at(&pool, "coding", "a", old).await,
        trial_row_at(&pool, "coding", "b", old).await,
        trial_row_at(&pool, "coding", "c", old).await,
        trial_row_at(&pool, "coding", "d", old).await,
    ];
    let now = Utc.with_ymd_and_hms(2026, 11, 30, 0, 0, 0).unwrap();
    assert_eq!(expire_area_trials(&pool, now).await.unwrap(), 3);
    assert_eq!(row_status(&pool, rows[3]).await, "active"); // a waiting row survives 121 days
    let later = Utc.with_ymd_and_hms(2027, 2, 15, 0, 0, 0).unwrap(); // > 180 days
    assert_eq!(expire_area_trials(&pool, later).await.unwrap(), 1);
}

#[tokio::test]
async fn an_area_row_is_never_judged_by_the_green_rate_thresholds() {
    // 12 outcomes, 0 green, while a permanent area row sits at 100%: the project rule would withdraw it.
    let pool = crate::testdb::fresh_pool().await;
    let k = trial_row_at(&pool, "coding", "x", "2026-11-20T00:00:00+00:00").await;
    set_counts(&pool, k, 3, 12, 0).await;
    permanent_area_row(&pool, "coding", "y", 20, 20).await;
    assert_eq!(
        expire_area_trials(&pool, Utc.with_ymd_and_hms(2026, 11, 21, 0, 0, 0).unwrap())
            .await
            .unwrap(),
        0
    );
    assert_eq!(row_status(&pool, k).await, "active");
}

// ---- real-use demotion --------------------------------------------------------------------------

/// Three decisive lines, so the same text repeated twice still fingerprints the same.
const FAIL_OUTPUT: &str =
    "error[E0001]: first thing broke\nassertion failed: second thing\nthread x panicked at a.rs";
const OTHER_OUTPUT: &str =
    "error: a different breakage\ncannot find the other file\nassert the third";
const TRIAL_START: &str = "2026-11-20T00:00:00+00:00";
const AFTER_START: &str = "2026-11-25T00:00:00+00:00";

fn fail_fp() -> String {
    crate::knowledge::failure_signature(FAIL_OUTPUT)
        .unwrap()
        .fingerprint
}

async fn trial_row_with_signature(
    pool: &sqlx::SqlitePool,
    area: &str,
    title: &str,
    signature: impl AsRef<str>,
) -> i64 {
    let id = trial_row_at(pool, area, title, TRIAL_START).await;
    sqlx::query("UPDATE knowledge SET gate_signature = ? WHERE id = ?")
        .bind(signature.as_ref())
        .bind(id)
        .execute(pool)
        .await
        .unwrap();
    id
}

async fn seed_agent_gate_run_at(
    pool: &sqlx::SqlitePool,
    agent: &str,
    status: &str,
    output: &str,
    at: &str,
) -> i64 {
    let run_id = sqlx::query(
        "INSERT INTO runs (prompt, status, created_at, gate_status, gate_output)
         VALUES ('p', 'completed', ?, ?, ?)",
    )
    .bind(at)
    .bind(status)
    .bind(output)
    .execute(pool)
    .await
    .unwrap()
    .last_insert_rowid();
    sqlx::query(
        "INSERT INTO run_loadout (run_id, agent_id, tools, resolved_at) VALUES (?, ?, '[]', 't')",
    )
    .bind(run_id)
    .bind(agent)
    .execute(pool)
    .await
    .unwrap();
    run_id
}

async fn seed_agent_gate_run(
    pool: &sqlx::SqlitePool,
    agent: &str,
    status: &str,
    output: &str,
) -> i64 {
    seed_agent_gate_run_at(pool, agent, status, output, AFTER_START).await
}

async fn show_at(pool: &sqlx::SqlitePool, run: i64, knowledge: i64, at: &str, shown: bool) {
    sqlx::query(
        "INSERT INTO run_knowledge (run_id, knowledge_id, shown, s_fts, s_scope, s_structure, s_recency, s_use, at)
         VALUES (?, ?, ?, 0, 0, 0, 0, 0, ?)",
    )
    .bind(run)
    .bind(knowledge)
    .bind(shown)
    .bind(at)
    .execute(pool)
    .await
    .unwrap();
}

async fn show(pool: &sqlx::SqlitePool, run: i64, knowledge: i64, shown: bool) {
    show_at(pool, run, knowledge, AFTER_START, shown).await;
}

/// A rejected `kind` action asked by `agent` inside team run `team_run`, whose item run showed `knowledge`.
async fn seed_refused_action(
    pool: &sqlx::SqlitePool,
    agent: &str,
    team_run: &str,
    kind: &str,
    knowledge: i64,
) {
    sqlx::query(
        "INSERT OR IGNORE INTO teams (id, name, mission, director_agent_id, max_rounds, max_parallel, created_at, updated_at)
         VALUES ('team1', 'Team', 'm', ?, 3, 2, 't', 't')",
    )
    .bind(agent)
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO team_runs (id, team_id, request, workspace, token, state, created_at, updated_at)
         VALUES (?, 'team1', 'r', 'w', ?, 'done', 't', 't')",
    )
    .bind(team_run)
    .bind(team_run)
    .execute(pool)
    .await
    .unwrap();
    let run_id =
        sqlx::query("INSERT INTO runs (prompt, status, created_at) VALUES ('p', 'completed', ?)")
            .bind(AFTER_START)
            .execute(pool)
            .await
            .unwrap()
            .last_insert_rowid();
    sqlx::query(
        "INSERT INTO team_items (team_run_id, ordinal, round, agent_id, description, state, run_id)
         VALUES (?, 1, 1, ?, 'd', 'done', ?)",
    )
    .bind(team_run)
    .bind(agent)
    .bind(run_id)
    .execute(pool)
    .await
    .unwrap();
    show(pool, run_id, knowledge, true).await;
    sqlx::query(
        "INSERT INTO team_actions (team_run_id, ordinal, kind, payload, why, state, error, created_at)
         VALUES (?, 1, ?, '{}', 'w', 'failed', 'rejected', 't')",
    )
    .bind(team_run)
    .bind(kind)
    .execute(pool)
    .await
    .unwrap();
}

#[tokio::test]
async fn a_row_whose_target_failure_recurs_in_two_runs_that_showed_it_expires() {
    let pool = crate::testdb::fresh_pool().await;
    seed_agent(&pool, "c1", Some("coding"), "package").await;
    let k = trial_row_with_signature(&pool, "coding", "x", fail_fp()).await;
    for _ in 0..2 {
        let r = seed_agent_gate_run(&pool, "c1", "failed", FAIL_OUTPUT).await;
        show(&pool, r, k, true).await;
    }
    assert_eq!(
        demote_by_real_use(&pool, "coding", Utc::now())
            .await
            .unwrap(),
        1
    );
    assert_eq!(row_status(&pool, k).await, "expired");
}

#[tokio::test]
async fn runs_that_did_not_show_the_row_or_failed_differently_do_not_count() {
    let pool = crate::testdb::fresh_pool().await;
    seed_agent(&pool, "c1", Some("coding"), "package").await;
    let k = trial_row_with_signature(&pool, "coding", "x", fail_fp()).await;
    let a = seed_agent_gate_run(&pool, "c1", "failed", FAIL_OUTPUT).await;
    show(&pool, a, k, false).await; // retrieved, not shown
    let b = seed_agent_gate_run(&pool, "c1", "failed", OTHER_OUTPUT).await;
    show(&pool, b, k, true).await; // another failure
    let c = seed_agent_gate_run(&pool, "c1", "failed", FAIL_OUTPUT).await;
    show(&pool, c, k, true).await; // only one real hit
    assert_eq!(
        demote_by_real_use(&pool, "coding", Utc::now())
            .await
            .unwrap(),
        0
    );
}

#[tokio::test]
async fn two_equal_failures_in_one_run_count_once() {
    let pool = crate::testdb::fresh_pool().await;
    seed_agent(&pool, "c1", Some("coding"), "package").await;
    let k = trial_row_with_signature(&pool, "coding", "x", fail_fp()).await;
    let r = seed_agent_gate_run(
        &pool,
        "c1",
        "failed",
        &format!("{FAIL_OUTPUT}\n{FAIL_OUTPUT}"),
    )
    .await;
    show(&pool, r, k, true).await;
    assert_eq!(
        recurrences(&pool, k, "coding", &fail_fp()).await.unwrap(),
        1
    );
}

#[tokio::test]
async fn owner_refused_actions_of_the_area_agent_count_as_recurrence() {
    let pool = crate::testdb::fresh_pool().await;
    seed_agent(&pool, "c1", Some("coding"), "package").await;
    let k = trial_row_with_signature(&pool, "coding", "x", "refused:send_email").await;
    for n in 0..2 {
        seed_refused_action(&pool, "c1", &format!("tr{n}"), "send_email", k).await;
    }
    assert_eq!(
        demote_by_real_use(&pool, "coding", Utc::now())
            .await
            .unwrap(),
        1
    );
}

#[tokio::test]
async fn a_failure_in_another_area_or_before_the_trial_started_does_not_count() {
    let pool = crate::testdb::fresh_pool().await;
    seed_agent(&pool, "c1", Some("coding"), "package").await;
    seed_agent(&pool, "r1", Some("review"), "package").await;
    let k = trial_row_with_signature(&pool, "coding", "x", fail_fp()).await;
    let other = seed_agent_gate_run(&pool, "r1", "failed", FAIL_OUTPUT).await;
    show(&pool, other, k, true).await;
    let early_at = "2026-11-01T00:00:00+00:00";
    let early = seed_agent_gate_run_at(&pool, "c1", "failed", FAIL_OUTPUT, early_at).await;
    show_at(&pool, early, k, early_at, true).await;
    assert_eq!(
        recurrences(&pool, k, "coding", &fail_fp()).await.unwrap(),
        0
    );
}

#[tokio::test]
async fn real_use_never_promotes_however_green_the_runs_are() {
    let pool = crate::testdb::fresh_pool().await;
    seed_agent(&pool, "c1", Some("coding"), "package").await;
    let k = trial_row_with_signature(&pool, "coding", "x", fail_fp()).await;
    set_counts(&pool, k, 50, 50, 50).await;
    for _ in 0..3 {
        let r = seed_agent_gate_run(&pool, "c1", "passed", "").await;
        show(&pool, r, k, true).await;
    }
    demote_by_real_use(&pool, "coding", Utc::now())
        .await
        .unwrap();
    // The consolidate pass lives in nucleos-app; its own tests pin that it leaves area rows alone.
    expire_area_trials(&pool, Utc::now()).await.unwrap();
    assert_eq!(
        row_state(&pool, k).await,
        ("active".to_string(), 1),
        "still on trial"
    );
}

#[tokio::test]
async fn a_row_with_no_target_signature_is_never_demoted_by_real_use() {
    let pool = crate::testdb::fresh_pool().await;
    seed_agent(&pool, "c1", Some("coding"), "package").await;
    let k = trial_row(&pool, "coding", "study row").await;
    for _ in 0..3 {
        let r = seed_agent_gate_run(&pool, "c1", "failed", FAIL_OUTPUT).await;
        show(&pool, r, k, true).await;
    }
    assert_eq!(
        demote_by_real_use(&pool, "coding", Utc::now())
            .await
            .unwrap(),
        0
    );
}

#[tokio::test]
async fn a_recruited_area_with_only_a_user_agent_is_examined_by_it() {
    let pool = crate::testdb::fresh_pool().await;
    assert_eq!(exam_subject(&pool, "security").await.unwrap(), None);
    seed_agent(&pool, "s2", Some("security"), "user").await;
    seed_agent(&pool, "s1", Some("security"), "user").await;
    seed_runs_for_agent(&pool, "s2", 2).await;
    assert_eq!(
        exam_subject(&pool, "security").await.unwrap().as_deref(),
        Some("s2")
    );
}

/// A failed team item of `agent` in team run `team_run`: its run failed with `stderr`, and showed `knowledge`.
async fn seed_failed_team_item(
    pool: &sqlx::SqlitePool,
    agent: &str,
    team_run: &str,
    stderr: &str,
    knowledge: i64,
) {
    sqlx::query(
        "INSERT OR IGNORE INTO teams (id, name, mission, director_agent_id, max_rounds, max_parallel, created_at, updated_at)
         VALUES ('team1', 'Team', 'm', ?, 3, 2, 't', 't')",
    )
    .bind(agent)
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO team_runs (id, team_id, request, workspace, token, state, created_at, updated_at)
         VALUES (?, 'team1', 'r', 'w', ?, 'done', 't', 't')",
    )
    .bind(team_run)
    .bind(team_run)
    .execute(pool)
    .await
    .unwrap();
    let run_id = sqlx::query(
        "INSERT INTO runs (prompt, status, created_at, stderr) VALUES ('p', 'failed', ?, ?)",
    )
    .bind(AFTER_START)
    .bind(stderr)
    .execute(pool)
    .await
    .unwrap()
    .last_insert_rowid();
    sqlx::query(
        "INSERT INTO team_items (team_run_id, ordinal, round, agent_id, description, state, run_id)
         VALUES (?, 1, 1, ?, 'd', 'failed', ?)",
    )
    .bind(team_run)
    .bind(agent)
    .bind(run_id)
    .execute(pool)
    .await
    .unwrap();
    show(pool, run_id, knowledge, true).await;
}

fn team_fail_fp() -> String {
    let text = crate::distill::team::failure_text(None, Some(FAIL_OUTPUT));
    crate::knowledge::failure_signature(&text)
        .unwrap()
        .fingerprint
}

#[tokio::test]
async fn a_failed_team_item_recurrence_demotes_a_failure_derived_trial_row() {
    let pool = crate::testdb::fresh_pool().await;
    seed_agent(&pool, "c1", Some("coding"), "package").await;
    let k = trial_row_with_signature(&pool, "coding", "x", team_fail_fp()).await;
    for n in 0..2 {
        seed_failed_team_item(&pool, "c1", &format!("tr{n}"), FAIL_OUTPUT, k).await;
    }
    assert_eq!(
        recurrences(&pool, k, "coding", &team_fail_fp())
            .await
            .unwrap(),
        2
    );
    assert_eq!(
        demote_by_real_use(&pool, "coding", Utc::now())
            .await
            .unwrap(),
        1
    );
    assert_eq!(row_status(&pool, k).await, "expired");
}

#[tokio::test]
async fn a_permanent_row_is_demoted_by_recurrence_too() {
    let pool = crate::testdb::fresh_pool().await;
    seed_agent(&pool, "c1", Some("coding"), "package").await;
    let k = trial_row_with_signature(&pool, "coding", "x", fail_fp()).await;
    // Promoted: permanent, no trial start; its age counts from `created_at`.
    sqlx::query(
        "UPDATE knowledge SET trial = 0, trial_started_at = NULL, created_at = ? WHERE id = ?",
    )
    .bind(TRIAL_START)
    .bind(k)
    .execute(&pool)
    .await
    .unwrap();
    for _ in 0..2 {
        let r = seed_agent_gate_run(&pool, "c1", "failed", FAIL_OUTPUT).await;
        show(&pool, r, k, true).await;
    }
    assert_eq!(
        demote_by_real_use(&pool, "coding", Utc::now())
            .await
            .unwrap(),
        1
    );
    assert_eq!(row_status(&pool, k).await, "reverted");
}
