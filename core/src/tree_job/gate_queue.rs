//! Admission of tree gates (spec gates-sob-carga §4.2, G2): at most `max_inflight` branches hold a
//! turn to build and submit a gate; the rest wait here with no process alive, ordered by priority
//! with ageing. A gate waiting on its verify ticket holds no turn.

use std::collections::{BTreeSet, HashMap};
use std::future::Future;
use std::sync::{Mutex as StdMutex, MutexGuard, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};

use tokio::sync::oneshot;

/// Default for `gates.max_inflight`.
pub(super) const DEFAULT_MAX_INFLIGHT: usize = 3;
/// A waiter gains one priority level per this many seconds waited, so a lower class is not starved.
pub(super) const AGE_STEP_SECS: u64 = 600;

/// Queue classes, highest first (lower number wins).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum GateClass {
    /// A conflict resolution that blocks the land.
    Conflict = 0,
    /// Work the owner marked `infra` (broker, DB, daemon).
    Infra = 1,
    /// A tree the owner launched.
    Owner = 2,
    /// A tree opened by an automatic ticket.
    Ticket = 3,
}

/// Class of a branch's gate from the names the manifest holds.
pub(super) fn classify(feature_branch: &str, goal: &str, branch: &str) -> GateClass {
    let b = branch.to_ascii_lowercase();
    if b.contains("resolver") || b.contains("conflict") {
        GateClass::Conflict
    } else if goal.trim_start().to_ascii_lowercase().starts_with("infra") || b.starts_with("infra")
    {
        GateClass::Infra
    } else if feature_branch.to_ascii_lowercase().contains("ticket-") {
        GateClass::Ticket
    } else {
        GateClass::Owner
    }
}

struct Waiter {
    id: u64,
    key: (String, String),
    class: GateClass,
    project: Option<String>,
    /// When the branch started waiting, unix seconds; kept across re-queues and restarts.
    since_secs: u64,
    wake: oneshot::Sender<()>,
}

/// The queue proper, with time passed in so ordering and ageing are testable.
pub(super) struct Queue {
    max: usize,
    inflight: usize,
    next_id: u64,
    waiting: Vec<Waiter>,
    /// Projects with a turn of their own, at most `max - 1` of them.
    reserved: BTreeSet<String>,
    /// Turns held per project.
    running: HashMap<Option<String>, usize>,
}

impl Queue {
    pub(super) fn new(max: usize) -> Self {
        Self {
            max: max.max(1),
            inflight: 0,
            next_id: 0,
            waiting: Vec::new(),
            reserved: BTreeSet::new(),
            running: HashMap::new(),
        }
    }

    /// Effective rank (lower runs first): the class minus one level per `AGE_STEP_SECS` waited.
    fn rank(w: &Waiter, now: u64) -> i64 {
        let aged = (now.saturating_sub(w.since_secs) / AGE_STEP_SECS) as i64;
        w.class as i64 - aged
    }

    /// Gives each of `projects` one turn the others cannot take, held even while it has nothing to
    /// gate: a turn lasts only a submission, so an idle one costs little. Clamped like the verify
    /// reserves (`capacity_reserve::compute`): by ascending project id, `max - 1` in total at most.
    pub(super) fn set_reserved(&mut self, projects: impl IntoIterator<Item = String>, now: u64) {
        let ordered: BTreeSet<String> = projects.into_iter().collect();
        self.reserved = ordered.into_iter().take(self.max - 1).collect();
        self.grant(now);
    }

    /// Asks for a turn; the receiver fires when the gate may start (at once if one is free).
    pub(super) fn enqueue_as(
        &mut self,
        key: (String, String),
        class: GateClass,
        project: Option<String>,
        since_secs: u64,
        now: u64,
    ) -> oneshot::Receiver<()> {
        let (wake, rx) = oneshot::channel();
        self.next_id += 1;
        self.waiting.push(Waiter {
            id: self.next_id,
            key,
            class,
            project,
            since_secs,
            wake,
        });
        self.grant(now);
        rx
    }

    /// A turn of `project` ended: frees it and starts the best waiters.
    pub(super) fn release_of(&mut self, project: &Option<String>, now: u64) {
        self.inflight = self.inflight.saturating_sub(1);
        if let Some(held) = self.running.get_mut(project) {
            *held = held.saturating_sub(1);
        }
        self.grant(now);
    }

    #[cfg(test)]
    pub(super) fn enqueue(
        &mut self,
        key: (String, String),
        class: GateClass,
        now: u64,
    ) -> oneshot::Receiver<()> {
        self.enqueue_as(key, class, None, now, now)
    }

    #[cfg(test)]
    pub(super) fn release(&mut self, now: u64) {
        self.release_of(&None, now);
    }

    /// Drops a waiter that went away before its turn.
    pub(super) fn cancel(&mut self, key: &(String, String)) {
        self.waiting.retain(|w| &w.key != key);
    }

    /// Withdraws a waiter whose task went away. A turn granted to it and never picked up is given
    /// back: nothing else would ever release it.
    pub(super) fn abandon(
        &mut self,
        key: &(String, String),
        project: &Option<String>,
        rx: &mut oneshot::Receiver<()>,
        now: u64,
    ) {
        if rx.try_recv().is_ok() {
            self.release_of(project, now);
        } else {
            self.cancel(key);
        }
    }

    /// Whether a turn is free for `project` once the unused reserves of others are set aside.
    fn eligible(&self, project: &Option<String>) -> bool {
        let held_back = self
            .reserved
            .iter()
            .filter(|r| project.as_ref() != Some(*r))
            .filter(|r| {
                self.running
                    .get(&Some((*r).clone()))
                    .is_none_or(|held| *held == 0)
            })
            .count();
        self.inflight + held_back < self.max
    }

    fn grant(&mut self, now: u64) {
        loop {
            let best = self
                .waiting
                .iter()
                .enumerate()
                .filter(|(_, w)| self.eligible(&w.project))
                .min_by_key(|(_, w)| (Self::rank(w, now), w.since_secs, w.id))
                .map(|(i, _)| i);
            let Some(best) = best else { return };
            let w = self.waiting.remove(best);
            // A receiver dropped meanwhile does not take a turn.
            if w.wake.send(()).is_ok() {
                self.inflight += 1;
                *self.running.entry(w.project).or_default() += 1;
            }
        }
    }

    #[cfg(test)]
    pub(super) fn inflight(&self) -> usize {
        self.inflight
    }

    #[cfg(test)]
    pub(super) fn waiting_keys(&self) -> std::collections::HashSet<(String, String)> {
        self.waiting.iter().map(|w| w.key.clone()).collect()
    }
}

/// Unix seconds, so a wait start persisted before a restart still compares.
pub(super) fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

fn max_inflight() -> usize {
    std::env::var("NUCLEOS_GATE_MAX_INFLIGHT")
        .ok()
        .and_then(|v| v.trim().parse::<usize>().ok())
        .filter(|n| *n >= 1)
        .unwrap_or(DEFAULT_MAX_INFLIGHT)
}

fn with<R>(f: impl FnOnce(&mut Queue) -> R) -> R {
    static Q: OnceLock<StdMutex<Queue>> = OnceLock::new();
    let q = Q.get_or_init(|| StdMutex::new(Queue::new(max_inflight())));
    f(&mut q.lock().unwrap_or_else(|p| p.into_inner()))
}

/// Applies the projects that hold a reserved turn to the daemon's queue.
pub(super) fn set_reserved(projects: impl IntoIterator<Item = String>) {
    with(|q| q.set_reserved(projects, now_secs()));
}

/// Holds a gate turn; frees it on drop.
pub(super) struct GatePermit(Option<String>);

impl Drop for GatePermit {
    fn drop(&mut self) {
        with(|q| q.release_of(&self.0, now_secs()));
    }
}

/// Withdraws the request if the waiting task is dropped before it takes its turn.
struct WaitGuard {
    key: (String, String),
    project: Option<String>,
    rx: oneshot::Receiver<()>,
    armed: bool,
}

impl Drop for WaitGuard {
    fn drop(&mut self) {
        if self.armed {
            with(|q| q.abandon(&self.key, &self.project, &mut self.rx, now_secs()));
        }
    }
}

/// Who is asking for a turn, and since when (unix seconds).
#[derive(Clone)]
pub(super) struct Claim {
    pub(super) key: (String, String),
    pub(super) class: GateClass,
    pub(super) project: Option<String>,
    pub(super) since: u64,
}

/// Waits for a turn. While it waits the branch is `waiting_gate`: no process exists for it.
pub(super) async fn acquire(claim: Claim) -> GatePermit {
    let Claim {
        key,
        class,
        project,
        since,
    } = claim;
    let rx = with(|q| q.enqueue_as(key.clone(), class, project.clone(), since, now_secs()));
    let mut guard = WaitGuard {
        key,
        project: project.clone(),
        rx,
        armed: true,
    };
    if guard.rx.try_recv().is_err() {
        let (job, branch) = &guard.key;
        tracing::info!(%job, %branch, "gate waiting for a turn");
        // The sender is only dropped by `cancel`, which this guard alone calls.
        let _ = (&mut guard.rx).await;
        let waited_secs = now_secs().saturating_sub(since);
        let (job, branch) = &guard.key;
        tracing::info!(%job, %branch, waited_secs, "gate got its turn");
    }
    guard.armed = false;
    GatePermit(project)
}

/// The turn of the gate running in this task, given up while it waits on a ticket.
struct Turn {
    claim: Claim,
    permit: StdMutex<Option<GatePermit>>,
}

impl Turn {
    fn slot(&self) -> MutexGuard<'_, Option<GatePermit>> {
        self.permit.lock().unwrap_or_else(|p| p.into_inner())
    }
}

tokio::task_local! {
    static TURN: Turn;
}

/// Runs a gate holding a turn, which `off_turn` and `retake_turn` inside it can move.
pub(super) async fn with_turn<F: Future>(claim: Claim, gate: F) -> F::Output {
    let permit = StdMutex::new(Some(acquire(claim.clone()).await));
    TURN.scope(Turn { claim, permit }, gate).await
}

/// Runs `wait` without this task's turn. Outside `with_turn` it only runs `wait`.
pub(super) async fn off_turn<F: Future>(wait: F) -> F::Output {
    let held = TURN.try_with(|t| t.slot().take()).ok().flatten();
    drop(held);
    wait.await
}

/// Takes the turn back, at the original age, if `off_turn` gave it up.
pub(super) async fn retake_turn() {
    let missing = TURN.try_with(|t| t.slot().is_none().then(|| t.claim.clone()));
    let Ok(Some(claim)) = missing else { return };
    let permit = acquire(claim).await;
    TURN.with(|t| *t.slot() = Some(permit));
}

/// Unix seconds since which `(job, branch)` has been waiting; `Some` only while queued for a turn.
pub(super) fn waiting_since(job: &str, branch: &str) -> Option<i64> {
    with(|q| {
        q.waiting
            .iter()
            .find(|w| w.key.0 == job && w.key.1 == branch)
            .and_then(|w| i64::try_from(w.since_secs).ok())
    })
}

#[cfg(test)]
#[path = "gate_queue_tests.rs"]
mod tests;
