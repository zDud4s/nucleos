//! Ending the queued and running units of a verification whose asking run can no longer read the
//! result.
//!
//! A run that completes with an unseen ticket opens a `pending` wake: the verdict is later
//! delivered by resuming the run (`execution::runs::verify_wake`), so its queued units are wanted.
//! That only holds while the resume can still happen. A wake whose run is no longer `completed`,
//! has no session, was handed off to a successor, or whose lineage spent its wake cap would be
//! refused on delivery: its units run for nobody, and the wake is resolved `refused` here.
//! (Tests: `verify::runs::tests`, next to the queue helpers they use.)

use sqlx::SqlitePool;

use super::exec::Executor;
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
fn ended_filter_sql(status: &str) -> String {
    let placeholders = vec!["?"; ENDED_RUN_STATUSES.len()].join(", ");
    let live = live_wake_sql();
    format!(
        "WHERE status = '{status}' AND origin = ? AND IFNULL(( \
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
        ended_filter_sql("queued")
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
        ended_filter_sql("queued")
    )
}

/// Cancels, process tree included, every `running` unit the queued rule would end, unless another
/// ticket references it: a shared unit is left to finish. A claim that raced the run's end is
/// caught here on the next pass. Returns the units cancelled.
pub(super) async fn cancel_ended_run_running(executor: &Executor) -> sqlx::Result<Vec<i64>> {
    // Audited: as `probe_sql`; every value is bound.
    let sql = format!(
        "SELECT id FROM verify_runs {} AND NOT EXISTS ( \
           SELECT 1 FROM verify_requests o, json_each(o.plan) j \
           WHERE o.id >= verify_runs.origin_id - 1000 AND o.id <> verify_runs.origin_id \
           AND json_extract(j.value, '$.run_id') = verify_runs.id)",
        ended_filter_sql("running")
    );
    let mut query = sqlx::query_scalar::<_, i64>(sqlx::AssertSqlSafe(sql)).bind(ORIGIN_VERIFY);
    for status in ENDED_RUN_STATUSES {
        query = query.bind(*status);
    }
    let units = query.fetch_all(&executor.pool).await?;
    for id in &units {
        super::cancel::cancel(executor, *id).await?;
    }
    Ok(units)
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::VerifyConfig;
    use crate::verify::runs::{self as runs, Request};
    use crate::verify::store;

    async fn running_unit(executor: &Executor, caller: &str, group: &str) -> i64 {
        let ticket = store::insert_request(
            &executor.pool,
            &store::NewRequest {
                project_id: "p",
                worktree: "/wt",
                kind: "test",
                scope: "scope",
                base: None,
                priority: 2,
                caller,
                note: None,
                unclaimed: &[],
            },
        )
        .await
        .unwrap();
        let unit = runs::enqueue(
            &executor.pool,
            &Request {
                project_id: Some("p".to_owned()),
                worktree: "/wt".to_owned(),
                scope: runs::SCOPE_FULL.to_owned(),
                origin: ORIGIN_VERIFY.to_owned(),
                origin_id: Some(ticket),
                requested_by: "run".to_owned(),
                group_name: Some(group.to_owned()),
                kind: Some("test".to_owned()),
                argv: vec![group.to_owned()],
                fingerprint: Some(group.to_owned()),
                priority: runs::PRIORITY_INTERACTIVE,
                weight: 0,
                timeout_ms: 0,
            },
            0,
        )
        .await
        .unwrap()
        .id;
        sqlx::query("UPDATE verify_runs SET status = 'running' WHERE id = ?")
            .bind(unit)
            .execute(&executor.pool)
            .await
            .unwrap();
        unit
    }

    #[tokio::test]
    async fn a_running_unit_of_an_ended_run_is_cancelled_unless_shared() {
        let root = std::env::temp_dir();
        let executor = Executor::new(
            crate::testdb::fresh_pool().await,
            VerifyConfig::default(),
            Some(root),
        );
        // Run 43912 has no row: it is gone.
        let mine = running_unit(&executor, "run:43912", "a").await;
        let shared = running_unit(&executor, "run:43912", "b").await;
        sqlx::query(
            "INSERT INTO verify_requests (project_id, worktree, kind, scope, priority, caller, \
             plan, created_at) SELECT project_id, worktree, kind, scope, priority, ?, \
             json_array(json_object(?, ?)), created_at FROM verify_requests LIMIT 1",
        )
        .bind("merge:1")
        .bind("run_id")
        .bind(shared)
        .execute(&executor.pool)
        .await
        .unwrap();

        let ended = cancel_ended_run_running(&executor).await.unwrap();

        assert_eq!(ended, vec![mine]);
    }
}
