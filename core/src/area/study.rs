//! The study queue: which areas wait for a research pass, and the in-flight guard that keeps one
//! area from being studied twice at once. The queue and the guard are one SQLite transaction each,
//! so a crash leaves either the old state or the new one, never half.

use chrono::{DateTime, Utc};
use sqlx::SqlitePool;

mod ingest;
mod parse;
mod prompt;

#[allow(unused_imports)] // consumed by the study loop (chunk 02, task 6)
pub use ingest::{IngestReport, ingest};
#[allow(unused_imports)]
pub use parse::{ParseError, StudyOutput, StudyPrinciple, StudyTask, parse_output};
#[allow(unused_imports)]
pub use prompt::{MAX_PRINCIPLES, MAX_TASKS, STUDY_CONTRACT, STUDY_TARGET, study_task};

/// A study still `running` after this long belongs to a daemon that died: `reset_stale` fails it.
pub const STUDY_STALE_SECS: i64 = 3600;

const REASONS: [&str; 3] = ["new_area", "few_permanent", "stale"];
const ERROR_CHARS: usize = 500;

/// How a claimed study ended.
#[allow(dead_code)] // consumed by the study loop (chunk 02, task 6)
pub(crate) enum Finish {
    Done,
    Failed(String),
    /// Not the study's fault (a deferral): back to `queued`, to be claimed again.
    Requeue,
}

/// A queue row this process now owns.
#[allow(dead_code)] // consumed by the study loop (chunk 02, task 6)
pub(crate) struct Claimed {
    pub(crate) id: i64,
    pub(crate) area: String,
    pub(crate) display_name: String,
}

/// Queues a study of `area`. `Ok(false)` when the area is unknown, the reason is not one of the
/// three, or the area already has an open (queued or running) row. There is no cool-down on
/// purpose: a failed study may be retried at once.
pub async fn enqueue_study(pool: &SqlitePool, area: &str, reason: &str) -> sqlx::Result<bool> {
    if !REASONS.contains(&reason) || super::get_area(pool, area).await?.is_none() {
        return Ok(false);
    }
    let done = sqlx::query(
        "INSERT OR IGNORE INTO area_study_queue (area, reason, state, enqueued_at)
         VALUES (?, ?, 'queued', ?)",
    )
    .bind(area)
    .bind(reason)
    .bind(Utc::now().to_rfc3339())
    .execute(pool)
    .await?;
    Ok(done.rows_affected() == 1)
}

/// Fails every `running` row older than `STUDY_STALE_SECS` and frees its area. Returns the count.
pub async fn reset_stale(pool: &SqlitePool, now: DateTime<Utc>) -> sqlx::Result<usize> {
    let cutoff = (now - chrono::Duration::seconds(STUDY_STALE_SECS)).to_rfc3339();
    let mut tx = pool.begin().await?;
    sqlx::query(
        "UPDATE areas SET study_in_flight = 0, study_started_at = NULL
         WHERE slug IN (SELECT area FROM area_study_queue
                        WHERE state = 'running' AND started_at < ?)",
    )
    .bind(&cutoff)
    .execute(&mut *tx)
    .await?;
    let done = sqlx::query(
        "UPDATE area_study_queue SET state = 'failed', error = 'stale: reset', finished_at = ?
         WHERE state = 'running' AND started_at < ?",
    )
    .bind(now.to_rfc3339())
    .bind(&cutoff)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(done.rows_affected() as usize)
}

/// Daemon start: nothing can still be running after a restart (its run was interrupted), so every
/// `running` row becomes `failed` and every in-flight flag is cleared.
pub async fn recover_on_start(pool: &SqlitePool) -> sqlx::Result<usize> {
    let mut tx = pool.begin().await?;
    let done = sqlx::query(
        "UPDATE area_study_queue SET state = 'failed', error = 'interrupted: daemon restart',
                finished_at = ?
         WHERE state = 'running'",
    )
    .bind(Utc::now().to_rfc3339())
    .execute(&mut *tx)
    .await?;
    sqlx::query(
        "UPDATE areas SET study_in_flight = 0, study_started_at = NULL WHERE study_in_flight = 1",
    )
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(done.rows_affected() as usize)
}

/// Takes the oldest queued row whose area is not already being studied and marks both the row and
/// the area as running, in one transaction.
#[allow(dead_code)] // called by the study loop (chunk 02, task 6)
pub(crate) async fn claim_next(
    pool: &SqlitePool,
    now: DateTime<Utc>,
) -> sqlx::Result<Option<Claimed>> {
    let mut tx = pool.begin().await?;
    let row: Option<(i64, String, String)> = sqlx::query_as(
        "SELECT q.id, q.area, a.display_name
         FROM area_study_queue q JOIN areas a ON a.slug = q.area
         WHERE q.state = 'queued' AND a.study_in_flight = 0
         ORDER BY q.id LIMIT 1",
    )
    .fetch_optional(&mut *tx)
    .await?;
    let Some((id, area, display_name)) = row else {
        return Ok(None);
    };
    let stamp = now.to_rfc3339();
    let flagged = sqlx::query(
        "UPDATE areas SET study_in_flight = 1, study_started_at = ?
         WHERE slug = ? AND study_in_flight = 0",
    )
    .bind(&stamp)
    .bind(&area)
    .execute(&mut *tx)
    .await?;
    if flagged.rows_affected() != 1 {
        return Ok(None);
    }
    sqlx::query("UPDATE area_study_queue SET state = 'running', started_at = ? WHERE id = ?")
        .bind(&stamp)
        .bind(id)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(Some(Claimed {
        id,
        area,
        display_name,
    }))
}

/// Ends a claimed study and frees its area, in one transaction.
#[allow(dead_code)] // called by the study loop (chunk 02, task 6)
pub(crate) async fn finish(
    pool: &SqlitePool,
    claimed: &Claimed,
    outcome: Finish,
    now: DateTime<Utc>,
) -> sqlx::Result<()> {
    let stamp = now.to_rfc3339();
    let mut tx = pool.begin().await?;
    // Every update is guarded by `state = 'running'`: a late finish after `reset_stale` (the row is
    // already failed, the area may be claimed again) touches nothing.
    let ended = match &outcome {
        Finish::Done => {
            sqlx::query(
                "UPDATE area_study_queue SET state = 'done', finished_at = ?
                 WHERE id = ? AND state = 'running'",
            )
            .bind(&stamp)
            .bind(claimed.id)
            .execute(&mut *tx)
            .await?
        }
        Finish::Failed(message) => {
            let message: String = message.chars().take(ERROR_CHARS).collect();
            sqlx::query(
                "UPDATE area_study_queue SET state = 'failed', error = ?, finished_at = ?
                 WHERE id = ? AND state = 'running'",
            )
            .bind(message)
            .bind(&stamp)
            .bind(claimed.id)
            .execute(&mut *tx)
            .await?
        }
        Finish::Requeue => {
            sqlx::query(
                "UPDATE area_study_queue SET state = 'queued', started_at = NULL
                 WHERE id = ? AND state = 'running'",
            )
            .bind(claimed.id)
            .execute(&mut *tx)
            .await?
        }
    };
    if ended.rows_affected() != 1 {
        return Ok(());
    }
    if matches!(outcome, Finish::Done) {
        sqlx::query("UPDATE areas SET last_study_at = ? WHERE slug = ?")
            .bind(&stamp)
            .bind(&claimed.area)
            .execute(&mut *tx)
            .await?;
    }
    sqlx::query("UPDATE areas SET study_in_flight = 0, study_started_at = NULL WHERE slug = ?")
        .bind(&claimed.area)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(())
}

#[cfg(test)]
mod tests;
