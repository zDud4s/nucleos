//! A tree waits for a project registry repair instead of failing on `no_project` (spec
//! `2026-10-29-orquestracao-em-arvore-fase-2-design.md` R9, lessons L12 and L33).
//!
//! The daemon is the source of the project (its roster, repaired by `POST /projects/{id}/repair`),
//! never a copied `project.json`. `workflow_sync` answers `no_project` while the roster row is
//! stale; the repair is a daemon operation that finishes in seconds. A tree that meets the refusal
//! asks again with a growing pause, up to a budget, and only then reports the failure.

use std::future::Future;
use std::time::Duration;

/// The refusal name `POST /workflows/sync` gives for a checkout the roster cannot resolve.
pub const NO_PROJECT: &str = "no_project";

/// First pause between two asks.
const FIRST_PAUSE: Duration = Duration::from_secs(2);
/// A pause never grows past this.
const MAX_PAUSE: Duration = Duration::from_secs(15);
/// The longest a tree sits out a repair before it reports the refusal.
pub const WAIT_BUDGET: Duration = Duration::from_secs(120);

/// PURE: whether a sync answer is the `no_project` refusal (the only one worth waiting for).
/// `open::workflow_sync` answers `failed: <stderr>`; the stderr carries the refusal's name.
pub fn is_no_project(answer: &str) -> bool {
    answer.starts_with("failed") && answer.contains(NO_PROJECT)
}

/// PURE: the pause after `attempt` refusals (0-based): 2s, 4s, 8s, then 15s.
pub fn pause_after(attempt: u32) -> Duration {
    FIRST_PAUSE
        .saturating_mul(1u32.checked_shl(attempt).unwrap_or(u32::MAX))
        .min(MAX_PAUSE)
}

/// Runs `sync` and, while it answers `no_project`, runs it again after a pause, as long as the
/// pauses fit in `budget`. Returns the last answer. `sleep` is injected so tests spend no time.
pub async fn sync_waiting<F, Fut, S, SFut>(budget: Duration, mut sync: F, mut sleep: S) -> String
where
    F: FnMut() -> Fut,
    Fut: Future<Output = String>,
    S: FnMut(Duration) -> SFut,
    SFut: Future<Output = ()>,
{
    let mut waited = Duration::ZERO;
    let mut attempt = 0u32;
    loop {
        let answer = sync().await;
        if !is_no_project(&answer) {
            return answer;
        }
        let pause = pause_after(attempt);
        if waited + pause > budget {
            return answer;
        }
        tracing::info!(
            attempt,
            ?pause,
            "workflow sync refused with no_project; waiting for a registry repair"
        );
        sleep(pause).await;
        waited += pause;
        attempt += 1;
    }
}

/// `open::workflow_sync` of `worktree`, waiting out a registry repair (R9). Not called until the
/// call sites in `open.rs` and `root.rs` switch to it (ticket `topic:registry-wait-wiring`).
#[allow(dead_code)]
pub(super) async fn workflow_sync_waiting(worktree: &str) -> String {
    sync_waiting(
        WAIT_BUDGET,
        || super::open::workflow_sync(worktree),
        tokio::time::sleep,
    )
    .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU32, Ordering};

    #[test]
    fn only_a_failed_no_project_answer_is_waited_for() {
        assert!(is_no_project("failed: {\"refusal\":\"no_project\"}"));
        assert!(!is_no_project("synced"));
        assert!(!is_no_project("failed: disk full"));
        assert!(!is_no_project("skipped: test build"));
    }

    #[test]
    fn pauses_grow_then_cap() {
        assert_eq!(pause_after(0), Duration::from_secs(2));
        assert_eq!(pause_after(1), Duration::from_secs(4));
        assert_eq!(pause_after(2), Duration::from_secs(8));
        assert_eq!(pause_after(3), MAX_PAUSE);
        assert_eq!(pause_after(200), MAX_PAUSE);
    }

    #[tokio::test]
    async fn a_repair_that_lands_turns_the_refusal_into_a_sync() {
        let calls = AtomicU32::new(0);
        let answer = sync_waiting(
            WAIT_BUDGET,
            || async {
                if calls.fetch_add(1, Ordering::SeqCst) < 2 {
                    "failed: no_project".to_owned()
                } else {
                    "synced".to_owned()
                }
            },
            |_| async {},
        )
        .await;
        assert_eq!(answer, "synced");
        assert_eq!(calls.load(Ordering::SeqCst), 3);
    }

    #[tokio::test]
    async fn a_repair_that_never_lands_reports_the_refusal_within_the_budget() {
        let slept = std::sync::Mutex::new(Duration::ZERO);
        let answer = sync_waiting(
            Duration::from_secs(10),
            || async { "failed: no_project".to_owned() },
            |pause| {
                *slept.lock().unwrap() += pause;
                async {}
            },
        )
        .await;
        assert!(is_no_project(&answer));
        assert!(*slept.lock().unwrap() <= Duration::from_secs(10));
    }

    #[tokio::test]
    async fn another_failure_is_not_waited_for() {
        let calls = AtomicU32::new(0);
        let answer = sync_waiting(
            WAIT_BUDGET,
            || async {
                calls.fetch_add(1, Ordering::SeqCst);
                "failed: disk full".to_owned()
            },
            |_| async { panic!("must not sleep") },
        )
        .await;
        assert_eq!(answer, "failed: disk full");
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }
}
