//! Decision triage: the class a triage run gives an open decision, and the proposal it makes.
//!
//! Triage only PROPOSES. Nothing here answers a decision: the answer stays with the owner or the
//! conductor. This file holds the class, the reading of a model reply, and the worker: it takes the
//! open decisions nobody has triaged, asks a [`TriageEngine`] (the seam a real, per-project engine
//! plugs into; tests use a fake) and stores class + proposal. It writes only `triage_class`,
//! `proposed_answer` and `triage_run_id`: it never answers.
//!
//! - One triage per decision: a stored class is never overwritten, so a reopened decision keeps it.
//! - A re-asked identical question (same text on another decision that has a class) reuses that
//!   class and proposal without a run.
//! - Fail open: an engine error, timeout or unreadable reply stores `unclassified`, which the
//!   events stream and the list treat as no class (the event goes out as it always did).

use std::time::Duration;

use serde::Deserialize;
use sqlx::SqlitePool;

/// What a triage run decided about a decision.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Class {
    /// A cap or admission wait, a known repeat, or a duplicate of an identical question.
    Noise,
    /// Has a concrete proposed answer.
    Technical,
    /// Never auto-proposable: drop/abandon, start-refused, governance approvals, product choices.
    Owner,
}

impl Class {
    /// The stored text.
    pub fn as_str(self) -> &'static str {
        match self {
            Class::Noise => "noise",
            Class::Technical => "technical",
            Class::Owner => "owner",
        }
    }

    /// `None` for anything else, including the stored `unclassified` marker of a failed run.
    pub fn parse(text: &str) -> Option<Self> {
        match text.trim().to_ascii_lowercase().as_str() {
            "noise" => Some(Class::Noise),
            "technical" => Some(Class::Technical),
            "owner" => Some(Class::Owner),
            _ => None,
        }
    }
}

/// A validated triage result: the class, and a proposal only for `technical`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Triage {
    pub class: Class,
    pub proposed_answer: Option<String>,
}

#[derive(Deserialize)]
struct Reply {
    class: String,
    #[serde(default)]
    proposed_answer: Option<String>,
}

/// Reads a model reply (a JSON object, possibly inside a fence or after prose). `None` when it has
/// no valid class, or says `technical` without a proposal: the caller then fails open. A proposal
/// on `noise` or `owner` is dropped, so an owner decision never carries one.
pub fn parse_reply(text: &str) -> Option<Triage> {
    let start = text.find('{')?;
    let end = text.rfind('}')?;
    let reply: Reply = serde_json::from_str(text.get(start..=end)?).ok()?;
    let class = Class::parse(&reply.class)?;
    let proposal = reply
        .proposed_answer
        .map(|p| p.trim().to_owned())
        .filter(|p| !p.is_empty());
    match class {
        Class::Technical => Some(Triage {
            class,
            proposed_answer: Some(proposal?),
        }),
        Class::Noise | Class::Owner => Some(Triage {
            class,
            proposed_answer: None,
        }),
    }
}

/// The stored class of a triage that failed or was off.
pub const UNCLASSIFIED: &str = "unclassified";

/// What the engine is shown. Tree and node state and the node report are gathered by the engine
/// from `tree_id` / `node_id`, so the worker holds no knowledge of where they live.
#[derive(Debug, Clone)]
pub struct Input {
    pub decision_id: String,
    pub tree_id: Option<String>,
    pub node_id: Option<String>,
    pub question: String,
}

/// One engine reply: the raw text (read by [`parse_reply`]) and the run that produced it.
#[derive(Debug, Clone)]
pub struct EngineReply {
    pub text: String,
    pub run_id: Option<String>,
}

/// The seam to the cheapest configured engine of the project. It must respect the existing caps
/// and host capacity; an `Err` (unavailable, capped, refused) makes the worker fail open.
#[async_trait::async_trait]
pub trait TriageEngine: Send + Sync {
    async fn triage(&self, input: &Input) -> Result<EngineReply, String>;
}

/// The prompt a real engine is given for `input`.
pub fn prompt(input: &Input) -> String {
    format!(
        "Classify this open decision of a NucleOS tree. Reply with one JSON object \
         {{\"class\": \"noise|technical|owner\", \"proposed_answer\": \"...\"}}.\n\
         noise: a cap or admission wait, a known repeat, a duplicate of an open or answered \
         identical question. technical: you can propose a concrete answer (give it). owner: never \
         propose: drop/abandon, start-refused, nucleos.tests.yaml or governance approvals, product \
         choices. You only propose; you answer nothing.\n\
         Decision {} (tree {}, node {}):\n{}",
        input.decision_id,
        input.tree_id.as_deref().unwrap_or("-"),
        input.node_id.as_deref().unwrap_or("-"),
        input.question
    )
}

type Pending = (String, Option<String>, Option<String>, String);

/// Triages every open decision with no class yet, oldest first. Returns how many were settled
/// (classified or marked `unclassified`). Each engine call is bounded by `limit`.
pub async fn triage_pending(
    pool: &SqlitePool,
    engine: &dyn TriageEngine,
    limit: Duration,
) -> sqlx::Result<usize> {
    let rows: Vec<Pending> = sqlx::query_as(
        "SELECT id, tree_id, node_id, question FROM decisions
         WHERE status = 'open' AND triage_class IS NULL ORDER BY at, rowid",
    )
    .fetch_all(pool)
    .await?;
    let mut done = 0;
    for (id, tree_id, node_id, question) in rows {
        if reuse_previous(pool, &id, &question).await? {
            done += 1;
            continue;
        }
        let input = Input {
            decision_id: id.clone(),
            tree_id,
            node_id,
            question,
        };
        let outcome = tokio::time::timeout(limit, engine.triage(&input)).await;
        let (class, proposal, run) = match outcome {
            Ok(Ok(reply)) => match parse_reply(&reply.text) {
                Some(t) => (t.class.as_str(), t.proposed_answer, reply.run_id),
                None => (UNCLASSIFIED, None, reply.run_id),
            },
            _ => (UNCLASSIFIED, None, None),
        };
        store(pool, &id, class, proposal.as_deref(), run.as_deref()).await?;
        done += 1;
    }
    Ok(done)
}

/// Copies the class and proposal of an identical question already triaged. True when it did.
async fn reuse_previous(pool: &SqlitePool, id: &str, question: &str) -> sqlx::Result<bool> {
    let previous: Option<(String, Option<String>, Option<String>)> = sqlx::query_as(
        "SELECT triage_class, proposed_answer, triage_run_id FROM decisions
         WHERE question = ? AND id != ? AND triage_class IN ('noise', 'technical', 'owner')
         ORDER BY at DESC, rowid DESC LIMIT 1",
    )
    .bind(question)
    .bind(id)
    .fetch_optional(pool)
    .await?;
    let Some((class, proposal, run)) = previous else {
        return Ok(false);
    };
    store(pool, id, &class, proposal.as_deref(), run.as_deref()).await?;
    Ok(true)
}

/// Writes the triage once: a decision that already has a class keeps it.
async fn store(
    pool: &SqlitePool,
    id: &str,
    class: &str,
    proposal: Option<&str>,
    run: Option<&str>,
) -> sqlx::Result<()> {
    sqlx::query(
        "UPDATE decisions SET triage_class = ?, proposed_answer = ?, triage_run_id = ?
         WHERE id = ? AND triage_class IS NULL",
    )
    .bind(class)
    .bind(proposal)
    .bind(run)
    .bind(id)
    .execute(pool)
    .await?;
    Ok(())
}

#[cfg(test)]
#[path = "decision_triage_tests.rs"]
mod tests;
