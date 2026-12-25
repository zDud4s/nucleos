//! Bounded retries of the tree driver: what it does when a gate keeps measuring nothing, a landing
//! keeps failing or waits on a resolver nobody runs, and a green branch waits on a base that will
//! not merge. Each has an allowance persisted in the manifest, and past it the owner is asked once.

use std::collections::BTreeMap;
use std::time::Duration;

use chrono::{SecondsFormat, Utc};
use serde_json::{Value, json};
use sqlx::SqlitePool;

use super::decisions::{ROOT_PARK_KEY, STATUS_OPEN};
use super::driver::{GateVerdict, NotMeasured, Park, RESOLVER_GRACE};
use super::final_verify::{FINAL_FIX_KEY, is_gate_red};
use super::ladder::{self, AutonomyLimits, Kind, Spent, Step};
use super::land_conflict;
use super::landing::{LandSettlement, apply_gate_verdict};
use super::model::JOB_TERMINAL_STATE;
use super::store::{self, TreeJob};
use crate::gate::GateOutcome;
use crate::state::AppState;
use crate::verify::ScopeVerdict;
use crate::verify::exit_status::{
    is_gates_header, is_undiagnosed_compiler_death, shows_compiler_crash,
};

/// Gates of one branch in a row that may end without measuring anything before the owner is asked:
/// the first, and the ladder's retries of it. The code asks the ladder itself; tests count with this.
#[cfg(test)]
pub(super) const GATE_ATTEMPTS: i64 = ladder::retry_cap(Kind::Gate) + 1;
/// The key of `Branch.extra` that counts those gates.
pub(super) const GATE_FAILURES: &str = "gate_failures";
/// Landings of one job that may fail in the queue or be refused before the owner is asked: the
/// first, and the ladder's retries of it. The landing queue paces its own retries, and there is no
/// per-job "not before" for them, so this kind has no backoff of its own. The code here reads the
/// project's value ([`land_cap`]); `superseded` still counts with this default.
pub(super) const LAND_ATTEMPTS: i64 = ladder::retry_cap(Kind::Land) + 1;

/// The landings the project allows (`land_attempts` of its `speed.yaml`, else the spec's default),
/// read per call: landings of one job that may fail before the diagnose run and the owner.
pub(super) fn land_cap(job: &TreeJob) -> i64 {
    AutonomyLimits::load(&job.manifest.project_root).land_attempts
}

/// The same value as [`land_cap`], under the name the final verify and its tests use.
pub(super) fn land_limit(job: &TreeJob) -> i64 {
    land_cap(job)
}
/// The key of `Manifest.extra` that counts them: `{count, at, reason, decision_id?}`.
pub(super) const LAND_ATTEMPTS_KEY: &str = "land_attempts";
/// How many conflict-gone landings are re-submitted without counting an attempt; reset with a
/// fresh allowance (an owner's answer).
pub(super) const LAND_GONE_FREE: i64 = 3;
pub(super) const LAND_GONE_FREE_KEY: &str = "land_gone_free";
/// The key of `Manifest.extra` stamping (RFC 3339) when an escalated landing was first seen
/// waiting on the conflict resolver.
pub(super) const LAND_ESCALATED_SINCE: &str = "land_escalated_since";
/// The key of `Manifest.extra` naming the landing request (`land_id`) the stamp above belongs to: a
/// stamp of another request is a stale one and starts the grace again.
pub(super) const LAND_ESCALATED_REQUEST: &str = "land_escalated_request";
/// The key of `Branch.extra` naming the base's park decision a green dependent was announced for.
pub(super) const BASE_WAIT_KEY: &str = "base_wait_noted";

/// The key of `Branch.extra` counting gates in a row that ended unmeasured because of load.
pub(super) const GATE_LOAD_WAITS: &str = "gate_load_waits";
/// The key of `Branch.extra` stamping (RFC 3339) until when the branch's gate waits.
pub(super) const GATE_BACKOFF_UNTIL: &str = "gate_backoff_until";
/// The key of `Branch.extra` with the last load reason, for whoever reads the manifest.
pub(super) const GATE_LOAD_REASON: &str = "gate_load_reason";
/// The key of `Branch.extra` summing (in seconds) the backoffs the branch's gate has waited out.
pub(super) const GATE_LOAD_WAITED_SECS: &str = "gate_load_waited_secs";
/// The key of `Branch.extra` counting the gates in a row whose units hit the time ceiling.
pub(super) const GATE_CEILING_HITS: &str = "gate_ceiling_hits";
/// The key of `Branch.extra` with the runnable units the last ceiling hit measured.
pub(super) const GATE_CEILING_UNITS: &str = "gate_ceiling_units";
/// The most a re-measured unit may be given, as a multiple of the configured unit ceiling (1800 s
/// by default, so 2 h): twice the post-merge gate's own ceiling, beyond which a gate that still
/// times out is not slow but stuck, and the 6 h wait cap hands it to the owner.
pub(super) const CEILING_MAX_FACTOR: u64 = 4;

/// The per-unit ceiling, in seconds, for the gate that follows `hits` time-ceiling hits over a
/// scope of `units` runnable units, on top of the configured `base_secs`. 0 (keep the configured
/// one) before any hit. The factor is one step per two units in the scope (a scope of many test
/// units runs them longer in one process tree) plus one step per hit already seen, so a gate that
/// hit the ceiling always gets more than before; it is held between 2 and [`CEILING_MAX_FACTOR`].
pub(super) fn scoped_ceiling_secs(base_secs: u64, units: u64, hits: u64) -> u64 {
    if hits == 0 {
        return 0;
    }
    let factor = units
        .div_ceil(2)
        .max(1)
        .saturating_add(hits)
        .clamp(2, CEILING_MAX_FACTOR);
    base_secs.saturating_mul(factor)
}

/// The unit ceiling a branch's next gate asks for, from what its last gates left on the branch.
pub(super) fn branch_ceiling_secs(extra: &BTreeMap<String, Value>, base_secs: u64) -> u64 {
    let get = |key: &str| extra.get(key).and_then(Value::as_u64).unwrap_or(0);
    scoped_ceiling_secs(base_secs, get(GATE_CEILING_UNITS), get(GATE_CEILING_HITS))
}

/// How long a gate may wait in total on infrastructure before it leaves the retry rung of the
/// ladder; a gate has no agent to diagnose it, so the next rung is the park.
pub(super) const GATE_LOAD_CAP_SECS: i64 = ladder::LOAD_CAP_SECS;

/// Whether an error says a process can never be spawned the way it was asked to be, however often
/// it is tried: Windows `os error 206` (the file name or command line is too long) and `267` (the
/// directory name is invalid). A wait does not undo either, so none of the retry loops may take
/// them for a passing fault: they fail the branch, or ask the owner, at the first occurrence.
pub(super) fn is_permanent_spawn_error(error: &str) -> bool {
    let error = error.to_ascii_lowercase();
    ["os error 206", "os error 267"]
        .iter()
        .any(|marker| error.contains(marker))
}

/// Whether a reason for an unmeasured gate says the machine was too busy, not that the gate is broken.
pub(super) fn is_load_reason(reason: &str) -> bool {
    // "failed to spawn ... (os error 206)" would otherwise read as load and be waited out for ever.
    if is_permanent_spawn_error(reason) {
        return false;
    }
    let reason = reason.to_ascii_lowercase();
    [
        "pool timed out",
        "broker is full",
        "broker full",
        "queue full",
        "queue is full",
        "disk pressure",
        "disk-pressure",
        "failed to spawn",
        "spawn failure",
        "sccache",
        "infrastructure failure",
        // `crate::verify`'s not-measured reasons for heavy.py exit 75 / 76.
        "broker gave up its queue wait",
        "broker killed a stalled command",
        // heavy.py's own line when the wait for a build slot or the worktree lock ran out.
        "heavy: queue timeout",
        // The verify wait ran out with units still queued or running.
        "scope verification did not finish in time",
        // The verify queue's own storage and verdict plumbing: the code was not measured,
        // so the gate is neither attempted nor counted.
        "database is locked",
        "queue exhausted",
        "queue is exhausted",
        "ended errored",
        "without a verdict",
        // A unit cut off at its time ceiling measured nothing either; the gate is re-measured with
        // a ceiling sized to the scope (`scoped_ceiling_secs`), not counted as a red or an attempt.
        crate::verify::TIME_CEILING_MARKER,
    ]
    .iter()
    .any(|marker| reason.contains(marker))
}

/// Whether a load reason is a capacity or ordering wait (a full broker or queue, a busy database or
/// pool, disk pressure, a queue wait that ran out): the room frees by itself, so it is waited out
/// with a capped backoff for as long as it takes, never added to the 6 h cap and never counted.
/// A fault of the infrastructure itself (a process that cannot be spawned, sccache, a stalled or
/// errored command) is not one: it keeps the cap. A reason that names both is a fault.
pub(super) fn is_capacity_wait(reason: &str) -> bool {
    if !is_load_reason(reason) {
        return false;
    }
    let reason = reason.to_ascii_lowercase();
    let fault = [
        "failed to spawn",
        "spawn failure",
        "sccache",
        "infrastructure failure",
        "broker killed a stalled command",
        "ended errored",
        "without a verdict",
        crate::verify::TIME_CEILING_MARKER,
    ];
    let capacity = [
        "pool timed out",
        "broker is full",
        "broker full",
        "queue full",
        "queue is full",
        "disk pressure",
        "disk-pressure",
        "broker gave up its queue wait",
        "(exit 75)",
        "heavy: queue timeout",
        "scope verification did not finish in time",
        "database is locked",
        "queue exhausted",
        "queue is exhausted",
    ];
    !fault.iter().any(|marker| reason.contains(marker))
        && capacity.iter().any(|marker| reason.contains(marker))
}

/// [`load_step`] for `reason`: a capacity wait ([`is_capacity_wait`]) has no accumulated total, so
/// it never reaches the cap.
pub(super) fn load_step_for(reason: &str, waits: i64, waited_secs: i64) -> LoadStep {
    load_step(
        waits,
        if is_capacity_wait(reason) {
            0
        } else {
            waited_secs
        },
    )
}

/// The accumulated wait after one more `delay` for `reason`: a capacity wait adds nothing.
pub(super) fn waited_after(reason: &str, waited_secs: i64, delay: Duration) -> i64 {
    if is_capacity_wait(reason) {
        waited_secs
    } else {
        waited_secs + i64::try_from(delay.as_secs()).unwrap_or(0)
    }
}

/// The failed steps under the `gates FAILED:` header, each as its label and evidence text joined
/// (label at two spaces of indent, evidence at six; the section ends at the first unindented line).
/// Empty when the output has no such header.
fn gate_steps(output: &str) -> Vec<String> {
    let mut steps: Vec<String> = Vec::new();
    let mut in_section = false;
    for line in output.lines() {
        if is_gates_header(line) {
            in_section = true;
            continue;
        }
        if !in_section || line.trim().is_empty() {
            continue;
        }
        if !line.starts_with(' ') {
            in_section = false;
            continue;
        }
        let is_label = line.starts_with("  ") && !line.starts_with("   ");
        match steps.last_mut() {
            Some(step) if !is_label => {
                step.push('\n');
                step.push_str(line);
            }
            _ => steps.push(line.to_owned()),
        }
    }
    steps
}

/// Whether a failed unit's output is infrastructure, not the branch's: cargo says it could not
/// compile and that a process did not exit successfully, or sccache lost its server, but neither
/// rustc nor a test runner said anything about the code (no `error[..]` or other `error:` line, no
/// failed or panicked test). Answers the reason to give the gate, which `is_load_reason` reads as
/// load.
pub(crate) fn infrastructure_failure(output: &str) -> Option<String> {
    // One rule with the verify executor's `failed` -> `infra` typing: a compiler that died, no diagnostic.
    if !is_undiagnosed_compiler_death(output) {
        return None;
    }
    // Every step gates.sh lists as failed must itself show the crash; one that does not (a fmt diff,
    // a step with no output) is a real red sitting beside it.
    if !gate_steps(output)
        .iter()
        .all(|evidence| shows_compiler_crash(evidence))
    {
        return None;
    }
    Some(
        "infrastructure failure: a compiler process exited non-zero without any diagnostic \
         (cargo could not compile or sccache lost its server, no rustc error), so nothing was \
         measured"
            .to_owned(),
    )
}

/// Whether the findings of a gate recorded as red say the machine, not the code, ended it: a
/// broker that gave up (exit 75) or killed a stalled command (exit 76), a pool timeout, or cargo
/// failing with no diagnostic. A finding that names a compiler error, a panic or a failed test is
/// the branch's own and never infrastructure, whatever else the output says.
pub(crate) fn is_infra_findings(findings: &str) -> bool {
    if infrastructure_failure(findings).is_some() {
        return true;
    }
    let diagnosed = findings.lines().any(|line| {
        if is_gates_header(line) {
            return false;
        }
        let line = line.trim_start();
        line.starts_with("error[") || line.contains("panicked at") || line.contains("FAILED")
    });
    if diagnosed {
        return false;
    }
    let unmeasured = |text: &str| {
        let lower = text.to_ascii_lowercase();
        [
            "pool timed out",
            "broker gave up its queue wait",
            "broker killed a stalled command",
            "(exit 75)",
            "(exit 76)",
            "infrastructure failure",
        ]
        .iter()
        .any(|marker| lower.contains(marker))
    };
    // Under a gates.sh header every failed step must be unmeasured, not just one of them.
    let steps = gate_steps(findings);
    if steps.is_empty() {
        unmeasured(findings)
    } else {
        steps.iter().all(|step| unmeasured(step))
    }
}

/// Whether a branch's red gate is an `infra_red` (spec 4.1): [`is_infra_findings`], or every
/// failure line carries an infra signature (`infra_red::split`), which also counts a panic whose
/// message is a pool timeout. Only the tree retry asks this; the verify replay keeps the stricter
/// [`is_infra_findings`], under which a diagnosed red is still replayed.
pub(super) fn is_infra_red(findings: &str) -> bool {
    is_infra_findings(findings) || super::infra_red::split(findings).is_all_infra()
}

/// What the driver does with a red branch whose findings may be infrastructure.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum InfraRed {
    /// A real red: the fix ladder applies as before.
    Real,
    /// Infrastructure, still inside its allowance: no fix, no rescue; gate again after the backoff
    /// that is now stamped on the branch.
    Retry,
    /// Infrastructure that persisted past the cap: park with this explicit reason.
    Park(String),
}

/// Decides a red branch's findings. The allowance is the gate's own load wait (`GATE_LOAD_WAITS`
/// with its backoff and the 6 h cap of the ladder), so an infra red and an infra-starved gate share
/// one counter and neither spends a fix, the rescue or a gate attempt.
pub(super) fn infra_red_step(
    branch: &str,
    extra: &mut BTreeMap<String, Value>,
    findings: &str,
) -> InfraRed {
    if !is_infra_red(findings) {
        return InfraRed::Real;
    }
    let get = |extra: &BTreeMap<String, Value>, key: &str| {
        extra.get(key).and_then(Value::as_i64).unwrap_or(0)
    };
    let waits = get(extra, GATE_LOAD_WAITS);
    let waited = get(extra, GATE_LOAD_WAITED_SECS);
    let reruns = get(extra, super::infra_red::INFRA_RED_RETRIES);
    // The rerun allowance counts faults only: a capacity wait is waited out, never capped.
    let step = if !is_capacity_wait(findings) && reruns >= super::infra_red::INFRA_RETRIES {
        LoadStep::CapReached
    } else {
        load_step_for(findings, waits, waited)
    };
    match step {
        LoadStep::Wait(delay) => {
            extra.insert(
                super::infra_red::INFRA_RED_RETRIES.to_owned(),
                json!(reruns + 1),
            );
            // The next gate re-runs only the failed tests, one at a time.
            extra.insert(super::infra_red::SERIAL_RERUN.to_owned(), json!(true));
            let until = Utc::now()
                + chrono::Duration::from_std(delay)
                    .unwrap_or_else(|_| chrono::Duration::minutes(10));
            extra.insert(GATE_LOAD_WAITS.to_owned(), json!(waits + 1));
            extra.insert(
                GATE_LOAD_WAITED_SECS.to_owned(),
                json!(waited_after(findings, waited, delay)),
            );
            extra.insert(
                GATE_BACKOFF_UNTIL.to_owned(),
                json!(until.to_rfc3339_opts(SecondsFormat::Secs, false)),
            );
            extra.insert(GATE_LOAD_REASON.to_owned(), json!(findings));
            InfraRed::Retry
        }
        LoadStep::CapReached => {
            clear_load_wait(extra);
            InfraRed::Park(format!(
                "Infrastructure, not the code: the gate of branch {branch} was not measured \
                 ({waits} repeats over {} min, no fix or rescue spent). The machine kept ending \
                 it (broker queue wait, stalled command or pool timeout); last findings:\n{findings}",
                waited / 60
            ))
        }
    }
}

/// The wait before a gate that measured nothing is run again. Such a gate says nothing about the
/// code, so it climbs the normal gate ladder after `retries` earlier ones, but never waits more
/// than 10 minutes (the load wait's own cap) instead of 30-60.
pub(super) fn unmeasured_gate_wait(limits: &AutonomyLimits, retries: i64) -> Duration {
    limits
        .backoff(Kind::Gate, retries)
        .min(Duration::from_secs(10 * 60))
}

fn clear_load_wait(extra: &mut BTreeMap<String, Value>) {
    extra.remove(super::infra_red::INFRA_RED_RETRIES);
    extra.remove(super::infra_red::SERIAL_RERUN);
    extra.remove(GATE_LOAD_WAITS);
    extra.remove(GATE_BACKOFF_UNTIL);
    extra.remove(GATE_LOAD_REASON);
    extra.remove(GATE_LOAD_WAITED_SECS);
    extra.remove(GATE_CEILING_HITS);
    extra.remove(GATE_CEILING_UNITS);
}

/// What a gate starved by infrastructure does next, after `waits` earlier waits that added up to
/// `waited_secs`.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum LoadStep {
    /// Wait this long, then gate again.
    Wait(Duration),
    /// The accumulated wait would pass [`GATE_LOAD_CAP_SECS`]: stop waiting (the gate's counted
    /// ladder for an unmeasured gate, the park for an infrastructure red or a time ceiling).
    CapReached,
}

pub(super) fn load_step(waits: i64, waited_secs: i64) -> LoadStep {
    let spent = Spent {
        retries: waits,
        waited_secs,
        diagnosed: false,
    };
    match ladder::next_step(Kind::GateLoadWait, spent) {
        Step::Retry { after } => LoadStep::Wait(after),
        // No agent can diagnose a starved gate, so the rung after the retries is the park.
        Step::Diagnose | Step::Park => LoadStep::CapReached,
    }
}

/// Whether a starved gate has used up its 6 h of waiting, so `reason` now counts as an attempt.
fn past_load_cap(extra: &BTreeMap<String, Value>, reason: &str) -> bool {
    let get = |key: &str| extra.get(key).and_then(Value::as_i64).unwrap_or(0);
    crate::verify::parse_time_ceiling(reason).is_none()
        && load_step_for(reason, get(GATE_LOAD_WAITS), get(GATE_LOAD_WAITED_SECS))
            == LoadStep::CapReached
}

/// Whether the branch's gate is still inside a load backoff.
pub(super) fn gate_backing_off(extra: &BTreeMap<String, Value>) -> bool {
    extra
        .get(GATE_BACKOFF_UNTIL)
        .and_then(Value::as_str)
        .and_then(|at| chrono::DateTime::parse_from_rfc3339(at).ok())
        .is_some_and(|until| until > Utc::now())
}

/// Whether the branch's gate is waiting out a backoff for load (a unit cut at its ceiling, a full
/// broker...): no ticket of it is queued or running meanwhile, so it holds no verify capacity and
/// no start slot. A plain gate failure's backoff (no `GATE_LOAD_WAITS`) does not count.
pub(super) fn gate_waiting_on_load(extra: &BTreeMap<String, Value>) -> bool {
    extra
        .get(GATE_LOAD_WAITS)
        .and_then(Value::as_i64)
        .is_some_and(|waits| waits > 0)
        && gate_backing_off(extra)
}

fn now() -> String {
    Utc::now().to_rfc3339_opts(SecondsFormat::Secs, false)
}

async fn persist(pool: &SqlitePool, job: &mut TreeJob) -> Result<(), String> {
    job.updated_at = now();
    store::update(pool, job).await.map_err(|e| e.to_string())
}

// ---- the gate ----------------------------------------------------------------------------------

/// Records what a finished gate task answered for `branch`, under the job's lock (the caller holds
/// it). Green and red are applied and reset the count of unmeasured gates. `NothingRan` is green
/// unmeasured: no unit agrees with the diff, so nothing could fail, and the entry says so.
/// `Inherited` is green too, with the base's incident on the entry: its red is master's, so it is
/// neither blamed on the branch nor spent from the fix cap. A gate
/// that ended without measuring counts one; at `GATE_ATTEMPTS` the answer is a park, which the
/// caller asks outside the lock. A ticket still running is never counted. A branch that moved on
/// while the gate ran (parked, dropped) takes nothing.
pub(super) async fn apply_gate_answer(
    pool: &SqlitePool,
    job_id: &str,
    branch: &str,
    answer: Result<GateVerdict, NotMeasured>,
) -> Result<Option<Park>, String> {
    let scope = match &answer {
        Ok(GateVerdict::Green | GateVerdict::NothingRan | GateVerdict::Inherited { .. }) => {
            ScopeVerdict::Measured(GateOutcome::Passed)
        }
        Ok(GateVerdict::Red { summary }) => ScopeVerdict::Measured(GateOutcome::Failed {
            exit_code: 1,
            output: summary.clone(),
        }),
        Err(NotMeasured::Running(_)) => return Ok(None),
        // For a hold the value is never read: its own arm below records it.
        Err(NotMeasured::Failed(_)) | Ok(GateVerdict::BaseRed { .. }) => ScopeVerdict::Unavailable,
    };
    let Some(mut job) = store::load(pool, job_id).await.map_err(|e| e.to_string())? else {
        return Ok(None);
    };
    let limits = AutonomyLimits::load(&job.manifest.project_root);
    let Some(held) = job.manifest.branches.get_mut(branch) else {
        return Ok(None);
    };
    if !matches!(
        held.state.as_str(),
        "building" | "fixing" | "reviewing" | "gating"
    ) {
        return Ok(None);
    }
    let mut park = None;
    match answer {
        // The machine was too busy to measure (infrastructure included): wait with backoff, spend
        // nothing, ask nobody. Past the 6 h cap the answer falls to the counted ladder below; a
        // time-ceiling answer stays here, because it is never an attempt.
        Err(NotMeasured::Failed(reason))
            if is_load_reason(&reason) && !past_load_cap(&held.extra, &reason) =>
        {
            let waits = held
                .extra
                .get(GATE_LOAD_WAITS)
                .and_then(Value::as_i64)
                .unwrap_or(0);
            let waited = held
                .extra
                .get(GATE_LOAD_WAITED_SECS)
                .and_then(Value::as_i64)
                .unwrap_or(0);
            if let Some((_, units)) = crate::verify::parse_time_ceiling(&reason) {
                let hits = held
                    .extra
                    .get(GATE_CEILING_HITS)
                    .and_then(Value::as_i64)
                    .unwrap_or(0);
                held.extra
                    .insert(GATE_CEILING_HITS.to_owned(), json!(hits + 1));
                held.extra
                    .insert(GATE_CEILING_UNITS.to_owned(), json!(units));
            }
            match load_step_for(&reason, waits, waited) {
                LoadStep::Wait(delay) => {
                    let until = Utc::now()
                        + chrono::Duration::from_std(delay)
                            .unwrap_or_else(|_| chrono::Duration::minutes(10));
                    held.extra
                        .insert(GATE_LOAD_WAITS.to_owned(), json!(waits + 1));
                    held.extra.insert(
                        GATE_LOAD_WAITED_SECS.to_owned(),
                        json!(waited_after(&reason, waited, delay)),
                    );
                    held.extra.insert(
                        GATE_BACKOFF_UNTIL.to_owned(),
                        json!(until.to_rfc3339_opts(SecondsFormat::Secs, false)),
                    );
                    held.extra
                        .insert(GATE_LOAD_REASON.to_owned(), json!(reason));
                }
                LoadStep::CapReached => {
                    // The owner's answer is a fresh allowance, so the wait starts again.
                    clear_load_wait(&mut held.extra);
                    if let Some(node) = held.node_id.clone() {
                        park = Some((
                            node,
                            format!(
                                "The gate of branch {branch} waited {} h in total on infrastructure                                  without measuring anything (the cap is {} h); last reason: {reason}",
                                waited / 3600,
                                GATE_LOAD_CAP_SECS / 3600
                            ),
                        ));
                    }
                }
            }
        }
        Err(NotMeasured::Failed(reason)) => {
            // Past the load cap the wait totals stay, so the next starved answer is counted too.
            let starved = is_load_reason(&reason);
            if !starved {
                clear_load_wait(&mut held.extra);
            }
            let count = held
                .extra
                .get(GATE_FAILURES)
                .and_then(Value::as_i64)
                .unwrap_or(0)
                + 1;
            // `count` includes the gate that just ended; the retries so far are one fewer.
            let step = limits.next_step(
                Kind::Gate,
                Spent {
                    retries: count - 1,
                    ..Spent::default()
                },
            );
            match step {
                Step::Retry { .. } => {
                    // A gate that measured nothing says nothing about the code: it climbs the
                    // ladder but never waits more than ten minutes.
                    let after = unmeasured_gate_wait(&limits, count - 1);
                    tracing::info!(
                        branch,
                        wait_secs = after.as_secs(),
                        count,
                        starved,
                        %reason,
                        "the gate measured nothing: gating again after a capped backoff"
                    );
                    let until = Utc::now()
                        + chrono::Duration::from_std(after)
                            .unwrap_or_else(|_| chrono::Duration::minutes(30));
                    held.extra.insert(
                        GATE_BACKOFF_UNTIL.to_owned(),
                        json!(until.to_rfc3339_opts(SecondsFormat::Secs, false)),
                    );
                    held.extra.insert(GATE_FAILURES.to_owned(), json!(count));
                }
                // No agent can diagnose a gate that measures nothing: the diagnose rung is a park.
                Step::Diagnose | Step::Park => {
                    // The owner's answer is a fresh allowance, so the count starts again.
                    held.extra.remove(GATE_FAILURES);
                    let waited = if starved {
                        format!(
                            " (after the {} h cap of waiting on infrastructure)",
                            GATE_LOAD_CAP_SECS / 3600
                        )
                    } else {
                        String::new()
                    };
                    clear_load_wait(&mut held.extra);
                    if let Some(node) = held.node_id.clone() {
                        park = Some((
                            node,
                            format!(
                                "The gate of branch {branch} ended {count} times in a row without measuring anything{waited}; last reason: {reason}"
                            ),
                        ));
                    }
                }
            }
        }
        // The base's red: the branch waits for it, with no verdict, fix, decision or merge.
        Ok(GateVerdict::BaseRed { note, base_sha }) => {
            clear_load_wait(&mut held.extra);
            held.extra.remove(GATE_FAILURES);
            let at = Utc::now().to_rfc3339_opts(SecondsFormat::Secs, false);
            super::inherited_wait::hold(held, &note, base_sha.as_deref(), &at)?;
        }
        answer => {
            // An infrastructure red keeps its repeat count: `infra_red_step` (the red step) caps it,
            // and wiping it here would let the same red repeat for ever.
            let infra_red = matches!(
                &answer,
                Ok(GateVerdict::Red { summary }) if is_infra_red(summary)
            );
            if !infra_red {
                clear_load_wait(&mut held.extra);
            }
            held.extra.remove(GATE_FAILURES);
            apply_gate_verdict(held, &scope).map_err(|e| e.to_string())?;
            let entry = held.gates.last_mut().and_then(Value::as_object_mut);
            match (answer, entry) {
                (Ok(GateVerdict::NothingRan), Some(entry)) => {
                    entry.insert("unmeasured".to_owned(), json!(true));
                    entry.insert(
                        "reason".to_owned(),
                        json!("no test unit agrees with the branch's diff, so nothing ran"),
                    );
                }
                (Ok(GateVerdict::Inherited { note }), Some(entry)) => {
                    entry.insert("inherited".to_owned(), json!(note));
                }
                _ => {}
            }
        }
    }
    persist(pool, &mut job).await?;
    Ok(park)
}

// ---- landing -----------------------------------------------------------------------------------

/// The landing's attempt record, or an empty one.
pub(super) fn land_record(job: &TreeJob) -> serde_json::Map<String, Value> {
    job.manifest
        .extra
        .get(LAND_ATTEMPTS_KEY)
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default()
}

pub(super) fn land_question(count: i64, reason: &str) -> String {
    if is_gate_red(reason) {
        return format!(
            "The final verify of the tree is red at the tip being landed, so nothing was published; {reason}
Fix the integrated branch, then answer to let the landing try again."
        );
    }
    format!(
        "The landing of the tree did not go through after {count} attempt(s); last reason: {reason}. Answer to let it try again."
    )
}

/// Counts one landing that failed in the queue or was refused, persists it, and past
/// [`land_limit`] asks the owner on the root.
pub(super) async fn count_land_attempt(
    pool: &SqlitePool,
    job: &mut TreeJob,
    reason: &str,
    parks: &mut Vec<Park>,
) -> Result<(), String> {
    // The request this failure belongs to, read once so a stale id never outlives its failure.
    let failed = job
        .manifest
        .extra
        .remove(super::land_resolver::FAILED_REQUEST_KEY)
        .and_then(|id| id.as_i64());
    // Blocked by uncommitted work in the target checkout: the owner clears it, no attempt is spent.
    if job
        .manifest
        .extra
        .remove(land_conflict::LAND_BLOCKED_KEY)
        .is_some()
    {
        return land_conflict::park_blocked(pool, job, reason, parks).await;
    }
    // A red final verify is about a tip that has not changed: trying again repeats it, so the
    // landing is not counted. A fix run of the integrated tip is asked for instead, and the owner
    // only once the ladder's rungs for it are spent (`final_verify::step`).
    if is_gate_red(reason) {
        super::final_verify::request(job, reason);
        return persist(pool, job).await;
    }
    // A landing whose conflict was gone (somebody resolved it) is not the tree's failure: the
    // merge is submitted again without spending an attempt. Bounded, so a row that keeps coming
    // back conflict-gone still reaches the ladder.
    if super::landing::is_conflict_gone(reason) {
        let free = job
            .manifest
            .extra
            .get(LAND_GONE_FREE_KEY)
            .and_then(Value::as_i64)
            .unwrap_or(0);
        if free < LAND_GONE_FREE {
            job.manifest
                .extra
                .insert(LAND_GONE_FREE_KEY.to_owned(), json!(free + 1));
            return persist(pool, job).await;
        }
    }
    // A conflict that came back only because the integration branch moved since the last
    // resolution is not a failure of the tree's: bounded by `MASTER_MOVED_FREE`.
    if let Some(failed) = failed
        && super::land_resolver::master_moved(pool, failed, reason).await
        && super::land_resolver::take_free_move(job, failed)
    {
        return persist(pool, job).await;
    }
    // A landing that failed on load or infrastructure is waited out, not counted.
    if super::final_verify::wait_out_unmeasured(job, reason) {
        return persist(pool, job).await;
    }
    let mut count = land_record(job)
        .get("count")
        .and_then(Value::as_i64)
        .unwrap_or(0)
        + 1;
    let cap = land_limit(job);
    // The owner said no: submitting again would only ask the same thing, so the root asks now.
    if reason.contains(crate::execution::vcs::OWNER_REFUSED_REASON) {
        count = count.max(cap);
    }
    // A final verify that never measured gets a diagnose run before the owner is asked.
    let unmeasured = reason.contains("could not be measured") || is_load_reason(reason);
    if unmeasured && count >= cap && super::final_verify::request_diagnosis(job, reason) {
        return persist(pool, job).await;
    }
    set_land_record(job, count, reason);
    if unmeasured && count < cap {
        super::final_verify::delay_next_landing(job, count);
    }
    persist(pool, job).await?;
    if count >= cap {
        parks.push((job.root_node_id.clone(), land_question(count, reason)));
    }
    Ok(())
}

pub(super) fn set_land_record(job: &mut TreeJob, count: i64, reason: &str) {
    job.manifest.extra.insert(
        LAND_ATTEMPTS_KEY.to_owned(),
        json!({ "count": count, "at": now(), "reason": reason }),
    );
}

async fn decision_status(pool: &SqlitePool, id: &str) -> Result<Option<String>, String> {
    sqlx::query_scalar("SELECT status FROM decisions WHERE id = ?")
        .bind(id)
        .fetch_optional(pool)
        .await
        .map_err(|e| e.to_string())
}

/// Whether the job's root node has branches, every one of them is `dropped`, and no branch of the
/// job is `merged`: a root that only orchestrates is dropped as changing nothing while its
/// children's merged work still has to land.
pub(super) fn nothing_to_land(job: &TreeJob) -> bool {
    if job
        .manifest
        .branches
        .values()
        .any(|branch| branch.state == "merged")
    {
        return false;
    }
    let mut mine = job
        .manifest
        .branches
        .values()
        .filter(|branch| branch.node_id.as_deref() == Some(job.root_node_id.as_str()))
        .peekable();
    mine.peek().is_some() && mine.all(|branch| branch.state == "dropped")
}

/// Whether the job may submit a landing now. Past the cap it waits for the owner: the decision the
/// root was asked on is remembered in the record, and once it is answered the record is dropped,
/// which is a fresh allowance. Until then the park is asked again (a no-op while it is open).
pub(super) async fn land_allowed(
    pool: &SqlitePool,
    job: &mut TreeJob,
    parks: &mut Vec<Park>,
) -> Result<bool, String> {
    let mut record = land_record(job);
    let count = record.get("count").and_then(Value::as_i64).unwrap_or(0);
    // A landing the queue blocked waits for the owner whatever its count; the park is asked again
    // with the blocked question while it is lost.
    let blocked = record.get("blocked").and_then(Value::as_bool) == Some(true);
    if count < land_cap(job) && !blocked {
        return Ok(!super::final_verify::land_backing_off(job));
    }
    let ask = |count: i64, reason: &str| {
        if blocked {
            land_conflict::blocked_question(reason)
        } else {
            land_question(count, reason)
        }
    };
    let reason = record
        .get("reason")
        .and_then(Value::as_str)
        .unwrap_or("unknown")
        .to_owned();
    let asked = record
        .get("decision_id")
        .and_then(Value::as_str)
        .map(str::to_owned);
    if let Some(asked) = asked {
        let status = decision_status(pool, &asked).await?;
        match status.as_deref() {
            Some(STATUS_OPEN) => {}
            Some(_) if super::decisions::owner_answered(pool, &asked).await? => {
                reset_land_allowance(pool, job).await?;
                return Ok(true);
            }
            // Closed by a rule because the root's branch was dropped and no branch merged: there
            // is nothing to land, and asking again would only be closed the same way a minute
            // later.
            Some("closed") if nothing_to_land(job) => {
                tracing::info!(job = %job.id, "root branch dropped: ending the landing");
                super::driver::finish_held(pool, job).await?;
            }
            // Gone, stale or answered automatically: no owner answered, so the counters stay.
            Some(_) | None => {
                // The decision is not the owner's answer: ask again.
                record.remove("decision_id");
                job.manifest
                    .extra
                    .insert(LAND_ATTEMPTS_KEY.to_owned(), Value::Object(record));
                persist(pool, job).await?;
                parks.push((job.root_node_id.clone(), ask(count, &reason)));
            }
        }
        return Ok(false);
    }
    let root_decision = job
        .manifest
        .extra
        .get(ROOT_PARK_KEY)
        .and_then(|park| park.get("decision_id"))
        .and_then(Value::as_str)
        .map(str::to_owned);
    if let Some(decision) = root_decision {
        match decision_status(pool, &decision).await?.as_deref() {
            Some(STATUS_OPEN) => {
                record.insert("decision_id".to_owned(), json!(decision));
                job.manifest
                    .extra
                    .insert(LAND_ATTEMPTS_KEY.to_owned(), Value::Object(record));
                persist(pool, job).await?;
                return Ok(false);
            }
            // The owner answered the park the cap raised before any pass copied its id into the
            // record: that answer is the fresh allowance. An older answered park (created before
            // this count was reached) is not about this count and must not wipe it.
            Some(_)
                if super::decisions::owner_answered(pool, &decision).await?
                    && decision_postdates(pool, &decision, record.get("at")).await? =>
            {
                reset_land_allowance(pool, job).await?;
                return Ok(true);
            }
            _ => {}
        }
    }
    parks.push((job.root_node_id.clone(), ask(count, &reason)));
    Ok(false)
}

/// Drops the landing's counters: an owner answer is a fresh allowance.
async fn reset_land_allowance(pool: &SqlitePool, job: &mut TreeJob) -> Result<(), String> {
    job.manifest.extra.remove(LAND_ATTEMPTS_KEY);
    job.manifest.extra.remove(LAND_GONE_FREE_KEY);
    job.manifest
        .extra
        .remove(super::land_resolver::MASTER_MOVED_KEY);
    // The answer is a fresh allowance for the fix of the integrated tip too.
    job.manifest.extra.remove(FINAL_FIX_KEY);
    job.manifest
        .extra
        .remove(super::final_verify::LAND_INFRA_KEY);
    // ... and for the grace of the next escalated landing: the grace of the answered
    // park does not carry into the fresh allowance.
    land_conflict::clear_grace(job);
    persist(pool, job).await
}

/// Whether the decision `id` was created at or after `since` (the record's `at`, RFC 3339). An
/// unreadable stamp on either side is "no": the safe answer keeps the count.
async fn decision_postdates(
    pool: &SqlitePool,
    id: &str,
    since: Option<&Value>,
) -> Result<bool, String> {
    let Some(since) = since
        .and_then(Value::as_str)
        .and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok())
    else {
        return Ok(false);
    };
    let at: Option<String> = sqlx::query_scalar("SELECT at FROM decisions WHERE id = ?")
        .bind(id)
        .fetch_optional(pool)
        .await
        .map_err(|e| e.to_string())?;
    Ok(at
        .and_then(|at| chrono::DateTime::parse_from_rfc3339(&at).ok())
        .is_some_and(|at| at >= since))
}

/// Whether `since` (RFC 3339) lies further back than `grace`.
fn overdue(since: &str, grace: Duration) -> bool {
    chrono::DateTime::parse_from_rfc3339(since).is_ok_and(|since| {
        (Utc::now() - since.with_timezone(&Utc))
            .to_std()
            .is_ok_and(|waited| waited > grace)
    })
}

/// Acts on what `settle_land` read. A landing that failed (its id dropped) is counted. An
/// escalated landing keeps its id for the conflict resolver: the wait is stamped, and past
/// [`RESOLVER_GRACE`] the request is claimed (so a late resolver never spends on it), the
/// allowance is spent and the owner is asked. A landing still pending (a resolution running)
/// clears the stamp, so the grace starts again once it ends. A job that ends here landed writes the
/// `Estado:` line of its specs from what `settle_land` recorded.
pub(super) async fn after_settle(
    state: &AppState,
    job: &mut TreeJob,
    settled: LandSettlement,
    parks: &mut Vec<Park>,
) -> Result<(), String> {
    let pool = &state.pool;
    let waiting = job.manifest.extra.contains_key("land_id");
    let outcome = match settled {
        LandSettlement::NotLanded { reason } if waiting => {
            // The stamp belongs to one request id: another landing's stamp is no stamp.
            let since = land_conflict::grace_since(job);
            // Asked only once the grace has run out, so a free resolver costs nothing extra.
            let held = match &since {
                Some(since) if overdue(since, RESOLVER_GRACE) => {
                    match crate::resolver::held_reason(state).await {
                        Some(held) => Some(held),
                        None => land_conflict::no_room_reason(pool, job).await,
                    }
                }
                _ => None,
            };
            match since {
                None => {
                    land_conflict::start_grace(job);
                    persist(pool, job).await
                }
                // The resolver is held (kill switch, budget, account limit) or has no slot to run
                // in: it did not decline this conflict, it could not take it. The grace starts
                // again instead of asking the owner about something nobody could have picked up.
                Some(_) if held.is_some() => {
                    tracing::info!(
                        job = %job.id,
                        held = held.as_deref().unwrap_or_default(),
                        "a landing waits on a held conflict resolver; its grace restarts"
                    );
                    land_conflict::on_held(pool, job).await
                }
                Some(since) if overdue(&since, RESOLVER_GRACE) => {
                    land_conflict::on_overdue(state, job, &reason, parks).await
                }
                Some(_) => Ok(()),
            }
        }
        LandSettlement::NotLanded { reason } => {
            land_conflict::clear_grace(job);
            count_land_attempt(pool, job, &reason, parks).await
        }
        LandSettlement::Pending => {
            if land_conflict::clear_grace(job) {
                persist(pool, job).await?;
            }
            Ok(())
        }
        LandSettlement::Finished { .. } => Ok(()),
    };
    if job.state == JOB_TERMINAL_STATE {
        let machine_root = state.machine_config_root.as_deref();
        crate::spec_backlog::estado::write_landed_files(pool, machine_root, &job.id).await;
    }
    outcome
}

// ---- a green branch on a base that does not merge ----------------------------------------------

/// A green branch that may not merge because its base is not merged. A base parked on a decision
/// is announced once per decision (the dependent waits on the owner's answer to it); a dropped base
/// will never merge, so the dependent is parked on a question of its own. Any other base is still
/// on its way and says nothing.
pub(super) async fn note_blocked_base(
    pool: &SqlitePool,
    job: &mut TreeJob,
    name: &str,
    parks: &mut Vec<Park>,
) -> Result<(), String> {
    let Some(branch) = job.manifest.branches.get(name) else {
        return Ok(());
    };
    let Some(base_name) = branch.base.clone() else {
        return Ok(());
    };
    let Some(base) = job.manifest.branches.get(&base_name) else {
        return Ok(());
    };
    match base.state.as_str() {
        "parked" => {
            let decision = base
                .park
                .as_ref()
                .and_then(|park| park.get("decision_id"))
                .and_then(Value::as_str)
                .unwrap_or("unknown")
                .to_owned();
            if branch.extra.get(BASE_WAIT_KEY).and_then(Value::as_str) == Some(decision.as_str()) {
                return Ok(());
            }
            let line = format!(
                "{}: branch {name} is green but waits on its base {base_name}, parked on decision {decision}",
                job.goal
            );
            crate::feed::append(
                pool,
                job.project_id.as_deref(),
                "work_tree_parked",
                &line,
                None,
                None,
            )
            .await
            .map_err(|e| e.to_string())?;
            if let Some(held) = job.manifest.branches.get_mut(name) {
                held.extra.insert(BASE_WAIT_KEY.to_owned(), json!(decision));
            }
            persist(pool, job).await
        }
        "dropped" => {
            if let Some(node) = branch.node_id.clone() {
                parks.push((
                    node,
                    format!(
                        "Branch {name} is green but stands on {base_name}, which was dropped, so it can never merge; how should it go on?"
                    ),
                ));
            }
            Ok(())
        }
        _ => Ok(()),
    }
}

// ----- deterministic parks the driver settles itself -----
//
// A park whose cause is one of the four below is answered with origin `driver` through
// `auto_resolve::resolve_decision`, which honours `autonomy.tree_decides_itself` in `speed.yaml`,
// the per-node and per-job caps (so every retry here is bounded), and writes the feed line:
// a stale or dropped base (merge the integration branch and go on), a path-fence refusal whose
// out-of-path files all arrived with the base, a gate that measured nothing because of
// infrastructure (run it again), a node that could not start on a locked database or a reserved
// launch key (start it again). Widening a branch's declared paths is never answered here.

/// Appended by the path fence to a refusal whose out-of-path files all come from the branch's base.
pub(super) const FROM_BASE_MARK: &str =
    "All of those files come from its base, not from the branch's own work.";

/// The kind the helper is told: these are ordinary, self-answerable questions.
const SELF_ANSWER_KIND: &str = "ordinary";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum AutoCause {
    /// The branch stands on a base that was dropped, or on a stale one.
    StaleBase,
    /// The fence refused files that came in with the base.
    FenceFromBase,
    /// The gate measured nothing because of infrastructure.
    GateInfrastructure,
    /// The node could not start on a locked database or a reserved launch key.
    LaunchLocked,
}

impl AutoCause {
    /// The answer the node is started again with.
    pub(super) fn answer(self) -> &'static str {
        match self {
            AutoCause::StaleBase | AutoCause::FenceFromBase => {
                "Merge the integration branch into your branch in your worktree, keep only your \
                 own changes on top of it, make sure it still builds, commit and finish the node \
                 again. Do not widen your declared paths."
            }
            AutoCause::GateInfrastructure => {
                "The gate failed on infrastructure, not on your code. Change nothing and finish \
                 the node again so the gate runs once more."
            }
            AutoCause::LaunchLocked => {
                "The node could not start because a database or launch key was momentarily \
                 locked. Start again from where you were."
            }
        }
    }
}

/// What follows `marker` in `text`, if it is there.
fn text_after<'a>(text: &'a str, marker: &str) -> Option<&'a str> {
    text.find(marker).map(|at| &text[at + marker.len()..])
}

/// Names the deterministic cause of a park question, if it is one of ours.
pub(super) fn classify_park(question: &str) -> Option<AutoCause> {
    if question.starts_with("Branch ")
        && question.contains(", which was dropped, so it can never merge")
    {
        return Some(AutoCause::StaleBase);
    }
    if question.contains("cannot merge into")
        && question.contains("outside its declared paths")
        && question.contains(FROM_BASE_MARK)
        && !question.contains("migration whose number")
    {
        return Some(AutoCause::FenceFromBase);
    }
    if question.starts_with("The gate of branch ")
        && question.contains("without measuring anything")
    {
        let reason = text_after(question, "last reason: ")?;
        return (!is_permanent_spawn_error(reason) && super::merge_recovery::is_transient(reason))
            .then_some(AutoCause::GateInfrastructure);
    }
    if question.starts_with("Node ")
        && question.contains("could not be started again")
        && !is_permanent_spawn_error(question)
    {
        let error = text_after(question, "last error: ")?.to_ascii_lowercase();
        if error.contains("database is locked") || error.contains("is reserved but holds no run") {
            return Some(AutoCause::LaunchLocked);
        }
    }
    None
}

/// Answers, for one job, every open decision whose cause is deterministic. Errors are logged and
/// stop nothing; a decision the helper declines (flag off, cap reached) stays open for the owner.
pub(super) async fn resolve_open_parks(state: &AppState, job_id: &str) {
    let open: Result<Vec<(String, String)>, _> = sqlx::query_as(
        "SELECT id, question FROM decisions WHERE tree_id = ? AND status = ? ORDER BY at, id",
    )
    .bind(job_id)
    .bind(STATUS_OPEN)
    .fetch_all(&state.pool)
    .await;
    let open = match open {
        Ok(open) => open,
        Err(error) => {
            tracing::warn!(job = job_id, %error, "could not list the open decisions");
            return;
        }
    };
    for (id, question) in open {
        let Some(cause) = classify_park(&question) else {
            continue;
        };
        let outcome = super::auto_resolve::resolve_decision(
            state,
            &id,
            SELF_ANSWER_KIND,
            cause.answer(),
            super::auto_resolve::Origin::Driver,
        )
        .await;
        match outcome {
            Ok(super::auto_resolve::Outcome::Resolved(_)) => {
                tracing::info!(job = job_id, decision = %id, ?cause, "the driver settled a deterministic park");
            }
            Ok(other) => {
                tracing::debug!(job = job_id, decision = %id, ?cause, ?other, "left for the owner");
            }
            Err(error) => {
                tracing::warn!(job = job_id, decision = %id, %error, "could not settle a deterministic park");
            }
        }
    }
}

/// Runs [`resolve_open_parks`] for every unfinished job that has an open decision.
pub(super) async fn resolve_all_open_parks(state: &AppState) {
    let jobs: Result<Vec<String>, _> = sqlx::query_scalar(
        "SELECT DISTINCT d.tree_id FROM decisions d JOIN tree_jobs j ON j.id = d.tree_id \
         WHERE d.status = ? AND j.state <> ? \
         AND (j.project_id IS NULL OR j.project_id NOT IN (SELECT project_id FROM project_pauses))",
    )
    .bind(STATUS_OPEN)
    .bind(JOB_TERMINAL_STATE)
    .fetch_all(&state.pool)
    .await;
    match jobs {
        Ok(jobs) => {
            for job in jobs {
                resolve_open_parks(state, &job).await;
            }
        }
        Err(error) => {
            tracing::warn!(%error, "could not list the jobs with open decisions");
        }
    }
}

// Registered here, not in `tree_job/mod.rs`: this node does not own that file.
#[cfg(test)]
#[path = "retry_auto_tests.rs"]
mod auto_tests;

#[cfg(test)]
mod tests {
    use super::*;

    const BROKER_RED: &str = "the broker gave up its queue wait (exit 75)";
    const STALLED_RED: &str = "the broker killed a stalled command (exit 76)";

    /// B1 migration: the project's `speed.yaml` sets the landing allowance the code here uses, and
    /// the old value (5) gives the old limit back.
    #[test]
    fn the_land_limit_follows_the_projects_speed_yaml() {
        let root = std::env::temp_dir().join(format!("land-limit-{}", std::process::id()));
        let workflow = root.join(".nucleos/workflow");
        std::fs::create_dir_all(&workflow).unwrap();
        let root_str = root.to_str().unwrap();
        let manifest = super::super::model::Manifest::new("j", "feat/x", "goal", root_str, &[]);
        let job = TreeJob {
            id: "j".to_owned(),
            root_node_id: "r".to_owned(),
            project_id: None,
            feature_branch: Some("feat/x".to_owned()),
            goal: "goal".to_owned(),
            state: "open".to_owned(),
            manifest,
            contract: None,
            created_at: String::new(),
            updated_at: String::new(),
        };
        assert_eq!(land_limit(&job), LAND_ATTEMPTS);
        std::fs::write(
            workflow.join("speed.yaml"),
            "autonomy:\n  land_attempts: 5\n",
        )
        .unwrap();
        assert_eq!(land_limit(&job), 5);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_dropped_root_branch_leaves_nothing_to_land_only_without_merged_branches() {
        use super::super::driver::tests::code_branch;
        let manifest = super::super::model::Manifest::new("j", "feat/x", "goal", "root", &[]);
        let mut job = TreeJob {
            id: "j".to_owned(),
            root_node_id: "r".to_owned(),
            project_id: None,
            feature_branch: Some("feat/x".to_owned()),
            goal: "goal".to_owned(),
            state: "open".to_owned(),
            manifest,
            contract: None,
            created_at: String::new(),
            updated_at: String::new(),
        };
        job.manifest
            .branches
            .insert("root".to_owned(), code_branch("root", "dropped", Some("r")));
        assert!(nothing_to_land(&job));

        job.manifest
            .branches
            .insert("api".to_owned(), code_branch("api", "merged", Some("n1")));
        assert!(!nothing_to_land(&job));
    }

    #[test]
    fn broker_and_pool_findings_are_infrastructure() {
        assert!(is_infra_findings(BROKER_RED));
        assert!(is_infra_findings(
            "the broker killed a stalled command (exit 76)"
        ));
        assert!(is_infra_findings(
            "pool timed out while waiting for an open connection"
        ));
    }

    #[test]
    fn a_diagnosed_failure_is_never_infrastructure() {
        assert!(!is_infra_findings("error[E0308]: mismatched types"));
        assert!(!is_infra_findings(
            "test a::b ... FAILED\nthe broker gave up its queue wait (exit 75)"
        ));
        assert!(!is_infra_findings("thread 'x' panicked at src/lib.rs:1"));
        assert!(!is_infra_findings("failure: boom"));
    }

    const CRASH_EVIDENCE: &str = "      error: could not compile `darling_core` (lib)\n      \n      Caused by:\n        process didn't exit successfully: `sccache rustc --crate-name darling_core` (exit status: 2)";

    fn gates_output(steps: &[(&str, &str)]) -> String {
        let mut out = String::from("== shell (scope)\n\ngates FAILED:\n");
        for (label, evidence) in steps {
            out.push_str(&format!("  {label}\n{evidence}\n"));
        }
        out
    }

    #[test]
    fn a_gates_sh_crash_alone_is_infrastructure() {
        let out = gates_output(&[("shell/src-tauri: clippy", CRASH_EVIDENCE)]);
        assert!(infrastructure_failure(&out).is_some());
        assert!(is_infra_findings(&out));
        let two = gates_output(&[("a: clippy", CRASH_EVIDENCE), ("b: clippy", CRASH_EVIDENCE)]);
        assert!(is_infra_findings(&two));
    }

    #[test]
    fn a_real_failure_beside_a_gates_sh_crash_stays_red() {
        let unittest = "      Ran 3 tests in 0.1s\n      FAILED (failures=1)";
        let fmt = "      Diff in src/lib.rs:1:\n      -let a=1;\n      +let a = 1;";
        let others = [
            unittest,
            fmt,
            "      error[E0308]: mismatched types",
            "      thread 'x' panicked at src/lib.rs:1",
        ];
        for other in others {
            let out = gates_output(&[("a: clippy", CRASH_EVIDENCE), ("b: other", other)]);
            assert!(infrastructure_failure(&out).is_none(), "{other}");
            assert!(!is_infra_findings(&out), "{other}");
        }
    }

    const SCCACHE_DROP: &str = "      Compiling nucleos-core v0.1.0\n      sccache: error: failed to execute compile\n      sccache: caused by: error reading compile response from server\n      sccache: caused by: Failed to read response header\n      sccache: caused by: An existing connection was forcibly closed by the remote host. (os error 10054)\n      error: could not compile `nucleos-core` (lib)";
    const NEXTEST_WRAPPER: &str =
        "      error: command `cargo test --no-run --message-format json-render-diagnostics";

    #[test]
    fn a_dropped_sccache_server_is_infrastructure() {
        assert!(infrastructure_failure(SCCACHE_DROP).is_some());
        let wrapped = format!("{SCCACHE_DROP}\n{NEXTEST_WRAPPER}` exited with code 101");
        let out = gates_output(&[("core: test", &wrapped)]);
        assert!(infrastructure_failure(&out).is_some());
        assert!(is_infra_findings(&out));
        // The kept tail lost the `could not compile` line and the end of nextest's.
        let tail =
            format!("      sccache: caused by: Failed to read response header\n{NEXTEST_WRAPPER}");
        assert!(is_infra_findings(&gates_output(&[("core: test", &tail)])));
    }

    #[test]
    fn a_real_failure_beside_a_dropped_sccache_server_stays_red() {
        for other in [
            "      error[E0308]: mismatched types",
            "      thread 'x' panicked at src/lib.rs:1",
            "      test a::b ... FAILED",
        ] {
            let same_step = format!("{SCCACHE_DROP}\n{other}");
            assert!(!is_infra_findings(&same_step), "{other}");
            let out = gates_output(&[("core: test", SCCACHE_DROP), ("b: other", other)]);
            assert!(!is_infra_findings(&out), "{other}");
        }
        let fmt = "      Diff in src/lib.rs:1:";
        let out = gates_output(&[("core: test", SCCACHE_DROP), ("core: fmt", fmt)]);
        assert!(!is_infra_findings(&out));
    }

    #[test]
    fn the_os_error_number_alone_is_not_a_dropped_sccache_server() {
        let counter = "error: could not compile `x` (lib)\ntests run: 10054 (os error 10054)";
        assert!(infrastructure_failure(counter).is_none());
        assert!(!is_infra_findings(counter));
    }

    /// What gates.sh keeps of a lost sccache server: the tail, without cargo's own two lines.
    const SCCACHE_EVIDENCE: &str = "         Compiling nucleos-core v0.1.0 (C:\\wt\\core)\n      sccache: error: failed to execute compile\n      sccache: caused by: error reading compile response from server\n      sccache: caused by: Failed to read response header\n      sccache: caused by: An existing connection was forcibly closed by the remote host. (os error 10054)";

    #[test]
    fn a_lost_sccache_server_is_infrastructure() {
        let alone = gates_output(&[("core: clippy", SCCACHE_EVIDENCE)]);
        assert!(infrastructure_failure(&alone).is_some_and(|reason| is_load_reason(&reason)));
        assert!(is_infra_findings(&alone));
        for line in [
            "      sccache: error reading compile response from server",
            "      sccache: caused by: Failed to read response header",
            "      sccache: caused by: connection reset (os error 10054)",
        ] {
            let out = gates_output(&[("core: clippy", line)]);
            assert!(is_infra_findings(&out), "{line}");
        }
        let beside_a_crash = gates_output(&[
            ("core: clippy", SCCACHE_EVIDENCE),
            ("shell/src-tauri: clippy", CRASH_EVIDENCE),
        ]);
        assert!(is_infra_findings(&beside_a_crash));
    }

    #[test]
    fn a_real_failure_beside_a_lost_sccache_server_stays_red() {
        let others = [
            "      Diff in src/lib.rs:1:",
            "      error[E0308]: mismatched types",
            "      error: unused variable: `x`",
            "      thread 'x' panicked at src/lib.rs:1",
            "      test a::b ... FAILED",
            "      Os { code: 10054, message: \"reset\" } (os error 10054)",
        ];
        for other in others {
            let out = gates_output(&[("a: clippy", SCCACHE_EVIDENCE), ("b: other", other)]);
            assert!(infrastructure_failure(&out).is_none(), "{other}");
            assert!(!is_infra_findings(&out), "{other}");
        }
        let bare = gates_output(&[(
            "core: test",
            "      connection reset by peer (os error 10054)",
        )]);
        assert!(infrastructure_failure(&bare).is_none());
        assert!(!is_infra_findings(&bare));
    }

    #[test]
    fn a_gates_sh_header_is_not_a_diagnostic_for_broker_markers() {
        let broker = "      the broker gave up its queue wait (exit 75)";
        assert!(is_infra_findings(&gates_output(&[("a: test", broker)])));
        assert!(!is_infra_findings(&gates_output(&[
            ("a: test", broker),
            ("b: fmt", "      Diff in src/lib.rs:1:")
        ])));
    }

    #[test]
    fn an_infra_red_retries_with_a_backoff_and_counts_the_wait() {
        let mut extra = BTreeMap::new();

        let step = infra_red_step("api", &mut extra, BROKER_RED);

        assert_eq!(step, InfraRed::Retry);
        assert_eq!(extra.get(GATE_LOAD_WAITS), Some(&json!(1)));
        assert!(gate_backing_off(&extra));
        assert!(extra.contains_key(GATE_LOAD_WAITED_SECS));
    }

    #[test]
    fn an_infra_red_past_the_cap_parks_with_an_infrastructure_reason() {
        let mut extra = BTreeMap::new();
        extra.insert(
            GATE_LOAD_WAITED_SECS.to_owned(),
            json!(GATE_LOAD_CAP_SECS - 1),
        );
        extra.insert(GATE_LOAD_WAITS.to_owned(), json!(40));

        let step = infra_red_step("api", &mut extra, STALLED_RED);

        let InfraRed::Park(question) = step else {
            panic!("expected a park, got {step:?}");
        };
        assert!(question.starts_with("Infrastructure"), "{question}");
        assert!(question.contains(STALLED_RED), "{question}");
        assert!(!extra.contains_key(GATE_LOAD_WAITS));
        assert!(!extra.contains_key(GATE_LOAD_WAITED_SECS));
    }

    #[test]
    fn a_capacity_wait_never_accumulates_and_never_reaches_the_cap() {
        for reason in [
            BROKER_RED,
            "database is locked",
            "pool timed out",
            "the verify queue is full",
        ] {
            assert!(is_capacity_wait(reason), "{reason}");
        }
        for reason in [
            "failed to spawn cargo",
            "the broker killed a stalled command (exit 76)",
            "scope verification ended errored",
            "sccache: failed to spawn; database is locked",
            "the scope gate could not be submitted",
        ] {
            assert!(!is_capacity_wait(reason), "{reason}");
        }
        let mut extra = BTreeMap::new();
        extra.insert(GATE_LOAD_WAITS.to_owned(), json!(500));
        extra.insert(GATE_LOAD_WAITED_SECS.to_owned(), json!(GATE_LOAD_CAP_SECS));
        assert_eq!(
            infra_red_step("api", &mut extra, BROKER_RED),
            InfraRed::Retry
        );
        assert_eq!(extra.get(GATE_LOAD_WAITS), Some(&json!(501)));
        assert_eq!(
            extra.get(GATE_LOAD_WAITED_SECS),
            Some(&json!(GATE_LOAD_CAP_SECS)),
            "a capacity wait adds nothing to the total"
        );
        assert!(!past_load_cap(&extra, "database is locked"));
        assert!(past_load_cap(&extra, "failed to spawn cargo"));
    }

    #[test]
    fn a_real_red_leaves_the_counters_alone() {
        let mut extra = BTreeMap::new();

        let step = infra_red_step("api", &mut extra, "error[E0308]: mismatched types");

        assert_eq!(step, InfraRed::Real);
        assert!(extra.is_empty());
    }

    /// A waiting landing whose grace is long over is not asked about while the resolver is held:
    /// the kill switch stops the resolver from starting anything, so "nobody picked it up" would
    /// be a statement about the switch and not about the conflict.
    #[tokio::test]
    async fn landing_grace_does_not_run_while_the_resolver_is_held() {
        let (state, _runner) = crate::execution::runs::testkit::test_state_with_runner(
            Some(Duration::from_secs(60)),
            Duration::from_secs(600),
        )
        .await;
        let at = "2020-01-01T00:00:00+00:00";
        let mut job = TreeJob {
            id: "ry-held".to_owned(),
            root_node_id: "ry-held-root".to_owned(),
            project_id: None,
            feature_branch: Some("feat/ry".to_owned()),
            goal: "Retry it".to_owned(),
            state: "open".to_owned(),
            manifest: crate::tree_job::model::Manifest::new(
                "ry-held",
                "feat/ry",
                "Retry it",
                "C:/nowhere",
                &[],
            ),
            contract: None,
            created_at: at.to_owned(),
            updated_at: at.to_owned(),
        };
        let aged = (Utc::now() - chrono::Duration::minutes(16)).to_rfc3339();
        job.manifest.extra.insert("land_id".to_owned(), json!(1));
        job.manifest
            .extra
            .insert(LAND_ESCALATED_SINCE.to_owned(), json!(aged.clone()));
        job.manifest
            .extra
            .insert(LAND_ESCALATED_REQUEST.to_owned(), json!(1));
        store::save(&state.pool, &job).await.unwrap();
        crate::governance::autopilot::set_kill_switch(&state.pool, true)
            .await
            .unwrap();

        let mut parks = Vec::new();
        after_settle(
            &state,
            &mut job,
            LandSettlement::NotLanded {
                reason: "the landing conflicts".to_owned(),
            },
            &mut parks,
        )
        .await
        .unwrap();

        assert!(parks.is_empty(), "the owner is not asked: {parks:?}");
        assert!(
            job.manifest.extra.contains_key("land_id"),
            "the landing keeps waiting for the resolver"
        );
        let stamp = job.manifest.extra[LAND_ESCALATED_SINCE]
            .as_str()
            .expect("the wait is still stamped")
            .to_owned();
        assert_ne!(stamp, aged, "the grace starts again");
        assert!(!overdue(&stamp, RESOLVER_GRACE));
    }

    #[test]
    fn infrastructure_failures_are_load_reasons() {
        for reason in [
            "database is locked",
            "error returned from database: (code: 5) database is locked",
            "the verify queue exhausted: queue exhausted",
            "scope verification ended errored",
            "scope verification ended without a verdict",
        ] {
            assert!(is_load_reason(reason), "{reason}");
        }
        assert!(is_load_reason(&crate::verify::time_ceiling_reason(1800, 3)));
        assert!(!is_load_reason("the scope gate could not be submitted"));
        assert!(!is_load_reason(
            "scope verification ended errored (os error 206)"
        ));
    }

    #[test]
    fn a_verify_timeout_and_a_build_slot_wait_are_load_reasons() {
        for reason in [
            "scope verification did not finish in time (3 of 9 units still queued)",
            "heavy: QUEUE TIMEOUT (exit 75, infra, retryable, not a build or test failure): in queue for 900s (position 2); nothing was compiled",
            "heavy: QUEUE TIMEOUT (exit 75, not a build or test failure): waited 900s for the worktree lock; nothing was compiled",
        ] {
            assert!(is_load_reason(reason), "{reason}");
        }
        // A failing test that talks about timeouts is the code's own red.
        assert!(!is_load_reason(
            "assertion failed: the request timed out in the queue before the slot was free"
        ));
    }

    #[test]
    fn a_gate_that_hit_the_time_ceiling_is_remeasured_with_a_bigger_one() {
        // Nothing to size before the first hit: the configured ceiling stands.
        assert_eq!(scoped_ceiling_secs(1800, 6, 0), 0);
        // One unit, one hit: twice the base. Many units start higher. Never past the maximum.
        assert_eq!(scoped_ceiling_secs(1800, 1, 1), 3600);
        assert_eq!(scoped_ceiling_secs(1800, 4, 1), 5400);
        assert_eq!(scoped_ceiling_secs(1800, 40, 1), 1800 * CEILING_MAX_FACTOR);
        // Each further hit asks for more, up to the maximum.
        assert!(scoped_ceiling_secs(1800, 1, 2) > scoped_ceiling_secs(1800, 1, 1));
        assert_eq!(scoped_ceiling_secs(1800, 1, 9), 1800 * CEILING_MAX_FACTOR);
    }

    #[test]
    fn only_a_load_backoff_that_is_still_running_releases_the_slot() {
        let future = (Utc::now() + chrono::Duration::minutes(5)).to_rfc3339();
        let past = (Utc::now() - chrono::Duration::minutes(5)).to_rfc3339();
        let mut extra = BTreeMap::new();
        assert!(!gate_waiting_on_load(&extra));
        // A plain failure's backoff (no load waits) keeps the slot.
        extra.insert(GATE_BACKOFF_UNTIL.to_owned(), json!(future));
        assert!(!gate_waiting_on_load(&extra));
        extra.insert(GATE_LOAD_WAITS.to_owned(), json!(1));
        assert!(gate_waiting_on_load(&extra));
        // Once the backoff is over the gate is about to run again and holds the slot.
        extra.insert(GATE_BACKOFF_UNTIL.to_owned(), json!(past));
        assert!(!gate_waiting_on_load(&extra));
    }

    #[test]
    fn the_ceiling_a_branch_asks_for_follows_the_hits_on_its_extra() {
        let mut extra = BTreeMap::new();
        assert_eq!(branch_ceiling_secs(&extra, 1800), 0);
        extra.insert(GATE_CEILING_HITS.to_owned(), json!(1));
        extra.insert(GATE_CEILING_UNITS.to_owned(), json!(2));
        assert_eq!(branch_ceiling_secs(&extra, 1800), 3600);
        clear_load_wait(&mut extra);
        assert_eq!(branch_ceiling_secs(&extra, 1800), 0);
    }

    #[test]
    fn the_wait_stops_at_six_hours_accumulated() {
        assert_eq!(load_step(0, 0), LoadStep::Wait(Duration::from_secs(30)));
        // Backoff is capped at 10 minutes, so ten-minute steps add up to the cap.
        let mut waited = 0;
        let mut waits = 0;
        while let LoadStep::Wait(delay) = load_step(waits, waited) {
            waited += i64::try_from(delay.as_secs()).unwrap();
            waits += 1;
            assert!(waits < 100, "the wait must end");
        }
        assert!(waited <= GATE_LOAD_CAP_SECS);
        assert!(waited > GATE_LOAD_CAP_SECS - 600, "{waited}");
        assert_eq!(load_step(waits, waited), LoadStep::CapReached);
    }

    #[test]
    fn a_gate_that_measured_nothing_climbs_the_ladder_but_never_past_ten_minutes() {
        let limits = AutonomyLimits::default();
        let minutes = |retries| unmeasured_gate_wait(&limits, retries).as_secs() / 60;
        assert_eq!((0..4).map(minutes).collect::<Vec<_>>(), [1, 5, 10, 10]);
    }

    const AT: &str = "2026-11-24T10:00:00+00:00";

    /// A spent landing ladder whose question is the decision `d-land`, stored in `status` with
    /// `origin`; `None` for either leaves the decision out (deleted).
    async fn spent_land_job(pool: &SqlitePool, decision: Option<(&str, &str)>) -> TreeJob {
        sqlx::query(
            "INSERT INTO work_nodes (id, root_id, parent_id, depth, kind, title, goal, status,
                                     tree_job_id, created_at, updated_at)
             VALUES ('root-1', 'root-1', NULL, 0, 'root', 'Root', 'goal', 'running', 'job-1', ?, ?)",
        )
        .bind(AT)
        .bind(AT)
        .execute(pool)
        .await
        .unwrap();
        if let Some((status, origin)) = decision {
            sqlx::query(
                "INSERT INTO decisions (id, tree_id, node_id, question, answer, origin, at, status)
                 VALUES ('d-land', 'job-1', 'root-1', 'q', 'x', ?, ?, ?)",
            )
            .bind(origin)
            .bind(AT)
            .bind(status)
            .execute(pool)
            .await
            .unwrap();
        }
        let mut manifest =
            super::super::model::Manifest::new("job-1", "feat/tree", "Ship it", "C:/p", &[]);
        manifest.extra.insert(
            LAND_ATTEMPTS_KEY.to_owned(),
            json!({ "count": LAND_ATTEMPTS, "at": AT, "reason": "r", "decision_id": "d-land" }),
        );
        manifest
            .extra
            .insert(FINAL_FIX_KEY.to_owned(), json!({ "count": 1 }));
        let job = TreeJob {
            id: "job-1".to_owned(),
            root_node_id: "root-1".to_owned(),
            project_id: None,
            feature_branch: Some("feat/tree".to_owned()),
            goal: "Ship it".to_owned(),
            state: "open".to_owned(),
            manifest,
            contract: None,
            created_at: AT.to_owned(),
            updated_at: AT.to_owned(),
        };
        store::save(pool, &job).await.unwrap();
        job
    }

    #[tokio::test]
    async fn a_conflict_gone_landing_does_not_consume_an_attempt_and_the_skip_is_bounded() {
        let pool = crate::testdb::fresh_pool().await;
        let mut job = spent_land_job(&pool, None).await;
        job.manifest.extra.remove(LAND_ATTEMPTS_KEY);
        let gone = format!(
            "{} (the merge conflicted)",
            super::super::landing::CONFLICT_GONE_PREFIX
        );
        let mut parks = Vec::new();

        for _ in 0..LAND_GONE_FREE {
            count_land_attempt(&pool, &mut job, &gone, &mut parks)
                .await
                .unwrap();
            assert!(land_record(&job).is_empty(), "no attempt is counted");
        }
        assert!(parks.is_empty());

        // Past the bound the same reason counts, so a looping row reaches the ladder.
        count_land_attempt(&pool, &mut job, &gone, &mut parks)
            .await
            .unwrap();
        assert_eq!(land_record(&job)["count"], json!(1));

        // A different failure always counts.
        count_land_attempt(&pool, &mut job, "the queue failed", &mut parks)
            .await
            .unwrap();
        assert_eq!(land_record(&job)["count"], json!(2));
    }

    #[tokio::test]
    async fn a_land_decision_closed_by_a_dropped_root_ends_the_landing_instead_of_asking_again() {
        let pool = crate::testdb::fresh_pool().await;
        let mut job = spent_land_job(&pool, Some(("closed", "agent"))).await;
        let mut root = super::super::model::Branch::new("root", &[], "backend", None);
        root.state = "dropped".to_owned();
        root.node_id = Some("root-1".to_owned());
        job.manifest.branches.insert("root".to_owned(), root);
        let mut parks = Vec::new();

        // Several ticks: the first ends the job, none mints a park.
        for _ in 0..3 {
            assert!(!land_allowed(&pool, &mut job, &mut parks).await.unwrap());
        }

        assert!(parks.is_empty(), "no new question: {parks:?}");
        assert_eq!(job.state, JOB_TERMINAL_STATE);
    }

    /// The cap's park as `ask_root` leaves it: the id only in `root_park`, not yet in the record.
    fn without_copied_id(job: &mut TreeJob, record_at: &str) {
        let mut record = land_record(job);
        record.remove("decision_id");
        record.insert("at".to_owned(), json!(record_at));
        job.manifest
            .extra
            .insert(LAND_ATTEMPTS_KEY.to_owned(), Value::Object(record));
        job.manifest
            .extra
            .insert(ROOT_PARK_KEY.to_owned(), json!({ "decision_id": "d-land" }));
    }

    #[tokio::test]
    async fn an_owner_answer_before_the_first_driver_tick_resets_the_land_allowance() {
        let pool = crate::testdb::fresh_pool().await;
        let mut job = spent_land_job(&pool, Some(("answered", "owner"))).await;
        without_copied_id(&mut job, AT);
        let mut parks = Vec::new();

        assert!(land_allowed(&pool, &mut job, &mut parks).await.unwrap());

        assert!(!job.manifest.extra.contains_key(LAND_ATTEMPTS_KEY));
        assert!(!job.manifest.extra.contains_key(FINAL_FIX_KEY));
        assert!(parks.is_empty(), "no duplicate question: {parks:?}");
    }

    #[tokio::test]
    async fn an_old_answered_root_park_does_not_reset_a_freshly_capped_count() {
        let pool = crate::testdb::fresh_pool().await;
        let mut job = spent_land_job(&pool, Some(("answered", "owner"))).await;
        // The count was reached after that park was answered.
        without_copied_id(&mut job, "2026-11-25T10:00:00+00:00");
        let mut parks = Vec::new();

        assert!(!land_allowed(&pool, &mut job, &mut parks).await.unwrap());

        assert_eq!(land_record(&job)["count"], json!(LAND_ATTEMPTS));
        assert_eq!(parks.len(), 1);
    }

    #[tokio::test]
    async fn only_an_owner_answer_gives_the_landing_ladder_back() {
        // Stale, deleted and automatically answered: the count stays and the owner is asked again.
        for decision in [
            Some(("obsolete", "owner")),
            None,
            Some(("answered", "auto")),
            Some(("answered", "driver")),
            Some(("answered", "auto_default")),
        ] {
            let pool = crate::testdb::fresh_pool().await;
            let mut job = spent_land_job(&pool, decision).await;
            let mut parks = Vec::new();
            assert!(!land_allowed(&pool, &mut job, &mut parks).await.unwrap());
            assert_eq!(
                land_record(&job)["count"],
                json!(LAND_ATTEMPTS),
                "{decision:?}"
            );
            assert!(
                job.manifest.extra.contains_key(FINAL_FIX_KEY),
                "{decision:?}"
            );
            assert_eq!(parks.len(), 1, "{decision:?}");
        }
        // An answer by hand is a fresh allowance, for the final fix too.
        for origin in ["owner", "shell"] {
            let pool = crate::testdb::fresh_pool().await;
            let mut job = spent_land_job(&pool, Some(("answered", origin))).await;
            let mut parks = Vec::new();
            assert!(land_allowed(&pool, &mut job, &mut parks).await.unwrap());
            assert!(
                !job.manifest.extra.contains_key(LAND_ATTEMPTS_KEY),
                "{origin}"
            );
            assert!(!job.manifest.extra.contains_key(FINAL_FIX_KEY), "{origin}");
            assert!(parks.is_empty(), "{origin}");
        }
    }
}
