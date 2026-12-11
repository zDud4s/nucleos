//! The test-only fake VCS executor.

use super::*;

/// The test double for `VcsExecutor`. `#[cfg(test)]` because every user of it is a test — building it
/// into the daemon would ship an executor that can report a merge it never performed.
#[cfg(any(test, feature = "testkit"))]
pub(super) struct FakeVcsExecutor {
    pub(super) outcome: Outcome,
    /// What `landed_sha` answers: the sha the target is at once the work has already landed.
    pub(super) landed: Option<String>,
    /// How long to take before answering. A real merge takes seconds, and a test about what happens
    /// WHILE one runs — a drain abandoned mid-operation — needs a window to abandon it in. The same
    /// reason `FakeTranscriber` carries one.
    // Qualified rather than imported: the import would be unused in the non-test build.
    pub(super) delay: std::time::Duration,
    /// A rendezvous every execution must reach before any of them may answer.
    pub(super) barrier: Option<tokio::sync::Barrier>,
    /// Every request this was handed, in the order it was handed them.
    pub(super) seen: std::sync::Mutex<Vec<ClaimedRequest>>,
    /// One permit per execution entered, so a test can wait for the operation to *begin*.
    pub(super) started: tokio::sync::Semaphore,
    /// A latch the test opens when it is ready for the operation to answer. One permit per
    /// execution — each waits for its own release rather than sharing one.
    pub(super) held: Option<tokio::sync::Semaphore>,
}
#[cfg(any(test, feature = "testkit"))]
impl FakeVcsExecutor {
    /// `output_tail` is non-empty and deliberately unlike the sha, for the reason
    /// `failing_with`'s doc comment gives about its own two strings: a fake whose two columns
    /// carried the same text could not tell a test that they had been swapped.
    pub(super) fn succeeding_with(sha: &str) -> Self {
        Self::reporting(Outcome::Succeeded {
            sha: Some(sha.into()),
            output_tail: format!("git printed this while succeeding at {sha}"),
        })
    }

    /// Reports the work as already landed at `sha`, as `GitExecutor::landed_sha` would.
    pub(super) fn already_landed_at(mut self, sha: &str) -> Self {
        self.landed = Some(sha.into());
        self
    }

    /// Answers, but not immediately.
    pub(super) fn succeeding_slowly(sha: &str, delay: std::time::Duration) -> Self {
        Self {
            delay,
            ..Self::succeeding_with(sha)
        }
    }

    /// Does not answer until the test says so — and never, if it never does.
    pub(super) fn succeeding_until_released(sha: &str) -> Self {
        Self {
            held: Some(tokio::sync::Semaphore::new(0)),
            ..Self::succeeding_with(sha)
        }
    }

    /// Answers only once `n` executions are in flight at the same moment — so a caller that runs
    /// them one after the other never gets an answer at all.
    pub(super) fn rendezvous_of(n: usize, sha: &str) -> Self {
        Self {
            barrier: Some(tokio::sync::Barrier::new(n)),
            ..Self::succeeding_with(sha)
        }
    }

    /// `reason` and `output_tail` are deliberately different strings, so a test using this fake
    /// cannot be blind to those two columns being swapped —
    /// `a_failed_request_records_why_and_what_it_printed` uses distinct ones for the same reason.
    pub(super) fn failing_with(reason: &str) -> Self {
        Self::reporting(Outcome::Failed {
            reason: reason.into(),
            exit_code: Some(1),
            output_tail: format!("git printed this while failing: {reason}"),
        })
    }

    pub(super) fn escalating_with(reason: &str) -> Self {
        Self::reporting(Outcome::Escalated {
            reason: reason.into(),
            exit_code: Some(1),
            output_tail: format!("CONFLICT (content): {reason}"),
        })
    }

    pub(super) fn reporting(outcome: Outcome) -> Self {
        Self {
            outcome,
            landed: None,
            delay: std::time::Duration::ZERO,
            barrier: None,
            seen: std::sync::Mutex::new(Vec::new()),
            started: tokio::sync::Semaphore::new(0),
            held: None,
        }
    }

    /// Lets one held execution answer. Panics on a fake that was not built to be held, because a
    /// test releasing an executor that never waits is asserting an ordering it does not have.
    pub(super) fn release(&self) {
        self.held
            .as_ref()
            .expect("only a `succeeding_until_released` fake has anything to release")
            .add_permits(1);
    }

    /// Resolves once at least `n` executions have been entered.
    pub(super) async fn entered(&self, n: usize) {
        drop(
            self.started
                .acquire_many(n as u32)
                .await
                .expect("the fake's semaphore is never closed"),
        );
    }

    /// Derived from `seen` rather than kept beside it: a separate counter can drift from the list it
    /// is supposed to describe, and then nothing says which of the two is right.
    pub(super) fn calls(&self) -> usize {
        self.seen.lock().unwrap().len()
    }

    pub(super) fn seen(&self) -> Vec<ClaimedRequest> {
        self.seen.lock().unwrap().clone()
    }
}
#[cfg(any(test, feature = "testkit"))]
#[async_trait::async_trait]
impl VcsExecutor for FakeVcsExecutor {
    async fn landed_sha(&self, _request: &ClaimedRequest) -> Option<String> {
        self.landed.clone()
    }

    async fn execute(&self, request: &ClaimedRequest) -> Outcome {
        // Recorded before the delay, not after: a drain abandoned mid-operation never reaches the
        // line after the await, and a test of that case still needs to see the executor was entered.
        // The guard is a temporary, so it is not held across the await (that would make the future non-`Send`).
        self.seen.lock().unwrap().push(request.clone());
        // Signalled here for the same reason `seen` is written here: what a waiting test needs to
        // know is that the operation BEGAN, and after the delay is too late to be that signal.
        self.started.add_permits(1);
        tokio::time::sleep(self.delay).await;
        // Before the barrier rather than after: the barrier is about executions releasing each
        // other, and a held one has not really started until the test lets it. `forget` because the
        // permit is spent — one release, one execution, so a second is held again.
        if let Some(held) = &self.held {
            held.acquire()
                .await
                .expect("the fake's latch is never closed")
                .forget();
        }
        // Held here rather than before the delay so it is the last thing between being entered and
        // answering: whatever else an execution does, it does not finish until its peers arrive.
        if let Some(barrier) = &self.barrier {
            barrier.wait().await;
        }
        self.outcome.clone()
    }
}
