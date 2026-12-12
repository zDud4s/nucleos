//! The waits on the decision path, each bounded by what is left of `HOOK_BUDGET`.
//!
//! The hook gives up after `GATE_TIMEOUT_SECONDS` and refuses the call, so an answer decided later
//! is never delivered. A step that runs out of time is dropped and named in the log, and its caller
//! takes that step's own failure direction: refuse or ask a person, never a wider allow.
//!
//! A write that something depends on is never dropped: it goes on its own task, so running out of
//! time stops the wait and not the write, or it is left outside the bound.

use std::future::Future;

use super::*;

/// The least any step is given, so that a spent budget still lets a healthy read answer. Small
/// enough that every step of one call taking it stays inside the hook's wait.
const STEP_FLOOR: Duration = Duration::from_millis(250);

/// A step this slow is logged even when it answered.
const SLOW_STEP: Duration = Duration::from_secs(3);

/// The longest the heartbeat may hold up a decision: it is best effort, and it must not spend the
/// budget of the steps that decide.
pub(super) const HEARTBEAT_LIMIT: Duration = Duration::from_secs(2);

/// Room for a write that cannot be cut short (a pool acquire plus a busy wait).
const UNCUT_WRITE_ROOM: Duration = Duration::from_secs(7);

/// How long the next step may take.
fn left(started: Instant) -> Duration {
    HOOK_BUDGET
        .saturating_sub(AFTER_JUDGE_MARGIN)
        .saturating_sub(started.elapsed())
        .max(STEP_FLOOR)
}

/// Whether there is still room to start work that must not be dropped half way.
pub(super) fn room_for_uncut_write(started: Instant) -> bool {
    left(started) >= UNCUT_WRITE_ROOM
}

/// `work`, for at most `limit`; `None` when it did not answer in time.
pub(super) async fn bounded<T>(
    limit: Duration,
    run_id: i64,
    step: &'static str,
    work: impl Future<Output = T>,
) -> Option<T> {
    let begun = Instant::now();
    let answer = tokio::time::timeout(limit, work).await.ok();
    let took_ms = begun.elapsed().as_millis() as u64;
    if answer.is_none() {
        tracing::warn!(
            run_id,
            step,
            took_ms,
            "pretooluse-decision: a step ran out of the hook's time budget"
        );
    } else if begun.elapsed() >= SLOW_STEP {
        tracing::warn!(run_id, step, took_ms, "pretooluse-decision: a slow step");
    }
    answer
}

/// `work`, for what is left of the budget of a request that began at `started`.
pub(super) async fn within<T>(
    started: Instant,
    run_id: i64,
    step: &'static str,
    work: impl Future<Output = T>,
) -> Option<T> {
    bounded(left(started), run_id, step, work).await
}

/// `shadow::record_decision` on its own task: the row is written even when the wait for its id
/// runs out. `None` when there is no id to link to.
pub(super) async fn record_shadow(
    started: Instant,
    state: &AppState,
    run_id: i64,
    payload: &PreToolUsePayload,
    classification: &classifier::Classification,
    policy_digest: &str,
) -> Option<i64> {
    let pool = state.pool.clone();
    let tool_name = payload.tool_name.clone();
    let tool_input = payload.tool_input.clone();
    // The fields the row stores.
    let recorded = classifier::Classification {
        decision: Decision {
            decision: classification.decision.decision.clone(),
            reason: classification.decision.reason.clone(),
        },
        action_class: classification.action_class,
        reason: classification.reason.clone(),
        culprit: None,
        segments: Vec::new(),
    };
    let policy_digest = policy_digest.to_owned();
    let write = tokio::spawn(async move {
        shadow::record_decision(
            &pool,
            run_id,
            &tool_name,
            &tool_input,
            &recorded,
            &policy_digest,
        )
        .await
        .inspect_err(|error| {
            tracing::warn!(
                run_id,
                %error,
                "pretooluse-decision: failed to record shadow decision"
            )
        })
        .ok()
    });
    within(started, run_id, "record the decision", write)
        .await?
        .ok()
        .flatten()
}

/// What a call is told when a check that could only refuse it did not answer in time.
pub(super) fn unchecked_in_time(what: &str) -> Json<Decision> {
    Json(Decision {
        decision: "deny".to_owned(),
        reason: format!("the daemon could not check {what} in time — run the same call again"),
    })
}

/// Whether a verification guard that did not answer in time refuses the call: only a project that
/// opted into `verify_guard: refuse`, and never in place of a classifier `deny`.
pub(super) fn unanswered_guard_refuses(project_id: &str, decision: &str) -> bool {
    decision != "deny"
        && crate::project::rules::autopilot(project_id)
            .is_ok_and(|rules| rules.verify_guard == crate::config::VerifyGuardMode::Refuse)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A step that never answers is given up on, even with the budget already spent.
    #[tokio::test]
    async fn a_step_that_never_answers_is_cut_off() {
        let started = Instant::now() - HOOK_BUDGET;

        let answer = tokio::time::timeout(
            Duration::from_secs(10),
            within(started, 1, "stuck", std::future::pending::<()>()),
        )
        .await
        .expect("the bound answers long before the hook gives up");

        assert_eq!(answer, None);
    }

    /// A spent budget still lets a step that answers at once be heard.
    #[tokio::test]
    async fn a_step_that_answers_at_once_is_heard_with_the_budget_spent() {
        let started = Instant::now() - HOOK_BUDGET;

        assert_eq!(within(started, 1, "quick", async { 7 }).await, Some(7));
        assert!(!room_for_uncut_write(started));
    }

    /// No step is given more than the budget holds, so the answer leaves before the hook gives up.
    #[test]
    fn a_step_is_given_what_is_left_of_the_budget() {
        assert!(left(Instant::now()) <= HOOK_BUDGET - AFTER_JUDGE_MARGIN);
        assert_eq!(left(Instant::now() - HOOK_BUDGET), STEP_FLOOR);
        assert!(room_for_uncut_write(Instant::now()));
    }
}
