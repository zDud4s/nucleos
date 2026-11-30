//! Real use of an area's trial rows: the expiry the consolidate sweep applies to them (spec R7.7, D5).
//!
//! An area row is never judged by the project green-rate thresholds: the exam credits it, and this
//! sweep only withdraws rows that never got examined or never proved themselves in time.

use chrono::{DateTime, Utc};
use sqlx::SqlitePool;

use super::{EXAM_WAIT_MAX_DAYS, in_flight};
use crate::knowledge::{TRIAL_IDLE_RUNS, TRIAL_MAX_DAYS, expire_trial};

/// Runs of the area's agents (any project, any team) created after `since`. Exam runs write neither
/// a `team_items` nor a `run_loadout` row, so they never count.
pub async fn area_runs_since(pool: &SqlitePool, area: &str, since: &str) -> sqlx::Result<i64> {
    sqlx::query_scalar(
        "SELECT COUNT(DISTINCT r.id) FROM runs r
          WHERE r.created_at > ?
            AND (r.id IN (SELECT ti.run_id FROM team_items ti
                            JOIN agents a ON a.id = ti.agent_id
                           WHERE a.area = ? AND ti.run_id IS NOT NULL)
                 OR r.id IN (SELECT l.run_id FROM run_loadout l
                               JOIN agents a ON a.id = l.agent_id
                              WHERE a.area = ?))",
    )
    .bind(since)
    .bind(area)
    .bind(area)
    .fetch_one(pool)
    .await
}

/// Withdraws overdue area trial rows, across every area, and returns how many it expired. Per row, in
/// order: an in-flight row never shown in `TRIAL_IDLE_RUNS` area runs; an in-flight row older than
/// `TRIAL_MAX_DAYS`; a waiting row older than `EXAM_WAIT_MAX_DAYS`. Age counts from `trial_started_at`.
pub async fn expire_area_trials(pool: &SqlitePool, now: DateTime<Utc>) -> sqlx::Result<usize> {
    let now_text = now.to_rfc3339();
    let mut expired = 0;
    for area in crate::area::list_areas(pool).await? {
        let flying = in_flight(pool, &area.slug).await?;
        let trials: Vec<(i64, i64, Option<String>)> = sqlx::query_as(
            "SELECT id, shown_count, trial_started_at FROM knowledge
              WHERE scope_kind = 'area' AND scope_id = ? AND status = 'active' AND trial = 1
              ORDER BY id",
        )
        .bind(&area.slug)
        .fetch_all(pool)
        .await?;
        for (id, shown, started) in trials {
            let started_at = started
                .as_deref()
                .and_then(|text| DateTime::parse_from_rfc3339(text).ok())
                .map(|at| at.with_timezone(&Utc));
            let age_days = started_at.map(|at| (now - at).num_days());
            let note = if flying.contains(&id) {
                if shown == 0 && started.is_some() && {
                    let runs = area_runs_since(pool, &area.slug, started.as_deref().unwrap_or_default()).await?;
                    runs >= TRIAL_IDLE_RUNS
                } {
                    Some("trial: never shown in 100 area runs")
                } else if age_days.is_some_and(|days| days >= TRIAL_MAX_DAYS) {
                    Some("trial: max age reached")
                } else {
                    None
                }
            } else if age_days.is_some_and(|days| days >= EXAM_WAIT_MAX_DAYS) {
                Some("trial: waited 180 days for an exam")
            } else {
                None
            };
            if let Some(note) = note
                && expire_trial(pool, id, &now_text, note).await?
            {
                expired += 1;
            }
        }
    }
    Ok(expired)
}
