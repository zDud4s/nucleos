//! Work-node routes (`/nodes*`): the HTTP face of `work_nodes`, the bounded tree of delegated work.
//!
//! The shapes are a fixed contract (the `SessionStart` hook, the shell, the `node_*` MCP tools).
//! Every refusal is `{error}` with the status `NodeError::status_code` names. A field sent as
//! `null` reads as an absent one.
//!
//! **Who reaches them.** No route here is in any `auth.rs` table, so the control token and an
//! Admin API key get in. A tree run is the exception (`auth::tree_run_admits`): a `Scope::Run` key
//! may use `PATCH /nodes/{id}` and `POST /nodes/{id}/close` for its own bound node only, and
//! `POST /nodes` from an orchestrator run, where `post_node` accepts only that node as `parent_id`.
//! `GET /nodes/active`, the tree read and `POST /nodes/scope` (the interactive edit fence) stay out
//! of a run key's reach.

use axum::extract::rejection::{JsonRejection, QueryRejection};
use axum::routing::patch;
use serde_json::{Value, json};
use std::path::Path as FsPath;

use super::*;
use crate::conductor::depth::{self, AncestorView, ChildArgs, DepthRefusal, TreeLimits};
use crate::role_policy;
use crate::tree_cost::budget::{self, Permit};
use crate::work_nodes::{self, CloseArgs, NodeError, NodeLimits, OpenArgs, UpdateArgs, View};

pub(super) fn routes() -> Router<AppState> {
    Router::new()
        .route("/nodes", post(post_node))
        // Literal siblings of `/nodes/{id}`: the router prefers a literal segment to a parameter,
        // so neither is ever read as a node id.
        .route("/nodes/active", get(get_active))
        .route("/nodes/tree/{root_id}", get(get_tree))
        .route("/nodes/scope", post(post_scope))
        .route("/nodes/{id}", patch(patch_node))
        .route("/nodes/{id}/close", post(post_close))
        // Owner-level: no `Scope::Run` allowlist names these, so a tree run's key never reaches them.
        .merge(crate::tree_job::decision_tools::routes())
}

type Refusal = (StatusCode, Json<Value>);

fn refuse(status: StatusCode, message: impl Into<String>) -> Refusal {
    (status, Json(json!({ "error": message.into() })))
}

fn refused(error: NodeError) -> Refusal {
    if let NodeError::Db(db) = &error {
        tracing::warn!(error = %db, "work node storage failed");
    }
    refuse(error.status_code(), error.to_string())
}

fn bad_body(rejection: JsonRejection) -> Refusal {
    refuse(StatusCode::BAD_REQUEST, rejection.body_text())
}

/// A blank string is no value: `?session_id=` must not match rows whose session is empty.
fn present(value: Option<String>) -> Option<String> {
    value.filter(|text| !text.trim().is_empty())
}

/// The limits of the project a node belongs to, read from that project's root.
async fn limits_for(state: &AppState, project_id: Option<&str>) -> NodeLimits {
    let Some(project_id) = project_id else {
        return NodeLimits::load(None);
    };
    match inspect::project_root(&state.pool, project_id).await {
        Ok(Some(root)) => NodeLimits::load(Some(FsPath::new(&root))),
        Ok(None) => NodeLimits::load(None),
        Err(error) => {
            tracing::warn!(project = project_id, %error, "could not read the project root");
            NodeLimits::load(None)
        }
    }
}

/// The tree limits (`max_nodes`, `max_live`) of the project a node belongs to, from its speed.yaml;
/// the defaults when there is no project or its root cannot be found.
async fn tree_limits_for(state: &AppState, project_id: Option<&str>) -> TreeLimits {
    let Some(project_id) = project_id else {
        return TreeLimits::load(None);
    };
    match inspect::project_root(&state.pool, project_id).await {
        Ok(Some(root)) => TreeLimits::load(Some(FsPath::new(&root))),
        _ => TreeLimits::load(None),
    }
}

#[derive(Debug, Default, Deserialize)]
struct OpenBody {
    parent_id: Option<String>,
    kind: Option<String>,
    title: Option<String>,
    goal: Option<String>,
    owned_paths: Option<Vec<String>>,
    /// Files to start from; absent is none.
    pointers: Option<Vec<String>>,
    budget_tokens: Option<i64>,
    task_id: Option<String>,
    session_id: Option<String>,
    chat_id: Option<String>,
    /// The calling subagent, stamped by the hook into the tool call.
    agent_id: Option<String>,
}

fn required(field: &str, value: Option<String>) -> Result<String, Refusal> {
    value.ok_or_else(|| refuse(StatusCode::BAD_REQUEST, format!("{field} is required")))
}

/// What a refused opener does instead: the work stays in the node and the excess is reported.
const DEGRADE_HINT: &str = "do it as a leaf and note the excess";

fn depth_refusal_message(refusal: DepthRefusal) -> String {
    let message = match refusal {
        DepthRefusal::SameScopeAsParent => "child has the same scope as its parent",
        DepthRefusal::SingleChildChain => {
            "child has the same scope as its parent and would only extend the chain"
        }
        DepthRefusal::RepeatedGoal => "child repeats the goal of an ancestor (repeated goal)",
        DepthRefusal::TreeNodeCeiling => "tree has reached its node ceiling",
    };
    format!("{message}; {DEGRADE_HINT}")
}

/// Builds the root-first ancestor chain required by the structural opening guard.
async fn ancestor_chain(
    pool: &sqlx::SqlitePool,
    mut node: work_nodes::Node,
) -> Result<Vec<AncestorView>, NodeError> {
    let mut chain = Vec::new();
    loop {
        let open_children: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM work_nodes \
             WHERE parent_id = ? AND status IN ('planned', 'running')",
        )
        .bind(&node.id)
        .fetch_one(pool)
        .await?;
        chain.push(AncestorView {
            owned_paths: node.owned_paths.clone(),
            goal: node.goal.clone(),
            open_children,
        });
        let Some(parent_id) = node.parent_id else {
            break;
        };
        node = work_nodes::get(pool, &parent_id).await?;
    }
    chain.reverse();
    Ok(chain)
}

/// `POST /nodes`: opens a root (no `parent_id`) or a child under a running node.
///
/// The project is best effort: an owner-opened root has none; a child inherits its parent's.
///
/// A `Scope::Run` caller (an orchestrator run) may only open children of the node its own run is
/// bound to: any other `parent_id`, or none, is a 403.
async fn post_node(
    State(state): State<AppState>,
    Extension(scope): Extension<crate::auth::Scope>,
    body: Result<Json<OpenBody>, JsonRejection>,
) -> Result<Json<OpenResponse>, Refusal> {
    let Json(body) = body.map_err(bad_body)?;
    if let crate::auth::Scope::Run(run_id) = &scope {
        let own: Option<i64> = match body.parent_id.as_deref().filter(|id| !id.trim().is_empty()) {
            Some(parent_id) => {
                sqlx::query_scalar("SELECT 1 FROM work_nodes WHERE id = ? AND run_id = ?")
                    .bind(parent_id)
                    .bind(run_id.to_string())
                    .fetch_optional(&state.pool)
                    .await
                    .map_err(|error| refused(NodeError::Db(error)))?
            }
            None => None,
        };
        if own.is_none() {
            return Err(refuse(
                StatusCode::FORBIDDEN,
                "a node opens only its own children",
            ));
        }
    }
    let owned_paths = body.owned_paths.unwrap_or_default();
    // Shadow by default: only a `live` pointer pair changes the pointers (never the owned paths).
    let learned = crate::context_fit::learn::with_learned(
        &state.pool,
        &owned_paths,
        body.pointers.unwrap_or_default(),
    )
    .await;
    let args = OpenArgs {
        parent_id: present(body.parent_id),
        kind: required("kind", body.kind)?,
        title: required("title", body.title)?,
        goal: required("goal", body.goal)?,
        owned_paths,
        pointers: learned.pointers,
        budget_tokens: body.budget_tokens,
        task_id: present(body.task_id),
        session_id: present(body.session_id),
        chat_id: present(body.chat_id),
        run_id: None,
        agent_id: present(body.agent_id),
    };
    let parent = match args.parent_id.as_deref() {
        // A missing parent is refused by `open` itself, with the same 404.
        Some(parent_id) => match work_nodes::get(&state.pool, parent_id).await {
            Ok(parent) => Some(parent),
            Err(NodeError::NotFound) => None,
            Err(error) => return Err(refused(error)),
        },
        None => None,
    };
    let parent_project_id = parent.as_ref().and_then(|node| node.project_id.clone());
    let limits = limits_for(&state, parent_project_id.as_deref()).await;
    let (chain, root_id) = match parent {
        Some(parent) => {
            let root_id = parent.root_id.clone();
            let chain = ancestor_chain(&state.pool, parent).await.map_err(refused)?;
            (chain, Some(root_id))
        }
        None => (Vec::new(), None),
    };
    // The ceiling counts OPEN nodes; live admission counts the running ones.
    let (tree_total, tree_live): (i64, i64) = match root_id.as_deref() {
        Some(root_id) => sqlx::query_as(
            "SELECT COALESCE(SUM(status IN ('planned', 'running')), 0), \
                    COALESCE(SUM(status = 'running'), 0) \
             FROM work_nodes WHERE root_id = ?",
        )
        .bind(root_id)
        .fetch_one(&state.pool)
        .await
        .map_err(|error| refused(NodeError::Db(error)))?,
        None => (0, 0),
    };
    let tree_limits = tree_limits_for(&state, parent_project_id.as_deref()).await;
    let guard_args = ChildArgs {
        owned_paths: args.owned_paths.clone(),
        goal: args.goal.clone(),
    };
    depth::check_child(&chain, &guard_args, tree_total, &tree_limits)
        .map_err(|refusal| refuse(StatusCode::CONFLICT, depth_refusal_message(refusal)))?;
    if root_id.is_some() && depth::check_live(tree_live, &tree_limits).is_err() {
        return Err(refuse(
            StatusCode::SERVICE_UNAVAILABLE,
            "too many nodes are running in this tree; retry when one closes (R11-BUDGET)",
        ));
    }
    if let Some(root_id) = root_id.as_deref() {
        match budget::permits_next_node(&state.pool, root_id).await {
            Permit::Yes => {}
            Permit::No { reason } => return Err(refuse(StatusCode::CONFLICT, reason)),
            Permit::Retry { reason } => {
                return Err(refuse(StatusCode::SERVICE_UNAVAILABLE, reason));
            }
        }
    }
    let opened = work_nodes::open(&state.pool, None, &limits, &args)
        .await
        .map_err(refused)?;
    // A label only: failing to write it does not fail the open.
    if let Some(session) = args
        .session_id
        .as_deref()
        .filter(|session| crate::daemon_client::valid_session_id(session))
        && let Err(error) =
            sqlx::query("UPDATE work_nodes SET launching_session_id = ? WHERE id = ?")
                .bind(session)
                .bind(&opened.id)
                .execute(&state.pool)
                .await
    {
        tracing::warn!(%error, node = %opened.id, "could not record the session that opened the node");
    }
    if let Some(root_id) = root_id.as_deref()
        && let Err(error) =
            budget::report_soft_threshold(&state.pool, root_id, chrono::Utc::now()).await
    {
        tracing::warn!(%error, root_id, "could not report the tree's soft budget threshold");
    }
    Ok(Json(OpenResponse {
        opened,
        pointers: args.pointers,
        pointer_suggestions: learned.suggestions,
    }))
}

/// What `POST /nodes` answers: the node it opened, the pointers stored on it and the learned
/// changes that produced them (for the planner; empty unless the pointer pair is `live`).
#[derive(serde::Serialize)]
struct OpenResponse {
    #[serde(flatten)]
    opened: work_nodes::Opened,
    pointers: Vec<String>,
    pointer_suggestions: Vec<crate::context_fit::learn::Suggestion>,
}

/// `PATCH /nodes/{id}`: `{status?, decision?, context_peak?, widen_paths?, pointers?, log?}`; only
/// what is sent changes. `log` is `{kind: tried|failed|decided|note, text}` (the Portuguese
/// `tentei|falhou|decidi|nota` are accepted too) and is a 422 when the node is not of a tree job, the
/// kind is unknown, the text is over 300 characters or the node already wrote 50. A widen refused for
/// a running sibling's path is a 409 naming that sibling.
async fn patch_node(
    State(state): State<AppState>,
    Path(id): Path<String>,
    body: Result<Json<UpdateArgs>, JsonRejection>,
) -> Result<Json<Value>, Refusal> {
    let Json(args) = body.map_err(bad_body)?;
    let node = work_nodes::get(&state.pool, &id).await.map_err(refused)?;
    let limits = limits_for(&state, node.project_id.as_deref()).await;
    let updated = work_nodes::update(&state.pool, &id, &limits, &args)
        .await
        .map_err(refused)?;
    let mut body = serde_json::to_value(&updated)
        .map_err(|error| refuse(StatusCode::INTERNAL_SERVER_ERROR, error.to_string()))?;
    let widened = args
        .widen_paths
        .as_ref()
        .is_some_and(|paths| !paths.is_empty());
    if widened
        && crate::tree_job::close::tree_job_of(&state.pool, &id)
            .await
            .map_err(|error| refuse(StatusCode::INTERNAL_SERVER_ERROR, error.to_string()))?
            .is_some()
    {
        body["notice"] = Value::from(work_nodes::TREE_WIDEN_NOTICE);
    }
    Ok(Json(body))
}

#[derive(Debug, Default, Deserialize)]
struct CloseBody {
    status: Option<String>,
    summary: Option<String>,
    handoff_path: Option<String>,
    /// A tree node's report; read from `handoff_path` when absent.
    report: Option<String>,
    /// A tree node's checklist, validated with the report.
    checklist: Option<String>,
    /// `purpose`, `what_it_did` and `what_changes_for_you`: required on every close.
    #[serde(flatten)]
    owner: work_nodes::OwnerFields,
}

/// `POST /nodes/{id}/close`: `{status, summary, handoff_path, purpose, what_it_did,
/// what_changes_for_you}`; 422 when the summary is too long, the handoff file does not exist, or an
/// owner sentence is missing or over 300 characters (the refusal names each one). The sentences are
/// required in every status and are checked before anything is written.
///
/// A node of a tree job closes through `tree_job::close::close_node` from `{report, checklist}`
/// (the report falls back to `handoff_path`); a 422 there carries every problem in `problems`.
async fn post_close(
    State(state): State<AppState>,
    Path(id): Path<String>,
    body: Result<Json<CloseBody>, JsonRejection>,
) -> Result<Json<Value>, Refusal> {
    let Json(body) = body.map_err(bad_body)?;
    let node = work_nodes::get(&state.pool, &id).await.map_err(refused)?;
    let limits = limits_for(&state, node.project_id.as_deref()).await;
    let owner = body.owner.check(&limits).map_err(refused)?;
    let tree_job = crate::tree_job::close::tree_job_of(&state.pool, &id)
        .await
        .map_err(|error| refuse(StatusCode::INTERNAL_SERVER_ERROR, error.to_string()))?;
    // Stored first so every close path keeps the sentences: a report that only records, and the
    // driver's later close, both read them from the columns. A retry overwrites them.
    work_nodes::store_owner(&state.pool, &id, &owner)
        .await
        .map_err(refused)?;
    if tree_job.is_some() {
        let closed = close_tree_node(&state, &id, body).await?;
        // A report on a node that may not close yet is recorded and the node stays running: not a
        // close, so no feed line.
        if closed.closed_at.is_none() {
            let mut value = node_value(&closed)?;
            value["recorded"] = json!(true);
            value["message"] = json!(
                "Your report is recorded. This node closes later, when the daemon has merged \
                 your work. Stop now: do not call node_close again or do any further work."
            );
            return Ok(Json(value));
        }
        announce_close(&state.pool, &closed).await;
        return Ok(Json(node_value(&closed)?));
    }
    let args = CloseArgs {
        status: required("status", body.status)?,
        summary: required("summary", body.summary)?,
        handoff_path: required("handoff_path", body.handoff_path)?,
    };
    let closed = work_nodes::close_owned(&state.pool, &id, &limits, &args, &body.owner)
        .await
        .map_err(refused)?;
    announce_close(&state.pool, &closed).await;
    Ok(Json(node_value(&closed)?))
}

fn node_value(node: &work_nodes::Node) -> Result<Value, Refusal> {
    serde_json::to_value(node)
        .map_err(|error| refuse(StatusCode::INTERNAL_SERVER_ERROR, error.to_string()))
}

/// The tree-node half of `post_close`. The handoff lands in the node's project state directory
/// (`<state_dir>/nodes/<root>/<id>.md`), so a node without a project cannot close this way.
async fn close_tree_node(
    state: &AppState,
    id: &str,
    body: CloseBody,
) -> Result<work_nodes::Node, Refusal> {
    let owner = body.owner.clone();
    let report = match (body.report, body.handoff_path) {
        (Some(report), _) => report,
        (None, Some(path)) => tokio::fs::read_to_string(&path).await.map_err(|error| {
            refuse(
                StatusCode::BAD_REQUEST,
                format!("could not read the handoff file {path}: {error}"),
            )
        })?,
        (None, None) => {
            return Err(refuse(
                StatusCode::BAD_REQUEST,
                "report is required (or a readable handoff_path)",
            ));
        }
    };
    let node = work_nodes::get(&state.pool, id).await.map_err(refused)?;
    let Some(project_id) = node.project_id.as_deref() else {
        return Err(refuse(
            StatusCode::UNPROCESSABLE_ENTITY,
            "this tree node has no project, so there is no state directory for its handoff",
        ));
    };
    let state_dir = project_state_dir(state, project_id)?;
    let limits = limits_for(state, Some(project_id)).await;
    crate::tree_job::close::close_node(
        &state.pool,
        &state_dir,
        id,
        &limits,
        &report,
        body.checklist.as_deref(),
        Some(&owner),
    )
    .await
    .map_err(|error| {
        let status = error.status_code();
        if status == StatusCode::INTERNAL_SERVER_ERROR {
            tracing::warn!(node = id, error = ?error, "tree node close failed");
        }
        let body = match error.problems() {
            [] => json!({ "error": close_message(&error) }),
            problems => json!({ "error": "the report is not acceptable", "problems": problems }),
        };
        (status, Json(body))
    })
}

fn close_message(error: &crate::tree_job::close::CloseError) -> String {
    use crate::tree_job::close::CloseError;
    match error {
        CloseError::Node(error) => error.to_string(),
        other => format!("{other:?}"),
    }
}

/// Leaves the feed line a close earns (`work_nodes::feed_line`), if any.
///
/// Best effort: the close is already committed, so a feed failure is logged and never undoes it.
async fn announce_close(pool: &sqlx::SqlitePool, node: &work_nodes::Node) {
    let root_title = if node.kind == "root" {
        node.title.clone()
    } else {
        match work_nodes::get(pool, &node.root_id).await {
            Ok(root) => root.title,
            Err(error) => {
                tracing::warn!(node = %node.id, %error, "could not read the root title for the feed");
                node.title.clone()
            }
        }
    };
    let Some((kind, summary)) = work_nodes::feed_line(&root_title, node) else {
        return;
    };
    // A root parked again on the same open decision is not news: skip the repeat line.
    if kind == "work_tree_parked"
        && work_nodes::repeats_latest_park(pool, &root_title, node, &summary).await
    {
        return;
    }
    if let Err(error) =
        crate::feed::append(pool, node.project_id.as_deref(), kind, &summary, None, None).await
    {
        tracing::warn!(node = %node.id, %error, "could not write the work tree feed line");
    }
}

#[derive(Debug, Default, Deserialize)]
struct TreeQuery {
    view: Option<String>,
}

/// `GET /nodes/tree/{root_id}?view=brief|full`; `brief` when absent.
async fn get_tree(
    State(state): State<AppState>,
    Path(root_id): Path<String>,
    query: Result<Query<TreeQuery>, QueryRejection>,
) -> Result<Json<work_nodes::Tree>, Refusal> {
    let Query(query) = query.map_err(|r| refuse(StatusCode::BAD_REQUEST, r.body_text()))?;
    let view = match present(query.view).as_deref().map(str::trim) {
        None | Some("brief") => View::Brief,
        Some("full") => View::Full,
        Some(other) => {
            return Err(refuse(
                StatusCode::BAD_REQUEST,
                format!("view must be \"brief\" or \"full\", not {other:?}"),
            ));
        }
    };
    work_nodes::tree(&state.pool, &root_id, view)
        .await
        .map(Json)
        .map_err(refused)
}

#[derive(Debug, Default, Deserialize)]
struct ActiveQuery {
    session_id: Option<String>,
    chat_id: Option<String>,
}

/// `GET /nodes/active?session_id=…` or `?chat_id=…`: `{root_id}` of the running root bound to it,
/// or 404. The `SessionStart` hook fails open on that 404, so it is an answer, not an error.
async fn get_active(
    State(state): State<AppState>,
    query: Result<Query<ActiveQuery>, QueryRejection>,
) -> Result<Json<Value>, Refusal> {
    let Query(query) = query.map_err(|r| refuse(StatusCode::BAD_REQUEST, r.body_text()))?;
    let session_id = present(query.session_id);
    let chat_id = present(query.chat_id);
    match work_nodes::active(&state.pool, session_id.as_deref(), chat_id.as_deref()).await {
        Ok(Some(root_id)) => Ok(Json(json!({ "root_id": root_id }))),
        Ok(None) => Err(refuse(
            StatusCode::NOT_FOUND,
            "no running work tree is bound to that session or chat",
        )),
        Err(error) => Err(refused(error)),
    }
}

#[derive(Debug, Default, Deserialize)]
struct ScopeBody {
    session_id: Option<String>,
    cwd: Option<String>,
    tool_name: Option<String>,
    #[serde(default)]
    tool_input: Value,
    /// Who is calling, from the hook: subagent id and type, and whether markers were seen with no
    /// usable id. The role policy reads them.
    agent_id: Option<String>,
    agent_type: Option<String>,
    #[serde(default)]
    subagent: bool,
}

/// `POST /nodes/scope {session_id, cwd, tool_name, tool_input}`: whether the interactive session
/// may make this edit, `{allowed: true}` or `{allowed: false, reason}`. Asked by the hook before a
/// file-writing tool (an autonomous run is fenced by `node_scope::for_run`). Fail-open: a non-edit
/// tool, an unbound session, unreadable `owned_paths` and any storage error all answer allowed.
async fn post_scope(
    State(state): State<AppState>,
    body: Result<Json<ScopeBody>, JsonRejection>,
) -> Result<Json<Value>, Refusal> {
    let Json(body) = body.map_err(bad_body)?;
    let reason = scope_refusal(&state, body).await;
    Ok(Json(match reason {
        Some(reason) => json!({ "allowed": false, "reason": reason }),
        None => json!({ "allowed": true }),
    }))
}

/// The refusal for one interactive edit, or `None` to let it through.
async fn scope_refusal(state: &AppState, body: ScopeBody) -> Option<String> {
    let session_id = present(body.session_id)?;
    let root = present(body.cwd)?;
    let tool_name = body.tool_name?;
    tracing::debug!(agent_id = ?body.agent_id, agent_type = ?body.agent_type, "node scope: caller");
    let file = crate::node_scope::edited_path(&tool_name, &body.tool_input)?;
    let caller = role_policy::Caller {
        agent_id: body.agent_id.clone(),
        agent_type: body.agent_type.clone(),
        subagent: body.subagent,
    };
    let role = role_policy::resolve(&state.pool, &caller, None).await;
    if !role_policy::policy(role).node_fence {
        return None;
    }
    // A leaf and its orchestrator share the session id: the caller's own node (by agent id) goes
    // first, the session's newest running node is the fallback.
    let own_node = match caller
        .agent_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        Some(agent_id) => sqlx::query_as::<_, (String, Option<String>)>(
            "SELECT owned_paths, project_id FROM work_nodes \
             WHERE agent_id = ? AND status = 'running' ORDER BY created_at DESC, id DESC LIMIT 1",
        )
        .bind(agent_id)
        .fetch_optional(&state.pool)
        .await
        .ok()
        .flatten(),
        None => None,
    };
    let found: Option<(String, Option<String>)> = match own_node {
        Some(found) => Some(found),
        None => match sqlx::query_as(
            "SELECT owned_paths, project_id FROM work_nodes \
             WHERE session_id = ? AND status = 'running' ORDER BY created_at DESC, id DESC LIMIT 1",
        )
        .bind(&session_id)
        .fetch_optional(&state.pool)
        .await
        {
            Ok(found) => found,
            Err(error) => {
                tracing::warn!(%error, "node scope: could not read the session's node, not fencing");
                return None;
            }
        },
    };
    let (owned_json, project_id) = found?;
    let owned: Vec<String> = serde_json::from_str(&owned_json).ok()?;
    let limits = crate::node_scope::project_limits(&state.pool, project_id.as_deref()).await;
    match crate::node_scope::check(&owned, &limits.shared_files, &root, file) {
        crate::node_scope::ScopeVerdict::Allowed => None,
        crate::node_scope::ScopeVerdict::Outside { path } => {
            Some(crate::node_scope::refusal(&owned, &path))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use axum::http::Request;
    use tower::ServiceExt;

    async fn app_and_pool() -> (Router, sqlx::SqlitePool) {
        let (state, _) = crate::execution::runs::testkit::test_state_with_runner(
            None,
            crate::state::DEFAULT_RUN_TIMEOUT,
        )
        .await;
        let pool = state.pool.clone();
        (crate::http::build_router(state), pool)
    }

    async fn app() -> Router {
        app_and_pool().await.0
    }

    /// Every tree line in the feed, oldest first: `(kind, summary, project_id, run_id)`.
    async fn tree_lines(
        pool: &sqlx::SqlitePool,
    ) -> Vec<(String, String, Option<String>, Option<i64>)> {
        sqlx::query_as(
            "SELECT kind, summary, project_id, run_id FROM feed \
             WHERE kind LIKE 'work_tree_%' AND kind != 'work_tree_context_fit' ORDER BY id",
        )
        .fetch_all(pool)
        .await
        .unwrap()
    }

    async fn close_node(
        app: &Router,
        id: &str,
        status: &str,
        summary: &str,
    ) -> (StatusCode, Value) {
        call(
            app,
            "POST",
            &format!("/nodes/{id}/close"),
            Some(close_body(status, summary)),
        )
        .await
    }

    /// A close body with a valid handoff file and the three owner sentences.
    fn close_body(status: &str, summary: &str) -> Value {
        json!({
            "status": status, "summary": summary, "handoff_path": handoff_file(),
            "purpose": "Lets the owner read the tree.",
            "what_it_did": "Wrote the module.",
            "what_changes_for_you": "Nothing to do.",
        })
    }

    async fn call(
        app: &Router,
        method: &str,
        uri: &str,
        body: Option<Value>,
    ) -> (StatusCode, Value) {
        call_bearer(app, "test-token", method, uri, body).await
    }

    /// A run bound to `node` (made an orchestrator), and its run key.
    async fn orchestrator_run_key(pool: &sqlx::SqlitePool, node: &str) -> String {
        let run_id = sqlx::query(
            "INSERT INTO runs (prompt, status, mode, created_at)
             VALUES ('x', 'running', 'worktree', '2026-01-01T00:00:00Z')",
        )
        .execute(pool)
        .await
        .unwrap()
        .last_insert_rowid();
        let (bearer, secret) = crate::auth::mint_run_token(run_id);
        sqlx::query("UPDATE runs SET token = ? WHERE id = ?")
            .bind(&secret)
            .bind(run_id)
            .execute(pool)
            .await
            .unwrap();
        sqlx::query("UPDATE work_nodes SET run_id = ?, kind = 'orchestrator' WHERE id = ?")
            .bind(run_id.to_string())
            .bind(node)
            .execute(pool)
            .await
            .unwrap();
        bearer
    }

    async fn call_bearer(
        app: &Router,
        bearer: &str,
        method: &str,
        uri: &str,
        body: Option<Value>,
    ) -> (StatusCode, Value) {
        let mut request = Request::builder()
            .method(method)
            .uri(uri)
            .header("Authorization", format!("Bearer {bearer}"));
        let body = match body {
            Some(value) => {
                request = request.header("Content-Type", "application/json");
                Body::from(value.to_string())
            }
            None => Body::empty(),
        };
        let response = app
            .clone()
            .oneshot(request.body(body).unwrap())
            .await
            .unwrap();
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
        (status, value)
    }

    async fn open_root(app: &Router, session: &str) -> String {
        let (status, body) = call(
            app,
            "POST",
            "/nodes",
            Some(json!({
                "parent_id": null, "kind": "root", "title": "Root", "goal": "Ship the tree",
                "owned_paths": null, "budget_tokens": 200000, "task_id": null,
                "session_id": session, "chat_id": null,
            })),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["depth"], 0);
        body["id"].as_str().unwrap().to_owned()
    }

    async fn open_leaf(
        app: &Router,
        parent: &str,
        title: &str,
        owned: &[&str],
    ) -> (StatusCode, Value) {
        open_child(app, parent, title, "Do one part", owned).await
    }

    async fn open_child(
        app: &Router,
        parent: &str,
        title: &str,
        goal: &str,
        owned: &[&str],
    ) -> (StatusCode, Value) {
        call(
            app,
            "POST",
            "/nodes",
            Some(json!({
                "parent_id": parent, "kind": "leaf", "title": title, "goal": goal,
                "owned_paths": owned, "budget_tokens": null,
            })),
        )
        .await
    }

    fn handoff_file() -> String {
        let path = std::env::temp_dir().join(format!(
            "nucleos-node-handoff-{}.md",
            crate::auth::generate_uuid_v4()
        ));
        std::fs::write(&path, "# handoff\n").unwrap();
        path.to_string_lossy().into_owned()
    }

    fn child_body(parent: Option<&str>, title: &str, owned: &[&str]) -> Value {
        json!({
            "parent_id": parent, "kind": "leaf", "title": title, "goal": format!("Goal of {title}"),
            "owned_paths": owned, "budget_tokens": null,
        })
    }

    #[tokio::test]
    async fn an_orchestrator_run_cannot_open_a_child_of_another_node() {
        let (app, pool) = app_and_pool().await;
        let root = open_root(&app, "s-fence").await;
        let (_, mine) = open_leaf(&app, &root, "Mine", &["core/src/a/**"]).await;
        let (_, sibling) = open_leaf(&app, &root, "Sibling", &["core/src/b/**"]).await;
        let mine = mine["id"].as_str().unwrap().to_owned();
        let sibling = sibling["id"].as_str().unwrap().to_owned();
        let key = orchestrator_run_key(&pool, &mine).await;

        for (label, parent) in [
            ("a sibling", Some(sibling.as_str())),
            ("the root, an ancestor", Some(root.as_str())),
            ("no parent at all", None),
        ] {
            let (status, body) = call_bearer(
                &app,
                &key,
                "POST",
                "/nodes",
                Some(child_body(parent, "Intruder", &["core/src/a/x/**"])),
            )
            .await;
            assert_eq!(status, StatusCode::FORBIDDEN, "{label}: {body}");
            assert_eq!(body["error"], "a node opens only its own children");
        }
    }

    #[tokio::test]
    async fn an_orchestrator_run_opens_a_child_under_its_own_node() {
        let (app, pool) = app_and_pool().await;
        let root = open_root(&app, "s-own").await;
        let (_, mine) = open_leaf(&app, &root, "Mine", &["core/src/a/**"]).await;
        let mine = mine["id"].as_str().unwrap().to_owned();
        let key = orchestrator_run_key(&pool, &mine).await;

        let (status, child) = call_bearer(
            &app,
            &key,
            "POST",
            "/nodes",
            Some(child_body(Some(&mine), "Part", &["core/src/a/x/**"])),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{child}");
        assert_eq!(child["depth"], 2);
        assert_eq!(child["root_id"], root.as_str());

        let (status, body) = call_bearer(
            &app,
            &key,
            "POST",
            "/nodes",
            Some(child_body(Some(&mine), "Escape", &["core/src/b/**"])),
        )
        .await;
        assert_ne!(status, StatusCode::OK, "containment still applies: {body}");
        assert_ne!(status, StatusCode::FORBIDDEN, "{body}");
    }

    #[tokio::test]
    async fn an_orchestrator_run_cannot_open_a_child_past_max_depth() {
        let (app, pool) = app_and_pool().await;
        let root = open_root(&app, "s-depth").await;
        let (_, mine) = open_leaf(&app, &root, "Mine", &["core/src/a/**"]).await;
        let mine = mine["id"].as_str().unwrap().to_owned();
        // The limit is the project's: `speed.yaml` under the root the roster row points at.
        let project = tempfile::tempdir().unwrap();
        let workflow = project.path().join(".nucleos/workflow");
        std::fs::create_dir_all(&workflow).unwrap();
        std::fs::write(workflow.join("speed.yaml"), "nodes:\n  max_depth: 1\n").unwrap();
        sqlx::query(
            "INSERT INTO autopilot_state (project_id, mode, project_root) \
             VALUES ('p-depth', 'active', ?)",
        )
        .bind(project.path().to_string_lossy().into_owned())
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query("UPDATE work_nodes SET project_id = 'p-depth' WHERE id = ?")
            .bind(&mine)
            .execute(&pool)
            .await
            .unwrap();
        let key = orchestrator_run_key(&pool, &mine).await;
        let nodes_before: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM work_nodes")
            .fetch_one(&pool)
            .await
            .unwrap();

        // Mine is at depth 1, the limit: its child would be at depth 2.
        let (status, body) = call_bearer(
            &app,
            &key,
            "POST",
            "/nodes",
            Some(child_body(Some(&mine), "Part", &["core/src/a/x/**"])),
        )
        .await;

        assert_eq!(status, StatusCode::CONFLICT, "{body}");
        let message = body["error"].as_str().unwrap_or_default();
        assert!(message.contains("depth 2 exceeds the limit of 1"), "{body}");
        let nodes_after: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM work_nodes")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(nodes_after, nodes_before, "a refused child opens no node");
    }

    /// A node opened with a `session_id` also records it as `launching_session_id`; a missing or
    /// malformed one records none.
    #[tokio::test]
    async fn node_open_records_the_launching_session() {
        let (app, pool) = app_and_pool().await;
        let root = open_root(&app, "s-launch").await;
        let (_, anonymous) = call(
            &app,
            "POST",
            "/nodes",
            Some(json!({
                "parent_id": root, "kind": "leaf", "title": "L", "goal": "Do one part",
                "owned_paths": ["a.txt"], "budget_tokens": null,
            })),
        )
        .await;
        let (_, odd) = call(
            &app,
            "POST",
            "/nodes",
            Some(json!({
                "kind": "root", "title": "Odd", "goal": "g", "session_id": "bad session!",
            })),
        )
        .await;

        let stored = |id: String| {
            let pool = pool.clone();
            async move {
                sqlx::query_scalar::<_, Option<String>>(
                    "SELECT launching_session_id FROM work_nodes WHERE id = ?",
                )
                .bind(id)
                .fetch_one(&pool)
                .await
                .unwrap()
            }
        };
        assert_eq!(stored(root).await.as_deref(), Some("s-launch"));
        assert_eq!(
            stored(anonymous["id"].as_str().unwrap().to_owned()).await,
            None
        );
        assert_eq!(stored(odd["id"].as_str().unwrap().to_owned()).await, None);
    }

    #[tokio::test]
    async fn a_tree_opens_is_found_by_its_session_and_closes() {
        let app = app().await;
        let root = open_root(&app, "s-happy").await;

        let (status, body) = call(&app, "GET", "/nodes/active?session_id=s-happy", None).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["root_id"], root.as_str());

        let (status, leaf) = open_leaf(&app, &root, "Leaf", &["core/src/a/**"]).await;
        assert_eq!(status, StatusCode::OK, "{leaf}");
        assert_eq!(leaf["root_id"], root.as_str());
        assert_eq!(leaf["depth"], 1);
        let leaf_id = leaf["id"].as_str().unwrap().to_owned();

        let (status, node) = call(
            &app,
            "PATCH",
            &format!("/nodes/{leaf_id}"),
            Some(json!({ "status": null, "decision": "split by module", "context_peak": 1000 })),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{node}");
        assert_eq!(node["status"], "running");
        assert_eq!(node["decisions"], json!(["split by module"]));

        let (status, closed) = call(
            &app,
            "POST",
            &format!("/nodes/{leaf_id}/close"),
            Some(close_body("done", "Done.")),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{closed}");
        assert_eq!(closed["status"], "done");

        let (status, tree) =
            call(&app, "GET", &format!("/nodes/tree/{root}?view=brief"), None).await;
        assert_eq!(status, StatusCode::OK, "{tree}");
        assert_eq!(tree["root_id"], root.as_str());
        assert_eq!(tree["goal"], "Ship the tree");
        let nodes = tree["nodes"].as_array().unwrap();
        assert_eq!(nodes.len(), 2);
        assert_eq!(nodes[1]["status"], "done");
        assert_eq!(nodes[1]["summary"], "Done.");
        assert!(!tree["text"].as_str().unwrap().is_empty());

        let (status, _) = call(&app, "GET", &format!("/nodes/tree/{root}?view=full"), None).await;
        assert_eq!(status, StatusCode::OK);
        let (status, _) = call(&app, "GET", &format!("/nodes/tree/{root}?view=wide"), None).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn a_seventh_open_child_is_a_conflict() {
        let app = app().await;
        let root = open_root(&app, "s-width").await;
        for n in 0..6 {
            let (status, body) =
                open_leaf(&app, &root, &format!("Leaf {n}"), &[&format!("part{n}/**")]).await;
            assert_eq!(status, StatusCode::OK, "{body}");
        }
        let (status, body) = open_leaf(&app, &root, "Leaf 6", &["part6/**"]).await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");
        assert!(body["error"].is_string());
    }

    #[tokio::test]
    async fn overlapping_paths_of_running_siblings_are_a_conflict() {
        let app = app().await;
        let root = open_root(&app, "s-overlap").await;
        let (status, body) = open_leaf(&app, &root, "Wide", &["core/**"]).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let (status, body) = open_leaf(&app, &root, "Narrow", &["core/src/x.rs"]).await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");
        assert!(body["error"].as_str().unwrap().contains("overlaps"));
    }

    #[tokio::test]
    async fn open_refused_for_same_scope_child() {
        let app = app().await;
        let root = open_root(&app, "s-same-scope").await;
        let (status, parent) =
            open_child(&app, &root, "Parent", "Split the core module", &["core/**"]).await;
        assert_eq!(status, StatusCode::OK, "{parent}");
        let parent_id = parent["id"].as_str().unwrap();
        let (status, first) = open_leaf(&app, parent_id, "First", &["core/a/**"]).await;
        assert_eq!(status, StatusCode::OK, "{first}");

        let (status, body) = open_child(
            &app,
            parent_id,
            "Unsplit",
            "Work on all of core",
            &["core/**"],
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");
        assert!(
            body["error"].as_str().unwrap().contains("same scope"),
            "{body}"
        );
    }

    #[tokio::test]
    async fn open_refused_when_tree_budget_exhausted() {
        let (app, pool) = app_and_pool().await;
        let root = open_root(&app, "s-budget-exhausted").await;
        let run_id = sqlx::query(
            "INSERT INTO runs (prompt, status, cost_usd, created_at, completed_at) \
             VALUES ('p', 'completed', 1.0, ?, ?)",
        )
        .bind("2026-10-30T10:00:00+00:00")
        .bind("2026-10-30T10:00:00+00:00")
        .execute(&pool)
        .await
        .unwrap()
        .last_insert_rowid();
        sqlx::query("UPDATE work_nodes SET run_id = ? WHERE id = ?")
            .bind(run_id.to_string())
            .bind(&root)
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query(
            "INSERT INTO tree_budgets (tree_id, limit_usd, soft_pct, created_at, updated_at) \
             VALUES (?, 0.0, 80.0, ?, ?)",
        )
        .bind(&root)
        .bind("2026-10-30T10:00:00+00:00")
        .bind("2026-10-30T10:00:00+00:00")
        .execute(&pool)
        .await
        .unwrap();

        let (status, body) = open_leaf(&app, &root, "Blocked", &["core/**"]).await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");
        assert!(body["error"].as_str().unwrap().contains("budget"), "{body}");
    }

    #[tokio::test]
    async fn open_unaffected_for_tree_without_budget() {
        let app = app().await;
        let root = open_root(&app, "s-no-budget").await;

        let (status, body) = open_leaf(&app, &root, "Allowed", &["core/**"]).await;
        assert_eq!(status, StatusCode::OK, "{body}");
    }

    #[tokio::test]
    async fn open_refused_for_repeated_goal_of_an_ancestor() {
        let app = app().await;
        let root = open_root(&app, "s-repeated-goal").await;
        let (status, parent) =
            open_child(&app, &root, "Parent", "Split the core module", &["core/**"]).await;
        assert_eq!(status, StatusCode::OK, "{parent}");
        let parent_id = parent["id"].as_str().unwrap();

        let (status, body) =
            open_child(&app, parent_id, "Repeated", "ship the tree", &["core/a/**"]).await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");
        assert!(
            body["error"].as_str().unwrap().contains("repeated goal"),
            "{body}"
        );
    }

    #[tokio::test]
    async fn a_summary_over_the_limit_is_unprocessable() {
        let app = app().await;
        let root = open_root(&app, "s-summary").await;
        let (status, body) = call(
            &app,
            "POST",
            &format!("/nodes/{root}/close"),
            Some(close_body("done", &"x".repeat(1501))),
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
        assert!(body["error"].is_string());
    }

    #[tokio::test]
    async fn a_close_without_the_owner_sentences_is_unprocessable_in_every_status() {
        let app = app().await;
        for status_word in ["done", "failed", "blocked", "handoff"] {
            let root = open_root(&app, &format!("s-owner-{status_word}")).await;
            let (status, body) = call(
                &app,
                "POST",
                &format!("/nodes/{root}/close"),
                Some(json!({
                    "status": status_word, "summary": "x", "handoff_path": handoff_file(),
                    "what_it_did": "   ",
                })),
            )
            .await;
            assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
            let error = body["error"].as_str().unwrap();
            for name in ["purpose", "what_it_did", "what_changes_for_you"] {
                assert!(error.contains(name), "{error}");
            }
            let (_, node) =
                call(&app, "GET", &format!("/nodes/tree/{root}?view=brief"), None).await;
            assert_eq!(node["nodes"][0]["status"], "running", "{node}");
        }
    }

    #[tokio::test]
    async fn an_owner_sentence_over_300_characters_is_refused_and_named() {
        let app = app().await;
        let root = open_root(&app, "s-owner-long").await;
        let mut body = close_body("done", "x");
        body["what_changes_for_you"] = json!("y".repeat(301));
        let (status, refused) =
            call(&app, "POST", &format!("/nodes/{root}/close"), Some(body)).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{refused}");
        let error = refused["error"].as_str().unwrap();
        assert!(
            error.contains("what_changes_for_you is 301 characters"),
            "{error}"
        );
        assert!(error.contains("300"), "{error}");
    }

    #[tokio::test]
    async fn a_close_with_the_owner_sentences_stores_them_on_the_node() {
        let (app, pool) = app_and_pool().await;
        let root = open_root(&app, "s-owner-ok").await;
        let (status, body) = close_node(&app, &root, "done", "Finished.").await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let row: (Option<String>, Option<String>, Option<String>) = sqlx::query_as(
            "SELECT purpose, what_it_did, what_changes_for_you FROM work_nodes WHERE id = ?",
        )
        .bind(&root)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(row.0.as_deref(), Some("Lets the owner read the tree."));
        assert_eq!(row.1.as_deref(), Some("Wrote the module."));
        assert_eq!(row.2.as_deref(), Some("Nothing to do."));
    }

    #[tokio::test]
    async fn a_patch_with_a_bad_log_is_unprocessable_and_changes_nothing() {
        let app = app().await;
        let root = open_root(&app, "s-bad-log").await;
        for log in [
            json!({ "kind": "grito", "text": "x" }),
            json!({ "kind": "nota", "text": "z".repeat(301) }),
        ] {
            let (status, body) = call(
                &app,
                "PATCH",
                &format!("/nodes/{root}"),
                Some(json!({ "decision": "must not land", "log": log })),
            )
            .await;
            assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
            assert!(body["error"].is_string());
        }
        let (_, tree) = call(&app, "GET", &format!("/nodes/tree/{root}?view=brief"), None).await;
        assert!(!tree.to_string().contains("must not land"), "{tree}");
    }

    #[tokio::test]
    async fn no_running_root_for_a_session_is_not_found() {
        let app = app().await;
        let (status, body) = call(&app, "GET", "/nodes/active?session_id=nobody", None).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert!(body["error"].is_string());
        let (status, _) = call(&app, "GET", "/nodes/active", None).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        let (status, _) = call(&app, "GET", "/nodes/tree/missing", None).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn closing_a_root_done_writes_one_finished_line() {
        let (app, pool) = app_and_pool().await;
        let root = open_root(&app, "s-feed-done").await;

        let (status, body) = close_node(&app, &root, "done", "Everything merged.").await;
        assert_eq!(status, StatusCode::OK, "{body}");

        let lines = tree_lines(&pool).await;
        assert_eq!(lines.len(), 1, "{lines:?}");
        let (kind, summary, _project, run_id) = &lines[0];
        assert_eq!(kind, "work_tree_finished");
        assert_eq!(summary, "Root: done — Everything merged.");
        assert_eq!(*run_id, None);
    }

    #[tokio::test]
    async fn closing_a_leaf_blocked_writes_a_parked_line_with_its_decisions() {
        let (app, pool) = app_and_pool().await;
        let root = open_root(&app, "s-feed-parked").await;
        let (status, leaf) = open_leaf(&app, &root, "Leaf", &["core/src/a/**"]).await;
        assert_eq!(status, StatusCode::OK, "{leaf}");
        let leaf_id = leaf["id"].as_str().unwrap().to_owned();
        let (status, node) = call(
            &app,
            "PATCH",
            &format!("/nodes/{leaf_id}"),
            Some(json!({ "status": null, "decision": "pick A or B", "context_peak": null })),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{node}");

        let (status, body) = close_node(&app, &leaf_id, "blocked", "Needs a call.").await;
        assert_eq!(status, StatusCode::OK, "{body}");

        let lines = tree_lines(&pool).await;
        assert_eq!(lines.len(), 1, "{lines:?}");
        assert_eq!(lines[0].0, "work_tree_parked");
        // The title is the root's, not the leaf's.
        assert_eq!(
            lines[0].1,
            "Root: blocked — Needs a call. — precisa de: pick A or B"
        );
    }

    #[tokio::test]
    async fn closing_a_leaf_done_writes_nothing() {
        let (app, pool) = app_and_pool().await;
        let root = open_root(&app, "s-feed-leaf").await;
        let (status, leaf) = open_leaf(&app, &root, "Leaf", &["core/src/a/**"]).await;
        assert_eq!(status, StatusCode::OK, "{leaf}");
        let leaf_id = leaf["id"].as_str().unwrap().to_owned();

        let (status, body) = close_node(&app, &leaf_id, "done", "Done.").await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert!(tree_lines(&pool).await.is_empty());
    }

    #[tokio::test]
    async fn closing_a_root_handoff_writes_nothing() {
        let (app, pool) = app_and_pool().await;
        let root = open_root(&app, "s-feed-handoff").await;

        let (status, body) = close_node(&app, &root, "handoff", "Context is full.").await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert!(tree_lines(&pool).await.is_empty());
    }

    #[tokio::test]
    async fn a_refused_close_writes_nothing() {
        let (app, pool) = app_and_pool().await;
        let root = open_root(&app, "s-feed-refused").await;

        let (status, _) = close_node(&app, &root, "done", &"x".repeat(1501)).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
        assert!(tree_lines(&pool).await.is_empty());
    }

    #[tokio::test]
    async fn patch_with_widen_paths_answers_409_with_the_sibling_in_the_body() {
        let app = app().await;
        let root = open_root(&app, "s-widen").await;
        let (status, a) = open_leaf(&app, &root, "Sibling A", &["core/src/a/**"]).await;
        assert_eq!(status, StatusCode::OK, "{a}");
        let a_id = a["id"].as_str().unwrap().to_owned();
        let (status, b) = open_leaf(&app, &root, "Leaf B", &["core/src/b/**"]).await;
        assert_eq!(status, StatusCode::OK, "{b}");
        let b_id = b["id"].as_str().unwrap().to_owned();

        let (status, body) = call(
            &app,
            "PATCH",
            &format!("/nodes/{b_id}"),
            Some(json!({ "status": "blocked", "widen_paths": ["core/src/a/x.rs"] })),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");
        let error = body["error"].as_str().unwrap();
        assert!(error.contains("Sibling A"), "{error}");
        assert!(error.contains(&a_id), "{error}");
        assert!(error.contains("mcp__nucleos__task_report"), "{error}");

        let (status, tree) =
            call(&app, "GET", &format!("/nodes/tree/{root}?view=full"), None).await;
        assert_eq!(status, StatusCode::OK, "{tree}");
        let stored = tree["nodes"]
            .as_array()
            .unwrap()
            .iter()
            .find(|node| node["id"] == b_id.as_str())
            .unwrap();
        assert_eq!(stored["status"], "running");
        assert_eq!(stored["owned_paths"], json!(["core/src/b/**"]));

        let (status, node) = call(
            &app,
            "PATCH",
            &format!("/nodes/{b_id}"),
            Some(json!({ "widen_paths": ["core/src/c/y.rs"] })),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{node}");
        assert_eq!(
            node["owned_paths"],
            json!(["core/src/b/**", "core/src/c/y.rs"])
        );
        assert_eq!(
            node["decisions"],
            json!(["widened owned_paths: +core/src/c/y.rs"])
        );
    }

    #[tokio::test]
    async fn widen_paths_on_a_tree_job_node_carries_a_notice_that_the_fence_is_unchanged() {
        let (app, pool) = app_and_pool().await;
        let root = open_root(&app, "s-widen-notice").await;
        let (status, leaf) = open_leaf(&app, &root, "Leaf", &["core/src/a/**"]).await;
        assert_eq!(status, StatusCode::OK, "{leaf}");
        let leaf_id = leaf["id"].as_str().unwrap().to_owned();
        sqlx::query("UPDATE work_nodes SET tree_job_id = 'job-x' WHERE id = ?")
            .bind(&leaf_id)
            .execute(&pool)
            .await
            .unwrap();

        let (status, node) = call(
            &app,
            "PATCH",
            &format!("/nodes/{leaf_id}"),
            Some(json!({ "widen_paths": ["core/src/c/y.rs"] })),
        )
        .await;

        assert_eq!(status, StatusCode::OK, "{node}");
        let notice = node["notice"].as_str().expect("a notice on a tree node");
        assert!(notice.contains("owned_paths"), "{notice}");
        assert!(notice.contains("decision"), "{notice}");

        // Without widen_paths there is nothing to warn about.
        let (_, plain) = call(
            &app,
            "PATCH",
            &format!("/nodes/{leaf_id}"),
            Some(json!({ "decision": "note" })),
        )
        .await;
        assert!(plain.get("notice").is_none(), "{plain}");
    }

    #[tokio::test]
    async fn widen_paths_on_a_node_outside_a_tree_job_has_no_notice() {
        let app = app().await;
        let root = open_root(&app, "s-widen-no-notice").await;
        let (_, leaf) = open_leaf(&app, &root, "Leaf", &["core/src/a/**"]).await;
        let leaf_id = leaf["id"].as_str().unwrap().to_owned();

        let (status, node) = call(
            &app,
            "PATCH",
            &format!("/nodes/{leaf_id}"),
            Some(json!({ "widen_paths": ["core/src/c/y.rs"] })),
        )
        .await;

        assert_eq!(status, StatusCode::OK, "{node}");
        assert!(node.get("notice").is_none(), "{node}");
    }

    /// Opens a root and one leaf owning `core/src/a/**`, and binds the leaf, running, to `session`.
    async fn session_bound_leaf(session: &str) -> (Router, sqlx::SqlitePool) {
        let (app, pool) = app_and_pool().await;
        let root = open_root(&app, &format!("{session}-root")).await;
        let (status, leaf) = open_leaf(&app, &root, "Leaf", &["core/src/a/**"]).await;
        assert_eq!(status, StatusCode::OK, "{leaf}");
        sqlx::query("UPDATE work_nodes SET session_id = ?, status = 'running' WHERE id = ?")
            .bind(session)
            .bind(leaf["id"].as_str().unwrap())
            .execute(&pool)
            .await
            .unwrap();
        (app, pool)
    }

    async fn scope(app: &Router, session: &str, tool: &str, file: &str) -> Value {
        let (status, body) = call(
            app,
            "POST",
            "/nodes/scope",
            Some(json!({
                "session_id": session,
                "cwd": "/work/repo",
                "tool_name": tool,
                "tool_input": { "file_path": file },
            })),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        body
    }

    #[tokio::test]
    async fn a_session_bound_to_a_running_node_is_fenced_and_one_without_a_node_is_allowed() {
        let (app, _pool) = session_bound_leaf("s-fenced").await;

        let outside = scope(&app, "s-fenced", "Edit", "/work/repo/shell/x.ts").await;
        assert_eq!(outside["allowed"], false, "{outside}");
        let reason = outside["reason"].as_str().unwrap();
        assert!(reason.contains("shell/x.ts"), "{reason}");
        assert!(reason.contains("core/src/a/**"), "{reason}");

        for tool in ["Write", "MultiEdit"] {
            let body = scope(&app, "s-fenced", tool, "shell/x.ts").await;
            assert_eq!(body["allowed"], false, "{tool}: {body}");
        }

        let inside = scope(&app, "s-fenced", "Edit", "/work/repo/core/src/a/b.rs").await;
        assert_eq!(inside, json!({ "allowed": true }));

        // A tool that writes no file is never fenced.
        let read = scope(&app, "s-fenced", "Read", "/work/repo/shell/x.ts").await;
        assert_eq!(read, json!({ "allowed": true }));

        // A session no running node is bound to, and one with no id at all, are left alone.
        let nobody = scope(&app, "s-nobody", "Edit", "/work/repo/shell/x.ts").await;
        assert_eq!(nobody, json!({ "allowed": true }));
        let blank = scope(&app, "", "Edit", "/work/repo/shell/x.ts").await;
        assert_eq!(blank, json!({ "allowed": true }));
    }

    #[tokio::test]
    async fn the_scope_route_takes_the_caller_identity_and_decides_the_same() {
        let (app, _pool) = session_bound_leaf("s-agent").await;
        for (file, allowed) in [
            ("/work/repo/shell/x.ts", false),
            ("/work/repo/core/src/a/b.rs", true),
        ] {
            let (status, body) = call(
                &app,
                "POST",
                "/nodes/scope",
                Some(json!({
                    "session_id": "s-agent",
                    "cwd": "/work/repo",
                    "tool_name": "Edit",
                    "tool_input": { "file_path": file },
                    "agent_id": "a1b2c3",
                    "agent_type": "wf-leaf",
                })),
            )
            .await;
            assert_eq!(status, StatusCode::OK, "{body}");
            assert_eq!(body["allowed"], allowed, "{file}: {body}");
        }
    }

    #[tokio::test]
    async fn node_open_records_the_agent_id_and_leaves_it_null_without_one() {
        let (app, pool) = app_and_pool().await;
        let root = open_root(&app, "s-agent-open").await;
        let (status, with) = call(
            &app,
            "POST",
            "/nodes",
            Some(json!({
                "parent_id": root, "kind": "leaf", "title": "With", "goal": "Do a part",
                "owned_paths": ["core/src/a/**"], "agent_id": "a1b2c3",
            })),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{with}");
        let (status, without) = open_leaf(&app, &root, "Without", &["core/src/b/**"]).await;
        assert_eq!(status, StatusCode::OK, "{without}");
        for (opened, want) in [(&with, Some("a1b2c3")), (&without, None)] {
            let stored: Option<String> =
                sqlx::query_scalar("SELECT agent_id FROM work_nodes WHERE id = ?")
                    .bind(opened["id"].as_str().unwrap())
                    .fetch_one(&pool)
                    .await
                    .unwrap();
            assert_eq!(stored.as_deref(), want);
        }
        let root_agent: Option<String> =
            sqlx::query_scalar("SELECT agent_id FROM work_nodes WHERE id = ?")
                .bind(&root)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(root_agent, None);
    }

    #[tokio::test]
    async fn node_open_stores_pointers_and_node_tree_returns_them_or_an_empty_list() {
        let app = app().await;
        let root = open_root(&app, "s-pointers").await;
        let (status, with) = call(
            &app,
            "POST",
            "/nodes",
            Some(json!({
                "parent_id": root, "kind": "leaf", "title": "With", "goal": "Do a part",
                "owned_paths": ["core/src/a/**"], "pointers": ["core/src/a/x.rs", "docs/a.md"],
            })),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{with}");
        let (status, without) = open_leaf(&app, &root, "Without", &["core/src/b/**"]).await;
        assert_eq!(status, StatusCode::OK, "{without}");

        let (status, tree) =
            call(&app, "GET", &format!("/nodes/tree/{root}?view=full"), None).await;
        assert_eq!(status, StatusCode::OK, "{tree}");
        let pointers_of = |opened: &Value| {
            tree["nodes"]
                .as_array()
                .unwrap()
                .iter()
                .find(|node| node["id"] == opened["id"])
                .unwrap()["pointers"]
                .clone()
        };
        assert_eq!(pointers_of(&with), json!(["core/src/a/x.rs", "docs/a.md"]));
        assert_eq!(pointers_of(&without), json!([]));
    }

    #[tokio::test]
    async fn node_open_hands_the_live_learned_pointers_back_to_the_planner() {
        let (app, pool) = app_and_pool().await;
        // Three closed nodes on these paths, each of which went looking for the same file and never
        // opened the same pointer.
        for node in ["past-1", "past-2", "past-3"] {
            sqlx::query(
                "INSERT INTO work_nodes (id, root_id, depth, kind, title, goal, status, \
                 owned_paths, created_at, updated_at) VALUES (?, ?, 0, 'leaf', 't', 'g', 'done', \
                 '[\"core/src/a/**\"]', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')",
            )
            .bind(node)
            .bind(node)
            .execute(&pool)
            .await
            .unwrap();
            sqlx::query(
                "INSERT INTO node_context_fit (node_id, tree_id, layer, verdicts, evidence, \
                 given, used, rules_version, computed_at) \
                 VALUES (?, 't', 'core', '[]', '[]', '{}', ?, 2, ?)",
            )
            .bind(node)
            .bind(
                json!({
                    "outside_paths": ["core/src/found.rs"],
                    "pointers_unread_paths": ["docs/stale.md"],
                })
                .to_string(),
            )
            .bind(chrono::Utc::now().to_rfc3339())
            .execute(&pool)
            .await
            .unwrap();
        }
        sqlx::query(
            "INSERT INTO devtime_action_state (action, rule_id, mode, since, changed_by) \
             VALUES ('context_fit', 'pointers', 'live', 'now', 'owner')",
        )
        .execute(&pool)
        .await
        .unwrap();
        let root = open_root(&app, "s-learned").await;

        let (status, opened) = call(
            &app,
            "POST",
            "/nodes",
            Some(json!({
                "parent_id": root, "kind": "leaf", "title": "Next", "goal": "Do a part",
                "owned_paths": ["core/src/a/**"], "pointers": ["docs/stale.md", "docs/a.md"],
            })),
        )
        .await;

        assert_eq!(status, StatusCode::OK, "{opened}");
        assert_eq!(
            opened["pointers"],
            json!(["docs/a.md", "core/src/found.rs"])
        );
        assert_eq!(
            opened["pointer_suggestions"],
            json!([
                {"change": "add", "path": "core/src/found.rs", "nodes": 3},
                {"change": "remove", "path": "docs/stale.md", "nodes": 3},
            ])
        );
        let node = work_nodes::get(&pool, opened["id"].as_str().unwrap())
            .await
            .unwrap();
        assert_eq!(node.pointers, vec!["docs/a.md", "core/src/found.rs"]);
        assert_eq!(node.owned_paths, vec!["core/src/a/**"]);
    }

    #[tokio::test]
    async fn the_scope_route_fences_a_leaf_by_its_own_node_not_its_orchestrators() {
        let (app, pool) = session_bound_leaf("s-shared-session").await;
        // An orchestrator running in the same session, newer than the leaf.
        sqlx::query(
            "INSERT INTO work_nodes (id, root_id, depth, kind, title, goal, status, owned_paths, \
             session_id, agent_id, created_at, updated_at) \
             SELECT 'orch-later', root_id, 1, 'orchestrator', 'O', 'g', 'running', \
             '[\"core/src/**\"]', 's-shared-session', 'a-orch', '2999-01-01T00:00:00Z', \
             '2999-01-01T00:00:00Z' FROM work_nodes WHERE session_id = 's-shared-session'",
        )
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query("UPDATE work_nodes SET agent_id = 'a-leaf' WHERE kind = 'leaf'")
            .execute(&pool)
            .await
            .unwrap();
        let edit = |agent: Option<&'static str>| {
            let app = app.clone();
            async move {
                let mut body = json!({
                    "session_id": "s-shared-session", "cwd": "/work/repo", "tool_name": "Edit",
                    "tool_input": { "file_path": "/work/repo/core/src/b/c.rs" },
                });
                if let Some(agent) = agent {
                    body["agent_id"] = json!(agent);
                }
                call(&app, "POST", "/nodes/scope", Some(body)).await.1["allowed"].clone()
            }
        };
        // The leaf owns core/src/a/** only; the session's newest node would have let this through.
        assert_eq!(edit(Some("a-leaf")).await, json!(false));
        assert_eq!(edit(Some("a-orch")).await, json!(true));
        // No agent id: the session's newest running node.
        assert_eq!(edit(None).await, json!(true));
    }

    #[tokio::test]
    async fn a_subagent_without_an_agent_id_is_still_fenced_by_the_session_node() {
        let (app, _pool) = session_bound_leaf("s-markers").await;
        let (status, body) = call(
            &app,
            "POST",
            "/nodes/scope",
            Some(json!({
                "session_id": "s-markers", "cwd": "/work/repo", "tool_name": "Edit",
                "tool_input": { "file_path": "/work/repo/shell/x.ts" }, "subagent": true,
            })),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["allowed"], false, "{body}");
    }

    #[tokio::test]
    async fn the_scope_route_allows_shared_files() {
        let (app, _pool) = session_bound_leaf("s-shared").await;
        for file in [
            "/work/repo/core/AGENTS.md",
            "/work/repo/core/hooks/ask_daemon.py",
            "/work/repo/core/migrations/0300_new.sql",
        ] {
            let body = scope(&app, "s-shared", "Edit", file).await;
            assert_eq!(body, json!({ "allowed": true }), "{file}");
        }
        let outside = scope(&app, "s-shared", "Edit", "/work/repo/core/src/b/c.rs").await;
        assert_eq!(outside["allowed"], false, "{outside}");
    }
}
