//! What a node tells the tree journal: the `log` line of `node_update` (its shape, checks and
//! write), the branch a node's entries are filed on and the early store of the owner sentences.
//!
//! A kind is taken by its stored name (`tried`, `failed`, `decided`, `note`) or its Portuguese one
//! (`tentei`, `falhou`, `decidi`, `nota`).

use serde::Deserialize;
use sqlx::SqlitePool;

use super::{CheckedOwnerFields, Node, NodeError, NodeLimits};
use crate::tree_journal::Kind;

/// One journal line an agent writes about its own node through `node_update`. The daemon sets the
/// time and the author, and files it on the node's branch.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct LogArgs {
    /// One of `tried`, `failed`, `decided`, `note` (or `tentei`, `falhou`, `decidi`, `nota`).
    pub kind: String,
    /// At most `limits.log_text_max` characters; it is refused, never shortened.
    pub text: String,
}

/// The agent-writable kind a wire name stands for; `None` for any other name.
fn log_kind(wire: &str) -> Option<Kind> {
    match wire {
        "tentei" => Some(Kind::Tried),
        "falhou" => Some(Kind::Failed),
        "decidi" => Some(Kind::Decided),
        "nota" => Some(Kind::Note),
        other => Kind::parse(other).filter(|kind| kind.is_agent()),
    }
}

/// Checks a log line against the limits and the node's cap before anything is written. A node that
/// belongs to no tree job has no journal, so a line for it is refused instead of dropped.
pub(super) async fn check_log(
    pool: &SqlitePool,
    node: &Node,
    limits: &NodeLimits,
    log: &LogArgs,
) -> Result<Kind, NodeError> {
    let kind = log_kind(log.kind.trim()).ok_or_else(|| {
        NodeError::Unprocessable(format!(
            "log.kind must be one of tried, failed, decided, note, not {:?}",
            log.kind
        ))
    })?;
    if log.text.trim().is_empty() {
        return Err(NodeError::Unprocessable(
            "log.text may not be blank".to_owned(),
        ));
    }
    let length = log.text.chars().count();
    if length > limits.log_text_max {
        return Err(NodeError::Unprocessable(format!(
            "log.text is {length} characters; the limit is {}. Shorten it and send it again",
            limits.log_text_max
        )));
    }
    if tree_job_id_of(pool, &node.id).await?.is_none() {
        return Err(NodeError::Unprocessable(
            "this node belongs to no tree job, so it has no journal to log to".to_owned(),
        ));
    }
    if crate::tree_journal::count_node_agent_entries(pool, &node.id).await? >= limits.log_cap {
        return Err(NodeError::Unprocessable(format!(
            "this node already wrote {} journal entries, which is the limit per node",
            limits.log_cap
        )));
    }
    Ok(kind)
}

/// The tree job a node belongs to; `None` for a node of the legacy `tree.py` route or a plain node.
/// Takes any executor, so a caller holding a transaction reads on it instead of asking the pool
/// for a second connection.
pub(super) async fn tree_job_id_of(
    executor: impl sqlx::SqliteExecutor<'_>,
    id: &str,
) -> Result<Option<String>, sqlx::Error> {
    let job: Option<Option<String>> =
        sqlx::query_scalar("SELECT tree_job_id FROM work_nodes WHERE id = ?")
            .bind(id)
            .fetch_optional(executor)
            .await?;
    Ok(job.flatten())
}

/// The branch of the tree job whose node is `node_id` or its nearest ancestor. A node above every
/// branch (the tree's root) answers the job's feature branch, or the job id without one. `None`
/// when the job cannot be read.
pub async fn journal_branch(pool: &SqlitePool, tree_job_id: &str, node_id: &str) -> Option<String> {
    let job = crate::tree_job::store::load(pool, tree_job_id)
        .await
        .ok()
        .flatten()?;
    let mut current = node_id.to_owned();
    // The tree is a few levels deep; the bound only guards a parent cycle in a corrupt row.
    for _ in 0..64 {
        if let Some((name, _)) = job
            .manifest
            .branches
            .iter()
            .find(|(_, branch)| branch.node_id.as_deref() == Some(current.as_str()))
        {
            return Some(name.clone());
        }
        let parent: Option<Option<String>> =
            sqlx::query_scalar("SELECT parent_id FROM work_nodes WHERE id = ?")
                .bind(&current)
                .fetch_optional(pool)
                .await
                .ok()?;
        match parent.flatten() {
            Some(parent) => current = parent,
            None => break,
        }
    }
    Some(job.feature_branch.clone().unwrap_or_else(|| job.id.clone()))
}

/// Files an agent's log line on the node's branch. The author is the node and the time is now.
pub(super) async fn append_log(
    pool: &SqlitePool,
    node: &Node,
    kind: Kind,
    text: &str,
) -> Result<(), NodeError> {
    let Some(job_id) = tree_job_id_of(pool, &node.id).await? else {
        return Ok(());
    };
    let Some(branch) = journal_branch(pool, &job_id, &node.id).await else {
        return Err(NodeError::Conflict(format!(
            "the journal of tree job {job_id} cannot be read, so the log line was not written"
        )));
    };
    crate::tree_journal::append(
        pool,
        crate::tree_journal::Fact {
            tree_job_id: &job_id,
            branch: &branch,
            node_id: Some(&node.id),
            kind,
            author: &node.id,
            text,
            payload: None,
        },
    )
    .await?;
    Ok(())
}

/// Stores the three checked sentences on the node's columns. Used before a tree node's report is
/// recorded, so the driver's later close (which sends none) keeps them.
pub async fn store_owner(
    pool: &SqlitePool,
    node_id: &str,
    owner: &CheckedOwnerFields,
) -> Result<(), NodeError> {
    sqlx::query(
        "UPDATE work_nodes SET purpose = ?, what_it_did = ?, what_changes_for_you = ? WHERE id = ?",
    )
    .bind(&owner.purpose)
    .bind(&owner.what_it_did)
    .bind(&owner.what_changes_for_you)
    .bind(node_id)
    .execute(pool)
    .await?;
    Ok(())
}
