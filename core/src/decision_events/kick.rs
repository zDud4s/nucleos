//! Wake-ups of the decision trigger. Two independent signals, neither carries data:
//!
//! - [`notify`]: "a decision changed, run the detector now". Called by writers after commit; the
//!   periodic sweep makes it optional.
//! - [`subscribe`]: a `watch` of the highest `seq` the detector has published, for long-poll and
//!   SSE readers. Not the `nucleos_base::wake` channel: nothing there fires on a new decision.

use std::sync::LazyLock;

use tokio::sync::{Notify, watch};

static DETECTOR: LazyLock<Notify> = LazyLock::new(Notify::new);
static PUBLISHED: LazyLock<watch::Sender<i64>> = LazyLock::new(|| watch::channel(0).0);

/// Asks the detector to run now. `Notify` keeps one permit, so a burst collapses into one pass.
pub fn notify() {
    DETECTOR.notify_one();
}

/// Resolves once [`notify`] has been called since it last resolved.
pub async fn kicked() {
    DETECTOR.notified().await;
}

/// Records that events up to `seq` exist and wakes the readers waiting for news.
pub fn publish(seq: i64) {
    // Always a change, even for an equal `seq`: readers re-read the log, they do not trust the value.
    PUBLISHED.send_replace(seq);
}

/// A receiver whose `changed()` resolves when a later [`publish`] lands. Subscribe **before**
/// reading the log, so an event between the read and the wait is not missed.
pub fn subscribe() -> watch::Receiver<i64> {
    PUBLISHED.subscribe()
}
