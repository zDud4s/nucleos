//! A process-wide, priority-aware gate in front of every local-model (Ollama) call.
//!
//! The local model is one GPU. Interactive work (a chat turn, a voice cleanup, a map intent) must
//! never queue behind a batch job, and a batch job must never keep generating while a person waits.
//! So: interactive calls register and proceed at once (Ollama queues them itself); background calls
//! run one at a time, start only when no interactive call is active and a short grace has passed
//! since the last one ended, and are DROPPED mid-flight when an interactive call registers.
//! Dropping the request future closes the connection, which makes Ollama stop generating.
//!
//! Priority comes from a task-local. A background loop wraps its body in [`background`]; anything
//! that does not is interactive, the safe default.

use std::future::Future;
use std::io;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

use tokio::sync::{Notify, Semaphore, watch};
use tokio::time::Instant;

/// How long after the last interactive call ended a background call may still not start, so the
/// next round of a multi-round chat turn (or the next voice chunk) is not beaten to the model.
pub const BACKGROUND_GRACE: Duration = Duration::from_secs(2);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Priority {
    Interactive,
    Background,
}

tokio::task_local! {
    static PRIORITY: Priority;
}

/// The priority of the current task; `Interactive` when none was set.
pub fn current_priority() -> Priority {
    PRIORITY.try_with(|p| *p).unwrap_or(Priority::Interactive)
}

/// Runs `fut` with every gated call inside it marked background.
pub async fn background<F: Future>(fut: F) -> F::Output {
    PRIORITY.scope(Priority::Background, fut).await
}

/// The marker inside the error a preempted background call returns.
#[derive(Debug)]
pub struct Preempted;

impl std::fmt::Display for Preempted {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("local model call preempted by an interactive call")
    }
}

impl std::error::Error for Preempted {}

#[cfg(test)]
pub(crate) fn preempted_error() -> io::Error {
    preempted()
}

fn preempted() -> io::Error {
    io::Error::new(io::ErrorKind::Interrupted, Preempted)
}

/// True when `error` is the preemption error: the call was dropped before it finished and the work
/// should be retried later. It is neither a timeout nor an endpoint failure.
pub fn is_preempted(error: &io::Error) -> bool {
    error.kind() == io::ErrorKind::Interrupted
        && error.get_ref().is_some_and(|inner| inner.is::<Preempted>())
}

pub struct Gate {
    grace: Duration,
    /// Interactive calls in flight.
    active: AtomicUsize,
    /// Pinged whenever `active` drops.
    idle: Notify,
    last_end: Mutex<Option<Instant>>,
    /// One background call at a time.
    background_slot: Semaphore,
    /// Bumped each time an interactive call registers; in-flight background calls watch it.
    epoch: watch::Sender<u64>,
}

struct InteractiveGuard<'a>(&'a Gate);

impl Drop for InteractiveGuard<'_> {
    fn drop(&mut self) {
        *self.0.last_end.lock().unwrap_or_else(|e| e.into_inner()) = Some(Instant::now());
        self.0.active.fetch_sub(1, Ordering::SeqCst);
        self.0.idle.notify_waiters();
    }
}

impl Gate {
    pub fn new(grace: Duration) -> Self {
        Self {
            grace,
            active: AtomicUsize::new(0),
            idle: Notify::new(),
            last_end: Mutex::new(None),
            background_slot: Semaphore::new(1),
            epoch: watch::channel(0).0,
        }
    }

    /// Runs one model call at `priority`.
    pub async fn run<T>(
        &self,
        priority: Priority,
        fut: impl Future<Output = io::Result<T>>,
    ) -> io::Result<T> {
        match priority {
            Priority::Interactive => {
                self.active.fetch_add(1, Ordering::SeqCst);
                let _guard = InteractiveGuard(self);
                self.epoch.send_modify(|n| *n += 1);
                fut.await
            }
            Priority::Background => {
                let _slot = self
                    .background_slot
                    .acquire()
                    .await
                    .map_err(io::Error::other)?;
                let mut preempt = self.epoch.subscribe();
                loop {
                    self.wait_until_quiet().await;
                    // Forget registrations that happened while waiting (they have ended), then
                    // re-check: one that registers after the mark is either still active here or
                    // bumps the epoch, which the race below sees.
                    preempt.mark_unchanged();
                    if self.active.load(Ordering::SeqCst) == 0 {
                        break;
                    }
                }
                tokio::select! {
                    result = fut => result,
                    _ = preempt.changed() => Err(preempted()),
                }
            }
        }
    }

    async fn wait_until_quiet(&self) {
        loop {
            let notified = self.idle.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if self.active.load(Ordering::SeqCst) == 0 {
                let last = *self.last_end.lock().unwrap_or_else(|e| e.into_inner());
                let remaining = last
                    .map(|at| (at + self.grace).saturating_duration_since(Instant::now()))
                    .unwrap_or(Duration::ZERO);
                if remaining.is_zero() {
                    return;
                }
                // Wait out the grace, then re-check: another interactive call may have started
                // (it shows in `active`) or ended (it moved `last_end`) meanwhile.
                tokio::select! {
                    _ = tokio::time::sleep(remaining) => {}
                    _ = &mut notified => {}
                }
                continue;
            }
            notified.await;
        }
    }
}

fn global() -> &'static Gate {
    static GATE: OnceLock<Gate> = OnceLock::new();
    GATE.get_or_init(|| Gate::new(BACKGROUND_GRACE))
}

#[cfg(test)]
tokio::task_local! {
    static TEST_GATED: ();
}

/// Test-only: the process-wide gate is shared by every test thread, so inside the test binary it
/// is bypassed unless a test opts in with this scope (an unrelated test's interactive call would
/// otherwise delay or preempt another test's background call).
#[cfg(test)]
pub async fn gated_in_test<F: Future>(fut: F) -> F::Output {
    TEST_GATED.scope((), fut).await
}

/// Runs one local-model call through the process-wide gate at the current task's priority.
pub async fn run<T>(fut: impl Future<Output = io::Result<T>>) -> io::Result<T> {
    #[cfg(test)]
    if TEST_GATED.try_with(|_| ()).is_err() {
        return fut.await;
    }
    global().run(current_priority(), fut).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    const GRACE: Duration = Duration::from_millis(200);

    async fn ok(ms: u64) -> io::Result<u8> {
        tokio::time::sleep(Duration::from_millis(ms)).await;
        Ok(1)
    }

    #[tokio::test]
    async fn an_unset_task_local_is_interactive() {
        assert_eq!(current_priority(), Priority::Interactive);
        assert_eq!(
            background(async { current_priority() }).await,
            Priority::Background
        );
    }

    #[tokio::test(start_paused = true)]
    async fn interactive_never_waits_on_a_background_call() {
        let gate = Arc::new(Gate::new(GRACE));
        let g = gate.clone();
        let bg = tokio::spawn(async move { g.run(Priority::Background, ok(10_000)).await });
        tokio::time::sleep(Duration::from_millis(500)).await;
        let start = Instant::now();
        gate.run(Priority::Interactive, ok(5)).await.unwrap();
        assert!(start.elapsed() <= Duration::from_millis(5));
        assert!(is_preempted(&bg.await.unwrap().unwrap_err()));
    }

    #[tokio::test(start_paused = true)]
    async fn background_waits_for_interactive_and_the_grace() {
        let gate = Arc::new(Gate::new(GRACE));
        let g = gate.clone();
        let inter = tokio::spawn(async move { g.run(Priority::Interactive, ok(1000)).await });
        tokio::time::sleep(Duration::from_millis(1)).await;
        let start = Instant::now();
        gate.run(Priority::Background, ok(0)).await.unwrap();
        inter.await.unwrap().unwrap();
        assert!(start.elapsed() >= Duration::from_millis(999) + GRACE);
    }

    #[tokio::test(start_paused = true)]
    async fn an_in_flight_background_call_is_preempted_by_an_interactive_one() {
        let gate = Arc::new(Gate::new(GRACE));
        let g = gate.clone();
        let bg = tokio::spawn(async move { g.run(Priority::Background, ok(10_000)).await });
        tokio::time::sleep(Duration::from_millis(100)).await;
        gate.run(Priority::Interactive, ok(1)).await.unwrap();
        let error = bg.await.unwrap().unwrap_err();
        assert!(is_preempted(&error));
        assert!(!is_preempted(&io::Error::other("x")));
    }

    #[tokio::test(start_paused = true)]
    async fn only_one_background_call_runs_at_a_time() {
        let gate = Arc::new(Gate::new(GRACE));
        let running = Arc::new(AtomicUsize::new(0));
        let peak = Arc::new(AtomicUsize::new(0));
        let mut tasks = Vec::new();
        for _ in 0..3 {
            let (g, r, p) = (gate.clone(), running.clone(), peak.clone());
            tasks.push(tokio::spawn(async move {
                g.run(Priority::Background, async {
                    let now = r.fetch_add(1, Ordering::SeqCst) + 1;
                    p.fetch_max(now, Ordering::SeqCst);
                    tokio::time::sleep(Duration::from_millis(50)).await;
                    r.fetch_sub(1, Ordering::SeqCst);
                    Ok(())
                })
                .await
            }));
        }
        for task in tasks {
            task.await.unwrap().unwrap();
        }
        assert_eq!(peak.load(Ordering::SeqCst), 1);
    }
}
