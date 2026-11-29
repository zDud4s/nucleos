//! What a node tells the tree journal: the three owner sentences it must give on close and the
//! optional `log` entries it may add on update.
//!
//! Wire names are Portuguese (`para_que_serve`, `o_que_fez`, `o_que_muda_para_ti`; `tentei`,
//! `falhou`, `decidi`, `nota`); the stored names are the English ones of `tree_journal`
//! (`purpose`, `what_it_did`, `what_changes_for_you`; `tried`, `failed`, `decided`, `note`).
//! Nothing is ever truncated: a text over its limit is refused with the limit named.

use serde::Deserialize;
use sqlx::SqlitePool;

use super::{Node, NodeError, NodeLimits};
use crate::tree_journal::{self, Fact, Kind};

/// The three sentences a closing node owes its owner.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
pub struct OwnerFields {
    #[serde(default)]
    pub para_que_serve: Option<String>,
    #[serde(default)]
    pub o_que_fez: Option<String>,
    #[serde(default)]
    pub o_que_muda_para_ti: Option<String>,
}

/// The owner sentences after validation: trimmed, non-empty, within the limit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CheckedOwner {
    pub purpose: String,
    pub what_it_did: String,
    pub what_changes_for_you: String,
}

impl OwnerFields {
    /// True when none of the three was sent (a daemon-side close, or a plain legacy caller).
    pub fn is_empty(&self) -> bool {
        self.para_que_serve.is_none()
            && self.o_que_fez.is_none()
            && self.o_que_muda_para_ti.is_none()
    }

    /// Requires all three, each non-blank and at most `limits.owner_field_max` characters.
    /// The refusal names every missing or over-long field at once so the agent can repeat once.
    pub fn check(&self, limits: &NodeLimits) -> Result<CheckedOwner, NodeError> {
        let max = limits.owner_field_max;
        let mut missing: Vec<&str> = Vec::new();
        let mut too_long: Vec<String> = Vec::new();
        let mut values: Vec<String> = Vec::new();
        for (name, value) in [
            ("para_que_serve", &self.para_que_serve),
            ("o_que_fez", &self.o_que_fez),
            ("o_que_muda_para_ti", &self.o_que_muda_para_ti),
        ] {
            let text = value.as_deref().map(str::trim).unwrap_or_default();
            if text.is_empty() {
                missing.push(name);
                continue;
            }
            let len = text.chars().count();
            if len > max {
                too_long.push(format!("{name} is {len} characters"));
            }
            values.push(text.to_owned());
        }
        if missing.is_empty() && too_long.is_empty() {
            let mut it = values.into_iter();
            return Ok(CheckedOwner {
                purpose: it.next().unwrap_or_default(),
                what_it_did: it.next().unwrap_or_default(),
                what_changes_for_you: it.next().unwrap_or_default(),
            });
        }
        let mut parts: Vec<String> = Vec::new();
        if !missing.is_empty() {
            parts.push(format!("missing or blank: {}", missing.join(", ")));
        }
        if !too_long.is_empty() {
            parts.push(format!(
                "over the limit of {max} characters: {}",
                too_long.join(", ")
            ));
        }
        Err(NodeError::Unprocessable(format!(
            "closing needs para_que_serve, o_que_fez and o_que_muda_para_ti, each at most {max} \
             characters; {}. Fix them and call node_close again",
            parts.join("; ")
        )))
    }
}

/// One optional journal line sent with `node_update`.
#[derive(Debug, Clone, Deserialize)]
pub struct LogArg {
    pub kind: String,
    pub text: String,
}

/// The wire kinds of a `log`.
pub const LOG_KINDS: &[&str] = &["tentei", "falhou", "decidi", "nota"];

fn log_kind(wire: &str) -> Option<Kind> {
    match wire {
        "tentei" => Some(Kind::Tried),
        "falhou" => Some(Kind::Failed),
        "decidi" => Some(Kind::Decided),
        "nota" => Some(Kind::Note),
        _ => None,
    }
}

/// Where a node's entries go: its tree job and the branch it works under.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Target {
    pub tree_job_id: String,
    pub branch: String,
}

/// The journal a node writes to, or `None` for a node outside any tree job. The branch is the one
/// whose top node is the node or its nearest ancestor; `root` when no ancestor leads a branch.
pub async fn target_of(pool: &SqlitePool, node: &Node) -> Result<Option<Target>, NodeError> {
    let job_id: Option<String> =
        sqlx::query_scalar("SELECT tree_job_id FROM work_nodes WHERE id = ?")
            .bind(&node.id)
            .fetch_optional(pool)
            .await?
            .flatten();
    let Some(tree_job_id) = job_id else {
        return Ok(None);
    };
    let job = crate::tree_job::store::load(pool, &tree_job_id)
        .await
        .map_err(|error| NodeError::Conflict(format!("could not load the tree job: {error:?}")))?;
    let Some(job) = job else {
        return Ok(None);
    };
    let mut cursor = Some(node.id.clone());
    let mut branch = "root".to_owned();
    // A tree is shallow; the bound only guards against a corrupt parent cycle.
    for _ in 0..64 {
        let Some(id) = cursor else { break };
        if let Some(found) = job
            .manifest
            .branches
            .values()
            .find(|candidate| candidate.node_id.as_deref() == Some(id.as_str()))
        {
            branch = found.name.clone();
            break;
        }
        cursor = sqlx::query_scalar("SELECT parent_id FROM work_nodes WHERE id = ?")
            .bind(&id)
            .fetch_optional(pool)
            .await?
            .flatten();
    }
    Ok(Some(Target {
        tree_job_id,
        branch,
    }))
}

/// A `log` that passed every check and only waits to be written.
#[derive(Debug, Clone)]
pub struct CheckedLog {
    kind: Kind,
    text: String,
    target: Target,
}

/// Validates a `log` before anything is written: the kind, the text (never shortened), the node's
/// cap and that the node has a journal at all.
pub async fn check_log(
    pool: &SqlitePool,
    node: &Node,
    limits: &NodeLimits,
    log: &LogArg,
) -> Result<CheckedLog, NodeError> {
    let kind = log_kind(log.kind.trim()).ok_or_else(|| {
        NodeError::Unprocessable(format!(
            "log kind must be one of {}, not {:?}",
            LOG_KINDS.join(", "),
            log.kind
        ))
    })?;
    let text = log.text.trim();
    if text.is_empty() {
        return Err(NodeError::Unprocessable(
            "log text must not be blank".to_owned(),
        ));
    }
    let len = text.chars().count();
    if len > limits.log_text_max {
        return Err(NodeError::Unprocessable(format!(
            "log text is {len} characters; the limit is {}. Shorten it and send it again",
            limits.log_text_max
        )));
    }
    if tree_journal::count_node_agent_entries(pool, &node.id).await? >= limits.log_cap {
        return Err(NodeError::Unprocessable(format!(
            "this node already wrote {} log entries, which is the limit per node",
            limits.log_cap
        )));
    }
    let Some(target) = target_of(pool, node).await? else {
        return Err(NodeError::Conflict(
            "this node is not part of a tree job, so it has no journal to log to".to_owned(),
        ));
    };
    Ok(CheckedLog {
        kind,
        text: text.to_owned(),
        target,
    })
}

/// Writes a checked `log`; the daemon stamps the time and the author is the node.
pub async fn write_log(
    pool: &SqlitePool,
    node_id: &str,
    log: &CheckedLog,
) -> Result<(), NodeError> {
    tree_journal::append(
        pool,
        Fact {
            tree_job_id: &log.target.tree_job_id,
            branch: &log.target.branch,
            node_id: Some(node_id),
            kind: log.kind,
            author: node_id,
            text: &log.text,
            payload: None,
        },
    )
    .await?;
    Ok(())
}

/// Appends the "fecho" entry of a node that closed with its three sentences stored. Best effort:
/// the close is already committed, so a failure is logged and never undoes it.
pub async fn write_close_entry(pool: &SqlitePool, node: &Node) {
    type OwnerFields = (Option<String>, Option<String>, Option<String>);
    let row: Result<Option<OwnerFields>, sqlx::Error> =
        sqlx::query_as(
            "SELECT purpose, what_it_did, what_changes_for_you FROM work_nodes WHERE id = ?",
        )
        .bind(&node.id)
        .fetch_optional(pool)
        .await;
    let (purpose, did, changes) = match row {
        Ok(Some((Some(purpose), Some(did), Some(changes)))) => (purpose, did, changes),
        Ok(_) => return,
        Err(error) => {
            tracing::warn!(node = %node.id, %error, "could not read the owner fields");
            return;
        }
    };
    let target = match target_of(pool, node).await {
        Ok(Some(target)) => target,
        Ok(None) => return,
        Err(error) => {
            tracing::warn!(node = %node.id, %error, "could not resolve the journal of the node");
            return;
        }
    };
    let payload = serde_json::json!({
        "status": node.status,
        "para_que_serve": purpose,
        "o_que_fez": did,
        "o_que_muda_para_ti": changes,
    });
    let text = format!("{did} — {changes}");
    let written = tree_journal::append(
        pool,
        Fact {
            tree_job_id: &target.tree_job_id,
            branch: &target.branch,
            node_id: Some(&node.id),
            kind: Kind::Close,
            author: &node.id,
            text: &text,
            payload: Some(&payload),
        },
    )
    .await;
    if let Err(error) = written {
        tracing::warn!(node = %node.id, %error, "could not write the close journal entry");
    }
}

/// Stores the three checked sentences on the node's columns. Used before a tree node's report is
/// recorded, so the driver's later close (which sends none) keeps them.
pub async fn store_owner(
    pool: &SqlitePool,
    node_id: &str,
    owner: &CheckedOwner,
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
