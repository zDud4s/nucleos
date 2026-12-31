//! Which tree holds a lane, who waits for one and in what order (spec
//! `faixas-de-arvore-no-broker`, D1/D2/D10). A tree starts its root only with a free lane, else it
//! is `root_pending` with reason [`WAIT_REASON`]. A terminal tree, or one that only waits for the
//! owner, holds none; a resumed one queues ahead of the unstarted; one idle past the limit gives
//! its lane up and takes the head of the queue when it returns. The tick publishes
//! `lanes_active.json` and runs on its own timer, so the heartbeat needs no events.

use std::collections::BTreeMap;
use std::time::Duration;

use serde_json::{Value, json};
use sqlx::SqlitePool;

use super::http::job_lock;
use super::lanes_files::{self as files, Config, Trees};
use super::model::{JOB_TERMINAL_STATE, Manifest};
use super::pending_order::{QueueKey, queue_key};
use super::root::ROOT_BRANCH;
use super::slots::ADMISSION;
use super::store::{self, TreeJob};
use crate::execution::lanes::lane_admits;
use crate::state::AppState;

/// The `root_pending` reason of a tree that waits for a lane.
pub(super) const WAIT_REASON: &str = "lane_wait";
/// `manifest.extra` key of the lane record: `held`, `since`, `wait_since`, `idle_at`.
const LANE_KEY: &str = "lane";
const ROOT_START_KEY: &str = super::root_pending::MARKER;
const HEARTBEAT: Duration = Duration::from_secs(5);
/// A resumed or returned tree, then an unstarted one.
const RESUMED: u8 = 0;
const UNSTARTED: u8 = 1;

fn record(manifest: &Manifest) -> Value {
    manifest.extra.get(LANE_KEY).cloned().unwrap_or(Value::Null)
}

/// Some unfinished branch is parked, all of them are, and no answer is queued.
fn waiting_owner(manifest: &Manifest) -> bool {
    let branches = manifest.branches.values();
    branches.clone().any(|b| b.state == "parked")
        && !branches.clone().any(super::resume_queue::is_queued)
        && branches
            .filter(|b| !matches!(b.state.as_str(), "merged" | "dropped" | "done"))
            .all(|b| b.state == "parked")
}

fn holds(job: &TreeJob) -> bool {
    if job.state == JOB_TERMINAL_STATE || waiting_owner(&job.manifest) {
        return false;
    }
    // A tree from before lanes has no record: it holds one when its root started.
    record(&job.manifest)["held"].as_bool().unwrap_or_else(|| {
        job.manifest.branches.contains_key(ROOT_BRANCH)
            && !job.manifest.extra.contains_key(ROOT_START_KEY)
    })
}

/// Whether an idle-released tree asked the broker for something since.
fn returned(job: &TreeJob, trees: &Trees) -> bool {
    let Some(idle_at) = record(&job.manifest)["idle_at"].as_f64() else {
        return false;
    };
    trees
        .trees
        .get(&job.id)
        .is_some_and(|usage| usage.busy || usage.last_request.is_some_and(|last| last > idle_at))
}

/// The queue class of a tree that waits for a lane, `None` when it waits for none.
fn waiter_class(job: &TreeJob, trees: &Trees) -> Option<u8> {
    if job.state == JOB_TERMINAL_STATE || holds(job) || waiting_owner(&job.manifest) {
        return None;
    }
    let lane = record(&job.manifest);
    if lane["idle_at"].is_f64() {
        return returned(job, trees).then_some(RESUMED);
    }
    let queued = job
        .manifest
        .branches
        .values()
        .any(super::resume_queue::is_queued);
    if queued && lane["held"].as_bool() == Some(false) {
        return Some(RESUMED);
    }
    let start = job.manifest.extra.get(ROOT_START_KEY)?;
    (start["reason"] == WAIT_REASON || start["error"] == WAIT_REASON).then_some(UNSTARTED)
}

/// Queue order: resumed first, then the pending queue's own [`queue_key`] (VIP, owner rank,
/// creation, id). A lane waiter has no start record, so the record fields of the key are equal.
fn order(job: &TreeJob, class: u8) -> (u8, QueueKey<'_>) {
    const NO_RECORD: &Value = &Value::Null;
    let key = queue_key(
        super::slots::is_vip(&job.manifest),
        super::queue_order::sort_rank(&job.manifest),
        &job.created_at,
        &job.id,
        "",
        NO_RECORD,
    );
    (class, key)
}

/// Whether `job`, queuing in `class`, gets a lane now: a free one is left after the holders and
/// everybody ahead of it.
fn admits(jobs: &[TreeJob], job: &TreeJob, class: u8, lanes: i64, trees: &Trees) -> bool {
    if holds(job) {
        return true;
    }
    let mine = order(job, class);
    let taken = jobs
        .iter()
        .filter(|other| other.id != job.id)
        .filter(|other| {
            holds(other)
                || waiter_class(other, trees).is_some_and(|theirs| order(other, theirs) < mine)
        })
        .count();
    lane_admits(taken as i64, lanes)
}

/// The live trees of unpaused projects; `None` (logged) when they cannot be read.
async fn live(pool: &SqlitePool) -> Option<Vec<TreeJob>> {
    match store::list_non_terminal(pool).await {
        Ok(jobs) => Some(super::pause::unpaused(pool, jobs).await),
        Err(error) => {
            tracing::warn!(%error, "lanes: could not list the trees");
            None
        }
    }
}

/// Records an admission on `manifest`: the lane is held, and the counts and the wait are kept.
fn apply_admission(extra: &mut BTreeMap<String, Value>, config: Config, now: f64) {
    let lane = extra.get(LANE_KEY).cloned().unwrap_or(Value::Null);
    let waited = lane["wait_since"]
        .as_f64()
        .map_or(0.0, |since| (now - since).max(0.0));
    let total = extra
        .get("lane_wait_s")
        .and_then(Value::as_f64)
        .unwrap_or(0.0)
        + waited;
    let since = lane["since"]
        .as_f64()
        .filter(|_| lane["held"] == true)
        .unwrap_or(now);
    extra.insert("lane_count_used".to_owned(), json!(config.lanes));
    extra.insert("lane_count_broker".to_owned(), json!(config.broker));
    extra.insert("lane_wait_s".to_owned(), json!(total));
    extra.insert(LANE_KEY.to_owned(), json!({"held": true, "since": since}));
}

/// Gives up the lane on `extra`, starting the wait clock when `waits`.
fn drop_lane(extra: &mut BTreeMap<String, Value>, waits: bool, now: f64) {
    let lane = extra.get(LANE_KEY).cloned().unwrap_or(Value::Null);
    let wait_since = lane["wait_since"].as_f64().or(waits.then_some(now));
    extra.insert(
        LANE_KEY.to_owned(),
        json!({"held": false, "wait_since": wait_since}),
    );
}

/// The `root_start` record of a lane wait: no attempt counted, and no `at`, so no backoff.
fn mark_lane_wait(extra: &mut BTreeMap<String, Value>) {
    let start = extra
        .entry(ROOT_START_KEY.to_owned())
        .or_insert_with(|| json!({}));
    if !start.is_object() {
        *start = json!({});
    }
    let now = chrono::Utc::now().to_rfc3339();
    start["attempts"] = json!(start["attempts"].as_u64().unwrap_or(0));
    start["since"] = json!(start["since"].as_str().unwrap_or(&now));
    start["wait"] = json!(true);
    start["busy"] = json!(false);
    start["busy_attempts"] = json!(0);
    start["error"] = json!(WAIT_REASON);
    start["reason"] = json!(WAIT_REASON);
}

/// Takes a lane for the root of `job_id` before it starts, or marks it `lane_wait` and answers
/// [`WAIT_REASON`]. Fails open on a store error. The caller holds no lock.
pub(super) async fn admit_root(pool: &SqlitePool, job_id: &str) -> Result<(), String> {
    let Some(config) = files::current() else {
        return Ok(());
    };
    let lock = job_lock(job_id);
    let _guard = lock.lock().await;
    let _admission = ADMISSION.lock().await;
    let (Ok(Some(mut job)), Some(jobs)) = (store::load(pool, job_id).await, live(pool).await)
    else {
        return Ok(());
    };
    let now = files::epoch_now();
    let admitted = admits(&jobs, &job, UNSTARTED, config.lanes, &files::trees(now));
    if admitted {
        apply_admission(&mut job.manifest.extra, config, now);
    } else {
        drop_lane(&mut job.manifest.extra, true, now);
        mark_lane_wait(&mut job.manifest.extra);
    }
    if let Err(error) = store::update(pool, &job).await {
        tracing::warn!(job = job_id, %error, "lanes: could not record the admission");
    }
    if admitted {
        Ok(())
    } else {
        Err(WAIT_REASON.to_owned())
    }
}

/// Frees the lane of a tree whose root start failed. The caller holds no lock.
pub(super) async fn release_failed_start(pool: &SqlitePool, job_id: &str) {
    if files::current().is_none() {
        return;
    }
    let lock = job_lock(job_id);
    let _guard = lock.lock().await;
    let Ok(Some(mut job)) = store::load(pool, job_id).await else {
        return;
    };
    drop_lane(&mut job.manifest.extra, false, files::epoch_now());
    if let Err(error) = store::update(pool, &job).await {
        tracing::warn!(job = job_id, %error, "lanes: could not free the lane");
    }
}

/// Whether a parked branch of `stored` may resume. A tree that holds its lane always may; one that
/// gave it up needs a free one, and then `next` (the manifest about to be written) records the
/// admission or the wait. The caller holds [`ADMISSION`].
pub(super) async fn resume(pool: &SqlitePool, stored: &TreeJob, next: &mut Manifest) -> bool {
    let Some(config) = files::current() else {
        return true;
    };
    if holds(stored) {
        return true;
    }
    let Some(jobs) = live(pool).await else {
        return true;
    };
    let now = files::epoch_now();
    let admitted = admits(&jobs, stored, RESUMED, config.lanes, &files::trees(now));
    if admitted {
        apply_admission(&mut next.extra, config, now);
    } else {
        drop_lane(&mut next.extra, true, now);
    }
    admitted
}

/// The record `job` should carry now: released when it waits for the owner or sat idle, taken back
/// when it returned and a lane is free. `None` when nothing changes.
fn reconciled(
    jobs: &[TreeJob],
    job: &TreeJob,
    config: Config,
    trees: &Trees,
    now: f64,
) -> Option<BTreeMap<String, Value>> {
    let lane = record(&job.manifest);
    let mut extra = job.manifest.extra.clone();
    if waiting_owner(&job.manifest) {
        if lane["held"] == false && !lane["idle_at"].is_f64() {
            return None;
        }
        drop_lane(&mut extra, false, now);
    } else if holds(job) {
        let Some(since) = lane["since"].as_f64().filter(|_| lane["held"] == true) else {
            extra.insert(LANE_KEY.to_owned(), json!({"held": true, "since": now}));
            return Some(extra);
        };
        let usage = trees.trees.get(&job.id).copied().unwrap_or_default();
        let last = usage.last_request.map_or(since, |last| last.max(since));
        if !trees.fresh || usage.busy || now - last <= trees.idle_secs {
            return None;
        }
        extra.insert(LANE_KEY.to_owned(), json!({"held": false, "idle_at": now}));
    } else if returned(job, trees) && admits(jobs, job, RESUMED, config.lanes, trees) {
        apply_admission(&mut extra, config, now);
    } else {
        return None;
    }
    Some(extra)
}

/// One pass: releases and retakes lanes, writes `lanes_active.json`, refreshes a stale
/// `lanes.json`.
pub(super) async fn tick(pool: &SqlitePool) {
    let Some(config) = files::current() else {
        return;
    };
    files::probe_if_stale();
    let Some(jobs) = live(pool).await else { return };
    let now = files::epoch_now();
    let trees = files::trees(now);
    for job in &jobs {
        if reconciled(&jobs, job, config, &trees, now).is_none() {
            continue;
        }
        // Again on a fresh read, under the locks that order every lane decision.
        let lock = job_lock(&job.id);
        let _guard = lock.lock().await;
        let _admission = ADMISSION.lock().await;
        let (Ok(Some(mut fresh)), Some(all)) = (store::load(pool, &job.id).await, live(pool).await)
        else {
            continue;
        };
        if let Some(extra) = reconciled(&all, &fresh, config, &trees, now) {
            fresh.manifest.extra = extra;
            if let Err(error) = store::update(pool, &fresh).await {
                tracing::warn!(job = fresh.id, %error, "lanes: could not update the lane");
            }
        }
    }
    let Some(jobs) = live(pool).await else { return };
    let active = jobs
        .iter()
        .filter(|job| holds(job))
        .map(|job| {
            let last = trees.trees.get(&job.id).and_then(|u| u.last_request);
            json!({
                "id": job.id,
                "started": record(&job.manifest)["since"].as_f64().unwrap_or(now),
                "last_request": last,
            })
        })
        .collect();
    let waiting = jobs
        .iter()
        .filter(|job| waiter_class(job, &trees).is_some())
        .count();
    files::write_active(active, waiting);
}

/// Ticks now and, once per process, starts the timer that keeps the heartbeat. No timer in tests.
pub(super) async fn heartbeat(state: &AppState) {
    static TIMER: std::sync::Once = std::sync::Once::new();
    tick(&state.pool).await;
    if cfg!(test) {
        return;
    }
    TIMER.call_once(|| {
        let pool = state.pool.clone();
        tokio::spawn(async move {
            let mut ticker = tokio::time::interval(HEARTBEAT);
            ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                ticker.tick().await;
                tick(&pool).await;
            }
        });
    });
}

#[cfg(test)]
#[path = "lanes_admit_tests.rs"]
mod tests;
