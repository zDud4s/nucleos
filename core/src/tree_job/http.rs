//! Tree job routes (`/trees*`): the local RPC through which nodes record their state.
//!
//! Every refusal is `{error}`, and a field sent as `null` reads as an absent one, the conventions
//! of `http/nodes.rs`. A transition is idempotent per node, transition and key. A manifest is
//! written whole, so every handler that changes one holds a lock on its job.
//!
//! **Who reaches them.** No route here is in any `auth.rs` table, so, as for `/nodes*`, only the
//! control token and an Admin API key get in.

use std::collections::{BTreeMap, HashMap};
use std::path::Path as FsPath;
use std::sync::{Arc, Mutex as StdMutex, OnceLock};
use std::time::Duration;

use axum::Json;
use axum::Router;
use axum::extract::rejection::JsonRejection;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::routing::{get, post};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::execution::admission::{AdmissionBook, default_capacity, installed};
use crate::execution::runs::CreateRunError;
use crate::state::AppState;
use crate::tree_job::budget::global_leaf_gate;
use crate::tree_job::docs_paths::is_allowed_docs_path;
use crate::tree_job::engine::apply_transition;
use crate::tree_job::model::{BRANCH_STATES, Branch, JOB_TERMINAL_STATE, Manifest};
use crate::tree_job::node_run::{self, NodeRunError};
use crate::tree_job::store::{self, StoreError, TreeJob, launch_recovering};
use crate::work_nodes::{self, NodeError, NodeLimits, OpenArgs};

pub(super) const DOCS_LAYER: &str = "docs";
/// The feed kind of the line that says a new job's root run did not start.
const ROOT_START_FAILED_KIND: &str = "work_tree_root_start_failed";
const BYTES_PER_GB: f64 = 1_073_741_824.0;

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/trees", post(post_tree))
        .route(
            "/trees/{id}",
            get(get_tree).patch(super::update::patch_tree),
        )
        .route("/trees/{id}/abandon", post(post_abandon))
        .route("/trees/{id}/branches", post(post_branch))
        .route("/trees/{id}/nodes/{node}/transition", post(post_transition))
        .merge(super::branch_start::routes())
        .merge(super::pending_rebase::routes())
        .merge(super::merge_base::routes())
        .merge(super::queue_order::routes())
        .merge(super::kept::routes())
}

pub(super) type Refusal = (StatusCode, Json<Value>);

pub(super) fn refuse(status: StatusCode, message: impl Into<String>) -> Refusal {
    (status, Json(json!({ "error": message.into() })))
}

pub(super) fn bad_body(rejection: JsonRejection) -> Refusal {
    refuse(StatusCode::BAD_REQUEST, rejection.body_text())
}

fn required(field: &str, value: Option<String>) -> Result<String, Refusal> {
    value
        .filter(|text| !text.trim().is_empty())
        .ok_or_else(|| refuse(StatusCode::BAD_REQUEST, format!("{field} is required")))
}

pub(super) fn db_refusal(error: sqlx::Error) -> Refusal {
    tracing::warn!(%error, "tree job storage failed");
    refuse(
        StatusCode::INTERNAL_SERVER_ERROR,
        format!("database error: {error}"),
    )
}

pub(super) fn store_refusal(error: StoreError) -> Refusal {
    let status = match &error {
        StoreError::NotFound(_) => StatusCode::NOT_FOUND,
        _ => {
            tracing::warn!(%error, "tree job storage failed");
            StatusCode::INTERNAL_SERVER_ERROR
        }
    };
    refuse(status, error.to_string())
}

fn node_refusal(error: NodeError) -> Refusal {
    refuse(error.status_code(), error.to_string())
}

fn run_refusal(error: NodeRunError) -> Refusal {
    let status = match &error {
        NodeRunError::NodeNotFound(_) => StatusCode::NOT_FOUND,
        NodeRunError::Unresolved { .. } => StatusCode::CONFLICT,
        NodeRunError::Create(CreateRunError::Invalid(_)) => StatusCode::UNPROCESSABLE_ENTITY,
        NodeRunError::Create(
            CreateRunError::Busy
            | CreateRunError::NoRoomOnDisk(_)
            | CreateRunError::AccountLimit(_)
            | CreateRunError::Paused,
        ) => StatusCode::CONFLICT,
        _ => {
            tracing::warn!(%error, "tree job node run failed");
            StatusCode::INTERNAL_SERVER_ERROR
        }
    };
    refuse(status, error.to_string())
}

/// One lock per job: a manifest is loaded and written whole, so two handlers that change the same
/// job must not interleave.
pub(super) fn job_lock(id: &str) -> Arc<tokio::sync::Mutex<()>> {
    static LOCKS: OnceLock<StdMutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>> =
        OnceLock::new();
    let mut locks = LOCKS
        .get_or_init(Default::default)
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    locks.entry(id.to_owned()).or_default().clone()
}

pub(super) async fn load_job(state: &AppState, id: &str) -> Result<TreeJob, Refusal> {
    store::load(&state.pool, id)
        .await
        .map_err(store_refusal)?
        .ok_or_else(|| refuse(StatusCode::NOT_FOUND, format!("tree job {id} not found")))
}

pub(super) fn now() -> String {
    chrono::Utc::now().to_rfc3339()
}

// ----- budget -----

use super::slots::LIVE_STATES;
pub use super::slots::{apply_global_cap, branch_admission, overlap_outside_base_chain};
pub(crate) use super::slots::{
    apply_project_cap, global_cap, global_cap_reached, is_vip, project_live_branches,
};
#[cfg(test)]
use super::slots::{global_cap_from_yaml, slot_holding_branches};
pub(super) use super::slots::{live_code_branches, tree_limits};

use super::branch_size::dir_size_bytes;

/// The measured size in GB of each live code branch's target directory. A branch with none, or one
/// that cannot be read, has no entry and counts as 0.
pub(super) async fn live_sizes_gb(manifest: &Manifest) -> BTreeMap<String, f64> {
    let targets: Vec<(String, String)> = live_code_branches(manifest)
        .filter_map(|branch| Some((branch.name.clone(), branch.target_dir.clone()?)))
        .collect();
    if targets.is_empty() {
        return BTreeMap::new();
    }
    tokio::task::spawn_blocking(move || {
        targets
            .into_iter()
            .map(|(name, dir)| {
                (
                    name,
                    dir_size_bytes(FsPath::new(&dir)) as f64 / BYTES_PER_GB,
                )
            })
            .collect::<BTreeMap<String, f64>>()
    })
    .await
    .unwrap_or_default()
}

pub(super) fn admission_book() -> Arc<AdmissionBook> {
    installed().unwrap_or_else(|| {
        Arc::new(AdmissionBook::new(
            default_capacity(),
            Duration::from_secs(900),
            Duration::from_secs(7200),
        ))
    })
}

// ----- POST /trees, GET /trees/{id} -----

#[derive(Debug, Deserialize)]
struct TreeBody {
    id: Option<String>,
    goal: Option<String>,
    feature_branch: Option<String>,
    project_root: Option<String>,
    project_id: Option<String>,
    contract: Option<String>,
    dirty_owner_files: Option<Vec<String>>,
    /// `hold` (default) or `integration`: whether the driver may land the job into master.
    land: Option<String>,
    /// The Claude Code session that launched the tree (`work_nodes.launching_session_id` of the root).
    launching_session_id: Option<String>,
    /// A tree that must land before this one starts (blank counts as absent).
    after: Option<String>,
    /// Plain-language name of the tree, written by the conductor (required for a new job).
    title: Option<String>,
    /// One plain-language sentence on what the tree is for (required for a new job).
    purpose: Option<String>,
    /// The engine the tree's nodes are pinned to: a runner name (every node) or a per-role map.
    /// Stored in the manifest (`extra["engine"]`) so a relaunch resolves the same pins.
    #[serde(default)]
    engine: Option<crate::engines::choice::EngineArg>,
    /// Owner VIP lane: the tree starts now, ahead of every queue, and counts against
    /// `tree.max_live_vip`. Stored in the manifest (`extra["priority"]`).
    #[serde(default)]
    priority: bool,
    /// Owner queue: the tree goes ahead of the other waiting trees of its lane. Stored as a
    /// manifest rank (`extra["queue_rank"]`).
    #[serde(default)]
    front: bool,
}

/// The manifest key the launch's engine map is stored under.
pub(super) const ENGINE_KEY: &str = "engine";

/// The role map a body's `engine` asks for, checked: an invalid one is the caller's to fix (400).
/// `None` when the body names no engine or an empty map, which stores nothing.
pub(super) fn engine_of(
    engine: Option<crate::engines::choice::EngineArg>,
) -> Result<Option<crate::engines::choice::RoleMap>, Refusal> {
    let Some(engine) = engine else {
        return Ok(None);
    };
    let map = engine.into_role_map();
    map.validate()
        .map_err(|error| refuse(StatusCode::BAD_REQUEST, format!("engine: {error}")))?;
    Ok((!map.empty()).then_some(map))
}

/// Longest `title` of a launch, in characters.
pub const LAUNCH_TITLE_MAX: usize = 120;
/// Longest `purpose` of a launch, in characters.
pub const LAUNCH_PURPOSE_MAX: usize = 300;

/// The trimmed `title` and `purpose` of a new launch. Either one missing, blank or too long is
/// refused with 422, and the message names every field that is wrong.
fn launch_fields(
    title: Option<String>,
    purpose: Option<String>,
) -> Result<(String, String), Refusal> {
    let mut problems = Vec::new();
    let mut check = |field: &str, value: Option<String>, max: usize| -> String {
        let text = value.map(|text| text.trim().to_owned()).unwrap_or_default();
        if text.is_empty() {
            problems.push(format!(
                "{field} is required: write it in plain language for the owner"
            ));
        } else if text.chars().count() > max {
            problems.push(format!(
                "{field} is {} characters; the limit is {max}. Shorten it and send it again",
                text.chars().count()
            ));
        }
        text
    };
    let title = check("title", title, LAUNCH_TITLE_MAX);
    let purpose = check("purpose", purpose, LAUNCH_PURPOSE_MAX);
    if problems.is_empty() {
        Ok((title, purpose))
    } else {
        Err(refuse(
            StatusCode::UNPROCESSABLE_ENTITY,
            problems.join("; "),
        ))
    }
}

/// The values of `land`, the first one being the default (no tree moves master unless asked).
pub(super) const LAND_MODES: [&str; 2] = ["hold", "integration"];

fn summary(job: &TreeJob, replayed: bool) -> Value {
    if let Some(waiting) = crate::tree_job::after::summary(job, replayed) {
        return waiting;
    }
    if let Some(reason) = crate::tree_job::root_pending::reason_of(job) {
        return json!({
            "id": job.id,
            "root_node_id": job.root_node_id,
            "state": "root_pending",
            "reason": reason,
            "replayed": replayed,
        });
    }
    json!({
        "id": job.id,
        "root_node_id": job.root_node_id,
        "state": job.state,
        "replayed": replayed,
    })
}

/// The first non-blank line of the goal, cut short, as the root node's title.
fn title_of(goal: &str) -> String {
    let line = goal
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or("Tree job");
    line.chars().take(80).collect()
}

/// The project registered with `root`; a root no project has is the caller's to fix (400).
async fn project_of_root(state: &AppState, root: &str) -> Result<String, Refusal> {
    match crate::spec_backlog::finish::project_id_for_root(&state.pool, root).await {
        Ok(Some(project_id)) => Ok(project_id),
        Ok(None) => Err(refuse(
            StatusCode::BAD_REQUEST,
            format!(
                "project_id is required: no project is registered with the root {root}; \
                 name a project_id or register the project"
            ),
        )),
        Err(error) => Err(refuse(
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("could not look the project of {root} up: {error}"),
        )),
    }
}

/// The job's root branch is `tree/<id>/root`, and git cannot hold a ref that is also a directory of
/// refs: a feature branch at or above it, or anywhere under `tree/<id>/`, would leave the job
/// `root_pending` for ever.
fn refuse_own_namespace(id: &str, feature_branch: &str) -> Result<(), Refusal> {
    let name = feature_branch
        .strip_prefix("refs/heads/")
        .unwrap_or(feature_branch);
    let own = format!("tree/{id}");
    if name == "tree" || name == own || name.starts_with(&format!("{own}/")) {
        return Err(refuse(
            StatusCode::UNPROCESSABLE_ENTITY,
            format!(
                "feature_branch {feature_branch:?} collides with the refs the job creates under \
                 {own}/; name a branch outside it"
            ),
        ));
    }
    Ok(())
}

/// `POST /trees`: opens a root node, stores the job and links the two. A repeated id answers with
/// the stored job and opens nothing. A root run that cannot start (the disk floor, git) answers
/// `state: "root_pending"` with the `reason`; the job stays open and the driver retries the start.
async fn post_tree(
    State(state): State<AppState>,
    body: Result<Json<TreeBody>, JsonRejection>,
) -> Result<Json<Value>, Refusal> {
    let Json(body) = body.map_err(bad_body)?;
    let id = required("id", body.id)?;
    let goal = required("goal", body.goal)?;
    let feature_branch = required("feature_branch", body.feature_branch)?;
    let project_root = required("project_root", body.project_root)?;
    // A job without a project would answer 422 at every node close, so it is refused here. A body
    // that names only the root gets its project by the root the project is registered with.
    let project_id = match required("project_id", body.project_id) {
        Ok(project_id) => project_id,
        Err(_) => project_of_root(&state, &project_root).await?,
    };
    crate::execution::capacity_reserve::note_demand(&project_id);
    let launching_session = body.launching_session_id.clone();
    let land = match body.land.as_deref().map(str::trim) {
        None | Some("") => LAND_MODES[0].to_owned(),
        Some(mode) if LAND_MODES.contains(&mode) => mode.to_owned(),
        Some(mode) => {
            return Err(refuse(
                StatusCode::BAD_REQUEST,
                format!("land must be one of {LAND_MODES:?}, not {mode:?}"),
            ));
        }
    };
    // Refused before any node is opened, so a bad engine leaves nothing behind.
    let engine = engine_of(body.engine)?;

    let lock = job_lock(&id);
    let guard = lock.lock().await;
    if let Some(job) = store::load(&state.pool, &id).await.map_err(store_refusal)? {
        // A replay never refuses: a job launched before `title` and `purpose` existed has NULL
        // columns and is answered as it is.
        return Ok(Json(summary(&job, true)));
    }
    let (launch_title, launch_purpose) = launch_fields(body.title.clone(), body.purpose.clone())?;
    refuse_own_namespace(&id, &feature_branch)?;
    let waiting_reason = crate::tree_job::after::at_launch(
        &state,
        &id,
        body.after.as_deref(),
        &project_id,
        &feature_branch,
    )
    .await?;

    let opened = work_nodes::open(
        &state.pool,
        Some(project_id.as_str()),
        &NodeLimits::default(),
        &OpenArgs {
            kind: "root".to_owned(),
            title: title_of(&goal),
            goal: goal.clone(),
            ..OpenArgs::default()
        },
    )
    .await
    .map_err(node_refusal)?;
    let dirty = body.dirty_owner_files.unwrap_or_default();
    let created = now();
    let mut manifest = Manifest::new(&id, &feature_branch, &goal, &project_root, &dirty);
    manifest.extra.insert("landing".to_owned(), json!(land));
    if let Some(engine) = &engine {
        manifest.extra.insert(ENGINE_KEY.to_owned(), json!(engine));
    }
    if body.priority {
        manifest
            .extra
            .insert(super::slots::PRIORITY_KEY.to_owned(), json!(true));
    }
    if let Some((pred_id, reason)) = &waiting_reason {
        manifest.extra.insert(
            crate::tree_job::after::MARKER.to_owned(),
            crate::tree_job::after::mark_value(pred_id, &now(), reason),
        );
    }
    let mut job = TreeJob {
        id: id.clone(),
        root_node_id: opened.id.clone(),
        project_id: Some(project_id),
        feature_branch: Some(feature_branch.clone()),
        manifest,
        goal,
        state: "open".to_owned(),
        contract: body.contract,
        created_at: created.clone(),
        updated_at: created,
    };
    super::queue_order::set_launch_rank(&state.pool, &mut job, body.front).await;
    store::save(&state.pool, &job)
        .await
        .map_err(store_refusal)?;
    sqlx::query("UPDATE tree_jobs SET title = ?, purpose = ? WHERE id = ?")
        .bind(&launch_title)
        .bind(&launch_purpose)
        .bind(&id)
        .execute(&state.pool)
        .await
        .map_err(db_refusal)?;
    // The journal's first fact; a failed write is logged and never fails the launch.
    if let Err(error) = crate::tree_journal::append(
        &state.pool,
        crate::tree_journal::Fact {
            tree_job_id: &id,
            branch: &feature_branch,
            node_id: Some(&opened.id),
            kind: crate::tree_journal::Kind::Launched,
            author: "daemon",
            text: &format!("Tree launched: {launch_title}"),
            payload: None,
        },
    )
    .await
    {
        tracing::warn!(%error, job = %id, "the launched journal fact was not written");
    }
    // The Claude Code session that launched the tree, stamped by its hook into the MCP call; a value
    // that is not a plain session id is dropped, and the root is a root all the same.
    let launching_session =
        launching_session.filter(|session| crate::daemon_client::valid_session_id(session));
    sqlx::query("UPDATE work_nodes SET tree_job_id = ?, launching_session_id = ? WHERE id = ?")
        .bind(&id)
        .bind(launching_session)
        .bind(&opened.id)
        .execute(&state.pool)
        .await
        .map_err(db_refusal)?;
    // `start` takes the job lock in `open_branch` and `bind_branch`, and the mutex is not reentrant.
    drop(guard);
    // A job that waits for another tree starts no root: the driver releases it once that tree lands.
    if let Some((pred_id, reason)) = &waiting_reason {
        crate::tree_job::after::announce_waiting(&state, &id, pred_id, reason).await;
        return Ok(Json(summary(&job, false)));
    }
    // A root that cannot start never fails the request: the job exists and stays open, the answer
    // is `root_pending` with the reason, the feed says why, and the driver retries each sweep.
    if let Err(reason) = crate::tree_job::root_pending::start(&state, &job).await {
        tracing::warn!(job = %job.id, %reason, "tree job root run did not start");
        let line = format!(
            "tree job {} is open but its root run did not start: {reason}",
            job.id
        );
        // A locked database or an exhausted pool is not a root run that cannot start: held kind.
        let kind =
            crate::execution::runs::transient::feed_kind_for(ROOT_START_FAILED_KIND, &reason);
        let _ = crate::execution::runs::transient::retry_transient(|| {
            crate::feed::append(&state.pool, None, kind, &line, None, None)
        })
        .await;
        // Reload so the answer carries the marker `root_pending::start` stored.
        let stored = store::load(&state.pool, &id).await.ok().flatten();
        return Ok(Json(summary(stored.as_ref().unwrap_or(&job), false)));
    }
    Ok(Json(summary(&job, false)))
}

/// `GET /trees/{id}`: the job with its manifest, each parked branch's question (`park.question`,
/// and `park.last_run` after repeated ends), the tree's `open_decisions` and the fix `ladder`.
pub(super) async fn get_tree(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<Json<Value>, Refusal> {
    let job = load_job(&state, &id).await?;
    let mut manifest = serde_json::to_value(&job.manifest)
        .map_err(|error| refuse(StatusCode::INTERNAL_SERVER_ERROR, error.to_string()))?;
    let open_decisions =
        super::decisions_view::decisions_view(&state.pool, &job, &mut manifest).await?;
    super::stalled::refresh_gate_views(&state.pool, &job.manifest, &mut manifest)
        .await
        .map_err(|error| refuse(StatusCode::INTERNAL_SERVER_ERROR, error))?;
    let mut nodes = crate::tree_job::nesting::describe_nodes(&state.pool, &job.manifest)
        .await
        .map_err(|error| refuse(StatusCode::INTERNAL_SERVER_ERROR, error.to_string()))?;
    let ladder = super::ladder_view::ladder_view(&state.pool, &job.manifest)
        .await
        .map_err(|error| refuse(StatusCode::INTERNAL_SERVER_ERROR, error))?;
    add_gate_waits(&job.id, &mut manifest, &mut nodes);
    let start_refusals = job
        .manifest
        .extra
        .get(crate::tree_job::start_log::REFUSALS_KEY)
        .cloned()
        .unwrap_or_else(|| json!([]));
    // NULL for a job launched before the fields existed.
    let (title, purpose): (Option<String>, Option<String>) =
        sqlx::query_as("SELECT title, purpose FROM tree_jobs WHERE id = ?")
            .bind(&job.id)
            .fetch_optional(&state.pool)
            .await
            .map_err(db_refusal)?
            .unwrap_or((None, None));
    let mut status = json!({
        "id": job.id,
        "root_node_id": job.root_node_id,
        "project_id": job.project_id,
        "feature_branch": job.feature_branch,
        "title": title,
        "purpose": purpose,
        "goal": job.goal,
        "state": job.state,
        "root_start_failure": crate::tree_job::root_pending::reason_of(&job),
        "waiting_after": crate::tree_job::after::view(&job),
        "contract": job.contract,
        "created_at": job.created_at,
        "updated_at": job.updated_at,
        "manifest": manifest,
        "nodes": nodes,
        "start_refusals": start_refusals,
        "pending_starts": crate::tree_job::start_log::pending_starts_view(&job.manifest),
        "advice": crate::tree_job::plan_shape::status_advice(&job.manifest),
        "parallelism_possible": job.manifest.extra.get("parallelism_possible"),
        "parallelism_observed": job.manifest.extra.get("parallelism_observed"),
        "open_decisions": open_decisions,
        "ladder": ladder,
    });
    super::timing::add_to(&mut status);
    // Present only while some project reserves capacity.
    if let Some(capacity) = crate::execution::capacity_reserve::capacity(&state.pool).await {
        status["capacity"] = json!(capacity);
    }
    Ok(Json(status))
}

/// Marks each branch queued for a gate turn, in the answer only: the wait is never persisted.
fn add_gate_waits(job_id: &str, manifest: &mut Value, nodes: &mut Value) {
    const KEY: &str = "gate_turn_waiting_since";
    let since = |branch: &str| super::gate_queue::waiting_since(job_id, branch);
    if let Some(branches) = manifest["branches"].as_object_mut() {
        for (name, branch) in branches {
            if let Some(at) = since(name) {
                branch[KEY] = json!(at);
            }
        }
    }
    for node in nodes.as_array_mut().into_iter().flatten() {
        if let Some(at) = node["branch"].as_str().and_then(since) {
            node[KEY] = json!(at);
        }
    }
}

// ----- POST /trees/{id}/abandon -----

#[derive(Debug, Deserialize)]
struct AbandonBody {
    reason: Option<String>,
    force: Option<bool>,
}

/// `POST /trees/{id}/abandon` for an in-process caller (the Waiting card's "Drop branch"): the
/// same handler, so there is one abandon path. Not forced: a tree with a branch at work refuses.
pub(crate) async fn abandon_tree(
    state: &AppState,
    id: &str,
    reason: &str,
) -> Result<(), (StatusCode, String)> {
    let body = AbandonBody {
        reason: Some(reason.to_owned()),
        force: Some(false),
    };
    post_abandon(State(state.clone()), Path(id.to_owned()), Ok(Json(body)))
        .await
        .map(|_| ())
        .map_err(|(status, Json(value))| {
            let message = value
                .get("error")
                .and_then(Value::as_str)
                .unwrap_or("the tree could not be dropped")
                .to_owned();
            (status, message)
        })
}

/// An opened branch that no node was ever bound to (a start refused after its open): nothing runs
/// in it, so it is no live work and abandon drops it like a queued one.
fn never_bound(branch: &Branch) -> bool {
    branch.state == "open" && branch.node_id.is_none()
}

/// Ends a stuck job: the job becomes `finished` with `finish.status = "abandoned"`, queued branches and pending starts are dropped with
/// the reason. Merged branches stay merged, no worktree or git branch is touched, and a branch at
/// work refuses the call with 409 unless `force` is true (it is then left as it is).
async fn post_abandon(
    State(state): State<AppState>,
    Path(id): Path<String>,
    body: Result<Json<AbandonBody>, JsonRejection>,
) -> Result<Json<Value>, Refusal> {
    let Json(body) = body.map_err(bad_body)?;
    let reason = required("reason", body.reason)?;
    let force = body.force.unwrap_or(false);

    let lock = job_lock(&id);
    let _guard = lock.lock().await;
    let mut job = load_job(&state, &id).await?;

    if job.state == JOB_TERMINAL_STATE {
        let finish = job.manifest.extra.get("finish");
        if finish.is_some_and(|finish| finish["status"] == json!("abandoned")) {
            return Ok(Json(json!({
                "id": id, "state": job.state, "finish": finish, "replayed": true,
            })));
        }
        return Err(refuse(
            StatusCode::CONFLICT,
            format!("tree job {id} is already finished"),
        ));
    }
    let live: Vec<String> = job
        .manifest
        .branches
        .values()
        .filter(|branch| LIVE_STATES.contains(&branch.state.as_str()) && !never_bound(branch))
        .map(|branch| branch.name.clone())
        .collect();
    if !live.is_empty() && !force {
        return Err(refuse(
            StatusCode::CONFLICT,
            format!(
                "tree job {id} has live branches ({}); pass force to abandon anyway",
                live.join(", ")
            ),
        ));
    }

    let at = now();
    let mut dropped = Vec::new();
    for branch in job.manifest.branches.values_mut() {
        if branch.state == "queued" || never_bound(branch) {
            branch.state = "dropped".to_owned();
            branch.extra.insert("drop_reason".to_owned(), json!(reason));
            branch.extra.insert("dropped_at".to_owned(), json!(at));
            dropped.push(branch.name.clone());
        }
    }
    let pending: Vec<String> = job
        .manifest
        .extra
        .remove("pending_starts")
        .and_then(|value| value.as_object().map(|map| map.keys().cloned().collect()))
        .unwrap_or_default();
    if !pending.is_empty() {
        // The records are consumed: a later refusal is a new question.
        let next = super::branch_start::current_generation(&job.manifest.extra) + 1;
        job.manifest
            .extra
            .insert(super::branch_start::GENERATION_KEY.to_owned(), json!(next));
    }
    let finish = json!({ "status": "abandoned", "reason": reason, "at": at, "forced": force });
    job.manifest
        .extra
        .insert("finish".to_owned(), finish.clone());
    // A waiting job that is abandoned is no longer waiting for anything.
    job.manifest.extra.remove(super::after::MARKER);
    job.manifest.state = JOB_TERMINAL_STATE.to_owned();
    job.state = JOB_TERMINAL_STATE.to_owned();
    job.updated_at = at;
    store::update(&state.pool, &job)
        .await
        .map_err(store_refusal)?;
    super::journal_facts::abandon(
        &state.pool,
        &id,
        &job.manifest.feature_branch,
        Some(&job.root_node_id),
        &reason,
        json!({ "reason": reason, "forced": force, "dropped_branches": dropped }),
    )
    .await;
    super::obsolete::close_tree_logged(&state.pool, &id, &super::obsolete::tree_end_reason(&job))
        .await;
    // An abandoned `fix/ticket-N` tree gives ticket N back to the launcher.
    super::ticket_end::on_tree_abandoned(&state.pool, &job).await;
    super::tree_target::remove_tree(super::open::dev_home(), &id).await;
    Ok(Json(json!({
        "id": id, "state": job.state, "finish": finish,
        "dropped_branches": dropped, "dropped_pending_starts": pending,
        "live_branches_left": live,
    })))
}

// ----- POST /trees/{id}/branches -----

#[derive(Debug, Deserialize)]
struct BranchBody {
    name: Option<String>,
    paths: Option<Vec<String>>,
    layer: Option<String>,
    base: Option<String>,
    parent: Option<String>,
    /// The node whose start adds the branch (`branch_start` sends it); kept on the branch so that
    /// a later start of the same caller may replace it if no node is ever bound to it.
    caller: Option<String>,
    /// True when this is the replay of a start that was already accepted as queued: its parent may
    /// have parked (waiting for these very children) since, and still takes the child.
    #[serde(default)]
    queued: bool,
}

/// `POST /trees/{id}/branches`: adds a `queued` branch. Checked in this order: replay, finished
/// job, base, docs paths, overlap outside the base chain, admission. Nothing is stored on a refusal.
async fn post_branch(
    State(state): State<AppState>,
    Path(id): Path<String>,
    body: Result<Json<BranchBody>, JsonRejection>,
) -> Result<Json<Value>, Refusal> {
    let Json(body) = body.map_err(bad_body)?;
    let queued = body.queued;
    let name = required("name", body.name)?;
    let paths = body
        .paths
        .ok_or_else(|| refuse(StatusCode::BAD_REQUEST, "paths is required"))?;
    let layer = required("layer", body.layer)?;
    let base = body.base.filter(|base| !base.trim().is_empty());
    let parent = body.parent.filter(|parent| !parent.trim().is_empty());
    let caller = body.caller.filter(|caller| !caller.trim().is_empty());

    let lock = job_lock(&id);
    let _guard = lock.lock().await;
    let mut job = load_job(&state, &id).await?;

    if let Some(existing) = job.manifest.branches.get(&name) {
        if existing.paths == paths
            && existing.layer == layer
            && existing.base == base
            && existing.parent == parent
        {
            return Ok(Json(json!({
                "name": name, "state": existing.state, "layer": layer, "base": base,
                "replayed": true,
            })));
        }
        return Err(refuse(
            StatusCode::CONFLICT,
            format!("branch {name} already exists with other paths, layer, base or parent"),
        ));
    }
    if job.state == JOB_TERMINAL_STATE {
        return Err(refuse(
            StatusCode::CONFLICT,
            format!("tree job {id} is finished and takes no new branch"),
        ));
    }
    if let Some(base) = base.as_deref()
        && !job.manifest.branches.contains_key(base)
    {
        return Err(refuse(
            StatusCode::UNPROCESSABLE_ENTITY,
            format!("base branch {base} is not in this tree"),
        ));
    }
    // Set when a parked parent takes this branch as the one its wait now hangs on (the waited
    // child itself, or the replacement of a dead one): the park record is pointed at it below.
    let mut takes_the_wait = false;
    if let Some(parent) = parent.as_deref() {
        let waited_alive =
            super::waits_for::waited_node_alive(&state.pool, &job.manifest, parent).await;
        match job.manifest.branches.get(parent) {
            Some(found) if super::engine::may_attach_child(found) => {}
            // Asked before the queued replay's own right, so that a replayed replacement also
            // takes over the wait.
            Some(_)
                if super::engine::parent_takes_child(
                    &job.manifest,
                    parent,
                    &name,
                    waited_alive,
                ) =>
            {
                takes_the_wait = true;
            }
            Some(found) if queued && found.state == "parked" => {}
            Some(found) => {
                return Err(refuse(
                    StatusCode::UNPROCESSABLE_ENTITY,
                    format!(
                        "parent branch {parent} is {} and takes no child",
                        found.state
                    ),
                ));
            }
            None => {
                return Err(refuse(
                    StatusCode::UNPROCESSABLE_ENTITY,
                    format!("parent branch {parent} is not in this tree"),
                ));
            }
        }
    }
    if layer == DOCS_LAYER
        && let Some(path) = paths.iter().find(|path| !is_allowed_docs_path(path))
    {
        return Err(refuse(
            StatusCode::UNPROCESSABLE_ENTITY,
            format!("{path} is not a path a docs branch may write"),
        ));
    }
    // A holder whose node is dead releases its paths, so a live start is not refused for ever.
    super::claim_release::release_dead_holders(
        &state.pool,
        &mut job.manifest,
        &paths,
        base.as_deref(),
        parent.as_deref(),
    )
    .await;
    if let Some(other) =
        overlap_outside_base_chain(&job.manifest, &paths, base.as_deref(), parent.as_deref())
    {
        return Err(refuse(
            StatusCode::CONFLICT,
            format!("paths overlap branch {other}"),
        ));
    }
    // A start still waiting holds its paths too. Not asked of a replay of an accepted one: two that
    // already overlap would block each other for ever.
    if !queued
        && let Some(error) =
            super::slots::pending_overlap(&job.manifest, &name, &paths, base.as_deref())
    {
        return Err(refuse(StatusCode::CONFLICT, error));
    }

    let (floor_gb, max_live) = tree_limits(&job.manifest.project_root);
    let free_disk_gb = if layer == DOCS_LAYER {
        0.0
    } else {
        super::open::free_disk_gb(FsPath::new(&job.manifest.project_root)).map_err(|error| {
            refuse(
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("could not read the free disk space: {error}"),
            )
        })?
    };
    let sizes = live_sizes_gb(&job.manifest).await;
    // Held over the check and the insert, as at the open: one tree at a time reads the cap.
    let _admission = super::slots::ADMISSION.lock().await;
    let admission = branch_admission(
        &admission_book(),
        &job.manifest,
        &layer,
        free_disk_gb,
        floor_gb,
        max_live,
        &sizes,
    );
    let admission = apply_project_cap(&state.pool, &job.manifest, admission, &layer).await;
    let admission = global_leaf_gate(&state.pool, &job.manifest, &name, &layer, admission).await;
    let admission = super::slots::with_finishers(admission, job.project_id.as_deref(), &layer);
    let admission =
        super::resume_queue::yield_to_queued(&state.pool, &job.manifest, &name, &layer, admission)
            .await;
    if !admission.admit {
        let error = format!("branch not admitted: {}", admission.reasons.join("; "));
        let mut refusal =
            json!({"error": error, "reasons": admission.reasons, "waitable": admission.waitable});
        if admission.disk_only {
            // `branch_start` reads this to remember the start for the driver to retry.
            refusal["disk_only"] = json!(true);
        }
        return Err((StatusCode::CONFLICT, Json(refusal)));
    }

    let mut branch = Branch::new(&name, &paths, &layer, base.as_deref());
    branch.parent = parent.clone();
    if let Some(caller) = caller {
        branch
            .extra
            .insert(super::ghosts::START_CALLER_KEY.to_owned(), json!(caller));
    }
    let queued = branch.state.clone();
    job.manifest.branches.insert(name.clone(), branch);
    if takes_the_wait && let Some(parent) = parent.as_deref() {
        // A replacement for a dead waited child: the parent now waits for it, so the later
        // exact-match checks (`branch_start`, `nesting`) and the wait's release see it.
        super::engine::retarget_wait(&mut job.manifest, parent, &name);
    }
    job.updated_at = now();
    store::update(&state.pool, &job)
        .await
        .map_err(store_refusal)?;
    Ok(Json(json!({
        "name": name, "state": queued, "layer": layer, "base": base,
        "cost_gb": admission.cost_gb, "replayed": false,
    })))
}

// ----- POST /trees/{id}/nodes/{n}/transition -----

#[derive(Debug, Deserialize)]
struct TransitionBody {
    transition: Option<String>,
    key: Option<String>,
    prompt: Option<String>,
    project_id: Option<String>,
    cwd: Option<String>,
    mode: Option<String>,
    reason: Option<String>,
}

/// The result `tree_transitions` holds for the key, if the row exists and holds one.
async fn stored_result(
    state: &AppState,
    node: &str,
    transition: &str,
    key: &str,
) -> Result<Option<String>, Refusal> {
    let stored: Option<Option<String>> = sqlx::query_scalar(
        "SELECT result FROM tree_transitions WHERE node_id = ? AND transition = ? AND key = ?",
    )
    .bind(node)
    .bind(transition)
    .bind(key)
    .fetch_optional(&state.pool)
    .await
    .map_err(db_refusal)?;
    Ok(stored.flatten().filter(|result| !result.is_empty()))
}

/// `POST /trees/{id}/nodes/{n}/transition`: either `launch`, which starts the agent run behind the
/// node, or a branch state, which moves the branch that node tops. Both are idempotent per node,
/// transition and key. A blocked branch parks through here, since closing a top branch node is
/// refused until its branch is merged or dropped.
async fn post_transition(
    State(state): State<AppState>,
    Path((id, node)): Path<(String, String)>,
    body: Result<Json<TransitionBody>, JsonRejection>,
) -> Result<Json<Value>, Refusal> {
    let Json(body) = body.map_err(bad_body)?;
    let transition = required("transition", body.transition.clone())?;
    let key = required("key", body.key.clone())?;

    let linked: Option<Option<String>> =
        sqlx::query_scalar("SELECT tree_job_id FROM work_nodes WHERE id = ?")
            .bind(&node)
            .fetch_optional(&state.pool)
            .await
            .map_err(db_refusal)?;
    if linked.flatten().as_deref() != Some(id.as_str()) {
        return Err(refuse(
            StatusCode::NOT_FOUND,
            format!("node {node} is not a node of tree job {id}"),
        ));
    }

    if transition == "launch" {
        return launch(&state, &id, &node, &key, body).await;
    }
    if transition == "relaunch" {
        return relaunch(&state, &id, &node, &key, body.prompt.as_deref()).await;
    }
    if !BRANCH_STATES.contains(&transition.as_str()) && transition != "done" {
        return Err(refuse(
            StatusCode::UNPROCESSABLE_ENTITY,
            format!("{transition} is not a known transition"),
        ));
    }

    let lock = job_lock(&id);
    let _guard = lock.lock().await;
    let mut job = load_job(&state, &id).await?;
    let Some(name) = job
        .manifest
        .branches
        .values()
        .find(|branch| branch.node_id.as_deref() == Some(node.as_str()))
        .map(|branch| branch.name.clone())
    else {
        return Err(refuse(
            StatusCode::NOT_FOUND,
            format!("node {node} tops no branch of tree job {id}"),
        ));
    };
    if let Some(result) = stored_result(&state, &node, &transition, &key).await? {
        return Ok(Json(json!({ "result": result, "replayed": true })));
    }

    let Some(branch) = job.manifest.branches.get_mut(&name) else {
        return Err(refuse(
            StatusCode::NOT_FOUND,
            format!("branch {name} not found"),
        ));
    };
    let from = branch.state.clone();
    let park_before = branch.park.clone();
    apply_transition(branch, &transition)
        .map_err(|error| refuse(StatusCode::CONFLICT, error.to_string()))?;
    if transition == "parked" {
        let mut park = json!({ "prev_state": from });
        if let Some(reason) = body
            .reason
            .as_deref()
            .filter(|reason| !reason.trim().is_empty())
        {
            park["reason"] = json!(reason);
        }
        branch.park = Some(park);
    } else if from == "parked" && transition != "dropped" {
        branch.park = None;
    }
    // The branch is written before the key is claimed: a crash between the two leaves the key
    // unspent, and a retry is refused as illegal instead of answering a move that never happened.
    job.updated_at = now();
    store::update(&state.pool, &job)
        .await
        .map_err(store_refusal)?;
    if from == "parked" && transition != "parked" {
        // The branch left its park: the decision it waited on can no longer act on an answer.
        super::obsolete::close_parked_decision_logged(
            &state.pool,
            park_before.as_ref(),
            &format!("branch {name} left the park ({transition})"),
        )
        .await;
    }
    if transition == "dropped" {
        // A dropped branch leaves no open decision: the park record names only the last one, and
        // the branch may not even have been parked.
        super::obsolete::close_node_decisions_logged(
            &state.pool,
            &id,
            &node,
            &format!("branch {name} dropped"),
        )
        .await;
    }
    let applied = node_run::apply(&state.pool, &node, &transition, &key, &transition)
        .await
        .map_err(run_refusal)?;
    Ok(Json(
        json!({ "result": applied.result, "replayed": applied.replayed }),
    ))
}

/// The `relaunch` transition: starts again the agent of a fixing or building branch whose node has
/// no live run, from the node's stored launch (worktree cwd, mode, project), plus the optional
/// prompt of the owner. Any other branch state is a 409 and starts nothing.
async fn relaunch(
    state: &AppState,
    id: &str,
    node: &str,
    key: &str,
    prompt: Option<&str>,
) -> Result<Json<Value>, Refusal> {
    use crate::tree_job::relaunch::{ReviveError, revive_orphan};

    let replayed = stored_result(state, node, "launch", key).await?.is_some();
    let run_id =
        revive_orphan(state, id, node, key, prompt)
            .await
            .map_err(|error| match error {
                ReviveError::NotFound(text) => refuse(StatusCode::NOT_FOUND, text),
                ReviveError::Refused(text) => refuse(StatusCode::CONFLICT, text),
                ReviveError::Failed(text) => refuse(StatusCode::INTERNAL_SERVER_ERROR, text),
            })?;
    Ok(Json(
        json!({ "result": run_id.to_string(), "replayed": replayed }),
    ))
}

/// The `launch` transition. No job lock: it changes no manifest, and the key alone makes it once.
async fn launch(
    state: &AppState,
    id: &str,
    node: &str,
    key: &str,
    body: TransitionBody,
) -> Result<Json<Value>, Refusal> {
    let prompt = body
        .prompt
        .filter(|prompt| !prompt.trim().is_empty())
        .ok_or_else(|| {
            refuse(
                StatusCode::UNPROCESSABLE_ENTITY,
                "prompt is required to launch",
            )
        })?;
    let project_id = match body.project_id {
        Some(project_id) => Some(project_id),
        None => store::load(&state.pool, id)
            .await
            .ok()
            .flatten()
            .and_then(|job| job.project_id),
    };
    let mode = body.mode.unwrap_or_else(|| "shadow".to_owned());
    let replayed = stored_result(state, node, "launch", key).await?.is_some();
    let run_id = launch_recovering(state, node, key, prompt, project_id, body.cwd, &mode)
        .await
        .map_err(run_refusal)?;
    Ok(Json(
        json!({ "result": run_id.to_string(), "replayed": replayed }),
    ))
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::time::Duration;

    use axum::Router;
    use axum::body::Body;
    use axum::http::{Request, StatusCode};
    use serde_json::{Value, json};
    use sqlx::SqlitePool;
    use tokio::task::JoinHandle;
    use tower::ServiceExt;

    use super::{
        LAUNCH_PURPOSE_MAX, LAUNCH_TITLE_MAX, apply_global_cap, branch_admission, global_cap,
        global_cap_from_yaml, overlap_outside_base_chain, project_live_branches, routes,
        slot_holding_branches,
    };
    use crate::execution::admission::AdmissionBook;
    use crate::execution::git_exec::testkit::{initialize_repo, space_free_tempdir};
    use crate::state::AppState;
    use crate::tree_job::budget::{Admission, check_admission};
    use crate::tree_job::model::{Branch, Manifest};
    use crate::tree_job::node_run::NodeRunError;
    use crate::tree_job::root::ROOT_BRANCH;
    use crate::tree_job::store::{self, TreeJob, launch_recovering};

    const CREATED: &str = "2026-10-30T10:00:00+00:00";
    const JOB: &str = "job-1";
    const OTHER_JOB: &str = "job-2";
    const BRANCH: &str = "api";
    const NODE: &str = "node-api";
    const KEY: &str = "key-1";
    /// A file a docs branch may own, so that the routes admit its branch whatever the disk holds.
    const SHARED: &str = "<state_dir>/plans/shared.md";
    const OTHER_DOCS: &str = "<state_dir>/plans/other.md";
    const CODE_PATH: &str = "core/src/shared.rs";
    const OTHER_CODE_PATH: &str = "core/src/other.rs";

    const CORE: &str = "core";
    const DOCS: &str = "docs";
    /// A code layer measured at no cost: the route then needs only the floor free on the real disk.
    const FREE_LAYER: &str = "free";
    /// A code layer no real disk can hold: the route refuses it whatever the disk holds.
    const HUGE_LAYER: &str = "huge";
    const HUGE_GB: f64 = 1e12;

    const FLOOR_GB: f64 = 15.0;
    const CAP: usize = 4;
    const PLENTY_GB: f64 = 10_000.0;
    /// `budget::SEED_COST_GB`, spelled out so that these sums read on their own.
    const SEED_GB: f64 = 8.0;

    const NOT_LIVE_STATES: [&str; 4] = ["queued", "parked", "merged", "dropped"];

    // ----- fixtures -----

    fn strings(values: &[&str]) -> Vec<String> {
        values.iter().map(|value| (*value).to_owned()).collect()
    }

    fn branch(name: &str, state: &str, layer: &str, paths: &[&str], base: Option<&str>) -> Branch {
        let mut branch = Branch::new(name, &strings(paths), layer, base);
        branch.state = state.to_owned();
        branch
    }

    fn with_node(mut branch: Branch, node_id: &str) -> Branch {
        branch.node_id = Some(node_id.to_owned());
        branch
    }

    fn manifest_of(id: &str, branches: Vec<Branch>, costs: &[(&str, f64)]) -> Manifest {
        let mut manifest = Manifest::new(id, "feat/tree", "Ship it", "C:/Projects/nucleos", &[]);
        for branch in branches {
            manifest.branches.insert(branch.name.clone(), branch);
        }
        for (layer, cost) in costs {
            manifest.costs_gb.insert((*layer).to_owned(), json!(cost));
        }
        manifest
    }

    fn book(capacity: u32) -> AdmissionBook {
        AdmissionBook::new(
            capacity,
            Duration::from_secs(900),
            Duration::from_secs(7200),
        )
    }

    fn sizes(entries: &[(&str, f64)]) -> BTreeMap<String, f64> {
        entries
            .iter()
            .map(|(name, size)| ((*name).to_owned(), *size))
            .collect()
    }

    /// A new `core` branch against a free book, the default floor and the default cap.
    fn admit(manifest: &Manifest, free_disk_gb: f64, live_sizes: &[(&str, f64)]) -> Admission {
        branch_admission(
            &book(8),
            manifest,
            CORE,
            free_disk_gb,
            FLOOR_GB,
            CAP,
            &sizes(live_sizes),
        )
    }

    fn assert_refused_naming(admission: &Admission, word: &str) {
        assert!(!admission.admit, "expected a refusal, got {admission:?}");
        assert!(
            admission.reasons.iter().any(|reason| reason.contains(word)),
            "no reason names {word:?}: {admission:?}"
        );
    }

    fn assert_admitted(admission: &Admission) {
        assert!(admission.admit, "expected an admission, got {admission:?}");
        assert!(admission.reasons.is_empty(), "{admission:?}");
    }

    /// Runs `work` on a thread of its own, so that a walk that never ends fails instead of hanging
    /// the whole test binary.
    fn within_five_seconds<T: Send + 'static>(work: impl FnOnce() -> T + Send + 'static) -> T {
        let (sender, receiver) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = sender.send(work());
        });
        receiver
            .recv_timeout(Duration::from_secs(60))
            .expect("the walk did not terminate")
    }

    /// A state whose fake agent stays alive for the test's length, as in `node_run`'s tests.
    async fn test_state() -> AppState {
        let (state, runner) = crate::execution::runs::testkit::test_state_with_runner(
            Some(Duration::from_secs(5)),
            Duration::from_secs(600),
        )
        .await;
        runner.canned.lock().unwrap().as_mut().unwrap().session_id = None;
        state
    }

    /// The same, on a pool of several connections, so that two requests really can interleave.
    async fn shared_state() -> AppState {
        let mut state = test_state().await;
        state.pool = crate::testdb::fresh_shared_pool().await;
        state
    }

    fn app(state: &AppState) -> Router {
        routes().with_state(state.clone())
    }

    async fn send(app: &Router, method: &str, uri: &str, body: Body) -> (StatusCode, Value) {
        let request = Request::builder()
            .method(method)
            .uri(uri)
            .header("Authorization", "Bearer test-token")
            .header("Content-Type", "application/json")
            .body(body)
            .unwrap();
        let response = app.clone().oneshot(request).await.unwrap();
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
        (status, value)
    }

    async fn post(app: &Router, uri: &str, body: Value) -> (StatusCode, Value) {
        send(app, "POST", uri, Body::from(body.to_string())).await
    }

    async fn post_raw(app: &Router, uri: &str, body: &'static str) -> (StatusCode, Value) {
        send(app, "POST", uri, Body::from(body)).await
    }

    async fn get(app: &Router, uri: &str) -> (StatusCode, Value) {
        send(app, "GET", uri, Body::empty()).await
    }

    fn spawn_post(app: &Router, uri: String, body: Value) -> JoinHandle<(StatusCode, Value)> {
        let app = app.clone();
        tokio::spawn(async move { post(&app, &uri, body).await })
    }

    fn branches_uri(job: &str) -> String {
        format!("/trees/{job}/branches")
    }

    fn transition_uri(job: &str, node: &str) -> String {
        format!("/trees/{job}/nodes/{node}/transition")
    }

    async fn move_branch(
        app: &Router,
        job: &str,
        node: &str,
        transition: &str,
        key: &str,
    ) -> (StatusCode, Value) {
        post(
            app,
            &transition_uri(job, node),
            json!({ "transition": transition, "key": key }),
        )
        .await
    }

    /// Asserts a refusal of exactly `status` with a `{error}` body.
    fn assert_error(response: &(StatusCode, Value), status: StatusCode) {
        assert_eq!(response.0, status, "{:?}", response.1);
        assert!(
            response.1["error"].is_string(),
            "no error text: {:?}",
            response.1
        );
    }

    fn assert_error_naming(response: &(StatusCode, Value), status: StatusCode, name: &str) {
        assert_error(response, status);
        let error = response.1["error"].as_str().unwrap();
        assert!(error.contains(name), "{error:?} does not name {name:?}");
    }

    /// A first call may answer `replayed: false` or leave the field out; it may not claim a replay.
    fn assert_first_call(response: &(StatusCode, Value)) {
        assert_eq!(response.0, StatusCode::OK, "{:?}", response.1);
        assert_ne!(response.1["replayed"], json!(true), "{:?}", response.1);
    }

    fn assert_replayed(response: &(StatusCode, Value)) {
        assert_eq!(response.0, StatusCode::OK, "{:?}", response.1);
        assert_eq!(response.1["replayed"], json!(true), "{:?}", response.1);
    }

    fn tree_body(id: &str) -> Value {
        json!({
            "id": id,
            "goal": "Ship it",
            "feature_branch": "feat/tree",
            "project_root": project_root(),
            "project_id": "project-0",
            "title": "Ship the thing",
            "purpose": "Gets the thing shipped so people can use it.",
        })
    }

    /// A directory that exists on the disk the tests run on, with no project config in it, so that
    /// the handler reads real free space and the default floor and cap.
    fn project_root() -> String {
        std::env::temp_dir().to_string_lossy().replace('\\', "/")
    }

    fn docs_branch_body(name: &str, paths: &[&str]) -> Value {
        json!({ "name": name, "paths": paths, "layer": DOCS })
    }

    async fn seed_node(pool: &SqlitePool, id: &str, kind: &str, root_id: &str, job: &str) {
        sqlx::query(
            "INSERT INTO work_nodes (id, root_id, depth, kind, title, goal, status, tree_job_id,
                                     created_at, updated_at)
             VALUES (?, ?, 0, ?, 'title', 'goal', 'running', ?, ?, ?)",
        )
        .bind(id)
        .bind(root_id)
        .bind(kind)
        .bind(job)
        .bind(CREATED)
        .bind(CREATED)
        .execute(pool)
        .await
        .unwrap();
    }

    /// Stores a job in `state`, its root node, and a node row for each branch that names one.
    async fn seed_job(
        pool: &SqlitePool,
        id: &str,
        state: &str,
        branches: Vec<Branch>,
        costs: &[(&str, f64)],
    ) {
        let mut manifest = manifest_of(id, branches, costs);
        manifest.state = state.to_owned();
        manifest.project_root = project_root();
        let root_node_id = format!("{id}-root");
        seed_node(pool, &root_node_id, "root", &root_node_id, id).await;
        for node_id in manifest
            .branches
            .values()
            .filter_map(|b| b.node_id.as_ref())
        {
            seed_node(pool, node_id, "orchestrator", &root_node_id, id).await;
        }
        let job = TreeJob {
            id: id.to_owned(),
            root_node_id,
            project_id: None,
            feature_branch: Some("feat/tree".to_owned()),
            goal: "Ship it".to_owned(),
            state: state.to_owned(),
            manifest,
            contract: None,
            created_at: CREATED.to_owned(),
            updated_at: CREATED.to_owned(),
        };
        store::save(pool, &job).await.unwrap();
    }

    /// One job holding one code branch `api`, queued, behind the node `node-api`.
    async fn seed_one_branch(pool: &SqlitePool, state: &str) {
        let branch = with_node(branch(BRANCH, state, CORE, &[CODE_PATH], None), NODE);
        seed_job(pool, JOB, "open", vec![branch], &[]).await;
    }

    async fn loaded(pool: &SqlitePool, id: &str) -> TreeJob {
        store::load(pool, id).await.unwrap().unwrap()
    }

    async fn branch_state(pool: &SqlitePool, job: &str, name: &str) -> String {
        loaded(pool, job).await.manifest.branches[name]
            .state
            .clone()
    }

    async fn job_rows(pool: &SqlitePool) -> i64 {
        sqlx::query_scalar("SELECT COUNT(*) FROM tree_jobs")
            .fetch_one(pool)
            .await
            .unwrap()
    }

    async fn node_rows(pool: &SqlitePool) -> i64 {
        sqlx::query_scalar("SELECT COUNT(*) FROM work_nodes")
            .fetch_one(pool)
            .await
            .unwrap()
    }

    async fn run_rows(pool: &SqlitePool) -> i64 {
        sqlx::query_scalar("SELECT COUNT(*) FROM runs")
            .fetch_one(pool)
            .await
            .unwrap()
    }

    async fn transition_rows(pool: &SqlitePool) -> i64 {
        sqlx::query_scalar("SELECT COUNT(*) FROM tree_transitions")
            .fetch_one(pool)
            .await
            .unwrap()
    }

    async fn node_run_id(pool: &SqlitePool, id: &str) -> Option<String> {
        sqlx::query_scalar("SELECT run_id FROM work_nodes WHERE id = ?")
            .bind(id)
            .fetch_one(pool)
            .await
            .unwrap()
    }

    // ----- branch_admission: growth -----

    #[test]
    fn admission_refuses_when_the_disk_fits_the_new_branch_alone_but_not_after_growth() {
        let manifest = manifest_of(
            "tree-1",
            vec![branch("a", "building", CORE, &[], None)],
            &[],
        );
        let free = FLOOR_GB + SEED_GB;
        // The trap: the plain check, which knows nothing of live branches, would let it through.
        assert!(check_admission(&book(8), &manifest, CORE, free, FLOOR_GB).admit);

        let admission: Admission = admit(&manifest, free, &[]);

        assert_refused_naming(&admission, "disk");
        assert_eq!(admission.cost_gb, SEED_GB);
    }

    #[test]
    fn admission_counts_an_absent_size_as_zero_so_the_whole_cost_is_growth() {
        let manifest = manifest_of(
            "tree-1",
            vec![branch("a", "building", CORE, &[], None)],
            &[],
        );
        let sizes = [("someone-else", SEED_GB)];

        assert_admitted(&admit(&manifest, FLOOR_GB + SEED_GB * 2.0, &sizes));
        assert_refused_naming(
            &admit(&manifest, FLOOR_GB + SEED_GB * 2.0 - 1.0, &sizes),
            "disk",
        );
    }

    #[test]
    fn admission_lets_a_measured_branch_near_its_cost_grow_only_by_what_is_left() {
        let manifest = manifest_of(
            "tree-1",
            vec![branch("a", "building", CORE, &[], None)],
            &[],
        );
        let sizes = [("a", SEED_GB - 0.5)];

        assert_admitted(&admit(&manifest, FLOOR_GB + SEED_GB + 0.5, &sizes));
        assert_refused_naming(&admit(&manifest, FLOOR_GB + SEED_GB, &sizes), "disk");
    }

    /// `max(0, cost - size)`: a branch larger than its cost is no credit towards the next one.
    #[test]
    fn admission_takes_a_branch_past_its_cost_as_no_growth_and_no_credit() {
        let manifest = manifest_of(
            "tree-1",
            vec![branch("a", "building", CORE, &[], None)],
            &[],
        );
        let sizes = [("a", 100.0)];

        assert_admitted(&admit(&manifest, FLOOR_GB + SEED_GB, &sizes));
        assert_refused_naming(&admit(&manifest, FLOOR_GB + SEED_GB - 1.0, &sizes), "disk");
    }

    #[test]
    fn admission_charges_growth_at_the_live_branch_layer_cost_not_the_new_one() {
        let manifest = manifest_of(
            "tree-1",
            vec![branch("a", "building", "small", &[], None)],
            &[("small", 2.0), ("large", 20.0)],
        );
        let call = |free: f64| {
            branch_admission(
                &book(8),
                &manifest,
                "large",
                free,
                FLOOR_GB,
                CAP,
                &BTreeMap::new(),
            )
        };

        let admitted = call(FLOOR_GB + 20.0 + 2.0);
        assert_admitted(&admitted);
        assert_eq!(admitted.cost_gb, 20.0);
        assert_refused_naming(&call(FLOOR_GB + 20.0 + 1.0), "disk");
    }

    #[test]
    fn admission_sums_the_growth_of_every_live_branch() {
        let manifest = manifest_of(
            "tree-1",
            vec![
                branch("a", "building", CORE, &[], None),
                branch("b", "fixing", CORE, &[], None),
            ],
            &[],
        );
        let sizes = [("a", SEED_GB - 2.0)];
        let enough = FLOOR_GB + SEED_GB + 2.0 + SEED_GB;

        assert_admitted(&admit(&manifest, enough, &sizes));
        assert_refused_naming(&admit(&manifest, enough - 1.0, &sizes), "disk");
    }

    #[test]
    fn admission_counts_growth_for_every_state_that_can_still_grow() {
        for state in ["open", "building", "gating", "red", "fixing"] {
            let manifest = manifest_of("tree-1", vec![branch("a", state, CORE, &[], None)], &[]);

            let admission = admit(&manifest, FLOOR_GB + SEED_GB, &[]);

            assert!(!admission.admit, "{state}: {admission:?}");
        }
    }

    #[test]
    fn admission_reserves_no_growth_for_a_branch_that_has_already_built() {
        for state in ["green", "reviewing"] {
            let manifest = manifest_of("tree-1", vec![branch("a", state, CORE, &[], None)], &[]);

            assert_admitted(&admit(&manifest, FLOOR_GB + SEED_GB, &[]));
        }
    }

    /// Per `compute_budget`: `parked` and `queued` are not in `OPEN_STATES`, so like `merged` and
    /// `dropped` they neither grow nor take a slot.
    #[test]
    fn admission_counts_no_growth_for_a_branch_that_is_not_live() {
        for state in NOT_LIVE_STATES {
            let manifest = manifest_of("tree-1", vec![branch("a", state, CORE, &[], None)], &[]);

            assert_admitted(&admit(&manifest, FLOOR_GB + SEED_GB, &[]));
        }
    }

    #[test]
    fn admission_counts_no_growth_for_a_docs_branch_in_any_state() {
        for state in ["queued", "building", "done", "dropped"] {
            let manifest = manifest_of("tree-1", vec![branch("a", state, DOCS, &[], None)], &[]);

            assert_admitted(&admit(&manifest, FLOOR_GB + SEED_GB, &[]));
        }
    }

    #[test]
    fn the_root_branch_is_charged_no_growth() {
        let manifest = manifest_of(
            "tree-1",
            vec![branch("root", "building", CORE, &[], None)],
            &[(CORE, SEED_GB)],
        );

        let admission = admit(&manifest, 29.0, &[]);

        assert_admitted(&admission);
    }

    #[test]
    fn a_live_branch_beside_the_root_is_still_charged_growth() {
        let manifest = manifest_of(
            "tree-1",
            vec![
                branch("root", "building", CORE, &[], None),
                branch("api", "building", CORE, &[], None),
            ],
            &[(CORE, SEED_GB)],
        );

        let admission = admit(&manifest, 29.0, &[]);

        assert_refused_naming(&admission, "disk");
    }

    // ----- branch_admission: cap, book, docs -----

    fn live_branches(count: usize, state: &str, layer: &str) -> Vec<Branch> {
        (0..count)
            .map(|index| branch(&format!("b{index}"), state, layer, &[], None))
            .collect()
    }

    #[test]
    fn admission_refuses_at_the_cap_naming_max_live_branches() {
        let manifest = manifest_of("tree-1", live_branches(CAP, "building", CORE), &[]);

        let admission = admit(&manifest, PLENTY_GB, &[]);

        assert_refused_naming(&admission, "max_live_branches");
    }

    #[test]
    fn a_branch_waiting_out_a_gate_load_backoff_holds_no_slot() {
        let until = (chrono::Utc::now() + chrono::Duration::minutes(10)).to_rfc3339();
        let mut branches = live_branches(CAP, "gating", CORE);
        branches[0]
            .extra
            .insert(super::super::retry::GATE_LOAD_WAITS.to_owned(), json!(1));
        branches[0].extra.insert(
            super::super::retry::GATE_BACKOFF_UNTIL.to_owned(),
            json!(until),
        );
        let manifest = manifest_of("tree-1", branches, &[]);

        assert_admitted(&admit(&manifest, PLENTY_GB, &[]));
    }

    #[test]
    fn admission_admits_one_below_the_cap() {
        let manifest = manifest_of("tree-1", live_branches(CAP - 1, "building", CORE), &[]);

        assert_admitted(&admit(&manifest, PLENTY_GB, &[]));
    }

    #[test]
    fn a_vip_tree_is_read_from_the_manifest_priority_flag() {
        let mut manifest = manifest_of("tree-1", Vec::new(), &[]);
        assert!(!super::is_vip(&manifest));
        manifest
            .extra
            .insert("priority".to_owned(), serde_json::json!(true));
        assert!(super::is_vip(&manifest));
    }

    #[test]
    fn a_vip_branch_is_admitted_at_the_global_cap_and_refused_over_the_vip_cap() {
        use crate::tree_job::slots::{apply_vip_cap, vip_cap_from_yaml};
        let third = manifest_of("tree-3", Vec::new(), &[]);
        // Nine shared leaves are live, but none is a VIP leaf: the shared cap is not consulted.
        assert!(apply_vip_cap(admit(&third, PLENTY_GB, &[]), CORE, 0, 4).admit);
        let refused = apply_vip_cap(admit(&third, PLENTY_GB, &[]), CORE, 4, 4);
        assert!(!refused.admit);
        assert!(refused.waitable);
        assert!(refused.reasons[0].starts_with("max_live_vip:"));
        assert_eq!(
            vip_cap_from_yaml(
                "tree:
  max_live_vip: 2
"
            ),
            2
        );
        assert_eq!(
            vip_cap_from_yaml(
                "tree:
  floor_gb: 0
"
            ),
            4
        );
    }

    #[test]
    fn a_global_count_over_two_trees_blocks_a_third_trees_branch() {
        let one = manifest_of("tree-1", live_branches(2, "building", CORE), &[]);
        let two = manifest_of("tree-2", live_branches(2, "gating", CORE), &[]);
        let live = slot_holding_branches(&one) + slot_holding_branches(&two);
        let third = manifest_of("tree-3", Vec::new(), &[]);

        // Alone, the third tree is far below its own per-tree cap.
        assert_admitted(&admit(&third, PLENTY_GB, &[]));
        let admission = apply_global_cap(admit(&third, PLENTY_GB, &[]), CORE, live, 4);

        assert_eq!(live, 4);
        assert_refused_naming(&admission, "max_live_branches_global");
        // A wait: a leaf of another tree that ends frees it.
        assert!(admission.waitable);
        assert!(admission.reasons[0].starts_with("max_live_branches_global:"));
    }

    #[test]
    fn a_per_tree_cap_refusal_is_a_wait_with_or_without_the_global_cap() {
        let full = manifest_of("tree-1", live_branches(CAP, "building", CORE), &[]);

        let per_tree = admit(&full, PLENTY_GB, &[]);
        assert!(!per_tree.admit);
        assert!(per_tree.waitable);
        let admission = apply_global_cap(per_tree, CORE, 9, 4);

        assert!(!admission.admit);
        assert!(admission.waitable);
    }

    /// An orchestrator that only waits on its children holds no slot of its own tree's cap, or at
    /// a cap of 1 its queued child would wait on it for ever. The root's children name no parent.
    #[test]
    fn a_parent_waiting_on_its_children_leaves_the_per_tree_slot_free() {
        let at_cap_one = |manifest: &Manifest| {
            branch_admission(
                &book(8),
                manifest,
                CORE,
                PLENTY_GB,
                FLOOR_GB,
                1,
                &BTreeMap::new(),
            )
        };
        let root = || branch(ROOT_BRANCH, "building", CORE, &[], None);

        let queued_child = manifest_of(
            "tree-1",
            vec![root(), branch("kid", "queued", CORE, &[], None)],
            &[],
        );
        assert_admitted(&at_cap_one(&queued_child));

        let mut pending_child = manifest_of("tree-1", vec![root()], &[]);
        pending_child.extra.insert(
            "pending_starts".to_owned(),
            serde_json::json!({ "kid": {} }),
        );
        assert_admitted(&at_cap_one(&pending_child));

        let mut nested = manifest_of(
            "tree-1",
            vec![root(), branch("orch", "building", CORE, &[], None)],
            &[],
        );
        nested.extra.insert(
            "pending_starts".to_owned(),
            serde_json::json!({ "kid": { "parent": "orch" } }),
        );
        assert_admitted(&at_cap_one(&nested));

        // A child that runs still takes the slot.
        let running_child = manifest_of(
            "tree-1",
            vec![root(), branch("kid", "building", CORE, &[], None)],
            &[],
        );
        assert_refused_naming(&at_cap_one(&running_child), "max_live_branches");
    }

    #[test]
    fn the_global_cap_admits_below_it_and_never_touches_docs() {
        let third = manifest_of("tree-3", Vec::new(), &[]);

        assert_admitted(&apply_global_cap(admit(&third, PLENTY_GB, &[]), CORE, 3, 4));
        let docs = branch_admission(&book(8), &third, DOCS, 0.0, FLOOR_GB, CAP, &BTreeMap::new());
        assert!(apply_global_cap(docs, DOCS, 9, 4).admit);
    }

    #[test]
    fn the_global_count_skips_the_root_and_queued_branches() {
        let mut branches = live_branches(2, "building", CORE);
        branches.push(branch(ROOT_BRANCH, "building", CORE, &[], None));
        branches.push(branch("waiting", "queued", CORE, &[], None));
        let manifest = manifest_of("tree-1", branches, &[]);

        assert_eq!(slot_holding_branches(&manifest), 2);
    }

    #[test]
    fn a_parent_with_only_queued_children_holds_no_slot() {
        let mut child = branch("kid", "queued", CORE, &[], None);
        child.parent = Some("orch".to_owned());
        let manifest = manifest_of(
            "tree-1",
            vec![branch("orch", "building", CORE, &[], None), child],
            &[],
        );

        assert_eq!(slot_holding_branches(&manifest), 0);
    }

    #[test]
    fn a_parent_with_only_a_pending_start_holds_no_slot() {
        let mut manifest = manifest_of(
            "tree-1",
            vec![branch("orch", "building", CORE, &[], None)],
            &[],
        );
        manifest.extra.insert(
            "pending_starts".to_owned(),
            serde_json::json!({ "kid": { "parent": "orch" } }),
        );

        assert_eq!(slot_holding_branches(&manifest), 0);
    }

    #[test]
    fn parked_red_and_waiting_leaves_hold_no_slot() {
        let mut branches = live_branches(1, "building", CORE);
        for (name, state) in [
            ("p", "parked"),
            ("r", "red"),
            ("g", "green"),
            ("v", "reviewing"),
        ] {
            branches.push(branch(name, state, CORE, &[], None));
        }
        let manifest = manifest_of("tree-1", branches, &[]);

        assert_eq!(slot_holding_branches(&manifest), 1);
    }

    #[tokio::test]
    async fn the_project_root_compares_after_normalising() {
        let state = test_state().await;
        seed_job(
            &state.pool,
            JOB,
            "open",
            live_branches(2, "building", CORE),
            &[],
        )
        .await;
        // Native separators, a trailing slash and (on Windows) another case of the same root.
        let mut spelled = project_root().replace('/', "\\").to_ascii_uppercase();
        spelled.push('\\');
        if !cfg!(windows) {
            spelled = project_root() + "/";
        }

        let live = project_live_branches(&state.pool, &spelled).await;

        assert_eq!(live, 2);
    }

    /// A run row with `status`, attached to node `node` as its current run.
    async fn give_node_a_run(pool: &SqlitePool, node: &str, status: &str) {
        let run = sqlx::query("INSERT INTO runs (prompt, status, created_at) VALUES ('p', ?, ?)")
            .bind(status)
            .bind(CREATED)
            .execute(pool)
            .await
            .unwrap()
            .last_insert_rowid();
        sqlx::query("UPDATE work_nodes SET run_id = ? WHERE id = ?")
            .bind(run.to_string())
            .bind(node)
            .execute(pool)
            .await
            .unwrap();
    }

    /// A verify ticket with one unit still queued; answers the ticket id.
    async fn in_flight_ticket(pool: &SqlitePool) -> i64 {
        use crate::verify::{runs, store as verify_store};
        let run = runs::enqueue(
            pool,
            &runs::Request {
                project_id: None,
                worktree: "wt".to_owned(),
                scope: "scope".to_owned(),
                origin: "test".to_owned(),
                origin_id: None,
                requested_by: "test".to_owned(),
                group_name: Some("core".to_owned()),
                kind: Some("test".to_owned()),
                argv: vec!["true".to_owned()],
                fingerprint: None,
                priority: 1,
                weight: 1,
                timeout_ms: 1000,
            },
            0,
        )
        .await
        .unwrap();
        let ticket = verify_store::insert_request(
            pool,
            &verify_store::NewRequest {
                project_id: "p",
                worktree: "wt",
                kind: "test",
                scope: "scope",
                base: None,
                priority: 1,
                caller: "test",
                note: None,
                unclaimed: &[],
            },
        )
        .await
        .unwrap();
        verify_store::set_plan(
            pool,
            ticket,
            &[verify_store::PlannedUnit {
                group: Some("core".to_owned()),
                argv: vec!["true".to_owned()],
                why: "test".to_owned(),
                fingerprint: None,
                cacheable: false,
                run_id: Some(run.id),
                cached_from: None,
                skipped: None,
            }],
        )
        .await
        .unwrap();
        ticket
    }

    #[tokio::test]
    async fn a_fixing_branch_with_no_live_run_and_no_ticket_holds_no_global_slot() {
        let state = test_state().await;
        let fixing = with_node(branch(BRANCH, "fixing", CORE, &[CODE_PATH], None), NODE);
        seed_job(&state.pool, JOB, "open", vec![fixing], &[]).await;
        // Its run ended: the node still names it, but the run is not live.
        give_node_a_run(&state.pool, NODE, "completed").await;

        let live = project_live_branches(&state.pool, &project_root()).await;

        assert_eq!(live, 0);
    }

    #[tokio::test]
    async fn a_building_branch_with_a_live_run_holds_a_global_slot() {
        let state = test_state().await;
        let building = with_node(branch(BRANCH, "building", CORE, &[CODE_PATH], None), NODE);
        seed_job(&state.pool, JOB, "open", vec![building], &[]).await;
        give_node_a_run(&state.pool, NODE, "running").await;

        let live = project_live_branches(&state.pool, &project_root()).await;

        assert_eq!(live, 1);
    }

    #[tokio::test]
    async fn a_gating_branch_with_a_queued_only_gate_holds_no_global_slot() {
        // The enqueued gate run has not started: it waits in the broker and consumes nothing.
        assert_eq!(live_with_gate_unit("queued").await, 0);
    }

    #[tokio::test]
    async fn a_gating_branch_with_a_running_gate_holds_a_global_slot() {
        assert_eq!(live_with_gate_unit("running").await, 1);
    }

    /// What the project counts for one gating leaf with no live run whose gate ticket's only unit
    /// has the `verify_runs` status `status`.
    async fn live_with_gate_unit(status: &str) -> usize {
        let state = test_state().await;
        let ticket = in_flight_ticket(&state.pool).await;
        sqlx::query("UPDATE verify_runs SET status = ?")
            .bind(status)
            .execute(&state.pool)
            .await
            .unwrap();
        let mut gating = with_node(branch(BRANCH, "gating", CORE, &[CODE_PATH], None), NODE);
        gating.extra.insert(
            "gate_ticket".to_owned(),
            json!({ "ticket": ticket, "head": "h" }),
        );
        seed_job(&state.pool, JOB, "open", vec![gating], &[]).await;
        // Its run ended, the gate is what still consumes capacity.
        give_node_a_run(&state.pool, NODE, "completed").await;

        project_live_branches(&state.pool, &project_root()).await
    }

    #[test]
    fn the_global_cap_knob_defaults_to_four_and_parses() {
        assert_eq!(global_cap_from_yaml(""), 4);
        assert_eq!(global_cap_from_yaml("tree:\n  max_live_branches: 9\n"), 4);
        assert_eq!(
            global_cap_from_yaml("tree:\n  max_live_branches_global: 7\n"),
            7
        );
        assert_eq!(global_cap("Z:/no/such/project"), 4);
    }

    #[test]
    fn admission_takes_the_cap_it_is_given() {
        let manifest = manifest_of("tree-1", live_branches(1, "building", CORE), &[]);

        let admission = branch_admission(
            &book(8),
            &manifest,
            CORE,
            PLENTY_GB,
            FLOOR_GB,
            1,
            &BTreeMap::new(),
        );

        assert_refused_naming(&admission, "max_live_branches");
    }

    #[test]
    fn the_root_branch_still_counts_against_the_cap() {
        let manifest = manifest_of(
            "tree-1",
            vec![branch("root", "building", CORE, &[], None)],
            &[(CORE, SEED_GB)],
        );

        let admission = branch_admission(
            &book(8),
            &manifest,
            CORE,
            PLENTY_GB,
            FLOOR_GB,
            1,
            &BTreeMap::new(),
        );

        assert_refused_naming(&admission, "max_live_branches");
    }

    #[test]
    fn admission_does_not_count_a_branch_that_is_not_live_towards_the_cap() {
        for state in NOT_LIVE_STATES {
            let manifest = manifest_of("tree-1", live_branches(CAP, state, CORE), &[]);

            assert_admitted(&admit(&manifest, PLENTY_GB, &[]));
        }
    }

    #[test]
    fn admission_does_not_count_a_docs_branch_towards_the_cap() {
        let manifest = manifest_of("tree-1", live_branches(CAP, "building", DOCS), &[]);

        assert_admitted(&admit(&manifest, PLENTY_GB, &[]));
    }

    #[test]
    fn admission_refuses_when_the_book_has_no_free_slot() {
        let manifest = manifest_of("tree-1", Vec::new(), &[]);
        let full = book(1);
        full.request(1, "gate", 1);

        let admission = branch_admission(
            &full,
            &manifest,
            CORE,
            PLENTY_GB,
            FLOOR_GB,
            CAP,
            &BTreeMap::new(),
        );

        assert_refused_naming(&admission, "slot");
    }

    #[test]
    fn admission_always_admits_a_docs_layer() {
        let manifest = manifest_of("tree-1", live_branches(CAP, "building", CORE), &[]);
        let full = book(1);
        full.request(1, "gate", 1);

        let admission =
            branch_admission(&full, &manifest, DOCS, 0.0, FLOOR_GB, CAP, &BTreeMap::new());

        assert_admitted(&admission);
        assert_eq!(admission.cost_gb, 0.0);
    }

    // ----- overlap_outside_base_chain -----

    fn holder(name: &str, base: Option<&str>) -> Branch {
        branch(name, "building", CORE, &[CODE_PATH], base)
    }

    fn overlap(manifest: &Manifest, base: Option<&str>) -> Option<String> {
        overlap_outside_base_chain(manifest, &strings(&[CODE_PATH]), base, None)
    }

    #[test]
    fn overlap_with_the_base_is_exempt() {
        let manifest = manifest_of("tree-1", vec![holder("a", None)], &[]);

        assert_eq!(overlap(&manifest, Some("a")), None);
    }

    #[test]
    fn overlap_with_the_base_of_the_base_is_exempt() {
        let manifest = manifest_of(
            "tree-1",
            vec![holder("grand", None), holder("parent", Some("grand"))],
            &[],
        );

        assert_eq!(overlap(&manifest, Some("parent")), None);
    }

    #[test]
    fn overlap_with_a_stranger_names_it() {
        let manifest = manifest_of("tree-1", vec![holder("z", None)], &[]);

        assert_eq!(overlap(&manifest, None), Some("z".to_owned()));
    }

    /// `overlapping_branch` answers only the first overlap by name, so filtering its answer against
    /// the chain would see `a`, exempt it, and let `z` through.
    #[test]
    fn overlap_finds_the_stranger_behind_a_chain_branch_that_sorts_first() {
        let manifest = manifest_of("tree-1", vec![holder("a", None), holder("z", None)], &[]);
        let paths = strings(&[CODE_PATH]);
        assert_eq!(
            crate::tree_job::engine::overlapping_branch(&manifest, &paths),
            Some("a".to_owned())
        );

        assert_eq!(overlap(&manifest, Some("a")), Some("z".to_owned()));
    }

    #[test]
    fn overlap_does_not_exempt_a_sibling_on_the_same_base() {
        let manifest = manifest_of(
            "tree-1",
            vec![holder("base", None), holder("sibling", Some("base"))],
            &[],
        );

        assert_eq!(overlap(&manifest, Some("base")), Some("sibling".to_owned()));
    }

    #[test]
    fn overlap_walk_terminates_on_a_cycle_and_still_finds_a_stranger() {
        let manifest = manifest_of(
            "tree-1",
            vec![
                holder("a", Some("b")),
                holder("b", Some("a")),
                holder("z", None),
            ],
            &[],
        );

        let found = within_five_seconds(move || overlap(&manifest, Some("a")));

        assert_eq!(found, Some("z".to_owned()));
    }

    #[test]
    fn overlap_walk_terminates_on_a_branch_based_on_itself() {
        let manifest = manifest_of("tree-1", vec![holder("a", Some("a"))], &[]);

        let found = within_five_seconds(move || overlap(&manifest, Some("a")));

        assert_eq!(found, None);
    }

    #[test]
    fn overlap_with_an_unknown_base_exempts_nothing() {
        let manifest = manifest_of("tree-1", vec![holder("a", None)], &[]);

        assert_eq!(overlap(&manifest, Some("ghost")), Some("a".to_owned()));
    }

    #[test]
    fn overlap_keeps_the_chain_up_to_a_base_that_names_a_missing_branch() {
        let manifest = manifest_of("tree-1", vec![holder("a", Some("ghost"))], &[]);

        assert_eq!(overlap(&manifest, Some("a")), None);
    }

    #[test]
    fn overlap_with_no_base_exempts_nothing() {
        let manifest = manifest_of("tree-1", vec![holder("a", None)], &[]);

        assert_eq!(overlap(&manifest, None), Some("a".to_owned()));
    }

    #[test]
    fn overlap_ignores_a_branch_that_released_its_paths() {
        for state in ["merged", "dropped"] {
            let manifest = manifest_of(
                "tree-1",
                vec![branch("a", state, CORE, &[CODE_PATH], None)],
                &[],
            );

            assert_eq!(overlap(&manifest, None), None, "{state}");
        }
    }

    #[test]
    fn overlap_ignores_paths_that_do_not_overlap() {
        let manifest = manifest_of(
            "tree-1",
            vec![branch("a", "building", CORE, &[OTHER_CODE_PATH], None)],
            &[],
        );

        assert_eq!(overlap(&manifest, None), None);
    }

    fn child_overlap(manifest: &Manifest, parent: &str) -> Option<String> {
        overlap_outside_base_chain(manifest, &strings(&[CODE_PATH]), None, Some(parent))
    }

    fn waiting_holder(name: &str, base: &str) -> Branch {
        branch(name, "queued", CORE, &[CODE_PATH], Some(base))
    }

    #[test]
    fn overlap_exempts_a_queued_holder_waiting_for_the_parent() {
        let manifest = manifest_of(
            "tree-1",
            vec![holder("parent", None), waiting_holder("later", "parent")],
            &[],
        );

        assert_eq!(child_overlap(&manifest, "parent"), None);
    }

    #[test]
    fn overlap_exempts_a_queued_holder_waiting_for_the_parent_through_its_base() {
        let manifest = manifest_of(
            "tree-1",
            vec![
                holder("parent", None),
                branch("mid", "queued", CORE, &[OTHER_CODE_PATH], Some("parent")),
                waiting_holder("later", "mid"),
            ],
            &[],
        );

        assert_eq!(child_overlap(&manifest, "parent"), None);
    }

    #[test]
    fn overlap_with_a_started_holder_based_on_the_parent_names_it() {
        let manifest = manifest_of(
            "tree-1",
            vec![holder("parent", None), holder("later", Some("parent"))],
            &[],
        );

        assert_eq!(child_overlap(&manifest, "parent"), Some("later".to_owned()));
    }

    #[test]
    fn overlap_with_a_queued_holder_on_an_unrelated_base_names_it() {
        let manifest = manifest_of(
            "tree-1",
            vec![
                holder("parent", None),
                branch("other", "building", CORE, &[OTHER_CODE_PATH], None),
                waiting_holder("later", "other"),
            ],
            &[],
        );

        assert_eq!(child_overlap(&manifest, "parent"), Some("later".to_owned()));
    }

    #[test]
    fn overlap_with_a_queued_holder_behind_a_merged_base_names_it() {
        let manifest = manifest_of(
            "tree-1",
            vec![
                holder("parent", None),
                branch("mid", "merged", CORE, &[OTHER_CODE_PATH], Some("parent")),
                waiting_holder("later", "mid"),
            ],
            &[],
        );

        assert_eq!(child_overlap(&manifest, "parent"), Some("later".to_owned()));
    }

    // ----- POST /trees -----

    #[tokio::test]
    async fn post_trees_opens_a_root_saves_the_job_and_links_the_node() {
        let state = test_state().await;
        let app = app(&state);

        let response = post(&app, "/trees", tree_body(JOB)).await;

        assert_first_call(&response);
        let body = &response.1;
        assert_eq!(body["id"], json!(JOB));
        assert_eq!(body["state"], json!("root_pending")); // no repository, so the root run cannot start
        let root_node_id = body["root_node_id"].as_str().expect("a root node id");
        let job = loaded(&state.pool, JOB).await;
        assert_eq!(job.root_node_id, root_node_id);
        assert_eq!(job.goal, "Ship it");
        assert_eq!(job.feature_branch.as_deref(), Some("feat/tree"));
        assert_eq!(job.state, "open");
        assert_eq!(job.manifest.tree_id, JOB);
        assert_eq!(job.manifest.goal, "Ship it");
        assert_eq!(job.manifest.feature_branch, "feat/tree");
        assert_eq!(job.manifest.project_root, project_root());
        let (kind, depth, root_id, tree_job_id): (String, i64, String, Option<String>) =
            sqlx::query_as("SELECT kind, depth, root_id, tree_job_id FROM work_nodes WHERE id = ?")
                .bind(root_node_id)
                .fetch_one(&state.pool)
                .await
                .unwrap();
        assert_eq!(kind, "root");
        assert_eq!(depth, 0);
        assert_eq!(root_id, root_node_id);
        assert_eq!(tree_job_id.as_deref(), Some(JOB));
    }

    /// The Claude Code session that launched the tree lands on the root node's
    /// `launching_session_id`; a value that is not a plain session id is dropped.
    #[tokio::test]
    async fn post_trees_records_the_launching_session_on_the_root() {
        let state = test_state().await;
        let app = app(&state);
        let mut body = tree_body(JOB);
        body["launching_session_id"] = json!("sess-9");
        let response = post(&app, "/trees", body).await;
        let root = response.1["root_node_id"]
            .as_str()
            .expect("a root")
            .to_owned();

        let mut bad = tree_body("job-bad-session");
        bad["launching_session_id"] = json!("not a session id!");
        let bad_response = post(&app, "/trees", bad).await;
        let bad_root = bad_response.1["root_node_id"]
            .as_str()
            .expect("a root")
            .to_owned();

        let stored = |id: String| {
            let pool = state.pool.clone();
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
        assert_eq!(stored(root).await.as_deref(), Some("sess-9"));
        assert_eq!(stored(bad_root).await, None);
    }

    #[tokio::test]
    async fn post_trees_keeps_the_optional_fields() {
        let state = test_state().await;
        let mut body = tree_body(JOB);
        body["project_id"] = json!("project-1");
        body["contract"] = json!("the contract");
        body["dirty_owner_files"] = json!(["notes.txt"]);

        let response = post(&app(&state), "/trees", body).await;

        assert_first_call(&response);
        let job = loaded(&state.pool, JOB).await;
        assert_eq!(job.project_id.as_deref(), Some("project-1"));
        assert_eq!(job.contract.as_deref(), Some("the contract"));
        assert_eq!(job.manifest.dirty_owner_files, strings(&["notes.txt"]));
    }

    #[tokio::test]
    async fn an_invalid_engine_in_the_tree_body_is_a_400() {
        let state = test_state().await;
        let mut body = tree_body(JOB);
        body["engine"] = json!("no-such-engine");

        let response = post(&app(&state), "/trees", body).await;

        assert_error_naming(&response, StatusCode::BAD_REQUEST, "engine");
        let nodes: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM work_nodes")
            .fetch_one(&state.pool)
            .await
            .unwrap();
        assert_eq!(nodes, 0, "a refused body opens no node");
    }

    #[tokio::test]
    async fn the_engine_survives_a_relaunch() {
        let state = test_state().await;
        let app = app(&state);
        let mut body = tree_body(JOB);
        body["engine"] = json!({"leaf": "codex"});
        assert_first_call(&post(&app, "/trees", body.clone()).await);

        let stored = loaded(&state.pool, JOB)
            .await
            .manifest
            .extra
            .get("engine")
            .cloned();
        let map: crate::engines::choice::RoleMap =
            serde_json::from_value(stored.expect("the engine is stored")).unwrap();
        assert!(!map.empty());
        assert_eq!(
            map.leaf,
            Some(crate::engines::choice::EngineSpec::Short("codex".into()))
        );
        // A replay answers with the stored job and leaves the stored map as it was.
        assert_replayed(&post(&app, "/trees", body).await);
        let again = loaded(&state.pool, JOB)
            .await
            .manifest
            .extra
            .get("engine")
            .cloned();
        assert_eq!(
            serde_json::from_value::<crate::engines::choice::RoleMap>(again.unwrap())
                .unwrap()
                .leaf,
            map.leaf
        );

        // An empty map stores nothing.
        let mut empty = tree_body("tree-empty");
        empty["engine"] = json!({});
        assert_first_call(&post(&app, "/trees", empty).await);
        assert!(
            !loaded(&state.pool, "tree-empty")
                .await
                .manifest
                .extra
                .contains_key("engine")
        );
    }

    #[tokio::test]
    async fn post_trees_reads_null_optional_fields_as_absent() {
        let state = test_state().await;
        let mut body = tree_body(JOB);
        body["contract"] = Value::Null;
        body["dirty_owner_files"] = Value::Null;

        let response = post(&app(&state), "/trees", body).await;

        assert_first_call(&response);
        let job = loaded(&state.pool, JOB).await;
        assert_eq!(job.contract, None);
        assert!(job.manifest.dirty_owner_files.is_empty());
    }

    #[tokio::test]
    async fn post_trees_replay_returns_the_same_job_and_opens_no_second_root() {
        let state = test_state().await;
        let app = app(&state);
        let first = post(&app, "/trees", tree_body(JOB)).await;
        let added = post(
            &app,
            &branches_uri(JOB),
            docs_branch_body("notes", &[SHARED]),
        )
        .await;
        assert_first_call(&added);

        let replay = post(&app, "/trees", tree_body(JOB)).await;

        assert_replayed(&replay);
        assert_eq!(replay.1["id"], json!(JOB));
        assert_eq!(replay.1["root_node_id"], first.1["root_node_id"]);
        assert_eq!(replay.1["state"], json!("root_pending"));
        assert_eq!(job_rows(&state.pool).await, 1);
        assert_eq!(node_rows(&state.pool).await, 1);
        // A replay must not rewrite the job from the request body.
        assert!(
            loaded(&state.pool, JOB)
                .await
                .manifest
                .branches
                .contains_key("notes")
        );
    }

    #[tokio::test]
    async fn post_trees_refuses_a_feature_branch_in_its_own_ref_namespace() {
        let state = test_state().await;
        let app = app(&state);
        let under = format!("tree/{JOB}/x");
        let exact = format!("tree/{JOB}");
        let full = format!("refs/heads/tree/{JOB}");
        for branch in ["tree", exact.as_str(), under.as_str(), full.as_str()] {
            let mut body = tree_body(JOB);
            body["feature_branch"] = json!(branch);

            let refused = post(&app, "/trees", body).await;

            assert_error_naming(&refused, StatusCode::UNPROCESSABLE_ENTITY, "feature_branch");
        }
        assert_eq!(job_rows(&state.pool).await, 0);
        assert_eq!(node_rows(&state.pool).await, 0);

        let mut other = tree_body(JOB);
        other["feature_branch"] = json!("tree/other");
        assert_eq!(post(&app, "/trees", other).await.0, StatusCode::OK);
        // A replay of an existing job answers as before, whatever branch its body names.
        let mut again = tree_body(JOB);
        again["feature_branch"] = json!(exact);
        assert_replayed(&post(&app, "/trees", again).await);
    }

    async fn stored_launch_fields(pool: &SqlitePool, id: &str) -> (Option<String>, Option<String>) {
        sqlx::query_as("SELECT title, purpose FROM tree_jobs WHERE id = ?")
            .bind(id)
            .fetch_one(pool)
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn post_trees_without_a_title_is_refused_with_422_naming_the_field() {
        let state = test_state().await;
        let mut body = tree_body(JOB);
        body.as_object_mut().unwrap().remove("title");

        let (status, answer) = post(&app(&state), "/trees", body).await;

        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{answer}");
        let error = answer["error"].as_str().unwrap();
        assert!(
            error.contains("title") && !error.contains("purpose"),
            "{error}"
        );
        assert_eq!(job_rows(&state.pool).await, 0);
    }

    #[tokio::test]
    async fn post_trees_without_a_purpose_is_refused_with_422_naming_the_field() {
        let state = test_state().await;
        let mut body = tree_body(JOB);
        body["purpose"] = json!("   ");

        let (status, answer) = post(&app(&state), "/trees", body).await;

        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{answer}");
        let error = answer["error"].as_str().unwrap();
        assert!(
            error.contains("purpose") && !error.contains("title"),
            "{error}"
        );
        assert_eq!(job_rows(&state.pool).await, 0);
    }

    #[tokio::test]
    async fn post_trees_refuses_a_title_or_purpose_over_its_limit() {
        let state = test_state().await;
        let mut body = tree_body(JOB);
        body["title"] = json!("t".repeat(LAUNCH_TITLE_MAX + 1));
        body["purpose"] = json!("p".repeat(LAUNCH_PURPOSE_MAX + 1));

        let (status, answer) = post(&app(&state), "/trees", body).await;

        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{answer}");
        let error = answer["error"].as_str().unwrap();
        assert!(
            error.contains("title") && error.contains("purpose"),
            "{error}"
        );
    }

    #[tokio::test]
    async fn post_trees_stores_trimmed_title_and_purpose_and_a_launched_fact() {
        let state = test_state().await;
        let mut body = tree_body(JOB);
        body["title"] = json!("  Ship it  ");

        let response = post(&app(&state), "/trees", body).await;

        assert_first_call(&response);
        let (title, purpose) = stored_launch_fields(&state.pool, JOB).await;
        assert_eq!(title.as_deref(), Some("Ship it"));
        assert_eq!(
            purpose.as_deref(),
            Some("Gets the thing shipped so people can use it.")
        );
        let facts = crate::tree_journal::list_tree(&state.pool, JOB)
            .await
            .unwrap();
        assert_eq!(
            facts
                .iter()
                .filter(|fact| fact.kind == crate::tree_journal::Kind::Launched)
                .count(),
            1
        );
    }

    #[tokio::test]
    async fn post_trees_replay_of_a_job_launched_without_the_fields_is_not_refused() {
        let state = test_state().await;
        let app = app(&state);
        assert_first_call(&post(&app, "/trees", tree_body(JOB)).await);
        // As a job launched before the columns were filled.
        sqlx::query("UPDATE tree_jobs SET title = NULL, purpose = NULL WHERE id = ?")
            .bind(JOB)
            .execute(&state.pool)
            .await
            .unwrap();
        let mut old = tree_body(JOB);
        old.as_object_mut().unwrap().remove("title");
        old.as_object_mut().unwrap().remove("purpose");

        let replay = post(&app, "/trees", old).await;

        assert_replayed(&replay);
        assert_eq!(stored_launch_fields(&state.pool, JOB).await, (None, None));
        // The status route tolerates the NULL columns.
        let status = get(&app, &format!("/trees/{JOB}")).await;
        assert_eq!(status.0, StatusCode::OK);
        assert!(status.1["title"].is_null() && status.1["purpose"].is_null());
    }

    #[tokio::test]
    async fn post_trees_replay_keeps_the_stored_fields_whatever_the_body_says() {
        let state = test_state().await;
        let app = app(&state);
        assert_first_call(&post(&app, "/trees", tree_body(JOB)).await);
        let mut again = tree_body(JOB);
        again["title"] = json!("Another title");

        assert_replayed(&post(&app, "/trees", again).await);

        let (title, _) = stored_launch_fields(&state.pool, JOB).await;
        assert_eq!(title.as_deref(), Some("Ship the thing"));
    }

    #[tokio::test]
    async fn post_trees_refuses_a_missing_or_null_required_field_with_400() {
        let state = test_state().await;
        let app = app(&state);

        for field in ["id", "goal", "feature_branch", "project_root"] {
            let mut absent = tree_body(JOB);
            absent.as_object_mut().unwrap().remove(field);
            let mut null = tree_body(JOB);
            null[field] = Value::Null;

            for body in [absent, null] {
                let response = post(&app, "/trees", body).await;

                assert_error_naming(&response, StatusCode::BAD_REQUEST, field);
            }
        }
        assert_eq!(job_rows(&state.pool).await, 0);
        assert_eq!(node_rows(&state.pool).await, 0);
    }

    #[tokio::test]
    async fn post_trees_refuses_malformed_json_with_400() {
        let state = test_state().await;

        let response = post_raw(&app(&state), "/trees", "{not json").await;

        assert_error(&response, StatusCode::BAD_REQUEST);
        assert_eq!(job_rows(&state.pool).await, 0);
    }

    // ----- POST /trees: the root run and the landing mode -----

    /// A temp git repository with one commit on `master` and a zero disk floor. The root branch is
    /// still charged its seed cost; what admits it whatever the disk holds is the test build's
    /// fixed free disk (`open::free_disk_gb`).
    struct Repo {
        _container: tempfile::TempDir,
        path: std::path::PathBuf,
    }

    impl Repo {
        fn new() -> Repo {
            let container = space_free_tempdir("tree-post-");
            let path = container.path().join("repo");
            initialize_repo(&path);
            let repo = Repo {
                _container: container,
                path,
            };
            // `initialize_repo` takes the machine's `init.defaultBranch`.
            repo.git(&["branch", "-M", "master"]);
            let dir = repo.path.join(".nucleos/workflow");
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join("speed.yaml"), "tree:\n  floor_gb: 0\n").unwrap();
            repo
        }

        fn root(&self) -> String {
            self.path.to_string_lossy().replace('\\', "/")
        }

        fn git(&self, args: &[&str]) -> String {
            let output = std::process::Command::new("git")
                .arg("-C")
                .arg(&self.path)
                .args(args)
                .output()
                .expect("git should start");
            assert!(
                output.status.success(),
                "git {args:?} failed: {}",
                String::from_utf8_lossy(&output.stderr)
            );
            String::from_utf8_lossy(&output.stdout).trim().to_owned()
        }

        fn has_ref(&self, branch: &str) -> bool {
            !self
                .git(&["for-each-ref", &format!("refs/heads/{branch}")])
                .is_empty()
        }
    }

    fn repo_tree_body(id: &str, repo: &Repo) -> Value {
        let mut body = tree_body(id);
        body["project_root"] = json!(repo.root());
        body
    }

    /// The run id a launch stored under `key` for `node`, which is what makes the launch replay-safe.
    async fn stored_launch_result(pool: &SqlitePool, node: &str, key: &str) -> Option<String> {
        let stored: Option<Option<String>> =
            sqlx::query_scalar("SELECT result FROM tree_transitions WHERE node_id = ? AND key = ?")
                .bind(node)
                .bind(key)
                .fetch_optional(pool)
                .await
                .unwrap();
        stored.flatten()
    }

    async fn feed_lines_naming(pool: &SqlitePool, word: &str) -> Vec<String> {
        sqlx::query_scalar("SELECT summary FROM feed WHERE summary LIKE ?")
            .bind(format!("%{word}%"))
            .fetch_all(pool)
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn post_tree_opens_the_root_worktree_binds_the_root_node_and_starts_one_run() {
        let state = test_state().await;
        let repo = Repo::new();

        let response = post(&app(&state), "/trees", repo_tree_body(JOB, &repo)).await;

        assert_first_call(&response);
        let job = loaded(&state.pool, JOB).await;
        let root_branch = job.manifest.branches.get("root").expect("a root branch");
        assert_eq!(
            root_branch.node_id.as_deref(),
            Some(job.root_node_id.as_str())
        );
        assert!(
            repo.path.join(".claude/worktrees/job-1-root").is_dir(),
            "the root worktree is missing"
        );
        assert!(
            repo.has_ref("tree/job-1/root"),
            "the root git branch is missing"
        );
        assert_eq!(run_rows(&state.pool).await, 1);
        let run_id = node_run_id(&state.pool, &job.root_node_id)
            .await
            .expect("the root node links its run");
        assert_eq!(
            stored_launch_result(&state.pool, &job.root_node_id, "root-job-1")
                .await
                .as_deref(),
            Some(run_id.as_str()),
            "the launch is stored under the key root-<tree id>"
        );
    }

    #[tokio::test]
    async fn post_tree_replay_starts_no_second_run() {
        let state = test_state().await;
        let app = app(&state);
        let repo = Repo::new();
        let first = post(&app, "/trees", repo_tree_body(JOB, &repo)).await;
        assert_first_call(&first);
        let run = node_run_id(&state.pool, first.1["root_node_id"].as_str().unwrap()).await;

        let replay = post(&app, "/trees", repo_tree_body(JOB, &repo)).await;

        assert_replayed(&replay);
        assert_eq!(run_rows(&state.pool).await, 1);
        assert_eq!(
            node_run_id(&state.pool, replay.1["root_node_id"].as_str().unwrap()).await,
            run
        );
        assert_eq!(
            repo.git(&["worktree", "list", "--porcelain"])
                .matches("worktree ")
                .count(),
            2
        );
    }

    /// No git repository at `project_root`: the worktree cannot be made, so no run starts, but the
    /// job exists and says why in the feed.
    #[tokio::test]
    async fn post_tree_start_failure_keeps_the_job_open_and_leaves_a_feed_line() {
        let state = test_state().await;

        let response = post(&app(&state), "/trees", tree_body(JOB)).await;

        assert_first_call(&response);
        assert_eq!(
            response.1["state"],
            json!("root_pending"),
            "{:?}",
            response.1
        );
        assert!(
            response.1["reason"]
                .as_str()
                .is_some_and(|reason| !reason.is_empty()),
            "the pending answer carries no reason: {:?}",
            response.1
        );
        let job = loaded(&state.pool, JOB).await;
        assert_eq!(job.state, "open");
        assert_eq!(run_rows(&state.pool).await, 0);
        assert_eq!(node_run_id(&state.pool, &job.root_node_id).await, None);
        assert!(
            !feed_lines_naming(&state.pool, JOB).await.is_empty(),
            "the failed start left no feed line naming the job"
        );
    }

    /// Rewrites the project's disk floor, which is what admission of the root worktree reads.
    fn set_floor(repo: &Repo, gb: u64) {
        std::fs::write(
            repo.path.join(".nucleos/workflow/speed.yaml"),
            format!("tree:\n  floor_gb: {gb}\n"),
        )
        .unwrap();
    }

    /// A repository whose floor no disk can meet, so the root worktree is refused.
    fn refusing_repo() -> Repo {
        let repo = Repo::new();
        set_floor(&repo, 1_000_000_000);
        repo
    }

    fn pending_reason(response: &(StatusCode, Value)) -> String {
        response.1["reason"]
            .as_str()
            .unwrap_or_else(|| panic!("no reason in {:?}", response.1))
            .to_owned()
    }

    #[tokio::test]
    async fn post_tree_admission_refused_answers_root_pending_with_the_reason() {
        let state = test_state().await;
        let repo = refusing_repo();

        let response = post(&app(&state), "/trees", repo_tree_body(JOB, &repo)).await;

        assert_first_call(&response);
        assert_eq!(
            response.1["state"],
            json!("root_pending"),
            "{:?}",
            response.1
        );
        assert_eq!(response.1["replayed"], json!(false), "{:?}", response.1);
        assert!(
            pending_reason(&response).contains("floor"),
            "the reason does not name the floor: {:?}",
            response.1
        );
        let job = loaded(&state.pool, JOB).await;
        assert_eq!(job.state, "open");
        assert_eq!(run_rows(&state.pool).await, 0);
        assert!(
            !job.manifest.branches.contains_key("root"),
            "a refused start left a root branch"
        );
        assert!(
            !feed_lines_naming(&state.pool, JOB).await.is_empty(),
            "the refused start left no feed line naming the job"
        );
    }

    #[tokio::test]
    async fn post_tree_replay_of_a_root_pending_job_keeps_the_reason_and_opens_no_second_root() {
        let state = test_state().await;
        let app = app(&state);
        let repo = refusing_repo();
        let first = post(&app, "/trees", repo_tree_body(JOB, &repo)).await;
        assert_first_call(&first);

        let replay = post(&app, "/trees", repo_tree_body(JOB, &repo)).await;

        assert_replayed(&replay);
        assert_eq!(replay.1["state"], json!("root_pending"), "{:?}", replay.1);
        assert_eq!(pending_reason(&replay), pending_reason(&first));
        assert_eq!(run_rows(&state.pool).await, 0);
        let job = loaded(&state.pool, JOB).await;
        assert!(
            !job.manifest.branches.contains_key("root"),
            "the replay opened a root branch"
        );
    }

    #[tokio::test]
    async fn get_tree_shows_why_the_root_has_not_started() {
        let state = test_state().await;
        let app = app(&state);
        let repo = refusing_repo();
        let first = post(&app, "/trees", repo_tree_body(JOB, &repo)).await;
        assert_first_call(&first);

        let (status, body) = get(&app, &format!("/trees/{JOB}")).await;

        assert_eq!(status, StatusCode::OK, "{body:?}");
        assert!(
            body["root_start_failure"]
                .as_str()
                .is_some_and(|reason| reason.contains("floor")),
            "root_start_failure does not say why: {body:?}"
        );
    }

    #[tokio::test]
    async fn driver_retries_a_root_pending_job_once_the_disk_admits_it() {
        let state = test_state().await;
        let app = app(&state);
        let repo = refusing_repo();
        let first = post(&app, "/trees", repo_tree_body(JOB, &repo)).await;
        assert_first_call(&first);

        // Still refused: the retry starts nothing and the job stays pending.
        crate::tree_job::driver::advance_job(&state, JOB).await;
        assert_eq!(run_rows(&state.pool).await, 0);
        let (_, still) = get(&app, &format!("/trees/{JOB}")).await;
        assert!(
            still["root_start_failure"].is_string(),
            "the job left the pending state while still refused: {still:?}"
        );

        // The floor is lowered: the next retry starts the root exactly once.
        set_floor(&repo, 0);
        // An admission refusal backs the retry off; age the marker past that window.
        let mut pending = loaded(&state.pool, JOB).await;
        if let Some(marker) = pending
            .manifest
            .extra
            .get_mut(crate::tree_job::root_pending::MARKER)
        {
            marker["at"] = json!("2000-01-01T00:00:00+00:00");
        }
        store::update(&state.pool, &pending).await.expect("update");
        crate::tree_job::driver::advance_job(&state, JOB).await;

        assert_eq!(run_rows(&state.pool).await, 1);
        let job = loaded(&state.pool, JOB).await;
        let root_branch = job.manifest.branches.get("root").expect("a root branch");
        assert_eq!(
            root_branch.node_id.as_deref(),
            Some(job.root_node_id.as_str())
        );
        let run_id = node_run_id(&state.pool, &job.root_node_id)
            .await
            .expect("the root node links its run");
        assert_eq!(
            stored_launch_result(&state.pool, &job.root_node_id, "root-job-1")
                .await
                .as_deref(),
            Some(run_id.as_str())
        );
        let (_, started) = get(&app, &format!("/trees/{JOB}")).await;
        assert!(
            started["root_start_failure"].is_null(),
            "root_start_failure survived a successful start: {started:?}"
        );
        let replay = post(&app, "/trees", repo_tree_body(JOB, &repo)).await;
        assert_replayed(&replay);
        assert_eq!(replay.1["state"], json!("open"), "{:?}", replay.1);

        // A further pass starts no second run.
        crate::tree_job::driver::advance_job(&state, JOB).await;
        assert_eq!(run_rows(&state.pool).await, 1);
        assert_eq!(
            repo.git(&["worktree", "list", "--porcelain"])
                .matches("worktree ")
                .count(),
            2
        );
    }

    // ----- `after`: a tree that waits for another to land -----

    fn after_body(id: &str, pred: &str) -> Value {
        let mut body = tree_body(id);
        body["after"] = json!(pred);
        body
    }

    fn landed_extra() -> Vec<(&'static str, Value)> {
        vec![
            ("landing", json!("integration")),
            ("land_sha", json!("abc123")),
        ]
    }

    /// An open job of `project-0` on `branch`, the predecessor a test waits for.
    async fn seed_predecessor(pool: &SqlitePool, id: &str, branch: &str) {
        seed_job(pool, id, "open", vec![], &[]).await;
        let mut job = loaded(pool, id).await;
        job.project_id = Some("project-0".to_owned());
        job.feature_branch = Some(branch.to_owned());
        // `store::update` writes only state and manifest, so the two columns go in directly.
        sqlx::query("UPDATE tree_jobs SET project_id = ?, feature_branch = ? WHERE id = ?")
            .bind(&job.project_id)
            .bind(&job.feature_branch)
            .bind(id)
            .execute(pool)
            .await
            .unwrap();
    }

    /// Ends a stored job the way the driver or `abandon` would, with `extra` on its manifest.
    async fn end_job(pool: &SqlitePool, id: &str, extra: &[(&str, Value)]) {
        let mut job = loaded(pool, id).await;
        job.state = "finished".to_owned();
        job.manifest.state = "finished".to_owned();
        for (key, value) in extra {
            job.manifest.extra.insert((*key).to_owned(), value.clone());
        }
        store::update(pool, &job).await.unwrap();
    }

    async fn decisions_on(pool: &SqlitePool, node: &str) -> i64 {
        sqlx::query_scalar("SELECT COUNT(*) FROM decisions WHERE node_id = ?")
            .bind(node)
            .fetch_one(pool)
            .await
            .unwrap()
    }

    async fn is_waiting_after(pool: &SqlitePool, id: &str) -> bool {
        crate::tree_job::after::is_waiting(&loaded(pool, id).await)
    }

    #[tokio::test]
    async fn post_tree_with_after_unmet_stores_the_job_and_starts_no_root() {
        let state = test_state().await;
        let app = app(&state);
        seed_predecessor(&state.pool, "pred", "feat/pred").await;

        let response = post(&app, "/trees", after_body(JOB, "pred")).await;

        assert_first_call(&response);
        assert_eq!(
            response.1["state"],
            json!("waiting_after"),
            "{:?}",
            response.1
        );
        assert_eq!(response.1["after"], json!("pred"));
        assert!(response.1["reason"].is_string(), "{:?}", response.1);
        assert_eq!(run_rows(&state.pool).await, 0);
        let job = loaded(&state.pool, JOB).await;
        assert_eq!(job.state, "open");
        assert!(
            job.manifest.branches.is_empty(),
            "a waiting job holds no branch"
        );
        assert!(is_waiting_after(&state.pool, JOB).await);
        let lines = feed_lines_naming(&state.pool, "waits for tree").await;
        assert_eq!(lines.len(), 1, "{lines:?}");
        let (_, shown) = get(&app, &format!("/trees/{JOB}")).await;
        assert_eq!(shown["waiting_after"]["tree"], json!("pred"), "{shown:?}");
        assert!(shown["waiting_after"]["since"].is_string(), "{shown:?}");
        assert!(shown["waiting_after"]["reason"].is_string(), "{shown:?}");
    }

    #[tokio::test]
    async fn post_tree_with_after_already_landed_starts_at_once() {
        let state = test_state().await;
        let app = app(&state);
        let repo = Repo::new();
        seed_predecessor(&state.pool, "pred", "feat/pred").await;
        end_job(&state.pool, "pred", &landed_extra()).await;
        let mut body = repo_tree_body(JOB, &repo);
        body["after"] = json!("pred");

        let response = post(&app, "/trees", body).await;

        assert_first_call(&response);
        assert_eq!(response.1["state"], json!("open"), "{:?}", response.1);
        assert_eq!(run_rows(&state.pool).await, 1);
        assert!(!is_waiting_after(&state.pool, JOB).await);
        let (_, shown) = get(&app, &format!("/trees/{JOB}")).await;
        assert!(shown["waiting_after"].is_null(), "{shown:?}");
    }

    #[tokio::test]
    async fn post_tree_with_a_blank_after_is_a_plain_launch() {
        let state = test_state().await;
        let response = post(&app(&state), "/trees", after_body(JOB, "   ")).await;

        assert_first_call(&response);
        assert_ne!(
            response.1["state"],
            json!("waiting_after"),
            "{:?}",
            response.1
        );
        assert!(!is_waiting_after(&state.pool, JOB).await);
    }

    #[tokio::test]
    async fn post_tree_after_unknown_is_404() {
        let state = test_state().await;
        let response = post(&app(&state), "/trees", after_body(JOB, "nobody")).await;

        assert_error_naming(&response, StatusCode::NOT_FOUND, "nobody");
        assert_eq!(job_rows(&state.pool).await, 0);
        assert_eq!(node_rows(&state.pool).await, 0);
    }

    #[tokio::test]
    async fn post_tree_after_self_is_400() {
        let state = test_state().await;
        let response = post(&app(&state), "/trees", after_body(JOB, JOB)).await;

        assert_error(&response, StatusCode::BAD_REQUEST);
        assert_eq!(job_rows(&state.pool).await, 0);
    }

    #[tokio::test]
    async fn post_tree_after_other_project_is_400() {
        let state = test_state().await;
        seed_predecessor(&state.pool, "pred", "feat/pred").await;
        // `store::update` writes only state and manifest, so the column goes in directly.
        sqlx::query("UPDATE tree_jobs SET project_id = ? WHERE id = ?")
            .bind("project-9")
            .bind("pred")
            .execute(&state.pool)
            .await
            .unwrap();

        let response = post(&app(&state), "/trees", after_body(JOB, "pred")).await;

        assert_error_naming(&response, StatusCode::BAD_REQUEST, "project");
        assert_eq!(job_rows(&state.pool).await, 1);
    }

    #[tokio::test]
    async fn post_tree_after_a_held_tree_with_work_and_another_feature_branch_is_409() {
        let state = test_state().await;
        seed_predecessor(&state.pool, "pred", "feat/pred").await;
        end_job(&state.pool, "pred", &[("landing", json!("held"))]).await;

        let response = post(&app(&state), "/trees", after_body(JOB, "pred")).await;

        assert_error_naming(&response, StatusCode::CONFLICT, "pred");
        assert_eq!(job_rows(&state.pool).await, 1);
        assert_eq!(node_rows(&state.pool).await, 1);
    }

    #[tokio::test]
    async fn post_tree_after_a_held_tree_on_the_same_feature_branch_is_accepted() {
        let state = test_state().await;
        seed_predecessor(&state.pool, "pred", "feat/tree").await;
        end_job(&state.pool, "pred", &[("landing", json!("held"))]).await;

        let response = post(&app(&state), "/trees", after_body(JOB, "pred")).await;

        assert_first_call(&response);
        assert_ne!(
            response.1["state"],
            json!("waiting_after"),
            "{:?}",
            response.1
        );
        assert!(!is_waiting_after(&state.pool, JOB).await);
    }

    #[tokio::test]
    async fn post_tree_after_an_abandoned_tree_is_409() {
        let state = test_state().await;
        seed_predecessor(&state.pool, "pred", "feat/tree").await;
        end_job(
            &state.pool,
            "pred",
            &[("finish", json!({"status": "abandoned", "reason": "x"}))],
        )
        .await;

        let response = post(&app(&state), "/trees", after_body(JOB, "pred")).await;

        assert_error_naming(&response, StatusCode::CONFLICT, "abandoned");
    }

    #[tokio::test]
    async fn release_starts_the_root_once_the_predecessor_lands() {
        let state = test_state().await;
        let app = app(&state);
        let repo = Repo::new();
        seed_predecessor(&state.pool, "pred", "feat/pred").await;
        let mut body = repo_tree_body(JOB, &repo);
        body["after"] = json!("pred");
        assert_first_call(&post(&app, "/trees", body).await);

        // The predecessor is still open: the sweeps start nothing and say nothing.
        crate::tree_job::driver::advance_job(&state, JOB).await;
        crate::tree_job::driver::advance_job(&state, JOB).await;
        assert_eq!(run_rows(&state.pool).await, 0);
        assert!(is_waiting_after(&state.pool, JOB).await);
        assert!(feed_lines_naming(&state.pool, "released").await.is_empty());

        end_job(&state.pool, "pred", &landed_extra()).await;
        crate::tree_job::driver::advance_job(&state, JOB).await;
        crate::tree_job::driver::advance_job(&state, JOB).await;

        assert_eq!(run_rows(&state.pool).await, 1);
        assert!(!is_waiting_after(&state.pool, JOB).await);
        let job = loaded(&state.pool, JOB).await;
        assert!(job.manifest.branches.contains_key("root"));
        let released = feed_lines_naming(&state.pool, "released").await;
        assert_eq!(released.len(), 1, "one line per transition: {released:?}");
        let (_, shown) = get(&app, &format!("/trees/{JOB}")).await;
        assert!(shown["waiting_after"].is_null(), "{shown:?}");
    }

    #[tokio::test]
    async fn the_feature_branch_is_cut_after_the_landing() {
        let state = test_state().await;
        let app = app(&state);
        let repo = Repo::new();
        seed_predecessor(&state.pool, "pred", "feat/pred").await;
        let mut body = repo_tree_body(JOB, &repo);
        body["after"] = json!("pred");
        assert_first_call(&post(&app, "/trees", body).await);
        assert!(
            repo.git(&["branch", "--list", "feat/tree"])
                .trim()
                .is_empty(),
            "the feature branch was cut while the job waits"
        );

        end_job(&state.pool, "pred", &landed_extra()).await;
        crate::tree_job::driver::advance_job(&state, JOB).await;

        assert!(
            repo.git(&["branch", "--list", "feat/tree"])
                .contains("feat/tree"),
            "the feature branch was not cut at the release"
        );
    }

    #[tokio::test]
    async fn release_waits_while_the_predecessor_land_is_refused_and_keeps_the_reason() {
        let state = test_state().await;
        let app = app(&state);
        seed_predecessor(&state.pool, "pred", "feat/pred").await;
        assert_first_call(&post(&app, "/trees", after_body(JOB, "pred")).await);
        let mut pred = loaded(&state.pool, "pred").await;
        pred.manifest
            .extra
            .insert("land_refusal".to_owned(), json!("the gate is red"));
        store::update(&state.pool, &pred).await.unwrap();

        crate::tree_job::driver::advance_job(&state, JOB).await;
        crate::tree_job::driver::advance_job(&state, JOB).await;

        assert!(is_waiting_after(&state.pool, JOB).await);
        assert_eq!(run_rows(&state.pool).await, 0);
        let root = loaded(&state.pool, JOB).await.root_node_id;
        assert_eq!(decisions_on(&state.pool, &root).await, 0);
        let (_, shown) = get(&app, &format!("/trees/{JOB}")).await;
        let reason = shown["waiting_after"]["reason"]
            .as_str()
            .unwrap_or_default();
        assert!(reason.contains("the gate is red"), "{shown:?}");
    }

    #[tokio::test]
    async fn an_abandoned_predecessor_asks_the_owner_once_and_the_job_does_not_start() {
        let state = test_state().await;
        let app = app(&state);
        seed_predecessor(&state.pool, "pred", "feat/pred").await;
        assert_first_call(&post(&app, "/trees", after_body(JOB, "pred")).await);
        end_job(
            &state.pool,
            "pred",
            &[("finish", json!({"status": "abandoned", "reason": "x"}))],
        )
        .await;
        let root = loaded(&state.pool, JOB).await.root_node_id;

        for _ in 0..3 {
            crate::tree_job::driver::advance_job(&state, JOB).await;
        }

        assert_eq!(decisions_on(&state.pool, &root).await, 1);
        assert_eq!(run_rows(&state.pool).await, 0);
        assert!(is_waiting_after(&state.pool, JOB).await);
        assert_eq!(loaded(&state.pool, JOB).await.state, "open");
    }

    /// A job waiting on an abandoned tree, already asked about it: the root node and the decision.
    async fn asked_about_a_refused_wait(state: &AppState, repo: &Repo) -> (String, String) {
        seed_predecessor(&state.pool, "pred", "feat/pred").await;
        let mut body = repo_tree_body(JOB, repo);
        body["after"] = json!("pred");
        assert_first_call(&post(&app(state), "/trees", body).await);
        end_job(
            &state.pool,
            "pred",
            &[("finish", json!({"status": "abandoned", "reason": "x"}))],
        )
        .await;
        crate::tree_job::driver::advance_job(state, JOB).await;
        let root = loaded(&state.pool, JOB).await.root_node_id;
        let decision = sqlx::query_scalar("SELECT id FROM decisions WHERE node_id = ?")
            .bind(&root)
            .fetch_one(&state.pool)
            .await
            .unwrap();
        (root, decision)
    }

    async fn assert_started_without_after(state: &AppState, root: &str) {
        assert_eq!(run_rows(&state.pool).await, 1);
        assert!(!is_waiting_after(&state.pool, JOB).await);
        let job = loaded(&state.pool, JOB).await;
        assert!(job.manifest.branches.contains_key("root"));
        assert_eq!(decisions_on(&state.pool, root).await, 1);
        let released = feed_lines_naming(&state.pool, "released").await;
        assert_eq!(released.len(), 1, "{released:?}");
        assert!(!released[0].contains("landed"), "{released:?}");
    }

    #[tokio::test]
    async fn answering_to_launch_without_after_starts_the_root_and_asks_nothing_again() {
        let state = test_state().await;
        let repo = Repo::new();
        let (root, decision) = asked_about_a_refused_wait(&state, &repo).await;

        let answered = crate::tree_job::open::answer_and_relaunch(
            &state,
            &decision,
            "Launch it again without `after`.",
            "shell",
        )
        .await
        .unwrap();

        assert!(answered.relaunched.is_some());
        crate::tree_job::after::release(&state, JOB).await.unwrap();
        assert_started_without_after(&state, &root).await;
    }

    #[tokio::test]
    async fn release_acts_on_a_recorded_answer_to_launch_without_after() {
        let state = test_state().await;
        let repo = Repo::new();
        let (root, decision) = asked_about_a_refused_wait(&state, &repo).await;
        // The answer alone, as after a crash before the start.
        crate::tree_job::decisions::answer(&state.pool, &decision, "launch without after", "shell")
            .await
            .unwrap();

        crate::tree_job::after::release(&state, JOB).await.unwrap();
        crate::tree_job::after::release(&state, JOB).await.unwrap();

        assert_started_without_after(&state, &root).await;
    }

    #[tokio::test]
    async fn another_or_negated_answer_does_not_start_the_waiting_job() {
        for text in ["Do not launch without after", "let me think"] {
            let state = test_state().await;
            let repo = Repo::new();
            let (_, decision) = asked_about_a_refused_wait(&state, &repo).await;

            let answered =
                crate::tree_job::open::answer_and_relaunch(&state, &decision, text, "shell")
                    .await
                    .unwrap();
            crate::tree_job::after::release(&state, JOB).await.unwrap();

            assert_eq!(answered.relaunched, None, "{text}");
            assert_eq!(run_rows(&state.pool).await, 0, "{text}");
            assert!(is_waiting_after(&state.pool, JOB).await, "{text}");
        }
    }

    #[tokio::test]
    async fn an_unknown_predecessor_asks_the_owner_once() {
        let state = test_state().await;
        let app = app(&state);
        seed_predecessor(&state.pool, "pred", "feat/pred").await;
        assert_first_call(&post(&app, "/trees", after_body(JOB, "pred")).await);
        sqlx::query("DELETE FROM tree_jobs WHERE id = 'pred'")
            .execute(&state.pool)
            .await
            .unwrap();
        let root = loaded(&state.pool, JOB).await.root_node_id;

        for _ in 0..2 {
            crate::tree_job::driver::advance_job(&state, JOB).await;
        }

        assert_eq!(decisions_on(&state.pool, &root).await, 1);
        assert_eq!(run_rows(&state.pool).await, 0);
        assert!(is_waiting_after(&state.pool, JOB).await);
    }

    #[tokio::test]
    async fn chain_a_b_c_releases_in_order() {
        let state = test_state().await;
        let app = app(&state);
        seed_predecessor(&state.pool, "tree-a", "feat/a").await;
        assert_first_call(&post(&app, "/trees", after_body("tree-b", "tree-a")).await);
        assert_first_call(&post(&app, "/trees", after_body("tree-c", "tree-b")).await);

        // Nothing has landed: neither waits less.
        for id in ["tree-b", "tree-c"] {
            crate::tree_job::driver::advance_job(&state, id).await;
            assert!(is_waiting_after(&state.pool, id).await, "{id} left early");
        }

        // A lands: B is released, C still waits for B.
        end_job(&state.pool, "tree-a", &landed_extra()).await;
        for id in ["tree-c", "tree-b"] {
            crate::tree_job::driver::advance_job(&state, id).await;
        }
        assert!(!is_waiting_after(&state.pool, "tree-b").await);
        assert!(is_waiting_after(&state.pool, "tree-c").await);

        // B lands: C is released.
        end_job(&state.pool, "tree-b", &landed_extra()).await;
        crate::tree_job::driver::advance_job(&state, "tree-c").await;
        assert!(!is_waiting_after(&state.pool, "tree-c").await);
        assert_eq!(feed_lines_naming(&state.pool, "released").await.len(), 2);
    }

    #[tokio::test]
    async fn replay_of_a_waiting_job_keeps_the_mark_and_opens_no_second_root() {
        let state = test_state().await;
        let app = app(&state);
        seed_predecessor(&state.pool, "pred", "feat/pred").await;
        let first = post(&app, "/trees", after_body(JOB, "pred")).await;
        assert_first_call(&first);
        let nodes = node_rows(&state.pool).await;

        let replay = post(&app, "/trees", after_body(JOB, "pred")).await;

        assert_replayed(&replay);
        assert_eq!(replay.1["state"], json!("waiting_after"), "{:?}", replay.1);
        assert_eq!(replay.1["after"], json!("pred"));
        assert_eq!(node_rows(&state.pool).await, nodes);
        assert_eq!(run_rows(&state.pool).await, 0);
        assert_eq!(job_rows(&state.pool).await, 2);
        assert!(is_waiting_after(&state.pool, JOB).await);
    }

    #[tokio::test]
    async fn replay_after_the_predecessor_landed_is_not_409() {
        let state = test_state().await;
        let app = app(&state);
        seed_predecessor(&state.pool, "pred", "feat/pred").await;
        assert_first_call(&post(&app, "/trees", after_body(JOB, "pred")).await);
        // The predecessor ends held with work on another branch: a fresh launch would be a 409.
        end_job(&state.pool, "pred", &[("landing", json!("held"))]).await;

        let replay = post(&app, "/trees", after_body(JOB, "pred")).await;

        assert_replayed(&replay);
    }

    #[tokio::test]
    async fn the_internal_relaunch_of_a_waiting_job_reuses_its_stored_fields() {
        let state = test_state().await;
        let app = app(&state);
        seed_predecessor(&state.pool, "pred", "feat/pred").await;
        assert_first_call(&post(&app, "/trees", after_body(JOB, "pred")).await);
        let before = stored_launch_fields(&state.pool, JOB).await;
        assert_eq!(before.0.as_deref(), Some("Ship the thing"));
        end_job(&state.pool, "pred", &landed_extra()).await;

        // The driver releases the job with no title or purpose from anybody.
        for _ in 0..2 {
            crate::tree_job::driver::advance_job(&state, JOB).await;
        }

        assert_eq!(stored_launch_fields(&state.pool, JOB).await, before);
    }

    #[tokio::test]
    async fn abandon_of_a_waiting_job_finishes_it_and_asks_about_its_successor() {
        let state = test_state().await;
        let app = app(&state);
        seed_predecessor(&state.pool, "tree-a", "feat/a").await;
        assert_first_call(&post(&app, "/trees", after_body("tree-b", "tree-a")).await);
        assert_first_call(&post(&app, "/trees", after_body("tree-c", "tree-b")).await);

        let abandoned = post(
            &app,
            "/trees/tree-b/abandon",
            json!({ "reason": "not needed" }),
        )
        .await;

        assert_eq!(abandoned.0, StatusCode::OK, "{:?}", abandoned.1);
        let b = loaded(&state.pool, "tree-b").await;
        assert_eq!(b.state, "finished");
        assert!(!crate::tree_job::after::is_waiting(&b));
        let c_root = loaded(&state.pool, "tree-c").await.root_node_id;
        for _ in 0..2 {
            crate::tree_job::driver::advance_job(&state, "tree-c").await;
        }
        assert_eq!(decisions_on(&state.pool, &c_root).await, 1);
        assert!(is_waiting_after(&state.pool, "tree-c").await);
        assert_eq!(run_rows(&state.pool).await, 0);
    }

    #[tokio::test]
    async fn a_waiting_job_is_not_reported_as_stalled() {
        let state = test_state().await;
        let app = app(&state);
        seed_predecessor(&state.pool, "pred", "feat/pred").await;
        assert_first_call(&post(&app, "/trees", after_body(JOB, "pred")).await);
        let later = chrono::Utc::now() + chrono::Duration::days(2);

        crate::tree_job::stalled::check(&state, JOB, later)
            .await
            .unwrap();

        assert!(
            feed_lines_naming(&state.pool, "has not moved")
                .await
                .is_empty(),
            "a waiting job was reported as stalled"
        );
        assert_eq!(
            decisions_on(&state.pool, &loaded(&state.pool, JOB).await.root_node_id).await,
            0
        );
    }

    #[tokio::test]
    async fn the_mark_survives_a_restart() {
        let state = test_state().await;
        seed_predecessor(&state.pool, "pred", "feat/pred").await;
        assert_first_call(&post(&app(&state), "/trees", after_body(JOB, "pred")).await);
        let before = loaded(&state.pool, JOB).await.manifest.extra["after"].clone();

        // A restart keeps the database and nothing else: a new router, a new read of the job.
        let restarted = app(&state);
        let (_, shown) = get(&restarted, &format!("/trees/{JOB}")).await;

        assert_eq!(shown["waiting_after"]["tree"], json!("pred"), "{shown:?}");
        assert_eq!(
            loaded(&state.pool, JOB).await.manifest.extra["after"],
            before
        );
        end_job(&state.pool, "pred", &landed_extra()).await;
        crate::tree_job::driver::advance_job(&state, JOB).await;
        assert!(!is_waiting_after(&state.pool, JOB).await);
    }

    #[tokio::test]
    async fn post_tree_with_land_hold_stores_the_landing_mode() {
        let state = test_state().await;
        let app = app(&state);
        let mut hold = tree_body(JOB);
        hold["land"] = json!("hold");
        let mut integration = tree_body(OTHER_JOB);
        integration["land"] = json!("integration");

        assert_first_call(&post(&app, "/trees", hold).await);
        assert_first_call(&post(&app, "/trees", integration).await);
        assert_first_call(&post(&app, "/trees", tree_body("job-3")).await);

        let landing = |job: TreeJob| job.manifest.extra.get("landing").cloned();
        assert_eq!(landing(loaded(&state.pool, JOB).await), Some(json!("hold")));
        assert_eq!(
            landing(loaded(&state.pool, OTHER_JOB).await),
            Some(json!("integration"))
        );
        // No tree moves master unless its body says so.
        assert_eq!(
            landing(loaded(&state.pool, "job-3").await),
            Some(json!("hold"))
        );
    }

    #[tokio::test]
    async fn post_tree_refuses_an_unknown_land_value() {
        let state = test_state().await;
        let mut body = tree_body(JOB);
        body["land"] = json!("master");

        let response = post(&app(&state), "/trees", body).await;

        assert_error_naming(&response, StatusCode::BAD_REQUEST, "land");
        assert_eq!(job_rows(&state.pool).await, 0);
        assert_eq!(node_rows(&state.pool).await, 0);
    }

    // ----- POST /trees: the project resolved from its root -----

    /// Registers `project_id` with `root` in the roster `spec_finish` resolves roots against.
    async fn register_project(pool: &SqlitePool, project_id: &str, root: &str) {
        sqlx::query(
            "INSERT INTO autopilot_state (project_id, mode, project_root, integration_branch)
             VALUES (?, 'active', ?, 'master')",
        )
        .bind(project_id)
        .bind(root)
        .execute(pool)
        .await
        .expect("seed the project's roster row");
    }

    /// `tree_launch` with only `project_root` is the conductor's everyday call: the daemon finds the
    /// project the same way `spec_finish` does, separators and a trailing slash notwithstanding.
    #[tokio::test]
    async fn post_tree_resolves_the_project_id_from_the_project_root() {
        let state = test_state().await;
        let registered = format!("{}/", project_root().replace('/', "\\"));
        register_project(&state.pool, "project-by-root", &registered).await;
        let app = app(&state);

        for blank in [None, Some(Value::Null), Some(json!("  "))] {
            let id = format!("job-by-root-{}", job_rows(&state.pool).await);
            let mut body = tree_body(&id);
            match blank {
                None => {
                    body.as_object_mut().unwrap().remove("project_id");
                }
                Some(value) => body["project_id"] = value,
            }

            assert_first_call(&post(&app, "/trees", body).await);

            assert_eq!(
                loaded(&state.pool, &id).await.project_id.as_deref(),
                Some("project-by-root")
            );
        }
    }

    /// A project named in the body wins over the roster: the root is only a fallback.
    #[tokio::test]
    async fn post_tree_keeps_a_named_project_id_over_the_root() {
        let state = test_state().await;
        register_project(&state.pool, "project-by-root", &project_root()).await;

        assert_first_call(&post(&app(&state), "/trees", tree_body(JOB)).await);

        assert_eq!(
            loaded(&state.pool, JOB).await.project_id.as_deref(),
            Some("project-0")
        );
    }

    /// No project_id and a root no project has: refused before anything is opened, and the
    /// refusal names the root so the caller sees which one is unknown.
    #[tokio::test]
    async fn post_tree_refuses_an_unknown_root_without_a_project_id_with_400() {
        let state = test_state().await;
        register_project(&state.pool, "elsewhere", "Z:/some/other/root").await;
        let mut body = tree_body(JOB);
        body.as_object_mut().unwrap().remove("project_id");

        let response = post(&app(&state), "/trees", body).await;

        assert_error_naming(&response, StatusCode::BAD_REQUEST, &project_root());
        assert_error_naming(&response, StatusCode::BAD_REQUEST, "project_id");
        assert_eq!(job_rows(&state.pool).await, 0);
        assert_eq!(node_rows(&state.pool).await, 0);
    }

    // ----- GET /trees/{id} -----

    #[tokio::test]
    async fn get_tree_returns_the_job_with_its_manifest() {
        let state = test_state().await;
        seed_one_branch(&state.pool, "queued").await;

        let (status, body) = get(&app(&state), &format!("/trees/{JOB}")).await;

        assert_eq!(status, StatusCode::OK, "{body:?}");
        assert_eq!(body["id"], json!(JOB));
        assert_eq!(body["root_node_id"], json!(format!("{JOB}-root")));
        assert_eq!(body["state"], json!("open"));
        assert_eq!(body["goal"], json!("Ship it"));
        assert_eq!(body["manifest"]["tree_id"], json!(JOB));
        assert_eq!(body["manifest"]["branches"][BRANCH]["node_id"], json!(NODE));
    }

    #[tokio::test]
    async fn get_tree_adds_the_end_and_lane_numbers_beside_created_at() {
        let state = test_state().await;
        seed_one_branch(&state.pool, "queued").await;
        let uri = format!("/trees/{JOB}");

        let (status, live) = get(&app(&state), &uri).await;
        assert_eq!(status, StatusCode::OK, "{live:?}");
        for name in [
            "ended_at",
            "lane_count_used",
            "lane_count_broker",
            "lane_wait_s",
        ] {
            assert_eq!(live.get(name), Some(&Value::Null), "{name}");
        }

        let mut job = loaded(&state.pool, JOB).await;
        job.state = "finished".to_owned();
        job.updated_at = "2026-12-21T10:00:00+00:00".to_owned();
        job.manifest
            .extra
            .insert("lane_wait_s".to_owned(), json!(41));
        store::update(&state.pool, &job).await.unwrap();

        let (status, ended) = get(&app(&state), &uri).await;
        assert_eq!(status, StatusCode::OK, "{ended:?}");
        assert_eq!(ended["created_at"], live["created_at"]);
        assert_eq!(ended["ended_at"], json!("2026-12-21T10:00:00+00:00"));
        assert_eq!(ended["lane_wait_s"], json!(41));
    }

    #[tokio::test]
    async fn get_tree_returns_the_ladder_facts_of_a_branch() {
        let state = test_state().await;
        seed_one_branch(&state.pool, "queued").await;
        let attempts = json!([{"at": CREATED, "k": 1, "cap": 4}]);
        let rescue = json!({"at": CREATED, "after_run": "run-9"});
        let mut job = loaded(&state.pool, JOB).await;
        let branch = job.manifest.branches.get_mut(BRANCH).unwrap();
        let mut value = serde_json::to_value(&*branch).unwrap();
        value["fix_attempts"] = attempts.clone();
        value["fix_cap"] = json!(4);
        value["rescue"] = rescue.clone();
        *branch = serde_json::from_value(value).unwrap();
        store::update(&state.pool, &job).await.unwrap();

        let (status, body) = get(&app(&state), &format!("/trees/{JOB}")).await;

        assert_eq!(status, StatusCode::OK, "{body:?}");
        let branch = &body["manifest"]["branches"][BRANCH];
        assert_eq!(branch["fix_attempts"], attempts);
        assert_eq!(branch["fix_cap"], json!(4));
        assert_eq!(branch["rescue"], rescue);
    }

    #[tokio::test]
    async fn get_tree_keeps_every_existing_key_and_adds_nodes() {
        let state = test_state().await;
        seed_one_branch(&state.pool, "queued").await;

        let (status, body) = get(&app(&state), &format!("/trees/{JOB}")).await;

        assert_eq!(status, StatusCode::OK, "{body:?}");
        for key in [
            "id",
            "root_node_id",
            "project_id",
            "feature_branch",
            "goal",
            "state",
            "root_start_failure",
            "contract",
            "created_at",
            "updated_at",
            "manifest",
        ] {
            assert!(body.get(key).is_some(), "missing {key}");
        }
        let nodes = body["nodes"].as_array().expect("nodes is an array");
        assert_eq!(nodes.len(), 1);
        assert_eq!(nodes[0]["branch"], json!(BRANCH));
        assert_eq!(nodes[0]["node_id"], json!(NODE));
        assert_eq!(nodes[0]["depth"], json!(0));
        assert_eq!(nodes[0]["descent"], Value::Null);
        assert_eq!(body["start_refusals"], json!([]));
    }

    #[tokio::test]
    async fn tree_status_shows_capacity_reserve_and_clamped_flag() {
        let state = test_state().await;
        seed_one_branch(&state.pool, "queued").await;
        let uri = format!("/trees/{JOB}");
        let (_, body) = get(&app(&state), &uri).await;
        assert_eq!(body.get("capacity"), None, "nothing is reserved yet");

        sqlx::query(
            "UPDATE autopilot_global SET max_concurrent_slots = 3, max_concurrent_total = 2",
        )
        .execute(&state.pool)
        .await
        .unwrap();
        for (project_id, slots, gates) in [("show-a", 1, 0), ("show-b", 1, 0), ("show-gates", 0, 2)]
        {
            sqlx::query(
                "INSERT INTO autopilot_state (project_id, mode, reserved_slots, reserved_gates)
                 VALUES (?, 'off', ?, ?)",
            )
            .bind(project_id)
            .bind(slots)
            .bind(gates)
            .execute(&state.pool)
            .await
            .unwrap();
        }
        crate::execution::concurrency::claim(
            &state.pool,
            "show-a",
            crate::execution::worktree::Owner::Run(1),
        )
        .await
        .unwrap();

        let (status, body) = get(&app(&state), &uri).await;

        assert_eq!(status, StatusCode::OK, "{body:?}");
        assert_eq!(
            body["capacity"]["reserve"],
            json!({
                "show-a": { "slots": 1, "gates": 0, "held": 1, "clamped": false },
                "show-b": { "slots": 0, "gates": 0, "held": 0, "clamped": true },
                "show-gates": { "slots": 0, "gates": 2, "held": 0, "clamped": false },
            })
        );
    }

    #[tokio::test]
    async fn get_tree_exposes_recorded_start_refusals() {
        let state = test_state().await;
        seed_one_branch(&state.pool, "queued").await;
        let mut job = loaded(&state.pool, JOB).await;
        let refusal = json!({
            "at": CREATED,
            "job": JOB,
            "branch": "deep",
            "status": 409,
            "reason": "depth 7 exceeds the limit of 6",
        });
        job.manifest.extra.insert(
            crate::tree_job::start_log::REFUSALS_KEY.to_owned(),
            json!([refusal]),
        );
        store::update(&state.pool, &job).await.unwrap();

        let (status, body) = get(&app(&state), &format!("/trees/{JOB}")).await;

        assert_eq!(status, StatusCode::OK, "{body:?}");
        assert_eq!(body["start_refusals"], json!([refusal]));
        assert_eq!(body["pending_starts"], json!([]));
    }

    #[tokio::test]
    async fn get_tree_lists_pending_starts_oldest_first() {
        let state = test_state().await;
        seed_one_branch(&state.pool, "queued").await;
        let mut job = loaded(&state.pool, JOB).await;
        job.manifest.extra.insert(
            "pending_starts".to_owned(),
            json!({
                "no-stamp": { "layer": "code" },
                "late": { "queued_at": "2026-11-21T10:00:00Z", "reason": "no free slot" },
                "early": { "queued_at": "2026-11-21T09:00:00Z" },
            }),
        );
        store::update(&state.pool, &job).await.unwrap();

        let (status, body) = get(&app(&state), &format!("/trees/{JOB}")).await;

        assert_eq!(status, StatusCode::OK, "{body:?}");
        assert_eq!(
            body["pending_starts"],
            json!([
                { "name": "early", "since": "2026-11-21T09:00:00Z", "reason": null },
                { "name": "late", "since": "2026-11-21T10:00:00Z", "reason": "no free slot" },
                { "name": "no-stamp", "since": null, "reason": null },
            ])
        );
    }

    async fn seed_decision(pool: &SqlitePool, id: &str, node: &str, question: &str, status: &str) {
        sqlx::query(
            "INSERT INTO decisions (id, tree_id, node_id, question, answer, origin, at, status)
             VALUES (?, ?, ?, ?, NULL, 'agent', ?, ?)",
        )
        .bind(id)
        .bind(JOB)
        .bind(node)
        .bind(question)
        .bind(CREATED)
        .bind(status)
        .execute(pool)
        .await
        .unwrap();
    }

    /// Parks the branch `BRANCH` on decision `decision`, as `decisions::park` leaves it.
    async fn park_on(pool: &SqlitePool, decision: &str) {
        let mut job = loaded(pool, JOB).await;
        let branch = job.manifest.branches.get_mut(BRANCH).unwrap();
        branch.state = "parked".to_owned();
        branch.park = Some(json!({ "prev_state": "building", "decision_id": decision }));
        store::update(pool, &job).await.unwrap();
    }

    #[tokio::test]
    async fn get_tree_shows_a_parked_branch_question_and_the_open_decisions() {
        let state = test_state().await;
        seed_one_branch(&state.pool, "queued").await;
        let question = "Should the api keep the old route?";
        seed_decision(&state.pool, "d-api", NODE, question, "open").await;
        seed_decision(&state.pool, "d-old", NODE, "An answered one", "answered").await;
        park_on(&state.pool, "d-api").await;

        let (status, body) = get(&app(&state), &format!("/trees/{JOB}")).await;

        assert_eq!(status, StatusCode::OK, "{body:?}");
        let park = &body["manifest"]["branches"][BRANCH]["park"];
        assert_eq!(park["decision_id"], json!("d-api"));
        assert_eq!(park["question"], json!(question));
        assert!(park.get("last_run").is_none(), "{park:?}");
        assert_eq!(
            body["open_decisions"],
            json!([{ "id": "d-api", "branch": BRANCH, "node_id": NODE, "question": question }])
        );
    }

    #[tokio::test]
    async fn get_tree_shows_how_the_last_run_ended_beside_a_repeated_end_park() {
        let state = test_state().await;
        seed_one_branch(&state.pool, "queued").await;
        sqlx::query(
            "INSERT INTO runs (id, prompt, status, exit_code, created_at, completed_at)
             VALUES (41, 'node', 'failed', 137, ?, ?)",
        )
        .bind(CREATED)
        .bind(CREATED)
        .execute(&state.pool)
        .await
        .unwrap();
        sqlx::query("UPDATE work_nodes SET run_id = '41' WHERE id = ?")
            .bind(NODE)
            .execute(&state.pool)
            .await
            .unwrap();
        let question = format!(
            "Node {NODE} ended 3 times in a row without finishing; how should the branch go on?"
        );
        seed_decision(&state.pool, "d-ended", NODE, &question, "open").await;
        park_on(&state.pool, "d-ended").await;

        let (status, body) = get(&app(&state), &format!("/trees/{JOB}")).await;

        assert_eq!(status, StatusCode::OK, "{body:?}");
        let park = &body["manifest"]["branches"][BRANCH]["park"];
        assert_eq!(park["question"], json!(question));
        assert_eq!(park["last_run"]["run_id"], json!(41));
        assert_eq!(park["last_run"]["status"], json!("failed"));
        assert_eq!(park["last_run"]["exit_code"], json!(137));
        assert_eq!(body["open_decisions"][0]["id"], json!("d-ended"));
    }

    #[tokio::test]
    async fn get_tree_shows_since_when_a_branch_waits_for_a_gate_turn() {
        use crate::tree_job::gate_queue::{self, Claim, GateClass};

        // Its own id: the gate queue is one per process.
        const WAITING_JOB: &str = "job-gate-wait";
        let state = test_state().await;
        let api = with_node(branch(BRANCH, "green", CORE, &[CODE_PATH], None), NODE);
        seed_job(&state.pool, WAITING_JOB, "open", vec![api], &[]).await;
        let uri = format!("/trees/{WAITING_JOB}");
        let since = gate_queue::now_secs();
        let hold = |job: &str, name: String, class| {
            let claim = Claim {
                key: (job.to_owned(), name),
                class,
                project: None,
                since,
            };
            tokio::spawn(async move {
                let _permit = gate_queue::acquire(claim).await;
                std::future::pending::<()>().await;
            })
        };
        // Far more holders than there are turns, all ranked above the waiter.
        let holders: Vec<_> = (0..64)
            .map(|i| hold("job-gate-holder", i.to_string(), GateClass::Conflict))
            .collect();
        tokio::task::yield_now().await;
        let waiter = hold(WAITING_JOB, BRANCH.to_owned(), GateClass::Ticket);
        while gate_queue::waiting_since(WAITING_JOB, BRANCH).is_none() {
            tokio::task::yield_now().await;
        }

        let (status, body) = get(&app(&state), &uri).await;

        assert_eq!(status, StatusCode::OK, "{body:?}");
        let expected = json!(since);
        let entry = &body["manifest"]["branches"][BRANCH];
        assert_eq!(entry["gate_turn_waiting_since"], expected);
        assert_eq!(body["nodes"][0]["gate_turn_waiting_since"], expected);
        let stored = loaded(&state.pool, WAITING_JOB).await;
        assert!(
            !stored.manifest.branches[BRANCH]
                .extra
                .contains_key("gate_turn_waiting_since")
        );

        waiter.abort();
        let _ = waiter.await;
        let (_, body) = get(&app(&state), &uri).await;
        let entry = &body["manifest"]["branches"][BRANCH];
        assert!(entry.get("gate_turn_waiting_since").is_none(), "{entry}");
        assert!(body["nodes"][0].get("gate_turn_waiting_since").is_none());
        for holder in holders {
            holder.abort();
        }
    }

    #[tokio::test]
    async fn get_tree_of_a_tree_with_no_decisions_has_an_empty_open_list() {
        let state = test_state().await;
        seed_one_branch(&state.pool, "queued").await;

        let (status, body) = get(&app(&state), &format!("/trees/{JOB}")).await;

        assert_eq!(status, StatusCode::OK, "{body:?}");
        assert_eq!(body["open_decisions"], json!([]));
        assert_eq!(body["manifest"]["branches"][BRANCH]["park"], Value::Null);
    }

    #[tokio::test]
    async fn get_tree_of_an_unknown_id_is_404() {
        let state = test_state().await;

        let response = get(&app(&state), "/trees/no-such-job").await;

        assert_error(&response, StatusCode::NOT_FOUND);
    }

    // ----- POST /trees/{id}/branches -----

    #[tokio::test]
    async fn post_branch_adds_a_queued_branch_that_a_read_shows() {
        let state = test_state().await;
        let app = app(&state);
        seed_job(&state.pool, JOB, "open", Vec::new(), &[]).await;

        let response = post(
            &app,
            &branches_uri(JOB),
            docs_branch_body("notes", &[SHARED]),
        )
        .await;

        assert_first_call(&response);
        let (status, read) = get(&app, &format!("/trees/{JOB}")).await;
        assert_eq!(status, StatusCode::OK, "{read:?}");
        let added = &read["manifest"]["branches"]["notes"];
        assert_eq!(added["state"], json!("queued"));
        assert_eq!(added["layer"], json!(DOCS));
        assert_eq!(added["paths"], json!([SHARED]));
        assert_eq!(added["base"], Value::Null);
    }

    /// A code branch is admitted through the handler's own sources: the project's limits, the live
    /// sizes and the free disk. The disk is the test build's fixed figure (`open::free_disk_gb`), not
    /// the volume's, which may be too full for the default `FLOOR_GB` plus the cost.
    #[tokio::test]
    async fn post_branch_admits_a_code_branch_through_the_handler_sources() {
        let state = test_state().await;
        seed_job(&state.pool, JOB, "open", Vec::new(), &[(FREE_LAYER, 0.0)]).await;

        let response = post(
            &app(&state),
            &branches_uri(JOB),
            json!({ "name": "api", "paths": [CODE_PATH], "layer": FREE_LAYER }),
        )
        .await;

        assert_first_call(&response);
        let job = loaded(&state.pool, JOB).await;
        assert_eq!(job.manifest.branches["api"].state, "queued");
        assert_eq!(job.manifest.branches["api"].layer, FREE_LAYER);
    }

    /// `ledger` parked waiting for its child `ledger-store-3` (node `node-store-3`, `running`).
    async fn seed_parked_on_child(pool: &SqlitePool) {
        let mut ledger = with_node(
            branch(
                "ledger",
                "parked",
                FREE_LAYER,
                &["core/src/ledger/a.rs"],
                None,
            ),
            "node-ledger",
        );
        ledger.park = Some(json!({"prev_state": "building", "waits_for": "ledger-store-3"}));
        let mut waited = with_node(
            branch(
                "ledger-store-3",
                "building",
                FREE_LAYER,
                &["core/src/ledger/b.rs"],
                None,
            ),
            "node-store-3",
        );
        waited.parent = Some("ledger".to_owned());
        let costs = [(FREE_LAYER, 0.0)];
        seed_job(pool, JOB, "open", vec![ledger, waited], &costs).await;
    }

    fn child_of_ledger(name: &str) -> Value {
        json!({
            "name": name, "paths": ["core/src/ledger/c.rs"], "layer": FREE_LAYER, "parent": "ledger",
        })
    }

    #[tokio::test]
    async fn post_branch_under_a_parent_parked_on_a_dead_child_takes_the_replacement() {
        let state = test_state().await;
        seed_parked_on_child(&state.pool).await;
        // Leaked: the node still reads `running`, but its run is not in flight.
        sqlx::query("UPDATE work_nodes SET run_id = '987654' WHERE id = 'node-store-3'")
            .execute(&state.pool)
            .await
            .unwrap();

        let response = post(
            &app(&state),
            &branches_uri(JOB),
            child_of_ledger("ledger-store"),
        )
        .await;

        assert_first_call(&response);
        let job = loaded(&state.pool, JOB).await;
        assert_eq!(
            job.manifest.branches["ledger-store"].parent.as_deref(),
            Some("ledger")
        );
        let ledger = &job.manifest.branches["ledger"];
        assert_eq!(ledger.state, "parked");
        assert_eq!(ledger.park.as_ref().unwrap()["waits_for"], "ledger-store");
        assert_eq!(ledger.park.as_ref().unwrap()["prev_state"], "building");
    }

    #[tokio::test]
    async fn post_branch_under_a_parent_parked_on_a_live_child_refuses_another() {
        let state = test_state().await;
        seed_parked_on_child(&state.pool).await;

        let response = post(
            &app(&state),
            &branches_uri(JOB),
            child_of_ledger("ledger-other"),
        )
        .await;

        assert_error_naming(&response, StatusCode::UNPROCESSABLE_ENTITY, "ledger");
        let job = loaded(&state.pool, JOB).await;
        assert!(!job.manifest.branches.contains_key("ledger-other"));
        let park = job.manifest.branches["ledger"].park.clone().unwrap();
        assert_eq!(park["waits_for"], "ledger-store-3");
    }

    #[tokio::test]
    async fn post_branch_replay_of_an_identical_body_adds_no_duplicate() {
        let state = test_state().await;
        let app = app(&state);
        seed_job(
            &state.pool,
            JOB,
            "open",
            vec![branch("base", "queued", DOCS, &[OTHER_DOCS], None)],
            &[],
        )
        .await;
        let body = json!({ "name": "notes", "paths": [SHARED], "layer": DOCS, "base": "base" });
        assert_first_call(&post(&app, &branches_uri(JOB), body.clone()).await);
        let before = loaded(&state.pool, JOB).await.manifest;

        let replay = post(&app, &branches_uri(JOB), body).await;

        assert_replayed(&replay);
        assert_eq!(loaded(&state.pool, JOB).await.manifest, before);
    }

    #[tokio::test]
    async fn post_branch_replay_reads_a_null_base_as_absent() {
        let state = test_state().await;
        let app = app(&state);
        seed_job(&state.pool, JOB, "open", Vec::new(), &[]).await;
        let first = post(
            &app,
            &branches_uri(JOB),
            docs_branch_body("notes", &[SHARED]),
        )
        .await;
        assert_first_call(&first);

        let replay = post(
            &app,
            &branches_uri(JOB),
            json!({ "name": "notes", "paths": [SHARED], "layer": DOCS, "base": null }),
        )
        .await;

        assert_replayed(&replay);
    }

    /// The replay answers before admission: a branch already in the manifest does not ask for room
    /// again, even when a new one of its layer would now be refused.
    #[tokio::test]
    async fn post_branch_replay_answers_even_when_admission_would_now_refuse() {
        let state = test_state().await;
        seed_job(
            &state.pool,
            JOB,
            "open",
            vec![branch("big", "queued", HUGE_LAYER, &[CODE_PATH], None)],
            &[(HUGE_LAYER, HUGE_GB)],
        )
        .await;

        let replay = post(
            &app(&state),
            &branches_uri(JOB),
            json!({ "name": "big", "paths": [CODE_PATH], "layer": HUGE_LAYER }),
        )
        .await;

        assert_replayed(&replay);
    }

    #[tokio::test]
    async fn post_branch_with_the_same_name_and_another_body_is_409() {
        let state = test_state().await;
        let app = app(&state);
        seed_job(
            &state.pool,
            JOB,
            "open",
            vec![branch("base", "queued", DOCS, &[OTHER_DOCS], None)],
            &[],
        )
        .await;
        let added = post(
            &app,
            &branches_uri(JOB),
            docs_branch_body("notes", &[SHARED]),
        )
        .await;
        assert_first_call(&added);
        let before = loaded(&state.pool, JOB).await.manifest;

        for body in [
            json!({ "name": "notes", "paths": ["<state_dir>/plans/third.md"], "layer": DOCS }),
            json!({ "name": "notes", "paths": [SHARED], "layer": FREE_LAYER }),
            json!({ "name": "notes", "paths": [SHARED], "layer": DOCS, "base": "base" }),
        ] {
            let response = post(&app, &branches_uri(JOB), body.clone()).await;

            assert_error(&response, StatusCode::CONFLICT);
            assert_ne!(response.1["replayed"], json!(true), "{body:?}");
        }
        assert_eq!(loaded(&state.pool, JOB).await.manifest, before);
    }

    #[tokio::test]
    async fn post_branch_overlapping_a_stranger_is_409_naming_it() {
        let state = test_state().await;
        seed_job(
            &state.pool,
            JOB,
            "open",
            vec![branch("stranger-z", "queued", DOCS, &[SHARED], None)],
            &[],
        )
        .await;

        let response = post(
            &app(&state),
            &branches_uri(JOB),
            docs_branch_body("notes", &[SHARED]),
        )
        .await;

        assert_error_naming(&response, StatusCode::CONFLICT, "stranger-z");
        assert!(
            !loaded(&state.pool, JOB)
                .await
                .manifest
                .branches
                .contains_key("notes")
        );
    }

    #[tokio::test]
    async fn post_branch_overlapping_its_base_chain_is_200() {
        let state = test_state().await;
        seed_job(
            &state.pool,
            JOB,
            "open",
            vec![
                branch("grand", "queued", DOCS, &[SHARED], None),
                branch("parent", "queued", DOCS, &[SHARED], Some("grand")),
            ],
            &[],
        )
        .await;

        let response = post(
            &app(&state),
            &branches_uri(JOB),
            json!({ "name": "notes", "paths": [SHARED], "layer": DOCS, "base": "parent" }),
        )
        .await;

        assert_first_call(&response);
        let job = loaded(&state.pool, JOB).await;
        assert_eq!(
            job.manifest.branches["notes"].base.as_deref(),
            Some("parent")
        );
    }

    #[tokio::test]
    async fn post_branch_finds_the_stranger_behind_a_chain_branch_that_sorts_first() {
        let state = test_state().await;
        seed_job(
            &state.pool,
            JOB,
            "open",
            vec![
                branch("chain-a", "queued", DOCS, &[SHARED], None),
                branch("stranger-z", "queued", DOCS, &[SHARED], None),
            ],
            &[],
        )
        .await;

        let response = post(
            &app(&state),
            &branches_uri(JOB),
            json!({ "name": "notes", "paths": [SHARED], "layer": DOCS, "base": "chain-a" }),
        )
        .await;

        assert_error_naming(&response, StatusCode::CONFLICT, "stranger-z");
    }

    #[tokio::test]
    async fn post_branch_inside_its_parent_paths_is_200() {
        let state = test_state().await;
        seed_job(
            &state.pool,
            JOB,
            "open",
            vec![branch("api", "building", DOCS, &[SHARED], None)],
            &[],
        )
        .await;

        let response = post(
            &app(&state),
            &branches_uri(JOB),
            json!({ "name": "notes", "paths": [SHARED], "layer": DOCS, "parent": "api" }),
        )
        .await;

        assert_first_call(&response);
        let job = loaded(&state.pool, JOB).await;
        assert_eq!(
            job.manifest.branches["notes"].parent.as_deref(),
            Some("api")
        );
    }

    #[tokio::test]
    async fn post_branch_overlapping_a_sibling_under_one_parent_is_409() {
        let state = test_state().await;
        let mut sibling = branch("sibling", "queued", DOCS, &[SHARED], None);
        sibling.parent = Some("api".to_owned());
        seed_job(
            &state.pool,
            JOB,
            "open",
            vec![branch("api", "building", DOCS, &[SHARED], None), sibling],
            &[],
        )
        .await;

        let response = post(
            &app(&state),
            &branches_uri(JOB),
            json!({ "name": "notes", "paths": [SHARED], "layer": DOCS, "parent": "api" }),
        )
        .await;

        assert_error_naming(&response, StatusCode::CONFLICT, "sibling");
    }

    #[tokio::test]
    async fn post_branch_under_a_parked_parent_is_422_unless_the_start_was_already_queued() {
        let state = test_state().await;
        seed_job(
            &state.pool,
            JOB,
            "open",
            vec![branch("api", "parked", DOCS, &[SHARED], None)],
            &[],
        )
        .await;

        // A brand-new start against a parked parent is still refused.
        let response = post(
            &app(&state),
            &branches_uri(JOB),
            json!({ "name": "notes", "paths": [SHARED], "layer": DOCS, "parent": "api" }),
        )
        .await;
        assert_error_naming(&response, StatusCode::UNPROCESSABLE_ENTITY, "parked");

        // A start accepted as queued while the parent was live is admitted when its slot frees.
        let response = post(
            &app(&state),
            &branches_uri(JOB),
            json!({
                "name": "notes", "paths": [SHARED], "layer": DOCS, "parent": "api",
                "queued": true,
            }),
        )
        .await;
        assert_first_call(&response);
        let job = loaded(&state.pool, JOB).await;
        assert_eq!(
            job.manifest.branches["notes"].parent.as_deref(),
            Some("api")
        );
    }

    #[tokio::test]
    async fn post_branch_with_an_unknown_or_finished_parent_is_422() {
        let state = test_state().await;
        seed_job(
            &state.pool,
            JOB,
            "open",
            vec![branch("old", "merged", DOCS, &[SHARED], None)],
            &[],
        )
        .await;

        for parent in ["ghost", "old"] {
            let response = post(
                &app(&state),
                &branches_uri(JOB),
                json!({ "name": "notes", "paths": [SHARED], "layer": DOCS, "parent": parent }),
            )
            .await;
            assert_error_naming(&response, StatusCode::UNPROCESSABLE_ENTITY, parent);
        }
        assert!(
            !loaded(&state.pool, JOB)
                .await
                .manifest
                .branches
                .contains_key("notes")
        );
    }

    #[tokio::test]
    async fn post_branch_overlapping_a_merged_branch_is_200() {
        let state = test_state().await;
        seed_job(
            &state.pool,
            JOB,
            "open",
            vec![branch("old", "merged", CORE, &[SHARED], None)],
            &[],
        )
        .await;

        let response = post(
            &app(&state),
            &branches_uri(JOB),
            docs_branch_body("notes", &[SHARED]),
        )
        .await;

        assert_first_call(&response);
    }

    #[tokio::test]
    async fn post_branch_on_an_unknown_job_is_404() {
        let state = test_state().await;

        let response = post(
            &app(&state),
            &branches_uri("no-such-job"),
            docs_branch_body("notes", &[SHARED]),
        )
        .await;

        assert_error(&response, StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn abandon_finishes_the_job_drops_queued_branches_and_pending_starts() {
        let state = test_state().await;
        let app = app(&state);
        let branches = vec![
            branch("waiting", "queued", CORE, &[CODE_PATH], None),
            branch("landed", "merged", CORE, &[OTHER_CODE_PATH], None),
        ];
        seed_job(&state.pool, JOB, "open", branches, &[]).await;
        let mut job = loaded(&state.pool, JOB).await;
        job.manifest.extra.insert(
            "pending_starts".to_owned(),
            json!({ "later": { "caller": "n", "layer": "code" } }),
        );
        store::update(&state.pool, &job).await.unwrap();

        let (status, body) = post(
            &app,
            &format!("/trees/{JOB}/abandon"),
            json!({ "reason": "stuck" }),
        )
        .await;

        assert_eq!(status, StatusCode::OK, "{body:?}");
        assert_eq!(body["dropped_branches"], json!(["waiting"]));
        assert_eq!(body["dropped_pending_starts"], json!(["later"]));
        let job = loaded(&state.pool, JOB).await;
        assert_eq!(job.state, "finished");
        assert_eq!(job.manifest.state, "finished");
        assert_eq!(job.manifest.extra["finish"]["status"], json!("abandoned"));
        assert_eq!(job.manifest.extra["finish"]["reason"], json!("stuck"));
        assert!(!job.manifest.extra.contains_key("pending_starts"));
        assert_eq!(job.manifest.branches["waiting"].state, "dropped");
        assert_eq!(
            job.manifest.branches["waiting"].extra["drop_reason"],
            json!("stuck")
        );
        assert_eq!(job.manifest.branches["landed"].state, "merged");

        let (again, replay) = post(
            &app,
            &format!("/trees/{JOB}/abandon"),
            json!({ "reason": "stuck" }),
        )
        .await;
        assert_eq!(again, StatusCode::OK);
        assert_eq!(replay["replayed"], json!(true));
    }

    #[tokio::test]
    async fn abandon_with_live_branches_is_409_unless_forced() {
        let state = test_state().await;
        let app = app(&state);
        let branches = vec![
            branch("busy", "building", CORE, &[CODE_PATH], None),
            branch("fixer", "fixing", CORE, &[OTHER_CODE_PATH], None),
        ];
        seed_job(&state.pool, JOB, "open", branches, &[]).await;
        let uri = format!("/trees/{JOB}/abandon");

        let (status, body) = post(&app, &uri, json!({ "reason": "stuck" })).await;
        assert_eq!(status, StatusCode::CONFLICT, "{body:?}");
        assert!(body["error"].as_str().unwrap().contains("busy"));
        assert_eq!(loaded(&state.pool, JOB).await.state, "open");

        let (status, body) = post(&app, &uri, json!({ "reason": "stuck", "force": true })).await;
        assert_eq!(status, StatusCode::OK, "{body:?}");
        let job = loaded(&state.pool, JOB).await;
        assert_eq!(job.state, "finished");
        assert_eq!(job.manifest.extra["finish"]["forced"], json!(true));
        assert_eq!(job.manifest.branches["busy"].state, "building");
    }

    #[tokio::test]
    async fn abandon_takes_an_open_branch_with_no_node_as_no_live_work_and_drops_it() {
        let state = test_state().await;
        let app = app(&state);
        // A start refused after its open left this one: opened, never bound to a node.
        let branches = vec![branch("ghost", "open", CORE, &[CODE_PATH], None)];
        seed_job(&state.pool, JOB, "open", branches, &[]).await;

        let (status, body) = post(
            &app,
            &format!("/trees/{JOB}/abandon"),
            json!({ "reason": "stuck" }),
        )
        .await;

        assert_eq!(status, StatusCode::OK, "{body:?}");
        assert_eq!(body["live_branches_left"], json!([]));
        assert_eq!(body["dropped_branches"], json!(["ghost"]));
        let job = loaded(&state.pool, JOB).await;
        assert_eq!(job.manifest.branches["ghost"].state, "dropped");
        assert_eq!(job.manifest.extra["finish"]["forced"], json!(false));
    }

    #[tokio::test]
    async fn post_branch_keeps_the_caller_that_added_the_branch() {
        let state = test_state().await;
        let app = app(&state);
        seed_job(&state.pool, JOB, "open", Vec::new(), &[]).await;

        let (status, body) = post(
            &app,
            &branches_uri(JOB),
            json!({ "name": "notes", "paths": [SHARED], "layer": DOCS, "caller": "node-x" }),
        )
        .await;

        assert_eq!(status, StatusCode::OK, "{body:?}");
        let job = loaded(&state.pool, JOB).await;
        assert_eq!(
            job.manifest.branches["notes"].extra["start_caller"],
            json!("node-x")
        );
    }

    #[tokio::test]
    async fn abandon_needs_a_reason_and_a_known_job() {
        let state = test_state().await;
        let app = app(&state);
        seed_job(&state.pool, JOB, "open", Vec::new(), &[]).await;

        let (status, _) = post(&app, &format!("/trees/{JOB}/abandon"), json!({})).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        let (status, _) = post(&app, "/trees/nope/abandon", json!({ "reason": "x" })).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn post_branch_on_a_finished_job_is_409_and_adds_nothing() {
        let state = test_state().await;
        seed_job(&state.pool, JOB, "finished", Vec::new(), &[]).await;

        let response = post(
            &app(&state),
            &branches_uri(JOB),
            docs_branch_body("notes", &[SHARED]),
        )
        .await;

        assert_error(&response, StatusCode::CONFLICT);
        assert!(loaded(&state.pool, JOB).await.manifest.branches.is_empty());
    }

    #[tokio::test]
    async fn post_branch_with_an_unknown_base_is_422() {
        let state = test_state().await;
        seed_job(&state.pool, JOB, "open", Vec::new(), &[]).await;

        let response = post(
            &app(&state),
            &branches_uri(JOB),
            json!({ "name": "notes", "paths": [SHARED], "layer": DOCS, "base": "ghost" }),
        )
        .await;

        assert_error_naming(&response, StatusCode::UNPROCESSABLE_ENTITY, "ghost");
        assert!(loaded(&state.pool, JOB).await.manifest.branches.is_empty());
    }

    /// A single tracked path among allowed ones is enough, or a docs branch could reach the tree.
    #[tokio::test]
    async fn post_branch_of_the_docs_layer_with_a_tracked_path_is_422() {
        let state = test_state().await;
        let app = app(&state);
        seed_job(&state.pool, JOB, "open", Vec::new(), &[]).await;

        for paths in [vec![CODE_PATH], vec![SHARED, CODE_PATH]] {
            let response = post(&app, &branches_uri(JOB), docs_branch_body("notes", &paths)).await;

            assert_error_naming(&response, StatusCode::UNPROCESSABLE_ENTITY, CODE_PATH);
        }
        assert!(loaded(&state.pool, JOB).await.manifest.branches.is_empty());
    }

    /// The retired `.ai/` layout is not a path a docs branch may write.
    #[tokio::test]
    async fn post_branch_of_the_docs_layer_with_a_retired_ai_path_is_422() {
        let state = test_state().await;
        let app = app(&state);
        seed_job(&state.pool, JOB, "open", Vec::new(), &[]).await;

        let retired = ".ai/plans/x.md";
        let response = post(
            &app,
            &branches_uri(JOB),
            docs_branch_body("notes", &[retired]),
        )
        .await;

        assert_error_naming(&response, StatusCode::UNPROCESSABLE_ENTITY, retired);
        assert!(loaded(&state.pool, JOB).await.manifest.branches.is_empty());
    }

    #[tokio::test]
    async fn post_branch_of_the_docs_layer_accepts_a_state_dir_token_path() {
        let state = test_state().await;
        let app = app(&state);
        seed_job(&state.pool, JOB, "open", Vec::new(), &[]).await;

        let response = post(
            &app,
            &branches_uri(JOB),
            docs_branch_body("notes", &["<state_dir>/plans/new.md"]),
        )
        .await;

        assert_first_call(&response);
        let (status, read) = get(&app, &format!("/trees/{JOB}")).await;
        assert_eq!(status, StatusCode::OK, "{read:?}");
        let added = &read["manifest"]["branches"]["notes"];
        assert_eq!(added["state"], json!("queued"));
        assert_eq!(added["paths"], json!(["<state_dir>/plans/new.md"]));
    }

    /// A layer measured beyond any real disk, so this refusal holds whatever the machine has free.
    #[tokio::test]
    async fn post_branch_not_admitted_for_disk_is_409_with_reasons() {
        let state = test_state().await;
        seed_job(
            &state.pool,
            JOB,
            "open",
            Vec::new(),
            &[(HUGE_LAYER, HUGE_GB)],
        )
        .await;

        let response = post(
            &app(&state),
            &branches_uri(JOB),
            json!({ "name": "big", "paths": [CODE_PATH], "layer": HUGE_LAYER }),
        )
        .await;

        assert_error(&response, StatusCode::CONFLICT);
        let reasons = response.1["reasons"].as_array().expect("a reasons array");
        assert!(
            reasons
                .iter()
                .any(|reason| reason.as_str().is_some_and(|text| text.contains("disk"))),
            "{reasons:?}"
        );
        assert!(loaded(&state.pool, JOB).await.manifest.branches.is_empty());
    }

    fn branch_start_uri(job: &str) -> String {
        format!("/trees/{job}/branch_start")
    }

    fn branch_start_body(name: &str, layer: &str) -> Value {
        json!({
            "name": name,
            "goal": "Do the work",
            "prompt": "Do not run.",
            "owned_paths": [CODE_PATH],
            "layer": layer,
            "node_id": format!("{JOB}-root"),
        })
    }

    async fn table_rows(pool: &SqlitePool, table: &str) -> i64 {
        sqlx::query_scalar(sqlx::AssertSqlSafe(format!("SELECT COUNT(*) FROM {table}")))
            .fetch_one(pool)
            .await
            .unwrap()
    }

    /// A start the disk alone refuses is a congestion wait: remembered and answered 200 `pending`,
    /// with no owner decision and nobody parked.
    #[tokio::test]
    async fn branch_start_refused_for_disk_alone_records_a_pending_start_without_asking() {
        let state = test_state().await;
        seed_job(
            &state.pool,
            JOB,
            "open",
            Vec::new(),
            &[(HUGE_LAYER, HUGE_GB)],
        )
        .await;
        let app = app(&state);
        let decisions_before = table_rows(&state.pool, "decisions").await;

        let first = post(
            &app,
            &branch_start_uri(JOB),
            branch_start_body("big", HUGE_LAYER),
        )
        .await;
        assert_eq!(first.0, StatusCode::OK, "{:?}", first.1);
        assert_eq!(first.1["pending"], json!(true), "{:?}", first.1);

        // The pending start is stored under the manifest, with the body to replay.
        let job = loaded(&state.pool, JOB).await;
        assert!(job.manifest.branches.is_empty(), "no branch is added");
        let record = &job.manifest.extra["pending_starts"]["big"];
        assert_eq!(record["caller"], json!(format!("{JOB}-root")), "{record}");
        assert_eq!(record["layer"], json!(HUGE_LAYER), "{record}");
        assert_eq!(record["goal"], json!("Do the work"), "{record}");
        assert_eq!(record["prompt"], json!("Do not run."), "{record}");
        assert_eq!(record["paths"], json!([CODE_PATH]), "{record}");

        // No decision is opened and nobody is parked.
        assert_eq!(table_rows(&state.pool, "decisions").await, decisions_before);
        assert!(job.manifest.branches.values().all(|b| b.state != "parked"));

        // The same refusal again keeps one record.
        let again = post(
            &app,
            &branch_start_uri(JOB),
            branch_start_body("big", HUGE_LAYER),
        )
        .await;
        assert_eq!(again.0, StatusCode::OK, "{:?}", again.1);
        let job = loaded(&state.pool, JOB).await;
        assert_eq!(
            job.manifest.extra["pending_starts"]
                .as_object()
                .unwrap()
                .len(),
            1
        );
        assert_eq!(table_rows(&state.pool, "decisions").await, decisions_before);
    }

    /// The per-tree cap is a wait: the start is stored, and nobody is asked.
    #[tokio::test]
    async fn branch_start_refused_for_the_cap_is_queued() {
        let state = test_state().await;
        seed_job(
            &state.pool,
            JOB,
            "open",
            live_branches(CAP, "building", FREE_LAYER),
            &[(FREE_LAYER, 0.0)],
        )
        .await;
        let decisions_before = table_rows(&state.pool, "decisions").await;

        let response = post(
            &app(&state),
            &branch_start_uri(JOB),
            branch_start_body("api", FREE_LAYER),
        )
        .await;

        assert_eq!(response.0, StatusCode::OK, "{:?}", response.1);
        assert_eq!(response.1["pending"], json!(true), "{:?}", response.1);
        let job = loaded(&state.pool, JOB).await;
        assert!(!job.manifest.branches.contains_key("api"));
        assert!(job.manifest.extra["pending_starts"]["api"].is_object());
        assert_eq!(table_rows(&state.pool, "decisions").await, decisions_before);
    }

    /// Four live branches at no cost: the default cap refuses whatever the disk holds.
    #[tokio::test]
    async fn post_branch_not_admitted_at_the_cap_is_409_with_reasons() {
        let state = test_state().await;
        seed_job(
            &state.pool,
            JOB,
            "open",
            live_branches(CAP, "building", FREE_LAYER),
            &[(FREE_LAYER, 0.0)],
        )
        .await;

        let response = post(
            &app(&state),
            &branches_uri(JOB),
            json!({ "name": "api", "paths": [CODE_PATH], "layer": FREE_LAYER }),
        )
        .await;

        assert_error(&response, StatusCode::CONFLICT);
        let reasons = response.1["reasons"].as_array().expect("a reasons array");
        assert!(
            reasons.iter().any(|reason| reason
                .as_str()
                .is_some_and(|text| text.contains("max_live_branches"))),
            "{reasons:?}"
        );
    }

    #[tokio::test]
    async fn post_branch_admits_a_docs_layer_at_the_cap() {
        let state = test_state().await;
        seed_job(
            &state.pool,
            JOB,
            "open",
            live_branches(CAP, "building", FREE_LAYER),
            &[(FREE_LAYER, 0.0)],
        )
        .await;

        let response = post(
            &app(&state),
            &branches_uri(JOB),
            docs_branch_body("notes", &[SHARED]),
        )
        .await;

        assert_first_call(&response);
    }

    #[tokio::test]
    async fn post_branch_refuses_a_missing_or_null_required_field_with_400() {
        let state = test_state().await;
        let app = app(&state);
        seed_job(&state.pool, JOB, "open", Vec::new(), &[]).await;

        for field in ["name", "paths", "layer"] {
            let mut absent = docs_branch_body("notes", &[SHARED]);
            absent.as_object_mut().unwrap().remove(field);
            let mut null = docs_branch_body("notes", &[SHARED]);
            null[field] = Value::Null;

            for body in [absent, null] {
                let response = post(&app, &branches_uri(JOB), body).await;

                assert_error_naming(&response, StatusCode::BAD_REQUEST, field);
            }
        }
        assert!(loaded(&state.pool, JOB).await.manifest.branches.is_empty());
    }

    #[tokio::test]
    async fn post_branch_refuses_malformed_json_with_400() {
        let state = test_state().await;
        seed_job(&state.pool, JOB, "open", Vec::new(), &[]).await;

        let response = post_raw(&app(&state), &branches_uri(JOB), "{not json").await;

        assert_error(&response, StatusCode::BAD_REQUEST);
    }

    // ----- POST /trees/{id}/nodes/{n}/transition: branch states -----

    #[tokio::test]
    async fn transition_moves_the_branch_of_the_node_and_persists_it() {
        let state = test_state().await;
        seed_one_branch(&state.pool, "queued").await;

        let (status, body) = move_branch(&app(&state), JOB, NODE, "open", KEY).await;

        assert_eq!(status, StatusCode::OK, "{body:?}");
        assert!(body["result"].is_string(), "{body:?}");
        assert_eq!(body["replayed"], json!(false));
        assert_eq!(branch_state(&state.pool, JOB, BRANCH).await, "open");
        let rows: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM tree_transitions
             WHERE node_id = ? AND transition = 'open' AND key = ?",
        )
        .bind(NODE)
        .bind(KEY)
        .fetch_one(&state.pool)
        .await
        .unwrap();
        assert_eq!(rows, 1);
    }

    #[tokio::test]
    async fn transition_replay_returns_the_stored_result_and_does_not_move_the_branch_back() {
        let state = test_state().await;
        let app = app(&state);
        seed_one_branch(&state.pool, "queued").await;
        let (_, first) = move_branch(&app, JOB, NODE, "open", KEY).await;
        let (status, _) = move_branch(&app, JOB, NODE, "building", "key-2").await;
        assert_eq!(status, StatusCode::OK);

        // `building` to `open` is illegal, so a replay that re-applied would answer 409.
        let (status, replay) = move_branch(&app, JOB, NODE, "open", KEY).await;

        assert_eq!(status, StatusCode::OK, "{replay:?}");
        assert_eq!(replay["replayed"], json!(true));
        assert_eq!(replay["result"], first["result"]);
        assert_eq!(branch_state(&state.pool, JOB, BRANCH).await, "building");
        assert_eq!(transition_rows(&state.pool).await, 2);
    }

    /// The key is per node and transition, so one key may serve two transitions.
    #[tokio::test]
    async fn transition_with_the_same_key_and_another_transition_is_no_replay() {
        let state = test_state().await;
        let app = app(&state);
        seed_one_branch(&state.pool, "queued").await;
        move_branch(&app, JOB, NODE, "open", KEY).await;

        let (status, body) = move_branch(&app, JOB, NODE, "building", KEY).await;

        assert_eq!(status, StatusCode::OK, "{body:?}");
        assert_eq!(body["replayed"], json!(false));
        assert_eq!(branch_state(&state.pool, JOB, BRANCH).await, "building");
    }

    #[tokio::test]
    async fn transition_that_is_illegal_is_409_and_spends_no_key() {
        let state = test_state().await;
        let app = app(&state);
        seed_one_branch(&state.pool, "queued").await;

        let refused = move_branch(&app, JOB, NODE, "merged", KEY).await;

        assert_error(&refused, StatusCode::CONFLICT);
        assert_eq!(branch_state(&state.pool, JOB, BRANCH).await, "queued");
        assert_eq!(transition_rows(&state.pool).await, 0);

        // Walked to where `merged` is legal, the very key that was refused now succeeds.
        for (index, step) in ["open", "building", "gating", "green"]
            .into_iter()
            .enumerate()
        {
            let (status, body) = move_branch(&app, JOB, NODE, step, &format!("step-{index}")).await;
            assert_eq!(status, StatusCode::OK, "{step}: {body:?}");
        }
        let (status, body) = move_branch(&app, JOB, NODE, "merged", KEY).await;
        assert_eq!(status, StatusCode::OK, "{body:?}");
        assert_eq!(body["replayed"], json!(false));
        assert_eq!(branch_state(&state.pool, JOB, BRANCH).await, "merged");
    }

    /// `apply_transition` narrows a parked branch to the state it was parked from; the plain
    /// `can_transition` table would let it resume anywhere parkable.
    #[tokio::test]
    async fn transition_of_a_parked_branch_goes_through_apply_transition() {
        let state = test_state().await;
        let app = app(&state);
        let mut parked = with_node(branch(BRANCH, "parked", CORE, &[CODE_PATH], None), NODE);
        parked.park = Some(json!({ "prev_state": "building" }));
        seed_job(&state.pool, JOB, "open", vec![parked], &[]).await;

        let refused = move_branch(&app, JOB, NODE, "open", KEY).await;
        assert_error(&refused, StatusCode::CONFLICT);

        let (status, body) = move_branch(&app, JOB, NODE, "building", KEY).await;
        assert_eq!(status, StatusCode::OK, "{body:?}");
        assert_eq!(branch_state(&state.pool, JOB, BRANCH).await, "building");
    }

    /// A dropped branch leaves no open decision: the park record names only the last one, so an
    /// earlier park of the same node must not stay open in `open_decisions`.
    #[tokio::test]
    async fn transition_to_dropped_closes_every_open_park_decision_of_the_node() {
        let state = test_state().await;
        let app = app(&state);
        seed_one_branch(&state.pool, "queued").await;
        seed_decision(&state.pool, "d-first", NODE, "First park?", "open").await;
        seed_decision(&state.pool, "d-last", NODE, "Second park?", "open").await;
        park_on(&state.pool, "d-last").await;

        let (status, body) = move_branch(&app, JOB, NODE, "dropped", KEY).await;
        assert_eq!(status, StatusCode::OK, "{body:?}");
        assert_eq!(branch_state(&state.pool, JOB, BRANCH).await, "dropped");

        let open: Vec<(String,)> = sqlx::query_as(
            "SELECT id FROM decisions WHERE tree_id = ? AND node_id = ? AND status = 'open'",
        )
        .bind(JOB)
        .bind(NODE)
        .fetch_all(&state.pool)
        .await
        .unwrap();
        assert!(open.is_empty(), "open decisions left: {open:?}");
        let (_, tree) = get(&app, &format!("/trees/{JOB}")).await;
        assert_eq!(tree["open_decisions"], json!([]));
    }

    /// `done` is no member of `BRANCH_STATES`, yet the engine knows it for the docs layer alone.
    #[tokio::test]
    async fn transition_to_done_is_known_and_legal_only_on_a_docs_branch() {
        let state = test_state().await;
        let app = app(&state);
        let docs = with_node(
            branch("notes", "building", DOCS, &[SHARED], None),
            "node-notes",
        );
        let code = with_node(branch(BRANCH, "building", CORE, &[CODE_PATH], None), NODE);
        seed_job(&state.pool, JOB, "open", vec![docs, code], &[]).await;

        let (status, body) = move_branch(&app, JOB, "node-notes", "done", KEY).await;
        assert_eq!(status, StatusCode::OK, "{body:?}");
        assert_eq!(branch_state(&state.pool, JOB, "notes").await, "done");

        let refused = move_branch(&app, JOB, NODE, "done", KEY).await;
        assert_error(&refused, StatusCode::CONFLICT);
    }

    #[tokio::test]
    async fn transition_with_an_unknown_name_is_422_and_spends_no_key() {
        let state = test_state().await;
        seed_one_branch(&state.pool, "queued").await;

        let response = move_branch(&app(&state), JOB, NODE, "teleport", KEY).await;

        assert_error(&response, StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(branch_state(&state.pool, JOB, BRANCH).await, "queued");
        assert_eq!(transition_rows(&state.pool).await, 0);
    }

    #[tokio::test]
    async fn transition_on_a_node_of_another_job_is_404_and_moves_nothing() {
        let state = test_state().await;
        seed_one_branch(&state.pool, "queued").await;
        let other = with_node(
            branch("web", "queued", CORE, &[OTHER_CODE_PATH], None),
            "node-web",
        );
        seed_job(&state.pool, OTHER_JOB, "open", vec![other], &[]).await;

        let response = move_branch(&app(&state), JOB, "node-web", "open", KEY).await;

        assert_error(&response, StatusCode::NOT_FOUND);
        assert_eq!(branch_state(&state.pool, OTHER_JOB, "web").await, "queued");
        assert_eq!(transition_rows(&state.pool).await, 0);
    }

    #[tokio::test]
    async fn transition_on_an_unknown_node_or_job_is_404() {
        let state = test_state().await;
        let app = app(&state);
        seed_one_branch(&state.pool, "queued").await;

        for (job, node) in [(JOB, "no-such-node"), ("no-such-job", NODE)] {
            let response = move_branch(&app, job, node, "open", KEY).await;

            assert_error(&response, StatusCode::NOT_FOUND);
        }
        assert_eq!(transition_rows(&state.pool).await, 0);
    }

    #[tokio::test]
    async fn transition_refuses_a_missing_or_null_required_field_with_400() {
        let state = test_state().await;
        let app = app(&state);
        seed_one_branch(&state.pool, "queued").await;

        for body in [
            json!({ "key": KEY }),
            json!({ "transition": null, "key": KEY }),
            json!({ "transition": "open" }),
            json!({ "transition": "open", "key": null }),
        ] {
            let response = post(&app, &transition_uri(JOB, NODE), body).await;

            assert_error(&response, StatusCode::BAD_REQUEST);
        }
        assert_eq!(branch_state(&state.pool, JOB, BRANCH).await, "queued");
    }

    #[tokio::test]
    async fn transition_refuses_malformed_json_with_400() {
        let state = test_state().await;
        seed_one_branch(&state.pool, "queued").await;

        let response = post_raw(&app(&state), &transition_uri(JOB, NODE), "{not json").await;

        assert_error(&response, StatusCode::BAD_REQUEST);
    }

    // ----- POST /trees/{id}/nodes/{n}/transition: launch -----

    fn launch_body(key: &str) -> Value {
        json!({ "transition": "launch", "key": key, "prompt": "do it", "mode": "shadow" })
    }

    /// Worktree mode with no project and no cwd is `CreateRunError::Invalid`, raised before any run
    /// row exists.
    fn failing_launch_body(key: &str) -> Value {
        json!({ "transition": "launch", "key": key, "prompt": "do it", "mode": "worktree" })
    }

    /// The run id a launch answered, which is the id `launch` stores as the transition's result.
    fn launched_run(response: &(StatusCode, Value)) -> i64 {
        assert_eq!(response.0, StatusCode::OK, "{:?}", response.1);
        response.1["result"]
            .as_str()
            .and_then(|text| text.parse().ok())
            .unwrap_or_else(|| panic!("no run id in {:?}", response.1))
    }

    #[tokio::test]
    async fn launch_starts_one_run_and_links_it_on_the_node() {
        let state = test_state().await;
        seed_one_branch(&state.pool, "building").await;

        let response = post(&app(&state), &transition_uri(JOB, NODE), launch_body(KEY)).await;

        let run_id = launched_run(&response);
        assert_eq!(run_rows(&state.pool).await, 1);
        assert_eq!(
            node_run_id(&state.pool, NODE).await,
            Some(run_id.to_string())
        );
        let (prompt, mode): (String, String) =
            sqlx::query_as("SELECT prompt, mode FROM runs WHERE id = ?")
                .bind(run_id)
                .fetch_one(&state.pool)
                .await
                .unwrap();
        // A tree node's run always opens with the headless preamble.
        assert!(prompt.starts_with(crate::tree_job::node_run::HEADLESS_PREAMBLE));
        assert!(prompt.ends_with("\n\ndo it"));
        assert_eq!(mode, "shadow");
    }

    #[tokio::test]
    async fn launch_replay_returns_the_same_run_and_creates_no_second() {
        let state = test_state().await;
        let app = app(&state);
        seed_one_branch(&state.pool, "building").await;
        let first = launched_run(&post(&app, &transition_uri(JOB, NODE), launch_body(KEY)).await);

        let replay = launched_run(&post(&app, &transition_uri(JOB, NODE), launch_body(KEY)).await);

        assert_eq!(replay, first);
        assert_eq!(run_rows(&state.pool).await, 1);
    }

    /// A plain `apply` or `launch` would leave an empty reservation and poison the key.
    #[tokio::test]
    async fn launch_whose_create_fails_refuses_and_the_same_key_then_starts_the_run() {
        let state = test_state().await;
        let app = app(&state);
        seed_one_branch(&state.pool, "building").await;

        let (status, body) = post(&app, &transition_uri(JOB, NODE), failing_launch_body(KEY)).await;

        assert!(
            status.is_client_error() || status.is_server_error(),
            "{status}: {body:?}"
        );
        assert!(body["error"].is_string(), "{body:?}");
        assert_eq!(run_rows(&state.pool).await, 0);
        assert_eq!(node_run_id(&state.pool, NODE).await, None);

        let retried = post(&app, &transition_uri(JOB, NODE), launch_body(KEY)).await;

        let run_id = launched_run(&retried);
        assert_eq!(run_rows(&state.pool).await, 1);
        assert_eq!(
            node_run_id(&state.pool, NODE).await,
            Some(run_id.to_string())
        );

        let replay = post(&app, &transition_uri(JOB, NODE), launch_body(KEY)).await;

        assert_eq!(launched_run(&replay), run_id);
        assert_eq!(run_rows(&state.pool).await, 1);
    }

    #[tokio::test]
    async fn launch_without_a_prompt_is_422_and_spends_no_key() {
        let state = test_state().await;
        let app = app(&state);
        seed_one_branch(&state.pool, "building").await;

        for body in [
            json!({ "transition": "launch", "key": KEY, "mode": "shadow" }),
            json!({ "transition": "launch", "key": KEY, "mode": "shadow", "prompt": null }),
        ] {
            let response = post(&app, &transition_uri(JOB, NODE), body).await;

            assert_error_naming(&response, StatusCode::UNPROCESSABLE_ENTITY, "prompt");
        }
        assert_eq!(run_rows(&state.pool).await, 0);
        assert_eq!(transition_rows(&state.pool).await, 0);

        let response = post(&app, &transition_uri(JOB, NODE), launch_body(KEY)).await;

        launched_run(&response);
    }

    #[tokio::test]
    async fn launch_on_a_node_of_another_job_is_404_and_creates_no_run() {
        let state = test_state().await;
        seed_one_branch(&state.pool, "building").await;
        let other = with_node(
            branch("web", "building", CORE, &[OTHER_CODE_PATH], None),
            "node-web",
        );
        seed_job(&state.pool, OTHER_JOB, "open", vec![other], &[]).await;

        let response = post(
            &app(&state),
            &transition_uri(JOB, "node-web"),
            launch_body(KEY),
        )
        .await;

        assert_error(&response, StatusCode::NOT_FOUND);
        assert_eq!(run_rows(&state.pool).await, 0);
        assert_eq!(node_run_id(&state.pool, "node-web").await, None);
    }

    #[tokio::test]
    async fn launch_does_not_move_the_branch() {
        let state = test_state().await;
        seed_one_branch(&state.pool, "building").await;

        let response = post(&app(&state), &transition_uri(JOB, NODE), launch_body(KEY)).await;

        launched_run(&response);
        assert_eq!(branch_state(&state.pool, JOB, BRANCH).await, "building");
    }

    /// The route and the recovering launch must read one key space, or a route replay could start a
    /// second run.
    #[tokio::test]
    async fn launch_route_and_launch_recovering_share_the_key() {
        let state = test_state().await;
        seed_one_branch(&state.pool, "building").await;
        let routed =
            launched_run(&post(&app(&state), &transition_uri(JOB, NODE), launch_body(KEY)).await);

        let direct: Result<i64, NodeRunError> =
            launch_recovering(&state, NODE, KEY, "do it".to_owned(), None, None, "shadow").await;

        assert_eq!(direct.unwrap(), routed);
        assert_eq!(run_rows(&state.pool).await, 1);
    }

    // ----- relaunch -----

    fn relaunch_body(key: &str, prompt: Option<&str>) -> Value {
        json!({ "transition": "relaunch", "key": key, "prompt": prompt })
    }

    /// The launch the branch was first started with, as `branch_start` stores it.
    async fn store_base_launch(pool: &SqlitePool) {
        crate::tree_job::open::save_launch(
            pool,
            &crate::tree_job::open::StoredLaunch {
                node_id: NODE.to_owned(),
                key: "branch-api".to_owned(),
                prompt: "the node packet".to_owned(),
                project_id: None,
                cwd: None,
                mode: "shadow".to_owned(),
            },
        )
        .await
        .unwrap();
    }

    async fn stored_prompt(pool: &SqlitePool, key: &str) -> String {
        sqlx::query_scalar("SELECT prompt FROM tree_launches WHERE node_id = ? AND key = ?")
            .bind(NODE)
            .bind(key)
            .fetch_one(pool)
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn relaunch_restarts_a_working_branch_from_its_stored_launch() {
        for working in ["fixing", "building"] {
            let state = test_state().await;
            seed_one_branch(&state.pool, working).await;
            store_base_launch(&state.pool).await;

            let response = post(
                &app(&state),
                &transition_uri(JOB, NODE),
                relaunch_body("revive-1", Some("carry on with the tests")),
            )
            .await;

            let run_id = launched_run(&response);
            assert_eq!(run_rows(&state.pool).await, 1, "{working}");
            assert_eq!(
                node_run_id(&state.pool, NODE).await,
                Some(run_id.to_string())
            );
            let prompt = stored_prompt(&state.pool, "revive-1").await;
            assert!(prompt.starts_with("the node packet"), "{prompt}");
            assert!(prompt.contains("carry on with the tests"), "{prompt}");
            assert_eq!(branch_state(&state.pool, JOB, BRANCH).await, working);
        }
    }

    #[tokio::test]
    async fn relaunch_is_idempotent_per_key() {
        let state = test_state().await;
        seed_one_branch(&state.pool, "fixing").await;
        store_base_launch(&state.pool).await;
        let app = app(&state);

        let first = launched_run(
            &post(
                &app,
                &transition_uri(JOB, NODE),
                relaunch_body("revive-1", None),
            )
            .await,
        );
        let replay = post(
            &app,
            &transition_uri(JOB, NODE),
            relaunch_body("revive-1", None),
        )
        .await;

        assert_eq!(launched_run(&replay), first);
        assert_eq!(replay.1["replayed"], json!(true));
        assert_eq!(run_rows(&state.pool).await, 1);
    }

    #[tokio::test]
    async fn relaunch_refuses_every_other_branch_state_and_creates_no_run() {
        for refused in [
            "dropped",
            "parked",
            "merged",
            "queued",
            "open",
            "gating",
            "green",
            "red",
            "reviewing",
        ] {
            let state = test_state().await;
            seed_one_branch(&state.pool, refused).await;
            store_base_launch(&state.pool).await;

            let response = post(
                &app(&state),
                &transition_uri(JOB, NODE),
                relaunch_body("revive-1", None),
            )
            .await;

            assert_error(&response, StatusCode::CONFLICT);
            assert_eq!(run_rows(&state.pool).await, 0, "{refused}");
            assert_eq!(node_run_id(&state.pool, NODE).await, None, "{refused}");
            assert_eq!(transition_rows(&state.pool).await, 0, "{refused}");
        }
    }

    #[tokio::test]
    async fn relaunch_without_a_stored_launch_fails_and_creates_no_run() {
        let state = test_state().await;
        seed_one_branch(&state.pool, "fixing").await;

        let response = post(
            &app(&state),
            &transition_uri(JOB, NODE),
            relaunch_body("revive-1", None),
        )
        .await;

        assert!(response.0.is_server_error(), "{response:?}");
        assert_eq!(run_rows(&state.pool).await, 0);
    }

    // ----- concurrency -----

    const ROUNDS: usize = 20;

    /// A load and a whole-document write with no lock between them would lose one of the two moves.
    /// Several rounds, because one round may happen not to overlap.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn concurrent_transitions_on_two_branches_both_survive() {
        let state = shared_state().await;
        let app = app(&state);

        for round in 0..ROUNDS {
            let job = format!("job-{round}");
            let (left_node, right_node) = (format!("left-{round}"), format!("right-{round}"));
            let left = with_node(
                branch("left", "queued", CORE, &[CODE_PATH], None),
                &left_node,
            );
            let right = with_node(
                branch("right", "queued", CORE, &[OTHER_CODE_PATH], None),
                &right_node,
            );
            seed_job(&state.pool, &job, "open", vec![left, right], &[]).await;
            let body = json!({ "transition": "open", "key": KEY });

            let (first, second) = tokio::join!(
                spawn_post(&app, transition_uri(&job, &left_node), body.clone()),
                spawn_post(&app, transition_uri(&job, &right_node), body),
            );

            assert_eq!(first.unwrap().0, StatusCode::OK, "round {round}");
            assert_eq!(second.unwrap().0, StatusCode::OK, "round {round}");
            let manifest = loaded(&state.pool, &job).await.manifest;
            assert_eq!(manifest.branches["left"].state, "open", "round {round}");
            assert_eq!(manifest.branches["right"].state, "open", "round {round}");
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn concurrent_transitions_with_one_key_move_the_branch_once() {
        let state = shared_state().await;
        let app = app(&state);

        for round in 0..ROUNDS {
            let job = format!("job-{round}");
            let node = format!("node-{round}");
            let only = with_node(branch(BRANCH, "queued", CORE, &[CODE_PATH], None), &node);
            seed_job(&state.pool, &job, "open", vec![only], &[]).await;
            let body = json!({ "transition": "open", "key": KEY });

            let (first, second) = tokio::join!(
                spawn_post(&app, transition_uri(&job, &node), body.clone()),
                spawn_post(&app, transition_uri(&job, &node), body),
            );

            let (first, second) = (first.unwrap(), second.unwrap());
            assert_eq!(first.0, StatusCode::OK, "round {round}: {:?}", first.1);
            assert_eq!(second.0, StatusCode::OK, "round {round}: {:?}", second.1);
            assert_eq!(first.1["result"], second.1["result"], "round {round}");
            assert_ne!(first.1["replayed"], second.1["replayed"], "round {round}");
            assert_eq!(branch_state(&state.pool, &job, BRANCH).await, "open");
        }
    }

    /// Docs branches, so that the outcome turns on the overlap and not on the disk.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn concurrent_branches_with_overlapping_paths_admit_at_most_one() {
        let state = shared_state().await;
        let app = app(&state);

        for round in 0..ROUNDS {
            let job = format!("job-{round}");
            seed_job(&state.pool, &job, "open", Vec::new(), &[]).await;

            let (first, second) = tokio::join!(
                spawn_post(
                    &app,
                    branches_uri(&job),
                    docs_branch_body("left", &[SHARED])
                ),
                spawn_post(
                    &app,
                    branches_uri(&job),
                    docs_branch_body("right", &[SHARED])
                ),
            );

            let mut statuses = [first.unwrap().0, second.unwrap().0];
            statuses.sort();
            assert_eq!(
                statuses,
                [StatusCode::OK, StatusCode::CONFLICT],
                "round {round}"
            );
            let manifest = loaded(&state.pool, &job).await.manifest;
            assert_eq!(manifest.branches.len(), 1, "round {round}");
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn concurrent_branches_with_separate_paths_both_survive() {
        let state = shared_state().await;
        let app = app(&state);

        for round in 0..ROUNDS {
            let job = format!("job-{round}");
            seed_job(&state.pool, &job, "open", Vec::new(), &[]).await;

            let (first, second) = tokio::join!(
                spawn_post(
                    &app,
                    branches_uri(&job),
                    docs_branch_body("left", &[SHARED])
                ),
                spawn_post(
                    &app,
                    branches_uri(&job),
                    docs_branch_body("right", &[OTHER_DOCS])
                ),
            );

            assert_eq!(first.unwrap().0, StatusCode::OK, "round {round}");
            assert_eq!(second.unwrap().0, StatusCode::OK, "round {round}");
            let manifest = loaded(&state.pool, &job).await.manifest;
            assert_eq!(manifest.branches.len(), 2, "round {round}");
        }
    }
}
