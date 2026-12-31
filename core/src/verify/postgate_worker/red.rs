//! Handling of an open red of the post-merge gate: following the recheck or bisect probe in
//! flight, stepping the bisection, and reporting the verdict with its feed line.

use super::*;
use crate::verify::bisect::{Bisection, Candidate, Next};
use crate::verify::flaky::{self as verify_flaky, Rerun};
use crate::verify::postgate::RedPhase;
use crate::verify::runs::{STATUS_FAILED, STATUS_PASSED};

/// One action on the red being handled: follow the check or probe in flight, or start the next.
/// Everything it needs is in `state`, so a restart lands here and picks up where it stopped.
pub(super) async fn handle_red(
    executor: &Arc<Executor>,
    project_id: &str,
    project_root: &Path,
    state: &State,
) -> Step {
    let pool = &executor.pool;
    let deadline = Instant::now() + git_exec::OPERATION_TIMEOUT;
    let (Some(phase), Some(red_sha)) = (state.red_phase, state.red_sha.as_deref()) else {
        return Step::Failed("a red is being handled without its sha".to_owned());
    };

    // A check or probe is claimed: follow its ticket, or submit it if the daemon died before the
    // ticket was stored.
    if let Some(sha) = state.probe_sha.as_deref() {
        let Some(request) = state.probe_request_id else {
            return launch_probe(executor, project_id, project_root, phase, sha, deadline).await;
        };
        let ticket = match verify::read_ticket(pool, request).await {
            Ok(Some((ticket, _))) => ticket,
            // Nothing can be learned from a ticket that is gone: the probe could not tell.
            Ok(None) => return settle(pool, project_id, phase, sha, "").await,
            Err(error) => return Step::Failed(format!("cannot read ticket {request}: {error}")),
        };
        if !ticket.done {
            return Step::Waiting {
                sha: sha.to_owned(),
            };
        }
        // A stall-only failure measured nothing: the recheck is unfinished, the probe skipped.
        let status = if matches!(phase, RedPhase::Bisect) {
            // A probe whose gate selected nothing measured nothing: it must not read as green.
            stall::judged_probe_status(ticket.verdict.as_deref(), &ticket.units)
        } else {
            stall::judged_status(ticket.verdict.as_deref(), &ticket.units)
        };
        if matches!(phase, RedPhase::FlakeCheck)
            && verify_flaky::rerun_verdict(status) == Rerun::Red
            && !state.red_superseded()
        {
            // Confirmed (the tip gate and this recheck both failed): open the incident now, with what the failing units
            // named. A crash before `begin_bisect` repeats this on the next pass: the ticket is
            // still there.
            let failures = incident::failures_of_ticket(&ticket);
            if let Err(reason) =
                incident::ensure_incident(pool, project_id, project_root, state, Some(&failures))
                    .await
            {
                tracing::warn!(project = project_id, %reason, "postgate: cannot open the incident");
            }
            // A failed format step also opens its `fmt:` ticket, at the same confirmed red.
            incident::open_fmt_tickets(pool, project_id, state, &ticket).await;
        }
        // A pass that never re-ran a failed target says nothing about it: the red stands.
        let recorded = match verify_postgate::red_commands(pool, project_id).await {
            Ok(recorded) => recorded,
            Err(error) => return Step::Failed(format!("cannot read the red commands: {error}")),
        };
        let judged = coverage::judge(phase, status, &recorded, &ticket.units);
        if judged != status {
            tracing::warn!(
                project = project_id,
                sha,
                ticket = request,
                "postgate: the re-run passed without covering what failed; the pass is ignored"
            );
        }
        return settle(pool, project_id, phase, sha, judged).await;
    }

    match phase {
        RedPhase::FlakeCheck => {
            let claimed = verify_postgate::claim_probe(pool, project_id, red_sha).await;
            match claimed {
                Ok(true) => {
                    launch_probe(executor, project_id, project_root, phase, red_sha, deadline).await
                }
                Ok(false) => Step::Waiting {
                    sha: red_sha.to_owned(),
                },
                Err(error) => Step::Failed(format!("cannot claim the recheck: {error}")),
            }
        }
        RedPhase::Bisect => {
            bisect_step(executor, project_id, project_root, state, red_sha, deadline).await
        }
    }
}

/// Submits the check or probe already claimed for `sha` and stores its ticket. A launch that fails
/// settles as inconclusive: nothing was measured, the same as `git bisect skip`.
async fn launch_probe(
    executor: &Arc<Executor>,
    project_id: &str,
    project_root: &Path,
    phase: RedPhase,
    sha: &str,
    deadline: Instant,
) -> Step {
    let pool = &executor.pool;
    let caller = match phase {
        RedPhase::FlakeCheck => Caller::FlakeCheck,
        RedPhase::Bisect => Caller::Bisect,
    };
    let request = match submit_full(
        executor,
        project_id,
        caller,
        project_root,
        sha,
        deadline,
        false,
    )
    .await
    {
        Ok(id) => id,
        Err(reason) => {
            tracing::warn!(project = project_id, sha, %reason, "postgate: probe not launched");
            return settle(pool, project_id, phase, sha, "").await;
        }
    };
    match verify_postgate::set_probe_request(pool, project_id, sha, request).await {
        Ok(true) => match phase {
            RedPhase::FlakeCheck => Step::Recheck {
                sha: sha.to_owned(),
                request,
            },
            RedPhase::Bisect => Step::Probe {
                sha: sha.to_owned(),
                request,
            },
        },
        // Settled by someone else between submit and now; the next tick reads it.
        Ok(false) => Step::Waiting {
            sha: sha.to_owned(),
        },
        Err(error) => Step::Failed(format!("cannot store ticket {request}: {error}")),
    }
}

/// Records how the check or probe of `sha` ended; `status` is the ticket's verdict, empty when
/// there was none. A refused write means someone else settled it, and the next tick reads that.
async fn settle(
    pool: &sqlx::SqlitePool,
    project_id: &str,
    phase: RedPhase,
    sha: &str,
    status: &str,
) -> Step {
    let waiting = || Step::Waiting {
        sha: sha.to_owned(),
    };
    match phase {
        RedPhase::FlakeCheck => {
            // A pass clears the red; only a second `failed` confirms it. A recheck that ended
            // without a verdict (errored, timed out) proves nothing either way: no incident, no
            // bisection, and the tip is gated again through the unmeasured-retry path.
            match verify_flaky::rerun_verdict(status) {
                Rerun::Flaky => match verify_postgate::flake_green(pool, project_id, sha).await {
                    Ok(true) => {
                        watchdog::clear_gate_taint(project_id);
                        Step::Flaky(sha.to_owned())
                    }
                    Ok(false) => waiting(),
                    Err(error) => Step::Failed(format!("cannot record the flake: {error}")),
                },
                Rerun::Red => match verify_postgate::begin_bisect(pool, project_id, sha).await {
                    Ok(true) => Step::Confirmed(sha.to_owned()),
                    Ok(false) => waiting(),
                    Err(error) => Step::Failed(format!("cannot begin the bisection: {error}")),
                },
                Rerun::Inconclusive => {
                    match verify_postgate::flake_unfinished(pool, project_id, sha).await {
                        Ok(true) => Step::Abandoned {
                            sha: sha.to_owned(),
                            reason: "gate did not finish".to_owned(),
                        },
                        Ok(false) => waiting(),
                        Err(error) => {
                            Step::Failed(format!("cannot record the unfinished gate: {error}"))
                        }
                    }
                }
            }
        }
        RedPhase::Bisect => {
            let probe = match status {
                STATUS_PASSED => Probe::Green,
                STATUS_FAILED => Probe::Red,
                _ => Probe::Inconclusive,
            };
            match verify_postgate::record_probe(pool, project_id, sha, probe).await {
                Ok(true) => Step::Probed {
                    sha: sha.to_owned(),
                    probe,
                },
                Ok(false) => waiting(),
                Err(error) => Step::Failed(format!("cannot record the probe: {error}")),
            }
        }
    }
}

/// The bisection has no probe in flight: rebuild it from the stored probes and either claim the
/// next sha to probe or report the verdict. Without a green base, or when git cannot list the
/// range, there is nothing to bisect and the red is reported as inconclusive.
async fn bisect_step(
    executor: &Arc<Executor>,
    project_id: &str,
    project_root: &Path,
    state: &State,
    red_sha: &str,
    deadline: Instant,
) -> Step {
    let pool = &executor.pool;
    if !state.red_superseded()
        && let Err(reason) =
            incident::ensure_incident(pool, project_id, project_root, state, None).await
    {
        tracing::warn!(project = project_id, %reason, "postgate: cannot open the incident");
    }
    let inconclusive = || Verdict::Inconclusive {
        candidates: Vec::new(),
        also_suspect: Vec::new(),
    };
    let Some(base) = state.red_base_sha.as_deref() else {
        return report_red(
            executor,
            project_id,
            project_root,
            state,
            red_sha,
            inconclusive(),
        )
        .await;
    };
    let commits = match git_exec::first_parent_commits(project_root, base, red_sha, deadline).await
    {
        Ok(commits) => commits,
        Err(reason) => {
            tracing::warn!(project = project_id, %reason, "postgate: cannot list the range");
            return report_red(
                executor,
                project_id,
                project_root,
                state,
                red_sha,
                inconclusive(),
            )
            .await;
        }
    };
    let mut bisection = Bisection::new(
        commits
            .into_iter()
            .map(|(sha, changes_map)| Candidate { sha, changes_map })
            .collect(),
    );
    for (sha, probe) in &state.probes {
        if let Err(error) = bisection.record(sha, *probe) {
            tracing::warn!(
                project = project_id,
                ?error,
                "postgate: stored probe ignored"
            );
        }
    }
    match bisection.next() {
        Next::Done(verdict) => {
            report_red(executor, project_id, project_root, state, red_sha, verdict).await
        }
        Next::Probe(sha) => {
            let claimed = verify_postgate::claim_probe(pool, project_id, &sha).await;
            match claimed {
                Ok(true) => {
                    let phase = RedPhase::Bisect;
                    launch_probe(executor, project_id, project_root, phase, &sha, deadline).await
                }
                Ok(false) => Step::Waiting { sha },
                Err(error) => Step::Failed(format!("cannot claim the probe: {error}")),
            }
        }
    }
}

/// Stores `verdict` and tells the owner, in one transaction (`verify_postgate::report`). With the
/// project's `revert_on_red` on, a culprit that is not already being reverted also starts its
/// revert in that same transaction (`verify_postgate::report_with_revert`), and the line says so.
/// With it off, and for every other verdict, the line and the state are those of a plain red.
async fn report_red(
    executor: &Arc<Executor>,
    project_id: &str,
    project_root: &Path,
    state: &State,
    red_sha: &str,
    verdict: Verdict,
) -> Step {
    let pool = &executor.pool;
    let deadline = Instant::now() + git_exec::OPERATION_TIMEOUT;
    // The gate's own signals are consumed with this red, whatever it concludes.
    let tainted = watchdog::gate_tainted(project_id);
    watchdog::clear_gate_taint(project_id);
    let (verdict, unattributed) = unattribute(verdict, state, tainted);
    // A later green already ended this red's blocking effect: the incident is closed and stays so,
    // and nothing is reverted. Only the culprit is reported.
    let superseded = state.red_superseded();
    let incident_row = if superseded {
        None
    } else {
        match incident::ensure_incident(pool, project_id, project_root, state, None).await {
            Ok(row) => {
                let row =
                    incident::record_verdict(pool, row, project_root, &verdict, deadline).await;
                Some(match unattributed {
                    Some(reason) => incident::record_unattributed(pool, row, reason).await,
                    None => row,
                })
            }
            Err(reason) => {
                tracing::warn!(project = project_id, %reason, "postgate: cannot update the incident");
                None
            }
        }
    };
    let base = state.red_base_sha.as_deref();
    let reverting = !superseded
        && matches!(verdict, Verdict::Culprit { .. })
        && crate::project::rules::autopilot(project_id).is_ok_and(|rules| rules.revert_on_red);
    // A culprit always comes with a base (no base reports inconclusive); the check keeps the line
    // and the state in step should that ever change.
    let in_flight = reverting && state.revert_in_flight();
    // `report_inner` starts no revert for a culprit it already holds (`repeats`); say so up front so
    // that the incident is never claimed for a revert that will not start.
    let repeats = matches!(&verdict, Verdict::Culprit { sha, .. } if state.culprit_sha.as_deref() == Some(sha));
    let mut start_revert = reverting && base.is_some() && !in_flight && !repeats;
    let mut held_by = None;
    if start_revert && let Some(row) = incident_row.as_ref() {
        // BEFORE the revert. The claim is its own transaction (`BEGIN IMMEDIATE` in the
        // store), so it cannot share the one in `report_with_revert`; a crash between the two is
        // repaired by `incident::takeover_step`, which finds the gate's own claim without a revert.
        match incident::claim_for_revert(pool, project_id, project_root, state, row).await {
            // `Unknown` is the fail-open path: the revert goes ahead without a claim.
            incident::RevertRight::Mine | incident::RevertRight::Unknown => {}
            incident::RevertRight::HeldBy { incident, who } => {
                start_revert = false;
                held_by = Some((incident, who));
            }
        }
    }
    let mut summary = match (&verdict, base) {
        (Verdict::Culprit { sha, also_suspect }, Some(base)) if start_revert => {
            reverting_summary(&state.target, red_sha, base, sha, also_suspect)
        }
        _ => red_summary(&state.target, red_sha, base, &verdict),
    };
    if superseded {
        let green = state.last_green_sha.as_deref().unwrap_or("unknown");
        summary.push_str(&format!(
            " A later gate already went green at {}, so the target is not blocked by this red \
             and nothing is reverted: this only names the culprit.",
            short(green)
        ));
    } else if let Some(reason) = unattributed {
        let rerun = verify_postgate::schedule_rerun(pool, project_id, red_sha)
            .await
            .unwrap_or(false);
        summary.push_str(&format!(
            " UNATTRIBUTED red: {reason}, so no culprit is named and nothing is reverted.{}",
            if rerun {
                " The gate will re-run on this tip when the machine is idle."
            } else {
                " The re-run budget of this tip is spent."
            }
        ));
    }
    if let Some((incident, who)) = &held_by {
        summary.push_str(&format!(
            " Incident #{incident} is held by {who}, so the fix is theirs; the daemon reverts only \
             if that claim lapses while the target's tip is still the red one."
        ));
    }
    if in_flight {
        summary.push_str(" A revert started earlier is still in flight, so none was queued.");
    }
    let reported = if start_revert {
        verify_postgate::report_with_revert(pool, project_id, red_sha, &verdict, &summary).await
    } else {
        verify_postgate::report(pool, project_id, red_sha, &verdict, &summary).await
    };
    match reported {
        Ok(true) => Step::Reported {
            sha: red_sha.to_owned(),
            verdict,
        },
        Ok(false) => Step::Waiting {
            sha: red_sha.to_owned(),
        },
        Err(error) => Step::Failed(format!("cannot report the red: {error}")),
    }
}

/// A culprit named from a measurement that cannot be trusted is not a culprit: any inconclusive
/// probe (the elimination then leans on probes that measured nothing - ticket #906 reverted the
/// wrong tip that way) or a gate run after the idle hold gave up, or past the watchdog cap, turns it
/// into an inconclusive verdict naming the former culprit as a candidate only. Returns the verdict
/// to report and, when it was downgraded, why.
pub(super) fn unattribute(
    verdict: Verdict,
    state: &State,
    tainted: bool,
) -> (Verdict, Option<&'static str>) {
    let Verdict::Culprit { sha, also_suspect } = verdict else {
        return (verdict, None);
    };
    let reason = if state
        .probes
        .iter()
        .any(|(_, probe)| matches!(probe, Probe::Inconclusive))
    {
        "a bisect probe was inconclusive"
    } else if tainted {
        "the gate ran after the idle hold gave up or overran the watchdog cap"
    } else {
        return (Verdict::Culprit { sha, also_suspect }, None);
    };
    (
        Verdict::Inconclusive {
            candidates: vec![sha],
            also_suspect,
        },
        Some(reason),
    )
}

/// The feed line for a red target. It always says that nothing was reverted: the owner decides.
fn red_summary(target: &str, red: &str, base: Option<&str>, verdict: &Verdict) -> String {
    let head = format!("post-merge gate red on {target} at {}", short(red));
    let Some(base) = base else {
        return format!("{head}: no green commit to bisect from. Nothing was reverted.");
    };
    let range = format!("range {}..{}", short(base), short(red));
    let suspects = |also: &[String]| {
        if also.is_empty() {
            String::new()
        } else {
            format!(" (also suspect: {})", short_list(also))
        }
    };
    match verdict {
        Verdict::Culprit { sha, also_suspect } => format!(
            "{head}: culprit {}{}; {range}. Nothing was reverted.",
            short(sha),
            suspects(also_suspect)
        ),
        Verdict::Inconclusive {
            candidates,
            also_suspect,
        } if !candidates.is_empty() => format!(
            "{head}: bisection inconclusive, candidates {}{}; {range}. Nothing was reverted.",
            short_list(candidates),
            suspects(also_suspect)
        ),
        Verdict::Inconclusive { .. } | Verdict::NoCandidates => format!(
            "{head}: bisection inconclusive, the range could not be narrowed; {range}. \
             Nothing was reverted."
        ),
    }
}
