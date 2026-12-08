//! The task bank: key validation, scoring and the coding harness.

use super::*;

#[tokio::test]
async fn the_migrations_give_the_exam_tables_the_specified_columns() {
    let pool = crate::testdb::fresh_pool().await;
    // Spec F7, criterion 33. Later migrations add columns, so each list is a lower bound.
    for (table, wanted) in [
        (
            "area_exam_tasks",
            "id area kind prompt answer_key source_ref created_at retired_at retired_reason",
        ),
        (
            "area_exam_results",
            "id knowledge_id task_id round condition score run_id created_at",
        ),
    ] {
        let found: Vec<String> = sqlx::query_scalar("SELECT name FROM pragma_table_info(?)")
            .bind(table)
            .fetch_all(&pool)
            .await
            .unwrap();
        for column in wanted.split(' ') {
            assert!(found.iter().any(|c| c == column), "{table}.{column}");
        }
    }
}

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
    let live = "SELECT id FROM area_exam_tasks WHERE area = 'research' AND retired_at IS NULL";
    let ids: Vec<i64> = sqlx::query_scalar(live).fetch_all(&pool).await.unwrap();
    assert_eq!(ids, vec![id]);
    retire_task(&pool, id, "broken_key").await.unwrap();
    let ids: Vec<i64> = sqlx::query_scalar(live).fetch_all(&pool).await.unwrap();
    assert!(ids.is_empty());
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
        matches!(score_coding(&key, "I think the answer is 1", "p", None, &exec).await, Scored::Score(s) if s == 0.0)
    );
}

#[tokio::test]
async fn harness_result_line_becomes_passed_over_total() {
    let key = json!({"tests":[{"input":"1","expected":"1"},{"input":"2","expected":"2"}],"language":"python"});
    let exec = FakeExec::replying("noise\n{\"passed\":1,\"total\":2}");
    assert!(
        matches!(score_coding(&key, "```python\nx\n```", "p", None, &exec).await, Scored::Score(s) if (s - 0.5).abs() < 1e-9)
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
            score_coding(&key, "```python\nx\n```", "p", None, &exec).await,
            Scored::Infra(_)
        ));
    }
}

#[tokio::test]
async fn a_broken_key_is_infra_not_zero() {
    let exec = FakeExec::panicking();
    let key = json!({"tests":[],"language":"python"});
    assert!(matches!(
        score_coding(&key, "```python\nx\n```", "p", None, &exec).await,
        Scored::Infra(_)
    ));
}

#[tokio::test]
async fn the_work_dir_is_removed_and_lives_under_the_os_temp_dir() {
    let key = json!({"tests":[{"input":"1","expected":"1"}],"language":"python"});
    let exec = FakeExec::recording_dir();
    let _ = score_coding(&key, "```python\nx\n```", "p", None, &exec).await;
    let dir = exec.seen_dir().unwrap();
    assert!(dir.starts_with(std::env::temp_dir().join("nucleos-exam")));
    assert!(!dir.exists(), "removed after scoring");
}

#[tokio::test]
async fn real_python_passes_a_correct_solution_when_available() {
    // Skips (Infra) when no interpreter is on PATH or the door cannot drive the child.
    let key = json!({"tests":[{"input":"3\n","expected":"6"}],"language":"python"});
    let out = "```python\nn=int(input())\nprint(n*2)\n```";
    match score_coding(&key, out, "p", None, &SandboxPython).await {
        Scored::Score(s) => assert_eq!(s, 1.0),
        Scored::Infra(_) => {}
        Scored::Graded(g) => panic!("a task without checks was graded: {g:?}"),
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
    match score_coding(&key, out, "p", None, &SandboxPython).await {
        Scored::Score(s) => assert_eq!(s, 0.0),
        Scored::Infra(_) => {}
        Scored::Graded(g) => panic!("a task without checks was graded: {g:?}"),
    }
}
