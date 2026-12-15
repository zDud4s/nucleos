//! A per-run event hub: a waiter on one run sleeps on a `Notify` keyed by the run id and the
//! writer of a status transition wakes it after the commit, so a wait costs reads proportional to
//! transitions, not to (waiters x poll frequency). A long safety poll stays as the net for a wake
//! that was missed (a writer that does not call `wake`, a daemon restart).

use std::collections::HashMap;
use std::sync::{Arc, LazyLock, Mutex};
use std::time::Duration;

use tokio::sync::Notify;

/// The safety poll: a waiter re-reads the run at least this often even if nobody woke it.
#[cfg(not(test))]
pub(crate) const SAFETY_POLL: Duration = Duration::from_secs(30);
#[cfg(test)]
pub(crate) const SAFETY_POLL: Duration = Duration::from_millis(150);

static HUB: LazyLock<Mutex<HashMap<i64, Arc<Notify>>>> = LazyLock::new(Default::default);

fn entry(run_id: i64) -> Arc<Notify> {
    let mut hub = HUB.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    hub.entry(run_id).or_default().clone()
}

/// Wakes every waiter of `run_id`. Call it after the status write has committed. A run nobody
/// waits on costs nothing: no entry is created.
pub(crate) fn wake(run_id: i64) {
    let notify = HUB
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .get(&run_id)
        .cloned();
    if let Some(notify) = notify {
        notify.notify_waiters();
    }
}

/// A registration on one run. Create it BEFORE the read the caller decides on, so a transition
/// between the read and the wait is not lost.
pub(crate) struct Waiter {
    run_id: i64,
    notify: Arc<Notify>,
}

impl Waiter {
    pub(crate) fn new(run_id: i64) -> Self {
        Self {
            run_id,
            notify: entry(run_id),
        }
    }

    /// Resolves on the next `wake`, or after `safety`. True when woken, false when the safety
    /// poll fired.
    pub(crate) async fn changed(&self, safety: Duration) -> bool {
        let notified = self.notify.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();
        tokio::time::timeout(safety, notified).await.is_ok()
    }
}

impl Drop for Waiter {
    fn drop(&mut self) {
        let mut hub = HUB.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        // Only the hub and this waiter hold it: nobody else is left, so the entry goes.
        if hub
            .get(&self.run_id)
            .is_some_and(|notify| Arc::strong_count(notify) <= 2)
        {
            hub.remove(&self.run_id);
        }
    }
}

/// Calls `read` until it yields `Some`, sleeping on the run's hub between reads and re-reading at
/// least every `SAFETY_POLL`. The read runs once before the first wait.
// No caller yet: the three sites G14 names (brief.rs, job.rs, decisions_view.rs) read a run's
// status once and hold no wait loop to convert.
#[allow(dead_code)]
pub(crate) async fn wait_until<T, F, Fut>(run_id: i64, mut read: F) -> T
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Option<T>>,
{
    let waiter = Waiter::new(run_id);
    loop {
        if let Some(done) = read().await {
            return done;
        }
        waiter.changed(SAFETY_POLL).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[tokio::test]
    async fn a_waiter_wakes_on_a_transition_without_the_safety_poll() {
        let id = 9_000_001;
        let waiter = Waiter::new(id);
        let started = tokio::time::Instant::now();
        let woken = tokio::spawn(async move { waiter.changed(Duration::from_secs(30)).await });
        tokio::time::sleep(Duration::from_millis(20)).await;
        wake(id);
        assert!(woken.await.unwrap(), "woken, not timed out");
        assert!(started.elapsed() < Duration::from_secs(5));
    }

    #[tokio::test]
    async fn the_safety_poll_still_fires_when_nobody_wakes() {
        let waiter = Waiter::new(9_000_002);
        assert!(!waiter.changed(Duration::from_millis(50)).await);
    }

    #[tokio::test]
    async fn wait_until_rereads_on_the_safety_poll_and_drops_its_entry() {
        let id = 9_000_003;
        let reads = Arc::new(AtomicUsize::new(0));
        let counter = reads.clone();
        let got = wait_until(id, move || {
            let n = counter.fetch_add(1, Ordering::SeqCst) + 1;
            async move { (n >= 3).then_some(n) }
        })
        .await;
        assert_eq!(got, 3);
        assert!(HUB.lock().unwrap().get(&id).is_none(), "entry is dropped");
    }
}
