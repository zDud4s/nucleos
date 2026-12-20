//! The decision trigger: an append-only, persistent log of `decision.created` and
//! `decision.answered` events, with a monotonic `seq`.
//!
//! # Invariant: the trigger does not know actions
//!
//! Nothing in this module (or in `detector`, `store`, `kick`) imports `session_wake`,
//! `owner_notice`, `auto_default` or any delivery channel. The trigger records *that* a decision
//! appeared or was answered; what happens next is the business of subscribers, which read the log
//! on their own. Adding an action never touches the trigger, and removing one never loses an event.
//!
//! # Where events come from
//!
//! [`detector`] compares the `decisions` table with the last event logged for each decision and
//! emits the difference, so a path that skips the common writers (or `UPDATE`s a decision back to
//! `open`, as `park` does for a reused fence id) is still seen. Writers call [`kick::notify`] after
//! their commit to get the event in well under a second; the periodic sweep (5 s by default,
//! `NUCLEOS_DECISION_EVENTS_SWEEP_SECS`) is the safety net, so a forgotten kick costs latency only.
//! Decisions that become `obsolete` or are deleted emit no event in v1. A decision answered
//! before its `created` was ever logged emits no `answered` either: the log reflects observed
//! states, not every `UPDATE`.
//!
//! # Subscriber contract
//!
//! A subscriber has a **name** and a **cursor** (`decision_event_cursors`, see [`store::cursor`]
//! and [`store::advance`]).
//!
//! 1. Read `seq > cursor` with [`store::read_since`] (filters: `owner_only`, `kinds`).
//! 2. Handle each event; only **after** handling it, [`store::advance`] the cursor to its `seq`
//!    (at-least-once: the action must be idempotent per `decision_id` + `event`).
//! 3. A failing subscriber does not advance its cursor and retries with its own backoff. It does
//!    not touch the log, the detector or other subscribers' cursors.
//! 4. With no subscriber the log still grows and is pruned (30 days **and** at least the last 5000
//!    events; never above the lowest cursor touched in the last 30 days, see [`store::prune`]).
//!    The detector's own watermark (`detector`) is not a subscriber cursor.
//!
//! Waiting for news (long-poll, SSE) uses [`store::wait_for_events`], woken by the detector
//! through [`kick::subscribe`].
//!
//! Public API: [`store::read_since`], [`store::wait_for_events`], [`store::latest_seq`],
//! [`store::cursor`], [`store::advance`], [`store::prune`], [`kick::notify`], [`kick::subscribe`],
//! [`detector::run_once`], [`detector::spawn`], [`Event`], [`Filter`], [`Page`].

pub mod detector;
pub mod kick;
pub mod store;

#[cfg(test)]
mod tests;

pub use store::{Event, Filter, Page};

/// `event` of a decision that appeared (or was reopened).
pub const CREATED: &str = "decision.created";
/// `event` of a decision that was answered.
pub const ANSWERED: &str = "decision.answered";
/// `event` of a decision a triage run classified: it carries the class and the proposed answer.
/// It is not a state of the decision, so the detector's "last event" lookups skip it.
pub const TRIAGED: &str = "decision.triaged";

static HOLD_SECS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// How long the detector holds back the `decision.created` of a decision whose triage has not
/// settled (0 = never hold, the default). Set by the triage worker when it starts.
pub fn set_triage_hold_secs(secs: u64) {
    HOLD_SECS.store(secs, std::sync::atomic::Ordering::Relaxed);
}

pub(crate) fn triage_hold_secs() -> u64 {
    HOLD_SECS.load(std::sync::atomic::Ordering::Relaxed)
}
