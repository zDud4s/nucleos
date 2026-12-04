//! F5: decides when an area is due for a study. Runs on the distillation tick (every 30 s), so every
//! check is a cheap read and the whole thing is idempotent.

use chrono::{DateTime, Duration, Utc};
use sqlx::SqlitePool;

/// An area with fewer permanent principles than this is due for a study.
pub const STUDY_MIN_PERMANENT: i64 = 10;
/// An area not studied for this long is due for a study.
pub const STUDY_MAX_AGE_DAYS: i64 = 90;
/// A finished study is not repeated sooner, even while permanent < `STUDY_MIN_PERMANENT`: trial rows
/// await their exam and do not count as permanent yet.
pub const STUDY_MIN_GAP_DAYS: i64 = 7;
/// A failed study is not retried on every tick.
pub const STUDY_FAIL_COOLDOWN_HOURS: i64 = 24;
/// An area with this many trial rows still waiting for their exam is not studied again.
pub const STUDY_TRIAL_BACKLOG_CAP: i64 = 10;

fn parse(stamp: &str) -> Option<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(stamp)
        .ok()
        .map(|t| t.with_timezone(&Utc))
}

/// (slug, reason): reason is "few_permanent" (permanent_count < 10) or "stale" (`last_study_at` NULL
/// or >= 90 days old). Skips: `study_in_flight`, an open queue row (queued/running), `last_study_at`
/// younger than `STUDY_MIN_GAP_DAYS`, a `failed` queue row finished within
/// `STUDY_FAIL_COOLDOWN_HOURS`. `few_permanent` wins over `stale` when both hold.
pub async fn due_for_study(
    pool: &SqlitePool,
    now: DateTime<Utc>,
) -> sqlx::Result<Vec<(String, &'static str)>> {
    let mut due = Vec::new();
    for area in super::list_areas(pool).await? {
        if area.study_in_flight {
            continue;
        }
        let last = area.last_study_at.as_deref().and_then(parse);
        if last.is_some_and(|t| now - t < Duration::days(STUDY_MIN_GAP_DAYS)) {
            continue;
        }
        let open: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM area_study_queue
             WHERE area = ? AND state IN ('queued', 'running')",
        )
        .bind(&area.slug)
        .fetch_one(pool)
        .await?;
        if open > 0 {
            continue;
        }
        let cutoff = (now - Duration::hours(STUDY_FAIL_COOLDOWN_HOURS)).to_rfc3339();
        let failed: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM area_study_queue
             WHERE area = ? AND state = 'failed' AND finished_at > ?",
        )
        .bind(&area.slug)
        .bind(&cutoff)
        .fetch_one(pool)
        .await?;
        if failed > 0 {
            continue;
        }
        // Studying only adds trial rows, and only an exam credits them: skip an area whose exam cannot
        // run, or whose waiting rows already fill the backlog.
        if super::exam::exam_subject(pool, &area.slug).await?.is_none() {
            tracing::debug!(area = %area.slug, "study skipped: no agent can sit the area's exam");
            continue;
        }
        let waiting: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM knowledge
             WHERE scope_kind = 'area' AND scope_id = ? AND status = 'active' AND trial = 1",
        )
        .bind(&area.slug)
        .fetch_one(pool)
        .await?;
        if waiting >= STUDY_TRIAL_BACKLOG_CAP {
            tracing::debug!(area = %area.slug, waiting, "study skipped: trial backlog at the cap");
            continue;
        }
        if super::permanent_count(pool, &area.slug).await? < STUDY_MIN_PERMANENT {
            due.push((area.slug, "few_permanent"));
        } else if last.is_none_or(|t| now - t >= Duration::days(STUDY_MAX_AGE_DAYS)) {
            due.push((area.slug, "stale"));
        }
    }
    Ok(due)
}

/// `study::enqueue_study` for each due area; returns how many were queued.
pub async fn tick(pool: &SqlitePool, now: DateTime<Utc>) -> sqlx::Result<usize> {
    let mut queued = 0;
    for (slug, reason) in due_for_study(pool, now).await? {
        if super::study::enqueue_study(pool, &slug, reason).await? {
            queued += 1;
        }
    }
    Ok(queued)
}

#[cfg(test)]
mod tests;
