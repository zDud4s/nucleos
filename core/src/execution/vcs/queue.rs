//! Queue admission, claiming, completion, and outcomes.

use super::*;

/// Admits a request into the queue and returns its row id. Provenance and the project's declaration
/// decide the initial status: through this ordinary door, `Human`/`Shell` already carry their
/// approval and start `queued`; `Run`/`Job` are autonomous and start `awaiting_approval`. Nothing
/// here writes the transition out of `awaiting_approval`. The repository arrives resolved.
pub async fn submit(
    pool: &sqlx::SqlitePool,
    repo: &ResolvedRepo,
    op: &Op,
    origin: Origin,
) -> sqlx::Result<i64> {
    submit_on(pool, repo, op, origin).await
}
/// `submit`, for an operation kind the project declared in advance. The declaration brings the
/// approval, so the request starts `queued`, yet `Origin` still records who asked (a run stays
/// `Origin::Run`, never rewritten as `Human`).
pub async fn submit_declared(
    pool: &sqlx::SqlitePool,
    repo: &ResolvedRepo,
    op: &Op,
    origin: Origin,
) -> sqlx::Result<i64> {
    admit(pool, repo, op, origin, "queued", false).await
}
/// The request `run_id` already has for exactly `op` that has not ended, if any.
pub async fn unfinished_request_of_run(
    pool: &sqlx::SqlitePool,
    run_id: i64,
    op: &Op,
) -> sqlx::Result<Option<i64>> {
    let rows: Vec<(i64, String)> = sqlx::query_as(
        "SELECT id, status FROM vcs_requests WHERE run_id = ? AND op = ? AND args = ? ORDER BY id",
    )
    .bind(run_id)
    .bind(op.kind())
    .bind(op.to_args())
    .fetch_all(pool)
    .await?;
    Ok(rows
        .into_iter()
        .find(|(_, status)| !TERMINAL_STATUSES.contains(&status.as_str()))
        .map(|(id, _)| id))
}
/// `submit`, against a caller's own executor, so an admission can be part of a larger transaction.
/// Approving a paused run's merge must admit it in the SAME transaction that approves the proposal
/// and resumes the run, or a merge could be queued whose approval then rolls back.
pub async fn submit_on<'e, E>(
    executor: E,
    repo: &ResolvedRepo,
    op: &Op,
    origin: Origin,
) -> sqlx::Result<i64>
where
    E: sqlx::Acquire<'e, Database = sqlx::Sqlite>,
{
    let status = if origin.needs_approval() {
        "awaiting_approval"
    } else {
        "queued"
    };
    admit(executor, repo, op, origin, status, false).await
}
/// `submit`, for the landing that comes OUT of a conflict resolution. The mark is written with the
/// row, not stamped later: the executor verifies a marked source before merging it, and a marked
/// request never spawns a resolution of its own.
pub async fn submit_resolution(
    pool: &sqlx::SqlitePool,
    repo: &ResolvedRepo,
    op: &Op,
    origin: Origin,
) -> sqlx::Result<i64> {
    let status = if origin.needs_approval() {
        "awaiting_approval"
    } else {
        "queued"
    };
    admit(pool, repo, op, origin, status, true).await
}
pub(super) async fn admit<'e, E>(
    executor: E,
    repo: &ResolvedRepo,
    op: &Op,
    origin: Origin,
    status: &str,
    from_resolution: bool,
) -> sqlx::Result<i64>
where
    E: sqlx::Acquire<'e, Database = sqlx::Sqlite>,
{
    if !origin.may_queue(op) {
        return Err(sqlx::Error::Protocol(format!(
            "{} is queued only by the daemon itself; a {} cannot ask for one",
            op.kind(),
            origin.as_str()
        )));
    }
    let created_at = chrono::Utc::now().to_rfc3339();
    // The INSERT and its transition row commit together (a savepoint when the caller holds a
    // transaction already).
    let mut tx = executor.begin().await?;
    let result = sqlx::query(
        "INSERT INTO vcs_requests (op, args, project_id, project_root, repo_key, origin, run_id, status, created_at, from_resolution, automation_rule)
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(op.kind())
    .bind(op.to_args())
    .bind(repo.project_id())
    .bind(repo.root())
    .bind(repo.key())
    .bind(origin.as_str())
    .bind(origin.run_id())
    .bind(status)
    .bind(created_at)
    .bind(i64::from(from_resolution))
    .bind(origin.automation_rule())
    .execute(&mut *tx)
    .await?;
    let id = result.last_insert_rowid();
    crate::transition::record(
        &mut *tx,
        VCS_REQUEST,
        id,
        None,
        status,
        "admit",
        origin.run_id(),
    )
    .await?;
    tx.commit().await?;
    // Fired even when `executor` is an open transaction that has not committed yet: the worker then
    // finds nothing on this pass and the 30s fallback picks the row up, which is late, not lost.
    if status == "queued" {
        wake_worker();
    }
    Ok(id)
}
/// `entity_kind` of every transition row this module family writes.
pub(super) const VCS_REQUEST: &str = "vcs_request";
/// A request the caller now holds: its row is already `running`, so nothing else for the same
/// repository can be claimed until `finish` writes a terminal status.
#[derive(Debug, Clone)]
pub struct ClaimedRequest {
    pub id: i64,
    pub op: Op,
    pub project_id: String,
    pub project_root: String,
    /// Whether a conflict resolver produced the branch this request wants merged. The executor
    /// verifies such a source (two-parent tip, no conflict markers) and no other.
    pub from_resolution: bool,
    /// Which run asked for this, if any — `None` for a human, a shell order, or a job. Carried so the
    /// feed reports the run the operation was performed for, not a re-read of a row that may have moved.
    pub run_id: Option<i64>,
    /// The map blob the owner approved for this request, if any. The executor compares it with
    /// the map in the merge it computes, and anything else makes the row wait again (see
    /// `Outcome::AwaitingOwner`).
    pub approved_map_blob: Option<String>,
    /// What a `BranchDelete` is judged against: the project's integration branch, resolved by
    /// `land::integration_branch` once the request is claimed (for a `Merge` too, where the test-map
    /// guard reads it). `None` for every other operation, and for a delete or merge whose project
    /// has no integration branch that can be resolved. `git branch --delete` would otherwise judge
    /// "merged" against the main checkout's HEAD, which may be parked on a feature branch.
    pub integration_branch: Option<Branch>,
}
/// How a claimed request ended.
#[derive(Debug, Clone)]
pub enum Outcome {
    /// Ran, and did what was asked. `sha` is optional because not every operation names one object
    /// (a `fetch` moves many refs); `result_sha` is NULL for every non-`Succeeded` outcome.
    Succeeded {
        sha: Option<String>,
        output_tail: String,
    },
    /// Ran and produced its result, which could not be published because the target worktree's
    /// uncommitted files are in the way. Terminal and never retried in a loop: a working
    /// copy left dirty over an afternoon would otherwise hold the whole repository's queue. The
    /// computed merge is not kept: no `result_sha` is recorded, and a resubmission recomputes it.
    Blocked { reason: String, output_tail: String },
    /// Ran and failed. A raced publish is this.
    Failed {
        reason: String,
        exit_code: Option<i32>,
        output_tail: String,
    },
    /// Ran, could not complete, and **a person now owns it**. A conflicting merge is this.
    /// Terminal: whatever a person decides arrives as a new request. The git output and the two
    /// commits named are recorded so the conflict can be replayed later, instead of leaving the
    /// integration worktree conflicted (the next operation resets it).
    Escalated {
        reason: String,
        exit_code: Option<i32>,
        output_tail: String,
    },
    /// Computed, and it changes `nucleos.tests.yaml` to content the owner has not approved. Not
    /// terminal: the row waits in `awaiting_owner`, approval requeues it recording `map_blob`, and
    /// the next execution passes only if the merge carries exactly that blob. Nothing is published.
    AwaitingOwner { map_blob: String, reason: String },
    /// A push of the integration branch whose tip the post-land gate has not judged green. **Not
    /// terminal and not claimable**, like `AwaitingOwner`, but the one waited on is the daemon and not
    /// a person: when the gate turns a sha green, `release_awaiting_gate` puts the row back to
    /// `queued` and the push re-resolves the tip and decides afresh. Nothing was pushed (`sha`, the
    /// tip decided on, goes in `output_tail`, never `result_sha`). A red tip
    AwaitingGate { sha: String, reason: String },
    /// Never reached an argv — the row itself was unexecutable, which is a defect in the row and not
    /// a result of the operation. Recorded as `failed`, told apart by the `unexecutable` column
    /// (migration 0208), which `prune_output_tails` does not empty.
    Unexecutable { reason: String },
}
impl Outcome {
    /// The `status` column this outcome writes. `Unexecutable` shares `failed` with `Failed`; what
    /// tells them apart in the row is the `unexecutable` column (migration 0208), not this.
    pub fn status(&self) -> &'static str {
        match self {
            Outcome::Succeeded { .. } => "succeeded",
            Outcome::Blocked { .. } => "blocked",
            Outcome::Escalated { .. } => "escalated",
            Outcome::AwaitingOwner { .. } => "awaiting_owner",
            Outcome::AwaitingGate { .. } => "awaiting_gate",
            Outcome::Failed { .. } | Outcome::Unexecutable { .. } => "failed",
        }
    }
}
/// Takes the oldest claimable request for one repository and marks it `running`, or returns `None`
/// (nothing queued, something already running, or only `awaiting_approval` rows).
///
/// One conditional `UPDATE` whose `NOT EXISTS` picks the winner, never a `SELECT` then an `UPDATE`
/// (that gap is the race). The claim, the parse and the release-on-failure share one transaction so
/// a dropped future rolls back and leaves the row `queued` (cancellation safety). The claim must stay
/// the transaction's FIRST statement: `begin()` is deferred, and a leading read would force a lock
/// upgrade that can fail outright. A loser that exhausts `busy_timeout` returns `Err(SQLITE_BUSY)`,
/// having claimed nothing.
pub async fn claim_next(
    pool: &sqlx::SqlitePool,
    repo_key: &str,
) -> sqlx::Result<Option<ClaimedRequest>> {
    let started_at = chrono::Utc::now().to_rfc3339();
    let mut transaction = pool.begin().await?;
    // The tuple is the `RETURNING` clause's own shape and lives exactly as long as the next few
    // lines, which turn it into `ClaimedRequest`. Naming a struct for it would put the column order
    // in two places and invite them to drift; carrying `run_id` is what pushed it past the lint.
    #[allow(clippy::type_complexity)]
    let claimed: Option<(
        i64,
        String,
        String,
        String,
        String,
        bool,
        Option<i64>,
        Option<String>,
    )> = sqlx::query_as(
        "UPDATE vcs_requests
            SET status = 'running', started_at = ?1
          WHERE id = (
              SELECT id FROM vcs_requests
               WHERE repo_key = ?2 AND status = 'queued'
                 AND project_id NOT IN (SELECT project_id FROM project_pauses)
               ORDER BY id LIMIT 1
          )
            AND NOT EXISTS (
              SELECT 1 FROM vcs_requests WHERE repo_key = ?2 AND status = 'running'
            )
         RETURNING id, op, args, project_id, project_root, from_resolution, run_id,
                   approved_map_blob",
    )
    .bind(started_at)
    .bind(repo_key)
    .fetch_optional(&mut *transaction)
    .await?;

    let Some((id, op, args, project_id, project_root, from_resolution, run_id, approved_map_blob)) =
        claimed
    else {
        // Nothing was changed, so the rollback this drop performs is the same as a commit.
        return Ok(None);
    };
    crate::transition::record(
        &mut *transaction,
        VCS_REQUEST,
        id,
        Some("queued"),
        "running",
        "claim_next",
        run_id,
    )
    .await?;
    // A row whose stored operation will not parse is an error, never `Ok(None)`: `None` means "come
    // back later", and no amount of waiting makes an unexecutable row executable. Left claimed, it
    // would hold this repository's only slot until the next daemon restart.
    match Op::from_stored(&op, &args) {
        Ok(op) => {
            transaction.commit().await?;
            Ok(Some(ClaimedRequest {
                id,
                op,
                project_id,
                project_root,
                from_resolution,
                run_id,
                approved_map_blob,
                integration_branch: None,
            }))
        }
        Err(error) => {
            let reason =
                format!("stored operation for vcs request {id} could not be parsed: {error}");
            // Terminal rather than back to `queued`: re-queueing would hand the same unparseable
            // row out again on the next poll, forever. `Unexecutable` rather than `Failed` because
            // this row never reached an argv, which is what sets the `unexecutable` column.
            let released = match finish(
                &mut *transaction,
                id,
                Outcome::Unexecutable {
                    reason: reason.clone(),
                },
            )
            .await
            {
                Ok(()) => transaction.commit().await,
                Err(error) => Err(error),
            };
            // A lost terminal write is not best-effort bookkeeping (`runs::warn_on_terminal_write_err`
            // makes the same argument), and the caller cannot infer it: it receives the *parse*
            // error and will reasonably read that as "handled, move on". The whole claim rolls back, so
            // the row stays `queued` and the next poll hands out the same row again; the log is the
            // only sign of that loop.
            if let Err(error) = released {
                tracing::warn!(
                    vcs_request_id = id,
                    %error,
                    "could not record an unparseable vcs request as failed; it stays queued and will be claimed again"
                );
            }
            // The parse error is what propagates either way: it names the defect rather than its
            // symptom, and it is the one that stays true whether or not the release was recorded.
            Err(sqlx::Error::Protocol(reason))
        }
    }
}
/// Releases the repository by writing the claimed request's terminal status; columns an outcome does
/// not carry are written NULL. Scoped to `status = 'running'`: a zero-row match is `RowNotFound`, so
/// a late worker cannot overwrite a row a restart reconcile already marked `interrupted`.
pub async fn finish<'e, E: sqlx::Acquire<'e, Database = sqlx::Sqlite>>(
    executor: E,
    id: i64,
    outcome: Outcome,
) -> sqlx::Result<()> {
    let finished_at = chrono::Utc::now().to_rfc3339();
    // Read before the match below consumes the outcome, and from `status()` rather than restated in
    // each arm — see its doc comment for why there is only one place that names a status.
    let status = outcome.status();
    let pending_map_blob = match &outcome {
        Outcome::AwaitingOwner { map_blob, .. } => Some(map_blob.clone()),
        _ => None,
    };
    // Structural, like `status`: read before the match below consumes the outcome. Only
    // `Unexecutable` marks the row (migration 0208); `Failed` and `Escalated` ran something.
    let unexecutable = matches!(&outcome, Outcome::Unexecutable { .. });
    let (result_sha, failure_reason, exit_code, output_tail) = match outcome {
        Outcome::Succeeded { sha, output_tail } => (sha, None, None, Some(output_tail)),
        Outcome::Blocked {
            reason,
            output_tail,
        } => (None, Some(reason), None, Some(output_tail)),
        // Written identically to `Failed`, and only the status differs. That is deliberate: an
        // escalation IS a failure of the operation, and the columns a reader queries — the reason,
        // git's own output, the exit code — are the same ones. What changes is who is expected to
        // act on it, and that belongs in the status.
        Outcome::Failed {
            reason,
            exit_code,
            output_tail,
        }
        | Outcome::Escalated {
            reason,
            exit_code,
            output_tail,
        } => (None, Some(reason), exit_code, Some(output_tail)),
        Outcome::Unexecutable { reason } => (None, Some(reason), None, None),
        // Not terminal: `finished_at` stays NULL below, and no output was produced to keep.
        Outcome::AwaitingOwner { reason, .. } => (None, Some(reason), None, None),
        // The parked sha rides in `output_tail`, see `Outcome::AwaitingGate`. The column is not
        // pruned for a non-terminal row, and `result_sha` stays NULL: nothing was pushed.
        Outcome::AwaitingGate { sha, reason } => (None, Some(reason), None, Some(sha)),
    };
    let mut tx = executor.begin().await?;
    let finished: Option<Option<i64>> = sqlx::query_scalar(
        "UPDATE vcs_requests
            SET status = ?1,
                finished_at = CASE WHEN ?1 IN ('awaiting_owner', 'awaiting_gate') THEN NULL ELSE ?2 END,
                result_sha = ?3, failure_reason = ?4, exit_code = ?5, output_tail = ?6,
                pending_map_blob = COALESCE(?8, pending_map_blob),
                unexecutable = ?9
          WHERE id = ?7 AND status = 'running'
          RETURNING run_id",
    )
    .bind(status)
    .bind(finished_at)
    .bind(result_sha)
    .bind(failure_reason)
    .bind(exit_code)
    .bind(output_tail)
    .bind(id)
    .bind(pending_map_blob)
    .bind(unexecutable)
    .fetch_optional(&mut *tx)
    .await?;
    let Some(run_id) = finished else {
        return Err(sqlx::Error::RowNotFound);
    };
    crate::transition::record(
        &mut *tx,
        VCS_REQUEST,
        id,
        Some("running"),
        status,
        "finish",
        run_id,
    )
    .await?;
    tx.commit().await
}

#[cfg(test)]
mod transition_tests {
    use super::*;
    use crate::transition::{Transition, list_since};

    fn repo() -> ResolvedRepo {
        ResolvedRepo::synthetic("alpha", "C:/repo", "alpha")
    }

    fn merge_op() -> Op {
        Op::Merge {
            source: "feat/x".into(),
            target: "master".into(),
        }
    }

    async fn log(pool: &sqlx::SqlitePool) -> Vec<Transition> {
        list_since(pool, 0, 100).await.unwrap()
    }

    async fn set_status(pool: &sqlx::SqlitePool, id: i64, status: &str) {
        sqlx::query("UPDATE vcs_requests SET status = ? WHERE id = ?")
            .bind(status)
            .bind(id)
            .execute(pool)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn a_paused_projects_request_stays_queued() {
        let pool = crate::testdb::fresh_pool().await;
        let id = submit(&pool, &repo(), &merge_op(), Origin::Run(7))
            .await
            .unwrap();
        set_status(&pool, id, "queued").await;
        crate::governance::project_pause::set_paused(&pool, "alpha", None)
            .await
            .unwrap();
        assert!(claim_next(&pool, "alpha").await.unwrap().is_none());
        let status: String = sqlx::query_scalar("SELECT status FROM vcs_requests WHERE id = ?")
            .bind(id)
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(status, "queued");

        crate::governance::project_pause::clear_paused(&pool, "alpha")
            .await
            .unwrap();
        assert_eq!(claim_next(&pool, "alpha").await.unwrap().unwrap().id, id);
    }

    #[tokio::test]
    async fn admit_claim_and_finish_each_leave_one_row_in_order() {
        let pool = crate::testdb::fresh_pool().await;
        let id = submit(&pool, &repo(), &merge_op(), Origin::Run(7))
            .await
            .unwrap();
        // An autonomous origin starts awaiting approval; approving it is not a site of this node.
        set_status(&pool, id, "queued").await;
        let claimed = claim_next(&pool, "alpha").await.unwrap().unwrap();
        assert_eq!(claimed.id, id);
        finish(
            &pool,
            id,
            Outcome::Failed {
                reason: "boom".into(),
                exit_code: Some(1),
                output_tail: String::new(),
            },
        )
        .await
        .unwrap();

        let rows = log(&pool).await;
        let shape: Vec<_> = rows
            .iter()
            .map(|row| {
                (
                    row.from_state.as_deref(),
                    row.to_state.as_str(),
                    row.cause.as_str(),
                )
            })
            .collect();
        assert_eq!(
            shape,
            vec![
                (None, "awaiting_approval", "admit"),
                (Some("queued"), "running", "claim_next"),
                (Some("running"), "failed", "finish"),
            ]
        );
        assert!(rows.iter().all(|row| row.entity_kind == "vcs_request"
            && row.entity_id == id.to_string()
            && row.run_id == Some(7)));
    }

    #[tokio::test]
    async fn an_admit_inside_a_rolled_back_transaction_leaves_no_row() {
        let pool = crate::testdb::fresh_pool().await;
        let mut tx = crate::storage::begin_write(&pool).await.unwrap();
        submit_on(&mut *tx, &repo(), &merge_op(), Origin::Human)
            .await
            .unwrap();
        drop(tx);
        assert!(log(&pool).await.is_empty());
    }

    #[tokio::test]
    async fn the_owner_decisions_record_their_transition() {
        let pool = crate::testdb::fresh_pool().await;
        let approved = submit(&pool, &repo(), &merge_op(), Origin::Human)
            .await
            .unwrap();
        let refused = submit(&pool, &repo(), &merge_op(), Origin::Human)
            .await
            .unwrap();
        let cancelled = submit(&pool, &repo(), &merge_op(), Origin::Human)
            .await
            .unwrap();
        set_status(&pool, approved, "awaiting_owner").await;
        set_status(&pool, refused, "awaiting_owner").await;

        approve_for_owner(&pool, approved).await.unwrap();
        refuse_for_owner(&pool, refused).await.unwrap();
        cancel_request(&pool, cancelled).await.unwrap();

        let later: Vec<_> = log(&pool)
            .await
            .into_iter()
            .filter(|row| row.cause != "admit")
            .map(|row| (row.entity_id, row.from_state, row.to_state, row.cause))
            .collect();
        assert_eq!(
            later,
            vec![
                (
                    approved.to_string(),
                    Some("awaiting_owner".into()),
                    "queued".into(),
                    "owner_approve".into()
                ),
                (
                    refused.to_string(),
                    Some("awaiting_owner".into()),
                    "rejected".into(),
                    "owner_refuse".into()
                ),
                (
                    cancelled.to_string(),
                    Some("queued".into()),
                    "cancelled".into(),
                    "owner_cancel".into()
                ),
            ]
        );
    }

    #[tokio::test]
    async fn a_decision_that_matches_no_row_records_nothing() {
        let pool = crate::testdb::fresh_pool().await;
        let id = submit(&pool, &repo(), &merge_op(), Origin::Human)
            .await
            .unwrap();
        assert!(
            approve_for_owner(&pool, id).await.is_err(),
            "it is not awaiting the owner"
        );
        assert_eq!(log(&pool).await.len(), 1, "only the admit");
    }

    #[tokio::test]
    async fn release_awaiting_gate_records_each_released_request() {
        let pool = crate::testdb::fresh_pool().await;
        let a = submit(&pool, &repo(), &merge_op(), Origin::Human)
            .await
            .unwrap();
        let b = submit(&pool, &repo(), &merge_op(), Origin::Human)
            .await
            .unwrap();
        set_status(&pool, a, "awaiting_gate").await;
        set_status(&pool, b, "awaiting_gate").await;

        assert_eq!(
            super::super::drain::release_awaiting_gate(&pool, "alpha").await,
            2
        );

        let released: Vec<_> = log(&pool)
            .await
            .into_iter()
            .filter(|row| row.cause == "release_awaiting_gate")
            .collect();
        assert_eq!(released.len(), 2);
        assert!(
            released
                .iter()
                .all(|row| row.from_state.as_deref() == Some("awaiting_gate")
                    && row.to_state == "queued")
        );
    }

    #[tokio::test]
    async fn requeue_after_moved_target_records_running_to_queued() {
        let pool = crate::testdb::fresh_pool().await;
        let id = submit(&pool, &repo(), &merge_op(), Origin::Human)
            .await
            .unwrap();
        claim_next(&pool, "alpha").await.unwrap().unwrap();

        let outcome = super::super::drain::requeue_after_moved_target(&pool, id)
            .await
            .unwrap();
        assert!(matches!(
            outcome,
            super::super::drain::MovedTargetRetry::Requeued
        ));

        let last = log(&pool).await.pop().unwrap();
        assert_eq!(last.from_state.as_deref(), Some("running"));
        assert_eq!(last.to_state, "queued");
        assert_eq!(last.cause, "requeue_after_moved_target");
    }
}
