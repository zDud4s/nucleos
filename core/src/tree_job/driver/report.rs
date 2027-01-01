//! Node reports as the driver reads them: the report of a node's latest run, closing a node with
//! it, and whether the root is done.

use std::path::Path;

use sqlx::SqlitePool;

use crate::tree_job::open::run_is_live;
use crate::work_nodes::{self, CLOSE_STATUSES, CloseArgs, NodeLimits};

/// The report of a node's latest run.
pub(in crate::tree_job) struct NodeReport {
    pub(super) run_id: Option<String>,
    pub(in crate::tree_job) live: bool,
    /// The result of the `report` transition keyed by the run, when there is one.
    pub(super) result: Option<String>,
}

/// Whether the node has a `done` report, from any of its runs, that still stands: one recorded after
/// the latest `decision-*` launch. The report is keyed by the run that gave it, so a successor run
/// replacing the node's current run hides it from a lookup by the current run alone.
///
/// Conservative on purpose: an owner's answer (a `decision-*` launch) asked for more work, so a
/// report older than it is never final. Writes are ordered by `rowid` of `tree_transitions` (launch
/// and report rows share the table), not by a clock. There is no "last reopen" marker to read, so the
/// latest decision launch is the only boundary.
pub(in crate::tree_job) async fn has_standing_done_report(
    pool: &SqlitePool,
    node_id: &str,
) -> Result<bool, String> {
    sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM tree_transitions \
         WHERE node_id = ? AND transition = 'report' AND result = 'done' \
           AND rowid > COALESCE((SELECT MAX(rowid) FROM tree_transitions \
                                 WHERE node_id = ? AND transition = 'launch' AND key LIKE ?), 0))",
    )
    .bind(node_id)
    .bind(node_id)
    .bind(format!("{}%", crate::tree_job::relaunch::DECISION_PREFIX))
    .fetch_one(pool)
    .await
    .map_err(|e| e.to_string())
}

pub(in crate::tree_job) async fn node_report(
    pool: &SqlitePool,
    node_id: &str,
) -> Result<NodeReport, String> {
    let run: Option<Option<String>> =
        sqlx::query_scalar("SELECT run_id FROM work_nodes WHERE id = ?")
            .bind(node_id)
            .fetch_optional(pool)
            .await
            .map_err(|e| e.to_string())?;
    let Some(run_id) = run.flatten() else {
        return Ok(NodeReport {
            run_id: None,
            live: false,
            result: None,
        });
    };
    let live = run_is_live(pool, &run_id)
        .await
        .map_err(|e| e.to_string())?;
    let mut result: Option<String> = sqlx::query_scalar(
        "SELECT result FROM tree_transitions WHERE node_id = ? AND transition = 'report' AND key = ?",
    )
    .bind(node_id)
    .bind(&run_id)
    .fetch_optional(pool)
    .await
    .map_err(|e| e.to_string())?;
    // A successor run (died-, rescue-, ...) that ended without reporting does not undo a `done`
    // an earlier run of the node already gave.
    if result.is_none() && !live && has_standing_done_report(pool, node_id).await? {
        result = Some("done".to_owned());
    }
    Ok(NodeReport {
        run_id: Some(run_id),
        live,
        result,
    })
}

/// Closes the node with the report its latest run left and the handoff file recorded for it, when it
/// is open, its run is over and both exist. `Ok(false)` when there was nothing to close.
pub(in crate::tree_job) async fn close_with_report(
    pool: &SqlitePool,
    node_id: &str,
) -> Result<bool, String> {
    let node = work_nodes::get(pool, node_id)
        .await
        .map_err(|e| e.to_string())?;
    if node.closed_at.is_some() {
        return Ok(false);
    }
    let Some(report) = (node_report(pool, node_id).await?).result else {
        return Ok(false);
    };
    if node_report(pool, node_id).await?.live || !CLOSE_STATUSES.contains(&report.as_str()) {
        return Ok(false);
    }
    let Some(handoff) = node.handoff_path.filter(|path| Path::new(path).is_file()) else {
        return Ok(false);
    };
    let args = CloseArgs {
        summary: format!("Closed by the tree driver with the node's {report} report."),
        status: report,
        handoff_path: handoff,
    };
    work_nodes::close(pool, node_id, &NodeLimits::default(), &args)
        .await
        .map_err(|e| e.to_string())?;
    Ok(true)
}

/// The root is done when it is closed as `done`, or its run is over and reported `done`.
pub(super) async fn root_is_done(pool: &SqlitePool, root_id: &str) -> Result<bool, String> {
    let node = work_nodes::get(pool, root_id)
        .await
        .map_err(|e| e.to_string())?;
    if node.closed_at.is_some() {
        return Ok(node.status == "done");
    }
    let report = node_report(pool, root_id).await?;
    Ok(!report.live && report.result.as_deref() == Some("done"))
}
