//! Team runs as a source of learning: a run that ends (or whose refusal lands late) leaves one
//! `team_run_ended` row in the distiller's queue, keyed by `team_run_id`. Team rows carry
//! `project_id = ''` because a department works on no repository.

use sqlx::SqlitePool;

use super::Cause;

/// Writes one `team_run_ended` row (project_id '', team_run_id set). Ok(true) when inserted; Ok(false) when the run
/// does not exist, already has a row, or no agent of it belongs to an area (nothing could ever come of it).
pub async fn enqueue_team_end(pool: &SqlitePool, team_run_id: &str) -> sqlx::Result<bool> {
    let done = sqlx::query(
        "INSERT OR IGNORE INTO distill_queue (cause, project_id, team_run_id, status, attempts, created_at)
         SELECT ?, '', r.id, 'pending', 0, ?
           FROM team_runs r
          WHERE r.id = ?
            AND EXISTS (SELECT 1 FROM team_items i JOIN agents a ON a.id = i.agent_id
                         WHERE i.team_run_id = r.id AND a.area IS NOT NULL)",
    )
    .bind(Cause::TeamRunEnded.as_str())
    .bind(chrono::Utc::now().to_rfc3339())
    .bind(team_run_id)
    .execute(pool)
    .await?;
    Ok(done.rows_affected() == 1)
}

/// A refusal that lands AFTER the run ended: a row keyed by (team_run_id, request_id = proposal_id) so the unique index
/// admits it next to the run's own row. Ok(false) while the run is still live (finish will enqueue it) or unknown.
pub async fn enqueue_team_refusal(pool: &SqlitePool, proposal_id: i64) -> sqlx::Result<bool> {
    let run: Option<(String, String)> = sqlx::query_as(
        "SELECT r.id, r.state FROM team_actions a JOIN team_runs r ON r.id = a.team_run_id
          WHERE a.proposal_id = ? LIMIT 1",
    )
    .bind(proposal_id)
    .fetch_optional(pool)
    .await?;
    let Some((team_run_id, state)) = run else {
        return Ok(false);
    };
    if !crate::team::TERMINAL_STATES.contains(&state.as_str()) {
        return Ok(false);
    }
    let done = sqlx::query(
        "INSERT OR IGNORE INTO distill_queue
             (cause, project_id, team_run_id, request_id, status, attempts, created_at)
         SELECT ?, '', r.id, ?, 'pending', 0, ?
           FROM team_runs r
          WHERE r.id = ?
            AND EXISTS (SELECT 1 FROM team_items i JOIN agents a ON a.id = i.agent_id
                         WHERE i.team_run_id = r.id AND a.area IS NOT NULL)",
    )
    .bind(Cause::TeamRunEnded.as_str())
    .bind(proposal_id)
    .bind(chrono::Utc::now().to_rfc3339())
    .bind(&team_run_id)
    .execute(pool)
    .await?;
    Ok(done.rows_affected() == 1)
}

#[cfg(test)]
mod tests;
