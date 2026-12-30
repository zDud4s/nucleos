//! The stalled-tree detector.
//!
//! `landing_step` and `branch_step` return `Ok(())` when what they wait for never comes, and nothing
//! else watches. A job that is not finished, has no live run, has no open decision and has not
//! changed for [`STALL_SECS`] is stalled. The detector writes a feed line and walks the
//! `ladder::Kind::Stalled` ladder:
//!
//! - the first rungs are a nudge: a stale merge backoff is dropped, and the next driver pass looks
//!   at the job again;
//! - then one rescue run (`rescue::attempt`) on the node the job waits for;
//! - then the owner is asked (`decisions::park_or_ask`). Its answer is a fresh allowance.
//!
//! The question is asked once per stall episode, with the blockers named; an unchanged stall is
//! asked again only after a doubling back-off (see [`ASKED_KEY`]).
//!
//! Each action rewrites the job, which restarts the quiet time, so the rungs are `STALL_SECS` apart.

use std::collections::BTreeSet;

use chrono::{DateTime, SecondsFormat, Utc};
use serde_json::json;

use super::auto_resolve;
use super::decisions;
use super::http::job_lock;
use super::ladder::{self, Kind, Spent, Step};
use super::merge_recovery;
use super::model::{JOB_TERMINAL_STATE, Manifest, TERMINAL_STATES};
use super::relaunch::run_is_live;
use super::rescue;
use super::store::{self, TreeJob};
use crate::state::AppState;

/// The default quiet time (`autonomy.stalled_minutes`: 30) after which a job, with nothing running
/// and nobody asked, is stalled. The detector reads the yaml; this is what the tests step by, and
/// the base of the ask back-off.
pub(super) const STALL_SECS: i64 = 30 * 60;
/// The record of the rungs spent, on `manifest.extra`: `{"nudges": n, "at": <updated_at it wrote>}`.
const RECORD_KEY: &str = "stalled";
/// Marks the episode announced on the feed: `{"at": <updated_at the check left>}`. While the job
/// carries that `updated_at` only the detector has touched it, so the episode goes on.
const ANNOUNCED_KEY: &str = "stalled_announced";
/// How long a same-signature match keeps suppressing the feed line. The signature holds branch names
/// and states only, so a tree that moved some other way and stalled again on the same blockers would
/// otherwise never be announced again: a stuck tree is re-announced at most once a day.
const ANNOUNCE_SIG_TTL_SECS: i64 = 24 * 60 * 60;

/// The question the owner was asked about this stall episode, on `manifest.extra`:
/// `{"at": <updated_at the job carries after the ask>, "asks": n, "sig": <blocker signature>,
/// "decision_id": ...}`. While the job still carries that `updated_at` only the detector has
/// touched it: the owner is not asked again until `STALL_SECS * 2^asks` (at most a day) have passed.
const ASKED_KEY: &str = "stalled_asked";
/// The longest back-off between two questions about one unchanged stall.
const MAX_ASK_BACKOFF_SECS: i64 = 24 * 60 * 60;
/// The longest "Blockers: ..." text appended to the question.
const BLOCKERS_CAP: usize = 400;

/// The back-off before the question asked `asks` times is asked once more.
fn ask_backoff(asks: i64) -> chrono::Duration {
    let factor = 1_i64 << asks.clamp(0, 16);
    chrono::Duration::seconds(STALL_SECS.saturating_mul(factor).min(MAX_ASK_BACKOFF_SECS))
}

/// The question mark of this job, when it has one: `(at, asks, sig)`.
fn asked_mark(job: &TreeJob) -> Option<(String, i64, String)> {
    let mark = job.manifest.extra.get(ASKED_KEY)?;
    Some((
        mark["at"].as_str()?.to_owned(),
        mark["asks"].as_i64().unwrap_or(1),
        mark["sig"].as_str().unwrap_or("").to_owned(),
    ))
}

/// Whether the back-off after the last question has passed at `now`. An unreadable time counts as
/// passed.
fn backoff_over(at: &str, asks: i64, now: DateTime<Utc>) -> bool {
    !DateTime::parse_from_rfc3339(at)
        .is_ok_and(|at| now - at.with_timezone(&Utc) < ask_backoff(asks))
}

/// The gate tickets of `progress` that finished red: `(branch, ticket key)`.
fn red_tickets(progress: &[(String, serde_json::Value)]) -> Vec<(&str, &str)> {
    progress
        .iter()
        .filter(|(_, view)| view["done"] == json!(true) && view["verdict"] == json!("failed"))
        .map(|(name, view)| (name.as_str(), view["key"].as_str().unwrap_or("gate")))
        .collect()
}

/// Whether every branch still in play only waits for a slot: it is answered and queued, or it is a
/// parent (not parked) whose children still in play all wait that way. The sweep admits a queued
/// branch once a slot frees, so this wait is not a stall.
fn waits_on_slot(manifest: &Manifest) -> bool {
    let live: Vec<_> = manifest
        .branches
        .iter()
        .filter(|(_, branch)| !matches!(branch.state.as_str(), "merged" | "dropped"))
        .collect();
    let mut waiting: BTreeSet<&str> = live
        .iter()
        .filter(|(_, branch)| super::resume_queue::is_queued(branch))
        .map(|(name, _)| name.as_str())
        .collect();
    loop {
        let before = waiting.len();
        for (name, branch) in &live {
            let mut children = live
                .iter()
                .filter(|(_, child)| child.parent.as_deref() == Some(name.as_str()))
                .peekable();
            if branch.state != "parked"
                && children.peek().is_some()
                && children.all(|(child, _)| waiting.contains(child.as_str()))
            {
                waiting.insert(name.as_str());
            }
        }
        if waiting.len() == before {
            break;
        }
    }
    !live.is_empty() && waiting.len() == live.len()
}

/// What the tree waits on, as short clauses: the branches still in play with their state (a parked
/// one with the state it left), the starts queued for room and the red gate tickets. A branch queued
/// for a slot is not named. No timestamps, so the same blockers always read the same.
fn blocker_parts(job: &TreeJob, progress: &[(String, serde_json::Value)]) -> Vec<String> {
    let mut parts = Vec::new();
    for (name, branch) in &job.manifest.branches {
        if matches!(branch.state.as_str(), "merged" | "dropped")
            || super::resume_queue::is_queued(branch)
        {
            continue;
        }
        let mut part = format!("branch {name} {}", branch.state);
        if let Some(prev) = branch
            .park
            .as_ref()
            .and_then(|park| park["prev_state"].as_str())
        {
            part.push_str(&format!(" (was {prev})"));
        }
        parts.push(part);
    }
    let pending = job
        .manifest
        .extra
        .get("pending_starts")
        .and_then(serde_json::Value::as_object);
    for name in pending.into_iter().flat_map(|names| names.keys()) {
        let reason = super::pending_start::pending_record(&job.manifest, name)
            .and_then(|record| record["reason"].as_str())
            .unwrap_or("queued");
        parts.push(format!("pending start {name} ({reason})"));
    }
    for (name, key) in red_tickets(progress) {
        parts.push(format!("branch {name} {key} red"));
    }
    parts
}

/// A stable string of the blockers (names, states, needs), for telling a new stall from the old one.
fn blocker_signature(job: &TreeJob, progress: &[(String, serde_json::Value)]) -> String {
    blocker_parts(job, progress).join(";")
}

/// The blockers as the question names them, at most [`BLOCKERS_CAP`] characters.
fn blockers(job: &TreeJob, progress: &[(String, serde_json::Value)], note: Option<&str>) -> String {
    let mut parts = blocker_parts(job, progress);
    parts.extend(note.map(str::to_owned));
    let text = parts.join("; ");
    if text.chars().count() <= BLOCKERS_CAP {
        return text;
    }
    let mut cut: String = text.chars().take(BLOCKERS_CAP - 3).collect();
    cut.push_str("...");
    cut
}

/// How every stall question to the owner begins.
pub(super) const QUESTION_PREFIX: &str = "The tree has not moved";

/// Whether `question` is a stall question raised by this detector.
pub(super) fn is_stall_question(question: &str) -> bool {
    question.starts_with(QUESTION_PREFIX)
}

/// The tree's latest decision that is not one of these stall questions, as a short clause. `None`
/// when it has none.
async fn last_decision_note(state: &AppState, job: &TreeJob) -> Option<String> {
    let rows: Vec<(String, String)> = sqlx::query_as(
        "SELECT question, status FROM decisions WHERE tree_id = ? ORDER BY at DESC, rowid DESC LIMIT 5",
    )
    .bind(&job.id)
    .fetch_all(&state.pool)
    .await
    .ok()?;
    let (question, status) = rows
        .into_iter()
        .find(|(question, _)| !is_stall_question(question))?;
    let short: String = question.chars().take(100).collect();
    Some(format!("last decision ({status}): {short}"))
}

/// The quiet time that makes a job stalled, in seconds: `autonomy.stalled_minutes` of the project's
/// `speed.yaml` (default [`STALL_SECS`]).
fn stall_secs(job: &TreeJob) -> i64 {
    ladder::AutonomyLimits::load(&job.manifest.project_root)
        .stalled_minutes
        .saturating_mul(60)
}

/// Whether the job has been quiet for the stall time at `now`.
fn quiet(job: &TreeJob, now: DateTime<Utc>) -> bool {
    let secs = stall_secs(job);
    DateTime::parse_from_rfc3339(&job.updated_at)
        .is_ok_and(|at| now - at.with_timezone(&Utc) >= chrono::Duration::seconds(secs))
}

/// Whether the tree only waits to be admitted: a branch start is queued for room, or the root run
/// has not started yet (`root_pending`). The driver replays both each sweep without rewriting the
/// job, so its quiet time grows; that is waiting, and spends no nudge, diagnose run or question.
fn waits_on_admission(job: &TreeJob) -> bool {
    super::pending_start::has_pending_starts(&job.manifest)
        || job.manifest.extra.contains_key(super::root_pending::MARKER)
}

/// The nudges already spent. A record whose `at` is not the job's `updated_at` was written before
/// the job moved again: that stall is over and the count starts from nothing.
fn nudges_spent(job: &TreeJob) -> i64 {
    let Some(record) = job.manifest.extra.get(RECORD_KEY) else {
        return 0;
    };
    if record["at"].as_str() != Some(job.updated_at.as_str()) {
        return 0;
    }
    record["nudges"].as_i64().unwrap_or(0)
}

/// Whether this stall episode already has its feed line: the job has not changed since the detector
/// last wrote it. Any other change is progress and ends the episode.
/// A rewrite that leaves the blocker signature `sig` as it was is still the same episode, but only
/// for `ANNOUNCE_SIG_TTL_SECS` after the mark was written; an empty `sig` has nothing to compare and falls
/// back to the `updated_at` rule alone. A mark without a readable `marked_at` never matches by `sig`.
fn announced(job: &TreeJob, sig: &str, now: DateTime<Utc>) -> bool {
    job.manifest.extra.get(ANNOUNCED_KEY).is_some_and(|mark| {
        mark["at"].as_str() == Some(job.updated_at.as_str())
            || (!sig.is_empty()
                && mark["sig"].as_str() == Some(sig)
                && mark["marked_at"]
                    .as_str()
                    .and_then(|at| DateTime::parse_from_rfc3339(at).ok())
                    .is_some_and(|at| {
                        now - at.with_timezone(&Utc)
                            < chrono::Duration::seconds(ANNOUNCE_SIG_TTL_SECS)
                    }))
    })
}

/// Marks the episode announced, at the `updated_at` the job now carries, with its blocker signature
/// and the wall-clock time `now` of the mark.
fn mark_announced(job: &mut TreeJob, sig: &str, now: DateTime<Utc>) {
    let at = job.updated_at.clone();
    let marked_at = now.to_rfc3339_opts(SecondsFormat::Secs, false);
    job.manifest.extra.insert(
        ANNOUNCED_KEY.to_owned(),
        json!({ "at": at, "sig": sig, "marked_at": marked_at }),
    );
}

/// The node the job waits for: the first branch still in play, else the root.
fn subject_node(job: &TreeJob) -> String {
    job.manifest
        .branches
        .values()
        .filter(|branch| !TERMINAL_STATES.contains(&branch.state.as_str()))
        .find_map(|branch| branch.node_id.clone())
        .unwrap_or_else(|| job.root_node_id.clone())
}

/// Whether a node of the job is paused on the weekly quota until a reset still to come:
/// that wait lasts days and is not a stall.
async fn paused_on_quota(
    state: &AppState,
    job: &TreeJob,
    now: DateTime<Utc>,
) -> Result<bool, String> {
    let runs: Vec<Option<String>> =
        sqlx::query_scalar("SELECT run_id FROM work_nodes WHERE tree_job_id = ? OR id = ?")
            .bind(&job.id)
            .bind(&job.root_node_id)
            .fetch_all(&state.pool)
            .await
            .map_err(|e| e.to_string())?;
    for run in runs.into_iter().flatten() {
        if super::wrap::quota_resume_at(&state.pool, &run)
            .await?
            .is_some_and(|resume| now < resume)
        {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Whether any node of the job has a live run.
async fn has_live_run(state: &AppState, job: &TreeJob) -> Result<bool, String> {
    let runs: Vec<Option<String>> =
        sqlx::query_scalar("SELECT run_id FROM work_nodes WHERE tree_job_id = ? OR id = ?")
            .bind(&job.id)
            .bind(&job.root_node_id)
            .fetch_all(&state.pool)
            .await
            .map_err(|e| e.to_string())?;
    for run in runs.into_iter().flatten() {
        if run_is_live(&state.pool, &run)
            .await
            .map_err(|e| e.to_string())?
        {
            return Ok(true);
        }
    }
    Ok(false)
}

/// The key on `manifest.extra` that holds the gate-progress signature last seen.
const GATE_SIG_KEY: &str = "gate_progress_sig";
/// The `Branch.extra` key that holds the branch's gate tickets as `tree_status` shows them.
pub(crate) const GATE_VIEW_KEY: &str = "gate_progress";

/// The gate tickets of every branch still in play, as `gate::describe_ticket` shows them, with the
/// branch name. Read-only (`classify: false`): no master proof is started by looking.
pub(super) async fn gate_progress(
    state: &AppState,
    job: &TreeJob,
) -> Result<Vec<(String, serde_json::Value)>, String> {
    let mut out = Vec::new();
    for (name, branch) in &job.manifest.branches {
        if TERMINAL_STATES.contains(&branch.state.as_str()) {
            continue;
        }
        for view in super::gate::branch_progress(&state.pool, branch).await? {
            out.push((name.clone(), view));
        }
    }
    Ok(out)
}

/// Replaces every branch's stored gate view in `shown` (the serialized `manifest`) with its tickets
/// as they are now: the stored view is only as fresh as the last [`check`], which does not run while
/// the driver sits in a gate wait. A finished branch, or one holding no ticket, shows none. Writes
/// nothing and takes no job lock.
pub(super) async fn refresh_gate_views(
    pool: &sqlx::SqlitePool,
    manifest: &Manifest,
    shown: &mut serde_json::Value,
) -> Result<(), String> {
    for (name, branch) in &manifest.branches {
        let views = if TERMINAL_STATES.contains(&branch.state.as_str()) {
            Vec::new()
        } else {
            super::gate::branch_progress(pool, branch).await?
        };
        let Some(entry) = shown
            .get_mut("branches")
            .and_then(|branches| branches.get_mut(name.as_str()))
            .and_then(serde_json::Value::as_object_mut)
        else {
            continue;
        };
        if views.is_empty() {
            entry.remove(GATE_VIEW_KEY);
        } else {
            entry.insert(GATE_VIEW_KEY.to_owned(), json!(views));
        }
    }
    Ok(())
}

/// Drops the gate tickets of branches in play that the verify queue no longer knows, so the branch's
/// next gate submits a fresh one at once instead of waiting on a ticket that can never finish.
async fn forget_orphaned_tickets(state: &AppState, job: &mut TreeJob) -> Result<(), String> {
    let mut changed = false;
    for branch in job.manifest.branches.values_mut() {
        if TERMINAL_STATES.contains(&branch.state.as_str()) {
            continue;
        }
        let keys = super::gate::orphaned_keys(&state.pool, branch).await?;
        changed |= super::gate::forget_tickets(branch, &keys);
    }
    if changed {
        store::update(&state.pool, job)
            .await
            .map_err(|e| e.to_string())?;
    }
    Ok(())
}

/// Whether any of those tickets is still queued or running. That wait is the verify queue's, not a
/// stall: nothing is nudged, parked or diagnosed until the ticket ends.
fn waits_on_verify(progress: &[(String, serde_json::Value)]) -> bool {
    progress
        .iter()
        .any(|(_, view)| view["waiting_on_verify"] == json!(true))
}

/// Stamps `updated_at` when a gate ticket changes state, so a branch progressing in the queue is
/// not read as frozen. Answers whether it wrote.
async fn stamp_gate_progress(
    state: &AppState,
    job: &mut TreeJob,
    progress: &[(String, serde_json::Value)],
    now: DateTime<Utc>,
) -> Result<bool, String> {
    let signature = progress
        .iter()
        .map(|(name, view)| format!("{name}={}", super::gate::progress_signature(view)))
        .collect::<Vec<_>>()
        .join(";");
    let seen = job
        .manifest
        .extra
        .get(GATE_SIG_KEY)
        .and_then(serde_json::Value::as_str)
        .unwrap_or("");
    if seen == signature {
        return Ok(false);
    }
    job.manifest
        .extra
        .insert(GATE_SIG_KEY.to_owned(), json!(signature));
    // What `tree_status` shows per branch (`Branch.extra` is flattened into the branch).
    for (name, branch) in &mut job.manifest.branches {
        let views: Vec<&serde_json::Value> = progress
            .iter()
            .filter(|(owner, _)| owner == name)
            .map(|(_, view)| view)
            .collect();
        if views.is_empty() {
            branch.extra.remove(GATE_VIEW_KEY);
        } else {
            branch.extra.insert(GATE_VIEW_KEY.to_owned(), json!(views));
        }
    }
    if !signature.is_empty() {
        job.updated_at = now.to_rfc3339_opts(SecondsFormat::Secs, false);
    }
    store::update(&state.pool, job)
        .await
        .map_err(|e| e.to_string())?;
    Ok(true)
}

async fn has_open_decision(state: &AppState, job: &TreeJob) -> Result<bool, String> {
    let open: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM decisions WHERE tree_id = ? AND status = ?")
            .bind(&job.id)
            .bind(decisions::STATUS_OPEN)
            .fetch_one(&state.pool)
            .await
            .map_err(|e| e.to_string())?;
    Ok(open > 0)
}

/// Looks at one job and, when it is stalled, acts. A failure is logged and never stops the driver.
pub(super) async fn check_job(state: &AppState, job_id: &str) {
    if let Err(error) = check(state, job_id, Utc::now()).await {
        tracing::warn!(job = job_id, %error, "stalled-tree check failed");
    }
}

pub(super) async fn check(
    state: &AppState,
    job_id: &str,
    now: DateTime<Utc>,
) -> Result<(), String> {
    let pool = &state.pool;
    let park = {
        let lock = job_lock(job_id);
        let _held = lock.lock().await;
        let Some(mut job) = store::load(pool, job_id).await.map_err(|e| e.to_string())? else {
            return Ok(());
        };
        // A paused tree is quiet by the owner's choice, not stalled.
        if super::pause::project_held(pool, job.project_id.as_deref()).await {
            return Ok(());
        }
        if job.state != JOB_TERMINAL_STATE {
            forget_orphaned_tickets(state, &mut job).await?;
        }
        let progress = if job.state == JOB_TERMINAL_STATE {
            Vec::new()
        } else {
            gate_progress(state, &job).await?
        };
        if job.state != JOB_TERMINAL_STATE {
            stamp_gate_progress(state, &mut job, &progress, now).await?;
        }
        if job.state == JOB_TERMINAL_STATE
            || super::after::is_waiting(&job)
            || waits_on_admission(&job)
            || waits_on_slot(&job.manifest)
            || super::inherited_wait::only_waits_on_base(&job.manifest)
            || !quiet(&job, now)
            || has_live_run(state, &job).await?
            || has_open_decision(state, &job).await?
            || paused_on_quota(state, &job, now).await?
            || waits_on_verify(&progress)
            || super::land_owner::waiting(pool, &job).await?
        {
            return Ok(());
        }
        let spent = nudges_spent(&job);
        let node = subject_node(&job);
        let minutes = stall_secs(&job) / 60;
        // The owner is asked once per stall episode, then again only after a growing back-off.
        let signature = blocker_signature(&job, &progress);
        let mut asks = 0;
        let mut reask = false;
        let mut hold_ask = false;
        match asked_mark(&job) {
            Some((at, marked, _)) if at == job.updated_at => {
                // Only the detector has touched the job since the question.
                if !backoff_over(&at, marked, now) {
                    return Ok(());
                }
                asks = marked;
                reask = true;
            }
            Some((at, marked, sig)) if sig == signature => {
                // The tree moved but waits on the same things: the back-off goes on.
                asks = marked;
                hold_ask = !backoff_over(&at, marked, now);
            }
            Some(_) => {
                job.manifest.extra.remove(ASKED_KEY);
            }
            None => {}
        }
        // The owner answered the stall question (its decision is closed): that is the end of
        // the episode, so a stall on the same blockers gets a line of its own. Taken once.
        let answered = job
            .manifest
            .extra
            .get(ASKED_KEY)
            .is_some_and(|mark| mark["decision_id"].as_str().is_some());
        if answered {
            job.manifest.extra.remove(ANNOUNCED_KEY);
            if let Some(mark) = job.manifest.extra.get_mut(ASKED_KEY) {
                mark["decision_id"] = json!(null);
            }
        }
        // One feed line per stall episode, not one per rung.
        if !reask && !announced(&job, &signature, now) {
            let line = format!(
                "{}: the tree has not moved for {minutes} minutes: nothing runs and nobody is asked",
                super::store::short_name(pool, &job).await
            );
            if let Err(error) = crate::feed::append(
                pool,
                job.project_id.as_deref(),
                "work_tree_stalled",
                &line,
                None,
                None,
            )
            .await
            {
                tracing::warn!(job = job_id, %error, "could not announce the stalled tree");
            }
        }
        let decides_itself = auto_resolve::Config::load(&job.manifest.project_root).enabled;
        let step = if reask {
            // Not a new ladder: the nudges and the diagnose run were spent before the first question.
            Step::Park
        } else {
            ladder::next_step(
                Kind::Stalled,
                Spent {
                    retries: spent,
                    ..Spent::default()
                },
            )
        };
        let mut question = None;
        let rescued = if matches!(step, Step::Diagnose) && !hold_ask {
            rescue_started(state, &job.id, &node, minutes, decides_itself).await?
        } else {
            None
        };
        if let Some(dead_run) = &rescued {
            super::ladder::stamp_rescue(&mut job, &node, dead_run);
        }
        match step {
            Step::Diagnose | Step::Park if hold_ask => {
                // Same blockers, back-off not over: no question, and the ladder stays where it is.
                record(&mut job, spent, now);
            }
            Step::Retry { .. } => {
                let names: Vec<String> = job.manifest.branches.keys().cloned().collect();
                for name in names {
                    merge_recovery::clear(&mut job, &name);
                }
                record(&mut job, spent + 1, now);
            }
            Step::Diagnose if rescued.is_some() => {
                record(&mut job, spent + 1, now);
            }
            Step::Diagnose | Step::Park => {
                // The owner's answer is a fresh allowance.
                job.manifest.extra.remove(RECORD_KEY);
                let note = last_decision_note(state, &job).await;
                let mut text = format!(
                    "{QUESTION_PREFIX} for {minutes} minutes: nothing runs, nobody is asked, and nudging and a diagnose run did not move it. What should it do?"
                );
                let named = blockers(&job, &progress, note.as_deref());
                if !named.is_empty() {
                    text.push_str(" Blockers: ");
                    text.push_str(&named);
                }
                question = Some(text);
                job.updated_at = now.to_rfc3339_opts(SecondsFormat::Secs, false);
                job.manifest.extra.insert(
                    ASKED_KEY.to_owned(),
                    json!({
                        "at": job.updated_at,
                        "asks": asks + 1,
                        "sig": signature,
                        "decision_id": null,
                    }),
                );
            }
        }
        mark_announced(&mut job, &signature, now);
        store::update(pool, &job).await.map_err(|e| e.to_string())?;
        question.map(|question| (node, question))
    };
    if let Some((node, question)) = park {
        let asked = decisions::park_or_ask(pool, job_id, &node, &question)
            .await
            .map_err(|e| e.to_string())?;
        if let Some(decision) = asked {
            adopt_decision_time(state, job_id, &decision).await?;
        }
    }
    Ok(())
}

/// Asking writes the job again, stamped with the decision's own time. Carry the question mark and the
/// feed mark over to that `updated_at`, so the detector's own write does not read as the tree moving.
async fn adopt_decision_time(
    state: &AppState,
    job_id: &str,
    decision: &decisions::Decision,
) -> Result<(), String> {
    let lock = job_lock(job_id);
    let _held = lock.lock().await;
    let Some(mut job) = store::load(&state.pool, job_id)
        .await
        .map_err(|e| e.to_string())?
    else {
        return Ok(());
    };
    // Anything else wrote the job since: it moved, and the marks stay as they are.
    if job.updated_at != decision.at || !job.manifest.extra.contains_key(ASKED_KEY) {
        return Ok(());
    }
    let at = job.updated_at.clone();
    if let Some(mark) = job.manifest.extra.get_mut(ASKED_KEY) {
        mark["at"] = json!(at);
        mark["decision_id"] = json!(decision.id);
    }
    // The decision write has no signature of its own: keep the one the question was asked with.
    let sig = asked_mark(&job).map(|mark| mark.2).unwrap_or_default();
    // The decision's own time is the check's `now`; fall back to the clock if it does not parse.
    let marked_at = DateTime::parse_from_rfc3339(&decision.at)
        .map_or_else(|_| Utc::now(), |at| at.with_timezone(&Utc));
    mark_announced(&mut job, &sig, marked_at);
    store::update(&state.pool, &job)
        .await
        .map_err(|e| e.to_string())
}

/// Appended to a stalled tree's diagnose run when the tree decides itself: it settles what the tree
/// waits for from the state and the original mandate, instead of leaving it to the owner.
const DECISION_RUN_SUFFIX: &str = "\n\nYou are the tree's own decision run: whatever the tree is waiting for, decide it yourself from the current state and the original mandate and act on it. Only a governance file, a path widening, a budget raise or a ticket's owner is left to the owner; say so in your handoff if that is what blocks the tree.";

/// Whether the tree may still request a decision run for `node`: the flag is on and the per-node and
/// per-job caps (`decision_runs_per_node`, `decision_runs_per_job`) leave room.
async fn decision_run_allowed(state: &AppState, job_id: &str, node: &str) -> Result<bool, String> {
    let Some(job) = store::load(&state.pool, job_id)
        .await
        .map_err(|e| e.to_string())?
    else {
        return Ok(false);
    };
    let config = auto_resolve::Config::load(&job.manifest.project_root);
    let mut counts = [0_i64; 2];
    for (slot, column) in counts.iter_mut().zip(["node_id", "tree_id"]) {
        let value = if column == "node_id" { node } else { job_id };
        // `AssertSqlSafe`: `column` is one of two literal names, and the value is bound.
        *slot = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
            "SELECT COUNT(*) FROM decisions WHERE origin IN ('auto', 'driver') AND {column} = ?"
        )))
        .bind(value)
        .fetch_one(&state.pool)
        .await
        .map_err(|e| e.to_string())?;
    }
    Ok(
        auto_resolve::verdict(&config, "ordinary", counts[0], counts[1])
            == auto_resolve::Verdict::Resolve,
    )
}

/// Stamps the job with the rungs spent, so the next stall can tell it is the same one.
fn record(job: &mut TreeJob, nudges: i64, now: DateTime<Utc>) {
    let at = now.to_rfc3339_opts(SecondsFormat::Secs, false);
    job.updated_at.clone_from(&at);
    job.manifest
        .extra
        .insert(RECORD_KEY.to_owned(), json!({ "nudges": nudges, "at": at }));
}

/// The rescue run of the node the job waits for, returned as the run it follows. `None` when the
/// node has no run to follow, the allowance is spent, or the run cannot be started: the owner is
/// asked instead.
///
/// With `autonomy.tree_decides_itself` on it is the tree's own decision run
/// ([`DECISION_RUN_SUFFIX`]), only while the caps allow one more. Off, it is a plain diagnose run.
async fn rescue_started(
    state: &AppState,
    job_id: &str,
    node: &str,
    minutes: i64,
    decides_itself: bool,
) -> Result<Option<String>, String> {
    if decides_itself && !decision_run_allowed(state, job_id, node).await? {
        return Ok(None);
    }
    let dead_run: Option<Option<String>> =
        sqlx::query_scalar("SELECT run_id FROM work_nodes WHERE id = ?")
            .bind(node)
            .fetch_optional(&state.pool)
            .await
            .map_err(|e| e.to_string())?;
    let Some(dead_run) = dead_run.flatten() else {
        return Ok(None);
    };
    let mut suffix = format!(
        "\n\nThe tree this node belongs to has not moved for {minutes} minutes: nothing runs and nobody is asked. This is a diagnose run: find out what the tree is waiting for (a branch, a merge, a gate, a landing), fix it if you can, and finish the node, or say in your handoff what blocks it."
    );
    if decides_itself {
        suffix.push_str(DECISION_RUN_SUFFIX);
    }
    let suffix =
        super::prompt_builder::suffix(super::prompt_builder::LaunchKind::Escalation, suffix);
    match rescue::attempt(state, node, &dead_run, &suffix).await {
        Ok(started) => Ok(started.then_some(dead_run)),
        Err(error) => {
            tracing::warn!(node, %error, "could not start the stalled tree's diagnose run");
            Ok(None)
        }
    }
}

// One `work_tree_stalled` feed line per stall episode, and the decision run before the owner is asked.
#[cfg(test)]
mod episode_tests {
    use chrono::{DateTime, Utc};

    use super::{ANNOUNCED_KEY, STALL_SECS, announced, check, mark_announced, store};
    use crate::tree_job::driver::tests::{Fixture, code_branch};

    const JOB: &str = "episode-job";

    async fn feed_lines(fx: &Fixture) -> i64 {
        sqlx::query_scalar("SELECT COUNT(*) FROM feed WHERE kind = 'work_tree_stalled'")
            .fetch_one(&fx.state.pool)
            .await
            .unwrap()
    }

    fn step(at: DateTime<Utc>) -> DateTime<Utc> {
        at + chrono::Duration::minutes(STALL_SECS / 60 + 1)
    }

    #[test]
    fn an_episode_is_announced_only_while_the_job_is_as_the_detector_left_it() {
        let mut job = crate::tree_job::store::TreeJob {
            id: "j".to_owned(),
            root_node_id: "r".to_owned(),
            project_id: None,
            feature_branch: None,
            goal: "g".to_owned(),
            state: "open".to_owned(),
            manifest: crate::tree_job::model::Manifest::new("j", "feat/x", "g", "/repo", &[]),
            contract: None,
            created_at: "2026-01-01T00:00:00Z".to_owned(),
            updated_at: "2026-01-01T00:00:00Z".to_owned(),
        };
        let now = DateTime::parse_from_rfc3339("2026-01-01T00:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        assert!(!announced(&job, "s1", now));
        mark_announced(&mut job, "s1", now);
        assert!(announced(&job, "s1", now));
        job.updated_at = "2026-01-01T01:00:00Z".to_owned();
        assert!(
            announced(&job, "s1", now),
            "a rewrite with the same blockers is still the same episode"
        );
        assert!(
            !announced(&job, "s2", now),
            "different blockers are a new episode"
        );
        assert!(job.manifest.extra.contains_key(ANNOUNCED_KEY));

        // The signature match expires after a day.
        assert!(announced(&job, "s1", now + chrono::Duration::hours(23)));
        assert!(!announced(&job, "s1", now + chrono::Duration::hours(25)));

        // An old mark without `marked_at` never matches by signature.
        let mut old = job.clone();
        old.manifest.extra.insert(
            ANNOUNCED_KEY.to_owned(),
            serde_json::json!({ "at": "2026-01-01T00:00:00Z", "sig": "s1" }),
        );
        assert!(!announced(&old, "s1", now));

        // An empty signature falls back to the `updated_at` rule alone.
        let mut bare = job.clone();
        bare.manifest.extra.remove(ANNOUNCED_KEY);
        mark_announced(&mut bare, "", now);
        assert!(announced(&bare, "", now));
        bare.updated_at = "2026-01-01T02:00:00Z".to_owned();
        assert!(!announced(&bare, "", now), "no signature, no carry-over");
    }

    /// One announced stall, then a rewrite that leaves the blockers alone. Returns the clock at the
    /// rewrite.
    async fn announced_then_rewritten(fx: &Fixture) -> DateTime<Utc> {
        fx.seed_job(JOB, vec![code_branch("api", "green", None)], None)
            .await;
        let at = step(Utc::now());
        check(&fx.state, JOB, at).await.unwrap();
        assert_eq!(feed_lines(fx).await, 1);
        let mut job = fx.job(JOB).await;
        job.updated_at =
            (at + chrono::Duration::seconds(1)).to_rfc3339_opts(chrono::SecondsFormat::Secs, false);
        store::update(&fx.state.pool, &job).await.unwrap();
        at
    }

    #[tokio::test]
    async fn the_same_blockers_within_a_day_are_not_announced_again() {
        let fx = Fixture::new().await;
        let at = announced_then_rewritten(&fx).await;
        check(&fx.state, JOB, at + chrono::Duration::hours(23))
            .await
            .unwrap();
        assert_eq!(feed_lines(&fx).await, 1);
    }

    #[tokio::test]
    async fn the_same_blockers_after_a_day_are_announced_again() {
        let fx = Fixture::new().await;
        let at = announced_then_rewritten(&fx).await;
        check(&fx.state, JOB, at + chrono::Duration::hours(25))
            .await
            .unwrap();
        assert_eq!(feed_lines(&fx).await, 2);
    }

    #[tokio::test]
    async fn an_owner_answer_ends_the_episode_even_with_the_same_blockers() {
        let fx = Fixture::new().await;
        let at = announced_then_rewritten(&fx).await;
        // The question was asked and its decision answered: the mark carries a decision id and no
        // decision is open.
        let mut job = fx.job(JOB).await;
        let sig = job.manifest.extra[ANNOUNCED_KEY]["sig"].clone();
        job.manifest.extra.insert(
            super::ASKED_KEY.to_owned(),
            serde_json::json!({
                "at": "2000-01-01T00:00:00Z",
                "asks": 1,
                "sig": sig,
                "decision_id": "answered-decision",
            }),
        );
        store::update(&fx.state.pool, &job).await.unwrap();
        check(&fx.state, JOB, at + chrono::Duration::hours(1))
            .await
            .unwrap();
        assert_eq!(feed_lines(&fx).await, 2);
    }

    #[tokio::test]
    async fn every_rung_of_one_episode_shares_one_feed_line() {
        let fx = Fixture::new().await;
        fx.seed_job(JOB, vec![code_branch("api", "green", None)], None)
            .await;

        let mut at = Utc::now();
        for _ in 0..4 {
            at = step(at);
            check(&fx.state, JOB, at).await.unwrap();
        }

        assert_eq!(feed_lines(&fx).await, 1);
    }

    #[tokio::test]
    async fn progress_between_two_stalls_gives_each_its_own_line() {
        let fx = Fixture::new().await;
        fx.seed_job(JOB, vec![code_branch("api", "green", None)], None)
            .await;

        let mut at = step(Utc::now());
        check(&fx.state, JOB, at).await.unwrap();
        at = step(at);
        check(&fx.state, JOB, at).await.unwrap();
        assert_eq!(feed_lines(&fx).await, 1);

        // The tree moves: somebody else rewrites the job, and it now waits on something else.
        let mut job = fx.job(JOB).await;
        // The detector stamped `updated_at = at` itself, so the mover must write a different value.
        job.updated_at =
            (at + chrono::Duration::seconds(1)).to_rfc3339_opts(chrono::SecondsFormat::Secs, false);
        job.manifest.branches.get_mut("api").unwrap().state = "fixing".to_owned();
        store::update(&fx.state.pool, &job).await.unwrap();

        at = step(at);
        check(&fx.state, JOB, at).await.unwrap();
        assert_eq!(feed_lines(&fx).await, 2);
    }

    #[tokio::test]
    async fn a_rewrite_with_the_same_blockers_does_not_post_the_line_again() {
        let fx = Fixture::new().await;
        fx.seed_job(JOB, vec![code_branch("api", "green", None)], None)
            .await;

        let mut at = step(Utc::now());
        check(&fx.state, JOB, at).await.unwrap();
        assert_eq!(feed_lines(&fx).await, 1);

        // Several rewrites that change nothing the tree waits on, each followed by a quiet spell.
        for second in 1..=3 {
            let mut job = fx.job(JOB).await;
            job.updated_at = (at + chrono::Duration::seconds(second))
                .to_rfc3339_opts(chrono::SecondsFormat::Secs, false);
            store::update(&fx.state.pool, &job).await.unwrap();

            at = step(at);
            check(&fx.state, JOB, at).await.unwrap();
        }

        assert_eq!(feed_lines(&fx).await, 1);
    }

    #[tokio::test]
    async fn with_the_flag_off_the_ladder_is_the_same_and_still_one_line() {
        let fx = Fixture::new().await;
        fx.seed_job(JOB, vec![code_branch("api", "green", None)], None)
            .await;
        let dir = std::env::temp_dir().join(format!("stalled-episode-{}", std::process::id()));
        std::fs::create_dir_all(dir.join(".nucleos/workflow")).unwrap();
        std::fs::write(
            dir.join(".nucleos/workflow/speed.yaml"),
            "autonomy:\n  tree_decides_itself: false\n",
        )
        .unwrap();
        let mut job = fx.job(JOB).await;
        job.manifest.project_root = dir.to_string_lossy().into_owned();
        store::update(&fx.state.pool, &job).await.unwrap();

        let mut at = Utc::now();
        for _ in 0..6 {
            at = step(at);
            check(&fx.state, JOB, at).await.unwrap();
        }

        assert_eq!(feed_lines(&fx).await, 1);
        std::fs::remove_dir_all(dir).ok();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tree_job::driver::tests::{Fixture, code_branch, root_node_of};

    const JOB: &str = "stall-job";

    fn later(minutes: i64) -> DateTime<Utc> {
        Utc::now() + chrono::Duration::minutes(minutes)
    }

    async fn fresh(fx: &Fixture) {
        let mut job = fx.job(JOB).await;
        job.updated_at = Utc::now().to_rfc3339_opts(SecondsFormat::Secs, false);
        store::update(&fx.state.pool, &job).await.unwrap();
    }

    async fn feed_lines(fx: &Fixture) -> i64 {
        sqlx::query_scalar("SELECT COUNT(*) FROM feed WHERE kind = 'work_tree_stalled'")
            .fetch_one(&fx.state.pool)
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn a_job_that_moved_recently_is_not_stalled() {
        let fx = Fixture::new().await;
        fx.seed_job(JOB, vec![code_branch("api", "green", None)], None)
            .await;
        fresh(&fx).await;

        check(&fx.state, JOB, Utc::now()).await.unwrap();

        assert_eq!(feed_lines(&fx).await, 0);
        assert!(!fx.job(JOB).await.manifest.extra.contains_key(RECORD_KEY));
    }

    #[tokio::test]
    async fn a_live_run_keeps_a_quiet_job_from_being_stalled() {
        let fx = Fixture::new().await;
        fx.seed_job(JOB, vec![code_branch("api", "fixing", None)], None)
            .await;
        fx.run_live(&root_node_of(JOB)).await;

        check(&fx.state, JOB, Utc::now()).await.unwrap();

        assert_eq!(feed_lines(&fx).await, 0);
    }

    #[tokio::test]
    async fn an_open_decision_keeps_a_quiet_job_from_being_stalled() {
        let fx = Fixture::new().await;
        fx.seed_job(JOB, vec![code_branch("api", "green", None)], None)
            .await;
        decisions::ask_pending(&fx.state.pool, JOB, &root_node_of(JOB), "which one?")
            .await
            .unwrap();

        check(&fx.state, JOB, Utc::now()).await.unwrap();

        assert_eq!(feed_lines(&fx).await, 0);
    }

    /// A tree whose node died on the weekly limit waits for the reset: not stalled, no nudge spent.
    #[tokio::test]
    async fn a_tree_paused_on_the_weekly_quota_is_not_stalled_before_its_reset() {
        let fx = Fixture::new().await;
        fx.seed_job(JOB, vec![code_branch("api", "green", None)], None)
            .await;
        let run = fx.run_ended(&root_node_of(JOB), None).await;
        let now = Utc::now();
        let reset = now + chrono::Duration::hours(3);
        let stdout = json!({
            "type": "result", "subtype": "success", "is_error": true,
            "terminal_reason": "api_error", "api_error_status": 429,
            "result": format!("You've hit your weekly limit · resets {} (UTC)", reset.format("%I:%M%P")),
        })
        .to_string();
        sqlx::query("UPDATE runs SET status = 'failed', stdout = ?, completed_at = ? WHERE id = ?")
            .bind(stdout)
            .bind(now.to_rfc3339())
            .bind(run)
            .execute(&fx.state.pool)
            .await
            .unwrap();

        // Quiet for far longer than the stall time, yet before the reset: paused, not stalled.
        for hours in [1, 2] {
            let at = now + chrono::Duration::hours(hours);
            assert!(quiet(&fx.job(JOB).await, at));
            check(&fx.state, JOB, at).await.unwrap();
        }
        assert_eq!(feed_lines(&fx).await, 0);
        assert_eq!(
            nudges_spent(&fx.job(JOB).await),
            0,
            "the pause spends nothing"
        );

        // Past the reset the pause is over: a tree still not moving is stalled as any other.
        check(&fx.state, JOB, now + chrono::Duration::hours(5))
            .await
            .unwrap();
        assert_eq!(feed_lines(&fx).await, 1);
    }

    #[tokio::test]
    async fn a_stalled_job_gets_a_feed_line_and_a_nudge_that_restarts_the_quiet_time() {
        let fx = Fixture::new().await;
        fx.seed_job(JOB, vec![code_branch("api", "green", None)], None)
            .await;
        let mut job = fx.job(JOB).await;
        job.manifest.branches.get_mut("api").unwrap().extra.insert(
            merge_recovery::MERGE_BACKOFF_UNTIL.to_owned(),
            json!(later(60).to_rfc3339()),
        );
        store::update(&fx.state.pool, &job).await.unwrap();

        check(&fx.state, JOB, Utc::now()).await.unwrap();

        assert_eq!(feed_lines(&fx).await, 1);
        let after = fx.job(JOB).await;
        assert_eq!(nudges_spent(&after), 1);
        assert!(
            !merge_recovery::backing_off(&after.manifest.branches["api"].extra),
            "a stale merge backoff is dropped"
        );
        // It moved just now: a second look finds nothing to do.
        check(&fx.state, JOB, Utc::now()).await.unwrap();
        assert_eq!(feed_lines(&fx).await, 1);
    }

    #[tokio::test]
    async fn after_the_nudges_one_diagnose_run_starts_and_then_the_owner_is_asked() {
        let fx = Fixture::new().await;
        fx.seed_job(
            JOB,
            vec![code_branch("api", "green", Some("stall-api"))],
            None,
        )
        .await;
        fx.add_node(JOB, "stall-api", "leaf").await;
        fx.save_launch("stall-api").await;
        fx.run_ended("stall-api", None).await;

        let mut at = Utc::now();
        // The ladder's retries are nudges.
        for _ in 0..4 {
            at += chrono::Duration::minutes(STALL_SECS / 60 + 1);
            check(&fx.state, JOB, at).await.unwrap();
        }
        assert_eq!(fx.launches("stall-api", "rescue-").await, 0);

        at += chrono::Duration::minutes(STALL_SECS / 60 + 1);
        check(&fx.state, JOB, at).await.unwrap();
        assert_eq!(fx.launches("stall-api", "rescue-").await, 1);
        assert!(fx.open_questions(JOB, "stall-api").await.is_empty());

        // The diagnose run ended without moving anything: the owner is asked, once.
        fx.relaunched_run_reports("stall-api", "failed").await;
        for _ in 0..2 {
            at += chrono::Duration::minutes(STALL_SECS / 60 + 1);
            check(&fx.state, JOB, at).await.unwrap();
        }
        assert_eq!(fx.launches("stall-api", "rescue-").await, 1);
        assert_eq!(fx.open_questions(JOB, "stall-api").await.len(), 1);
        assert_eq!(feed_lines(&fx).await, 1, "one line for the whole episode");
    }

    fn mins(from: &str, minutes: i64) -> DateTime<Utc> {
        DateTime::parse_from_rfc3339(from)
            .unwrap()
            .with_timezone(&Utc)
            + chrono::Duration::minutes(minutes)
    }

    async fn decision_count(fx: &Fixture) -> i64 {
        sqlx::query_scalar("SELECT COUNT(*) FROM decisions WHERE tree_id = ?")
            .bind(JOB)
            .fetch_one(&fx.state.pool)
            .await
            .unwrap()
    }

    /// Walks the ladder of a quiet tree with no node of its own until the root is asked, then
    /// closes that decision unanswered, long enough ago for `ask_root`'s own window not to matter.
    async fn asked_and_closed(fx: &Fixture) {
        fx.seed_job(JOB, vec![code_branch("api", "green", None)], None)
            .await;
        let mut at = Utc::now();
        for _ in 0..8 {
            at += chrono::Duration::minutes(STALL_SECS / 60 + 1);
            check(&fx.state, JOB, at).await.unwrap();
            if decision_count(fx).await > 0 {
                break;
            }
        }
        assert_eq!(decision_count(fx).await, 1, "the owner is asked");
        sqlx::query("UPDATE decisions SET status = 'closed', at = '2020-01-01T00:00:00Z'")
            .execute(&fx.state.pool)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn a_closed_unanswered_stall_question_is_not_asked_again_until_the_backoff() {
        let fx = Fixture::new().await;
        asked_and_closed(&fx).await;
        let asked = fx.job(JOB).await;
        let (mark_at, asks, _) = asked_mark(&asked).unwrap();
        assert_eq!(
            mark_at, asked.updated_at,
            "the mark follows the detector's own write"
        );
        assert_eq!(asks, 1);

        // Past the stall time but inside the back-off: nothing is asked, nothing is written.
        for minutes in [31, 45] {
            check(&fx.state, JOB, mins(&mark_at, minutes))
                .await
                .unwrap();
        }
        assert_eq!(decision_count(&fx).await, 1);
        assert_eq!(fx.job(JOB).await.updated_at, asked.updated_at);
        assert_eq!(nudges_spent(&fx.job(JOB).await), 0, "no ladder rerun");

        // Past `STALL_SECS * 2^asks`: asked once more, without a new nudge or diagnose run.
        check(&fx.state, JOB, mins(&mark_at, 61)).await.unwrap();
        assert_eq!(decision_count(&fx).await, 2);
        let again = fx.job(JOB).await;
        assert_eq!(asked_mark(&again).unwrap().1, 2);
        assert_eq!(nudges_spent(&again), 0);
    }

    #[tokio::test]
    async fn a_tree_that_moves_with_a_new_blocker_starts_a_fresh_episode() {
        let fx = Fixture::new().await;
        asked_and_closed(&fx).await;
        let mut job = fx.job(JOB).await;
        let (mark_at, _, _) = asked_mark(&job).unwrap();
        // Somebody else moves the tree, and its branch is now in another state.
        job.manifest.branches.get_mut("api").unwrap().state = "fixing".to_owned();
        job.updated_at = mins(&mark_at, 1).to_rfc3339_opts(SecondsFormat::Secs, false);
        store::update(&fx.state.pool, &job).await.unwrap();

        check(&fx.state, JOB, mins(&mark_at, 32)).await.unwrap();

        let after = fx.job(JOB).await;
        assert!(asked_mark(&after).is_none(), "the old mark is dropped");
        assert_eq!(nudges_spent(&after), 1, "the normal ladder starts again");
        assert_eq!(decision_count(&fx).await, 1);
    }

    #[tokio::test]
    async fn a_tree_that_moves_with_the_same_blockers_keeps_its_backoff() {
        let fx = Fixture::new().await;
        asked_and_closed(&fx).await;
        let mut job = fx.job(JOB).await;
        let (mark_at, _, _) = asked_mark(&job).unwrap();
        job.updated_at = mins(&mark_at, 1).to_rfc3339_opts(SecondsFormat::Secs, false);
        store::update(&fx.state.pool, &job).await.unwrap();

        // The ladder walks on, but the question waits for the back-off.
        for minutes in [32, 63, 94, 125, 156, 187] {
            check(&fx.state, JOB, mins(&mark_at, minutes))
                .await
                .unwrap();
            if minutes < 60 {
                assert_eq!(decision_count(&fx).await, 1);
            }
        }
        assert!(asked_mark(&fx.job(JOB).await).is_some());
    }

    #[tokio::test]
    async fn the_stall_question_names_parked_branches_and_pending_starts() {
        let fx = Fixture::new().await;
        fx.seed_job(
            JOB,
            vec![
                code_branch("api", "parked", None),
                code_branch("web", "fixing", None),
            ],
            None,
        )
        .await;
        let mut job = fx.job(JOB).await;
        job.manifest.branches.get_mut("api").unwrap().park =
            Some(json!({ "prev_state": "fixing", "decision_id": "d1" }));
        job.manifest.extra.insert(
            "pending_starts".to_owned(),
            json!({ "docs": { "reason": "no free slot" } }),
        );

        let text = blockers(&job, &[], Some("last decision (closed): which one?"));
        assert!(text.contains("branch api parked (was fixing)"), "{text}");
        assert!(text.contains("branch web fixing"), "{text}");
        assert!(text.contains("pending start docs (no free slot)"), "{text}");
        assert!(
            text.contains("last decision (closed): which one?"),
            "{text}"
        );
        let red = [(
            "web".to_owned(),
            json!({ "key": "gate", "done": true, "verdict": "failed" }),
        )];
        assert!(blockers(&job, &red, None).contains("branch web gate red"));
        assert!(
            blockers(&job, &[], Some(&"x".repeat(900))).chars().count() <= BLOCKERS_CAP,
            "the blockers are capped"
        );
        assert_eq!(
            blocker_signature(&job, &[]),
            blocker_signature(&job, &[]),
            "the signature is stable"
        );
    }

    #[tokio::test]
    async fn the_question_that_reaches_the_owner_carries_the_blockers() {
        let fx = Fixture::new().await;
        asked_and_closed(&fx).await;
        let question: String = sqlx::query_scalar("SELECT question FROM decisions")
            .fetch_one(&fx.state.pool)
            .await
            .unwrap();
        assert!(
            question.contains(" Blockers: branch api green"),
            "{question}"
        );
    }

    /// A quiet tree whose dead node could get a diagnose run; `extra` goes on its manifest.
    async fn quiet_tree_with(fx: &Fixture, extra: Option<(&str, serde_json::Value)>) {
        fx.seed_job(
            JOB,
            vec![code_branch("api", "green", Some("stall-api"))],
            None,
        )
        .await;
        fx.add_node(JOB, "stall-api", "leaf").await;
        fx.save_launch("stall-api").await;
        fx.run_ended("stall-api", None).await;
        if let Some((key, value)) = extra {
            let mut job = fx.job(JOB).await;
            job.manifest.extra.insert(key.to_owned(), value);
            store::update(&fx.state.pool, &job).await.unwrap();
        }
    }

    /// Walks the whole ladder (nudges, diagnose, question) and asserts none of it happened.
    async fn assert_never_stalled(fx: &Fixture) {
        let mut at = Utc::now();
        for _ in 0..8 {
            at += chrono::Duration::minutes(STALL_SECS / 60 + 1);
            check(&fx.state, JOB, at).await.unwrap();
        }
        assert_eq!(
            feed_lines(fx).await,
            0,
            "waiting for admission is not a stall"
        );
        assert_eq!(nudges_spent(&fx.job(JOB).await), 0);
        assert_eq!(
            fx.launches("stall-api", "rescue-").await,
            0,
            "no diagnose run"
        );
        assert!(fx.open_questions(JOB, "stall-api").await.is_empty());
    }

    #[tokio::test]
    async fn a_quiet_tree_with_only_pending_starts_is_not_stalled_and_starts_no_diagnose_run() {
        let fx = Fixture::new().await;
        let pending = json!({ "web": { "reason": "no free slot" } });
        quiet_tree_with(&fx, Some(("pending_starts", pending))).await;

        assert_never_stalled(&fx).await;
    }

    #[tokio::test]
    async fn a_quiet_root_pending_tree_is_not_stalled() {
        let fx = Fixture::new().await;
        let marker = json!({ "reason": "disk", "since": "2026-12-07T00:00:00Z" });
        quiet_tree_with(&fx, Some((super::super::root_pending::MARKER, marker))).await;

        assert_never_stalled(&fx).await;
    }

    #[tokio::test]
    async fn a_quiet_tree_with_no_pending_start_and_no_live_run_is_still_stalled() {
        let fx = Fixture::new().await;
        // An emptied queue waits on nothing.
        quiet_tree_with(&fx, Some(("pending_starts", json!({})))).await;

        check(&fx.state, JOB, later(STALL_SECS / 60 + 1))
            .await
            .unwrap();

        assert_eq!(feed_lines(&fx).await, 1);
        assert_eq!(nudges_spent(&fx.job(JOB).await), 1);
    }

    /// Parks `name` as an answered branch that waits for a free slot.
    async fn queue_for_slot(fx: &Fixture, name: &str) {
        let mut job = fx.job(JOB).await;
        let branch = job.manifest.branches.get_mut(name).unwrap();
        branch.state = "parked".to_owned();
        branch.park = Some(json!({
            "prev_state": "fixing",
            "decision_id": "d1",
            "queued_resume": { "text": "go", "origin": "owner", "queued_at": "2026-12-27T00:00:00Z" },
        }));
        store::update(&fx.state.pool, &job).await.unwrap();
    }

    #[tokio::test]
    async fn a_quiet_tree_whose_branch_is_queued_for_a_slot_is_not_stalled() {
        let fx = Fixture::new().await;
        quiet_tree_with(&fx, None).await;
        queue_for_slot(&fx, "api").await;

        assert_never_stalled(&fx).await;
    }

    #[tokio::test]
    async fn a_parent_that_only_waits_on_queued_children_is_not_stalled() {
        let fx = Fixture::new().await;
        let mut child = code_branch("web", "building", None);
        child.parent = Some("api".to_owned());
        fx.seed_job(JOB, vec![code_branch("api", "green", None), child], None)
            .await;
        queue_for_slot(&fx, "web").await;

        check(&fx.state, JOB, later(STALL_SECS / 60 + 1))
            .await
            .unwrap();

        assert_eq!(feed_lines(&fx).await, 0);
        assert_eq!(nudges_spent(&fx.job(JOB).await), 0);
    }

    #[tokio::test]
    async fn a_tree_stalled_for_another_branch_is_reported_without_the_queued_one() {
        let fx = Fixture::new().await;
        fx.seed_job(
            JOB,
            vec![
                code_branch("api", "building", None),
                code_branch("web", "green", None),
            ],
            None,
        )
        .await;
        queue_for_slot(&fx, "api").await;

        check(&fx.state, JOB, later(STALL_SECS / 60 + 1))
            .await
            .unwrap();

        assert_eq!(feed_lines(&fx).await, 1);
        let text = blockers(&fx.job(JOB).await, &[], None);
        assert!(text.contains("branch web green"), "{text}");
        assert!(!text.contains("branch api"), "{text}");
    }

    /// A verify ticket with one unit, queued; answers `(ticket id, run id)`.
    async fn queued_ticket(fx: &Fixture) -> (i64, i64) {
        use crate::verify::{runs, store as verify_store};
        let run = runs::enqueue(
            &fx.state.pool,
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
            &fx.state.pool,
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
            &fx.state.pool,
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
        (ticket, run.id)
    }

    async fn wait_on(fx: &Fixture, key: &str, ticket: i64) {
        let mut job = fx.job(JOB).await;
        job.manifest
            .branches
            .get_mut("api")
            .unwrap()
            .extra
            .insert(key.to_owned(), json!({ "ticket": ticket, "head": "abc" }));
        store::update(&fx.state.pool, &job).await.unwrap();
    }

    /// A branch that only waits on a queued verify ticket is not a stalled tree: no feed line, no
    /// nudge, no park, no decision run; once the ticket ends, a quiet tree is stalled as any other.
    /// One fixture per test: a second `Fixture::new` in one test breaks the lock order.
    async fn waiting_on_a_queued_ticket_is_not_stalled(key: &str) {
        let fx = Fixture::new().await;
        fx.seed_job(JOB, vec![code_branch("api", "green", None)], None)
            .await;
        let (ticket, run) = queued_ticket(&fx).await;
        wait_on(&fx, key, ticket).await;

        let mut at = Utc::now();
        for _ in 0..8 {
            at += chrono::Duration::minutes(STALL_SECS / 60 + 1);
            check(&fx.state, JOB, at).await.unwrap();
        }
        assert_eq!(feed_lines(&fx).await, 0, "{key}");
        assert_eq!(nudges_spent(&fx.job(JOB).await), 0, "{key}");
        assert!(fx.open_questions(JOB, &root_node_of(JOB)).await.is_empty());

        sqlx::query("UPDATE verify_runs SET status = 'passed' WHERE id = ?")
            .bind(run)
            .execute(&fx.state.pool)
            .await
            .unwrap();
        // The ticket ending is itself a change: it stamps the job, then the quiet time restarts.
        at += chrono::Duration::minutes(STALL_SECS / 60 + 1);
        check(&fx.state, JOB, at).await.unwrap();
        assert_eq!(
            feed_lines(&fx).await,
            0,
            "{key}: the end of the ticket is progress"
        );
        at += chrono::Duration::minutes(STALL_SECS / 60 + 1);
        check(&fx.state, JOB, at).await.unwrap();
        assert_eq!(feed_lines(&fx).await, 1, "{key}: stalled once it ended");
    }

    #[tokio::test]
    async fn a_branch_waiting_on_a_queued_gate_ticket_is_not_stalled() {
        waiting_on_a_queued_ticket_is_not_stalled("gate_ticket").await;
    }

    #[tokio::test]
    async fn a_branch_waiting_on_a_queued_gate_check_ticket_is_not_stalled() {
        waiting_on_a_queued_ticket_is_not_stalled("gate_check_ticket").await;
    }

    #[tokio::test]
    async fn a_branch_waiting_on_a_queued_gate_recheck_ticket_is_not_stalled() {
        waiting_on_a_queued_ticket_is_not_stalled("gate_recheck_ticket").await;
    }

    #[tokio::test]
    async fn a_gate_ticket_changing_state_stamps_the_job_and_names_the_wait() {
        let fx = Fixture::new().await;
        fx.seed_job(JOB, vec![code_branch("api", "green", None)], None)
            .await;
        let (ticket, run) = queued_ticket(&fx).await;
        wait_on(&fx, "gate_check_ticket", ticket).await;

        let first = Utc::now() + chrono::Duration::minutes(5);
        check(&fx.state, JOB, first).await.unwrap();
        let job = fx.job(JOB).await;
        assert_eq!(
            DateTime::parse_from_rfc3339(&job.updated_at)
                .unwrap()
                .timestamp(),
            first.timestamp()
        );
        let progress = gate_progress(&fx.state, &job).await.unwrap();
        assert!(waits_on_verify(&progress));
        assert_eq!(progress[0].1["units"][0]["status"], "queued");

        // Unchanged ticket: no new stamp.
        check(&fx.state, JOB, first + chrono::Duration::minutes(5))
            .await
            .unwrap();
        assert_eq!(fx.job(JOB).await.updated_at, job.updated_at);

        sqlx::query("UPDATE verify_runs SET status = 'running' WHERE id = ?")
            .bind(run)
            .execute(&fx.state.pool)
            .await
            .unwrap();
        let later = first + chrono::Duration::minutes(10);
        check(&fx.state, JOB, later).await.unwrap();
        assert_eq!(
            DateTime::parse_from_rfc3339(&fx.job(JOB).await.updated_at)
                .unwrap()
                .timestamp(),
            later.timestamp()
        );
    }

    /// The stored view names only the finished check ticket while the branch waits on its gate
    /// ticket: the read shows both as they are now, the live one first, and writes nothing.
    #[tokio::test]
    async fn the_read_view_shows_the_live_gate_ticket_a_stored_view_omits() {
        let fx = Fixture::new().await;
        fx.seed_job(
            JOB,
            vec![
                code_branch("api", "green", None),
                code_branch("web", "green", None),
            ],
            None,
        )
        .await;
        let (check_ticket, check_run) = queued_ticket(&fx).await;
        sqlx::query("UPDATE verify_runs SET status = 'passed' WHERE id = ?")
            .bind(check_run)
            .execute(&fx.state.pool)
            .await
            .unwrap();
        let (gate_ticket, _) = queued_ticket(&fx).await;
        wait_on(&fx, "gate_check_ticket", check_ticket).await;
        wait_on(&fx, "gate_ticket", gate_ticket).await;
        let mut job = fx.job(JOB).await;
        let stale = json!([{ "ticket": check_ticket, "waiting_on_verify": true }]);
        for branch in job.manifest.branches.values_mut() {
            branch.extra.insert(GATE_VIEW_KEY.to_owned(), stale.clone());
        }
        store::update(&fx.state.pool, &job).await.unwrap();
        let stored = serde_json::to_value(&job.manifest).unwrap();

        let mut shown = stored.clone();
        refresh_gate_views(&fx.state.pool, &job.manifest, &mut shown)
            .await
            .unwrap();

        let views = &shown["branches"]["api"][GATE_VIEW_KEY];
        assert_eq!(views[0]["key"], "gate_ticket");
        assert_eq!(views[0]["ticket"], gate_ticket);
        assert_eq!(views[0]["waiting_on_verify"], true);
        assert!(views[0]["last_progress_at"].is_string());
        assert_eq!(views[1]["ticket"], check_ticket);
        assert_eq!(views[1]["done"], true);
        assert!(shown["branches"]["web"].get(GATE_VIEW_KEY).is_none());
        let after = serde_json::to_value(&fx.job(JOB).await.manifest).unwrap();
        assert_eq!(after, stored);
    }

    #[tokio::test]
    async fn a_finished_job_is_never_stalled() {
        let fx = Fixture::new().await;
        fx.seed_job(JOB, vec![code_branch("api", "merged", None)], None)
            .await;
        let mut job = fx.job(JOB).await;
        job.state = JOB_TERMINAL_STATE.to_owned();
        store::update(&fx.state.pool, &job).await.unwrap();

        check(&fx.state, JOB, Utc::now()).await.unwrap();

        assert_eq!(feed_lines(&fx).await, 0);
    }

    #[test]
    fn a_record_from_an_earlier_stall_counts_for_nothing() {
        let mut job = TreeJob {
            id: "j".to_owned(),
            root_node_id: "r".to_owned(),
            project_id: None,
            feature_branch: None,
            goal: "g".to_owned(),
            state: "open".to_owned(),
            manifest: crate::tree_job::model::Manifest::new("j", "feat/x", "g", "/repo", &[]),
            contract: None,
            created_at: "2026-01-01T00:00:00Z".to_owned(),
            updated_at: "2026-01-01T00:00:00Z".to_owned(),
        };
        record(
            &mut job,
            2,
            DateTime::parse_from_rfc3339("2026-01-01T00:00:00Z")
                .unwrap()
                .into(),
        );
        assert_eq!(nudges_spent(&job), 2);
        job.updated_at = "2026-01-01T01:00:00Z".to_owned();
        assert_eq!(nudges_spent(&job), 0);
    }
}
