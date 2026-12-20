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
        let mut reason = format!(
            "scope verification did not finish in time ({} of {} units still queued)",
            ticket.progress.queued, ticket.progress.total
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
/// `wait` counts from the submit, so time spent queued behind other work eats into it.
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
    use crate::gate::GateOutcome;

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
    let (id, map_trusted) = match submit_checked(executor, caller, &args).await {
        Ok(submitted) => submitted,
        Err(error) => {
            tracing::warn!(
                caller = %caller.label(),
                reason = error.message(),
                "scope verification could not be submitted; the caller takes the full gate"
            );
            return (None, ScopeVerdict::Unavailable);
        }
    };
    if let Err(error) = super::doomed::mark_run_gate(&executor.pool, id, &caller.label()).await {
        tracing::warn!(%error, ticket = id, "verify: cannot mark the run gate");
    }
    let verdict = match wait_ticket(&executor.pool, id, wait).await {
        Ok(Some((ticket, _))) => {
            // Only a map that was the root's at submit time may be vouched for later; see
            // `submit_checked`.
            if ticket.done
                && map_trusted
                && let Some(tree) = before
            {
                confirm_measured_tree(executor.pool.clone(), id, worktree.to_path_buf(), tree)
                    .await;
            }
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
