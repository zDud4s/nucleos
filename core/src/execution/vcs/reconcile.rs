//! Reconciliation and retention cleanup for interrupted or finished requests.

use super::*;

/// Marks every request still `running` at startup as `interrupted` — the daemon died mid-operation,
/// and nothing can say whether git finished. Called once at startup, the same moment
/// `runs::reconcile_orphaned_runs` runs its counterpart pass over `runs`. No auto-retry: a re-run
/// `tag` is not harmless, so the row stays `interrupted` with a reason a human can act on.
pub async fn reconcile_interrupted(pool: &sqlx::SqlitePool) -> sqlx::Result<u64> {
    let finished_at = chrono::Utc::now().to_rfc3339();
    let mut tx = crate::storage::begin_write(pool).await?;
    let reconciled: Vec<(i64, String, Option<i64>)> = sqlx::query_as(
        "UPDATE vcs_requests
            SET status = 'interrupted', finished_at = ?,
                failure_reason = 'daemon restarted mid-operation'
          WHERE status = 'running'
         RETURNING id, project_id, run_id",
    )
    .bind(finished_at)
    .fetch_all(&mut *tx)
    .await?;
    for (id, _, run_id) in &reconciled {
        crate::transition::record(
            &mut *tx,
            queue::VCS_REQUEST,
            id,
            Some("running"),
            "interrupted",
            "startup_recovery",
            *run_id,
        )
        .await?;
    }
    tx.commit().await?;
    for (id, project_id, run_id) in &reconciled {
        let _ = crate::feed::append(
            pool,
            Some(project_id.as_str()),
            "vcs_request_interrupted",
            &format!("vcs request {id} interrupted: daemon restarted mid-operation"),
            *run_id,
            Some(&crate::feed::Subject::Vcs(*id)),
        )
        .await;
    }
    if !reconciled.is_empty() {
        super::tickets::wake_ticket_waiters();
    }
    Ok(reconciled.len() as u64)
}
/// How long a `running` row must have been running before the worker treats an absent executor as
/// gone rather than not yet registered.
pub(super) const STRANDED_GRACE: std::time::Duration = std::time::Duration::from_secs(60);

/// Settles `running` rows no live drain owns (not in the in-flight registry, `started_at` older than
/// `grace`), and returns how many it settled. A `merge` already in the target becomes `succeeded`
/// with that sha, one that has not landed goes back to `queued`, and any other operation becomes
/// `interrupted`. Every update is guarded on `status = 'running' AND started_at = <seen>`, so a row
/// that moved since the read is left alone.
pub async fn reconcile_stranded_running(
    pool: &sqlx::SqlitePool,
    executor: &dyn VcsExecutor,
    grace: std::time::Duration,
) -> sqlx::Result<u64> {
    #[allow(clippy::type_complexity)]
    let rows: Vec<(
        i64,
        String,
        String,
        String,
        String,
        String,
        bool,
        Option<i64>,
        Option<String>,
    )> = sqlx::query_as(
        "SELECT id, op, args, project_id, project_root, started_at, from_resolution, run_id,
                approved_map_blob
           FROM vcs_requests WHERE status = 'running' AND started_at IS NOT NULL",
    )
    .fetch_all(pool)
    .await?;
    let now = chrono::Utc::now();
    let mut settled = 0;
    for (id, op, args, project_id, project_root, started_at, from_resolution, run_id, blob) in rows
    {
        let old_enough = chrono::DateTime::parse_from_rfc3339(&started_at)
            .map(|at| {
                (now - at.with_timezone(&chrono::Utc))
                    .to_std()
                    .is_ok_and(|age| age >= grace)
            })
            .unwrap_or(true);
        if !old_enough || is_in_flight(id, &started_at) {
            continue;
        }
        let parsed = Op::from_stored(&op, &args);
        let landed = match &parsed {
            Ok(op @ Op::Merge { .. }) => {
                let request = ClaimedRequest {
                    id,
                    op: op.clone(),
                    project_id: project_id.clone(),
                    project_root,
                    from_resolution,
                    run_id,
                    approved_map_blob: blob,
                    integration_branch: None,
                };
                Some(executor.landed_sha(&request).await)
            }
            _ => None,
        };
        let finished_at = chrono::Utc::now().to_rfc3339();
        let mut tx = crate::storage::begin_write(pool).await?;
        let (changed, what) = match landed {
            Some(Some(sha)) => {
                let written = sqlx::query(
                    "UPDATE vcs_requests SET status = 'succeeded', result_sha = ?, finished_at = ?
                      WHERE id = ? AND status = 'running' AND started_at = ?",
                )
                .bind(&sha)
                .bind(&finished_at)
                .bind(id)
                .bind(&started_at)
                .execute(&mut *tx)
                .await?;
                crate::transition::record_on(
                    &mut *tx,
                    &written,
                    queue::VCS_REQUEST,
                    id,
                    "running",
                    "succeeded",
                    "executor_gone",
                    run_id,
                )
                .await?;
                (
                    written.rows_affected(),
                    format!("vcs request {id} succeeded: it had already landed at {sha}"),
                )
            }
            Some(None) => {
                let written = sqlx::query(
                    "UPDATE vcs_requests SET status = 'queued', started_at = NULL
                      WHERE id = ? AND status = 'running' AND started_at = ?",
                )
                .bind(id)
                .bind(&started_at)
                .execute(&mut *tx)
                .await?;
                crate::transition::record_on(
                    &mut *tx,
                    &written,
                    queue::VCS_REQUEST,
                    id,
                    "running",
                    "queued",
                    "executor_gone",
                    run_id,
                )
                .await?;
                (
                    written.rows_affected(),
                    format!(
                        "vcs request {id} re-queued: its executor was gone and it had not landed"
                    ),
                )
            }
            None => {
                let written = sqlx::query(
                    "UPDATE vcs_requests SET status = 'interrupted', finished_at = ?,
                            failure_reason = 'its executor was gone before it recorded an outcome'
                      WHERE id = ? AND status = 'running' AND started_at = ?",
                )
                .bind(&finished_at)
                .bind(id)
                .bind(&started_at)
                .execute(&mut *tx)
                .await?;
                crate::transition::record_on(
                    &mut *tx,
                    &written,
                    queue::VCS_REQUEST,
                    id,
                    "running",
                    "interrupted",
                    "executor_gone",
                    run_id,
                )
                .await?;
                (
                    written.rows_affected(),
                    format!("vcs request {id} interrupted: its executor was gone"),
                )
            }
        };
        tx.commit().await?;
        if changed == 1 {
            settled += 1;
            let _ = crate::feed::append(
                pool,
                Some(project_id.as_str()),
                "vcs_request_reconciled",
                &what,
                run_id,
                Some(&crate::feed::Subject::Vcs(id)),
            )
            .await;
        }
    }
    if settled > 0 {
        wake_worker();
        super::tickets::wake_ticket_waiters();
    }
    Ok(settled)
}
/// Cancels every request run `run_id` asked for that has not started, and returns how many.
/// `running` is excluded (an operation in flight finishes), `awaiting_approval` is swept with
/// `queued`, and a row the owner approved (`approved_map_blob` set) is spared. It cannot race the
/// claim: `claim_next` takes the write lock with its first statement, so a row is either already
/// `running` (and filtered out) or still `queued` when this commits.
pub async fn cancel_for_run(pool: &sqlx::SqlitePool, run_id: i64) -> sqlx::Result<u64> {
    let finished_at = chrono::Utc::now().to_rfc3339();
    let mut tx = crate::storage::begin_write(pool).await?;
    // RETURNING only shows the new status, so what each row was is read first, under the same lock.
    let before: std::collections::HashMap<i64, String> =
        sqlx::query_as::<_, (i64, String)>("SELECT id, status FROM vcs_requests WHERE run_id = ?")
            .bind(run_id)
            .fetch_all(&mut *tx)
            .await?
            .into_iter()
            .collect();
    let cancelled: Vec<(i64, String)> = sqlx::query_as(
        "UPDATE vcs_requests
            SET status = 'cancelled', finished_at = ?,
                failure_reason = 'the run that asked for this ended before it started'
          WHERE run_id = ? AND status IN ('queued', 'awaiting_approval')
            AND approved_map_blob IS NULL
         RETURNING id, project_id",
    )
    .bind(finished_at)
    .bind(run_id)
    .fetch_all(&mut *tx)
    .await?;
    for (id, _) in &cancelled {
        crate::transition::record(
            &mut *tx,
            queue::VCS_REQUEST,
            id,
            before.get(id).map(String::as_str),
            "cancelled",
            "run_ended",
            Some(run_id),
        )
        .await?;
    }
    tx.commit().await?;

    for (id, project_id) in &cancelled {
        let _ = crate::feed::append(
            pool,
            Some(project_id.as_str()),
            "vcs_request_cancelled",
            &format!("vcs request {id} cancelled with run {run_id}"),
            Some(run_id),
            Some(&crate::feed::Subject::Vcs(*id)),
        )
        .await;
    }
    if !cancelled.is_empty() {
        super::tickets::wake_ticket_waiters();
    }

    Ok(cancelled.len() as u64)
}
/// Retires every request in this repository whose submitting run is no longer alive — it ended, or
/// its row is gone — and returns how many. Called by `drain_once` before it claims.
/// A request of a live run (including one paused at `awaiting_approval`) is kept; one whose run
/// ended or whose row is gone is reaped, since it would otherwise execute for a run that no longer
/// exists. `running` rows are never touched.
pub async fn reap_requests_of_ended_runs(
    pool: &sqlx::SqlitePool,
    repo_key: &str,
) -> sqlx::Result<u64> {
    let placeholders = vec!["?"; crate::execution::runs::ENDED_RUN_STATUSES.len()].join(", ");
    // `run_id IS NOT NULL` is load-bearing: a NULL joins nothing, so for a request no run owns
    // `NOT EXISTS` is TRUE, and without this line every human's request in the repository would be
    // reaped. `NOT EXISTS (alive)` rather than `EXISTS (ended)` so a `run_id` whose run row is gone
    // is reaped too. `approved_map_blob IS NULL` spares a request the owner approved while it waited.
    let sql = format!(
        "UPDATE vcs_requests
            SET status = 'cancelled', finished_at = ?,
                failure_reason = 'the run that asked for this had already ended when the queue reached it'
          WHERE repo_key = ? AND status IN ('queued', 'awaiting_approval')
            AND approved_map_blob IS NULL
            AND run_id IS NOT NULL
            AND NOT EXISTS (SELECT 1 FROM runs
                             WHERE runs.id = vcs_requests.run_id
                               AND runs.status NOT IN ({placeholders}))
         RETURNING id, project_id, run_id"
    );

    let finished_at = chrono::Utc::now().to_rfc3339();
    // `AssertSqlSafe` because sqlx only trusts `&'static str` and this string is built at runtime.
    // The only interpolation is `placeholders`, `n` question marks from a constant's length; every
    // status is bound below.
    let mut query = sqlx::query_as::<_, (i64, String, Option<i64>)>(sqlx::AssertSqlSafe(sql))
        .bind(finished_at)
        .bind(repo_key.to_string());
    for status in crate::execution::runs::ENDED_RUN_STATUSES {
        query = query.bind(*status);
    }
    let mut tx = crate::storage::begin_write(pool).await?;
    // Only the statuses the UPDATE can reap: a read of every historical request of the repository
    // is a full scan while the write lock is held.
    let before: std::collections::HashMap<i64, String> = sqlx::query_as::<_, (i64, String)>(
        "SELECT id, status FROM vcs_requests
          WHERE repo_key = ? AND status IN ('queued', 'awaiting_approval') AND run_id IS NOT NULL",
    )
    .bind(repo_key)
    .fetch_all(&mut *tx)
    .await?
    .into_iter()
    .collect();
    let reaped = query.fetch_all(&mut *tx).await?;
    for (id, _, run_id) in &reaped {
        crate::transition::record(
            &mut *tx,
            queue::VCS_REQUEST,
            id,
            before.get(id).map(String::as_str),
            "cancelled",
            "run_ended",
            *run_id,
        )
        .await?;
    }
    tx.commit().await?;

    // Best-effort per row, this crate's convention for observational writes: a feed row that cannot
    // be written must not undo the cancellation it is only reporting on.
    for (id, project_id, run_id) in &reaped {
        let _ = crate::feed::append(
            pool,
            Some(project_id.as_str()),
            "vcs_request_cancelled",
            &format!("vcs request {id} cancelled: the run that asked for it had already ended"),
            *run_id,
            Some(&crate::feed::Subject::Vcs(*id)),
        )
        .await;
    }
    if !reaped.is_empty() {
        super::tickets::wake_ticket_waiters();
    }

    // The parked pushes of ended runs too (the SQL above is `queued`/`awaiting_approval` only).
    // Best-effort: this sweep's own count must not fail on a second, independent one.
    let parked = match reap_awaiting_gate_of_ended_runs(pool).await {
        Ok(count) => count,
        Err(error) => {
            tracing::warn!(%error, "vcs: could not close the parked pushes of ended runs");
            0
        }
    };

    Ok(reaped.len() as u64 + parked)
}
/// Closes the `awaiting_gate` requests (every repository) whose submitting run has ended or whose
/// row is gone, and returns how many. [`reap_requests_of_ended_runs`] leaves them alone because
/// it runs per repository before a claim; a parked push of a dead run otherwise waits for a gate
/// nobody needs (live: requests 17 days old). Each close is a CAS followed by `record_on`, so a
/// request released in between records nothing. A request no run owns (a human's) is never touched.
pub async fn reap_awaiting_gate_of_ended_runs(pool: &sqlx::SqlitePool) -> sqlx::Result<u64> {
    let placeholders = vec!["?"; crate::execution::runs::ENDED_RUN_STATUSES.len()].join(", ");
    let select = format!(
        "SELECT id, project_id, run_id FROM vcs_requests
          WHERE status = 'awaiting_gate' AND approved_map_blob IS NULL AND run_id IS NOT NULL
            AND NOT EXISTS (SELECT 1 FROM runs
                             WHERE runs.id = vcs_requests.run_id
                               AND runs.status NOT IN ({placeholders}))"
    );
    // `AssertSqlSafe`: the only interpolation is `n` question marks from a constant's length.
    let mut query = sqlx::query_as::<_, (i64, String, Option<i64>)>(sqlx::AssertSqlSafe(select));
    for status in crate::execution::runs::ENDED_RUN_STATUSES {
        query = query.bind(*status);
    }
    let candidates = query.fetch_all(pool).await?;
    if candidates.is_empty() {
        return Ok(0);
    }

    let finished_at = chrono::Utc::now().to_rfc3339();
    let mut closed = Vec::new();
    let mut tx = crate::storage::begin_write(pool).await?;
    for (id, project_id, run_id) in candidates {
        let written = sqlx::query(
            "UPDATE vcs_requests
                SET status = 'cancelled', finished_at = ?,
                    failure_reason = 'the run that asked for this ended while it waited for the post-land gate'
              WHERE id = ? AND status = 'awaiting_gate'",
        )
        .bind(&finished_at)
        .bind(id)
        .execute(&mut *tx)
        .await?;
        crate::transition::record_on(
            &mut *tx,
            &written,
            queue::VCS_REQUEST,
            id,
            "awaiting_gate",
            "cancelled",
            "run_ended",
            run_id,
        )
        .await?;
        if written.rows_affected() == 1 {
            closed.push((id, project_id, run_id));
        }
    }
    tx.commit().await?;

    for (id, project_id, run_id) in &closed {
        let _ = crate::feed::append(
            pool,
            Some(project_id.as_str()),
            "vcs_request_cancelled",
            &format!("vcs request {id} cancelled: its run ended while it waited for the gate"),
            *run_id,
            Some(&crate::feed::Subject::Vcs(*id)),
        )
        .await;
    }
    if !closed.is_empty() {
        super::tickets::wake_ticket_waiters();
    }
    Ok(closed.len() as u64)
}
/// How long a finished request keeps what git printed.
pub const DEFAULT_OUTPUT_RETENTION_DAYS: i64 = 30;
/// The window, overridable for an operator who wants a different one — the shape
/// `runs::transcript_retention_days` uses, for the reason it gives.
pub fn output_retention_days() -> i64 {
    std::env::var("NUCLEOS_VCS_OUTPUT_RETENTION_DAYS")
        .ok()
        .and_then(|value| value.parse::<i64>().ok())
        .unwrap_or(DEFAULT_OUTPUT_RETENTION_DAYS)
}
/// Empties the output of every finished request past the window, leaving the row. The row must
/// survive: `action_grants.queued_request_id` names a request with no foreign key, and `wait_for`
/// relies on a row never disappearing. The cutoff is RFC 3339 built in Rust, not SQLite's
/// `datetime('now', ...)`, because the two spellings compare as TEXT and sort wrongly within a day.
pub async fn prune_output_tails(
    pool: &sqlx::SqlitePool,
    retain_days: i64,
    now: chrono::DateTime<chrono::Utc>,
) -> sqlx::Result<u64> {
    if retain_days <= 0 {
        // Zero would strip every tail on the machine at the next sweep, which is not a retention
        // policy but a typo with a plausible-looking value. The reading all three existing sweeps
        // make.
        return Ok(0);
    }

    let cutoff = (now - chrono::Duration::days(retain_days)).to_rfc3339();
    // `AssertSqlSafe` because sqlx only trusts `&'static str` and this is built at runtime. The one
    // interpolation is a row of `?` derived from a compile-time constant's length; every status and
    // the cutoff are bound. The same audit `reap_requests_of_ended_runs` writes out above.
    let placeholders = vec!["?"; TERMINAL_STATUSES.len()].join(", ");
    let mut update = sqlx::query(sqlx::AssertSqlSafe(format!(
        "UPDATE vcs_requests
            SET output_tail = NULL
          WHERE status IN ({placeholders})
            AND COALESCE(finished_at, created_at) < ?
            AND output_tail IS NOT NULL"
    )));
    for status in TERMINAL_STATUSES {
        update = update.bind(status);
    }
    // `output_tail IS NOT NULL` above is what makes the count mean something: without it every
    // eligible row is rewritten on every hourly sweep for ever, and the log would report the same
    // number until the end of time instead of the number of tails this pass actually dropped.
    Ok(update.bind(&cutoff).execute(pool).await?.rows_affected())
}
