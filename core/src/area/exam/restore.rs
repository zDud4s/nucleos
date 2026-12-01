//! Causal restoration of exam tasks that were retired on invalid results alone.
//!
//! The rule lives in ONE place, the data-only migration 0360, and this function runs that very text,
//! so the migration and a later re-run cannot drift apart. A task is restored only when it was
//! retired as `non_discriminating`, has no valid result, and its results up to the retirement time
//! alone satisfied the retirement rule. `broken_key`, hand-retired and any other task stay retired.
//! The original retirement is recorded in `area_exam_task_restorations` before it is cleared, and
//! no row is deleted.

use sqlx::SqlitePool;

const RESTORE_SQL: &str =
    include_str!("../../../migrations/0360_restore_wrongly_retired_exam_tasks.sql");

/// Restores the wrongly retired tasks (idempotent: a task is restored at most once). Returns how
/// many tasks this call put back in the bank.
pub async fn restore_wrongly_retired_tasks(pool: &SqlitePool) -> sqlx::Result<usize> {
    // The count read precedes the writes, so the transaction must take the write lock up front.
    let mut tx = crate::storage::begin_write(pool).await?;
    let before: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM area_exam_task_restorations")
        .fetch_one(&mut *tx)
        .await?;
    sqlx::raw_sql(RESTORE_SQL).execute(&mut *tx).await?;
    let after: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM area_exam_task_restorations")
        .fetch_one(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok((after - before).max(0) as usize)
}

/// The SQL text of the restoration, for tests that pin its literals to the exam constants.
#[cfg(test)]
pub(super) fn restore_sql() -> &'static str {
    RESTORE_SQL
}
