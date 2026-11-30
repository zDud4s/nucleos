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
