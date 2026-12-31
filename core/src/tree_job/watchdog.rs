//! Tree-job node watchdog: a running node always has a session, or somebody is asked why not.
//!
//! `wrap` relaunches a node whose run died and `root` retries a root whose start failed; neither
//! sees a branch node whose launch never produced a run, or a run that says live but has not moved
//! for hours. This module covers both and counts the relaunches that fail:
//!
//! - an orphan (a running branch node or leaf with no run) is started again from its stored launch
//!   (a leaf only once it is [`ORPHAN_GRACE_SECS`] old; a leaf that keeps failing fails, as it has
//!   no branch to park);
//! - a live run whose lease (its last sign of life) is older than [`lease_ttl`] (`autonomy.lease_ttl_minutes`
//!   of `speed.yaml`, default [`LEASE_TTL_SECS`]) is ended as
//!   `interrupted`, so `wrap` starts the node again under its own `watchdog-` chain (a hang spends
//!   nothing of the `died-` cap). The lease is renewed by `heartbeat`;
//! - a relaunch that fails (here or in `wrap`) sets a backoff (60 s, doubling, at most 30 min) during
//!   which the node is left alone, and the failure that ends the ladder's retries
//!   (`ladder::Kind::WatchdogFailure`) parks the branch with an owner decision
//!   (`decisions::park_or_ask`). Its answer is a fresh allowance.

use chrono::{DateTime, Duration, Utc};
use serde_json::Value;
use sqlx::SqlitePool;

use crate::execution::runs::finalize_termination;
use crate::state::AppState;

use super::decisions;
use super::engine::branch_node_may_close;
use super::ladder::{self, AutonomyLimits, Kind, Spent, Step};
use super::model::JOB_TERMINAL_STATE;
use super::open::{
    DIED_PREFIX, ORPHAN_DEAD_PREFIX, RESUME_PREFIX, latest_launch, relaunch_node, run_is_live,
    successor_key,
};
use super::relaunch::{BudgetGate, budget_gate, refusal_question};
use super::store;

/// A live run with no sign of life for this long has lost its session. Safe to keep short because
/// the lease is renewed from the run's own events and every hook call (`heartbeat`).
/// Configurable as `autonomy.lease_ttl_minutes` in `speed.yaml` ([`lease_ttl`]); this is the default.
pub(super) const LEASE_TTL_SECS: i64 = 30 * 60;

/// PURE: the lease from the `autonomy.lease_ttl_minutes` of a `speed.yaml`. A missing key, a
/// mistyped or non-positive value, a value too large for a `Duration`, or malformed text gives
/// [`LEASE_TTL_SECS`].
pub(super) fn lease_ttl_from_yaml(text: &str) -> Duration {
    serde_yaml::from_str::<serde_yaml::Value>(text)
        .ok()
        .and_then(|doc| doc.get("autonomy")?.get("lease_ttl_minutes")?.as_i64())
        .filter(|minutes| *minutes > 0)
        .and_then(Duration::try_minutes)
        .unwrap_or_else(|| Duration::seconds(LEASE_TTL_SECS))
}

/// Best effort: the lease of `<root>/.nucleos/workflow/speed.yaml`, else the default.
pub(super) fn lease_ttl(project_root: &str) -> Duration {
    std::fs::read_to_string(std::path::Path::new(project_root).join(".nucleos/workflow/speed.yaml"))
        .map_or_else(
            |_| Duration::seconds(LEASE_TTL_SECS),
            |text| lease_ttl_from_yaml(&text),
        )
}
/// The `tree_transitions` row (`key` = the run) that says the watchdog ended that run.
const ENDED_TRANSITION: &str = "watchdog_end";
const PARKED: &str = "parked";
/// A running leaf with no run is left alone this long after it was created (its launch may be on its way).
const ORPHAN_GRACE_SECS: i64 = 5 * 60;

/// The wait after `failures` failed relaunches in a row.
pub(super) fn backoff(failures: i64) -> Duration {
    let wait = ladder::backoff(Kind::WatchdogFailure, failures - 1);
    Duration::seconds(i64::try_from(wait.as_secs()).unwrap_or(i64::MAX))
}

/// Whether a failed root start recorded in `manifest.extra` (`root::ROOT_START_KEY`) must still wait
/// before its next try. Only an admission refusal waits (the cause, a full disk say, does not go
/// away in a tick); any other failure is retried at once.
pub(super) fn root_start_waits(record: &Value) -> bool {
    // A lane wait is asked again on every sweep: the queue order decides, not a backoff.
    if record["reason"] == super::lanes_admit::WAIT_REASON {
        return false;
    }
    // `wait` is the typed mark `root::note_start` writes; the text is for older records.
    let refused = record["wait"].as_bool() == Some(true)
        || record["error"]
            .as_str()
            .is_some_and(|error| error.contains("not admitted"));
    // A wait does not count as an attempt, so its backoff starts from the first step; busy tries
    // step it by their own count.
    let counted = if record["busy"].as_bool() == Some(true) {
        record["busy_attempts"].as_u64()
    } else {
        record["attempts"].as_u64()
    };
    let attempts = (counted.unwrap_or(0) as i64).max(1);
    let Some(at) = record["at"]
        .as_str()
        .and_then(|at| DateTime::parse_from_rfc3339(at).ok())
    else {
        return false;
    };
    refused && Utc::now() < at.with_timezone(&Utc) + backoff(attempts)
}

/// Marks `node_id` alive now: its lease is renewed.
pub async fn beat(pool: &SqlitePool, node_id: &str) -> Result<(), sqlx::Error> {
    let now = Utc::now().to_rfc3339();
    sqlx::query(
        "INSERT INTO node_watchdog (node_id, beat_at, updated_at) VALUES (?, ?, ?) \
         ON CONFLICT (node_id) DO UPDATE SET beat_at = excluded.beat_at, \
                                             updated_at = excluded.updated_at",
    )
    .bind(node_id)
    .bind(&now)
    .bind(&now)
    .execute(pool)
    .await
    .map(|_| ())
}

/// Whether the watchdog is what ended `run_id` of `node_id`. `wrap` relaunches such a run under its
/// own chain, so a hang does not spend the `DIED` cap of real deaths.
pub(super) async fn ended_by_watchdog(pool: &SqlitePool, node_id: &str, run_id: &str) -> bool {
    sqlx::query_scalar::<_, i64>(
        "SELECT COUNT(*) FROM tree_transitions WHERE node_id = ? AND transition = ? AND key = ?",
    )
    .bind(node_id)
    .bind(ENDED_TRANSITION)
    .bind(run_id)
    .fetch_one(pool)
    .await
    .is_ok_and(|count| count > 0)
}

/// Records that the watchdog ended `run_id`, before the run is ended: `wrap` may look at the dead
/// run the moment it is, and must find the mark by then.
async fn mark_ended(pool: &SqlitePool, node_id: &str, run_id: &str) -> Result<(), String> {
    sqlx::query(
        "INSERT OR IGNORE INTO tree_transitions (node_id, transition, key, result, created_at) \
         VALUES (?, ?, ?, NULL, ?)",
    )
    .bind(node_id)
    .bind(ENDED_TRANSITION)
    .bind(run_id)
    .bind(Utc::now().to_rfc3339())
    .execute(pool)
    .await
    .map(|_| ())
    .map_err(|e| e.to_string())
}

/// The latest sign of life of `node_id`: its renewed lease, a transition it wrote, a change of its
/// row, or the start of its run.
async fn last_beat(pool: &SqlitePool, node_id: &str, run_id: &str) -> Option<DateTime<Utc>> {
    let rows: Vec<(String,)> = sqlx::query_as(
        "SELECT beat_at FROM node_watchdog WHERE node_id = ? AND beat_at IS NOT NULL \
         UNION ALL SELECT created_at FROM tree_transitions WHERE node_id = ? \
         UNION ALL SELECT updated_at FROM work_nodes WHERE id = ? \
         UNION ALL SELECT created_at FROM runs WHERE id = CAST(? AS INTEGER)",
    )
    .bind(node_id)
    .bind(node_id)
    .bind(node_id)
    .bind(run_id)
    .fetch_all(pool)
    .await
    .ok()?;
    rows.iter()
        .filter_map(|(at,)| DateTime::parse_from_rfc3339(at).ok())
        .map(|at| at.with_timezone(&Utc))
        .max()
}

type Record = (i64, Option<String>, Option<String>);

async fn record_of(pool: &SqlitePool, node_id: &str) -> Result<Option<Record>, String> {
    sqlx::query_as("SELECT failures, next_at, decision_id FROM node_watchdog WHERE node_id = ?")
        .bind(node_id)
        .fetch_optional(pool)
        .await
        .map_err(|e| e.to_string())
}

/// Whether `node_id` is inside the backoff of a failed relaunch.
pub(super) async fn backing_off(pool: &SqlitePool, node_id: &str) -> bool {
    let Ok(Some((_, Some(next_at), _))) = record_of(pool, node_id).await else {
        return false;
    };
    DateTime::parse_from_rfc3339(&next_at).is_ok_and(|at| Utc::now() < at.with_timezone(&Utc))
}

/// Forgets the failures of `node_id`: its relaunch worked.
pub(super) async fn record_success(pool: &SqlitePool, node_id: &str) {
    let result =
        sqlx::query("UPDATE node_watchdog SET failures = 0, next_at = NULL, last_error = NULL, decision_id = NULL WHERE node_id = ?")
            .bind(node_id)
            .execute(pool)
            .await;
    if let Err(error) = result {
        tracing::warn!(node = node_id, %error, "watchdog could not clear the failures");
    }
}

/// Drops the failures of a node whose parking decision was answered: a fresh allowance.
async fn reset_if_answered(pool: &SqlitePool, node_id: &str) -> Result<(), String> {
    let Some((_, _, Some(decision_id))) = record_of(pool, node_id).await? else {
        return Ok(());
    };
    let status: Option<String> = sqlx::query_scalar("SELECT status FROM decisions WHERE id = ?")
        .bind(&decision_id)
        .fetch_optional(pool)
        .await
        .map_err(|e| e.to_string())?;
    if status.as_deref() == Some(decisions::STATUS_OPEN) {
        return Ok(());
    }
    if decisions::owner_answered(pool, &decision_id).await? {
        record_success(pool, node_id).await;
    } else {
        // Gone, stale or answered automatically: the failures stay where they were. Only the dead
        // decision is forgotten, so the ladder asks again when it is spent.
        sqlx::query("UPDATE node_watchdog SET decision_id = NULL WHERE node_id = ?")
            .bind(node_id)
            .execute(pool)
            .await
            .map_err(|e| e.to_string())?;
    }
    Ok(())
}

/// Whether `node_id` is a leaf of the job: neither its root nor the top of a branch.
async fn is_leaf(pool: &SqlitePool, job_id: &str, node_id: &str) -> bool {
    let Ok(Some(job)) = store::load(pool, job_id).await else {
        return false;
    };
    job.root_node_id != node_id
        && !job
            .manifest
            .branches
            .values()
            .any(|branch| branch.node_id.as_deref() == Some(node_id))
}

/// Counts one more failed relaunch of `node_id`, sets the backoff, and when the ladder has no retry left parks the
/// branch (or asks on the root) with a decision that carries the last error.
pub(super) async fn record_failure(
    pool: &SqlitePool,
    job_id: &str,
    node_id: &str,
    error: &str,
) -> Result<(), String> {
    let now = Utc::now();
    let failures = record_of(pool, node_id)
        .await?
        .map_or(0, |(failures, _, _)| failures)
        + 1;
    let next_at = (now + backoff(failures)).to_rfc3339();
    sqlx::query(
        "INSERT INTO node_watchdog (node_id, failures, next_at, last_error, updated_at) \
         VALUES (?, ?, ?, ?, ?) \
         ON CONFLICT (node_id) DO UPDATE SET failures = excluded.failures, \
             next_at = excluded.next_at, last_error = excluded.last_error, \
             updated_at = excluded.updated_at",
    )
    .bind(node_id)
    .bind(failures)
    .bind(&next_at)
    .bind(error)
    .bind(now.to_rfc3339())
    .execute(pool)
    .await
    .map_err(|e| e.to_string())?;
    // A permanent spawn error (`os error 206`/`267`) repeats on every try: the branch parks on its
    // first occurrence. `failures` counts the first try, so retries so far are one fewer. A node
    // that cannot spawn has no agent to diagnose it: the diagnose rung is a park.
    let limits = match store::load(pool, job_id).await {
        Ok(Some(job)) => AutonomyLimits::load(&job.manifest.project_root),
        _ => AutonomyLimits::default(),
    };
    let step = limits.next_step(
        Kind::WatchdogFailure,
        Spent {
            retries: failures - 1,
            ..Spent::default()
        },
    );
    if matches!(step, Step::Retry { .. }) && !super::retry::is_permanent_spawn_error(error) {
        return Ok(());
    }
    if is_leaf(pool, job_id, node_id).await {
        // No branch to park: the leaf fails, which frees its slot and tells its parent.
        let reason = format!("{failures} failed relaunches in a row, last error: {error}");
        return fail_leaf(pool, node_id, &reason).await;
    }
    let question = format!(
        "Node {node_id} could not be started again {failures} times in a row (last error: \
         {error}). Fix the cause and answer to try again, or say how the branch should go on."
    );
    // A fresh-context relaunch is the one safe default: nothing is thrown away or merged unverified.
    let evidence = format!("{failures} failed relaunches in a row, last error: {error}");
    let asked = super::auto_default::park_or_ask_with_default(
        pool,
        job_id,
        node_id,
        &question,
        super::auto_default::DefaultAction::RelaunchFreshWithDiagnosis,
        &evidence,
    )
    .await
    .map_err(|e| e.to_string())?;
    if let Some(asked) = asked {
        sqlx::query("UPDATE node_watchdog SET decision_id = ? WHERE node_id = ?")
            .bind(asked.id)
            .bind(node_id)
            .execute(pool)
            .await
            .map_err(|e| e.to_string())?;
    }
    Ok(())
}

/// One pass over the running branch nodes of unfinished jobs. A failure on one node is logged and
/// stops no other. Safe to call again at any time.
pub async fn sweep(state: &AppState) {
    // A park the driver can settle itself (a locked database, a stale base) is answered before
    // the owner would see it; the node it relaunches is then looked at below.
    super::retry::resolve_all_open_parks(state).await;
    adopt_unbound(&state.pool).await;
    let rows: Result<Vec<(String, String)>, _> = sqlx::query_as(
        "SELECT n.id, n.tree_job_id FROM work_nodes n JOIN tree_jobs j ON j.id = n.tree_job_id \
         WHERE n.status = 'running' AND j.state <> ? \
         AND (j.project_id IS NULL OR j.project_id NOT IN (SELECT project_id FROM project_pauses)) \
         ORDER BY n.created_at, n.id",
    )
    .bind(JOB_TERMINAL_STATE)
    .fetch_all(&state.pool)
    .await;
    let rows = match rows {
        Ok(rows) => rows,
        Err(error) => {
            tracing::warn!(%error, "watchdog could not list the running nodes");
            return;
        }
    };
    for (node_id, job_id) in rows {
        if let Err(error) = check_node(state, &node_id, &job_id).await {
            tracing::warn!(node = %node_id, %error, "watchdog failed for the node");
        }
    }
}

async fn check_node(state: &AppState, node_id: &str, job_id: &str) -> Result<(), String> {
    let pool = &state.pool;
    reset_if_answered(pool, node_id).await?;
    let Some(job) = store::load(pool, job_id).await.map_err(|e| e.to_string())? else {
        return Ok(());
    };
    let branch = job
        .manifest
        .branches
        .values()
        .find(|branch| branch.node_id.as_deref() == Some(node_id));
    if job.state == JOB_TERMINAL_STATE {
        return Ok(());
    }
    match branch {
        Some(branch) if branch.state == PARKED || branch_node_may_close(branch) => {
            return Ok(());
        }
        Some(_) => {}
        // The root has the lease too; its start and relaunches stay with `wrap` and
        // `root::retry_failed_starts`, so only a live run is looked at below.
        None if job.root_node_id == node_id => {}
        // A leaf (a node that tops no branch) is looked after here too.
        None => {}
    }
    let waiting: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM decisions WHERE node_id = ? AND status = ?")
            .bind(node_id)
            .bind(decisions::STATUS_OPEN)
            .fetch_one(pool)
            .await
            .map_err(|e| e.to_string())?;
    if waiting > 0 || backing_off(pool, node_id).await {
        return Ok(());
    }
    // Read again: `wrap` or the boot relaunch may have started the node since the list was made.
    let run_id: Option<Option<String>> =
        sqlx::query_scalar("SELECT run_id FROM work_nodes WHERE id = ? AND status = 'running'")
            .bind(node_id)
            .fetch_optional(pool)
            .await
            .map_err(|e| e.to_string())?;
    match run_id {
        None => Ok(()),
        // A root with no run is mid-start: `root_pending` and `wrap` own that.
        Some(None) if job.root_node_id == node_id => Ok(()),
        Some(None) => {
            // A leaf is opened and launched in two steps (`node_open`, then the launch), so one with
            // no run yet may be mid-launch: it is an orphan only once it has waited a while.
            if branch.is_none() && opened_within(pool, node_id, ORPHAN_GRACE_SECS).await {
                return Ok(());
            }
            relaunch_orphan(state, job_id, node_id, branch.is_none()).await
        }
        Some(Some(run_id)) => {
            if !run_is_live(pool, &run_id)
                .await
                .map_err(|e| e.to_string())?
            {
                // `wrap` goes first; what it left standing past the grace is settled here.
                return settle_dead_run(state, &job, node_id, &run_id, branch).await;
            }
            let ttl = lease_ttl(&job.manifest.project_root);
            let expired = last_beat(pool, node_id, &run_id)
                .await
                .and_then(|at| at.checked_add_signed(ttl))
                .is_some_and(|deadline| Utc::now() > deadline);
            if expired && let Ok(number) = run_id.parse::<i64>() {
                mark_ended(pool, node_id, &run_id).await?;
                // Ending it makes it a run that died without a report: `wrap` starts the node again.
                // With no task handle in this process (a run left from before a restart) the
                // termination is a no-op, so the row is closed directly: first writer wins.
                if !finalize_termination(state, number, "interrupted").await {
                    sqlx::query(
                        "UPDATE runs SET status = 'interrupted', completed_at = ? \
                         WHERE id = ? AND status IN ('running', 'awaiting_approval')",
                    )
                    .bind(Utc::now().to_rfc3339())
                    .bind(number)
                    .execute(pool)
                    .await
                    .map_err(|e| e.to_string())?;
                }
            }
            Ok(())
        }
    }
}

/// Starts a running branch node that has no run from its latest stored launch.
async fn relaunch_orphan(
    state: &AppState,
    job_id: &str,
    node_id: &str,
    leaf: bool,
) -> Result<(), String> {
    let pool = &state.pool;
    match budget_gate(pool, node_id).await {
        BudgetGate::Open => {}
        BudgetGate::Refused(reason) => {
            if leaf {
                return fail_leaf(pool, node_id, &reason).await;
            }
            let question = refusal_question(node_id, &reason);
            decisions::park_or_ask(pool, job_id, node_id, &question)
                .await
                .map_err(|e| e.to_string())?;
            return Ok(());
        }
        // An unknown budget starts nothing and parks nothing: the next sweep asks again.
        BudgetGate::Unreadable => return Ok(()),
    }
    let failures = record_of(pool, node_id)
        .await?
        .map_or(0, |(failures, _, _)| failures);
    let outcome = match latest_launch(pool, node_id).await {
        Ok(Some(_)) => relaunch_node(state, node_id, "none", &format!("orphan-{failures}"), None)
            .await
            .map(|_| ()),
        Ok(None) => Err("the node has no run and no launch was stored".to_owned()),
        Err(error) => Err(error.to_string()),
    };
    match outcome {
        Ok(()) => {
            record_success(pool, node_id).await;
            Ok(())
        }
        Err(error) if super::pause::is_hold(&error) => Ok(()),
        Err(error) => record_failure(pool, job_id, node_id, &error).await,
    }
}

/// Whether `node_id` was created less than `secs` ago. A row that cannot be read counts as old.
async fn opened_within(pool: &SqlitePool, node_id: &str, secs: i64) -> bool {
    let created: Option<String> =
        sqlx::query_scalar("SELECT created_at FROM work_nodes WHERE id = ?")
            .bind(node_id)
            .fetch_optional(pool)
            .await
            .ok()
            .flatten();
    created
        .and_then(|at| DateTime::parse_from_rfc3339(&at).ok())
        .is_some_and(|at| Utc::now() < at.with_timezone(&Utc) + Duration::seconds(secs))
}

/// Ends a leaf that cannot be started: there is no branch to park, so the node itself fails with
/// the reason, and the sweep's feed announces it.
async fn fail_leaf(pool: &SqlitePool, node_id: &str, reason: &str) -> Result<(), String> {
    fail_dead(
        pool,
        node_id,
        &format!("Watchdog: the leaf has no run and could not be started: {reason}"),
    )
    .await
}

// ----- a running node whose run ended and that nothing closed -----

/// Extra wait for a top node: `wrap` and the driver own its dead run first, and `wrap`'s longest
/// transient backoff is half an hour.
const TOP_EXTRA_GRACE_SECS: i64 = 30 * 60;

async fn has_launch_key(pool: &sqlx::SqlitePool, node_id: &str, key: &str) -> Result<bool, String> {
    sqlx::query_scalar::<_, i64>(
        "SELECT COUNT(*) FROM tree_transitions WHERE node_id = ? AND transition = 'launch' AND key = ?",
    )
    .bind(node_id)
    .bind(key)
    .fetch_one(pool)
    .await
    .map(|n| n > 0)
    .map_err(|e| e.to_string())
}

/// Acts, once per dead run, on a running node whose `run_id` ended and that nothing closed:
///
/// - a root or branch top with no final report and a stored launch is started again under
///   `orphan-dead-{run}` (the budget gate is honoured);
/// - a branch top with a final report is left alone while its gate is in flight (state "gating",
///   "green", or "building"/"fixing"/"reviewing", or a gate task running here); in those last three
///   states a `done` report with no gate ticket held also starts the gate through the driver's path
///   (`settle_final_report`);
/// - a branch top whose final report nothing consumed (e.g. "red"), or whose relaunch left it dead
///   again, is parked with a question for the owner;
/// - a leaf, or a node with no stored launch, fails and the owner is asked why.
async fn settle_dead_run(
    state: &AppState,
    job: &super::store::TreeJob,
    node_id: &str,
    run_id: &str,
    branch: Option<&super::model::Branch>,
) -> Result<(), String> {
    let pool = &state.pool;
    let top = branch.is_some() || job.root_node_id == node_id;
    let grace = ORPHAN_GRACE_SECS + if top { TOP_EXTRA_GRACE_SECS } else { 0 };
    if Utc::now() < super::wrap::run_ended_at(pool, run_id).await + Duration::seconds(grace) {
        return Ok(());
    }
    let report: Option<String> = sqlx::query_scalar(
        "SELECT result FROM tree_transitions WHERE node_id = ? AND transition = 'report' AND key = ?",
    )
    .bind(node_id)
    .bind(run_id)
    .fetch_optional(pool)
    .await
    .map_err(|e| e.to_string())?;
    let own_final = matches!(report.as_deref(), Some("done" | "blocked" | "failed"));
    // A run the daemon's restart cut, with no final report of its own, is resumed whatever the
    // node's role: an earlier run's standing report says nothing about this one.
    let restart = !own_final
        && super::relaunch::run_status(pool, run_id)
            .await
            .map_err(|e| e.to_string())?
            .as_deref()
            == Some("interrupted")
        // A `died-{run}` link already answered this run's death: the old path owns it.
        && !has_launch_key(pool, node_id, &format!("{DIED_PREFIX}{run_id}")).await?;
    if !top && !restart {
        let why = format!("its run {run_id} ended and the leaf was never closed");
        return end_and_ask(pool, job, node_id, &why, true).await;
    }
    // A run whose final report was already acted on is not asked about again.
    if top && !restart && super::final_report_answer::is_settled(pool, node_id, run_id).await? {
        return Ok(());
    }
    let standing = top && super::driver::has_standing_done_report(pool, node_id).await?;
    if restart {
        // The gate or the merge is in the driver's hands, and a root that reported waits for the
        // landing: the cut run is not what they wait on.
        let driven = match branch {
            Some(branch) => matches!(branch.state.as_str(), "gating" | "green"),
            None => top && standing,
        };
        if driven {
            return Ok(());
        }
    } else if own_final || standing {
        // The root stays running after its report until the driver lands the job.
        let Some(branch) = branch else {
            return Ok(());
        };
        // The report is recorded and the branch is in the gate's hands (queued or running) or
        // waits for its merge: the driver takes it from here, nothing is wrong. A branch still
        // "building"/"fixing"/"reviewing" is where the driver starts the gate itself on a done
        // report (it keeps that state while the gate runs, possibly hours in the broker queue).
        if matches!(branch.state.as_str(), "gating" | "green")
            || super::driver::gate_in_flight(&job.id, &branch.name)
        {
            return Ok(());
        }
        if matches!(branch.state.as_str(), "building" | "fixing" | "reviewing") {
            // With no executor there is no gate to start: the branch is left to the driver.
            if standing && let Some(gate) = super::driver::production_gate(state) {
                return settle_final_report(state, job, node_id, run_id, Some(branch), Some(&gate))
                    .await;
            }
            return Ok(());
        }
        // A run whose own report is `done` is acted on as an answer to the question would act: the
        // question is asked only for a `blocked`/`failed`/missing report or when the move fails.
        if report.as_deref() == Some("done")
            && super::final_report_answer::act_on_done_report(state, &job.id, node_id, Some(run_id))
                .await
        {
            return Ok(());
        }
        let mut why = format!(
            "its run {run_id} {}, and the node was never closed",
            super::final_report_answer::FINAL_REPORT_MARK
        );
        if let Some(note) = super::driver::red_streak::note(branch) {
            why = format!("{why}; {note}");
        }
        return end_and_ask(pool, job, node_id, &why, false).await;
    }
    // What `wrap` deliberately waits out is left to it.
    if branch.is_some_and(|b| super::split_wait::waits_for_children(&job.manifest, &b.name)) {
        return Ok(());
    }
    if super::wrap::quota_resume_at(pool, run_id)
        .await?
        .is_some_and(|resume| Utc::now() < resume)
    {
        return Ok(());
    }
    // A link `wrap` recorded lately (a quota or backoff chain it spaces out) means it is still
    // working on this node: leave the next link to it.
    let newest_link: Option<String> = sqlx::query_scalar(
        "SELECT created_at FROM tree_launches WHERE node_id = ? ORDER BY seq DESC LIMIT 1",
    )
    .bind(node_id)
    .fetch_optional(pool)
    .await
    .map_err(|e| e.to_string())?;
    let hold = Duration::seconds(TOP_EXTRA_GRACE_SECS);
    // A restart cut is not a chain `wrap` spaces out; the successor key below bounds it to one.
    if !restart
        && newest_link
            .and_then(|at| DateTime::parse_from_rfc3339(&at).ok())
            .is_some_and(|at| Utc::now() < at.with_timezone(&Utc) + hold)
    {
        return Ok(());
    }
    if restart {
        // Resumed once: a run that itself began as a restart relaunch and was cut again raises the
        // decision instead of looping.
        let began_as: Option<String> = sqlx::query_scalar(
            "SELECT key FROM tree_transitions WHERE node_id = ? AND transition = 'launch' AND result = ?",
        )
        .bind(node_id)
        .bind(run_id)
        .fetch_optional(pool)
        .await
        .map_err(|e| e.to_string())?;
        // A pause's cut is the owner's doing: it never counts as the restart that already resumed it.
        if began_as.is_some_and(|key| {
            [ORPHAN_DEAD_PREFIX, RESUME_PREFIX, DIED_PREFIX]
                .iter()
                .any(|prefix| key.starts_with(prefix))
        }) && !super::pause::cut_by_pause(pool, node_id, run_id).await
        {
            let why = format!(
                "its run {run_id} was interrupted by a daemon restart again after a restart had already resumed it once"
            );
            return end_and_ask(pool, job, node_id, &why, !top).await;
        }
    }
    let key = successor_key(
        pool,
        node_id,
        run_id,
        &format!("{ORPHAN_DEAD_PREFIX}{run_id}"),
    )
    .await
    .map_err(|e| e.to_string())?;
    let tried: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM tree_transitions WHERE node_id = ? AND transition = 'launch' AND key = ?",
    )
    .bind(node_id)
    .bind(&key)
    .fetch_one(pool)
    .await
    .map_err(|e| e.to_string())?;
    if tried > 0 {
        let why = if restart {
            format!(
                "its run {run_id} was interrupted by a daemon restart and the relaunch did not keep it alive"
            )
        } else {
            format!("its run {run_id} ended and the relaunch did not keep it alive")
        };
        return end_and_ask(pool, job, node_id, &why, !top).await;
    }
    match budget_gate(pool, node_id).await {
        BudgetGate::Open => {}
        BudgetGate::Refused(reason) => {
            let question = refusal_question(node_id, &reason);
            decisions::park_or_ask(pool, &job.id, node_id, &question)
                .await
                .map_err(|e| e.to_string())?;
            return Ok(());
        }
        BudgetGate::Unreadable => return Ok(()),
    }
    if latest_launch(pool, node_id)
        .await
        .map_err(|e| e.to_string())?
        .is_none()
    {
        let why = format!("its run {run_id} ended and no launch was stored to start it again");
        return end_and_ask(pool, job, node_id, &why, true).await;
    }
    match relaunch_node(state, node_id, run_id, &key, None).await {
        Ok(_) => Ok(()),
        Err(error) if super::pause::is_hold(&error) => Ok(()),
        Err(error) => record_failure(pool, &job.id, node_id, &error).await,
    }
}

/// A branch top whose run ended with a final report that the driver has not moved on from. While
/// its gate is queued, running or finished but unrecorded the branch waits on the verify queue (a
/// gate may take over half an hour), so nothing is done. With no gate in flight the gate is started
/// through the driver's path; the owner is asked only when it cannot be.
pub(super) async fn settle_final_report(
    state: &AppState,
    job: &super::store::TreeJob,
    node_id: &str,
    run_id: &str,
    branch: Option<&super::model::Branch>,
    gate: Option<&super::driver::GateFn>,
) -> Result<(), String> {
    if let Some(branch) = branch {
        if super::driver::gate_in_flight(&job.id, &branch.name) {
            return Ok(());
        }
        // A ticket not done is queued or running; a done one holds a verdict the driver has yet to
        // record.
        if !super::slots::held_tickets(&state.pool, branch)
            .await
            .is_empty()
        {
            return Ok(());
        }
        if super::driver::start_gate(state, gate, &job.id, &branch.name) {
            return Ok(());
        }
    }
    let why = format!(
        "its run {run_id} ended with a final report that nothing acted on, and the node was never closed"
    );
    end_and_ask(&state.pool, job, node_id, &why, false).await
}

/// Asks the owner, then (when `fail`) fails the node. A leaf cannot be parked, so the question goes
/// to the nearest ancestor that tops a branch of the job, else the root.
async fn end_and_ask(
    pool: &SqlitePool,
    job: &super::store::TreeJob,
    node_id: &str,
    why: &str,
    fail: bool,
) -> Result<(), String> {
    let tops = |id: &str| {
        id == job.root_node_id
            || job
                .manifest
                .branches
                .values()
                .any(|b| b.node_id.as_deref() == Some(id))
    };
    let mut asked = node_id.to_owned();
    for _ in 0..32 {
        if tops(&asked) {
            break;
        }
        let parent: Option<Option<String>> =
            sqlx::query_scalar("SELECT parent_id FROM work_nodes WHERE id = ?")
                .bind(&asked)
                .fetch_optional(pool)
                .await
                .ok()
                .flatten();
        match parent.flatten() {
            Some(parent) => asked = parent,
            None => {
                asked.clone_from(&job.root_node_id);
                break;
            }
        }
    }
    let question = format!(
        "Node {node_id} was still running but {why}. The watchdog {} it; decide how to continue.",
        if fail { "failed" } else { "left" }
    );
    decisions::park_or_ask(pool, &job.id, &asked, &question)
        .await
        .map_err(|e| e.to_string())?;
    if fail {
        fail_dead(pool, node_id, &format!("Watchdog: {why}")).await?;
    }
    Ok(())
}

async fn fail_dead(pool: &SqlitePool, node_id: &str, summary: &str) -> Result<(), String> {
    let now = Utc::now().to_rfc3339();
    let changed = sqlx::query(
        "UPDATE work_nodes SET status = 'failed', summary = ?, closed_at = ?, updated_at = ? \
         WHERE id = ? AND status = 'running'",
    )
    .bind(summary)
    .bind(&now)
    .bind(&now)
    .bind(node_id)
    .execute(pool)
    .await
    .map_err(|e| e.to_string())?
    .rows_affected();
    if changed == 1 {
        crate::work_nodes::journal_daemon_close(pool, node_id).await;
    }
    Ok(())
}

/// Running nodes bound to no tree job whose run is dead: bound to the job of their root (the sweep
/// then settles them), or failed when their root has no unfinished job.
async fn adopt_unbound(pool: &SqlitePool) {
    let rows: Result<Vec<(String, String, String)>, _> = sqlx::query_as(
        "SELECT id, root_id, run_id FROM work_nodes \
         WHERE status = 'running' AND tree_job_id IS NULL AND run_id IS NOT NULL",
    )
    .fetch_all(pool)
    .await;
    let Ok(rows) = rows else {
        return;
    };
    for (node_id, root_id, run_id) in rows {
        if run_is_live(pool, &run_id).await.unwrap_or(true) {
            continue;
        }
        let ended = super::wrap::run_ended_at(pool, &run_id).await;
        if Utc::now() < ended + Duration::seconds(ORPHAN_GRACE_SECS) {
            continue;
        }
        let job: Option<(String, String)> = sqlx::query_as(
            "SELECT id, state FROM tree_jobs WHERE root_node_id = ? ORDER BY created_at DESC LIMIT 1",
        )
        .bind(&root_id)
        .fetch_optional(pool)
        .await
        .ok()
        .flatten();
        let outcome = match job {
            Some((job_id, job_state)) if job_state != JOB_TERMINAL_STATE => sqlx::query(
                "UPDATE work_nodes SET tree_job_id = ? WHERE id = ? AND status = 'running'",
            )
            .bind(&job_id)
            .bind(&node_id)
            .execute(pool)
            .await
            .map(|_| ())
            .map_err(|e| e.to_string()),
            _ => {
                let why = format!(
                    "Watchdog: run {run_id} ended and the node, bound to no live tree job, was never closed"
                );
                fail_dead(pool, &node_id, &why).await
            }
        };
        if let Err(error) = outcome {
            tracing::warn!(node = %node_id, %error, "watchdog could not settle an unbound node");
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration as StdDuration;

    use super::*;
    use crate::tree_job::model::{Branch, Manifest};
    use crate::tree_job::open::{self, StoredLaunch};
    use crate::tree_job::store::TreeJob;

    const JOB: &str = "wd-job";
    const NODE: &str = "wd-node";
    const OLD: &str = "2026-10-31T00:00:00+00:00";

    async fn state() -> AppState {
        let (state, runner) = crate::execution::runs::testkit::test_state_with_runner(
            Some(StdDuration::from_secs(60)),
            StdDuration::from_secs(600),
        )
        .await;
        runner.canned.lock().unwrap().as_mut().unwrap().session_id = None;
        state
    }

    async fn seed_node(state: &AppState, run_id: Option<i64>) {
        let mut manifest = Manifest::new(JOB, "feat/wd", "Watch the nodes", "C:/nowhere", &[]);
        manifest.state = "open".to_owned();
        let mut branch = Branch::new("branch", &["core/src/**".to_owned()], "core", None);
        branch.state = "building".to_owned();
        branch.node_id = Some(NODE.to_owned());
        manifest.branches.insert(branch.name.clone(), branch);
        store::save(
            &state.pool,
            &TreeJob {
                id: JOB.to_owned(),
                root_node_id: "wd-root".to_owned(),
                project_id: None,
                feature_branch: Some("feat/wd".to_owned()),
                goal: "Watch the nodes".to_owned(),
                state: "open".to_owned(),
                manifest,
                contract: None,
                created_at: OLD.to_owned(),
                updated_at: OLD.to_owned(),
            },
        )
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO work_nodes (id, root_id, depth, kind, title, goal, status, run_id, \
                                     tree_job_id, handoff_path, created_at, updated_at) \
             VALUES (?, 'wd-root', 0, 'orchestrator', 't', 'g', 'running', ?, ?, 'C:/h.md', ?, ?)",
        )
        .bind(NODE)
        .bind(run_id.map(|id| id.to_string()))
        .bind(JOB)
        .bind(OLD)
        .bind(OLD)
        .execute(&state.pool)
        .await
        .unwrap();
    }

    async fn seed_launch(state: &AppState) {
        open::save_launch(
            &state.pool,
            &StoredLaunch {
                node_id: NODE.to_owned(),
                key: "initial".to_owned(),
                prompt: "original prompt".to_owned(),
                project_id: None,
                cwd: None,
                mode: "shadow".to_owned(),
            },
        )
        .await
        .unwrap();
    }

    async fn node_run(state: &AppState) -> Option<String> {
        sqlx::query_scalar("SELECT run_id FROM work_nodes WHERE id = ?")
            .bind(NODE)
            .fetch_one(&state.pool)
            .await
            .unwrap()
    }

    async fn failures(state: &AppState) -> i64 {
        sqlx::query_scalar("SELECT failures FROM node_watchdog WHERE node_id = ?")
            .bind(NODE)
            .fetch_optional(&state.pool)
            .await
            .unwrap()
            .unwrap_or(0)
    }

    /// The failure that ends the ladder's retries: one more than the retries it allows.
    const PARKING_FAILURE: i64 = ladder::retry_cap(Kind::WatchdogFailure) + 1;

    /// Sweeps a node whose relaunch cannot succeed (no launch stored) until the watchdog parks it,
    /// stepping over each backoff.
    async fn fail_until_parked(state: &AppState) {
        for _ in 0..PARKING_FAILURE {
            sweep(state).await;
            past_backoff(state).await;
        }
    }

    async fn past_backoff(state: &AppState) {
        sqlx::query("UPDATE node_watchdog SET next_at = ? WHERE node_id = ?")
            .bind(OLD)
            .bind(NODE)
            .execute(&state.pool)
            .await
            .unwrap();
    }

    async fn branch_state(state: &AppState) -> String {
        store::load(&state.pool, JOB)
            .await
            .unwrap()
            .unwrap()
            .manifest
            .branches["branch"]
            .state
            .clone()
    }

    #[tokio::test]
    async fn a_running_branch_node_with_no_run_is_relaunched_from_its_stored_launch() {
        let state = state().await;
        seed_node(&state, None).await;
        seed_launch(&state).await;

        sweep(&state).await;

        assert!(node_run(&state).await.is_some());
        assert_eq!(failures(&state).await, 0);
    }

    #[tokio::test]
    async fn a_failed_relaunch_is_not_tried_again_before_its_backoff_passes() {
        let state = state().await;
        seed_node(&state, None).await; // no launch stored: the relaunch fails

        sweep(&state).await;
        sweep(&state).await;

        assert_eq!(failures(&state).await, 1);
        assert!(node_run(&state).await.is_none());
    }

    #[tokio::test]
    async fn the_ladders_failed_relaunches_in_a_row_park_the_branch_with_an_open_decision() {
        let state = state().await;
        seed_node(&state, None).await;

        fail_until_parked(&state).await;

        assert_eq!(failures(&state).await, PARKING_FAILURE);
        assert_eq!(branch_state(&state).await, "parked");
        let open: (String, String) = sqlx::query_as(
            "SELECT node_id, question FROM decisions WHERE status = 'open' AND tree_id = ?",
        )
        .bind(JOB)
        .fetch_one(&state.pool)
        .await
        .unwrap();
        assert_eq!(open.0, NODE);
        assert!(open.1.contains("no launch was stored"), "{}", open.1);
    }

    #[tokio::test]
    async fn a_permanent_spawn_error_parks_the_branch_at_the_first_failure() {
        let state = state().await;
        seed_node(&state, None).await;

        record_failure(
            &state.pool,
            JOB,
            NODE,
            "failed to spawn claude: The filename or extension is too long. (os error 206)",
        )
        .await
        .unwrap();

        assert_eq!(failures(&state).await, 1);
        assert_eq!(branch_state(&state).await, "parked");
    }

    #[test]
    fn only_the_two_windows_spawn_errors_are_permanent() {
        use super::super::retry::{is_load_reason, is_permanent_spawn_error};
        assert!(is_permanent_spawn_error("spawn failed (os error 206)"));
        assert!(is_permanent_spawn_error("spawn failed (OS error 267)"));
        assert!(!is_permanent_spawn_error("spawn failed (os error 2)"));
        assert!(is_load_reason("failed to spawn cargo"));
        assert!(!is_load_reason("failed to spawn cargo (os error 206)"));
    }

    #[tokio::test]
    async fn an_answered_decision_gives_the_node_a_fresh_allowance() {
        let state = state().await;
        seed_node(&state, None).await;
        fail_until_parked(&state).await;
        sqlx::query(
            "UPDATE decisions SET status = 'answered', answer = 'retry', origin = 'shell' \
             WHERE node_id = ?",
        )
        .bind(NODE)
        .execute(&state.pool)
        .await
        .unwrap();

        sweep(&state).await;

        assert_eq!(failures(&state).await, 0);
    }

    /// A decision that went stale, was deleted or was answered automatically is not the owner's
    /// answer: the failures stay where they were.
    #[tokio::test]
    async fn a_decision_nobody_answered_by_hand_leaves_the_failures_alone() {
        for update in [
            "UPDATE decisions SET status = 'obsolete' WHERE node_id = ?",
            "UPDATE decisions SET status = 'answered', answer = 'retry', origin = 'auto' \
             WHERE node_id = ?",
            "UPDATE decisions SET status = 'answered', answer = 'retry', origin = 'driver' \
             WHERE node_id = ?",
            "DELETE FROM decisions WHERE node_id = ?",
        ] {
            let state = state().await;
            seed_node(&state, None).await;
            fail_until_parked(&state).await;
            let before = failures(&state).await;
            assert!(before > 0, "{update}");
            sqlx::query(update)
                .bind(NODE)
                .execute(&state.pool)
                .await
                .unwrap();

            sweep(&state).await;

            assert!(failures(&state).await >= before, "{update}");
        }
    }

    #[tokio::test]
    async fn a_live_run_with_an_expired_lease_is_ended_and_a_fresh_one_is_kept() {
        let state = state().await;
        seed_node(&state, Some(51)).await;
        sqlx::query(
            "INSERT INTO runs (id, prompt, status, created_at) VALUES (51, 'p', 'running', ?)",
        )
        .bind(OLD)
        .execute(&state.pool)
        .await
        .unwrap();
        beat(&state.pool, NODE).await.unwrap();

        sweep(&state).await;
        let status = |state: &AppState| {
            let pool = state.pool.clone();
            async move {
                sqlx::query_scalar::<_, String>("SELECT status FROM runs WHERE id = 51")
                    .fetch_one(&pool)
                    .await
                    .unwrap()
            }
        };
        assert_eq!(status(&state).await, "running");

        sqlx::query("UPDATE node_watchdog SET beat_at = ? WHERE node_id = ?")
            .bind(OLD)
            .bind(NODE)
            .execute(&state.pool)
            .await
            .unwrap();
        sweep(&state).await;

        assert_ne!(status(&state).await, "running");
    }

    /// Makes the leaf row the job's root node (the root has no branch either).
    async fn make_leaf_the_root(state: &AppState) {
        sqlx::query("UPDATE tree_jobs SET root_node_id = ? WHERE id = ?")
            .bind(LEAF)
            .bind(JOB)
            .execute(&state.pool)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn a_root_whose_live_run_lost_its_lease_is_ended_too() {
        let state = state().await;
        seed_node(&state, None).await;
        seed_leaf(&state, Some(53), OLD).await;
        make_leaf_the_root(&state).await;
        sqlx::query(
            "INSERT INTO runs (id, prompt, status, created_at) VALUES (53, 'p', 'running', ?)",
        )
        .bind(OLD)
        .execute(&state.pool)
        .await
        .unwrap();
        beat(&state.pool, LEAF).await.unwrap();
        sqlx::query("UPDATE node_watchdog SET beat_at = ? WHERE node_id = ?")
            .bind(OLD)
            .bind(LEAF)
            .execute(&state.pool)
            .await
            .unwrap();

        sweep(&state).await;

        let status: String = sqlx::query_scalar("SELECT status FROM runs WHERE id = 53")
            .fetch_one(&state.pool)
            .await
            .unwrap();
        assert_ne!(status, "running");
    }

    #[tokio::test]
    async fn a_root_with_no_run_is_left_to_its_own_start_retry() {
        let state = state().await;
        seed_node(&state, None).await;
        seed_leaf(&state, None, OLD).await;
        make_leaf_the_root(&state).await;
        save_leaf_launch(&state).await;

        sweep(&state).await;

        assert_eq!(leaf_row(&state).await.1, None);
    }

    #[test]
    fn the_lease_reads_speed_yaml_and_falls_back_to_half_an_hour() {
        let default = Duration::minutes(30);
        assert_eq!(lease_ttl_from_yaml(""), default);
        assert_eq!(lease_ttl_from_yaml("autonomy:\n  other: 1\n"), default);
        assert_eq!(
            lease_ttl_from_yaml("autonomy:\n  lease_ttl_minutes: 5\n"),
            Duration::minutes(5)
        );
        for bad in ["0", "-3", "\"ten\"", "1.5", "9223372036854775807", "[1]"] {
            let text = format!("autonomy:\n  lease_ttl_minutes: {bad}\n");
            assert_eq!(lease_ttl_from_yaml(&text), default, "{bad}");
        }
        assert_eq!(lease_ttl_from_yaml("autonomy: [\n"), default);
        assert_eq!(lease_ttl("Z:/no/such/project"), default);
    }

    #[test]
    fn the_shipped_speed_yaml_gives_half_an_hour() {
        let text = include_str!("../../assets/nucleos-dev/.nucleos/workflow/speed.yaml");
        assert_eq!(lease_ttl_from_yaml(text), Duration::minutes(30));
        assert!(text.contains("lease_ttl_minutes: 30"));
    }

    #[tokio::test]
    async fn a_project_speed_yaml_changes_what_the_sweep_expires() {
        let project = tempfile::tempdir().unwrap();
        let workflow = project.path().join(".nucleos/workflow");
        std::fs::create_dir_all(&workflow).unwrap();
        std::fs::write(
            workflow.join("speed.yaml"),
            "autonomy:\n  lease_ttl_minutes: 120\n",
        )
        .unwrap();
        let state = state().await;
        seed_node(&state, Some(53)).await;
        let mut job = store::load(&state.pool, JOB).await.unwrap().unwrap();
        job.manifest.project_root = project.path().to_string_lossy().into_owned();
        store::update(&state.pool, &job).await.unwrap();
        sqlx::query(
            "INSERT INTO runs (id, prompt, status, created_at) VALUES (53, 'p', 'running', ?)",
        )
        .bind(OLD)
        .execute(&state.pool)
        .await
        .unwrap();
        beat(&state.pool, NODE).await.unwrap();
        let beat_ago = |minutes: i64| (Utc::now() - Duration::minutes(minutes)).to_rfc3339();

        for (minutes, ended) in [(90, false), (150, true)] {
            sqlx::query("UPDATE node_watchdog SET beat_at = ? WHERE node_id = ?")
                .bind(beat_ago(minutes))
                .bind(NODE)
                .execute(&state.pool)
                .await
                .unwrap();
            sweep(&state).await;
            assert_eq!(
                ended_by_watchdog(&state.pool, NODE, "53").await,
                ended,
                "{minutes} minutes with a 120 minute lease"
            );
        }
    }

    /// The lease is half an hour.
    #[tokio::test]
    async fn the_lease_is_half_an_hour_and_the_end_it_causes_is_marked_as_the_watchdogs() {
        assert_eq!(lease_ttl("C:/nowhere"), Duration::minutes(30));
        let state = state().await;
        seed_node(&state, Some(53)).await;
        sqlx::query(
            "INSERT INTO runs (id, prompt, status, created_at) VALUES (53, 'p', 'running', ?)",
        )
        .bind(OLD)
        .execute(&state.pool)
        .await
        .unwrap();
        let beat_ago = |minutes: i64| (Utc::now() - Duration::minutes(minutes)).to_rfc3339();
        beat(&state.pool, NODE).await.unwrap();

        sqlx::query("UPDATE node_watchdog SET beat_at = ? WHERE node_id = ?")
            .bind(beat_ago(29))
            .bind(NODE)
            .execute(&state.pool)
            .await
            .unwrap();
        sweep(&state).await;
        assert!(
            !ended_by_watchdog(&state.pool, NODE, "53").await,
            "29 minutes is alive"
        );

        sqlx::query("UPDATE node_watchdog SET beat_at = ? WHERE node_id = ?")
            .bind(beat_ago(31))
            .bind(NODE)
            .execute(&state.pool)
            .await
            .unwrap();
        sweep(&state).await;
        assert!(
            ended_by_watchdog(&state.pool, NODE, "53").await,
            "31 minutes is not"
        );
        assert!(
            !ended_by_watchdog(&state.pool, NODE, "54").await,
            "only that run"
        );
    }

    const LEAF: &str = "wd-leaf";

    /// A leaf of the job (it tops no branch), `running`, created at `created_at`.
    async fn seed_leaf(state: &AppState, run_id: Option<i64>, created_at: &str) {
        sqlx::query(
            "INSERT INTO work_nodes (id, root_id, parent_id, depth, kind, title, goal, status, run_id, \
                                     tree_job_id, created_at, updated_at) \
             VALUES (?, 'wd-root', NULL, 1, 'leaf', 't', 'g', 'running', ?, ?, ?, ?)",
        )
        .bind(LEAF)
        .bind(run_id.map(|id| id.to_string()))
        .bind(JOB)
        .bind(created_at)
        .bind(created_at)
        .execute(&state.pool)
        .await
        .unwrap();
    }

    async fn leaf_row(state: &AppState) -> (String, Option<String>, Option<String>) {
        sqlx::query_as("SELECT status, run_id, summary FROM work_nodes WHERE id = ?")
            .bind(LEAF)
            .fetch_one(&state.pool)
            .await
            .unwrap()
    }

    async fn save_leaf_launch(state: &AppState) {
        open::save_launch(
            &state.pool,
            &StoredLaunch {
                node_id: LEAF.to_owned(),
                key: "initial".to_owned(),
                prompt: "leaf prompt".to_owned(),
                project_id: None,
                cwd: None,
                mode: "shadow".to_owned(),
            },
        )
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn a_running_leaf_with_no_run_is_relaunched_from_its_stored_launch() {
        let state = state().await;
        seed_node(&state, None).await;
        seed_leaf(&state, None, OLD).await;
        save_leaf_launch(&state).await;

        sweep(&state).await;

        assert!(leaf_row(&state).await.1.is_some());
    }

    #[tokio::test]
    async fn a_leaf_opened_a_moment_ago_is_not_taken_for_an_orphan() {
        let state = state().await;
        seed_node(&state, None).await;
        seed_leaf(&state, None, &Utc::now().to_rfc3339()).await;
        save_leaf_launch(&state).await;

        sweep(&state).await;

        assert!(leaf_row(&state).await.1.is_none());
    }

    #[tokio::test]
    async fn a_leaf_that_cannot_be_relaunched_past_the_ladder_fails_instead_of_parking() {
        let state = state().await;
        seed_node(&state, None).await;
        seed_leaf(&state, None, OLD).await; // no launch stored: the relaunch fails

        // Sweep past the ladder's whole allowance, skipping each backoff.
        for _ in 0..10 {
            sweep(&state).await;
            sqlx::query("UPDATE node_watchdog SET next_at = ? WHERE node_id = ?")
                .bind(OLD)
                .bind(LEAF)
                .execute(&state.pool)
                .await
                .unwrap();
        }

        let (status, _, summary) = leaf_row(&state).await;
        assert_eq!(status, "failed");
        assert!(summary.unwrap().contains("no launch was stored"));
        let decisions: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM decisions WHERE node_id = ?")
            .bind(LEAF)
            .fetch_one(&state.pool)
            .await
            .unwrap();
        assert_eq!(decisions, 0);
    }

    #[tokio::test]
    async fn a_live_leaf_run_with_an_expired_lease_is_ended() {
        let state = state().await;
        seed_node(&state, None).await;
        seed_leaf(&state, Some(52), OLD).await;
        sqlx::query(
            "INSERT INTO runs (id, prompt, status, created_at) VALUES (52, 'p', 'running', ?)",
        )
        .bind(OLD)
        .execute(&state.pool)
        .await
        .unwrap();

        sweep(&state).await;

        let status: String = sqlx::query_scalar("SELECT status FROM runs WHERE id = 52")
            .fetch_one(&state.pool)
            .await
            .unwrap();
        assert_ne!(status, "running");
    }

    /// Seeds a branch node whose run 61 ended long ago, with the branch in `branch_state`, and the
    /// run's `done` report when `report` is set.
    async fn seed_dead_run(state: &AppState, branch_state: &str, report: bool) {
        seed_node(state, Some(61)).await;
        seed_launch(state).await;
        sqlx::query(
            "INSERT INTO runs (id, prompt, status, created_at, completed_at) \
             VALUES (61, 'p', 'completed', ?, ?)",
        )
        .bind(OLD)
        .bind(OLD)
        .execute(&state.pool)
        .await
        .unwrap();
        let mut job = store::load(&state.pool, JOB).await.unwrap().unwrap();
        job.manifest.branches.get_mut("branch").unwrap().state = branch_state.to_owned();
        store::update(&state.pool, &job).await.unwrap();
        if report {
            sqlx::query(
                "INSERT INTO tree_transitions (node_id, transition, key, result, created_at) \
                 VALUES (?, 'report', '61', 'done', ?)",
            )
            .bind(NODE)
            .bind(OLD)
            .execute(&state.pool)
            .await
            .unwrap();
        }
    }

    async fn open_decisions(state: &AppState) -> i64 {
        sqlx::query_scalar("SELECT COUNT(*) FROM decisions WHERE tree_id = ?")
            .bind(JOB)
            .fetch_one(&state.pool)
            .await
            .unwrap()
    }

    /// A verify ticket: queued (one unit, never run) or, with `queued` false, done (empty plan).
    async fn gate_ticket(state: &AppState, queued: bool) -> i64 {
        use crate::verify::{runs, store as verify_store};
        let ticket = verify_store::insert_request(
            &state.pool,
            &verify_store::NewRequest {
                project_id: "p",
                worktree: "wt",
                kind: "test",
                scope: "scope",
                base: None,
                priority: 1,
                caller: "test",
                note: None,
                unclaimed: &[],
            },
        )
        .await
        .unwrap();
        if queued {
            let run = runs::enqueue(
                &state.pool,
                &runs::Request {
                    project_id: None,
                    worktree: "wt".to_owned(),
                    scope: "scope".to_owned(),
                    origin: "test".to_owned(),
                    origin_id: None,
                    requested_by: "test".to_owned(),
                    group_name: Some("core".to_owned()),
                    kind: Some("test".to_owned()),
                    argv: vec!["true".to_owned()],
                    fingerprint: None,
                    priority: 1,
                    weight: 1,
                    timeout_ms: 1000,
                },
                0,
            )
            .await
            .unwrap();
            verify_store::set_plan(
                &state.pool,
                ticket,
                &[verify_store::PlannedUnit {
                    group: Some("core".to_owned()),
                    argv: vec!["true".to_owned()],
                    why: "test".to_owned(),
                    fingerprint: None,
                    cacheable: false,
                    run_id: Some(run.id),
                    cached_from: None,
                    skipped: None,
                }],
            )
            .await
            .unwrap();
        }
        ticket
    }

    /// Settles the seeded branch's final report with the given gate; answers the open decisions.
    async fn settle_with(
        state: &AppState,
        ticket: Option<i64>,
        gate: Option<&crate::tree_job::driver::GateFn>,
    ) -> i64 {
        let mut job = store::load(&state.pool, JOB).await.unwrap().unwrap();
        if let Some(ticket) = ticket {
            job.manifest
                .branches
                .get_mut("branch")
                .unwrap()
                .extra
                .insert(
                    "gate_ticket".to_owned(),
                    serde_json::json!({ "ticket": ticket }),
                );
            store::update(&state.pool, &job).await.unwrap();
        }
        let branch = job.manifest.branches["branch"].clone();
        settle_final_report(state, &job, NODE, "7", Some(&branch), gate)
            .await
            .unwrap();
        sqlx::query_scalar("SELECT COUNT(*) FROM decisions WHERE status = 'open'")
            .fetch_one(&state.pool)
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn a_dead_run_with_a_report_and_the_gate_in_flight_raises_no_decision_and_no_relaunch() {
        for branch_state in ["gating", "green", "building", "fixing", "reviewing"] {
            let state = state().await;
            seed_dead_run(&state, branch_state, true).await;

            sweep(&state).await;

            assert_eq!(open_decisions(&state).await, 0, "{branch_state}");
            assert_eq!(
                node_run(&state).await.as_deref(),
                Some("61"),
                "{branch_state}"
            );
        }
    }

    #[tokio::test]
    async fn a_dead_run_with_a_report_on_a_state_nothing_acts_on_still_raises_a_decision() {
        let state = state().await;
        seed_dead_run(&state, "red", true).await;
        sqlx::query("UPDATE tree_transitions SET result = 'blocked' WHERE node_id = ?")
            .bind(NODE)
            .execute(&state.pool)
            .await
            .unwrap();

        sweep(&state).await;

        assert!(open_decisions(&state).await > 0);
    }

    #[tokio::test]
    async fn a_dead_run_with_no_report_and_no_gate_still_raises_a_decision() {
        let state = state().await;
        seed_dead_run(&state, "building", false).await;
        // No launch left to start it again: the watchdog asks the owner at once.
        sqlx::query("DELETE FROM tree_launches WHERE node_id = ?")
            .bind(NODE)
            .execute(&state.pool)
            .await
            .unwrap();

        sweep(&state).await;

        assert!(open_decisions(&state).await > 0);
    }

    /// A verify ticket: queued (one unit, never run) or, with `queued` false, done (empty plan).
    async fn gate_ticket(state: &AppState, queued: bool) -> i64 {
        use crate::verify::{runs, store as verify_store};
        let ticket = verify_store::insert_request(
            &state.pool,
            &verify_store::NewRequest {
                project_id: "p",
                worktree: "wt",
                kind: "test",
                scope: "scope",
                base: None,
                priority: 1,
                caller: "test",
                note: None,
                unclaimed: &[],
            },
        )
        .await
        .unwrap();
        if queued {
            let run = runs::enqueue(
                &state.pool,
                &runs::Request {
                    project_id: None,
                    worktree: "wt".to_owned(),
                    scope: "scope".to_owned(),
                    origin: "test".to_owned(),
                    origin_id: None,
                    requested_by: "test".to_owned(),
                    group_name: Some("core".to_owned()),
                    kind: Some("test".to_owned()),
                    argv: vec!["true".to_owned()],
                    fingerprint: None,
                    priority: 1,
                    weight: 1,
                    timeout_ms: 1000,
                },
                0,
            )
            .await
            .unwrap();
            verify_store::set_plan(
                &state.pool,
                ticket,
                &[verify_store::PlannedUnit {
                    group: Some("core".to_owned()),
                    argv: vec!["true".to_owned()],
                    why: "test".to_owned(),
                    fingerprint: None,
                    cacheable: false,
                    run_id: Some(run.id),
                    cached_from: None,
                    skipped: None,
                }],
            )
            .await
            .unwrap();
        }
        ticket
    }

    /// A gate may queue for a long time, and a finished one may not be recorded yet: neither is a
    /// report that nothing acted on.
    #[tokio::test]
    async fn a_done_report_with_a_queued_or_unrecorded_gate_ticket_is_not_parked() {
        for queued in [true, false] {
            let state = state().await;
            seed_dead_run(&state, "building", true).await;
            let ticket = gate_ticket(&state, queued).await;
            let mut job = store::load(&state.pool, JOB).await.unwrap().unwrap();
            job.manifest
                .branches
                .get_mut("branch")
                .unwrap()
                .extra
                .insert(
                    "gate_ticket".to_owned(),
                    serde_json::json!({ "ticket": ticket }),
                );
            store::update(&state.pool, &job).await.unwrap();

            sweep(&state).await;

            assert_eq!(open_decisions(&state).await, 0, "queued: {queued}");
            assert_eq!(
                node_run(&state).await.as_deref(),
                Some("61"),
                "queued: {queued}"
            );
        }
    }

    async fn seed_run_row(state: &AppState, id: i64, status: &str) {
        sqlx::query(
            "INSERT INTO runs (id, prompt, status, created_at, completed_at) \
             VALUES (?, 'p', ?, ?, ?)",
        )
        .bind(id)
        .bind(status)
        .bind(OLD)
        .bind(OLD)
        .execute(&state.pool)
        .await
        .unwrap();
    }

    async fn seed_transition(state: &AppState, node: &str, kind: &str, key: &str, result: &str) {
        sqlx::query(
            "INSERT INTO tree_transitions (node_id, transition, key, result, created_at) \
             VALUES (?, ?, ?, ?, ?)",
        )
        .bind(node)
        .bind(kind)
        .bind(key)
        .bind(result)
        .bind(OLD)
        .execute(&state.pool)
        .await
        .unwrap();
    }

    async fn questions(state: &AppState) -> Vec<String> {
        sqlx::query_scalar("SELECT question FROM decisions WHERE tree_id = ?")
            .bind(JOB)
            .fetch_all(&state.pool)
            .await
            .unwrap()
    }

    /// A leaf whose run a restart interrupted resumes on its own, once, with no decision.
    #[tokio::test]
    async fn a_leaf_whose_run_a_restart_interrupted_is_relaunched_without_a_decision() {
        let state = state().await;
        seed_node(&state, None).await;
        seed_leaf(&state, Some(71), OLD).await;
        seed_run_row(&state, 71, "interrupted").await;
        save_leaf_launch(&state).await;

        sweep(&state).await;

        let (status, run, _) = leaf_row(&state).await;
        assert_eq!(status, "running");
        assert!(run.is_some_and(|run| run != "71"), "a new run");
        let launches: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM tree_transitions WHERE node_id = ? AND transition = 'launch' \
             AND key = 'orphan-dead-71'",
        )
        .bind(LEAF)
        .fetch_one(&state.pool)
        .await
        .unwrap();
        assert_eq!(launches, 1);
        assert!(questions(&state).await.is_empty());
    }

    /// An earlier run's `done` report must not make a restart-cut run read as "a final report that
    /// nothing acted on".
    #[tokio::test]
    async fn a_branch_node_cut_by_a_restart_after_an_earlier_report_is_relaunched() {
        let state = state().await;
        seed_dead_run(&state, "fixing", false).await;
        sqlx::query("UPDATE runs SET status = 'interrupted' WHERE id = 61")
            .execute(&state.pool)
            .await
            .unwrap();
        seed_transition(&state, NODE, "report", "60", "done").await;

        sweep(&state).await;

        assert_ne!(node_run(&state).await.as_deref(), Some("61"));
        assert_eq!(open_decisions(&state).await, 0);
    }

    /// The report of the cut run itself still counts: nothing is relaunched over it.
    #[tokio::test]
    async fn a_branch_node_cut_by_a_restart_after_its_own_final_report_still_asks() {
        let state = state().await;
        // "red" is a state nothing acts on: "fixing" would leave the gate to the driver and stay silent.
        seed_dead_run(&state, "red", true).await;
        sqlx::query("UPDATE tree_transitions SET result = 'blocked' WHERE node_id = ?")
            .bind(NODE)
            .execute(&state.pool)
            .await
            .unwrap();
        sqlx::query("UPDATE runs SET status = 'interrupted' WHERE id = 61")
            .execute(&state.pool)
            .await
            .unwrap();

        sweep(&state).await;

        assert_eq!(node_run(&state).await.as_deref(), Some("61"));
        assert!(questions(&state).await[0].contains("final report"));
    }

    /// Resumed once: the relaunched run cut again raises a decision that names the restart.
    #[tokio::test]
    async fn a_run_cut_again_after_a_restart_relaunch_raises_a_restart_decision() {
        let state = state().await;
        seed_node(&state, None).await;
        seed_leaf(&state, Some(72), OLD).await;
        seed_run_row(&state, 72, "interrupted").await;
        save_leaf_launch(&state).await;
        seed_transition(&state, LEAF, "launch", "orphan-dead-71", "72").await;

        sweep(&state).await;

        let questions = questions(&state).await;
        assert_eq!(questions.len(), 1);
        assert!(questions[0].contains("interrupted by a daemon restart again"));
        assert!(!questions[0].contains("final report"));
        assert_eq!(leaf_row(&state).await.0, "failed");
        assert_eq!(leaf_row(&state).await.1.as_deref(), Some("72"));
    }

    /// Nothing is resumed in a finished job.
    #[tokio::test]
    async fn a_restart_cut_leaf_of_a_finished_job_is_not_relaunched() {
        let state = state().await;
        seed_node(&state, None).await;
        seed_leaf(&state, Some(71), OLD).await;
        seed_run_row(&state, 71, "interrupted").await;
        save_leaf_launch(&state).await;
        let mut job = store::load(&state.pool, JOB).await.unwrap().unwrap();
        job.state = JOB_TERMINAL_STATE.to_owned();
        store::update(&state.pool, &job).await.unwrap();

        sweep(&state).await;

        assert_eq!(leaf_row(&state).await.1.as_deref(), Some("71"));
        assert!(questions(&state).await.is_empty());
    }

    /// An open restart decision on the branch top, as the watchdog words it, with no park behind it.
    async fn seed_restart_decision(state: &AppState) -> String {
        sqlx::query(
            "INSERT INTO decisions (id, tree_id, node_id, question, answer, origin, at, status) \
             VALUES ('d-restart', ?, ?, ?, NULL, 'agent', ?, 'open')",
        )
        .bind(JOB)
        .bind(NODE)
        .bind(
            "Node wd-node was still running but its run 61 was interrupted by a daemon restart \
             and the relaunch did not keep it alive. The watchdog left it; decide how to continue.",
        )
        .bind(OLD)
        .execute(&state.pool)
        .await
        .unwrap();
        "d-restart".to_owned()
    }

    async fn seed_cut_branch_node(state: &AppState, branch_state: &str) {
        seed_dead_run(state, "fixing", false).await;
        sqlx::query("UPDATE runs SET status = 'interrupted' WHERE id = 61")
            .execute(&state.pool)
            .await
            .unwrap();
        let mut job = store::load(&state.pool, JOB).await.unwrap().unwrap();
        job.manifest.branches.get_mut("branch").unwrap().state = branch_state.to_owned();
        store::update(&state.pool, &job).await.unwrap();
    }

    /// An answered restart decision starts the node even when no park record names it.
    #[tokio::test]
    async fn answering_a_restart_decision_relaunches_a_node_whose_park_is_gone() {
        let state = state().await;
        seed_cut_branch_node(&state, "fixing").await;
        let id = seed_restart_decision(&state).await;

        let answered =
            crate::tree_job::relaunch::answer_and_relaunch(&state, &id, "resume", "owner")
                .await
                .unwrap();

        assert!(answered.relaunched.is_some(), "{answered:?}");
    }

    /// A branch that ended is not started again by that answer.
    #[tokio::test]
    async fn answering_a_restart_decision_does_not_relaunch_an_ended_branch() {
        let state = state().await;
        seed_cut_branch_node(&state, "merged").await;
        let id = seed_restart_decision(&state).await;

        let answered =
            crate::tree_job::relaunch::answer_and_relaunch(&state, &id, "resume", "owner")
                .await
                .unwrap();

        assert_eq!(answered.relaunched, None);
    }

    /// Nor is a node of a finished job.
    #[tokio::test]
    async fn answering_a_restart_decision_does_not_relaunch_a_finished_job() {
        let state = state().await;
        seed_cut_branch_node(&state, "fixing").await;
        let id = seed_restart_decision(&state).await;
        let mut job = store::load(&state.pool, JOB).await.unwrap().unwrap();
        job.state = JOB_TERMINAL_STATE.to_owned();
        store::update(&state.pool, &job).await.unwrap();

        let answered =
            crate::tree_job::relaunch::answer_and_relaunch(&state, &id, "resume", "owner")
                .await
                .unwrap();

        assert_eq!(answered.relaunched, None);
    }

    #[tokio::test]
    async fn a_done_report_with_a_queued_gate_ticket_is_not_parked() {
        let state = state().await;
        seed_node(&state, Some(7)).await;
        let ticket = gate_ticket(&state, true).await;
        let gate = crate::tree_job::driver::tests::FakeGate::answering(vec![]);

        let open = settle_with(&state, Some(ticket), Some(&gate.gate())).await;

        assert_eq!(open, 0);
        assert_eq!(branch_state(&state).await, "building");
        assert!(gate.calls().is_empty());
    }

    #[tokio::test]
    async fn a_done_report_with_a_finished_but_unrecorded_gate_ticket_is_not_parked() {
        let state = state().await;
        seed_node(&state, Some(7)).await;
        let ticket = gate_ticket(&state, false).await;
        let gate = crate::tree_job::driver::tests::FakeGate::answering(vec![]);

        let open = settle_with(&state, Some(ticket), Some(&gate.gate())).await;

        assert_eq!(open, 0);
        assert_eq!(branch_state(&state).await, "building");
        assert!(gate.calls().is_empty());
    }

    #[tokio::test]
    async fn a_done_report_with_no_gate_in_flight_starts_the_gate_not_a_decision() {
        let state = state().await;
        seed_node(&state, Some(7)).await;
        let gate = crate::tree_job::driver::tests::FakeGate::answering(vec![]);

        let open = settle_with(&state, None, Some(&gate.gate())).await;

        assert_eq!(open, 0);
        crate::tree_job::driver::tests::wait_calls(&gate, 1).await;
        assert_eq!(gate.calls(), vec![(JOB.to_owned(), "branch".to_owned())]);
    }

    #[tokio::test]
    async fn a_done_report_with_no_gate_and_none_to_start_asks_the_owner() {
        let state = state().await;
        seed_node(&state, Some(7)).await;

        let open = settle_with(&state, None, None).await;

        assert_eq!(open, 1);
    }

    #[test]
    fn the_backoff_doubles_from_a_minute_up_to_half_an_hour() {
        assert_eq!(backoff(1), Duration::seconds(60));
        assert_eq!(backoff(2), Duration::seconds(120));
        assert_eq!(backoff(30), Duration::seconds(1800));
    }
}
