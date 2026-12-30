//! `POST /trees/{id}/branch_start`: the whole start of one branch in a single call, for the
//! `tree_branch_start` tool. Five steps, each idempotent, so that a call repeated after a crash (or
//! after a client timeout) finishes the steps the first one did not reach and makes nothing twice:
//! add the branch, open it (worktree), open a work node under the caller, bind the two, launch the
//! agent under the key `branch-<name>`.
//!
//! **Locks.** `open_branch` and `bind_branch` take `http::job_lock` themselves and the lock is not
//! reentrant, so this handler holds it only around the lookup-or-open of the node, which touches no
//! manifest, and never around a step that takes it.
//!
//! **Who reaches it.** Like every `/trees*` route it is in no `auth.rs` table: the control token and
//! an Admin API key, plus one door: `auth::tree_run_admits` admits a `Scope::Run` key on this route
//! for the tree its run's work node belongs to, and for no other tree.

use std::path::Path as FsPath;

use axum::Json;
use axum::Router;
use axum::body::Body;
use axum::extract::rejection::JsonRejection;
use axum::extract::{Extension, Path, State};
use axum::http::{Request, StatusCode};
use axum::routing::post;
use chrono::Utc;
use serde::Deserialize;
use serde_json::{Value, json};
use tower::ServiceExt;

use super::ghosts::{clear_ghosts, is_ghost_of, mark_refused, same_shape};
use super::http::{job_lock, refuse};
use super::model::JOB_TERMINAL_STATE;
use super::nested_prompt;
use super::nesting;
use super::node_run::{self, NodeRunError};
use super::open::{self, OpenError};
use super::partition::Kind;
use super::pending_start::queue_for_room;
pub(super) use super::pending_start::{
    GENERATION_KEY, current_generation, heal_pending_decision, pending_decision_id,
};
use super::pending_start::{ask_for_pending, consume_started, set_decision_id, unmerged_base};
use super::plan_shape;
use super::start_log::{self, StartShape};
use super::store::{self, StoreError, launch_recovering};
use crate::auth::Scope;
use crate::conductor::depth::{self, ChildArgs, TreeLimits};
use crate::execution::runs::CreateRunError;
use crate::state::AppState;
use crate::tree_cost::budget::{self, Permit};
use crate::work_nodes::{self, NodeError, NodeLimits, OpenArgs};

/// The layer of a branch started without one (`root.rs` makes the first branch a `code` one).
pub(super) const DEFAULT_LAYER: &str = "code";
/// A tree branch's agent acts in its own worktree, so it is a worktree run (never `shadow`, which
/// launches in plan mode).
const LAUNCH_MODE: &str = "worktree";

pub(super) type Refusal = (StatusCode, Json<Value>);

pub fn routes() -> Router<AppState> {
    Router::new().route("/trees/{id}/branch_start", post(post_branch_start))
}

#[derive(Debug, Deserialize)]
struct StartBody {
    name: Option<String>,
    goal: Option<String>,
    owned_paths: Option<Vec<String>>,
    prompt: Option<String>,
    layer: Option<String>,
    base: Option<String>,
    /// Which symbol of `base` this branch imports or calls.
    base_reason: Option<String>,
    node_id: Option<String>,
    /// `leaf` (the default) or `orchestrator`.
    kind: Option<String>,
    /// What the branch is estimated to take to build, in tokens.
    estimate_tokens: Option<i64>,
    /// Files the branch's agent should start from; stored on its node. Absent is none.
    pointers: Option<Vec<String>>,
}

/// The kind a start asks for: `leaf` when left out, else `leaf` or `orchestrator`.
fn requested_kind(kind: Option<&str>) -> Result<Kind, Refusal> {
    match kind.map(str::trim) {
        None | Some("") | Some("leaf") => Ok(Kind::Leaf),
        Some("orchestrator") => Ok(Kind::Orchestrator),
        Some(other) => Err(refuse(
            StatusCode::UNPROCESSABLE_ENTITY,
            format!("kind {other:?} must be \"leaf\" or \"orchestrator\""),
        )),
    }
}

fn required(field: &str, value: Option<String>) -> Result<String, Refusal> {
    value
        .filter(|text| !text.trim().is_empty())
        .ok_or_else(|| refuse(StatusCode::BAD_REQUEST, format!("{field} is required")))
}

/// The rule of `open.rs`'s `valid_name`, checked before the first step so that a name the open step
/// would refuse never leaves a queued branch behind.
fn valid_name(value: &str) -> bool {
    value
        .chars()
        .next()
        .is_some_and(|first| first.is_ascii_alphanumeric())
        && value
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
        && !value.contains("..")
        && !value.ends_with('.')
        && !value.ends_with(".lock")
}

fn db_refusal(error: sqlx::Error) -> Refusal {
    tracing::warn!(%error, "tree branch start storage failed");
    refuse(
        StatusCode::INTERNAL_SERVER_ERROR,
        format!("database error: {error}"),
    )
}

pub(super) fn store_refusal(error: StoreError) -> Refusal {
    let status = match &error {
        StoreError::NotFound(_) => StatusCode::NOT_FOUND,
        _ => {
            tracing::warn!(%error, "tree branch start storage failed");
            StatusCode::INTERNAL_SERVER_ERROR
        }
    };
    refuse(status, error.to_string())
}

fn node_refusal(error: NodeError) -> Refusal {
    refuse(error.status_code(), error.to_string())
}

/// Whether an admission refusal is transient: a slot, the disk or a cap (the tree's
/// `max_live_branches`, or the project-wide `max_live_leaves` and `max_live_branches_global`)
/// frees up by itself. No cap counts an orchestrator that waits on its children, so waiting
/// cannot deadlock a nested tree.
fn reasons_are_waitable(reasons: &[String]) -> bool {
    !reasons.is_empty()
}

/// A 409 from the open route that is an admission refusal (it carries `reasons`) and transient.
/// `open.rs` re-checks admission when it opens the worktree and its refusal has no `waitable`
/// flag, so a slot taken between the add and the open must still queue the start, not fail it.
fn open_refusal_is_waitable(status: StatusCode, refusal: &Value) -> bool {
    status == StatusCode::CONFLICT
        && refusal["waitable"] != json!(false)
        && refusal["reasons"].as_array().is_some_and(|reasons| {
            let reasons: Vec<String> = reasons
                .iter()
                .filter_map(|reason| reason.as_str().map(str::to_owned))
                .collect();
            reasons_are_waitable(&reasons)
        })
}

/// The statuses of `open.rs`'s own routes; an admission refusal keeps its reasons.
fn open_refusal(error: OpenError) -> Refusal {
    let status = match &error {
        OpenError::JobNotFound(_) | OpenError::BranchNotFound(_) | OpenError::NodeNotFound(_) => {
            StatusCode::NOT_FOUND
        }
        OpenError::BadName(_) => StatusCode::UNPROCESSABLE_ENTITY,
        OpenError::Git(_) | OpenError::Link(_) | OpenError::Store(_) | OpenError::Db(_) => {
            StatusCode::INTERNAL_SERVER_ERROR
        }
        _ => StatusCode::CONFLICT,
    };
    if let OpenError::NotAdmitted(reasons) = &error {
        let mut body = json!({ "error": error.to_string(), "reasons": reasons });
        body["waitable"] = json!(reasons_are_waitable(reasons));
        return (status, Json(body));
    }
    if status == StatusCode::INTERNAL_SERVER_ERROR {
        tracing::warn!(%error, "tree branch start failed");
    }
    refuse(status, error.to_string())
}

/// The statuses `http.rs` gives a failed launch.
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
            tracing::warn!(%error, "tree branch start launch failed");
            StatusCode::INTERNAL_SERVER_ERROR
        }
    };
    refuse(status, error.to_string())
}

/// Posts `body` to `uri` on `router`, in this process and with no authentication layer: the
/// handlers it reaches are the ones their own routes run, and this route is already behind the
/// token check. A success answers its JSON; any other status answers as it came, reasons included.
async fn call(
    router: Router<AppState>,
    state: &AppState,
    uri: String,
    body: Value,
) -> Result<Value, Refusal> {
    let request = Request::builder()
        .method("POST")
        .uri(uri)
        .header("Content-Type", "application/json")
        .body(Body::from(body.to_string()))
        .map_err(|error| refuse(StatusCode::INTERNAL_SERVER_ERROR, error.to_string()))?;
    let Ok(response) = router.with_state(state.clone()).oneshot(request).await;
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .map_err(|error| refuse(StatusCode::INTERNAL_SERVER_ERROR, error.to_string()))?;
    let value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    if status.is_success() {
        Ok(value)
    } else {
        Err((status, Json(value)))
    }
}

/// The node already made for branch `name` under `caller`, if any.
pub(super) async fn existing_node(
    state: &AppState,
    caller: &str,
    name: &str,
) -> Result<Option<String>, Refusal> {
    sqlx::query_scalar(
        "SELECT id FROM work_nodes WHERE parent_id = ? AND kind IN ('leaf', 'orchestrator')
         AND title = ? ORDER BY created_at, id LIMIT 1",
    )
    .bind(caller)
    .bind(name)
    .fetch_optional(&state.pool)
    .await
    .map_err(db_refusal)
}

/// The kind of the node a branch already has (bound, or made by an earlier call), if any: a replay
/// keeps it, whatever the guards would say now.
async fn known_kind(
    state: &AppState,
    bound: Option<&str>,
    caller: &str,
    name: &str,
) -> Result<Option<Kind>, Refusal> {
    let node = match bound {
        Some(bound) => Some(bound.to_owned()),
        None => existing_node(state, caller, name).await?,
    };
    let Some(node) = node else {
        return Ok(None);
    };
    let kind: Option<String> = sqlx::query_scalar("SELECT kind FROM work_nodes WHERE id = ?")
        .bind(node)
        .fetch_optional(&state.pool)
        .await
        .map_err(db_refusal)?;
    Ok(kind.map(|kind| {
        if kind == "orchestrator" {
            Kind::Orchestrator
        } else {
            Kind::Leaf
        }
    }))
}

/// 409 when the tree's budget does not permit one more node.
async fn check_tree_budget(state: &AppState, root_id: &str) -> Result<(), Refusal> {
    match budget::permits_next_node(&state.pool, root_id).await {
        Permit::Yes => Ok(()),
        Permit::No { reason } => Err(refuse(StatusCode::CONFLICT, reason)),
        Permit::Retry { reason } => Err(refuse(StatusCode::SERVICE_UNAVAILABLE, reason)),
    }
}

/// Writes the tree's soft-threshold feed line when it is newly crossed; a failure is logged, never
/// the request's.
async fn report_soft(state: &AppState, root_id: &str) {
    if let Err(error) = budget::report_soft_threshold(&state.pool, root_id, Utc::now()).await {
        tracing::warn!(%error, root_id, "could not report the tree's soft budget threshold");
    }
}

/// The node already made for branch `name` under `caller`, else a new one of `kind`. The job lock
/// makes the lookup and the insert one step; nothing in `work_nodes::open` takes that lock. A new
/// node is opened only while the tree's budget permits one; finding one costs nothing.
#[allow(clippy::too_many_arguments)]
async fn find_or_open_node(
    state: &AppState,
    job_id: &str,
    root_id: &str,
    project_root: &str,
    caller: &str,
    name: &str,
    goal: &str,
    paths: &[String],
    pointers: &[String],
    kind: Kind,
    parent_waits_for_it: bool,
) -> Result<(String, bool, Vec<crate::context_fit::learn::Suggestion>), Refusal> {
    let lock = job_lock(job_id);
    let _guard = lock.lock().await;
    if let Some(found) = existing_node(state, caller, name).await? {
        return Ok((found, true, Vec::new()));
    }
    check_tree_budget(state, root_id).await?;
    let limits = NodeLimits::load(Some(FsPath::new(project_root)));
    // The tree's own root closes as `done` when its dispatch report arrives, while a start it made
    // may still wait for its base: the driver's replay (and the owner's start) must still reach it.
    let links = work_nodes::OpenLinks {
        parent_may_be_done: caller == root_id,
        // A parent branch parked waiting for this very child has closed its node `blocked`.
        parent_may_be_blocked: parent_waits_for_it,
        ..work_nodes::OpenLinks::default()
    };
    // Same rule as `POST /nodes`: the learned changes apply only when the pointer pair is live,
    // and never touch `owned_paths`.
    let learned =
        crate::context_fit::learn::with_learned(&state.pool, paths, pointers.to_vec()).await;
    let opened = work_nodes::open_linked(
        &state.pool,
        None,
        &limits,
        &OpenArgs {
            parent_id: Some(caller.to_owned()),
            kind: kind.as_str().to_owned(),
            title: name.to_owned(),
            goal: goal.to_owned(),
            owned_paths: paths.to_vec(),
            pointers: learned.pointers,
            ..OpenArgs::default()
        },
        links,
    )
    .await
    .map_err(node_refusal)?;
    report_soft(state, root_id).await;
    Ok((opened.id, false, learned.suggestions))
}

/// Whether the launch `(node, key)` already holds a run id.
async fn launch_recorded(state: &AppState, node: &str, key: &str) -> Result<bool, Refusal> {
    let stored: Option<Option<String>> = sqlx::query_scalar(
        "SELECT result FROM tree_transitions WHERE node_id = ? AND transition = ? AND key = ?",
    )
    .bind(node)
    .bind(node_run::LAUNCH)
    .bind(key)
    .fetch_optional(&state.pool)
    .await
    .map_err(db_refusal)?;
    Ok(stored.flatten().is_some_and(|result| !result.is_empty()))
}

/// The body of a start the disk refused, as stored under `manifest.extra["pending_starts"]`.
pub(super) struct PendingStart<'a> {
    caller: &'a str,
    goal: &'a str,
    prompt: &'a str,
    paths: &'a [String],
    pointers: &'a [String],
    layer: &'a str,
    base: Option<&'a str>,
    base_reason: Option<&'a str>,
    /// Set when the start waits for this base branch to merge rather than for the disk.
    waits_for_base: Option<&'a str>,
    /// Set when admission refused the start for a slot or the disk (a waitable refusal): it queues
    /// behind the earlier ones and asks the owner nothing.
    congestion: bool,
    /// The kind asked for (not the one decided): the replay decides again.
    kind: Kind,
    estimate: Option<i64>,
    parent: Option<&'a str>,
}

/// Stores a start that has to wait under `manifest.extra["pending_starts"][name]`. A start that
/// waits for its base or for congestion (a slot or the disk) asks nobody; any other asks the owner
/// once, without parking the caller. Idempotent by name: a name already pending is left as it is
/// and asks nothing. A failure is logged, never the request's. The one refusal: a start with no
/// branch whose paths another one began waiting on since `post_branch` let it through, asked again
/// here because that check ran under an earlier hold of the job lock.
pub(super) async fn remember_pending_start(
    state: &AppState,
    job_id: &str,
    name: &str,
    pending: &PendingStart<'_>,
) -> Result<(), Refusal> {
    let lock = job_lock(job_id);
    let _guard = lock.lock().await;
    let mut job = match store::load(&state.pool, job_id).await {
        Ok(Some(job)) => job,
        Ok(None) => return Ok(()),
        Err(error) => {
            tracing::warn!(%error, job = job_id, "could not read the job to record a pending start");
            return Ok(());
        }
    };
    if job
        .manifest
        .extra
        .get("pending_starts")
        .and_then(|held| held.get(name))
        .is_some()
    {
        return Ok(());
    }
    if !job.manifest.branches.contains_key(name)
        && let Some(error) =
            super::slots::pending_overlap(&job.manifest, name, pending.paths, pending.base)
    {
        return Err(refuse(StatusCode::CONFLICT, error));
    }
    // The record goes first, without a decision id: a crash after it leaves a record that the next
    // driver pass heals (`heal_pending_decision`), never a decision no record knows about. It
    // carries the generation, so a replay after a crash computes the same decision id.
    let generation = current_generation(&job.manifest.extra);
    // The queue position: the time and a manifest counter that breaks a tie within one second.
    let queue_seq = super::pending_start::take_queue_seq(&mut job.manifest.extra);
    let record = json!({
        "generation": generation,
        "queued_at": Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, false),
        "queue_seq": queue_seq,
        "congestion": pending.congestion,
        "caller": pending.caller,
        "goal": pending.goal,
        "prompt": pending.prompt,
        "paths": pending.paths,
        "pointers": pending.pointers,
        "layer": pending.layer,
        "base": pending.base,
        "base_reason": pending.base_reason,
        "waits_for_base": pending.waits_for_base,
        "kind": pending.kind.as_str(),
        "estimate_tokens": pending.estimate,
        "parent": pending.parent,
    });
    let slot = job
        .manifest
        .extra
        .entry("pending_starts".to_owned())
        .or_insert_with(|| json!({}));
    if !slot.is_object() {
        *slot = json!({});
    }
    if let Some(map) = slot.as_object_mut() {
        map.insert(name.to_owned(), record);
    }
    job.updated_at = Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, false);
    if let Err(error) = store::update(&state.pool, &job).await {
        tracing::warn!(%error, job = job_id, branch = name, "could not record a pending start");
        return Ok(());
    }
    if let Some(project_id) = job.project_id.as_deref() {
        crate::execution::capacity_reserve::note_demand(project_id);
    }
    // A start that waits for its base, or for a slot or the disk, asks nobody: the driver replays it
    // when the base merges or the room appears.
    if pending.waits_for_base.is_some() || pending.congestion {
        return Ok(());
    }
    // Then the ask, then the id into the record. Both failures are healed by the next pass.
    let asked = match ask_for_pending(
        &state.pool,
        job_id,
        name,
        generation,
        pending.caller,
        pending.layer,
    )
    .await
    {
        Ok(id) => id,
        Err(error) => {
            tracing::warn!(%error, job = job_id, branch = name, "could not ask about a pending start");
            return Ok(());
        }
    };
    if set_decision_id(&mut job, name, &asked)
        && let Err(error) = store::update(&state.pool, &job).await
    {
        tracing::warn!(%error, job = job_id, branch = name, "could not store a pending start's decision id");
    }
    Ok(())
}

/// Writes `base_reason` on the branch the start added. The first reason given stays. A failure is
/// logged, never the request's: the reason only informs.
async fn keep_base_reason(state: &AppState, job_id: &str, name: &str, base_reason: Option<&str>) {
    let Some(why) = base_reason else {
        return;
    };
    let lock = job_lock(job_id);
    let _guard = lock.lock().await;
    let mut job = match store::load(&state.pool, job_id).await {
        Ok(Some(job)) => job,
        Ok(None) => return,
        Err(error) => {
            tracing::warn!(%error, job = job_id, "could not read the job to record a base reason");
            return;
        }
    };
    let Some(branch) = job.manifest.branches.get_mut(name) else {
        return;
    };
    if branch.base_reason.is_some() {
        return;
    }
    branch.base_reason = Some(why.to_owned());
    job.updated_at = Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, false);
    if let Err(error) = store::update(&state.pool, &job).await {
        tracing::warn!(%error, job = job_id, branch = name, "could not record a base reason");
    }
}

/// [`start_pending_status`] with the refusal folded into one string, for tests that only need to
/// know whether a replay passed.
#[cfg(test)]
pub(super) async fn start_pending(
    state: &AppState,
    job_id: &str,
    name: &str,
    record: &Value,
) -> Result<Value, String> {
    start_pending_status(state, job_id, name, record)
        .await
        .map_err(|(status, Json(refusal))| format!("{status}: {}", refusal["error"]))
}

/// Replays the stored start of a pending branch through `/branch_start`, with the body it was
/// refused with: every step is idempotent and the launch key is `branch-<name>`, so a replay after
/// a crash makes nothing twice. The caller must not hold the job's lock. A refusal answers as it
/// came, so that the driver can tell one that will never pass (a bad request) or that names the
/// commits that do not merge from one that may pass later.
pub(super) async fn start_pending_status(
    state: &AppState,
    job_id: &str,
    name: &str,
    record: &Value,
) -> Result<Value, Refusal> {
    let body = json!({
        "name": name,
        "goal": record["goal"],
        "prompt": record["prompt"],
        "owned_paths": record["paths"],
        // Records written before pointers carry none.
        "pointers": record["pointers"],
        "layer": record["layer"],
        "base": record["base"],
        "base_reason": record["base_reason"],
        "node_id": record["caller"],
        // Records written before nesting carry neither: a leaf with no estimate. The parent is
        // worked out again from the caller.
        "kind": record["kind"],
        "estimate_tokens": record["estimate_tokens"],
    });
    call(
        routes().layer(Extension(DriverReplay)),
        state,
        format!("/trees/{job_id}/branch_start"),
        body,
    )
    .await
}

/// Marks a request as the driver's replay of a pending record, which consumes that record itself.
#[derive(Clone, Copy)]
struct DriverReplay;

/// `POST /trees/{id}/branch_start`. Checked first: the names, then the job, the caller (404 when it
/// is not a node of this tree) and a finished job (409). Then the five steps; a refusal at any of
/// them answers as that step does and leaves the earlier ones in place for the replay. `replayed` is
/// true only when every step found its work already done. A branch started here leaves no pending
/// start behind.
async fn post_branch_start(
    State(state): State<AppState>,
    Path(id): Path<String>,
    scope: Option<Extension<Scope>>,
    replay: Option<Extension<DriverReplay>>,
    body: Result<Json<StartBody>, JsonRejection>,
) -> Result<Json<Value>, Refusal> {
    let body = body
        .map(|Json(body)| body)
        .map_err(|rejection| refuse(StatusCode::BAD_REQUEST, rejection.body_text()));
    let asked = body.as_ref().ok().and_then(|body| body.name.clone());
    let outcome = match body {
        // Ticket #780: past step 5's claim the launch key is reserved with no run until the run
        // exists. A client that gives up mid-launch must not drop this future there and leave the
        // key orphaned (409 `Unresolved` to every replay until it is stale), so the work runs to
        // its end on its own task whatever the connection does.
        Ok(body) => {
            let (work_state, work_id) = (state.clone(), id.clone());
            let scope = scope.map(|Extension(scope)| scope);
            let direct_name = body.name.clone().filter(|_| replay.is_none());
            let (name, speak) = (body.name.clone(), replay.is_none());
            crate::door::uncancellable(async move {
                let mut outcome = start_branch(&work_state, &work_id, scope, body).await;
                if let (Ok(Json(answer)), Some(name)) = (&outcome, direct_name)
                    && answer["queued"] != json!(true)
                    && let Err(error) = consume_started(&work_state.pool, &work_id, &name).await
                {
                    tracing::warn!(job = %work_id, branch = %name, %error, "could not consume the pending record of a started branch");
                }
                if let (Ok(Json(answer)), Some(name)) = (&mut outcome, name) {
                    plan_shape::advise_start(&work_state, &work_id, &name, speak, answer).await;
                }
                outcome
            })
            .await
            .unwrap_or_else(|status| Err(refuse(status, "the branch start task failed")))
        }
        Err(refusal) => Err(refusal),
    };
    if let Err((status, Json(refusal))) = &outcome {
        let reason = refusal["error"].as_str().unwrap_or("no reason given");
        start_log::record_refusal(&state, &id, asked.as_deref(), status.as_u16(), reason).await;
    }
    outcome
}

/// 403 when the request carries a run key bound to nodes that do not include `caller`: a node opens
/// only its own children. No key (the control token, an Admin key, the driver's replay) opens any
/// node of the tree. A run bound to a leaf is refused too: a leaf that
/// outgrows its budget finishes the best leaf it can and says so, it does not open branches.
async fn check_own_node(
    state: &AppState,
    scope: Option<&Scope>,
    caller: &work_nodes::Node,
) -> Result<(), Refusal> {
    let Some(Scope::Run(run_id)) = scope else {
        return Ok(());
    };
    let bound = nesting::run_bound_nodes(&state.pool, *run_id)
        .await
        .map_err(db_refusal)?;
    if !bound.contains(&caller.id) {
        return Err(refuse(
            StatusCode::FORBIDDEN,
            format!(
                "a node opens only its own children: node_id {} is not the node this run is bound to",
                caller.id
            ),
        ));
    }
    let role = crate::role_policy::role_of_node(&caller.kind, &caller.owned_paths);
    if !crate::role_policy::policy(role).open_children {
        return Err(refuse(
            StatusCode::FORBIDDEN,
            "a leaf does not open branches; report that the work exceeds the leaf budget",
        ));
    }
    Ok(())
}

/// The steps of `post_branch_start`, apart from recording its refusals.
async fn start_branch(
    state: &AppState,
    id: &str,
    scope: Option<Scope>,
    body: StartBody,
) -> Result<Json<Value>, Refusal> {
    let state = state.clone();
    let id = id.to_owned();
    let name = required("name", body.name)?;
    let goal = required("goal", body.goal)?;
    let prompt = required("prompt", body.prompt)?;
    let caller = required("node_id", body.node_id)?;
    let paths = body
        .owned_paths
        .ok_or_else(|| refuse(StatusCode::BAD_REQUEST, "owned_paths is required"))?;
    let pointers = body.pointers.unwrap_or_default();
    let layer = body
        .layer
        .filter(|layer| !layer.trim().is_empty())
        .unwrap_or_else(|| DEFAULT_LAYER.to_owned());
    let base = body.base.filter(|base| !base.trim().is_empty());
    let base_reason = body.base_reason.filter(|why| !why.trim().is_empty());
    let kind_omitted = body
        .kind
        .as_deref()
        .is_none_or(|kind| kind.trim().is_empty());
    let requested = requested_kind(body.kind.as_deref())?;
    let estimate = body.estimate_tokens;
    if estimate.is_some_and(|estimate| estimate <= 0) {
        return Err(refuse(
            StatusCode::UNPROCESSABLE_ENTITY,
            "estimate_tokens must be a positive number of tokens",
        ));
    }
    for (what, value) in [("tree id", &id), ("branch name", &name)] {
        if !valid_name(value) {
            return Err(refuse(
                StatusCode::UNPROCESSABLE_ENTITY,
                format!("{what} {value:?} must be letters, digits, '.', '_' or '-'"),
            ));
        }
    }

    let job = store::load(&state.pool, &id)
        .await
        .map_err(store_refusal)?
        .ok_or_else(|| refuse(StatusCode::NOT_FOUND, format!("tree job {id} not found")))?;
    let not_in_tree = || {
        refuse(
            StatusCode::NOT_FOUND,
            format!("node {caller} is not a node of tree job {id}"),
        )
    };
    let caller_node = match work_nodes::get(&state.pool, &caller).await {
        Ok(node) => node,
        Err(NodeError::NotFound) => return Err(not_in_tree()),
        Err(error) => return Err(node_refusal(error)),
    };
    if caller_node.root_id != job.root_node_id {
        return Err(not_in_tree());
    }
    check_own_node(&state, scope.as_ref(), &caller_node).await?;
    if job.state == JOB_TERMINAL_STATE {
        return Err(refuse(
            StatusCode::CONFLICT,
            format!("tree job {id} is finished and takes no new branch"),
        ));
    }
    // A docs branch has no worktree and its write guard is the classifier hook, so a root without
    // that hook takes no docs branch: nothing else would enforce the guard.
    let docs = layer == "docs"
        || job
            .manifest
            .branches
            .get(&name)
            .is_some_and(|branch| branch.layer == "docs");
    if docs
        && !crate::governance::autopilot::classifier_hook_is_wired(FsPath::new(
            &job.manifest.project_root,
        ))
    {
        return Err(refuse(
            StatusCode::CONFLICT,
            format!(
                "branch {name} is a docs branch: it runs in the main checkout and its guard is the \
                 classifier hook, and the classifier hook is not wired in {}",
                job.manifest.project_root
            ),
        ));
    }

    // The kind and the parent, decided before anything is stored. A branch that already has a node
    // keeps its kind and parent (a replay), whatever the guards would say now.
    let limits = NodeLimits::load(Some(FsPath::new(&job.manifest.project_root)));
    let child_depth = caller_node.depth + 1;
    if let Some(max) = limits.max_depth
        && child_depth > max
    {
        return Err(refuse(
            StatusCode::CONFLICT,
            format!("depth {child_depth} exceeds the limit of {max}"),
        ));
    }
    // A shell branch that calls a route an unmerged branch adds starts on that branch.
    let start = super::route_order::Start {
        name: &name,
        layer: &layer,
        goal: &goal,
        prompt: &prompt,
        paths: &paths,
    };
    let base = super::route_order::base_for(&state.pool, &id, &start, base).await?;
    let nested = caller != job.root_node_id && !docs;
    let fresh_parent = if nested {
        nesting::parent_branch_of(&job.manifest, &caller)
    } else {
        None
    };
    // A branch an earlier refused start of this caller left behind, asked for now with another
    // shape, is replaced (`clear_ghosts`, before step 1): this start decides as a new one.
    let existing = job.manifest.branches.get(&name).filter(|branch| {
        !is_ghost_of(&job, branch, &caller)
            || same_shape(
                branch,
                &paths,
                &layer,
                base.as_deref(),
                fresh_parent.as_deref(),
            )
    });
    let parent = match existing {
        Some(existing) => existing.parent.clone(),
        None => fresh_parent.clone(),
    };
    // A branch with no node yet needs a new one at step 3. Whatever would refuse that node for its
    // owned paths (an absolute path, a `..`, a path outside the caller's) refuses now, before step
    // 1 adds the branch or step 2 opens its worktree: a refused start leaves nothing behind.
    let needs_node = existing
        .and_then(|branch| branch.node_id.as_deref())
        .is_none()
        && existing_node(&state, &caller, &name).await?.is_none();
    if needs_node {
        work_nodes::check_containment(&caller_node, &paths).map_err(node_refusal)?;
    }
    let known = known_kind(
        &state,
        existing.and_then(|branch| branch.node_id.as_deref()),
        &caller,
        &name,
    )
    .await?;
    let decision = match known {
        Some(kind) => nesting::Decision {
            kind,
            degraded: None,
        },
        None => {
            let refusal = if nested {
                let chain = nesting::ancestor_chain(&state.pool, caller_node)
                    .await
                    .map_err(node_refusal)?;
                let total = nesting::tree_node_count(&state.pool, &job.root_node_id)
                    .await
                    .map_err(db_refusal)?;
                let args = ChildArgs {
                    owned_paths: paths.clone(),
                    goal: goal.clone(),
                };
                depth::check_child(&chain, &args, total, &TreeLimits::default()).err()
            } else {
                None
            };
            if requested == Kind::Leaf
                && let Some(refusal) = &refusal
            {
                return Err(refuse(StatusCode::CONFLICT, nesting::refusal_text(refusal)));
            }
            if docs && requested == Kind::Orchestrator {
                nesting::Decision {
                    kind: Kind::Leaf,
                    degraded: Some(
                        "a docs branch is never an orchestrator: opened as a leaf".to_owned(),
                    ),
                }
            } else {
                nesting::decide_kind(
                    requested,
                    estimate,
                    limits.leaf_budget,
                    child_depth,
                    limits.max_depth,
                    refusal,
                )
            }
        }
    };
    let kind = decision.kind;
    let shape = StartShape {
        name: &name,
        kind,
        depth: child_depth,
        estimate,
        leaf_budget: limits.leaf_budget,
        degraded: decision.degraded.as_deref(),
        kind_omitted,
    };
    let shape_json = json!({
        "kind": kind.as_str(), "depth": child_depth, "parent": parent,
        "degraded": decision.degraded,
    });

    // A branch with no node yet will need a new one at step 3. Refuse now when the budget does not
    // permit it, so that a refused call has not added a branch or opened a worktree the driver could
    // pick up. Step 3 checks again under the job lock.
    if needs_node {
        check_tree_budget(&state, &job.root_node_id).await?;
    }
    clear_ghosts(
        &state,
        &id,
        &caller,
        &name,
        &paths,
        &layer,
        base.as_deref(),
        parent.as_deref(),
    )
    .await?;

    // A base that is itself a pending start has no branch to build on: the whole start is stored
    // and the branch is added only after that base merged. Adding it earlier would make the base's
    // own replay overlap it, and a congestion record would hold the queue ahead of the base.
    if let Some(base) = base.as_deref()
        && super::pending_start::starts_behind_pending_base(&state.pool, &id, &name, base).await?
    {
        let pending = PendingStart {
            caller: &caller,
            goal: &goal,
            prompt: &prompt,
            paths: &paths,
            pointers: &pointers,
            layer: &layer,
            base: Some(base),
            base_reason: base_reason.as_deref(),
            waits_for_base: Some(base),
            congestion: false,
            kind: requested,
            estimate,
            parent: parent.as_deref(),
        };
        remember_pending_start(&state, &id, &name, &pending).await?;
        return Ok(Json(with_shape(
            json!({"branch": name, "queued": true, "waiting_for": base, "replayed": false}),
            &shape_json,
        )));
    }

    // 1. The branch, through the route that adds one: its replay, overlap and admission checks
    // are the ones a direct call gets, and nothing is stored when it refuses.
    // A start already accepted as queued (its record is stored) keeps its right to the parent it was
    // accepted under, even if that parent has parked waiting for it since.
    let accepted_queued = job
        .manifest
        .extra
        .get("pending_starts")
        .and_then(|held| held.get(&name))
        .is_some_and(|record| record["caller"].as_str() == Some(caller.as_str()));
    let added = match call(
        super::http::routes(),
        &state,
        format!("/trees/{id}/branches"),
        json!({
            "name": name, "paths": paths, "layer": layer, "base": base, "parent": parent,
            "caller": caller, "queued": accepted_queued,
        }),
    )
    .await
    {
        Ok(added) => added,
        Err((status, Json(refusal))) => {
            // Only an admission refusal carries `reasons`. A branch whose base has not merged could
            // not open yet anyway, so no cap refuses it, waitable or not: it waits for its base, as
            // one that was added does below, and the replay asks for room then.
            if status == StatusCode::CONFLICT
                && refusal["reasons"].is_array()
                && layer != "docs"
                && let Some(base) = base.as_deref()
                && job
                    .manifest
                    .branches
                    .get(base)
                    .is_some_and(|base| !matches!(base.state.as_str(), "merged" | "dropped"))
            {
                let pending = PendingStart {
                    caller: &caller,
                    goal: &goal,
                    prompt: &prompt,
                    paths: &paths,
                    pointers: &pointers,
                    layer: &layer,
                    base: Some(base),
                    base_reason: base_reason.as_deref(),
                    waits_for_base: Some(base),
                    congestion: false,
                    kind: requested,
                    estimate,
                    parent: parent.as_deref(),
                };
                remember_pending_start(&state, &id, &name, &pending).await?;
                return Ok(Json(with_shape(
                    json!({
                        "branch": name,
                        "queued": true,
                        "waiting_for": base,
                        "replayed": false,
                    }),
                    &shape_json,
                )));
            }
            // Admission refused it for a slot or the disk, which clear by themselves: the start is
            // queued (FIFO) and the driver replays it when there is room. It is a wait, not a
            // refusal: it answers 200 and is not recorded as a start refusal.
            if status == StatusCode::CONFLICT
                && refusal["waitable"] == json!(true)
                && layer != "docs"
            {
                let pending = PendingStart {
                    caller: &caller,
                    goal: &goal,
                    prompt: &prompt,
                    paths: &paths,
                    pointers: &pointers,
                    layer: &layer,
                    base: base.as_deref(),
                    base_reason: base_reason.as_deref(),
                    waits_for_base: None,
                    congestion: true,
                    kind: requested,
                    estimate,
                    parent: parent.as_deref(),
                };
                return queue_for_room(
                    &state,
                    &id,
                    &name,
                    &pending,
                    &refusal["error"],
                    &shape_json,
                )
                .await;
            }
            return Err((status, Json(refusal)));
        }
    };
    let mut replayed = added["replayed"].as_bool().unwrap_or(false);
    keep_base_reason(&state, &id, &name, base_reason.as_deref()).await;
    // The shape of the start goes on the branch before its node exists, so that a crash between
    // the two leaves it and the replay does not write it twice.
    start_log::record_start(&state, &id, &shape).await;
    super::route_order::record_named(&state.pool, &id, &name, &goal, &prompt).await;

    // 2. The worktree. A branch past `queued` was opened by an earlier call.
    let job = store::load(&state.pool, &id)
        .await
        .map_err(store_refusal)?
        .ok_or_else(|| refuse(StatusCode::NOT_FOUND, format!("tree job {id} not found")))?;
    let branch = job
        .manifest
        .branches
        .get(&name)
        .cloned()
        .ok_or_else(|| refuse(StatusCode::NOT_FOUND, format!("branch {name} not found")))?;
    // A base that has not merged keeps the branch from opening, and the root that asked cannot wait
    // for it. The start is remembered whole and the driver replays it once the base merges; an
    // error here would leave a queued branch nobody ever opens, blocking the landing for ever.
    if branch.state == "queued"
        && let Some(base) = unmerged_base(&job.manifest, &branch)
    {
        let pending = PendingStart {
            caller: &caller,
            goal: &goal,
            prompt: &prompt,
            paths: &paths,
            pointers: &pointers,
            layer: &layer,
            base: Some(base),
            base_reason: base_reason.as_deref(),
            waits_for_base: Some(base),
            congestion: false,
            kind: requested,
            estimate,
            parent: parent.as_deref(),
        };
        remember_pending_start(&state, &id, &name, &pending).await?;
        return Ok(Json(with_shape(
            json!({
                "branch": name,
                "queued": true,
                "waiting_for": base,
                "replayed": false,
            }),
            &shape_json,
        )));
    }
    // A start with no room to run now is queued as asked: the replay adds the preamble again.
    let asked_prompt = prompt.clone();
    let for_room = PendingStart {
        caller: &caller,
        goal: &goal,
        prompt: &asked_prompt,
        paths: &paths,
        pointers: &pointers,
        layer: &layer,
        base: base.as_deref(),
        base_reason: base_reason.as_deref(),
        waits_for_base: None,
        congestion: true,
        kind: requested,
        estimate,
        parent: parent.as_deref(),
    };
    let worktree = if branch.state == "queued" {
        let opened = match call(
            open::routes(),
            &state,
            format!("/trees/{id}/branches/{name}/open"),
            json!({}),
        )
        .await
        {
            Ok(opened) => opened,
            // The slot went between the add and the open: the same wait as a refusal at the add.
            // The branch stays `queued` and the replay finds it again.
            Err((status, Json(refusal)))
                if layer != "docs" && open_refusal_is_waitable(status, &refusal) =>
            {
                return queue_for_room(
                    &state,
                    &id,
                    &name,
                    &for_room,
                    &refusal["error"],
                    &shape_json,
                )
                .await;
            }
            Err(refusal) => return Err(refusal),
        };
        replayed &= opened["replayed"].as_bool().unwrap_or(false);
        opened["worktree"].as_str().map(str::to_owned)
    } else {
        branch.worktree.clone()
    };
    // A docs branch has no worktree of its own: its agent works in the project root.
    let worktree = worktree.unwrap_or_else(|| job.manifest.project_root.clone());

    // 3. The node: the one the branch is bound to, else the one an earlier call made, else a new one.
    let mut suggestions = Vec::new();
    let node_id = match &branch.node_id {
        Some(bound) => bound.clone(),
        None => {
            let opened = find_or_open_node(
                &state,
                &id,
                &job.root_node_id,
                &job.manifest.project_root,
                &caller,
                &name,
                &goal,
                &paths,
                &pointers,
                kind,
                // The route already pointed a replacement's park record at it, so the manifest
                // alone decides here.
                parent.as_deref().is_some_and(|parent| {
                    super::engine::parent_takes_child(&job.manifest, parent, &name, true)
                }),
            )
            .await;
            if opened.is_err() {
                mark_refused(&state, &id, &name).await;
            }
            let (node_id, found, learned) = opened?;
            replayed &= found;
            suggestions = learned;
            node_id
        }
    };

    // 4. The binding. It takes the job lock itself.
    let bound = open::bind_branch(&state.pool, &id, &name, &node_id).await;
    if bound.is_err() {
        mark_refused(&state, &id, &name).await;
    }
    let bound = bound.map_err(open_refusal)?;
    replayed &= bound.replayed;

    // 5. The agent, once per branch name.
    let key = format!("branch-{name}");
    replayed &= launch_recorded(&state, &node_id, &key).await?;
    // An orchestrator's agent is told what it is on top of its task; the daemon enforces the same
    // rules whatever it does with them.
    let prompt = if kind == Kind::Orchestrator {
        let preamble = nested_prompt::orchestrator_preamble(
            child_depth,
            limits.max_depth,
            limits.leaf_budget,
            nested_prompt::DEFAULT_ORCHESTRATOR_BUDGET,
            &node_id,
            &id,
        );
        super::prompt_builder::build_node_prompt(super::prompt_builder::PromptCtx::new(
            super::prompt_builder::Role::Orchestrator,
            super::prompt_builder::LaunchKind::Initial,
            super::prompt_builder::Body::Nested {
                preamble: &preamble,
                prompt: &prompt,
            },
        ))
        .text
    } else {
        prompt
    };
    // The agent has no `node.md`: the pointers stored on its node reach it in the prompt.
    let pointers = work_nodes::get(&state.pool, &node_id)
        .await
        .map_err(node_refusal)?
        .pointers;
    let prompt = crate::context_fit::learn::with_pointer_list(&prompt, &pointers);
    let launched = launch_recovering(
        &state,
        &node_id,
        &key,
        prompt,
        job.project_id.clone(),
        Some(worktree.clone()),
        LAUNCH_MODE,
    )
    .await;
    // What the caller (the planner) is told about the node's pointers, started or queued.
    let learned = json!({"pointers": pointers, "pointer_suggestions": suggestions});
    let run_id = match launched {
        Ok(run_id) => run_id,
        // No room to run it right now. The branch and its node stay, and the start is queued like
        // a refusal at the open: the replay finds both and only has the launch left to do.
        Err(
            error @ NodeRunError::Create(
                CreateRunError::Busy
                | CreateRunError::NoRoomOnDisk(_)
                | CreateRunError::AccountLimit(_)
                | CreateRunError::Paused,
            ),
        ) if layer != "docs" => {
            let account = matches!(
                error,
                NodeRunError::Create(CreateRunError::AccountLimit(_) | CreateRunError::Paused)
            );
            let reason = Value::String(error.to_string());
            let mut queued =
                queue_for_room(&state, &id, &name, &for_room, &reason, &shape_json).await?;
            // An account's limit or a project pause frees no room by waiting in line: `pending_start` reads this so the
            // record does not hold back the ones behind it.
            if account {
                queued.0["capacity"] = json!(false);
            }
            queued.0 = with_shape(queued.0, &learned);
            return Ok(queued);
        }
        Err(error) => return Err(run_refusal(error)),
    };
    if !replayed {
        super::journal_facts::branch_started(&state.pool, &id, &name, &node_id, &goal).await;
    }

    let started = with_shape(
        json!({
            "branch": name,
            "node_id": node_id,
            "run_id": run_id,
            "worktree": worktree,
            "replayed": replayed,
        }),
        &shape_json,
    );
    Ok(Json(with_shape(started, &learned)))
}

/// `response` with the `kind`, `depth`, `parent` and `degraded` of the start added.
pub(super) fn with_shape(mut response: Value, shape: &Value) -> Value {
    if let (Some(response), Some(shape)) = (response.as_object_mut(), shape.as_object()) {
        for (key, value) in shape {
            response.insert(key.clone(), value.clone());
        }
    }
    response
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::super::ghosts::START_CALLER_KEY;

    use axum::{
        Router,
        body::Body,
        http::{Request, StatusCode},
    };
    use serde_json::{Value, json};
    use tower::ServiceExt;

    use super::*;

    #[test]
    fn an_open_refusal_for_a_slot_or_a_cap_is_waitable() {
        let slot = json!({"reasons": ["no free slot: all 12 admission units are held"]});
        assert!(open_refusal_is_waitable(StatusCode::CONFLICT, &slot));
        // Every cap frees a place when a leaf ends.
        for reason in [
            "max_live_branches: 4 branches are live, the limit is 4",
            "max_live_branches_global: 4 leaves are live in the project, the limit is 4",
            "max_live_leaves: 4 leaves are live across the project's trees, the limit is 4",
        ] {
            let full = json!({ "reasons": [reason] });
            assert!(
                open_refusal_is_waitable(StatusCode::CONFLICT, &full),
                "{reason}"
            );
        }
        // Not an admission refusal (no reasons), or not a conflict: never queued.
        assert!(!open_refusal_is_waitable(
            StatusCode::CONFLICT,
            &json!({"error": "x"})
        ));
        assert!(!open_refusal_is_waitable(StatusCode::NOT_FOUND, &slot));
        assert!(!open_refusal_is_waitable(
            StatusCode::CONFLICT,
            &json!({"reasons": []})
        ));
    }
    use crate::execution::git_exec::testkit::{initialize_repo, space_free_tempdir};

    const TREE: &str = "branch-start-tree";

    async fn state() -> AppState {
        let (state, runner) = crate::execution::runs::testkit::test_state_with_runner(
            Some(Duration::from_secs(5)),
            Duration::from_secs(600),
        )
        .await;
        runner.canned.lock().unwrap().as_mut().unwrap().session_id = None;
        state
    }

    fn app(state: &AppState) -> Router {
        super::super::http::routes().with_state(state.clone())
    }

    async fn post(app: &Router, uri: &str, body: Value) -> (StatusCode, Value) {
        let request = Request::builder()
            .method("POST")
            .uri(uri)
            .header("Authorization", "Bearer test-token")
            .header("Content-Type", "application/json")
            .body(Body::from(body.to_string()))
            .unwrap();
        let response = app.clone().oneshot(request).await.unwrap();
        let status = response.status();
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        (status, serde_json::from_slice(&body).unwrap_or(Value::Null))
    }

    /// A temp git repository with one commit and a zero disk floor. A code branch is still charged
    /// its seed cost; what admits it whatever the disk holds is the test build's fixed free disk
    /// (`open::free_disk_gb`). The layout `http.rs`'s `Repo` has.
    struct Repo {
        _container: tempfile::TempDir,
        path: std::path::PathBuf,
    }

    impl Repo {
        fn new() -> Repo {
            let container = space_free_tempdir("branch-start-");
            let path = container.path().join("repo");
            initialize_repo(&path);
            let dir = path.join(".nucleos/workflow");
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join("speed.yaml"), "tree:\n  floor_gb: 0\n").unwrap();
            // A docs branch runs in this root with no worktree, and its write guard is the
            // classifier hook, so a launch needs the root wired (the rule under test below).
            crate::governance::autopilot::wire_classifier_hook(&path).unwrap();
            Repo {
                _container: container,
                path,
            }
        }
    }

    /// A tree job over a real repository, and the id of its root node, the caller of the tool.
    async fn tree() -> (AppState, Router, String, Repo) {
        tree_over(state().await).await
    }

    async fn tree_over(state: AppState) -> (AppState, Router, String, Repo) {
        let app = app(&state);
        let repo = Repo::new();
        let (_, created) = post(
            &app,
            "/trees",
            json!({
                "id": TREE,
                "goal": "Ship it",
                "title": "Ship it",
                "purpose": "Gets the feature shipped so people can use it.",
                "feature_branch": "feat/branch-start",
                "project_root": repo.path.to_string_lossy().replace('\\', "/"),
                "project_id": "project-0",
            }),
        )
        .await;
        let caller = created["root_node_id"]
            .as_str()
            .expect("the tree route creates its root node")
            .to_owned();
        (state, app, caller, repo)
    }

    #[tokio::test]
    async fn parallelism_observed_is_the_most_branches_ever_live_at_once() {
        // Runs that outlast the test: a finished run stops counting as live.
        let (state, runner) = crate::execution::runs::testkit::test_state_with_runner(
            Some(Duration::from_secs(600)),
            Duration::from_secs(900),
        )
        .await;
        runner.canned.lock().unwrap().as_mut().unwrap().session_id = None;
        let (state, app, caller, _repo) = tree_over(state).await;
        let start = async |name: &str| {
            let paths = format!("{name}/**");
            let body = code_body(&caller, name, &format!("Build {name}"), &[&paths]);
            let (status, answer) = post(&app, &uri(), body).await;
            assert_eq!(status, StatusCode::OK, "{answer:?}");
            assert_ne!(answer["queued"], json!(true), "{answer:?}");
            job_of(&state).await.manifest.extra["parallelism_observed"].clone()
        };

        assert_eq!(start("one").await, 1);
        assert_eq!(start("two").await, 2);

        let mut job = job_of(&state).await;
        for name in ["one", "two"] {
            job.manifest.branches.get_mut(name).unwrap().state = "merged".to_owned();
        }
        crate::tree_job::store::update(&state.pool, &job)
            .await
            .unwrap();
        assert_eq!(start("three").await, 2);

        let request = Request::builder()
            .uri(format!("/trees/{TREE}"))
            .body(Body::empty())
            .unwrap();
        let response = app.clone().oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let status: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(status["parallelism_observed"], 2);
    }

    async fn count(state: &AppState, table: &str) -> i64 {
        sqlx::query_scalar(sqlx::AssertSqlSafe(format!("SELECT COUNT(*) FROM {table}")))
            .fetch_one(&state.pool)
            .await
            .unwrap()
    }

    fn body(caller: &str) -> Value {
        json!({
            "name": "notes",
            "goal": "Write the branch notes",
            "owned_paths": ["<state_dir>/notes/**"],
            "prompt": "Write the notes.",
            "layer": "docs",
            "node_id": caller,
        })
    }

    fn uri() -> String {
        format!("/trees/{TREE}/branch_start")
    }

    #[tokio::test]
    async fn branch_start_adds_opens_binds_and_launches_in_one_call() {
        let (state, app, caller, _repo) = tree().await;
        let nodes = count(&state, "work_nodes").await;
        let runs = count(&state, "runs").await;

        let (status, response) = post(&app, &uri(), body(&caller)).await;

        assert_eq!(status, StatusCode::OK, "{response:?}");
        assert_eq!(response["branch"], "notes");
        assert!(response["node_id"].is_string(), "{response:?}");
        assert!(response["run_id"].is_i64(), "{response:?}");
        assert!(response["worktree"].is_string(), "{response:?}");
        assert_eq!(response["replayed"], false);
        assert_eq!(count(&state, "work_nodes").await, nodes + 1);
        assert_eq!(count(&state, "runs").await, runs + 1);
        let job = crate::tree_job::store::load(&state.pool, TREE)
            .await
            .unwrap()
            .unwrap();
        let branch = &job.manifest.branches["notes"];
        assert_eq!(branch.node_id.as_deref(), response["node_id"].as_str());
    }

    #[tokio::test]
    async fn branch_start_stores_the_pointers_on_the_node_and_none_when_absent() {
        let (state, app, caller, _repo) = tree().await;
        let pointed = with(
            code_body(&caller, "pointed", "Pointed", &["core/p/**"]),
            "pointers",
            json!(["core/p/a.rs", "core/p/b.rs"]),
        );
        let (status, response) = post(&app, &uri(), pointed).await;
        assert_eq!(status, StatusCode::OK, "{response:?}");
        let plain_body = code_body(&caller, "plain", "Plain", &["core/q/**"]);
        let (status, plain) = post(&app, &uri(), plain_body).await;
        assert_eq!(status, StatusCode::OK, "{plain:?}");

        let stored = |response: &Value| {
            let node = response["node_id"].as_str().unwrap().to_owned();
            let pool = state.pool.clone();
            async move {
                sqlx::query_scalar::<_, String>("SELECT pointers FROM work_nodes WHERE id = ?")
                    .bind(node)
                    .fetch_one(&pool)
                    .await
                    .unwrap()
            }
        };
        assert_eq!(stored(&response).await, r#"["core/p/a.rs","core/p/b.rs"]"#);
        assert_eq!(stored(&plain).await, "[]");
    }

    /// The branch's agent has no `node.md`, so its prompt is where the pointers reach it, and the
    /// answer is where the planner that opened it sees them.
    #[tokio::test]
    async fn branch_start_puts_the_pointers_in_the_prompt_and_in_the_answer() {
        let (state, app, caller, _repo) = tree().await;
        let pointed = with(body(&caller), "pointers", json!(["docs/a.md"]));

        let (status, response) = post(&app, &uri(), pointed).await;

        assert_eq!(status, StatusCode::OK, "{response:?}");
        assert_eq!(response["pointers"], json!(["docs/a.md"]));
        assert_eq!(response["pointer_suggestions"], json!([]));
        let prompt: String = sqlx::query_scalar("SELECT prompt FROM runs WHERE id = ?")
            .bind(response["run_id"].as_i64().unwrap())
            .fetch_one(&state.pool)
            .await
            .unwrap();
        assert!(prompt.contains("## Pointers\n- docs/a.md\n"), "{prompt}");
    }

    /// A docs branch works in the main checkout with no worktree, and its write guard lives in the
    /// PreToolUse classifier hook. Nothing else guarantees that hook is there, so a root without it
    /// takes no docs branch: the guard might never fire.
    #[tokio::test]
    async fn a_docs_branch_is_refused_when_the_classifier_hook_is_not_wired() {
        let (state, app, caller, repo) = tree().await;
        // Un-wire the root: a settings file that registers nothing.
        let config = crate::engines::unit_config::unit_config_dir(&repo.path);
        std::fs::write(crate::engines::unit_config::settings_file(&config), "{}").unwrap();
        let _ = std::fs::remove_file(repo.path.join(".claude/settings.json"));
        assert!(!crate::governance::autopilot::classifier_hook_is_wired(
            &repo.path
        ));
        let nodes = count(&state, "work_nodes").await;
        let runs = count(&state, "runs").await;

        let (status, response) = post(&app, &uri(), body(&caller)).await;

        assert!(!status.is_success(), "{status:?} {response:?}");
        assert!(
            response.to_string().contains("classifier hook"),
            "the refusal names the missing hook: {response:?}"
        );
        assert_eq!(count(&state, "runs").await, runs, "no run is launched");
        assert_eq!(
            count(&state, "work_nodes").await,
            nodes,
            "no node is opened"
        );
        let job = crate::tree_job::store::load(&state.pool, TREE)
            .await
            .unwrap()
            .unwrap();
        assert!(
            job.manifest
                .branches
                .get("notes")
                .is_none_or(|branch| branch.state != "building"),
            "the branch is not running"
        );
    }

    fn dependent_body(caller: &str) -> Value {
        json!({
            "name": "later",
            "goal": "Write the later notes",
            "owned_paths": ["<state_dir>/plans/**"],
            "prompt": "Write the later notes.",
            "layer": "docs",
            "base": "notes",
            "node_id": caller,
        })
    }

    /// A branch whose base has not merged cannot open yet, and the root that asked for it reports
    /// and stops (it cannot wait). The start is remembered so that the driver replays it once the
    /// base merges; without that the branch stays `queued` for ever and blocks the landing.
    #[tokio::test]
    async fn a_start_whose_base_is_not_merged_is_remembered_not_lost() {
        let (state, app, caller, _repo) = tree().await;
        let (status, first) = post(&app, &uri(), body(&caller)).await;
        assert_eq!(status, StatusCode::OK, "{first:?}");
        let nodes = count(&state, "work_nodes").await;
        let runs = count(&state, "runs").await;

        let (status, waiting) = post(&app, &uri(), dependent_body(&caller)).await;

        assert_eq!(status, StatusCode::OK, "{waiting:?}");
        assert_eq!(waiting["waiting_for"], "notes", "{waiting:?}");
        assert_eq!(count(&state, "work_nodes").await, nodes, "no node yet");
        assert_eq!(count(&state, "runs").await, runs, "no run yet");
        let job = crate::tree_job::store::load(&state.pool, TREE)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(job.manifest.branches["later"].state, "queued");
        let record = &job.manifest.extra["pending_starts"]["later"];
        assert_eq!(record["waits_for_base"], "notes", "{record:?}");
        assert_eq!(record["prompt"], "Write the later notes.");
        assert!(
            record["decision_id"].is_null(),
            "no owner question: {record:?}"
        );
    }

    #[tokio::test]
    async fn base_reason_is_stored_on_branch_and_pending_and_shown_in_waiting_text() {
        let (state, app, caller, _repo) = tree().await;
        let (status, first) = post(&app, &uri(), body(&caller)).await;
        assert_eq!(status, StatusCode::OK, "{first:?}");
        // A base with a branch: the dependent is added now and remembered too.
        let dependent = with(
            dependent_body(&caller),
            "base_reason",
            json!("calls write_notes"),
        );
        let (status, waiting) = post(&app, &uri(), dependent).await;
        assert_eq!(status, StatusCode::OK, "{waiting:?}");
        let job = job_of(&state).await;
        assert_eq!(
            job.manifest.branches["later"].base_reason.as_deref(),
            Some("calls write_notes")
        );
        assert_eq!(
            job.manifest.extra["pending_starts"]["later"]["base_reason"],
            "calls write_notes"
        );

        crate::tree_job::pending_start::retry_pending_starts(&state, TREE)
            .await
            .unwrap();

        let extra = serde_json::to_string(&job_of(&state).await.manifest.extra).unwrap();
        assert!(
            extra.contains("waiting for base notes: calls write_notes"),
            "{extra}"
        );
    }

    /// A base still pending has no branch, so the dependent's branch is built by the replay alone.
    #[tokio::test]
    async fn a_base_reason_reaches_the_branch_a_replay_opens() {
        let (state, app, caller, _repo) = tree().await;
        let mut job = job_of(&state).await;
        job.manifest.costs_gb.insert("core".to_owned(), json!(1e20));
        crate::tree_job::store::update(&state.pool, &job)
            .await
            .unwrap();
        let first = code_body(&caller, "first", "Build first", &["core/a/**"]);
        let (status, queued) = post(&app, &uri(), first).await;
        assert_eq!(status, StatusCode::OK, "{queued:?}");
        let mut second = code_body(&caller, "second", "Build second", &["core/a/**"]);
        second["base"] = json!("first");
        second["base_reason"] = json!("calls build_first");
        let (status, waiting) = post(&app, &uri(), second).await;
        assert_eq!(status, StatusCode::OK, "{waiting:?}");

        let mut job = job_of(&state).await;
        assert!(!job.manifest.branches.contains_key("second"));
        job.manifest.costs_gb.insert("core".to_owned(), json!(0.0));
        crate::tree_job::store::update(&state.pool, &job)
            .await
            .unwrap();
        crate::tree_job::pending_start::retry_pending_starts(&state, TREE)
            .await
            .unwrap();
        let mut job = job_of(&state).await;
        let first = job.manifest.branches.get_mut("first").unwrap();
        first.state = "merged".to_owned();
        sqlx::query("UPDATE work_nodes SET status = 'done' WHERE id = ?")
            .bind(first.node_id.clone().unwrap())
            .execute(&state.pool)
            .await
            .unwrap();
        crate::tree_job::store::update(&state.pool, &job)
            .await
            .unwrap();
        crate::tree_job::pending_start::retry_pending_starts(&state, TREE)
            .await
            .unwrap();

        assert_eq!(
            job_of(&state).await.manifest.branches["second"]
                .base_reason
                .as_deref(),
            Some("calls build_first")
        );
    }

    #[tokio::test]
    async fn start_without_base_reason_keeps_working() {
        let (state, app, caller, _repo) = tree().await;
        let (status, first) = post(&app, &uri(), body(&caller)).await;
        assert_eq!(status, StatusCode::OK, "{first:?}");

        // A blank reason is the same as none.
        let dependent = with(dependent_body(&caller), "base_reason", json!("  "));
        let (status, waiting) = post(&app, &uri(), dependent).await;

        assert_eq!(status, StatusCode::OK, "{waiting:?}");
        assert_eq!(waiting["waiting_for"], "notes", "{waiting:?}");
        let job = job_of(&state).await;
        assert_eq!(job.manifest.branches["later"].base_reason, None);
        assert!(job.manifest.extra["pending_starts"]["later"]["base_reason"].is_null());
        crate::tree_job::pending_start::retry_pending_starts(&state, TREE)
            .await
            .unwrap();
        let extra = serde_json::to_string(&job_of(&state).await.manifest.extra).unwrap();
        assert!(extra.contains("waiting for base notes\""), "{extra}");
    }

    /// A base that is itself queued for room has no branch yet: the dependent is stored behind it,
    /// starts only after it merged.
    #[tokio::test]
    async fn a_start_on_a_pending_base_waits_for_it_to_start_and_merge() {
        let (state, app, caller, _repo) = tree().await;
        let mut job = job_of(&state).await;
        job.manifest.costs_gb.insert("core".to_owned(), json!(1e20));
        crate::tree_job::store::update(&state.pool, &job)
            .await
            .unwrap();
        let first = code_body(&caller, "first", "Build first", &["core/a/**"]);
        let (status, queued) = post(&app, &uri(), first).await;
        assert_eq!(status, StatusCode::OK, "{queued:?}");
        let mut second = code_body(&caller, "second", "Build second", &["core/a/**"]);
        second["base"] = json!("first");

        let (status, waiting) = post(&app, &uri(), second).await;

        assert_eq!(status, StatusCode::OK, "{waiting:?}");
        assert_eq!(waiting["waiting_for"], "first", "{waiting:?}");
        let mut job = job_of(&state).await;
        assert!(!job.manifest.branches.contains_key("second"));
        assert_eq!(
            job.manifest.extra["pending_starts"]["second"]["waits_for_base"],
            "first"
        );

        job.manifest.costs_gb.insert("core".to_owned(), json!(0.0));
        crate::tree_job::store::update(&state.pool, &job)
            .await
            .unwrap();
        crate::tree_job::pending_start::retry_pending_starts(&state, TREE)
            .await
            .unwrap();
        let mut job = job_of(&state).await;
        assert!(job.manifest.branches.contains_key("first"));
        assert!(!job.manifest.branches.contains_key("second"));

        let first = job.manifest.branches.get_mut("first").unwrap();
        first.state = "merged".to_owned();
        // A merged branch's node is closed, which frees its owned paths.
        sqlx::query("UPDATE work_nodes SET status = 'done' WHERE id = ?")
            .bind(first.node_id.clone().unwrap())
            .execute(&state.pool)
            .await
            .unwrap();
        crate::tree_job::store::update(&state.pool, &job)
            .await
            .unwrap();
        crate::tree_job::pending_start::retry_pending_starts(&state, TREE)
            .await
            .unwrap();
        let job = job_of(&state).await;
        assert!(job.manifest.branches["second"].node_id.is_some());
        assert!(!job.manifest.extra.contains_key("pending_starts"));
        assert_eq!(count(&state, "decisions").await, 0);
    }

    #[tokio::test]
    async fn a_dependent_of_a_pending_base_that_vanishes_is_dropped() {
        let (state, app, caller, _repo) = tree().await;
        let mut job = job_of(&state).await;
        job.manifest.costs_gb.insert("core".to_owned(), json!(1e20));
        crate::tree_job::store::update(&state.pool, &job)
            .await
            .unwrap();
        let first = code_body(&caller, "first", "Build first", &["core/a/**"]);
        post(&app, &uri(), first).await;
        let mut second = code_body(&caller, "second", "Build second", &["core/b/**"]);
        second["base"] = json!("first");
        post(&app, &uri(), second).await;
        let mut job = job_of(&state).await;
        job.manifest
            .extra
            .get_mut("pending_starts")
            .and_then(Value::as_object_mut)
            .unwrap()
            .remove("first");
        crate::tree_job::store::update(&state.pool, &job)
            .await
            .unwrap();

        crate::tree_job::pending_start::retry_pending_starts(&state, TREE)
            .await
            .unwrap();

        let job = job_of(&state).await;
        assert!(!job.manifest.extra.contains_key("pending_starts"));
        assert_eq!(job.manifest.branches["second"].state, "dropped");
    }

    /// The replay the driver makes once the base merged starts the branch from the stored record.
    #[tokio::test]
    async fn a_remembered_start_runs_once_its_base_has_merged() {
        let (state, app, caller, _repo) = tree().await;
        post(&app, &uri(), body(&caller)).await;
        post(&app, &uri(), dependent_body(&caller)).await;
        let mut job = crate::tree_job::store::load(&state.pool, TREE)
            .await
            .unwrap()
            .unwrap();
        job.manifest.branches.get_mut("notes").unwrap().state = "merged".to_owned();
        crate::tree_job::store::update(&state.pool, &job)
            .await
            .unwrap();
        let record = job.manifest.extra["pending_starts"]["later"].clone();
        let runs = count(&state, "runs").await;

        start_pending(&state, TREE, "later", &record).await.unwrap();

        assert_eq!(count(&state, "runs").await, runs + 1);
        let job = crate::tree_job::store::load(&state.pool, TREE)
            .await
            .unwrap()
            .unwrap();
        assert!(job.manifest.branches["later"].node_id.is_some());
    }

    /// A caller that repeats the start by hand starts the branch: nothing is left to replay.
    #[tokio::test]
    async fn a_direct_start_consumes_the_remembered_record() {
        let (state, app, caller, _repo) = tree().await;
        post(&app, &uri(), body(&caller)).await;
        post(&app, &uri(), dependent_body(&caller)).await;
        let mut job = job_of(&state).await;
        job.manifest.branches.get_mut("notes").unwrap().state = "merged".to_owned();
        crate::tree_job::store::update(&state.pool, &job)
            .await
            .unwrap();

        let (status, started) = post(&app, &uri(), dependent_body(&caller)).await;

        assert_eq!(status, StatusCode::OK, "{started:?}");
        assert!(started["run_id"].is_number(), "{started:?}");
        let job = job_of(&state).await;
        let pending = job.manifest.extra.get("pending_starts");
        assert!(
            pending.is_none_or(|pending| pending["later"].is_null()),
            "{pending:?}"
        );
    }

    /// The root closes as `done` once its dispatch report arrives, before the base merges. The replay
    /// (and a fresh owner start) must still open the child under it; a branch left half-started by an
    /// earlier failed replay (no node) is finished, not refused.
    #[tokio::test]
    async fn a_remembered_start_runs_under_a_root_that_is_already_done() {
        let (state, app, caller, _repo) = tree().await;
        post(&app, &uri(), body(&caller)).await;
        post(&app, &uri(), dependent_body(&caller)).await;
        let mut job = crate::tree_job::store::load(&state.pool, TREE)
            .await
            .unwrap()
            .unwrap();
        job.manifest.branches.get_mut("notes").unwrap().state = "merged".to_owned();
        crate::tree_job::store::update(&state.pool, &job)
            .await
            .unwrap();
        let record = job.manifest.extra["pending_starts"]["later"].clone();
        sqlx::query("UPDATE work_nodes SET status = 'done' WHERE id = ?")
            .bind(&caller)
            .execute(&state.pool)
            .await
            .unwrap();
        let runs = count(&state, "runs").await;

        start_pending(&state, TREE, "later", &record).await.unwrap();
        // A second replay is idempotent.
        start_pending(&state, TREE, "later", &record).await.unwrap();

        assert_eq!(count(&state, "runs").await, runs + 1);
        let job = crate::tree_job::store::load(&state.pool, TREE)
            .await
            .unwrap()
            .unwrap();
        assert!(job.manifest.branches["later"].node_id.is_some());
        assert_eq!(job.manifest.branches["later"].state, "building");
    }

    /// Only `done` is waived: a root that failed still takes no child.
    #[tokio::test]
    async fn a_failed_root_still_takes_no_new_branch() {
        let (state, app, caller, _repo) = tree().await;
        sqlx::query("UPDATE work_nodes SET status = 'failed' WHERE id = ?")
            .bind(&caller)
            .execute(&state.pool)
            .await
            .unwrap();

        let (status, response) = post(&app, &uri(), body(&caller)).await;

        assert_eq!(status, StatusCode::CONFLICT, "{response:?}");
    }

    #[tokio::test]
    async fn branch_start_called_twice_makes_one_branch_one_node_one_run() {
        let (state, app, caller, _repo) = tree().await;
        let nodes = count(&state, "work_nodes").await;
        let runs = count(&state, "runs").await;
        let first = post(&app, &uri(), body(&caller)).await;
        let second = post(&app, &uri(), body(&caller)).await;
        assert_eq!(count(&state, "work_nodes").await, nodes + 1);
        assert_eq!(count(&state, "runs").await, runs + 1);

        assert_eq!(first.0, StatusCode::OK, "{:?}", first.1);
        assert_eq!(second.0, StatusCode::OK, "{:?}", second.1);
        assert_eq!(second.1["branch"], first.1["branch"]);
        assert_eq!(second.1["node_id"], first.1["node_id"]);
        assert_eq!(second.1["run_id"], first.1["run_id"]);
        assert_eq!(second.1["replayed"], true);
    }

    #[tokio::test]
    async fn branch_start_after_a_crash_between_steps_completes_the_missing_ones() {
        let (state, app, caller, _repo) = tree().await;
        // The first step alone: a branch with no worktree, no node and no run, as a crash leaves it.
        let nodes = count(&state, "work_nodes").await;
        let runs = count(&state, "runs").await;
        let added = post(
            &app,
            &format!("/trees/{TREE}/branches"),
            json!({ "name": "notes", "paths": ["<state_dir>/notes/**"], "layer": "docs" }),
        )
        .await;
        assert_eq!(added.0, StatusCode::OK, "{:?}", added.1);

        let resumed = post(&app, &uri(), body(&caller)).await;
        assert_eq!(resumed.0, StatusCode::OK, "{:?}", resumed.1);
        assert_eq!(resumed.1["branch"], "notes");
        assert!(resumed.1["node_id"].is_string(), "{:?}", resumed.1);
        assert!(resumed.1["run_id"].is_i64(), "{:?}", resumed.1);
        assert_eq!(resumed.1["replayed"], false);
        assert_eq!(count(&state, "work_nodes").await, nodes + 1);
        assert_eq!(count(&state, "runs").await, runs + 1);
    }

    #[tokio::test]
    async fn branch_start_refuses_a_finished_job_and_an_unknown_caller_node() {
        let (state, app, caller, _repo) = tree().await;
        let unknown = post(&app, &uri(), body("unknown-caller")).await;
        assert_eq!(unknown.0, StatusCode::NOT_FOUND, "{:?}", unknown.1);

        sqlx::query("UPDATE tree_jobs SET state = 'finished' WHERE id = ?")
            .bind(TREE)
            .execute(&state.pool)
            .await
            .unwrap();

        let finished = post(&app, &uri(), body(&caller)).await;
        assert_eq!(finished.0, StatusCode::CONFLICT, "{:?}", finished.1);
    }

    #[tokio::test]
    async fn branch_start_queues_a_waitable_admission_refusal_without_leaving_a_node() {
        let (state, app, caller, _repo) = tree().await;
        let mut job = crate::tree_job::store::load(&state.pool, TREE)
            .await
            .unwrap()
            .unwrap();
        job.manifest.costs_gb.insert("core".to_owned(), json!(1e20));
        crate::tree_job::store::update(&state.pool, &job)
            .await
            .unwrap();
        let before: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM work_nodes")
            .fetch_one(&state.pool)
            .await
            .unwrap();

        let refused = post(
            &app,
            &uri(),
            json!({
                "name": "too-large",
                "goal": "Refused before a node is opened",
                "owned_paths": ["core/**"],
                "prompt": "Do not run.",
                "layer": "core",
                "node_id": caller,
            }),
        )
        .await;

        // A wait, not a refusal: 200 with the pending shape, no node, no recorded refusal, no ask.
        assert_eq!(refused.0, StatusCode::OK, "{:?}", refused.1);
        assert_eq!(refused.1["queued"], true, "{:?}", refused.1);
        assert_eq!(refused.1["pending"], true, "{:?}", refused.1);
        assert_eq!(refused.1["state"], "pending", "{:?}", refused.1);
        assert_eq!(refused.1["replayed"], false, "{:?}", refused.1);
        assert!(
            refused.1["reason"]
                .as_str()
                .unwrap()
                .contains("not admitted"),
            "{:?}",
            refused.1
        );
        let after: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM work_nodes")
            .fetch_one(&state.pool)
            .await
            .unwrap();
        assert_eq!(after, before);
        let job = job_of(&state).await;
        let record = &job.manifest.extra["pending_starts"]["too-large"];
        assert_eq!(record["congestion"], true, "{record:?}");
        assert!(record["queued_at"].as_str().is_some(), "{record:?}");
        assert!(
            record["decision_id"].is_null(),
            "no owner question: {record:?}"
        );
        assert!(
            job.manifest
                .extra
                .get(start_log::REFUSALS_KEY)
                .is_none_or(|list| list.as_array().is_some_and(Vec::is_empty)),
            "a wait is not a recorded refusal"
        );
    }

    #[tokio::test]
    async fn congested_starts_queue_fifo_and_start_once_room_frees() {
        let (state, app, caller, _repo) = tree().await;
        let mut job = job_of(&state).await;
        job.manifest.costs_gb.insert("core".to_owned(), json!(1e20));
        crate::tree_job::store::update(&state.pool, &job)
            .await
            .unwrap();
        for (name, path) in [("first", "core/a/**"), ("second", "core/b/**")] {
            let queued = post(
                &app,
                &uri(),
                code_body(&caller, name, &format!("Build {name}"), &[path]),
            )
            .await;
            assert_eq!(queued.0, StatusCode::OK, "{:?}", queued.1);
            assert_eq!(queued.1["pending"], true, "{:?}", queued.1);
        }
        let job = job_of(&state).await;
        let held = &job.manifest.extra["pending_starts"];
        assert!(
            held["first"]["queue_seq"].as_u64() < held["second"]["queue_seq"].as_u64(),
            "{held:?}"
        );
        assert_eq!(count(&state, "decisions").await, 0, "nothing is asked");

        // Still full: the sweep changes nothing.
        crate::tree_job::pending_start::retry_pending_starts(&state, TREE)
            .await
            .unwrap();
        let job = job_of(&state).await;
        assert!(job.manifest.extra["pending_starts"]["first"].is_object());
        assert!(job.manifest.extra["pending_starts"]["second"].is_object());
        assert!(!job.manifest.branches.contains_key("first"));

        // Room frees: both start, and neither leaves a decision behind.
        let mut job = job;
        job.manifest.costs_gb.insert("core".to_owned(), json!(0.0));
        crate::tree_job::store::update(&state.pool, &job)
            .await
            .unwrap();
        crate::tree_job::pending_start::retry_pending_starts(&state, TREE)
            .await
            .unwrap();
        let job = job_of(&state).await;
        assert!(
            job.manifest.branches.contains_key("first"),
            "{:?}",
            job.manifest.branches.keys()
        );
        assert!(
            job.manifest.branches.contains_key("second"),
            "{:?}",
            job.manifest.branches.keys()
        );
        assert!(!job.manifest.extra.contains_key("pending_starts"));
        assert_eq!(count(&state, "decisions").await, 0);
    }

    /// Fills a project-wide cap with `fillers` building branches, starts one more and checks that
    /// it is queued, kept while the cap is full and started once the fillers end.
    async fn a_full_project_cap_queues_the_start(caps: &str, cap: &str, fillers: &[&str]) {
        let (state, app, caller, repo) = tree().await;
        std::fs::write(
            repo.path.join(".nucleos/workflow/speed.yaml"),
            format!("tree:\n  floor_gb: 0\n{caps}"),
        )
        .unwrap();
        let mut job = job_of(&state).await;
        for name in fillers {
            let mut filler = crate::tree_job::model::Branch::new(name, &[], "core", None);
            filler.state = "building".to_owned();
            job.manifest.branches.insert((*name).to_owned(), filler);
        }
        crate::tree_job::store::update(&state.pool, &job)
            .await
            .unwrap();
        let nodes = count(&state, "work_nodes").await;

        let (status, queued) = post(
            &app,
            &uri(),
            code_body(&caller, "late", "Build late", &["late/**"]),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{queued:?}");
        assert_eq!(queued["queued"], true, "{queued:?}");
        assert_eq!(queued["pending"], true, "{queued:?}");
        assert!(
            queued["reason"].as_str().unwrap().contains(cap),
            "{queued:?}"
        );
        assert_eq!(count(&state, "work_nodes").await, nodes);

        // Still full: the record stays and no start is announced.
        // Only the pending-start announcements: the root run's own lines (its fake run ends on a
        // timer, so one may land while this sweep runs) are none of this test's business.
        let announced = || async {
            sqlx::query_scalar::<_, i64>(
                "SELECT COUNT(*) FROM feed WHERE kind = 'work_tree_pending'",
            )
            .fetch_one(&state.pool)
            .await
            .unwrap()
        };
        let feed = announced().await;
        crate::tree_job::pending_start::retry_pending_starts(&state, TREE)
            .await
            .unwrap();
        let mut job = job_of(&state).await;
        assert!(job.manifest.extra["pending_starts"]["late"].is_object());
        assert!(!job.manifest.branches.contains_key("late"));
        assert_eq!(announced().await, feed);

        // The leaves end: the replay starts the branch.
        for name in fillers {
            job.manifest.branches.get_mut(*name).unwrap().state = "merged".to_owned();
        }
        crate::tree_job::store::update(&state.pool, &job)
            .await
            .unwrap();
        crate::tree_job::pending_start::retry_pending_starts(&state, TREE)
            .await
            .unwrap();
        let job = job_of(&state).await;
        assert!(
            job.manifest.branches.contains_key("late"),
            "{:?}",
            job.manifest.branches.keys()
        );
        assert!(!job.manifest.extra.contains_key("pending_starts"));
    }

    #[tokio::test]
    async fn a_full_global_branch_cap_queues_the_start_until_a_leaf_ends() {
        a_full_project_cap_queues_the_start(
            "  max_live_branches: 12\n  max_live_branches_global: 1\n  max_live_leaves: 12\n",
            "max_live_branches_global",
            &["filler"],
        )
        .await;
    }

    #[tokio::test]
    async fn a_full_leaf_limit_queues_the_start_until_leaves_end() {
        a_full_project_cap_queues_the_start(
            "  max_live_branches: 12\n  max_live_branches_global: 12\n  max_live_leaves: 2\n",
            "max_live_leaves",
            &["filler-a", "filler-b"],
        )
        .await;
    }

    /// A run refused at the launch (here the account limit brake) leaves a branch and node behind:
    /// the start is queued, a replay refused again keeps it, and a later one launches the agent.
    #[tokio::test]
    async fn a_refused_run_launch_queues_the_start_and_the_replay_finishes_it() {
        let (state, app, caller, _repo) = tree().await;
        let until = chrono::Utc::now() + chrono::Duration::hours(1);
        crate::execution::runs::limit_brake::record_pause(&state.pool, until)
            .await
            .unwrap();
        let runs = count(&state, "runs").await;
        let nodes = count(&state, "work_nodes").await;

        let (status, queued) = post(
            &app,
            &uri(),
            code_body(&caller, "late", "Build late", &["late/**"]),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{queued:?}");
        assert_eq!(queued["queued"], true, "{queued:?}");
        assert_eq!(queued["pending"], true, "{queued:?}");
        let job = job_of(&state).await;
        assert!(job.manifest.branches.contains_key("late"));
        assert!(job.manifest.extra["pending_starts"]["late"].is_object());
        assert_eq!(count(&state, "work_nodes").await, nodes + 1);
        assert_eq!(count(&state, "runs").await, runs);

        // Still paused: the replay is refused again and the record stays.
        crate::tree_job::pending_start::retry_pending_starts(&state, TREE)
            .await
            .unwrap();
        let job = job_of(&state).await;
        assert!(job.manifest.extra["pending_starts"]["late"].is_object());
        assert_eq!(count(&state, "runs").await, runs);

        crate::execution::runs::limit_brake::clear_pause(&state.pool)
            .await
            .unwrap();
        crate::tree_job::pending_start::retry_pending_starts(&state, TREE)
            .await
            .unwrap();
        let job = job_of(&state).await;
        assert!(!job.manifest.extra.contains_key("pending_starts"));
        assert_eq!(count(&state, "work_nodes").await, nodes + 1);
        assert_eq!(count(&state, "runs").await, runs + 1);
    }

    /// The per-tree cap is a wait too: a sibling that ends frees it.
    #[tokio::test]
    async fn a_full_per_tree_cap_queues_the_start_until_a_sibling_ends() {
        a_full_project_cap_queues_the_start(
            "  max_live_branches: 1\n  max_live_branches_global: 12\n  max_live_leaves: 12\n",
            "max_live_branches:",
            &["filler"],
        )
        .await;
    }

    /// A based branch cannot open before its base merges, so full caps (the per-tree one, which
    /// is not waitable, and the leaf limit) do not refuse it.
    #[tokio::test]
    async fn a_based_start_under_full_caps_waits_for_its_base() {
        let (state, app, caller, repo) = tree().await;
        std::fs::write(
            repo.path.join(".nucleos/workflow/speed.yaml"),
            "tree:\n  floor_gb: 0\n  max_live_branches: 2\n  max_live_branches_global: 12\n  max_live_leaves: 2\n",
        )
        .unwrap();
        let mut job = job_of(&state).await;
        for name in ["css-split", "filler"] {
            let mut filler = crate::tree_job::model::Branch::new(name, &[], "core", None);
            filler.state = "building".to_owned();
            job.manifest.branches.insert(name.to_owned(), filler);
        }
        crate::tree_job::store::update(&state.pool, &job)
            .await
            .unwrap();
        let nodes = count(&state, "work_nodes").await;

        let body = with(
            code_body(&caller, "frame", "Build frame", &["frame/**"]),
            "base",
            json!("css-split"),
        );
        let (status, queued) = post(&app, &uri(), body).await;
        assert_eq!(status, StatusCode::OK, "{queued:?}");
        assert_eq!(queued["queued"], true, "{queued:?}");
        assert_eq!(queued["waiting_for"], "css-split", "{queued:?}");
        assert_eq!(count(&state, "work_nodes").await, nodes);
        let mut job = job_of(&state).await;
        let record = &job.manifest.extra["pending_starts"]["frame"];
        assert_eq!(record["waits_for_base"], "css-split", "{record:?}");
        assert_ne!(record["congestion"], true, "{record:?}");
        assert!(!job.manifest.branches.contains_key("frame"));
        assert!(
            !job.manifest
                .extra
                .contains_key(crate::tree_job::start_log::REFUSALS_KEY)
        );

        // The base merges but another leaf took its room: the start stays pending, asking nothing.
        job.manifest.branches.get_mut("css-split").unwrap().state = "merged".to_owned();
        let mut other = crate::tree_job::model::Branch::new("other", &[], "core", None);
        other.state = "building".to_owned();
        job.manifest.branches.insert("other".to_owned(), other);
        crate::tree_job::store::update(&state.pool, &job)
            .await
            .unwrap();
        crate::tree_job::pending_start::retry_pending_starts(&state, TREE)
            .await
            .unwrap();
        let mut job = job_of(&state).await;
        assert!(job.manifest.extra["pending_starts"]["frame"].is_object());
        assert!(!job.manifest.branches.contains_key("frame"));
        assert_eq!(count(&state, "decisions").await, 0);

        // Room frees: the replay starts the branch.
        for name in ["filler", "other"] {
            job.manifest.branches.get_mut(name).unwrap().state = "merged".to_owned();
        }
        crate::tree_job::store::update(&state.pool, &job)
            .await
            .unwrap();
        crate::tree_job::pending_start::retry_pending_starts(&state, TREE)
            .await
            .unwrap();
        let job = job_of(&state).await;
        assert!(
            job.manifest.branches.contains_key("frame"),
            "{:?}",
            job.manifest.branches.keys()
        );
        assert!(!job.manifest.extra.contains_key("pending_starts"));
    }

    /// Sets the tree's budget row, keyed on its root node id, as `PUT /trees/{id}/budget` does.
    async fn set_tree_budget(state: &AppState, root_id: &str, limit: f64, soft_pct: f64) {
        sqlx::query(
            "INSERT INTO tree_budgets (tree_id, limit_usd, soft_pct, created_at, updated_at) \
             VALUES (?, ?, ?, '2026-10-30T10:00:00+00:00', '2026-10-30T10:00:00+00:00') \
             ON CONFLICT(tree_id) DO UPDATE SET limit_usd = excluded.limit_usd, \
             soft_pct = excluded.soft_pct",
        )
        .bind(root_id)
        .bind(limit)
        .bind(soft_pct)
        .execute(&state.pool)
        .await
        .unwrap();
    }

    /// Records `cost` USD of measured spending against the tree, as the ledger counts it: a
    /// finished node of the tree with a completed run.
    async fn record_tree_spend(state: &AppState, root_id: &str, node_id: &str, cost: f64) {
        let run_id = sqlx::query(
            "INSERT INTO runs (prompt, status, cost_usd, created_at, completed_at) \
             VALUES ('p', 'completed', ?, '2026-10-30T10:00:00+00:00', '2026-10-30T10:00:00+00:00')",
        )
        .bind(cost)
        .execute(&state.pool)
        .await
        .unwrap()
        .last_insert_rowid();
        sqlx::query(
            "INSERT INTO work_nodes (id, root_id, depth, kind, title, goal, status, run_id, created_at, updated_at) \
             VALUES (?, ?, 0, 'leaf', 't', 'g', 'done', ?, '2026-10-30T10:00:00+00:00', '2026-10-30T10:00:00+00:00')",
        )
        .bind(node_id)
        .bind(root_id)
        .bind(run_id.to_string())
        .execute(&state.pool)
        .await
        .unwrap();
    }

    /// A reserve of zero, so that only the spend against the limit decides the permit.
    async fn zero_reserve(state: &AppState) {
        sqlx::query("UPDATE autopilot_global SET budget_per_run_reserve_usd = 0")
            .execute(&state.pool)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn branch_start_is_refused_when_the_tree_budget_is_spent() {
        let (state, app, caller, _repo) = tree().await;
        zero_reserve(&state).await;
        // A limit already reached: nothing spent yet is still `spent >= limit`.
        set_tree_budget(&state, &caller, 0.0, 80.0).await;
        let nodes = count(&state, "work_nodes").await;

        let refused = post(&app, &uri(), body(&caller)).await;

        assert_eq!(refused.0, StatusCode::CONFLICT, "{:?}", refused.1);
        assert_eq!(count(&state, "work_nodes").await, nodes);
    }

    #[tokio::test]
    async fn branch_start_replay_of_an_existing_node_survives_a_spent_budget() {
        let (state, app, caller, _repo) = tree().await;
        zero_reserve(&state).await;
        let first = post(&app, &uri(), body(&caller)).await;
        assert_eq!(first.0, StatusCode::OK, "{:?}", first.1);
        let nodes = count(&state, "work_nodes").await;

        set_tree_budget(&state, &caller, 0.0, 80.0).await;
        let second = post(&app, &uri(), body(&caller)).await;

        assert_eq!(second.0, StatusCode::OK, "{:?}", second.1);
        assert_eq!(second.1["node_id"], first.1["node_id"]);
        assert_eq!(second.1["replayed"], true);
        assert_eq!(count(&state, "work_nodes").await, nodes);
    }

    #[tokio::test]
    async fn branch_start_writes_the_soft_budget_line_once() {
        let (state, app, caller, _repo) = tree().await;
        zero_reserve(&state).await;
        // The soft threshold is 1 USD of a 1000 USD limit; 5 USD is over it and far under the limit.
        set_tree_budget(&state, &caller, 1000.0, 0.1).await;
        record_tree_spend(&state, &caller, "spent-node", 5.0).await;
        let lines = |state: AppState| async move {
            sqlx::query_scalar::<_, i64>(
                "SELECT COUNT(*) FROM feed WHERE kind = 'tree_budget_soft' AND subject = ?",
            )
            .bind(format!("tree:{}", caller_of(&state).await))
            .fetch_one(&state.pool)
            .await
            .unwrap()
        };
        assert_eq!(lines(state.clone()).await, 0);

        let first = post(&app, &uri(), body(&caller)).await;
        assert_eq!(first.0, StatusCode::OK, "{:?}", first.1);
        assert_eq!(lines(state.clone()).await, 1);

        // A replay opens no node, and writes no second line.
        let second = post(&app, &uri(), body(&caller)).await;
        assert_eq!(second.0, StatusCode::OK, "{:?}", second.1);
        assert_eq!(lines(state.clone()).await, 1);
    }

    /// The root node id of the test tree.
    async fn caller_of(state: &AppState) -> String {
        sqlx::query_scalar("SELECT root_node_id FROM tree_jobs WHERE id = ?")
            .bind(TREE)
            .fetch_one(&state.pool)
            .await
            .unwrap()
    }

    /// The permission and directory of the launch the runner saw last, once there is one.
    async fn seen_launch(
        runner: &crate::execution::runner::FakeCommandRunner,
    ) -> Option<(crate::execution::runner::Permission, std::path::PathBuf)> {
        // Hang guard only: wait for the launch, not for a short budget.
        let deadline = std::time::Instant::now() + Duration::from_secs(60);
        while std::time::Instant::now() < deadline {
            let permission = *runner.last_permission.lock().unwrap();
            let cwd = runner.last_cwd.lock().unwrap().clone();
            if let (Some(permission), Some(cwd)) = (permission, cwd) {
                return Some((permission, cwd));
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        None
    }

    /// A branch agent has to write code, run its gate and call `node_close`: launched in plan mode
    /// (`--permission-mode plan`) it plans, ends, and the wrap parks the branch. It also has to work
    /// in the worktree `open` made for its branch, not in one of its own.
    #[tokio::test]
    async fn a_tree_branch_run_is_not_launched_in_plan_mode() {
        let (state, runner) = crate::execution::runs::testkit::test_state_with_runner(
            Some(Duration::from_secs(5)),
            Duration::from_secs(600),
        )
        .await;
        runner.canned.lock().unwrap().as_mut().unwrap().session_id = None;
        let app = app(&state);
        let repo = Repo::new();
        let (_, created) = post(
            &app,
            "/trees",
            json!({
                "id": TREE,
                "goal": "Ship it",
                "title": "Ship it",
                "purpose": "Gets the feature shipped so people can use it.",
                "feature_branch": "feat/branch-start",
                "project_root": repo.path.to_string_lossy().replace('\\', "/"),
                "project_id": "project-0",
            }),
        )
        .await;
        let caller = created["root_node_id"]
            .as_str()
            .expect("the tree route creates its root node")
            .to_owned();
        // The root run launched first; forget it, so that what is read next is the branch's.
        seen_launch(&runner)
            .await
            .expect("the root run reached the runner");
        *runner.last_permission.lock().unwrap() = None;
        *runner.last_cwd.lock().unwrap() = None;

        let (status, response) = post(
            &app,
            &uri(),
            json!({
                "name": "api",
                "goal": "Build the api",
                "owned_paths": ["core/**"],
                "prompt": "Build it.",
                "layer": "core",
                "node_id": caller,
            }),
        )
        .await;

        assert_eq!(status, StatusCode::OK, "{response:?}");
        let (permission, cwd) = seen_launch(&runner)
            .await
            .expect("the branch run reached the runner");
        assert_ne!(
            permission,
            crate::execution::runner::Permission::Plan,
            "a tree agent launched in plan mode cannot call its tools or write"
        );
        assert_eq!(
            Some(cwd),
            response["worktree"].as_str().map(std::path::PathBuf::from),
            "the branch run starts in the worktree its branch was opened with"
        );
        let mode: String = sqlx::query_scalar("SELECT mode FROM runs WHERE id = ?")
            .bind(
                response["run_id"]
                    .as_i64()
                    .expect("the answer names the run"),
            )
            .fetch_one(&state.pool)
            .await
            .unwrap();
        assert_eq!(mode, "worktree");
    }

    // ----- kind, estimate and nesting -----

    fn code_body(caller: &str, name: &str, goal: &str, paths: &[&str]) -> Value {
        json!({
            "name": name,
            "goal": goal,
            "owned_paths": paths,
            "prompt": format!("Build {name}."),
            "layer": "core",
            "node_id": caller,
        })
    }

    fn with(mut body: Value, key: &str, value: Value) -> Value {
        body[key] = value;
        body
    }

    #[tokio::test]
    async fn siblings_with_no_base_start_together_up_to_max_live_branches() {
        let (state, app, caller, repo) = tree().await;
        std::fs::write(
            repo.path.join(".nucleos/workflow/speed.yaml"),
            "tree:\n  floor_gb: 0\n  max_live_branches: 2\n",
        )
        .unwrap();
        let mut queued = Vec::new();
        for name in ["one", "two", "three"] {
            let paths = format!("{name}/**");
            let body = code_body(&caller, name, &format!("Build {name}"), &[&paths]);
            let (status, answer) = post(&app, &uri(), body).await;
            assert_eq!(status, StatusCode::OK, "{answer:?}");
            queued.push(answer["queued"] == json!(true));
        }
        assert_eq!(queued, [false, false, true]);
        let job = job_of(&state).await;
        assert_eq!(job.manifest.extra["parallelism_possible"], 3);
    }

    #[tokio::test]
    async fn parallelism_possible_is_stored_in_manifest_extra() {
        let (state, app, caller, repo) = tree().await;
        std::fs::write(
            repo.path.join(".nucleos/workflow/speed.yaml"),
            "tree:\n  floor_gb: 0\n  max_live_branches: 4\n  chain_advice_min_branches: 2\n",
        )
        .unwrap();
        let (status, first) = post(&app, &uri(), body(&caller)).await;
        assert_eq!(status, StatusCode::OK, "{first:?}");
        assert_eq!(first["advice"], Value::Null);
        let (status, second) = post(&app, &uri(), dependent_body(&caller)).await;
        assert_eq!(status, StatusCode::OK, "{second:?}");
        assert_eq!(
            second["advice"],
            json!([
                "base notes owns no path of this part; confirm a real dependency or drop base",
                "plan is a pure chain of 2 parts, parallelism will be 1 with max_live_branches 4",
            ])
        );
        let job = job_of(&state).await;
        assert_eq!(job.manifest.extra["parallelism_possible"], 1);
    }

    async fn post_as(app: &Router, body: Value, scope: Scope) -> (StatusCode, Value) {
        let mut request = Request::builder()
            .method("POST")
            .uri(uri())
            .header("Content-Type", "application/json")
            .body(Body::from(body.to_string()))
            .unwrap();
        request.extensions_mut().insert(scope);
        let response = app.clone().oneshot(request).await.unwrap();
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        (
            status,
            serde_json::from_slice(&bytes).unwrap_or(Value::Null),
        )
    }

    async fn job_of(state: &AppState) -> crate::tree_job::store::TreeJob {
        crate::tree_job::store::load(&state.pool, TREE)
            .await
            .unwrap()
            .unwrap()
    }

    async fn kind_of(state: &AppState, node: &str) -> String {
        sqlx::query_scalar("SELECT kind FROM work_nodes WHERE id = ?")
            .bind(node)
            .fetch_one(&state.pool)
            .await
            .unwrap()
    }

    async fn descents(state: &AppState) -> i64 {
        sqlx::query_scalar("SELECT COUNT(*) FROM feed WHERE kind = 'work_tree_descent'")
            .fetch_one(&state.pool)
            .await
            .unwrap()
    }

    /// A stem orchestrator `api` owning `core/**`; returns the id of its node.
    async fn stem_orchestrator(app: &Router, caller: &str) -> String {
        let body = with(
            code_body(caller, "api", "Build the api", &["core/**"]),
            "kind",
            json!("orchestrator"),
        );
        let (status, response) =
            post(app, &uri(), with(body, "estimate_tokens", json!(400_000))).await;
        assert_eq!(status, StatusCode::OK, "{response:?}");
        response["node_id"].as_str().unwrap().to_owned()
    }

    fn nested_body(api_node: &str) -> Value {
        with(
            with(
                code_body(api_node, "api-x", "Build the x half", &["core/x/**"]),
                "kind",
                json!("orchestrator"),
            ),
            "estimate_tokens",
            json!(180_000),
        )
    }

    #[tokio::test]
    async fn a_start_without_kind_opens_a_leaf_exactly_as_before() {
        let (state, app, caller, _repo) = tree().await;
        let body = code_body(&caller, "api", "Build the api", &["core/**"]);

        let (status, response) = post(&app, &uri(), body).await;

        assert_eq!(status, StatusCode::OK, "{response:?}");
        assert_eq!(response["kind"], "leaf");
        assert_eq!(response["parent"], Value::Null);
        assert_eq!(response["degraded"], Value::Null);
        assert_eq!(response["depth"], 1);
        assert_eq!(
            kind_of(&state, response["node_id"].as_str().unwrap()).await,
            "leaf"
        );
        let job = job_of(&state).await;
        let branch = &job.manifest.branches["api"];
        assert_eq!(branch.parent, None);
        assert!(!branch.extra.contains_key("descent"));
        assert!(!branch.extra.contains_key("degraded"));
        assert_eq!(
            branch.extra["kind_reason"],
            "kind omitted: opened as a leaf"
        );
        assert_eq!(descents(&state).await, 0);
    }

    #[tokio::test]
    async fn an_orchestrator_start_opens_an_orchestrator_node_with_a_parentless_branch_at_the_stem()
    {
        let (state, app, caller, _repo) = tree().await;

        let api_node = stem_orchestrator(&app, &caller).await;

        assert_eq!(kind_of(&state, &api_node).await, "orchestrator");
        let job = job_of(&state).await;
        let branch = &job.manifest.branches["api"];
        assert_eq!(branch.parent, None, "the stem is not nested");
        assert_eq!(branch.extra["estimate_tokens"], 400_000);
        assert_eq!(branch.extra["descent"]["kind"], "orchestrator");
        assert_eq!(descents(&state).await, 1);
    }

    #[tokio::test]
    async fn a_nested_start_records_parent_depth_and_the_descent_reason() {
        let (state, app, caller, _repo) = tree().await;
        let api_node = stem_orchestrator(&app, &caller).await;

        let (status, response) = post(&app, &uri(), nested_body(&api_node)).await;

        assert_eq!(status, StatusCode::OK, "{response:?}");
        assert_eq!(response["kind"], "orchestrator");
        assert_eq!(response["parent"], "api");
        assert_eq!(response["depth"], 2);
        let job = job_of(&state).await;
        let child = &job.manifest.branches["api-x"];
        assert_eq!(child.parent.as_deref(), Some("api"));
        assert_eq!(
            child.extra["descent"]["reason"],
            "piece api-x estimated 180000 tokens > leaf_budget 120000"
        );
        assert_eq!(child.extra["descent"]["depth"], 2);
        assert_eq!(
            kind_of(&state, response["node_id"].as_str().unwrap()).await,
            "orchestrator"
        );
    }

    #[tokio::test]
    async fn a_nested_start_replayed_adds_one_node_and_one_descent() {
        let (state, app, caller, _repo) = tree().await;
        let api_node = stem_orchestrator(&app, &caller).await;
        let first = post(&app, &uri(), nested_body(&api_node)).await;
        assert_eq!(first.0, StatusCode::OK, "{:?}", first.1);
        let nodes = count(&state, "work_nodes").await;
        let runs = count(&state, "runs").await;
        let lines = descents(&state).await;

        let second = post(&app, &uri(), nested_body(&api_node)).await;

        assert_eq!(second.0, StatusCode::OK, "{:?}", second.1);
        assert_eq!(second.1["node_id"], first.1["node_id"]);
        assert_eq!(second.1["replayed"], true);
        assert_eq!(second.1["kind"], "orchestrator");
        assert_eq!(count(&state, "work_nodes").await, nodes);
        assert_eq!(count(&state, "runs").await, runs);
        assert_eq!(descents(&state).await, lines, "no second descent line");
        let job = job_of(&state).await;
        assert_eq!(
            crate::tree_job::nesting::children(&job.manifest, "api").len(),
            1
        );
    }

    #[tokio::test]
    async fn a_disk_queued_nested_start_keeps_kind_estimate_and_parent_when_the_driver_retries_it()
    {
        let (state, app, caller, _repo) = tree().await;
        let api_node = stem_orchestrator(&app, &caller).await;
        let pending = PendingStart {
            caller: &api_node,
            goal: "Build the x half",
            prompt: "Build api-x.",
            paths: &["core/x/**".to_owned()],
            pointers: &[],
            layer: "core",
            base: None,
            base_reason: None,
            waits_for_base: Some("api"),
            congestion: false,
            kind: Kind::Orchestrator,
            estimate: Some(180_000),
            parent: Some("api"),
        };
        remember_pending_start(&state, TREE, "api-x", &pending)
            .await
            .unwrap();
        let record = job_of(&state).await.manifest.extra["pending_starts"]["api-x"].clone();
        assert_eq!(record["kind"], "orchestrator");
        assert_eq!(record["estimate_tokens"], 180_000);
        assert_eq!(record["parent"], "api");

        let started = start_pending(&state, TREE, "api-x", &record).await.unwrap();

        assert_eq!(started["kind"], "orchestrator");
        assert_eq!(started["parent"], "api");
        let job = job_of(&state).await;
        let child = &job.manifest.branches["api-x"];
        assert_eq!(child.parent.as_deref(), Some("api"));
        assert_eq!(child.extra["estimate_tokens"], 180_000);
        assert_eq!(
            kind_of(&state, started["node_id"].as_str().unwrap()).await,
            "orchestrator"
        );
    }

    #[tokio::test]
    async fn a_nested_leaf_with_a_repeated_ancestor_goal_is_409_but_an_orchestrator_degrades_to_a_leaf()
     {
        let (state, app, caller, _repo) = tree().await;
        let api_node = stem_orchestrator(&app, &caller).await;
        let repeated = |name: &str, kind: &str| {
            with(
                with(
                    code_body(&api_node, name, "Build the api", &["core/y/**"]),
                    "kind",
                    json!(kind),
                ),
                "estimate_tokens",
                json!(500_000),
            )
        };

        let (status, refused) = post(&app, &uri(), repeated("api-leaf", "leaf")).await;
        assert_eq!(status, StatusCode::CONFLICT, "{refused:?}");
        assert!(refused.to_string().contains("repeated goal"), "{refused:?}");

        let (status, degraded) = post(&app, &uri(), repeated("api-orch", "orchestrator")).await;
        assert_eq!(status, StatusCode::OK, "{degraded:?}");
        assert_eq!(degraded["kind"], "leaf");
        assert!(
            degraded["degraded"]
                .as_str()
                .unwrap()
                .contains("repeated goal")
        );
        assert_eq!(
            kind_of(&state, degraded["node_id"].as_str().unwrap()).await,
            "leaf"
        );
        let job = job_of(&state).await;
        let branch = &job.manifest.branches["api-orch"];
        assert!(
            branch.extra["degraded"]
                .as_str()
                .unwrap()
                .contains("repeated goal")
        );
        assert_eq!(branch.extra["descent"]["kind"], "leaf");
    }

    /// Inserts a running node of the tree, to stand where a deep tree would put one.
    async fn deep_node(state: &AppState, root: &str, id: &str, depth: i64) {
        sqlx::query(
            "INSERT INTO work_nodes (id, root_id, parent_id, depth, kind, title, goal, status, \
             owned_paths, created_at, updated_at) \
             VALUES (?, ?, ?, ?, 'orchestrator', ?, ?, 'running', '[\"core/**\"]', \
             '2026-11-08T10:00:00+00:00', '2026-11-08T10:00:00+00:00')",
        )
        .bind(id)
        .bind(root)
        .bind(root)
        .bind(depth)
        .bind(id)
        .bind(format!("goal of {id}"))
        .execute(&state.pool)
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn a_child_at_depth_seven_is_409() {
        let (state, app, caller, repo) = tree().await;
        std::fs::write(
            repo.path.join(".nucleos/workflow/speed.yaml"),
            "tree:\n  floor_gb: 0\nnodes:\n  max_depth: 6\n",
        )
        .unwrap();
        deep_node(&state, &caller, "deep-6", 6).await;
        deep_node(&state, &caller, "deep-5", 5).await;
        let nodes = count(&state, "work_nodes").await;

        let (status, refused) = post(
            &app,
            &uri(),
            code_body("deep-6", "too-deep", "Too deep", &["core/z/**"]),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "{refused:?}");
        assert!(refused.to_string().contains("depth 7"), "{refused:?}");
        assert_eq!(count(&state, "work_nodes").await, nodes);

        // At depth 6 an orchestrator is asked for and a leaf is made.
        let body = with(
            with(
                code_body("deep-5", "last-level", "Last level", &["core/y/**"]),
                "kind",
                json!("orchestrator"),
            ),
            "estimate_tokens",
            json!(900_000),
        );
        let (status, last) = post(&app, &uri(), body).await;
        assert_eq!(status, StatusCode::OK, "{last:?}");
        assert_eq!(last["kind"], "leaf");
        assert_eq!(last["depth"], 6);
        assert!(last["degraded"].as_str().unwrap().contains("depth 6"));
    }

    #[tokio::test]
    async fn estimate_zero_negative_and_unknown_kind_are_422() {
        let (state, app, caller, _repo) = tree().await;
        let nodes = count(&state, "work_nodes").await;
        let base = code_body(&caller, "api", "Build the api", &["core/**"]);
        for (key, value) in [
            ("estimate_tokens", json!(0)),
            ("estimate_tokens", json!(-5)),
            ("kind", json!("branch")),
        ] {
            let (status, refused) = post(&app, &uri(), with(base.clone(), key, value)).await;
            assert_eq!(
                status,
                StatusCode::UNPROCESSABLE_ENTITY,
                "{key}: {refused:?}"
            );
        }
        assert_eq!(count(&state, "work_nodes").await, nodes);
    }

    #[tokio::test]
    async fn a_run_bound_caller_cannot_start_branches_for_another_node() {
        let (state, app, caller, repo) = tree().await;
        // The two successful starts at the end would be the fifth live branch under the default
        // limit of four; this test is about who may start, not about that limit.
        std::fs::write(
            repo.path.join(".nucleos/workflow/speed.yaml"),
            "tree:\n  floor_gb: 0\n  max_live_branches: 12\n  max_live_leaves: 12\n",
        )
        .unwrap();
        let api_node = stem_orchestrator(&app, &caller).await;
        let (status, web) = post(
            &app,
            &uri(),
            code_body(&caller, "web", "Build the web", &["web/**"]),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{web:?}");
        let web_node = web["node_id"].as_str().unwrap().to_owned();
        sqlx::query("UPDATE work_nodes SET run_id = '4242' WHERE id = ?")
            .bind(&api_node)
            .execute(&state.pool)
            .await
            .unwrap();
        let nodes = count(&state, "work_nodes").await;

        // The root and a sibling are not the node the run is bound to.
        for other in [caller.as_str(), web_node.as_str()] {
            let body = code_body(other, "stolen", "Not mine", &["core/s/**"]);
            let (status, refused) = post_as(&app, body, Scope::Run(4242)).await;
            assert_eq!(status, StatusCode::FORBIDDEN, "{other}: {refused:?}");
            assert!(
                refused.to_string().contains("only its own children"),
                "{refused:?}"
            );
        }
        assert_eq!(count(&state, "work_nodes").await, nodes);

        // Its own node is fine, and so is the control token for any node of the tree.
        let own = code_body(&api_node, "api-own", "Build the own half", &["core/o/**"]);
        let (status, ok) = post_as(&app, own, Scope::Run(4242)).await;
        assert_eq!(status, StatusCode::OK, "{ok:?}");
        let (status, ok) = post_as(
            &app,
            code_body(&web_node, "web-child", "Build the web child", &["web/c/**"]),
            Scope::Control,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{ok:?}");
    }

    #[tokio::test]
    async fn a_leaf_run_cannot_start_branches_and_the_refusal_is_recorded() {
        let (state, app, caller, _repo) = tree().await;
        let (status, web) = post(
            &app,
            &uri(),
            code_body(&caller, "web", "Build the web", &["web/**"]),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{web:?}");
        let leaf = web["node_id"].as_str().unwrap().to_owned();
        assert_eq!(kind_of(&state, &leaf).await, work_nodes::KIND_LEAF);
        sqlx::query("UPDATE work_nodes SET run_id = '4343' WHERE id = ?")
            .bind(&leaf)
            .execute(&state.pool)
            .await
            .unwrap();
        let nodes = count(&state, "work_nodes").await;

        let body = code_body(&leaf, "web-child", "Too big for a leaf", &["web/c/**"]);
        let (status, refused) = post_as(&app, body, Scope::Run(4343)).await;

        assert_eq!(status, StatusCode::FORBIDDEN, "{refused:?}");
        assert!(
            refused
                .to_string()
                .contains("a leaf does not open branches"),
            "{refused:?}"
        );
        assert_eq!(count(&state, "work_nodes").await, nodes);
        let job = job_of(&state).await;
        let last = job.manifest.extra[start_log::REFUSALS_KEY]
            .as_array()
            .unwrap()
            .last()
            .unwrap()
            .clone();
        assert_eq!(last["branch"], "web-child");
        assert_eq!(last["status"], 403);
        assert!(
            last["reason"].as_str().unwrap().contains("leaf budget"),
            "{last:?}"
        );

        // The control token still opens under any node of the tree, a leaf included.
        let body = code_body(&leaf, "web-ok", "Opened by the owner", &["web/o/**"]);
        let (status, ok) = post_as(&app, body, Scope::Control).await;
        assert_eq!(status, StatusCode::OK, "{ok:?}");
    }

    #[tokio::test]
    async fn a_refused_start_leaves_a_recorded_refusal_naming_the_reason() {
        let (state, app, caller, _repo) = tree().await;
        let (status, _) = post(
            &app,
            &uri(),
            code_body(&caller, "a", "Build a", &["core/**"]),
        )
        .await;
        assert_eq!(status, StatusCode::OK);

        let (status, refused) = post(
            &app,
            &uri(),
            code_body(&caller, "b", "Build b", &["core/**"]),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "{refused:?}");

        let job = job_of(&state).await;
        let list = job.manifest.extra[start_log::REFUSALS_KEY]
            .as_array()
            .unwrap();
        let last = list.last().unwrap();
        assert_eq!(last["job"], TREE);
        assert_eq!(last["branch"], "b");
        assert_eq!(last["status"], 409);
        assert!(
            last["reason"].as_str().unwrap().contains("overlap"),
            "{last:?}"
        );
    }

    #[tokio::test]
    async fn the_estimate_survives_a_reload_of_the_manifest() {
        let (state, app, caller, _repo) = tree().await;
        let body = with(
            code_body(&caller, "api", "Build the api", &["core/**"]),
            "estimate_tokens",
            json!(50_000),
        );
        let (status, response) = post(&app, &uri(), body).await;
        assert_eq!(status, StatusCode::OK, "{response:?}");

        let job = job_of(&state).await;
        let text = serde_json::to_string(&job.manifest).unwrap();
        let reloaded: crate::tree_job::model::Manifest = serde_json::from_str(&text).unwrap();

        assert_eq!(reloaded.branches["api"].extra["estimate_tokens"], 50_000);
        assert_eq!(
            job.manifest.branches["api"].extra["estimate_tokens"],
            50_000
        );
    }

    // ----- refused starts leave nothing; their leftovers are replaced -----

    /// Adds branch `name` owning `paths` as `caller` (or as nobody), then opens its worktree: what a
    /// start refused at step 3 left behind, an open branch with no node.
    async fn ghost(
        state: &AppState,
        app: &Router,
        caller: Option<&str>,
        name: &str,
        paths: &[&str],
    ) {
        let mut add = json!({ "name": name, "paths": paths, "layer": "core" });
        if let Some(caller) = caller {
            add["caller"] = json!(caller);
        }
        let added = post(app, &format!("/trees/{TREE}/branches"), add).await;
        assert_eq!(added.0, StatusCode::OK, "{:?}", added.1);
        let opener = open::routes().with_state(state.clone());
        let opened = post(
            &opener,
            &format!("/trees/{TREE}/branches/{name}/open"),
            json!({}),
        )
        .await;
        assert_eq!(opened.0, StatusCode::OK, "{:?}", opened.1);
        let branch = job_of(state).await.manifest.branches[name].clone();
        assert_eq!(branch.state, "open");
        assert!(branch.node_id.is_none());
    }

    #[tokio::test]
    async fn a_start_refused_for_an_absolute_owned_path_writes_nothing_to_the_manifest() {
        let (state, app, caller, repo) = tree().await;
        let nodes = count(&state, "work_nodes").await;
        let absolute = "C:/Users/someone/.nucleos/projects/p/specs/x.md";

        let (status, refused) = post(
            &app,
            &uri(),
            code_body(
                &caller,
                "note-core",
                "Build the notes",
                &["core/notes/**", absolute],
            ),
        )
        .await;

        assert_eq!(status, StatusCode::BAD_REQUEST, "{refused:?}");
        let error = refused["error"].as_str().unwrap();
        assert!(error.contains("state_dir"), "{error}");
        let job = job_of(&state).await;
        assert!(!job.manifest.branches.contains_key("note-core"));
        assert!(!job.manifest.extra.contains_key("pending_starts"));
        assert_eq!(count(&state, "work_nodes").await, nodes);
        assert!(
            open::worktree_path(&repo.path, TREE, "note-core")
                .symlink_metadata()
                .is_err(),
            "no worktree was opened"
        );

        // The same name, and another name over the same paths, start as if nothing had happened.
        let (status, started) = post(
            &app,
            &uri(),
            code_body(&caller, "note-core", "Build the notes", &["core/notes/**"]),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{started:?}");
        assert!(started["node_id"].is_string(), "{started:?}");
    }

    #[tokio::test]
    async fn an_open_branch_with_no_node_is_replaced_by_a_new_start_of_the_same_caller() {
        let (state, app, caller, repo) = tree().await;
        ghost(
            &state,
            &app,
            Some(&caller),
            "note-core",
            &["core/notes/**", "x/**"],
        )
        .await;

        let (status, started) = post(
            &app,
            &uri(),
            code_body(&caller, "note-core", "Build the notes", &["core/notes/**"]),
        )
        .await;

        assert_eq!(status, StatusCode::OK, "{started:?}");
        let branch = job_of(&state).await.manifest.branches["note-core"].clone();
        assert_eq!(branch.paths, vec!["core/notes/**".to_owned()]);
        assert_eq!(branch.node_id.as_deref(), started["node_id"].as_str());
        assert!(
            open::worktree_path(&repo.path, TREE, "note-core")
                .symlink_metadata()
                .is_ok(),
            "the new start opened its own worktree"
        );
    }

    #[tokio::test]
    async fn an_overlapping_open_branch_with_no_node_is_dropped_for_a_new_name() {
        let (state, app, caller, _repo) = tree().await;
        // Written before branches recorded their caller: the stem-level caller is the root.
        ghost(&state, &app, None, "note-core", &["core/notes/**"]).await;

        let (status, started) = post(
            &app,
            &uri(),
            code_body(&caller, "notes", "Build the notes", &["core/notes/**"]),
        )
        .await;

        assert_eq!(status, StatusCode::OK, "{started:?}");
        let job = job_of(&state).await;
        assert_eq!(job.manifest.branches["note-core"].state, "dropped");
        assert!(
            job.manifest.branches["note-core"].extra["drop_reason"]
                .as_str()
                .unwrap()
                .contains("notes")
        );
        assert!(job.manifest.branches["notes"].node_id.is_some());
    }

    /// A node opened for a branch that was dropped before it was bound to it stays `running`, but
    /// it holds no paths: a new sibling may start on the same ones.
    #[tokio::test]
    async fn a_node_of_a_branch_dropped_before_binding_stops_holding_its_paths() {
        let (state, app, caller, _repo) = tree().await;
        ghost(&state, &app, Some(&caller), "first", &["core/first/**"]).await;
        // The node an earlier start opened (step 3) before its binding (step 4) failed.
        let leaked = work_nodes::open_linked(
            &state.pool,
            None,
            &NodeLimits::default(),
            &OpenArgs {
                parent_id: Some(caller.clone()),
                kind: "leaf".to_owned(),
                title: "first".to_owned(),
                goal: "Build it".to_owned(),
                owned_paths: vec!["core/first/**".to_owned()],
                ..OpenArgs::default()
            },
            work_nodes::OpenLinks::default(),
        )
        .await
        .unwrap();
        // The branch is dropped while still unbound. (A start's own ghost sweep would keep it, as
        // it keeps a branch whose node a crashed start made: that node is found again, not leaked.)
        let mut job = job_of(&state).await;
        job.manifest.branches.get_mut("first").unwrap().state = "dropped".to_owned();
        crate::tree_job::store::update(&state.pool, &job)
            .await
            .unwrap();

        let (status, started) = post(
            &app,
            &uri(),
            code_body(&caller, "second", "Build it", &["core/first/**"]),
        )
        .await;

        assert_eq!(status, StatusCode::OK, "{started:?}");
        let job = job_of(&state).await;
        assert_eq!(job.manifest.branches["first"].state, "dropped");
        assert!(job.manifest.branches["first"].node_id.is_none());
        assert_ne!(started["node_id"].as_str(), Some(leaked.id.as_str()));
    }

    /// A tree with room for one leaf (the root is no leaf and takes no slot), so a single leftover fills it.
    async fn one_slot_tree() -> (AppState, Router, String, Repo) {
        let (state, app, caller, repo) = tree().await;
        std::fs::write(
            repo.path.join(".nucleos/workflow/speed.yaml"),
            "tree:\n  floor_gb: 0\n  max_live_branches: 2\n  max_live_leaves: 12\n",
        )
        .unwrap();
        (state, app, caller, repo)
    }

    /// A start of `name` refused at its node, after its branch was opened.
    async fn refused_after_open(state: &AppState, app: &Router, caller: &str, name: &str) {
        sqlx::query(
            "CREATE TRIGGER refuse_nodes BEFORE INSERT ON work_nodes \
             BEGIN SELECT RAISE(ABORT, 'no node'); END",
        )
        .execute(&state.pool)
        .await
        .unwrap();
        let (status, refused) = post(
            app,
            &uri(),
            code_body(caller, name, "Build it", &["core/first/**"]),
        )
        .await;
        assert!(!status.is_success(), "{refused:?}");
        sqlx::query("DROP TRIGGER refuse_nodes")
            .execute(&state.pool)
            .await
            .unwrap();
        let branch = job_of(state).await.manifest.branches[name].clone();
        assert_eq!(branch.state, "open");
        assert!(branch.node_id.is_none());
    }

    #[tokio::test]
    async fn an_unrelated_refused_start_does_not_fill_the_tree_cap() {
        let (state, app, caller, repo) = one_slot_tree().await;
        refused_after_open(&state, &app, &caller, "first").await;

        let (status, started) = post(
            &app,
            &uri(),
            code_body(&caller, "second", "Build it", &["core/second/**"]),
        )
        .await;

        assert_eq!(status, StatusCode::OK, "{started:?}");
        assert!(started["node_id"].is_string(), "{started:?}");
        let job = job_of(&state).await;
        assert!(!job.manifest.branches.contains_key("first"));
        assert!(
            open::worktree_path(&repo.path, TREE, "first")
                .symlink_metadata()
                .is_err()
        );
    }

    #[tokio::test]
    async fn a_refused_start_replays_under_a_full_tree_cap() {
        let (state, app, caller, _repo) = one_slot_tree().await;
        refused_after_open(&state, &app, &caller, "first").await;

        let (status, started) = post(
            &app,
            &uri(),
            code_body(&caller, "first", "Build it", &["core/first/**"]),
        )
        .await;

        assert_eq!(status, StatusCode::OK, "{started:?}");
        assert!(started["node_id"].is_string(), "{started:?}");
    }

    /// An open branch with no node and no refusal may be a start still in flight.
    #[tokio::test]
    async fn an_open_branch_not_refused_keeps_its_slot() {
        let (state, app, caller, repo) = one_slot_tree().await;
        ghost(&state, &app, Some(&caller), "first", &["core/first/**"]).await;
        // Once "first" exists the root only waits on its children and holds no slot, so the ghost
        // alone must fill the cap: narrow it to one now (before, the root alone would fill it).
        std::fs::write(
            repo.path.join(".nucleos/workflow/speed.yaml"),
            "tree:\n  floor_gb: 0\n  max_live_branches: 1\n  max_live_leaves: 12\n",
        )
        .unwrap();

        let (status, refused) = post(
            &app,
            &uri(),
            code_body(&caller, "second", "Build it", &["core/second/**"]),
        )
        .await;

        // The per-tree cap is a wait: the start is queued, not refused, and the slot stays held.
        assert_eq!(status, StatusCode::OK, "{refused:?}");
        assert_eq!(refused["pending"], true, "{refused:?}");
        assert!(refused.to_string().contains("max_live_branches"));
        let job = job_of(&state).await;
        assert!(job.manifest.branches.contains_key("first"));
        assert!(!job.manifest.branches.contains_key("second"));
    }

    /// A one-slot tree whose slot a building branch holds, with `first` queued on `core/a/**`.
    async fn full_tree_with_a_pending_start() -> (AppState, Router, String, Repo) {
        let (state, app, caller, repo) = one_slot_tree().await;
        std::fs::write(
            repo.path.join(".nucleos/workflow/speed.yaml"),
            "tree:\n  floor_gb: 0\n  max_live_branches: 1\n  max_live_leaves: 12\n",
        )
        .unwrap();
        let mut job = job_of(&state).await;
        let mut filler = crate::tree_job::model::Branch::new("filler", &[], "core", None);
        filler.state = "building".to_owned();
        job.manifest.branches.insert("filler".to_owned(), filler);
        crate::tree_job::store::update(&state.pool, &job)
            .await
            .unwrap();
        let body = code_body(&caller, "first", "Build it", &["core/a/**"]);
        let (status, queued) = post(&app, &uri(), body).await;
        assert_eq!(status, StatusCode::OK, "{queued:?}");
        assert_eq!(queued["pending"], true, "{queued:?}");
        (state, app, caller, repo)
    }

    #[tokio::test]
    async fn a_start_overlapping_a_pending_one_is_refused_and_not_stored() {
        let (state, app, caller, _repo) = full_tree_with_a_pending_start().await;
        let before = job_of(&state).await.manifest.extra["pending_starts"].clone();

        let body = code_body(&caller, "again", "Build it anew", &["core/a/x/**"]);
        let (status, refused) = post(&app, &uri(), body).await;

        assert_eq!(status, StatusCode::CONFLICT, "{refused:?}");
        let error = refused["error"].as_str().unwrap();
        assert!(error.contains("pending start first"), "{error}");
        assert!(error.contains("already queued"), "{error}");
        assert!(refused.get("waitable").is_none(), "{refused:?}");
        assert!(refused.get("reasons").is_none(), "{refused:?}");
        let job = job_of(&state).await;
        assert_eq!(job.manifest.extra["pending_starts"], before);
        assert!(!job.manifest.branches.contains_key("again"));

        // The write asks again, for a start that passed the route before `first` was stored.
        let paths = ["core/a/**".to_owned()];
        let late = PendingStart {
            caller: &caller,
            goal: "Build it anew",
            prompt: "Do not run.",
            paths: &paths,
            pointers: &[],
            layer: "core",
            base: None,
            base_reason: None,
            waits_for_base: None,
            congestion: true,
            kind: Kind::Leaf,
            estimate: None,
            parent: None,
        };
        let (status, _) = remember_pending_start(&state, TREE, "late", &late)
            .await
            .unwrap_err();
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(
            job_of(&state).await.manifest.extra["pending_starts"],
            before
        );
    }

    #[tokio::test]
    async fn a_start_disjoint_from_a_pending_one_still_queues() {
        let (state, app, caller, _repo) = full_tree_with_a_pending_start().await;

        let body = code_body(&caller, "second", "Build the other", &["core/b/**"]);
        let (status, queued) = post(&app, &uri(), body).await;

        assert_eq!(status, StatusCode::OK, "{queued:?}");
        assert_eq!(queued["pending"], true, "{queued:?}");
        assert!(job_of(&state).await.manifest.extra["pending_starts"]["second"].is_object());
    }

    #[tokio::test]
    async fn a_repeated_pending_start_still_answers_pending() {
        let (_state, app, caller, _repo) = full_tree_with_a_pending_start().await;

        let body = code_body(&caller, "first", "Build it", &["core/a/**"]);
        let (status, queued) = post(&app, &uri(), body).await;

        assert_eq!(status, StatusCode::OK, "{queued:?}");
        assert_eq!(queued["pending"], true, "{queued:?}");
    }

    /// Trees that already hold two overlapping records must not have each block the other.
    #[tokio::test]
    async fn a_replay_is_not_refused_for_another_overlapping_pending_start() {
        let (state, _app, _caller, _repo) = full_tree_with_a_pending_start().await;
        let mut job = job_of(&state).await;
        let record = job.manifest.extra["pending_starts"]["first"].clone();
        job.manifest.extra.get_mut("pending_starts").unwrap()["twin"] = record.clone();
        job.manifest.branches.get_mut("filler").unwrap().state = "dropped".to_owned();
        crate::tree_job::store::update(&state.pool, &job)
            .await
            .unwrap();

        start_pending(&state, TREE, "first", &record).await.unwrap();

        let job = job_of(&state).await;
        assert!(job.manifest.branches["first"].node_id.is_some());
    }

    #[tokio::test]
    async fn a_branch_with_a_node_or_another_caller_is_no_ghost() {
        let (state, _app, caller, _repo) = tree().await;
        let mut job = job_of(&state).await;
        let mut open_branch = crate::tree_job::model::Branch::new("b", &[], "core", None);
        open_branch.state = "open".to_owned();
        open_branch
            .extra
            .insert(START_CALLER_KEY.to_owned(), json!(caller));
        job.manifest
            .branches
            .insert("b".to_owned(), open_branch.clone());

        assert!(is_ghost_of(&job, &open_branch, &caller));
        assert!(!is_ghost_of(&job, &open_branch, "someone-else"));

        let mut bound = open_branch.clone();
        bound.node_id = Some("n".to_owned());
        assert!(!is_ghost_of(&job, &bound, &caller));

        let mut building = open_branch.clone();
        building.state = "building".to_owned();
        assert!(!is_ghost_of(&job, &building, &caller));

        // A queued branch counts only with a recorded caller and no pending record.
        let mut queued = crate::tree_job::model::Branch::new("b", &[], "core", None);
        assert!(!is_ghost_of(&job, &queued, &caller));
        queued
            .extra
            .insert(START_CALLER_KEY.to_owned(), json!(caller));
        assert!(is_ghost_of(&job, &queued, &caller));
        job.manifest.extra.insert(
            "pending_starts".to_owned(),
            json!({ "b": { "caller": caller } }),
        );
        assert!(!is_ghost_of(&job, &queued, &caller));
        assert!(!is_ghost_of(&job, &open_branch, &caller));
    }
}
