//! Ending the queued units of a verification whose asking run can no longer read the result.
//!
//! A run that completes with an unseen ticket opens a `pending` wake: the verdict is later
//! delivered by resuming the run (`execution::runs::verify_wake`), so its queued units are wanted.
//! That only holds while the resume can still happen. A wake whose run is no longer `completed`,
//! has no session, was handed off to a successor, or whose lineage spent its wake cap would be
//! refused on delivery: its units run for nobody, and the wake is resolved `refused` here.
//! (Tests: `verify::runs::tests`, next to the queue helpers they use.)

use sqlx::SqlitePool;

use super::runs::ORIGIN_VERIFY;
use crate::execution::runs::ENDED_RUN_STATUSES;
use crate::execution::runs::verify_wake::WAKES_PER_LINEAGE;

/// A `pending` wake of ticket `q.id` that a resume can still serve: the same preconditions
/// `resume_for_verify` checks before it writes anything (status, session, successor, lineage cap).
fn live_wake_sql() -> String {
    format!(
        "EXISTS (SELECT 1 FROM verify_wakes w JOIN runs wr ON wr.id = w.run_id \
         WHERE w.ticket_id = q.id AND w.state = 'pending' AND wr.status = 'completed' \
         AND wr.session_id IS NOT NULL AND wr.successor_run_id IS NULL \
         AND (SELECT COUNT(*) FROM verify_wakes d WHERE d.root_run_id = w.root_run_id \
              AND d.state = 'delivered') < {WAKES_PER_LINEAGE})"
    )
}

/// The queued units to end. Shared by the read and the write so they cannot drift. Binds, in order:
/// origin, then each ended status. A completed run counts as ended only once a wake row exists for
/// the ticket (a completed run with none is left to its reader, as before).
///
/// Driven from the queued units, each looking its ticket up by id, so the cost follows the live set
/// and not the ticket history. The scalar subquery is deliberate: SQLite may turn an `EXISTS` into a
/// join and put `verify_requests` on the outer side.
fn ended_filter_sql() -> String {
    let placeholders = vec!["?"; ENDED_RUN_STATUSES.len()].join(", ");
    let live = live_wake_sql();
    format!(
        "WHERE status = 'queued' AND origin = ? AND IFNULL(( \
           SELECT 1 FROM verify_requests q WHERE q.id = verify_runs.origin_id \
           AND q.caller LIKE 'run:%' \
           AND NOT {live} \
           AND NOT EXISTS (SELECT 1 FROM runs r \
                           WHERE r.id = CAST(substr(q.caller, 5) AS INTEGER) \
                           AND r.status NOT IN ({placeholders}) \
                           AND NOT (r.status = 'completed' AND EXISTS ( \
                               SELECT 1 FROM verify_wakes x WHERE x.ticket_id = q.id)))), 0)"
    )
}

/// Whether any unit is to be ended, so the common pass takes no write lock.
pub(super) fn probe_sql() -> String {
    format!(
        "SELECT EXISTS (SELECT 1 FROM verify_runs INDEXED BY verify_runs_queued {})",
        ended_filter_sql()
    )
}

/// Ends them. Binds the finish time first, then what the filter binds.
pub(super) fn update_sql() -> String {
    format!(
        "UPDATE verify_runs INDEXED BY verify_runs_queued SET status = 'errored', finished_at = ?, \
         output_tail = 'orphaned: the run that asked for this verification (run ' || \
         CAST(substr((SELECT caller FROM verify_requests WHERE id = verify_runs.origin_id), 5) \
         AS INTEGER) || ') has ended or no longer exists, so nobody can read the result' \
         {} RETURNING id, origin_id",
        ended_filter_sql()
    )
}

/// Ends every `queued` unit of a ticket asked for by a run that is gone, ended without finishing,
/// or completed and no longer wakeable. Returns `(unit id, ticket id)` of each unit ended.
pub(super) async fn cancel_ended_run_queued(pool: &SqlitePool) -> sqlx::Result<Vec<(i64, i64)>> {
    // Audited: `probe_sql` only interpolates constants and a run of `?` placeholders; every value is
    // bound.
    let mut query =
        sqlx::query_scalar::<_, bool>(sqlx::AssertSqlSafe(probe_sql())).bind(ORIGIN_VERIFY);
    for status in ENDED_RUN_STATUSES {
        query = query.bind(*status);
    }
    if !query.fetch_one(pool).await? {
        return Ok(Vec::new());
    }

    // Audited: as `probe_sql` above.
    let mut tx = crate::storage::begin_write(pool).await?;
    let mut query = sqlx::query_as::<_, (i64, i64)>(sqlx::AssertSqlSafe(update_sql()))
        .bind(chrono::Utc::now().to_rfc3339())
        .bind(ORIGIN_VERIFY);
    for status in ENDED_RUN_STATUSES {
        query = query.bind(*status);
    }
    let ended = query.fetch_all(&mut *tx).await?;
    // The filter only matches `queued` units.
    for (id, _) in &ended {
        let (from, to) = (Some("queued"), "errored");
        crate::transition::record(&mut *tx, "verify_run", id, from, to, "run_ended", None).await?;
    }
    tx.commit().await?;
    // The wake of a ticket whose units were just ended has nothing left to deliver: resolve it, so
    // it stops pinning the run's worktree.
    for (_, ticket) in &ended {
        sqlx::query(
            "UPDATE verify_wakes SET state = 'refused' WHERE ticket_id = ? AND state = 'pending'",
        )
        .bind(ticket)
        .execute(pool)
        .await?;
    }
    Ok(ended)
}
