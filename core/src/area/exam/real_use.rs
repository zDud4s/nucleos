//! Real use of an area's trial rows: the expiry the consolidate sweep applies to them (spec R7.7, D5).
//!
//! An area row is never judged by the project green-rate thresholds: the exam credits it, and this
//! sweep only withdraws rows that never got examined or never proved themselves in time.

use std::collections::BTreeSet;

use chrono::{DateTime, Utc};
use sqlx::SqlitePool;

use super::{EXAM_WAIT_MAX_DAYS, ExamPromotion, REAL_USE_RECUR, in_flight, lacks_eligible_task};
use crate::knowledge::{TRIAL_IDLE_RUNS, TRIAL_MAX_DAYS, expire_trial, revert};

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

/// Distinct runs of the area's agents that showed `knowledge_id` after it entered trial and carried
/// `signature`: a failed gate whose output fingerprints to it, or, for `refused:<kind>`, an action of
/// that kind the owner rejected. Several equal failures inside one run count once.
pub async fn recurrences(
    pool: &SqlitePool,
    knowledge_id: i64,
    area: &str,
    signature: &str,
) -> sqlx::Result<i64> {
    let started: Option<String> = sqlx::query_scalar(
        "SELECT COALESCE(trial_started_at, created_at) FROM knowledge WHERE id = ?",
    )
    .bind(knowledge_id)
    .fetch_optional(pool)
    .await?
    .flatten();
    let Some(started) = started else {
        return Ok(0);
    };
    let mut runs: BTreeSet<i64> = BTreeSet::new();
    if let Some(kind) = signature.strip_prefix("refused:") {
        let ids: Vec<i64> = sqlx::query_scalar(
            "SELECT DISTINCT ti.run_id FROM team_actions ta
               JOIN team_items ti ON ti.team_run_id = ta.team_run_id AND ti.ordinal = ta.ordinal
               JOIN agents a ON a.id = ti.agent_id
               JOIN run_knowledge rk ON rk.run_id = ti.run_id AND rk.knowledge_id = ? AND rk.shown = 1 AND rk.at > ?
              WHERE a.area = ? AND ta.error = 'rejected' AND ta.kind = ? AND ti.run_id IS NOT NULL",
        )
        .bind(knowledge_id)
        .bind(&started)
        .bind(area)
        .bind(kind)
        .fetch_all(pool)
        .await?;
        runs.extend(ids);
    } else {
        let candidates: Vec<(i64, String)> = sqlx::query_as(
            "SELECT r.id, r.gate_output FROM runs r
               JOIN run_knowledge rk ON rk.run_id = r.id AND rk.knowledge_id = ? AND rk.shown = 1 AND rk.at > ?
              WHERE r.gate_status IN ('failed', 'errored') AND r.gate_output IS NOT NULL
                AND (r.id IN (SELECT ti.run_id FROM team_items ti
                                JOIN agents a ON a.id = ti.agent_id
                               WHERE a.area = ? AND ti.run_id IS NOT NULL)
                     OR r.id IN (SELECT l.run_id FROM run_loadout l
                                   JOIN agents a ON a.id = l.agent_id
                                  WHERE a.area = ?))",
        )
        .bind(knowledge_id)
        .bind(&started)
        .bind(area)
        .bind(area)
        .fetch_all(pool)
        .await?;
        for (id, output) in candidates {
            if crate::knowledge::failure_signature(&output)
                .is_some_and(|found| found.fingerprint == signature)
            {
                runs.insert(id);
            }
        }
        // Team runs have no gate: a failed team item is signed from its stderr and reply instead,
        // the same way the team distiller fingerprints the row's `gate_signature`.
        let team_failures: Vec<i64> = sqlx::query_scalar(
            "SELECT DISTINCT r.id FROM team_items ti
               JOIN runs r ON r.id = ti.run_id
               JOIN agents a ON a.id = ti.agent_id
               JOIN run_knowledge rk ON rk.run_id = r.id AND rk.knowledge_id = ? AND rk.shown = 1 AND rk.at > ?
              WHERE ti.state = 'failed' AND r.status = 'failed' AND a.area = ?",
        )
        .bind(knowledge_id)
        .bind(&started)
        .bind(area)
        .fetch_all(pool)
        .await?;
        for id in team_failures {
            let output = crate::execution::runs::run_output::get(pool, id)
                .await?
                .unwrap_or_default();
            let text = crate::distill::team::failure_text(
                output.stdout.as_deref(),
                output.stderr.as_deref(),
            );
            if crate::knowledge::failure_signature(&text)
                .is_some_and(|found| found.fingerprint == signature)
            {
                runs.insert(id);
            }
        }
    }
    Ok(runs.len() as i64)
}

/// Withdraws the area's rows, trial or permanent, whose target failure kept recurring in runs that
/// showed them (R7.6). A trial row expires; a permanent one is reverted, with the evidence as the note.
/// Real use only ever withdraws: it never writes `trial = 0`, however green the runs are.
pub async fn demote_by_real_use(
    pool: &SqlitePool,
    area: &str,
    now: DateTime<Utc>,
) -> sqlx::Result<usize> {
    let now_text = now.to_rfc3339();
    let rows: Vec<(i64, String, i64)> = sqlx::query_as(
        "SELECT id, gate_signature, trial FROM knowledge
          WHERE scope_kind = 'area' AND scope_id = ? AND status = 'active'
            AND gate_signature IS NOT NULL
          ORDER BY id",
    )
    .bind(area)
    .fetch_all(pool)
    .await?;
    let mut expired = 0;
    for (id, signature, trial) in rows {
        if recurrences(pool, id, area, &signature).await? < REAL_USE_RECUR {
            continue;
        }
        let done = if trial == 1 {
            expire_trial(
                pool,
                id,
                &now_text,
                "trial: target failure kept recurring in runs that showed it",
            )
            .await?
        } else {
            revert(
                pool,
                id,
                "real use: target failure kept recurring in runs that showed it",
            )
            .await?
        };
        if done {
            expired += 1;
        }
    }
    Ok(expired)
}

/// Withdraws overdue area trial rows, across every area, and returns how many it expired. Per row, in
/// order: an in-flight row (one with an eligible probe task) never shown in `TRIAL_IDLE_RUNS` area runs; such a row older than
/// `TRIAL_MAX_DAYS`; a waiting row older than `EXAM_WAIT_MAX_DAYS`. Age counts from `trial_started_at`.
///
/// While the exam is `Suspended` (the owner's effective exam setting is off) the time-based expiry does not run: a row the exam is examining or
/// waiting on keeps its trial slot until verdicts act again. Expiry by real use (the target failure
/// recurring in runs) is not an exam verdict, so it runs either way.
pub async fn expire_area_trials(
    pool: &SqlitePool,
    now: DateTime<Utc>,
    promotion: ExamPromotion,
) -> sqlx::Result<usize> {
    let now_text = now.to_rfc3339();
    let mut expired = 0;
    for area in crate::area::list_areas(pool).await? {
        expired += demote_by_real_use(pool, &area.slug, now).await?;
        if promotion == ExamPromotion::Suspended {
            continue;
        }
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
            // A row with no eligible task is waiting for tasks, not being examined.
            let examined =
                flying.contains(&id) && !lacks_eligible_task(pool, &area.slug, id).await?;
            let note = if examined {
                if shown == 0 && started.is_some() && {
                    let runs =
                        area_runs_since(pool, &area.slug, started.as_deref().unwrap_or_default())
                            .await?;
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
