//! What the router hears when a run's terminal write wins.

use std::sync::Arc;

use sqlx::SqlitePool;

use crate::models::route_advice::{Outcome, Router, report_detached};

/// `outcome` is what the run's own end says (`route_advice::outcome_at_run_end`). A run it says
/// nothing about, and no job gate will judge, is left to what devtime's marks verified; one or the
/// other, never both.
pub(super) fn at_run_end(
    pool: &SqlitePool,
    router: &Arc<Router>,
    decision_id: &str,
    outcome: Option<Outcome>,
    job_gate_will_judge: bool,
    session_id: &str,
) {
    match outcome {
        Some(outcome) => report_detached(Arc::clone(router), decision_id.to_owned(), outcome),
        None if !job_gate_will_judge => {
            if let Some(report) = crate::state::DEVTIME_RUN_END.get() {
                report(
                    pool.clone(),
                    Arc::clone(router),
                    session_id.to_owned(),
                    decision_id.to_owned(),
                );
            }
        }
        None => {}
    }
}
