//! The post-merge gate worker.
//!
//! `tick` is one stateless pass over the project roster. Everything it needs lives in
//! `postgate_state` and `verify_requests`, so resuming after a restart is simply the next tick.
//! A project is touched only when its rules set `gate_after_land`; for every other project the
//! tick reads the rules file and stops, which is the default for all of them.
//!
//! The gate it runs is the full one (`verify` scope `full`, the project's `gate_command`), as
//! `Caller::Postgate` at `PRIORITY_POSTGATE`, in the `postgate-<project>` worktree checked out at the land
//! target's tip. The cache is never consulted.
//!
//! A red is handled in two persisted phases, one action per tick, and by default nothing is
//! reverted (the revert is opt-in, below). First the same sha is checked again
//! (`Caller::FlakeCheck`): if it passes the red was
//! not the target's, the sha counts green and nobody is told. Otherwise the first-parent commits of
//! `(last green, red]` are bisected with `verify_bisect`, one full probe per step
//! (`Caller::Bisect`), and the outcome goes to the owner as one `postgate_red` feed line. A probe
//! left running is followed from its stored ticket, never submitted again. While a red is being
//! handled the newest tip of the target keeps being gated, one gate beside the investigation
//! (`side_gate`): the first tip that goes green is published like any green, even while the bisect
//! still runs, and the bisect then only names the culprit.
//!
//! With the project's `revert_on_red` on, a culprit is also reverted: the report starts
//! the revert in the same transaction, the next ticks queue it as an `Op::Revert` and follow its
//! ticket, and once the queue has published it `fix/<source>-<sha7>` is built on top of it. The
//! correction run on that branch is opened by `run_correction_loop`, which holds an `AppState`.
//!
//! The `master-red` incident (task claims, `incident.rs`) mirrors the red for sessions, runs and the
//! land gate. It is opened when the red is confirmed, claimed by the gate before the revert starts,
//! respected when another live owner holds it (the report then starts no revert), taken over by
//! `incident::takeover_step` once that owner lets go (which then starts the skipped revert, once per
//! culprit: a revert that failed for real marks the incident and is not repeated), and closed by
//! `incident::close_if_green` when the gate is green on a descendant of the red. The correction run
//! never reads or writes it.
//!
//! A gate that would only repeat a proof is spared. When a new tip appears, the tick asks
//! whether a daemon `verify` already passed on that tip's exact tree over the last full green or the
//! last covered tip (`verify::covering_request`); if so the tip is recorded as covered, with one
//! feed line, and no gate runs. A cover never moves `last_green_sha`, so a later red still bisects
//! from the last COMPLETE green. The check lives in the tick and not on the merge path: the proof
//! may arrive before or after the land, it works with `gate_before_publish` off, and it adds
//! nothing to the queue's critical path. Two opt-in calm rules (`postgate_min_interval_mins`,
//! `postgate_idle_command`) hold only the start of a NEW batch gate, never a recheck, a bisection
//! or a revert.

use std::collections::HashMap;
use std::path::Path;
use std::sync::{Arc, LazyLock, Mutex, PoisonError};
use std::time::{Duration, Instant};

use crate::execution::git_exec;
use crate::execution::land;
use crate::execution::vcs::{self, Branch, CommitSha, Op, Origin};
use crate::verify::batch::{self as verify_batch, Commit, Decision, TargetState};
use crate::verify::bisect::{Bisection, Candidate, Next, Probe, Verdict};
use crate::verify::exec::Executor;
use crate::verify::flaky::{self as verify_flaky, Rerun};
use crate::verify::plan::{Kind, ScopeArg};
use crate::verify::postgate::{self as verify_postgate, RedPhase, State};
use crate::verify::runs::{STATUS_FAILED, STATUS_PASSED};
use crate::verify::{self, Caller, VerifyArgs};

mod automation_emit;
mod correction;
#[cfg(test)]
mod correction_backoff;
mod incident;
mod promotion;
mod repro;
mod revert;
mod side_gate;
#[cfg(test)]
mod side_gate_tests;
mod stall;
pub(crate) mod watchdog;

pub use self::correction::*;
use self::revert::*;

/// How often the loop looks at the roster.
pub const POSTGATE_POLL: Duration = Duration::from_secs(30);

/// A cached tip is re-read with git at least this often, whatever the ref files say.
const TIP_RECHECK: Duration = Duration::from_secs(600);

/// A ref file touched less than this long ago is not trusted as unchanged: a loose ref is always
/// 41 bytes, so its mtime is the only signal and a second write inside one timestamp tick would
/// be invisible.
const TIP_SETTLE: Duration = Duration::from_secs(2);

/// What `stat` says about the two files a branch tip can live in. `None` inside means the file is
/// absent, which is normal (a packed ref has no loose file).
#[derive(Debug, Clone, PartialEq, Eq)]
struct RefFingerprint {
    loose: Option<(std::time::SystemTime, u64)>,
    packed: Option<(std::time::SystemTime, u64)>,
}

struct CachedTip {
    fingerprint: RefFingerprint,
    sha: String,
    read_at: Instant,
}

static TIP_CACHE: LazyLock<Mutex<HashMap<(String, String), CachedTip>>> =
    LazyLock::new(Default::default);

fn stat_of(path: &Path) -> Result<Option<(std::time::SystemTime, u64)>, ()> {
    match std::fs::metadata(path) {
        Ok(meta) => Ok(Some((meta.modified().map_err(|_| ())?, meta.len()))),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(_) => Err(()),
    }
}

/// The fingerprint of `refs/heads/<target>` for a main checkout (`.git` is a directory). `None`
/// when it cannot be taken cheaply and surely — a linked worktree (`.git` is a file), any stat
/// error — and the caller then simply asks git.
fn ref_fingerprint(project_root: &Path, target: &str) -> Option<RefFingerprint> {
    let git_dir = project_root.join(".git");
    if !git_dir.is_dir() {
        return None;
    }
    Some(RefFingerprint {
        loose: stat_of(&git_dir.join("refs").join("heads").join(target)).ok()?,
        packed: stat_of(&git_dir.join("packed-refs")).ok()?,
    })
}

/// Whether the cached sha may stand in for a `git rev-parse`: same fingerprint, read recently, and
/// the files were already settled when it was read.
fn tip_reusable(
    cached: &RefFingerprint,
    cached_age: Duration,
    current: &RefFingerprint,
    settled: bool,
) -> bool {
    settled && cached == current && cached_age < TIP_RECHECK
}

/// True when no file of the fingerprint was modified within `TIP_SETTLE` of `now`.
fn fingerprint_settled(fingerprint: &RefFingerprint, now: std::time::SystemTime) -> bool {
    [fingerprint.loose, fingerprint.packed]
        .into_iter()
        .flatten()
        .all(|(modified, _)| {
            now.duration_since(modified)
                .map(|age| age >= TIP_SETTLE)
                .unwrap_or(false)
        })
}

/// The tip of the land target. The poll runs every 30 s per gated project, and most of the time
/// the branch has not moved, so a stat of the ref files replaces the `git rev-parse` spawn while
/// they are unchanged (and git is still asked at least every `TIP_RECHECK`).
async fn target_tip(
    project_root: &Path,
    target: &str,
    deadline: Instant,
) -> Result<String, String> {
    let key = (
        project_root.to_string_lossy().into_owned(),
        target.to_owned(),
    );
    let fingerprint = ref_fingerprint(project_root, target);
    if let Some(current) = fingerprint.as_ref() {
        let cache = TIP_CACHE.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(hit) = cache.get(&key)
            && tip_reusable(
                &hit.fingerprint,
                hit.read_at.elapsed(),
                current,
                fingerprint_settled(current, std::time::SystemTime::now()),
            )
        {
            return Ok(hit.sha.clone());
        }
    }
    let tip =
        verify::resolve_commit(project_root, &format!("refs/heads/{target}"), deadline).await?;
    let mut cache = TIP_CACHE.lock().unwrap_or_else(PoisonError::into_inner);
    match fingerprint {
        Some(fingerprint) => {
            cache.insert(
                key,
                CachedTip {
                    fingerprint,
                    sha: tip.clone(),
                    read_at: Instant::now(),
                },
            );
        }
        None => {
            cache.remove(&key);
        }
    }
    Ok(tip)
}

/// Names a failing unit that has no group: the project's `gate_command`.
pub const GATE_UNIT: &str = "gate_command";

/// What one tick did for one project.
#[derive(Debug, PartialEq, Eq)]
pub enum Step {
    /// `verify_batch::decide` found nothing to start.
    Idle(verify_batch::Idle),
    /// A daemon verification of the tip's exact tree passed over a green-or-covered base;
    /// recorded, nothing run.
    Covered(String),
    /// A new batch gate for `sha` is held back, for `hold`; the reason went to the feed once.
    Held {
        sha: String,
        hold: verify_batch::Hold,
    },
    /// A gate was submitted for `sha` as ticket `request`.
    Started { sha: String, request: i64 },
    /// The gate for `sha` is still running.
    Waiting { sha: String },
    /// The gate for `sha` passed.
    Green(String),
    /// The gate for `sha` failed in `groups`.
    Red { sha: String, groups: Vec<String> },
    /// The gate for `sha` produced no verdict; the slot is released and the tip is not retried.
    Abandoned { sha: String, reason: String },
    /// The tick could not read or write its state; nothing was changed by this step.
    Failed(String),
    /// A red was found: the gate was submitted again on `sha`, as ticket `request`.
    Recheck { sha: String, request: i64 },
    /// The recheck passed: `sha` counts as green and nobody was told.
    Flaky(String),
    /// The recheck did not clear `sha`: the bisection begins.
    Confirmed(String),
    /// The bisection submitted a probe of `sha`, as ticket `request`.
    Probe { sha: String, request: i64 },
    /// The probe of `sha` finished and its result was recorded.
    Probed { sha: String, probe: Probe },
    /// The red on `sha` was reported to the owner and its handling is over.
    Reported { sha: String, verdict: Verdict },
    /// The culprit `merge_sha` is being reverted: the revert was queued as ticket `request`.
    Reverting { merge_sha: String, request: i64 },
    /// The queue published the revert of `merge_sha` as `revert_sha`.
    Reverted {
        merge_sha: String,
        revert_sha: String,
    },
    /// The revert of `merge_sha` did not happen, or left no branch; the owner was told and the
    /// revert state is free again.
    RevertFailed { merge_sha: String, reason: String },
    /// The correction branch `branch` was created on top of the published revert.
    FixBranch { branch: String },
    /// The incident's earlier owner let go; the gate claimed it and started the revert of
    /// `merge_sha` it had skipped.
    IncidentTaken { incident: i64, merge_sha: String },
}

/// One project's step in one tick.
#[derive(Debug, PartialEq, Eq)]
pub struct Pass {
    pub project_id: String,
    pub step: Step,
}

/// One pass over the roster. Projects whose rules do not set `gate_after_land` yield no pass and
/// nothing beyond their rules file is read.
pub async fn tick(executor: &Arc<Executor>) -> Vec<Pass> {
    let roster: Vec<(String, String)> = match sqlx::query_as(
        "SELECT project_id, project_root FROM autopilot_state WHERE project_root IS NOT NULL \
         AND project_id NOT IN (SELECT project_id FROM project_pauses) ORDER BY project_id",
    )
    .fetch_all(&executor.pool)
    .await
    {
        Ok(rows) => rows,
        Err(error) => {
            tracing::warn!(%error, "postgate: cannot read the project roster");
            return Vec::new();
        }
    };

    let mut passes = Vec::new();
    for (project_id, root) in roster {
        // Unreadable stored rules skip the project, exactly like a pass that is switched off.
        let rules = match crate::project::rules::autopilot(&project_id) {
            Ok(rules) if rules.gate_after_land => rules,
            _ => continue,
        };
        let step = tick_project(executor, &project_id, Path::new(&root), &rules).await;
        passes.push(Pass { project_id, step });
    }
    passes
}

async fn tick_project(
    executor: &Arc<Executor>,
    project_id: &str,
    project_root: &Path,
    rules: &crate::config::AutopilotRules,
) -> Step {
    let pool = &executor.pool;
    let deadline = Instant::now() + git_exec::OPERATION_TIMEOUT;
    let state = match verify_postgate::load(pool, project_id).await {
        Ok(state) => state,
        Err(error) => return Step::Failed(format!("cannot read postgate_state: {error}")),
    };

    // The `master-red` incident follows the gate's colour: a green closes it, whichever write
    // turned the project green.
    if let Some(state) = state.as_ref() {
        incident::close_if_green(pool, project_id, project_root, state).await;
        // With a release branch, the green sha is promoted to it by the queue.
        promotion::enqueue_promotion_if_due(pool, project_id, project_root, state, rules).await;
        // Without one, the green sha itself is what a `push` automation answers.
        automation_emit::emit_local_green_if_due(pool, project_id, project_root, state, rules)
            .await;
    }

    // A gate is running: finish it from its ticket, never start another. This needs neither the
    // target nor its tip, so a gate left by a restart is settled even if the branch moved on.
    // Beside an open red it is the tip gate (`side_gate`): its verdict is only news when it ends,
    // and until then the investigation goes on.
    if let Some(state) = state.as_ref()
        && let Some(sha) = state.running_sha.as_deref()
    {
        if state.red_phase.is_some() {
            if let Some(step) =
                side_gate::follow(executor, project_id, project_root, state, sha, deadline).await
            {
                return step;
            }
        } else {
            let Some(request) = state.running_request_id else {
                // Started but never submitted (a crash between the two): submit it now.
                return launch(executor, project_id, project_root, sha, deadline, false).await;
            };
            return follow(pool, project_id, sha, request).await;
        }
    }

    // A red is being handled: see it through. Batches wait for it, but the newest tip of the
    // target does not: one tip gate runs beside the investigation (`side_gate`), so a fix that
    // lands meanwhile can turn the target green before the bisect is done.
    if let Some(state) = state.as_ref()
        && state.red_phase.is_some()
    {
        if state.running_sha.is_none()
            && let Some(step) =
                side_gate::start(executor, project_id, project_root, state, rules, deadline).await
        {
            return step;
        }
        return handle_red(executor, project_id, project_root, state).await;
    }

    // A revert of a confirmed culprit is under way: queue it, follow it, build the fix
    // branch. As with a red, no new gate starts meanwhile: the revert changes the tip anyway.
    if let Some(state) = state.as_ref()
        && state.revert_pending()
    {
        return revert_step(executor, project_id, project_root, state).await;
    }

    let target = match land::integration_branch(pool, project_id, project_root, deadline).await {
        Ok(branch) => branch,
        Err(error) => return Step::Failed(format!("no land target: {error}")),
    };
    let tip = match target_tip(project_root, target.as_str(), deadline).await {
        Ok(tip) => tip,
        Err(error) => return Step::Failed(format!("cannot read the target tip: {error}")),
    };

    // After a change of land target the stored shas describe another branch: start fresh.
    let stored = state.as_ref().filter(|s| s.target == target.as_str());
    // A tip whose gate measured nothing is not up to date yet: it reads as never attempted, so
    // `decide` starts it again, within the retry budget.
    // On a time ladder (`postgate/unmeasured.rs`); a tip that spent it keeps being retried at the
    // top rung and the owner is told once: nothing is red, but a push waits for a green head.
    let retry = verify_postgate::retry_or_tell(pool, stored, &tip).await;
    let view = TargetState {
        tip: &tip,
        last_green: stored.and_then(|s| s.last_green_sha.as_deref()),
        last_attempted: stored
            .filter(|_| !retry)
            .and_then(|s| s.last_attempted_sha.as_deref()),
        running: false,
    };
    // A new tip is covered when a daemon `verify` passed on its exact tree over a base the
    // gate holds green or covered. Only asked for a tip the gate has not seen, and any error means
    // no proof: the worst outcome is one more gate, never a false green.
    let evidence = match stored {
        Some(stored) => {
            cover_evidence(pool, project_id, project_root, stored, &tip, deadline).await
        }
        None => None,
    };
    // The range `(last_green, tip]` is later work; the tip stands alone, covered only by a proof.
    let since_green = [Commit {
        sha: tip.clone(),
        covered: evidence.is_some(),
    }];
    match verify_batch::decide(&view, &since_green) {
        Decision::Idle(idle) => {
            // A red that was reported while someone else held the incident has no revert: if that
            // claim has lapsed, take it and start the revert now (the revert step may be repeated).
            // Only here: `Idle` means the tip is the one already
            // attempted, so the red is not stale. `retry` (unmeasured) never reaches this arm.
            if let Some(state) = stored
                && let Some(step) =
                    incident::takeover_step(executor, project_id, project_root, state, &tip, rules)
                        .await
            {
                return step;
            }
            Step::Idle(idle)
        }
        Decision::MarkCovered { sha } => {
            let Some(evidence) = evidence else {
                return Step::Failed(format!("cover of {sha} has no proof"));
            };
            let summary = format!(
                "post-merge gate on {}: {} was not gated. `verify` ticket {} passed on this exact \
                 tree, from a clean worktree, over its diff from {}, which the gate holds green \
                 or covered. The last full green stays {}, so a later red still bisects from \
                 there.",
                target.as_str(),
                short(&sha),
                evidence.ticket,
                short(&evidence.base),
                short(
                    stored
                        .and_then(|s| s.last_green_sha.as_deref())
                        .unwrap_or("unknown")
                ),
            );
            match verify_postgate::settle_covered(
                pool,
                project_id,
                target.as_str(),
                &sha,
                &evidence.base,
                &summary,
            )
            .await
            {
                Ok(true) => Step::Covered(sha),
                Ok(false) => Step::Failed(format!(
                    "cover of {sha} refused: the post-merge state moved"
                )),
                Err(error) => Step::Failed(format!("cannot mark {sha} covered: {error}")),
            }
        }
        Decision::Start(batch) => {
            let target_name = target.as_str();
            if let Some(held) = batch_hold(
                pool,
                project_id,
                project_root,
                target_name,
                &batch.tip,
                rules,
            )
            .await
            {
                return held;
            }
            match verify_postgate::start(pool, project_id, target.as_str(), &batch.tip, None).await
            {
                Ok(true) => {
                    launch(
                        executor,
                        project_id,
                        project_root,
                        &batch.tip,
                        deadline,
                        false,
                    )
                    .await
                }
                Ok(false) => Step::Idle(verify_batch::Idle::Running),
                Err(error) => Step::Failed(format!("cannot start the gate: {error}")),
            }
        }
    }
}

/// Whether a daemon `verify` that passed on `tip`'s exact tree covers it, over a base the gate
/// holds green or covered. Only asked for a tip the gate has not seen, and any error means no
/// proof: the worst outcome is one more gate, never a false green.
async fn cover_evidence(
    pool: &sqlx::SqlitePool,
    project_id: &str,
    project_root: &Path,
    stored: &State,
    tip: &str,
    deadline: Instant,
) -> Option<verify::Evidence> {
    if stored.last_green_sha.as_deref() == Some(tip)
        || stored.last_attempted_sha.as_deref() == Some(tip)
    {
        return None;
    }
    let bases: Vec<&str> = [
        stored.last_green_sha.as_deref(),
        stored.covered_sha.as_deref(),
    ]
    .into_iter()
    .flatten()
    .collect();
    if bases.is_empty() {
        return None;
    }
    let found = match verify::tree_of(project_root, tip, deadline).await {
        Ok(tree) => verify::covering_request(pool, project_id, &tree, &bases)
            .await
            .map_err(|error| error.to_string()),
        Err(error) => Err(error),
    };
    match found {
        Ok(found) => found,
        Err(error) => {
            tracing::warn!(project = project_id, %error, "postgate: no covering proof");
            None
        }
    }
}

/// How long the idle probe may run before the machine counts as busy.
const IDLE_PROBE_TIMEOUT: Duration = Duration::from_secs(15);

/// The two calm rules for a NEW batch gate, both off by default: the
/// minimum interval since the last start, then the owner's idle command. `Some` is the step to
/// return (a hold, or a failure to read the state); `None` lets the gate start. Each reason is
/// written to the feed once per episode by `verify_postgate::hold` and logged on every tick. The
/// idle hold is capped (`watchdog::hold_cap`, 30 min by default): past it the gate starts anyway.
async fn batch_hold(
    pool: &sqlx::SqlitePool,
    project_id: &str,
    project_root: &Path,
    target: &str,
    tip: &str,
    rules: &crate::config::AutopilotRules,
) -> Option<Step> {
    if rules.postgate_min_interval_mins > 0 {
        let since = match verify_postgate::seconds_since_last_start(pool, project_id).await {
            Ok(since) => since,
            Err(error) => {
                return Some(Step::Failed(format!("cannot read the last start: {error}")));
            }
        };
        if let Some(remaining_secs) =
            verify_batch::interval_hold(rules.postgate_min_interval_mins, since)
        {
            let summary = format!(
                "post-merge gate on {target}: the next gate waits for the {} min interval since \
                 the last one (about {} min left); merges that land meanwhile join the same gate.",
                rules.postgate_min_interval_mins,
                remaining_secs.div_ceil(60),
            );
            tracing::info!(
                project = project_id,
                target,
                remaining_secs,
                "postgate: held, minimum interval since the last gate"
            );
            return match crate::storage::retry_write(|| {
                verify_postgate::hold(pool, project_id, target, "interval", &summary)
            })
            .await
            {
                Ok(_) => Some(Step::Held {
                    sha: tip.to_owned(),
                    hold: verify_batch::Hold::Interval { remaining_secs },
                }),
                Err(error) => Some(Step::Failed(format!("cannot record the hold: {error}"))),
            };
        }
    }
    if let Some(command) = rules.postgate_idle_command.as_deref() {
        let idle = machine_idle(command, project_root).await;
        let blocked = idle.is_err();
        // The hold is capped: past the cap the gate starts anyway, whatever the probe says.
        let capped = watchdog::idle_hold_exceeded(project_id, blocked);
        if let (true, Err(why)) = (capped, &idle) {
            tracing::warn!(
                project = project_id,
                target,
                command,
                reason = %why,
                cap_mins = watchdog::hold_cap().as_secs() / 60,
                "postgate: idle hold reached its cap, starting the gate anyway"
            );
        }
        if let (false, Err(why)) = (capped, idle) {
            return Some(idle_hold(pool, project_id, target, tip, command, &why).await);
        }
    }
    None
}

/// Records one idle hold (logged, and once per episode in the feed) and returns its step.
async fn idle_hold(
    pool: &sqlx::SqlitePool,
    project_id: &str,
    target: &str,
    tip: &str,
    command: &str,
    why: &str,
) -> Step {
    tracing::info!(
        project = project_id,
        target,
        command,
        reason = why,
        "postgate: held, machine busy"
    );
    let summary = format!(
        "post-merge gate on {target}: the next gate waits for an idle machine (`{command}`: \
         {why}); merges that land meanwhile join the same gate."
    );
    match crate::storage::retry_write(|| {
        verify_postgate::hold(pool, project_id, target, "busy", &summary)
    })
    .await
    {
        Ok(_) => Step::Held {
            sha: tip.to_owned(),
            hold: verify_batch::Hold::Busy,
        },
        Err(error) => Step::Failed(format!("cannot record the hold: {error}")),
    }
}

/// Runs the owner's idle command in `root`: `Ok` only when it exits 0 within the probe timeout.
/// Anything else (another exit, a start failure, the timeout) is "busy", with the reason.
async fn machine_idle(command: &str, root: &Path) -> Result<(), String> {
    let words = crate::gate::split_command(command)?;
    let outcome = crate::sandbox::gate::run_argv(
        crate::sandbox::RunMode::QueueGate,
        &words,
        root,
        &[],
        IDLE_PROBE_TIMEOUT,
    )
    .await;
    if let Some(error) = outcome.error {
        return Err(error);
    }
    if outcome.timed_out {
        return Err(format!("no answer in {} s", IDLE_PROBE_TIMEOUT.as_secs()));
    }
    match outcome.exit_code {
        Some(0) => Ok(()),
        Some(code) => Err(format!("exit {code}")),
        None => Err("no exit code".to_owned()),
    }
}

/// Reads the ticket of the gate running for `sha` and records its verdict once it is done.
///
/// No rules are read here: the targets a green covers were stored at submit time
/// (`running_targets`), from the rules read that composed the command, and `finish_green` copies
/// them.
async fn follow(pool: &sqlx::SqlitePool, project_id: &str, sha: &str, request: i64) -> Step {
    let ticket = match verify::read_ticket(pool, request).await {
        Ok(Some((ticket, _))) => ticket,
        Ok(None) => {
            return give_up(pool, project_id, sha, format!("ticket {request} vanished")).await;
        }
        Err(error) => return Step::Failed(format!("cannot read ticket {request}: {error}")),
    };
    if !ticket.done {
        return Step::Waiting {
            sha: sha.to_owned(),
        };
    }
    match ticket.verdict.as_deref() {
        Some("passed") => match verify_postgate::finish_green(pool, project_id, sha).await {
            Ok(_) => {
                watchdog::clear_gate_taint(project_id);
                Step::Green(sha.to_owned())
            }
            Err(error) => Step::Failed(format!("cannot record the green: {error}")),
        },
        Some("failed") => {
            let failed: Vec<_> = ticket
                .units
                .iter()
                .filter(|u| u.status == "failed")
                .collect();
            // Every failed unit was killed by the stall watch: nothing was measured about the code.
            if stall::all_stalled(failed.iter().map(|u| u.output_tail.as_deref())) {
                let reason = format!("ticket {request}: every failed unit was stalled");
                tracing::warn!(project = project_id, sha, %reason, "postgate: gate measured nothing");
                return match verify_postgate::abandon_unmeasured(pool, project_id, sha).await {
                    Ok(_) => Step::Abandoned {
                        sha: sha.to_owned(),
                        reason,
                    },
                    Err(error) => {
                        Step::Failed(format!("cannot abandon the gate for {sha}: {error}"))
                    }
                };
            }
            let mut groups: Vec<String> = Vec::new();
            for unit in failed {
                let name = unit.group.clone().unwrap_or_else(|| GATE_UNIT.to_owned());
                if !groups.contains(&name) {
                    groups.push(name);
                }
            }
            if groups.is_empty() {
                groups.push(GATE_UNIT.to_owned());
            }
            match verify_postgate::finish_red(pool, project_id, sha, &groups).await {
                Ok(_) => Step::Red {
                    sha: sha.to_owned(),
                    groups,
                },
                Err(error) => Step::Failed(format!("cannot record the red: {error}")),
            }
        }
        other => {
            let reason = format!("ticket {request} ended without a verdict ({other:?})");
            tracing::warn!(project = project_id, sha, %reason, "postgate: gate measured nothing");
            match verify_postgate::abandon_unmeasured(pool, project_id, sha).await {
                Ok(_) => Step::Abandoned {
                    sha: sha.to_owned(),
                    reason,
                },
                Err(error) => Step::Failed(format!("cannot abandon the gate for {sha}: {error}")),
            }
        }
    }
}

/// Prepares the postgate worktree at `sha`, submits the full gate and stores the ticket id.
/// Any failure to launch abandons the gate: nothing was measured, so it is not red. `beside_red`
/// is the tip gate that runs next to an open investigation: it gets a tree of its own.
async fn launch(
    executor: &Arc<Executor>,
    project_id: &str,
    project_root: &Path,
    sha: &str,
    deadline: Instant,
    beside_red: bool,
) -> Step {
    let pool = &executor.pool;
    let request = match submit_full(
        executor,
        project_id,
        Caller::Postgate,
        project_root,
        sha,
        deadline,
        beside_red,
    )
    .await
    {
        Ok(id) => id,
        Err(reason) => return give_up(pool, project_id, sha, reason).await,
    };
    match verify_postgate::set_request(pool, project_id, sha, request).await {
        Ok(true) => Step::Started {
            sha: sha.to_owned(),
            request,
        },
        // The gate was settled by someone else between submit and now; the next tick reads it.
        Ok(false) => Step::Waiting {
            sha: sha.to_owned(),
        },
        Err(error) => Step::Failed(format!("cannot store ticket {request}: {error}")),
    }
}

/// Prepares the postgate worktree at `sha` and submits the full gate for it as `caller`; returns
/// the ticket id, or the reason nothing could be submitted.
///
/// A request the previous daemon submitted under this very claim and never got to record is
/// adopted instead of submitted again (`verify_postgate::orphaned_request`).
async fn submit_full(
    executor: &Arc<Executor>,
    project_id: &str,
    caller: Caller,
    project_root: &Path,
    sha: &str,
    deadline: Instant,
    beside_red: bool,
) -> Result<i64, String> {
    match verify_postgate::orphaned_request(&executor.pool, project_id).await {
        Ok(Some(request)) => {
            tracing::info!(
                project = project_id,
                sha,
                request,
                "postgate: adopting the ticket submitted before the daemon stopped"
            );
            return Ok(request);
        }
        Ok(None) => {}
        // Not fatal: the worst case is the duplicate this lookup exists to avoid.
        Err(error) => {
            tracing::warn!(
                project = project_id,
                sha,
                %error,
                "postgate: cannot look for an earlier ticket"
            );
        }
    }
    let tree = if beside_red {
        side_gate::prepare_tip_tree(project_root, sha, deadline).await?
    } else {
        git_exec::prepare_postgate_worktree(project_root, sha, deadline).await?
    };
    let args = VerifyArgs {
        kind: Kind::Test,
        scope: ScopeArg::Full,
        worktree: Some(tree.to_string_lossy().into_owned()),
        files: None,
        base: None,
        wait: false,
        cover: false,
        task_id: None,
        groups: None,
        // The post-gate is the check that a reused result could be wrong: it never skips.
        force: true,
    };
    verify::submit(executor, caller, &args)
        .await
        .map_err(|error| error.message().to_owned())
}

/// Releases the slot of a gate that could not be launched, and puts the tip on the retry ladder
/// (`verify_postgate::abandon_launch_failed`) so it is gated again instead of staying idle.
async fn give_up(pool: &sqlx::SqlitePool, project_id: &str, sha: &str, reason: String) -> Step {
    tracing::warn!(project = project_id, sha, %reason, "postgate: gate abandoned");
    match verify_postgate::abandon_launch_failed(pool, project_id, sha).await {
        Ok(_) => Step::Abandoned {
            sha: sha.to_owned(),
            reason,
        },
        Err(error) => Step::Failed(format!("cannot abandon the gate for {sha}: {error}")),
    }
}

/// One action on the red being handled: follow the check or probe in flight, or start the next.
/// Everything it needs is in `state`, so a restart lands here and picks up where it stopped.
async fn handle_red(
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
        return settle(pool, project_id, phase, sha, status).await;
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
fn unattribute(verdict: Verdict, state: &State, tainted: bool) -> (Verdict, Option<&'static str>) {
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

/// `sha` cut to the ten characters the feed shows.
fn short(sha: &str) -> &str {
    sha.get(..10).unwrap_or(sha)
}

/// The shas of `list`, shortened and comma-separated.
fn short_list(list: &[String]) -> String {
    list.iter()
        .map(|sha| short(sha))
        .collect::<Vec<_>>()
        .join(", ")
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

/// The loop `main` spawns. A failing project is logged and never stops the loop.
pub async fn run_postgate_worker(executor: Arc<Executor>) {
    let mut interval = tokio::time::interval(POSTGATE_POLL);
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        interval.tick().await;
        for pass in tick(&executor).await {
            match pass.step {
                Step::Abandoned { sha, reason } => {
                    tracing::warn!(project = %pass.project_id, %sha, %reason, "postgate: abandoned");
                }
                Step::Failed(error) => {
                    tracing::warn!(project = %pass.project_id, %error, "postgate: tick failed");
                }
                Step::Reported { sha, verdict } => {
                    tracing::info!(
                        project = %pass.project_id, %sha, ?verdict, "postgate: red reported"
                    );
                }
                Step::Reverting { merge_sha, request } => {
                    tracing::info!(
                        project = %pass.project_id, %merge_sha, request, "postgate: revert queued"
                    );
                }
                Step::RevertFailed { merge_sha, reason } => {
                    tracing::warn!(
                        project = %pass.project_id, %merge_sha, %reason, "postgate: revert failed"
                    );
                }
                Step::FixBranch { branch } => {
                    tracing::info!(
                        project = %pass.project_id, %branch, "postgate: fix branch ready"
                    );
                }
                Step::IncidentTaken {
                    incident,
                    merge_sha,
                } => {
                    tracing::info!(
                        project = %pass.project_id, incident, %merge_sha,
                        "postgate: took over the incident"
                    );
                }
                _ => {}
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fp(loose_len: u64) -> RefFingerprint {
        RefFingerprint {
            loose: Some((std::time::SystemTime::UNIX_EPOCH, loose_len)),
            packed: None,
        }
    }

    #[test]
    fn an_unchanged_settled_fingerprint_reuses_the_cached_tip() {
        assert!(tip_reusable(
            &fp(41),
            Duration::from_secs(30),
            &fp(41),
            true
        ));
    }

    #[test]
    fn a_changed_unsettled_or_stale_fingerprint_asks_git() {
        assert!(!tip_reusable(
            &fp(41),
            Duration::from_secs(30),
            &fp(42),
            true
        ));
        assert!(!tip_reusable(
            &fp(41),
            Duration::from_secs(30),
            &fp(41),
            false
        ));
        assert!(!tip_reusable(&fp(41), TIP_RECHECK, &fp(41), true));
    }

    #[test]
    fn a_recently_touched_ref_file_is_not_settled() {
        let now = std::time::SystemTime::now();
        let fresh = RefFingerprint {
            loose: Some((now, 41)),
            packed: None,
        };
        assert!(!fingerprint_settled(&fresh, now));
        assert!(fingerprint_settled(&fp(41), now));
    }
    use crate::config::VerifyConfig;
    use crate::execution::git_exec::tests::space_free_tempdir;
    use crate::task_claims::{ClaimOutcome, Holder, HolderKind, Status};
    use crate::verify::exec::{self as verify_exec, Executor};
    use crate::verify::postgate as verify_postgate;
    use crate::verify::runs::PRIORITY_POSTGATE;
    use std::path::{Path, PathBuf};
    use std::sync::Arc;
    use std::time::Duration;

    /// How long a gate may show no progress before it is called hung. Each step is real work (git
    /// subprocesses, worktrees, SQLite) and the module's ~40 tests run in parallel, so on a loaded
    /// machine starvation stretches a step by several times; `tick_until` returns the moment the
    /// step shows up.
    const WAIT: Duration = Duration::from_secs(30);
    /// The most a gate that keeps moving is waited for. An upper bound on a hung test, not an
    /// expectation.
    const WAIT_CAP: Duration = Duration::from_secs(300);

    /// Runs git in `dir`, asserts it succeeded, and returns its trimmed stdout.
    pub(super) fn git_in(dir: &Path, args: &[&str]) -> String {
        let output = std::process::Command::new("git")
            .arg("-C")
            .arg(dir)
            .args([
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@t",
                "-c",
                "core.autocrlf=false",
            ])
            .args(args)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout).unwrap().trim().to_owned()
    }

    /// Counts the fixtures built, so each repository gets commits no other fixture's repository has.
    static FIXTURES: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

    pub(super) struct Fixture {
        pub(super) pool: sqlx::SqlitePool,
        pub(super) ex: Arc<Executor>,
        pub(super) root: PathBuf,
        /// The tip of `main`.
        pub(super) tip: String,
        _env: crate::execution::worktree::WorktreeRootOverride,
        _roots: tempfile::TempDir,
        /// The stand-in home, and the rules this test thread reads.
        _machine: crate::project::rules::testing::Home,
        _repo: tempfile::TempDir,
    }

    /// A repository with two commits on `main`, rostered as project `alpha`, whose
    /// `autopilot.yaml` holds `rules` when given. The executor loop is NOT running.
    ///
    /// No `test_env_lock`, no rules gate and no settings `SERIAL`: the worktree root is a keyed
    /// override for this fixture's own project root and the rules live in a `Home::scoped` on this
    /// thread, so these tests, which run for minutes, block nobody. `#[tokio::test]`'s current-thread
    /// runtime keeps `tick` and what it `tokio::spawn`s on this thread, where the scope reaches.
    /// Every fixture is project `alpha`, so what the process-wide caches key by `(project, sha)`
    /// (`probe::PASSES`/`ABORTS`) is kept apart by giving each repository a root commit of its own:
    /// no two fixtures share a sha.
    pub(super) async fn fixture(rules: Option<&str>) -> Fixture {
        let machine = crate::project::rules::testing::Home::scoped();
        let repo = space_free_tempdir("nucleos-postgate-");
        let root = repo.path().to_path_buf();
        git_in(&root, &["init", "-q", "-b", "main"]);
        // The daemon's own git calls (the correction branch's `git revert` in the postgate
        // worktree) carry no identity of their own and rely on the repository's. A runner with no
        // global `user.name` (GitHub's ubuntu image) refuses the commit, `prepare_fix_branch`
        // fails and the worker settles the revert as failed, so the step a test waits for never
        // comes. Linked worktrees share this repository config.
        git_in(&root, &["config", "user.name", "t"]);
        git_in(&root, &["config", "user.email", "t@t"]);
        std::fs::write(root.join("a.txt"), "one\n").unwrap();
        git_in(&root, &["add", "-A"]);
        let serial = FIXTURES.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        git_in(&root, &["commit", "-q", "-m", &format!("one #{serial}")]);
        std::fs::write(root.join("a.txt"), "two\n").unwrap();
        git_in(&root, &["commit", "-q", "-am", "two"]);
        let tip = git_in(&root, &["rev-parse", "HEAD"]);

        let roots = space_free_tempdir("nucleos-postgate-wt-");
        let env = crate::execution::worktree::WorktreeRootOverride::set(&root, roots.path());

        let pool = crate::testdb::fresh_pool().await;
        crate::verify::unique_task_ids(&pool).await;
        sqlx::query(
            "INSERT INTO autopilot_state (project_id, mode, project_root) \
             VALUES ('alpha', 'active', ?)",
        )
        .bind(root.to_string_lossy().into_owned())
        .execute(&pool)
        .await
        .unwrap();

        if let Some(rules) = rules {
            crate::project::rules::testing::publish_rules("alpha", rules);
        }
        let ex = Executor::new(
            pool.clone(),
            VerifyConfig::default(),
            Some(machine.path().to_path_buf()),
        );
        Fixture {
            pool,
            ex,
            root,
            tip,
            _env: env,
            _roots: roots,
            _machine: machine,
            _repo: repo,
        }
    }

    /// The step `tick` reported for `alpha`, if it reported one.
    pub(super) async fn step_of(f: &Fixture) -> Option<Step> {
        tick(&f.ex)
            .await
            .into_iter()
            .find(|pass| pass.project_id == "alpha")
            .map(|pass| pass.step)
    }

    /// What the gate has done so far, as one string: it changes whenever a unit moves.
    async fn progress_of(f: &Fixture) -> String {
        let runs: Vec<(i64, String)> =
            sqlx::query_as("SELECT id, status FROM verify_runs ORDER BY id")
                .fetch_all(&f.pool)
                .await
                .unwrap_or_default();
        format!("{runs:?}")
    }

    /// Ticks until `alpha`'s step satisfies `want`, and returns it. Panics when the gate has shown
    /// no progress (a new step, a unit changing status) for `WAIT`, or after `WAIT_CAP` in all: a
    /// loaded machine slows the gate down but does not stop it, so the wait follows the gate.
    pub(super) async fn tick_until(f: &Fixture, want: impl Fn(&Step) -> bool) -> Step {
        let mut patience = crate::testdb::Patience::new(WAIT, WAIT_CAP);
        loop {
            let step = step_of(f).await;
            let marker = format!("{step:?} {}", progress_of(f).await);
            if let Some(step) = step
                && want(&step)
            {
                return step;
            }
            assert!(
                !patience.expired(&marker),
                "the gate did not reach the expected step: no progress for {WAIT:?}, or over \
                 {WAIT_CAP:?} in all; last seen: {}",
                patience.last()
            );
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    }

    pub(super) async fn count(pool: &sqlx::SqlitePool, table: &str) -> i64 {
        sqlx::query_scalar(sqlx::AssertSqlSafe(format!("SELECT COUNT(*) FROM {table}")))
            .fetch_one(pool)
            .await
            .unwrap()
    }

    pub(super) const GATE_ON: &str = "gate_command: \"git --version\"\ngate_after_land: true\n";

    async fn assert_a_switched_off_tick_does_nothing(rules: Option<&str>) {
        let f = fixture(rules).await;

        let passes = tick(&f.ex).await;

        assert!(
            passes.is_empty(),
            "no pass for a project that is switched off"
        );
        assert_eq!(count(&f.pool, "postgate_state").await, 0);
        assert_eq!(count(&f.pool, "verify_requests").await, 0);
        assert_eq!(count(&f.pool, "verify_runs").await, 0);
        assert!(
            !verify_postgate::postgate_worktree(&f.root).exists(),
            "no postgate directory is created"
        );
    }

    /// The switch absent from a rules file that exists: the default every project has today.
    #[tokio::test]
    async fn with_gate_after_land_off_the_tick_reads_the_rules_and_nothing_else() {
        assert_a_switched_off_tick_does_nothing(Some("gate_command: \"git --version\"\n")).await;
    }

    /// No rules file at all: the same default.
    #[tokio::test]
    async fn with_no_rules_at_all_the_tick_reads_the_rules_and_nothing_else() {
        assert_a_switched_off_tick_does_nothing(None).await;
    }

    #[tokio::test]
    async fn a_new_tip_starts_a_full_gate_in_the_postgate_worktree() {
        let f = fixture(Some(GATE_ON)).await;

        let step = tick_until(&f, |s| matches!(s, Step::Started { .. })).await;
        let Step::Started { sha, request } = step else {
            unreachable!()
        };
        assert_eq!(sha, f.tip);

        let s = verify_postgate::load(&f.pool, "alpha")
            .await
            .unwrap()
            .expect("a row after the gate started");
        assert_eq!(s.target, "main");
        assert_eq!(s.running_sha.as_deref(), Some(f.tip.as_str()));
        assert_eq!(s.running_request_id, Some(request));
        assert_eq!(s.last_attempted_sha.as_deref(), Some(f.tip.as_str()));

        let (scope, caller, priority, worktree): (String, String, i64, String) = sqlx::query_as(
            "SELECT scope, caller, priority, worktree FROM verify_requests WHERE id = ?",
        )
        .bind(request)
        .fetch_one(&f.pool)
        .await
        .unwrap();
        assert_eq!(scope, "full");
        assert_eq!(caller, "postgate");
        assert_eq!(priority, PRIORITY_POSTGATE);

        let tree = verify_postgate::postgate_worktree(&f.root);
        assert!(tree.is_dir(), "the postgate worktree exists");
        assert_eq!(git_in(&tree, &["rev-parse", "HEAD"]), f.tip);
        assert_eq!(
            Path::new(&worktree).file_name(),
            tree.file_name(),
            "the request points at the postgate tree"
        );

        let units: Vec<String> = sqlx::query_scalar("SELECT requested_by FROM verify_runs")
            .fetch_all(&f.pool)
            .await
            .unwrap();
        assert_eq!(
            units,
            vec!["postgate".to_owned()],
            "one unit, labelled postgate"
        );
    }

    #[tokio::test]
    async fn a_green_full_gate_moves_last_green() {
        let f = fixture(Some(GATE_ON)).await;
        tokio::spawn(verify_exec::run_executor(f.ex.clone()));

        let step = tick_until(&f, |s| matches!(s, Step::Green(_))).await;
        assert_eq!(step, Step::Green(f.tip.clone()));

        let s = verify_postgate::load(&f.pool, "alpha")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(s.last_green_sha.as_deref(), Some(f.tip.as_str()));
        assert_eq!(s.running_sha, None);
        assert_eq!(s.running_request_id, None);
        assert!(s.red_groups.is_empty());
    }

    #[tokio::test]
    async fn a_green_with_gate_targets_records_the_launch_time_ones() {
        // The gate launches under `gate_targets {core: local}`, so its command runs `--only core`.
        // The composed `gate-diff.sh` command cannot run in this fixture repo, so no executor is
        // started: the test settles the queued unit as passed itself. Mid-run the owner adds
        // `hooks: local`; the green must still cover only what the command was composed from.
        let f = fixture(Some(&format!(
            "{GATE_ON}gate_targets: {{core: local, shell: ci}}\n"
        )))
        .await;
        tick_until(&f, |s| matches!(s, Step::Started { .. })).await;
        let s = verify_postgate::load(&f.pool, "alpha")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            s.running_targets,
            Some(vec!["core".to_owned()]),
            "the launch stores the targets its command was composed from"
        );

        let later = format!("{GATE_ON}gate_targets: {{core: local, hooks: local}}\n");
        crate::project::rules::testing::publish_rules("alpha", &later);
        sqlx::query(
            "UPDATE verify_runs SET status = 'passed', finished_at = ? WHERE status = 'queued'",
        )
        .bind(chrono::Utc::now().to_rfc3339())
        .execute(&f.pool)
        .await
        .unwrap();

        tick_until(&f, |s| matches!(s, Step::Green(_))).await;

        let s = verify_postgate::load(&f.pool, "alpha")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            s.green_targets,
            Some(vec!["core".to_owned()]),
            "a mid-run rules change must not add a target the gate never ran"
        );
        assert_eq!(s.running_targets, None);
    }

    #[tokio::test]
    async fn a_green_without_gate_targets_stays_null() {
        let f = fixture(Some(GATE_ON)).await;
        tokio::spawn(verify_exec::run_executor(f.ex.clone()));

        tick_until(&f, |s| matches!(s, Step::Green(_))).await;

        let s = verify_postgate::load(&f.pool, "alpha")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(s.green_targets, None);
    }

    #[tokio::test]
    async fn a_red_full_gate_records_the_failing_unit() {
        let f = fixture(Some(
            "gate_command: \"git no-such-subcommand\"\ngate_after_land: true\n",
        ))
        .await;
        tokio::spawn(verify_exec::run_executor(f.ex.clone()));

        let step = tick_until(&f, |s| matches!(s, Step::Red { .. })).await;
        assert_eq!(
            step,
            Step::Red {
                sha: f.tip.clone(),
                groups: vec!["gate_command".to_owned()],
            }
        );

        let s = verify_postgate::load(&f.pool, "alpha")
            .await
            .unwrap()
            .unwrap();
        // The gate unit has no group, so the failing unit is named by the command's key.
        assert_eq!(s.red_groups, vec!["gate_command".to_owned()]);
        assert_eq!(s.red_since_sha.as_deref(), Some(f.tip.as_str()));
        assert_eq!(s.last_green_sha, None);
        assert_eq!(s.running_sha, None);
    }

    #[tokio::test]
    async fn a_gate_left_running_across_a_restart_is_finished_not_resubmitted() {
        let f = fixture(Some(GATE_ON)).await;

        // The daemon "dies" with the gate submitted: no executor is running yet.
        let first = tick_until(&f, |s| matches!(s, Step::Started { .. })).await;
        let Step::Started { request, .. } = first else {
            unreachable!()
        };
        assert_eq!(count(&f.pool, "verify_requests").await, 1);

        // The restarted daemon: a later tick finds the gate running with its ticket id.
        assert!(matches!(step_of(&f).await, Some(Step::Waiting { .. })));
        tokio::spawn(verify_exec::run_executor(f.ex.clone()));

        let step = tick_until(&f, |s| matches!(s, Step::Green(_))).await;
        assert_eq!(step, Step::Green(f.tip.clone()));
        assert_eq!(
            count(&f.pool, "verify_requests").await,
            1,
            "the ticket {request} was polled, never resubmitted"
        );
    }

    #[tokio::test]
    async fn a_gate_started_but_never_submitted_is_submitted_on_the_next_tick() {
        let f = fixture(Some(GATE_ON)).await;
        // The crash between `start` and `submit`: the slot is claimed, no ticket id was stored.
        assert!(
            verify_postgate::start(&f.pool, "alpha", "main", &f.tip, None)
                .await
                .unwrap()
        );
        assert_eq!(count(&f.pool, "verify_requests").await, 0);

        let step = tick_until(&f, |s| matches!(s, Step::Started { .. })).await;
        let Step::Started { sha, request } = step else {
            unreachable!()
        };
        assert_eq!(sha, f.tip);

        let s = verify_postgate::load(&f.pool, "alpha")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(s.running_request_id, Some(request));
        assert_eq!(count(&f.pool, "verify_requests").await, 1);
    }

    /// The window `a_gate_started_but_never_submitted...` leaves out: the request WAS submitted and
    /// the daemon died before `set_request`. Submitting again would queue the whole gate twice.
    #[tokio::test]
    async fn a_gate_submitted_but_never_recorded_adopts_its_request_instead_of_submitting_another()
    {
        let f = fixture(Some(GATE_ON)).await;
        let step = tick_until(&f, |s| matches!(s, Step::Started { .. })).await;
        let Step::Started { request, .. } = step else {
            unreachable!()
        };
        assert_eq!(count(&f.pool, "verify_requests").await, 1);

        // The crash: the ticket id never reached `postgate_state`.
        sqlx::query(
            "UPDATE postgate_state SET running_request_id = NULL WHERE project_id = 'alpha'",
        )
        .execute(&f.pool)
        .await
        .unwrap();

        let step = tick_until(&f, |s| matches!(s, Step::Started { .. })).await;
        assert_eq!(
            step,
            Step::Started {
                sha: f.tip.clone(),
                request
            }
        );
        let s = verify_postgate::load(&f.pool, "alpha")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(s.running_request_id, Some(request));
        assert_eq!(
            count(&f.pool, "verify_requests").await,
            1,
            "the request already submitted was adopted, not queued a second time"
        );
    }

    #[tokio::test]
    async fn the_same_tip_is_not_gated_twice() {
        let f = fixture(Some(GATE_ON)).await;
        tokio::spawn(verify_exec::run_executor(f.ex.clone()));
        tick_until(&f, |s| matches!(s, Step::Green(_))).await;

        let again = step_of(&f).await;

        assert_eq!(
            again,
            Some(Step::Idle(crate::verify::batch::Idle::UpToDate)),
            "a green tip is up to date"
        );
        assert_eq!(
            count(&f.pool, "verify_requests").await,
            1,
            "nothing was queued for the same tip"
        );
    }

    #[tokio::test]
    async fn a_launch_that_cannot_submit_is_abandoned() {
        // The switch is on but there is no `gate_command`, so `verify::submit` has nothing to run.
        let f = fixture(Some("gate_after_land: true\n")).await;

        let step = tick_until(&f, |s| matches!(s, Step::Abandoned { .. })).await;
        let Step::Abandoned { sha, .. } = step else {
            unreachable!()
        };
        assert_eq!(sha, f.tip);

        let s = verify_postgate::load(&f.pool, "alpha")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(s.running_sha, None, "the slot is released");
        assert_eq!(s.running_request_id, None);
        assert_eq!(s.last_attempted_sha.as_deref(), Some(f.tip.as_str()));
        assert_eq!(s.last_green_sha, None);

        // The same tip is not retried every tick; only a new merge is.
        assert_eq!(
            step_of(&f).await,
            Some(Step::Idle(crate::verify::batch::Idle::UpToDate))
        );
        assert_eq!(count(&f.pool, "verify_requests").await, 0);
    }

    #[tokio::test]
    async fn a_gate_that_ends_without_a_verdict_runs_the_same_tip_once_more() {
        // No executor: each gate unit stays queued until the test errors it, as a timeout would.
        let f = fixture(Some(GATE_ON)).await;

        for run in 1..=2 {
            let step = tick_until(&f, |s| matches!(s, Step::Started { .. })).await;
            assert!(matches!(step, Step::Started { ref sha, .. } if *sha == f.tip));
            sqlx::query(
                "UPDATE verify_runs SET status = 'errored', finished_at = ?, output_tail = 'timeout' \
                 WHERE status = 'queued'",
            )
            .bind(chrono::Utc::now().to_rfc3339())
            .execute(&f.pool)
            .await
            .unwrap();
            let step = tick_until(&f, |s| matches!(s, Step::Abandoned { .. })).await;
            assert!(matches!(step, Step::Abandoned { ref sha, .. } if *sha == f.tip));

            let s = verify_postgate::load(&f.pool, "alpha")
                .await
                .unwrap()
                .unwrap();
            assert_eq!(s.running_sha, None, "the slot is released");
            assert_eq!(s.last_attempted_sha.as_deref(), Some(f.tip.as_str()));
            assert_eq!(s.last_green_sha, None);
            assert_eq!(s.unmeasured_runs, run);
        }

        // The retry measured nothing either: the tip is left alone until a new merge.
        assert_eq!(
            step_of(&f).await,
            Some(Step::Idle(crate::verify::batch::Idle::UpToDate))
        );
        assert_eq!(
            count(&f.pool, "verify_requests").await,
            2,
            "one gate and one retry"
        );
    }

    /// How many `verify_runs` units a given caller label produced.
    async fn units_by(pool: &sqlx::SqlitePool, requested_by: &str) -> i64 {
        sqlx::query_scalar("SELECT COUNT(*) FROM verify_runs WHERE requested_by = ?")
            .bind(requested_by)
            .fetch_one(pool)
            .await
            .unwrap()
    }

    /// Commits `content` into `file` on `main` and returns the new sha.
    pub(super) fn commit_file(root: &Path, file: &str, content: &str, message: &str) -> String {
        std::fs::write(root.join(file), content).unwrap();
        git_in(root, &["add", "-A"]);
        git_in(root, &["commit", "-q", "-m", message]);
        git_in(root, &["rev-parse", "HEAD"])
    }

    #[tokio::test]
    async fn a_red_that_passes_on_recheck_counts_green_and_tells_nobody() {
        // The gate passes only once the branch `pass` exists. Branches are shared by every
        // worktree, so the postgate tree sees the one created in the fixture's repository.
        let f = fixture(Some(
            "gate_command: \"git rev-parse --verify --quiet refs/heads/pass\"\n\
             gate_after_land: true\n",
        ))
        .await;
        tokio::spawn(verify_exec::run_executor(f.ex.clone()));

        tick_until(&f, |s| matches!(s, Step::Red { .. })).await;
        git_in(&f.root, &["branch", "pass"]);

        let step = tick_until(&f, |s| matches!(s, Step::Flaky(_))).await;
        assert_eq!(step, Step::Flaky(f.tip.clone()));

        let s = verify_postgate::load(&f.pool, "alpha")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(s.last_green_sha.as_deref(), Some(f.tip.as_str()));
        assert_eq!(s.red_phase, None);
        assert!(s.red_groups.is_empty());
        assert_eq!(count(&f.pool, "feed").await, 0, "a flake tells nobody");
        assert_eq!(units_by(&f.pool, "flake-check").await, 1);
        assert_eq!(units_by(&f.pool, "bisect").await, 0);
    }

    #[tokio::test]
    async fn a_confirmed_red_bisects_to_the_culprit_and_tells_the_owner() {
        let f = fixture(Some(
            "gate_command: \"git grep -q good -- a.txt\"\ngate_after_land: true\n",
        ))
        .await;
        let c1 = commit_file(&f.root, "a.txt", "good\n", "c1");
        tokio::spawn(verify_exec::run_executor(f.ex.clone()));
        let step = tick_until(&f, |s| matches!(s, Step::Green(_))).await;
        assert_eq!(step, Step::Green(c1.clone()));

        let _c2 = commit_file(&f.root, "b.txt", "b\n", "c2");
        let c3 = commit_file(&f.root, "a.txt", "bad\n", "c3 breaks the gate");
        let c4 = commit_file(&f.root, "c.txt", "c\n", "c4");

        let step = tick_until(&f, |s| matches!(s, Step::Reported { .. })).await;
        assert_eq!(
            step,
            Step::Reported {
                sha: c4.clone(),
                verdict: crate::verify::bisect::Verdict::Culprit {
                    sha: c3.clone(),
                    also_suspect: Vec::new(),
                },
            }
        );

        assert_eq!(units_by(&f.pool, "flake-check").await, 1);
        assert_eq!(units_by(&f.pool, "bisect").await, 2);
        let lines: Vec<(Option<String>, String, String)> =
            sqlx::query_as("SELECT project_id, kind, summary FROM feed")
                .fetch_all(&f.pool)
                .await
                .unwrap();
        assert_eq!(lines.len(), 1, "one line for the owner");
        assert_eq!(lines[0].0.as_deref(), Some("alpha"));
        assert_eq!(lines[0].1, "postgate_red");
        assert!(
            lines[0].2.contains(&c3[..10]),
            "the culprit is named: {}",
            lines[0].2
        );
        assert!(
            lines[0].2.contains("Nothing was reverted"),
            "{}",
            lines[0].2
        );

        let s = verify_postgate::load(&f.pool, "alpha")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(s.red_phase, None);
        assert_eq!(s.culprit_sha.as_deref(), Some(c3.as_str()));
        assert_eq!(s.last_green_sha.as_deref(), Some(c1.as_str()));
        assert_eq!(
            git_in(&f.root, &["rev-parse", "main"]),
            c4,
            "nothing was reverted"
        );
    }

    #[tokio::test]
    async fn a_red_with_no_green_baseline_is_reported_inconclusive_without_probing() {
        let f = fixture(Some(
            "gate_command: \"git no-such-subcommand\"\ngate_after_land: true\n",
        ))
        .await;
        tokio::spawn(verify_exec::run_executor(f.ex.clone()));

        let step = tick_until(&f, |s| matches!(s, Step::Reported { .. })).await;
        assert_eq!(
            step,
            Step::Reported {
                sha: f.tip.clone(),
                verdict: crate::verify::bisect::Verdict::Inconclusive {
                    candidates: Vec::new(),
                    also_suspect: Vec::new(),
                },
            }
        );
        assert_eq!(units_by(&f.pool, "bisect").await, 0, "nothing to probe");
        assert_eq!(count(&f.pool, "feed").await, 1, "the owner is told");
        let summary: String = sqlx::query_scalar("SELECT summary FROM feed")
            .fetch_one(&f.pool)
            .await
            .unwrap();
        assert!(summary.contains("no green commit"), "{summary}");
    }

    #[tokio::test]
    async fn a_bisect_probe_left_running_across_a_restart_is_followed_not_resubmitted() {
        let f = fixture(Some(GATE_ON)).await;
        let base = f.tip.clone();
        let c2 = commit_file(&f.root, "b.txt", "b\n", "c2");
        let c3 = commit_file(&f.root, "c.txt", "c\n", "c3");
        // The daemon "died" mid-bisection: green at the base, red at c3, candidates [c2, c3].
        verify_postgate::mark_covered(&f.pool, "alpha", "main", &base)
            .await
            .unwrap();
        assert!(
            verify_postgate::start(&f.pool, "alpha", "main", &c3, None)
                .await
                .unwrap()
        );
        assert!(
            verify_postgate::finish_red(&f.pool, "alpha", &c3, &["gate_command".to_owned()])
                .await
                .unwrap()
        );
        assert!(
            verify_postgate::begin_bisect(&f.pool, "alpha", &c3)
                .await
                .unwrap()
        );

        // No executor yet: the probe is submitted once and then only polled.
        let step = step_of(&f).await.expect("a pass for alpha");
        assert!(
            matches!(&step, Step::Probe { sha, .. } if *sha == c2),
            "the middle candidate is probed first: {step:?}"
        );
        assert_eq!(count(&f.pool, "verify_requests").await, 1);
        assert!(matches!(step_of(&f).await, Some(Step::Waiting { .. })));

        tokio::spawn(verify_exec::run_executor(f.ex.clone()));
        let step = tick_until(&f, |s| matches!(s, Step::Reported { .. })).await;
        assert_eq!(
            step,
            Step::Reported {
                sha: c3.clone(),
                verdict: crate::verify::bisect::Verdict::Culprit {
                    sha: c3.clone(),
                    also_suspect: Vec::new(),
                },
            }
        );
        assert_eq!(
            count(&f.pool, "verify_requests").await,
            1,
            "the running probe was followed, never resubmitted"
        );
    }

    /// The same window for a probe: submitted, then the daemon died before `set_probe_request`.
    #[tokio::test]
    async fn a_probe_submitted_but_never_recorded_adopts_its_request_instead_of_submitting_another()
    {
        let f = fixture(Some(GATE_ON)).await;
        let base = f.tip.clone();
        let c2 = commit_file(
            &f.root, "b.txt", "b
", "c2",
        );
        let c3 = commit_file(
            &f.root, "c.txt", "c
", "c3",
        );
        verify_postgate::mark_covered(&f.pool, "alpha", "main", &base)
            .await
            .unwrap();
        assert!(
            verify_postgate::start(&f.pool, "alpha", "main", &c3, None)
                .await
                .unwrap()
        );
        assert!(
            verify_postgate::finish_red(&f.pool, "alpha", &c3, &["gate_command".to_owned()])
                .await
                .unwrap()
        );
        assert!(
            verify_postgate::begin_bisect(&f.pool, "alpha", &c3)
                .await
                .unwrap()
        );

        let step = step_of(&f).await.expect("a pass for alpha");
        let Step::Probe { sha, request } = step else {
            panic!("the middle candidate is probed first: {step:?}")
        };
        assert_eq!(sha, c2);
        assert_eq!(count(&f.pool, "verify_requests").await, 1);

        // The crash: the probe is claimed and submitted, its ticket id was never stored.
        sqlx::query("UPDATE postgate_state SET probe_request_id = NULL WHERE project_id = 'alpha'")
            .execute(&f.pool)
            .await
            .unwrap();

        let step = step_of(&f).await.expect("a pass for alpha");
        assert_eq!(step, Step::Probe { sha: c2, request });
        let s = verify_postgate::load(&f.pool, "alpha")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(s.probe_request_id, Some(request));
        assert_eq!(
            count(&f.pool, "verify_requests").await,
            1,
            "the probe already submitted was adopted, not queued a second time"
        );
    }

    /// Adoption is bounded by the claim: a request from an EARLIER claim is never taken for the
    /// current one, or a new tip would inherit the previous tip's verdict.
    #[tokio::test]
    async fn a_request_older_than_the_claim_is_not_adopted() {
        let f = fixture(Some(GATE_ON)).await;
        let step = tick_until(&f, |s| matches!(s, Step::Started { .. })).await;
        let Step::Started { request, .. } = step else {
            unreachable!()
        };
        // That gate ends and a new one is claimed: the floor moves past the old request.
        verify_postgate::abandon(&f.pool, "alpha", &f.tip)
            .await
            .unwrap();
        assert!(
            verify_postgate::start(&f.pool, "alpha", "main", &f.tip, None)
                .await
                .unwrap()
        );
        assert_eq!(
            verify_postgate::orphaned_request(&f.pool, "alpha")
                .await
                .unwrap(),
            None,
            "request {request} belongs to the claim before this one"
        );
    }

    // --- the revert of a confirmed culprit ---

    /// The rules of the confirmed-culprit scenarios: the gate passes while `a.txt` says `good`.
    pub(super) const REVERT_OFF: &str =
        "gate_command: \"git grep -q good -- a.txt\"\ngate_after_land: true\n";
    const REVERT_ON: &str = "gate_command: \"git grep -q good -- a.txt\"\ngate_after_land: true\n\
                             revert_on_red: true\n";

    /// Drives `alpha` to a confirmed culprit: green at `c1`, then `c3` breaks the gate and `c4` lands
    /// on top of it. Returns `(c3, c4)` once the owner has been told. The verify executor is left
    /// running; the vcs queue's executor is not, so a queued revert stays `queued`.
    async fn confirmed_culprit(f: &Fixture) -> (String, String) {
        let c1 = commit_file(&f.root, "a.txt", "good\n", "c1");
        tokio::spawn(verify_exec::run_executor(f.ex.clone()));
        tick_until(f, |s| matches!(s, Step::Green(sha) if *sha == c1)).await;

        commit_file(&f.root, "b.txt", "b\n", "c2");
        let c3 = commit_file(&f.root, "a.txt", "bad\n", "c3 breaks the gate");
        let c4 = commit_file(&f.root, "c.txt", "c\n", "c4");

        let step = tick_until(f, |s| matches!(s, Step::Reported { .. })).await;
        assert!(
            matches!(
                &step,
                Step::Reported {
                    verdict: crate::verify::bisect::Verdict::Culprit { sha, .. },
                    ..
                } if *sha == c3
            ),
            "the culprit is c3: {step:?}"
        );
        (c3, c4)
    }

    /// `master-red` of `alpha`, as the claims store sees it.
    pub(super) async fn incident(f: &Fixture) -> Option<crate::task_claims::TaskRow> {
        incident::live_master_red(&f.pool, "alpha").await
    }

    /// Drives `alpha` as `confirmed_culprit` does but stops as soon as the first bisection probe is
    /// submitted: the incident exists, the owner has not been told yet. Returns `(c3, c4)`.
    pub(super) async fn red_until_probe(f: &Fixture) -> (String, String) {
        let c1 = commit_file(&f.root, "a.txt", "good\n", "c1");
        tokio::spawn(verify_exec::run_executor(f.ex.clone()));
        tick_until(f, |s| matches!(s, Step::Green(sha) if *sha == c1)).await;
        commit_file(&f.root, "b.txt", "b\n", "c2");
        let c3 = commit_file(&f.root, "a.txt", "bad\n", "c3 breaks the gate");
        let c4 = commit_file(&f.root, "c.txt", "c\n", "c4");
        tick_until(f, |s| matches!(s, Step::Probe { .. })).await;
        (c3, c4)
    }

    #[tokio::test]
    async fn a_confirmed_red_opens_the_master_red_incident_with_its_context() {
        let f = fixture(Some(REVERT_OFF)).await;
        let (c3, _c4) = confirmed_culprit(&f).await;

        let row = incident(&f)
            .await
            .expect("a confirmed red opens the incident");
        assert_eq!(
            row.status,
            Status::Open,
            "without revert_on_red nobody claims it"
        );
        assert_eq!(row.holder_kind, None);
        let state = verify_postgate::load(&f.pool, "alpha")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            row.detail["red_since_sha"],
            serde_json::json!(state.red_since_sha)
        );
        // Proved failing at the red sha, so a verify finds the incident fresh there and does not
        // re-prove what the postgate is bisecting.
        assert!(state.red_sha.is_some());
        assert_eq!(
            row.checked_sha, state.red_sha,
            "the confirmed red sha is the incident's checked_sha"
        );
        assert_eq!(
            row.detail["red_groups"],
            serde_json::json!(["gate_command"])
        );
        // The fixture's gate_command prints no test ids, so the runner gave none: empty, not guessed.
        assert_eq!(
            row.detail["red_tests"],
            serde_json::json!([]),
            "this runner names no tests"
        );
        assert_eq!(row.detail["culprit_sha"], serde_json::json!(c3));
        assert!(
            row.guard_paths.is_empty(),
            "no ids from the runner, so nothing to guard"
        );
        assert_eq!(
            row.hint_paths,
            vec!["a.txt".to_owned()],
            "the culprit's own files"
        );

        // Further passes neither duplicate it nor claim it.
        let _ = step_of(&f).await;
        assert_eq!(count(&f.pool, "task_claims").await, 1);
        assert_eq!(incident(&f).await.unwrap().status, Status::Open);
    }

    /// What the gate ticket's failing units named reaches the incident: the tests in `red_tests`,
    /// their files in `guard_paths` (the land gate bites on those), and a later pass
    /// without ids (`bisect_step`, `report_red`) wipes neither. The ticket-to-`RedFailures` step is
    /// `fold_failures`, tested pure.
    #[tokio::test]
    async fn the_failing_tests_and_files_of_the_gate_ticket_reach_the_incident() {
        let f = fixture(Some(REVERT_OFF)).await;
        let (_c3, _c4) = red_until_probe(&f).await;
        let state = verify_postgate::load(&f.pool, "alpha")
            .await
            .unwrap()
            .unwrap();
        let named = incident::RedFailures {
            tests: vec!["core::a::boom".to_owned()],
            files: vec!["core/src/a.rs".to_owned()],
            output: vec![incident::RedUnitOutput {
                step: "core: cargo nextest run".to_owned(),
                exit_code: Some(101),
                tail: "test result: FAILED".to_owned(),
            }],
        };
        let row = incident::ensure_incident(&f.pool, "alpha", &f.root, &state, Some(&named))
            .await
            .unwrap();
        assert_eq!(
            row.detail["red_tests"],
            serde_json::json!(["core::a::boom"])
        );
        assert_eq!(row.guard_paths, vec!["core/src/a.rs".to_owned()]);
        assert_eq!(
            row.detail["red_output"][0]["tail"],
            serde_json::json!("test result: FAILED")
        );
        assert!(state.red_sha.is_some());
        assert_eq!(row.checked_sha, state.red_sha, "returned with the red sha");
        assert_eq!(
            incident(&f).await.unwrap().checked_sha,
            state.red_sha,
            "and persisted"
        );

        // A later pass that has no ids (the bisection's) keeps what the ticket named.
        let again = incident::ensure_incident(&f.pool, "alpha", &f.root, &state, None)
            .await
            .unwrap();
        assert_eq!(again.id, row.id, "adopted, not duplicated");
        assert_eq!(
            again.detail["red_tests"],
            serde_json::json!(["core::a::boom"])
        );
        assert_eq!(again.detail["red_output"], row.detail["red_output"]);
        assert_eq!(again.guard_paths, vec!["core/src/a.rs".to_owned()]);
        let stored = incident(&f).await.unwrap();
        assert_eq!(
            stored.guard_paths,
            vec!["core/src/a.rs".to_owned()],
            "persisted, not only returned"
        );
    }

    #[tokio::test]
    async fn a_red_that_passes_on_recheck_opens_no_incident() {
        let f = fixture(Some(
            "gate_command: \"git rev-parse --verify --quiet refs/heads/pass\"\n\
             gate_after_land: true\n",
        ))
        .await;
        tokio::spawn(verify_exec::run_executor(f.ex.clone()));
        tick_until(&f, |s| matches!(s, Step::Red { .. })).await;
        assert_eq!(
            count(&f.pool, "task_claims").await,
            0,
            "an unconfirmed red is not an incident"
        );
        git_in(&f.root, &["branch", "pass"]);
        tick_until(&f, |s| matches!(s, Step::Flaky(_))).await;
        assert_eq!(count(&f.pool, "task_claims").await, 0);
    }

    /// Ends every queued unit as `status` (no executor runs in these tests).
    async fn end_queued_units(f: &Fixture, status: &str) {
        sqlx::query(
            "UPDATE verify_runs SET status = ?, finished_at = ?, output_tail = 'timeout' \
             WHERE status = 'queued'",
        )
        .bind(status)
        .bind(chrono::Utc::now().to_rfc3339())
        .execute(&f.pool)
        .await
        .unwrap();
    }

    /// Like `end_queued_units`, but stores `tail` as the units' output tail.
    async fn end_queued_units_with_tail(f: &Fixture, status: &str, tail: &str) {
        sqlx::query(
            "UPDATE verify_runs SET status = ?, finished_at = ?, output_tail = ? \
             WHERE status = 'queued'",
        )
        .bind(status)
        .bind(chrono::Utc::now().to_rfc3339())
        .bind(tail)
        .execute(&f.pool)
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn a_stalled_tip_gate_is_unmeasured_not_red() {
        let f = fixture(Some(GATE_ON)).await;
        tick_until(&f, |s| matches!(s, Step::Started { .. })).await;
        let reason = "stalled: ran past the hard ceiling of 60 min";
        end_queued_units_with_tail(&f, "failed", &format!("{reason}\nx\n{reason}")).await;
        tick_until(&f, |s| matches!(s, Step::Abandoned { .. })).await;

        let s = verify_postgate::load(&f.pool, "alpha")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(s.red_phase, None);
        assert!(s.red_groups.is_empty());
        assert_eq!(s.last_green_sha, None);
        assert_eq!(s.unmeasured_runs, 1);
        assert_eq!(count(&f.pool, "task_claims").await, 0);

        let step = tick_until(&f, |s| matches!(s, Step::Started { .. })).await;
        assert!(matches!(step, Step::Started { ref sha, .. } if *sha == f.tip));
    }

    /// The status a stall kill is recorded with since `exit_status::stop_status`: `infra`, its
    /// `stalled:` lines kept. It must reach the same outcome as the old stall-only `failed` row.
    #[tokio::test]
    async fn an_infra_stalled_tip_gate_is_unmeasured_not_red() {
        let f = fixture(Some(GATE_ON)).await;
        tick_until(&f, |s| matches!(s, Step::Started { .. })).await;
        let reason = "stalled: no CPU/output for 10 min";
        end_queued_units_with_tail(&f, "infra", &format!("{reason}\nx\n{reason}")).await;
        tick_until(&f, |s| matches!(s, Step::Abandoned { .. })).await;

        let s = verify_postgate::load(&f.pool, "alpha")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(s.red_phase, None);
        assert!(s.red_groups.is_empty());
        assert_eq!(s.last_green_sha, None);
        assert_eq!(s.unmeasured_runs, 1);
        assert_eq!(count(&f.pool, "task_claims").await, 0);
        let step = tick_until(&f, |s| matches!(s, Step::Started { .. })).await;
        assert!(matches!(step, Step::Started { ref sha, .. } if *sha == f.tip));
    }

    /// A unit whose compiler died with no diagnostic is recorded `infra` (`exit_status::status_of`):
    /// the tip gate reads it as unmeasured, not as a red.
    #[tokio::test]
    async fn an_infra_compiler_death_tip_gate_is_unmeasured_not_red() {
        let f = fixture(Some(GATE_ON)).await;
        tick_until(&f, |s| matches!(s, Step::Started { .. })).await;
        let tail = "memory allocation of 1835008 bytes failed\nerror: could not compile `nucleos-core` (lib)\n\nCaused by:\n  process didn't exit successfully: `rustc.exe --crate-name nucleos_core` (exit code: 0xc0000409, STATUS_STACK_BUFFER_OVERRUN)";
        end_queued_units_with_tail(&f, "infra", tail).await;
        tick_until(&f, |s| matches!(s, Step::Abandoned { .. })).await;

        let s = verify_postgate::load(&f.pool, "alpha")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(s.red_phase, None);
        assert!(s.red_groups.is_empty());
        assert_eq!(s.last_green_sha, None);
        assert_eq!(s.unmeasured_runs, 1);
        assert_eq!(count(&f.pool, "task_claims").await, 0);
        let step = tick_until(&f, |s| matches!(s, Step::Started { .. })).await;
        assert!(matches!(step, Step::Started { ref sha, .. } if *sha == f.tip));
    }

    #[tokio::test]
    async fn a_red_tip_whose_recheck_also_fails_opens_the_incident() {
        let f = fixture(Some(GATE_ON)).await;
        tick_until(&f, |s| matches!(s, Step::Started { .. })).await;
        end_queued_units(&f, "failed").await;
        tick_until(&f, |s| matches!(s, Step::Red { .. })).await;
        tick_until(&f, |s| matches!(s, Step::Recheck { .. })).await;
        end_queued_units(&f, "failed").await;
        tick_until(&f, |s| matches!(s, Step::Confirmed(_))).await;

        assert!(incident(&f).await.is_some(), "failed + failed is a red");
    }

    #[tokio::test]
    async fn a_red_tip_whose_recheck_errors_is_not_red_and_is_gated_again() {
        let f = fixture(Some(GATE_ON)).await;
        tick_until(&f, |s| matches!(s, Step::Started { .. })).await;
        end_queued_units(&f, "failed").await;
        tick_until(&f, |s| matches!(s, Step::Red { .. })).await;
        tick_until(&f, |s| matches!(s, Step::Recheck { .. })).await;
        end_queued_units(&f, "errored").await;
        let step = tick_until(&f, |s| matches!(s, Step::Abandoned { .. })).await;
        assert!(
            matches!(step, Step::Abandoned { ref reason, .. } if reason == "gate did not finish")
        );

        assert_eq!(
            count(&f.pool, "task_claims").await,
            0,
            "no master-red ticket"
        );
        assert_eq!(units_by(&f.pool, "bisect").await, 0, "no bisection");
        let s = verify_postgate::load(&f.pool, "alpha")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(s.red_phase, None);
        assert!(s.red_groups.is_empty());
        assert_eq!(s.last_green_sha, None, "not counted green either");
        assert_eq!(s.unmeasured_runs, 1);

        // The existing retry path gates the same tip once more.
        let step = tick_until(&f, |s| matches!(s, Step::Started { .. })).await;
        assert!(matches!(step, Step::Started { ref sha, .. } if *sha == f.tip));
    }

    #[tokio::test]
    async fn an_errored_tip_gate_never_enters_red() {
        let f = fixture(Some(GATE_ON)).await;
        tick_until(&f, |s| matches!(s, Step::Started { .. })).await;
        end_queued_units(&f, "errored").await;
        tick_until(&f, |s| matches!(s, Step::Abandoned { .. })).await;

        let s = verify_postgate::load(&f.pool, "alpha")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(s.red_phase, None);
        assert!(s.red_groups.is_empty());
        assert_eq!(count(&f.pool, "task_claims").await, 0);
    }

    /// Every summary the feed holds, oldest first.
    async fn feed_summaries(pool: &sqlx::SqlitePool) -> Vec<String> {
        sqlx::query_scalar("SELECT summary FROM feed ORDER BY id")
            .fetch_all(pool)
            .await
            .unwrap()
    }

    /// `(id, op, origin, status, args)` of every row in the vcs queue.
    async fn queue_rows(pool: &sqlx::SqlitePool) -> Vec<(i64, String, String, String, String)> {
        sqlx::query_as("SELECT id, op, origin, status, args FROM vcs_requests ORDER BY id")
            .fetch_all(pool)
            .await
            .unwrap()
    }

    async fn lapse(pool: &sqlx::SqlitePool, id: i64) {
        let old = crate::execution::wave::stamp(chrono::Utc::now() - chrono::Duration::hours(1));
        sqlx::query("UPDATE task_claims SET lease_until = ? WHERE id = ?")
            .bind(old)
            .bind(id)
            .execute(pool)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn when_the_session_lease_lapses_the_next_pass_claims_and_reverts() {
        let f = fixture(Some(REVERT_ON)).await;
        let (c3, _c4) = red_until_probe(&f).await;
        let row = incident(&f).await.unwrap();
        let session = Holder {
            kind: HolderKind::Session,
            id: "sess-1".to_owned(),
            worktree: "C:/wt/session".to_owned(),
        };
        crate::task_claims::store::claim_by_id(&f.pool, row.id, &session, chrono::Utc::now())
            .await
            .unwrap();
        tick_until(&f, |s| matches!(s, Step::Reported { .. })).await;
        assert!(queue_rows(&f.pool).await.is_empty());

        // Still live: passes change nothing.
        let _ = step_of(&f).await;
        assert!(queue_rows(&f.pool).await.is_empty());

        lapse(&f.pool, row.id).await;
        let step = tick_until(&f, |s| matches!(s, Step::IncidentTaken { .. })).await;
        assert!(
            matches!(&step, Step::IncidentTaken { incident, merge_sha } if *incident == row.id && *merge_sha == c3),
            "{step:?}"
        );
        let taken = incident(&f).await.unwrap();
        assert_eq!(taken.holder_kind, Some(HolderKind::Postgate));
        let expired: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM task_claim_events WHERE task_id = ? AND event = 'expired_reclaimed'",
        )
        .bind(row.id)
        .fetch_one(&f.pool)
        .await
        .unwrap();
        assert_eq!(expired, 1);

        tick_until(&f, |s| matches!(s, Step::Reverting { .. })).await;
        assert_eq!(queue_rows(&f.pool).await.len(), 1, "exactly one revert");
    }

    #[tokio::test]
    async fn with_revert_on_red_off_the_incident_stays_open_through_any_number_of_passes() {
        let f = fixture(Some(REVERT_OFF)).await;
        let _ = confirmed_culprit(&f).await;
        for _ in 0..3 {
            let _ = step_of(&f).await;
        }
        assert_eq!(incident(&f).await.unwrap().status, Status::Open);
        assert!(queue_rows(&f.pool).await.is_empty());
    }

    /// A revert the queue really could not perform (publication or conflict) is not tried again for
    /// the same culprit: that would loop. The incident stays `open`, announced in the feed by
    /// `fail_revert`, and any session may claim it.
    #[tokio::test]
    async fn a_revert_that_failed_for_real_frees_the_incident_and_is_not_tried_again() {
        let f = fixture(Some(REVERT_ON)).await;
        let (c3, _c4) = confirmed_culprit(&f).await;
        let step = tick_until(&f, |s| matches!(s, Step::Reverting { .. })).await;
        let Step::Reverting { request, .. } = step else {
            unreachable!("tick_until returned a step it was not asked for");
        };
        sqlx::query("UPDATE vcs_requests SET status = 'failed', failure_reason = ? WHERE id = ?")
            .bind("the revert conflicted")
            .bind(request)
            .execute(&f.pool)
            .await
            .unwrap();
        tick_until(&f, |s| matches!(s, Step::RevertFailed { .. })).await;

        let row = incident(&f).await.unwrap();
        assert_eq!(row.status, Status::Open, "the gate let go of the incident");
        assert_eq!(row.detail["revert_failed_for"], serde_json::json!(c3));
        assert!(
            feed_summaries(&f.pool)
                .await
                .last()
                .is_some_and(|line| line.contains("the revert conflicted")),
            "the owner is told"
        );

        // Still on: no second attempt for the same culprit, however many passes.
        for _ in 0..3 {
            let step = step_of(&f).await;
            assert!(
                !matches!(
                    step,
                    Some(Step::IncidentTaken { .. } | Step::Reverting { .. })
                ),
                "{step:?}"
            );
        }
        assert_eq!(
            queue_rows(&f.pool).await.len(),
            1,
            "only the request that failed"
        );
        // Open means a session can have it.
        let session = Holder {
            kind: HolderKind::Session,
            id: "sess-2".to_owned(),
            worktree: "C:/wt/two".to_owned(),
        };
        let won =
            crate::task_claims::store::claim_by_id(&f.pool, row.id, &session, chrono::Utc::now())
                .await
                .unwrap();
        assert!(matches!(won, ClaimOutcome::Won { .. }));
    }

    /// The failure marker is written before `fail_revert` clears the state. A crash after both but
    /// before the incident is released leaves the gate's own claim in place and the state free: with
    /// the marker already there, no pass starts a second revert (a revert loop).
    #[tokio::test]
    async fn a_failed_revert_whose_release_never_happened_is_not_started_again() {
        let f = fixture(Some(REVERT_ON)).await;
        let (c3, _c4) = confirmed_culprit(&f).await;
        tick_until(&f, |s| matches!(s, Step::Reverting { .. })).await;

        assert!(
            incident::mark_revert_failed(&f.pool, "alpha", &c3, incident::RevertEnd::Failed).await
        );
        assert!(
            verify_postgate::fail_revert(&f.pool, "alpha", &c3, "the revert conflicted")
                .await
                .unwrap()
        );
        // Crash here: `settle_after_revert` (the release) never runs.
        let row = incident(&f).await.unwrap();
        assert_eq!(
            row.holder_kind,
            Some(HolderKind::Postgate),
            "still the gate's claim"
        );
        assert_eq!(row.detail["revert_failed_for"], serde_json::json!(c3));

        for _ in 0..3 {
            let step = step_of(&f).await;
            assert!(
                !matches!(
                    step,
                    Some(Step::IncidentTaken { .. } | Step::Reverting { .. })
                ),
                "{step:?}"
            );
        }
        assert_eq!(queue_rows(&f.pool).await.len(), 1, "only the first revert");
    }

    // --- an untrustworthy red names nobody; a culprit is reproduced before it is reverted ---

    fn state_with_probes(base: &State, probes: Vec<(String, Probe)>) -> State {
        State {
            probes,
            ..base.clone()
        }
    }

    #[tokio::test]
    async fn an_inconclusive_probe_or_a_tainted_gate_downgrades_a_culprit_to_unattributed() {
        let f = fixture(Some(REVERT_OFF)).await;
        let (c3, _c4) = confirmed_culprit(&f).await;
        let state = verify_postgate::load(&f.pool, "alpha")
            .await
            .unwrap()
            .unwrap();
        let culprit = || Verdict::Culprit {
            sha: c3.clone(),
            also_suspect: Vec::new(),
        };
        let green = state_with_probes(&state, vec![(c3.clone(), Probe::Green)]);
        let (verdict, why) = unattribute(culprit(), &green, false);
        assert_eq!(verdict, culprit(), "clean probes keep the culprit");
        assert_eq!(why, None);

        let skipped = state_with_probes(
            &state,
            vec![
                (c3.clone(), Probe::Green),
                (c3.clone(), Probe::Inconclusive),
            ],
        );
        let (verdict, why) = unattribute(culprit(), &skipped, false);
        assert!(
            matches!(&verdict, Verdict::Inconclusive { candidates, .. } if *candidates == vec![c3.clone()]),
            "{verdict:?}"
        );
        assert!(why.is_some_and(|reason| reason.contains("inconclusive")));

        let (verdict, why) = unattribute(culprit(), &green, true);
        assert!(
            matches!(verdict, Verdict::Inconclusive { .. }),
            "{verdict:?}"
        );
        assert!(why.is_some_and(|reason| reason.contains("watchdog")));

        // A verdict that named nobody is left as it is.
        assert_eq!(
            unattribute(Verdict::NoCandidates, &skipped, true),
            (Verdict::NoCandidates, None)
        );
    }

    #[tokio::test]
    async fn a_gate_that_ran_past_the_idle_hold_cap_reports_unattributed_and_schedules_a_rerun() {
        let f = fixture(Some(REVERT_ON)).await;
        let c1 = commit_file(&f.root, "a.txt", "good\n", "c1");
        tokio::spawn(verify_exec::run_executor(f.ex.clone()));
        tick_until(&f, |s| matches!(s, Step::Green(sha) if *sha == c1)).await;
        commit_file(&f.root, "b.txt", "b\n", "c2");
        commit_file(&f.root, "a.txt", "bad\n", "c3 breaks the gate");
        let c4 = commit_file(&f.root, "c.txt", "c\n", "c4");
        watchdog::taint_gate("alpha");

        let step = tick_until(&f, |s| matches!(s, Step::Reported { .. })).await;
        assert!(
            matches!(
                &step,
                Step::Reported {
                    verdict: Verdict::Inconclusive { .. },
                    ..
                }
            ),
            "no culprit is named: {step:?}"
        );
        let summary = feed_summaries(&f.pool).await.join("\n");
        assert!(summary.contains("UNATTRIBUTED"), "{summary}");
        let row = incident(&f).await.unwrap();
        assert!(row.detail.get("unattributed").is_some(), "{:?}", row.detail);
        let state = verify_postgate::load(&f.pool, "alpha")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(state.revert_merge_sha, None, "no revert was started");
        assert_eq!(state.unmeasured_runs, 1, "a re-run is scheduled");
        assert_eq!(state.last_attempted_sha.as_deref(), Some(c4.as_str()));
        assert!(queue_rows(&f.pool).await.is_empty(), "nothing was queued");
    }

    #[tokio::test]
    async fn the_failing_step_is_re_run_at_the_culprit_before_the_revert_is_queued() {
        let f = fixture(Some(REVERT_ON)).await;
        let (_c3, _c4) = confirmed_culprit(&f).await;
        let before = units_by(&f.pool, "bisect").await;
        tick_until(&f, |s| matches!(s, Step::Reverting { .. })).await;
        assert_eq!(
            units_by(&f.pool, "bisect").await,
            before + 1,
            "one re-run at the culprit, then the revert"
        );
        assert_eq!(queue_rows(&f.pool).await.len(), 1);
    }

    #[tokio::test]
    async fn a_red_that_does_not_reproduce_at_the_culprit_is_recorded_and_not_reverted() {
        let f = fixture(Some(REVERT_ON)).await;
        let (c3, _c4) = confirmed_culprit(&f).await;
        let state = loop {
            let _ = step_of(&f).await;
            let state = verify_postgate::load(&f.pool, "alpha")
                .await
                .unwrap()
                .unwrap();
            if state.revert_merge_sha.is_some() {
                break state;
            }
        };
        assert_eq!(state.revert_merge_sha.as_deref(), Some(c3.as_str()));
        let step = repro::drop_revert(&f.ex, "alpha", &f.root, &state, "the step passed").await;
        assert!(matches!(step, Step::RevertFailed { .. }), "{step:?}");
        assert!(queue_rows(&f.pool).await.is_empty(), "no revert was queued");
        assert!(
            incident(&f).await.is_none(),
            "a red that did not reproduce leaves no open master-red ticket"
        );
        assert!(
            feed_summaries(&f.pool)
                .await
                .last()
                .is_some_and(|line| line.contains("NOT reproduced")),
            "the owner is told"
        );
        for _ in 0..3 {
            let step = step_of(&f).await;
            assert!(!matches!(step, Some(Step::Reverting { .. })), "{step:?}");
        }
        assert!(queue_rows(&f.pool).await.is_empty());
    }

    /// `revert_on_red` switched off before the queue got the revert is the owner changing their mind,
    /// not a failed revert: the gate lets go of the incident (a session may take it) but marks
    /// nothing, so switching the revert back on resumes it.
    #[tokio::test]
    async fn a_revert_dropped_by_the_switch_going_off_resumes_when_the_switch_is_back_on() {
        let f = fixture(Some(REVERT_ON)).await;
        let (c3, _c4) = confirmed_culprit(&f).await;
        crate::project::rules::testing::publish_rules("alpha", REVERT_OFF);
        tick_until(&f, |s| matches!(s, Step::RevertFailed { .. })).await;

        let row = incident(&f).await.unwrap();
        assert_eq!(row.status, Status::Open, "the gate let go of the incident");
        assert_eq!(row.holder_kind, None);
        assert!(
            row.detail.get("revert_failed_for").is_none(),
            "{:?}",
            row.detail
        );
        // Off: any number of passes change nothing.
        for _ in 0..2 {
            let _ = step_of(&f).await;
        }
        assert!(queue_rows(&f.pool).await.is_empty());

        crate::project::rules::testing::publish_rules("alpha", REVERT_ON);
        let step = tick_until(&f, |s| matches!(s, Step::IncidentTaken { .. })).await;
        assert!(
            matches!(&step, Step::IncidentTaken { merge_sha, .. } if *merge_sha == c3),
            "{step:?}"
        );
        tick_until(&f, |s| matches!(s, Step::Reverting { .. })).await;
        assert_eq!(queue_rows(&f.pool).await.len(), 1, "exactly one revert");
    }

    /// `takeover_step` only acts on the tip the red was found on. A target that moved on since is
    /// judged again by the gate, never reverted on the strength of a red that is out of date.
    #[tokio::test]
    async fn a_takeover_never_reverts_a_stale_red() {
        let f = fixture(Some(REVERT_ON)).await;
        let (_c3, _c4) = red_until_probe(&f).await;
        let row = incident(&f).await.unwrap();
        let session = Holder {
            kind: HolderKind::Session,
            id: "sess-1".to_owned(),
            worktree: "C:/wt/session".to_owned(),
        };
        crate::task_claims::store::claim_by_id(&f.pool, row.id, &session, chrono::Utc::now())
            .await
            .unwrap();
        tick_until(&f, |s| matches!(s, Step::Reported { .. })).await;
        lapse(&f.pool, row.id).await;

        // Called with a tip the gate never attempted: nothing, though the claim has lapsed.
        let state = verify_postgate::load(&f.pool, "alpha")
            .await
            .unwrap()
            .unwrap();
        let rules = crate::project::rules::autopilot("alpha").unwrap();
        let stale_tip = "0000000000000000000000000000000000000001";
        assert!(
            incident::takeover_step(&f.ex, "alpha", &f.root, &state, stale_tip, &rules)
                .await
                .is_none()
        );
        assert!(queue_rows(&f.pool).await.is_empty());

        // And through the tick: the target moves on (a fix landed by hand) before the lapse is seen.
        let c5 = commit_file(&f.root, "d.txt", "d\n", "c5 moves the target");
        let step = step_of(&f).await;
        assert!(
            !matches!(step, Some(Step::IncidentTaken { .. })),
            "{step:?}"
        );
        let after = verify_postgate::load(&f.pool, "alpha")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(after.revert_merge_sha, None);
        assert!(queue_rows(&f.pool).await.is_empty());
        assert_eq!(git_in(&f.root, &["rev-parse", "main"]), c5);
    }

    /// With the switch off (every project today) the owner gets the plain red line and
    /// nothing else moves: no queued request, no revert columns, `main` where it was. This is the
    /// default's whole contract, so it is pinned beside the tests that turn the switch on.
    #[tokio::test]
    async fn with_the_revert_switch_off_a_culprit_is_reported_and_nothing_is_queued() {
        let f = fixture(Some(REVERT_OFF)).await;
        let (c3, c4) = confirmed_culprit(&f).await;

        let lines = feed_summaries(&f.pool).await;
        assert_eq!(lines.len(), 1, "one line for the owner: {lines:?}");
        assert!(lines[0].contains(&c3[..10]), "{}", lines[0]);
        assert!(lines[0].contains("Nothing was reverted"), "{}", lines[0]);

        // A further pass must not queue anything either.
        let _ = step_of(&f).await;
        assert!(queue_rows(&f.pool).await.is_empty(), "nothing is queued");

        let s = verify_postgate::load(&f.pool, "alpha")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(s.culprit_sha.as_deref(), Some(c3.as_str()));
        assert_eq!(s.revert_merge_sha, None);
        assert_eq!(s.revert_request_id, None);
        assert_eq!(s.revert_sha, None);
        assert_eq!(s.fix_branch, None);
        assert_eq!(s.fix_run_id, None);
        assert_eq!(git_in(&f.root, &["rev-parse", "main"]), c4);
    }

    /// With the switch on, exactly one `revert` is queued for the culprit, by the daemon on the
    /// owner's standing order (`daemon`, already `queued`), and the feed says what is about to be
    /// undone rather than "nothing was reverted".
    #[tokio::test]
    async fn with_the_revert_switch_on_a_culprit_queues_one_revert_and_the_feed_says_so() {
        let f = fixture(Some(REVERT_ON)).await;
        let (c3, c4) = confirmed_culprit(&f).await;

        let lines = feed_summaries(&f.pool).await;
        assert_eq!(lines.len(), 1, "one line for the owner: {lines:?}");
        assert!(lines[0].contains(&c3[..10]), "{}", lines[0]);
        assert!(lines[0].contains("reverting it on main"), "{}", lines[0]);
        assert!(!lines[0].contains("Nothing was reverted"), "{}", lines[0]);

        let step = tick_until(&f, |s| matches!(s, Step::Reverting { .. })).await;
        let Step::Reverting { merge_sha, request } = step else {
            unreachable!("tick_until returned a step it was not asked for");
        };
        assert_eq!(merge_sha, c3);

        let rows = queue_rows(&f.pool).await;
        assert_eq!(rows.len(), 1, "exactly one request: {rows:?}");
        assert_eq!(rows[0].0, request);
        assert_eq!(rows[0].1, "revert");
        assert_eq!(rows[0].2, "daemon");
        assert_eq!(rows[0].3, "queued");
        assert!(rows[0].4.contains(&c3), "the args name the culprit");

        // Followed, never resubmitted.
        assert!(matches!(step_of(&f).await, Some(Step::Waiting { .. })));
        assert_eq!(queue_rows(&f.pool).await.len(), 1);

        let s = verify_postgate::load(&f.pool, "alpha")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(s.revert_merge_sha.as_deref(), Some(c3.as_str()));
        assert_eq!(s.revert_request_id, Some(request));
        assert_eq!(s.revert_sha, None);
        assert_eq!(
            git_in(&f.root, &["rev-parse", "main"]),
            c4,
            "the queue's executor is not running here: nothing has moved"
        );
    }

    #[tokio::test]
    async fn with_revert_on_red_the_gate_claims_the_incident_and_then_reverts() {
        let f = fixture(Some(REVERT_ON)).await;
        let (c3, _c4) = confirmed_culprit(&f).await;

        let row = incident(&f).await.expect("the incident");
        assert_eq!(row.status, Status::Claimed);
        assert_eq!(row.holder_kind, Some(HolderKind::Postgate));
        assert_eq!(row.holder_id.as_deref(), Some("alpha"));
        let expected = verify_postgate::postgate_worktree(&f.root)
            .to_string_lossy()
            .into_owned();
        assert_eq!(
            row.holder_worktree.as_deref(),
            Some(expected.as_str()),
            "the land gate recognises the gate's own landings by this worktree"
        );
        let s = verify_postgate::load(&f.pool, "alpha")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            s.revert_merge_sha.as_deref(),
            Some(c3.as_str()),
            "the revert did start"
        );

        // Idempotent: another pass reclaims as the same holder without losing to itself.
        let step = step_of(&f).await;
        assert!(!matches!(step, Some(Step::Failed(_))), "{step:?}");
        assert_eq!(
            incident(&f).await.unwrap().holder_id.as_deref(),
            Some("alpha")
        );
        assert!(
            queue_rows(&f.pool).await.len() <= 1,
            "never a second revert"
        );
    }

    #[tokio::test]
    async fn a_live_session_owner_stops_the_revert_and_the_feed_says_who_has_it() {
        let f = fixture(Some(REVERT_ON)).await;
        let (_c3, c4) = red_until_probe(&f).await;
        let row = incident(&f)
            .await
            .expect("the incident exists before the first probe");
        let session = Holder {
            kind: HolderKind::Session,
            id: "sess-1".to_owned(),
            worktree: "C:/wt/session".to_owned(),
        };
        let won =
            crate::task_claims::store::claim_by_id(&f.pool, row.id, &session, chrono::Utc::now())
                .await
                .unwrap();
        assert!(matches!(won, ClaimOutcome::Won { .. }));

        tick_until(&f, |s| matches!(s, Step::Reported { .. })).await;

        let s = verify_postgate::load(&f.pool, "alpha")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            s.revert_merge_sha, None,
            "a live owner means the daemon does not revert"
        );
        assert!(queue_rows(&f.pool).await.is_empty());
        let lines = feed_summaries(&f.pool).await;
        assert_eq!(lines.len(), 1, "{lines:?}");
        assert!(lines[0].contains(&format!("#{}", row.id)), "{}", lines[0]);
        assert!(lines[0].contains("session sess-1"), "{}", lines[0]);
        assert!(lines[0].contains("Nothing was reverted"), "{}", lines[0]);
        let after = incident(&f).await.unwrap();
        assert_eq!(after.holder_id.as_deref(), Some("sess-1"));
        assert_eq!(git_in(&f.root, &["rev-parse", "main"]), c4);
    }

    #[tokio::test]
    async fn an_incident_that_vanished_before_the_claim_is_opened_again_once() {
        let f = fixture(Some(REVERT_ON)).await;
        let (_c3, _c4) = red_until_probe(&f).await;
        let stale = incident(&f).await.expect("the incident");
        let state = verify_postgate::load(&f.pool, "alpha")
            .await
            .unwrap()
            .unwrap();
        // The row goes away between `ensure_incident` and the claim (a green closing it and a purge
        // is the realistic cause; here it is deleted outright).
        sqlx::query("DELETE FROM task_claim_events WHERE task_id = ?")
            .bind(stale.id)
            .execute(&f.pool)
            .await
            .unwrap();
        sqlx::query("DELETE FROM task_claims WHERE id = ?")
            .bind(stale.id)
            .execute(&f.pool)
            .await
            .unwrap();

        let right = incident::claim_for_revert(&f.pool, "alpha", &f.root, &state, &stale).await;

        assert!(
            matches!(right, incident::RevertRight::Mine),
            "the retry opened a fresh row and won it"
        );
        let fresh = incident(&f).await.expect("a new incident");
        assert_ne!(fresh.id, stale.id);
        assert_eq!(fresh.holder_id.as_deref(), Some("alpha"));
    }

    #[tokio::test]
    async fn a_green_on_a_descendant_closes_the_incident_and_tells_the_owning_session() {
        let f = fixture(Some(REVERT_ON)).await;
        let (_c3, _c4) = red_until_probe(&f).await;
        let row = incident(&f).await.expect("the incident");
        let now = chrono::Utc::now();
        crate::task_claims::sessions::touch_session(
            &f.pool,
            "sess-1",
            "C:/wt/session",
            "alpha",
            now,
        )
        .await
        .unwrap();
        let session = Holder {
            kind: HolderKind::Session,
            id: "sess-1".to_owned(),
            worktree: "C:/wt/session".to_owned(),
        };
        crate::task_claims::store::claim_by_id(&f.pool, row.id, &session, now)
            .await
            .unwrap();
        tick_until(&f, |s| matches!(s, Step::Reported { .. })).await;

        // The session fixes the target itself: a later commit goes green without a gate.
        let c5 = commit_file(&f.root, "d.txt", "d\n", "c5 the session's fix");
        verify_postgate::mark_covered(&f.pool, "alpha", "main", &c5)
            .await
            .unwrap();
        let _ = step_of(&f).await;

        assert!(incident(&f).await.is_none(), "the incident is closed");
        let status: String = sqlx::query_scalar("SELECT status FROM task_claims WHERE id = ?")
            .bind(row.id)
            .fetch_one(&f.pool)
            .await
            .unwrap();
        assert_eq!(status, "done");
        let notices = crate::task_claims::sessions::take_notices(
            &f.pool,
            "sess-1",
            crate::task_claims::HolderKind::Session,
            "sess-1",
            chrono::Utc::now(),
        )
        .await
        .unwrap();
        assert!(
            matches!(notices.as_slice(), [crate::task_claims::Notice::IncidentClosed { sha, .. }] if sha.as_deref() == Some(c5.as_str())),
            "the owning session hears it: {notices:?}"
        );
    }

    #[tokio::test]
    async fn a_green_that_is_not_a_descendant_of_the_red_leaves_the_incident_open() {
        let f = fixture(Some(REVERT_OFF)).await;
        let (_c3, _c4) = confirmed_culprit(&f).await;
        let root_commit = git_in(&f.root, &["rev-list", "--max-parents=0", "HEAD"]);
        verify_postgate::mark_covered(&f.pool, "alpha", "main", &root_commit)
            .await
            .unwrap();
        let _ = step_of(&f).await;
        assert!(
            incident(&f).await.is_some(),
            "a green on a commit from before the break proves nothing about the break"
        );
    }

    /// An engaged kill switch holds the revert before its first submit: nothing is queued, and it
    /// goes ahead on the pass after the switch is released.
    #[tokio::test]
    async fn a_pending_revert_waits_while_the_kill_switch_is_engaged() {
        let f = fixture(Some(REVERT_ON)).await;
        let (c3, _c4) = confirmed_culprit(&f).await;

        crate::governance::autopilot::set_kill_switch(&f.pool, true)
            .await
            .unwrap();
        for _ in 0..3 {
            assert!(matches!(step_of(&f).await, Some(Step::Waiting { .. })));
        }
        assert!(
            queue_rows(&f.pool).await.is_empty(),
            "nothing is queued under the kill switch"
        );
        let s = verify_postgate::load(&f.pool, "alpha")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(s.revert_merge_sha.as_deref(), Some(c3.as_str()));
        assert_eq!(s.revert_request_id, None);

        crate::governance::autopilot::set_kill_switch(&f.pool, false)
            .await
            .unwrap();
        tick_until(&f, |s| matches!(s, Step::Reverting { .. })).await;
        assert_eq!(queue_rows(&f.pool).await.len(), 1);
    }

    /// `revert_on_red` turned off between the report and the submit: nothing is queued, the
    /// pending revert is cleared, and the owner is told plainly that nothing was reverted.
    #[tokio::test]
    async fn a_pending_revert_is_dropped_when_the_switch_is_turned_off() {
        let f = fixture(Some(REVERT_ON)).await;
        let (c3, c4) = confirmed_culprit(&f).await;

        crate::project::rules::testing::publish_rules("alpha", REVERT_OFF);
        let step = tick_until(&f, |s| matches!(s, Step::RevertFailed { .. })).await;
        let Step::RevertFailed { merge_sha, .. } = step else {
            unreachable!("tick_until returned a step it was not asked for");
        };
        assert_eq!(merge_sha, c3);

        assert!(queue_rows(&f.pool).await.is_empty(), "nothing is queued");
        let lines = feed_summaries(&f.pool).await;
        let last = lines.last().expect("the owner is told");
        assert!(last.contains("NOT made"), "{last}");
        assert!(last.contains("revert_on_red"), "{last}");
        let s = verify_postgate::load(&f.pool, "alpha")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(s.revert_merge_sha, None);
        assert_eq!(s.revert_request_id, None);
        assert_eq!(git_in(&f.root, &["rev-parse", "main"]), c4);
    }

    /// Rules that cannot be read at the moment of the submit do not drop the revert as if the
    /// switch were off. It is held (`Waiting`), nothing is queued, the feed says the rules could not
    /// be read, and once they are readable again the revert goes ahead.
    #[tokio::test]
    async fn a_pending_revert_is_held_when_the_rules_cannot_be_read() {
        let f = fixture(Some(REVERT_ON)).await;
        let (c3, c4) = confirmed_culprit(&f).await;

        crate::project::rules::testing::publish_unreadable(
            "alpha",
            "autopilot",
            "revert_on_red: invalid type: sequence, expected a boolean",
        );
        let state = verify_postgate::load(&f.pool, "alpha")
            .await
            .unwrap()
            .unwrap();
        let step = revert_step(&f.ex, "alpha", &f.root, &state).await;
        assert!(
            matches!(step, Step::Waiting { ref sha } if *sha == c3),
            "{step:?}"
        );

        assert!(queue_rows(&f.pool).await.is_empty(), "nothing is queued");
        let s = verify_postgate::load(&f.pool, "alpha")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(s.revert_merge_sha.as_deref(), Some(c3.as_str()));
        let lines = feed_summaries(&f.pool).await;
        let last = lines.last().expect("the owner is told");
        assert!(last.contains("could not be read"), "{last}");
        assert!(!last.contains("turned off"), "{last}");
        assert_eq!(git_in(&f.root, &["rev-parse", "main"]), c4);

        crate::project::rules::testing::publish_rules("alpha", REVERT_ON);
        tick_until(&f, |s| matches!(s, Step::Reverting { .. })).await;
        assert_eq!(queue_rows(&f.pool).await.len(), 1);
    }

    /// The stored form of the held revert: the project's `autopilot` document is stored but no longer
    /// fits its type (nothing on disk says so), and the revert is HELD with the reason in the feed line,
    /// not started and not dropped.
    #[tokio::test]
    async fn a_pending_revert_is_held_when_the_stored_rules_cannot_be_read() {
        let f = fixture(Some(REVERT_ON)).await;
        let (c3, c4) = confirmed_culprit(&f).await;

        crate::project::rules::testing::publish_unreadable(
            "alpha",
            "autopilot",
            "revert_on_red: invalid type: sequence, expected a boolean",
        );
        let state = verify_postgate::load(&f.pool, "alpha")
            .await
            .unwrap()
            .unwrap();
        let step = revert_step(&f.ex, "alpha", &f.root, &state).await;
        assert!(
            matches!(step, Step::Waiting { ref sha } if *sha == c3),
            "{step:?}"
        );

        assert!(queue_rows(&f.pool).await.is_empty(), "nothing is queued");
        let lines = feed_summaries(&f.pool).await;
        let last = lines.last().expect("the owner is told");
        assert!(last.contains("could not be read"), "{last}");
        assert!(
            last.contains("expected a boolean"),
            "the reason is in the line: {last}"
        );
        assert_eq!(git_in(&f.root, &["rev-parse", "main"]), c4);
    }

    /// A pass skips a project whose stored rules cannot be read: nothing is started on rules nobody
    /// can read. The fixture's file stays readable, so only the snapshot can say otherwise.
    #[tokio::test]
    async fn a_pass_skips_a_project_whose_stored_rules_cannot_be_read() {
        let f = fixture(Some(
            "gate_command: \"git --version\"
gate_after_land: true
",
        ))
        .await;
        crate::project::rules::testing::publish_rules(
            "alpha",
            "gate_command: \"git --version\"
gate_after_land: true
",
        );
        assert!(step_of(&f).await.is_some(), "readable rules are ticked");

        crate::project::rules::testing::publish_unreadable("alpha", "autopilot", "unknown field");

        assert!(
            step_of(&f).await.is_none(),
            "an unreadable stored document skips the project"
        );
    }

    /// A crash between the submit and the store of the ticket leaves a queued revert with no id in
    /// the state: the restart adopts that row and does not submit a second one.
    #[tokio::test]
    async fn a_revert_already_queued_for_the_culprit_is_adopted_not_resubmitted() {
        let f = fixture(Some(REVERT_ON)).await;
        let (c3, _c4) = confirmed_culprit(&f).await;

        let repo = vcs::resolve_repo(&f.pool, "alpha").await.unwrap();
        let op = Op::Revert {
            merge_sha: CommitSha::new(&c3).unwrap(),
            target: Branch::new("main").unwrap(),
        };
        let existing = vcs::submit_declared(&f.pool, &repo, &op, Origin::Human)
            .await
            .unwrap();

        let step = tick_until(&f, |s| matches!(s, Step::Reverting { .. })).await;
        let Step::Reverting { request, .. } = step else {
            unreachable!("tick_until returned a step it was not asked for");
        };
        assert_eq!(request, existing);
        let rows = queue_rows(&f.pool).await;
        assert_eq!(rows.len(), 1, "no second revert: {rows:?}");
        let s = verify_postgate::load(&f.pool, "alpha")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(s.revert_request_id, Some(existing));
    }

    /// Once the queue has published the revert, the worker prepares `fix/<source>-<sha7>`: a branch
    /// whose tip is a revert of the revert, so it carries the culprit's tree again on top of the
    /// target. Here there is no queued merge row to name the source, so the name falls back to
    /// `merge`.
    #[tokio::test]
    async fn a_succeeded_revert_opens_a_fix_branch_whose_first_commit_reverts_the_revert() {
        let f = fixture(Some(REVERT_ON)).await;
        let (c3, c4) = confirmed_culprit(&f).await;
        let step = tick_until(&f, |s| matches!(s, Step::Reverting { .. })).await;
        let Step::Reverting { request, .. } = step else {
            unreachable!("tick_until returned a step it was not asked for");
        };

        // What the queue would have published: a revert of the culprit on top of the target.
        git_in(&f.root, &["revert", "--no-edit", &c3]);
        let revert = git_in(&f.root, &["rev-parse", "HEAD"]);
        sqlx::query("UPDATE vcs_requests SET status = 'succeeded', result_sha = ? WHERE id = ?")
            .bind(&revert)
            .bind(request)
            .execute(&f.pool)
            .await
            .unwrap();

        let step = tick_until(&f, |s| matches!(s, Step::FixBranch { .. })).await;
        let expected = format!("fix/merge-{}", &c3[..7]);
        assert_eq!(
            step,
            Step::FixBranch {
                branch: expected.clone()
            }
        );

        let branch_ref = format!("refs/heads/{expected}");
        assert_eq!(
            git_in(&f.root, &["rev-parse", &format!("{branch_ref}^1")]),
            revert,
            "the first commit sits directly on the revert"
        );
        assert_eq!(
            git_in(&f.root, &["rev-parse", &format!("{branch_ref}^{{tree}}")]),
            git_in(&f.root, &["rev-parse", &format!("{c4}^{{tree}}")]),
            "reverting the revert puts the culprit's work back"
        );
        assert_eq!(
            git_in(&f.root, &["rev-parse", "main"]),
            revert,
            "main is the revert and stays there"
        );

        let s = verify_postgate::load(&f.pool, "alpha")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(s.revert_sha.as_deref(), Some(revert.as_str()));
        assert_eq!(s.fix_branch.as_deref(), Some(expected.as_str()));
        assert_eq!(
            s.fix_run_id, None,
            "no run yet: the correction loop opens it"
        );
        let lines = feed_summaries(&f.pool).await;
        assert!(
            lines.last().is_some_and(|line| line.contains(&expected)),
            "the feed names the branch: {lines:?}"
        );
    }

    /// A revert the queue could not perform is told to the owner with its reason, no branch is
    /// made, and the state is free again: the same request is not retried and nothing is left half
    /// open.
    #[tokio::test]
    async fn a_failed_revert_is_reported_and_no_branch_is_made() {
        let f = fixture(Some(REVERT_ON)).await;
        let (c3, c4) = confirmed_culprit(&f).await;
        let step = tick_until(&f, |s| matches!(s, Step::Reverting { .. })).await;
        let Step::Reverting { request, .. } = step else {
            unreachable!("tick_until returned a step it was not asked for");
        };

        sqlx::query("UPDATE vcs_requests SET status = 'failed', failure_reason = ? WHERE id = ?")
            .bind("the revert conflicted")
            .bind(request)
            .execute(&f.pool)
            .await
            .unwrap();

        let step = tick_until(&f, |s| matches!(s, Step::RevertFailed { .. })).await;
        let Step::RevertFailed { merge_sha, reason } = step else {
            unreachable!("tick_until returned a step it was not asked for");
        };
        assert_eq!(merge_sha, c3);
        assert!(reason.contains("the revert conflicted"), "{reason}");

        let lines = feed_summaries(&f.pool).await;
        let last = lines.last().expect("the owner is told");
        assert!(last.contains("the revert conflicted"), "{last}");
        assert!(last.to_lowercase().contains("fail"), "{last}");
        assert!(
            last.contains(&format!("vcs request #{request}")),
            "the line names the vcs request: {last}"
        );

        assert_eq!(
            git_in(&f.root, &["branch", "--list", "fix/*"]),
            "",
            "no branch is made"
        );
        assert_eq!(git_in(&f.root, &["rev-parse", "main"]), c4);
        let s = verify_postgate::load(&f.pool, "alpha")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(s.revert_merge_sha, None);
        assert_eq!(s.revert_request_id, None);
        assert_eq!(s.revert_sha, None);
        assert_eq!(s.fix_branch, None);
        assert!(!s.revert_in_flight() && !s.revert_pending());

        // Free means free: the next pass queues nothing.
        let _ = step_of(&f).await;
        assert_eq!(queue_rows(&f.pool).await.len(), 1, "never resubmitted");
    }

    /// A project whose revert has landed and whose fix branch is prepared, waiting for its
    /// correction run, with a real `AppState` to open it in.
    struct CorrectionFixture {
        state: crate::state::AppState,
        fix_branch: String,
        _env: crate::execution::worktree::WorktreeRootOverride,
        _roots: tempfile::TempDir,
        /// The rules this test thread reads, as in `fixture`.
        _machine: crate::project::rules::testing::Home,
        _container: tempfile::TempDir,
    }

    async fn correction_fixture() -> CorrectionFixture {
        // Before `test_state_with_runner`, whose `hold_shared` takes nothing on a scoped thread.
        let machine = crate::project::rules::testing::Home::scoped();
        let container = space_free_tempdir("nucleos-correction-");
        let root = container.path().join("repo");
        crate::execution::git_exec::testkit::initialize_repo(&root);
        // `initialize_repo` copies one template, so every such repository shares the seed sha;
        // an empty commit of its own keeps the `(project, sha)` process-wide caches apart, as in
        // `fixture`.
        let serial = FIXTURES.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        git_in(
            &root,
            &[
                "commit",
                "-q",
                "--allow-empty",
                "-m",
                &format!("unique #{serial}"),
            ],
        );
        let roots = space_free_tempdir("nucleos-correction-wt-");
        let env = crate::execution::worktree::WorktreeRootOverride::set(&root, roots.path());

        let fix_branch = "fix/merge-1a2b3c4".to_owned();
        let tip = git_in(&root, &["rev-parse", "HEAD"]);
        git_in(&root, &["checkout", "-q", "-b", &fix_branch]);
        std::fs::write(root.join("fix.txt"), "the work the run builds on\n").unwrap();
        git_in(&root, &["add", "-A"]);
        git_in(&root, &["commit", "-q", "-m", "revert the revert"]);
        git_in(&root, &["checkout", "-q", "-"]);

        let (state, _runner) = crate::execution::runs::testkit::test_state_with_runner(
            Some(Duration::from_secs(30)),
            Duration::from_secs(120),
        )
        .await;
        sqlx::query(
            "INSERT INTO autopilot_state (project_id, mode, project_root) \
             VALUES ('alpha', 'active', ?)",
        )
        .bind(root.to_string_lossy().into_owned())
        .execute(&state.pool)
        .await
        .unwrap();
        verify_postgate::mark_covered(&state.pool, "alpha", "main", &tip)
            .await
            .unwrap();
        // The state the worker leaves behind once the fix branch exists and no run does.
        sqlx::query(
            "UPDATE postgate_state SET culprit_sha = ?, revert_merge_sha = ?, \
                    revert_request_id = 7, revert_sha = ?, fix_branch = ? \
             WHERE project_id = 'alpha'",
        )
        .bind(&tip)
        .bind(&tip)
        .bind(&tip)
        .bind(&fix_branch)
        .execute(&state.pool)
        .await
        .unwrap();

        CorrectionFixture {
            state,
            fix_branch,
            _env: env,
            _roots: roots,
            _machine: machine,
            _container: container,
        }
    }

    /// One correction run per fix branch: it is opened on that branch, the id is recorded so no
    /// second pass opens another, and the owner is told which run to look at.
    #[tokio::test]
    async fn open_corrections_opens_one_run_per_fix_branch_and_records_it() {
        let f = correction_fixture().await;

        let opened = open_corrections(&f.state).await;
        assert_eq!(opened.len(), 1, "one run for the one fix branch");
        let run = opened[0];

        let s = verify_postgate::load(&f.state.pool, "alpha")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(s.fix_run_id, Some(run));

        let (cwd, prompt): (String, String) =
            sqlx::query_as("SELECT cwd, prompt FROM runs WHERE id = ?")
                .bind(run)
                .fetch_one(&f.state.pool)
                .await
                .unwrap();
        assert!(
            prompt.contains(&f.fix_branch),
            "the prompt names the branch"
        );
        assert!(
            Path::new(&cwd).join("fix.txt").exists(),
            "the run starts on the fix branch's work"
        );

        let lines = feed_summaries(&f.state.pool).await;
        assert!(
            lines
                .iter()
                .any(|l| l.contains(&format!("correction run {run}")) && l.contains(&f.fix_branch)),
            "the feed names the run and the branch: {lines:?}"
        );

        assert!(
            open_corrections(&f.state).await.is_empty(),
            "a branch that has its run gets no second one"
        );
        assert_eq!(count(&f.state.pool, "runs").await, 1);
    }

    /// The correction run reintroduces the reverted change, which is other work.
    /// It claims the fix branch (`fix_run_id`) and nothing else; the incident is not read or written.
    #[tokio::test]
    async fn opening_a_correction_run_does_not_touch_the_incident() {
        let f = correction_fixture().await;
        let pool = &f.state.pool;
        let key =
            crate::task_claims::keys::normalize(crate::task_claims::MASTER_RED_KEY, Path::new("/"))
                .unwrap();
        let session = Holder {
            kind: HolderKind::Session,
            id: "sess-1".to_owned(),
            worktree: "C:/wt/session".to_owned(),
        };
        let new = crate::task_claims::NewTask {
            key,
            kind: crate::task_claims::TaskKind::Incident,
            title: "main is red".to_owned(),
            detail: serde_json::json!({}),
            guard_paths: vec![],
            hint_paths: vec![],
        };
        crate::task_claims::store::claim(pool, "alpha", new, &session, chrono::Utc::now())
            .await
            .unwrap();
        let events_before = count(pool, "task_claim_events").await;

        assert_eq!(open_corrections(&f.state).await.len(), 1);

        let status: String = sqlx::query_scalar("SELECT status FROM task_claims")
            .fetch_one(pool)
            .await
            .unwrap();
        assert_eq!(status, "claimed");
        assert_eq!(count(pool, "task_claim_events").await, events_before);
    }

    /// A full project is not a failure: the claim is given back so a later pass tries again. A
    /// correction is a finisher, so "full" means the limit and the finishers' reserve both taken.
    /// The engaged kill switch stops every pass before it claims anything.
    #[tokio::test]
    async fn open_corrections_releases_its_claim_when_busy_and_waits_for_the_kill_switch() {
        let f = correction_fixture().await;
        let pool = &f.state.pool;

        // The project's only slot is held by a run parked for approval.
        sqlx::query("UPDATE autopilot_global SET max_concurrent_slots = 1")
            .execute(pool)
            .await
            .unwrap();
        let pinned = sqlx::query(
            "INSERT INTO runs (project_id, cwd, prompt, status, mode, created_at) \
             VALUES ('alpha', 'unused', 'pinned', 'awaiting_approval', 'worktree', ?)",
        )
        .bind(chrono::Utc::now().to_rfc3339())
        .execute(pool)
        .await
        .unwrap()
        .last_insert_rowid();
        crate::execution::concurrency::claim(
            pool,
            "alpha",
            crate::execution::worktree::Owner::Run(pinned),
        )
        .await
        .expect("the parked run holds the slot");

        // A correction is a finisher, so it may take the reserve above the project limit; the
        // reserve is filled too, and only then is the project full for it.
        for _ in 0..crate::execution::concurrency::FINISH_RESERVE {
            let finisher: i64 = sqlx::query_scalar(
                "INSERT INTO runs (project_id, cwd, prompt, status, mode, created_at) \
                 VALUES ('alpha', 'unused', 'finishing', 'running', 'worktree', ?) RETURNING id",
            )
            .bind(chrono::Utc::now().to_rfc3339())
            .fetch_one(pool)
            .await
            .unwrap();
            assert!(matches!(
                crate::execution::concurrency::claim_as(
                    pool,
                    "alpha",
                    crate::execution::worktree::Owner::Run(finisher),
                    crate::execution::concurrency::Class::Finish,
                )
                .await
                .unwrap(),
                crate::execution::concurrency::ClaimOutcome::Claimed(_)
            ));
        }
        let held = 1 + crate::execution::concurrency::FINISH_RESERVE;

        assert!(open_corrections(&f.state).await.is_empty(), "no room");
        let s = verify_postgate::load(pool, "alpha").await.unwrap().unwrap();
        assert_eq!(s.fix_run_id, None, "the claim was released, not kept at 0");
        assert_eq!(
            count(pool, "runs").await,
            held,
            "only the runs holding slots exist"
        );

        // Room again, but the kill switch is engaged: nothing is claimed or opened.
        sqlx::query("UPDATE autopilot_global SET max_concurrent_slots = 8")
            .execute(pool)
            .await
            .unwrap();
        crate::governance::autopilot::set_kill_switch(pool, true)
            .await
            .unwrap();
        assert!(open_corrections(&f.state).await.is_empty());
        let s = verify_postgate::load(pool, "alpha").await.unwrap().unwrap();
        assert_eq!(
            s.fix_run_id, None,
            "nothing was claimed under the kill switch"
        );
        assert_eq!(count(pool, "runs").await, held);

        // Released: the same branch gets its run on the next pass.
        crate::governance::autopilot::set_kill_switch(pool, false)
            .await
            .unwrap();
        let opened = open_corrections(&f.state).await;
        assert_eq!(opened.len(), 1);
        let s = verify_postgate::load(pool, "alpha").await.unwrap().unwrap();
        assert_eq!(s.fix_run_id, Some(opened[0]));
    }

    /// A definitive failure does not leave the claim at 0 for good. A branch may be
    /// tried `CORRECTION_ATTEMPTS` times, `CORRECTION_BACKOFF` apart; after the last it is given up.
    #[test]
    fn correction_retry_allows_three_attempts_spaced_by_the_backoff() {
        let base = chrono::Utc::now();
        assert_eq!(CORRECTION_ATTEMPTS, 3);
        assert_eq!(CORRECTION_BACKOFF, Duration::from_secs(10 * 60));
        let wait = chrono::Duration::from_std(CORRECTION_BACKOFF).unwrap();

        assert!(may_try(None, base), "a branch never tried is tried at once");

        let tried = crate::backoff_store::BackoffState {
            attempts: 1,
            next_allowed_at: base + wait,
        };
        assert!(!may_try(Some(&tried), base), "not in the same instant");
        assert!(
            !may_try(Some(&tried), base + wait - chrono::Duration::seconds(1)),
            "not a second before the backoff is over"
        );
        assert!(
            may_try(Some(&tried), base + wait),
            "once the backoff has passed"
        );

        assert!(after_failure(1), "the first failure releases the claim");
        assert!(after_failure(2), "the second failure releases the claim");
        assert!(!after_failure(3), "the third failure gives up");
    }

    /// A branch that cannot be opened (it does not exist) is a definitive failure. The claim
    /// goes back to `None` and the feed says it will try again; a second pass straight after opens
    /// nothing and writes nothing, because the backoff has not elapsed.
    #[tokio::test]
    async fn open_corrections_releases_its_claim_after_a_definitive_failure_and_waits_the_backoff()
    {
        let f = correction_fixture().await;
        let pool = &f.state.pool;
        // The count lives in the test's own database; a unique branch name is just a name nobody has.
        let missing = format!(
            "fix/missing-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        );
        sqlx::query("UPDATE postgate_state SET fix_branch = ? WHERE project_id = 'alpha'")
            .bind(&missing)
            .execute(pool)
            .await
            .unwrap();

        assert!(open_corrections(&f.state).await.is_empty(), "nothing opens");
        let s = verify_postgate::load(pool, "alpha").await.unwrap().unwrap();
        assert_eq!(
            s.fix_run_id, None,
            "a definitive failure releases the claim instead of keeping it at 0"
        );
        assert_eq!(
            count(pool, "runs").await,
            1,
            "the failed provisioning is kept as a failed run"
        );
        let lines = feed_summaries(pool).await;
        assert!(
            lines
                .iter()
                .any(|l| l.contains("trying again") && l.contains(&missing)),
            "the feed says it will try again and names the branch: {lines:?}"
        );

        assert!(
            open_corrections(&f.state).await.is_empty(),
            "the backoff has not elapsed"
        );
        let s = verify_postgate::load(pool, "alpha").await.unwrap().unwrap();
        assert_eq!(s.fix_run_id, None, "the second pass did not even claim");
        assert_eq!(
            count(pool, "runs").await,
            1,
            "the backoff opens no second run"
        );
        assert_eq!(
            feed_summaries(pool).await,
            lines,
            "the second pass wrote nothing to the feed"
        );
    }

    /// The backoff in the feed is derived from `CORRECTION_BACKOFF`, not typed by hand.
    #[test]
    fn backoff_text_names_whole_minutes_and_falls_back_to_seconds() {
        assert_eq!(backoff_text(CORRECTION_BACKOFF), "10 minutes");
        assert_eq!(backoff_text(Duration::from_secs(60)), "1 minute");
        assert_eq!(backoff_text(Duration::from_secs(90)), "90 seconds");
    }

    /// A released claim will be picked again, and the feed says when.
    #[test]
    fn correction_outcome_after_a_released_claim_names_the_backoff() {
        assert_eq!(correction_outcome(true, true), "trying again in 10 minutes");
    }

    /// A claim that could not be released stays at 0, so the feed must not promise a retry.
    #[test]
    fn correction_outcome_after_a_failed_release_says_nothing_will_retry() {
        let outcome = correction_outcome(true, false);
        assert!(!outcome.contains("trying again"), "{outcome}");
        assert!(outcome.contains("nothing will retry"), "{outcome}");
    }

    /// On the last attempt the feed gives up, whether or not a release was tried.
    #[test]
    fn correction_outcome_after_the_last_attempt_says_it_gave_up() {
        assert_eq!(correction_outcome(false, true), "gave up");
        assert_eq!(correction_outcome(false, false), "gave up");
    }

    /// How many `postgate_held` lines the feed holds.
    async fn held_lines(pool: &sqlx::SqlitePool) -> i64 {
        sqlx::query_scalar("SELECT COUNT(*) FROM feed WHERE kind = 'postgate_held'")
            .fetch_one(pool)
            .await
            .unwrap()
    }

    /// Plants what a passed daemon `verify` leaves behind: a `test`/`scope` ticket over
    /// `base` whose only unit counts as passed (reused from a green run) and whose recorded tree is
    /// the tree of `covered_tip`. Returns the ticket id.
    async fn seed_proof(f: &Fixture, base: &str, covered_tip: &str) -> i64 {
        use crate::verify::store::{self as verify_store, NewRequest, PlannedUnit};

        let worktree = f.root.to_string_lossy().into_owned();
        let id = verify_store::insert_request(
            &f.pool,
            &NewRequest {
                project_id: "alpha",
                worktree: &worktree,
                kind: "test",
                scope: "scope",
                base: Some(base),
                priority: crate::verify::runs::PRIORITY_INTERACTIVE,
                caller: "owner",
                note: None,
                unclaimed: &[],
            },
        )
        .await
        .unwrap();
        let unit = PlannedUnit {
            group: Some("g".to_owned()),
            argv: vec!["git".to_owned(), "--version".to_owned()],
            why: "paths: x".to_owned(),
            fingerprint: Some("f".to_owned()),
            cacheable: true,
            run_id: Some(1),
            cached_from: Some(1),
            skipped: None,
        };
        verify_store::set_plan(&f.pool, id, &[unit]).await.unwrap();
        let tree = git_in(&f.root, &["rev-parse", &format!("{covered_tip}^{{tree}}")]);
        assert!(
            verify_store::set_measured_tree(&f.pool, id, &tree)
                .await
                .unwrap()
        );
        id
    }

    #[tokio::test]
    async fn a_tip_whose_tree_a_daemon_verification_passed_is_not_gated_and_the_feed_says_so_once()
    {
        let f = fixture(Some(GATE_ON)).await;
        let first = git_in(&f.root, &["rev-parse", "HEAD~1"]);
        verify_postgate::mark_covered(&f.pool, "alpha", "main", &first)
            .await
            .unwrap();
        seed_proof(&f, &first, &f.tip).await;

        let step = step_of(&f).await;
        assert_eq!(step, Some(Step::Covered(f.tip.clone())));
        assert_eq!(
            count(&f.pool, "verify_requests").await,
            1,
            "only the seeded proof: no gate was submitted"
        );
        assert_eq!(held_lines(&f.pool).await, 1);
        let summaries = feed_summaries(&f.pool).await;
        assert!(
            summaries.iter().any(|s| s.contains(&f.tip[..7])),
            "the feed names the tip: {summaries:?}"
        );

        // A second look finds the tip attempted: still one line, still no gate.
        assert_eq!(
            step_of(&f).await,
            Some(Step::Idle(verify_batch::Idle::UpToDate))
        );
        assert_eq!(held_lines(&f.pool).await, 1);
        assert_eq!(count(&f.pool, "verify_requests").await, 1);

        let s = verify_postgate::load(&f.pool, "alpha")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(s.last_green_sha.as_deref(), Some(first.as_str()));
        assert_eq!(s.covered_sha.as_deref(), Some(f.tip.as_str()));
        assert_eq!(s.running_sha, None);
    }

    #[tokio::test]
    async fn a_cover_chains_on_the_previous_covered_tip_and_the_green_stays() {
        let f = fixture(Some(GATE_ON)).await;
        let first = git_in(&f.root, &["rev-parse", "HEAD~1"]);
        verify_postgate::mark_covered(&f.pool, "alpha", "main", &first)
            .await
            .unwrap();
        seed_proof(&f, &first, &f.tip).await;
        assert_eq!(step_of(&f).await, Some(Step::Covered(f.tip.clone())));

        // A later merge, proven over the previously covered tip (not over the green).
        let t2 = commit_file(&f.root, "b.txt", "x\n", "three");
        seed_proof(&f, &f.tip, &t2).await;

        assert_eq!(step_of(&f).await, Some(Step::Covered(t2.clone())));
        let s = verify_postgate::load(&f.pool, "alpha")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(s.covered_sha.as_deref(), Some(t2.as_str()));
        assert_eq!(
            s.last_green_sha.as_deref(),
            Some(first.as_str()),
            "a cover never moves the full green"
        );
        assert_eq!(
            count(&f.pool, "verify_requests").await,
            2,
            "two seeded proofs, no gate"
        );
        assert_eq!(held_lines(&f.pool).await, 2);
    }

    #[tokio::test]
    async fn with_an_interval_later_merges_wait_and_join_one_gate() {
        let f = fixture(Some(
            "gate_command: \"git --version\"\ngate_after_land: true\n\
             postgate_min_interval_mins: 60\n",
        ))
        .await;
        tokio::spawn(verify_exec::run_executor(f.ex.clone()));
        tick_until(&f, |s| matches!(s, Step::Green(_))).await;
        assert_eq!(count(&f.pool, "verify_requests").await, 1);

        // Two merges land inside the interval: each tick holds, on the newest tip.
        let c1 = commit_file(&f.root, "b.txt", "1\n", "three");
        let step = step_of(&f).await;
        assert!(
            matches!(&step, Some(Step::Held { sha, hold: verify_batch::Hold::Interval { .. } }) if *sha == c1),
            "{step:?}"
        );
        let c2 = commit_file(&f.root, "b.txt", "2\n", "four");
        let step = step_of(&f).await;
        assert!(
            matches!(&step, Some(Step::Held { sha, hold: verify_batch::Hold::Interval { .. } }) if *sha == c2),
            "{step:?}"
        );
        assert_eq!(held_lines(&f.pool).await, 1, "one line per episode");
        assert_eq!(count(&f.pool, "verify_requests").await, 1);

        // Once the interval has passed, ONE gate starts, for the latest tip.
        sqlx::query("UPDATE postgate_state SET last_started_at = datetime('now','-2 hours')")
            .execute(&f.pool)
            .await
            .unwrap();
        let step = tick_until(&f, |s| matches!(s, Step::Started { .. })).await;
        let Step::Started { sha, .. } = step else {
            unreachable!()
        };
        assert_eq!(sha, c2);
        assert_eq!(count(&f.pool, "verify_requests").await, 2);
    }

    #[tokio::test]
    async fn a_busy_machine_holds_the_gate_and_an_idle_one_starts_it() {
        let f = fixture(Some(
            "gate_command: \"git --version\"\ngate_after_land: true\n\
             postgate_idle_command: \"git no-such-subcommand\"\n",
        ))
        .await;

        for _ in 0..2 {
            let step = step_of(&f).await;
            assert_eq!(
                step,
                Some(Step::Held {
                    sha: f.tip.clone(),
                    hold: verify_batch::Hold::Busy,
                })
            );
        }
        assert_eq!(held_lines(&f.pool).await, 1, "one line per episode");
        assert_eq!(count(&f.pool, "verify_requests").await, 0);
        let summaries = feed_summaries(&f.pool).await;
        assert!(
            summaries.iter().any(|s| s.contains("no-such-subcommand")),
            "the feed names the command: {summaries:?}"
        );

        // The machine goes quiet: the same command now answers 0.
        crate::project::rules::testing::publish_rules(
            "alpha",
            "gate_command: \"git --version\"\ngate_after_land: true\n\
             postgate_idle_command: \"git --version\"\n",
        );
        let step = tick_until(&f, |s| matches!(s, Step::Started { .. })).await;
        let Step::Started { sha, .. } = step else {
            unreachable!()
        };
        assert_eq!(sha, f.tip);
        assert_eq!(count(&f.pool, "verify_requests").await, 1);
    }

    #[tokio::test]
    async fn an_idle_hold_older_than_the_cap_lets_the_gate_start_anyway() {
        let f = fixture(Some(
            "gate_command: \"git --version\"\ngate_after_land: true\n",
        ))
        .await;
        let rules = crate::config::AutopilotRules {
            postgate_idle_command: Some("git no-such-subcommand".to_owned()),
            ..Default::default()
        };
        // A project id of its own: the episode clocks are process-wide.
        let project = "alpha-hold-cap";
        watchdog::backdate_idle_episode(project, watchdog::hold_cap() + Duration::from_secs(60));
        let step = batch_hold(&f.pool, project, &f.root, "main", &f.tip, &rules).await;
        assert!(
            step.is_none(),
            "past the cap the busy answer no longer holds: {step:?}"
        );
        assert_eq!(held_lines(&f.pool).await, 0, "nothing was held");
    }

    // ---- Promotion of the integration branch to the release branch -------

    pub(super) const RELEASE_ON: &str =
        "gate_command: \"git --version\"\ngate_after_land: true\nrelease_branch: main\n";

    /// Creates `integ` on `main`'s tip with one more commit, and returns its tip. The checkout
    /// goes back to `main`.
    fn integ_one_ahead(f: &Fixture) -> String {
        git_in(&f.root, &["branch", "integ"]);
        git_in(&f.root, &["checkout", "-q", "integ"]);
        std::fs::write(f.root.join("integ.txt"), "integ\n").unwrap();
        git_in(&f.root, &["add", "-A"]);
        git_in(&f.root, &["commit", "-q", "-m", "integ work"]);
        let tip = git_in(&f.root, &["rev-parse", "HEAD"]);
        git_in(&f.root, &["checkout", "-q", "main"]);
        tip
    }

    /// Gives `main` a commit `integ` does not have.
    fn main_goes_its_own_way(f: &Fixture) {
        std::fs::write(f.root.join("direct.txt"), "direct\n").unwrap();
        git_in(&f.root, &["add", "-A"]);
        git_in(&f.root, &["commit", "-q", "-m", "a direct commit"]);
    }

    /// Runs the trigger once against the stored gate state and the published rules of `alpha`.
    async fn run_promotion(f: &Fixture) {
        let state = verify_postgate::load(&f.pool, "alpha")
            .await
            .unwrap()
            .expect("a gate state");
        let rules = crate::project::rules::autopilot("alpha").expect("the stored rules");
        promotion::enqueue_promotion_if_due(&f.pool, "alpha", &f.root, &state, &rules).await;
    }

    async fn promote_rows(f: &Fixture) -> Vec<(String, String)> {
        sqlx::query_as("SELECT status, args FROM vcs_requests WHERE op = 'promote' ORDER BY id")
            .fetch_all(&f.pool)
            .await
            .unwrap()
    }

    async fn diverged_is_open(f: &Fixture) -> bool {
        let key = crate::task_claims::machine::release_diverged_key();
        crate::task_claims::store::live_by_key(&f.pool, "alpha", &key, chrono::Utc::now())
            .await
            .unwrap()
            .is_some()
    }

    #[tokio::test]
    async fn promotion_is_not_enqueued_without_a_release_branch() {
        let f = fixture(Some(GATE_ON)).await;
        let green = integ_one_ahead(&f);
        verify_postgate::mark_covered(&f.pool, "alpha", "integ", &green)
            .await
            .unwrap();

        run_promotion(&f).await;

        assert!(promote_rows(&f).await.is_empty());
    }

    #[tokio::test]
    async fn promotion_is_enqueued_once_when_green_is_ahead_of_master() {
        let f = fixture(Some(RELEASE_ON)).await;
        let green = integ_one_ahead(&f);
        verify_postgate::mark_covered(&f.pool, "alpha", "integ", &green)
            .await
            .unwrap();

        run_promotion(&f).await;
        run_promotion(&f).await;

        let rows = promote_rows(&f).await;
        assert_eq!(rows.len(), 1, "one promote while it is pending: {rows:?}");
        let args: serde_json::Value = serde_json::from_str(&rows[0].1).unwrap();
        assert_eq!(args["from"].as_str(), Some("integ"));
        assert_eq!(args["to"].as_str(), Some("main"));
        let origin: String =
            sqlx::query_scalar("SELECT origin FROM vcs_requests WHERE op = 'promote'")
                .fetch_one(&f.pool)
                .await
                .unwrap();
        assert_eq!(origin, "daemon");
    }

    /// A stale `covered_sha` (only a red clears it) must not pin the promotion below a newer
    /// `last_green_sha`.
    #[tokio::test]
    async fn a_stale_covered_sha_does_not_pin_the_promotion_below_last_green() {
        let f = fixture(Some(RELEASE_ON)).await;
        let green = integ_one_ahead(&f);
        verify_postgate::mark_covered(&f.pool, "alpha", "integ", &green)
            .await
            .unwrap();
        // The cover is `main`'s own tip, an ancestor of the newer green sha.
        sqlx::query(
            "UPDATE postgate_state SET covered_sha = ?, last_green_sha = ? WHERE project_id = 'alpha'",
        )
        .bind(&f.tip)
        .bind(&green)
        .execute(&f.pool)
        .await
        .unwrap();

        run_promotion(&f).await;

        assert_eq!(
            promote_rows(&f).await.len(),
            1,
            "the newer green is promoted"
        );
    }

    #[tokio::test]
    async fn promotion_is_skipped_when_master_equals_green() {
        let f = fixture(Some(RELEASE_ON)).await;
        // `integ` is `main`'s own tip, and green.
        git_in(&f.root, &["branch", "integ"]);
        verify_postgate::mark_covered(&f.pool, "alpha", "integ", &f.tip)
            .await
            .unwrap();

        run_promotion(&f).await;

        assert!(promote_rows(&f).await.is_empty());
    }

    #[tokio::test]
    async fn promotion_is_skipped_while_release_diverged_is_open_and_not_ancestor() {
        let f = fixture(Some(RELEASE_ON)).await;
        let green = integ_one_ahead(&f);
        main_goes_its_own_way(&f);
        verify_postgate::mark_covered(&f.pool, "alpha", "integ", &green)
            .await
            .unwrap();
        crate::task_claims::machine::open_release_diverged_ticket(
            &f.pool,
            "alpha",
            serde_json::json!({ "release": "main", "green": green }),
            chrono::Utc::now(),
        )
        .await
        .unwrap();

        run_promotion(&f).await;

        assert!(
            promote_rows(&f).await.is_empty(),
            "no promote while diverged"
        );
        assert!(diverged_is_open(&f).await, "the incident stays open");
    }

    #[tokio::test]
    async fn promotion_closes_release_diverged_once_master_is_an_ancestor_again() {
        let f = fixture(Some(RELEASE_ON)).await;
        let green = integ_one_ahead(&f);
        verify_postgate::mark_covered(&f.pool, "alpha", "integ", &green)
            .await
            .unwrap();
        // The incident was opened while `main` had diverged; `main` is an ancestor of green now.
        crate::task_claims::machine::open_release_diverged_ticket(
            &f.pool,
            "alpha",
            serde_json::json!({ "release": "main", "green": green }),
            chrono::Utc::now(),
        )
        .await
        .unwrap();

        run_promotion(&f).await;

        assert!(!diverged_is_open(&f).await, "the incident is closed");
        assert_eq!(promote_rows(&f).await.len(), 1, "and the promote goes out");
    }
}
