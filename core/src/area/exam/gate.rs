//! What the exam records when a run fails for infrastructure reasons, and the decisions it raises
//! for the owner (design D4, D5).

use sqlx::SqlitePool;

use super::EXAM_PROTOCOL_VERSION;

/// Logs one exam run that produced no result because the infrastructure failed.
pub async fn record_infra_failure(
    pool: &SqlitePool,
    area: &str,
    knowledge_id: i64,
    task_id: i64,
    condition: &str,
    reason: &str,
) -> sqlx::Result<()> {
    sqlx::query(
        "INSERT INTO area_exam_infra_failures
           (area, knowledge_id, task_id, condition, reason, protocol_version, created_at)
         VALUES (?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(area)
    .bind(knowledge_id)
    .bind(task_id)
    .bind(condition)
    .bind(reason)
    .bind(EXAM_PROTOCOL_VERSION)
    .bind(chrono::Utc::now().to_rfc3339())
    .execute(pool)
    .await?;
    Ok(())
}

/// Opens a decision for the owner, unless the same question is already open. True when it opened one.
pub async fn raise_owner_decision(pool: &SqlitePool, question: &str) -> sqlx::Result<bool> {
    // The write lock is taken first, so two callers cannot both see no open decision.
    let mut tx = crate::storage::begin_write(pool).await?;
    let open: Option<i64> =
        sqlx::query_scalar("SELECT 1 FROM decisions WHERE question = ? AND status = 'open'")
            .bind(question)
            .fetch_optional(&mut *tx)
            .await?;
    if open.is_some() {
        return Ok(false);
    }
    let now = chrono::Utc::now();
    let nanos = now.timestamp_nanos_opt().unwrap_or_default();
    sqlx::query(
        "INSERT INTO decisions (id, question, origin, at, status)
         VALUES (?, ?, 'exam', ?, 'open')",
    )
    .bind(format!("exam-{nanos}"))
    .bind(question)
    .bind(now.to_rfc3339())
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(true)
}
