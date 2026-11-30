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
