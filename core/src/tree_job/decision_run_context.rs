//! What a decision run is told besides the question: the parent node, the sibling branches, the
//! tail of master, and a precedent (an owner or conductor answer to the same question). Also the
//! deadline after which a run that has not answered is given up on.
//!
//! The precedent is only shown to the run; nothing here answers a decision.

use chrono::{DateTime, Utc};
use sqlx::SqlitePool;

use super::decisions::{self, Decision};
use super::model::Manifest;

/// A decision run that has not answered this long after it was claimed is given up on: the
/// decision stays open for the conductor or owner. Matches the 30 minute stalled-tree and lease
/// windows.
pub(super) const DEADLINE_SECS: i64 = 30 * 60;
const MAX_REPORT_CHARS: usize = 1200;
const MAX_SIBLINGS: usize = 8;
const MAX_PRECEDENT_CHARS: usize = 1200;
const LOG_LINES: &str = "-20";
const CANDIDATES: i64 = 300;

fn clip(text: &str, max: usize) -> String {
    let text = text.trim();
    if text.chars().count() <= max {
        return text.to_owned();
    }
    let head: String = text.chars().take(max).collect();
    format!("{head}...")
}

/// Whether a run claimed at `claimed_at` (RFC 3339) is past the deadline at `now`. An unreadable
/// stamp is never past it.
pub(super) fn past_deadline(claimed_at: &str, now: DateTime<Utc>) -> bool {
    DateTime::parse_from_rfc3339(claimed_at)
        .is_ok_and(|at| (now - at.with_timezone(&Utc)).num_seconds() >= DEADLINE_SECS)
}

/// The claim time of the decision run of `decision_id` on `node_id`.
pub(super) async fn claimed_at(
    pool: &SqlitePool,
    node_id: &str,
    decision_id: &str,
) -> Result<Option<String>, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT created_at FROM tree_transitions
         WHERE node_id = ? AND transition = 'decision_run' AND key = ?",
    )
    .bind(node_id)
    .bind(decision_id)
    .fetch_optional(pool)
    .await
}

/// The question reduced to what identifies it: the header, lowercase, with every word that holds a
/// digit (ids, counts, branch names like `wire-3`) replaced by `#`.
pub(super) fn fingerprint(question: &str) -> String {
    super::decision_kind::header_of(question)
        .to_lowercase()
        .split_whitespace()
        .map(|word| {
            if word.chars().any(|c| c.is_ascii_digit()) {
                "#"
            } else {
                word
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

fn counts_as_precedent(decision: &Decision) -> bool {
    decisions::is_owner_answer(decision)
        || (decision.status == decisions::STATUS_ANSWERED
            && decision.origin.as_deref() == Some(decisions::ORIGIN_CONDUCTOR))
}

/// The newest answer by the owner or a conductor to a question with the same fingerprint, the
/// same tree first. `None` when there is none.
pub(super) async fn find_precedent(
    pool: &SqlitePool,
    tree_id: &str,
    decision_id: &str,
    question: &str,
) -> Result<Option<Decision>, sqlx::Error> {
    let wanted = fingerprint(question);
    if wanted.is_empty() {
        return Ok(None);
    }
    let rows: Vec<Decision> = sqlx::query_as(
        "SELECT id, tree_id, node_id, question, answer, origin, at, status FROM decisions
         WHERE status = ? AND answer IS NOT NULL AND id != ?
         ORDER BY at DESC, rowid DESC LIMIT ?",
    )
    .bind(decisions::STATUS_ANSWERED)
    .bind(decision_id)
    .bind(CANDIDATES)
    .fetch_all(pool)
    .await?;
    let same: Vec<Decision> = rows
        .into_iter()
        .filter(|d| counts_as_precedent(d) && fingerprint(&d.question) == wanted)
        .filter(|d| d.answer.as_deref().is_some_and(|a| !a.trim().is_empty()))
        .collect();
    let pick = same
        .iter()
        .find(|d| d.tree_id.as_deref() == Some(tree_id))
        .or_else(|| same.first())
        .cloned();
    Ok(pick)
}

/// The prompt section of a precedent.
pub(super) fn precedent_section(precedent: &Decision) -> String {
    format!(
        "Precedent: the same question was answered by {} ({}): \"{}\". It is a precedent, not an \
         order: follow it unless the state below differs, and say why if you differ.",
        precedent.origin.as_deref().unwrap_or("the owner"),
        precedent.id,
        clip(
            precedent.answer.as_deref().unwrap_or(""),
            MAX_PRECEDENT_CHARS
        )
    )
}

type NodeRow = (String, String, String, String, Option<String>);

/// The parent and sibling nodes of `node_id`, and the manifest's other branches, as prompt text.
pub(super) async fn family_section(
    pool: &SqlitePool,
    manifest: &Manifest,
    node_id: &str,
) -> Result<String, sqlx::Error> {
    let mut out = String::new();
    let parent_id: Option<String> =
        sqlx::query_scalar("SELECT parent_id FROM work_nodes WHERE id = ?")
            .bind(node_id)
            .fetch_optional(pool)
            .await?
            .flatten();
    if let Some(parent_id) = parent_id.as_deref() {
        let parent: Option<NodeRow> =
            sqlx::query_as("SELECT id, title, goal, status, summary FROM work_nodes WHERE id = ?")
                .bind(parent_id)
                .fetch_optional(pool)
                .await?;
        if let Some((id, title, goal, status, summary)) = parent {
            out.push_str(&format!(
                "Parent node {id} ({status}): {title}\n  goal: {}\n  report: {}\n",
                clip(&goal, MAX_REPORT_CHARS),
                clip(summary.as_deref().unwrap_or("none yet"), MAX_REPORT_CHARS)
            ));
        }
        let siblings: Vec<NodeRow> = sqlx::query_as(
            "SELECT id, title, goal, status, summary FROM work_nodes
             WHERE parent_id = ? AND id != ? ORDER BY created_at, id LIMIT ?",
        )
        .bind(parent_id)
        .bind(node_id)
        .bind(MAX_SIBLINGS as i64)
        .fetch_all(pool)
        .await?;
        for (id, title, _goal, status, summary) in siblings {
            out.push_str(&format!(
                "Sibling node {id} ({status}): {title}; report: {}\n",
                clip(summary.as_deref().unwrap_or("none"), 300)
            ));
        }
    }
    for branch in manifest
        .branches
        .values()
        .filter(|b| b.node_id.as_deref() != Some(node_id))
        .take(MAX_SIBLINGS)
    {
        out.push_str(&format!("Branch {} is {}\n", branch.name, branch.state));
    }
    Ok(out)
}

/// `git log --oneline -20` of master (HEAD when there is no `master`), bounded.
pub(super) async fn master_log(project_root: &str) -> String {
    for rev in ["master", "HEAD"] {
        if let Ok(log) =
            super::driver::git(project_root, &["log", "--oneline", LOG_LINES, rev]).await
        {
            return clip(&log, 2400);
        }
    }
    String::new()
}

/// The whole context block of a decision run, empty sections left out.
pub(super) fn render(family: &str, log: &str, precedent: Option<&Decision>) -> String {
    let mut out = String::new();
    if !family.trim().is_empty() {
        out.push_str("Tree context:\n");
        out.push_str(family.trim_end());
        out.push_str("\n\n");
    }
    if !log.trim().is_empty() {
        out.push_str("Recent master commits:\n");
        out.push_str(log.trim_end());
        out.push_str("\n\n");
    }
    if let Some(precedent) = precedent {
        out.push_str(&precedent_section(precedent));
        out.push_str("\n\n");
    }
    out
}

#[cfg(test)]
#[path = "decision_run_context_tests.rs"]
mod tests;
