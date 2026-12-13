//! Work nodes: a bounded tree of delegated work (`root -> orchestrator -> leaf`).
//!
//! A long task is split so that no single session has to carry all of it. Every node records its
//! goal, the path globs it owns (so siblings cannot collide), its budget, and, once closed, a short
//! summary plus the path of the handoff file it wrote. The limits (depth, width, summary length)
//! are configurable per worktree through `.nucleos/workflow/speed.yaml` and enforced here, not in
//! the schema. A node that closes as `handoff` also files a `rework` row in `workflow_records`, so
//! the audit can count how often a task outgrew its context.

use std::fmt;
use std::path::Path;

use axum::http::StatusCode;
use serde::{Deserialize, Serialize};
use serde_json::{Map, json};
use sqlx::{SqliteConnection, SqlitePool};

use crate::storage::begin_write;
use crate::workflow_records::{self, RecordArgs};

mod journal;
mod paths;
pub use journal::{LogArgs, journal_branch, store_owner};
use journal::{append_log, check_log, tree_job_id_of};
pub(crate) use paths::check_containment;
pub use paths::{globs_overlap, normalise_glob, path_contained, sets_overlap};

/// The most characters a `View::Brief` text may hold.
pub const BRIEF_MAX_CHARS: usize = 16_000;

const TRUNCATION_MARKER: &str = "…(truncated)";

pub const KIND_ROOT: &str = "root";
pub const KIND_ORCHESTRATOR: &str = "orchestrator";
pub const KIND_LEAF: &str = "leaf";

/// The closed vocabulary of a node's status, the same six values the migration's CHECK allows.
pub const STATUSES: &[&str] = &["planned", "running", "done", "blocked", "handoff", "failed"];

/// The statuses a node can be closed with.
pub const CLOSE_STATUSES: &[&str] = &["done", "blocked", "handoff", "failed"];

/// The statuses that mean "no more work happens under this node".
const CLOSED_STATUSES: &[&str] = &["done", "failed", "handoff", "blocked"];

/// `SELECT <every column> FROM work_nodes <tail>` as a compile-time literal, so sqlx accepts it.
macro_rules! select_nodes {
    ($tail:literal) => {
        concat!(
            "SELECT id, project_id, root_id, parent_id, depth, kind, title, goal, status, \
             owned_paths, pointers, budget_tokens, context_peak, summary, handoff_path, decisions, run_id, \
             session_id, chat_id, task_id, created_at, updated_at, closed_at FROM work_nodes ",
            $tail
        )
    };
}

// After `select_nodes!`: a child module sees only the macros defined above its declaration.
mod tree;
pub use tree::{Tree, TreeNode, View, render, tree};

// ---------------------------------------------------------------------------------------------
// Limits
// ---------------------------------------------------------------------------------------------

/// The default longest owner sentence of a close and the longest journal log text, in characters.
pub const OWNER_TEXT_MAX: usize = 300;

/// The default `nodes.leaf_budget`, in tokens.
pub const DEFAULT_LEAF_BUDGET: i64 = 120_000;

/// How deep, how wide and how verbose a work tree may get.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(default)]
pub struct NodeLimits {
    /// The optional deepest `depth` a node may have (the root is 0).
    pub max_depth: Option<i64>,
    /// The most `planned`/`running` children one node may have at a time.
    pub max_width: i64,
    /// The longest `summary` accepted on close, in characters.
    pub summary_max: usize,
    /// The longest `purpose` a close may carry, in characters.
    pub purpose_max: usize,
    /// The longest `what_it_did` a close may carry, in characters.
    pub what_it_did_max: usize,
    /// The longest `what_changes_for_you` a close may carry, in characters.
    pub what_changes_for_you_max: usize,
    /// The longest text of one journal entry written through `node_update`'s `log`, in characters.
    pub log_text_max: usize,
    /// The most `log` entries one node may write.
    pub log_cap: i64,
    /// The most tokens one leaf's work may be estimated at; a larger piece becomes an
    /// orchestrator (see `tree_job::partition`).
    pub leaf_budget: i64,
    /// The files and directories (a `/`-ending entry) every node may edit whatever it owns; see
    /// `node_scope`.
    pub shared_files: Vec<String>,
}

impl Default for NodeLimits {
    fn default() -> Self {
        Self {
            max_depth: None,
            max_width: 6,
            summary_max: 1500,
            purpose_max: OWNER_TEXT_MAX,
            what_it_did_max: OWNER_TEXT_MAX,
            what_changes_for_you_max: OWNER_TEXT_MAX,
            log_text_max: OWNER_TEXT_MAX,
            log_cap: crate::tree_journal::NODE_LOG_CAP,
            leaf_budget: DEFAULT_LEAF_BUDGET,
            shared_files: crate::node_scope::DEFAULT_SHARED_FILES
                .iter()
                .map(|entry| (*entry).to_owned())
                .collect(),
        }
    }
}

impl NodeLimits {
    /// Best-effort read of `<root>/.nucleos/workflow/speed.yaml`. The keys sit at the top level or
    /// under a `nodes:` mapping; a missing file, a parse error or a wrong type leaves the default.
    pub fn load(worktree_root: Option<&Path>) -> NodeLimits {
        let mut limits = NodeLimits::default();
        let Some(root) = worktree_root else {
            return limits;
        };
        let Ok(text) = std::fs::read_to_string(root.join(".nucleos/workflow/speed.yaml")) else {
            return limits;
        };
        let Ok(doc) = serde_yaml::from_str::<serde_yaml::Value>(&text) else {
            return limits;
        };
        let pick = |key: &str| -> Option<u64> {
            doc.get("nodes")
                .and_then(|nodes| nodes.get(key))
                .or_else(|| doc.get(key))
                .and_then(serde_yaml::Value::as_u64)
        };
        if let Some(value) = pick("max_depth").and_then(|v| i64::try_from(v).ok()) {
            limits.max_depth = Some(value);
        }
        if let Some(value) = pick("max_width").and_then(|v| i64::try_from(v).ok()) {
            limits.max_width = value;
        }
        if let Some(value) = pick("summary_max").and_then(|v| usize::try_from(v).ok()) {
            limits.summary_max = value;
        }
        // `owner_field_max` sets the three owner limits at once; each one's own key wins.
        if let Some(value) = pick("owner_field_max").and_then(|v| usize::try_from(v).ok()) {
            limits.purpose_max = value;
            limits.what_it_did_max = value;
            limits.what_changes_for_you_max = value;
        }
        if let Some(value) = pick("purpose_max").and_then(|v| usize::try_from(v).ok()) {
            limits.purpose_max = value;
        }
        if let Some(value) = pick("what_it_did_max").and_then(|v| usize::try_from(v).ok()) {
            limits.what_it_did_max = value;
        }
        if let Some(value) = pick("what_changes_for_you_max").and_then(|v| usize::try_from(v).ok())
        {
            limits.what_changes_for_you_max = value;
        }
        if let Some(value) = pick("log_text_max").and_then(|v| usize::try_from(v).ok()) {
            limits.log_text_max = value;
        }
        if let Some(value) = pick("log_cap").and_then(|v| i64::try_from(v).ok()) {
            limits.log_cap = value;
        }
        if let Some(value) = pick("leaf_budget").and_then(|v| i64::try_from(v).ok()) {
            limits.leaf_budget = value;
        }
        // A sequence of strings replaces the default list; anything else (a scalar, a mapping, a
        // sequence holding a non-string) leaves it.
        let shared = doc
            .get("nodes")
            .and_then(|nodes| nodes.get("shared_files"))
            .or_else(|| doc.get("shared_files"))
            .and_then(serde_yaml::Value::as_sequence)
            .and_then(|items| {
                items
                    .iter()
                    .map(|item| item.as_str().map(str::to_owned))
                    .collect::<Option<Vec<String>>>()
            });
        if let Some(shared) = shared {
            limits.shared_files = shared;
        }
        limits
    }
}

// ---------------------------------------------------------------------------------------------
// Errors
// ---------------------------------------------------------------------------------------------

#[derive(Debug)]
pub enum NodeError {
    /// 400: the request itself is malformed.
    Invalid(String),
    /// 409: the request is well formed but the tree's state refuses it.
    Conflict(String),
    /// 422: a precondition on the content failed (summary too long, handoff file missing).
    Unprocessable(String),
    /// 404.
    NotFound,
    /// 500.
    Db(sqlx::Error),
}

impl fmt::Display for NodeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            NodeError::Invalid(m) | NodeError::Conflict(m) | NodeError::Unprocessable(m) => {
                f.write_str(m)
            }
            NodeError::NotFound => f.write_str("work node not found"),
            NodeError::Db(error) => write!(f, "database error: {error}"),
        }
    }
}

impl std::error::Error for NodeError {}

impl From<sqlx::Error> for NodeError {
    fn from(error: sqlx::Error) -> Self {
        NodeError::Db(error)
    }
}

impl NodeError {
    pub fn status_code(&self) -> StatusCode {
        match self {
            NodeError::Invalid(_) => StatusCode::BAD_REQUEST,
            NodeError::Conflict(_) => StatusCode::CONFLICT,
            NodeError::Unprocessable(_) => StatusCode::UNPROCESSABLE_ENTITY,
            NodeError::NotFound => StatusCode::NOT_FOUND,
            NodeError::Db(_) => StatusCode::INTERNAL_SERVER_ERROR,
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Rows
// ---------------------------------------------------------------------------------------------

#[derive(sqlx::FromRow)]
struct NodeRow {
    id: String,
    project_id: Option<String>,
    root_id: String,
    parent_id: Option<String>,
    depth: i64,
    kind: String,
    title: String,
    goal: String,
    status: String,
    owned_paths: String,
    pointers: String,
    budget_tokens: Option<i64>,
    context_peak: Option<i64>,
    summary: Option<String>,
    handoff_path: Option<String>,
    decisions: String,
    run_id: Option<String>,
    session_id: Option<String>,
    chat_id: Option<String>,
    task_id: Option<String>,
    created_at: String,
    updated_at: String,
    closed_at: Option<String>,
}

/// One stored node, with its JSON array columns parsed.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Node {
    pub id: String,
    pub project_id: Option<String>,
    pub root_id: String,
    pub parent_id: Option<String>,
    pub depth: i64,
    pub kind: String,
    pub title: String,
    pub goal: String,
    pub status: String,
    pub owned_paths: Vec<String>,
    /// Files the parent pointed this node at to start from.
    pub pointers: Vec<String>,
    pub budget_tokens: Option<i64>,
    pub context_peak: Option<i64>,
    pub summary: Option<String>,
    pub handoff_path: Option<String>,
    pub decisions: Vec<String>,
    pub run_id: Option<String>,
    pub session_id: Option<String>,
    pub chat_id: Option<String>,
    pub task_id: Option<String>,
    pub created_at: String,
    pub updated_at: String,
    pub closed_at: Option<String>,
}

impl From<NodeRow> for Node {
    fn from(row: NodeRow) -> Self {
        Node {
            owned_paths: serde_json::from_str(&row.owned_paths).unwrap_or_default(),
            pointers: serde_json::from_str(&row.pointers).unwrap_or_default(),
            decisions: serde_json::from_str(&row.decisions).unwrap_or_default(),
            id: row.id,
            project_id: row.project_id,
            root_id: row.root_id,
            parent_id: row.parent_id,
            depth: row.depth,
            kind: row.kind,
            title: row.title,
            goal: row.goal,
            status: row.status,
            budget_tokens: row.budget_tokens,
            context_peak: row.context_peak,
            summary: row.summary,
            handoff_path: row.handoff_path,
            run_id: row.run_id,
            session_id: row.session_id,
            chat_id: row.chat_id,
            task_id: row.task_id,
            created_at: row.created_at,
            updated_at: row.updated_at,
            closed_at: row.closed_at,
        }
    }
}

/// The node with this id, or `NotFound`.
pub async fn get(pool: &SqlitePool, id: &str) -> Result<Node, NodeError> {
    let row: Option<NodeRow> = sqlx::query_as(select_nodes!("WHERE id = ?"))
        .bind(id)
        .fetch_optional(pool)
        .await?;
    row.map(Node::from).ok_or(NodeError::NotFound)
}

/// Moves every node bound to run `from` onto run `to`, the run that continues it: `run_id`,
/// `session_id` and a `work_node_runs` row, as a launch binds a node. The history row of `from`
/// stays. On the caller's connection, so it lands with the rest of a hand-over.
pub(crate) async fn rebind_run(
    conn: &mut SqliteConnection,
    from: i64,
    to: i64,
) -> sqlx::Result<()> {
    // The history first: after the update no node names `from` any more.
    sqlx::query(
        "INSERT OR IGNORE INTO work_node_runs (node_id, run_id)
         SELECT id, ? FROM work_nodes WHERE run_id = ?",
    )
    .bind(to)
    .bind(from.to_string())
    .execute(&mut *conn)
    .await?;
    sqlx::query(
        "UPDATE work_nodes SET run_id = ?, session_id = (SELECT session_id FROM runs WHERE id = ?),
                updated_at = ?
         WHERE run_id = ?",
    )
    .bind(to.to_string())
    .bind(to)
    .bind(chrono::Utc::now().to_rfc3339())
    .bind(from.to_string())
    .execute(&mut *conn)
    .await?;
    Ok(())
}

/// [`get`] on a connection the caller holds, so a write transaction reads what it will change.
async fn get_on(conn: &mut SqliteConnection, id: &str) -> Result<Node, NodeError> {
    let row: Option<NodeRow> = sqlx::query_as(select_nodes!("WHERE id = ?"))
        .bind(id)
        .fetch_optional(conn)
        .await?;
    row.map(Node::from).ok_or(NodeError::NotFound)
}

// ---------------------------------------------------------------------------------------------
// Open
// ---------------------------------------------------------------------------------------------

#[derive(Debug, Clone, Default, Deserialize)]
pub struct OpenArgs {
    #[serde(default)]
    pub parent_id: Option<String>,
    pub kind: String,
    pub title: String,
    pub goal: String,
    #[serde(default)]
    pub owned_paths: Vec<String>,
    /// Files to start from, as paths; stored as given, `[]` when absent.
    #[serde(default)]
    pub pointers: Vec<String>,
    #[serde(default)]
    pub budget_tokens: Option<i64>,
    #[serde(default)]
    pub task_id: Option<String>,
    #[serde(default)]
    pub session_id: Option<String>,
    #[serde(default)]
    pub chat_id: Option<String>,
    #[serde(default)]
    pub run_id: Option<String>,
    /// The subagent that opened the node, stamped by the hook. Recorded, not yet read.
    #[serde(default)]
    pub agent_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Opened {
    pub id: String,
    pub root_id: String,
    pub depth: i64,
}

/// Opens a node. Without `parent_id` it is a root; with one it is a child that inherits the
/// parent's root, project and task, and starts `running`. A child's `owned_paths` must be
/// contained in its parent's (`check_containment`): a root with no paths is unrestricted, any
/// other parent with no paths takes only children with none.
pub async fn open(
    pool: &SqlitePool,
    project_id: Option<&str>,
    limits: &NodeLimits,
    args: &OpenArgs,
) -> Result<Opened, NodeError> {
    open_linked(pool, project_id, limits, args, OpenLinks::default()).await
}

/// Columns no caller of the `/nodes` shape may set, written by the same insert as the node so that a
/// continuation is never visible without its link.
#[derive(Debug, Clone, Copy, Default)]
pub struct OpenLinks<'a> {
    pub tree_job_id: Option<&'a str>,
    pub continues_node_id: Option<&'a str>,
    /// The tree driver's replay of a stored branch start: the parent (the tree's root) may already be
    /// `done`, because the root closes when its dispatch report arrives while the start still waits.
    /// Only `done` is waived; a failed, blocked or handed-off parent still refuses.
    pub parent_may_be_done: bool,
    /// The parent is a branch parked waiting for this very child, so its node reads `blocked`:
    /// that status is waived too, or the wait could never end.
    pub parent_may_be_blocked: bool,
}

/// [`open`], with its limits and guards, for a node that also carries `links`.
///
/// The guards and the insert share one write transaction, so two concurrent opens cannot both pass
/// the width or overlap check. A second continuation of one node is therefore refused either by a
/// guard (the first one is already a running sibling) or by the unique violation of
/// `work_nodes_continues`, inside `NodeError::Db`.
pub async fn open_linked(
    pool: &SqlitePool,
    project_id: Option<&str>,
    limits: &NodeLimits,
    args: &OpenArgs,
    links: OpenLinks<'_>,
) -> Result<Opened, NodeError> {
    let title = args.title.trim();
    let goal = args.goal.trim();
    if title.is_empty() {
        return Err(NodeError::Invalid("title may not be blank".to_owned()));
    }
    if goal.is_empty() {
        return Err(NodeError::Invalid("goal may not be blank".to_owned()));
    }
    let kind = args.kind.trim();
    let id = crate::auth::generate_uuid_v4();
    let now = chrono::Utc::now().to_rfc3339();
    let owned = serde_json::to_string(&args.owned_paths).unwrap_or_else(|_| "[]".to_owned());
    let pointers = serde_json::to_string(&args.pointers).unwrap_or_else(|_| "[]".to_owned());

    // Every early return below drops the transaction, which rolls it back.
    let mut tx = begin_write(pool).await?;
    let (root_id, depth, project, task_id): (String, i64, Option<String>, Option<String>) =
        match args.parent_id.as_deref() {
            None => {
                if kind != KIND_ROOT {
                    return Err(NodeError::Invalid(
                        "a node without a parent must have kind \"root\"".to_owned(),
                    ));
                }
                (
                    id.clone(),
                    0,
                    project_id.map(str::to_owned),
                    args.task_id.clone(),
                )
            }
            Some(parent_id) => {
                if kind != KIND_ORCHESTRATOR && kind != KIND_LEAF {
                    return Err(NodeError::Invalid(
                        "a child node must have kind \"orchestrator\" or \"leaf\"".to_owned(),
                    ));
                }
                let parent = get_on(&mut tx, parent_id).await?;
                let waived = (links.parent_may_be_done && parent.status == "done")
                    || (links.parent_may_be_blocked && parent.status == "blocked");
                if !waived && CLOSED_STATUSES.contains(&parent.status.as_str()) {
                    return Err(NodeError::Conflict(format!(
                        "parent node is already {}; it cannot take new children",
                        parent.status
                    )));
                }
                let depth = parent.depth + 1;
                if let Some(max_depth) = limits.max_depth
                    && depth > max_depth
                {
                    return Err(NodeError::Conflict(format!(
                        "depth {depth} exceeds the limit of {max_depth}; do this piece yourself as a \
                         leaf and note the excess in your report"
                    )));
                }
                let siblings: Vec<NodeRow> = sqlx::query_as(select_nodes!(
                    "WHERE parent_id = ? AND status IN ('planned', 'running')"
                ))
                .bind(&parent.id)
                .fetch_all(&mut *tx)
                .await?;
                let siblings = without_released(&mut tx, siblings).await?;
                if i64::try_from(siblings.len()).unwrap_or(i64::MAX) >= limits.max_width {
                    return Err(NodeError::Conflict(format!(
                        "the parent already has {} open children; the limit is {}",
                        siblings.len(),
                        limits.max_width
                    )));
                }
                check_containment(&parent, &args.owned_paths)?;
                for sibling in siblings.into_iter().filter(|s| s.status == "running") {
                    let sibling = Node::from(sibling);
                    if let Some((mine, theirs)) =
                        sets_overlap(&args.owned_paths, &sibling.owned_paths)
                    {
                        return Err(NodeError::Conflict(format!(
                            "owned path {mine:?} overlaps {theirs:?}, owned by running sibling {:?}",
                            sibling.title
                        )));
                    }
                }
                (
                    parent.root_id.clone(),
                    depth,
                    project_id.map(str::to_owned).or(parent.project_id.clone()),
                    args.task_id.clone().or(parent.task_id.clone()),
                )
            }
        };

    sqlx::query(
        "INSERT INTO work_nodes \
         (id, project_id, root_id, parent_id, depth, kind, title, goal, status, owned_paths, \
          pointers, budget_tokens, run_id, session_id, chat_id, task_id, tree_job_id, continues_node_id, \
          agent_id, created_at, updated_at) \
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, 'running', ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(&id)
    .bind(&project)
    .bind(&root_id)
    .bind(&args.parent_id)
    .bind(depth)
    .bind(kind)
    .bind(title)
    .bind(goal)
    .bind(&owned)
    .bind(&pointers)
    .bind(args.budget_tokens)
    .bind(&args.run_id)
    .bind(&args.session_id)
    .bind(&args.chat_id)
    .bind(&task_id)
    .bind(links.tree_job_id)
    .bind(links.continues_node_id)
    .bind(&args.agent_id)
    .bind(&now)
    .bind(&now)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(Opened { id, root_id, depth })
}

// ---------------------------------------------------------------------------------------------
// Update
// ---------------------------------------------------------------------------------------------

#[derive(Debug, Clone, Default, Deserialize)]
pub struct UpdateArgs {
    #[serde(default)]
    pub status: Option<String>,
    #[serde(default)]
    pub decision: Option<String>,
    #[serde(default)]
    pub context_peak: Option<i64>,
    /// Globs the node needs beyond its `owned_paths`; see [`widen`].
    #[serde(default)]
    pub widen_paths: Option<Vec<String>>,
    /// Replaces the node's pointers (files to start from) when present.
    #[serde(default)]
    pub pointers: Option<Vec<String>>,
    /// One line for the tree's journal; see [`LogArgs`].
    #[serde(default)]
    pub log: Option<LogArgs>,
}

/// Changes a node's status, appends a decision, raises its context peak (kept as the max), and/or
/// widens its `owned_paths` (`widen_paths`, judged as [`widen`] does against
/// `limits.shared_files`). Every check runs before the one write, so a refused widen or a bad
/// status leaves the node exactly as it was: both apply or neither does. The read, the checks and
/// the write share one write transaction, so a concurrent change is never overwritten. The `log`
/// is the exception: it is checked before that transaction and written after its commit.
pub async fn update(
    pool: &SqlitePool,
    id: &str,
    limits: &NodeLimits,
    args: &UpdateArgs,
) -> Result<Node, NodeError> {
    // Checked before any write, so a refused log leaves the node untouched. It reads through the
    // pool, so it runs before the transaction takes a connection and the write lock.
    let log_kind = match args.log.as_ref() {
        Some(log) => {
            let node = get(pool, id).await?;
            Some(check_log(pool, &node, limits, log).await?)
        }
        None => None,
    };
    let mut tx = begin_write(pool).await?;
    let node = get_on(&mut tx, id).await?;
    let status = match args.status.as_deref().map(str::trim) {
        Some(status) if !STATUSES.contains(&status) => {
            return Err(NodeError::Invalid(format!(
                "status must be one of {}, not {status:?}",
                STATUSES.join(", ")
            )));
        }
        Some(status) => status.to_owned(),
        None => node.status.clone(),
    };
    let decision = match args.decision.as_deref().map(str::trim) {
        Some("") => return Err(NodeError::Invalid("decision may not be blank".to_owned())),
        other => other,
    };
    let added = match args.widen_paths.as_deref() {
        Some(wanted) if !wanted.is_empty() => {
            widen_additions(&mut tx, &node, wanted, &limits.shared_files).await?
        }
        _ => Vec::new(),
    };
    let mut owned = node.owned_paths.clone();
    let mut decisions = node.decisions.clone();
    let granted = added.clone();
    if !added.is_empty() {
        decisions.push(widen_decision(&added));
        owned.extend(added);
    }
    if let Some(decision) = decision {
        decisions.push(decision.to_owned());
    }
    let peak = match (node.context_peak, args.context_peak) {
        (Some(old), Some(new)) => Some(old.max(new)),
        (old, new) => old.or(new),
    };
    sqlx::query(
        "UPDATE work_nodes SET status = ?, owned_paths = ?, decisions = ?, context_peak = ?, \
         pointers = ?, updated_at = ? WHERE id = ?",
    )
    .bind(&status)
    .bind(serde_json::to_string(&owned).unwrap_or_else(|_| "[]".to_owned()))
    .bind(serde_json::to_string(&decisions).unwrap_or_else(|_| "[]".to_owned()))
    .bind(peak)
    .bind(
        serde_json::to_string(args.pointers.as_ref().unwrap_or(&node.pointers))
            .unwrap_or_else(|_| "[]".to_owned()),
    )
    .bind(chrono::Utc::now().to_rfc3339())
    .bind(id)
    .execute(&mut *tx)
    .await?;
    let updated = get_on(&mut tx, id).await?;
    tx.commit().await?;
    // The journal writes through the pool, so it follows the commit.
    crate::tree_journal::facts_runs::widen_paths(pool, id, &granted, "daemon").await;
    if let (Some(kind), Some(log)) = (log_kind, &args.log) {
        append_log(pool, &updated, kind, log.text.trim()).await?;
    }
    Ok(updated)
}

// ---------------------------------------------------------------------------------------------
// Widen
// ---------------------------------------------------------------------------------------------

/// Said back to a tree-job node that widened: its `owned_paths` is bookkeeping, the tree's path
/// fence reads only the branch paths in the manifest.
pub const TREE_WIDEN_NOTICE: &str = "owned_paths was updated, but the tree's path fence does not read owned_paths: \
     the fence is unchanged. Your parent or the owner must widen the branch through the decision \
     (decision_answer with a `widen` list).";

/// Drops the nodes of branches the tree has released (`merged` or `dropped`): a node that stayed
/// `running` after its branch ended is no sibling that holds paths or a width slot. A branch
/// dropped before it was bound to its node (`node_id` null) is matched to the node by name
/// (the node's title is the branch name) within the same tree.
async fn without_released(
    conn: &mut SqliteConnection,
    siblings: Vec<NodeRow>,
) -> Result<Vec<NodeRow>, NodeError> {
    let mut live = Vec::with_capacity(siblings.len());
    for sibling in siblings {
        let released: Option<i64> = sqlx::query_scalar(
            "SELECT 1 FROM work_nodes n, tree_jobs t, json_each(t.manifest, '$.branches') b              WHERE n.id = ? AND (t.id = n.tree_job_id OR t.root_node_id = n.root_id) \
              AND (json_extract(b.value, '$.node_id') = n.id \
                   OR (json_extract(b.value, '$.node_id') IS NULL AND b.key = n.title)) \
              AND json_extract(b.value, '$.state') IN ('merged', 'dropped') LIMIT 1",
        )
        .bind(&sibling.id)
        .fetch_optional(&mut *conn)
        .await?;
        if released.is_none() {
            live.push(sibling);
        }
    }
    Ok(live)
}

/// The sentence a widen refused for a running sibling's path ends with.
const WIDEN_SIBLING_TAIL: &str =
    "Report it instead with mcp__nucleos__task_report; the ticket goes to that sibling.";

/// The decision line a widen leaves on the node.
fn widen_decision(added: &[String]) -> String {
    format!("widened owned_paths: +{}", added.join(", "))
}

/// The globs a widen of `node` by `wanted` adds, normalised and in request order; empty when each
/// one is already owned by the node or covered by `shared`. Reads only, so a caller can refuse
/// before writing anything. A malformed glob or a root node is `Invalid`; a glob the parent does
/// not own, or one overlapping a running sibling's, is `Conflict`.
async fn widen_additions(
    conn: &mut SqliteConnection,
    node: &Node,
    wanted: &[String],
    shared: &[String],
) -> Result<Vec<String>, NodeError> {
    let Some(parent_id) = node.parent_id.as_deref() else {
        return Err(NodeError::Invalid(
            "the root has no parent to widen its owned_paths".to_owned(),
        ));
    };
    let cleaned = wanted
        .iter()
        .map(|glob| normalise_glob(glob))
        .collect::<Result<Vec<_>, _>>()?;
    // An owned glob that does not normalise contains nothing, as in `check_containment`.
    let owned: Vec<String> = node
        .owned_paths
        .iter()
        .filter_map(|glob| normalise_glob(glob).ok())
        .collect();
    let mut added: Vec<String> = Vec::new();
    for glob in cleaned {
        let already = owned.iter().any(|mine| path_contained(&glob, mine))
            || crate::node_scope::shared_covers_glob(shared, &glob)
            || added.contains(&glob);
        if !already {
            added.push(glob);
        }
    }
    if added.is_empty() {
        return Ok(added);
    }
    let parent = get_on(&mut *conn, parent_id).await?;
    check_containment(&parent, &added)?;
    let siblings: Vec<NodeRow> = sqlx::query_as(select_nodes!(
        "WHERE parent_id = ? AND id <> ? AND status = 'running'"
    ))
    .bind(parent_id)
    .bind(&node.id)
    .fetch_all(&mut *conn)
    .await?;
    let siblings = without_released(conn, siblings).await?;
    for sibling in siblings.into_iter().map(Node::from) {
        if let Some((mine, theirs)) = sets_overlap(&added, &sibling.owned_paths) {
            return Err(NodeError::Conflict(format!(
                "owned path {mine:?} overlaps {theirs:?}, owned by running sibling {:?} ({}). \
                 {WIDEN_SIBLING_TAIL}",
                sibling.title, sibling.id
            )));
        }
    }
    Ok(added)
}

/// Widens a node's `owned_paths` by the globs in `wanted` its parent owns and no running sibling
/// does, and records "widened owned_paths: +<globs>" as a decision. A glob the node already owns,
/// or one `shared` covers, is dropped; when none remains nothing changes. Any refused glob
/// refuses the whole request and changes nothing (see `widen_additions` for the error kinds).
/// Read, checks and write share one write transaction.
pub async fn widen(
    pool: &SqlitePool,
    id: &str,
    wanted: &[String],
    shared: &[String],
) -> Result<Node, NodeError> {
    let mut tx = begin_write(pool).await?;
    let node = get_on(&mut tx, id).await?;
    let added = widen_additions(&mut tx, &node, wanted, shared).await?;
    if added.is_empty() {
        return Ok(node);
    }
    let mut decisions = node.decisions.clone();
    decisions.push(widen_decision(&added));
    let mut owned = node.owned_paths.clone();
    owned.extend(added);
    sqlx::query(
        "UPDATE work_nodes SET owned_paths = ?, decisions = ?, updated_at = ? WHERE id = ?",
    )
    .bind(serde_json::to_string(&owned).unwrap_or_else(|_| "[]".to_owned()))
    .bind(serde_json::to_string(&decisions).unwrap_or_else(|_| "[]".to_owned()))
    .bind(chrono::Utc::now().to_rfc3339())
    .bind(id)
    .execute(&mut *tx)
    .await?;
    let widened = get_on(&mut tx, id).await?;
    tx.commit().await?;
    Ok(widened)
}

// ---------------------------------------------------------------------------------------------
// Close
// ---------------------------------------------------------------------------------------------

#[derive(Debug, Clone, Deserialize)]
pub struct CloseArgs {
    pub status: String,
    pub summary: String,
    pub handoff_path: String,
}

/// The three plain-language answers a node gives when it closes, whatever the status: what it is
/// for, what it did, and what changes for the owner. The Portuguese wire names are accepted too.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct OwnerFields {
    #[serde(default, alias = "para_que_serve")]
    pub purpose: Option<String>,
    #[serde(default, alias = "o_que_fez")]
    pub what_it_did: Option<String>,
    #[serde(default, alias = "o_que_muda_para_ti")]
    pub what_changes_for_you: Option<String>,
}

/// The owner fields once checked: trimmed, present and within the limits.
#[derive(Debug, Clone)]
pub struct CheckedOwnerFields {
    pub purpose: String,
    pub what_it_did: String,
    pub what_changes_for_you: String,
}

impl OwnerFields {
    /// Checks all three fields and names every offender in one refusal: a field that is missing or
    /// blank, or longer than its limit. Nothing is shortened.
    pub fn check(&self, limits: &NodeLimits) -> Result<CheckedOwnerFields, NodeError> {
        let mut problems = Vec::new();
        let mut take = |name: &str, value: &Option<String>, max: usize| -> String {
            let text = value.as_deref().unwrap_or_default().trim().to_owned();
            let length = text.chars().count();
            if text.is_empty() {
                problems.push(format!("{name} is required"));
            } else if length > max {
                problems.push(format!("{name} is {length} characters; the limit is {max}"));
            }
            text
        };
        let purpose = take("purpose", &self.purpose, limits.purpose_max);
        let what_it_did = take("what_it_did", &self.what_it_did, limits.what_it_did_max);
        let what_changes_for_you = take(
            "what_changes_for_you",
            &self.what_changes_for_you,
            limits.what_changes_for_you_max,
        );
        if problems.is_empty() {
            Ok(CheckedOwnerFields {
                purpose,
                what_it_did,
                what_changes_for_you,
            })
        } else {
            Err(NodeError::Unprocessable(format!(
                "close needs purpose, what_it_did and what_changes_for_you, each at most {OWNER_TEXT_MAX} characters: {}",
                problems.join("; ")
            )))
        }
    }
}

/// The journal `close` entry of a node that closed with its owner fields.
pub async fn journal_close(
    pool: &SqlitePool,
    node: &Node,
    fields: &CheckedOwnerFields,
) -> Result<(), NodeError> {
    let Some(job_id) = tree_job_id_of(pool, &node.id).await? else {
        return Ok(());
    };
    let Some(branch) = journal_branch(pool, &job_id, &node.id).await else {
        return Ok(());
    };
    let payload = serde_json::json!({
        "status": node.status,
        "purpose": fields.purpose,
        "what_it_did": fields.what_it_did,
        "what_changes_for_you": fields.what_changes_for_you,
    });
    crate::tree_journal::append(
        pool,
        crate::tree_journal::Fact {
            tree_job_id: &job_id,
            branch: &branch,
            node_id: Some(&node.id),
            kind: crate::tree_journal::Kind::Close,
            author: &node.id,
            text: &fields.what_it_did,
            payload: Some(&payload),
        },
    )
    .await?;
    Ok(())
}

/// The journal `close` entry for a node the daemon ended because it never closed itself. It
/// carries no owner fields. Best effort: a failure is logged and never undoes the close.
pub async fn journal_daemon_close(pool: &SqlitePool, node_id: &str) {
    let result: Result<(), NodeError> = async {
        let Some(job_id) = tree_job_id_of(pool, node_id).await? else {
            return Ok(());
        };
        let Some(branch) = journal_branch(pool, &job_id, node_id).await else {
            return Ok(());
        };
        crate::tree_journal::append(
            pool,
            crate::tree_journal::Fact {
                tree_job_id: &job_id,
                branch: &branch,
                node_id: Some(node_id),
                kind: crate::tree_journal::Kind::Close,
                author: "daemon",
                text: "node ended without closing",
                payload: None,
            },
        )
        .await?;
        Ok(())
    }
    .await;
    if let Err(error) = result {
        tracing::warn!(node = %node_id, %error, "could not write the daemon close journal entry");
    }
}

/// Closes a node with a summary and the handoff file it wrote, and no owner fields: the route of
/// the daemon's own closes and of the driver closing a report it already recorded.
///
/// Only an open node closes: of two concurrent closes one wins and the other is a `Conflict` that
/// writes and files nothing.
pub async fn close(
    pool: &SqlitePool,
    id: &str,
    limits: &NodeLimits,
    args: &CloseArgs,
) -> Result<Node, NodeError> {
    close_with(pool, id, limits, args, None).await
}

/// Closes a node on behalf of its agent. A node of a tree job must give all three owner fields,
/// whatever the status; a node of no tree job (the `tree.py` route) is exempt. The fields go to the
/// node's columns and to the journal as a `close` entry.
pub async fn close_owned(
    pool: &SqlitePool,
    id: &str,
    limits: &NodeLimits,
    args: &CloseArgs,
    owner: &OwnerFields,
) -> Result<Node, NodeError> {
    close_with(pool, id, limits, args, Some(owner)).await
}

/// The close both entry points share.
///
/// The close is committed first and the `rework` record for a `handoff` is filed afterwards,
/// best effort: a failure to file the record is logged and never undoes the close, because the
/// node's state is the source of truth and the record is only an audit trail.
async fn close_with(
    pool: &SqlitePool,
    id: &str,
    limits: &NodeLimits,
    args: &CloseArgs,
    owner: Option<&OwnerFields>,
) -> Result<Node, NodeError> {
    let status = args.status.trim();
    if !CLOSE_STATUSES.contains(&status) {
        return Err(NodeError::Invalid(format!(
            "status must be one of {}, not {status:?}",
            CLOSE_STATUSES.join(", ")
        )));
    }
    let mut tx = begin_write(pool).await?;
    let node = get_on(&mut tx, id).await?;
    if node.closed_at.is_some() {
        return Err(NodeError::Conflict(format!(
            "node is already closed as {}",
            node.status
        )));
    }
    let summary = args.summary.trim();
    let length = summary.chars().count();
    if length > limits.summary_max {
        return Err(NodeError::Unprocessable(format!(
            "summary is {length} characters; the limit is {}",
            limits.summary_max
        )));
    }
    let handoff = args.handoff_path.trim();
    if handoff.is_empty() || !Path::new(handoff).is_file() {
        return Err(NodeError::Unprocessable(format!(
            "handoff_path {handoff:?} is not an existing file"
        )));
    }
    // A node of a tree job answers the three owner questions on every close; the `tree.py` route
    // (no tree job) is exempt. Read on the open write transaction: a second pool connection here
    // waits on the one this close holds, and a single-connection pool times out.
    let tree_job: Option<Option<String>> =
        sqlx::query_scalar("SELECT tree_job_id FROM work_nodes WHERE id = ?")
            .bind(id)
            .fetch_optional(&mut *tx)
            .await?;
    let checked = match owner {
        Some(fields) if tree_job.flatten().is_some() => Some(fields.check(limits)?),
        _ => None,
    };
    let now = chrono::Utc::now().to_rfc3339();
    sqlx::query(
        "UPDATE work_nodes SET status = ?, summary = ?, handoff_path = ?, closed_at = ?, \
         updated_at = ?, purpose = COALESCE(?, purpose), what_it_did = COALESCE(?, what_it_did), \
         what_changes_for_you = COALESCE(?, what_changes_for_you) \
         WHERE id = ? AND closed_at IS NULL",
    )
    .bind(status)
    .bind(summary)
    .bind(handoff)
    .bind(&now)
    .bind(&now)
    .bind(checked.as_ref().map(|c| c.purpose.as_str()))
    .bind(checked.as_ref().map(|c| c.what_it_did.as_str()))
    .bind(checked.as_ref().map(|c| c.what_changes_for_you.as_str()))
    .bind(id)
    .execute(&mut *tx)
    .await?;
    let closed = get_on(&mut tx, id).await?;
    tx.commit().await?;
    // The journal writes through the pool, so it follows the commit.
    if let Some(fields) = &checked
        && let Err(error) = journal_close(pool, &closed, fields).await
    {
        tracing::warn!(node = %closed.id, %error, "could not write the close journal entry");
    }
    if status == "handoff"
        && let Err(error) = file_handoff_record(pool, &closed).await
    {
        tracing::warn!(node = %closed.id, %error, "could not file the handoff rework record");
    }
    // The context-fit card: fail-open, logged inside, never undoes the close.
    crate::context_fit::store::record_close(pool, &closed).await;
    Ok(closed)
}

/// The longest slice of a node's summary that goes into a feed line.
const FEED_SUMMARY_CHARS: usize = 200;

/// The feed line a close leaves behind, or `None` when it ends no tree and parks none.
///
/// `blocked` on any node is `work_tree_parked`; a root closing `done` or `failed` is
/// `work_tree_finished`. Pure so the wording is tested without a database: the handler in
/// `http/nodes.rs` is the only writer and calls this with the node `close` returned.
pub fn feed_line(root_title: &str, node: &Node) -> Option<(&'static str, String)> {
    let kind = match (node.status.as_str(), node.kind.as_str()) {
        ("blocked", _) => "work_tree_parked",
        ("done" | "failed", "root") => "work_tree_finished",
        _ => return None,
    };
    let mut line = format!("{root_title}: {}", node.status);
    let summary: String = node
        .summary
        .as_deref()
        .unwrap_or_default()
        .trim()
        .chars()
        .take(FEED_SUMMARY_CHARS)
        .collect();
    if !summary.is_empty() {
        line.push_str(" — ");
        line.push_str(&summary);
    }
    if kind == "work_tree_parked" && !node.decisions.is_empty() {
        line.push_str(NEEDS_SEPARATOR);
        line.push_str(&node.decisions.join("; "));
    }
    Some((kind, line))
}

/// The separator `feed_line` puts before the decisions a parked line asks for.
const NEEDS_SEPARATOR: &str = " — precisa de: ";

/// True when `line` (a `work_tree_parked` line `feed_line` just built for `node`) would repeat the
/// latest parked line of the same root on the same open decision, so writing it adds only noise.
///
/// A line repeats when the newest parked line of this root (matched by the `"{root_title}: "`
/// prefix, within the node's project) carries the same decisions, and the root was not unparked
/// since: no node of the tree was opened after that line. A new node means the tree ran again, so
/// the next park is news even when it asks the same thing. Best effort: a failed lookup answers
/// `false`, so the line is written rather than lost.
pub async fn repeats_latest_park(
    pool: &SqlitePool,
    root_title: &str,
    node: &Node,
    line: &str,
) -> bool {
    let prefix = format!("{root_title}: ");
    let needs = |text: &str| -> String {
        text.rsplit_once(NEEDS_SEPARATOR)
            .map(|(_, tail)| tail.to_owned())
            .unwrap_or_default()
    };
    let latest: Result<Option<(String, String)>, sqlx::Error> = sqlx::query_as(
        "SELECT summary, created_at FROM feed \
         WHERE kind = 'work_tree_parked' AND project_id IS ? \
           AND substr(summary, 1, length(?)) = ? \
         ORDER BY id DESC LIMIT 1",
    )
    .bind(node.project_id.as_deref())
    .bind(&prefix)
    .bind(&prefix)
    .fetch_optional(pool)
    .await;
    let Ok(Some((summary, written_at))) = latest else {
        return false;
    };
    if needs(&summary) != needs(line) {
        return false;
    }
    let reopened: Result<i64, sqlx::Error> =
        sqlx::query_scalar("SELECT COUNT(*) FROM work_nodes WHERE root_id = ? AND julianday(created_at) > julianday(?)")
            .bind(&node.root_id)
            .bind(&written_at)
            .fetch_one(pool)
            .await;
    matches!(reopened, Ok(0))
}

/// Files the `rework` row that says a node outgrew its context and handed off.
async fn file_handoff_record(pool: &SqlitePool, node: &Node) -> Result<(), String> {
    let mut payload = Map::new();
    payload.insert("kind".to_owned(), json!("decomposition"));
    payload.insert("node_id".to_owned(), json!(node.id));
    payload.insert("root_id".to_owned(), json!(node.root_id));
    payload.insert("depth".to_owned(), json!(node.depth));
    payload.insert("budget_tokens".to_owned(), json!(node.budget_tokens));
    payload.insert("context_peak".to_owned(), json!(node.context_peak));
    let args = RecordArgs {
        kind: workflow_records::KIND_REWORK.to_owned(),
        task_id: node.task_id.clone().unwrap_or_else(|| node.root_id.clone()),
        phase: Some("node".to_owned()),
        caught_by: Some("budget".to_owned()),
        payload,
        worktree: None,
    };
    let record =
        workflow_records::validate(&args, node.project_id.as_deref().unwrap_or("unknown"), None)?;
    workflow_records::insert(pool, &record)
        .await
        .map_err(|error| error.to_string())?;
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// Active / tree
// ---------------------------------------------------------------------------------------------

/// The newest `running` root bound to this session or chat, as its `root_id`.
pub async fn active(
    pool: &SqlitePool,
    session_id: Option<&str>,
    chat_id: Option<&str>,
) -> Result<Option<String>, NodeError> {
    if session_id.is_none() && chat_id.is_none() {
        return Err(NodeError::Invalid(
            "session_id or chat_id is required".to_owned(),
        ));
    }
    let found: Option<(String,)> = sqlx::query_as(
        "SELECT id FROM work_nodes WHERE parent_id IS NULL AND status = 'running' \
         AND ((? IS NOT NULL AND session_id = ?) OR (? IS NOT NULL AND chat_id = ?)) \
         ORDER BY created_at DESC, rowid DESC LIMIT 1",
    )
    .bind(session_id)
    .bind(session_id)
    .bind(chat_id)
    .bind(chat_id)
    .fetch_optional(pool)
    .await?;
    Ok(found.map(|(id,)| id))
}

// ---------------------------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    async fn test_pool() -> SqlitePool {
        crate::testdb::fresh_pool().await
    }

    fn root_args() -> OpenArgs {
        OpenArgs {
            kind: "root".into(),
            title: "Root".into(),
            goal: "Ship it".into(),
            session_id: Some("s1".into()),
            ..OpenArgs::default()
        }
    }

    fn child_args(parent: &str, kind: &str, title: &str, paths: &[&str]) -> OpenArgs {
        OpenArgs {
            parent_id: Some(parent.to_owned()),
            kind: kind.into(),
            title: title.into(),
            goal: format!("goal of {title}"),
            owned_paths: paths.iter().map(|p| (*p).to_owned()).collect(),
            ..OpenArgs::default()
        }
    }

    fn node(i: usize, status: &str, summary: Option<String>) -> Node {
        Node {
            id: format!("n{i}"),
            project_id: None,
            root_id: "n0".into(),
            parent_id: if i == 0 { None } else { Some("n0".into()) },
            depth: i64::from(i != 0),
            kind: if i == 0 { "root".into() } else { "leaf".into() },
            title: format!("title-{i:04}"),
            goal: "the goal".into(),
            status: status.into(),
            owned_paths: vec![],
            pointers: vec![],
            budget_tokens: None,
            context_peak: None,
            summary,
            handoff_path: None,
            decisions: vec![],
            run_id: None,
            session_id: None,
            chat_id: None,
            task_id: None,
            created_at: format!("{i:05}"),
            updated_at: format!("{i:05}"),
            closed_at: if status == "done" {
                Some(format!("{i:05}"))
            } else {
                None
            },
        }
    }

    fn close_args(summary: &str, handoff: &str, status: &str) -> CloseArgs {
        CloseArgs {
            status: status.into(),
            summary: summary.into(),
            handoff_path: handoff.into(),
        }
    }

    /// The three owner sentences a valid close carries.
    fn owner_fields() -> OwnerFields {
        OwnerFields {
            purpose: Some("It lets the owner read a tree.".into()),
            what_it_did: Some("Added the owner fields.".into()),
            what_changes_for_you: Some("Nothing to do on your side.".into()),
        }
    }

    fn handoff_file() -> (tempfile::NamedTempFile, String) {
        let file = tempfile::NamedTempFile::new().unwrap();
        let path = file.path().to_str().unwrap().to_owned();
        (file, path)
    }

    #[test]
    fn globs_overlap_cases() {
        assert!(globs_overlap("src/**", "src/http/x.rs"));
        assert!(globs_overlap("src/http/x.rs", "src/**"));
        assert!(!globs_overlap("core/a/**", "core/b/**"));
        assert!(globs_overlap("**", "core/b/x.rs"));
        assert!(globs_overlap("./src/**", "src\\lib.rs"));
        assert!(!globs_overlap("src/a.rs", "src/b.rs"));
        assert!(globs_overlap("a/b", "a/b/x.rs"));
        assert!(globs_overlap("a/b", "a/b/**"));
        let a = vec!["x/**".to_owned(), "y/**".to_owned()];
        let b = vec!["z/**".to_owned(), "y/q.rs".to_owned()];
        assert_eq!(
            sets_overlap(&a, &b),
            Some(("y/**".to_owned(), "y/q.rs".to_owned()))
        );
        assert_eq!(sets_overlap(&a, &[]), None);
    }

    #[test]
    fn normalise_glob_cleans_and_refuses() {
        assert_eq!(normalise_glob("core/src/**").unwrap(), "core/src/**");
        assert_eq!(normalise_glob("./core/src/**").unwrap(), "core/src/**");
        assert_eq!(normalise_glob("core\\src\\x.rs").unwrap(), "core/src/x.rs");
        assert_eq!(
            normalise_glob("core//src/./x.rs/").unwrap(),
            "core/src/x.rs"
        );
        assert_eq!(normalise_glob("  a/b  ").unwrap(), "a/b");

        for bad in [
            "core/../etc/**",
            "../x",
            "a/..",
            "a\\..\\b",
            "/etc/**",
            "C:/Windows/**",
            "",
            "./",
            "   ",
        ] {
            assert!(
                matches!(normalise_glob(bad), Err(NodeError::Invalid(_))),
                "{bad:?} should be refused"
            );
        }
    }

    #[test]
    fn an_absolute_owned_path_is_refused_naming_the_state_dir_rule() {
        for absolute in [
            "C:/Users/someone/.nucleos/projects/p/specs/x.md",
            "/etc/x.md",
        ] {
            let Err(NodeError::Invalid(message)) = normalise_glob(absolute) else {
                panic!("{absolute:?} should be refused as invalid");
            };
            assert!(
                message.contains("must be relative to the project root"),
                "{message}"
            );
            assert!(
                message.contains(
                    "specs and other files under the project's state_dir are not owned by tree \
                     branches; the conductor updates them"
                ),
                "{message}"
            );
        }
    }

    #[test]
    fn path_contained_literal_parent_is_a_file_or_a_directory() {
        let dir = ".claude/worktrees/slash-cd";
        assert!(path_contained("core/src/a.rs", "core/src/a.rs"));
        // A literal parent may be a directory, so a sub-path is inside it.
        assert!(path_contained("core/src/a.rs/x", "core/src/a.rs"));
        for inside in [
            ".claude/worktrees/slash-cd/core/src/x.rs",
            ".claude/worktrees/slash-cd/**",
            ".claude/worktrees/slash-cd/core/*.rs",
            ".claude/worktrees/slash-cd/a/**/b?.rs",
        ] {
            assert!(path_contained(inside, dir), "{inside:?}");
        }

        assert!(!path_contained("core/src/b.rs", "core/src/a.rs"));
        // A wildcard child is wider than a literal parent.
        assert!(!path_contained("core/src/*.rs", "core/src/a.rs"));
        for outside in [
            ".claude/worktrees/slash-cd-evil",
            ".claude/worktrees/slash-cd-evil/x.rs",
            ".claude/worktrees/slash-cd*",
            ".claude/worktrees/slash-c",
            ".claude/worktrees",
            "other/x.rs",
        ] {
            assert!(!path_contained(outside, dir), "{outside:?}");
        }
    }

    #[test]
    fn path_contained_dir_glob_parent_respects_segment_boundary() {
        assert!(path_contained("core/src/a.rs", "core/src/**"));
        assert!(path_contained("core/src/deep/er/a.rs", "core/src/**"));
        assert!(path_contained("core/src/**", "core/src/**"));
        assert!(path_contained("core/src/*.rs", "core/src/**"));
        assert!(path_contained("core/src/a/**", "core/src/**"));
        // The prefix itself is contained: `core/src/**` covers the directory it names.
        assert!(path_contained("core/src", "core/src/**"));
        // Segment boundary: `srcx` is not `src`.
        assert!(!path_contained("core/srcx/a.rs", "core/src/**"));
        assert!(!path_contained("core/srcx", "core/src/**"));
        assert!(!path_contained("core/src*", "core/src/**"));
        // A wildcard before the end of the prefix is wider than the parent.
        assert!(!path_contained("core/*/a.rs", "core/src/**"));
        assert!(!path_contained("core/**", "core/src/**"));
        assert!(!path_contained("other/src/a.rs", "core/src/**"));
    }

    #[test]
    fn path_contained_other_wildcard_parent_needs_literal_matching_child() {
        // `*` stays inside one segment.
        assert!(path_contained("src/lib.rs", "src/*.rs"));
        assert!(!path_contained("src/a/lib.rs", "src/*.rs"));
        assert!(!path_contained("src/lib.txt", "src/*.rs"));
        // `?` is exactly one character of a segment.
        assert!(path_contained("src/a.rs", "src/?.rs"));
        assert!(!path_contained("src/ab.rs", "src/?.rs"));
        // A wildcard in a middle segment.
        assert!(path_contained("a1/b", "a*/b"));
        assert!(!path_contained("a1/c", "a*/b"));
        // `**` crosses segments, including zero of them.
        assert!(path_contained("src/deep/x.rs", "**/x.rs"));
        assert!(path_contained("x.rs", "**/x.rs"));
        assert!(!path_contained("src/deep/y.rs", "**/x.rs"));
        // A lone `**` is not a `/**` suffix: only literal children are accepted.
        assert!(path_contained("a/b.rs", "**"));
        assert!(!path_contained("a/**", "**"));
        // A wildcard child is never contained in this form.
        assert!(!path_contained("src/*.rs", "src/*.rs"));
        assert!(!path_contained("src/l?b.rs", "src/*.rs"));
        // Classes and alternatives are not understood, so they contain nothing.
        assert!(!path_contained("a/x", "[ab]/x"));
        assert!(!path_contained("a/x", "{a,b}/x"));
        // A wildcard inside a `/**` prefix also takes this form.
        assert!(path_contained("a1/b/c.rs", "a*/**"));
        assert!(!path_contained("b1/b/c.rs", "a*/**"));
    }

    #[test]
    fn render_includes_goal_decisions_status() {
        let mut root = node(0, "running", None);
        root.decisions = vec!["use sqlite".into()];
        let mut child = node(1, "done", Some("did the thing".into()));
        child.decisions = vec!["skip cache".into()];
        let text = render(&[root, child], View::Brief);
        assert!(text.contains("# title-0000"));
        assert!(text.contains("Goal: the goal"));
        assert!(text.contains("Status: running"));
        assert!(text.contains("- use sqlite"));
        assert!(text.contains("- title-0001: skip cache"));
        assert!(text.contains("did the thing"));
        assert!(text.contains("## Next"));
    }

    #[test]
    fn render_brief_drops_oldest_done_summaries_first() {
        let mut nodes = vec![node(0, "running", None)];
        for i in 1..=12 {
            let summary = format!("SUM{i:02}-{}", "x".repeat(1400));
            nodes.push(node(i, "done", Some(summary)));
        }
        assert!(render(&nodes, View::Full).chars().count() > BRIEF_MAX_CHARS);
        let brief = render(&nodes, View::Brief);
        assert!(brief.chars().count() <= BRIEF_MAX_CHARS);
        assert!(!brief.contains("SUM01-"));
        assert!(brief.contains("SUM12-"));
        assert!(brief.contains("title-0001"));
    }

    #[test]
    fn render_brief_drops_oldest_done_nodes_then_truncates() {
        let mut nodes = vec![node(0, "running", None)];
        // ~34 chars per line: 400 nodes (~13.6k) would fit whole, 800 (~27k) must shed.
        for i in 1..=800 {
            nodes.push(node(i, "done", None));
        }
        let brief = render(&nodes, View::Brief);
        assert!(brief.chars().count() <= BRIEF_MAX_CHARS);
        assert!(!brief.contains("title-0001 "));
        assert!(brief.contains("title-0800"));

        // A huge open list cannot be shed, so the last resort cuts it.
        let mut nodes = vec![node(0, "running", None)];
        for i in 1..=400 {
            nodes.push(node(i, "running", None));
        }
        let brief = render(&nodes, View::Brief);
        assert!(brief.chars().count() <= BRIEF_MAX_CHARS);
        assert!(brief.ends_with(TRUNCATION_MARKER));
    }

    #[test]
    fn limits_load_reads_top_level_and_nested_keys() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(NodeLimits::load(Some(dir.path())), NodeLimits::default());
        std::fs::create_dir_all(dir.path().join(".nucleos/workflow")).unwrap();
        let file = dir.path().join(".nucleos/workflow/speed.yaml");
        std::fs::write(&file, "max_depth: 5\nnodes:\n  max_width: 2\n").unwrap();
        let limits = NodeLimits::load(Some(dir.path()));
        assert_eq!(
            (limits.max_depth, limits.max_width, limits.summary_max),
            (Some(5), 2, 1500)
        );
        std::fs::write(&file, ": not yaml [").unwrap();
        assert_eq!(NodeLimits::load(Some(dir.path())), NodeLimits::default());
    }

    #[test]
    fn limits_read_leaf_budget_from_the_nodes_block() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(NodeLimits::load(Some(dir.path())).leaf_budget, 120_000);
        std::fs::create_dir_all(dir.path().join(".nucleos/workflow")).unwrap();
        let file = dir.path().join(".nucleos/workflow/speed.yaml");
        std::fs::write(&file, "nodes:\n  leaf_budget: 90000\n").unwrap();
        assert_eq!(NodeLimits::load(Some(dir.path())).leaf_budget, 90_000);
        std::fs::write(&file, "nodes:\n  max_width: 2\n").unwrap();
        assert_eq!(NodeLimits::load(Some(dir.path())).leaf_budget, 120_000);
    }

    #[test]
    fn limits_read_shared_files_from_speed_yaml_and_default_to_the_list() {
        let defaults: Vec<String> = crate::node_scope::DEFAULT_SHARED_FILES
            .iter()
            .map(|entry| (*entry).to_owned())
            .collect();
        assert_eq!(NodeLimits::default().shared_files, defaults);
        assert_eq!(NodeLimits::load(None).shared_files, defaults);

        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".nucleos/workflow")).unwrap();
        let file = dir.path().join(".nucleos/workflow/speed.yaml");

        std::fs::write(
            &file,
            "nodes:\n  shared_files:\n    - Cargo.lock\n    - docs/\n",
        )
        .unwrap();
        assert_eq!(
            NodeLimits::load(Some(dir.path())).shared_files,
            vec!["Cargo.lock".to_owned(), "docs/".to_owned()]
        );

        std::fs::write(&file, "shared_files: [README.md]\n").unwrap();
        assert_eq!(
            NodeLimits::load(Some(dir.path())).shared_files,
            vec!["README.md".to_owned()]
        );

        std::fs::write(&file, "shared_files: README.md\n").unwrap();
        assert_eq!(NodeLimits::load(Some(dir.path())).shared_files, defaults);

        std::fs::write(&file, "shared_files: [README.md, 3]\n").unwrap();
        assert_eq!(NodeLimits::load(Some(dir.path())).shared_files, defaults);
    }

    #[tokio::test]
    async fn open_root_and_child() {
        let pool = test_pool().await;
        let limits = NodeLimits::default();
        let root = open(&pool, Some("p1"), &limits, &root_args())
            .await
            .unwrap();
        assert_eq!(root.depth, 0);
        assert_eq!(root.root_id, root.id);
        let child = open(
            &pool,
            None,
            &limits,
            &child_args(&root.id, "leaf", "A", &["a/**"]),
        )
        .await
        .unwrap();
        assert_eq!(child.depth, 1);
        assert_eq!(child.root_id, root.id);
        let stored = get(&pool, &child.id).await.unwrap();
        assert_eq!(stored.project_id.as_deref(), Some("p1"));
        assert_eq!(stored.status, "running");
        assert_eq!(stored.owned_paths, vec!["a/**".to_owned()]);
        let wrong_kind = child_args(&root.id, "root", "B", &[]);
        assert!(matches!(
            open(&pool, None, &limits, &wrong_kind).await,
            Err(NodeError::Invalid(_))
        ));
        let orphan = child_args("nope", "leaf", "B", &[]);
        assert!(matches!(
            open(&pool, None, &limits, &orphan).await,
            Err(NodeError::NotFound)
        ));
    }

    #[tokio::test]
    async fn open_beyond_old_depth_three_is_allowed_without_a_configured_limit() {
        let pool = test_pool().await;
        let limits = NodeLimits::default();
        let mut parent = open(&pool, None, &limits, &root_args()).await.unwrap().id;
        for depth in 1..=10 {
            let title = format!("o{depth}");
            let args = child_args(&parent, "orchestrator", &title, &[]);
            parent = open(&pool, None, &limits, &args).await.unwrap().id;
        }
    }

    #[tokio::test]
    async fn open_still_honours_a_configured_max_depth() {
        let pool = test_pool().await;
        let limits = NodeLimits {
            max_depth: Some(3),
            ..NodeLimits::default()
        };
        let mut parent = open(&pool, None, &limits, &root_args()).await.unwrap().id;
        for depth in 1..=3 {
            let title = format!("o{depth}");
            let args = child_args(&parent, "orchestrator", &title, &[]);
            parent = open(&pool, None, &limits, &args).await.unwrap().id;
        }
        let deep = child_args(&parent, "leaf", "deep", &[]);
        let refused = open(&pool, None, &limits, &deep).await;
        assert!(
            matches!(refused, Err(NodeError::Conflict(_))),
            "{refused:?}"
        );
    }

    #[tokio::test]
    async fn open_accepts_depth_six_and_refuses_seven_with_max_depth_six() {
        let pool = test_pool().await;
        let limits = NodeLimits {
            max_depth: Some(6),
            ..NodeLimits::default()
        };
        let mut parent = open(&pool, None, &limits, &root_args()).await.unwrap().id;
        for depth in 1..=6 {
            let title = format!("o{depth}");
            let args = child_args(&parent, "orchestrator", &title, &[]);
            parent = open(&pool, None, &limits, &args).await.unwrap().id;
        }
        let deep = child_args(&parent, "leaf", "deep", &[]);
        match open(&pool, None, &limits, &deep).await {
            Err(NodeError::Conflict(message)) => {
                // A limit is not a failure: the refusal tells the caller to do the piece as a leaf.
                assert_eq!(
                    message,
                    "depth 7 exceeds the limit of 6; do this piece yourself as a leaf and note \
                     the excess in your report"
                );
            }
            other => panic!("expected a depth conflict, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn open_width_limit_unchanged() {
        let pool = test_pool().await;
        let limits = NodeLimits {
            max_depth: None,
            max_width: 2,
            ..NodeLimits::default()
        };
        let root = open(&pool, None, &limits, &root_args()).await.unwrap();
        for i in 0..2 {
            let title = format!("leaf{i}");
            let args = child_args(&root.id, "leaf", &title, &[]);
            open(&pool, None, &limits, &args).await.unwrap();
        }
        let third = child_args(&root.id, "leaf", "third", &[]);
        let refused = open(&pool, None, &limits, &third).await;
        assert!(
            matches!(refused, Err(NodeError::Conflict(_))),
            "{refused:?}"
        );
    }

    #[tokio::test]
    async fn open_refuses_overlap_with_running_sibling_only() {
        let pool = test_pool().await;
        let limits = NodeLimits::default();
        let root = open(&pool, None, &limits, &root_args()).await.unwrap();
        let first = child_args(&root.id, "leaf", "A", &["src/**"]);
        let a = open(&pool, None, &limits, &first).await.unwrap();
        let clash = child_args(&root.id, "leaf", "B", &["src/x.rs"]);
        let refused = open(&pool, None, &limits, &clash).await;
        assert!(
            matches!(refused, Err(NodeError::Conflict(_))),
            "{refused:?}"
        );

        let (_file, path) = handoff_file();
        close(&pool, &a.id, &limits, &close_args("ok", &path, "done"))
            .await
            .unwrap();
        open(&pool, None, &limits, &clash).await.unwrap();
    }

    fn owning(kind: &str, paths: &[&str]) -> Node {
        let mut parent = node(0, "running", None);
        parent.kind = kind.into();
        parent.owned_paths = paths.iter().map(|p| (*p).to_owned()).collect();
        parent
    }

    fn strings(paths: &[&str]) -> Vec<String> {
        paths.iter().map(|p| (*p).to_owned()).collect()
    }

    #[test]
    fn check_containment_literal_and_dir_glob_parents() {
        let parent = owning("orchestrator", &["core/src/a.rs", "shell/**"]);
        assert!(check_containment(&parent, &strings(&["core/src/a.rs"])).is_ok());
        assert!(check_containment(&parent, &strings(&["shell/src/x.tsx", "./shell/**"])).is_ok());
        let refused = check_containment(&parent, &strings(&["core/src/b.rs"]));
        assert!(
            matches!(refused, Err(NodeError::Conflict(_))),
            "{refused:?}"
        );
        // One contained glob does not excuse another that is not.
        let mixed = check_containment(&parent, &strings(&["shell/x.rs", "core/src/b.rs"]));
        assert!(matches!(mixed, Err(NodeError::Conflict(_))), "{mixed:?}");
        let message = mixed.unwrap_err().to_string();
        assert!(message.contains("core/src/b.rs"), "{message}");
    }

    #[test]
    fn check_containment_literal_parent_takes_sub_paths() {
        for owned in [
            ".claude/worktrees/slash-cd",
            ".claude/worktrees/slash-cd/",
            ".claude\\worktrees\\slash-cd",
        ] {
            let parent = owning("orchestrator", &[owned]);
            for inside in [
                ".claude/worktrees/slash-cd",
                ".claude/worktrees/slash-cd/core/src/x.rs",
                ".claude/worktrees/slash-cd/**",
                ".claude\\worktrees\\slash-cd\\core\\src\\x.rs",
                "./.claude/worktrees/slash-cd/shell/**",
            ] {
                let accepted = check_containment(&parent, &strings(&[inside]));
                assert!(accepted.is_ok(), "{owned:?} / {inside:?}: {accepted:?}");
            }
            for outside in [
                ".claude/worktrees/slash-cd-evil/x.rs",
                ".claude/worktrees/slash-cd*",
                "core/src/x.rs",
            ] {
                let refused = check_containment(&parent, &strings(&[outside]));
                assert!(
                    matches!(refused, Err(NodeError::Conflict(_))),
                    "{owned:?} / {outside:?}: {refused:?}"
                );
            }
            for bad in [
                ".claude/worktrees/slash-cd/../other/x.rs",
                "/.claude/worktrees/slash-cd/x",
                "C:/x",
            ] {
                let refused = check_containment(&parent, &strings(&[bad]));
                assert!(
                    matches!(refused, Err(NodeError::Invalid(_))),
                    "{owned:?} / {bad:?}: {refused:?}"
                );
            }
        }
    }

    #[test]
    fn check_containment_other_wildcard_parent() {
        let parent = owning("orchestrator", &["src/*.rs"]);
        assert!(check_containment(&parent, &strings(&["src/lib.rs"])).is_ok());
        let deep = check_containment(&parent, &strings(&["src/a/lib.rs"]));
        assert!(matches!(deep, Err(NodeError::Conflict(_))), "{deep:?}");
        let wild = check_containment(&parent, &strings(&["src/*.rs"]));
        assert!(matches!(wild, Err(NodeError::Conflict(_))), "{wild:?}");
    }

    #[test]
    fn check_containment_refuses_dotdot_as_invalid() {
        let parent = owning("root", &["core/**"]);
        let refused = check_containment(&parent, &strings(&["core/../etc/x"]));
        assert!(matches!(refused, Err(NodeError::Invalid(_))), "{refused:?}");
        // Even an unrestricted root refuses a `..` child.
        let free = owning("root", &[]);
        let refused = check_containment(&free, &strings(&["a/../b"]));
        assert!(matches!(refused, Err(NodeError::Invalid(_))), "{refused:?}");
    }

    #[test]
    fn check_containment_empty_parent_rules() {
        // A root with no paths owns everything.
        let root = owning("root", &[]);
        assert!(check_containment(&root, &strings(&["any/where/**", "x.rs"])).is_ok());
        // Any other role with no paths takes only children without paths.
        for kind in ["orchestrator", "leaf"] {
            let parent = owning(kind, &[]);
            assert!(check_containment(&parent, &[]).is_ok());
            let refused = check_containment(&parent, &strings(&["a/**"]));
            assert!(
                matches!(refused, Err(NodeError::Conflict(_))),
                "{kind}: {refused:?}"
            );
        }
    }

    #[test]
    fn check_containment_child_without_paths_is_always_accepted() {
        let parent = owning("orchestrator", &["core/**"]);
        assert!(check_containment(&parent, &[]).is_ok());
    }

    #[tokio::test]
    async fn open_accepts_children_contained_in_a_parent_with_paths() {
        let pool = test_pool().await;
        let limits = NodeLimits::default();
        let root = open(&pool, None, &limits, &root_args()).await.unwrap();
        let orch = child_args(&root.id, "orchestrator", "Core", &["core/src/**"]);
        let orch = open(&pool, None, &limits, &orch).await.unwrap();
        for (title, paths) in [
            ("leaf-a", vec!["core/src/a/**"]),
            ("leaf-b", vec!["core/src/b.rs"]),
            ("reviewer", vec![]),
        ] {
            let args = child_args(&orch.id, "leaf", title, &paths);
            open(&pool, None, &limits, &args)
                .await
                .unwrap_or_else(|e| panic!("{title}: {e}"));
        }
    }

    #[tokio::test]
    async fn open_accepts_sub_paths_of_a_literal_parent_path() {
        let pool = test_pool().await;
        let limits = NodeLimits::default();
        let root = open(&pool, None, &limits, &root_args()).await.unwrap();
        let orch = child_args(
            &root.id,
            "orchestrator",
            "Slash",
            &[".claude/worktrees/slash-cd"],
        );
        let orch = open(&pool, None, &limits, &orch).await.unwrap();

        // No running siblings yet, so every refusal here is the containment one.
        for outside in [".claude/worktrees/slash-cd-evil/x.rs", "other/x.rs"] {
            let args = child_args(&orch.id, "leaf", "stray", &[outside]);
            let refused = open(&pool, None, &limits, &args).await;
            assert!(
                matches!(refused, Err(NodeError::Conflict(_))),
                "{outside}: {refused:?}"
            );
        }
        let args = child_args(
            &orch.id,
            "leaf",
            "dotdot",
            &[".claude/worktrees/slash-cd/../x"],
        );
        let refused = open(&pool, None, &limits, &args).await;
        assert!(matches!(refused, Err(NodeError::Invalid(_))), "{refused:?}");

        for (title, path) in [
            ("leaf-file", ".claude/worktrees/slash-cd/core/src/x.rs"),
            ("leaf-dir", ".claude/worktrees/slash-cd/shell/**"),
        ] {
            let args = child_args(&orch.id, "leaf", title, &[path]);
            open(&pool, None, &limits, &args)
                .await
                .unwrap_or_else(|e| panic!("{title}: {e}"));
        }
    }

    #[tokio::test]
    async fn open_accepts_a_dotted_child_path_equal_to_the_parent_directory() {
        // Single child, no running siblings: `./core/src` normalises to `core/src`,
        // which is contained in the parent's `core/src/**`.
        let pool = test_pool().await;
        let limits = NodeLimits::default();
        let root = open(&pool, None, &limits, &root_args()).await.unwrap();
        let orch = child_args(&root.id, "orchestrator", "Core", &["core/src/**"]);
        let orch = open(&pool, None, &limits, &orch).await.unwrap();
        let args = child_args(&orch.id, "leaf", "dotted", &["./core/src"]);
        open(&pool, None, &limits, &args).await.unwrap();
    }

    #[tokio::test]
    async fn open_refuses_child_outside_the_parent_paths() {
        let pool = test_pool().await;
        let limits = NodeLimits::default();
        let root = open(&pool, None, &limits, &root_args()).await.unwrap();
        let orch = child_args(&root.id, "orchestrator", "Core", &["core/src/**"]);
        let orch = open(&pool, None, &limits, &orch).await.unwrap();

        for outside in ["shell/src/x.tsx", "core/srcx/a.rs", "core/**"] {
            let args = child_args(&orch.id, "leaf", "stray", &[outside]);
            let refused = open(&pool, None, &limits, &args).await;
            assert!(
                matches!(refused, Err(NodeError::Conflict(_))),
                "{outside}: {refused:?}"
            );
        }
        // Nothing was inserted by the refusals.
        let kids: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM work_nodes WHERE parent_id = ?")
            .bind(&orch.id)
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(kids, 0);
    }

    #[tokio::test]
    async fn open_refuses_dotdot_in_a_child_path() {
        let pool = test_pool().await;
        let limits = NodeLimits::default();
        let root = open(&pool, None, &limits, &root_args()).await.unwrap();
        let args = child_args(&root.id, "leaf", "sneaky", &["core/../etc/**"]);
        let refused = open(&pool, None, &limits, &args).await;
        assert!(matches!(refused, Err(NodeError::Invalid(_))), "{refused:?}");
    }

    #[tokio::test]
    async fn open_empty_parent_unrestricted_for_root_reviewers_only_otherwise() {
        let pool = test_pool().await;
        let limits = NodeLimits::default();
        let root = open(&pool, None, &limits, &root_args()).await.unwrap();
        // The root has no paths: it owns everything, so a child may name any.
        let orch = child_args(&root.id, "orchestrator", "Free", &[]);
        let orch = open(&pool, None, &limits, &orch).await.unwrap();
        let anywhere = child_args(&root.id, "leaf", "Anywhere", &["x/**"]);
        open(&pool, None, &limits, &anywhere).await.unwrap();

        // The orchestrator has no paths either, but it is not a root.
        let with_paths = child_args(&orch.id, "leaf", "Paths", &["y/**"]);
        let refused = open(&pool, None, &limits, &with_paths).await;
        assert!(
            matches!(refused, Err(NodeError::Conflict(_))),
            "{refused:?}"
        );
        let reviewer = child_args(&orch.id, "leaf", "Reviewer", &[]);
        open(&pool, None, &limits, &reviewer).await.unwrap();
    }

    #[tokio::test]
    async fn open_root_with_paths_restricts_its_children() {
        let pool = test_pool().await;
        let limits = NodeLimits::default();
        let mut args = root_args();
        args.owned_paths = strings(&["core/**"]);
        let root = open(&pool, None, &limits, &args).await.unwrap();
        let inside = child_args(&root.id, "leaf", "In", &["core/a.rs"]);
        open(&pool, None, &limits, &inside).await.unwrap();
        let outside = child_args(&root.id, "leaf", "Out", &["shell/a.rs"]);
        let refused = open(&pool, None, &limits, &outside).await;
        assert!(
            matches!(refused, Err(NodeError::Conflict(_))),
            "{refused:?}"
        );
    }

    #[tokio::test]
    async fn close_validates_summary_and_handoff_file() {
        let pool = test_pool().await;
        let limits = NodeLimits::default();
        let root = open(&pool, None, &limits, &root_args()).await.unwrap();
        let (_file, path) = handoff_file();

        let long = "a".repeat(1501);
        let refused = close(&pool, &root.id, &limits, &close_args(&long, &path, "done")).await;
        assert!(
            matches!(refused, Err(NodeError::Unprocessable(_))),
            "{refused:?}"
        );
        let gone = close_args("ok", "/no/such/file.md", "done");
        let missing = close(&pool, &root.id, &limits, &gone).await;
        assert!(
            matches!(missing, Err(NodeError::Unprocessable(_))),
            "{missing:?}"
        );
        let running = close_args("ok", &path, "running");
        let bad = close(&pool, &root.id, &limits, &running).await;
        assert!(matches!(bad, Err(NodeError::Invalid(_))), "{bad:?}");

        let ok = close_args("ok", &path, "done");
        let closed = close(&pool, &root.id, &limits, &ok).await.unwrap();
        assert_eq!(closed.status, "done");
        assert_eq!(closed.summary.as_deref(), Some("ok"));
        assert!(closed.closed_at.is_some());
        let again = close(&pool, &root.id, &limits, &ok).await;
        assert!(matches!(again, Err(NodeError::Conflict(_))), "{again:?}");
    }

    #[test]
    fn owner_fields_pass_when_all_three_fit() {
        let checked = owner_fields().check(&NodeLimits::default()).unwrap();
        assert_eq!(checked.purpose, "It lets the owner read a tree.");
        assert_eq!(checked.what_it_did, "Added the owner fields.");
        assert_eq!(checked.what_changes_for_you, "Nothing to do on your side.");
        let at_limit = OwnerFields {
            purpose: Some("a".repeat(300)),
            ..owner_fields()
        };
        assert!(at_limit.check(&NodeLimits::default()).is_ok());
    }

    #[test]
    fn owner_fields_refusal_names_every_missing_or_long_field() {
        let limits = NodeLimits::default();
        let none = OwnerFields::default().check(&limits).unwrap_err();
        let NodeError::Unprocessable(text) = none else {
            panic!("not unprocessable: {none:?}");
        };
        for name in ["purpose", "what_it_did", "what_changes_for_you"] {
            assert!(text.contains(name), "{text}");
        }
        let mixed = OwnerFields {
            purpose: Some("   ".into()),
            what_it_did: Some("b".repeat(301)),
            what_changes_for_you: Some("ok".into()),
        };
        let NodeError::Unprocessable(text) = mixed.check(&limits).unwrap_err() else {
            panic!("not unprocessable");
        };
        assert!(text.contains("purpose is required"), "{text}");
        assert!(text.contains("what_it_did is 301 characters"), "{text}");
        assert!(text.contains("300"), "{text}");
        assert!(!text.contains("what_changes_for_you is"), "{text}");
    }

    /// The Portuguese wire names are accepted for the same fields.
    #[test]
    fn owner_fields_accept_the_portuguese_wire_names() {
        let fields: OwnerFields = serde_json::from_value(serde_json::json!({
            "para_que_serve": "a", "o_que_fez": "b", "o_que_muda_para_ti": "c",
        }))
        .unwrap();
        let checked = fields.check(&NodeLimits::default()).unwrap();
        assert_eq!(checked.purpose, "a");
        assert_eq!(checked.what_it_did, "b");
        assert_eq!(checked.what_changes_for_you, "c");
    }

    /// A tree job whose branch `alpha` is led by `leaf_id`, and `leaf_id` linked to it.
    async fn journal_job(pool: &SqlitePool, job_id: &str, leaf_id: &str) {
        let manifest = serde_json::json!({
            "version": 1, "tree_id": job_id, "feature_branch": "f", "goal": "g",
            "created_at": "now", "state": "running", "project_root": "/p",
            "dirty_owner_files": [],
            "branches": { "alpha": {
                "name": "alpha", "paths": [], "layer": "L1", "base": null, "state": "running",
                "git_branch": null, "worktree": null, "target_dir": null,
                "node_id": leaf_id, "gates": [], "reviews": [], "park": null,
            } },
            "records": [], "attempts": {}, "costs_gb": {}, "disk_samples": [], "park": null,
        });
        sqlx::query(
            "INSERT INTO tree_jobs (id, root_node_id, goal, state, manifest, created_at, updated_at) \
             VALUES (?1, ?1, 'g', 'running', ?2, 'now', 'now')",
        )
        .bind(job_id)
        .bind(manifest.to_string())
        .execute(pool)
        .await
        .unwrap();
        sqlx::query("UPDATE work_nodes SET tree_job_id = ? WHERE id = ?")
            .bind(job_id)
            .bind(leaf_id)
            .execute(pool)
            .await
            .unwrap();
    }

    fn log_update(kind: &str, text: &str) -> UpdateArgs {
        UpdateArgs {
            log: Some(LogArgs {
                kind: kind.into(),
                text: text.into(),
            }),
            ..UpdateArgs::default()
        }
    }

    #[tokio::test]
    async fn a_log_of_each_kind_lands_in_the_branch_journal_with_the_node_as_author() {
        let pool = test_pool().await;
        let limits = NodeLimits::default();
        let root = open(&pool, None, &limits, &root_args()).await.unwrap();
        let leaf = open(
            &pool,
            None,
            &limits,
            &child_args(&root.id, "leaf", "A", &[]),
        )
        .await
        .unwrap();
        journal_job(&pool, "job-log", &leaf.id).await;
        let cases = [
            ("tentei", crate::tree_journal::Kind::Tried),
            ("falhou", crate::tree_journal::Kind::Failed),
            ("decidi", crate::tree_journal::Kind::Decided),
            ("nota", crate::tree_journal::Kind::Note),
        ];
        for (wire, _) in cases {
            update(
                &pool,
                &leaf.id,
                &limits,
                &log_update(wire, &format!("line {wire}")),
            )
            .await
            .unwrap();
        }
        let entries = crate::tree_journal::list_branch(&pool, "job-log", "alpha")
            .await
            .unwrap();
        assert_eq!(entries.len(), 4, "{entries:?}");
        for (entry, (wire, kind)) in entries.iter().zip(cases) {
            assert_eq!(entry.kind, kind);
            assert_eq!(entry.author, leaf.id);
            assert_eq!(entry.node_id.as_deref(), Some(leaf.id.as_str()));
            assert_eq!(entry.text, format!("line {wire}"));
        }
    }

    #[tokio::test]
    async fn a_refused_log_leaves_the_node_and_the_journal_untouched() {
        let pool = test_pool().await;
        let limits = NodeLimits::default();
        let root = open(&pool, None, &limits, &root_args()).await.unwrap();
        let leaf = open(
            &pool,
            None,
            &limits,
            &child_args(&root.id, "leaf", "A", &[]),
        )
        .await
        .unwrap();
        journal_job(&pool, "job-refuse", &leaf.id).await;

        for (kind, text, needle) in [
            ("grito", "x".to_owned(), "tried, failed, decided, note"),
            ("nota", "y".repeat(301), "the limit is 300"),
            ("nota", "   ".to_owned(), "blank"),
        ] {
            let mut args = log_update(kind, &text);
            args.decision = Some("must not land".into());
            let refused = update(&pool, &leaf.id, &limits, &args).await.unwrap_err();
            let NodeError::Unprocessable(message) = refused else {
                panic!("not unprocessable: {refused:?}");
            };
            assert!(message.contains(needle), "{message}");
        }
        let after = get(&pool, &leaf.id).await.unwrap();
        assert!(after.decisions.is_empty(), "{:?}", after.decisions);
        let entries = crate::tree_journal::list_tree(&pool, "job-refuse")
            .await
            .unwrap();
        assert!(entries.is_empty(), "{entries:?}");
    }

    #[tokio::test]
    async fn the_per_node_log_cap_refuses_the_entry_past_it() {
        let pool = test_pool().await;
        let limits = NodeLimits {
            log_cap: 2,
            ..NodeLimits::default()
        };
        let root = open(&pool, None, &limits, &root_args()).await.unwrap();
        let leaf = open(
            &pool,
            None,
            &limits,
            &child_args(&root.id, "leaf", "A", &[]),
        )
        .await
        .unwrap();
        journal_job(&pool, "job-cap", &leaf.id).await;
        for n in 0..2 {
            update(
                &pool,
                &leaf.id,
                &limits,
                &log_update("nota", &format!("n{n}")),
            )
            .await
            .unwrap();
        }
        let refused = update(&pool, &leaf.id, &limits, &log_update("nota", "third")).await;
        let Err(NodeError::Unprocessable(message)) = refused else {
            panic!("not refused: {refused:?}");
        };
        assert!(message.contains("limit per node"), "{message}");
        let entries = crate::tree_journal::list_tree(&pool, "job-cap")
            .await
            .unwrap();
        assert_eq!(entries.len(), 2);
    }

    #[tokio::test]
    async fn a_log_from_a_node_outside_any_tree_job_is_unprocessable() {
        let pool = test_pool().await;
        let limits = NodeLimits::default();
        let root = open(&pool, None, &limits, &root_args()).await.unwrap();
        let refused = update(&pool, &root.id, &limits, &log_update("nota", "hi")).await;
        assert!(
            matches!(refused, Err(NodeError::Unprocessable(_))),
            "{refused:?}"
        );
    }

    #[tokio::test]
    async fn a_close_with_stored_owner_fields_writes_a_close_entry() {
        let pool = test_pool().await;
        let limits = NodeLimits::default();
        let root = open(&pool, None, &limits, &root_args()).await.unwrap();
        let leaf = open(
            &pool,
            None,
            &limits,
            &child_args(&root.id, "leaf", "A", &[]),
        )
        .await
        .unwrap();
        journal_job(&pool, "job-close", &leaf.id).await;
        let checked = owner_fields().check(&limits).unwrap();
        store_owner(&pool, &leaf.id, &checked).await.unwrap();
        let (_file, path) = handoff_file();
        let args = close_args("ok", &path, "done");
        close_owned(&pool, &leaf.id, &limits, &args, &owner_fields())
            .await
            .unwrap();

        let entries = crate::tree_journal::list_branch(&pool, "job-close", "alpha")
            .await
            .unwrap();
        assert_eq!(entries.len(), 1, "{entries:?}");
        assert_eq!(entries[0].kind, crate::tree_journal::Kind::Close);
        assert_eq!(entries[0].author, leaf.id);
        let payload = entries[0].payload.as_ref().unwrap();
        assert_eq!(payload["purpose"], "It lets the owner read a tree.");
        assert_eq!(payload["what_it_did"], "Added the owner fields.");
        assert_eq!(
            payload["what_changes_for_you"],
            "Nothing to do on your side."
        );
        let row: (Option<String>, Option<String>, Option<String>) = sqlx::query_as(
            "SELECT purpose, what_it_did, what_changes_for_you FROM work_nodes WHERE id = ?",
        )
        .bind(&leaf.id)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(row.1.as_deref(), Some("Added the owner fields."));
    }

    #[tokio::test]
    async fn close_as_handoff_files_one_rework_record() {
        let pool = test_pool().await;
        let limits = NodeLimits::default();
        let root = open(&pool, Some("p1"), &limits, &root_args())
            .await
            .unwrap();
        let leaf_args = child_args(&root.id, "leaf", "A", &[]);
        let leaf = open(&pool, None, &limits, &leaf_args).await.unwrap();
        let peak = UpdateArgs {
            context_peak: Some(190_000),
            ..UpdateArgs::default()
        };
        update(&pool, &leaf.id, &limits, &peak).await.unwrap();
        let (_file, path) = handoff_file();
        let args = close_args("ran out", &path, "handoff");
        close(&pool, &leaf.id, &limits, &args).await.unwrap();

        let records = workflow_records::for_task(&pool, "p1", &root.id)
            .await
            .unwrap();
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].kind, "rework");
        assert_eq!(records[0].caught_by.as_deref(), Some("budget"));
        let payload: serde_json::Value = serde_json::from_str(&records[0].payload).unwrap();
        assert_eq!(payload["kind"], "decomposition");
        assert_eq!(payload["node_id"], leaf.id.as_str());
        assert_eq!(payload["context_peak"], 190_000);
    }

    #[tokio::test]
    async fn update_keeps_peak_max_and_appends_decisions() {
        let pool = test_pool().await;
        let limits = NodeLimits::default();
        let root = open(&pool, None, &limits, &root_args()).await.unwrap();
        let up = |peak: i64, decision: &str| UpdateArgs {
            status: None,
            decision: Some(decision.to_owned()),
            context_peak: Some(peak),
            widen_paths: None,
            pointers: None,
            log: None,
        };
        update(&pool, &root.id, &limits, &up(500, "first"))
            .await
            .unwrap();
        let node = update(&pool, &root.id, &limits, &up(300, "second"))
            .await
            .unwrap();
        assert_eq!(node.context_peak, Some(500));
        assert_eq!(
            node.decisions,
            vec!["first".to_owned(), "second".to_owned()]
        );
        let weird = UpdateArgs {
            status: Some("weird".into()),
            ..UpdateArgs::default()
        };
        assert!(matches!(
            update(&pool, &root.id, &limits, &weird).await,
            Err(NodeError::Invalid(_))
        ));
        assert!(matches!(
            update(&pool, "nope", &limits, &up(1, "x")).await,
            Err(NodeError::NotFound)
        ));
    }

    /// A root owning `core/**` with two running leaves: A owns `core/a/**`, B owns `core/b/**`.
    /// Returns `(root, a, b)` ids.
    async fn widen_tree(pool: &SqlitePool) -> (String, String, String) {
        let limits = NodeLimits::default();
        let root_with_paths = OpenArgs {
            owned_paths: vec!["core/**".to_owned()],
            ..root_args()
        };
        let root = open(pool, None, &limits, &root_with_paths).await.unwrap();
        let a = child_args(&root.id, "leaf", "A", &["core/a/**"]);
        let a = open(pool, None, &limits, &a).await.unwrap();
        let b = child_args(&root.id, "leaf", "B", &["core/b/**"]);
        let b = open(pool, None, &limits, &b).await.unwrap();
        (root.id, a.id, b.id)
    }

    fn shared() -> Vec<String> {
        NodeLimits::default().shared_files
    }

    #[tokio::test]
    async fn widening_into_a_path_no_sibling_owns_is_accepted_and_recorded() {
        let pool = test_pool().await;
        let (_, _, b) = widen_tree(&pool).await;
        let wanted = strings(&["core/c/x.rs", "./core/d/**"]);
        let node = widen(&pool, &b, &wanted, &shared()).await.unwrap();
        assert_eq!(
            node.owned_paths,
            strings(&["core/b/**", "core/c/x.rs", "core/d/**"])
        );
        assert_eq!(
            node.decisions,
            strings(&["widened owned_paths: +core/c/x.rs, core/d/**"])
        );
        assert_eq!(get(&pool, &b).await.unwrap(), node);
    }

    #[tokio::test]
    async fn widening_into_a_running_siblings_path_is_refused_naming_the_sibling() {
        let pool = test_pool().await;
        let (_, a, b) = widen_tree(&pool).await;
        let before = get(&pool, &b).await.unwrap();
        let refused = widen(&pool, &b, &strings(&["core/a/x.rs"]), &shared()).await;
        let message = match refused {
            Err(NodeError::Conflict(message)) => message,
            other => panic!("expected a conflict, got {other:?}"),
        };
        assert!(message.contains("\"A\""), "{message}");
        assert!(message.contains(&a), "{message}");
        assert!(
            message.ends_with(
                "Report it instead with mcp__nucleos__task_report; the ticket goes to that \
                 sibling."
            ),
            "{message}"
        );
        assert_eq!(get(&pool, &b).await.unwrap(), before);
    }

    #[tokio::test]
    async fn a_planned_or_done_sibling_does_not_block_a_widen() {
        let pool = test_pool().await;
        let limits = NodeLimits::default();
        let (root, a, b) = widen_tree(&pool).await;
        let c = child_args(&root, "leaf", "C", &["core/c/**"]);
        let c = open(&pool, None, &limits, &c).await.unwrap();
        let planned = UpdateArgs {
            status: Some("planned".into()),
            ..UpdateArgs::default()
        };
        update(&pool, &c.id, &limits, &planned).await.unwrap();
        let (_file, path) = handoff_file();
        close(&pool, &a, &limits, &close_args("ok", &path, "done"))
            .await
            .unwrap();

        let node = widen(
            &pool,
            &b,
            &strings(&["core/c/y.rs", "core/a/z.rs"]),
            &shared(),
        )
        .await
        .unwrap();
        assert_eq!(
            node.owned_paths,
            strings(&["core/b/**", "core/c/y.rs", "core/a/z.rs"])
        );
    }

    #[tokio::test]
    async fn widening_beyond_what_the_parent_owns_is_refused() {
        let pool = test_pool().await;
        let (_, _, b) = widen_tree(&pool).await;
        let before = get(&pool, &b).await.unwrap();
        let refused = widen(&pool, &b, &strings(&["shell/src/x.tsx"]), &shared()).await;
        assert!(
            matches!(refused, Err(NodeError::Conflict(_))),
            "{refused:?}"
        );
        assert_eq!(get(&pool, &b).await.unwrap(), before);
    }

    #[tokio::test]
    async fn widening_to_a_shared_or_already_owned_path_changes_nothing() {
        let pool = test_pool().await;
        let (_, _, b) = widen_tree(&pool).await;
        let before = get(&pool, &b).await.unwrap();
        let wanted = strings(&[
            "core/b/x.rs",
            "core/b/**",
            "core/AGENTS.md",
            "core/migrations/0099_x.sql",
        ]);
        let node = widen(&pool, &b, &wanted, &shared()).await.unwrap();
        assert_eq!(node, before);
        assert_eq!(get(&pool, &b).await.unwrap(), before);
    }

    #[tokio::test]
    async fn a_malformed_glob_is_invalid_and_changes_nothing() {
        let pool = test_pool().await;
        let (_, _, b) = widen_tree(&pool).await;
        let before = get(&pool, &b).await.unwrap();
        for bad in ["core/../etc/x", "/abs/x", "  "] {
            let wanted = strings(&["core/c/x.rs", bad]);
            let refused = widen(&pool, &b, &wanted, &shared()).await;
            assert!(
                matches!(refused, Err(NodeError::Invalid(_))),
                "{bad:?}: {refused:?}"
            );
        }
        assert_eq!(get(&pool, &b).await.unwrap(), before);
    }

    #[tokio::test]
    async fn the_root_cannot_widen() {
        let pool = test_pool().await;
        let (root, _, _) = widen_tree(&pool).await;
        let before = get(&pool, &root).await.unwrap();
        let refused = widen(&pool, &root, &strings(&["shell/**"]), &shared()).await;
        assert!(matches!(refused, Err(NodeError::Invalid(_))), "{refused:?}");
        assert_eq!(get(&pool, &root).await.unwrap(), before);
    }

    #[tokio::test]
    async fn update_with_widen_and_status_applies_both_or_neither() {
        let pool = test_pool().await;
        let limits = NodeLimits::default();
        let (_, _, b) = widen_tree(&pool).await;
        let before = get(&pool, &b).await.unwrap();

        // A good widen with a bad status: nothing changes.
        let bad_status = UpdateArgs {
            status: Some("weird".into()),
            widen_paths: Some(strings(&["core/c/x.rs"])),
            ..UpdateArgs::default()
        };
        let refused = update(&pool, &b, &limits, &bad_status).await;
        assert!(matches!(refused, Err(NodeError::Invalid(_))), "{refused:?}");
        assert_eq!(get(&pool, &b).await.unwrap(), before);

        // A refused widen with a good status: nothing changes.
        let bad_widen = UpdateArgs {
            status: Some("blocked".into()),
            decision: Some("need a".into()),
            widen_paths: Some(strings(&["core/a/x.rs"])),
            ..UpdateArgs::default()
        };
        let refused = update(&pool, &b, &limits, &bad_widen).await;
        assert!(
            matches!(refused, Err(NodeError::Conflict(_))),
            "{refused:?}"
        );
        assert_eq!(get(&pool, &b).await.unwrap(), before);

        // Both good: both apply, the widen recorded before the caller's decision.
        let both = UpdateArgs {
            status: Some("blocked".into()),
            decision: Some("need c".into()),
            widen_paths: Some(strings(&["core/c/x.rs"])),
            ..UpdateArgs::default()
        };
        let node = update(&pool, &b, &limits, &both).await.unwrap();
        assert_eq!(node.status, "blocked");
        assert_eq!(node.owned_paths, strings(&["core/b/**", "core/c/x.rs"]));
        assert_eq!(
            node.decisions,
            strings(&["widened owned_paths: +core/c/x.rs", "need c"])
        );
    }

    #[tokio::test]
    async fn active_finds_running_root_until_closed() {
        let pool = test_pool().await;
        let limits = NodeLimits::default();
        let root = open(&pool, None, &limits, &root_args()).await.unwrap();
        assert_eq!(
            active(&pool, Some("s1"), None).await.unwrap(),
            Some(root.id.clone())
        );
        assert_eq!(active(&pool, Some("other"), None).await.unwrap(), None);
        assert!(matches!(
            active(&pool, None, None).await,
            Err(NodeError::Invalid(_))
        ));
        let (_file, path) = handoff_file();
        close(&pool, &root.id, &limits, &close_args("ok", &path, "done"))
            .await
            .unwrap();
        assert_eq!(active(&pool, Some("s1"), None).await.unwrap(), None);
    }

    #[tokio::test]
    async fn tree_nodes_carry_owned_paths_and_updated_at() {
        let pool = test_pool().await;
        let limits = NodeLimits::default();
        let root = open(&pool, None, &limits, &root_args()).await.unwrap();
        let leaf_args = child_args(&root.id, "leaf", "Leaf", &["core/src/a.rs"]);
        open(&pool, None, &limits, &leaf_args).await.unwrap();

        let built = tree(&pool, &root.id, View::Brief).await.unwrap();
        assert_eq!(
            built.nodes[1].owned_paths,
            vec!["core/src/a.rs".to_string()]
        );
        assert!(!built.nodes[1].updated_at.is_empty());
    }

    #[tokio::test]
    async fn a_node_opened_with_pointers_stores_them_and_the_tree_returns_them() {
        let pool = test_pool().await;
        let limits = NodeLimits::default();
        let root = open(&pool, None, &limits, &root_args()).await.unwrap();
        let mut with = child_args(&root.id, "leaf", "With", &["core/src/a.rs"]);
        with.pointers = vec!["core/src/a.rs".to_owned(), "core/src/b.rs".to_owned()];
        let with = open(&pool, None, &limits, &with).await.unwrap();
        let without = child_args(&root.id, "leaf", "Without", &["core/src/c.rs"]);
        let without = open(&pool, None, &limits, &without).await.unwrap();

        let stored = get(&pool, &with.id).await.unwrap();
        assert_eq!(
            stored.pointers,
            strings(&["core/src/a.rs", "core/src/b.rs"])
        );
        assert!(get(&pool, &without.id).await.unwrap().pointers.is_empty());

        let built = tree(&pool, &root.id, View::Brief).await.unwrap();
        let of = |id: &str| built.nodes.iter().find(|node| node.id == id).unwrap();
        assert_eq!(
            of(&with.id).pointers,
            strings(&["core/src/a.rs", "core/src/b.rs"])
        );
        assert_eq!(of(&without.id).pointers, Vec::<String>::new());
        assert_eq!(of(&root.id).pointers, Vec::<String>::new());
    }

    #[tokio::test]
    async fn update_replaces_pointers_only_when_given() {
        let pool = test_pool().await;
        let limits = NodeLimits::default();
        let root = open(&pool, None, &limits, &root_args()).await.unwrap();
        let mut args = child_args(&root.id, "leaf", "Leaf", &["core/src/a.rs"]);
        args.pointers = strings(&["core/src/a.rs"]);
        let leaf = open(&pool, None, &limits, &args).await.unwrap();

        let untouched = UpdateArgs {
            decision: Some("noted".to_owned()),
            ..UpdateArgs::default()
        };
        let node = update(&pool, &leaf.id, &limits, &untouched).await.unwrap();
        assert_eq!(node.pointers, strings(&["core/src/a.rs"]));
        let replaced = UpdateArgs {
            pointers: Some(strings(&["docs/x.md"])),
            ..UpdateArgs::default()
        };
        let node = update(&pool, &leaf.id, &limits, &replaced).await.unwrap();
        assert_eq!(node.pointers, strings(&["docs/x.md"]));
    }

    #[tokio::test]
    async fn tree_brief_has_nodes_and_text() {
        let pool = test_pool().await;
        let limits = NodeLimits::default();
        let root = open(&pool, None, &limits, &root_args()).await.unwrap();
        let orch_args = child_args(&root.id, "orchestrator", "Orch", &[]);
        let orch = open(&pool, None, &limits, &orch_args).await.unwrap();
        let leaf_args = child_args(&orch.id, "leaf", "Leaf", &[]);
        open(&pool, None, &limits, &leaf_args).await.unwrap();

        let built = tree(&pool, &root.id, View::Brief).await.unwrap();
        assert_eq!(built.root_id, root.id);
        assert_eq!(built.goal, "Ship it");
        assert_eq!(built.nodes.len(), 3);
        assert_eq!(built.nodes[1].title, "Orch");
        assert_eq!(built.nodes[2].title, "Leaf");
        assert!(built.text.contains("Leaf"));
        assert!(matches!(
            tree(&pool, "nope", View::Full).await,
            Err(NodeError::NotFound)
        ));
    }

    #[test]
    fn a_done_or_failed_root_is_a_finished_line() {
        let root = node(0, "done", Some("All merged.".into()));
        let (kind, summary) = feed_line("Ship the tree", &root).unwrap();
        assert_eq!(kind, "work_tree_finished");
        assert_eq!(summary, "Ship the tree: done — All merged.");

        let root = node(0, "failed", Some("Gate stayed red.".into()));
        let (kind, summary) = feed_line("Ship the tree", &root).unwrap();
        assert_eq!(kind, "work_tree_finished");
        assert_eq!(summary, "Ship the tree: failed — Gate stayed red.");
    }

    #[test]
    fn a_blocked_node_is_a_parked_line_with_what_it_needs() {
        let mut leaf = node(1, "blocked", Some("Cannot pick a store.".into()));
        leaf.decisions = vec!["use sqlite".into(), "or a file".into()];
        let (kind, summary) = feed_line("Ship the tree", &leaf).unwrap();
        assert_eq!(kind, "work_tree_parked");
        assert_eq!(
            summary,
            "Ship the tree: blocked — Cannot pick a store. — precisa de: use sqlite; or a file"
        );

        // No decisions: no suffix.
        let leaf = node(1, "blocked", Some("Waiting.".into()));
        let (_, summary) = feed_line("Ship the tree", &leaf).unwrap();
        assert_eq!(summary, "Ship the tree: blocked — Waiting.");
    }

    #[tokio::test]
    async fn a_repeat_park_on_the_same_decision_is_skipped() {
        let pool = test_pool().await;
        let limits = NodeLimits::default();
        let root = open(&pool, None, &limits, &root_args()).await.unwrap();
        let leaf_args = child_args(&root.id, "leaf", "Leaf", &[]);
        let leaf = open(&pool, None, &limits, &leaf_args).await.unwrap();

        // Writes the line the way `announce_close` does; returns whether it wrote.
        async fn park(pool: &SqlitePool, opened: &Opened, decision: &str) -> bool {
            let mut blocked = get(pool, &opened.id).await.unwrap();
            blocked.status = "blocked".into();
            blocked.summary = Some("Needs a call.".into());
            blocked.decisions = vec![decision.into()];
            let (kind, line) = feed_line("Root", &blocked).unwrap();
            if repeats_latest_park(pool, "Root", &blocked, &line).await {
                return false;
            }
            crate::feed::append(pool, None, kind, &line, None, None)
                .await
                .unwrap();
            true
        }
        let count = || async {
            sqlx::query_scalar::<_, i64>(
                "SELECT COUNT(*) FROM feed WHERE kind = 'work_tree_parked'",
            )
            .fetch_one(&pool)
            .await
            .unwrap()
        };

        // First park writes.
        assert!(park(&pool, &leaf, "use sqlite").await);
        assert_eq!(count().await, 1);
        // Same root, same decision: nothing.
        assert!(!park(&pool, &leaf, "use sqlite").await);
        assert_eq!(count().await, 1);
        // A new decision writes.
        assert!(park(&pool, &leaf, "or a file").await);
        assert_eq!(count().await, 2);
        // Unparked in between (a node opened after the line), then parked on the same decision.
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        let again = open(
            &pool,
            None,
            &limits,
            &child_args(&root.id, "leaf", "Again", &[]),
        )
        .await
        .unwrap();
        assert!(park(&pool, &again, "or a file").await);
        assert_eq!(count().await, 3);
    }

    #[test]
    fn a_blocked_root_is_parked_not_finished() {
        let root = node(0, "blocked", Some("Stopped.".into()));
        let (kind, _) = feed_line("Ship the tree", &root).unwrap();
        assert_eq!(kind, "work_tree_parked");
    }

    #[test]
    fn closes_that_do_not_end_or_park_a_tree_write_nothing() {
        assert!(feed_line("T", &node(1, "done", Some("ok".into()))).is_none());
        assert!(feed_line("T", &node(1, "failed", Some("no".into()))).is_none());
        assert!(feed_line("T", &node(0, "handoff", Some("next".into()))).is_none());
        assert!(feed_line("T", &node(1, "handoff", Some("next".into()))).is_none());
        assert!(feed_line("T", &node(1, "running", None)).is_none());
    }

    #[test]
    fn the_node_summary_is_cut_at_200_chars_on_a_char_boundary() {
        // 300 multi-byte chars: a byte slice at 200 would panic mid-codepoint.
        let long = "é".repeat(300);
        let root = node(0, "done", Some(long));
        let (_, summary) = feed_line("T", &root).unwrap();
        assert_eq!(summary, format!("T: done — {}", "é".repeat(200)));

        let exact = "x".repeat(200);
        let root = node(0, "done", Some(exact.clone()));
        let (_, summary) = feed_line("T", &root).unwrap();
        assert_eq!(summary, format!("T: done — {exact}"));
    }

    #[test]
    fn a_missing_or_blank_summary_leaves_no_dangling_dash() {
        let root = node(0, "done", None);
        let (_, summary) = feed_line("T", &root).unwrap();
        assert_eq!(summary, "T: done");

        let root = node(0, "failed", Some("   ".into()));
        let (_, summary) = feed_line("T", &root).unwrap();
        assert_eq!(summary, "T: failed");

        let mut leaf = node(1, "blocked", None);
        leaf.decisions = vec!["pick one".into()];
        let (_, summary) = feed_line("T", &leaf).unwrap();
        assert_eq!(summary, "T: blocked — precisa de: pick one");
    }

    // Concurrency: a real WAL file with production busy_timeout and many connections.

    const RACERS: usize = 8;

    async fn race_root(pool: &SqlitePool) -> Opened {
        open(pool, Some("p1"), &NodeLimits::default(), &root_args())
            .await
            .unwrap()
    }

    /// Opens `RACERS` children of `root` at once; `paths(i)` is child `i`'s single owned glob.
    async fn race_opens(
        pool: &SqlitePool,
        root: &str,
        max_width: i64,
        paths: fn(usize) -> String,
    ) -> Vec<Result<Opened, NodeError>> {
        let tasks: Vec<_> = (0..RACERS)
            .map(|i| {
                let pool = pool.clone();
                let args = child_args(root, "leaf", &format!("c{i}"), &[&paths(i)]);
                let limits = NodeLimits {
                    max_width,
                    ..NodeLimits::default()
                };
                tokio::spawn(async move { open(&pool, Some("p1"), &limits, &args).await })
            })
            .collect();
        let mut results = Vec::new();
        for task in tasks {
            results.push(task.await.unwrap());
        }
        results
    }

    fn assert_winners(results: &[Result<Opened, NodeError>], winners: usize) {
        let won = results.iter().filter(|r| r.is_ok()).count();
        assert_eq!(won, winners, "{results:?}");
        assert!(
            results
                .iter()
                .all(|r| matches!(r, Ok(_) | Err(NodeError::Conflict(_)))),
            "{results:?}"
        );
    }

    // --- owner fields on close, and the journal `log` on update ---

    const JOB: &str = "job-1";

    /// A root and a leaf of tree job `JOB`, whose branch `b` is built by the leaf.
    async fn tree_leaf(pool: &SqlitePool) -> Node {
        use crate::tree_job::model::{Branch, Manifest};
        use crate::tree_job::store::{self, TreeJob};
        let limits = NodeLimits::default();
        let root = open(pool, None, &limits, &root_args()).await.unwrap();
        let leaf = open(
            pool,
            None,
            &limits,
            &child_args(&root.id, "leaf", "A", &["a/**"]),
        )
        .await
        .unwrap();
        let stamp = "2026-11-28T10:00:00+00:00";
        let mut manifest = Manifest::new(JOB, "feat/tree", "Ship it", "C:/Projects/nucleos", &[]);
        let mut branch = Branch::new("b", &[], "core", None);
        branch.state = "building".to_owned();
        branch.node_id = Some(leaf.id.clone());
        manifest.branches.insert("b".to_owned(), branch);
        store::save(
            pool,
            &TreeJob {
                id: JOB.to_owned(),
                root_node_id: root.id.clone(),
                project_id: None,
                feature_branch: Some("feat/tree".to_owned()),
                goal: "Ship it".to_owned(),
                state: "open".to_owned(),
                manifest,
                contract: None,
                created_at: stamp.to_owned(),
                updated_at: stamp.to_owned(),
            },
        )
        .await
        .unwrap();
        for id in [&root.id, &leaf.id] {
            sqlx::query("UPDATE work_nodes SET tree_job_id = ? WHERE id = ?")
                .bind(JOB)
                .bind(id)
                .execute(pool)
                .await
                .unwrap();
        }
        get(pool, &leaf.id).await.unwrap()
    }

    #[tokio::test]
    async fn a_dropped_branchs_running_node_is_no_sibling_for_overlap() {
        use crate::tree_job::store;
        let pool = test_pool().await;
        let limits = NodeLimits::default();
        let leaf = tree_leaf(&pool).await;
        let root = leaf.parent_id.clone().unwrap();
        let again = child_args(&root, "leaf", "A-again", &["a/**"]);

        let refused = open(&pool, None, &limits, &again).await;
        assert!(
            matches!(refused, Err(NodeError::Conflict(_))),
            "{refused:?}"
        );

        let mut job = store::load(&pool, JOB).await.unwrap().unwrap();
        job.manifest.branches.get_mut("b").unwrap().state = "dropped".to_owned();
        store::update(&pool, &job).await.unwrap();

        open(&pool, None, &limits, &again).await.unwrap();
    }

    fn owner(purpose: &str, did: &str, changes: &str) -> OwnerFields {
        OwnerFields {
            purpose: Some(purpose.to_owned()),
            what_it_did: Some(did.to_owned()),
            what_changes_for_you: Some(changes.to_owned()),
        }
    }

    fn log(kind: &str, text: &str) -> UpdateArgs {
        UpdateArgs {
            log: Some(LogArgs {
                kind: kind.to_owned(),
                text: text.to_owned(),
            }),
            ..UpdateArgs::default()
        }
    }

    #[test]
    fn the_owner_text_limits_default_to_three_hundred() {
        let limits = NodeLimits::default();
        assert_eq!(limits.purpose_max, 300);
        assert_eq!(limits.what_it_did_max, 300);
        assert_eq!(limits.what_changes_for_you_max, 300);
        assert_eq!(limits.log_text_max, 300);
        assert_eq!(limits.summary_max, 1500);
    }

    #[test]
    fn owner_fields_that_are_missing_or_too_long_are_all_named() {
        let limits = NodeLimits::default();
        let error = OwnerFields::default().check(&limits).unwrap_err();
        let NodeError::Unprocessable(text) = error else {
            panic!("expected Unprocessable");
        };
        for name in ["purpose", "what_it_did", "what_changes_for_you"] {
            assert!(text.contains(&format!("{name} is required")), "{text}");
        }

        let long = "x".repeat(301);
        let error = owner(&long, "fine", &long).check(&limits).unwrap_err();
        let NodeError::Unprocessable(text) = error else {
            panic!("expected Unprocessable");
        };
        assert!(text.contains("purpose is 301 characters"), "{text}");
        assert!(
            text.contains("what_changes_for_you is 301 characters"),
            "{text}"
        );
        assert!(!text.contains("what_it_did is"), "{text}");

        let edge = "x".repeat(300);
        assert!(owner(&edge, &edge, &edge).check(&limits).is_ok());
    }

    #[tokio::test]
    async fn a_tree_node_close_without_owner_fields_is_refused_in_every_state() {
        let pool = test_pool().await;
        let leaf = tree_leaf(&pool).await;
        let (_file, path) = handoff_file();
        for status in ["done", "failed", "blocked", "handoff"] {
            let error = close_owned(
                &pool,
                &leaf.id,
                &NodeLimits::default(),
                &close_args("Done.", &path, status),
                &OwnerFields::default(),
            )
            .await
            .unwrap_err();
            assert!(matches!(error, NodeError::Unprocessable(_)), "{status}");
            assert_eq!(get(&pool, &leaf.id).await.unwrap().closed_at, None);
        }
    }

    #[tokio::test]
    async fn a_tree_node_close_with_an_owner_field_over_the_limit_is_refused() {
        let pool = test_pool().await;
        let leaf = tree_leaf(&pool).await;
        let (_file, path) = handoff_file();
        let error = close_owned(
            &pool,
            &leaf.id,
            &NodeLimits::default(),
            &close_args("Done.", &path, "done"),
            &owner("ok", &"y".repeat(301), "ok"),
        )
        .await
        .unwrap_err();
        let NodeError::Unprocessable(text) = error else {
            panic!("expected Unprocessable");
        };
        assert!(text.contains("what_it_did is 301 characters"), "{text}");
        assert_eq!(get(&pool, &leaf.id).await.unwrap().closed_at, None);
    }

    #[tokio::test]
    async fn a_tree_node_close_stores_the_owner_fields_and_journals_a_close_entry() {
        let pool = test_pool().await;
        let leaf = tree_leaf(&pool).await;
        let (_file, path) = handoff_file();
        let closed = close_owned(
            &pool,
            &leaf.id,
            &NodeLimits::default(),
            &close_args("Done.", &path, "failed"),
            &owner("  Keeps the log.  ", "Wrote it.", "You can read it."),
        )
        .await
        .unwrap();
        assert_eq!(closed.status, "failed");
        let row: (String, String, String) = sqlx::query_as(
            "SELECT purpose, what_it_did, what_changes_for_you FROM work_nodes WHERE id = ?",
        )
        .bind(&leaf.id)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(
            row,
            (
                "Keeps the log.".to_owned(),
                "Wrote it.".to_owned(),
                "You can read it.".to_owned()
            )
        );
        let entries = crate::tree_journal::list_tree(&pool, JOB).await.unwrap();
        let close: Vec<_> = entries
            .iter()
            .filter(|e| e.kind == crate::tree_journal::Kind::Close)
            .collect();
        assert_eq!(close.len(), 1);
        assert_eq!(close[0].author, leaf.id);
        assert_eq!(close[0].branch, "b");
        assert_eq!(close[0].text, "Wrote it.");
    }

    #[tokio::test]
    async fn a_node_of_no_tree_job_closes_without_owner_fields() {
        let pool = test_pool().await;
        let root = open(&pool, None, &NodeLimits::default(), &root_args())
            .await
            .unwrap();
        let (_file, path) = handoff_file();
        let closed = close_owned(
            &pool,
            &root.id,
            &NodeLimits::default(),
            &close_args("Done.", &path, "done"),
            &OwnerFields::default(),
        )
        .await
        .unwrap();
        assert_eq!(closed.status, "done");
    }

    #[tokio::test]
    async fn a_daemon_close_journals_that_the_node_ended_without_closing() {
        let pool = test_pool().await;
        let leaf = tree_leaf(&pool).await;
        journal_daemon_close(&pool, &leaf.id).await;
        let entries = crate::tree_journal::list_tree(&pool, JOB).await.unwrap();
        let close = entries
            .iter()
            .find(|e| e.kind == crate::tree_journal::Kind::Close)
            .expect("a close entry");
        assert_eq!(close.author, "daemon");
        assert_eq!(close.text, "node ended without closing");
        assert!(close.payload.is_none());
    }

    #[tokio::test]
    async fn a_log_entry_is_journalled_with_the_node_as_author_on_its_branch() {
        let pool = test_pool().await;
        let leaf = tree_leaf(&pool).await;
        update(
            &pool,
            &leaf.id,
            &NodeLimits::default(),
            &log("tried", "  a plan  "),
        )
        .await
        .unwrap();
        let entries = crate::tree_journal::list_tree(&pool, JOB).await.unwrap();
        let entry = entries
            .iter()
            .find(|e| e.kind == crate::tree_journal::Kind::Tried)
            .expect("a tried entry");
        assert_eq!(entry.author, leaf.id);
        assert_eq!(entry.node_id.as_deref(), Some(leaf.id.as_str()));
        assert_eq!(entry.branch, "b");
        assert_eq!(entry.text, "a plan");
        for kind in ["failed", "decided", "note"] {
            update(&pool, &leaf.id, &NodeLimits::default(), &log(kind, "x"))
                .await
                .unwrap();
        }
    }

    #[tokio::test]
    async fn a_log_entry_with_an_invalid_kind_or_too_long_a_text_is_refused_not_cut() {
        let pool = test_pool().await;
        let leaf = tree_leaf(&pool).await;
        let limits = NodeLimits::default();
        let error = update(&pool, &leaf.id, &limits, &log("close", "x"))
            .await
            .unwrap_err();
        assert!(matches!(error, NodeError::Unprocessable(_)), "{error:?}");
        let error = update(&pool, &leaf.id, &limits, &log("gossip", "x"))
            .await
            .unwrap_err();
        assert!(matches!(error, NodeError::Unprocessable(_)), "{error:?}");
        let error = update(&pool, &leaf.id, &limits, &log("note", &"z".repeat(301)))
            .await
            .unwrap_err();
        let NodeError::Unprocessable(text) = error else {
            panic!("expected Unprocessable");
        };
        assert!(text.contains("300"), "{text}");
        assert_eq!(
            crate::tree_journal::count_node_agent_entries(&pool, &leaf.id)
                .await
                .unwrap(),
            0
        );
        update(&pool, &leaf.id, &limits, &log("note", &"z".repeat(300)))
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn a_node_may_log_fifty_entries_and_the_next_is_refused() {
        let pool = test_pool().await;
        let leaf = tree_leaf(&pool).await;
        let limits = NodeLimits::default();
        for i in 0..50 {
            update(
                &pool,
                &leaf.id,
                &limits,
                &log("note", &format!("entry {i}")),
            )
            .await
            .unwrap();
        }
        let error = update(&pool, &leaf.id, &limits, &log("note", "one more"))
            .await
            .unwrap_err();
        assert!(matches!(error, NodeError::Unprocessable(_)), "{error:?}");
        assert_eq!(
            crate::tree_journal::count_node_agent_entries(&pool, &leaf.id)
                .await
                .unwrap(),
            50
        );
    }

    #[tokio::test]
    async fn concurrent_overlapping_opens_admit_exactly_one() {
        let db = crate::storage::TempDb::new().await;
        let root = race_root(&db.pool).await;

        let results = race_opens(&db.pool, &root.id, 100, |_| "core/**".to_owned()).await;

        assert_winners(&results, 1);
        db.close().await;
    }

    #[tokio::test]
    async fn concurrent_opens_never_exceed_the_width() {
        let db = crate::storage::TempDb::new().await;
        let root = race_root(&db.pool).await;

        let results = race_opens(&db.pool, &root.id, 3, |i| format!("core/d{i}/**")).await;

        assert_winners(&results, 3);
        db.close().await;
    }

    #[tokio::test]
    async fn concurrent_updates_and_widens_lose_nothing() {
        let db = crate::storage::TempDb::new().await;
        let root = race_root(&db.pool).await;
        let leaf = open(
            &db.pool,
            Some("p1"),
            &NodeLimits::default(),
            &child_args(&root.id, "leaf", "a", &["core/a/**"]),
        )
        .await
        .unwrap();

        let tasks: Vec<_> = (0..RACERS)
            .map(|i| {
                let pool = db.pool.clone();
                let id = leaf.id.clone();
                tokio::spawn(async move {
                    let args = UpdateArgs {
                        decision: Some(format!("decision {i}")),
                        widen_paths: Some(vec![format!("core/u{i}/**")]),
                        ..UpdateArgs::default()
                    };
                    update(&pool, &id, &NodeLimits::default(), &args)
                        .await
                        .unwrap();
                    widen(&pool, &id, &[format!("core/w{i}/**")], &[])
                        .await
                        .unwrap();
                })
            })
            .collect();
        for task in tasks {
            task.await.unwrap();
        }

        let node = get(&db.pool, &leaf.id).await.unwrap();
        for i in 0..RACERS {
            assert!(node.decisions.contains(&format!("decision {i}")));
            assert!(node.owned_paths.contains(&format!("core/u{i}/**")));
            assert!(node.owned_paths.contains(&format!("core/w{i}/**")));
        }
        db.close().await;
    }

    #[tokio::test]
    async fn concurrent_widens_to_one_path_admit_one_sibling() {
        let db = crate::storage::TempDb::new().await;
        let root = race_root(&db.pool).await;
        let opened = race_opens(&db.pool, &root.id, 100, |i| format!("core/d{i}/**")).await;

        let tasks: Vec<_> = opened
            .into_iter()
            .map(|child| {
                let pool = db.pool.clone();
                let id = child.unwrap().id;
                tokio::spawn(async move {
                    widen(&pool, &id, &["core/contested/**".to_owned()], &[]).await
                })
            })
            .collect();
        let mut won = 0;
        for task in tasks {
            match task.await.unwrap() {
                Ok(_) => won += 1,
                Err(error) => assert!(matches!(error, NodeError::Conflict(_)), "{error}"),
            }
        }

        assert_eq!(won, 1);
        db.close().await;
    }

    #[tokio::test]
    async fn concurrent_closes_close_once_and_file_one_record() {
        let db = crate::storage::TempDb::new().await;
        let root = race_root(&db.pool).await;
        let (_file, handoff) = handoff_file();

        let tasks: Vec<_> = (0..RACERS)
            .map(|i| {
                let pool = db.pool.clone();
                let id = root.id.clone();
                let args = close_args(&format!("summary {i}"), &handoff, "handoff");
                tokio::spawn(async move { close(&pool, &id, &NodeLimits::default(), &args).await })
            })
            .collect();
        let mut winners = Vec::new();
        for task in tasks {
            match task.await.unwrap() {
                Ok(node) => winners.push(node),
                Err(error) => assert!(matches!(error, NodeError::Conflict(_)), "{error}"),
            }
        }

        assert_eq!(winners.len(), 1);
        let stored = get(&db.pool, &root.id).await.unwrap();
        assert_eq!(stored.summary, winners[0].summary);
        let records = workflow_records::for_task(&db.pool, "p1", &root.id)
            .await
            .unwrap();
        assert_eq!(records.len(), 1);
        db.close().await;
    }

    #[tokio::test]
    async fn a_node_of_no_tree_job_cannot_log() {
        let pool = test_pool().await;
        let root = open(&pool, None, &NodeLimits::default(), &root_args())
            .await
            .unwrap();
        let error = update(&pool, &root.id, &NodeLimits::default(), &log("note", "x"))
            .await
            .unwrap_err();
        assert!(matches!(error, NodeError::Unprocessable(_)), "{error:?}");
    }
}
