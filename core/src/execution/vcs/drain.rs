//! The VCS executor seam and queue-draining worker.

use super::*;

/// The núcleo↔git boundary, the same seam `runner.rs` gives the núcleo↔model one: this module
/// decides *when* an operation may run and records how it ended, and this trait is the only thing
/// that knows how to actually perform one. Process transport lives in `git_exec`, not here.
#[async_trait::async_trait]
pub trait VcsExecutor: Send + Sync {
    /// Performs the claimed operation and reports how it ended. An `Outcome`, not a `Result`: a git
    /// command that exits non-zero (a conflicted merge) is the answer, not a failure to have asked.
    async fn execute(&self, request: &ClaimedRequest) -> Outcome;

    /// The sha the target branch sits at if `request` has already landed (a merge whose source is an
    /// ancestor of its target), else `None`. Read-only; the stranded-row reconcile asks it about a
    /// `running` row whose executor is gone, to tell a merge that finished from one that never ran.
    /// The default answers `None`, which re-queues, and re-running a merge is harmless.
    async fn landed_sha(&self, _request: &ClaimedRequest) -> Option<String> {
        None
    }
}
/// Polls an `Unpin` future (the executor's boxed one) under `catch_unwind`, so a panic comes back as a value instead of unwinding the
/// caller. `AssertUnwindSafe` is sound here because the wrapped future is dropped on a panic and
/// never polled again.
struct CatchUnwind<F>(F);

impl<F: std::future::Future + Unpin> std::future::Future for CatchUnwind<F> {
    type Output = Result<F::Output, Box<dyn std::any::Any + Send>>;

    fn poll(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Self::Output> {
        let this = self.get_mut();
        match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            std::pin::Pin::new(&mut this.0).poll(cx)
        })) {
            Ok(std::task::Poll::Ready(value)) => std::task::Poll::Ready(Ok(value)),
            Ok(std::task::Poll::Pending) => std::task::Poll::Pending,
            Err(panic) => std::task::Poll::Ready(Err(panic)),
        }
    }
}

/// How many times a merge's target may move while it is being computed before the row gives up and
/// says so, rather than retrying against something that keeps rewriting the target out from under
/// it. Once is the ordinary race with whatever else touches the branch; three in a row is somebody
/// writing to it directly, outside the queue, and the row's failure reason says so.
pub(super) const MOVED_TARGET_RETRY_CEILING: i64 = 3;
/// The feed line for a request parked for the owner. The `reason` carries what is being approved
/// (the test map, or a file an integration step runs), so the line names it instead of assuming
/// the test map.
pub(super) fn awaiting_owner_summary(id: i64, reason: &str) -> String {
    format!("vcs request {id} waits for your approval — {reason}")
}

/// Whether `outcome` is `publish`'s answer to a target that moved between computing a merge and
/// writing it — `git_exec::publish_by_update_ref` and `publish_by_fast_forward` both phrase it
/// identically, so matching the phrase is matching the case rather than duplicating a constant
/// across the two modules that would have to agree on it.
pub(super) fn outcome_is_a_moved_target(outcome: &Outcome) -> bool {
    matches!(
        outcome,
        Outcome::Failed { reason, .. } if reason.contains("moved while the merge was being computed")
    )
}
/// What `requeue_after_moved_target` did.
pub(super) enum MovedTargetRetry {
    /// Back to `queued`, slot dropped. Nothing to finish — the row is not terminal.
    Requeued,
    /// `attempts` reached the ceiling. This is the `Failed` to finish with instead of the one
    /// `publish` produced, because "resubmit" is not the true cause any more; this is.
    CeilingReached(Outcome),
    /// The row was not `running` any more — a restart's `reconcile_interrupted` already took it.
    /// The caller falls through to `finish`'s own handling of exactly that race.
    RowGone,
}
/// Handles one claimed request whose target moved while its merge was being
/// computed: increments `attempts`, and either sends it back to `queued` or, at the ceiling,
/// returns the `Outcome` to finish with instead.
/// Both statements are scoped to `status = 'running'`, so a row a restart already reconciled is left alone.
pub(super) async fn requeue_after_moved_target(
    pool: &sqlx::SqlitePool,
    id: i64,
) -> sqlx::Result<MovedTargetRetry> {
    let mut tx = crate::storage::begin_write(pool).await?;
    let attempts: Option<(i64, Option<i64>)> = sqlx::query_as(
        "UPDATE vcs_requests SET attempts = attempts + 1 WHERE id = ? AND status = 'running' \
         RETURNING attempts, run_id",
    )
    .bind(id)
    .fetch_optional(&mut *tx)
    .await?;
    let Some((attempts, run_id)) = attempts else {
        return Ok(MovedTargetRetry::RowGone);
    };

    if attempts >= MOVED_TARGET_RETRY_CEILING {
        // The counted attempt stays recorded; the caller's `finish` writes the transition.
        tx.commit().await?;
        return Ok(MovedTargetRetry::CeilingReached(Outcome::Failed {
            reason: format!(
                "the target moved while this merge was being computed, {attempts} times in a \
                 row — something is writing to it directly, outside the queue, so this landing is \
                 giving up rather than retrying forever"
            ),
            exit_code: None,
            output_tail: String::new(),
        }));
    }

    let requeued = sqlx::query(
        "UPDATE vcs_requests SET status = 'queued', started_at = NULL WHERE id = ? AND status = 'running'",
    )
    .bind(id)
    .execute(&mut *tx)
    .await?;
    if requeued.rows_affected() != 1 {
        tx.commit().await?;
        return Ok(MovedTargetRetry::RowGone);
    }
    crate::transition::record(
        &mut *tx,
        queue::VCS_REQUEST,
        id,
        Some("running"),
        "queued",
        "requeue_after_moved_target",
        run_id,
    )
    .await?;
    tx.commit().await?;
    wake_worker();
    Ok(MovedTargetRetry::Requeued)
}
/// Claims, executes and finalizes exactly one request for one repository, and says whether it found
/// anything to do — so a caller can drain until this returns `false` and only then wait.
///
/// Nothing is propagated; `true` means a request was claimed and executed, even if its terminal write
/// then failed. Not cancellation-safe by design: the await in the middle is git, so no transaction
/// can span it, and a drain dropped between the claim and `finish` leaves its row `running`, which
/// holds the repository's only slot until the next startup's `reconcile_interrupted`. That is
/// acceptable because the only production caller is the detached task `run_queue_worker` spawns
/// (aborting the worker does not stop a drain in flight). Never await this in an HTTP handler, and
/// await nothing between the executor returning and `finish`.
pub async fn drain_once(
    pool: &sqlx::SqlitePool,
    repo_key: &str,
    executor: &dyn VcsExecutor,
) -> bool {
    // Reap the requests of ended runs, so the other writers of a run's terminal status need no sweep
    // of their own. Before the claim because after it the row would be `running`, which the reap
    // leaves alone. Best-effort: a failed reap must not stop the queue for this repository.
    if let Err(error) = reap_requests_of_ended_runs(pool, repo_key).await {
        tracing::warn!(
            repo_key = %repo_key,
            %error,
            "could not reap the vcs requests of runs that have already ended"
        );
    }
    let claimed = match claim_next(pool, repo_key).await {
        Ok(Some(claimed)) => claimed,
        // Nothing queued, something already running, or only unapproved rows — all "come back
        // later", and the caller waits the same way for each.
        Ok(None) => return false,
        Err(error) => {
            tracing::warn!(
                repo_key = %repo_key,
                %error,
                "could not claim the next vcs request"
            );
            return false;
        }
    };
    // A `BranchDelete` is judged against it, and a `Merge` reads it for the test-map guard.
    // Resolved here rather than in `claim_next`: it runs git, and a claim is one transaction that
    // has no business holding the database while a subprocess starts. An unresolvable project keeps
    // `None`: git then judges against HEAD and still refuses anything unmerged.
    let mut claimed = claimed;
    if matches!(
        claimed.op,
        Op::BranchDelete { .. } | Op::Merge { .. } | Op::Discard { .. }
    ) {
        match crate::execution::land::integration_branch(
            pool,
            &claimed.project_id,
            std::path::Path::new(&claimed.project_root),
            std::time::Instant::now() + crate::execution::git_exec::OPERATION_TIMEOUT,
        )
        .await
        {
            Ok(branch) => claimed.integration_branch = Some(branch),
            Err(reason) => tracing::warn!(
                vcs_request_id = claimed.id,
                %reason,
                "vcs: a branch delete or merge has no integration branch to be judged against: \
                 git judges a delete against the main checkout's HEAD, and a merge is held for \
                 the owner's approval whenever it changes the test map"
            ),
        }
    }
    let id = claimed.id;
    // Registered for as long as this drain owns the row, so the stranded-row reconcile and the
    // cancel route can tell a row whose executor is gone from one that is merely slow.
    let _in_flight = InFlight::enter(pool, id).await;
    // The task claim may have changed between admission and now, so the merge is judged again.
    // Refused before the executor is entered, so nothing is published. The origin is read back
    // because the claim does not carry it; a read error counts as non-daemon, the safe side.
    let from_daemon =
        sqlx::query_scalar::<_, String>("SELECT origin FROM vcs_requests WHERE id = ?")
            .bind(claimed.id)
            .fetch_optional(pool)
            .await
            .ok()
            .flatten()
            .is_some_and(|origin| origin == Origin::Daemon.as_str());
    let queue_origin = if from_daemon {
        Origin::Daemon
    } else {
        Origin::Shell
    };
    let mut held = crate::execution::land::claim_gate::refusal_for_op(
        pool,
        &claimed.project_id,
        std::path::Path::new(&claimed.project_root),
        &claimed.op,
        claimed.from_resolution,
        queue_origin.clone(),
        claimed.run_id,
        claimed.integration_branch.as_ref(),
    )
    .await;
    if held.is_none() {
        held = crate::execution::land::migration_gate::refusal_for_op(
            pool,
            &claimed.project_id,
            std::path::Path::new(&claimed.project_root),
            &claimed.op,
            claimed.from_resolution,
            queue_origin,
            claimed.run_id,
            claimed.integration_branch.as_ref(),
        )
        .await;
    }
    let outcome = if let Some(reason) = held {
        Outcome::Failed {
            reason,
            exit_code: None,
            output_tail: String::new(),
        }
    } else {
        match CatchUnwind(executor.execute(&claimed)).await {
            Ok(outcome) => outcome,
            // A panic in the executor must not leave the row `running`: the partial unique index
            // would hold the repository's only slot until a restart reconciled it. It becomes an
            // ordinary failure, written by the same `finish` below.
            Err(panic) => {
                let detail = panic
                    .downcast_ref::<&str>()
                    .map(|text| (*text).to_owned())
                    .or_else(|| panic.downcast_ref::<String>().cloned())
                    .unwrap_or_else(|| "non-string panic payload".to_owned());
                tracing::error!(vcs_request_id = id, %detail, "vcs: the executor panicked");
                Outcome::Failed {
                    reason: format!("the executor panicked: {detail}"),
                    exit_code: None,
                    output_tail: String::new(),
                }
            }
        }
    };

    // `publish` answers "the target moved while this merge was being computed" with a `Failed` nobody
    // resubmits. A merge or revert is something the queue can redo, so the SAME row goes back to
    // `queued` and drops the slot, up to a ceiling. Other operations' "moved" is a different failure.
    let outcome = if matches!(claimed.op, Op::Merge { .. } | Op::Revert { .. })
        && outcome_is_a_moved_target(&outcome)
    {
        match requeue_after_moved_target(pool, id).await {
            Ok(MovedTargetRetry::Requeued) => return true,
            Ok(MovedTargetRetry::CeilingReached(replacement)) => replacement,
            // The row is no longer `running` — a restart's `reconcile_interrupted` already took it,
            // the same race `finish`'s own `RowNotFound` arm below is written to catch. Falling
            // through with the original outcome lets that arm log it.
            Ok(MovedTargetRetry::RowGone) => outcome,
            Err(error) => {
                tracing::warn!(
                    vcs_request_id = id,
                    repo_key = %repo_key,
                    %error,
                    "vcs: could not requeue a merge whose target moved; recording the original \
                     failure instead"
                );
                outcome
            }
        }
    } else {
        outcome
    };

    // Cloned rather than moved so the failure paths below can still name it. `finish` consumes the
    // outcome, and a refused write would otherwise drop the only copy of a sha that git really
    // produced — leaving a commit the daemon caused recorded nowhere in the system at all.
    let finished = write_terminal(pool, id, &outcome, TERMINAL_WRITE_BACKOFF).await;
    match finished {
        // Every transition writes to `feed.rs`, which the shell already shows; without this row a
        // merge the daemon performed is invisible to the person who asked. Only on `Ok` (a
        // `RowNotFound` means a reconcile took the row), best-effort, and the status comes from the
        // outcome held here, never a re-read of the row.
        Ok(()) => {
            // An escalation carries its reason into the summary, because it tells a person they now
            // own something they are not waiting for; the other statuses are answers to a question
            // somebody asked, so the id and the word suffice.
            let summary = match &outcome {
                Outcome::Escalated { reason, .. } => {
                    format!("vcs request {id} escalated — {reason}")
                }
                Outcome::AwaitingOwner { reason, .. } => awaiting_owner_summary(id, reason),
                Outcome::AwaitingGate { reason, .. } => {
                    format!("vcs request {id} parked — {reason}")
                }
                other => format!("vcs request {id} {}", other.status()),
            };
            let _ = crate::feed::append(
                pool,
                Some(claimed.project_id.as_str()),
                "vcs_request_finished",
                &summary,
                claimed.run_id,
                Some(&crate::feed::Subject::Vcs(id)),
            )
            .await;
            // After the terminal write on purpose: cleanup is best-effort and detached, and
            // nothing may be awaited between the executor and `finish` (see the doc on
            // `drain_once`). Only a landing that really succeeded leaves a target dir to drop.
            if matches!(outcome, Outcome::Succeeded { .. }) {
                crate::execution::land::clean_after_landing(pool, &claimed);
            }
            // A merge that went through is the close condition of its `conflict:` ticket. Best
            // effort, like the feed row: the write above already stands.
            if matches!(outcome, Outcome::Succeeded { .. })
                && let Op::Merge { source, target } = &claimed.op
            {
                let closed = crate::task_claims::machine::close_conflict(
                    pool,
                    &claimed.project_id,
                    source.as_str(),
                    target.as_str(),
                    chrono::Utc::now(),
                )
                .await;
                if let Err(error) = closed {
                    tracing::warn!(
                        request_id = id,
                        %error,
                        "tasks: could not close the conflict ticket of a merge"
                    );
                }
            }
            // The push decided "not green" while its row was `running`, and a green written since
            // found nothing to release. Looking again AFTER the park is persisted closes that
            // window: either the gate's release saw the parked row, or this re-read sees its green.
            if let Outcome::AwaitingGate { sha, .. } = &outcome {
                release_if_green(pool, claimed.project_id.as_str(), sha).await;
            }
        }
        // Not a lost write: `finish` is scoped to `status = 'running'`, so this is the row being
        // taken out from under the operation — a restart's `reconcile_interrupted` already marked
        // it `interrupted`, the collision `a_reconciled_request_cannot_be_finished_by_a_late_worker`
        // covers. The repository is not jammed; this log line is the only place the outcome survives.
        Err(sqlx::Error::RowNotFound) => tracing::warn!(
            vcs_request_id = id,
            repo_key = %repo_key,
            ?outcome,
            "a vcs request stopped running before its outcome arrived; the row refused it, so it is recorded here"
        ),
        // Anything else is the write itself failing, and that one does jam. This is the write
        // that releases the repository: without it the row stays `running` and every later
        // request for this repository waits behind it until a restart reconciles, so the log
        // line is the only account of why the queue stopped.
        Err(error) => tracing::error!(
            vcs_request_id = id,
            repo_key = %repo_key,
            ?outcome,
            %error,
            "could not record how a vcs request ended; the stranded-row reconcile settles it from git"
        ),
    }
    true
}
/// Pauses between attempts at the terminal write: a pool timeout is transient, and the row it
/// strands jams the repository until something reconciles it.
pub(super) const TERMINAL_WRITE_BACKOFF: &[std::time::Duration] = &[
    std::time::Duration::from_millis(200),
    std::time::Duration::from_secs(1),
    std::time::Duration::from_secs(3),
];

/// Writes the terminal status of request `id`, retrying a failed write after each `backoff` pause.
pub(super) async fn write_terminal(
    pool: &sqlx::SqlitePool,
    id: i64,
    outcome: &Outcome,
    backoff: &[std::time::Duration],
) -> sqlx::Result<()> {
    let mut pauses = backoff.iter();
    loop {
        let attempt = async {
            let mut tx = pool.begin().await?;
            finish(&mut *tx, id, outcome.clone()).await?;
            if matches!(outcome, Outcome::Succeeded { .. })
                && let Err(error) = crate::distill::enqueue_landed_in(&mut tx, id).await
            {
                tracing::warn!(request_id = id, %error, "distill: could not queue a landed job");
            }
            if matches!(outcome, Outcome::Succeeded { .. })
                && let Err(error) = crate::distill::enqueue_branch_landed_in(&mut tx, id).await
            {
                tracing::warn!(request_id = id, %error, "distill: could not queue a landed branch");
            }
            tx.commit().await
        }
        .await;
        match attempt {
            Err(error) if !matches!(error, sqlx::Error::RowNotFound) => match pauses.next() {
                Some(pause) => {
                    tracing::warn!(request_id = id, %error, "vcs: terminal write failed; retrying");
                    tokio::time::sleep(*pause).await;
                }
                None => return Err(error),
            },
            other => {
                // The row is committed (or already settled by someone else): wake `wait_for`.
                super::tickets::wake_ticket_waiters();
                // A merge or land that settled is what a tree job's landing step waits for: wake
                // the driver, which would otherwise find it up to a sweep tick later.
                if other.is_ok() {
                    crate::conductor::sweep::wake();
                }
                return other;
            }
        }
    }
}

/// `(request id, started_at)` of every row a live drain currently owns. Keyed on `started_at` too
/// because test pools reuse ids.
static IN_FLIGHT: std::sync::LazyLock<std::sync::Mutex<std::collections::HashSet<(i64, String)>>> =
    std::sync::LazyLock::new(Default::default);

/// Holds a request in [`IN_FLIGHT`] until dropped, including when the drain future is dropped.
pub(super) struct InFlight(Option<(i64, String)>);

impl InFlight {
    async fn enter(pool: &sqlx::SqlitePool, id: i64) -> Self {
        let started: Option<Option<String>> =
            sqlx::query_scalar("SELECT started_at FROM vcs_requests WHERE id = ?")
                .bind(id)
                .fetch_optional(pool)
                .await
                .unwrap_or(None);
        let Some(Some(started)) = started else {
            return Self(None);
        };
        IN_FLIGHT.lock().unwrap().insert((id, started.clone()));
        Self(Some((id, started)))
    }
}

impl Drop for InFlight {
    fn drop(&mut self) {
        if let Some(key) = self.0.take() {
            IN_FLIGHT.lock().unwrap().remove(&key);
        }
    }
}

/// Whether a live drain owns the `running` row `id` that was started at `started_at`.
pub(super) fn is_in_flight(id: i64, started_at: &str) -> bool {
    IN_FLIGHT
        .lock()
        .unwrap()
        .contains(&(id, started_at.to_owned()))
}

/// The worker's safety net: how long it sleeps when nothing wakes it.
/// Every path that makes a request `queued` calls [`wake_worker`]; this interval only catches writes
/// that bypass it, so a path that needs promptness must wake the worker.
pub(super) const WORKER_POLL_INTERVAL: std::time::Duration = std::time::Duration::from_secs(30);

/// Process-level wake for [`run_queue_worker`]: a counter that every worker watches.
/// A `watch`, not a `Notify`: a wake fired mid-pass is remembered, and it reaches every worker.
static WORKER_WAKE: std::sync::LazyLock<tokio::sync::watch::Sender<u64>> =
    std::sync::LazyLock::new(|| tokio::sync::watch::channel(0).0);

/// Tells the queue worker a request just became `queued`. Cheap and idempotent.
pub(super) fn wake_worker() {
    WORKER_WAKE.send_modify(|count| *count = count.wrapping_add(1));
}

/// The post-land gate just made a sha green: puts every push of `project_id` that was parked in
/// `awaiting_gate` back to `queued` and wakes the worker. Returns how many rows it requeued.
/// Every parked push is released, not only the one for this sha: a still-pending tip simply parks
/// again. Best-effort, logged and not propagated; `sweep_awaiting_gate` finds a row this missed.
pub async fn release_awaiting_gate(pool: &sqlx::SqlitePool, project_id: &str) -> u64 {
    let released = async {
        let mut tx = crate::storage::begin_write(pool).await?;
        let rows: Vec<(i64, Option<i64>)> = sqlx::query_as(
            "UPDATE vcs_requests SET status = 'queued', failure_reason = NULL, started_at = NULL
              WHERE project_id = ? AND status = 'awaiting_gate'
              RETURNING id, run_id",
        )
        .bind(project_id)
        .fetch_all(&mut *tx)
        .await?;
        for (id, run_id) in &rows {
            crate::transition::record(
                &mut *tx,
                queue::VCS_REQUEST,
                id,
                Some("awaiting_gate"),
                "queued",
                "release_awaiting_gate",
                *run_id,
            )
            .await?;
        }
        tx.commit().await?;
        Ok::<u64, sqlx::Error>(rows.len() as u64)
    }
    .await;
    match released {
        Ok(count) => {
            if count > 0 {
                wake_worker();
            }
            count
        }
        Err(error) => {
            tracing::warn!(project_id, %error, "could not release the pushes waiting for the post-land gate");
            0
        }
    }
}

/// Releases `project_id`'s parked pushes when the stored gate state already judges `sha` green.
async fn release_if_green(pool: &sqlx::SqlitePool, project_id: &str, sha: &str) {
    match crate::verify::postgate::load(pool, project_id).await {
        Ok(Some(state)) if state.is_green(sha) => {
            release_awaiting_gate(pool, project_id).await;
        }
        Ok(_) => {}
        Err(error) => {
            tracing::warn!(project_id, %error, "could not re-read the post-land gate's state after parking a push");
        }
    }
}

/// Whether a push parked on `parked` should be tried again given the stored gate `state`.
/// Yes when `parked` is green, or when it is no longer anything the gate works on and some other sha
/// is green (the push then re-resolves the tip and decides afresh).
pub(super) fn parked_push_may_proceed(
    state: &crate::verify::postgate::State,
    parked: &str,
) -> bool {
    if state.is_green(parked) {
        return true;
    }
    let other_green = [&state.last_green_sha, &state.covered_sha]
        .into_iter()
        .flatten()
        .any(|green| green != parked);
    let gate_still_on_it = [
        &state.last_attempted_sha,
        &state.running_sha,
        &state.red_sha,
    ]
    .into_iter()
    .flatten()
    .any(|sha| sha == parked);
    other_green && !gate_still_on_it
}

/// One `awaiting_gate` row: `(project_id, output_tail, op, args)`.
type ParkedRow = (String, Option<String>, String, String);

/// Releases parked pushes whose wake was missed (a restart, a failed release, a lost race): for each
/// project with `awaiting_gate` rows, one state load, and a release only when
/// [`parked_push_may_proceed`] holds for some parked row. Not unconditional, because a re-park
/// writes a feed line each time. Returns how many rows it requeued.
pub async fn sweep_awaiting_gate(pool: &sqlx::SqlitePool) -> u64 {
    let parked: Vec<ParkedRow> = match sqlx::query_as(
        "SELECT project_id, output_tail, op, args FROM vcs_requests WHERE status = 'awaiting_gate'",
    )
    .fetch_all(pool)
    .await
    {
        Ok(parked) => parked,
        Err(error) => {
            tracing::warn!(%error, "vcs: could not look for pushes parked for the post-land gate");
            return 0;
        }
    };
    // Per project: the parked shas, and the `from` branch of every parked promote.
    let mut by_project: std::collections::BTreeMap<String, (Vec<String>, Vec<String>)> =
        Default::default();
    for (project_id, sha, op, args) in parked {
        let entry = by_project.entry(project_id).or_default();
        entry.0.push(sha.unwrap_or_default());
        if let Ok(Op::Promote { from, .. }) = Op::from_stored(&op, &args) {
            entry.1.push(from.as_str().to_owned());
        }
    }
    let mut released = 0;
    for (project_id, (shas, promote_froms)) in by_project {
        let state = match crate::verify::postgate::load(pool, &project_id).await {
            Ok(state) => state,
            Err(error) => {
                tracing::warn!(project_id, %error, "vcs: could not read the post-land gate's state for a parked push");
                continue;
            }
        };
        let Some(state) = state else { continue };
        // A parked promote targets the last green sha, not the tip it parked on: any green sha
        // lets it proceed, provided the gate state is the one of the branch it promotes from.
        let any_green = state.last_green_sha.is_some() || state.covered_sha.is_some();
        let has_promote = promote_froms.contains(&state.target);
        if (has_promote && any_green) || shas.iter().any(|sha| parked_push_may_proceed(&state, sha))
        {
            released += release_awaiting_gate(pool, &project_id).await;
        }
    }
    released
}

/// Drains every repository with queued work, forever. Spawned once by `main.rs`.
/// One task per repository per tick, so repositories never wait on each other. Redundant tasks for a
/// busy repository are harmless: `claim_next` finds the `running` row and returns `None` (the database
/// is the arbiter), though under contention it can warn `SQLITE_BUSY`. Each task drains until empty.
pub async fn run_queue_worker(pool: sqlx::SqlitePool, executor: std::sync::Arc<dyn VcsExecutor>) {
    let mut wake = WORKER_WAKE.subscribe();
    loop {
        // Marked seen BEFORE the query: a wake fired after this point makes `changed()` return at
        // once, so a request enqueued while this pass runs is never slept through.
        wake.borrow_and_update();
        // At start and on every tick: parked pushes survive a restart and a missed wake, and the
        // query below only sees `queued`. Before it, so a row released here drains in this pass.
        sweep_awaiting_gate(&pool).await;
        // A `running` row whose drain is gone would otherwise hold its repository's only slot
        // until a restart.
        if let Err(error) =
            reconcile_stranded_running(&pool, executor.as_ref(), STRANDED_GRACE).await
        {
            tracing::warn!(%error, "vcs: could not reconcile stranded running requests");
        }
        let repositories: Vec<String> = match sqlx::query_scalar(
            "SELECT DISTINCT repo_key FROM vcs_requests WHERE status = 'queued'",
        )
        .fetch_all(&pool)
        .await
        {
            Ok(repositories) => repositories,
            // Best-effort, like every other polling loop in this crate: a failed poll is the next
            // tick's problem, not a reason to stop draining every repository for ever.
            Err(error) => {
                tracing::warn!(%error, "vcs: could not look for repositories with queued work");
                wait_for_wake(&mut wake, WORKER_POLL_INTERVAL).await;
                continue;
            }
        };

        for repo_key in repositories {
            let pool = pool.clone();
            let executor = std::sync::Arc::clone(&executor);
            tokio::spawn(
                async move { while drain_once(&pool, &repo_key, executor.as_ref()).await {} },
            );
        }

        wait_for_wake(&mut wake, WORKER_POLL_INTERVAL).await;
    }
}

/// Sleeps until [`wake_worker`] fires or `fallback` elapses, whichever comes first.
async fn wait_for_wake(
    wake: &mut tokio::sync::watch::Receiver<u64>,
    fallback: std::time::Duration,
) {
    tokio::select! {
        _ = wake.changed() => {}
        () = tokio::time::sleep(fallback) => {}
    }
}
