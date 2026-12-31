//! Pending starts: replays the branch starts that `branch_start` stored because they had to wait,
//! each sweep of the driver, once the disk, a slot, the project-wide caps, the base branch they
//! wait for or their parked (or queued) parent branch admit them. A record is consumed, never left
//! behind: a crash between any two writes repeats safely.

use axum::Json;
use axum::http::StatusCode;
use serde_json::{Value, json};
use sqlx::SqlitePool;

use super::branch_start::{PendingStart, Refusal, remember_pending_start, with_shape};
use super::budget::Admission;
use super::decisions;
use super::driver::{now, persist};
use super::http::{
    DOCS_LAYER, admission_book, branch_admission, job_lock, live_sizes_gb, tree_limits,
};
use super::model::{JOB_TERMINAL_STATE, Manifest};
use super::pending_order::{Hold, note_hold};
use super::store::{self, TreeJob};
use crate::state::AppState;
use crate::work_nodes;

/// PURE: whether a start is still waiting to be replayed. Its branch may not be in the tree yet.
pub(crate) fn has_pending_starts(manifest: &Manifest) -> bool {
    manifest
        .extra
        .get("pending_starts")
        .and_then(Value::as_object)
        .is_some_and(|pending| !pending.is_empty())
}

/// Stores a start that there is no room to run now (a slot, the disk, a cap or the account limit)
/// and answers its caller that it is queued, with the refusal as the reason. Refused when
/// [`remember_pending_start`] refuses to store it.
pub(super) async fn queue_for_room(
    state: &AppState,
    job_id: &str,
    name: &str,
    pending: &PendingStart<'_>,
    reason: &Value,
    shape: &Value,
) -> Result<Json<Value>, Refusal> {
    remember_pending_start(state, job_id, name, pending).await?;
    Ok(Json(with_shape(
        json!({
            "branch": name,
            "queued": true,
            "pending": true,
            "state": "pending",
            "reason": reason,
            "replayed": false,
        }),
        shape,
    )))
}

/// Replays each start that `branch_start` stored, once admission lets the branch through. Still
/// short (disk, admission slot or a project-wide cap): nothing is announced and the record stays.
/// A parked or queued parent branch keeps the record too.
/// The caller is gone: the record is dropped and the decision stays open for the
/// owner. The parent already closed: the branch fails with that reason. Any other failed replay
/// backs off exponentially per branch.
pub(super) async fn retry_pending_starts(state: &AppState, job_id: &str) -> Result<(), String> {
    // Before any attempt: a start stuck in backoff or behind a base is surfaced too.
    if let Err(error) = super::pending_order::note_stale(&state.pool, job_id).await {
        tracing::warn!(job = job_id, %error, "could not surface a stale pending start");
    }
    if let Err(error) = super::capped_notice::note_capped(state, job_id).await {
        tracing::warn!(job = job_id, %error, "could not tell the owner of a capped start");
    }
    let Some(job) = store::load(&state.pool, job_id)
        .await
        .map_err(|e| e.to_string())?
    else {
        return Ok(());
    };
    if job.state == JOB_TERMINAL_STATE {
        return Ok(());
    }
    let Some(pending) = job
        .manifest
        .extra
        .get("pending_starts")
        .and_then(Value::as_object)
    else {
        return Ok(());
    };
    // First come, first served: the oldest record is tried first, and the first one the admission
    // still refuses ends the sweep, so a later (smaller or luckier) start never jumps the queue.
    // Across the project's trees the same order is kept by `pending_order`.
    let names: Vec<String> = fifo_order(pending)
        .into_iter()
        .map(|(name, _)| name.clone())
        .collect();
    for (turn, name) in names.iter().enumerate() {
        // A start of this sweep changed the manifest (a branch, a slot): later records read it fresh.
        let job = if turn == 0 {
            job.clone()
        } else {
            match store::load(&state.pool, job_id).await {
                Ok(Some(fresh)) => fresh,
                _ => return Ok(()),
            }
        };
        let Some(record) = job
            .manifest
            .extra
            .get("pending_starts")
            .and_then(|held| held.get(name))
            .cloned()
        else {
            continue;
        };
        let record = &record;
        // A branch that failed lately waits out its backoff: no attempt, no log line.
        if !is_due(record) {
            continue;
        }
        if let Some(project_id) = job.project_id.as_deref() {
            crate::execution::capacity_reserve::note_demand(project_id);
        }
        match retry_pending_start(state, &job, name, record).await {
            Ok(Replay::Refused) => break,
            Ok(Replay::Settled) => {}
            Err(error) => {
                tracing::warn!(job = job_id, branch = %name, %error, "a pending start could not be retried");
                if let Err(stored) = record_failure(&state.pool, job_id, name, &error).await {
                    tracing::warn!(job = job_id, branch = %name, error = %stored, "could not record the failed retry");
                }
            }
        }
    }
    Ok(())
}

/// `manifest.extra` key of the counter that numbers pending records in the order they queued.
pub(super) const QUEUE_SEQ_KEY: &str = "pending_start_seq";

/// The next queue number, advancing the manifest's counter (the caller persists the manifest).
pub(super) fn take_queue_seq(extra: &mut std::collections::BTreeMap<String, Value>) -> u64 {
    let seq = extra
        .get(QUEUE_SEQ_KEY)
        .and_then(Value::as_u64)
        .unwrap_or(0)
        + 1;
    extra.insert(QUEUE_SEQ_KEY.to_owned(), json!(seq));
    seq
}

/// PURE: the pending records oldest first: by `queued_at`, ties by `queue_seq`, then by name. A
/// record written before the queue existed has neither and goes first.
pub(super) fn fifo_order(pending: &serde_json::Map<String, Value>) -> Vec<(&String, &Value)> {
    let mut ordered: Vec<_> = pending.iter().collect();
    ordered.sort_by(|(a_name, a), (b_name, b)| {
        let key = |name: &String, record: &Value| {
            (
                record["queued_at"].as_str().unwrap_or("").to_owned(),
                record["queue_seq"].as_u64().unwrap_or(0),
                name.clone(),
            )
        };
        key(a_name, a).cmp(&key(b_name, b))
    });
    ordered
}

/// How a replay ended, as far as the queue is concerned.
#[derive(Debug, PartialEq)]
enum Replay {
    /// Started, failed for good, dropped, or waiting on its base or on something that is about this
    /// start alone: the next record may be tried.
    Settled,
    /// Capacity still refuses it (a slot, the disk or a project-wide cap), or an older start of
    /// another tree takes the slot: the records behind it wait too.
    Refused,
}

/// PURE: what a replay answered `queued` means for the records behind it. A refusal for capacity
/// (a cap, a slot, the disk) makes them wait too, so none jumps the queue; one marked
/// `capacity: false` is about this start alone and lets them be tried.
fn queued_replay(body: &Value) -> Replay {
    if body["capacity"] == json!(false) {
        Replay::Settled
    } else {
        Replay::Refused
    }
}

/// The admission a new branch of `layer` would get from `manifest` right now: the project's disk,
/// its floor and caps (per tree and project-wide), and the live branches' sizes. Asked before a
/// pending start is replayed. `Err` when the free disk cannot be read.
async fn current_admission(
    pool: &SqlitePool,
    manifest: &Manifest,
    layer: &str,
) -> Result<Admission, String> {
    let admission = tree_admission(manifest, layer).await?;
    Ok(super::http::apply_project_cap(pool, manifest, admission, layer).await)
}

/// [`current_admission`] without the project-wide caps: what the tree's own cap and disk say.
pub(super) async fn tree_admission(manifest: &Manifest, layer: &str) -> Result<Admission, String> {
    let (floor_gb, max_live) = tree_limits(&manifest.project_root);
    let free_disk_gb = if layer == DOCS_LAYER {
        0.0
    } else {
        super::open::free_disk_gb(std::path::Path::new(&manifest.project_root))
            .map_err(|error| format!("could not read the free disk space: {error}"))?
    };
    let sizes = live_sizes_gb(manifest).await;
    Ok(branch_admission(
        &admission_book(),
        manifest,
        layer,
        free_disk_gb,
        floor_gb,
        max_live,
        &sizes,
    ))
}

/// The drains of different trees run in parallel: one replay at a time checks the project cap and
/// starts, so two of them cannot take the same free slot.
static REPLAY: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

async fn retry_pending_start(
    state: &AppState,
    job: &TreeJob,
    name: &str,
    record: &Value,
) -> Result<Replay, String> {
    let pool = &state.pool;
    let caller = record["caller"].as_str().unwrap_or_default();
    let Ok(caller_node) = work_nodes::get(pool, caller).await else {
        return drop_pending_start(pool, &job.id, name)
            .await
            .map(|()| Replay::Settled);
    };
    // The parent branch, while the start has no node under it yet. Asked before the caller's own
    // status: the node of a parked branch may read as closed until the branch is resumed.
    let unbound = job
        .manifest
        .branches
        .get(name)
        .is_none_or(|branch| branch.node_id.is_none());
    if let Some(parent) = record["parent"].as_str().filter(|_| unbound) {
        let waited_alive = super::waits_for::waited_node_alive(pool, &job.manifest, parent).await;
        match parent_gate(&job.manifest, parent, name, waited_alive) {
            ParentGate::Open => {}
            ParentGate::Waits(parent_state) => {
                // As for a base: it does not hold the queue back, and it is noted once.
                let parked_on = parked_decision(pool, &job.manifest, parent).await;
                let reason = parent_waiting_reason(parent, parent_state, parked_on.as_deref());
                if let Err(error) = note_waiting(pool, &job.id, name, &reason).await {
                    tracing::warn!(job = %job.id, branch = name, %error, "could not record the wait for a parent");
                }
                return Ok(Replay::Settled);
            }
            ParentGate::Never(reason) => {
                fail_pending_start(state, job, name, record, &reason).await?;
                tell_caller(state, job, &caller_node, name, record, &reason).await;
                return Ok(Replay::Settled);
            }
        }
    }
    // A start waiting for its base replays only once that base has merged.
    let waits_for_base = record["waits_for_base"].as_str();
    if let Some(base) = waits_for_base
        && base_is_gone(&job.manifest, base)
    {
        // The base was dropped (or left the tree): it will never merge, so the waiting branch is
        // dropped with the base named, instead of staying queued behind a start nobody retries.
        // One that was never added is added as dropped, so its own dependents see it go.
        let reason = format!("base branch {base} was dropped");
        // A start a cap kept out of the manifest is added from its record, so it shows as dropped.
        return drop_waiting_branch(pool, &job.id, name, &reason, Some(record))
            .await
            .map(|()| Replay::Settled);
    }
    if let Some(base) = waits_for_base
        && base_still_unmerged(&job.manifest, base)
    {
        // Waiting for a base is not waiting for room: it does not hold the queue back. But the wait
        // is shown in the tree's start refusals, once, so a base parked on a decision is not silent.
        let parked_on = parked_decision(pool, &job.manifest, base).await;
        let why = record["base_reason"].as_str();
        let reason = waiting_reason(base, why, parked_on.as_deref());
        if let Err(error) = note_waiting(pool, &job.id, name, &reason).await {
            tracing::warn!(job = %job.id, branch = name, %error, "could not record the wait for a base");
        }
        return Ok(Replay::Settled);
    }
    // A merge that conflicted is not run again until one of its two commits moves.
    if record.get(BASE_CONFLICT).is_some() {
        if conflict_stands(&job.manifest.project_root, record).await {
            return Ok(Replay::Settled);
        }
        clear_conflict(pool, &job.id, name).await?;
    }
    let _replay = REPLAY.lock().await;
    // A branch already added by an earlier, half-finished replay needs no admission: the replay
    // only finishes its remaining steps.
    if !job.manifest.branches.contains_key(name) {
        // A parent that is already closed can never take the child, however long the start waits:
        // the branch fails with that reason instead of being replayed (and refused) forever. The
        // parent is not reopened: it closed with its own report, and reopening it would rerun
        // work the tree already counted as finished.
        let parent_waits = match record["parent"].as_str() {
            Some(parent) => {
                let waited_alive =
                    super::waits_for::waited_node_alive(pool, &job.manifest, parent).await;
                super::engine::parent_takes_child(&job.manifest, parent, name, waited_alive)
            }
            None => false,
        };
        if !parent_waits && parent_is_closed(&caller_node.status, caller == job.root_node_id) {
            let reason = format!(
                "parent node {caller} is already {}; it cannot take new children",
                caller_node.status
            );
            return fail_pending_start(state, job, name, record, &reason)
                .await
                .map(|()| Replay::Settled);
        }
        let layer = record["layer"].as_str().unwrap_or("code");
        let admission = current_admission(pool, &job.manifest, layer).await?;
        let admission = super::slots::with_finishers(admission, job.project_id.as_deref(), layer);
        // Answered branches waiting for a slot come first, however old this start is.
        let admission =
            super::resume_queue::yield_to_queued(pool, &job.manifest, name, layer, admission).await;
        let admission = super::active_limit::apply(pool, job, admission).await;
        if !admission.admit {
            // A record from before congestion waits (it has a decision, or crashed before it) asks
            // now, once. A congestion record never asks anybody.
            if admission.disk_only
                && waits_for_base.is_none()
                && record["congestion"] != json!(true)
                && record["decision_id"].as_str().is_none()
            {
                super::branch_start::heal_pending_decision(state, &job.id, name).await?;
            }
            // Disk, slot or project cap: each clears by itself later, so the record stays for the
            // next sweep, and the records queued behind it stay too: dropping it for a missing
            // slot would strand the whole subtree behind it.
            let refusal = json!(admission.reasons);
            note_hold(pool, &job.id, name, Hold::Capacity(&refusal)).await;
            return Ok(Replay::Refused);
        }
    }
    // The slot goes to the oldest start of the project that can take it: this one waits.
    if super::pending_order::older_takes_the_slot(pool, job, name, record).await {
        note_hold(pool, &job.id, name, Hold::Order).await;
        return Ok(Replay::Refused);
    }
    let body = match super::branch_start::start_pending_status(state, &job.id, name, record).await {
        Ok(body) => body,
        // The merge of those two commits will not come out otherwise: held, and told once.
        Err((_, Json(refusal))) if refusal["base_conflict"].is_object() => {
            let conflict = &refusal["base_conflict"];
            // Told before the hold marks it: a crash between the two asks again, under the same id.
            if record[BASE_CONFLICT_TOLD] != json!(true) {
                tell_conflict(state, job, &caller_node, name, record, conflict).await;
            }
            note_hold(pool, &job.id, name, Hold::BaseConflict(conflict)).await;
            return Ok(Replay::Settled);
        }
        // A request the route will refuse however often it is replayed (an absolute owned path,
        // a bad field) is failed now and its caller told, instead of waiting for ever.
        Err((status, Json(refusal))) => {
            let reason = refusal["error"].as_str().unwrap_or("no reason given");
            if !fails_for_good(status, reason) {
                return Err(format!("{status}: {reason}"));
            }
            let reason = format!("the start was refused ({status}): {reason}");
            fail_pending_start(state, job, name, record, &reason).await?;
            tell_caller(state, job, &caller_node, name, record, &reason).await;
            return Ok(Replay::Settled);
        }
    };
    // Answered `queued`: nothing started, so the record stays and nothing is announced.
    if body["queued"] == json!(true) {
        // The branch was added just now and its base has not merged: a wait for the base, which
        // does not hold the queue back.
        if let Some(base) = body["waiting_for"].as_str() {
            set_waits_for_base(pool, &job.id, name, base).await?;
            return Ok(Replay::Settled);
        }
        let replay = queued_replay(&body);
        if replay == Replay::Refused {
            note_hold(pool, &job.id, name, Hold::Capacity(&body["reason"])).await;
        }
        return Ok(replay);
    }

    // A record with a decision goes on to answer it, whatever it also waited for.
    if waits_for_base.is_some() && record["decision_id"].as_str().is_none() {
        // No owner question was ever asked for it: the record is consumed and the start announced.
        let text = format!("branch {name} started: its base conflict is gone");
        answer_conflict_decision(pool, &job.id, name, record, &text).await;
        drop_pending_start(pool, &job.id, name).await?;
        let line = format!(
            "{}: branch «{name}» started automatically, its base is merged",
            super::store::short_name(pool, job).await
        );
        if let Err(error) = crate::feed::append(
            pool,
            job.project_id.as_deref(),
            "work_tree_pending",
            &line,
            None,
            None,
        )
        .await
        {
            tracing::warn!(job = %job.id, %error, "could not announce a started branch");
        }
        return Ok(Replay::Settled);
    }

    // Start, then answer, then drop the record: a crash between any two repeats safely.
    let text = format!("slot freed: branch {name} admitted automatically");
    answer_pending_decision(pool, &job.id, name, record, &text).await;
    drop_pending_start(pool, &job.id, name).await?;
    let line = format!(
        "{}: branch «{name}» admitted automatically, a slot freed",
        super::store::short_name(pool, job).await
    );
    if let Err(error) = crate::feed::append(
        pool,
        job.project_id.as_deref(),
        "work_tree_pending",
        &line,
        None,
        None,
    )
    .await
    {
        tracing::warn!(job = %job.id, %error, "could not announce an admitted pending start");
    }
    Ok(Replay::Settled)
}

/// Answers the decision the record of `name` asked, if any, with `text`. A congestion record never
/// asked anybody. Another record with no id may still have a decision (a crash between the ask and
/// the id): the id is fixed.
async fn answer_pending_decision(
    pool: &SqlitePool,
    job_id: &str,
    name: &str,
    record: &Value,
    text: &str,
) {
    answer_conflict_decision(pool, job_id, name, record, text).await;
    if record["congestion"] == json!(true) && record["decision_id"].as_str().is_none() {
        return;
    }
    let generation = record["generation"].as_u64().unwrap_or(1);
    let fallback = super::branch_start::pending_decision_id(job_id, name, generation);
    let decision = record["decision_id"].as_str().unwrap_or(&fallback);
    match decisions::answer(pool, decision, text, "driver").await {
        // The owner answered first: their answer stays. No row: nothing was ever asked.
        Ok(_)
        | Err(
            decisions::DecisionError::AlreadyDecided(_) | decisions::DecisionError::NotFound(_),
        ) => {}
        Err(error) => {
            tracing::warn!(job = job_id, decision, %error, "could not answer the pending start's decision");
        }
    }
}

/// Consumes the record of `name`, if any, after a start the replay did not make: the branch runs,
/// so nothing is left to replay and its question, if one was asked, is answered.
pub(super) async fn consume_started(
    pool: &SqlitePool,
    job_id: &str,
    name: &str,
) -> Result<(), String> {
    let Some(job) = store::load(pool, job_id).await.map_err(|e| e.to_string())? else {
        return Ok(());
    };
    let Some(record) = job
        .manifest
        .extra
        .get("pending_starts")
        .and_then(|pending| pending.get(name))
    else {
        return Ok(());
    };
    let text = format!("branch {name} was started by a direct call");
    answer_pending_decision(pool, job_id, name, record, &text).await;
    drop_pending_start(pool, job_id, name).await
}

/// Makes the record of `name` wait for `base`, under the job's lock.
async fn set_waits_for_base(
    pool: &SqlitePool,
    job_id: &str,
    name: &str,
    base: &str,
) -> Result<(), String> {
    let lock = job_lock(job_id);
    let _guard = lock.lock().await;
    let Some(mut job) = store::load(pool, job_id).await.map_err(|e| e.to_string())? else {
        return Ok(());
    };
    let Some(record) = job
        .manifest
        .extra
        .get_mut("pending_starts")
        .and_then(Value::as_object_mut)
        .and_then(|pending| pending.get_mut(name))
        .and_then(Value::as_object_mut)
    else {
        return Ok(());
    };
    record.insert("waits_for_base".to_owned(), json!(base));
    persist(pool, &mut job).await
}

/// PURE: the stored start of `name` when it has no branch yet. A branch takes precedence over a
/// record of the same name.
pub(super) fn pending_record<'a>(manifest: &'a Manifest, name: &str) -> Option<&'a Value> {
    if manifest.branches.contains_key(name) {
        return None;
    }
    manifest.extra.get("pending_starts")?.get(name)
}

/// What the parent branch of a pending start lets its replay do.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum ParentGate {
    /// Nothing to wait for here: the replay goes on, and the route has the last word.
    Open,
    /// The parent, in this state, takes no child now but can later.
    Waits(&'static str),
    /// The parent can never take the child, for this reason.
    Never(String),
}

/// PURE: the gate of the parent branch `parent`. A parked branch resumes, possibly to `queued`,
/// and a queued one opens; a merged, dropped or missing one never takes a child. `waited_alive` is
/// `waits_for::waited_node_alive` of the parent's waited branch.
pub(super) fn parent_gate(
    manifest: &Manifest,
    parent: &str,
    child: &str,
    waited_alive: bool,
) -> ParentGate {
    let Some(branch) = manifest.branches.get(parent) else {
        return ParentGate::Never(format!("parent branch {parent} is not in this tree"));
    };
    match branch.state.as_str() {
        // Parked waiting for this very child, or for a dead one this child replaces: the child is
        // what ends the wait, so it starts now (the route points the wait at it).
        "parked" if super::engine::parent_takes_child(manifest, parent, child, waited_alive) => {
            ParentGate::Open
        }
        "parked" => ParentGate::Waits("parked"),
        "queued" => ParentGate::Waits("queued"),
        gone @ ("merged" | "dropped") => ParentGate::Never(format!(
            "parent branch {parent} is {gone} and can never take a child"
        )),
        _ => ParentGate::Open,
    }
}

/// PURE: why a start is still queued behind its parent, with the decision that parks it if known.
fn parent_waiting_reason(parent: &str, state: &str, parked_on: Option<&str>) -> String {
    match parked_on {
        Some(decision) => format!("waiting for parent {parent} (parked on {decision})"),
        None => format!("waiting for parent {parent} ({state})"),
    }
}

/// PURE: the base a queued branch waits on: named, in the tree and not merged yet. The same test
/// `open_branch` applies before it refuses with `BaseNotMerged`.
pub(super) fn unmerged_base<'m>(
    manifest: &'m Manifest,
    branch: &'m super::model::Branch,
) -> Option<&'m str> {
    let base = branch.base.as_deref()?;
    manifest
        .branches
        .get(base)
        .is_some_and(|base_branch| base_branch.state != "merged")
        .then_some(base)
}

/// Whether a start of `name` on `base` has to be stored whole because `base` is itself a pending
/// start, from a fresh read of the manifest.
pub(super) async fn starts_behind_pending_base(
    pool: &SqlitePool,
    job_id: &str,
    name: &str,
    base: &str,
) -> Result<bool, super::branch_start::Refusal> {
    let job = store::load(pool, job_id)
        .await
        .map_err(super::branch_start::store_refusal)?;
    Ok(job.is_some_and(|job| {
        base != name
            && !job.manifest.branches.contains_key(name)
            && pending_record(&job.manifest, base).is_some()
    }))
}

/// PURE: whether `base` is a branch that has not merged, or a start still pending. A base the tree
/// does not know does not hold a start back (as in `open_branch`).
pub(super) fn base_still_unmerged(manifest: &Manifest, base: &str) -> bool {
    match manifest.branches.get(base) {
        Some(branch) => branch.state != "merged",
        None => pending_record(manifest, base).is_some(),
    }
}

/// PURE: why a start is still queued behind `base`, with what it needs from the base and the decision
/// the base is parked on, each if known.
fn waiting_reason(base: &str, base_reason: Option<&str>, parked_on: Option<&str>) -> String {
    let mut reason = format!("waiting for base {base}");
    if let Some(why) = base_reason {
        reason.push_str(&format!(": {why}"));
    }
    if let Some(decision) = parked_on {
        reason.push_str(&format!(" (parked on {decision})"));
    }
    reason
}

/// The open decision of the node bound to branch `base` when it is parked; None otherwise.
async fn parked_decision(pool: &SqlitePool, manifest: &Manifest, base: &str) -> Option<String> {
    let branch = manifest.branches.get(base)?;
    if branch.state != "parked" {
        return None;
    }
    let node = branch.node_id.as_deref()?;
    sqlx::query_scalar(
        "SELECT id FROM decisions WHERE tree_id = ? AND node_id = ? AND status = ? ORDER BY rowid LIMIT 1",
    )
    .bind(&manifest.tree_id)
    .bind(node)
    .bind(decisions::STATUS_OPEN)
    .fetch_optional(pool)
    .await
    .ok()
    .flatten()
}

/// PURE: adds the wait of `name` to the refusals in `extra`; false (nothing changed) when an entry
/// of the same branch and reason is already there, so a sweep that repeats it writes nothing.
fn push_wait(
    extra: &mut std::collections::BTreeMap<String, Value>,
    name: &str,
    reason: &str,
) -> bool {
    let seen = extra
        .get(super::start_log::REFUSALS_KEY)
        .and_then(Value::as_array)
        .is_some_and(|list| {
            list.iter()
                .any(|e| e["branch"] == json!(name) && e["reason"] == json!(reason))
        });
    if seen {
        return false;
    }
    let entry = json!({
        "at": now(),
        "branch": name,
        "status": 409,
        "reason": reason,
    });
    super::start_log::push_refusal(extra, entry)
}

/// Records a wait (for a base or a parent) once per (branch, reason), under the job's lock.
async fn note_waiting(
    pool: &SqlitePool,
    job_id: &str,
    name: &str,
    reason: &str,
) -> Result<(), String> {
    let lock = job_lock(job_id);
    let _guard = lock.lock().await;
    let Some(mut job) = store::load(pool, job_id).await.map_err(|e| e.to_string())? else {
        return Ok(());
    };
    if !push_wait(&mut job.manifest.extra, name, reason) {
        return Ok(());
    }
    persist(pool, &mut job).await
}

/// The base a pending start waits for was dropped, or is neither in the tree nor pending.
pub(super) fn base_is_gone(manifest: &Manifest, base: &str) -> bool {
    match manifest.branches.get(base) {
        Some(branch) => branch.state == "dropped",
        None => pending_record(manifest, base).is_none(),
    }
}

/// PURE: whether a node in `status` can no longer take children. The tree's own root is exempt (its
/// dispatch report closes it as `done` while its starts may still wait), as in `find_or_open_node`.
pub(super) fn parent_is_closed(status: &str, is_tree_root: bool) -> bool {
    !is_tree_root && ["done", "failed", "handoff", "blocked"].contains(&status)
}

/// PURE: whether a refused replay can never pass, whatever the disk, the slots or the other
/// branches do later: the request itself is wrong (400, 422), or the caller may not make it (403)
/// or names nothing there (404). A 409 or a 5xx may clear and is retried with the backoff.
fn refused_for_good(status: StatusCode) -> bool {
    matches!(
        status,
        StatusCode::BAD_REQUEST
            | StatusCode::FORBIDDEN
            | StatusCode::NOT_FOUND
            | StatusCode::UNPROCESSABLE_ENTITY
    )
}

/// PURE: whether a refused replay is failed now, not retried: the request can never pass
/// ([`refused_for_good`]), or the refusal names a spawn error Windows repeats on every try (os
/// error 206/267, a name or command line too long), whatever its status.
fn fails_for_good(status: StatusCode, reason: &str) -> bool {
    refused_for_good(status) || super::retry::is_permanent_spawn_error(reason)
}

/// The decision id that tells the owner a start of `name` was refused for good, fixed by job, name
/// and the record's generation, so a sweep repeated after a crash asks once.
fn refused_decision_id(job_id: &str, name: &str, generation: u64) -> String {
    format!("start-refused-{job_id}-{name}-{generation}")
}

/// Tells `caller`, the node that asked for the start of `name`, that the start was refused for good
/// and dropped: a later turn on its run when that run is live and listening (the conditions
/// `post_run_message` reads), else an open decision on that node, so the refusal waits in the
/// owner's inbox and the tree's status instead of nowhere. Best effort, logged.
async fn tell_caller(
    state: &AppState,
    job: &TreeJob,
    caller: &work_nodes::Node,
    name: &str,
    record: &Value,
    reason: &str,
) {
    let text = format!(
        "Tree {}: the start of branch {name} that node {} asked for will not be retried: {reason}. \
         The branch is dropped; start it again with corrected arguments if it is still needed.",
        job.id, caller.id
    );
    if deliver_to_run(state, caller.run_id.as_deref(), &text).await {
        return;
    }
    let generation = record["generation"].as_u64().unwrap_or(1);
    let id = refused_decision_id(&job.id, name, generation);
    if let Err(error) =
        decisions::ask_pending_with_id(&state.pool, &job.id, &caller.id, &text, &id).await
    {
        tracing::warn!(job = %job.id, branch = name, %error, "could not tell the caller of a refused start");
    }
}

/// The record key holding the commits whose merge conflicted (`open::BaseConflict` as JSON).
pub(super) const BASE_CONFLICT: &str = "base_conflict";
/// The record key saying the caller was already told of a base conflict; kept across retries.
pub(super) const BASE_CONFLICT_TOLD: &str = "base_conflict_told";

/// Whether the base conflict of `record` still holds: both branches are at the commits that did not
/// merge. False when the record has none, or a branch moved or cannot be read.
pub(super) async fn conflict_stands(root: &str, record: &Value) -> bool {
    let conflict = &record[BASE_CONFLICT];
    for (branch, sha) in [("feature", "feature_sha"), ("base", "base_sha")] {
        let (Some(branch), Some(sha)) = (conflict[branch].as_str(), conflict[sha].as_str()) else {
            return false;
        };
        let at = super::open::git(
            root,
            &[
                "rev-parse",
                "--verify",
                "--quiet",
                &format!("refs/heads/{branch}"),
            ],
        )
        .await;
        if at.ok().as_deref() != Some(sha) {
            return false;
        }
    }
    true
}

/// Lifts the base conflict of `name` before its merge is tried again, under the job's lock, so that
/// whatever holds the retry back can be recorded.
async fn clear_conflict(pool: &SqlitePool, job_id: &str, name: &str) -> Result<(), String> {
    let lock = job_lock(job_id);
    let _guard = lock.lock().await;
    let Some(mut job) = store::load(pool, job_id).await.map_err(|e| e.to_string())? else {
        return Ok(());
    };
    let Some(record) = job
        .manifest
        .extra
        .get_mut("pending_starts")
        .and_then(|held| held.get_mut(name))
        .and_then(Value::as_object_mut)
    else {
        return Ok(());
    };
    record.remove(BASE_CONFLICT);
    record.remove("reason");
    store::update(pool, &job).await.map_err(|e| e.to_string())
}

/// The decision id of a base conflict, fixed by job, name and the record's generation.
fn conflict_decision_id(job_id: &str, name: &str, record: &Value) -> String {
    let generation = record["generation"].as_u64().unwrap_or(1);
    format!("base-conflict-{job_id}-{name}-{generation}")
}

/// Tells `caller` that the start of `name` is held by a base conflict, as [`tell_caller`] does: a
/// turn on its live run, else an open decision on its node.
async fn tell_conflict(
    state: &AppState,
    job: &TreeJob,
    caller: &work_nodes::Node,
    name: &str,
    record: &Value,
    conflict: &Value,
) {
    let text = format!(
        "Tree {}: the start of branch {name} that node {} asked for is held: {}. It is tried again \
         only when {} or {} moves: merge {} into {} and resolve the conflicts.",
        job.id,
        caller.id,
        conflict["reason"].as_str().unwrap_or_default(),
        conflict["feature"].as_str().unwrap_or_default(),
        conflict["base"].as_str().unwrap_or_default(),
        conflict["base"].as_str().unwrap_or_default(),
        conflict["feature"].as_str().unwrap_or_default(),
    );
    if deliver_to_run(state, caller.run_id.as_deref(), &text).await {
        return;
    }
    let id = conflict_decision_id(&job.id, name, record);
    if let Err(error) =
        decisions::ask_pending_with_id(&state.pool, &job.id, &caller.id, &text, &id).await
    {
        tracing::warn!(job = %job.id, branch = name, %error, "could not tell the caller of a base conflict");
    }
}

/// Answers the decision a base conflict of `name` may have opened: the start no longer waits on it.
async fn answer_conflict_decision(
    pool: &SqlitePool,
    job_id: &str,
    name: &str,
    record: &Value,
    text: &str,
) {
    if record[BASE_CONFLICT_TOLD] != json!(true) {
        return;
    }
    let id = conflict_decision_id(job_id, name, record);
    match decisions::answer(pool, &id, text, "driver").await {
        // Answered already, or the caller was told through its run and no row exists.
        Ok(_)
        | Err(
            decisions::DecisionError::AlreadyDecided(_) | decisions::DecisionError::NotFound(_),
        ) => {}
        Err(error) => {
            tracing::warn!(job = job_id, decision = %id, %error, "could not answer a base conflict's decision");
        }
    }
}

/// Sends `text` as a later turn to run `run_id` when it is running and takes turns: steerable, not
/// a triage run, not toolless. False when it did not reach a listening run.
async fn deliver_to_run(state: &AppState, run_id: Option<&str>, text: &str) -> bool {
    let Some(run_id) = run_id.and_then(|id| id.parse::<i64>().ok()) else {
        return false;
    };
    let row: Option<(String, i64, String)> =
        match sqlx::query_as("SELECT status, steerable, mode FROM runs WHERE id = ?")
            .bind(run_id)
            .fetch_optional(&state.pool)
            .await
        {
            Ok(row) => row,
            Err(error) => {
                tracing::warn!(run_id, %error, "could not read the caller's run");
                return false;
            }
        };
    let Some((status, steerable, mode)) = row else {
        return false;
    };
    if status != "running"
        || steerable == 0
        || mode == crate::integrations::email::TRIAGE_MODE
        || crate::execution::runs::tool_policy_for_mode(&mode)
            == crate::execution::runner::ToolPolicy::None
    {
        return false;
    }
    let sender = state.run_messages.lock().unwrap().get(&run_id).cloned();
    let Some(sender) = sender else {
        return false;
    };
    sender
        .send(crate::execution::runner::LaterTurn {
            text: text.to_owned(),
            ..Default::default()
        })
        .is_ok()
}

/// First wait after a failed replay, doubled by each further failure. A minute, so a start that
/// keeps failing is replayed (and logs its one warning) at 0, 1, 3, 7, 15 and 31 minutes: at most
/// six times in any hour, the spec's ceiling (A5). Thirty seconds made it seven.
const BACKOFF_BASE_SECS: i64 = 60;
/// The longest wait between two replays of one branch.
const BACKOFF_CAP_SECS: i64 = 3600;
/// The most replays (each one log line) one branch may make in any hour.
#[cfg(test)]
const MAX_REPLAYS_PER_HOUR: usize = 6;

/// PURE: seconds to wait after `attempts` failed replays: 60 s, 120 s, 240 s ... capped at an hour.
fn backoff_secs(attempts: u64) -> i64 {
    let doubled = BACKOFF_BASE_SECS.saturating_mul(1_i64 << attempts.saturating_sub(1).min(20));
    doubled.min(BACKOFF_CAP_SECS)
}

/// PURE: whether the record's backoff window is over. No (or an unreadable) stamp is due.
pub(super) fn is_due(record: &Value) -> bool {
    record["next_attempt_at"]
        .as_str()
        .and_then(|at| chrono::DateTime::parse_from_rfc3339(at).ok())
        .is_none_or(|at| at <= chrono::Utc::now())
}

/// Counts one failed replay of `name` on its record and pushes `next_attempt_at` out by the
/// exponential backoff, so a start that cannot succeed is retried (and logged) ever more rarely.
pub(super) async fn record_failure(
    pool: &SqlitePool,
    job_id: &str,
    name: &str,
    error: &str,
) -> Result<(), String> {
    let lock = job_lock(job_id);
    let _guard = lock.lock().await;
    let Some(mut job) = store::load(pool, job_id).await.map_err(|e| e.to_string())? else {
        return Ok(());
    };
    let Some(record) = job
        .manifest
        .extra
        .get_mut("pending_starts")
        .and_then(Value::as_object_mut)
        .and_then(|pending| pending.get_mut(name))
        .and_then(Value::as_object_mut)
    else {
        return Ok(());
    };
    let attempts = record.get("attempts").and_then(Value::as_u64).unwrap_or(0) + 1;
    let at = chrono::Utc::now() + chrono::Duration::seconds(backoff_secs(attempts));
    record.insert("attempts".to_owned(), json!(attempts));
    record.insert(
        "next_attempt_at".to_owned(),
        json!(at.to_rfc3339_opts(chrono::SecondsFormat::Secs, false)),
    );
    record.insert("last_error".to_owned(), json!(error));
    persist(pool, &mut job).await
}

/// Fails the start of `name` for good: the branch is recorded as `dropped` with `reason` (a branch
/// the replay never added is added in that state, so the failure shows in the tree), the pending
/// decision is answered with the reason, and the record is consumed. One announcement.
async fn fail_pending_start(
    state: &AppState,
    job: &TreeJob,
    name: &str,
    record: &Value,
    reason: &str,
) -> Result<(), String> {
    drop_waiting_branch(&state.pool, &job.id, name, reason, Some(record)).await?;
    answer_conflict_decision(&state.pool, &job.id, name, record, reason).await;
    if let Some(decision) = record["decision_id"].as_str() {
        // The owner may have answered first (or nothing was asked): either way the answer stays.
        let _ = decisions::answer(&state.pool, decision, reason, "driver").await;
    }
    let tree = super::store::short_name(&state.pool, job).await;
    let line = format!("{tree}: branch «{name}» could not start, {reason}");
    if let Err(error) = crate::feed::append(
        &state.pool,
        job.project_id.as_deref(),
        "work_tree_pending",
        &line,
        None,
        None,
    )
    .await
    {
        tracing::warn!(job = %job.id, %error, "could not announce a failed pending start");
    }
    Ok(())
}

/// Drops the branch `name` and its pending record, in one write under the job's lock, with `reason`
/// on the branch. A branch that was never added only loses its record, unless `add_from` (the
/// record) is given: then it is added as `dropped`, so the failure is visible.
async fn drop_waiting_branch(
    pool: &SqlitePool,
    job_id: &str,
    name: &str,
    reason: &str,
    add_from: Option<&Value>,
) -> Result<(), String> {
    let lock = job_lock(job_id);
    let _guard = lock.lock().await;
    let Some(mut job) = store::load(pool, job_id).await.map_err(|e| e.to_string())? else {
        return Ok(());
    };
    if !job.manifest.branches.contains_key(name)
        && let Some(record) = add_from
    {
        let paths: Vec<String> = record["paths"]
            .as_array()
            .map(|paths| {
                paths
                    .iter()
                    .filter_map(|path| path.as_str().map(str::to_owned))
                    .collect()
            })
            .unwrap_or_default();
        let layer = record["layer"].as_str().unwrap_or("code");
        let mut branch = super::model::Branch::new(name, &paths, layer, record["base"].as_str());
        branch.base_reason = record["base_reason"].as_str().map(str::to_owned);
        branch.state = "queued".to_owned();
        job.manifest.branches.insert(name.to_owned(), branch);
    }
    // An opened branch no node was ever bound to (a replay refused after its open) goes too.
    if let Some(branch) = job.manifest.branches.get_mut(name)
        && (branch.state == "queued" || (branch.state == "open" && branch.node_id.is_none()))
    {
        branch.state = "dropped".to_owned();
        branch.extra.insert("drop_reason".to_owned(), json!(reason));
        branch.extra.insert("dropped_at".to_owned(), json!(now()));
    }
    if let Some(pending) = job
        .manifest
        .extra
        .get_mut("pending_starts")
        .and_then(Value::as_object_mut)
    {
        pending.remove(name);
        if pending.is_empty() {
            job.manifest.extra.remove("pending_starts");
        }
    }
    let next = super::branch_start::current_generation(&job.manifest.extra) + 1;
    job.manifest
        .extra
        .insert(super::branch_start::GENERATION_KEY.to_owned(), json!(next));
    persist(pool, &mut job).await
}

/// Removes the pending record of `name` under the job's lock, from a fresh read of the manifest.
async fn drop_pending_start(pool: &SqlitePool, job_id: &str, name: &str) -> Result<(), String> {
    let lock = job_lock(job_id);
    let _guard = lock.lock().await;
    let Some(mut job) = store::load(pool, job_id).await.map_err(|e| e.to_string())? else {
        return Ok(());
    };
    let Some(pending) = job
        .manifest
        .extra
        .get_mut("pending_starts")
        .and_then(Value::as_object_mut)
    else {
        return Ok(());
    };
    if pending.remove(name).is_none() {
        return Ok(());
    }
    if pending.is_empty() {
        job.manifest.extra.remove("pending_starts");
    }
    // The record is consumed: the next refusal of a branch is a new question. Same write as the
    // drop, so a crash cannot leave one without the other.
    let next = super::branch_start::current_generation(&job.manifest.extra) + 1;
    job.manifest
        .extra
        .insert(super::branch_start::GENERATION_KEY.to_owned(), json!(next));
    persist(pool, &mut job).await
}

/// `manifest.extra` key counting how many pending records of a branch were consumed, plus one: the
/// generation the next record is written under.
pub(super) const GENERATION_KEY: &str = "pending_start_generation";

/// The generation a pending record written now gets: the manifest's counter, 1 when it has none.
pub(super) fn current_generation(extra: &std::collections::BTreeMap<String, Value>) -> u64 {
    extra
        .get(GENERATION_KEY)
        .and_then(Value::as_u64)
        .unwrap_or(1)
}

/// The id of the decision that tells the owner a pending start waits: fixed by job, branch name and
/// generation, so an ask whose id never reached the record is found again, not made twice, while a
/// later refusal of the same branch (a new generation) is a new question.
pub(super) fn pending_decision_id(job_id: &str, name: &str, generation: u64) -> String {
    format!("pending-{job_id}-{name}-{generation}")
}

/// Opens (insert-or-ignore) the decision of a pending start and returns its id.
pub(super) async fn ask_for_pending(
    pool: &SqlitePool,
    job_id: &str,
    name: &str,
    generation: u64,
    caller: &str,
    layer: &str,
) -> Result<String, String> {
    let question = format!(
        "Branch {name} (layer {layer}) waits for disk space and starts by itself once there is room."
    );
    decisions::ask_pending_with_id(
        pool,
        job_id,
        caller,
        &question,
        &pending_decision_id(job_id, name, generation),
    )
    .await
    .map(|asked| asked.id)
    .map_err(|e| e.to_string())
}

/// Writes `id` as the `decision_id` of the pending record of `name`. False when there is no record.
pub(super) fn set_decision_id(job: &mut TreeJob, name: &str, id: &str) -> bool {
    let record = job
        .manifest
        .extra
        .get_mut("pending_starts")
        .and_then(|held| held.get_mut(name))
        .and_then(Value::as_object_mut);
    match record {
        Some(record) => {
            record.insert("decision_id".to_owned(), json!(id));
            job.updated_at = chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, false);
            true
        }
        None => false,
    }
}

/// A pending record with no `decision_id` (a crash between the record and the ask, or the ask and
/// the id) asks now, once, and stores the id. Under the job's lock, from a fresh read; the caller
/// must not hold it. A record that is gone or already has an id is left alone.
pub(super) async fn heal_pending_decision(
    state: &AppState,
    job_id: &str,
    name: &str,
) -> Result<(), String> {
    let lock = job_lock(job_id);
    let _guard = lock.lock().await;
    let Some(mut job) = store::load(&state.pool, job_id)
        .await
        .map_err(|e| e.to_string())?
    else {
        return Ok(());
    };
    let Some(record) = job
        .manifest
        .extra
        .get("pending_starts")
        .and_then(|held| held.get(name))
    else {
        return Ok(());
    };
    if record["decision_id"].as_str().is_some() {
        return Ok(());
    }
    let caller = record["caller"].as_str().unwrap_or_default().to_owned();
    let layer = record["layer"]
        .as_str()
        .unwrap_or(super::branch_start::DEFAULT_LAYER)
        .to_owned();
    // The record's own generation; one written before generations existed is generation 1.
    let generation = record["generation"].as_u64().unwrap_or(1);
    let id = ask_for_pending(&state.pool, job_id, name, generation, &caller, &layer).await?;
    if set_decision_id(&mut job, name, &id) {
        store::update(&state.pool, &job)
            .await
            .map_err(|e| e.to_string())?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use axum::body::Body;
    use axum::http::Request;
    use tower::ServiceExt;

    use super::*;
    use crate::execution::git_exec::testkit::{initialize_repo, space_free_tempdir};

    const TREE: &str = "pending-refused-tree";

    #[test]
    fn only_a_request_that_can_never_pass_is_refused_for_good() {
        for status in [
            StatusCode::BAD_REQUEST,
            StatusCode::FORBIDDEN,
            StatusCode::NOT_FOUND,
            StatusCode::UNPROCESSABLE_ENTITY,
        ] {
            assert!(refused_for_good(status), "{status}");
        }
        for status in [
            StatusCode::CONFLICT,
            StatusCode::SERVICE_UNAVAILABLE,
            StatusCode::INTERNAL_SERVER_ERROR,
        ] {
            assert!(!refused_for_good(status), "{status}");
        }
    }

    #[test]
    fn a_permanent_spawn_error_fails_the_start_whatever_its_status() {
        let long = "failed to spawn claude: The filename or extension is too long. (os error 206)";
        let bad_dir = "failed to spawn claude: The directory name is invalid. (os error 267)";
        for reason in [long, bad_dir] {
            for status in [StatusCode::INTERNAL_SERVER_ERROR, StatusCode::CONFLICT] {
                assert!(fails_for_good(status, reason), "{status}: {reason}");
            }
        }
        assert!(!fails_for_good(
            StatusCode::INTERNAL_SERVER_ERROR,
            "database is locked"
        ));
        assert!(fails_for_good(StatusCode::BAD_REQUEST, "bad field"));
    }

    #[test]
    fn a_failing_start_is_replayed_at_most_six_times_in_any_hour() {
        // Replay times of a start that fails every time, over a day.
        let mut times = vec![0_i64];
        let mut attempts = 0_u64;
        while *times.last().unwrap() < 86_400 {
            attempts += 1;
            times.push(times.last().unwrap() + backoff_secs(attempts));
        }
        for (index, start) in times.iter().enumerate() {
            let in_window = times[index..]
                .iter()
                .take_while(|at| **at < start + 3600)
                .count();
            assert!(
                in_window <= MAX_REPLAYS_PER_HOUR,
                "{in_window} replays in the hour from {start} s: {times:?}"
            );
        }
        assert_eq!(&times[..6], &[0, 60, 180, 420, 900, 1860]);
        assert_eq!(backoff_secs(30), BACKOFF_CAP_SECS, "capped at an hour");
    }

    #[test]
    fn only_a_closed_node_that_is_not_the_tree_root_refuses_children() {
        for status in ["done", "failed", "handoff", "blocked"] {
            assert!(parent_is_closed(status, false), "{status}");
            assert!(!parent_is_closed(status, true), "the tree root, {status}");
        }
        for status in ["running", "planned", "open"] {
            assert!(!parent_is_closed(status, false), "{status}");
        }
    }

    /// A tree job over a temp repository with a zero disk floor; answers the state, the repo's
    /// container (kept alive) and the root node id.
    async fn tree() -> (AppState, tempfile::TempDir, String) {
        let (state, runner) = crate::execution::runs::testkit::test_state_with_runner(
            Some(Duration::from_secs(5)),
            Duration::from_secs(600),
        )
        .await;
        runner.canned.lock().unwrap().as_mut().unwrap().session_id = None;
        let container = space_free_tempdir("pending-refused-");
        let path = container.path().join("repo");
        initialize_repo(&path);
        let dir = path.join(".nucleos/workflow");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("speed.yaml"), "tree:\n  floor_gb: 0\n").unwrap();
        let body = json!({
            "id": TREE,
            "goal": "Ship it",
            "title": "Ship it",
            "purpose": "Gets the feature shipped so people can use it.",
            "feature_branch": "feat/pending-refused",
            "project_root": path.to_string_lossy().replace('\\', "/"),
            "project_id": "project-0",
        });
        let request = Request::builder()
            .method("POST")
            .uri("/trees")
            .header("Authorization", "Bearer test-token")
            .header("Content-Type", "application/json")
            .body(Body::from(body.to_string()))
            .unwrap();
        let response = super::super::http::routes()
            .with_state(state.clone())
            .oneshot(request)
            .await
            .unwrap();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let created: Value = serde_json::from_slice(&bytes).unwrap();
        let root = created["root_node_id"].as_str().unwrap().to_owned();
        (state, container, root)
    }

    #[test]
    fn a_pending_base_is_neither_merged_nor_gone() {
        let mut manifest = Manifest::new("job-1", "feat/tree", "Ship it", "C:/p", &[]);
        manifest
            .extra
            .insert("pending_starts".to_owned(), json!({ "api": {} }));
        assert!(base_still_unmerged(&manifest, "api"));
        assert!(!base_is_gone(&manifest, "api"));

        manifest.extra.remove("pending_starts");
        assert!(!base_still_unmerged(&manifest, "api"));
        assert!(base_is_gone(&manifest, "api"));
    }

    #[test]
    fn only_a_capacity_refusal_holds_the_queue_behind_it() {
        assert_eq!(queued_replay(&json!({"queued": true})), Replay::Refused);
        assert_eq!(
            queued_replay(&json!({"queued": true, "capacity": false})),
            Replay::Settled
        );
    }

    #[test]
    fn a_wait_for_a_base_is_recorded_once_per_reason() {
        let mut extra = std::collections::BTreeMap::new();
        let plain = waiting_reason("api", None, None);
        assert_eq!(plain, "waiting for base api");
        assert!(push_wait(&mut extra, "ui", &plain));
        assert!(!push_wait(&mut extra, "ui", &plain), "a sweep repeats it");
        let parked = waiting_reason("api", None, Some("d-1"));
        assert_eq!(parked, "waiting for base api (parked on d-1)");
        assert!(push_wait(&mut extra, "ui", &parked));
        assert!(push_wait(&mut extra, "other", &plain));
        assert!(
            !push_wait(&mut extra, "ui", &plain),
            "not only the last entry counts"
        );
        let list = extra[super::super::start_log::REFUSALS_KEY]
            .as_array()
            .unwrap();
        assert_eq!(list.len(), 3);
        assert_eq!(list[0]["branch"], "ui");
    }

    #[test]
    fn pending_records_go_oldest_first_with_the_counter_breaking_ties() {
        let pending = json!({
            "late": {"queued_at": "2026-11-22T10:00:05+00:00", "queue_seq": 3},
            "tie-b": {"queued_at": "2026-11-22T10:00:01+00:00", "queue_seq": 2},
            "tie-a": {"queued_at": "2026-11-22T10:00:01+00:00", "queue_seq": 1},
            "legacy": {},
        });
        let order: Vec<&str> = fifo_order(pending.as_object().unwrap())
            .into_iter()
            .map(|(name, _)| name.as_str())
            .collect();
        assert_eq!(order, ["legacy", "tie-a", "tie-b", "late"]);

        let mut extra = std::collections::BTreeMap::new();
        assert_eq!(take_queue_seq(&mut extra), 1);
        assert_eq!(take_queue_seq(&mut extra), 2);
    }

    #[tokio::test]
    async fn a_pending_start_refused_with_a_400_is_dropped_and_its_caller_told() {
        let (state, _repo, root) = tree().await;
        // The caller has no live run to take a turn, so it is told through a decision.
        sqlx::query("UPDATE work_nodes SET run_id = NULL WHERE id = ?")
            .bind(&root)
            .execute(&state.pool)
            .await
            .unwrap();
        let mut job = store::load(&state.pool, TREE).await.unwrap().unwrap();
        job.manifest.extra.insert(
            "pending_starts".to_owned(),
            json!({ "classes-shell": {
                "generation": 1,
                "caller": root,
                "goal": "Build the shell classes",
                "prompt": "Do not run.",
                "paths": ["shell/**", "C:/Users/someone/.nucleos/projects/p/specs/x.md"],
                "layer": "core",
                "base": null,
                "waits_for_base": null,
                "kind": "leaf",
            }}),
        );
        store::update(&state.pool, &job).await.unwrap();

        retry_pending_starts(&state, TREE).await.unwrap();

        let job = store::load(&state.pool, TREE).await.unwrap().unwrap();
        assert!(
            !job.manifest.extra.contains_key("pending_starts"),
            "the record is consumed: {:?}",
            job.manifest.extra.get("pending_starts")
        );
        let branch = &job.manifest.branches["classes-shell"];
        assert_eq!(branch.state, "dropped");
        let reason = branch.extra["drop_reason"].as_str().unwrap();
        assert!(reason.contains("400"), "{reason}");
        assert!(reason.contains("state_dir"), "{reason}");
        let told: Option<(String, String, String)> =
            sqlx::query_as("SELECT node_id, question, status FROM decisions WHERE id = ?")
                .bind(refused_decision_id(TREE, "classes-shell", 1))
                .fetch_optional(&state.pool)
                .await
                .unwrap();
        let (node, question, status) = told.expect("the caller is told");
        assert_eq!(node, root);
        assert!(question.contains("classes-shell"), "{question}");
        assert_eq!(status, decisions::STATUS_OPEN);

        // A second sweep has nothing left to retry and asks nothing more.
        retry_pending_starts(&state, TREE).await.unwrap();
        let asked: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM decisions WHERE tree_id = ?")
            .bind(TREE)
            .fetch_one(&state.pool)
            .await
            .unwrap();
        assert_eq!(asked, 1);
    }

    #[tokio::test]
    async fn a_pending_start_whose_parent_is_done_fails_once_with_the_reason() {
        let (state, _repo, root) = tree().await;
        let child = work_nodes::open(
            &state.pool,
            Some("project-0"),
            &work_nodes::NodeLimits::default(),
            &work_nodes::OpenArgs {
                parent_id: Some(root),
                kind: "leaf".into(),
                title: "child".into(),
                goal: "child".into(),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        sqlx::query("UPDATE work_nodes SET status = 'done' WHERE id = ?")
            .bind(&child.id)
            .execute(&state.pool)
            .await
            .unwrap();
        let mut job = store::load(&state.pool, TREE).await.unwrap().unwrap();
        job.manifest.extra.insert(
            "pending_starts".to_owned(),
            json!({ "late-child": {
                "generation": 1,
                "caller": child.id,
                "goal": "Too late",
                "prompt": "Do not run.",
                "paths": ["docs/**"],
                "layer": "docs",
                "base": null,
                "waits_for_base": null,
                "kind": "leaf",
            }}),
        );
        store::update(&state.pool, &job).await.unwrap();

        retry_pending_starts(&state, TREE).await.unwrap();

        let job = store::load(&state.pool, TREE).await.unwrap().unwrap();
        assert!(
            !job.manifest.extra.contains_key("pending_starts"),
            "the record is consumed"
        );
        let branch = &job.manifest.branches["late-child"];
        assert_eq!(branch.state, "dropped");
        let reason = branch.extra["drop_reason"].as_str().unwrap();
        assert!(reason.contains("cannot take new children"), "{reason}");
        assert!(reason.contains(&child.id), "{reason}");
        let status: String = sqlx::query_scalar("SELECT status FROM work_nodes WHERE id = ?")
            .bind(&child.id)
            .fetch_one(&state.pool)
            .await
            .unwrap();
        assert_eq!(status, "done", "the parent is not reopened");

        // Once: a second sweep finds nothing to fail again.
        let branches = job.manifest.branches.len();
        retry_pending_starts(&state, TREE).await.unwrap();
        let after = store::load(&state.pool, TREE).await.unwrap().unwrap();
        assert_eq!(after.manifest.branches.len(), branches);
        assert_eq!(after.manifest.branches["late-child"].state, "dropped");
    }

    /// A tree with the stem orchestrator `api` and a pending start of `api-x` asked for by its
    /// node; answers also that node's id.
    async fn tree_with_a_pending_child() -> (AppState, tempfile::TempDir, String) {
        let (state, repo, root) = tree().await;
        let parent = json!({
            "caller": root,
            "goal": "Build the api",
            "prompt": "Do not run.",
            "paths": ["core/**"],
            "layer": "core",
            "kind": "orchestrator",
            "estimate_tokens": 400_000,
        });
        let body = super::super::branch_start::start_pending_status(&state, TREE, "api", &parent)
            .await
            .unwrap();
        let node = body["node_id"].as_str().unwrap().to_owned();
        let mut job = store::load(&state.pool, TREE).await.unwrap().unwrap();
        job.manifest.extra.insert(
            "pending_starts".to_owned(),
            json!({ "api-x": {
                "generation": 1,
                "caller": node,
                "parent": "api",
                "goal": "Build the x half",
                "prompt": "Do not run.",
                "paths": ["core/x/**"],
                "layer": "core",
                "kind": "leaf",
                "congestion": true,
            }}),
        );
        store::update(&state.pool, &job).await.unwrap();
        (state, repo, node)
    }

    /// Puts branch `api` in `branch_state` and its node in `status`; answers the previous state.
    async fn set_parent(state: &AppState, node: &str, branch_state: &str, status: &str) -> String {
        let mut job = store::load(&state.pool, TREE).await.unwrap().unwrap();
        let branch = job.manifest.branches.get_mut("api").unwrap();
        let before = std::mem::replace(&mut branch.state, branch_state.to_owned());
        store::update(&state.pool, &job).await.unwrap();
        sqlx::query("UPDATE work_nodes SET status = ? WHERE id = ?")
            .bind(status)
            .bind(node)
            .execute(&state.pool)
            .await
            .unwrap();
        before
    }

    #[tokio::test]
    async fn a_pending_start_waits_while_its_parent_is_parked_and_starts_once_it_is_not() {
        let (state, _repo, node) = tree_with_a_pending_child().await;
        let before = set_parent(&state, &node, "parked", "blocked").await;

        retry_pending_starts(&state, TREE).await.unwrap();
        retry_pending_starts(&state, TREE).await.unwrap();

        let job = store::load(&state.pool, TREE).await.unwrap().unwrap();
        assert!(job.manifest.extra["pending_starts"]["api-x"].is_object());
        assert!(!job.manifest.branches.contains_key("api-x"));
        let noted: Vec<&Value> = job.manifest.extra[super::super::start_log::REFUSALS_KEY]
            .as_array()
            .unwrap()
            .iter()
            .filter(|entry| entry["branch"] == "api-x")
            .collect();
        assert_eq!(noted.len(), 1, "noted once: {noted:?}");
        assert_eq!(noted[0]["reason"], "waiting for parent api (parked)");

        set_parent(&state, &node, &before, "running").await;
        retry_pending_starts(&state, TREE).await.unwrap();

        let job = store::load(&state.pool, TREE).await.unwrap().unwrap();
        assert!(!job.manifest.extra.contains_key("pending_starts"));
        let child = &job.manifest.branches["api-x"];
        assert_eq!(child.parent.as_deref(), Some("api"));
        assert!(child.node_id.is_some(), "the child has its node");
    }

    /// Parks branch `api` as a waiting-for park does, naming `waits_for`, with its node closed
    /// `blocked` as the leaf protocol leaves it.
    async fn park_api_waiting_for(state: &AppState, node: &str, waits_for: &str) {
        set_parent(state, node, "parked", "blocked").await;
        let mut job = store::load(&state.pool, TREE).await.unwrap().unwrap();
        job.manifest.branches.get_mut("api").unwrap().park =
            Some(json!({"prev_state": "building", "waits_for": waits_for}));
        store::update(&state.pool, &job).await.unwrap();
    }

    #[tokio::test]
    async fn a_pending_start_its_parked_parent_waits_for_is_started_under_the_parked_parent() {
        let (state, _repo, node) = tree_with_a_pending_child().await;
        park_api_waiting_for(&state, &node, "api-x").await;

        retry_pending_starts(&state, TREE).await.unwrap();

        let job = store::load(&state.pool, TREE).await.unwrap().unwrap();
        assert!(!job.manifest.extra.contains_key("pending_starts"));
        assert_eq!(job.manifest.branches["api"].state, "parked");
        let child = &job.manifest.branches["api-x"];
        assert_eq!(child.parent.as_deref(), Some("api"));
        assert!(child.node_id.is_some(), "the child has its node");
        let refused = job
            .manifest
            .extra
            .get(super::super::start_log::REFUSALS_KEY);
        let refused: Vec<&Value> = refused
            .and_then(Value::as_array)
            .map(|rows| rows.iter().filter(|row| row["branch"] == "api-x").collect())
            .unwrap_or_default();
        assert!(refused.is_empty(), "no refusal is noted: {refused:?}");
    }

    /// Adds `name` under `api` in `state`, with no node bound (a start in flight reads as alive).
    async fn add_child_of_api(state: &AppState, name: &str, branch_state: &str) {
        let mut job = store::load(&state.pool, TREE).await.unwrap().unwrap();
        let mut child = super::super::model::Branch::new(name, &[], "core", None);
        child.parent = Some("api".to_owned());
        child.state = branch_state.to_owned();
        job.manifest.branches.insert(name.to_owned(), child);
        store::update(&state.pool, &job).await.unwrap();
    }

    #[tokio::test]
    async fn a_pending_start_stays_while_its_parked_parent_waits_for_something_else() {
        let (state, _repo, node) = tree_with_a_pending_child().await;
        // The waited branch is live: a missing one would be dead, and its replacement let in.
        add_child_of_api(&state, "some-other-branch", "building").await;
        park_api_waiting_for(&state, &node, "some-other-branch").await;

        retry_pending_starts(&state, TREE).await.unwrap();

        let job = store::load(&state.pool, TREE).await.unwrap().unwrap();
        assert!(job.manifest.extra["pending_starts"]["api-x"].is_object());
        assert!(!job.manifest.branches.contains_key("api-x"));
        assert_eq!(
            job.manifest.branches["api"].park.as_ref().unwrap()["waits_for"],
            "some-other-branch"
        );
    }

    #[tokio::test]
    async fn a_pending_replacement_of_a_dead_waited_child_starts_and_takes_over_the_wait() {
        let (state, _repo, node) = tree_with_a_pending_child().await;
        add_child_of_api(&state, "api-x-3", "dropped").await;
        park_api_waiting_for(&state, &node, "api-x-3").await;

        retry_pending_starts(&state, TREE).await.unwrap();

        let job = store::load(&state.pool, TREE).await.unwrap().unwrap();
        assert!(!job.manifest.extra.contains_key("pending_starts"));
        let api = &job.manifest.branches["api"];
        assert_eq!(api.state, "parked");
        assert_eq!(api.park.as_ref().unwrap()["waits_for"], "api-x");
        let child = &job.manifest.branches["api-x"];
        assert_eq!(child.parent.as_deref(), Some("api"));
        assert!(child.node_id.is_some(), "the replacement has its node");
    }

    #[tokio::test]
    async fn a_pending_start_under_a_dropped_parent_fails_for_good() {
        let (state, _repo, node) = tree_with_a_pending_child().await;
        set_parent(&state, &node, "dropped", "running").await;

        retry_pending_starts(&state, TREE).await.unwrap();

        let job = store::load(&state.pool, TREE).await.unwrap().unwrap();
        assert!(!job.manifest.extra.contains_key("pending_starts"));
        let child = &job.manifest.branches["api-x"];
        assert_eq!(child.state, "dropped");
        assert_eq!(
            child.extra["drop_reason"],
            "parent branch api is dropped and can never take a child"
        );
    }

    #[test]
    fn only_a_parent_that_can_still_take_a_child_is_waited_for() {
        let mut manifest = Manifest::new(TREE, "feat/tree", "Ship it", "C:/repo", &[]);
        let mut parent = super::super::model::Branch::new("api", &[], "core", None);
        for state in ["parked", "queued", "merged", "dropped", "building"] {
            parent.state = state.to_owned();
            manifest.branches.insert("api".to_owned(), parent.clone());
            let gate = parent_gate(&manifest, "api", "kid", true);
            match state {
                "parked" | "queued" => assert_eq!(gate, ParentGate::Waits(state)),
                "merged" | "dropped" => assert!(matches!(gate, ParentGate::Never(_))),
                _ => assert_eq!(gate, ParentGate::Open),
            }
        }
        assert!(matches!(
            parent_gate(&manifest, "gone", "kid", true),
            ParentGate::Never(_)
        ));
    }

    #[test]
    fn a_parked_parent_opens_its_gate_to_the_replacement_of_a_dead_waited_child() {
        let mut manifest = Manifest::new(TREE, "feat/tree", "Ship it", "C:/repo", &[]);
        let mut parent = super::super::model::Branch::new("api", &[], "core", None);
        parent.state = "parked".to_owned();
        parent.park = Some(json!({"prev_state": "building", "waits_for": "kid-3"}));
        manifest.branches.insert("api".to_owned(), parent);
        let mut waited = super::super::model::Branch::new("kid-3", &[], "core", None);
        waited.state = "building".to_owned();
        manifest.branches.insert("kid-3".to_owned(), waited);
        // The waited child itself always passes; another child only once the waited one is dead.
        assert_eq!(
            parent_gate(&manifest, "api", "kid-3", true),
            ParentGate::Open
        );
        assert_eq!(
            parent_gate(&manifest, "api", "kid", true),
            ParentGate::Waits("parked")
        );
        assert_eq!(
            parent_gate(&manifest, "api", "kid", false),
            ParentGate::Open
        );
        manifest.branches.get_mut("kid-3").unwrap().state = "dropped".to_owned();
        assert_eq!(parent_gate(&manifest, "api", "kid", true), ParentGate::Open);
    }

    /// The status of each decision of the tree.
    async fn statuses(state: &AppState) -> Vec<String> {
        sqlx::query_scalar("SELECT status FROM decisions WHERE tree_id = ?")
            .bind(TREE)
            .fetch_all(&state.pool)
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn a_conflicting_base_is_merged_once_and_again_only_when_a_branch_moves() {
        const FEATURE: &str = "feat/pending-refused";
        let (state, repo, root) = tree().await;
        let path = repo.path().join("repo");
        let sh = |args: &[&str]| {
            let out = std::process::Command::new("git")
                .arg("-C")
                .arg(&path)
                .args(args)
                .output()
                .unwrap();
            assert!(out.status.success(), "git {args:?}: {out:?}");
            String::from_utf8_lossy(&out.stdout).trim().to_owned()
        };
        let commit = |file: &str, text: &str| {
            std::fs::write(path.join(file), text).unwrap();
            sh(&["add", file]);
            sh(&["commit", "-q", "-m", text.trim()]);
        };
        sh(&["config", "user.email", "t@t"]);
        sh(&["config", "user.name", "t"]);
        let base = sh(&["symbolic-ref", "--short", "HEAD"]);
        std::fs::write(
            path.join(".nucleos/workflow/speed.yaml"),
            format!("tree:\n  floor_gb: 0\n  base_branch: {base}\n"),
        )
        .unwrap();
        commit("same.txt", "start\n");
        sh(&["checkout", "-q", "-B", FEATURE]);
        commit("same.txt", "feature\n");
        sh(&["checkout", "-q", &base]);
        commit("same.txt", "base\n");
        // A merge driver that fails, so every merge run leaves one line behind.
        let log = repo.path().join("merges.log");
        sh(&[
            "config",
            "merge.count.driver",
            &format!(
                "echo merged >> '{}'; exit 1",
                log.to_string_lossy().replace('\\', "/")
            ),
        ]);
        std::fs::write(path.join(".git/info/attributes"), "same.txt merge=count\n").unwrap();
        let merges = || {
            std::fs::read_to_string(&log)
                .map(|text| text.lines().count())
                .unwrap_or(0)
        };
        sqlx::query("UPDATE work_nodes SET run_id = NULL WHERE id = ?")
            .bind(&root)
            .execute(&state.pool)
            .await
            .unwrap();
        let mut job = store::load(&state.pool, TREE).await.unwrap().unwrap();
        job.manifest.extra.insert(
            "pending_starts".to_owned(),
            json!({ "api": {
                "generation": 1,
                "congestion": true,
                "caller": root,
                "goal": "Build the api",
                "prompt": "Do not run.",
                "paths": ["core/**"],
                "layer": "core",
                "kind": "leaf",
            }}),
        );
        store::update(&state.pool, &job).await.unwrap();

        retry_pending_starts(&state, TREE).await.unwrap();
        retry_pending_starts(&state, TREE).await.unwrap();

        assert_eq!(merges(), 1, "the same two commits are merged once");
        let job = store::load(&state.pool, TREE).await.unwrap().unwrap();
        let record = &job.manifest.extra["pending_starts"]["api"];
        let reason = record["reason"].as_str().unwrap();
        assert!(reason.contains("does not merge cleanly"), "{reason}");
        assert!(record["attempts"].is_null(), "held, not backing off");
        assert_eq!(statuses(&state).await, [decisions::STATUS_OPEN]);

        commit("other.txt", "moved\n");
        retry_pending_starts(&state, TREE).await.unwrap();
        retry_pending_starts(&state, TREE).await.unwrap();
        assert_eq!(merges(), 2, "tried again once the base moved");
        assert_eq!(statuses(&state).await.len(), 1, "told once");

        // The base takes the feature's text: the merge is clean and the branch starts.
        commit("same.txt", "feature\n");
        retry_pending_starts(&state, TREE).await.unwrap();
        let job = store::load(&state.pool, TREE).await.unwrap().unwrap();
        assert!(!job.manifest.extra.contains_key("pending_starts"));
        assert!(job.manifest.branches["api"].node_id.is_some());
        assert_ne!(statuses(&state).await, [decisions::STATUS_OPEN]);
    }
}
