//! Daemon-written journal facts about runs, decisions, widened paths and brakes (no LLM).
//!
//! Each function resolves the tree job and the branch of a node, then appends one fact. They are
//! best effort: a journal write that fails is logged as a warning and never undoes or blocks the
//! thing it describes. All SQL here is literal text.
//!
//! - [`run_opened`] / [`sync_closed_runs`]: a run of a tree node starting, and (idempotently) ending
//!   with its tokens and cost.
//! - [`decision_asked`] / [`decision_answered`]: a decision parked, and who answered it.
//! - [`widen_paths`]: paths added to a node's `owned_paths`.
//! - [`brake`]: a launch the account limits refused (hourly/daily cap, failure breaker, plan pause).

use serde_json::{Value, json};
use sqlx::SqlitePool;

use super::{Fact, Kind, append};

/// The author of every fact written here that no person or agent answered for.
const DAEMON: &str = "daemon";

/// Most `run_closed` facts one [`sync_closed_runs`] pass writes; the next pass takes the rest.
const SYNC_BATCH: i64 = 200;

/// Maps the origin the decision store records to the journal author: `conductor` for the
/// conductor, `auto` for every automatic resolver, `owner` for the owner and any other hand.
pub fn author_for_origin(origin: &str) -> &'static str {
    match origin {
        "conductor" => "conductor",
        "auto" | "driver" | "auto_default" | "resolver" | "judge" => "auto",
        _ => "owner",
    }
}

/// The tree job and branch a node belongs to; `None` for a node outside a tree job or when the job
/// cannot be read.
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

/// Appends one fact for a node, warning (and nothing more) when it cannot be written.
async fn record(
    pool: &SqlitePool,
    node_id: &str,
    kind: Kind,
    author: &str,
    text: &str,
    payload: Value,
) {
    let Some((job, branch)) = context(pool, node_id).await else {
        return;
    };
    let fact = Fact {
        tree_job_id: &job,
        branch: &branch,
        node_id: Some(node_id),
        kind,
        author,
        text,
        payload: Some(&payload),
    };
    if let Err(error) = append(pool, fact).await {
        tracing::warn!(node = %node_id, kind = kind.as_str(), %error, "could not write a journal fact");
    }
}

/// A run of a tree node started.
pub async fn run_opened(pool: &SqlitePool, node_id: &str, run_id: i64) {
    let text = format!("run {run_id} opened");
    record(
        pool,
        node_id,
        Kind::RunOpened,
        DAEMON,
        &text,
        json!({ "run_id": run_id }),
    )
    .await;
}

type ClosedRun = (
    String,
    String,
    Option<String>,
    i64,
    String,
    Option<f64>,
    Option<i64>,
    Option<i64>,
    Option<i64>,
    Option<i64>,
);

/// Writes a `run_closed` fact for every run the journal opened that is no longer live and has not
/// been closed in the journal yet. Idempotent: a run is closed once, found through the `run_id` in
/// the payloads. Answers how many facts it wrote. A failure only warns.
pub async fn sync_closed_runs(pool: &SqlitePool) -> usize {
    let rows: Vec<ClosedRun> = match sqlx::query_as(
        "SELECT o.tree_job_id, o.branch, o.node_id, r.id, r.status, r.cost_usd, \
                r.input_tokens, r.output_tokens, r.cache_read_tokens, r.cache_creation_tokens \
         FROM tree_journal o \
         JOIN runs r ON r.id = json_extract(o.payload, '$.run_id') \
         WHERE o.kind = 'run_opened' \
           AND r.status NOT IN ('running', 'awaiting_approval') \
           AND NOT EXISTS (SELECT 1 FROM tree_journal c \
                           WHERE c.tree_job_id = o.tree_job_id AND c.kind = 'run_closed' \
                             AND json_extract(c.payload, '$.run_id') = r.id) \
         ORDER BY o.id LIMIT ?",
    )
    .bind(SYNC_BATCH)
    .fetch_all(pool)
    .await
    {
        Ok(rows) => rows,
        Err(error) => {
            tracing::warn!(%error, "could not look for runs to close in the journal");
            return 0;
        }
    };
    let mut written = 0;
    for (job, branch, node, run_id, status, cost, input, output, cache_read, cache_creation) in rows
    {
        let tokens = input.unwrap_or(0)
            + output.unwrap_or(0)
            + cache_read.unwrap_or(0)
            + cache_creation.unwrap_or(0);
        let cost_usd = cost.unwrap_or(0.0);
        let text = format!("run {run_id} {status}: {tokens} tokens, ${cost_usd:.4}");
        let payload = json!({
            "run_id": run_id,
            "status": status,
            "cost_usd": cost_usd,
            "tokens": tokens,
            "input_tokens": input,
            "output_tokens": output,
            "cache_read_tokens": cache_read,
            "cache_creation_tokens": cache_creation,
        });
        let fact = Fact {
            tree_job_id: &job,
            branch: &branch,
            node_id: node.as_deref(),
            kind: Kind::RunClosed,
            author: DAEMON,
            text: &text,
            payload: Some(&payload),
        };
        match append(pool, fact).await {
            Ok(_) => written += 1,
            Err(error) => {
                tracing::warn!(run_id, %error, "could not write the run_closed journal fact");
            }
        }
    }
    written
}

/// A decision of a node was parked for an answer.
pub async fn decision_asked(pool: &SqlitePool, node_id: &str, decision_id: &str, question: &str) {
    let short: String = question.chars().take(200).collect();
    let text = format!("decision asked: {short}");
    record(
        pool,
        node_id,
        Kind::DecisionAsked,
        DAEMON,
        &text,
        json!({ "decision_id": decision_id }),
    )
    .await;
}

/// A decision was answered by `origin` (as the store records it); the author is the journal's
/// owner/conductor/auto and the raw origin stays in the payload.
pub async fn decision_answered(
    pool: &SqlitePool,
    node_id: &str,
    decision_id: &str,
    origin: &str,
    answer: &str,
) {
    let author = author_for_origin(origin);
    let text = format!(
        "decision answered by {author}: {}",
        answer.chars().take(200).collect::<String>()
    );
    record(
        pool,
        node_id,
        Kind::DecisionAnswered,
        author,
        &text,
        json!({ "decision_id": decision_id, "origin": origin }),
    )
    .await;
}

/// Paths were added to a node's `owned_paths`.
pub async fn widen_paths(pool: &SqlitePool, node_id: &str, added: &[String], author: &str) {
    if added.is_empty() {
        return;
    }
    let text = format!("widened owned paths: {}", added.join(", "));
    record(
        pool,
        node_id,
        Kind::WidenPaths,
        author,
        &text,
        json!({ "paths": added }),
    )
    .await;
}

/// What stopped a launch, from the account-limit refusal message.
pub fn classify_brake(message: &str) -> &'static str {
    let lower = message.to_lowercase();
    if lower.contains("plan limit") {
        "plan_pause"
    } else if lower.contains("failure breaker") {
        "circuit_breaker"
    } else if lower.contains("hour") {
        "hourly_limit"
    } else {
        "daily_limit"
    }
}

/// A launch of a node's run was refused by the account limits.
pub async fn brake(pool: &SqlitePool, node_id: &str, message: &str) {
    let reason = classify_brake(message);
    let text = format!("run held back: {reason}");
    record(
        pool,
        node_id,
        Kind::Brake,
        DAEMON,
        &text,
        json!({ "reason": reason, "message": message }),
    )
    .await;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn origins_map_to_the_three_journal_authors() {
        assert_eq!(author_for_origin("conductor"), "conductor");
        for auto in ["auto", "driver", "auto_default", "resolver", "judge"] {
            assert_eq!(author_for_origin(auto), "auto");
        }
        for owner in ["owner", "shell", "something-new"] {
            assert_eq!(author_for_origin(owner), "owner");
        }
    }

    #[test]
    fn brake_messages_are_told_apart() {
        assert_eq!(
            classify_brake("try later: claude runs are paused until 10:00 (plan limit)"),
            "plan_pause"
        );
        assert_eq!(
            classify_brake("try later: claude runs are paused until 10:00 (failure breaker)"),
            "circuit_breaker"
        );
        assert_eq!(
            classify_brake("claude runs reached the cap of 30 in the last hour"),
            "hourly_limit"
        );
        assert_eq!(
            classify_brake("claude runs reached the cap of 200 today"),
            "daily_limit"
        );
    }
}
