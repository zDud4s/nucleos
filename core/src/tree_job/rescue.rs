//! One bounded autonomous rescue before the driver asks the owner.
//!
//! A branch is parked when its node ended `blocked` or `failed`, or when its gate stayed red after
//! the ladder's fix retries (`ladder::Kind::Fix`), or when a chain of relaunches ran out of
//! retries (`wrap`). Before that question goes out, the node is started once more with the evidence
//! of the failure in its prompt (key `rescue-<dead run>`): this is the ladder's "diagnose and
//! decide" rung. The allowance is counted in `tree_launches`, the way fixes are: `rescues` (the
//! project's `speed.yaml`, [`attempt_within`]) per node since the owner's last answer
//! (`decision-<id>` launch), so an answer is a fresh allowance and a rescue that fails too falls
//! through to the park.

use std::path::Path;

use sqlx::SqlitePool;

use super::ladder::{AutonomyLimits, Kind, Spent, Step, next_step};
use super::relaunch::{BUDGET_UNREADABLE, BudgetGate, RESCUE_PREFIX, budget_gate, relaunch_node};
use crate::state::AppState;
use crate::work_nodes;

/// Longest tail of a failure's evidence (a gate's findings, a handoff) that goes into the prompt.
const EVIDENCE_MAX: usize = 3000;

/// The last `max` bytes of `text`, cut on a character boundary.
pub(super) fn tail(text: &str, max: usize) -> &str {
    if text.len() <= max {
        return text;
    }
    let mut start = text.len() - max;
    while !text.is_char_boundary(start) {
        start += 1;
    }
    &text[start..]
}

/// The prompt suffix for a node whose run ended `blocked` or `failed`: what stopped it is its own
/// last handoff, when one was written.
pub(super) fn stopped_suffix(outcome: &str, handoff: Option<&str>) -> String {
    let mut suffix = format!(
        "\n\nYour previous run ended {outcome}. This is an automatic rescue run before the owner is asked: find what stopped you, fix the cause and finish the node again."
    );
    if let Some(handoff) = handoff.map(str::trim).filter(|text| !text.is_empty()) {
        suffix.push_str("\n\nYour last handoff said:\n");
        suffix.push_str(tail(handoff, EVIDENCE_MAX));
    }
    super::prompt_builder::suffix(super::prompt_builder::LaunchKind::Rescue, suffix)
}

/// The prompt suffix for a branch whose gate stayed red past the fix cap: the usual fix suffix
/// (`fix`, the findings and what to do with them) and the warning that this is the last try.
pub(super) fn red_suffix(fix: &str) -> String {
    super::prompt_builder::suffix(
        super::prompt_builder::LaunchKind::Rescue,
        format!(
            "{fix}\n\nThis is the last automatic rescue run before the owner is asked: the gate stayed red after the automatic fixes, so look for the root cause rather than patching the last finding."
        ),
    )
}

/// The text of the node's handoff file, when it has one that can be read.
pub(super) async fn handoff_text(pool: &SqlitePool, node_id: &str) -> Option<String> {
    let node = work_nodes::get(pool, node_id).await.ok()?;
    let path = node.handoff_path.filter(|path| Path::new(path).is_file())?;
    tokio::fs::read_to_string(path).await.ok()
}

/// Whether a run-creation error is the exec gate's "try later" refusal (cap or pause). The gate
/// reports it as plain text, so this is the one place that reads the prefix: such a refusal means
/// no run ever started and is retried on a later sweep, never parked on the owner.
pub(super) fn is_exec_refusal(error: &str) -> bool {
    error.contains("try later: ") || error.contains("runs are paused or capped")
}

/// Rescues spent by the node since the owner's last answer, not counting the one under `key`
/// (a replay of the same rescue is not a prior one).
pub(super) async fn spent(pool: &SqlitePool, node_id: &str, key: &str) -> Result<i64, String> {
    let since = super::decisions::last_owner_answer_seq(pool, node_id).await?;
    sqlx::query_scalar(
        "SELECT COUNT(*) FROM tree_launches \
         WHERE node_id = ? AND key LIKE ? AND key <> ? AND seq > ?",
    )
    .bind(node_id)
    .bind(format!("{RESCUE_PREFIX}%"))
    .bind(key)
    .bind(since)
    .fetch_one(pool)
    .await
    .map_err(|e| e.to_string())
}

/// The allowance of the callers that do not read the project's limits yet (`driver`, `stalled`,
/// `final_verify`): one rescue, the old `rescues` value. Their branches switch to
/// [`attempt_within`] (`ladder` module doc).
const UNSWITCHED_RESCUES: i64 = 1;

/// Starts the node's one rescue run after `dead_run` with `suffix` on its prompt. `Ok(true)` when
/// it was started; `Ok(false)` when the allowance is spent or the tree's budget refuses a paid run,
/// and the caller parks. A budget that could not be read is `Err(BUDGET_UNREADABLE)`: nothing
/// started, nothing to park on.
pub(super) async fn attempt(
    state: &AppState,
    node_id: &str,
    dead_run: &str,
    suffix: &str,
) -> Result<bool, String> {
    attempt_up_to(state, UNSWITCHED_RESCUES, node_id, dead_run, suffix).await
}

/// [`attempt`] under the project's `limits`: up to `limits.rescues` rescue runs per owner answer.
pub(super) async fn attempt_within(
    state: &AppState,
    limits: &AutonomyLimits,
    node_id: &str,
    dead_run: &str,
    suffix: &str,
) -> Result<bool, String> {
    attempt_up_to(state, limits.rescues, node_id, dead_run, suffix).await
}

async fn attempt_up_to(
    state: &AppState,
    rescues: i64,
    node_id: &str,
    dead_run: &str,
    suffix: &str,
) -> Result<bool, String> {
    let key = format!("{RESCUE_PREFIX}{dead_run}");
    let diagnosed = spent(&state.pool, node_id, &key).await? >= rescues;
    let rung = next_step(
        Kind::Rescue,
        Spent {
            diagnosed,
            ..Spent::default()
        },
    );
    if rung != Step::Diagnose {
        return Ok(false);
    }
    match budget_gate(&state.pool, node_id).await {
        BudgetGate::Open => {}
        BudgetGate::Refused(_) => return Ok(false),
        // Neither started nor spent: the caller must not park, and a later tick asks again.
        BudgetGate::Unreadable => return Err(BUDGET_UNREADABLE.to_owned()),
    }
    relaunch_node(state, node_id, dead_run, &key, Some(suffix)).await?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tail_keeps_the_end_on_a_character_boundary() {
        assert_eq!(tail("abcdef", 3), "def");
        assert_eq!(tail("abc", 10), "abc");
        // 'é' is two bytes: a cut inside it moves forward.
        assert_eq!(tail("aéb", 2), "b");
    }

    #[test]
    fn the_exec_cap_refusal_is_told_from_other_errors() {
        assert!(is_exec_refusal(
            "try later: 5 claude execs in the last day reached the cap of 5"
        ));
        assert!(!is_exec_refusal("run r1 is gone and no launch was stored"));
    }

    #[test]
    fn a_stopped_suffix_names_the_outcome_and_carries_the_handoff() {
        let suffix = stopped_suffix("blocked", Some("  waiting on the schema \n"));
        assert!(suffix.contains("ended blocked"), "{suffix}");
        assert!(suffix.contains("waiting on the schema"), "{suffix}");
    }

    #[test]
    fn a_stopped_suffix_without_a_handoff_says_nothing_of_one() {
        for handoff in [None, Some("   ")] {
            let suffix = stopped_suffix("failed", handoff);
            assert!(!suffix.contains("last handoff"), "{suffix}");
        }
    }

    async fn launch(pool: &SqlitePool, key: &str) {
        sqlx::query(
            "INSERT INTO tree_launches (node_id, key, prompt, project_id, cwd, mode, created_at)
             VALUES ('n', ?, 'p', NULL, NULL, 'work', '2026-11-24T10:00:00+00:00')",
        )
        .bind(key)
        .execute(pool)
        .await
        .unwrap();
    }

    async fn decision(pool: &SqlitePool, id: &str, status: &str, origin: &str) {
        sqlx::query(
            "INSERT INTO decisions (id, tree_id, node_id, question, answer, origin, at, status)
             VALUES (?, NULL, 'n', 'q', 'x', ?, '2026-11-24T10:00:00+00:00', ?)",
        )
        .bind(id)
        .bind(origin)
        .bind(status)
        .execute(pool)
        .await
        .unwrap();
    }

    /// Only an answer by hand is a fresh allowance of rescues: an automatic answer, a stale
    /// decision and a deleted one leave the rescues before it counting.
    #[tokio::test]
    async fn only_an_owner_answer_resets_the_rescues_spent() {
        let pool = crate::testdb::fresh_pool().await;
        launch(&pool, &format!("{RESCUE_PREFIX}old")).await;
        decision(&pool, "d-auto", "answered", "auto").await;
        decision(&pool, "d-stale", "obsolete", "owner").await;
        launch(&pool, "decision-d-auto").await;
        launch(&pool, "decision-d-stale").await;
        launch(&pool, "decision-d-gone").await;
        assert_eq!(spent(&pool, "n", "other").await.unwrap(), 1);

        decision(&pool, "d-owner", "answered", "shell").await;
        launch(&pool, "decision-d-owner").await;
        assert_eq!(spent(&pool, "n", "other").await.unwrap(), 0);
    }
}
