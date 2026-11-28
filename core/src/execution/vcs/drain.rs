//! The VCS executor seam and queue-draining worker.

use super::*;

/// The núcleo↔git boundary, the same seam `runner.rs` gives the núcleo↔model one: this module
/// decides *when* an operation may run and records how it ended, and this trait is the only thing
/// that knows how to actually perform one. Chunk 1 has only the test double below, which is why
/// nothing here builds an argv yet.
///
/// Chunk 2's real `GitExecutor` belongs in **its own module** (`git_exec.rs`), not in this file.
/// Everything it needs — argv construction, a deadline, an output ceiling, capturing what the
/// subprocess printed — is process transport, and the two comparable concerns in this crate,
/// `gate.rs` and `transcribe.rs`, are each their own module for exactly that reason. Putting it here
/// would make one file both the queue domain and the process transport, which is the coupling
/// `core/MODULE_MAP.md`'s module map exists to prevent.
#[async_trait::async_trait]
pub trait VcsExecutor: Send + Sync {
    /// Performs the claimed operation and reports how it ended.
    ///
    /// An `Outcome` rather than a `Result` because a git command that exits non-zero is not an error
    /// of this call — it is the answer. A conflicted merge is a `Failed` the queue must record
    /// against the row, not a failure to have asked.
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
/// it. Design decision #4: once is the ordinary race with whatever else touches the branch; three
/// in a row is somebody writing to it directly, outside the queue, and the row's failure reason
/// says that rather than "resubmit" — there being nobody left to resubmit it.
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
/// Applies design decision #4 to one claimed request whose target moved while its merge was being
/// computed: increments `attempts`, and either sends it back to `queued` or, at the ceiling,
/// returns the `Outcome` to finish with instead.
///
/// Two statements rather than one `UPDATE ... RETURNING` with a `CASE` in every column, because the
/// ceiling's `Outcome::Failed` needs a `String` built in Rust — `format!`, not SQL — and a single
/// statement would have to decide the row's fate without knowing yet what that message says. Both
/// statements are scoped to `status = 'running'`, matching `finish`, so a row a restart already
/// reconciled is left exactly as the reconcile left it rather than overwritten by a late worker.
pub(super) async fn requeue_after_moved_target(
    pool: &sqlx::SqlitePool,
    id: i64,
) -> sqlx::Result<MovedTargetRetry> {
    let attempts: Option<i64> = sqlx::query_scalar(
        "UPDATE vcs_requests SET attempts = attempts + 1 WHERE id = ? AND status = 'running' \
         RETURNING attempts",
    )
    .bind(id)
    .fetch_optional(pool)
    .await?;
    let Some(attempts) = attempts else {
        return Ok(MovedTargetRetry::RowGone);
    };

    if attempts >= MOVED_TARGET_RETRY_CEILING {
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
    .execute(pool)
    .await?;
    if requeued.rows_affected() != 1 {
        return Ok(MovedTargetRetry::RowGone);
    }
    wake_worker();
    Ok(MovedTargetRetry::Requeued)
}
/// Claims, executes and finalizes exactly one request for one repository, and says whether it found
/// anything to do — so a caller can drain until this returns `false` and only then wait.
///
/// Nothing is propagated, because there is no caller left who could act on a `Result`: this is the
/// step a polling loop repeats. A claim that errored has already dealt with its own row —
/// `claim_next` either records it terminal or rolls the whole claim back to `queued`, so either way
/// this repository is not left holding it. What a failed *terminal* write costs is argued at the
/// call site, where it gets read.
///
/// `true` means a request was claimed and executed — including when the terminal write then failed,
/// because the work did happen and a drain loop must not read that as "the queue was empty". Neither
/// failure path spins: a *refused* write leaves the row terminal, so the next claim moves on to the
/// next request, and a *lost* one leaves it `running`, so the next claim finds the repository busy
/// and returns `false`.
///
/// **Cancellation** (`core/AGENTS.md` § "Cancellation safety"). `claim_next` could make its claim and
/// its compensating release uncancellable by putting them in one transaction; this cannot use the
/// same answer. The await in the middle is git, running for as long as a merge takes, and SQLite
/// admits one writer at a time — a transaction held open across it would stall every other writer in
/// the daemon. Rolling one back would be worse than slow: it would un-claim a row whose git command
/// had already run, erasing the only record that the repository was touched.
///
/// So the window is real and is left open on purpose. A drain dropped between the claim and `finish`
/// leaves its row `running`, and the partial unique index makes that row hold the repository's only
/// slot until the next startup's `reconcile_interrupted` releases it — the jam AGENTS.md describes,
/// in the strong form runs and jobs left behind in migration 0053 and this queue keeps, because a
/// repository has exactly one slot. What keeps it acceptable is who calls this:
/// the only production caller is the **detached task** `run_queue_worker` spawns per repository, and
/// a detached task's future is dropped only at runtime shutdown, which is precisely the case
/// `reconcile_interrupted` exists for — `main.rs` runs that reconcile before it spawns the worker.
///
/// Two consequences of it being *detached* that are easy to get wrong, and one of them is a trap
/// waiting for whoever adds graceful shutdown. **Aborting `run_queue_worker` does not stop a drain
/// already in flight**: the loop owns no handle to the tasks it spawns, so an abort drops the poller
/// and leaves every running merge running — which is what the worker tests do at teardown, and why
/// they are not evidence of a clean stop. And the exposure is now one open window *per repository*
/// rather than one for the daemon, since each repository's drain is its own task.
///
/// Both halves of that are run rather than argued —
/// `a_drain_abandoned_mid_operation_jams_the_repository_until_a_restart_reconciles` drops a drain
/// inside the operation, shows the repository jammed, and then shows the reconcile releasing it.
///
/// **Do not await this inside an HTTP handler.** A client disconnecting mid-merge would strand the
/// row and jam that repository until a restart, and unlike a lost reply nobody would see it happen.
/// A handler that wants a drain goes through `http::uncancellable` (AGENTS.md rule 2) — whose spawn
/// needs owned `'static` arguments, which is a different signature from this one.
///
/// The one thing this call *can* narrow, it does: nothing is awaited between the executor returning
/// and `finish` writing the outcome, so the exposure is the operation itself and not a line longer.
/// An await added there — a feed append, a notification — would widen it for nothing; those belong
/// after the terminal write.
pub async fn drain_once(
    pool: &sqlx::SqlitePool,
    repo_key: &str,
    executor: &dyn VcsExecutor,
) -> bool {
    // Spec §7's pull half, and the reason the other writers of a run's terminal status do not each
    // need a sweep of their own — `reap_requests_of_ended_runs` argues the whole case. It goes
    // before the claim because after it the row would already be `running`, which the reap leaves
    // alone by design.
    //
    // Best-effort, like the feed appends below: a reap that could not run leaves stale requests a
    // human can cancel, whereas returning early on it would stop the queue for this repository
    // outright — including for every request whose run is perfectly alive.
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
    // `None`, which leaves git judging against HEAD as it always did, and git still refuses anything
    // unmerged either way. So the fallback costs a refusal and never a lost commit.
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
    // Spec 2026-10-22 task-claims §3 Land: the claim may have changed between admission and now, so
    // the merge is judged again. Refused before the executor is entered, so nothing is published.
    // Only a merge into the integration branch (`claimed.integration_branch`, resolved just above)
    // is a landing; with none resolved the gate stands aside, as at admission.
    // Who queued it decides the exemption, as at admission: the daemon's own landings pass. The
    // claim does not carry the origin, so it is read back; a read error leaves it a non-daemon
    // request, the safe side.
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

    // Design decision #4. `publish` answers "the target moved while this merge was being
    // computed" with a `Failed` nobody resubmits — the row just sits there having said "resubmit"
    // to an asker who, by the whole point of this pillar, is not watching for it. A merge is a
    // `git_exec::run_git` invocation the queue itself can redo for the cost of one more claim, so
    // it does: the SAME row goes back to `queued` and drops the slot, up to a ceiling, rather than
    // ending on a message nobody reads. Scoped to `Op::Merge` and `Op::Revert` — a revert is
    // computed in the integration worktree and published by the very same compare-and-swap, so a
    // moved target means the same thing for it. Every other operation's "moved" is a different
    // failure with a different remedy, and none of the rest publishes by compare-and-swap against
    // a target this queue does not own the way it owns a merge's.
    let outcome = if matches!(claimed.op, Op::Merge { .. } | Op::Revert { .. })
        && outcome_is_a_moved_target(&outcome)
    {
        match requeue_after_moved_target(pool, id).await {
            Ok(MovedTargetRetry::Requeued) => return true,
            Ok(MovedTargetRetry::CeilingReached(replacement)) => replacement,
            // The row is no longer `running` — a restart's `reconcile_interrupted` already took it,
            // the same race `finish`'s own `RowNotFound` arm below is written to catch. Falling
            // through with the original outcome lets that arm log it exactly as it would have
            // without this branch existing at all.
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
    //
    // The terminal write now rides a transaction so a land's distillation cause is queued with it.
    // `finish` still goes FIRST, which keeps the deferred-begin write-first argument above, and the
    // queueing is best effort: its failure is logged and never fails or rolls back the write.
    let finished = write_terminal(pool, id, &outcome, TERMINAL_WRITE_BACKOFF).await;
    match finished {
        // Spec §6.4's fifth step, and spec §2.1's whole argument for this pillar having no view of
        // its own: every transition writes to `feed.rs`, which the shell already shows. Without this
        // row, a merge the daemon performed is invisible to the person who asked for it.
        //
        // Best-effort with `let _`, this crate's convention for observational writes
        // (`reconcile_interrupted` above, and `runs.rs`, `job.rs`, `scheduler.rs`): a feed row that
        // cannot be written must not undo the terminal write it is only reporting on.
        //
        // **Only on `Ok`, and that is not decoration.** `finish` is scoped to `status = 'running'`,
        // so it returns `RowNotFound` when a restart's `reconcile_interrupted` took the row first.
        // An unconditional append would then announce "vcs request 7 succeeded" in the one surface
        // spec §2.1 says the user looks at, while the row itself reads `interrupted`.
        //
        // The status comes from the outcome this function already holds, never from re-reading the
        // row — the row is what the feed is reporting on, and reading it back would report whatever
        // won a race rather than what this operation did.
        //
        // `claimed.run_id` for `run_id`, not a re-read of the row: same argument as the line above,
        // and the same reason `ClaimedRequest.run_id`'s own doc comment gives for carrying the field
        // at all — this claim is the one true account of what was executed and for whom, and the row
        // could have moved on by the time anyone went back to look at it.
        //
        // **`Origin::Run`, `needs_approval`, `cancel_for_run` and `reap_requests_of_ended_runs` are no
        // longer dormant in the way this comment used to mean it.** `submit_declared` is a real,
        // production-shaped door for a `Run`-origin row: it admits straight to `queued` on the
        // strength of a project's PRIOR declaration (`project_policy::declare_git_op`, listed and
        // withdrawn through `/projects/{id}/git-ops`), and it is called from inside the
        // PreToolUse hook — the moment a session's own git command is classified — on the strength of
        // what the PROJECT declared in advance, not on the run's behalf. That is the shape `auth.rs`
        // is left untouched for: no route opens to `Scope::Run`, because the daemon submitting a
        // declared operation is never the run asking for itself — it is the hook honouring a consent
        // Admin already gave, exactly as `runs::resume_approved_run`'s door is a human giving one in
        // the moment. `auth.rs`'s own argument — `POST /vcs/requests` is a sibling of `/email/send`
        // rather than of `/runs`, *"Queueing is Admin's"* — holds for the declared door for the same
        // reason it holds for the ordinary one: it was Admin who authorised this, whichever moment
        // that authorisation was actually given in.
        Ok(()) => {
            // **An escalation carries its reason into the summary; nothing else does.** The other
            // statuses are answers to a question somebody asked and is waiting on, so the id and
            // the word are enough to send them to the row. An escalation is the opposite: it says a
            // person now owns something they did not ask about and are not waiting for, and
            // "vcs request 21 escalated" gives them no way to know whether it is theirs without
            // going to look. The feed is the only surface spec §2.1 gives this module, so it is
            // where the reason has to be legible or it is nowhere.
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
        // covers. The repository is NOT jammed; the row is terminal and the queue moves on. What
        // is lost is the outcome, which the row is now refusing, so this log line is the only
        // place it survives.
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
///
/// `RowNotFound` is not retried: it means the row is no longer `running` (a reconcile took it), and
/// no number of attempts changes that. Every attempt is its own transaction, so a failed one leaves
/// nothing half-written.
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
///
/// Every path that makes a request `queued` calls [`wake_worker`], so in the normal case the worker
/// sleeps until woken and an idle daemon runs no query at all (it used to run one every 500ms,
/// roughly 172,800 a day). This interval exists only for the writes that bypass the wake — a row
/// written by another process, or a code path that forgot — which the poll then finds late rather
/// than never. It is deliberately long: a path that needs promptness must call `wake_worker`.
pub(super) const WORKER_POLL_INTERVAL: std::time::Duration = std::time::Duration::from_secs(30);

/// Process-level wake for [`run_queue_worker`]: a counter that every worker watches.
///
/// A `watch` rather than a `Notify`, for two reasons. A change is remembered by each receiver until
/// it has looked, so a wake fired while the worker is mid-pass is not lost. And it reaches EVERY
/// worker, where `Notify::notify_one` hands its single permit to one waiter — in the test binary
/// several workers share this static and one of them would swallow another's wake.
static WORKER_WAKE: std::sync::LazyLock<tokio::sync::watch::Sender<u64>> =
    std::sync::LazyLock::new(|| tokio::sync::watch::channel(0).0);

/// Tells the queue worker a request just became `queued`. Cheap and idempotent.
pub(super) fn wake_worker() {
    WORKER_WAKE.send_modify(|count| *count = count.wrapping_add(1));
}

/// The post-land gate just made a sha green: puts every push of `project_id` that was parked in
/// `awaiting_gate` back to `queued` and wakes the worker. Returns how many rows it requeued.
///
/// **Every parked push is released, not only the one waiting for this sha.** A parked push does not
/// remember a sha it must wait for: it re-resolves the branch tip when it is claimed again and
/// decides afresh (`Outcome::AwaitingGate`), so a tip that is still pending simply parks again. That
/// costs one cheap re-claim and removes any way for a wake to be missed by comparing shas wrongly.
///
/// Best-effort and called after the gate's own commit: a failure here is logged and not propagated,
/// because the gate's write has already happened and must not be reported as failed for it. The
/// worker's sweep (`sweep_awaiting_gate`) finds a row this missed.
pub async fn release_awaiting_gate(pool: &sqlx::SqlitePool, project_id: &str) -> u64 {
    let released = sqlx::query(
        "UPDATE vcs_requests SET status = 'queued', failure_reason = NULL, started_at = NULL
          WHERE project_id = ? AND status = 'awaiting_gate'",
    )
    .bind(project_id)
    .execute(pool)
    .await;
    match released {
        Ok(done) => {
            if done.rows_affected() > 0 {
                wake_worker();
            }
            done.rows_affected()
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
///
/// Yes when `parked` is green. Also yes when some OTHER sha is green and `parked` is no longer
/// anything the gate is working on (not attempted, running or red): a later tip went green, so the
/// push re-resolves the tip and decides afresh. The state carries no ordering, so "newer" is
/// approximated by "the gate has moved on from `parked`"; a parked sha the gate has simply not
/// started yet may re-park once per sweep until it does, which is bounded and rare.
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

/// Releases parked pushes whose wake was missed (a restart, a failed release, a lost race): for each
/// project with `awaiting_gate` rows, one state load, and a release only when
/// [`parked_push_may_proceed`] holds for some parked row. Not unconditional, because a re-park
/// writes a feed line each time. Returns how many rows it requeued.
pub async fn sweep_awaiting_gate(pool: &sqlx::SqlitePool) -> u64 {
    let parked: Vec<(String, Option<String>, String, String)> = match sqlx::query_as(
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
///
/// One task per repository per tick, rather than a loop over repositories: draining them in sequence
/// would make a ten-minute fetch in one project the reason another project's merge is late, and
/// "separate repositories do not wait on each other" is the promise the whole per-repository locking
/// design exists to keep.
///
/// **No bookkeeping of which repositories are already draining, deliberately.** A redundant task for
/// a repository that is already busy is not a hazard: its `claim_next` finds a `running` row, returns
/// `None`, and the task exits — the database is the arbiter, exactly as it is for everything else
/// here. The cost is one index-covered query per tick per busy repository, and what it buys is that
/// there is no in-memory set that can disagree with the database about who holds what.
///
/// One consequence worth naming before somebody reads it as a defect: a redundant claim can also
/// exhaust `busy_timeout` (`storage::BUSY_TIMEOUT`, 3s) against another writer and come back
/// `Err(SQLITE_BUSY)` rather than `Ok(None)` — `claim_next`'s own doc comment describes this. It is
/// still safe, because nothing was claimed and `drain_once` returning `false` ends the loop rather
/// than spinning, but it surfaces as a `could not claim the next vcs request` warning that is
/// expected under contention.
///
/// Each spawned task drains until its repository is empty rather than taking one request, so the
/// second of two queued merges does not wait a tick for no reason.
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
