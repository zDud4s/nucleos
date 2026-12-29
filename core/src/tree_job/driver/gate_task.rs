//! The gate task of one branch: started in a task of its own, one at a time per `(job, branch)`,
//! and its verdict recorded under the job's lock.

use std::collections::HashSet;
use std::sync::{Mutex as StdMutex, OnceLock};

use super::super::decisions;
use super::super::gate_queue::{self, Claim, classify};
use super::super::http::job_lock;
use super::{AppState, GateFn, GateVerdict, NotMeasured, regate};
use crate::execution::capacity_reserve;

/// `Branch.extra` key: unix seconds since the branch first asked for a turn, kept until a verdict
/// so that a restart or a "still running" re-queue does not send it to the back.
pub(super) const WAIT_SINCE: &str = "gate_wait_since";

/// The `(job, branch)` pairs whose gate is running in this process.
fn gating() -> &'static StdMutex<HashSet<(String, String)>> {
    static GATING: OnceLock<StdMutex<HashSet<(String, String)>>> = OnceLock::new();
    GATING.get_or_init(Default::default)
}

/// Whether a gate task is running in this process for the `(job, branch)` pair.
pub(in crate::tree_job) fn in_flight(job_id: &str, branch: &str) -> bool {
    gating()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .contains(&(job_id.to_owned(), branch.to_owned()))
}

/// Frees the `(job, branch)` pair when the gate task ends, however it ends.
struct GateGuard((String, String));

impl Drop for GateGuard {
    fn drop(&mut self) {
        gating()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .remove(&self.0);
    }
}

/// Starts the gate of one branch in a task of its own, unless one is already running for it. The
/// task records the verdict under the job's lock; the tick does not wait for it.
pub(super) fn spawn_gate(state: &AppState, gate: &GateFn, job_id: &str, branch: &str) {
    let key = (job_id.to_owned(), branch.to_owned());
    let fresh = gating()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .insert(key.clone());
    if !fresh {
        return;
    }
    let guard = GateGuard(key);
    let gate = gate.clone();
    let state = state.clone();
    let (job_id, branch) = (job_id.to_owned(), branch.to_owned());
    tokio::spawn(async move {
        // Ask the queue for a turn first (spec gates-sob-carga §4.2): while waiting, the branch
        // is `waiting_gate` and the gate future is not polled, so no bash/heavy.py is alive.
        set_reserved(&state).await;
        let claim = claim(&state, &job_id, &branch).await;
        // The head is read once the turn is held: it is the one the gate is about to measure.
        let (head, verdict) = gate_queue::with_turn(claim, async {
            let head = regate::head_to_measure(&state, &job_id, &branch).await;
            (head, gate(job_id.clone(), branch.clone()).await)
        })
        .await;
        record_verdict(&state, &job_id, &branch, head, verdict).await;
        // Freed first, so the pass the verdict queues does not see this gate as still in flight.
        drop(guard);
        crate::tree_job::advance_queue::enqueue(&job_id);
    });
}

/// A project with a capacity reserve of either kind (`reserved_gates >= 1` or `reserved_slots >= 1`)
/// gets a reserved gate turn: a reserved slot's finished leaf starves the same way a reserved
/// gate's does.
async fn set_reserved(state: &AppState) {
    let reserves = capacity_reserve::reservations(&state.pool).await;
    gate_queue::set_reserved(
        reserves
            .into_iter()
            .filter(|row| row.reserved_gates > 0 || row.reserved_slots > 0)
            .map(|row| row.project_id),
    );
}

/// The branch's claim on a turn, persisting when its wait started unless an earlier one stands.
async fn claim(state: &AppState, job_id: &str, branch: &str) -> Claim {
    let mut claim = Claim {
        key: (job_id.to_owned(), branch.to_owned()),
        class: gate_queue::GateClass::Owner,
        project: None,
        since: gate_queue::now_secs(),
    };
    let lock = job_lock(job_id);
    let _guard = lock.lock().await;
    let Ok(Some(mut job)) = super::super::store::load(&state.pool, job_id).await else {
        return claim;
    };
    claim.class = classify(
        job.feature_branch.as_deref().unwrap_or_default(),
        &job.goal,
        branch,
    );
    claim.project = job.project_id.clone();
    let Some(held) = job.manifest.branches.get_mut(branch) else {
        return claim;
    };
    if let Some(since) = held.extra.get(WAIT_SINCE).and_then(|v| v.as_u64()) {
        claim.since = since;
        return claim;
    }
    held.extra.insert(WAIT_SINCE.to_owned(), claim.since.into());
    if let Err(error) = super::super::store::update(&state.pool, &job).await {
        tracing::warn!(job = job_id, branch, %error, "could not persist the gate wait start");
    }
    claim
}

/// Forgets the wait start once the gate has its verdict; the caller holds the job's lock.
async fn forget_wait(state: &AppState, job_id: &str, branch: &str) {
    let Ok(Some(mut job)) = super::super::store::load(&state.pool, job_id).await else {
        return;
    };
    let held = job.manifest.branches.get_mut(branch);
    if held.is_some_and(|held| held.extra.remove(WAIT_SINCE).is_some())
        && let Err(error) = super::super::store::update(&state.pool, &job).await
    {
        tracing::warn!(job = job_id, branch, %error, "could not clear the gate wait start");
    }
}

/// Records the gate task's answer under the job's lock, then asks the park it may call for
/// outside it (`park` takes the lock itself).
async fn record_verdict(
    state: &AppState,
    job_id: &str,
    branch: &str,
    head: Option<String>,
    verdict: Result<GateVerdict, NotMeasured>,
) {
    if let Err(NotMeasured::Running(reason) | NotMeasured::Failed(reason)) = &verdict {
        tracing::warn!(job = job_id, branch, %reason, "the gate measured nothing");
    }
    let applied = {
        let lock = job_lock(job_id);
        let _guard = lock.lock().await;
        let measured = verdict.is_ok();
        if measured {
            regate::remember(state, job_id, branch, head).await;
        }
        let applied =
            crate::tree_job::retry::apply_gate_answer(&state.pool, job_id, branch, verdict).await;
        if measured && applied.is_ok() {
            forget_wait(state, job_id, branch).await;
        }
        applied
    };
    match applied {
        Ok(Some((node, question))) => {
            if let Err(error) = decisions::park_or_ask(&state.pool, job_id, &node, &question).await
            {
                tracing::warn!(job = job_id, branch, %error, "could not park the ungated branch");
            }
        }
        Ok(None) => {}
        Err(error) => {
            tracing::warn!(job = job_id, branch, %error, "could not record the gate verdict")
        }
    }
    // The verdict is what the branch's next step waits for: wake the driver instead of leaving the
    // step to the next sweep tick (up to a minute away).
    crate::conductor::sweep::wake();
}

#[cfg(test)]
#[path = "gate_task_tests.rs"]
mod tests;
