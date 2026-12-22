//! The tree side of the owner's per-project pause (`governance::project_pause`).
//!
//! While a project is paused its tree jobs hold: the driver, the wrap-up, the watchdog and the other
//! sweeps skip them and mark nothing, so a run the pause cut is never taken for one that died.
//! A run the pause is about to cut is marked first ([`mark_paused_runs`]); after the unpause its
//! node is relaunched under a `pause-<run>` key, continuing the cut session, on a chain that never
//! exhausts and spends neither the died cap nor the once-only restart allowance.

use chrono::Utc;
use sqlx::SqlitePool;

use crate::execution::runs::CreateRunError;
use crate::governance::project_pause::{list_paused, project_paused};
use crate::state::AppState;

use super::decisions;
use super::node_run::NodeRunError;
use super::open::relaunch_node;
use super::relaunch::{BudgetGate, PAUSE_PREFIX, budget_gate, refusal_question, successor_key};
use super::store::TreeJob;

/// The `tree_transitions` row (`key` = the run) that says a project pause cut that run.
const CUT_TRANSITION: &str = "pause_cut";

/// The error text of a relaunch the project's pause held back: a passing condition, never a failure.
pub(super) const HELD: &str = "held: the project is paused";

/// Whether a relaunch error is the pause's hold.
pub(super) fn is_hold(error: &str) -> bool {
    error == HELD
}

/// The error text of a failed launch; a refusal by the pause is [`HELD`].
pub(super) fn launch_error(error: NodeRunError) -> String {
    match error {
        NodeRunError::Create(CreateRunError::Paused) => HELD.to_owned(),
        other => other.to_string(),
    }
}

/// Whether the project's tree must hold. No project holds nothing; an unreadable flag holds.
pub(super) async fn project_held(pool: &SqlitePool, project_id: Option<&str>) -> bool {
    match project_id {
        None => false,
        Some(id) => project_paused(pool, id).await.unwrap_or(true),
    }
}

/// `jobs` without those of a paused project. An unreadable pause list holds them all.
pub(super) async fn unpaused(pool: &SqlitePool, jobs: Vec<TreeJob>) -> Vec<TreeJob> {
    let Ok(paused) = list_paused(pool).await else {
        return Vec::new();
    };
    jobs.into_iter()
        .filter(|job| {
            !job.project_id
                .as_ref()
                .is_some_and(|id| paused.iter().any(|p| &p.project_id == id))
        })
        .collect()
}

/// Marks the node runs among `run_ids` as cut by the pause, so that after the unpause their nodes
/// are relaunched without spending any cap. Call it BEFORE the runs are cut: the sweeps may look
/// at a cut run the moment it ends. A run no node owns is ignored.
pub(crate) async fn mark_paused_runs(pool: &SqlitePool, run_ids: &[i64]) -> sqlx::Result<()> {
    for run_id in run_ids {
        sqlx::query(
            "INSERT OR IGNORE INTO tree_transitions (node_id, transition, key, result, created_at) \
             SELECT node_id, ?, CAST(run_id AS TEXT), NULL, ? FROM ( \
                 SELECT node_id, run_id FROM work_node_runs WHERE run_id = ? \
                 UNION SELECT id, CAST(run_id AS INTEGER) FROM work_nodes WHERE run_id = CAST(? AS TEXT))",
        )
        .bind(CUT_TRANSITION)
        .bind(Utc::now().to_rfc3339())
        .bind(run_id)
        .bind(run_id)
        .execute(pool)
        .await?;
    }
    Ok(())
}

/// Whether a project pause cut `run_id` of `node_id`.
pub(super) async fn cut_by_pause(pool: &SqlitePool, node_id: &str, run_id: &str) -> bool {
    sqlx::query_scalar::<_, i64>(
        "SELECT COUNT(*) FROM tree_transitions WHERE node_id = ? AND transition = ? AND key = ?",
    )
    .bind(node_id)
    .bind(CUT_TRANSITION)
    .bind(run_id)
    .fetch_one(pool)
    .await
    .is_ok_and(|count| count > 0)
}

/// Starts the node again after the pause cut `dead_run`, under `pause-<dead_run>`, continuing the
/// cut session. `Ok(true)` when it acted; a refusal by a pause that came back is a hold, `Ok(false)`.
pub(super) async fn relaunch(
    state: &AppState,
    job_id: &str,
    node_id: &str,
    dead_run: &str,
) -> Result<bool, String> {
    let pool = &state.pool;
    match budget_gate(pool, node_id).await {
        BudgetGate::Open => {}
        BudgetGate::Refused(reason) => {
            let question = refusal_question(node_id, &reason);
            decisions::park_or_ask(pool, job_id, node_id, &question)
                .await
                .map_err(|e| e.to_string())?;
            return Ok(true);
        }
        BudgetGate::Unreadable => return Ok(false),
    }
    let proposed = format!("{PAUSE_PREFIX}{dead_run}");
    let key = successor_key(pool, node_id, dead_run, &proposed)
        .await
        .map_err(|e| e.to_string())?;
    match relaunch_node(state, node_id, dead_run, &key, None).await {
        Ok(_) => Ok(true),
        Err(error) if is_hold(&error) => Ok(false),
        Err(error) => Err(error),
    }
}

#[cfg(test)]
#[path = "pause_tests.rs"]
mod pause_tests;
