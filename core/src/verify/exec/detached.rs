//! Running a brokered unit as a detached job ([`job`]), and taking back after a restart the jobs
//! the last daemon left: a live one is followed, a finished one adopted.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::gate::ArgvOutcome;
use crate::verify::broker::{runs_gates_script, unit_argv_for, unit_broker_wait};
use crate::verify::broker_slots;
use crate::verify::runs::{self as verify_runs, Claimed};
use crate::warm;

use super::{Executor, QUEUE_GATE_WALL_CAP, Reservation, conclude, gate_reserve, job, stall};

/// How one unit's process is watched and bounded.
pub(super) struct Plan {
    pub(super) watch: Arc<stall::StallWatch>,
    /// Which runner the unit's caller asks for.
    pub(super) mode: crate::sandbox::RunMode,
    /// The ceiling on the process, counted from its start.
    pub(super) wall: Duration,
}

pub(super) async fn plan(
    executor: &Executor,
    claimed: &Claimed,
    argv: &[String],
    broker_wait: Option<u64>,
) -> Plan {
    let mut timeout_ms = if claimed.timeout_ms > 0 {
        u64::try_from(claimed.timeout_ms).unwrap_or(u64::MAX)
    } else {
        executor.limits.unit_timeout_seconds().saturating_mul(1000)
    };
    let history = verify_runs::durations_like(&executor.pool, claimed.id)
        .await
        .unwrap_or_default();
    let watch = Arc::new(stall::StallWatch::new(
        stall::limits(
            executor.config.stall_window_seconds,
            Duration::from_millis(timeout_ms),
            history,
        ),
        executor
            .machine_root
            .as_deref()
            .and_then(|root| stall::open_log(root, claimed.id, argv, &claimed.worktree)),
        Instant::now(),
    ));
    watch.set_command(crate::verify::broker_wait::track(
        &claimed.worktree,
        claimed.id,
    ));
    // The finished logs of `gates.sh` are what a running step is compared with.
    watch.set_gate_logs(
        crate::tree_job::open::dev_home()
            .join("scratch")
            .join("gate-logs"),
    );
    if let Some(wait) = broker_wait {
        // Queue time inside the broker is not the unit's own run time (`broker_queue_wait_secs`).
        timeout_ms = timeout_ms.saturating_add(wait.saturating_mul(1000));
    }
    // Post-merge and idle-probe units run in the owner's integration checkout (queue gate); every
    // other unit measures a run's own worktree.
    let mode = match claimed.requested_by.as_str() {
        verify_runs::REQUESTED_BY_POSTGATE | verify_runs::REQUESTED_BY_PROBE => {
            crate::sandbox::RunMode::QueueGate
        }
        _ => crate::sandbox::RunMode::RunGate,
    };
    // The unit's timeout is the runner's own. A queue-gate unit is judged by the stall watch
    // instead, so only the backstop applies to it.
    let wall = if matches!(mode, crate::sandbox::RunMode::QueueGate) {
        QUEUE_GATE_WALL_CAP
    } else {
        Duration::from_millis(timeout_ms)
    };
    Plan { watch, mode, wall }
}

/// Runs `argv` as the detached job of the unit, its identity persisted before it starts. Gives the
/// reservation back when no job can be kept, for the caller to run the unit as a plain child.
pub(super) async fn run(
    executor: &Executor,
    claimed: &Claimed,
    reservation: Reservation,
    argv: &[String],
    env: &[(String, String)],
    plan: &Plan,
    via_broker: bool,
) -> Option<Reservation> {
    let Some(root) = executor.machine_root.as_deref() else {
        return Some(reservation);
    };
    let base = match job::new_base(root, claimed.id) {
        Ok(base) => base,
        Err(error) => {
            tracing::warn!(%error, id = claimed.id, "verify executor: cannot keep a unit's job");
            return Some(reservation);
        }
    };
    let recorded =
        verify_runs::set_job(&executor.writes(), claimed.id, &base.to_string_lossy()).await;
    if let Err(error) = recorded {
        tracing::warn!(%error, id = claimed.id, "verify executor: cannot record a unit's job");
        return Some(reservation);
    }
    match job::spawn(&base, argv, Path::new(&claimed.worktree), env).await {
        Ok(()) => {
            follow(
                executor,
                claimed.id,
                reservation,
                &base,
                plan,
                true,
                via_broker,
            )
            .await
        }
        Err(error) => {
            // A keeper that was only slow to report must not outlive the attempt.
            job::kill(&base);
            let outcome = ArgvOutcome {
                exit_code: None,
                tail: String::new(),
                duration: Duration::ZERO,
                timed_out: false,
                error: Some(format!("failed to start gate command: {error}")),
            };
            conclude::conclude(
                executor,
                claimed.id,
                reservation,
                outcome,
                &plan.watch,
                true,
                via_broker,
            )
            .await;
            job::discard(&base);
        }
    }
    None
}

/// Follows the job at `base` to the unit's end.
async fn follow(
    executor: &Executor,
    id: i64,
    reservation: Reservation,
    base: &Path,
    plan: &Plan,
    behind_broker: bool,
    via_broker: bool,
) {
    let cancel = Arc::clone(&reservation.cancel);
    let ran = tokio::select! {
        ran = job::follow(base, plan.wall, plan.watch.clone()) => Some(ran),
        () = cancel.notified() => None,
    };
    match ran {
        // The canceller has already closed the row (`verify/cancel.rs`).
        None => {
            job::kill(base);
            drop(reservation);
        }
        // Gone with no result: an interruption, under the same bound as a restart's.
        Some(None) => {
            if let Err(error) = verify_runs::requeue_lost(&executor.writes(), id).await {
                tracing::warn!(%error, id, "verify executor: cannot requeue a lost job");
            }
            drop(reservation);
        }
        Some(Some(outcome)) => {
            conclude::conclude(
                executor,
                id,
                reservation,
                outcome,
                &plan.watch,
                behind_broker,
                via_broker,
            )
            .await;
        }
    }
    job::discard(base);
}

/// Takes back every `running` row with a job: each holds its broker slot and warm dir again, as
/// when it started. Runs before the first scheduling pass, so the reaper finds them live.
pub(super) async fn reattach(executor: &Arc<Executor>) {
    let jobs = match verify_runs::running_jobs(&executor.pool).await {
        Ok(jobs) => jobs,
        Err(error) => {
            tracing::warn!(%error, "verify executor: cannot read the jobs to reattach");
            return;
        }
    };
    if jobs.is_empty() {
        return;
    }
    let urgent = broker_slots::urgent_units(&executor.pool).await;
    for (claimed, base) in jobs {
        let id = claimed.id;
        {
            let mut state = executor.lock();
            if !state.live.insert(id) {
                continue;
            }
            state.brokered_units += 1;
            state
                .admission
                .hand_over(id, runs_gates_script(&claimed.argv), urgent.contains(&id));
            gate_reserve::add(&mut state.brokered_by_project, &claimed.project_id);
        }
        let mut reservation = Reservation {
            executor: Arc::clone(executor),
            cancel: executor.cancels.register(id),
            id,
            weight: 0,
            brokered: true,
            project: claimed.project_id.clone(),
            dirs: Vec::new(),
            queued: Vec::new(),
            _admission: None,
        };
        hold_warm_dir(executor, &claimed, &mut reservation).await;
        tracing::info!(id, "verify executor: reattached a unit after a restart");
        tokio::spawn(resume(
            Arc::clone(executor),
            claimed,
            reservation,
            PathBuf::from(base),
        ));
    }
}

async fn hold_warm_dir(executor: &Executor, claimed: &Claimed, reservation: &mut Reservation) {
    let (Some(root), Some(project)) = (&executor.warm_home, &claimed.project_id) else {
        return;
    };
    let Ok(dir) = warm::worktree_dir(root, project, Path::new(&claimed.worktree)) else {
        return;
    };
    // Not reset: the running job may already have written its marker.
    match warm::StartMarker::new(root, project, claimed.id) {
        Ok(marker) => reservation.hold_dir_queued(dir, marker).await,
        Err(_) => reservation.hold_dir(dir).await,
    }
}

async fn resume(
    executor: Arc<Executor>,
    claimed: Claimed,
    reservation: Reservation,
    base: PathBuf,
) {
    let worktree = Path::new(&claimed.worktree);
    let prefix = &executor.config.broker_prefix;
    let broker_wait = unit_broker_wait(prefix, &claimed.argv, worktree, claimed.id);
    let (argv, via_broker) = unit_argv_for(prefix, &claimed.argv, worktree, claimed.id, false);
    let plan = plan(&executor, &claimed, &argv, broker_wait).await;
    follow(
        &executor,
        claimed.id,
        reservation,
        &base,
        &plan,
        broker_wait.is_some(),
        via_broker,
    )
    .await;
}
