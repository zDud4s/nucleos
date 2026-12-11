//! The project roster the shell polls: one `ProjectSummary` per autopilot row, with its pending
//! work, shadow-exit readiness, WIP brake and last gate verdict.

use serde::{Deserialize, Serialize};
use sqlx::SqlitePool;

use super::Mode;
use crate::wip::{open_proposals_term, open_shadow_decisions_term};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProjectSummary {
    pub project_id: String,
    pub mode: Mode,
    pub project_root: Option<String>,
    pub pending: i64,
    /// Shadow-exit progress: action classes clearing the bar, out of those exercised so far.
    pub classes_ready: i64,
    pub classes_total: i64,
    /// How many of those ready classes are ones the classifier WITHHELD (`pending_approval`/`deny`).
    /// Separate because a project can look finished while nothing yet proves restraint.
    pub withheld_classes_ready: i64,
    /// Whether the shell should unlock the promote-to-active control. Computed here so the displayed
    /// gate and the enforced rule are the same arithmetic (`shadow.rs`).
    pub promotable: bool,
    /// WIP brake: pending proposals waiting on the human, the effective ceiling (`None` = brake off),
    /// and whether the project is deferring new work because of it.
    pub open_review_items: i64,
    /// Pending proposals: exactly what `open_review_items` counts.
    pub open_proposals: i64,
    /// Unreviewed shadow decisions: evidence for review, not WIP. Reported for screens, but they
    /// never count towards `open_review_items` or `queue_full`.
    pub open_shadow_decisions: i64,
    pub wip_limit: Option<i64>,
    pub queue_full: bool,
    /// The last thing this project's gate said, and when it said it.
    ///
    /// The LAST verdict, not a tally: the roster asks whether the project is broken right now.
    ///
    /// `None` means no verdict yet (no gate command, or no run reached it): neither pass nor
    /// failure (see `0032_run_gate.sql`).
    pub last_gate: Option<String>,
    pub last_gate_at: Option<String>,
    /// The folder's `origin` URL, so another machine can tell it holds the same repository. Not read
    /// by the roster query: `GET /projects` fills it in (`http/projects.rs`). `None` is a folder with
    /// no `origin`, no git, or a read that failed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remote: Option<String>,
}

/// One raw roster row: `(project_id, mode, project_root, pending, open_proposals,
/// open_shadow_decisions, wip_override)`.
type RosterRow = (String, String, Option<String>, i64, i64, i64, Option<i64>);

/// The most recent gate verdict for every project, in one query.
///
/// One grouped read, not one per row: the shell polls the roster every three seconds.
///
/// **Relies on a SQLite-specific behaviour (not standard SQL):** a bare column beside `MAX(...)`
/// is taken from the row that supplied the maximum, so `gate_status` is the newest run's status.
/// On another engine this would need a window function.
///
/// Rows with no verdict are excluded: the last run that DID reach the gate is still the answer.
async fn last_gate_verdicts(
    pool: &SqlitePool,
) -> sqlx::Result<std::collections::HashMap<String, (String, String)>> {
    let rows: Vec<(String, String, String)> = sqlx::query_as(
        "SELECT project_id, gate_status, MAX(completed_at)
         FROM runs
         WHERE project_id IS NOT NULL
           AND gate_status IS NOT NULL
           AND completed_at IS NOT NULL
         GROUP BY project_id",
    )
    .fetch_all(pool)
    .await?;

    Ok(rows
        .into_iter()
        .map(|(project_id, status, at)| (project_id, (status, at)))
        .collect())
}

pub async fn project_roster(pool: &SqlitePool) -> sqlx::Result<Vec<ProjectSummary>> {
    // Every subquery below that also feeds the WIP brake is EXPANDED FROM `wip.rs`, so the roster
    // and the daemon's refusal cannot drift. The macro takes what differs (a bound `?1` there, a
    // correlated `state.project_id` here) as an argument.
    //
    // Selected as two columns and added in Rust, so the total cannot disagree with its parts.
    // The shadow-decisions term is computed ONCE per row in a MATERIALIZED CTE; as a plain
    // subquery SQLite flattens it and evaluates the expensive term twice.
    let projects: Vec<RosterRow> = sqlx::query_as(concat!(
        "WITH s AS MATERIALIZED (
            SELECT state.project_id AS project_id, state.mode AS mode,
                   state.project_root AS project_root,
                   ",
        open_shadow_decisions_term!("state.project_id"),
        " AS open_shadow_decisions,
                   (SELECT COUNT(*)
                    FROM runs
                    WHERE runs.project_id = state.project_id
                      AND runs.status = 'awaiting_approval') AS awaiting,
                   ",
        open_proposals_term!("state.project_id"),
        " AS open_proposals,
                   state.wip_limit AS wip_limit
            FROM autopilot_state AS state)
         SELECT project_id, mode, project_root,
                open_shadow_decisions + awaiting AS pending,
                open_proposals, open_shadow_decisions, wip_limit
         FROM s
         ORDER BY project_id"
    ))
    .fetch_all(pool)
    .await?;

    // One grouped query for every project's readiness (the shell polls every 3s); the WIP ceiling
    // likewise comes from one global read plus the per-row override.
    let readiness = crate::governance::shadow::shadow_readiness(pool).await?;
    let global_wip_limit = crate::wip::global_wip_limit(pool).await?;
    let gates = last_gate_verdicts(pool).await?;

    projects
        .into_iter()
        .map(
            |(
                project_id,
                mode,
                project_root,
                pending,
                open_proposals,
                open_shadow_decisions,
                wip_override,
            )| {
                let mode = Mode::from_db_str(&mode).ok_or_else(|| {
                    sqlx::Error::Protocol(format!("invalid autopilot mode in database: {mode}"))
                })?;
                let (classes_ready, classes_total, withheld_classes_ready) =
                    readiness.get(&project_id).copied().unwrap_or((0, 0, 0));
                let wip_limit = wip_override.or(global_wip_limit);
                let (last_gate, last_gate_at) = match gates.get(&project_id) {
                    Some((status, at)) => (Some(status.clone()), Some(at.clone())),
                    None => (None, None),
                };
                // Proposals only: shadow decisions are reported but do not brake (`wip.rs`).
                let open_review_items = open_proposals;
                Ok(ProjectSummary {
                    project_id,
                    mode,
                    project_root,
                    pending,
                    classes_ready,
                    classes_total,
                    withheld_classes_ready,
                    promotable: crate::governance::shadow::promotable(
                        classes_ready,
                        classes_total,
                        withheld_classes_ready,
                    ),
                    open_review_items,
                    open_proposals,
                    open_shadow_decisions,
                    wip_limit,
                    queue_full: crate::wip::queue_full(open_review_items, wip_limit),
                    last_gate,
                    last_gate_at,
                    remote: None,
                })
            },
        )
        .collect()
}
