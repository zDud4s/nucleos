//! The infra-failure log and the owner decisions the exam raises (design D4, D5).

use super::*;

#[tokio::test]
async fn record_infra_failure_writes_a_v3_row_with_the_condition() {
    let pool = crate::testdb::fresh_pool().await;
    record_infra_failure(&pool, "research", 7, 3, "with", "the run broke")
        .await
        .unwrap();
    let rows: Vec<(String, i64, i64, String, String, i64, String)> = sqlx::query_as(
        "SELECT area, knowledge_id, task_id, condition, reason, protocol_version, created_at
         FROM area_exam_infra_failures",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(rows.len(), 1);
    let (area, knowledge_id, task_id, condition, reason, version, created_at) = rows[0].clone();
    assert_eq!(
        (area.as_str(), knowledge_id, task_id, condition.as_str()),
        ("research", 7, 3, "with")
    );
    assert_eq!(reason, "the run broke");
    assert_eq!(version, EXAM_PROTOCOL_VERSION);
    assert!(!created_at.is_empty());
}

type DecisionRow = (String, String, String, Option<String>, Option<String>);

async fn decisions(pool: &sqlx::SqlitePool) -> Vec<DecisionRow> {
    sqlx::query_as("SELECT question, status, origin, tree_id, node_id FROM decisions")
        .fetch_all(pool)
        .await
        .unwrap()
}

#[tokio::test]
async fn raise_owner_decision_inserts_one_open_decision() {
    let pool = crate::testdb::fresh_pool().await;
    assert!(raise_owner_decision(&pool, "Act?").await.unwrap());
    let expected = (
        "Act?".to_string(),
        "open".to_string(),
        "exam".to_string(),
        None,
        None,
    );
    assert_eq!(decisions(&pool).await, vec![expected]);
    assert!(!raise_owner_decision(&pool, "Act?").await.unwrap());
    assert_eq!(decisions(&pool).await.len(), 1);
}

#[tokio::test]
async fn a_closed_decision_can_be_raised_again() {
    let pool = crate::testdb::fresh_pool().await;
    assert!(raise_owner_decision(&pool, "Act?").await.unwrap());
    sqlx::query("UPDATE decisions SET status = 'answered'")
        .execute(&pool)
        .await
        .unwrap();
    assert!(raise_owner_decision(&pool, "Act?").await.unwrap());
    assert_eq!(decisions(&pool).await.len(), 2);
}
