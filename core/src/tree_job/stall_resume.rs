//! Answering a stall question resumes the branches the question names.
//!
//! The stall question (see `stalled`) is asked on the root, but the blockers it lists are branches,
//! some of them parked. The root's answer alone moves none of them, so the next quiet period would
//! ask the same question again. This module puts every parked branch of the tree back where it was
//! and starts its node again, as answering that branch's own park decision would.

use serde_json::Value;

use super::decisions::{self, Decision};
use super::relaunch::{answer_and_relaunch_inner, relaunch_after_answer};
use super::store;
use crate::state::AppState;

const PARKED: &str = "parked";

/// The branches an answer to a stall question put back to work, with the runs started for them.
#[derive(Debug, Default)]
pub(super) struct Resumed {
    pub names: Vec<String>,
    pub runs: Vec<i64>,
    /// Branches whose resume waits behind the live-branch cap.
    pub queued: Vec<String>,
}

/// A parked branch that left a state to go back to.
struct Target {
    name: String,
    node_id: Option<String>,
    decision_id: Option<String>,
}

/// Resumes every parked branch of the tree `stall` was asked about, answering the branch's own
/// still-open park decision with `text` when it has one. A branch that cannot be resumed is logged
/// and left parked.
pub(super) async fn resume_parked_branches(
    state: &AppState,
    stall: &Decision,
    text: &str,
    origin: &str,
) -> Resumed {
    let mut resumed = Resumed::default();
    let Some(tree_id) = stall.tree_id.as_deref() else {
        return resumed;
    };
    let Ok(Some(job)) = store::load(&state.pool, tree_id).await else {
        return resumed;
    };
    let targets: Vec<Target> = job
        .manifest
        .branches
        .iter()
        .filter(|(_, branch)| {
            branch.state == PARKED
                && branch
                    .park
                    .as_ref()
                    .and_then(|record| record.get("prev_state"))
                    .and_then(Value::as_str)
                    .is_some_and(|prev| !prev.is_empty())
        })
        .map(|(name, branch)| Target {
            name: name.clone(),
            node_id: branch.node_id.clone(),
            decision_id: branch
                .park
                .as_ref()
                .and_then(|record| record.get("decision_id"))
                .and_then(Value::as_str)
                .map(str::to_owned),
        })
        .collect();
    for target in targets {
        let run = resume_one(state, stall, &target, tree_id, text, origin).await;
        if !still_parked(state, tree_id, &target.name).await {
            resumed.names.push(target.name.clone());
            resumed.runs.extend(run);
        } else if is_queued_now(state, tree_id, &target.name).await {
            resumed.queued.push(target.name.clone());
        }
    }
    resumed
}

/// Resumes one branch and returns the run started for its node, if any.
async fn resume_one(
    state: &AppState,
    stall: &Decision,
    target: &Target,
    tree_id: &str,
    text: &str,
    origin: &str,
) -> Option<i64> {
    let pool = &state.pool;
    if let Some(decision_id) = target.decision_id.as_deref() {
        let status: Option<String> =
            sqlx::query_scalar("SELECT status FROM decisions WHERE id = ?")
                .bind(decision_id)
                .fetch_optional(pool)
                .await
                .ok()
                .flatten();
        if status.as_deref() == Some(decisions::STATUS_OPEN) {
            match answer_and_relaunch_inner(state, decision_id, text, origin, None).await {
                Ok(answered) => return answered.relaunched,
                Err(error) => {
                    tracing::warn!(tree = tree_id, branch = %target.name, %error, "stall answer: the branch's own decision was not answered")
                }
            }
        }
    }
    // No open decision of its own: put the branch back directly.
    let lock = super::http::job_lock(tree_id);
    {
        let _guard = lock.lock().await;
        let Ok(Some(mut job)) = store::load(pool, tree_id).await else {
            return None;
        };
        let branch = job.manifest.branches.get_mut(&target.name)?;
        if branch.state != PARKED || decisions::restore_parked(branch).is_err() {
            return None;
        }
        let node = target.node_id.as_deref()?;
        // The slot cap holds here as on any answered park: no free slot queues the resume.
        let resumed = serde_json::to_string(&job.manifest).ok()?;
        let settled = match super::resume_queue::settle(pool, tree_id, node, resumed, text, origin)
            .await
        {
            Ok(settled) => settled,
            Err(error) => {
                tracing::warn!(tree = tree_id, branch = %target.name, %error, "stall answer: could not settle the resume");
                return None;
            }
        };
        job.manifest = serde_json::from_str(&settled.manifest).ok()?;
        job.updated_at = super::open::now();
        if let Err(error) = store::update(pool, &job).await {
            tracing::warn!(tree = tree_id, branch = %target.name, %error, "stall answer: could not resume the branch");
            return None;
        }
        drop(settled.admission);
        if settled.held {
            return None;
        }
    }
    let node = target.node_id.as_deref()?;
    super::journal_facts::unpark(
        pool,
        node,
        target.decision_id.as_deref().unwrap_or_default(),
        origin,
        text,
    )
    .await;
    relaunch_after_answer(state, stall, node, text).await
}

/// Whether the branch holds an answered resume that waits for a slot.
async fn is_queued_now(state: &AppState, tree_id: &str, name: &str) -> bool {
    match store::load(&state.pool, tree_id).await {
        Ok(Some(job)) => job
            .manifest
            .branches
            .get(name)
            .is_some_and(super::resume_queue::is_queued),
        _ => false,
    }
}

/// Whether the branch is still parked (a branch the resume queue holds for room stays parked).
async fn still_parked(state: &AppState, tree_id: &str, name: &str) -> bool {
    match store::load(&state.pool, tree_id).await {
        Ok(Some(job)) => job
            .manifest
            .branches
            .get(name)
            .is_some_and(|branch| branch.state == PARKED),
        _ => true,
    }
}
