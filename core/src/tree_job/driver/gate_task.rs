//! The gate task of one branch: started in a task of its own, one at a time per `(job, branch)`,
//! and its verdict recorded under the job's lock.

use std::collections::HashSet;
use std::sync::{Mutex as StdMutex, OnceLock};

use super::super::decisions;
use super::super::gate_queue::{self, acquire, classify};
use super::super::http::job_lock;
use super::{AppState, GateFn, GateVerdict, NotMeasured};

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
        let _guard = guard;
        // Ask the queue for a turn first (spec gates-sob-carga §4.2): while waiting, the branch
        // is `waiting_gate` and the gate future is not built, so no bash/heavy.py is alive.
        let class = match super::super::store::load(&state.pool, &job_id).await {
            Ok(Some(job)) => classify(
                job.feature_branch.as_deref().unwrap_or_default(),
                &job.goal,
                &branch,
            ),
            _ => gate_queue::GateClass::Owner,
        };
        let _permit = acquire((job_id.clone(), branch.clone()), class).await;
        let verdict = gate(job_id.clone(), branch.clone()).await;
        record_verdict(&state, &job_id, &branch, verdict).await;
    });
}

/// Records the gate task's answer under the job's lock, then asks the park it may call for
/// outside it (`park` takes the lock itself).
async fn record_verdict(
    state: &AppState,
    job_id: &str,
    branch: &str,
    verdict: Result<GateVerdict, NotMeasured>,
) {
    if let Err(NotMeasured::Running(reason) | NotMeasured::Failed(reason)) = &verdict {
        tracing::warn!(job = job_id, branch, %reason, "the gate measured nothing");
    }
    let applied = {
        let lock = job_lock(job_id);
        let _guard = lock.lock().await;
        crate::tree_job::retry::apply_gate_answer(&state.pool, job_id, branch, verdict).await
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
