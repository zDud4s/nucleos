use super::*;
use serde_json::json;

#[tokio::test]
async fn add_task_rejects_every_malformed_key() {
    let pool = crate::testdb::fresh_pool().await;
    for (kind, key) in [
        (TaskKind::Coding, json!({"tests": [], "language": "python"})),
        (TaskKind::Coding, json!({"tests": [{"input": "1", "expected": "1"}], "language": "rust"})),
        (TaskKind::Coding, json!({"tests": [{"input": "1"}], "language": "python"})),
        (TaskKind::Review, json!({"seeded": []})),
        (TaskKind::Review, json!({"seeded": [{"id": "d1", "match": "("}]})),
        (TaskKind::Research, json!({"answers": [], "quote": "x"})),
        (TaskKind::Research, json!({"answers": ["  "], "quote": "x"})),
        (TaskKind::Research, json!({"answers": ["a"]})),
        (TaskKind::Research, json!("not an object")),
    ] {
        let t = NewTask { kind, prompt: "p".into(), answer_key: key, source_ref: None };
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
    assert_eq!(score(TaskKind::Research, &key, "It is  PARIS\nfrance."), 1.0);
    assert_eq!(score(TaskKind::Research, &key, "Lyon"), 0.0);
}

#[test]
fn review_score_is_found_over_seeded() {
    let key = json!({"seeded": [{"id":"d1","match":"off-by-one"},{"id":"d2","match":"(?i)null deref"},{"id":"d3","match":"leak"}]});
    assert!(
        (score(TaskKind::Review, &key, "Found an off-by-one and a NULL deref") - 2.0 / 3.0).abs()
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
}

impl FakeExec {
    fn panicking() -> Self {
        Self { reply: None, seen: Default::default() }
    }
    fn replying(text: &str) -> Self {
        Self { reply: Some(Ok(text.to_string())), seen: Default::default() }
    }
    fn failing(why: &str) -> Self {
        Self { reply: Some(Err(why.to_string())), seen: Default::default() }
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
    async fn run(&self, dir: &std::path::Path, _timeout: std::time::Duration) -> Result<String, String> {
        *self.seen.lock().unwrap() = Some(dir.to_path_buf());
        self.reply.clone().expect("run() must not be called")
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
    assert!(delete < run, "tests.json is removed before the first candidate run");
    assert!(src.contains("\"tests.json\", \"harness.py\""));
    assert!(!src.contains("__"), "every placeholder is filled");
}

#[test]
fn the_harness_budget_fits_inside_the_outer_timeout() {
    assert!(HARNESS_BUDGET_SECS + 5 <= CODING_TASK_TIMEOUT_SECS);
    let src = harness_source();
    assert!(src.contains(&format!("time.monotonic() + {HARNESS_BUDGET_SECS}")));
    assert!(src.contains("min(5, remaining)"));
}

#[tokio::test]
async fn a_missing_code_block_scores_zero_without_running_anything() {
    let key = json!({"tests":[{"input":"1","expected":"1"}],"language":"python"});
    let exec = FakeExec::panicking();
    assert!(matches!(score_coding(&key, "I think the answer is 1", &exec).await, Scored::Score(s) if s == 0.0));
}

#[tokio::test]
async fn harness_result_line_becomes_passed_over_total() {
    let key = json!({"tests":[{"input":"1","expected":"1"},{"input":"2","expected":"2"}],"language":"python"});
    let exec = FakeExec::replying("noise\n{\"passed\":1,\"total\":2}");
    assert!(matches!(score_coding(&key, "```python\nx\n```", &exec).await, Scored::Score(s) if (s - 0.5).abs() < 1e-9));
}

#[tokio::test]
async fn an_infra_failure_is_never_a_score() {
    let key = json!({"tests":[{"input":"1","expected":"1"}],"language":"python"});
    for exec in [FakeExec::failing("no interpreter"), FakeExec::replying("harness crashed, no result line")] {
        assert!(matches!(score_coding(&key, "```python\nx\n```", &exec).await, Scored::Infra(_)));
    }
}

#[tokio::test]
async fn a_broken_key_is_infra_not_zero() {
    let exec = FakeExec::panicking();
    let key = json!({"tests":[],"language":"python"});
    assert!(matches!(score_coding(&key, "```python\nx\n```", &exec).await, Scored::Infra(_)));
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
        let run_id = sqlx::query("INSERT INTO runs (prompt, status, created_at) VALUES ('p', 'completed', 't')")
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
           (layer, scope_kind, scope_id, source, kind, title, body, status, trial, created_at)
         VALUES ('procedural', 'area', ?, 'owner', 'memory', ?, 'a body', 'active', 1, '2026-11-30T00:00:00+00:00')",
    )
    .bind(area)
    .bind(title)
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
    Panic,
    CorrectOnlyWithPrinciple,
    FailOnNthCall(usize),
}

/// A scripted [`ExamRunner`]: "question i" is answered "answer i" only when the principle is present.
struct ScriptedRunner {
    script: Script,
    calls: std::sync::atomic::AtomicUsize,
    seen: std::sync::Mutex<Vec<(Option<i64>, String)>>,
}

impl ScriptedRunner {
    fn new(script: Script) -> Self {
        Self { script, calls: Default::default(), seen: Default::default() }
    }
    fn panicking() -> Self {
        Self::new(Script::Panic)
    }
    fn answering_correctly_only_with_principle() -> Self {
        Self::new(Script::CorrectOnlyWithPrinciple)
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
        self.seen.lock().unwrap().push((principle.map(|p| p.id), task_prompt.to_string()));
        let text = match self.script {
            Script::Panic => panic!("no agent run was expected"),
            Script::FailOnNthCall(n) if nth == n => return Err("the run broke".into()),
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
    assert_eq!(exam_subject(&pool, "coding").await.unwrap().as_deref(), Some("c2"));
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
    let out = run_round(&pool, &runner, &FakeExec::panicking(), "research", k).await.unwrap();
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
        assert_eq!((pair[0].1.as_str(), pair[1].1.as_str()), ("with", "without"));
    }
    assert!(rows.iter().filter(|r| r.1 == "with").all(|r| r.2 == 1.0));
    assert!(rows.iter().filter(|r| r.1 == "without").all(|r| r.2 == 0.0));
}

#[tokio::test]
async fn fewer_than_k_live_tasks_or_no_subject_means_waiting_and_nothing_runs() {
    let (pool, k) = setup_area_with_tasks(4).await;
    assert!(matches!(
        run_round(&pool, &ScriptedRunner::panicking(), &FakeExec::panicking(), "research", k).await.unwrap(),
        RoundOutcome::Waiting
    ));
    let (pool2, k2) = setup_area_with_tasks_no_subject(5).await;
    assert!(matches!(
        run_round(&pool2, &ScriptedRunner::panicking(), &FakeExec::panicking(), "research", k2).await.unwrap(),
        RoundOutcome::Waiting
    ));
}

#[tokio::test]
async fn a_failed_run_leaves_the_round_unfinished_and_a_retry_runs_only_the_missing_pairs() {
    let (pool, k) = setup_area_with_tasks(5).await;
    let runner = ScriptedRunner::failing_on_nth_call(7);
    assert!(matches!(
        run_round(&pool, &runner, &FakeExec::panicking(), "research", k).await.unwrap(),
        RoundOutcome::Infra(_)
    ));
    let n: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM area_exam_results WHERE knowledge_id = ?")
        .bind(k)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(n, 6);
    let runner2 = ScriptedRunner::answering_correctly_only_with_principle();
    assert!(matches!(
        run_round(&pool, &runner2, &FakeExec::panicking(), "research", k).await.unwrap(),
        RoundOutcome::Finished { round: 1 }
    ));
    assert_eq!(runner2.calls(), 4, "only the 4 missing pairs ran");
}

#[tokio::test]
async fn the_second_round_prefers_tasks_the_row_has_not_seen() {
    let (pool, k) = setup_area_with_tasks(10).await;
    let r = ScriptedRunner::answering_correctly_only_with_principle();
    run_round(&pool, &r, &FakeExec::panicking(), "research", k).await.unwrap();
    run_round(&pool, &r, &FakeExec::panicking(), "research", k).await.unwrap();
    let distinct: i64 =
        sqlx::query_scalar("SELECT COUNT(DISTINCT task_id) FROM area_exam_results WHERE knowledge_id = ?")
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
    run_round(&pool, &r, &FakeExec::panicking(), "research", k).await.unwrap();
    let seen = r.seen();
    assert_eq!(seen.len(), 10);
    assert!(seen.iter().all(|(p, _)| p.is_none_or(|id| id == k)));
    assert_eq!(seen.iter().filter(|(p, _)| p.is_some()).count(), 5);
    assert_eq!(seen.iter().filter(|(p, _)| p.is_none()).count(), 5);
}
