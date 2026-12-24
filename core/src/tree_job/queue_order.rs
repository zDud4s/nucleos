//! The owner-reorderable queue of waiting trees. A tree may carry an owner rank in its manifest
//! (`extra["queue_rank"]`, a signed integer, lower = earlier). `pending_order` sorts by
//! `(!vip, rank, launch time, ...)`, so a rank reorders trees only inside their own lane: it never
//! lets a non-VIP tree pass a VIP one, and it only matters to work that waits for a slot: a running
//! tree or branch is never preempted, paused or stopped by it.
//!
//! This module lists the waiting trees of a project in start order and moves one of them
//! (`front`, `back` or an explicit rank). Both routes are OWNER-LEVEL: they are in no `auth.rs`
//! table and `auth::tree_run_admits` does not name them, so a tree-run key is refused (403).
//!
//! `GET /trees/queue[?project_root=...]` and `POST /trees/{id}/queue_move` with `{"to": ...}`.

use axum::extract::rejection::JsonRejection;
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sqlx::SqlitePool;

use super::http::{Refusal, job_lock, refuse};
use super::model::{JOB_TERMINAL_STATE, Manifest};
use super::pending_start::fifo_order;
use super::root::ROOT_START_KEY;
use super::slots::{is_vip, normalize_root};
use super::store::{self, TreeJob};
use crate::state::AppState;

/// The manifest key of the owner rank.
pub(super) const RANK_KEY: &str = "queue_rank";
/// The rank an unranked tree sorts by: ranked trees go first, and a tree moved to the back goes
/// past it, so "back" stays behind every unranked tree of its lane.
pub(super) const UNRANKED: i64 = i64::MAX / 2;
/// The reason shown for a waiting tree whose records carry none.
const DEFAULT_REASON: &str = "waiting";

/// Where a tree is moved to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Move {
    Front,
    Back,
    Rank(i64),
}

impl Move {
    /// PURE: `"front"`, `"back"` or a whole number; anything else is refused with the reason.
    pub(super) fn parse(to: &Value) -> Result<Move, String> {
        match to {
            Value::String(text) if text == "front" => Ok(Move::Front),
            Value::String(text) if text == "back" => Ok(Move::Back),
            other => other
                .as_i64()
                .map(Move::Rank)
                .ok_or_else(|| "to must be \"front\", \"back\" or an integer rank".to_owned()),
        }
    }
}

/// Why a move or a listing failed.
#[derive(Debug)]
pub(super) enum QueueError {
    NotFound(String),
    NotWaiting(String),
    Storage(String),
}

impl std::fmt::Display for QueueError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            QueueError::NotFound(id) => write!(f, "no tree {id}"),
            QueueError::NotWaiting(id) => write!(
                f,
                "tree {id} is not waiting to start (no queued or pending start); only waiting \
                 trees can be moved"
            ),
            QueueError::Storage(error) => write!(f, "storage error: {error}"),
        }
    }
}

/// One waiting tree in start order.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(super) struct QueueEntry {
    pub id: String,
    /// `"vip"` or `"normal"`.
    pub lane: &'static str,
    pub rank: Option<i64>,
    /// The recorded waiting reason of the first held start, else `"waiting"`.
    pub reason: String,
    pub project_root: String,
}

/// PURE: the owner rank of a manifest, if any.
pub(super) fn rank_of(manifest: &Manifest) -> Option<i64> {
    manifest.extra.get(RANK_KEY).and_then(Value::as_i64)
}

/// PURE: the rank a manifest sorts by (unranked sorts after every ordinary rank).
pub(super) fn sort_rank(manifest: &Manifest) -> i64 {
    rank_of(manifest).unwrap_or(UNRANKED)
}

/// PURE: the record of a root start that waits (an admission refusal or a busy database). The root
/// branch of a refused start is dropped, so only this record says the tree waits.
fn waiting_root(manifest: &Manifest) -> Option<&Value> {
    manifest
        .extra
        .get(ROOT_START_KEY)
        .filter(|record| record["wait"].as_bool() == Some(true))
}

/// PURE: whether the tree has a pending start, a `queued` branch or a waiting root start.
pub(super) fn is_waiting(manifest: &Manifest) -> bool {
    let pending = manifest
        .extra
        .get("pending_starts")
        .and_then(Value::as_object)
        .is_some_and(|records| !records.is_empty());
    pending
        || waiting_root(manifest).is_some()
        || manifest.branches.values().any(|b| b.state == "queued")
}

/// PURE: the refusal of a waiting root start, else the recorded reason of the first held start,
/// else `"waiting"`.
fn waiting_reason(manifest: &Manifest) -> String {
    waiting_root(manifest)
        .and_then(|record| record["error"].as_str().map(str::to_owned))
        .or_else(|| {
            manifest
                .extra
                .get("pending_starts")
                .and_then(Value::as_object)
                .and_then(|records| {
                    fifo_order(records)
                        .into_iter()
                        .find_map(|(_, record)| record["reason"].as_str().map(str::to_owned))
                })
        })
        .unwrap_or_else(|| DEFAULT_REASON.to_owned())
}

/// PURE: the waiting trees of `jobs` (of one project when `root` is given) in start order: VIP
/// lane first, then owner rank, then launch time and id.
pub(super) fn order(jobs: &[TreeJob], root: Option<&str>) -> Vec<QueueEntry> {
    let wanted = root.map(normalize_root);
    let mut waiting: Vec<&TreeJob> = jobs
        .iter()
        .filter(|job| job.state != JOB_TERMINAL_STATE && is_waiting(&job.manifest))
        .filter(|job| {
            wanted
                .as_ref()
                .is_none_or(|root| *root == normalize_root(&job.manifest.project_root))
        })
        .collect();
    waiting.sort_by(|a, b| {
        let key = |job: &TreeJob| {
            (
                normalize_root(&job.manifest.project_root),
                !is_vip(&job.manifest),
                sort_rank(&job.manifest),
                job.created_at.clone(),
                job.id.clone(),
            )
        };
        key(a).cmp(&key(b))
    });
    waiting
        .into_iter()
        .map(|job| QueueEntry {
            id: job.id.clone(),
            lane: if is_vip(&job.manifest) {
                "vip"
            } else {
                "normal"
            },
            rank: rank_of(&job.manifest),
            reason: waiting_reason(&job.manifest),
            project_root: job.manifest.project_root.clone(),
        })
        .collect()
}

/// PURE: the rank `mover` gets for `to` among `jobs`. Front is one before the lowest rank of the
/// project's other trees (or -1 with none); back is past every unranked tree and every rank of its
/// own lane, so it ends up last of the lane.
pub(super) fn target_rank(jobs: &[TreeJob], mover: &TreeJob, to: Move) -> i64 {
    let root = normalize_root(&mover.manifest.project_root);
    let vip = is_vip(&mover.manifest);
    let others = || {
        jobs.iter().filter(|job| {
            job.id != mover.id
                && job.state != JOB_TERMINAL_STATE
                && normalize_root(&job.manifest.project_root) == root
        })
    };
    match to {
        Move::Rank(rank) => rank,
        Move::Front => others()
            .filter_map(|job| rank_of(&job.manifest))
            .min()
            .map_or(-1, |lowest| lowest.min(UNRANKED).saturating_sub(1)),
        Move::Back => others()
            .filter(|job| is_vip(&job.manifest) == vip)
            .filter_map(|job| rank_of(&job.manifest))
            .max()
            .map_or(UNRANKED, |highest| highest.max(UNRANKED))
            .saturating_add(1),
    }
}

/// Sets the launch rank of a tree about to be saved: with `front`, the tree goes ahead of every
/// ranked tree of its project; without it nothing changes.
pub(super) async fn set_launch_rank(pool: &SqlitePool, job: &mut TreeJob, front: bool) {
    if !front {
        return;
    }
    // A storage error leaves the tree unranked: the launch must not fail on a courtesy.
    let Ok(jobs) = store::list_non_terminal(pool).await else {
        return;
    };
    let rank = target_rank(&jobs, job, Move::Front);
    job.manifest.extra.insert(RANK_KEY.to_owned(), json!(rank));
}

/// The waiting trees in start order, of one project when `root` is given.
pub(super) async fn list(
    pool: &SqlitePool,
    root: Option<&str>,
) -> Result<Vec<QueueEntry>, QueueError> {
    let jobs = store::list_non_terminal(pool)
        .await
        .map_err(|e| QueueError::Storage(e.to_string()))?;
    Ok(order(&jobs, root))
}

/// Moves a waiting tree and answers the rank it now has. Only the tree's own manifest is written;
/// a running tree or branch is never touched, and a tree that waits for nothing is refused.
pub(super) async fn move_to(pool: &SqlitePool, id: &str, to: Move) -> Result<i64, QueueError> {
    let lock = job_lock(id);
    let _guard = lock.lock().await;
    let storage = |e: store::StoreError| QueueError::Storage(e.to_string());
    let mut job = store::load(pool, id)
        .await
        .map_err(storage)?
        .ok_or_else(|| QueueError::NotFound(id.to_owned()))?;
    if job.state == JOB_TERMINAL_STATE || !is_waiting(&job.manifest) {
        return Err(QueueError::NotWaiting(id.to_owned()));
    }
    let jobs = store::list_non_terminal(pool).await.map_err(storage)?;
    let rank = target_rank(&jobs, &job, to);
    job.manifest.extra.insert(RANK_KEY.to_owned(), json!(rank));
    store::update(pool, &job).await.map_err(storage)?;
    Ok(rank)
}

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/trees/queue", get(get_queue))
        .route("/trees/{id}/queue_move", post(post_queue_move))
}

#[derive(Deserialize)]
struct QueueQuery {
    project_root: Option<String>,
}

#[derive(Deserialize)]
struct MoveBody {
    to: Value,
}

fn queue_refusal(error: QueueError) -> Refusal {
    let status = match &error {
        QueueError::NotFound(_) => StatusCode::NOT_FOUND,
        QueueError::NotWaiting(_) => StatusCode::CONFLICT,
        QueueError::Storage(_) => StatusCode::INTERNAL_SERVER_ERROR,
    };
    refuse(status, error.to_string())
}

async fn get_queue(
    State(state): State<AppState>,
    Query(query): Query<QueueQuery>,
) -> Result<Json<Value>, Refusal> {
    let entries = list(&state.pool, query.project_root.as_deref())
        .await
        .map_err(queue_refusal)?;
    Ok(Json(json!({ "queue": entries })))
}

async fn post_queue_move(
    State(state): State<AppState>,
    Path(id): Path<String>,
    body: Result<Json<MoveBody>, JsonRejection>,
) -> Result<Json<Value>, Refusal> {
    let Json(body) = body.map_err(|r| refuse(StatusCode::BAD_REQUEST, r.body_text()))?;
    let to = Move::parse(&body.to).map_err(|m| refuse(StatusCode::BAD_REQUEST, m))?;
    let rank = move_to(&state.pool, &id, to).await.map_err(queue_refusal)?;
    Ok(Json(json!({ "id": id, "rank": rank })))
}

#[cfg(test)]
#[path = "queue_order_tests.rs"]
mod tests;
