//! Applying the scoped verification gate.

use super::*;

/// What an item gate makes of a `scope` verification.
#[derive(Debug)]
pub enum ScopeVerdict {
    /// The ticket reached a verdict the gate can record.
    Measured(crate::gate::GateOutcome),
    /// No unit agreed with the work: nothing was measured, so there is nothing to bless.
    NothingRan,
    /// The request could not even be submitted (refused, no ticket): nothing was measured and
    /// nothing is queued, so the caller falls back to the measurement it made before `scope`.
    Unavailable,
}

/// What an executor writes in the tail of a unit it cut off at its ceiling (`exec::tail_of`).
const TIMED_OUT_MARKER: &str = "timed out after ";

/// The words of the reason of a gate that hit the unit time ceiling, which the tree driver reads
/// (`tree_job::retry`) to re-measure with a larger ceiling instead of counting a red or an attempt.
pub const TIME_CEILING_MARKER: &str = "hit the time ceiling of ";

/// The reason of a scope gate whose units were cut off after `secs` seconds, over `units` runnable
/// units. [`parse_time_ceiling`] reads it back.
pub fn time_ceiling_reason(secs: u64, units: usize) -> String {
    format!(
        "scope verification {TIME_CEILING_MARKER}{secs}s ({units} units in scope); nothing was measured"
    )
}

/// `(seconds, units)` out of a [`time_ceiling_reason`], `None` for any other reason.
pub fn parse_time_ceiling(reason: &str) -> Option<(u64, usize)> {
    let rest = &reason[reason.find(TIME_CEILING_MARKER)? + TIME_CEILING_MARKER.len()..];
    let (secs, rest) = rest.split_once("s (")?;
    let (units, _) = rest.split_once(" units in scope)")?;
    Some((secs.parse().ok()?, units.parse().ok()?))
}

/// `(ceiling seconds, runnable units)` of an errored ticket when a unit was cut off by its time
/// ceiling; `None` when no unit was (a crash or a spawn failure is not a ceiling).
fn time_ceiling_hit(ticket: &Ticket) -> Option<(u64, usize)> {
    let secs = ticket
        .units
        .iter()
        .filter(|unit| unit.status == "errored")
        .filter_map(|unit| {
            let tail = unit.output_tail.as_deref()?;
            let after = &tail[tail.rfind(TIMED_OUT_MARKER)? + TIMED_OUT_MARKER.len()..];
            let digits: String = after.chars().take_while(char::is_ascii_digit).collect();
            digits.parse::<u64>().ok()
        })
        .max()?;
    let units = ticket
        .units
        .iter()
        .filter(|unit| unit.skipped_reason.is_none() && !unit.status.starts_with("skipped"))
        .count();
    Some((secs, units))
}

/// The units of `ticket` the heavy broker never measured (`runs::STATUS_INFRA`).
fn infra_units(ticket: &Ticket) -> impl Iterator<Item = &verify_plan::UnitReport> {
    ticket
        .units
        .iter()
        .filter(|unit| unit.status == super::runs::STATUS_INFRA)
}

/// One `== name (why) ==` block with the output tail of each failed unit.
fn failed_units_output(failed: &[&verify_plan::UnitReport]) -> String {
    failed
        .iter()
        .map(|unit| {
            let name = unit.group.clone().unwrap_or_else(|| unit.argv.join(" "));
            format!(
                "== {name} ({}) ==\n{}",
                unit.why,
                unit.output_tail.as_deref().unwrap_or("")
            )
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// Translates a ticket into the outcome an item gate records. A failed ticket carries the tail of
/// each failed unit, so the retry prompt still receives the end of the output.
pub fn scope_outcome(ticket: &Ticket) -> ScopeVerdict {
    use crate::gate::GateOutcome;

    if !ticket.done {
        // Units that already finished red keep their tails in the reason, so a real failure is not
        // lost behind the unfinished remainder (the resolver tells infra from a real red by it).
        // A unit waiting on a probe has finished running but is not settled yet.
        let probing = ticket
            .units
            .iter()
            .filter(|unit| unit.pending.is_some())
            .count();
        let progress = &ticket.progress;
        let mut running = format!("{} running", progress.running.len());
        if !progress.running.is_empty() {
            running = format!("{running} [{}]", progress.running.join(", "));
        }
        let mut reason = format!(
            "scope verification did not finish in time ({} of {} units unfinished: \
             {} still queued, {running}, {probing} waiting on a probe)",
            progress.total.saturating_sub(progress.finished) + probing,
            progress.total,
            progress.queued,
        );
        let failed: Vec<&verify_plan::UnitReport> = ticket
            .units
            .iter()
            .filter(|unit| unit.status == "failed")
            .collect();
        if !failed.is_empty() {
            reason.push('\n');
            reason.push_str(&failed_units_output(&failed));
        }
        return ScopeVerdict::Measured(GateOutcome::Errored { reason });
    }
    match ticket.verdict.as_deref() {
        Some("passed") => ScopeVerdict::Measured(GateOutcome::Passed),
        Some("nothing_ran") => ScopeVerdict::NothingRan,
        Some("failed") => {
            let failed: Vec<&verify_plan::UnitReport> = ticket
                .units
                .iter()
                .filter(|unit| unit.status == "failed")
                .collect();
            let exit_code = failed
                .first()
                .and_then(|unit| unit.exit_code)
                .and_then(|code| i32::try_from(code).ok())
                .unwrap_or(1);
            let output = failed_units_output(&failed);
            ScopeVerdict::Measured(GateOutcome::Failed { exit_code, output })
        }
        Some("errored") if time_ceiling_hit(ticket).is_some() => {
            let (secs, units) = time_ceiling_hit(ticket).unwrap_or((0, 0));
            ScopeVerdict::Measured(GateOutcome::Errored {
                reason: time_ceiling_reason(secs, units),
            })
        }
        // A unit the heavy broker never measured (exit 75/76): the machine, not the code. The reason
        // opens with the words the tree driver reads as load, so it waits and re-gates.
        Some("errored") if infra_units(ticket).next().is_some() => {
            let names: Vec<String> = infra_units(ticket)
                .map(|unit| unit.group.clone().unwrap_or_else(|| unit.argv.join(" ")))
                .collect();
            ScopeVerdict::Measured(GateOutcome::Errored {
                reason: format!(
                    "{}: the heavy broker did not measure {} (queue timeout or stall); nothing was measured",
                    super::runs::INFRA_MARKER,
                    names.join(", ")
                ),
            })
        }
        Some("superseded") => ScopeVerdict::Measured(GateOutcome::Errored {
            reason: "scope verification was superseded by a newer request of the same caller"
                .to_owned(),
        }),
        Some("inherited") => ScopeVerdict::Measured(GateOutcome::Errored {
            reason: "every red unit is inherited from a master incident; wait for it to close"
                .to_owned(),
        }),
        other => ScopeVerdict::Measured(GateOutcome::Errored {
            reason: format!(
                "scope verification ended {}",
                other.unwrap_or("without a verdict")
            ),
        }),
    }
}

/// The one sentence the feed carries when a final gate (a job's last item, a run) tried `verify
/// scope` instead of the full gate, so the owner can tell which gate measured the work. `subject`
/// names what was gated ("job 3 at item 2", "run 7").
pub fn scoped_final_note(subject: &str, verdict: &ScopeVerdict) -> String {
    use crate::gate::GateOutcome;

    match verdict {
        ScopeVerdict::Measured(GateOutcome::Passed) => format!(
            "{subject} was gated by `verify scope` over its diff instead of the full gate, and it passed; the full gate runs on the target after landing (gate_after_land)"
        ),
        ScopeVerdict::Measured(GateOutcome::Failed { exit_code, .. }) => format!(
            "{subject} was gated by `verify scope` over its diff instead of the full gate, and it failed with exit code {exit_code}"
        ),
        ScopeVerdict::Measured(GateOutcome::Errored { reason }) => format!(
            "{subject} was gated by `verify scope` over its diff instead of the full gate, but `verify scope` could not measure it: {reason}"
        ),
        ScopeVerdict::NothingRan => format!(
            "{subject}: the test map selects no group for its diff, so `verify scope` measured nothing here; the full gate runs on the target after landing (gate_after_land)"
        ),
        ScopeVerdict::Unavailable => format!(
            "{subject}: `verify scope` could not be submitted, so the full gate measures it"
        ),
    }
}

/// Gates a job item over its worktree's diff from its recorded base: `scope` of kind `test`,
/// cached, at autonomous priority. A ticket that does not finish within `wait` is an `Errored`
/// outcome, never a pass; the units it queued keep running and may still fill the cache. A request
/// that cannot be submitted at all is `Unavailable`, and the caller measures without the daemon instead.
/// `wait` counts from the submit, so time spent queued behind other work eats into it. The job gate no
/// longer uses this: it submits once and polls (`poll_job_scope`), so queue time never ends a job.
pub async fn gate_job_scope(
    executor: &Arc<Executor>,
    job_id: i64,
    worktree: &Path,
    wait: Duration,
) -> ScopeVerdict {
    gate_scope(executor, Caller::Job(job_id), worktree, wait).await
}

/// The `scope` gate behind `gate_job_scope`, for any daemon-side caller that names itself: the job
/// item gate as `Caller::Job`, the merge queue's gate before publish as `Caller::Merge`. The
/// caller's label is what lands in `verify_requests.caller`.
pub async fn gate_scope(
    executor: &Arc<Executor>,
    caller: Caller,
    worktree: &Path,
    wait: Duration,
) -> ScopeVerdict {
    gate_scope_ticketed(executor, caller, worktree, wait)
        .await
        .1
}

/// `gate_scope` that also returns the ticket it submitted (`None` when it was `Unavailable`), for a
/// caller that may need to cancel the units that ticket queued.
pub async fn gate_scope_ticketed(
    executor: &Arc<Executor>,
    caller: Caller,
    worktree: &Path,
    wait: Duration,
) -> (Option<i64>, ScopeVerdict) {
    gate_scope_with_files(executor, caller, worktree, wait, &[]).await
}

/// `gate_scope_ticketed` over the branch's own diff UNIONED with `extra_files`. The merge queue passes
/// the files master changed while the branch waited (a clean merge onto a moved master), so a break
/// the new master commits cause in what the branch touches is still measured. `ScopeArg::Scope`
/// already unions `files` with the base diff, so an empty slice is exactly `gate_scope_ticketed`.
pub async fn gate_scope_with_files(
    executor: &Arc<Executor>,
    caller: Caller,
    worktree: &Path,
    wait: Duration,
    extra_files: &[String],
) -> (Option<i64>, ScopeVerdict) {
    gate_scope_narrowing(executor, caller, worktree, wait, extra_files, false).await
}

/// `gate_scope_with_files` with the groups' `filters` applied, for a merge into an intermediate
/// branch (a tree's feature branch), which a whole gate measures later. A narrowed verdict records
/// no measured tree. Never for a land on the integration or release branch.
pub async fn gate_intermediate_scope_with_files(
    executor: &Arc<Executor>,
    caller: Caller,
    worktree: &Path,
    wait: Duration,
    extra_files: &[String],
) -> (Option<i64>, ScopeVerdict) {
    gate_scope_narrowing(executor, caller, worktree, wait, extra_files, true).await
}

async fn gate_scope_narrowing(
    executor: &Arc<Executor>,
    caller: Caller,
    worktree: &Path,
    wait: Duration,
    extra_files: &[String],
    narrow: bool,
) -> (Option<i64>, ScopeVerdict) {
    use crate::gate::GateOutcome;

    let pending = match submit_scope(executor, caller, worktree, extra_files, narrow).await {
        Ok(pending) => pending,
        Err(()) => return (None, ScopeVerdict::Unavailable),
    };
    let id = pending.ticket;
    let verdict = match wait_ticket(&executor.pool, id, wait).await {
        Ok(Some((ticket, _))) => {
            confirm_done(executor, &pending, &ticket, worktree).await;
            scope_outcome(&ticket)
        }
        Ok(None) => ScopeVerdict::Measured(GateOutcome::Errored {
            reason: format!("scope verification ticket {id} vanished"),
        }),
        Err(error) => ScopeVerdict::Measured(GateOutcome::Errored {
            reason: format!("could not read scope verification ticket {id}: {error}"),
        }),
    };
    (Some(id), verdict)
}

/// A scope ticket submitted and not yet answered. A job gate keeps it on its row (`jobs.scope_gate`,
/// as JSON) so a later tick, or a restarted daemon, polls the same ticket instead of submitting again.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct PendingScope {
    pub ticket: i64,
    /// The tree the worktree held when the ticket was submitted, for `confirm_measured_tree`.
    pub tree: Option<String>,
    /// Whether the plan came from a map the daemon could vouch for at submit time.
    pub trusted: bool,
    /// When (epoch ms) a unit was first seen out of the queue; `None` while the whole ticket is
    /// still queued. It tells a capacity wait from a measurement; it never ends the gate.
    pub started_ms: Option<i64>,
}

/// What one poll of a [`PendingScope`] found.
#[derive(Debug)]
pub enum ScopePoll {
    /// Not answered yet; carries the pending scope, to be stored again.
    Pending(PendingScope),
    Done(ScopeVerdict),
}

/// Submits the `scope` request of `gate_scope_with_files` and returns its ticket without waiting.
/// `Err(())` is `Unavailable`: nothing was queued. `narrow` applies the groups' `filters`.
async fn submit_scope(
    executor: &Arc<Executor>,
    caller: Caller,
    worktree: &Path,
    extra_files: &[String],
    narrow: bool,
) -> Result<PendingScope, ()> {
    let args = VerifyArgs {
        kind: Kind::Test,
        scope: ScopeArg::Scope,
        worktree: Some(worktree.to_string_lossy().into_owned()),
        files: (!extra_files.is_empty()).then(|| extra_files.to_vec()),
        base: None,
        wait: false,
        cover: false,
        task_id: None,
        groups: None,
        force: false,
    };
    // The merge queue's integration worktree can vanish right after its ticket
    // ends, so the confirmation is awaited here as well as detached in `submit`. Idempotent. The
    // tree is read before the submit, so it is the one the ticket is about to measure.
    let before = clean_tree(worktree, Instant::now() + OPERATION_TIMEOUT)
        .await
        .ok()
        .flatten();
    let submitted = submit_with(executor, caller, &args, narrow, GateTerms::default()).await;
    let (id, map_trusted) = match submitted {
        Ok(submitted) => submitted,
        Err(error) => {
            tracing::warn!(
                caller = %caller.label(),
                reason = error.message(),
                "scope verification could not be submitted; the caller takes the full gate"
            );
            return Err(());
        }
    };
    if let Err(error) = super::doomed::mark_run_gate(&executor.pool, id, &caller.label()).await {
        tracing::warn!(%error, ticket = id, "verify: cannot mark the run gate");
    }
    Ok(PendingScope {
        ticket: id,
        tree: before,
        // A narrowed run measured part of a group: nothing may confirm its tree.
        trusted: map_trusted && !narrow,
        started_ms: None,
    })
}

/// Records the tree a finished ticket measured. Only a map that was the root's at submit time may be
/// vouched for later; see `submit_checked`.
async fn confirm_done(
    executor: &Arc<Executor>,
    pending: &PendingScope,
    ticket: &Ticket,
    worktree: &Path,
) {
    if ticket.done
        && pending.trusted
        && let Some(tree) = pending.tree.clone()
    {
        confirm_measured_tree(
            executor.pool.clone(),
            pending.ticket,
            worktree.to_path_buf(),
            tree,
        )
        .await;
    }
}

/// Submits the job's `scope` request and returns its ticket without waiting for it.
/// `Err(verdict)` is `Unavailable`.
pub async fn submit_job_scope(
    executor: &Arc<Executor>,
    job_id: i64,
    worktree: &Path,
) -> Result<PendingScope, ScopeVerdict> {
    submit_caller_scope(executor, Caller::Job(job_id), worktree, &[]).await
}

/// `submit_job_scope` for an item that is not the job's last: the groups' `filters` narrow it, as
/// they narrow a tree leaf's gate, because the final job gate measures the whole later.
pub async fn submit_job_item_scope(
    executor: &Arc<Executor>,
    job_id: i64,
    worktree: &Path,
) -> Result<PendingScope, ScopeVerdict> {
    submit_scope(executor, Caller::Job(job_id), worktree, &[], true)
        .await
        .map_err(|()| ScopeVerdict::Unavailable)
}

/// `submit_job_scope` for any named caller, over the branch diff unioned with `extra_files`.
/// `Err(verdict)` is `Unavailable`.
pub async fn submit_caller_scope(
    executor: &Arc<Executor>,
    caller: Caller,
    worktree: &Path,
    extra_files: &[String],
) -> Result<PendingScope, ScopeVerdict> {
    submit_scope(executor, caller, worktree, extra_files, false)
        .await
        .map_err(|()| ScopeVerdict::Unavailable)
}

/// Polls a stored scope ticket until it answers. No elapsed time ends it: each running unit is
/// bounded by its own timeout and each probe wait by the budgets of the proof, so the ticket ends
/// by itself, exactly as in `poll_job_scope`.
pub async fn poll_scope_until_done(
    executor: &Arc<Executor>,
    mut pending: PendingScope,
    worktree: &Path,
    _run_limit: Duration,
) -> ScopeVerdict {
    use crate::gate::GateOutcome;

    let mut unread_slices = 0u32;
    loop {
        let ticket = pending.ticket;
        let (poll, read) = poll_slice(executor, pending, worktree, Duration::from_secs(30)).await;
        match poll {
            ScopePoll::Done(verdict) => return verdict,
            ScopePoll::Pending(next) => pending = next,
        }
        unread_slices = if read { 0 } else { unread_slices + 1 };
        if unread_slices >= MAX_UNREAD_SLICES {
            return ScopeVerdict::Measured(GateOutcome::Errored {
                reason: format!(
                    "scope verification ticket {ticket} could not be read for \
                     {MAX_UNREAD_SLICES} polls in a row"
                ),
            });
        }
    }
}

/// Polls of `poll_scope_until_done` that may find the ticket unreadable, one after another, before
/// it gives up: a busy database clears in a few, a broken one never does.
const MAX_UNREAD_SLICES: u32 = 20;

/// Reads a job's stored scope ticket for up to `slice` and says whether it answered. No elapsed
/// time ends the gate: a ticket that is not done stays `Pending` for as long as its units and
/// probes take. A ticket that cannot be read on this tick (a busy database) stays `Pending` too; a
/// missing one is an `Errored` outcome.
pub async fn poll_job_scope(
    executor: &Arc<Executor>,
    pending: PendingScope,
    worktree: &Path,
    slice: Duration,
    _run_limit: Duration,
) -> ScopePoll {
    poll_slice(executor, pending, worktree, slice).await.0
}

/// What one reading of `ticket` at `now_ms` makes of a pending scope: its verdict once the ticket is
/// done, `None` until then however long it has been. Only `started_ms` is updated.
pub(super) fn poll_step(
    pending: &mut PendingScope,
    ticket: &Ticket,
    now_ms: i64,
) -> Option<ScopeVerdict> {
    if ticket.done {
        return Some(scope_outcome(ticket));
    }
    if ticket.progress.finished > 0 || !ticket.progress.running.is_empty() {
        pending.started_ms.get_or_insert(now_ms);
    }
    None
}

/// [`poll_job_scope`], also saying whether the ticket could be read at least once during the slice.
async fn poll_slice(
    executor: &Arc<Executor>,
    mut pending: PendingScope,
    worktree: &Path,
    slice: Duration,
) -> (ScopePoll, bool) {
    use crate::gate::GateOutcome;

    let began = Instant::now();
    let mut read = false;
    loop {
        match read_ticket_with(&executor.pool, Some(executor), pending.ticket, true).await {
            Ok(Some((ticket, _))) => {
                read = true;
                if let Some(verdict) = poll_step(&mut pending, &ticket, now_ms()) {
                    confirm_done(executor, &pending, &ticket, worktree).await;
                    return (ScopePoll::Done(verdict), true);
                }
            }
            Ok(None) => {
                return (
                    ScopePoll::Done(ScopeVerdict::Measured(GateOutcome::Errored {
                        reason: format!("scope verification ticket {} vanished", pending.ticket),
                    })),
                    true,
                );
            }
            Err(error) => {
                tracing::warn!(%error, ticket = pending.ticket, "verify: cannot read a scope ticket");
            }
        }
        if began.elapsed() >= slice {
            return (ScopePoll::Pending(pending), read);
        }
        tokio::time::sleep(poll_delay(WAIT_POLL, began.elapsed())).await;
    }
}

/// Ends the still-queued units a verification ticket created, so they stop competing with a
/// measurement that replaced them. Units the ticket joined from another request are not its own and
/// are left alone.
pub async fn cancel_queued_units(
    pool: &SqlitePool,
    ticket: i64,
    reason: &str,
) -> sqlx::Result<u64> {
    verify_runs::cancel_queued(pool, ORIGIN_VERIFY, ticket, reason).await
}
