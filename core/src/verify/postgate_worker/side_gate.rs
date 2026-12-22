//! The tip gate that runs beside an open red investigation.
//!
//! While a red is handled (the flake check of the red sha, then the bisect, each a full suite) the
//! land target keeps moving, and the tip that fixes the red must not wait for the investigation to
//! end. So the worker keeps gating the newest tip of the target, in the gate slot
//! (`running_sha`) the investigation does not use: at most the investigation's one unit (the
//! `probe_sha` slot) plus this one, and both go through `verify::submit`, so the heavy broker's
//! suites cap holds for them like for any gate.
//!
//! The first tip that goes green is published as green exactly like a normal green (the sha is
//! `last_green_sha`, which promotion and the push-when-green automation read), and it supersedes
//! the red's blocking effect (`postgate::finish_green`); the investigation goes on and only names
//! the culprit, never touching `last_green_sha` again. A tip gate that goes red is dropped without
//! a verdict: the target is red already, and the investigation owns that story. Batches
//! (`batch_hold`'s interval and idle rules) apply to this gate like to any new one.

use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Instant;

use super::{
    Step, batch_hold, cover_evidence, give_up, launch, short, stall, target_tip, verify,
    verify_batch, verify_postgate, watchdog,
};
use crate::config::AutopilotRules;
use crate::execution::git_exec;
use crate::execution::land;
use crate::verify::batch::{Commit, Decision, TargetState};
use crate::verify::exec::Executor;
use crate::verify::postgate::State;

/// Follows the tip gate running beside the red. `None` means "nothing to report this tick": the
/// ticket is still running, so the investigation gets the tick.
pub(super) async fn follow(
    executor: &Arc<Executor>,
    project_id: &str,
    project_root: &Path,
    state: &State,
    sha: &str,
    deadline: Instant,
) -> Option<Step> {
    let pool = &executor.pool;
    let Some(request) = state.running_request_id else {
        // Started but never submitted (a crash between the two): submit it now.
        return Some(launch(executor, project_id, project_root, sha, deadline, true).await);
    };
    let ticket = match verify::read_ticket(pool, request).await {
        Ok(Some((ticket, _))) => ticket,
        Ok(None) => {
            return Some(
                give_up(pool, project_id, sha, format!("ticket {request} vanished")).await,
            );
        }
        Err(error) => {
            return Some(Step::Failed(format!(
                "cannot read ticket {request}: {error}"
            )));
        }
    };
    if !ticket.done {
        return None;
    }
    match ticket.verdict.as_deref() {
        Some("passed") => Some(
            match verify_postgate::finish_green(pool, project_id, sha).await {
                Ok(_) => {
                    watchdog::clear_gate_taint(project_id);
                    Step::Green(sha.to_owned())
                }
                Err(error) => Step::Failed(format!("cannot record the green: {error}")),
            },
        ),
        Some("failed") => {
            // A stall-only failure measured nothing: drop it as unmeasured so the tip is gated
            // once more, instead of being given up for good like a real red.
            let stalled = stall::judged_status(Some("failed"), &ticket.units).is_empty();
            let reason = if stalled {
                format!("ticket {request}: every failed unit was stalled")
            } else {
                "red while an investigation is open".to_owned()
            };
            tracing::info!(
                project = project_id,
                sha = short(sha),
                stalled,
                "postgate: tip gate beside the red failed too; the investigation carries on"
            );
            let dropped = if stalled {
                verify_postgate::abandon_unmeasured(pool, project_id, sha).await
            } else {
                verify_postgate::abandon(pool, project_id, sha).await
            };
            Some(match dropped {
                Ok(_) => Step::Abandoned {
                    sha: sha.to_owned(),
                    reason,
                },
                Err(error) => Step::Failed(format!("cannot drop the gate for {sha}: {error}")),
            })
        }
        other => {
            let reason = format!("ticket {request} ended without a verdict ({other:?})");
            tracing::warn!(project = project_id, sha, %reason, "postgate: tip gate measured nothing");
            Some(
                match verify_postgate::abandon_unmeasured(pool, project_id, sha).await {
                    Ok(_) => Step::Abandoned {
                        sha: sha.to_owned(),
                        reason,
                    },
                    Err(error) => {
                        Step::Failed(format!("cannot abandon the gate for {sha}: {error}"))
                    }
                },
            )
        }
    }
}

/// Starts a gate on the target's newest tip beside the red, when `decide` says the tip needs one.
/// `None` means "no gate to start": the investigation gets the tick. Anything that goes wrong
/// reading the target is also `None` (the investigation must not stall on it), logged.
pub(super) async fn start(
    executor: &Arc<Executor>,
    project_id: &str,
    project_root: &Path,
    state: &State,
    rules: &AutopilotRules,
    deadline: Instant,
) -> Option<Step> {
    let pool = &executor.pool;
    let target = match land::integration_branch(pool, project_id, project_root, deadline).await {
        Ok(branch) => branch,
        Err(error) => {
            tracing::warn!(project = project_id, %error, "postgate: no land target for the tip gate");
            return None;
        }
    };
    // After a change of land target the stored shas describe another branch.
    if state.target != target.as_str() {
        return None;
    }
    let tip = match target_tip(project_root, target.as_str(), deadline).await {
        Ok(tip) => tip,
        Err(error) => {
            tracing::warn!(project = project_id, %error, "postgate: cannot read the tip for the tip gate");
            return None;
        }
    };
    // The red sha is the investigation's own: its re-run is `handle_red`'s, never a second gate.
    if state.red_sha.as_deref() == Some(tip.as_str())
        || state.probe_sha.as_deref() == Some(tip.as_str())
    {
        return None;
    }
    let retry = state.unmeasured_retry_due(&tip);
    let view = TargetState {
        tip: &tip,
        last_green: state.last_green_sha.as_deref(),
        last_attempted: state.last_attempted_sha.as_deref().filter(|_| !retry),
        running: false,
    };
    // The cover rule is the same as for any tip. A cover is not applied while the red is open (it
    // would move the gate's bookkeeping under the investigation), so it only spares the gate.
    let evidence = cover_evidence(pool, project_id, project_root, state, &tip, deadline).await;
    let since_green = [Commit {
        sha: tip.clone(),
        covered: evidence.is_some(),
    }];
    let Decision::Start(batch) = verify_batch::decide(&view, &since_green) else {
        return None;
    };
    if let Some(held) = batch_hold(
        pool,
        project_id,
        project_root,
        target.as_str(),
        &batch.tip,
        rules,
    )
    .await
    {
        // A calm-rule hold (already logged and written to the feed by `batch_hold`) only defers
        // this tip gate: returning it would starve the investigation of every tick. A failure to
        // read the state is still the tick's step.
        return match held {
            Step::Held { .. } => None,
            other => Some(other),
        };
    }
    match verify_postgate::start_beside_red(pool, project_id, target.as_str(), &batch.tip).await {
        Ok(true) => Some(
            launch(
                executor,
                project_id,
                project_root,
                &batch.tip,
                deadline,
                true,
            )
            .await,
        ),
        Ok(false) => None,
        Err(error) => Some(Step::Failed(format!("cannot start the tip gate: {error}"))),
    }
}

/// Runs git in `repo`, with what is left of `deadline`.
async fn git(
    repo: &Path,
    args: &[&str],
    deadline: Instant,
) -> Result<git_exec::CommandResult, String> {
    let budget = deadline.saturating_duration_since(Instant::now());
    if budget.is_zero() {
        return Err("the request ran out of time before git could answer".to_owned());
    }
    let args: Vec<&OsStr> = args.iter().map(|arg| OsStr::new(*arg)).collect();
    git_exec::run_git(repo, &args, budget).await
}

/// Prepares the tip gate's own worktree (`postgate_tip_worktree`) at `sha`: a second tree next to
/// the postgate one, because the investigation's probes keep using that one while this gate runs.
/// A tree left by an earlier tip gate is moved to `sha` and cleaned; a missing one is created.
pub(super) async fn prepare_tip_tree(
    project_root: &Path,
    sha: &str,
    deadline: Instant,
) -> Result<PathBuf, String> {
    let path = verify_postgate::postgate_tip_worktree(project_root);
    let shown = path.to_string_lossy().into_owned();
    if path.join(".git").exists() {
        let checkout = git(&path, &["checkout", "--detach", "--force", sha], deadline).await?;
        if !checkout.succeeded() {
            return Err(format!(
                "cannot move the tip worktree to {sha}: {}",
                checkout.output_tail
            ));
        }
        let clean = git(&path, &["clean", "-fdxq"], deadline).await?;
        if !clean.succeeded() {
            return Err(format!(
                "cannot clean the tip worktree: {}",
                clean.output_tail
            ));
        }
        return Ok(path);
    }
    if path.exists() {
        return Err(format!("{shown} exists and is not a git worktree"));
    }
    // A registration whose directory is gone would make `add` refuse the path.
    let _ = git(project_root, &["worktree", "prune"], deadline).await?;
    let added = git(
        project_root,
        &["worktree", "add", "--detach", "--force", &shown, sha],
        deadline,
    )
    .await?;
    if !added.succeeded() {
        return Err(format!(
            "cannot create the tip worktree: {}",
            added.output_tail
        ));
    }
    Ok(path)
}
