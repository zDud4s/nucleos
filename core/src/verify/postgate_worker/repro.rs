//! Reproducing the red at the culprit before it is reverted.
//!
//! A bisection names a culprit by elimination, and a gate run can fail for reasons that are not
//! the commit (a loaded machine, a flaky step). So before a revert is queued the failing step must
//! fail again at the culprit: one gate run at that sha (`Caller::Bisect`), whose failed units are
//! compared with the steps of the red. If the red does not come back, nothing is reverted and the
//! incident says "not reproduced".
//!
//! The run in flight is kept in memory, per project: a restart runs the reproduction again, which
//! is the safe side (it can only delay a revert, never make one).

use super::*;
use crate::verify::postgate::RedPhase;
use crate::verify::runs::{STATUS_FAILED, STATUS_PASSED};

/// Where the reproduction of a culprit stands.
pub(super) enum Repro {
    /// The failing step failed again at the culprit: the revert may go ahead.
    Reproduced,
    /// The run is still going (or was just launched): the step to report meanwhile.
    Pending(Step),
    /// The red did not come back at the culprit, or the run could not tell: do not revert.
    NotReproduced(String),
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum Held {
    Running(i64),
    Reproduced,
}

static HELD: LazyLock<Mutex<HashMap<(String, String), Held>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

fn held(project_id: &str, sha: &str) -> Option<Held> {
    HELD.lock()
        .unwrap_or_else(PoisonError::into_inner)
        .get(&(project_id.to_owned(), sha.to_owned()))
        .cloned()
}

fn hold(project_id: &str, sha: &str, value: Held) {
    HELD.lock()
        .unwrap_or_else(PoisonError::into_inner)
        .insert((project_id.to_owned(), sha.to_owned()), value);
}

fn release(project_id: &str, sha: &str) {
    HELD.lock()
        .unwrap_or_else(PoisonError::into_inner)
        .remove(&(project_id.to_owned(), sha.to_owned()));
}

/// The steps the red named, for the incident line.
fn step_names(state: &State) -> String {
    if state.red_groups.is_empty() {
        GATE_UNIT.to_owned()
    } else {
        state.red_groups.join(", ")
    }
}

/// Whether a failed unit of the reproduction run is one of the steps of the red. A red that named
/// no step, or a run whose failed units carry no group, is matched by any failure.
fn same_step(state: &State, ticket: &crate::verify::plan::Ticket) -> bool {
    let failed: Vec<_> = ticket
        .units
        .iter()
        .filter(|u| u.status == "failed")
        .collect();
    if failed.is_empty() {
        return false;
    }
    if state.red_groups.is_empty() || failed.iter().all(|unit| unit.group.is_none()) {
        return true;
    }
    failed.iter().any(|unit| match unit.group.as_deref() {
        Some(group) => state.red_groups.iter().any(|red| red == group),
        None => state.red_groups.iter().any(|red| red == GATE_UNIT),
    })
}

/// One action on the reproduction of `merge_sha`: start the run, follow it, or read its result.
pub(super) async fn reproduce(
    executor: &Arc<Executor>,
    project_id: &str,
    project_root: &Path,
    state: &State,
    merge_sha: &str,
) -> Repro {
    let pending = || {
        Repro::Pending(Step::Waiting {
            sha: merge_sha.to_owned(),
        })
    };
    match held(project_id, merge_sha) {
        Some(Held::Reproduced) => Repro::Reproduced,
        None => {
            let deadline = Instant::now() + git_exec::OPERATION_TIMEOUT;
            match submit_full(
                executor,
                project_id,
                Caller::Bisect,
                project_root,
                merge_sha,
                deadline,
                false,
            )
            .await
            {
                Ok(request) => {
                    hold(project_id, merge_sha, Held::Running(request));
                    pending()
                }
                Err(reason) => Repro::NotReproduced(format!(
                    "the failing step ({}) could not be re-run at the culprit: {reason}",
                    step_names(state)
                )),
            }
        }
        Some(Held::Running(request)) => {
            let ticket = match verify::read_ticket(&executor.pool, request).await {
                Ok(Some((ticket, _))) => ticket,
                Ok(None) => {
                    release(project_id, merge_sha);
                    return Repro::NotReproduced(format!(
                        "the re-run of {} at the culprit left no result",
                        step_names(state)
                    ));
                }
                Err(_) => return pending(),
            };
            if !ticket.done {
                return pending();
            }
            match ticket.verdict.as_deref().unwrap_or("") {
                STATUS_FAILED if same_step(state, &ticket) => {
                    hold(project_id, merge_sha, Held::Reproduced);
                    Repro::Reproduced
                }
                STATUS_FAILED => {
                    release(project_id, merge_sha);
                    Repro::NotReproduced(format!(
                        "the gate failed at the culprit, but not in the failing step ({})",
                        step_names(state)
                    ))
                }
                STATUS_PASSED => {
                    release(project_id, merge_sha);
                    // Either way nothing is reverted; the line must not claim a pass of a step
                    // the run skipped.
                    let covered = verify_postgate::red_commands(&executor.pool, project_id)
                        .await
                        .is_ok_and(|recorded| {
                            coverage::covered(RedPhase::Bisect, &recorded, &ticket.units)
                        });
                    Repro::NotReproduced(if covered {
                        format!(
                            "the failing step ({}) passed when re-run at the culprit",
                            step_names(state)
                        )
                    } else {
                        format!(
                            "the re-run at the culprit did not cover the failing step ({})",
                            step_names(state)
                        )
                    })
                }
                other => {
                    release(project_id, merge_sha);
                    Repro::NotReproduced(format!(
                        "the re-run of {} at the culprit ended without a verdict ({other:?})",
                        step_names(state)
                    ))
                }
            }
        }
    }
}

/// The red did not reproduce at the culprit: record it on the incident, tell the owner, free the
/// state. Marked as a failed revert so the same culprit is not tried again for ever.
pub(super) async fn drop_revert(
    executor: &Arc<Executor>,
    project_id: &str,
    _project_root: &Path,
    state: &State,
    note: &str,
) -> Step {
    let pool = &executor.pool;
    let Some(merge_sha) = state.revert_merge_sha.as_deref() else {
        return Step::Failed("a revert is pending without its culprit".to_owned());
    };
    release(project_id, merge_sha);
    if let Some(row) = incident::live_master_red(pool, project_id).await {
        incident::record_not_reproduced(pool, row, note).await;
    }
    let summary = format!(
        "post-merge gate on {target}: NOT reproduced at {}: {note}. Nothing was reverted and no \
         correction branch was made; check {target} before acting.",
        short(merge_sha),
        target = state.target
    );
    let step = revert::settle_failed_revert(
        pool,
        project_id,
        merge_sha,
        &summary,
        format!("not reproduced: {note}"),
        incident::RevertEnd::Failed,
    )
    .await;
    // After the settle: the failure marker needed the live row.
    incident::close_not_reproduced(pool, project_id, note).await;
    step
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_held_run_is_per_project_and_sha_and_can_be_released() {
        let (p, s) = ("repro-held-project", "abc123");
        assert_eq!(held(p, s), None);
        hold(p, s, Held::Running(7));
        assert_eq!(held(p, s), Some(Held::Running(7)));
        assert_eq!(held("other", s), None);
        hold(p, s, Held::Reproduced);
        assert_eq!(held(p, s), Some(Held::Reproduced));
        release(p, s);
        assert_eq!(held(p, s), None);
    }
}
