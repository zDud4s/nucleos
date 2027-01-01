//! Tree-job driver tick: advances every unfinished tree job one step per pass.
//!
//! One pass over a job, under the job's lock (`http::job_lock`), in this order:
//!
//! 1. each branch, in name order: a branch whose node reported `done` is gated (the gate runs in a
//!    spawned task, never inside the tick); a `red` branch is fixed by relaunching its node with the
//!    findings, twice at most, then parked; a `green` branch has its merge queued or settled;
//! 2. the nodes of merged and dropped branches are closed with their report;
//! 3. landing: once the root reported `done` and every branch is finished, the root closes (last),
//!    and the job either finishes held or has its landing queued or settled.
//!
//! Every step reads the state it wrote (`merge_request_id`, `land_id`, `merge_sha`), so a pass that
//! finds nothing to do writes nothing and a restarted daemon picks up where the old one stopped.
//! Neither a transaction nor a lock on the pool outlives a call: the queue is asked with none held.
//! `decisions::park` takes the job's lock itself, so parks are collected and made after it is freed.

use std::future::Future;
use std::path::Path;
use std::pin::Pin;
use std::process::Stdio;
use std::sync::Arc;
use std::time::{Duration, Instant};

use chrono::{SecondsFormat, Utc};
use serde_json::Value;
use sqlx::SqlitePool;

use super::autofmt;
use super::decisions;
use super::engine::{apply_transition, branch_node_may_close};
use super::fix_prompt::{fix_suffix, last_findings};
use super::http::job_lock;
use super::ladder::{AutonomyLimits, Kind, Spent, Step};
use super::landing::{
    self, LandingError, MergeSettlement, check_may_land, check_may_merge, land_job, settle_land,
    settle_merge, submit_merge,
};
use super::merge_recovery;
use super::model::{JOB_TERMINAL_STATE, Manifest};
#[cfg(test)]
use super::no_change::NO_CHANGE_KEY;
use super::no_change::parked_as_no_change;
use super::open::{FIX_PREFIX, relaunch_node, run_is_live};
use super::pending_start::has_pending_starts;
use super::relaunch::{BUDGET_UNREADABLE, BudgetGate, budget_gate, refusal_question};
use super::rescue;
use super::retry;
use super::store::{self, TreeJob};
use crate::execution::git_exec::OPERATION_TIMEOUT;
use crate::execution::vcs::{Origin, ResolvedRepo, resolve_repo};
use crate::gate::GateOutcome;
use crate::state::AppState;
use crate::tree_cost::budget::{self as tree_budget, Permit};
use crate::verify::ScopeVerdict;
use crate::work_nodes::{self, CLOSE_STATUSES, CloseArgs, NodeLimits};
pub(super) use gate_task::in_flight as gate_in_flight;
use gate_task::spawn_gate;

mod catchup;
mod conflict;
mod fresh_gate;
#[cfg(test)]
mod fresh_gate_tests;
mod red_hold;
pub(super) mod red_streak;
mod regate;
#[cfg(test)]
mod regate_tests;
use conflict::{conflict_attempts, park_if_unclaimed};
#[cfg(test)]
mod blocked_base_tests;
#[cfg(test)]
mod catchup_tests;
mod gate_task;
pub(super) mod resync;
#[cfg(test)]
mod resync_tests;

/// How long the production gate waits for the verify queue.
const GATE_WAIT: Duration = Duration::from_secs(900);
/// How long a conflict may wait for a resolver run before the owner is asked instead.
pub(super) const RESOLVER_GRACE: Duration = Duration::from_secs(15 * 60);

/// What a gate measured for one branch. `Err` from a [`GateFn`] means nothing was measured (see
/// [`NotMeasured`]), so the branch stays where it was. `retry::apply_gate_answer` records it:
/// `Green` and `Red` as measured, `NothingRan` as green unmeasured, `Inherited` as green with its
/// note named, `BaseRed` as a hold.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum GateVerdict {
    Green,
    Red {
        summary: String,
    },
    /// The test map selects no unit for the branch's diff: nothing ran, so nothing could fail.
    NothingRan,
    /// Red, but not the branch's failure, as `note` says, so no fix is spent on it: every failed
    /// test is already red on the base under a master incident (`verify::inherit::inherited_red`),
    /// or the failed tests are exactly the ones the node declared `red_expected` (`gate`).
    Inherited {
        note: String,
    },
    /// Red on what the base already has, outside the branch's diff: the branch is held for the base
    /// (`inherited_wait`), neither green nor the branch's failure.
    BaseRed {
        note: String,
        base_sha: Option<String>,
    },
}

/// Why a gate has no verdict for a branch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum NotMeasured {
    /// The ticket is still running and a later tick reads it. Waiting is never counted.
    Running(String),
    /// The gate ended without measuring anything: the ticket errored or vanished, the submission
    /// was refused, the worktree could not be read. Counted against `retry::GATE_ATTEMPTS`.
    Failed(String),
}

impl From<String> for NotMeasured {
    fn from(reason: String) -> Self {
        NotMeasured::Failed(reason)
    }
}

pub(super) type GateFuture = Pin<Box<dyn Future<Output = Result<GateVerdict, NotMeasured>> + Send>>;

/// Runs the gate of one branch: called with `(job id, branch name)`. The driver spawns the future
/// and never awaits it inside a tick.
pub(super) type GateFn = Arc<dyn Fn(String, String) -> GateFuture + Send + Sync>;

/// A branch to park after the job's lock is released: `(node id, question)`.
pub(super) type Park = (String, String);

/// One pass over every unfinished job. A failure on one job is logged and never stops the others.
pub async fn tick(state: &AppState) {
    // Closes the decisions nothing can act on any more; it also runs on the first tick after start.
    super::obsolete::sweep_logged(&state.pool).await;
    super::lanes_admit::heartbeat(state).await;
    let jobs = match store::list_non_terminal(&state.pool).await {
        Ok(jobs) => jobs,
        Err(error) => {
            tracing::warn!(%error, "tree driver could not list the open jobs");
            return;
        }
    };
    // Read by the heavy-command broker; every project's trees, paused ones too.
    super::tree_rank::refresh(&jobs);
    let gate = production_gate(state);
    // A paused project's jobs hold: nothing is advanced or marked.
    let jobs = super::pause::unpaused(&state.pool, jobs).await;
    let ids: Vec<String> = jobs.into_iter().map(|job| job.id).collect();
    // Jobs advance side by side, a few at a time: one slow job (a gate, a git call) does not hold
    // the rest of the pass. Each pass still runs under its own job's lock, and `advance` shares
    // nothing else between jobs, so two jobs moving together cannot see each other's state.
    crate::conductor::sweep::for_each_bounded(
        ids,
        crate::conductor::sweep::MAX_PARALLEL_JOBS,
        |id| {
            let (state, gate) = (state.clone(), gate.clone());
            async move {
                advance(&state, &id, gate).await;
                // After the pass, so a job the pass just moved is not taken for a quiet one.
                super::stalled::check_job(&state, &id).await;
            }
        },
    )
    .await;
}

/// Advance one stored tree job with the production gate (`crate::verify::installed()`). Without a
/// verify executor nothing is gated, and the rest of the job still moves.
pub async fn advance_job(state: &AppState, job_id: &str) {
    advance(state, job_id, production_gate(state)).await;
}

/// One step of the driver for one job, with the gate injected so tests can script it.
#[cfg(test)]
pub(super) async fn advance_job_with_gate(state: &AppState, job_id: &str, gate: GateFn) {
    advance(state, job_id, Some(gate)).await;
}

/// Starts the gate of one branch through the driver's own path; a no-op while one runs. Answers
/// `false` when there is no gate to start (no verify executor installed).
pub(super) fn start_gate(
    state: &AppState,
    gate: Option<&GateFn>,
    job_id: &str,
    branch: &str,
) -> bool {
    let Some(gate) = gate else {
        return false;
    };
    spawn_gate(state, gate, job_id, branch);
    true
}

/// The gate over the verify queue, or `None` (with a warning) while no executor is installed.
///
/// It runs `gate_job_scope` itself rather than `landing::gate_branch`: that one persists the whole
/// job without the job's lock, and the driver records the verdict under it.
pub(super) fn production_gate(state: &AppState) -> Option<GateFn> {
    let Some(executor) = crate::verify::installed() else {
        tracing::warn!("tree driver has no verify executor installed: branches are not gated");
        return None;
    };
    let pool = state.pool.clone();
    let gate: GateFn = Arc::new(move |job_id: String, branch: String| -> GateFuture {
        let executor = executor.clone();
        let pool = pool.clone();
        Box::pin(async move {
            let job = store::load(&pool, &job_id)
                .await
                .map_err(|error| error.to_string())?
                .ok_or_else(|| format!("tree job {job_id} not found"))?;
            let worktree = job
                .manifest
                .branches
                .get(&branch)
                .and_then(|held| held.worktree.clone())
                .ok_or_else(|| format!("branch {branch} has no worktree to gate"))?;
            let ctx = super::checkpoint_ctx::for_branch(&job, &branch, true);
            super::gate::gate_branch(
                &executor, &pool, &job_id, &branch, &worktree, GATE_WAIT, &ctx,
            )
            .await
        })
    });
    Some(gate)
}

pub(super) fn verdict_of(verdict: ScopeVerdict) -> Result<GateVerdict, NotMeasured> {
    match verdict {
        ScopeVerdict::Measured(GateOutcome::Passed) => Ok(GateVerdict::Green),
        ScopeVerdict::Measured(GateOutcome::Failed { output, .. }) => {
            match super::retry::infrastructure_failure(&output) {
                Some(reason) => Err(NotMeasured::Failed(reason)),
                None => Ok(GateVerdict::Red { summary: output }),
            }
        }
        ScopeVerdict::Measured(GateOutcome::Errored { reason }) => Err(NotMeasured::Failed(reason)),
        ScopeVerdict::NothingRan => Ok(GateVerdict::NothingRan),
        ScopeVerdict::Unavailable => Err(NotMeasured::Failed(
            "the scope gate could not be submitted, so nothing was measured".to_owned(),
        )),
    }
}

/// Runs one pass over one job, then the parks it asked for. Errors are logged.
async fn advance(state: &AppState, job_id: &str, gate: Option<GateFn>) {
    // The sweep and the event queue reach the same job: one whole pass at a time.
    let whole = super::advance_queue::advance_lock(job_id);
    let _whole = whole.lock().await;
    let mut clock = super::advance_queue::PassClock::start();
    let mut parks: Vec<Park> = Vec::new();
    let outcome = {
        let lock = job_lock(job_id);
        let _guard = lock.lock().await;
        pass(state, job_id, gate, &mut parks).await
    };
    if let Err(error) = outcome {
        tracing::warn!(job = job_id, %error, "tree driver failed to advance the job");
    }
    clock.pass_done();
    for (node, question) in parks {
        // Only a newly created decision is announced: a park that already waits answers `None`.
        // A red gate parked after its fixes carries the failure parsed at landing as evidence.
        let parked = match super::gate_summary::gate_red_payload(
            &state.pool,
            job_id,
            &node,
            &question,
        )
        .await
        {
            Some(payload) => {
                decisions::park_with_payload(&state.pool, job_id, &node, &question, &payload)
                    .await
                    .map(Some)
            }
            None => {
                // A path-fence refusal carries the files it names as evidence.
                let files = super::path_fence::files_named_in(&question);
                match crate::waiting::templates::fence_park_payload(
                    &state.pool,
                    &node,
                    &question,
                    &files,
                )
                .await
                {
                    Some(payload) => decisions::park_with_payload(
                        &state.pool,
                        job_id,
                        &node,
                        &question,
                        &payload,
                    )
                    .await
                    .map(Some),
                    None => decisions::park_or_ask(&state.pool, job_id, &node, &question).await,
                }
            }
        };
        match parked {
            Ok(Some(_)) => super::owner_notice::announce_park(&state.pool, job_id, &question).await,
            Ok(None) => {}
            Err(error) => {
                tracing::warn!(job = job_id, %node, %error, "tree driver could not park the branch");
            }
        }
    }
    clock.parks_done();
    // Outside the job's lock: the start goes through the routes that take it. An answered branch
    // waiting for a slot goes first, as it already has work to finish.
    if let Err(error) = super::resume_queue::admit_queued(state, job_id).await {
        tracing::warn!(job = job_id, %error, "tree driver could not admit a queued resume");
    }
    if let Err(error) = super::pending_start::retry_pending_starts(state, job_id).await {
        tracing::warn!(job = job_id, %error, "tree driver could not retry the pending starts");
    }
    // A job waiting for another tree to land: released here once it has, asked about once if the
    // wait can never end. Outside the lock: both routes take it.
    if let Err(error) = super::after::release(state, job_id).await {
        tracing::warn!(job = job_id, %error, "tree driver could not release the waiting job");
    }
    // A branch waiting for a sibling that has landed goes back to work and its node starts again.
    // Outside the lock: it takes it.
    if let Err(error) = super::waits_for::release(state, job_id).await {
        tracing::warn!(job = job_id, %error, "tree driver could not release a waiting branch");
    }
    // A root run the disk or git refused at launch: marked on the job, retried here every sweep.
    if let Err(error) = super::root_pending::retry(state, job_id).await {
        tracing::warn!(job = job_id, %error, "tree driver could not retry the root start");
    }
    clock.report(job_id);
}

async fn pass(
    state: &AppState,
    job_id: &str,
    gate: Option<GateFn>,
    parks: &mut Vec<Park>,
) -> Result<(), String> {
    let pool = &state.pool;
    let Some(mut job) = store::load(pool, job_id).await.map_err(|e| e.to_string())? else {
        return Ok(());
    };
    if job.state == JOB_TERMINAL_STATE {
        return Ok(());
    }
    // A job waiting for another tree has no root, no branch and nothing to land yet.
    if super::after::is_waiting(&job) {
        return Ok(());
    }

    super::park_heal::sweep(state, &mut job).await;
    // Also covers the parks `decisions::park` never sees (sibling waits, the branch route, a late
    // gate submit); reloaded so this pass keeps what it forgot.
    super::park_withdraw::sweep(pool, job_id).await;
    let Some(mut job) = store::load(pool, job_id).await.map_err(|e| e.to_string())? else {
        return Ok(());
    };
    let names: Vec<String> = job.manifest.branches.keys().cloned().collect();
    for name in &names {
        if let Err(error) = branch_step(state, &mut job, name, gate.as_ref(), parks).await {
            tracing::warn!(job = job_id, branch = %name, %error, "tree driver failed on a branch");
        }
    }

    let closable: Vec<String> = job
        .manifest
        .branches
        .values()
        .filter(|branch| branch_node_may_close(branch))
        .filter_map(|branch| branch.node_id.clone())
        .collect();
    for node in closable {
        if let Err(error) = close_with_report(pool, &node).await {
            tracing::warn!(job = job_id, %node, %error, "tree driver could not close a node");
        }
    }

    root_step(state, &job, parks).await?;
    landing_step(state, &mut job, parks).await
}

/// A root whose run is over and reported `blocked` or `failed` gets the project's rescue runs
/// (`AutonomyLimits::rescues`); only when they are spent too is the owner asked, on the root itself.
/// A root which tops a branch keeps the branch's allowance, so `at_work` and this step never
/// disagree on whether it is spent. `park_or_ask` asks once while the decision is open, and the job
/// stays unfinished and unlanded because the root is not `done`.
async fn root_step(state: &AppState, job: &TreeJob, parks: &mut Vec<Park>) -> Result<(), String> {
    let pool = &state.pool;
    let root = &job.root_node_id;
    // A root with no node row has no run to report; `landing_step` is where that is an error.
    let Ok(node) = work_nodes::get(pool, root).await else {
        return Ok(());
    };
    if node.closed_at.is_some() {
        return Ok(());
    }
    let report = node_report(pool, root).await?;
    if let (false, Some(outcome @ ("blocked" | "failed"))) = (report.live, report.result.as_deref())
    {
        if let Some(run) = &report.run_id {
            let handoff = rescue::handoff_text(pool, root).await;
            let suffix = rescue::stopped_suffix(outcome, handoff.as_deref());
            // A rescue that cannot start (no stored launch, say) is a rescue spent: ask the owner.
            let tops_a_branch = job
                .manifest
                .branches
                .values()
                .any(|branch| branch.node_id.as_deref() == Some(root.as_str()));
            let attempted = if tops_a_branch {
                rescue::attempt(state, root, run, &suffix).await
            } else {
                let limits = super::ladder::AutonomyLimits::load(&job.manifest.project_root);
                rescue::attempt_within(state, &limits, root, run, &suffix).await
            };
            match attempted {
                Ok(true) => return Ok(()),
                Ok(false) => {}
                // The budget could not be read: nothing started and nothing was spent, so the
                // root waits for a later tick instead of asking the owner.
                Err(error) if error == BUDGET_UNREADABLE => return Ok(()),
                // The exec cap or a pause refused the run: same, it is retried on a later sweep.
                Err(error) if rescue::is_exec_refusal(&error) => {
                    tracing::info!(job = %job.id, %error, "exec cap refused the root rescue: retried on a later sweep");
                    return Ok(());
                }
                Err(error) => {
                    tracing::warn!(job = %job.id, %error, "tree driver could not rescue the root");
                }
            }
        }
        let question = stopped_question(root, None, outcome)
            + &super::gate_summary::reason_suffix(pool, root).await;
        parks.push((root.clone(), question));
    }
    Ok(())
}

// ---- branches ----------------------------------------------------------------------------------

async fn branch_step(
    state: &AppState,
    job: &mut TreeJob,
    name: &str,
    gate: Option<&GateFn>,
    parks: &mut Vec<Park>,
) -> Result<(), String> {
    // A base merge in flight comes first, whatever the branch's state.
    if resync::pending_step(state, job, name, parks).await? {
        return Ok(());
    }
    let Some(branch) = job.manifest.branches.get(name) else {
        return Ok(());
    };
    match branch.state.as_str() {
        "building" | "fixing" | "reviewing" => at_work(state, job, name, gate, parks).await,
        // A manual transition or a restart mid-gate leaves `gating` with no gate in flight:
        // (re)start it. `spawn_gate` is a no-op while one is already running for the branch.
        "gating" if !super::inherited_wait::is_held(branch) => {
            let backing_off = super::retry::gate_backing_off(&branch.extra);
            if let Some(gate) = gate
                && !backing_off
            {
                // A merge queued or running for the branch spends the tick: the gate starts on the
                // fresh head. Any failure here leaves the gate to run as it would have.
                if !gate_in_flight(&job.id, name) {
                    match fresh_gate::before_gate(state, job, name, parks).await {
                        Ok(true) => return Ok(()),
                        Ok(false) => {}
                        Err(error) => {
                            tracing::warn!(job = %job.id, branch = name, %error, "the pre-gate catch-up failed: the gate runs without it");
                        }
                    }
                }
                spawn_gate(state, gate, &job.id, name);
            }
            Ok(())
        }
        "gating" => resync::held_step(state, job, name, parks).await,
        "red" => match regate::on_new_head(state, job, name).await? {
            true => Ok(()),
            false => red(state, job, name, parks).await,
        },
        "green" => merge(state, job, name, parks).await,
        _ => Ok(()),
    }
}

/// The report of a node's latest run.
pub(super) struct NodeReport {
    run_id: Option<String>,
    pub(super) live: bool,
    /// The result of the `report` transition keyed by the run, when there is one.
    result: Option<String>,
}

/// Whether the node has a `done` report, from any of its runs, that still stands: one recorded after
/// the latest `decision-*` launch. The report is keyed by the run that gave it, so a successor run
/// replacing the node's current run hides it from a lookup by the current run alone.
///
/// Conservative on purpose: an owner's answer (a `decision-*` launch) asked for more work, so a
/// report older than it is never final. Writes are ordered by `rowid` of `tree_transitions` (launch
/// and report rows share the table), not by a clock. There is no "last reopen" marker to read, so the
/// latest decision launch is the only boundary.
pub(super) async fn has_standing_done_report(
    pool: &SqlitePool,
    node_id: &str,
) -> Result<bool, String> {
    sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM tree_transitions \
         WHERE node_id = ? AND transition = 'report' AND result = 'done' \
           AND rowid > COALESCE((SELECT MAX(rowid) FROM tree_transitions \
                                 WHERE node_id = ? AND transition = 'launch' AND key LIKE ?), 0))",
    )
    .bind(node_id)
    .bind(node_id)
    .bind(format!("{}%", super::relaunch::DECISION_PREFIX))
    .fetch_one(pool)
    .await
    .map_err(|e| e.to_string())
}

pub(super) async fn node_report(pool: &SqlitePool, node_id: &str) -> Result<NodeReport, String> {
    let run: Option<Option<String>> =
        sqlx::query_scalar("SELECT run_id FROM work_nodes WHERE id = ?")
            .bind(node_id)
            .fetch_optional(pool)
            .await
            .map_err(|e| e.to_string())?;
    let Some(run_id) = run.flatten() else {
        return Ok(NodeReport {
            run_id: None,
            live: false,
            result: None,
        });
    };
    let live = run_is_live(pool, &run_id)
        .await
        .map_err(|e| e.to_string())?;
    let mut result: Option<String> = sqlx::query_scalar(
        "SELECT result FROM tree_transitions WHERE node_id = ? AND transition = 'report' AND key = ?",
    )
    .bind(node_id)
    .bind(&run_id)
    .fetch_optional(pool)
    .await
    .map_err(|e| e.to_string())?;
    // A successor run (died-, rescue-, ...) that ended without reporting does not undo a `done`
    // an earlier run of the node already gave.
    if result.is_none() && !live && has_standing_done_report(pool, node_id).await? {
        result = Some("done".to_owned());
    }
    Ok(NodeReport {
        run_id: Some(run_id),
        live,
        result,
    })
}

pub(super) fn now() -> String {
    Utc::now().to_rfc3339_opts(SecondsFormat::Secs, false)
}

pub(super) async fn persist(pool: &SqlitePool, job: &mut TreeJob) -> Result<(), String> {
    job.updated_at = now();
    store::update(pool, job).await.map_err(|e| e.to_string())
}

/// [`persist`] for a wait that is not progress: `updated_at` stays, so a job that only waits does
/// not look fresh to the stale detectors.
pub(super) async fn persist_wait(pool: &SqlitePool, job: &mut TreeJob) -> Result<(), String> {
    store::update(pool, job).await.map_err(|e| e.to_string())
}

/// A branch at work whose node's run is over. Reported `done`: a docs branch is done, a `root`
/// branch with no diff is dropped, anything else is gated. Reported `blocked` or `failed`: the
/// branch is parked on a question for the owner. The report belongs to the run, so the new run an
/// answer starts is not parked again by the old report.
async fn at_work(
    state: &AppState,
    job: &mut TreeJob,
    name: &str,
    gate: Option<&GateFn>,
    parks: &mut Vec<Park>,
) -> Result<(), String> {
    let pool = &state.pool;
    let Some(branch) = job.manifest.branches.get(name) else {
        return Ok(());
    };
    let Some(node) = branch.node_id.clone() else {
        return Ok(());
    };
    let report = node_report(pool, &node).await?;
    if report.live {
        return Ok(());
    }
    // The report is written by `node_close` while the run is still alive, so a run that is over
    // with no report died before closing (typically a daemon restart relaunched it and it died
    // within seconds). A node already closed `done` through another path is not that case.
    // A run that wrote its `done` handoff file and exited without `node_close` is
    // recorded through the close path, so its gate starts; any other file falls through to the rescue.
    let recovered = report.result.is_none()
        && report.run_id.is_some()
        && match super::handoff_recover::record_done_for_node(state, &node).await {
            Ok(recorded) => recorded,
            Err(error) => {
                tracing::warn!(job = %job.id, node = %node, %error, "could not read the node's handoff file");
                false
            }
        };
    let outcome_of = match report.result.as_deref() {
        Some(result) => Some(result),
        None if recovered => Some("done"),
        None if report.run_id.is_some() => {
            let closed_done = work_nodes::get(pool, &node)
                .await
                .map(|n| n.closed_at.is_some() && n.status == "done")
                .map_err(|e| e.to_string())?;
            if closed_done {
                Some("done")
            } else if super::split_wait::waits_for_children(&job.manifest, name) {
                // Ticket #787: a top node whose children are still at work or pending a slot did
                // not end "without a report": the branch waits for them, with no rescue and no
                // owner question. Once they settle, a node still without a report is rescued.
                return Ok(());
            } else {
                Some("failed")
            }
        }
        None => None,
    };
    let no_report = report.result.is_none();
    match outcome_of {
        Some("done") => {}
        Some(outcome @ ("blocked" | "failed")) => {
            let handoff = rescue::handoff_text(pool, &node).await;
            // A leaf that only asks the controller to run the formatter is not blocked: the daemon
            // formats and the branch goes on to its gate.
            let asks_formatter = outcome == "blocked"
                && handoff
                    .as_deref()
                    .is_some_and(autofmt::blocked_asks_only_formatter);
            let mut formatted = false;
            if asks_formatter && autofmt::allowed(branch) {
                let ctx = super::checkpoint_ctx::for_branch(job, name, false);
                let result = autofmt::format_owned(branch, &ctx).await;
                // Every attempt is counted, whatever its result, so the budget bounds retries.
                if let Some(held) = job.manifest.branches.get_mut(name) {
                    autofmt::count_run(held);
                    persist(pool, job).await?;
                }
                // A formatter that errored falls through to the rescue/park branch below.
                formatted = result.is_ok();
            }
            // A leaf that waits for a sibling that has not landed (`waits-for: <branch>`) is neither
            // rescued nor asked about: the branch waits and starts again when the sibling lands.
            if !formatted
                && outcome == "blocked"
                && super::waits_for::try_wait(state, job, name, handoff.as_deref()).await?
            {
                return Ok(());
            }
            // A leaf blocked on a stale base is caught up from git state, then started again: no
            // rescue is spent and no decision opens.
            if !formatted
                && outcome == "blocked"
                && let Some(run) = &report.run_id
                && catchup::on_blocked(state, job, name, &node, run, parks).await?
            {
                return Ok(());
            }
            if !formatted {
                // One rescue run with the failure in its prompt, then the owner is asked.
                if let Some(run) = &report.run_id {
                    let ended = if no_report {
                        "without a report"
                    } else {
                        outcome
                    };
                    let suffix = rescue::stopped_suffix(ended, handoff.as_deref());
                    // A rescue that cannot start is a rescue spent: an error here would end the
                    // pass for the branch every tick and never reach the owner question.
                    match super::spawn_death::rescue(state, &node, run, &suffix).await {
                        Ok(true) => {
                            super::ladder::stamp_rescue(job, &node, run);
                            return persist(pool, job).await;
                        }
                        Ok(false) => {}
                        // The exec cap refused the run: nothing started and no rescue was spent
                        // (the launch key is given back), so the node waits for a later sweep.
                        Err(error) if rescue::is_exec_refusal(&error) => {
                            tracing::info!(job = %job.id, node = %node, %error, "exec cap refused the rescue run: retried on a later sweep");
                            return Ok(());
                        }
                        Err(error) => {
                            tracing::warn!(job = %job.id, node = %node, %error, "tree driver could not rescue the node");
                        }
                    }
                }
                let question = if no_report {
                    format!(
                        "node {node} of branch {name} ended its run without a report; how should it go on?"
                    )
                } else {
                    stopped_question(&node, Some(name), outcome)
                } + &super::gate_summary::reason_suffix(pool, &node).await;
                parks.push((node.clone(), question));
                return Ok(());
            }
        }
        // No report and no run yet: nothing to do until the node's run starts.
        None => return Ok(()),
        // A result this driver has no step for must not stall the branch silently.
        Some(other) => {
            tracing::warn!(
                job = %job.id,
                branch = name,
                node = %node,
                state = other,
                "tree driver has no step for this node result: the branch is left as it is"
            );
            return Ok(());
        }
    }
    // The deletions the leaf listed are carried out before the checkpoint commits its worktree.
    if let Some(branch) = job.manifest.branches.get(name) {
        super::pending_deletions::apply_for_branch(pool, branch).await;
        // The test groups the leaf declared are added to the governed tests manifest for it.
        super::shared_rows::apply_for_branch(pool, branch).await;
    }
    // Rust the branch owns is formatted before its gate, so a rustfmt red does not happen.
    let owned_ctx = super::checkpoint_ctx::for_branch(job, name, false);
    if let Some(branch) = job.manifest.branches.get(name)
        && branch.layer != "docs"
        && autofmt::allowed(branch)
        && matches!(autofmt::format_owned(branch, &owned_ctx).await, Ok(true))
        && let Some(held) = job.manifest.branches.get_mut(name)
    {
        autofmt::count_run(held);
        persist(pool, job).await?;
    }
    let Some(branch) = job.manifest.branches.get(name) else {
        return Ok(());
    };

    if branch.layer == "docs" {
        if branch.state == "building" {
            let held = job
                .manifest
                .branches
                .get_mut(name)
                .ok_or("branch vanished")?;
            apply_transition(held, "done").map_err(|e| e.to_string())?;
            persist(pool, job).await?;
        }
        return Ok(());
    }
    // An orchestrator branch waits for its children, built or still pending a slot: its gate runs
    // after they merged into it.
    if super::split_wait::waits_for_children(&job.manifest, name) {
        return Ok(());
    }
    if super::nesting::all_children_dropped(&job.manifest, name) {
        let held = job
            .manifest
            .branches
            .get_mut(name)
            .ok_or("branch vanished")?;
        apply_transition(held, "dropped").map_err(|e| e.to_string())?;
        held.extra.insert(
            "drop_reason".to_owned(),
            Value::String("every child was dropped, so it changed nothing".to_owned()),
        );
        return persist(pool, job).await;
    }
    if name == "root" {
        let changed = has_diff(job, branch).await;
        match changed {
            Ok(false) => {
                let held = job
                    .manifest
                    .branches
                    .get_mut(name)
                    .ok_or("branch vanished")?;
                apply_transition(held, "dropped").map_err(|e| e.to_string())?;
                held.extra.insert(
                    "drop_reason".to_owned(),
                    Value::String("the root changed nothing".to_owned()),
                );
                return persist(pool, job).await;
            }
            Ok(true) => {}
            Err(error) => {
                tracing::warn!(job = %job.id, %error, "could not tell whether the root branch changed anything");
            }
        }
    } else if parked_as_no_change(pool, job, name, parks).await? {
        // A work branch with nothing in it is neither gated nor merged: the owner is asked.
        return Ok(());
    }
    let backing_off = job
        .manifest
        .branches
        .get(name)
        .is_some_and(|held| super::retry::gate_backing_off(&held.extra));
    if let Some(gate) = gate
        && !backing_off
    {
        spawn_gate(state, gate, &job.id, name);
    }
    Ok(())
}

/// The question for a node whose run ended `blocked` or `failed`; `branch` is `None` for the root.
fn stopped_question(node: &str, branch: Option<&str>, outcome: &str) -> String {
    let whose = match branch {
        Some(branch) => format!("node {node} of branch {branch}"),
        None => format!("the root node {node}"),
    };
    format!("{whose} reported {outcome}; how should it go on?")
}

/// Whether the branch holds a commit the feature branch does not. A worktree is checkpointed first:
/// an implement node leaves its work uncommitted.
async fn has_diff(job: &TreeJob, branch: &super::model::Branch) -> Result<bool, String> {
    if let Some(worktree) = &branch.worktree {
        let ctx = super::checkpoint_ctx::for_branch(job, &branch.name, false);
        crate::execution::worktree::checkpoint_for(Path::new(worktree), &ctx)
            .await
            .map_err(|e| e.to_string())?;
    }
    let Some(git_branch) = &branch.git_branch else {
        return Ok(true);
    };
    let range = format!("{}..{git_branch}", job.manifest.feature_branch);
    let counted = git(&job.manifest.project_root, &["rev-list", "--count", &range]).await?;
    Ok(counted != "0")
}

/// Runs `git -C <root> <args>` and answers its trimmed stdout, or its stderr as the error.
pub(super) async fn git(root: &str, args: &[&str]) -> Result<String, String> {
    let output = tokio::process::Command::new("git")
        // A repo-local `core.fsmonitor` would run a command on any call that reads the index.
        .args(["-c", "core.fsmonitor="])
        .arg("-C")
        .arg(root)
        .args(args)
        .env("GIT_TERMINAL_PROMPT", "0")
        .stdin(Stdio::null())
        .kill_on_drop(true)
        .output()
        .await
        .map_err(|error| format!("git {}: {error}", args.join(" ")))?;
    if output.status.success() {
        Ok(String::from_utf8_lossy(&output.stdout).trim().to_owned())
    } else {
        Err(format!(
            "git {} failed: {}",
            args.join(" "),
            String::from_utf8_lossy(&output.stderr).trim()
        ))
    }
}

// ---- red: fix, then park -----------------------------------------------------------------------

async fn red(
    state: &AppState,
    job: &mut TreeJob,
    name: &str,
    parks: &mut Vec<Park>,
) -> Result<(), String> {
    let pool = &state.pool;
    let Some(branch) = job.manifest.branches.get(name) else {
        return Ok(());
    };
    let Some(node) = branch.node_id.clone() else {
        return Ok(());
    };
    let findings = last_findings(branch);
    let report = node_report(pool, &node).await?;
    let Some(run) = report.run_id else {
        return Ok(());
    };

    if report.live {
        // The fix was started and the daemon went down before it wrote `fixing`.
        stamp_lost_launch(pool, job, name, &node).await?;
        let held = job
            .manifest
            .branches
            .get_mut(name)
            .ok_or("branch vanished")?;
        apply_transition(held, "fixing").map_err(|e| e.to_string())?;
        return persist(pool, job).await;
    }

    // A red the machine caused (broker exit 75/76, pool timeout) measured nothing about the code,
    // so no fix and no rescue is spent. It gates again after a backoff, and past the cap
    // the branch is parked with an explicit infrastructure reason.
    {
        let held = job
            .manifest
            .branches
            .get_mut(name)
            .ok_or("branch vanished")?;
        match retry::infra_red_step(name, &mut held.extra, &findings) {
            retry::InfraRed::Real => {}
            retry::InfraRed::Retry => {
                apply_transition(held, "fixing").map_err(|e| e.to_string())?;
                return persist(pool, job).await;
            }
            retry::InfraRed::Park(question) => {
                parks.push((node, question));
                return persist(pool, job).await;
            }
        }
    }

    // A rustfmt-only red is deterministic: the daemon formats the branch itself and re-gates the new
    // HEAD (next tick, `at_work` sees the finished run). No leaf run, so no fix is counted.
    let Some(branch) = job.manifest.branches.get(name) else {
        return Ok(());
    };
    let heal_ctx = super::checkpoint_ctx::for_branch(job, name, false);
    if autofmt::heal_red(branch, &findings, &heal_ctx).await {
        let held = job
            .manifest
            .branches
            .get_mut(name)
            .ok_or("branch vanished")?;
        autofmt::count_run(held);
        apply_transition(held, "fixing").map_err(|e| e.to_string())?;
        return persist(pool, job).await;
    }

    // Before the catch-up can move the head: the red entry remembers the head it measured.
    red_streak::stamp(state, job, name).await?;
    // A red outside the diff on a stale base takes the base first: no fix, rescue or decision.
    if resync::stale_red(state, job, name).await? {
        return Ok(());
    }
    // A branch that lacks the feature branch's head may be red on what a sibling already fixed
    // there: merge the feature branch in and re-gate, with no fix counted.
    if matches!(
        catchup::catch_up(state, job, name, &node, parks).await?,
        catchup::Outcome::Handled
    ) {
        return Ok(());
    }
    // The same failed tests twice in a row, outside the fix's diff: not another fix.
    if catchup::repeated_red(state, job, name, &node, parks).await? {
        return Ok(());
    }
    // The same red three gates in a row: a triage decision, not another fixer run.
    if red_streak::check(state, job, name, &node, &run, parks).await? {
        return Ok(());
    }

    let key = format!("{FIX_PREFIX}{run}");
    // The key being replayed is not a prior link. Only fixes after the owner's last answer
    // (a `decision-<id>` launch of an owner answer) count: an answer is a fresh allowance.
    let prior = decisions::links_since_owner_answer(pool, &node, FIX_PREFIX, &key).await?;
    let limits = AutonomyLimits::load(&job.manifest.project_root);
    let step = limits.next_step(
        Kind::Fix,
        Spent {
            retries: prior,
            ..Spent::default()
        },
    );
    if !matches!(step, Step::Retry { .. }) {
        // The ladder's diagnose rung: a rescue run, and only if that fails too the owner is asked.
        let suffix = rescue::red_suffix(&fix_suffix(&findings));
        if rescue::attempt(state, &node, &run, &suffix).await? {
            super::ladder::stamp_rescue(job, &node, &run);
            let held = job
                .manifest
                .branches
                .get_mut(name)
                .ok_or("branch vanished")?;
            apply_transition(held, "fixing").map_err(|e| e.to_string())?;
            return persist(pool, job).await;
        }
        parks.push((
            node,
            format!(
                "The gate of branch {name} failed after {prior} automatic fixes and a rescue run; last findings:\n{findings}"
            ),
        ));
        return Ok(());
    }

    match budget_gate(pool, &node).await {
        BudgetGate::Open => {}
        BudgetGate::Refused(reason) => {
            // A fix run is paid for: past the tree's limit the owner is asked, and the run id stays.
            parks.push((node.clone(), refusal_question(&node, &reason)));
            return Ok(());
        }
        // An unknown budget pays for nothing and asks nothing: the branch stays red for next tick.
        BudgetGate::Unreadable => return Ok(()),
    }
    let suffix = fix_suffix(&findings);
    relaunch_node(state, &node, &run, &key, Some(&suffix)).await?;
    super::ladder::stamp_fix(job, name, prior + 1, limits.fix_cap);
    let held = job
        .manifest
        .branches
        .get_mut(name)
        .ok_or("branch vanished")?;
    apply_transition(held, "fixing").map_err(|e| e.to_string())?;
    persist(pool, job).await
}

/// Stamps the ladder fact of the node's latest launch, when that launch is a gate fix or a rescue
/// whose branch write never happened.
async fn stamp_lost_launch(
    pool: &sqlx::SqlitePool,
    job: &mut TreeJob,
    name: &str,
    node: &str,
) -> Result<(), String> {
    let key: Option<String> = sqlx::query_scalar(
        "SELECT key FROM tree_launches WHERE node_id = ? ORDER BY seq DESC LIMIT 1",
    )
    .bind(node)
    .fetch_optional(pool)
    .await
    .map_err(|e| e.to_string())?;
    let Some(key) = key else {
        return Ok(());
    };
    if key.starts_with(FIX_PREFIX) {
        // No key excluded: the launch just read is itself the k-th fix.
        let k = decisions::links_since_owner_answer(pool, node, FIX_PREFIX, "").await?;
        let cap = AutonomyLimits::load(&job.manifest.project_root).fix_cap;
        super::ladder::stamp_fix(job, name, k, cap);
    } else if let Some(dead_run) = key.strip_prefix(super::relaunch::RESCUE_PREFIX) {
        super::ladder::stamp_rescue(job, node, dead_run);
    }
    Ok(())
}

// ---- green: merge ------------------------------------------------------------------------------

async fn repo_of(pool: &SqlitePool, job: &TreeJob) -> Result<ResolvedRepo, String> {
    let project = job
        .project_id
        .as_deref()
        .ok_or_else(|| format!("tree job {} has no project", job.id))?;
    resolve_repo(pool, project).await.map_err(|error| {
        format!("could not resolve the repository of project {project}: {error:?}")
    })
}

async fn merge(
    state: &AppState,
    job: &mut TreeJob,
    name: &str,
    parks: &mut Vec<Park>,
) -> Result<(), String> {
    let pool = &state.pool;
    let Some(branch) = job.manifest.branches.get(name) else {
        return Ok(());
    };
    let queued = branch.extra.contains_key("merge_request_id");
    let node = branch.node_id.clone();

    if queued {
        let before = conflict_attempts(job, name);
        // Past the tree's budget no resolution is paid for: the conflict is claimed (so the
        // resolver never picks it up) and the owner is asked at once. A budget that could not be
        // read neither claims (the resolver would be paid for) nor asks: the next tick settles.
        let claim = match tree_budget::permits_next_node(pool, &job.root_node_id).await {
            Permit::Yes => false,
            Permit::No { .. } => true,
            Permit::Retry { .. } => return Ok(()),
        };
        let settled = settle_merge(pool, job, name, Duration::ZERO, claim)
            .await
            .map_err(|e| e.to_string())?;
        match settled {
            MergeSettlement::NotMerged { reason } => {
                tracing::warn!(job = %job.id, branch = name, %reason, "the queue did not merge the branch");
                // A passing cause backs off on the ladder; anything else asks the owner.
                merge_recovery::on_not_merged(pool, job, name, node, &reason, claim, parks).await?;
            }
            MergeSettlement::Conflicted {
                reason,
                resolution_failed,
            } => {
                // The conflict is the resolver's first: it is announced once per attempt and the
                // owner is asked only when the last attempt's resolution ended without landing.
                // Otherwise a dead request is dropped and the next pass resubmits it.
                let attempts = conflict_attempts(job, name);
                if attempts != before {
                    let line = format!(
                        "{}: branch {name} conflicts; resolver attempt {attempts}",
                        job.goal
                    );
                    if let Err(error) = crate::feed::append(
                        pool,
                        job.project_id.as_deref(),
                        "work_tree_conflict",
                        &line,
                        None,
                        None,
                    )
                    .await
                    {
                        tracing::warn!(job = %job.id, %error, "could not announce a conflict");
                    }
                }
                if !resolution_failed {
                    park_if_unclaimed(state, job, name, node.as_deref(), &reason, parks).await?;
                }
                // `attempts` counts merge requests, the first included, so the retries are one
                // fewer. The resolver is an external run: the ladder's diagnose rung is a park.
                let conflict_step = AutonomyLimits::load(&job.manifest.project_root).next_step(
                    Kind::Conflict,
                    Spent {
                        retries: attempts - 1,
                        ..Spent::default()
                    },
                );
                if resolution_failed
                    && !matches!(conflict_step, Step::Retry { .. })
                    && let Some(node) = node
                {
                    parks.push((
                        node,
                        format!(
                            "The merge of branch {name} conflicts and {attempts} resolution attempts did not land it: {reason}"
                        ),
                    ));
                }
            }
            MergeSettlement::Merged { .. } => {
                if merge_recovery::clear(job, name) {
                    persist(pool, job).await?;
                }
            }
            MergeSettlement::Pending => {}
        }
        return Ok(());
    }

    // A passing refusal of the queue waits out its backoff before the branch is submitted again.
    if merge_recovery::backing_off(&branch.extra) {
        return Ok(());
    }
    // Not mergeable yet (its base waits, a finding is open): a base that is parked or dropped is
    // said once; anything else waits silently for this pass.
    if check_may_merge(&job.manifest, name).is_err() {
        return super::retry::note_blocked_base(pool, job, name, parks).await;
    }
    // Green is not enough: a gate that measured nothing (`unmeasured`) over an empty diff, or any
    // green over one, would merge nothing and read as done. Such a branch goes to the owner.
    if parked_as_no_change(pool, job, name, parks).await? {
        return Ok(());
    }
    // An owner's answer to a fence refusal retries the merge on the head that was refused: when the
    // head moved meanwhile, it is gated again first.
    if super::path_fence::regate_if_moved(pool, job, name).await? {
        return Ok(());
    }
    if super::path_fence::parked_by_fence(pool, job, name, node.clone(), parks).await? {
        return Ok(());
    }
    if let Err(reason) = super::feature_ref::ensure(job).await {
        if let Some(node) = node {
            parks.push((node, reason));
        }
        return Ok(());
    }
    let repo = repo_of(pool, job).await?;
    if matches!(
        super::merge_gate::before_submit(state, job, name, node.as_deref(), &repo, parks).await?,
        super::merge_gate::Gate::Done
    ) {
        return Ok(());
    }
    submit_merge(pool, &repo, job, name, Origin::Daemon)
        .await
        .map_err(|e| e.to_string())?;
    Ok(())
}

// ---- closing nodes -----------------------------------------------------------------------------

/// Closes the node with the report its latest run left and the handoff file recorded for it, when it
/// is open, its run is over and both exist. `Ok(false)` when there was nothing to close.
pub(super) async fn close_with_report(pool: &SqlitePool, node_id: &str) -> Result<bool, String> {
    let node = work_nodes::get(pool, node_id)
        .await
        .map_err(|e| e.to_string())?;
    if node.closed_at.is_some() {
        return Ok(false);
    }
    let Some(report) = (node_report(pool, node_id).await?).result else {
        return Ok(false);
    };
    if node_report(pool, node_id).await?.live || !CLOSE_STATUSES.contains(&report.as_str()) {
        return Ok(false);
    }
    let Some(handoff) = node.handoff_path.filter(|path| Path::new(path).is_file()) else {
        return Ok(false);
    };
    let args = CloseArgs {
        summary: format!("Closed by the tree driver with the node's {report} report."),
        status: report,
        handoff_path: handoff,
    };
    work_nodes::close(pool, node_id, &NodeLimits::default(), &args)
        .await
        .map_err(|e| e.to_string())?;
    Ok(true)
}

// ---- landing -----------------------------------------------------------------------------------

/// The root is done when it is closed as `done`, or its run is over and reported `done`.
async fn root_is_done(pool: &SqlitePool, root_id: &str) -> Result<bool, String> {
    let node = work_nodes::get(pool, root_id)
        .await
        .map_err(|e| e.to_string())?;
    if node.closed_at.is_some() {
        return Ok(node.status == "done");
    }
    let report = node_report(pool, root_id).await?;
    Ok(!report.live && report.result.as_deref() == Some("done"))
}

/// PURE: a tree with nothing to land. No start is pending, no branch was merged and every branch is
/// `dropped` or a `done` docs branch, so nothing is in flight, parked or failed. `check_may_land` refuses such a
/// tree on purpose; the driver finishes it held instead of leaving it open for ever.
pub(super) fn is_empty_tree(manifest: &Manifest) -> bool {
    !has_pending_starts(manifest)
        && !manifest.branches.is_empty()
        && manifest
            .branches
            .values()
            .all(|b| b.state == "dropped" || (b.state == "done" && b.layer == "docs"))
}

async fn landing_step(
    state: &AppState,
    job: &mut TreeJob,
    parks: &mut Vec<Park>,
) -> Result<(), String> {
    let pool = &state.pool;
    // A landing paused for the owner asks them; one decided elsewhere closes its question.
    super::land_owner::step(pool, job).await?;
    // A red final verify starts a fix run of the integrated tip; the landing waits for it.
    if super::final_verify::step(state, job, parks).await? {
        return Ok(());
    }
    if let Some(request) = job.manifest.extra.get("land_id").and_then(Value::as_i64) {
        let settled = settle_land(pool, job, Duration::ZERO)
            .await
            .map_err(|e| e.to_string())?;
        // A red final verify carries its failing tests into the record and the question.
        let settled = super::final_verify::with_failing_tests(pool, job, request, settled).await;
        if let landing::LandSettlement::NotLanded { reason } = &settled {
            tracing::warn!(job = %job.id, %reason, "the queue did not land the job");
            // The request is dropped from the manifest when the landing failed for good: keep its
            // id for the attempt counter, which asks whether the integration branch moved.
            if !job.manifest.extra.contains_key("land_id") {
                job.manifest.extra.insert(
                    super::land_resolver::FAILED_REQUEST_KEY.to_owned(),
                    Value::from(request),
                );
            }
            // Blocked by uncommitted work in the target checkout: the owner clears it.
            if landing::request_status(pool, request).await.as_deref() == Some("blocked") {
                job.manifest.extra.insert(
                    super::land_conflict::LAND_BLOCKED_KEY.to_owned(),
                    Value::from(reason.as_str()),
                );
            }
        }
        return super::retry::after_settle(state, job, settled, parks).await;
    }
    // The resolve-conflict run of a conflicting landing is on: the landing waits for it.
    if super::land_conflict::resolver_running(pool, job).await? {
        return Ok(());
    }
    // A pending start is work the tree has not done: nothing finishes or lands under it.
    if has_pending_starts(&job.manifest) {
        return Ok(());
    }
    if !root_is_done(pool, &job.root_node_id).await? {
        // A root that will never report `done` (dropped) with its work already on the
        // integration branch another way: the tree finishes as landed instead of waiting forever.
        super::already_landed::finish_if_already_landed(state, job).await?;
        return Ok(());
    }
    // A start still waiting for a slot has no branch yet: the tree is not complete without it.
    if job
        .manifest
        .extra
        .get("pending_starts")
        .and_then(serde_json::Value::as_object)
        .is_some_and(|pending| !pending.is_empty())
    {
        return Ok(());
    }

    let empty = is_empty_tree(&job.manifest);
    if !empty && check_may_land(&job.manifest).is_err() {
        return Ok(());
    }

    // The children closed earlier in the pass, so the root closes last.
    if let Err(error) = close_with_report(pool, &job.root_node_id).await {
        tracing::warn!(job = %job.id, %error, "tree driver could not close the root node");
    }

    if empty {
        job.manifest
            .extra
            .insert("empty".to_owned(), Value::Bool(true));
        return finish_held(pool, job).await;
    }

    let integration =
        job.manifest.extra.get("landing").and_then(Value::as_str) == Some("integration");
    if !integration {
        return finish_held(pool, job).await;
    }
    // Nothing left to land is a landing, not a failure. Looked at before the allowance, so a tree
    // already parked on it settles too.
    if super::already_landed::finish_if_already_landed(state, job).await? {
        return Ok(());
    }
    // Past the allowance of failed landings the owner decides; an answer is a fresh one.
    if !super::retry::land_allowed(pool, job, parks).await? {
        return Ok(());
    }
    let repo = repo_of(pool, job).await?;
    match land_job(
        pool,
        &repo,
        job,
        Instant::now() + OPERATION_TIMEOUT,
        Origin::Shell,
    )
    .await
    {
        Ok(_) => Ok(()),
        // The branch reached the target since the look above: no attempt, the same finish.
        Err(LandingError::NothingToLand(_)) => {
            super::already_landed::finish_if_already_landed(state, job).await?;
            Ok(())
        }
        Err(LandingError::LandRefused(reason)) => {
            // `land_job` recorded it as `land_refusal`; the job stays open and the refusal counts.
            tracing::warn!(job = %job.id, %reason, "the landing was refused");
            super::retry::count_land_attempt(pool, job, &reason, parks).await
        }
        Err(error) => Err(error.to_string()),
    }
}

/// Ends a job that does not land: `finished`, with `landing = "held"`, the integration branch
/// untouched. `landing::finish_landed` is the only other writer of `finished`.
pub(super) async fn finish_held(pool: &SqlitePool, job: &mut TreeJob) -> Result<(), String> {
    job.state = JOB_TERMINAL_STATE.to_owned();
    job.manifest.state = JOB_TERMINAL_STATE.to_owned();
    job.manifest
        .extra
        .insert("landing".to_owned(), Value::String("held".to_owned()));
    persist(pool, job).await?;
    super::obsolete::close_tree_logged(pool, &job.id, &super::obsolete::tree_end_reason(job)).await;
    // A held `fix/ticket-N` tree gives ticket N back to the launcher.
    super::ticket_end::on_tree_held(pool, job).await;
    Ok(())
}

#[cfg(test)]
pub(crate) mod tests {
    // The process-wide env guard is held across awaits on purpose, as in `landing::tests`.
    #![allow(clippy::await_holding_lock)]

    use std::cell::Cell;
    use std::collections::VecDeque;
    use std::path::{Path, PathBuf};
    use std::process::Command;
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, Instant};

    use serde_json::{Value, json};
    use tokio::sync::Notify;

    use super::super::fix_prompt::findings_show_fmt_failure;
    use super::super::ladder;
    use super::*;

    /// Fix relaunches before the rescue run, and conflict merge requests before the park, as the
    /// default limits (no `autonomy:` section) set them.
    const FIX_CAP: i64 = ladder::retry_cap(Kind::Fix);
    const CONFLICT_ATTEMPTS: i64 = ladder::retry_cap(Kind::Conflict) + 1;

    #[test]
    fn a_fmt_finding_adds_the_formatter_hint() {
        let findings = "gates FAILED:\n  core: fmt\n      Diff in x.rs";
        let suffix = fix_suffix(findings);
        assert!(suffix.contains(findings), "{suffix}");
        assert!(suffix.contains("cargo fmt -p nucleos-core"), "{suffix}");
        assert!(suffix.contains("bare `rustfmt`"), "{suffix}");
    }

    #[test]
    fn other_findings_keep_the_plain_suffix() {
        let findings = "gates FAILED:\n  core: test\n      assertion failed: fmt output";
        let suffix = fix_suffix(findings);
        assert!(!suffix.contains("rustfmt"), "{suffix}");
        assert!(
            suffix.ends_with("Fix them, then finish the node again."),
            "{suffix}"
        );
    }
    use crate::execution::git_exec::testkit::{initialize_repo, space_free_tempdir};

    const FIX_TAIL: &str = "Fix them, then finish the node again.";
    const FIX_HEAD: &str = "\n\nThe gate failed on your branch with these findings:\n";

    #[test]
    fn fix_suffix_fmt_failure_gets_the_cargo_fmt_hint() {
        let findings = "gates FAILED:\n  core: fmt\n";
        let suffix = fix_suffix(findings);
        assert!(suffix.contains("cargo fmt -p nucleos-core"));
        assert!(!suffix.contains(FIX_TAIL));
        assert!(suffix.starts_with(&format!("{FIX_HEAD}{findings}")));
    }

    #[test]
    fn fix_suffix_other_failure_keeps_the_generic_tail() {
        let findings = "FAIL core: clippy\ngates FAILED:\n  core: clippy";
        let suffix = fix_suffix(findings);
        assert!(!suffix.contains("cargo fmt"));
        assert!(suffix.contains(FIX_TAIL));
        assert!(suffix.starts_with(&format!("{FIX_HEAD}{findings}")));
    }

    #[test]
    fn fix_suffix_ignores_a_mid_line_fmt_mention() {
        let findings = "note: run fmt later\nFAIL core: clippy";
        assert!(!findings_show_fmt_failure(findings));
        assert!(fix_suffix(findings).contains(FIX_TAIL));
    }
    use crate::execution::git_exec::tests::{WorktreeRootEnv, assert_squash_landing, sha_of};
    use crate::execution::git_exec::{GitExecutor, OPERATION_TIMEOUT, repo_key};
    use crate::execution::vcs::{Origin, ResolvedRepo, drain_once};
    use crate::execution::worktree::test_env_lock;
    use crate::tree_job::decisions;
    use crate::tree_job::landing::{land_job, submit_merge};
    use crate::tree_job::model::{Branch, Manifest};
    use crate::tree_job::node_run;
    use crate::tree_job::open::{self, StoredLaunch};
    use crate::tree_job::retry::{
        GATE_ATTEMPTS, GATE_FAILURES, GATE_LOAD_WAITED_SECS, GATE_LOAD_WAITS, LAND_ATTEMPTS,
        LAND_ATTEMPTS_KEY, LAND_ESCALATED_REQUEST, LAND_ESCALATED_SINCE, gate_backing_off,
    };
    use crate::tree_job::store::{self, TreeJob};
    use crate::work_nodes;

    const STAMP: &str = "2026-10-31T10:00:00+00:00";
    const PROJECT: &str = "alpha";
    /// Tables whose every write the repeated-tick test watches.
    const WATCHED: [&str; 8] = [
        "tree_jobs",
        "work_nodes",
        "tree_transitions",
        "tree_launches",
        "feed",
        "decisions",
        "vcs_requests",
        "runs",
    ];

    // ---- fixtures: git ---------------------------------------------------------------------------

    pub(crate) fn git_in(dir: &Path, args: &[&str]) -> bool {
        Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(args)
            .status()
            .expect("git should start")
            .success()
    }

    pub(crate) fn commit_file(repo: &Path, file: &str, text: &str, message: &str) {
        std::fs::write(repo.join(file), text).expect("write");
        assert!(git_in(repo, &["add", "-A"]));
        assert!(git_in(repo, &["commit", "-q", "-m", message]));
    }

    /// `master`; `feat/tree` one commit ahead of it; `tree/api`, `tree/web` and `tree/storage`, each
    /// one commit ahead of `feat/tree` in a file of its own so every merge is clean; `tree/root-empty`
    /// equal to `feat/tree` and `tree/root-full` one commit ahead. The main checkout stands on
    /// `feat/tree`, the target of a branch merge.
    pub(crate) fn tree_repo() -> (tempfile::TempDir, PathBuf) {
        let container = space_free_tempdir("nucleos-driver-repo-");
        let repo = container.path().join("repo");
        initialize_repo(&repo);
        assert!(git_in(&repo, &["branch", "-M", "master"]));
        assert!(git_in(&repo, &["checkout", "-q", "-b", "feat/tree"]));
        commit_file(&repo, "feature.txt", "from the tree\n", "feature");
        for name in ["api", "web", "storage"] {
            let git_branch = format!("tree/{name}");
            assert!(git_in(
                &repo,
                &["checkout", "-q", "-b", git_branch.as_str()]
            ));
            commit_file(&repo, &format!("{name}.txt"), "from the branch\n", name);
            assert!(git_in(&repo, &["checkout", "-q", "feat/tree"]));
        }
        assert!(git_in(&repo, &["branch", "tree/root-empty", "feat/tree"]));
        assert!(git_in(&repo, &["checkout", "-q", "-b", "tree/root-full"]));
        commit_file(&repo, "root.txt", "from the root\n", "root");
        assert!(git_in(&repo, &["checkout", "-q", "feat/tree"]));
        (container, repo)
    }

    // ---- fixtures: branches ----------------------------------------------------------------------

    pub(crate) fn code_branch(name: &str, state: &str, node: Option<&str>) -> Branch {
        // `tree_repo` commits `<name>.txt` on each branch; the path fence needs it owned.
        let mut branch = Branch::new(
            name,
            &[format!("{name}/**"), format!("{name}.txt")],
            "backend",
            None,
        );
        branch.state = state.to_owned();
        branch.git_branch = Some(format!("tree/{name}"));
        branch.node_id = node.map(str::to_owned);
        branch
    }

    pub(crate) fn merged_branch(name: &str, node: Option<&str>) -> Branch {
        let mut branch = code_branch(name, "merged", node);
        branch
            .extra
            .insert("merge_sha".to_owned(), json!("0123456789abcdef"));
        branch
    }

    pub(crate) fn root_node_of(job: &str) -> String {
        format!("root-{job}")
    }

    pub(in crate::tree_job) fn red(summary: &str) -> GateVerdict {
        GateVerdict::Red {
            summary: summary.to_owned(),
        }
    }

    // ---- fixtures: the scripted gate -------------------------------------------------------------

    /// A gate that records its calls and answers from a script. With `release` set, every call waits
    /// on it first, which is how a test keeps a gate in progress.
    #[derive(Clone)]
    pub(crate) struct FakeGate {
        calls: Arc<Mutex<Vec<(String, String)>>>,
        script: Arc<Mutex<VecDeque<Result<GateVerdict, NotMeasured>>>>,
        release: Option<Arc<Notify>>,
    }

    impl FakeGate {
        pub(in crate::tree_job) fn answering(script: Vec<GateVerdict>) -> FakeGate {
            FakeGate::scripted(script.into_iter().map(Ok).collect())
        }

        /// A gate that also answers "nothing measured". Once the script runs out it answers that
        /// its ticket is still running, which the driver only waits on.
        pub(in crate::tree_job) fn scripted(
            script: Vec<Result<GateVerdict, NotMeasured>>,
        ) -> FakeGate {
            FakeGate {
                calls: Arc::default(),
                script: Arc::new(Mutex::new(script.into())),
                release: None,
            }
        }

        pub(in crate::tree_job) fn held(verdict: GateVerdict) -> (FakeGate, Arc<Notify>) {
            let release = Arc::new(Notify::new());
            let mut gate = FakeGate::answering(vec![verdict]);
            gate.release = Some(release.clone());
            (gate, release)
        }

        pub(crate) fn calls(&self) -> Vec<(String, String)> {
            self.calls.lock().unwrap().clone()
        }

        pub(in crate::tree_job) fn gate(&self) -> GateFn {
            let fake = self.clone();
            Arc::new(move |job: String, branch: String| -> GateFuture {
                let fake = fake.clone();
                Box::pin(async move {
                    fake.calls.lock().unwrap().push((job, branch));
                    if let Some(release) = &fake.release {
                        release.notified().await;
                    }
                    let next = fake.script.lock().unwrap().pop_front();
                    next.unwrap_or_else(|| {
                        Err(NotMeasured::Running("the gate script ran out".to_owned()))
                    })
                })
            })
        }
    }

    pub(crate) async fn wait_calls(gate: &FakeGate, count: usize) {
        // Hang guard only: a loaded machine can be slow, so wait for the event, not a budget.
        let deadline = std::time::Instant::now() + Duration::from_secs(60);
        while gate.calls().len() < count && std::time::Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(
            gate.calls().len() >= count,
            "the gate was called {} time(s), expected {count}",
            gate.calls().len()
        );
    }

    // ---- fixtures: the world ---------------------------------------------------------------------

    /// A real git repository registered as project `alpha`, an app state over a one-connection pool
    /// and the worktree root the queue's integration worktrees go under.
    pub(crate) struct Fixture {
        pub(crate) state: AppState,
        pub(crate) repo: PathBuf,
        /// The queue's repository key: what `drain_once` claims by.
        pub(crate) key: String,
        /// Where the handoff files of the seeded reports live.
        files: tempfile::TempDir,
        next_run: Cell<i64>,
        _env: WorktreeRootEnv,
        _roots: tempfile::TempDir,
        _container: tempfile::TempDir,
        // Last, so it is released after everything that touches the shared env override.
        _lock: std::sync::MutexGuard<'static, ()>,
    }

    impl Fixture {
        pub(crate) async fn new() -> Fixture {
            let lock = test_env_lock();
            let (container, repo) = tree_repo();
            let roots = space_free_tempdir("nucleos-driver-wt-");
            let env = WorktreeRootEnv::set(roots.path());
            let (state, runner) = crate::execution::runs::testkit::test_state_with_runner(
                Some(Duration::from_secs(60)),
                Duration::from_secs(600),
            )
            .await;
            runner.canned.lock().unwrap().as_mut().unwrap().session_id = None;
            sqlx::query(
                "INSERT INTO autopilot_state (project_id, mode, project_root, integration_branch)
                 VALUES (?, 'active', ?, 'master')",
            )
            .bind(PROJECT)
            .bind(repo.to_string_lossy().into_owned())
            .execute(&state.pool)
            .await
            .expect("seed the project's roster row");
            let key = repo_key(&repo, Instant::now() + OPERATION_TIMEOUT)
                .await
                .expect("the repository has a key");
            Fixture {
                state,
                repo,
                key,
                files: tempfile::tempdir().unwrap(),
                next_run: Cell::new(100),
                _env: env,
                _roots: roots,
                _container: container,
                _lock: lock,
            }
        }

        pub(crate) fn resolved(&self) -> ResolvedRepo {
            ResolvedRepo::synthetic(PROJECT, &self.repo.to_string_lossy(), &self.key)
        }

        /// Saves the job with its root node (running, no run yet). `landing` is the manifest's
        /// landing mode; `None` leaves it absent.
        pub(crate) async fn seed_job(
            &self,
            id: &str,
            branches: Vec<Branch>,
            landing: Option<&str>,
        ) {
            let mut manifest = Manifest::new(
                id,
                "feat/tree",
                "Ship it",
                &self.repo.to_string_lossy(),
                &[],
            );
            for branch in branches {
                manifest.branches.insert(branch.name.clone(), branch);
            }
            if let Some(mode) = landing {
                manifest.extra.insert("landing".to_owned(), json!(mode));
            }
            store::save(
                &self.state.pool,
                &TreeJob {
                    id: id.to_owned(),
                    root_node_id: root_node_of(id),
                    project_id: Some(PROJECT.to_owned()),
                    feature_branch: Some("feat/tree".to_owned()),
                    goal: "Ship it".to_owned(),
                    state: manifest.state.clone(),
                    manifest,
                    contract: None,
                    created_at: STAMP.to_owned(),
                    updated_at: STAMP.to_owned(),
                },
            )
            .await
            .unwrap();
            self.add_node(id, &root_node_of(id), "root").await;
        }

        pub(crate) async fn add_node(&self, job: &str, id: &str, kind: &str) {
            sqlx::query(
                "INSERT INTO work_nodes (id, root_id, depth, kind, title, goal, status, run_id, \
                                         tree_job_id, handoff_path, created_at, updated_at) \
                 VALUES (?, ?, ?, ?, 'title', 'goal', 'running', NULL, ?, NULL, ?, ?)",
            )
            .bind(id)
            .bind(root_node_of(job))
            .bind(i64::from(kind != "root"))
            .bind(kind)
            .bind(job)
            .bind(STAMP)
            .bind(STAMP)
            .execute(&self.state.pool)
            .await
            .unwrap();
        }

        /// Gives the node a run that has ended, and with `report` the report row of that run and a
        /// handoff file, as `node_close` leaves them. Returns the run id.
        pub(crate) async fn run_ended(&self, node: &str, report: Option<&str>) -> i64 {
            self.run_with(node, "interrupted", report).await
        }

        pub(crate) async fn run_live(&self, node: &str) -> i64 {
            self.run_with(node, "running", None).await
        }

        pub(crate) async fn run_with(&self, node: &str, status: &str, report: Option<&str>) -> i64 {
            let run = self.next_run.get() + 1;
            self.next_run.set(run);
            let pool = &self.state.pool;
            sqlx::query(
                "INSERT INTO runs (id, prompt, status, created_at) VALUES (?, 'seeded', ?, ?)",
            )
            .bind(run)
            .bind(status)
            .bind(STAMP)
            .execute(pool)
            .await
            .unwrap();
            sqlx::query("UPDATE work_nodes SET run_id = ? WHERE id = ?")
                .bind(run.to_string())
                .bind(node)
                .execute(pool)
                .await
                .unwrap();
            if let Some(result) = report {
                let file = self.files.path().join(format!("{node}.md"));
                std::fs::write(&file, "# handoff\n").expect("write the handoff");
                sqlx::query("UPDATE work_nodes SET handoff_path = ? WHERE id = ?")
                    .bind(file.to_string_lossy().into_owned())
                    .bind(node)
                    .execute(pool)
                    .await
                    .unwrap();
                node_run::apply(pool, node, "report", &run.to_string(), result)
                    .await
                    .unwrap();
            }
            run
        }

        pub(crate) async fn root_done(&self, job: &str) {
            self.run_ended(&root_node_of(job), Some("done")).await;
        }

        /// The node's agent, started again by the driver, ends and reports `done`.
        pub(crate) async fn relaunched_run_reports_done(&self, node: &str) {
            self.relaunched_run_reports(node, "done").await;
        }

        /// The node's agent, started again by the driver, ends and reports `result`.
        pub(crate) async fn relaunched_run_reports(&self, node: &str, result: &str) {
            let run = self.current_run(node).await;
            sqlx::query("UPDATE runs SET status = 'interrupted' WHERE id = ?")
                .bind(run)
                .execute(&self.state.pool)
                .await
                .unwrap();
            node_run::apply(&self.state.pool, node, "report", &run.to_string(), result)
                .await
                .unwrap();
        }

        pub(crate) async fn current_run(&self, node: &str) -> i64 {
            sqlx::query_scalar("SELECT CAST(run_id AS INTEGER) FROM work_nodes WHERE id = ?")
                .bind(node)
                .fetch_one(&self.state.pool)
                .await
                .unwrap()
        }

        pub(crate) async fn prompt_of(&self, run: i64) -> String {
            sqlx::query_scalar("SELECT prompt FROM runs WHERE id = ?")
                .bind(run)
                .fetch_one(&self.state.pool)
                .await
                .unwrap()
        }

        pub(crate) async fn launches(&self, node: &str, prefix: &str) -> i64 {
            sqlx::query_scalar(
                "SELECT COUNT(*) FROM tree_transitions \
                 WHERE node_id = ? AND transition = 'launch' AND key LIKE ?",
            )
            .bind(node)
            .bind(format!("{prefix}%"))
            .fetch_one(&self.state.pool)
            .await
            .unwrap()
        }

        pub(crate) async fn save_launch(&self, node: &str) {
            self.save_launch_keyed(node, "initial").await;
        }

        pub(crate) async fn save_launch_keyed(&self, node: &str, key: &str) {
            open::save_launch(
                &self.state.pool,
                &StoredLaunch {
                    node_id: node.to_owned(),
                    key: key.to_owned(),
                    prompt: "build the api".to_owned(),
                    project_id: None,
                    cwd: None,
                    mode: "shadow".to_owned(),
                },
            )
            .await
            .unwrap();
        }

        pub(crate) async fn job(&self, id: &str) -> TreeJob {
            store::load(&self.state.pool, id)
                .await
                .unwrap()
                .expect("the job is stored")
        }

        pub(crate) async fn branch(&self, job: &str, name: &str) -> Branch {
            self.job(job)
                .await
                .manifest
                .branches
                .get(name)
                .cloned()
                .expect("the branch is in the manifest")
        }

        pub(crate) async fn set_branch_state(&self, job: &str, name: &str, state: &str) {
            let mut stored = self.job(job).await;
            stored
                .manifest
                .branches
                .get_mut(name)
                .expect("the branch is in the manifest")
                .state = state.to_owned();
            store::update(&self.state.pool, &stored).await.unwrap();
        }

        pub(crate) async fn node(&self, id: &str) -> work_nodes::Node {
            work_nodes::get(&self.state.pool, id).await.unwrap()
        }

        pub(crate) async fn open_jobs(&self) -> Vec<String> {
            store::list_non_terminal(&self.state.pool)
                .await
                .unwrap()
                .into_iter()
                .map(|job| job.id)
                .collect()
        }

        pub(crate) async fn requests(&self) -> i64 {
            sqlx::query_scalar("SELECT COUNT(*) FROM vcs_requests")
                .fetch_one(&self.state.pool)
                .await
                .unwrap()
        }

        pub(crate) async fn drain(&self) {
            assert!(
                drain_once(&self.state.pool, &self.key, &GitExecutor::default()).await,
                "the queue had a request to run"
            );
        }

        pub(crate) async fn tick_within(&self, job: &str, gate: &FakeGate, limit: Duration) {
            tokio::time::timeout(limit, advance_job_with_gate(&self.state, job, gate.gate()))
                .await
                .expect("the tick returned in time");
        }

        pub(crate) async fn tick(&self, job: &str, gate: &FakeGate) {
            self.tick_within(job, gate, Duration::from_secs(30)).await;
        }

        /// Waits for the spawned gate to settle the branch, then lets its task finish.
        pub(crate) async fn wait_branch_state(&self, job: &str, name: &str, want: &str) {
            // Hang guard only: wait for the state, not for a short budget.
            let deadline = std::time::Instant::now() + Duration::from_secs(60);
            let seen = loop {
                let state = self.branch(job, name).await.state;
                if state == want || std::time::Instant::now() >= deadline {
                    break state;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            };
            assert_eq!(seen, want, "branch {name} of {job} never reached {want}");
            tokio::time::sleep(Duration::from_millis(30)).await;
        }

        /// From now on every write to a watched table leaves a line in `write_log`.
        pub(crate) async fn watch_writes(&self) {
            sqlx::query("CREATE TABLE write_log (what TEXT NOT NULL)")
                .execute(&self.state.pool)
                .await
                .unwrap();
            for table in WATCHED {
                for event in ["INSERT", "UPDATE", "DELETE"] {
                    let sql = format!(
                        "CREATE TRIGGER log_{event}_{table} AFTER {event} ON {table} \
                         BEGIN INSERT INTO write_log (what) VALUES ('{event} {table}'); END"
                    );
                    sqlx::query(sqlx::AssertSqlSafe(sql))
                        .execute(&self.state.pool)
                        .await
                        .unwrap();
                }
            }
        }

        pub(crate) async fn writes(&self) -> Vec<String> {
            sqlx::query_scalar("SELECT what FROM write_log ORDER BY rowid")
                .fetch_all(&self.state.pool)
                .await
                .unwrap()
        }

        pub(crate) async fn assert_not_landing(&self, job: &str) {
            let stored = self.job(job).await;
            assert!(
                !stored.manifest.extra.contains_key("land_id"),
                "no landing admitted"
            );
            assert_eq!(stored.state, "open");
            assert_eq!(self.requests().await, 0, "nothing was queued");
        }

        /// The questions of the open decisions the job asked about `node`.
        pub(crate) async fn open_questions(&self, job: &str, node: &str) -> Vec<String> {
            sqlx::query_scalar(
                "SELECT question FROM decisions WHERE tree_id = ? AND node_id = ? AND status = ?",
            )
            .bind(job)
            .bind(node)
            .bind(decisions::STATUS_OPEN)
            .fetch_all(&self.state.pool)
            .await
            .unwrap()
        }

        /// Gives the job's tree a limit of `limit` dollars and charges `spent` dollars to the
        /// node's current run, so the tree's budget refuses its next node.
        pub(crate) async fn exhaust_budget(&self, job: &str, node: &str, limit: f64, spent: f64) {
            sqlx::query(
                "INSERT INTO tree_budgets (tree_id, limit_usd, soft_pct, created_at, updated_at) \
                 VALUES (?, ?, 80.0, ?, ?)",
            )
            .bind(root_node_of(job))
            .bind(limit)
            .bind(STAMP)
            .bind(STAMP)
            .execute(&self.state.pool)
            .await
            .unwrap();
            sqlx::query(
                "UPDATE runs SET cost_usd = ? \
                 WHERE id = (SELECT CAST(run_id AS INTEGER) FROM work_nodes WHERE id = ?)",
            )
            .bind(spent)
            .bind(node)
            .execute(&self.state.pool)
            .await
            .unwrap();
        }
    }

    // ---- the merge path --------------------------------------------------------------------------

    #[tokio::test]
    async fn a_green_branch_is_submitted_then_settled_into_the_feature_branch() {
        const JOB: &str = "drv-merge";
        let fx = Fixture::new().await;
        fx.seed_job(
            JOB,
            vec![code_branch("api", "green", Some("api-node"))],
            None,
        )
        .await;
        fx.add_node(JOB, "api-node", "orchestrator").await;
        fx.run_ended("api-node", Some("done")).await;
        let gate = FakeGate::answering(vec![]);
        let tip = sha_of(&fx.repo, "tree/api");
        let master = sha_of(&fx.repo, "master");
        let feature_before = sha_of(&fx.repo, "feat/tree");

        fx.tick(JOB, &gate).await;

        assert_eq!(fx.requests().await, 1, "the merge is queued");
        let queued = fx.branch(JOB, "api").await;
        assert_eq!(queued.state, "green", "a queued merge is not a merge yet");
        let request_id = queued
            .extra
            .get("merge_request_id")
            .and_then(Value::as_i64)
            .expect("the request id is stored on the branch");
        let ids: Vec<i64> = sqlx::query_scalar("SELECT id FROM vcs_requests")
            .fetch_all(&fx.state.pool)
            .await
            .unwrap();
        assert_eq!(ids, [request_id]);
        assert_eq!(sha_of(&fx.repo, "feat/tree"), feature_before);
        assert!(gate.calls().is_empty(), "a green branch is not gated again");

        fx.drain().await;
        fx.tick(JOB, &gate).await;
        fx.tick(JOB, &gate).await;

        let merged = fx.branch(JOB, "api").await;
        assert_eq!(merged.state, "merged");
        let sha = merged.extra["merge_sha"].as_str().expect("the merge sha");
        assert_eq!(sha, sha_of(&fx.repo, "feat/tree"));
        assert_eq!(sha_of(&fx.repo, &format!("{sha}^2")), tip);
        assert_eq!(
            sha_of(&fx.repo, "master"),
            master,
            "only the feature branch moved"
        );
        assert!(!merged.extra.contains_key("merge_request_id"));
        assert_eq!(fx.requests().await, 1, "settling queued nothing");
        let node = fx.node("api-node").await;
        assert_eq!(
            node.status, "done",
            "the merged branch's node is closed with its report"
        );
        assert!(node.closed_at.is_some());
    }

    #[tokio::test]
    async fn a_branch_with_a_done_report_is_gated() {
        const JOB: &str = "drv-gate";
        let fx = Fixture::new().await;
        fx.seed_job(
            JOB,
            vec![
                code_branch("api", "building", Some("api-node")),
                code_branch("web", "building", Some("web-node")),
            ],
            None,
        )
        .await;
        fx.add_node(JOB, "api-node", "orchestrator").await;
        fx.add_node(JOB, "web-node", "orchestrator").await;
        fx.run_ended("api-node", Some("done")).await;
        fx.run_live("web-node").await;
        let gate = FakeGate::answering(vec![GateVerdict::Green]);

        fx.tick(JOB, &gate).await;

        wait_calls(&gate, 1).await;
        assert_eq!(gate.calls(), vec![(JOB.to_owned(), "api".to_owned())]);
        fx.wait_branch_state(JOB, "api", "green").await;
        let api = fx.branch(JOB, "api").await;
        assert_eq!(api.gates.len(), 1, "the verdict is recorded on the branch");
        assert_eq!(api.gates[0]["verdict"], json!("green"));
        let web = fx.branch(JOB, "web").await;
        assert_eq!(web.state, "building", "a branch still at work is not gated");
        assert_eq!(gate.calls().len(), 1);
    }

    /// Waits for the spawned gate to count `want` gates in a row that measured nothing, then lets
    /// its task finish.
    async fn wait_gate_failures(fx: &Fixture, job: &str, name: &str, want: i64) {
        // Hang guard only: wait for the count, not for a short budget.
        let deadline = std::time::Instant::now() + Duration::from_secs(60);
        let seen = loop {
            let count = fx
                .branch(job, name)
                .await
                .extra
                .get(GATE_FAILURES)
                .and_then(Value::as_i64);
            if count == Some(want) || std::time::Instant::now() >= deadline {
                break count;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        };
        assert_eq!(
            seen,
            Some(want),
            "branch {name} of {job} never counted {want} failure(s)"
        );
        tokio::time::sleep(Duration::from_millis(30)).await;
    }

    /// Ends the backoff an unmeasured gate left on the branch, so the next tick gates at once.
    async fn skip_gate_backoff(fx: &Fixture, job: &str, name: &str) {
        let mut stored = fx.job(job).await;
        stored
            .manifest
            .branches
            .get_mut(name)
            .expect("the branch is in the manifest")
            .extra
            .remove("gate_backoff_until");
        store::update(&fx.state.pool, &stored).await.unwrap();
    }

    /// A branch at work with a `done` report, gated on every tick.
    async fn gated_job(fx: &Fixture, job: &str, node: &str) {
        fx.seed_job(job, vec![code_branch("api", "building", Some(node))], None)
            .await;
        fx.add_node(job, node, "orchestrator").await;
        fx.run_ended(node, Some("done")).await;
    }

    #[tokio::test]
    async fn a_gate_that_keeps_measuring_nothing_parks_after_the_cap() {
        const JOB: &str = "drv-unmeasured";
        const NODE: &str = "api-node";
        let fx = Fixture::new().await;
        gated_job(&fx, JOB, NODE).await;
        let unavailable = || {
            Err(NotMeasured::Failed(
                "the scope gate could not be submitted: queue-down".to_owned(),
            ))
        };
        let gate = FakeGate::scripted((0..GATE_ATTEMPTS).map(|_| unavailable()).collect());

        for attempt in 1..GATE_ATTEMPTS {
            fx.tick(JOB, &gate).await;
            wait_calls(&gate, attempt as usize).await;
            wait_gate_failures(&fx, JOB, "api", attempt).await;
            assert_eq!(fx.branch(JOB, "api").await.state, "building");
            assert!(fx.open_questions(JOB, NODE).await.is_empty());
            // Each unmeasured gate leaves a backoff of minutes; further ticks inside it do not gate.
            let held = fx.branch(JOB, "api").await;
            assert!(gate_backing_off(&held.extra), "attempt {attempt}");
            fx.tick(JOB, &gate).await;
            assert_eq!(
                gate.calls().len(),
                attempt as usize,
                "gated inside the backoff"
            );
            skip_gate_backoff(&fx, JOB, "api").await;
        }
        fx.tick(JOB, &gate).await;
        wait_calls(&gate, GATE_ATTEMPTS as usize).await;
        fx.wait_branch_state(JOB, "api", "parked").await;

        let questions = fx.open_questions(JOB, NODE).await;
        assert_eq!(questions.len(), 1, "the owner is asked once: {questions:?}");
        assert!(questions[0].contains("queue-down"), "{:?}", questions[0]);
        let parked = fx.branch(JOB, "api").await;
        assert!(
            !parked.extra.contains_key(GATE_FAILURES),
            "an answer starts a fresh count"
        );
        fx.tick(JOB, &gate).await;
        fx.tick(JOB, &gate).await;
        assert_eq!(
            gate.calls().len(),
            GATE_ATTEMPTS as usize,
            "a parked branch is not gated again"
        );
        assert_eq!(fx.open_questions(JOB, NODE).await.len(), 1);
    }

    #[tokio::test]
    async fn a_gate_starved_past_the_six_hour_cap_enters_the_ladder_then_asks_once() {
        const JOB: &str = "drv-load-cap";
        const NODE: &str = "api-node";
        let fx = Fixture::new().await;
        let mut branch = code_branch("api", "building", Some(NODE));
        branch.extra.insert(
            "gate_load_waited_secs".to_owned(),
            json!(crate::tree_job::retry::GATE_LOAD_CAP_SECS - 1),
        );
        // All but the last of the counted attempts are already spent.
        branch
            .extra
            .insert(GATE_FAILURES.to_owned(), json!(GATE_ATTEMPTS - 1));
        fx.seed_job(JOB, vec![branch], None).await;
        fx.add_node(JOB, NODE, "orchestrator").await;
        fx.run_ended(NODE, Some("done")).await;
        let gate = FakeGate::scripted(vec![Err(NotMeasured::Failed(
            "failed to spawn cargo".to_owned(),
        ))]);

        fx.tick(JOB, &gate).await;
        wait_calls(&gate, 1).await;
        fx.wait_branch_state(JOB, "api", "parked").await;

        let questions = fx.open_questions(JOB, NODE).await;
        assert_eq!(questions.len(), 1, "{questions:?}");
        assert!(
            questions[0].contains("failed to spawn cargo"),
            "{:?}",
            questions[0]
        );
        let parked = fx.branch(JOB, "api").await;
        assert!(
            !parked.extra.contains_key(GATE_FAILURES),
            "an answer starts a fresh count"
        );
        assert!(!parked.extra.contains_key("gate_load_waited_secs"));
    }

    #[tokio::test]
    async fn a_gate_starved_by_load_backs_off_without_spending_attempts_or_asking() {
        const JOB: &str = "drv-load-backoff";
        const NODE: &str = "api-node";
        let fx = Fixture::new().await;
        gated_job(&fx, JOB, NODE).await;
        let starved = || {
            Err(NotMeasured::Failed(
                "pool timed out while waiting for an open connection".to_owned(),
            ))
        };
        let gate = FakeGate::scripted((0..GATE_ATTEMPTS + 2).map(|_| starved()).collect());

        fx.tick(JOB, &gate).await;
        wait_calls(&gate, 1).await;
        let mut until = None;
        for _ in 0..300 {
            until = fx
                .branch(JOB, "api")
                .await
                .extra
                .get("gate_backoff_until")
                .cloned();
            if until.is_some() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(until.is_some(), "a backoff is scheduled");
        // Further ticks inside the backoff do not gate again.
        for _ in 0..3 {
            fx.tick(JOB, &gate).await;
            tokio::time::sleep(Duration::from_millis(30)).await;
        }
        assert_eq!(gate.calls().len(), 1, "the gate waits out its backoff");
        let api = fx.branch(JOB, "api").await;
        assert_eq!(api.state, "building");
        assert!(
            !api.extra.contains_key(GATE_FAILURES),
            "load does not spend the attempts"
        );
        assert!(fx.open_questions(JOB, NODE).await.is_empty());
        assert_eq!(count_of(&fx, "decisions").await, 0, "nobody was asked");
    }

    #[tokio::test]
    async fn a_gate_that_hit_the_time_ceiling_is_remeasured_bigger_and_counts_as_nothing() {
        const JOB: &str = "drv-time-ceiling";
        const NODE: &str = "api-node";
        let fx = Fixture::new().await;
        gated_job(&fx, JOB, NODE).await;
        let hit = Err(NotMeasured::Failed(crate::verify::time_ceiling_reason(
            1800, 4,
        )));
        let gate = FakeGate::scripted(vec![hit]);

        fx.tick(JOB, &gate).await;
        wait_calls(&gate, 1).await;
        let mut api = fx.branch(JOB, "api").await;
        for _ in 0..300 {
            api = fx.branch(JOB, "api").await;
            if api.extra.contains_key("gate_ceiling_hits") {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(api.extra["gate_ceiling_hits"], json!(1), "{:?}", api.extra);
        assert_eq!(api.extra["gate_ceiling_units"], json!(4));
        assert_eq!(api.state, "building", "not a red");
        assert!(
            !api.extra.contains_key(GATE_FAILURES),
            "not an attempt either"
        );
        assert!(fx.open_questions(JOB, NODE).await.is_empty());
        assert_eq!(
            crate::tree_job::retry::branch_ceiling_secs(&api.extra, 1800),
            5400
        );
    }

    const BROKER_GAVE_UP: &str = "infrastructure failure: the heavy broker did not measure py (queue timeout or stall); nothing was measured";

    #[test]
    fn a_broker_unmeasured_gate_is_retry_later_and_a_real_red_is_still_a_red() {
        use super::super::retry::is_load_reason;
        match verdict_of(ScopeVerdict::Measured(GateOutcome::Errored {
            reason: BROKER_GAVE_UP.to_owned(),
        })) {
            Err(NotMeasured::Failed(reason)) => {
                assert!(is_load_reason(&reason), "{reason}");
            }
            other => panic!("expected an unmeasured gate, got {other:?}"),
        }
        // Anti-goal: exit 101 with failing tests is a red, and so is a plain exit 1.
        for (exit_code, output) in [
            (
                101,
                "test a::boom ... FAILED\nthread panicked at src/a.rs:3",
            ),
            (1, "== py (its files changed)\nAssertionError"),
        ] {
            let verdict = verdict_of(ScopeVerdict::Measured(GateOutcome::Failed {
                exit_code,
                output: output.to_owned(),
            }));
            assert!(
                matches!(verdict, Ok(GateVerdict::Red { .. })),
                "exit {exit_code}: {verdict:?}"
            );
        }
    }

    #[tokio::test]
    async fn a_gate_the_broker_never_measured_is_waited_out_without_an_attempt_or_a_question() {
        const JOB: &str = "drv-broker-infra";
        const NODE: &str = "api-node";
        let fx = Fixture::new().await;
        gated_job(&fx, JOB, NODE).await;
        let repeats = GATE_ATTEMPTS as usize + 1;
        let gate = FakeGate::scripted(
            (0..repeats)
                .map(|_| Err(NotMeasured::Failed(BROKER_GAVE_UP.to_owned())))
                .collect(),
        );

        for attempt in 1..=repeats {
            fx.tick(JOB, &gate).await;
            wait_calls(&gate, attempt).await;
            let mut held = fx.branch(JOB, "api").await;
            for _ in 0..300 {
                held = fx.branch(JOB, "api").await;
                if held.extra.get("gate_load_waits") == Some(&json!(attempt)) {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            assert_eq!(held.extra["gate_load_waits"], json!(attempt));
            assert_eq!(held.state, "building", "no fix, no rescue, no park");
            assert!(
                !held.extra.contains_key(GATE_FAILURES),
                "an unmeasured gate spends no attempt"
            );
            assert!(gate_backing_off(&held.extra), "attempt {attempt}");
            assert!(fx.open_questions(JOB, NODE).await.is_empty());
            skip_gate_backoff(&fx, JOB, "api").await;
        }
    }

    #[test]
    fn load_reasons_are_told_from_genuine_failures() {
        use super::super::retry::is_load_reason;
        assert!(is_load_reason(
            "pool timed out while waiting for an open connection"
        ));
        assert!(is_load_reason("the heavy broker is full"));
        assert!(is_load_reason("the verify queue is full"));
        assert!(is_load_reason("scope verification ended errored"));
        assert!(is_load_reason("scope verification ended without a verdict"));
        assert!(is_load_reason("held: disk pressure"));
        assert!(is_load_reason("failed to spawn cargo"));
        assert!(!is_load_reason(
            "the scope gate could not be submitted: queue-down"
        ));
        assert!(!is_load_reason("scope verification ticket 7 vanished"));
    }

    const SCCACHE_CRASH: &str = "== core (scope)\n   Compiling stacker v0.1.15\nerror: could not compile `stacker` (lib)\n\nCaused by:\n  process didn't exit successfully: `sccache rustc --crate-name stacker` (exit status: 2)\n";

    #[test]
    fn a_compiler_dying_without_a_diagnostic_is_unmeasured_load_not_a_red() {
        use super::super::retry::is_load_reason;
        let verdict = verdict_of(ScopeVerdict::Measured(GateOutcome::Failed {
            exit_code: 101,
            output: SCCACHE_CRASH.to_owned(),
        }));
        match verdict {
            Err(NotMeasured::Failed(reason)) => {
                assert!(is_load_reason(&reason), "{reason}");
            }
            other => panic!("expected an unmeasured gate, got {other:?}"),
        }
    }

    #[test]
    fn a_compile_error_with_a_diagnostic_stays_a_red() {
        let real = "== core (scope)\nerror[E0425]: cannot find value `x` in this scope\n --> src/a.rs:3:5\nerror: could not compile `core` (lib) due to 1 previous error\n\nCaused by:\n  process didn't exit successfully: `rustc` (exit status: 1)\n";
        let plain = "== core (scope)\nerror: expected one of `;`, found `}`\nerror: could not compile `core` (lib)\n  process didn't exit successfully: `rustc` (exit status: 1)\n";
        for output in [real, plain] {
            let verdict = verdict_of(ScopeVerdict::Measured(GateOutcome::Failed {
                exit_code: 101,
                output: output.to_owned(),
            }));
            assert!(
                matches!(verdict, Ok(GateVerdict::Red { .. })),
                "{verdict:?}"
            );
        }
    }

    #[test]
    fn sccache_errors_are_load_reasons() {
        use super::super::retry::is_load_reason;
        assert!(is_load_reason(
            "sccache: error: Failed to send data to server"
        ));
    }

    #[tokio::test]
    async fn a_gate_that_selects_no_unit_turns_the_branch_green_unmeasured() {
        const JOB: &str = "drv-nothing-ran";
        const NODE: &str = "api-node";
        let fx = Fixture::new().await;
        gated_job(&fx, JOB, NODE).await;
        let gate = FakeGate::answering(vec![GateVerdict::NothingRan]);

        fx.tick(JOB, &gate).await;
        wait_calls(&gate, 1).await;
        fx.wait_branch_state(JOB, "api", "green").await;

        let api = fx.branch(JOB, "api").await;
        let last = api.gates.last().expect("the verdict is recorded");
        assert_eq!(last["verdict"], json!("green"));
        assert_eq!(last["unmeasured"], json!(true), "{last}");
        fx.tick(JOB, &gate).await;
        assert_eq!(fx.requests().await, 1, "the branch goes on to its merge");
        assert_eq!(gate.calls().len(), 1);
        assert_eq!(count_of(&fx, "decisions").await, 0, "nobody was asked");
    }

    #[tokio::test]
    async fn an_inherited_red_holds_the_branch_without_spending_a_fix() {
        const JOB: &str = "drv-inherited";
        const NODE: &str = "api-node";
        let fx = Fixture::new().await;
        gated_job(&fx, JOB, NODE).await;
        let gate = FakeGate::answering(vec![GateVerdict::BaseRed {
            note: "incident #4 (open, nobody has claimed it)".to_owned(),
            base_sha: Some("abc123".to_owned()),
        }]);

        fx.tick(JOB, &gate).await;
        wait_calls(&gate, 1).await;
        let mut api = fx.branch(JOB, "api").await;
        for _ in 0..200 {
            if super::super::inherited_wait::is_held(&api) {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
            api = fx.branch(JOB, "api").await;
        }

        assert!(super::super::inherited_wait::is_held(&api), "{}", api.state);
        assert_eq!(
            api.extra[super::super::inherited_wait::MARKER]["base_sha"],
            json!("abc123")
        );
        assert!(api.fix_attempts.is_empty(), "the fix cap is untouched");
        let last = api.gates.last().expect("the verdict is recorded");
        assert_eq!(last["verdict"], json!("inherited"));
        assert!(
            last["inherited"]
                .as_str()
                .is_some_and(|note| note.contains("#4")),
            "{last}"
        );
        let fixes: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM tree_launches WHERE node_id = ? AND key LIKE ?",
        )
        .bind(NODE)
        .bind(format!("{FIX_PREFIX}%"))
        .fetch_one(&fx.state.pool)
        .await
        .unwrap();
        assert_eq!(fixes, 0, "no fix is spent on the base's red");
        fx.tick(JOB, &gate).await;
        assert_eq!(fx.requests().await, 0, "a held branch is not merged");
        assert_eq!(gate.calls().len(), 1);
        assert_eq!(count_of(&fx, "decisions").await, 0, "nobody was asked");
    }

    #[tokio::test]
    async fn a_gate_still_running_keeps_waiting_without_counting() {
        const JOB: &str = "drv-gate-running";
        const NODE: &str = "api-node";
        let fx = Fixture::new().await;
        gated_job(&fx, JOB, NODE).await;
        let running = || {
            Err(NotMeasured::Running(
                "scope verification ticket 7 is still running".to_owned(),
            ))
        };
        let attempts = GATE_ATTEMPTS as usize + 2;
        let gate = FakeGate::scripted((0..attempts).map(|_| running()).collect());

        for attempt in 1..=attempts {
            fx.tick(JOB, &gate).await;
            wait_calls(&gate, attempt).await;
            // Lets the gate's task end, so the next tick may start another.
            tokio::time::sleep(Duration::from_millis(50)).await;
        }

        let api = fx.branch(JOB, "api").await;
        assert_eq!(api.state, "building", "a running gate is waited on");
        assert!(
            !api.extra.contains_key(GATE_FAILURES),
            "waiting is never counted"
        );
        assert!(
            api.gates.is_empty(),
            "nothing was recorded: {:?}",
            api.gates
        );
        assert_eq!(count_of(&fx, "decisions").await, 0, "nobody was asked");
    }

    #[tokio::test]
    async fn a_red_gate_relaunches_up_to_the_ladder_cap_then_rescues_once_and_then_parks() {
        const JOB: &str = "drv-fix";
        const NODE: &str = "api-node";
        let fx = Fixture::new().await;
        fx.seed_job(JOB, vec![code_branch("api", "building", Some(NODE))], None)
            .await;
        fx.add_node(JOB, NODE, "orchestrator").await;
        fx.run_ended(NODE, Some("done")).await;
        fx.save_launch(NODE).await;
        let cap = FIX_CAP as usize;
        let gate = FakeGate::answering(
            (1..=cap + 2)
                .map(|n| red(&format!("failure: boom-{n}-end")))
                .collect(),
        );

        for attempt in 1..=cap {
            fx.tick(JOB, &gate).await;
            wait_calls(&gate, attempt).await;
            fx.wait_branch_state(JOB, "api", "red").await;

            fx.tick(JOB, &gate).await;

            assert_eq!(fx.branch(JOB, "api").await.state, "fixing");
            assert_eq!(fx.launches(NODE, "fix-").await, attempt as i64);
            let prompt = fx.prompt_of(fx.current_run(NODE).await).await;
            assert!(
                prompt.contains(&format!("boom-{attempt}-end")),
                "the relaunch carries the findings: {prompt:?}"
            );
            fx.relaunched_run_reports_done(NODE).await;
        }

        // The next red is past the cap: one rescue run with the failure in its prompt, no park.
        fx.tick(JOB, &gate).await;
        wait_calls(&gate, cap + 1).await;
        fx.wait_branch_state(JOB, "api", "red").await;
        fx.tick(JOB, &gate).await;

        assert_eq!(fx.branch(JOB, "api").await.state, "fixing");
        assert_eq!(fx.launches(NODE, "rescue-").await, 1);
        assert!(fx.open_questions(JOB, NODE).await.is_empty());
        let prompt = fx.prompt_of(fx.current_run(NODE).await).await;
        assert!(
            prompt.contains(&format!("boom-{}-end", cap + 1)),
            "the rescue carries the failure: {prompt:?}"
        );
        fx.relaunched_run_reports_done(NODE).await;

        // The rescue's work is red too: now the owner is asked, and no second rescue starts.
        fx.tick(JOB, &gate).await;
        wait_calls(&gate, cap + 2).await;
        fx.wait_branch_state(JOB, "api", "red").await;
        fx.tick(JOB, &gate).await;

        assert_eq!(fx.branch(JOB, "api").await.state, "parked");
        assert_eq!(
            fx.launches(NODE, "fix-").await,
            FIX_CAP,
            "the cap is the ladder's fix retries"
        );
        assert_eq!(fx.launches(NODE, "rescue-").await, 1, "one rescue only");
        let branch = fx.branch(JOB, "api").await;
        let ks: Vec<i64> = branch.fix_attempts.iter().map(|f| f.k).collect();
        assert_eq!(
            ks,
            (1..=FIX_CAP).collect::<Vec<_>>(),
            "each fix is stored once"
        );
        assert!(branch.fix_attempts.iter().all(|f| f.cap == FIX_CAP));
        assert_eq!(branch.fix_cap, Some(FIX_CAP));
        assert!(branch.rescue.is_some(), "the rescue is a stored fact");
        assert_eq!(gate.calls().len(), cap + 2);
        let open: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM decisions WHERE tree_id = ? AND node_id = ? AND status = ?",
        )
        .bind(JOB)
        .bind(NODE)
        .bind(decisions::STATUS_OPEN)
        .fetch_one(&fx.state.pool)
        .await
        .unwrap();
        assert_eq!(open, 1, "parking opens one decision");
        let question: String =
            sqlx::query_scalar("SELECT question FROM decisions WHERE node_id = ?")
                .bind(NODE)
                .fetch_one(&fx.state.pool)
                .await
                .unwrap();
        assert!(
            question.contains(&format!("boom-{}-end", cap + 2)),
            "{question:?}"
        );
    }

    #[tokio::test]
    async fn a_red_gate_park_stores_the_gate_red_payload_parsed_at_landing() {
        const JOB: &str = "drv-payload";
        const NODE: &str = "api-node";
        let fx = Fixture::new().await;
        fx.seed_job(JOB, vec![code_branch("api", "building", Some(NODE))], None)
            .await;
        fx.add_node(JOB, NODE, "orchestrator").await;
        fx.run_ended(NODE, Some("done")).await;
        fx.save_launch(NODE).await;
        let cap = FIX_CAP as usize;
        // A different failing test each time, so the repeated-red streak stays out of the ladder.
        let log = |n: usize| {
            format!(
                "running 5 tests\n\
                 test a::one_{n} ... FAILED\n\
                 test a::two ... ok\n\
                 failures:\n\
                 ---- a::one_{n} stdout ----\n\
                 thread 'a::one_{n}' panicked at src/a.rs:42:9:\n\
                 expected Running, got Parked\n\
                 test result: FAILED. 4 passed; 1 failed; 0 ignored; 0 measured; 0 filtered out\n"
            )
        };
        let gate = FakeGate::answering((1..=cap + 2).map(|n| red(&log(n))).collect());

        for attempt in 1..=cap {
            fx.tick(JOB, &gate).await;
            wait_calls(&gate, attempt).await;
            fx.wait_branch_state(JOB, "api", "red").await;
            fx.tick(JOB, &gate).await;
            fx.relaunched_run_reports_done(NODE).await;
        }
        for calls in [cap + 1, cap + 2] {
            fx.tick(JOB, &gate).await;
            wait_calls(&gate, calls).await;
            fx.wait_branch_state(JOB, "api", "red").await;
            fx.tick(JOB, &gate).await;
            if calls == cap + 1 {
                fx.relaunched_run_reports_done(NODE).await;
            }
        }

        assert_eq!(fx.branch(JOB, "api").await.state, "parked");
        let stored: Option<String> =
            sqlx::query_scalar("SELECT payload FROM decisions WHERE node_id = ?")
                .bind(NODE)
                .fetch_one(&fx.state.pool)
                .await
                .unwrap();
        let payload: serde_json::Value =
            serde_json::from_str(&stored.expect("the red-gate park stores a payload")).unwrap();
        assert_eq!(payload["type"], "gate_red");
        assert_eq!(payload["summary"], "1 of 5 tests failed");
        assert_eq!(payload["answerable"], true);
        assert_eq!(payload["choices"][0]["label"], "Re-open leaf");
        let rows = payload["evidence"][0]["rows"].as_array().unwrap();
        assert!(!rows.is_empty(), "the failing test is listed: {payload}");
        assert!(
            rows[0]["note"]
                .as_str()
                .unwrap_or_default()
                .contains("src/a.rs:42"),
            "the first failure carries its location: {payload}"
        );
    }

    const BROKER_RED: &str = "the broker gave up its queue wait (exit 75)";
    const STALLED_RED: &str = "the broker killed a stalled command (exit 76)";

    #[tokio::test]
    async fn an_infrastructure_red_spends_no_fix_and_no_rescue_and_gates_again_after_a_backoff() {
        const JOB: &str = "drv-infra-red";
        const NODE: &str = "api-node";
        let fx = Fixture::new().await;
        gated_job(&fx, JOB, NODE).await;
        fx.save_launch(NODE).await;
        let gate = FakeGate::answering(vec![red(BROKER_RED), red("failure: boom-real-end")]);

        // More infra reds than the fix cap would allow: none of them is a fix or the rescue.
        fx.tick(JOB, &gate).await;
        wait_calls(&gate, 1).await;
        fx.wait_branch_state(JOB, "api", "red").await;
        fx.tick(JOB, &gate).await;

        let held = fx.branch(JOB, "api").await;
        assert_eq!(held.state, "fixing", "it gates again, it is not parked");
        assert_eq!(fx.launches(NODE, "fix-").await, 0, "no fix was spent");
        assert_eq!(fx.launches(NODE, "rescue-").await, 0, "no rescue was spent");
        assert_eq!(held.extra.get(GATE_LOAD_WAITS), Some(&json!(1)));
        assert!(gate_backing_off(&held.extra), "a backoff is stamped");
        assert!(fx.open_questions(JOB, NODE).await.is_empty());

        // Inside the backoff it does not gate; after it, it gates again.
        fx.tick(JOB, &gate).await;
        assert_eq!(gate.calls().len(), 1, "gated inside the backoff");
        skip_gate_backoff(&fx, JOB, "api").await;
        fx.tick(JOB, &gate).await;
        wait_calls(&gate, 2).await;
        fx.wait_branch_state(JOB, "api", "red").await;

        // The second red is a real one: the fix ladder applies as ever.
        fx.tick(JOB, &gate).await;
        assert_eq!(fx.launches(NODE, "fix-").await, 1, "a real red is fixed");
        assert!(
            fx.prompt_of(fx.current_run(NODE).await)
                .await
                .contains("boom-real-end")
        );
    }

    #[tokio::test]
    async fn an_infrastructure_red_that_persists_past_the_cap_parks_with_an_infra_reason() {
        const JOB: &str = "drv-infra-cap";
        const NODE: &str = "api-node";
        let fx = Fixture::new().await;
        let mut branch = code_branch("api", "building", Some(NODE));
        branch.extra.insert(
            GATE_LOAD_WAITED_SECS.to_owned(),
            json!(crate::tree_job::retry::GATE_LOAD_CAP_SECS - 1),
        );
        fx.seed_job(JOB, vec![branch], None).await;
        fx.add_node(JOB, NODE, "orchestrator").await;
        fx.run_ended(NODE, Some("done")).await;
        fx.save_launch(NODE).await;
        let gate = FakeGate::answering(vec![red(STALLED_RED)]);

        fx.tick(JOB, &gate).await;
        wait_calls(&gate, 1).await;
        fx.wait_branch_state(JOB, "api", "red").await;
        fx.tick(JOB, &gate).await;

        assert_eq!(fx.branch(JOB, "api").await.state, "parked");
        let questions = fx.open_questions(JOB, NODE).await;
        assert_eq!(questions.len(), 1, "the owner is asked once: {questions:?}");
        assert!(
            questions[0].starts_with("Infrastructure"),
            "{:?}",
            questions[0]
        );
        assert!(questions[0].contains(STALLED_RED), "{:?}", questions[0]);
        assert_eq!(fx.launches(NODE, "fix-").await, 0);
        assert_eq!(fx.launches(NODE, "rescue-").await, 0);
        let parked = fx.branch(JOB, "api").await;
        assert!(!parked.extra.contains_key(GATE_LOAD_WAITED_SECS));
    }

    #[tokio::test]
    async fn a_real_red_is_fixed_as_before_and_never_counts_as_infrastructure() {
        const JOB: &str = "drv-real-red";
        const NODE: &str = "api-node";
        let fx = Fixture::new().await;
        gated_job(&fx, JOB, NODE).await;
        fx.save_launch(NODE).await;
        let gate = FakeGate::answering(vec![red(&format!(
            "error[E0308]: mismatched types\n{BROKER_RED}"
        ))]);

        fx.tick(JOB, &gate).await;
        wait_calls(&gate, 1).await;
        fx.wait_branch_state(JOB, "api", "red").await;
        fx.tick(JOB, &gate).await;

        let held = fx.branch(JOB, "api").await;
        assert_eq!(held.state, "fixing");
        assert_eq!(fx.launches(NODE, "fix-").await, 1, "the fix is spent");
        assert!(!held.extra.contains_key(GATE_LOAD_WAITS));
        assert!(!gate_backing_off(&held.extra));
    }

    /// Drives `api` through the ladder's fix retries, a rescue run, then one more red gate that parks it on the
    /// fix-cap question; answers that question and returns the run the answer started.
    async fn answered_after_the_fix_cap(
        fx: &Fixture,
        job: &str,
        node: &str,
        gate: &FakeGate,
    ) -> i64 {
        fx.seed_job(job, vec![code_branch("api", "building", Some(node))], None)
            .await;
        fx.add_node(job, node, "orchestrator").await;
        fx.run_ended(node, Some("done")).await;
        fx.save_launch(node).await;
        for attempt in 1..=FIX_CAP as usize {
            fx.tick(job, gate).await;
            wait_calls(gate, attempt).await;
            fx.wait_branch_state(job, "api", "red").await;
            fx.tick(job, gate).await;
            assert_eq!(fx.branch(job, "api").await.state, "fixing");
            fx.relaunched_run_reports_done(node).await;
        }
        // The next red gets its one rescue; the one after parks.
        fx.tick(job, gate).await;
        wait_calls(gate, FIX_CAP as usize + 1).await;
        fx.wait_branch_state(job, "api", "red").await;
        fx.tick(job, gate).await;
        assert_eq!(fx.branch(job, "api").await.state, "fixing");
        fx.relaunched_run_reports_done(node).await;
        fx.tick(job, gate).await;
        wait_calls(gate, FIX_CAP as usize + 2).await;
        fx.wait_branch_state(job, "api", "red").await;
        fx.tick(job, gate).await;
        assert_eq!(fx.branch(job, "api").await.state, "parked");
        let decision: String = sqlx::query_scalar("SELECT id FROM decisions WHERE node_id = ?")
            .bind(node)
            .fetch_one(&fx.state.pool)
            .await
            .unwrap();
        open::answer_and_relaunch(&fx.state, &decision, "carry on", "shell")
            .await
            .unwrap()
            .relaunched
            .expect("the answer relaunched the node")
    }

    /// The verdicts `answered_after_the_fix_cap` consumes (a red per fix, the rescue's and the
    /// parking one), then `after` for the gate that follows the owner's answer.
    fn fix_cap_reds(after: GateVerdict) -> Vec<GateVerdict> {
        let mut verdicts: Vec<GateVerdict> = (1..=FIX_CAP + 2)
            .map(|n| red(&format!("boom-{n}")))
            .collect();
        verdicts.push(after);
        verdicts
    }

    /// An answered fix-cap park must not park again: the relaunched node's `done` report is gated.
    #[tokio::test]
    async fn an_answered_fix_cap_park_gates_the_relaunched_nodes_work() {
        const JOB: &str = "drv-fix-answered";
        const NODE: &str = "api-node";
        let fx = Fixture::new().await;
        let gate = FakeGate::answering(fix_cap_reds(GateVerdict::Green));
        answered_after_the_fix_cap(&fx, JOB, NODE, &gate).await;
        fx.relaunched_run_reports_done(NODE).await;

        fx.tick(JOB, &gate).await;

        wait_calls(&gate, FIX_CAP as usize + 3).await;
        fx.wait_branch_state(JOB, "api", "green").await;
        assert!(
            fx.open_questions(JOB, NODE).await.is_empty(),
            "the owner is not asked the same question again"
        );
    }

    /// The owner's answer is a fresh allowance of fixes: a red gate after it fixes again.
    #[tokio::test]
    async fn an_answer_after_the_fix_cap_gives_a_fresh_fix_allowance() {
        const JOB: &str = "drv-fix-fresh";
        const NODE: &str = "api-node";
        let fx = Fixture::new().await;
        let gate = FakeGate::answering(fix_cap_reds(red("boom-after")));
        answered_after_the_fix_cap(&fx, JOB, NODE, &gate).await;
        fx.relaunched_run_reports_done(NODE).await;
        fx.tick(JOB, &gate).await;
        wait_calls(&gate, FIX_CAP as usize + 3).await;
        fx.wait_branch_state(JOB, "api", "red").await;

        fx.tick(JOB, &gate).await;

        assert_eq!(fx.branch(JOB, "api").await.state, "fixing");
        assert_eq!(fx.launches(NODE, "fix-").await, FIX_CAP + 1);
        assert!(fx.open_questions(JOB, NODE).await.is_empty());
    }

    #[tokio::test]
    async fn a_repeated_tick_queues_no_second_merge_and_writes_nothing() {
        const JOB: &str = "drv-replay";
        let fx = Fixture::new().await;
        fx.seed_job(JOB, vec![code_branch("api", "green", None)], None)
            .await;
        let gate = FakeGate::answering(vec![]);

        fx.tick(JOB, &gate).await;
        assert_eq!(fx.requests().await, 1);
        let before = fx.job(JOB).await;
        fx.watch_writes().await;

        fx.tick(JOB, &gate).await;
        fx.tick(JOB, &gate).await;

        assert_eq!(
            fx.writes().await,
            Vec::<String>::new(),
            "a quiet tick writes nothing"
        );
        assert_eq!(fx.requests().await, 1, "no second merge was queued");
        assert_eq!(fx.job(JOB).await, before);
        assert!(gate.calls().is_empty());
    }

    #[tokio::test]
    async fn a_dependent_branch_waits_for_its_base_to_merge() {
        const JOB: &str = "drv-base";
        let fx = Fixture::new().await;
        let mut dependent = code_branch("api", "green", None);
        dependent.base = Some("storage".to_owned());
        // `api` sorts before `storage`, so a driver that walks the branches in name order meets the
        // dependent first.
        fx.seed_job(
            JOB,
            vec![dependent, code_branch("storage", "green", None)],
            None,
        )
        .await;
        let gate = FakeGate::answering(vec![]);

        fx.tick(JOB, &gate).await;
        fx.tick(JOB, &gate).await;

        assert_eq!(fx.requests().await, 1, "only the base is queued");
        let args: String = sqlx::query_scalar("SELECT args FROM vcs_requests")
            .fetch_one(&fx.state.pool)
            .await
            .unwrap();
        assert!(args.contains("tree/storage"), "{args}");
        assert!(
            !fx.branch(JOB, "storage")
                .await
                .extra
                .contains_key("merge_sha")
        );
        let waiting = fx.branch(JOB, "api").await;
        assert_eq!(waiting.state, "green");
        assert!(!waiting.extra.contains_key("merge_request_id"));

        fx.drain().await;
        fx.tick(JOB, &gate).await;
        fx.tick(JOB, &gate).await;

        assert_eq!(fx.branch(JOB, "storage").await.state, "merged");
        assert_eq!(
            fx.requests().await,
            2,
            "the dependent is queued once its base is merged"
        );
        fx.drain().await;
        fx.tick(JOB, &gate).await;
        fx.tick(JOB, &gate).await;

        assert_eq!(fx.branch(JOB, "api").await.state, "merged");
        assert!(git_in(
            &fx.repo,
            &["cat-file", "-e", "feat/tree:storage.txt"]
        ));
        assert!(git_in(&fx.repo, &["cat-file", "-e", "feat/tree:api.txt"]));
        assert_eq!(
            feed_lines_naming(&fx, "waits on its base").await,
            0,
            "a base still on its way is not announced"
        );
    }

    /// Parks `storage` on decision `decision`, from green.
    async fn park_the_base(fx: &Fixture, job: &str, decision: &str) {
        let mut stored = fx.job(job).await;
        let base = stored
            .manifest
            .branches
            .get_mut("storage")
            .expect("the base is in the manifest");
        base.state = "parked".to_owned();
        base.park = Some(json!({ "prev_state": "green", "decision_id": decision }));
        store::update(&fx.state.pool, &stored).await.unwrap();
    }

    #[tokio::test]
    async fn a_green_branch_on_a_parked_base_is_announced_once() {
        const JOB: &str = "drv-base-parked";
        let fx = Fixture::new().await;
        let mut dependent = code_branch("api", "green", None);
        dependent.base = Some("storage".to_owned());
        fx.seed_job(
            JOB,
            vec![dependent, code_branch("storage", "green", None)],
            None,
        )
        .await;
        park_the_base(&fx, JOB, "d-1").await;
        let gate = FakeGate::answering(vec![]);

        for _ in 0..3 {
            fx.tick(JOB, &gate).await;
        }

        let line = "branch api is green but waits on its base storage";
        assert_eq!(feed_lines_naming(&fx, line).await, 1, "announced once");
        assert_eq!(
            feed_lines_naming(&fx, "d-1").await,
            1,
            "naming the base's decision"
        );
        let waiting = fx.branch(JOB, "api").await;
        assert_eq!(waiting.state, "green", "the dependent keeps waiting");
        assert_eq!(fx.requests().await, 0, "nothing was queued");
        assert_eq!(
            count_of(&fx, "decisions").await,
            0,
            "the base's question is the one asked"
        );

        // The base parks again on another question: that wait is announced too, once.
        park_the_base(&fx, JOB, "d-2").await;
        fx.tick(JOB, &gate).await;
        fx.tick(JOB, &gate).await;
        assert_eq!(feed_lines_naming(&fx, line).await, 2);
    }

    #[tokio::test]
    async fn a_green_branch_on_a_dropped_base_parks_once() {
        const JOB: &str = "drv-base-dropped";
        const NODE: &str = "api-node";
        let fx = Fixture::new().await;
        let mut dependent = code_branch("api", "green", Some(NODE));
        dependent.base = Some("storage".to_owned());
        fx.seed_job(
            JOB,
            vec![dependent, code_branch("storage", "dropped", None)],
            None,
        )
        .await;
        fx.add_node(JOB, NODE, "orchestrator").await;
        let gate = FakeGate::answering(vec![]);

        for _ in 0..3 {
            fx.tick(JOB, &gate).await;
        }

        assert_eq!(fx.branch(JOB, "api").await.state, "parked");
        let questions = fx.open_questions(JOB, NODE).await;
        assert_eq!(questions.len(), 1, "the owner is asked once: {questions:?}");
        assert!(questions[0].contains("dropped"), "{:?}", questions[0]);
        assert_eq!(fx.requests().await, 0, "nothing was queued");
    }

    // ---- landing ---------------------------------------------------------------------------------

    #[tokio::test]
    async fn the_job_lands_only_when_the_root_is_done_and_every_branch_is_merged() {
        const JOB: &str = "drv-land-gate";
        let fx = Fixture::new().await;
        fx.seed_job(
            JOB,
            vec![
                merged_branch("api", None),
                code_branch("web", "dropped", None),
            ],
            Some("integration"),
        )
        .await;
        let gate = FakeGate::answering(vec![]);

        // Every branch is finished, but the root has not reported.
        fx.tick(JOB, &gate).await;
        fx.assert_not_landing(JOB).await;

        // The root is done, but a branch is parked.
        fx.root_done(JOB).await;
        fx.set_branch_state(JOB, "web", "parked").await;
        fx.tick(JOB, &gate).await;
        fx.assert_not_landing(JOB).await;

        // Both hold.
        fx.set_branch_state(JOB, "web", "dropped").await;
        fx.tick(JOB, &gate).await;

        let landing = fx.job(JOB).await;
        assert!(
            landing
                .manifest
                .extra
                .get("land_id")
                .and_then(Value::as_i64)
                .is_some()
        );
        assert_eq!(fx.requests().await, 1);
        assert_eq!(landing.state, "open", "admitted is not landed");
    }

    #[tokio::test]
    async fn a_held_job_finishes_without_moving_the_integration_branch() {
        let fx = Fixture::new().await;
        let master = sha_of(&fx.repo, "master");
        let gate = FakeGate::answering(vec![]);

        // An absent mode is a hold, and so is the explicit one.
        for (job, landing) in [("drv-held-default", None), ("drv-held-hold", Some("hold"))] {
            fx.seed_job(job, vec![merged_branch("api", None)], landing)
                .await;
            fx.root_done(job).await;

            fx.tick(job, &gate).await;

            let held = fx.job(job).await;
            assert_eq!(held.state, "finished", "{job}");
            assert_eq!(held.manifest.state, "finished", "{job}");
            assert_eq!(held.manifest.extra["landing"], json!("held"), "{job}");
            assert!(!fx.open_jobs().await.contains(&job.to_owned()), "{job}");
            let root = fx.node(&root_node_of(job)).await;
            assert_eq!(
                root.status, "done",
                "{job}: the root closes with its report"
            );
            assert!(root.closed_at.is_some());
        }

        assert_eq!(fx.requests().await, 0, "a held job queues nothing");
        assert_eq!(sha_of(&fx.repo, "master"), master);
    }

    #[tokio::test]
    async fn an_empty_tree_finishes_held_without_merging() {
        const JOB: &str = "drv-empty-held";
        let fx = Fixture::new().await;
        let master = sha_of(&fx.repo, "master");
        let gate = FakeGate::answering(vec![]);
        fx.seed_job(JOB, vec![code_branch("root", "dropped", None)], None)
            .await;
        fx.root_done(JOB).await;

        fx.tick(JOB, &gate).await;

        let held = fx.job(JOB).await;
        assert_eq!(held.state, "finished");
        assert_eq!(held.manifest.state, "finished");
        assert_eq!(fx.requests().await, 0, "an empty tree queues no landing");
        let root = fx.node(&root_node_of(JOB)).await;
        assert_eq!(root.status, "done");
        assert!(root.closed_at.is_some());
        assert_eq!(sha_of(&fx.repo, "master"), master);
    }

    #[tokio::test]
    async fn an_empty_integration_tree_queues_no_landing() {
        const JOB: &str = "drv-empty-integration";
        let fx = Fixture::new().await;
        let gate = FakeGate::answering(vec![]);
        fx.seed_job(
            JOB,
            vec![code_branch("root", "dropped", None)],
            Some("integration"),
        )
        .await;
        fx.root_done(JOB).await;

        fx.tick(JOB, &gate).await;

        assert_eq!(fx.job(JOB).await.state, "finished");
        assert_eq!(fx.requests().await, 0, "an empty tree queues no landing");
    }

    /// The feature branch reached master another way and the root never reports `done` (it was
    /// dropped): the tree finishes as landed with master's tip, queuing nothing.
    #[tokio::test]
    async fn an_integration_tree_already_on_master_finishes_as_landed() {
        const JOB: &str = "drv-already-landed";
        let fx = Fixture::new().await;
        assert!(git_in(&fx.repo, &["checkout", "-q", "master"]));
        assert!(git_in(&fx.repo, &["merge", "-q", "--ff-only", "feat/tree"]));
        let master = sha_of(&fx.repo, "master");
        fx.seed_job(JOB, vec![merged_branch("api", None)], Some("integration"))
            .await;
        let gate = FakeGate::answering(vec![]);

        fx.tick(JOB, &gate).await;

        let job = fx.job(JOB).await;
        assert_eq!(job.state, "finished");
        assert_eq!(job.manifest.state, "finished");
        assert_eq!(job.manifest.extra.get("land_sha"), Some(&json!(master)));
        assert_ne!(job.manifest.extra.get("landing"), Some(&json!("held")));
        assert_eq!(fx.requests().await, 0, "nothing is queued");
    }

    /// Unlanded work with a root that is not done keeps waiting.
    #[tokio::test]
    async fn an_integration_tree_not_yet_on_master_stays_open() {
        const JOB: &str = "drv-not-landed";
        let fx = Fixture::new().await;
        assert!(git_in(&fx.repo, &["checkout", "-q", "master"]));
        fx.seed_job(JOB, vec![merged_branch("api", None)], Some("integration"))
            .await;
        let gate = FakeGate::answering(vec![]);

        fx.tick(JOB, &gate).await;

        let job = fx.job(JOB).await;
        assert_ne!(job.state, "finished");
        assert!(!job.manifest.extra.contains_key("land_sha"));
    }

    /// Work in flight must not finish the job.
    #[tokio::test]
    async fn a_branch_still_building_keeps_an_unmerged_tree_open() {
        const JOB: &str = "drv-empty-building";
        let fx = Fixture::new().await;
        let gate = FakeGate::answering(vec![]);
        fx.seed_job(JOB, vec![code_branch("api", "building", None)], None)
            .await;
        fx.root_done(JOB).await;

        fx.tick(JOB, &gate).await;

        assert_ne!(fx.job(JOB).await.state, "finished");
    }

    #[tokio::test]
    async fn an_integration_job_lands_into_the_integration_branch_and_finishes() {
        const JOB: &str = "drv-integration";
        let fx = Fixture::new().await;
        assert!(git_in(&fx.repo, &["checkout", "-q", "master"]));
        let master = sha_of(&fx.repo, "master");
        let feature = sha_of(&fx.repo, "feat/tree");
        fx.seed_job(
            JOB,
            vec![merged_branch("api", Some("api-node"))],
            Some("integration"),
        )
        .await;
        fx.add_node(JOB, "api-node", "orchestrator").await;
        fx.run_ended("api-node", Some("done")).await;
        fx.root_done(JOB).await;
        let gate = FakeGate::answering(vec![]);

        fx.tick(JOB, &gate).await;

        let admitted = fx.job(JOB).await;
        assert!(
            admitted
                .manifest
                .extra
                .get("land_id")
                .and_then(Value::as_i64)
                .is_some()
        );
        assert_eq!(admitted.state, "open", "admitted is not landed");
        assert_eq!(fx.requests().await, 1);
        assert_eq!(
            sha_of(&fx.repo, "master"),
            master,
            "the queue has not run yet"
        );
        let child = fx.node("api-node").await;
        let root = fx.node(&root_node_of(JOB)).await;
        assert_eq!(
            (child.status.as_str(), root.status.as_str()),
            ("done", "done")
        );
        assert!(
            child.closed_at.expect("the child closed") <= root.closed_at.expect("the root closed"),
            "children close before the root"
        );

        fx.drain().await;
        fx.tick(JOB, &gate).await;

        let landed = fx.job(JOB).await;
        assert_eq!(landed.state, "finished");
        assert_eq!(landed.manifest.state, "finished");
        assert_ne!(landed.manifest.extra.get("landing"), Some(&json!("held")));
        assert_squash_landing(&fx.repo, "master", &feature);
        assert!(!fx.open_jobs().await.contains(&JOB.to_owned()));
        assert_eq!(fx.requests().await, 1, "settling queued nothing");
    }

    /// A declared integration branch that does not exist makes every landing a genuine refusal.
    async fn set_integration_branch(fx: &Fixture, branch: &str) {
        sqlx::query("UPDATE autopilot_state SET integration_branch = ? WHERE project_id = ?")
            .bind(branch)
            .bind(PROJECT)
            .execute(&fx.state.pool)
            .await
            .unwrap();
    }

    /// Leaves `feat/tree` already part of `master`, with a stale conflict text on the job.
    async fn job_with_nothing_to_land(fx: &Fixture, job: &str) {
        assert!(git_in(&fx.repo, &["checkout", "-q", "master"]));
        assert!(git_in(&fx.repo, &["branch", "-f", "feat/tree", "master"]));
        fx.seed_job(job, vec![merged_branch("api", None)], Some("integration"))
            .await;
        let mut seeded = fx.job(job).await;
        seeded
            .manifest
            .extra
            .insert("land_failure".to_owned(), json!("an old conflict"));
        store::update(&fx.state.pool, &seeded).await.unwrap();
        fx.root_done(job).await;
    }

    async fn assert_finished_as_landed(fx: &Fixture, job: &str) {
        let stored = fx.job(job).await;
        assert_eq!(stored.state, "finished");
        assert_eq!(stored.manifest.state, "finished");
        assert_eq!(
            stored.manifest.extra.get("land_sha"),
            Some(&json!(sha_of(&fx.repo, "master")))
        );
        assert!(!stored.manifest.extra.contains_key("land_failure"));
        assert!(!stored.manifest.extra.contains_key("land_refusal"));
        assert_eq!(land_attempts(fx, job).await, None);
        assert!(fx.open_questions(job, &root_node_of(job)).await.is_empty());
        assert_eq!(fx.requests().await, 0, "nothing is queued");
    }

    #[tokio::test]
    async fn a_tree_with_nothing_to_land_finishes_as_landed() {
        const JOB: &str = "drv-nothing-to-land";
        let fx = Fixture::new().await;
        job_with_nothing_to_land(&fx, JOB).await;
        let gate = FakeGate::answering(vec![]);

        fx.tick(JOB, &gate).await;

        assert_finished_as_landed(&fx, JOB).await;
        assert!(owner_notices(&fx).await.is_empty());
    }

    /// A tree already parked past the cap settles on the next pass, closing its question.
    #[tokio::test]
    async fn a_parked_tree_with_nothing_to_land_settles_past_the_cap() {
        const JOB: &str = "drv-nothing-to-land-cap";
        let fx = Fixture::new().await;
        job_with_nothing_to_land(&fx, JOB).await;
        set_integration_branch(&fx, "gone").await;
        let gate = FakeGate::answering(vec![]);
        for _ in 0..(LAND_ATTEMPTS + 1) {
            fx.tick(JOB, &gate).await;
        }
        assert_eq!(land_attempts(&fx, JOB).await, Some(LAND_ATTEMPTS));
        assert_eq!(fx.open_questions(JOB, &root_node_of(JOB)).await.len(), 1);

        set_integration_branch(&fx, "master").await;
        fx.tick(JOB, &gate).await;

        assert_finished_as_landed(&fx, JOB).await;
    }

    #[tokio::test]
    async fn a_land_refusal_is_recorded_and_the_job_stays_open() {
        const JOB: &str = "drv-refusal";
        let fx = Fixture::new().await;
        assert!(git_in(&fx.repo, &["checkout", "-q", "master"]));
        set_integration_branch(&fx, "gone").await;
        fx.seed_job(JOB, vec![merged_branch("api", None)], Some("integration"))
            .await;
        fx.root_done(JOB).await;
        let gate = FakeGate::answering(vec![]);

        fx.tick(JOB, &gate).await;
        fx.tick(JOB, &gate).await;

        let stored = fx.job(JOB).await;
        let refusal = stored.manifest.extra["land_refusal"]
            .as_str()
            .expect("the refusal is recorded");
        assert!(refusal.contains("does not exist"), "{refusal}");
        assert_eq!(land_attempts(&fx, JOB).await, Some(2));
        assert!(!stored.manifest.extra.contains_key("land_id"));
        assert_eq!(stored.state, "open");
        assert_eq!(stored.manifest.state, "open");
        assert_eq!(fx.requests().await, 0);
        assert!(fx.open_jobs().await.contains(&JOB.to_owned()));
    }

    /// The `count` of the job's `land_attempts`.
    pub(crate) async fn land_attempts(fx: &Fixture, job: &str) -> Option<i64> {
        fx.job(job)
            .await
            .manifest
            .extra
            .get(LAND_ATTEMPTS_KEY)
            .and_then(|attempts| attempts.get("count"))
            .and_then(Value::as_i64)
    }

    async fn owner_notices(fx: &Fixture) -> Vec<String> {
        sqlx::query_scalar("SELECT summary FROM feed WHERE kind = 'tree_needs_owner'")
            .fetch_all(&fx.state.pool)
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn a_newly_parked_node_notifies_once() {
        const JOB: &str = "drv-notice-once";
        let fx = Fixture::new().await;
        job_whose_branch_reported(&fx, JOB, "blocked").await;
        let gate = FakeGate::answering(vec![]);

        for _ in 0..3 {
            fx.tick(JOB, &gate).await;
        }

        let notices = owner_notices(&fx).await;
        assert_eq!(notices.len(), 1, "{notices:?}");
        assert!(notices[0].contains("«Ship it»"), "{notices:?}");
        assert!(!notices[0].contains(JOB), "{notices:?}");
    }

    #[tokio::test]
    async fn a_land_stuck_after_retries_notifies() {
        const JOB: &str = "drv-notice-land";
        let fx = Fixture::new().await;
        assert!(git_in(&fx.repo, &["checkout", "-q", "master"]));
        set_integration_branch(&fx, "gone").await;
        fx.seed_job(JOB, vec![merged_branch("api", None)], Some("integration"))
            .await;
        fx.root_done(JOB).await;
        let gate = FakeGate::answering(vec![]);

        for _ in 0..(LAND_ATTEMPTS + 4) {
            fx.tick(JOB, &gate).await;
        }

        let notices = owner_notices(&fx).await;
        assert_eq!(notices.len(), 1, "{notices:?}");
        assert!(notices[0].contains("does not exist"), "{notices:?}");
    }

    #[tokio::test]
    async fn a_land_refusal_parks_after_the_cap() {
        const JOB: &str = "drv-refusal-cap";
        let fx = Fixture::new().await;
        assert!(git_in(&fx.repo, &["checkout", "-q", "master"]));
        set_integration_branch(&fx, "gone").await;
        fx.seed_job(JOB, vec![merged_branch("api", None)], Some("integration"))
            .await;
        fx.root_done(JOB).await;
        let gate = FakeGate::answering(vec![]);
        let root = root_node_of(JOB);

        for attempt in 1..LAND_ATTEMPTS {
            fx.tick(JOB, &gate).await;
            assert_eq!(land_attempts(&fx, JOB).await, Some(attempt));
            assert!(fx.open_questions(JOB, &root).await.is_empty());
        }
        for _ in 0..4 {
            fx.tick(JOB, &gate).await;
        }

        let questions = fx.open_questions(JOB, &root).await;
        assert_eq!(questions.len(), 1, "the owner is asked once: {questions:?}");
        assert!(
            questions[0].contains("does not exist"),
            "{:?}",
            questions[0]
        );
        assert_eq!(
            land_attempts(&fx, JOB).await,
            Some(LAND_ATTEMPTS),
            "no landing is tried past the cap"
        );
        let stored = fx.job(JOB).await;
        assert_eq!(stored.state, "open");
        assert_eq!(fx.requests().await, 0);

        // The owner's answer gives the landing a fresh allowance.
        let decision: String = sqlx::query_scalar(
            "SELECT id FROM decisions WHERE tree_id = ? AND node_id = ? AND status = ?",
        )
        .bind(JOB)
        .bind(&root)
        .bind(decisions::STATUS_OPEN)
        .fetch_one(&fx.state.pool)
        .await
        .unwrap();
        decisions::answer(&fx.state.pool, &decision, "try once more", "shell")
            .await
            .unwrap();
        fx.tick(JOB, &gate).await;
        assert_eq!(
            land_attempts(&fx, JOB).await,
            Some(1),
            "an answered cap starts a fresh count"
        );
    }

    /// An integration job whose landing the queue admits: `api` merged, the root done.
    pub(crate) async fn landable_job(fx: &Fixture, job: &str) {
        assert!(git_in(&fx.repo, &["checkout", "-q", "master"]));
        fx.seed_job(job, vec![merged_branch("api", None)], Some("integration"))
            .await;
        fx.root_done(job).await;
    }

    /// Ends the job's queued landing as `status` with `reason`, as the queue would.
    pub(crate) async fn end_the_landing(fx: &Fixture, job: &str, status: &str, reason: &str) {
        let id = fx
            .job(job)
            .await
            .manifest
            .extra
            .get("land_id")
            .and_then(Value::as_i64)
            .expect("a landing is queued");
        sqlx::query(
            "UPDATE vcs_requests SET status = ?, failure_reason = ?, finished_at = ? WHERE id = ?",
        )
        .bind(status)
        .bind(reason)
        .bind(STAMP)
        .bind(id)
        .execute(&fx.state.pool)
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn a_failed_land_parks_after_the_cap() {
        const JOB: &str = "drv-land-fails";
        let fx = Fixture::new().await;
        landable_job(&fx, JOB).await;
        let gate = FakeGate::answering(vec![]);
        let root = root_node_of(JOB);

        for attempt in 1..=LAND_ATTEMPTS {
            fx.tick(JOB, &gate).await;
            assert_eq!(fx.requests().await, attempt, "landing {attempt} is queued");
            end_the_landing(&fx, JOB, "failed", &format!("hook-refused-{attempt}")).await;
            fx.tick(JOB, &gate).await;
            assert_eq!(land_attempts(&fx, JOB).await, Some(attempt));
            if attempt < LAND_ATTEMPTS {
                assert!(fx.open_questions(JOB, &root).await.is_empty());
            }
        }
        for _ in 0..3 {
            fx.tick(JOB, &gate).await;
        }

        let questions = fx.open_questions(JOB, &root).await;
        assert_eq!(questions.len(), 1, "the owner is asked once: {questions:?}");
        assert!(
            questions[0].contains(&format!("hook-refused-{LAND_ATTEMPTS}")),
            "the question carries the last failure: {:?}",
            questions[0]
        );
        assert_eq!(
            fx.requests().await,
            LAND_ATTEMPTS,
            "no landing is queued past the cap"
        );
        let stored = fx.job(JOB).await;
        assert_eq!(stored.state, "open");
        assert!(!stored.manifest.extra.contains_key("land_id"));
    }

    #[tokio::test]
    async fn an_escalated_land_no_resolver_picks_up_parks_after_the_grace() {
        const JOB: &str = "drv-land-escalated";
        let fx = Fixture::new().await;
        landable_job(&fx, JOB).await;
        let gate = FakeGate::answering(vec![]);
        let root = root_node_of(JOB);
        fx.tick(JOB, &gate).await;
        end_the_landing(&fx, JOB, "escalated", "the landing conflicts").await;

        fx.tick(JOB, &gate).await;
        fx.tick(JOB, &gate).await;

        let waiting = fx.job(JOB).await;
        assert!(
            waiting.manifest.extra.contains_key("land_id"),
            "the resolver owns the escalated request"
        );
        let since = waiting.manifest.extra[LAND_ESCALATED_SINCE]
            .as_str()
            .expect("the wait for the resolver is stamped")
            .to_owned();
        assert!(fx.open_questions(JOB, &root).await.is_empty());
        assert_eq!(fx.requests().await, 1);

        // Nobody picked the request up for longer than the grace.
        let mut stored = fx.job(JOB).await;
        let aged = (chrono::Utc::now() - chrono::Duration::minutes(16)).to_rfc3339();
        assert_ne!(aged, since);
        stored
            .manifest
            .extra
            .insert(LAND_ESCALATED_SINCE.to_owned(), json!(aged));
        assert_eq!(
            stored.manifest.extra[LAND_ESCALATED_REQUEST], stored.manifest.extra["land_id"],
            "the stamp is keyed to the landing request"
        );
        store::update(&fx.state.pool, &stored).await.unwrap();
        for _ in 0..3 {
            fx.tick(JOB, &gate).await;
        }

        let tickets: Vec<String> =
            sqlx::query_scalar("SELECT task_key FROM task_claims WHERE task_key LIKE 'conflict:%'")
                .fetch_all(&fx.state.pool)
                .await
                .unwrap();
        assert_eq!(
            tickets.len(),
            1,
            "a conflict ticket was opened: {tickets:?}"
        );
        // No launch is stored for the root, so no tree resolver can start: the owner is asked.
        let questions = fx.open_questions(JOB, &root).await;
        assert_eq!(questions.len(), 1, "the owner is asked once: {questions:?}");
        assert!(
            questions[0].to_lowercase().contains("resolver"),
            "{:?}",
            questions[0]
        );
        let settled: Vec<Option<String>> =
            sqlx::query_scalar("SELECT settled_reason FROM vcs_requests")
                .fetch_all(&fx.state.pool)
                .await
                .unwrap();
        assert_eq!(
            settled,
            [Some("tree-merge".to_owned())],
            "the request is claimed so a late resolver never spends on it"
        );
        assert_eq!(fx.requests().await, 1, "no further landing was queued");
        let parked = fx.job(JOB).await;
        assert!(!parked.manifest.extra.contains_key("land_id"));
        assert_eq!(parked.state, "open");
    }

    #[tokio::test]
    async fn a_grace_stamped_for_another_landing_request_starts_again() {
        const JOB: &str = "drv-land-stale-grace";
        let fx = Fixture::new().await;
        landable_job(&fx, JOB).await;
        let gate = FakeGate::answering(vec![]);
        let root = root_node_of(JOB);
        fx.tick(JOB, &gate).await;
        end_the_landing(&fx, JOB, "escalated", "the landing conflicts").await;
        fx.tick(JOB, &gate).await;
        fx.tick(JOB, &gate).await;

        // An overdue stamp left by an earlier landing request must not burn this one's grace.
        let mut stored = fx.job(JOB).await;
        let land_id = stored.manifest.extra["land_id"].as_i64().unwrap();
        let aged = (chrono::Utc::now() - chrono::Duration::minutes(16)).to_rfc3339();
        stored
            .manifest
            .extra
            .insert(LAND_ESCALATED_SINCE.to_owned(), json!(aged));
        stored
            .manifest
            .extra
            .insert(LAND_ESCALATED_REQUEST.to_owned(), json!(land_id + 1000));
        store::update(&fx.state.pool, &stored).await.unwrap();
        for _ in 0..3 {
            fx.tick(JOB, &gate).await;
        }

        assert!(fx.open_questions(JOB, &root).await.is_empty());
        let waiting = fx.job(JOB).await;
        assert!(waiting.manifest.extra.contains_key("land_id"));
        assert_eq!(
            waiting.manifest.extra[LAND_ESCALATED_REQUEST],
            json!(land_id)
        );
        assert_ne!(waiting.manifest.extra[LAND_ESCALATED_SINCE], json!(aged));
    }

    // ---- restart, connections, gates -------------------------------------------------------------

    #[tokio::test]
    async fn a_tick_on_a_restarted_daemon_resumes_from_the_stored_request_ids() {
        const MERGING: &str = "drv-resume-merge";
        const LANDING: &str = "drv-resume-land";
        let fx = Fixture::new().await;
        let pool = &fx.state.pool;
        let resolved = fx.resolved();
        let gate = FakeGate::answering(vec![]);

        // The daemon that ran before queued a merge and went down before it saw the outcome.
        fx.seed_job(MERGING, vec![code_branch("api", "green", None)], None)
            .await;
        let mut stale = fx.job(MERGING).await;
        submit_merge(pool, &resolved, &mut stale, "api", Origin::Daemon)
            .await
            .unwrap();
        fx.drain().await;
        assert_eq!(fx.requests().await, 1);

        fx.tick(MERGING, &gate).await;

        let merged = fx.branch(MERGING, "api").await;
        assert_eq!(merged.state, "merged", "the stored request id is settled");
        assert_eq!(
            merged.extra["merge_sha"],
            json!(sha_of(&fx.repo, "feat/tree"))
        );
        assert_eq!(fx.requests().await, 1, "no second merge was queued");

        // And one admitted a landing and went down before it saw that outcome.
        assert!(git_in(&fx.repo, &["checkout", "-q", "master"]));
        let feature = sha_of(&fx.repo, "feat/tree");
        fx.seed_job(
            LANDING,
            vec![merged_branch("api", None)],
            Some("integration"),
        )
        .await;
        fx.root_done(LANDING).await;
        let mut stale = fx.job(LANDING).await;
        land_job(
            pool,
            &resolved,
            &mut stale,
            Instant::now() + OPERATION_TIMEOUT,
            Origin::Daemon,
        )
        .await
        .unwrap();
        fx.drain().await;
        assert_eq!(fx.requests().await, 2);

        fx.tick(LANDING, &gate).await;

        assert_eq!(
            fx.job(LANDING).await.state,
            "finished",
            "the stored land id is settled"
        );
        assert_squash_landing(&fx.repo, "master", &feature);
        assert_eq!(fx.requests().await, 2, "no second landing was queued");
    }

    #[tokio::test]
    async fn the_tick_holds_no_connection_while_calling_the_queue() {
        const JOB: &str = "drv-pool";
        let fx = Fixture::new().await;
        // The pool has one connection, so a queue call that needs one while the tick holds it never
        // returns; the timeout turns that into a failure.
        fx.seed_job(
            JOB,
            vec![code_branch("api", "green", None)],
            Some("integration"),
        )
        .await;
        fx.root_done(JOB).await;
        let gate = FakeGate::answering(vec![]);
        let limit = Duration::from_secs(20);
        // A dropped connection goes back to the pool on a spawned task, so `num_idle` read right
        // after the tick is racy: poll for up to a second.
        let idle = || async {
            let deadline = std::time::Instant::now() + Duration::from_secs(60);
            while std::time::Instant::now() < deadline {
                if fx.state.pool.size() as usize == fx.state.pool.num_idle() {
                    return true;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            false
        };

        fx.tick_within(JOB, &gate, limit).await; // submit the merge
        assert!(idle().await, "the tick released its connection");
        assert_eq!(fx.requests().await, 1);
        fx.drain().await;
        fx.tick_within(JOB, &gate, limit).await; // settle the merge
        fx.tick_within(JOB, &gate, limit).await; // admit the landing
        assert!(idle().await, "the tick released its connection");

        assert_eq!(fx.branch(JOB, "api").await.state, "merged");
        let landing = fx.job(JOB).await;
        assert!(
            landing
                .manifest
                .extra
                .get("land_id")
                .and_then(Value::as_i64)
                .is_some()
        );
        assert_eq!(fx.requests().await, 2);
    }

    #[tokio::test]
    async fn a_tick_does_not_wait_for_a_gate_in_progress() {
        const JOB: &str = "drv-slow-gate";
        let fx = Fixture::new().await;
        fx.seed_job(
            JOB,
            vec![code_branch("api", "building", Some("api-node"))],
            None,
        )
        .await;
        fx.add_node(JOB, "api-node", "orchestrator").await;
        fx.run_ended("api-node", Some("done")).await;
        let (gate, release) = FakeGate::held(GateVerdict::Green);
        // Hang guard only: the gate is held and never released, so a tick that waited for it would
        // never return at any budget; a tight one only fails a loaded machine (git setup is slow
        // under load).
        let short = Duration::from_secs(60);

        // The gate cannot finish, yet the tick returns.
        fx.tick_within(JOB, &gate, short).await;
        wait_calls(&gate, 1).await;
        fx.tick_within(JOB, &gate, short).await;

        tokio::time::sleep(Duration::from_millis(100)).await;
        assert_eq!(
            gate.calls().len(),
            1,
            "a gate in progress is not started a second time"
        );
        assert_eq!(fx.branch(JOB, "api").await.state, "building");
        assert_eq!(fx.requests().await, 0);

        release.notify_one();

        fx.wait_branch_state(JOB, "api", "green").await;
        assert_eq!(gate.calls().len(), 1);
        assert_eq!(fx.branch(JOB, "api").await.gates.len(), 1);
    }

    #[tokio::test]
    async fn a_gating_branch_without_a_gate_in_flight_gets_its_gate_started() {
        const JOB: &str = "drv-gating-restart";
        let fx = Fixture::new().await;
        fx.seed_job(
            JOB,
            vec![code_branch("api", "gating", Some("api-node"))],
            None,
        )
        .await;
        fx.add_node(JOB, "api-node", "orchestrator").await;
        fx.run_ended("api-node", Some("done")).await;
        let gate = FakeGate::answering(vec![GateVerdict::Green]);

        fx.tick(JOB, &gate).await;

        wait_calls(&gate, 1).await;
        assert_eq!(gate.calls(), vec![(JOB.to_owned(), "api".to_owned())]);
        fx.wait_branch_state(JOB, "api", "green").await;
    }

    #[tokio::test]
    async fn a_gating_branch_with_a_gate_in_flight_is_left_alone() {
        const JOB: &str = "drv-gating-inflight";
        let fx = Fixture::new().await;
        fx.seed_job(
            JOB,
            vec![code_branch("api", "gating", Some("api-node"))],
            None,
        )
        .await;
        fx.add_node(JOB, "api-node", "orchestrator").await;
        fx.run_ended("api-node", Some("done")).await;
        let (gate, release) = FakeGate::held(GateVerdict::Green);
        let short = Duration::from_secs(2);

        fx.tick_within(JOB, &gate, short).await;
        wait_calls(&gate, 1).await;
        fx.tick_within(JOB, &gate, short).await;

        tokio::time::sleep(Duration::from_millis(100)).await;
        assert_eq!(gate.calls().len(), 1, "a gate in flight is not restarted");
        assert_eq!(fx.branch(JOB, "api").await.state, "gating");

        release.notify_one();
        fx.wait_branch_state(JOB, "api", "green").await;
        assert_eq!(gate.calls().len(), 1);
    }

    /// `api` (parent, its run done) with the given children as `(name, state)`.
    async fn parent_with_children(fx: &Fixture, job: &str, kids: &[(&str, &str)]) {
        let mut branches = vec![code_branch("api", "building", Some("api-node"))];
        for (name, state) in kids {
            let mut kid = code_branch(name, state, Some(&format!("{name}-node")));
            kid.parent = Some("api".to_owned());
            branches.push(kid);
        }
        fx.seed_job(job, branches, None).await;
        fx.add_node(job, "api-node", "orchestrator").await;
        fx.run_ended("api-node", Some("done")).await;
        for (name, _) in kids {
            let node = format!("{name}-node");
            fx.add_node(job, &node, "leaf").await;
            fx.run_live(&node).await;
        }
    }

    #[tokio::test]
    async fn a_parent_is_not_gated_while_a_child_is_building() {
        const JOB: &str = "drv-parent-waits";
        let fx = Fixture::new().await;
        parent_with_children(&fx, JOB, &[("api-x", "building")]).await;
        let gate = FakeGate::answering(vec![GateVerdict::Green]);

        fx.tick(JOB, &gate).await;

        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(gate.calls().iter().all(|(_, branch)| branch != "api"));
        assert_eq!(fx.branch(JOB, "api").await.state, "building");
    }

    #[tokio::test]
    async fn a_parent_is_gated_once_its_children_merged() {
        const JOB: &str = "drv-parent-gated";
        let fx = Fixture::new().await;
        parent_with_children(&fx, JOB, &[("api-x", "merged")]).await;
        let gate = FakeGate::answering(vec![GateVerdict::Green]);

        fx.tick(JOB, &gate).await;

        wait_calls(&gate, 1).await;
        assert_eq!(gate.calls(), vec![(JOB.to_owned(), "api".to_owned())]);
    }

    #[tokio::test]
    async fn a_parent_whose_children_were_all_dropped_is_dropped_as_changed_nothing() {
        const JOB: &str = "drv-parent-all-dropped";
        let fx = Fixture::new().await;
        parent_with_children(&fx, JOB, &[("api-x", "dropped"), ("api-y", "dropped")]).await;
        let gate = FakeGate::answering(vec![GateVerdict::Green]);

        fx.tick(JOB, &gate).await;

        let parent = fx.branch(JOB, "api").await;
        assert_eq!(parent.state, "dropped");
        assert!(
            parent.extra["drop_reason"]
                .as_str()
                .unwrap()
                .contains("changed nothing")
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(gate.calls().is_empty(), "an empty parent is not gated");
        assert_eq!(fx.requests().await, 0, "an empty parent is not merged");
    }

    #[tokio::test]
    async fn a_parked_child_keeps_the_parent_waiting_and_the_job_unlanded() {
        const JOB: &str = "drv-parent-parked-child";
        let fx = Fixture::new().await;
        parent_with_children(&fx, JOB, &[("api-x", "parked"), ("api-y", "merged")]).await;
        let gate = FakeGate::answering(vec![GateVerdict::Green]);

        fx.tick(JOB, &gate).await;

        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(gate.calls().iter().all(|(_, branch)| branch != "api"));
        assert_eq!(fx.branch(JOB, "api").await.state, "building");
        fx.assert_not_landing(JOB).await;
    }

    /// The queue publishes a child's merge onto the parent's branch, which a worktree holds open:
    /// the publish fast-forwards that worktree, so the parent's files hold the child's work and the
    /// parent's own gate then reads it.
    #[tokio::test]
    async fn a_merged_childs_files_reach_its_parents_worktree() {
        const JOB: &str = "drv-parent-worktree";
        let fx = Fixture::new().await;
        let holder = space_free_tempdir("nucleos-driver-parent-wt-");
        let parent_tree = holder.path().join("api");
        assert!(git_in(
            &fx.repo,
            &[
                "worktree",
                "add",
                "-q",
                &parent_tree.to_string_lossy(),
                "tree/api"
            ]
        ));
        // The child branch stands one commit above the parent's tip, in a file of its own.
        assert!(git_in(&fx.repo, &["branch", "tree/api-x", "tree/api"]));
        let child_tree = holder.path().join("api-x");
        assert!(git_in(
            &fx.repo,
            &[
                "worktree",
                "add",
                "-q",
                &child_tree.to_string_lossy(),
                "tree/api-x"
            ]
        ));
        commit_file(&child_tree, "api-x.txt", "from the child\n", "child");
        let child_tip = sha_of(&fx.repo, "tree/api-x");
        let feature_before = sha_of(&fx.repo, "feat/tree");

        let mut parent = code_branch("api", "building", Some("api-node"));
        parent.worktree = Some(parent_tree.to_string_lossy().into_owned());
        let mut child = code_branch("api-x", "green", Some("api-x-node"));
        child.parent = Some("api".to_owned());
        fx.seed_job(JOB, vec![parent, child], None).await;
        fx.add_node(JOB, "api-node", "orchestrator").await;
        fx.run_live("api-node").await;
        fx.add_node(JOB, "api-x-node", "leaf").await;
        fx.run_ended("api-x-node", Some("done")).await;
        let gate = FakeGate::answering(vec![]);
        assert!(!parent_tree.join("api-x.txt").exists());

        fx.tick(JOB, &gate).await;
        fx.drain().await;
        fx.tick(JOB, &gate).await;
        fx.tick(JOB, &gate).await;

        let merged = fx.branch(JOB, "api-x").await;
        assert_eq!(merged.state, "merged");
        let sha = merged.extra["merge_sha"].as_str().expect("the merge sha");
        assert_eq!(
            sha,
            sha_of(&fx.repo, "tree/api"),
            "the parent's branch moved"
        );
        assert_eq!(sha_of(&fx.repo, &format!("{sha}^2")), child_tip);
        assert_eq!(
            sha_of(&fx.repo, "feat/tree"),
            feature_before,
            "a child does not merge into the feature branch"
        );
        assert_eq!(
            sha_of(&parent_tree, "HEAD"),
            sha,
            "the worktree's HEAD followed the ref"
        );
        assert_eq!(
            std::fs::read_to_string(parent_tree.join("api-x.txt")).unwrap(),
            "from the child\n"
        );
        assert!(
            Command::new("git")
                .arg("-C")
                .arg(&parent_tree)
                .args(["status", "--porcelain"])
                .output()
                .unwrap()
                .stdout
                .is_empty(),
            "the parent's worktree is clean after the publish"
        );
    }

    #[tokio::test]
    async fn a_root_branch_with_no_diff_is_dropped() {
        const EMPTY: &str = "drv-root-empty";
        const FULL: &str = "drv-root-full";
        let fx = Fixture::new().await;
        let mut empty = code_branch("root", "building", Some("empty-node"));
        empty.git_branch = Some("tree/root-empty".to_owned());
        let mut full = code_branch("root", "building", Some("full-node"));
        full.git_branch = Some("tree/root-full".to_owned());
        fx.seed_job(EMPTY, vec![empty], None).await;
        fx.seed_job(FULL, vec![full], None).await;
        for (job, node) in [(EMPTY, "empty-node"), (FULL, "full-node")] {
            fx.add_node(job, node, "orchestrator").await;
            fx.run_ended(node, Some("done")).await;
        }
        let gate = FakeGate::answering(vec![GateVerdict::Green]);

        fx.tick(EMPTY, &gate).await;

        assert_eq!(fx.branch(EMPTY, "root").await.state, "dropped");
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(gate.calls().is_empty(), "an empty branch is not gated");
        assert_eq!(fx.requests().await, 0, "an empty branch is not merged");

        // A root branch that did change something is gated like any other.
        fx.tick(FULL, &gate).await;
        wait_calls(&gate, 1).await;
        assert_eq!(gate.calls(), vec![(FULL.to_owned(), "root".to_owned())]);
        fx.wait_branch_state(FULL, "root", "green").await;
        assert_ne!(fx.branch(FULL, "root").await.state, "dropped");
    }

    // ---- a work branch that changed nothing ------------------------------------------------------

    /// Asserts `name` ended parked with its `no_change` record, nothing queued, and one open question
    /// for `node` that names the missing change.
    async fn assert_no_change(fx: &Fixture, job: &str, name: &str, node: &str) {
        let branch = fx.branch(job, name).await;
        assert_eq!(
            branch.state, "parked",
            "a branch that changed nothing waits on the owner"
        );
        assert_ne!(branch.state, "merged");
        let record = branch
            .extra
            .get(NO_CHANGE_KEY)
            .expect("the branch carries its no_change record");
        assert!(
            record["reason"]
                .as_str()
                .is_some_and(|reason| !reason.is_empty()),
            "{record}"
        );
        assert!(
            !branch.extra.contains_key("merge_sha"),
            "nothing was merged"
        );
        assert_eq!(fx.requests().await, 0, "no merge was queued");
        let questions = fx.open_questions(job, node).await;
        assert_eq!(questions.len(), 1, "{questions:?}");
        assert!(questions[0].contains("no change"), "{}", questions[0]);
    }

    /// A work leaf whose branch has no commit over the feature branch is never gated, never merged,
    /// and the owner is asked about it.
    #[tokio::test]
    async fn a_work_leaf_with_no_commit_is_parked_as_no_change_instead_of_gated() {
        const JOB: &str = "drv-no-change-leaf";
        const NODE: &str = "ambient-node";
        let fx = Fixture::new().await;
        assert!(git_in(&fx.repo, &["branch", "tree/ambient", "feat/tree"]));
        fx.seed_job(
            JOB,
            vec![code_branch("ambient", "building", Some(NODE))],
            None,
        )
        .await;
        fx.add_node(JOB, NODE, "leaf").await;
        fx.run_ended(NODE, Some("done")).await;
        let gate = FakeGate::answering(vec![GateVerdict::NothingRan]);

        fx.tick(JOB, &gate).await;

        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(gate.calls().is_empty(), "an empty branch is not gated");
        assert_no_change(&fx, JOB, "ambient", NODE).await;

        // A second pass asks nothing more and still merges nothing.
        fx.tick(JOB, &gate).await;
        assert_eq!(fx.open_questions(JOB, NODE).await.len(), 1);
        assert_eq!(fx.requests().await, 0);
    }

    /// A green, unmeasured gate over an empty diff is not read as green for merging.
    #[tokio::test]
    async fn a_green_unmeasured_branch_with_an_empty_diff_is_not_merged() {
        const JOB: &str = "drv-no-change-green";
        const NODE: &str = "ambient-node";
        let fx = Fixture::new().await;
        assert!(git_in(&fx.repo, &["branch", "tree/ambient", "feat/tree"]));
        let mut branch = code_branch("ambient", "green", Some(NODE));
        branch.gates.push(json!({
            "at": STAMP, "verdict": "green", "exit": 0, "unmeasured": true,
            "reason": "no test unit agrees with the branch's diff, so nothing ran",
        }));
        fx.seed_job(JOB, vec![branch], None).await;
        fx.add_node(JOB, NODE, "leaf").await;
        fx.run_ended(NODE, Some("done")).await;
        let gate = FakeGate::answering(vec![]);

        fx.tick(JOB, &gate).await;

        assert_no_change(&fx, JOB, "ambient", NODE).await;
    }

    /// Commits whose changes cancel out are an empty diff too: there is nothing to merge.
    #[tokio::test]
    async fn a_branch_whose_commits_cancel_out_is_no_change() {
        const JOB: &str = "drv-no-change-reverted";
        const NODE: &str = "ambient-node";
        let fx = Fixture::new().await;
        assert!(git_in(&fx.repo, &["checkout", "-q", "-b", "tree/ambient"]));
        commit_file(&fx.repo, "ambient.txt", "added\n", "add");
        assert!(git_in(&fx.repo, &["rm", "-q", "ambient.txt"]));
        assert!(git_in(&fx.repo, &["commit", "-q", "-m", "revert"]));
        assert!(git_in(&fx.repo, &["checkout", "-q", "feat/tree"]));
        fx.seed_job(JOB, vec![code_branch("ambient", "green", Some(NODE))], None)
            .await;
        fx.add_node(JOB, NODE, "leaf").await;
        fx.run_ended(NODE, Some("done")).await;
        let gate = FakeGate::answering(vec![]);

        fx.tick(JOB, &gate).await;

        assert_no_change(&fx, JOB, "ambient", NODE).await;
    }

    /// End to end: the only work leaf changed nothing and the root changed nothing.
    /// The job must not finish as if it had succeeded; it stays open on the owner's question.
    #[tokio::test]
    async fn a_tree_whose_only_leaf_changed_nothing_does_not_finish() {
        const JOB: &str = "drv-no-change-tree";
        const NODE: &str = "ambient-node";
        let fx = Fixture::new().await;
        assert!(git_in(&fx.repo, &["branch", "tree/ambient", "feat/tree"]));
        let mut root = code_branch("root", "building", Some(&root_node_of(JOB)));
        root.git_branch = Some("tree/root-empty".to_owned());
        fx.seed_job(
            JOB,
            vec![code_branch("ambient", "building", Some(NODE)), root],
            None,
        )
        .await;
        fx.add_node(JOB, NODE, "leaf").await;
        fx.run_ended(NODE, Some("done")).await;
        fx.root_done(JOB).await;
        let gate = FakeGate::answering(vec![GateVerdict::NothingRan]);

        fx.tick(JOB, &gate).await;
        fx.tick(JOB, &gate).await;

        assert_no_change(&fx, JOB, "ambient", NODE).await;
        let job = fx.job(JOB).await;
        assert_ne!(
            job.state, "finished",
            "a tree that changed nothing is not a success"
        );
        assert!(
            !job.manifest.extra.contains_key("landing"),
            "{:?}",
            job.manifest.extra
        );
        assert!(fx.open_jobs().await.contains(&JOB.to_owned()));
    }

    /// A branch with real commits is gated then merged, and carries no record.
    #[tokio::test]
    async fn a_branch_with_commits_is_gated_and_merged_as_before() {
        const JOB: &str = "drv-change-kept";
        const NODE: &str = "api-node";
        let fx = Fixture::new().await;
        gated_job(&fx, JOB, NODE).await;
        let gate = FakeGate::answering(vec![GateVerdict::NothingRan]);

        fx.tick(JOB, &gate).await;
        wait_calls(&gate, 1).await;
        fx.wait_branch_state(JOB, "api", "green").await;
        fx.tick(JOB, &gate).await;

        assert_eq!(fx.requests().await, 1, "the branch goes on to its merge");
        assert!(
            !fx.branch(JOB, "api")
                .await
                .extra
                .contains_key(NO_CHANGE_KEY)
        );
        assert!(fx.open_questions(JOB, NODE).await.is_empty());
    }

    // ---- a report that is not `done` ---------------------------------------------------------------

    /// A job with one branch `api` at work behind `api-node`, whose run ended with `outcome`.
    async fn job_whose_branch_reported(fx: &Fixture, job: &str, outcome: &str) {
        stopped_job(fx, job, outcome).await;
        // The one rescue is already spent, so the branch parks.
        fx.save_launch_keyed("api-node", "rescue-0").await;
    }

    /// `job_whose_branch_reported` with its rescue still unspent.
    async fn stopped_job(fx: &Fixture, job: &str, outcome: &str) {
        fx.seed_job(
            job,
            vec![code_branch("api", "building", Some("api-node"))],
            None,
        )
        .await;
        fx.add_node(job, "api-node", "orchestrator").await;
        fx.save_launch("api-node").await;
        fx.run_ended("api-node", Some(outcome)).await;
    }

    #[tokio::test]
    async fn a_blocked_branch_gets_one_rescue_run_before_the_owner_is_asked() {
        const JOB: &str = "drv-rescue-blocked";
        let fx = Fixture::new().await;
        stopped_job(&fx, JOB, "blocked").await;
        let gate = FakeGate::answering(vec![]);

        fx.tick(JOB, &gate).await;

        assert_eq!(fx.launches("api-node", "rescue-").await, 1);
        assert!(fx.open_questions(JOB, "api-node").await.is_empty());
        assert_eq!(fx.branch(JOB, "api").await.state, "building");
        assert!(fx.branch(JOB, "api").await.rescue.is_some());
        let prompt = fx.prompt_of(fx.current_run("api-node").await).await;
        assert!(prompt.contains("ended blocked"), "{prompt:?}");
        assert!(prompt.contains("# handoff"), "the last handoff: {prompt:?}");

        // The rescue run is still live: nothing more happens.
        sqlx::query("UPDATE runs SET status = 'running' WHERE id = ?")
            .bind(fx.current_run("api-node").await)
            .execute(&fx.state.pool)
            .await
            .unwrap();
        fx.tick(JOB, &gate).await;
        assert_eq!(fx.launches("api-node", "rescue-").await, 1);

        // It ends failed too: the owner is asked, once, and no second rescue starts.
        fx.relaunched_run_reports("api-node", "failed").await;
        for _ in 0..3 {
            fx.tick(JOB, &gate).await;
        }
        assert_eq!(fx.launches("api-node", "rescue-").await, 1);
        assert_eq!(fx.open_questions(JOB, "api-node").await.len(), 1);
        assert_eq!(fx.branch(JOB, "api").await.state, "parked");
    }

    #[tokio::test]
    async fn an_owner_answer_gives_the_rescue_a_fresh_allowance() {
        const JOB: &str = "drv-rescue-fresh";
        let fx = Fixture::new().await;
        stopped_job(&fx, JOB, "failed").await;
        let gate = FakeGate::answering(vec![]);
        fx.tick(JOB, &gate).await;
        fx.relaunched_run_reports("api-node", "failed").await;
        fx.tick(JOB, &gate).await;
        let decision: String = sqlx::query_scalar("SELECT id FROM decisions WHERE node_id = ?")
            .bind("api-node")
            .fetch_one(&fx.state.pool)
            .await
            .unwrap();
        open::answer_and_relaunch(&fx.state, &decision, "try again", "shell")
            .await
            .unwrap();
        fx.relaunched_run_reports("api-node", "blocked").await;

        fx.tick(JOB, &gate).await;

        assert_eq!(fx.launches("api-node", "rescue-").await, 2);
        assert!(fx.open_questions(JOB, "api-node").await.is_empty());
    }

    /// The landing of `job` ends red on the final verify, with `FAIL core: tests::boom` as the
    /// failing output, and the driver settles it.
    async fn red_final_verify(fx: &Fixture, job: &str, gate: &FakeGate) {
        end_the_landing(
            fx,
            job,
            "failed",
            "the merge does not pass this project's gate, so nothing was published.",
        )
        .await;
        let id = fx.job(job).await.manifest.extra["land_id"]
            .as_i64()
            .unwrap();
        sqlx::query("UPDATE vcs_requests SET output_tail = ? WHERE id = ?")
            .bind("FAIL core: tests::boom")
            .bind(id)
            .execute(&fx.state.pool)
            .await
            .unwrap();
        // Settles the landing (the fix is asked for), then starts the fix run.
        fx.tick(job, gate).await;
        fx.tick(job, gate).await;
    }

    #[tokio::test]
    async fn a_red_final_verify_starts_a_fix_run_of_the_integrated_tip_instead_of_asking() {
        const JOB: &str = "drv-land-red";
        let fx = Fixture::new().await;
        landable_job(&fx, JOB).await;
        let gate = FakeGate::answering(vec![]);
        let root = root_node_of(JOB);
        fx.save_launch(&root).await;

        fx.tick(JOB, &gate).await;
        red_final_verify(&fx, JOB, &gate).await;

        assert_eq!(fx.launches(&root, "finalfix-").await, 1);
        let prompt = fx.prompt_of(fx.current_run(&root).await).await;
        assert!(prompt.contains("tests::boom"), "{prompt}");
        assert!(prompt.contains("integrated tip"), "{prompt}");
        assert_eq!(
            land_attempts(&fx, JOB).await,
            None,
            "a red is not a counted landing"
        );
        assert!(fx.open_questions(JOB, &root).await.is_empty());
        assert_eq!(fx.requests().await, 1, "the landing waits for the fix run");

        // The fix run ends: the landing goes again and the final verify measures the new tip.
        fx.relaunched_run_reports_done(&root).await;
        fx.tick(JOB, &gate).await;
        assert_eq!(fx.requests().await, 2);
    }

    #[tokio::test]
    async fn a_final_verify_that_stays_red_asks_only_after_the_ladder_with_the_failing_tests() {
        const JOB: &str = "drv-land-red-cap";
        let fx = Fixture::new().await;
        landable_job(&fx, JOB).await;
        let gate = FakeGate::answering(vec![]);
        let root = root_node_of(JOB);
        fx.save_launch(&root).await;
        fx.tick(JOB, &gate).await;
        red_final_verify(&fx, JOB, &gate).await;

        // The retries of the ladder, then its one rescue run.
        for _ in 1..FIX_CAP {
            fx.relaunched_run_reports_done(&root).await;
            fx.tick(JOB, &gate).await;
            red_final_verify(&fx, JOB, &gate).await;
        }
        assert_eq!(fx.launches(&root, "finalfix-").await, FIX_CAP);
        assert_eq!(fx.launches(&root, "rescue-").await, 0);
        assert!(fx.open_questions(JOB, &root).await.is_empty());
        fx.relaunched_run_reports_done(&root).await;
        fx.tick(JOB, &gate).await;
        red_final_verify(&fx, JOB, &gate).await;
        assert_eq!(fx.launches(&root, "rescue-").await, 1);
        assert!(fx.open_questions(JOB, &root).await.is_empty());

        // The rescue run is red too: now the owner is asked, with the failing tests.
        fx.relaunched_run_reports_done(&root).await;
        fx.tick(JOB, &gate).await;
        red_final_verify(&fx, JOB, &gate).await;

        let questions = fx.open_questions(JOB, &root).await;
        assert_eq!(questions.len(), 1, "{questions:?}");
        assert!(questions[0].contains("tests::boom"), "{:?}", questions[0]);
        assert_eq!(land_attempts(&fx, JOB).await, Some(LAND_ATTEMPTS));
        let requests = fx.requests().await;
        fx.tick(JOB, &gate).await;
        assert_eq!(
            fx.requests().await,
            requests,
            "the same tip is not landed again"
        );
    }

    #[tokio::test]
    async fn a_land_that_errored_stays_a_counted_attempt() {
        const JOB: &str = "drv-land-errored";
        let fx = Fixture::new().await;
        landable_job(&fx, JOB).await;
        let gate = FakeGate::answering(vec![]);

        fx.tick(JOB, &gate).await;
        end_the_landing(
            &fx,
            JOB,
            "failed",
            "the merge could not be measured, so nothing was published: timeout",
        )
        .await;
        fx.tick(JOB, &gate).await;

        assert_eq!(land_attempts(&fx, JOB).await, Some(1));
        assert!(fx.open_questions(JOB, &root_node_of(JOB)).await.is_empty());
    }

    #[tokio::test]
    async fn a_branch_reporting_blocked_parks_and_asks_the_owner() {
        const JOB: &str = "drv-blocked";
        let fx = Fixture::new().await;
        job_whose_branch_reported(&fx, JOB, "blocked").await;
        let gate = FakeGate::answering(vec![]);

        fx.tick(JOB, &gate).await;

        let asked = fx.open_questions(JOB, "api-node").await;
        assert_eq!(asked.len(), 1, "the owner is asked once: {asked:?}");
        assert!(
            asked[0].to_lowercase().contains("blocked"),
            "{:?}",
            asked[0]
        );
        assert_eq!(fx.branch(JOB, "api").await.state, "parked");
        assert!(gate.calls().is_empty(), "a blocked branch is not gated");
    }

    #[tokio::test]
    async fn a_branch_reporting_failed_parks_and_asks_the_owner() {
        const JOB: &str = "drv-failed";
        let fx = Fixture::new().await;
        job_whose_branch_reported(&fx, JOB, "failed").await;
        let gate = FakeGate::answering(vec![]);

        fx.tick(JOB, &gate).await;

        let asked = fx.open_questions(JOB, "api-node").await;
        assert_eq!(asked.len(), 1, "the owner is asked once: {asked:?}");
        assert!(asked[0].to_lowercase().contains("failed"), "{:?}", asked[0]);
        assert_eq!(fx.branch(JOB, "api").await.state, "parked");
        assert!(gate.calls().is_empty(), "a failed branch is not gated");
    }

    #[tokio::test]
    async fn a_blocked_branch_parks_once_across_ticks() {
        const JOB: &str = "drv-blocked-once";
        let fx = Fixture::new().await;
        job_whose_branch_reported(&fx, JOB, "blocked").await;
        let gate = FakeGate::answering(vec![]);

        for _ in 0..3 {
            fx.tick(JOB, &gate).await;
        }

        // The first tick must have parked it; the later ones must add nothing.
        assert_eq!(fx.branch(JOB, "api").await.state, "parked");
        assert_eq!(fx.open_questions(JOB, "api-node").await.len(), 1);
        let rows: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM decisions")
            .fetch_one(&fx.state.pool)
            .await
            .unwrap();
        assert_eq!(rows, 1, "repeated ticks asked nothing more");
    }

    /// A run that is still live has not stopped, so its
    /// report is not yet the node's last word.
    #[tokio::test]
    async fn a_blocked_branch_whose_run_is_still_live_does_not_park() {
        const JOB: &str = "drv-blocked-live";
        let fx = Fixture::new().await;
        fx.seed_job(
            JOB,
            vec![code_branch("api", "building", Some("api-node"))],
            None,
        )
        .await;
        fx.add_node(JOB, "api-node", "orchestrator").await;
        fx.run_with("api-node", "running", Some("blocked")).await;
        let gate = FakeGate::answering(vec![]);

        fx.tick(JOB, &gate).await;
        fx.tick(JOB, &gate).await;

        assert_eq!(fx.branch(JOB, "api").await.state, "building");
        assert!(fx.open_questions(JOB, "api-node").await.is_empty());
    }

    /// The job's root tops no branch, so there is nothing for `decisions::park` to park, so the
    /// root asks another way: one open decision of this job, and the job neither finished nor
    /// landing.
    #[tokio::test]
    async fn a_root_reporting_blocked_parks_and_asks_the_owner() {
        const JOB: &str = "drv-root-blocked";
        let fx = Fixture::new().await;
        fx.seed_job(JOB, vec![merged_branch("api", None)], Some("integration"))
            .await;
        fx.run_ended(&root_node_of(JOB), Some("blocked")).await;
        let gate = FakeGate::answering(vec![]);

        fx.tick(JOB, &gate).await;
        fx.tick(JOB, &gate).await;

        let asked = fx.open_questions(JOB, &root_node_of(JOB)).await;
        assert_eq!(asked.len(), 1, "the owner is asked once: {asked:?}");
        assert!(
            asked[0].to_lowercase().contains("blocked"),
            "{:?}",
            asked[0]
        );
        fx.assert_not_landing(JOB).await;
        assert_eq!(fx.job(JOB).await.state, "open", "the job is not finished");
    }

    /// A run killed by a daemon restart ends with no report: the branch must not sit in `building`
    /// for ever. The one rescue is spent, so it parks with a question about the missing report.
    #[tokio::test]
    async fn a_branch_whose_run_ended_without_a_report_parks_and_asks() {
        const JOB: &str = "drv-no-report";
        let fx = Fixture::new().await;
        fx.seed_job(
            JOB,
            vec![code_branch("api", "building", Some("api-node"))],
            None,
        )
        .await;
        fx.add_node(JOB, "api-node", "orchestrator").await;
        fx.save_launch("api-node").await;
        fx.save_launch_keyed("api-node", "rescue-0").await;
        fx.run_ended("api-node", None).await;
        let gate = FakeGate::answering(vec![]);

        fx.tick(JOB, &gate).await;

        assert_eq!(fx.branch(JOB, "api").await.state, "parked");
        let asked = fx.open_questions(JOB, "api-node").await;
        assert_eq!(asked.len(), 1, "{asked:?}");
        assert!(asked[0].contains("without a report"), "{:?}", asked[0]);
        assert!(gate.calls().is_empty());
    }

    /// Ticket #787: a top node that split ends its run while a child is still at work. That is not
    /// a run "without a report": the branch waits for the child, parked on nothing and asking
    /// nobody, even with its rescue already spent.
    #[tokio::test]
    async fn a_top_node_whose_child_is_at_work_is_not_read_as_ending_without_a_report() {
        const JOB: &str = "drv-no-report-split";
        let fx = Fixture::new().await;
        let mut kid = code_branch("api-x", "building", Some("api-x-node"));
        kid.parent = Some("api".to_owned());
        fx.seed_job(
            JOB,
            vec![code_branch("api", "building", Some("api-node")), kid],
            None,
        )
        .await;
        fx.add_node(JOB, "api-node", "orchestrator").await;
        fx.save_launch("api-node").await;
        fx.save_launch_keyed("api-node", "rescue-0").await;
        fx.run_ended("api-node", None).await;
        fx.add_node(JOB, "api-x-node", "leaf").await;
        fx.run_live("api-x-node").await;
        let gate = FakeGate::answering(vec![]);

        fx.tick(JOB, &gate).await;

        assert_eq!(fx.branch(JOB, "api").await.state, "building");
        assert!(fx.open_questions(JOB, "api-node").await.is_empty());
        assert!(gate.calls().is_empty());
    }

    /// No misfire: a live run with no report yet, and a node closed `done` with no report row, are
    /// neither parked nor asked about.
    #[tokio::test]
    async fn a_live_run_without_a_report_is_left_alone() {
        const JOB: &str = "drv-no-report-live";
        let fx = Fixture::new().await;
        fx.seed_job(
            JOB,
            vec![code_branch("api", "building", Some("api-node"))],
            None,
        )
        .await;
        fx.add_node(JOB, "api-node", "orchestrator").await;
        fx.save_launch("api-node").await;
        fx.run_live("api-node").await;
        let gate = FakeGate::answering(vec![]);

        fx.tick(JOB, &gate).await;

        assert_eq!(fx.branch(JOB, "api").await.state, "building");
        assert!(fx.open_questions(JOB, "api-node").await.is_empty());
        assert_eq!(fx.launches("api-node", "rescue-").await, 0);
    }

    /// A root which tops a branch still asks once and never starts a paid run.
    #[tokio::test]
    async fn a_blocked_root_that_tops_a_branch_parks_once_across_ticks() {
        const JOB: &str = "drv-root-branch-blocked-once";
        let fx = Fixture::new().await;
        let root = root_node_of(JOB);
        fx.seed_job(
            JOB,
            vec![code_branch("root", "building", Some(&root))],
            Some("integration"),
        )
        .await;
        fx.run_ended(&root, Some("blocked")).await;
        let gate = FakeGate::answering(vec![]);

        for _ in 0..3 {
            fx.tick(JOB, &gate).await;
        }

        assert_eq!(fx.branch(JOB, "root").await.state, "parked");
        assert_eq!(fx.open_questions(JOB, &root).await.len(), 1);
        let rows: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM decisions")
            .fetch_one(&fx.state.pool)
            .await
            .unwrap();
        assert_eq!(rows, 1, "repeated ticks asked nothing more");
        fx.assert_not_landing(JOB).await;
        assert_eq!(fx.job(JOB).await.state, "open", "the job is not finished");
        assert!(gate.calls().is_empty(), "a blocked root is not gated");
    }

    #[tokio::test]
    async fn an_answered_blocked_branch_is_not_parked_again_while_its_new_run_lives() {
        const JOB: &str = "drv-blocked-answered";
        let fx = Fixture::new().await;
        job_whose_branch_reported(&fx, JOB, "blocked").await;
        let gate = FakeGate::answering(vec![]);
        fx.tick(JOB, &gate).await;
        let asked = fx.open_questions(JOB, "api-node").await;
        assert_eq!(asked.len(), 1, "the branch parked on the first tick");
        let decision: String = sqlx::query_scalar("SELECT id FROM decisions WHERE node_id = ?")
            .bind("api-node")
            .fetch_one(&fx.state.pool)
            .await
            .unwrap();

        let answered = open::answer_and_relaunch(&fx.state, &decision, "go ahead", "shell")
            .await
            .unwrap();
        let new_run = answered.relaunched.expect("the answer relaunched the node");
        // The new run is live: it has not reported, and the old `blocked` belongs to the old run.
        sqlx::query("UPDATE runs SET status = 'running' WHERE id = ?")
            .bind(new_run)
            .execute(&fx.state.pool)
            .await
            .unwrap();
        fx.tick(JOB, &gate).await;
        fx.tick(JOB, &gate).await;

        assert_eq!(fx.branch(JOB, "api").await.state, "building");
        assert!(fx.open_questions(JOB, "api-node").await.is_empty());
        let rows: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM decisions")
            .fetch_one(&fx.state.pool)
            .await
            .unwrap();
        assert_eq!(rows, 1, "the old report asked nothing a second time");
    }

    /// The exec gate refusing the root's rescue is a wait, not a question: nothing is spent, and
    /// the next sweep after the pause tries again.
    #[tokio::test]
    async fn a_root_rescue_the_exec_cap_refuses_waits_instead_of_asking() {
        const JOB: &str = "drv-root-rescue-capped";
        let fx = Fixture::new().await;
        fx.seed_job(JOB, vec![merged_branch("api", None)], Some("integration"))
            .await;
        let root = root_node_of(JOB);
        fx.save_launch(&root).await;
        fx.run_ended(&root, Some("failed")).await;
        crate::execution::runs::limit_brake::record_pause(
            &fx.state.pool,
            Utc::now() + chrono::Duration::minutes(30),
        )
        .await
        .unwrap();
        let gate = FakeGate::answering(vec![]);

        fx.tick(JOB, &gate).await;
        fx.tick(JOB, &gate).await;

        assert_eq!(fx.launches(&root, "rescue-").await, 0, "nothing spent");
        assert!(fx.open_questions(JOB, &root).await.is_empty());
        fx.assert_not_landing(JOB).await;
    }

    /// The root gets the project's rescue runs (two by default) before the owner is asked.
    #[tokio::test]
    async fn a_blocked_root_gets_its_rescue_runs_before_the_owner_is_asked() {
        const JOB: &str = "drv-root-rescue";
        let fx = Fixture::new().await;
        fx.seed_job(JOB, vec![merged_branch("api", None)], Some("integration"))
            .await;
        let root = root_node_of(JOB);
        fx.save_launch(&root).await;
        fx.run_ended(&root, Some("blocked")).await;
        let gate = FakeGate::answering(vec![]);

        fx.tick(JOB, &gate).await;

        assert_eq!(fx.launches(&root, "rescue-").await, 1);
        assert!(fx.open_questions(JOB, &root).await.is_empty());
        let prompt = fx.prompt_of(fx.current_run(&root).await).await;
        assert!(prompt.contains("ended blocked"), "{prompt:?}");

        // The rescue ends failed too: the second one starts, still without a question.
        fx.relaunched_run_reports(&root, "failed").await;
        fx.tick(JOB, &gate).await;
        assert_eq!(fx.launches(&root, "rescue-").await, 2);
        assert!(fx.open_questions(JOB, &root).await.is_empty());

        // And that one too: the owner is asked, once, and no third rescue starts.
        fx.relaunched_run_reports(&root, "failed").await;
        for _ in 0..3 {
            fx.tick(JOB, &gate).await;
        }
        assert_eq!(fx.launches(&root, "rescue-").await, 2);
        assert_eq!(fx.open_questions(JOB, &root).await.len(), 1);
        fx.assert_not_landing(JOB).await;
    }

    /// The root's question is answered like a branch's: the answer starts the root again, under
    /// `decision-<id>`, and its new run is not parked again by the old report.
    #[tokio::test]
    async fn an_answered_blocked_root_is_relaunched() {
        const JOB: &str = "drv-root-answered";
        let fx = Fixture::new().await;
        fx.seed_job(JOB, vec![merged_branch("api", None)], Some("integration"))
            .await;
        let root = root_node_of(JOB);
        fx.save_launch(&root).await;
        // The root's rescues are already spent, so it asks.
        fx.save_launch_keyed(&root, "rescue-0").await;
        fx.save_launch_keyed(&root, "rescue-00").await;
        let dead = fx.run_ended(&root, Some("blocked")).await;
        let gate = FakeGate::answering(vec![]);
        fx.tick(JOB, &gate).await;
        let decision: String = sqlx::query_scalar("SELECT id FROM decisions WHERE node_id = ?")
            .bind(&root)
            .fetch_one(&fx.state.pool)
            .await
            .unwrap();

        let answered = open::answer_and_relaunch(&fx.state, &decision, "go ahead", "shell")
            .await
            .unwrap();

        let new_run = answered.relaunched.expect("the answer relaunched the root");
        assert_ne!(new_run, dead);
        assert_eq!(fx.current_run(&root).await, new_run);
        assert_eq!(fx.launches(&root, &format!("decision-{decision}")).await, 1);
        assert!(fx.open_questions(JOB, &root).await.is_empty());
    }

    /// A parked leaf branch and the stall question the root asked about it.
    async fn parked_leaf_and_stall_question(
        fx: &Fixture,
        job: &str,
        node: &str,
    ) -> (String, String) {
        fx.seed_job(
            job,
            vec![code_branch("api", "fixing", Some(node))],
            Some("integration"),
        )
        .await;
        fx.add_node(job, node, "orchestrator").await;
        fx.run_ended(node, None).await;
        fx.save_launch(node).await;
        let own = decisions::park_or_ask(&fx.state.pool, job, node, "why is it stuck?")
            .await
            .unwrap()
            .expect("the leaf parked");
        assert_eq!(fx.branch(job, "api").await.state, "parked");
        let question = format!(
            "{} for 30 minutes: nothing runs. What should it do? Blockers: branch api parked (was fixing)",
            crate::tree_job::stalled::QUESTION_PREFIX
        );
        let stall = decisions::park_or_ask(&fx.state.pool, job, &root_node_of(job), &question)
            .await
            .unwrap()
            .expect("the root asked");
        (own.id, stall.id)
    }

    /// The stall question lives on the root, but its answer is what puts the parked branches it
    /// names back to work, or the same question comes back at the next stall.
    #[tokio::test]
    async fn answering_a_stall_question_resumes_the_parked_branches() {
        const JOB: &str = "drv-stall-answer";
        const NODE: &str = "api-node";
        let fx = Fixture::new().await;
        let (own, stall) = parked_leaf_and_stall_question(&fx, JOB, NODE).await;

        let answered = open::answer_and_relaunch(&fx.state, &stall, "carry on", "shell")
            .await
            .unwrap();

        assert_eq!(answered.resumed_branches, vec!["api".to_owned()]);
        assert!(answered.relaunched.is_some(), "the leaf's node was started");
        let branch = fx.branch(JOB, "api").await;
        assert_eq!(branch.state, "fixing");
        assert!(branch.park.is_none());
        assert_eq!(fx.launches(NODE, &format!("decision-{own}")).await, 1);
        assert!(fx.open_questions(JOB, NODE).await.is_empty());
    }

    /// A drop is not an answer to resume on: the stall question names no branch to drop, so it is
    /// refused and every parked branch stays parked.
    #[tokio::test]
    async fn dropping_on_a_stall_question_resumes_nothing() {
        const JOB: &str = "drv-stall-drop";
        const NODE: &str = "api-node";
        let fx = Fixture::new().await;
        let (_own, stall) = parked_leaf_and_stall_question(&fx, JOB, NODE).await;

        let dropped = decisions::answer_dropping(&fx.state.pool, &stall, "drop it", "shell").await;

        assert!(dropped.is_err());
        let branch = fx.branch(JOB, "api").await;
        assert_eq!(branch.state, "parked");
        assert!(branch.park.is_some());
        assert_eq!(fx.launches(NODE, "decision-").await, 0);
    }

    // ---- the tree budget ---------------------------------------------------------------------------

    #[tokio::test]
    async fn a_red_gate_at_the_budget_limit_parks_instead_of_relaunching() {
        const JOB: &str = "drv-fix-budget";
        const NODE: &str = "api-node";
        let fx = Fixture::new().await;
        fx.seed_job(JOB, vec![code_branch("api", "red", Some(NODE))], None)
            .await;
        fx.add_node(JOB, NODE, "orchestrator").await;
        fx.run_ended(NODE, Some("done")).await;
        fx.save_launch(NODE).await;
        fx.exhaust_budget(JOB, NODE, 1.0, 5.0).await;
        let run_before = fx.current_run(NODE).await;
        let gate = FakeGate::answering(vec![]);

        fx.tick(JOB, &gate).await;
        fx.tick(JOB, &gate).await;

        assert_eq!(
            fx.launches(NODE, "fix-").await,
            0,
            "no paid run was started"
        );
        assert_eq!(fx.current_run(NODE).await, run_before);
        assert_eq!(fx.branch(JOB, "api").await.state, "parked");
        let asked = fx.open_questions(JOB, NODE).await;
        assert_eq!(asked.len(), 1, "the owner is told once: {asked:?}");
        assert!(asked[0].to_lowercase().contains("budget"), "{:?}", asked[0]);
    }

    #[tokio::test]
    async fn a_red_gate_with_an_unreadable_budget_neither_relaunches_nor_parks() {
        const JOB: &str = "drv-fix-budget-unreadable";
        const NODE: &str = "api-node";
        let fx = Fixture::new().await;
        fx.seed_job(JOB, vec![code_branch("api", "red", Some(NODE))], None)
            .await;
        fx.add_node(JOB, NODE, "orchestrator").await;
        fx.run_ended(NODE, Some("done")).await;
        fx.save_launch(NODE).await;
        // The budget cannot be read: no paid run, and nothing for the owner either.
        sqlx::query("DROP TABLE tree_budgets")
            .execute(&fx.state.pool)
            .await
            .unwrap();
        assert_eq!(
            budget_gate(&fx.state.pool, NODE).await,
            BudgetGate::Unreadable
        );
        let run_before = fx.current_run(NODE).await;
        let gate = FakeGate::answering(vec![]);

        fx.tick(JOB, &gate).await;
        fx.tick(JOB, &gate).await;

        assert_eq!(
            fx.launches(NODE, "fix-").await,
            0,
            "no paid run was started"
        );
        assert_eq!(fx.current_run(NODE).await, run_before);
        assert_eq!(fx.branch(JOB, "api").await.state, "red", "not parked");
        let asked = fx.open_questions(JOB, NODE).await;
        assert!(asked.is_empty(), "nothing is asked: {asked:?}");
    }

    // ---- a start refused for disk alone is retried by the driver ---------------------------

    /// A layer no real disk can hold, and the same layer measured at no cost.
    const SHORT_GB: f64 = 1e12;
    const FREED_GB: f64 = 0.0;
    const PENDING_LAYER: &str = "backend";
    const PENDING_NAME: &str = "late";

    async fn set_layer_cost(fx: &Fixture, job: &str, layer: &str, gb: f64) {
        let mut stored = fx.job(job).await;
        stored.manifest.costs_gb.insert(layer.to_owned(), json!(gb));
        store::update(&fx.state.pool, &stored).await.unwrap();
    }

    /// A job with no branch, a pending start of `PENDING_NAME` that the disk refused, and the one
    /// open decision `post_branch_start` would have opened for it. Returns the decision's id.
    async fn job_with_a_pending_start(fx: &Fixture, job: &str) -> String {
        fx.seed_job(job, Vec::new(), None).await;
        // The replay opens the root: name its base branch, and a 0 floor so only the cost refuses.
        let workflow = fx.repo.join(".nucleos").join("workflow");
        std::fs::create_dir_all(&workflow).unwrap();
        std::fs::write(
            workflow.join("speed.yaml"),
            "tree:\n  base_branch: master\n  floor_gb: 0\n",
        )
        .unwrap();
        let caller = root_node_of(job);
        let asked = decisions::ask_pending(
            &fx.state.pool,
            job,
            &caller,
            "branch late waits for disk space",
        )
        .await
        .unwrap();
        let mut stored = fx.job(job).await;
        stored
            .manifest
            .costs_gb
            .insert(PENDING_LAYER.to_owned(), json!(SHORT_GB));
        stored.manifest.extra.insert(
            "pending_starts".to_owned(),
            json!({ PENDING_NAME: {
                "caller": caller,
                "goal": "Do the work",
                "prompt": "Do not run.",
                "paths": ["late/**"],
                "layer": PENDING_LAYER,
                "base": null,
                "decision_id": asked.id,
            }}),
        );
        store::update(&fx.state.pool, &stored).await.unwrap();
        asked.id
    }

    fn pending_starts(job: &TreeJob) -> Value {
        job.manifest
            .extra
            .get("pending_starts")
            .cloned()
            .unwrap_or_else(|| json!({}))
    }

    async fn decision_row(fx: &Fixture, id: &str) -> (String, Option<String>, Option<String>) {
        sqlx::query_as("SELECT status, answer, origin FROM decisions WHERE id = ?")
            .bind(id)
            .fetch_one(&fx.state.pool)
            .await
            .unwrap()
    }

    async fn count_of(fx: &Fixture, table: &str) -> i64 {
        sqlx::query_scalar(sqlx::AssertSqlSafe(format!("SELECT COUNT(*) FROM {table}")))
            .fetch_one(&fx.state.pool)
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn a_pending_start_is_admitted_when_disk_frees_and_its_decision_is_answered() {
        const JOB: &str = "drv-pending-admit";
        let fx = Fixture::new().await;
        let decision = job_with_a_pending_start(&fx, JOB).await;
        let gate = FakeGate::answering(vec![]);

        fx.tick(JOB, &gate).await;
        assert!(fx.job(JOB).await.manifest.branches.is_empty());

        set_layer_cost(&fx, JOB, PENDING_LAYER, FREED_GB).await;
        fx.tick(JOB, &gate).await;

        let stored = fx.job(JOB).await;
        assert!(
            pending_starts(&stored).get(PENDING_NAME).is_none(),
            "the pending record is removed: {:?}",
            pending_starts(&stored)
        );
        let branch = stored
            .manifest
            .branches
            .get(PENDING_NAME)
            .expect("the branch was started from the stored body");
        let node = branch
            .node_id
            .clone()
            .expect("the branch is bound to a node");
        assert_eq!(fx.launches(&node, "branch-late").await, 1);
        let (status, answer, origin) = decision_row(&fx, &decision).await;
        assert_eq!(status, decisions::STATUS_ANSWERED);
        assert_eq!(origin.as_deref(), Some("driver"));
        assert!(
            answer.as_deref().unwrap_or_default().contains("freed"),
            "{answer:?}"
        );
        assert!(fx.open_questions(JOB, &root_node_of(JOB)).await.is_empty());
        assert_ne!(fx.branch(JOB, "late").await.state, "parked");
    }

    #[tokio::test]
    async fn a_pending_start_whose_base_was_dropped_drops_the_waiting_branch_naming_the_base() {
        const JOB: &str = "drv-pending-dropped-base";
        let fx = Fixture::new().await;
        fx.seed_job(JOB, Vec::new(), None).await;
        let mut stored = fx.job(JOB).await;
        let mut base = crate::tree_job::model::Branch::new("base", &[], "code", None);
        base.state = "dropped".to_owned();
        let late = crate::tree_job::model::Branch::new(PENDING_NAME, &[], "code", Some("base"));
        stored.manifest.branches.insert("base".to_owned(), base);
        stored
            .manifest
            .branches
            .insert(PENDING_NAME.to_owned(), late);
        stored.manifest.extra.insert(
            "pending_starts".to_owned(),
            json!({ PENDING_NAME: {
                "caller": root_node_of(JOB),
                "layer": "code",
                "base": "base",
                "waits_for_base": "base",
            }}),
        );
        store::update(&fx.state.pool, &stored).await.unwrap();

        fx.tick(JOB, &FakeGate::answering(vec![])).await;

        let stored = fx.job(JOB).await;
        let waiting = &stored.manifest.branches[PENDING_NAME];
        assert_eq!(waiting.state, "dropped");
        let reason = waiting.extra["drop_reason"].as_str().unwrap();
        assert!(reason.contains("base"), "{reason}");
        assert!(pending_starts(&stored).get(PENDING_NAME).is_none());
    }

    #[tokio::test]
    async fn a_pending_start_stays_while_the_disk_is_still_short_and_asks_no_second_time() {
        const JOB: &str = "drv-pending-short";
        let fx = Fixture::new().await;
        let decision = job_with_a_pending_start(&fx, JOB).await;
        let gate = FakeGate::answering(vec![]);
        let decisions_before = count_of(&fx, "decisions").await;
        let feed_before = count_of(&fx, "feed").await;
        // The first refused sweep writes why the start waits; the later ones write nothing.
        fx.tick(JOB, &gate).await;
        let before = pending_starts(&fx.job(JOB).await);

        fx.tick(JOB, &gate).await;
        fx.tick(JOB, &gate).await;

        let stored = fx.job(JOB).await;
        assert_eq!(pending_starts(&stored), before, "the record is untouched");
        assert!(stored.manifest.branches.is_empty(), "no branch was started");
        assert_eq!(count_of(&fx, "decisions").await, decisions_before);
        assert_eq!(
            count_of(&fx, "feed").await,
            feed_before,
            "nothing is announced"
        );
        assert_eq!(decision_row(&fx, &decision).await.0, decisions::STATUS_OPEN);
    }

    #[tokio::test]
    async fn an_owner_answer_before_the_disk_frees_does_not_break_the_retry() {
        const JOB: &str = "drv-pending-owner";
        let fx = Fixture::new().await;
        let decision = job_with_a_pending_start(&fx, JOB).await;
        let gate = FakeGate::answering(vec![]);
        decisions::answer(&fx.state.pool, &decision, "I will free some space", "owner")
            .await
            .unwrap();

        fx.tick(JOB, &gate).await;
        assert!(
            pending_starts(&fx.job(JOB).await)
                .get(PENDING_NAME)
                .is_some(),
            "the retry waits for the disk, not for the owner"
        );

        set_layer_cost(&fx, JOB, PENDING_LAYER, FREED_GB).await;
        fx.tick(JOB, &gate).await;

        let stored = fx.job(JOB).await;
        assert!(pending_starts(&stored).get(PENDING_NAME).is_none());
        assert!(stored.manifest.branches.contains_key(PENDING_NAME));
        let (status, answer, origin) = decision_row(&fx, &decision).await;
        assert_eq!(status, decisions::STATUS_ANSWERED);
        assert_eq!(
            answer.as_deref(),
            Some("I will free some space"),
            "the owner's answer stays"
        );
        assert_eq!(origin.as_deref(), Some("owner"));
    }

    // ---- pending start: terminal parent, backoff, no slot ----------------------------------------

    /// A job whose pending start of `PENDING_NAME` names a non-root caller, `mid`, that is already
    /// `done`: a condition no later sweep can satisfy. The disk would admit the branch.
    async fn job_with_a_done_parent(fx: &Fixture, job: &str) {
        fx.seed_job(job, Vec::new(), None).await;
        let workflow = fx.repo.join(".nucleos").join("workflow");
        std::fs::create_dir_all(&workflow).unwrap();
        std::fs::write(
            workflow.join("speed.yaml"),
            "tree:\n  base_branch: master\n  floor_gb: 0\n",
        )
        .unwrap();
        fx.add_node(job, "mid", "orchestrator").await;
        sqlx::query("UPDATE work_nodes SET status = 'done' WHERE id = 'mid'")
            .execute(&fx.state.pool)
            .await
            .unwrap();
        let mut stored = fx.job(job).await;
        stored.manifest.extra.insert(
            "pending_starts".to_owned(),
            json!({ PENDING_NAME: {
                "caller": "mid",
                "goal": "Do the work",
                "prompt": "Do not run.",
                "paths": ["late/**"],
                "layer": PENDING_LAYER,
                "base": null,
            }}),
        );
        store::update(&fx.state.pool, &stored).await.unwrap();
    }

    async fn set_record_field(fx: &Fixture, job: &str, key: &str, value: Value) {
        let mut stored = fx.job(job).await;
        stored
            .manifest
            .extra
            .get_mut("pending_starts")
            .and_then(Value::as_object_mut)
            .and_then(|pending| pending.get_mut(PENDING_NAME))
            .and_then(Value::as_object_mut)
            .expect("the record is there")
            .insert(key.to_owned(), value);
        store::update(&fx.state.pool, &stored).await.unwrap();
    }

    #[tokio::test]
    async fn a_pending_start_under_a_done_parent_fails_the_branch_with_a_reason_and_never_loops() {
        const JOB: &str = "drv-pending-done-parent";
        let fx = Fixture::new().await;
        job_with_a_done_parent(&fx, JOB).await;
        let gate = FakeGate::answering(vec![]);

        fx.tick(JOB, &gate).await;

        let stored = fx.job(JOB).await;
        assert!(
            pending_starts(&stored).get(PENDING_NAME).is_none(),
            "the record is consumed: {:?}",
            pending_starts(&stored)
        );
        let branch = stored
            .manifest
            .branches
            .get(PENDING_NAME)
            .expect("the branch is recorded, so the failure is visible");
        assert_eq!(branch.state, "dropped");
        let reason = branch.extra["drop_reason"].as_str().unwrap();
        assert!(
            reason.contains("mid") && reason.contains("done"),
            "{reason}"
        );
        let after = (
            count_of(&fx, "feed").await,
            count_of(&fx, "work_nodes").await,
        );

        fx.tick(JOB, &gate).await;
        fx.tick(JOB, &gate).await;

        assert_eq!(
            (
                count_of(&fx, "feed").await,
                count_of(&fx, "work_nodes").await
            ),
            after,
            "later sweeps do nothing"
        );
    }

    #[tokio::test]
    async fn a_pending_start_inside_its_backoff_window_is_not_retried() {
        const JOB: &str = "drv-pending-backoff-wait";
        let fx = Fixture::new().await;
        job_with_a_done_parent(&fx, JOB).await;
        let later = (chrono::Utc::now() + chrono::Duration::hours(1)).to_rfc3339();
        set_record_field(&fx, JOB, "next_attempt_at", json!(later)).await;
        let before = pending_starts(&fx.job(JOB).await);

        fx.tick(JOB, &FakeGate::answering(vec![])).await;

        let stored = fx.job(JOB).await;
        assert_eq!(pending_starts(&stored), before, "the record is untouched");
        assert!(stored.manifest.branches.is_empty());
    }

    #[tokio::test]
    async fn a_failed_retry_doubles_the_wait_up_to_a_cap() {
        const JOB: &str = "drv-pending-backoff-grow";
        let fx = Fixture::new().await;
        job_with_a_done_parent(&fx, JOB).await;
        let wait_of = |job: TreeJob| {
            let record = pending_starts(&job)[PENDING_NAME].clone();
            let at =
                chrono::DateTime::parse_from_rfc3339(record["next_attempt_at"].as_str().unwrap())
                    .unwrap();
            (
                record["attempts"].as_u64().unwrap(),
                (at.with_timezone(&chrono::Utc) - chrono::Utc::now()).num_seconds(),
            )
        };

        crate::tree_job::pending_start::record_failure(&fx.state.pool, JOB, PENDING_NAME, "boom")
            .await
            .unwrap();
        let (first_attempts, first_wait) = wait_of(fx.job(JOB).await);
        crate::tree_job::pending_start::record_failure(&fx.state.pool, JOB, PENDING_NAME, "boom")
            .await
            .unwrap();
        let (second_attempts, second_wait) = wait_of(fx.job(JOB).await);

        assert_eq!((first_attempts, second_attempts), (1, 2));
        assert!(second_wait > first_wait, "{first_wait} then {second_wait}");
        for _ in 0..12 {
            crate::tree_job::pending_start::record_failure(
                &fx.state.pool,
                JOB,
                PENDING_NAME,
                "boom",
            )
            .await
            .unwrap();
        }
        let (_, capped) = wait_of(fx.job(JOB).await);
        assert!(capped <= 3600, "{capped}");
        assert_eq!(
            pending_starts(&fx.job(JOB).await)[PENDING_NAME]["last_error"],
            "boom"
        );
    }

    #[tokio::test]
    async fn a_pending_start_refused_for_lack_of_a_slot_keeps_its_record() {
        const JOB: &str = "drv-pending-no-slot";
        let fx = Fixture::new().await;
        let mut live = crate::tree_job::model::Branch::new("other", &[], PENDING_LAYER, None);
        // `open` holds a slot (`LIVE_STATES`) and the driver leaves it alone; `running` is no branch
        // state, so it would not count and the cap of 1 would never refuse.
        live.state = "open".to_owned();
        fx.seed_job(JOB, vec![live], None).await;
        let workflow = fx.repo.join(".nucleos").join("workflow");
        std::fs::create_dir_all(&workflow).unwrap();
        std::fs::write(
            workflow.join("speed.yaml"),
            "tree:\n  base_branch: master\n  floor_gb: 0\n  max_live_branches: 1\n",
        )
        .unwrap();
        let mut stored = fx.job(JOB).await;
        stored.manifest.extra.insert(
            "pending_starts".to_owned(),
            json!({ PENDING_NAME: {
                "caller": root_node_of(JOB),
                "goal": "Do the work",
                "prompt": "Do not run.",
                "paths": ["late/**"],
                "layer": PENDING_LAYER,
                "base": null,
            }}),
        );
        store::update(&fx.state.pool, &stored).await.unwrap();

        fx.tick(JOB, &FakeGate::answering(vec![])).await;
        let before = pending_starts(&fx.job(JOB).await);
        fx.tick(JOB, &FakeGate::answering(vec![])).await;

        let stored = fx.job(JOB).await;
        assert_eq!(pending_starts(&stored), before, "the record is kept");
        assert!(!stored.manifest.branches.contains_key(PENDING_NAME));
    }

    #[tokio::test]
    async fn a_pending_start_waits_while_another_tree_fills_the_project_cap() {
        const JOB: &str = "drv-pending-global-cap";
        let fx = Fixture::new().await;
        let mut live = crate::tree_job::model::Branch::new("other", &[], PENDING_LAYER, None);
        live.state = "building".to_owned();
        fx.seed_job("drv-pending-cap-holder", vec![live], None)
            .await;
        fx.seed_job(JOB, vec![], None).await;
        let workflow = fx.repo.join(".nucleos").join("workflow");
        std::fs::create_dir_all(&workflow).unwrap();
        std::fs::write(
            workflow.join("speed.yaml"),
            "tree:\n  base_branch: master\n  floor_gb: 0\n  max_live_branches_global: 1\n",
        )
        .unwrap();
        let mut stored = fx.job(JOB).await;
        stored.manifest.extra.insert(
            "pending_starts".to_owned(),
            json!({ PENDING_NAME: {
                "caller": root_node_of(JOB),
                "goal": "Do the work",
                "prompt": "Do not run.",
                "paths": ["late/**"],
                "layer": PENDING_LAYER,
                "base": null,
                "congestion": true,
            }}),
        );
        store::update(&fx.state.pool, &stored).await.unwrap();

        fx.tick(JOB, &FakeGate::answering(vec![])).await;
        let before = pending_starts(&fx.job(JOB).await);
        fx.tick(JOB, &FakeGate::answering(vec![])).await;

        let stored = fx.job(JOB).await;
        assert_eq!(pending_starts(&stored), before, "the record is kept");
        assert!(!stored.manifest.branches.contains_key(PENDING_NAME));
        assert_ne!(
            stored.state, "finished",
            "a waiting start is unfinished work"
        );
    }

    /// A branch an earlier call added and left `queued`, replayed while a project-wide cap is full:
    /// the open answers `queued`, so the record stays and no start is announced.
    #[tokio::test]
    async fn an_added_queued_branch_keeps_its_record_while_a_project_cap_is_full() {
        const JOB: &str = "drv-pending-added-capped";
        let fx = Fixture::new().await;
        let mut filler = crate::tree_job::model::Branch::new("other", &[], PENDING_LAYER, None);
        filler.state = "building".to_owned();
        let late = crate::tree_job::model::Branch::new(
            PENDING_NAME,
            &["late/**".to_owned()],
            PENDING_LAYER,
            None,
        );
        fx.seed_job(JOB, vec![filler, late], None).await;
        let workflow = fx.repo.join(".nucleos").join("workflow");
        std::fs::create_dir_all(&workflow).unwrap();
        std::fs::write(
            workflow.join("speed.yaml"),
            "tree:\n  base_branch: master\n  floor_gb: 0\n  max_live_branches: 12\n  \
             max_live_branches_global: 1\n  max_live_leaves: 12\n",
        )
        .unwrap();
        set_layer_cost(&fx, JOB, PENDING_LAYER, FREED_GB).await;
        let mut stored = fx.job(JOB).await;
        stored.manifest.extra.insert(
            "pending_starts".to_owned(),
            json!({ PENDING_NAME: {
                "caller": root_node_of(JOB),
                "goal": "Do the work",
                "prompt": "Do not run.",
                "paths": ["late/**"],
                "layer": PENDING_LAYER,
                "base": null,
                "congestion": true,
            }}),
        );
        store::update(&fx.state.pool, &stored).await.unwrap();

        crate::tree_job::pending_start::retry_pending_starts(&fx.state, JOB)
            .await
            .unwrap();

        let mut stored = fx.job(JOB).await;
        assert!(
            pending_starts(&stored)[PENDING_NAME].is_object(),
            "the record is kept"
        );
        assert_eq!(stored.manifest.branches[PENDING_NAME].state, "queued");
        assert_eq!(feed_lines_naming(&fx, "admitted automatically").await, 0);

        stored.manifest.branches.get_mut("other").unwrap().state = "merged".to_owned();
        store::update(&fx.state.pool, &stored).await.unwrap();
        crate::tree_job::pending_start::retry_pending_starts(&fx.state, JOB)
            .await
            .unwrap();

        let stored = fx.job(JOB).await;
        assert_eq!(pending_starts(&stored), json!({}));
        assert_ne!(stored.manifest.branches[PENDING_NAME].state, "queued");
    }

    /// A pending start is work not done yet, even when every branch in the tree is dropped.
    #[tokio::test]
    async fn a_tree_with_a_pending_start_is_not_empty() {
        const JOB: &str = "drv-pending-not-empty";
        let fx = Fixture::new().await;
        fx.seed_job(JOB, vec![code_branch("root", "dropped", None)], None)
            .await;
        let mut manifest = fx.job(JOB).await.manifest;
        assert!(is_empty_tree(&manifest));

        manifest.extra.insert(
            "pending_starts".to_owned(),
            json!({ PENDING_NAME: { "congestion": true } }),
        );

        assert!(!is_empty_tree(&manifest));
    }

    // ---- pending start crash windows ---------------------------------------------------------------

    /// What a crash right after the manifest record leaves: the record is stored, no decision was
    /// asked, and the record carries no `decision_id`.
    async fn job_with_a_record_but_no_decision(fx: &Fixture, job: &str) {
        let decision = job_with_a_pending_start(fx, job).await;
        sqlx::query("DELETE FROM decisions WHERE id = ?")
            .bind(&decision)
            .execute(&fx.state.pool)
            .await
            .unwrap();
        let mut stored = fx.job(job).await;
        stored
            .manifest
            .extra
            .get_mut("pending_starts")
            .and_then(Value::as_object_mut)
            .and_then(|pending| pending.get_mut(PENDING_NAME))
            .and_then(Value::as_object_mut)
            .expect("the record is there")
            .remove("decision_id");
        store::update(&fx.state.pool, &stored).await.unwrap();
    }

    fn recorded_decision(job: &TreeJob) -> Option<String> {
        pending_starts(job)[PENDING_NAME]["decision_id"]
            .as_str()
            .map(str::to_owned)
    }

    #[tokio::test]
    async fn a_pending_record_with_no_decision_asks_once_on_the_next_pass() {
        const JOB: &str = "drv-pending-nodecision";
        let fx = Fixture::new().await;
        job_with_a_record_but_no_decision(&fx, JOB).await;
        let gate = FakeGate::answering(vec![]);
        let decisions_before = count_of(&fx, "decisions").await;
        assert_eq!(recorded_decision(&fx.job(JOB).await), None);

        // The disk is still short: the pass heals the record by asking, exactly once.
        fx.tick(JOB, &gate).await;
        let healed = recorded_decision(&fx.job(JOB).await)
            .expect("the pass stored the id of the decision it asked");
        assert_eq!(count_of(&fx, "decisions").await, decisions_before + 1);
        assert_eq!(decision_row(&fx, &healed).await.0, decisions::STATUS_OPEN);

        fx.tick(JOB, &gate).await;
        fx.tick(JOB, &gate).await;
        assert_eq!(
            count_of(&fx, "decisions").await,
            decisions_before + 1,
            "later passes ask nothing more"
        );
        assert_eq!(
            recorded_decision(&fx.job(JOB).await),
            Some(healed.clone()),
            "the id stays"
        );
        assert_eq!(fx.open_questions(JOB, &root_node_of(JOB)).await.len(), 1);

        // Once the disk frees, the healed decision is the one answered.
        set_layer_cost(&fx, JOB, PENDING_LAYER, FREED_GB).await;
        fx.tick(JOB, &gate).await;
        let stored = fx.job(JOB).await;
        assert!(pending_starts(&stored).get(PENDING_NAME).is_none());
        assert!(stored.manifest.branches.contains_key(PENDING_NAME));
        let (status, _, origin) = decision_row(&fx, &healed).await;
        assert_eq!(status, decisions::STATUS_ANSWERED);
        assert_eq!(origin.as_deref(), Some("driver"));
        assert_eq!(count_of(&fx, "decisions").await, decisions_before + 1);
    }

    // ---- a second disk refusal of the same branch is asked about again -----------------------
    //
    // The refusals below go through the real route (`start_pending` posts `/branch_start`).
    // `pending_start_generation` starts at 1 and grows when the replay drops a record.

    /// A job with no branch whose `PENDING_LAYER` the disk refuses, and no pending record yet.
    async fn job_the_disk_refuses(fx: &Fixture, job: &str) {
        fx.seed_job(job, Vec::new(), None).await;
        let workflow = fx.repo.join(".nucleos").join("workflow");
        std::fs::create_dir_all(&workflow).unwrap();
        std::fs::write(
            workflow.join("speed.yaml"),
            "tree:\n  base_branch: master\n  floor_gb: 0\n",
        )
        .unwrap();
        set_layer_cost(fx, job, PENDING_LAYER, SHORT_GB).await;
    }

    /// The start body of `PENDING_NAME`, as a pending record stores it.
    fn pending_body(job: &str) -> Value {
        json!({
            "caller": root_node_of(job),
            "goal": "Do the work",
            "prompt": "Do not run.",
            "paths": ["late/**"],
            "layer": PENDING_LAYER,
            "base": null,
        })
    }

    /// Posts the start of `PENDING_NAME`; the disk refuses it, which records and asks.
    async fn refuse_the_start(fx: &Fixture, job: &str) {
        let refused = crate::tree_job::branch_start::start_pending(
            &fx.state,
            job,
            PENDING_NAME,
            &pending_body(job),
        )
        .await;
        let queued = refused.expect("the disk refusal queues the start");
        assert_eq!(queued["pending"], json!(true), "{queued:?}");
    }

    async fn decisions_of(fx: &Fixture, job: &str) -> Vec<(String, String)> {
        sqlx::query_as("SELECT id, status FROM decisions WHERE tree_id = ? ORDER BY id")
            .bind(job)
            .fetch_all(&fx.state.pool)
            .await
            .unwrap()
    }

    async fn feed_lines_naming(fx: &Fixture, text: &str) -> i64 {
        sqlx::query_scalar("SELECT COUNT(*) FROM feed WHERE summary LIKE ?")
            .bind(format!("%{text}%"))
            .fetch_one(&fx.state.pool)
            .await
            .unwrap()
    }

    /// Frees the disk, lets the driver admit the pending start, then ends the branch so that the
    /// same name can be refused again.
    async fn admit_and_end_the_branch(fx: &Fixture, job: &str, gate: &FakeGate) {
        set_layer_cost(fx, job, PENDING_LAYER, FREED_GB).await;
        fx.tick(job, gate).await;
        let mut stored = fx.job(job).await;
        assert!(
            stored.manifest.branches.contains_key(PENDING_NAME),
            "the branch was admitted"
        );
        assert!(pending_starts(&stored).get(PENDING_NAME).is_none());
        stored.manifest.branches.remove(PENDING_NAME);
        store::update(&fx.state.pool, &stored).await.unwrap();
        set_layer_cost(fx, job, PENDING_LAYER, SHORT_GB).await;
    }

    #[tokio::test]
    async fn a_second_disk_refusal_after_an_admission_queues_again_without_asking() {
        const JOB: &str = "drv-pending-second";
        let fx = Fixture::new().await;
        job_the_disk_refuses(&fx, JOB).await;
        let gate = FakeGate::answering(vec![]);

        // A disk refusal is a congestion wait: it queues and asks the owner nothing.
        refuse_the_start(&fx, JOB).await;
        assert!(decisions_of(&fx, JOB).await.is_empty(), "no owner decision");
        assert_eq!(recorded_decision(&fx.job(JOB).await), None);

        admit_and_end_the_branch(&fx, JOB, &gate).await;
        refuse_the_start(&fx, JOB).await;

        assert!(decisions_of(&fx, JOB).await.is_empty(), "still no decision");
        assert!(
            pending_starts(&fx.job(JOB).await)
                .get(PENDING_NAME)
                .is_some(),
            "the second refusal is queued again"
        );
    }

    #[tokio::test]
    async fn a_repeated_refusal_while_the_start_is_pending_changes_nothing() {
        const JOB: &str = "drv-pending-repeat";
        let fx = Fixture::new().await;
        job_the_disk_refuses(&fx, JOB).await;
        let gate = FakeGate::answering(vec![]);

        refuse_the_start(&fx, JOB).await;
        // One sweep first: it writes why the start waits.
        fx.tick(JOB, &gate).await;
        let record_before = pending_starts(&fx.job(JOB).await);
        let feed_before = count_of(&fx, "feed").await;

        refuse_the_start(&fx, JOB).await;
        fx.tick(JOB, &gate).await;
        refuse_the_start(&fx, JOB).await;

        assert!(decisions_of(&fx, JOB).await.is_empty());
        assert_eq!(
            pending_starts(&fx.job(JOB).await),
            record_before,
            "the record keeps its place in the queue"
        );
        assert_eq!(count_of(&fx, "feed").await, feed_before);
    }

    #[tokio::test]
    async fn a_replay_interrupted_before_the_answer_finishes_on_the_next_pass() {
        const JOB: &str = "drv-pending-halfreplay";
        let fx = Fixture::new().await;
        let decision = job_with_a_pending_start(&fx, JOB).await;
        let gate = FakeGate::answering(vec![]);
        set_layer_cost(&fx, JOB, PENDING_LAYER, FREED_GB).await;
        // The crash: the branch was started, but neither the answer nor the record's drop happened.
        let stored = fx.job(JOB).await;
        let record = pending_starts(&stored)[PENDING_NAME].clone();
        crate::tree_job::branch_start::start_pending(&fx.state, JOB, PENDING_NAME, &record)
            .await
            .unwrap();
        assert_eq!(decision_row(&fx, &decision).await.0, decisions::STATUS_OPEN);
        assert!(
            pending_starts(&fx.job(JOB).await)
                .get(PENDING_NAME)
                .is_some()
        );

        fx.tick(JOB, &gate).await;
        fx.tick(JOB, &gate).await;

        let stored = fx.job(JOB).await;
        assert!(
            pending_starts(&stored).get(PENDING_NAME).is_none(),
            "the record is dropped"
        );
        let node = stored.manifest.branches[PENDING_NAME]
            .node_id
            .clone()
            .expect("the branch is bound to a node");
        assert_eq!(
            fx.launches(&node, "branch-late").await,
            1,
            "the branch is not started a second time"
        );
        let (status, _, origin) = decision_row(&fx, &decision).await;
        assert_eq!(status, decisions::STATUS_ANSWERED);
        assert_eq!(origin.as_deref(), Some("driver"));
        let announced: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM feed WHERE kind = 'work_tree_pending'")
                .fetch_one(&fx.state.pool)
                .await
                .unwrap();
        assert_eq!(announced, 1, "admitted is announced once");
    }

    // ---- a conflict is the resolver's before it is the owner's ------------------------------

    const CLASH_JOB: &str = "drv-clash";
    const CLASH_NODE: &str = "api-node";

    /// `tree/api` and `feat/tree` each change `feature.txt`, so merging one into the other conflicts.
    fn make_api_conflict(repo: &Path) {
        assert!(git_in(repo, &["checkout", "-q", "tree/api"]));
        commit_file(repo, "api.txt", "theirs\n", "theirs");
        assert!(git_in(repo, &["checkout", "-q", "feat/tree"]));
        commit_file(repo, "api.txt", "ours\n", "ours");
    }

    /// A job with one green branch `api` whose merge conflicts, behind a node that reported `done`.
    async fn conflicting_job(fx: &Fixture) {
        make_api_conflict(&fx.repo);
        fx.seed_job(
            CLASH_JOB,
            vec![code_branch("api", "green", Some(CLASH_NODE))],
            None,
        )
        .await;
        fx.add_node(CLASH_JOB, CLASH_NODE, "orchestrator").await;
        fx.run_ended(CLASH_NODE, Some("done")).await;
    }

    /// Runs the queue once, with or without a request waiting.
    async fn run_queue(fx: &Fixture) {
        drain_once(&fx.state.pool, &fx.key, &GitExecutor::default()).await;
    }

    /// The resolver claimed the newest escalated request and its run ended without landing.
    async fn resolution_ends_without_landing(fx: &Fixture) {
        let run = fx.next_run.get() + 1;
        fx.next_run.set(run);
        sqlx::query("INSERT INTO runs (id, prompt, status, created_at) VALUES (?, 'resolve', 'interrupted', ?)")
            .bind(run)
            .bind(STAMP)
            .execute(&fx.state.pool)
            .await
            .unwrap();
        let claimed = sqlx::query(
            "UPDATE vcs_requests SET resolution_run_id = ?
              WHERE id = (SELECT MAX(id) FROM vcs_requests)
                AND status = 'escalated' AND resolution_run_id IS NULL",
        )
        .bind(run)
        .execute(&fx.state.pool)
        .await
        .unwrap();
        assert_eq!(
            claimed.rows_affected(),
            1,
            "an escalated request was waiting"
        );
    }

    async fn conflict_attempts(fx: &Fixture) -> Option<i64> {
        fx.branch(CLASH_JOB, "api")
            .await
            .extra
            .get("conflict_attempts")
            .and_then(Value::as_i64)
    }

    #[tokio::test]
    async fn a_conflicting_green_branch_is_left_to_the_resolver_and_not_parked() {
        let fx = Fixture::new().await;
        conflicting_job(&fx).await;
        let gate = FakeGate::answering(vec![]);

        fx.tick(CLASH_JOB, &gate).await;
        fx.drain().await;
        fx.tick(CLASH_JOB, &gate).await;
        fx.tick(CLASH_JOB, &gate).await;

        let branch = fx.branch(CLASH_JOB, "api").await;
        assert_eq!(branch.state, "green", "the branch waits, it is not parked");
        let request = branch.extra["merge_request_id"]
            .as_i64()
            .expect("the request stays on the branch for the resolver");
        assert_eq!(conflict_attempts(&fx).await, Some(1));
        assert!(fx.open_questions(CLASH_JOB, CLASH_NODE).await.is_empty());
        let row: (String, Option<String>) =
            sqlx::query_as("SELECT status, settled_at FROM vcs_requests WHERE id = ?")
                .bind(request)
                .fetch_one(&fx.state.pool)
                .await
                .unwrap();
        assert_eq!(row.0, "escalated");
        assert_eq!(row.1, None, "the resolver may still claim the request");
        assert_eq!(fx.requests().await, 1, "nothing is resubmitted meanwhile");
    }

    #[tokio::test]
    async fn the_last_failed_resolution_of_the_ladder_parks_once() {
        let fx = Fixture::new().await;
        conflicting_job(&fx).await;
        let gate = FakeGate::answering(vec![]);

        // Attempt 1: the queue escalates, the resolver fails.
        fx.tick(CLASH_JOB, &gate).await;
        fx.drain().await;
        fx.tick(CLASH_JOB, &gate).await;
        assert_eq!(conflict_attempts(&fx).await, Some(1));
        for attempt in 2..=CONFLICT_ATTEMPTS {
            resolution_ends_without_landing(&fx).await;
            // The driver drops the dead request and resubmits (in this pass or the next).
            fx.tick(CLASH_JOB, &gate).await;
            fx.tick(CLASH_JOB, &gate).await;
            assert!(fx.open_questions(CLASH_JOB, CLASH_NODE).await.is_empty());

            // The queue escalates again, the resolver fails again.
            run_queue(&fx).await;
            fx.tick(CLASH_JOB, &gate).await;
            assert_eq!(conflict_attempts(&fx).await, Some(attempt));
            assert!(fx.open_questions(CLASH_JOB, CLASH_NODE).await.is_empty());
        }
        resolution_ends_without_landing(&fx).await;

        // At the limit the conflict is claimed and the owner is asked, once.
        fx.tick(CLASH_JOB, &gate).await;
        fx.tick(CLASH_JOB, &gate).await;
        fx.tick(CLASH_JOB, &gate).await;

        assert_eq!(fx.branch(CLASH_JOB, "api").await.state, "parked");
        assert_eq!(fx.open_questions(CLASH_JOB, CLASH_NODE).await.len(), 1);
        assert_eq!(
            fx.requests().await,
            CONFLICT_ATTEMPTS,
            "no further attempt was queued"
        );
    }

    #[tokio::test]
    async fn a_resolution_that_lands_merges_the_branch_with_no_park() {
        let fx = Fixture::new().await;
        conflicting_job(&fx).await;
        let gate = FakeGate::answering(vec![]);
        fx.tick(CLASH_JOB, &gate).await;
        fx.drain().await;
        fx.tick(CLASH_JOB, &gate).await;
        assert_eq!(fx.branch(CLASH_JOB, "api").await.state, "green");

        // The resolver landed the same merge as a later request.
        let sha = sha_of(&fx.repo, "feat/tree");
        sqlx::query(
            "INSERT INTO vcs_requests (op, args, project_id, project_root, origin, status,
                                       result_sha, created_at)
             SELECT op, args, project_id, project_root, origin, 'succeeded', ?, created_at
               FROM vcs_requests ORDER BY id LIMIT 1",
        )
        .bind(&sha)
        .execute(&fx.state.pool)
        .await
        .unwrap();
        fx.tick(CLASH_JOB, &gate).await;

        let branch = fx.branch(CLASH_JOB, "api").await;
        assert_eq!(branch.state, "merged");
        assert_eq!(branch.extra["merge_sha"], json!(sha));
        assert!(!branch.extra.contains_key("merge_request_id"));
        assert!(fx.open_questions(CLASH_JOB, CLASH_NODE).await.is_empty());
        assert_eq!(count_of(&fx, "decisions").await, 0, "nobody was asked");
    }

    #[tokio::test]
    async fn an_exhausted_tree_budget_parks_the_conflict_without_a_resolver() {
        let fx = Fixture::new().await;
        conflicting_job(&fx).await;
        fx.exhaust_budget(CLASH_JOB, CLASH_NODE, 1.0, 5.0).await;
        let gate = FakeGate::answering(vec![]);

        fx.tick(CLASH_JOB, &gate).await;
        fx.drain().await;
        fx.tick(CLASH_JOB, &gate).await;
        fx.tick(CLASH_JOB, &gate).await;

        assert_eq!(fx.branch(CLASH_JOB, "api").await.state, "parked");
        assert_eq!(fx.open_questions(CLASH_JOB, CLASH_NODE).await.len(), 1);
        let settled: Vec<Option<String>> =
            sqlx::query_scalar("SELECT settled_reason FROM vcs_requests")
                .fetch_all(&fx.state.pool)
                .await
                .unwrap();
        assert_eq!(
            settled,
            [Some("tree-merge".to_owned())],
            "the request is claimed so the resolver never spends on it"
        );
    }

    // ---- a conflict nobody claims ------------------------------------------------------------------

    /// The `conflict_since` the driver stored on `api`, as the string it wrote.
    async fn conflict_since(fx: &Fixture) -> Option<String> {
        fx.branch(CLASH_JOB, "api")
            .await
            .extra
            .get("conflict_since")
            .and_then(Value::as_str)
            .map(str::to_owned)
    }

    /// Rewrites `conflict_since` on `api` to `minutes` ago, as if the resolver never came.
    async fn age_the_conflict(fx: &Fixture, minutes: i64) {
        let mut stored = fx.job(CLASH_JOB).await;
        let since = (chrono::Utc::now() - chrono::Duration::minutes(minutes)).to_rfc3339();
        stored
            .manifest
            .branches
            .get_mut("api")
            .expect("the branch is in the manifest")
            .extra
            .insert("conflict_since".to_owned(), json!(since));
        store::update(&fx.state.pool, &stored).await.unwrap();
    }

    /// The conflict is escalated and left to the resolver, which never claims it.
    async fn conflict_left_unclaimed(fx: &Fixture, gate: &FakeGate) {
        fx.tick(CLASH_JOB, gate).await;
        fx.drain().await;
        fx.tick(CLASH_JOB, gate).await;
        assert_eq!(fx.branch(CLASH_JOB, "api").await.state, "green");
    }

    #[tokio::test]
    async fn a_conflict_no_resolver_picks_up_parks_once_after_the_grace() {
        let fx = Fixture::new().await;
        conflicting_job(&fx).await;
        let gate = FakeGate::answering(vec![]);
        conflict_left_unclaimed(&fx, &gate).await;
        let since = conflict_since(&fx)
            .await
            .expect("leaving the conflict to the resolver stamps conflict_since");
        chrono::DateTime::parse_from_rfc3339(&since).expect("conflict_since is RFC3339");
        fx.tick(CLASH_JOB, &gate).await;
        assert_eq!(
            conflict_since(&fx).await,
            Some(since),
            "the stamp is kept across passes for the same merge request"
        );
        assert!(fx.open_questions(CLASH_JOB, CLASH_NODE).await.is_empty());

        // Nobody picked the request up for longer than the grace (quota pause, loop down).
        age_the_conflict(&fx, 16).await;
        fx.tick(CLASH_JOB, &gate).await;
        fx.tick(CLASH_JOB, &gate).await;
        fx.tick(CLASH_JOB, &gate).await;

        assert_eq!(fx.branch(CLASH_JOB, "api").await.state, "parked");
        let questions = fx.open_questions(CLASH_JOB, CLASH_NODE).await;
        assert_eq!(questions.len(), 1, "the owner is asked once: {questions:?}");
        assert!(
            questions[0].to_lowercase().contains("resolver"),
            "the reason says the resolver never picked it up: {:?}",
            questions[0]
        );
        let settled: Vec<Option<String>> =
            sqlx::query_scalar("SELECT settled_reason FROM vcs_requests")
                .fetch_all(&fx.state.pool)
                .await
                .unwrap();
        assert_eq!(
            settled,
            [Some("tree-merge".to_owned())],
            "the request is claimed so a late resolver never spends on it"
        );
        assert_eq!(fx.requests().await, 1, "no further attempt was queued");
    }

    /// An unclaimed conflict is not left to the owner while the node can be started
    /// again: a resolve-conflict run starts in the tree and the branch goes back to `fixing`.
    #[tokio::test]
    async fn a_conflict_no_resolver_picks_up_starts_a_resolve_run_in_the_tree() {
        let fx = Fixture::new().await;
        conflicting_job(&fx).await;
        fx.save_launch(CLASH_NODE).await;
        let gate = FakeGate::answering(vec![]);
        conflict_left_unclaimed(&fx, &gate).await;

        age_the_conflict(&fx, 16).await;
        fx.tick(CLASH_JOB, &gate).await;

        assert_eq!(fx.launches(CLASH_NODE, "resolve-").await, 1);
        assert_eq!(fx.branch(CLASH_JOB, "api").await.state, "fixing");
        assert!(fx.open_questions(CLASH_JOB, CLASH_NODE).await.is_empty());
        let prompt = fx.prompt_of(fx.current_run(CLASH_NODE).await).await;
        assert!(prompt.contains("resolve-conflict"), "{prompt:?}");
        let announced: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM feed WHERE kind = 'work_tree_conflict'")
                .fetch_one(&fx.state.pool)
                .await
                .unwrap();
        // The conflict's own announcement, then the resolve-conflict run's.
        assert_eq!(announced, 2);
    }

    #[tokio::test]
    async fn a_conflict_inside_the_grace_stays_with_the_resolver() {
        let fx = Fixture::new().await;
        conflicting_job(&fx).await;
        let gate = FakeGate::answering(vec![]);
        conflict_left_unclaimed(&fx, &gate).await;

        age_the_conflict(&fx, 14).await;
        let aged = conflict_since(&fx).await;
        fx.tick(CLASH_JOB, &gate).await;
        fx.tick(CLASH_JOB, &gate).await;
        fx.tick(CLASH_JOB, &gate).await;

        let branch = fx.branch(CLASH_JOB, "api").await;
        assert_eq!(branch.state, "green", "the branch still waits");
        assert!(fx.open_questions(CLASH_JOB, CLASH_NODE).await.is_empty());
        assert_eq!(count_of(&fx, "decisions").await, 0, "nobody was asked");
        assert_eq!(conflict_since(&fx).await, aged, "the stamp is not reset");
        let settled: Vec<Option<String>> =
            sqlx::query_scalar("SELECT settled_reason FROM vcs_requests")
                .fetch_all(&fx.state.pool)
                .await
                .unwrap();
        assert_eq!(settled, [None], "the resolver may still claim the request");
        assert_eq!(fx.requests().await, 1);
    }
}
