//! Daemon-written journal facts about the life of a tree branch (no LLM): started, parked,
//! unparked, gate verdict, merged, abandoned.
//!
//! They sit beside the `work_tree_*` feed lines, which stay as they are. Every function is best
//! effort: a journal write that fails is logged as a warning and never undoes or blocks the thing
//! it describes. Call them after the change they describe has been committed.

use serde_json::{Value, json};
use sqlx::SqlitePool;

use crate::tree_journal::facts_runs::author_for_origin;
use crate::tree_journal::{Fact, Kind, append};

/// The author of every fact written here that no person or agent answered for.
const DAEMON: &str = "daemon";

/// Longest reason or summary a fact carries in its text.
const SUMMARY_MAX: usize = 200;

/// The first non-empty line of `text`, cut to [`SUMMARY_MAX`] characters.
pub fn summarize(text: &str) -> String {
    text.lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .unwrap_or("")
        .chars()
        .take(SUMMARY_MAX)
        .collect()
}

/// The reason a gate verdict is summarized with: the first line (up to [`SUMMARY_MAX`] characters)
/// of the gate entry's failure digest, else of its reason.
pub fn gate_reason(entry: &Value) -> String {
    ["failures", "reason"]
        .iter()
        .filter_map(|key| entry.get(*key).and_then(Value::as_str))
        .map(summarize)
        .find(|s| !s.is_empty())
        .unwrap_or_default()
}

/// Appends one fact for a branch the caller already knows, warning when it cannot be written.
#[allow(clippy::too_many_arguments)]
async fn branch_fact(
    pool: &SqlitePool,
    job_id: &str,
    branch: &str,
    node_id: Option<&str>,
    kind: Kind,
    author: &str,
    text: &str,
    payload: Value,
) {
    let fact = Fact {
        tree_job_id: job_id,
        branch,
        node_id,
        kind,
        author,
        text,
        payload: Some(&payload),
    };
    if let Err(error) = append(pool, fact).await {
        tracing::warn!(tree = %job_id, %branch, kind = kind.as_str(), %error, "could not write a journal fact");
    }
}

/// The tree job and journal branch of a node; `None` outside a tree job.
async fn context(pool: &SqlitePool, node_id: &str) -> Option<(String, String)> {
    let job: Option<Option<String>> =
        sqlx::query_scalar("SELECT tree_job_id FROM work_nodes WHERE id = ?")
            .bind(node_id)
            .fetch_optional(pool)
            .await
            .ok()?;
    let job = job.flatten()?;
    let branch = crate::work_nodes::journal_branch(pool, &job, node_id).await?;
    Some((job, branch))
}

/// A branch of a tree started (its node was opened and its run launched).
pub async fn branch_started(
    pool: &SqlitePool,
    job_id: &str,
    branch: &str,
    node_id: &str,
    goal: &str,
) {
    let text = format!("branch started: {}", summarize(goal));
    branch_fact(
        pool,
        job_id,
        branch,
        Some(node_id),
        Kind::BranchStarted,
        DAEMON,
        &text,
        json!({ "branch": branch }),
    )
    .await;
}

/// A branch was parked for a decision; the question stays as the reason, so a later unpark does
/// not erase it.
pub async fn park(pool: &SqlitePool, node_id: &str, decision_id: &str, question: &str) {
    let Some((job, branch)) = context(pool, node_id).await else {
        return;
    };
    let reason: String = question.chars().take(SUMMARY_MAX).collect();
    let text = format!("parked: {}", summarize(question));
    branch_fact(
        pool,
        &job,
        &branch,
        Some(node_id),
        Kind::Park,
        DAEMON,
        &text,
        json!({ "decision_id": decision_id, "reason": reason }),
    )
    .await;
}

/// A parked branch went back to work after its decision was answered by `origin`.
pub async fn unpark(
    pool: &SqlitePool,
    node_id: &str,
    decision_id: &str,
    origin: &str,
    answer: &str,
) {
    let Some((job, branch)) = context(pool, node_id).await else {
        return;
    };
    let text = format!("unparked: {}", summarize(answer));
    branch_fact(
        pool,
        &job,
        &branch,
        Some(node_id),
        Kind::Unpark,
        author_for_origin(origin),
        &text,
        json!({ "decision_id": decision_id, "origin": origin }),
    )
    .await;
}

/// A gate of a branch gave a verdict; `gate_index` points at the full entry in the branch's
/// `gates`.
pub async fn gate(
    pool: &SqlitePool,
    job_id: &str,
    branch: &str,
    node_id: Option<&str>,
    gate_index: usize,
    entry: &Value,
) {
    let verdict = entry
        .get("verdict")
        .and_then(Value::as_str)
        .unwrap_or("undecided");
    let reason = gate_reason(entry);
    let text = if reason.is_empty() {
        format!("gate {verdict}")
    } else {
        format!("gate {verdict}: {reason}")
    };
    branch_fact(
        pool,
        job_id,
        branch,
        node_id,
        Kind::Gate,
        DAEMON,
        &text,
        json!({ "gate_index": gate_index, "verdict": verdict, "exit": entry.get("exit") }),
    )
    .await;
}

/// A branch was merged into the feature branch at `sha`.
pub async fn merge(
    pool: &SqlitePool,
    job_id: &str,
    branch: &str,
    node_id: Option<&str>,
    sha: &str,
) {
    let text = format!("merged at {sha}");
    branch_fact(
        pool,
        job_id,
        branch,
        node_id,
        Kind::Merge,
        DAEMON,
        &text,
        json!({ "sha": sha }),
    )
    .await;
}

/// A branch, or the whole tree, was abandoned for `reason`.
pub async fn abandon(
    pool: &SqlitePool,
    job_id: &str,
    branch: &str,
    node_id: Option<&str>,
    reason: &str,
    payload: Value,
) {
    let text = format!("abandoned: {}", summarize(reason));
    branch_fact(
        pool,
        job_id,
        branch,
        node_id,
        Kind::Abandon,
        DAEMON,
        &text,
        payload,
    )
    .await;
}

/// The branch of `node_id` was dropped for `reason`.
pub async fn abandon_node(pool: &SqlitePool, node_id: &str, reason: &str, payload: Value) {
    let Some((job, branch)) = context(pool, node_id).await else {
        return;
    };
    abandon(pool, &job, &branch, Some(node_id), reason, payload).await;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gate_reason_takes_the_first_line_of_the_digest_and_caps_it() {
        let entry = json!({ "failures": "\nfirst line\nsecond line", "reason": "other" });
        assert_eq!(gate_reason(&entry), "first line");
        let long = json!({ "failures": "x".repeat(500) });
        assert_eq!(gate_reason(&long).chars().count(), SUMMARY_MAX);
        assert_eq!(
            gate_reason(&json!({ "reason": "no tests ran" })),
            "no tests ran"
        );
        assert_eq!(gate_reason(&json!({})), "");
    }

    #[test]
    fn summarize_skips_blank_lines() {
        assert_eq!(summarize("  \n\n  hello \nworld"), "hello");
        assert_eq!(summarize(""), "");
    }
}
