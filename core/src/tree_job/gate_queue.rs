//! Admission of tree gates (spec gates-sob-carga §4.2, G2): at most `max_inflight` branches have a
//! gate in progress; the rest wait here with no process alive, ordered by priority with ageing.

use std::collections::HashSet;
use std::sync::{Mutex as StdMutex, OnceLock};
use std::time::Instant;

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
    since_secs: u64,
    wake: oneshot::Sender<()>,
}

/// The queue proper, with time passed in so ordering and ageing are testable.
pub(super) struct Queue {
    max: usize,
    inflight: usize,
    next_id: u64,
    waiting: Vec<Waiter>,
}

impl Queue {
    pub(super) fn new(max: usize) -> Self {
        Self {
            max: max.max(1),
            inflight: 0,
            next_id: 0,
            waiting: Vec::new(),
        }
    }

    /// Effective rank (lower runs first): the class minus one level per `AGE_STEP_SECS` waited.
    fn rank(w: &Waiter, now: u64) -> i64 {
        let aged = (now.saturating_sub(w.since_secs) / AGE_STEP_SECS) as i64;
        w.class as i64 - aged
    }

    /// Asks for a turn; the receiver fires when the gate may start (at once if a slot is free).
    pub(super) fn enqueue(
        &mut self,
        key: (String, String),
        class: GateClass,
        now: u64,
    ) -> oneshot::Receiver<()> {
        let (wake, rx) = oneshot::channel();
        self.next_id += 1;
        self.waiting.push(Waiter {
            id: self.next_id,
            key,
            class,
            since_secs: now,
            wake,
        });
        self.grant(now);
        rx
    }

    /// A gate ended: frees its slot and starts the best waiters.
    pub(super) fn release(&mut self, now: u64) {
        self.inflight = self.inflight.saturating_sub(1);
        self.grant(now);
    }

    /// Drops a waiter that went away before its turn.
    pub(super) fn cancel(&mut self, key: &(String, String)) {
        self.waiting.retain(|w| &w.key != key);
    }

    fn grant(&mut self, now: u64) {
        while self.inflight < self.max && !self.waiting.is_empty() {
            let best = self
                .waiting
                .iter()
                .enumerate()
                .min_by_key(|(_, w)| (Self::rank(w, now), w.id))
                .map(|(i, _)| i)
                .unwrap_or(0);
            let w = self.waiting.remove(best);
            // A receiver dropped meanwhile does not take a slot.
            if w.wake.send(()).is_ok() {
                self.inflight += 1;
            }
        }
    }

    #[cfg(test)]
    pub(super) fn inflight(&self) -> usize {
        self.inflight
    }

    pub(super) fn waiting_keys(&self) -> HashSet<(String, String)> {
        self.waiting.iter().map(|w| w.key.clone()).collect()
    }
}

fn now_secs() -> u64 {
    static START: OnceLock<Instant> = OnceLock::new();
    START.get_or_init(Instant::now).elapsed().as_secs()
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

/// Holds a gate slot; frees it on drop.
pub(super) struct GatePermit;

impl Drop for GatePermit {
    fn drop(&mut self) {
        with(|q| q.release(now_secs()));
    }
}

/// Removes a still-waiting entry if the waiting task is dropped.
struct WaitGuard((String, String), bool);

impl Drop for WaitGuard {
    fn drop(&mut self) {
        if self.1 {
            with(|q| q.cancel(&self.0));
        }
    }
}

/// Waits for a turn. While it waits the branch is `waiting_gate`: no process exists for it.
pub(super) async fn acquire(key: (String, String), class: GateClass) -> GatePermit {
    let rx = with(|q| q.enqueue(key.clone(), class, now_secs()));
    let mut guard = WaitGuard(key, true);
    // The sender is only dropped by `cancel`, which this guard alone calls.
    let _ = rx.await;
    guard.1 = false;
    GatePermit
}

/// Whether `(job, branch)` is waiting for its turn (state `waiting_gate`).
#[allow(dead_code)]
pub(super) fn is_waiting_gate(job: &str, branch: &str) -> bool {
    with(|q| {
        q.waiting_keys()
            .contains(&(job.to_owned(), branch.to_owned()))
    })
}

#[cfg(test)]
#[path = "gate_queue_tests.rs"]
mod tests;
