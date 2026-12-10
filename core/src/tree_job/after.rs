//! A tree job that waits for another tree to land ("after").
//!
//! `POST /trees` with `after: <tree id>` stores the job with a mark in `manifest.extra["after"]`
//! (`{tree, since, reason}`) and starts no root run: the job stays `open`, holds no admission slot
//! and no worktree, and its feature branch is cut only when the root starts. The driver calls
//! `release` once per sweep, outside the job lock: when the predecessor has landed (or ended empty,
//! or held on the same feature branch) the mark is removed and the root starts the way `POST /trees`
//! starts it. A predecessor that can never satisfy the wait (abandoned, unknown, finished without a
//! landing) never starts the job and never cascades: the owner is asked once on the waiting root.
//! An answer asking to launch without `after` drops the mark and starts the root; both the answer
//! path and the sweep act on it, so a crash between the answer and the start is repaired.

use axum::Json;
use axum::http::StatusCode;
use chrono::{SecondsFormat, Utc};
use serde_json::{Value, json};

use super::decisions;
use super::http::{job_lock, refuse};
use super::model::JOB_TERMINAL_STATE;
use super::store::{self, TreeJob};
use crate::state::AppState;

/// The key of the mark in `manifest.extra`.
pub const MARKER: &str = "after";

/// What the refused-wait question offers; it also tells that question from the root's other ones.
const LAUNCH_WITHOUT: &str = "launch it again without `after`";

/// The openings of an answer that takes the offer, as words (case and backticks already dropped).
const WITHOUT_PHRASES: [&str; 4] = [
    "launch it again without after",
    "launch again without after",
    "launch it without after",
    "launch without after",
];

/// Held while a released root starts, so the sweep and the answer path never start it side by side.
static STARTING: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// Whether `answer` opens with the offer to launch without `after`. Case, backticks and the
/// punctuation around words are ignored and more text may follow. Anything before the phrase (a
/// negation, say) makes it another answer.
pub fn asks_without_after(answer: &str) -> bool {
    let lowered = answer.to_lowercase().replace('`', "");
    let words: Vec<&str> = lowered
        .split_whitespace()
        .map(|word| word.trim_matches(|c: char| c.is_ascii_punctuation()))
        .filter(|word| !word.is_empty())
        .collect();
    WITHOUT_PHRASES.iter().any(|phrase| {
        let phrase: Vec<&str> = phrase.split(' ').collect();
        words.starts_with(&phrase)
    })
}

fn stamp() -> String {
    Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true)
}

/// The mark a job waiting on `tree` carries.
pub fn mark_value(tree: &str, since: &str, reason: &str) -> Value {
    json!({ "tree": tree, "since": since, "reason": reason })
}

/// True while the job waits for its predecessor: it has the mark and is not finished (an abandoned
/// waiting job keeps a stale mark that must not count).
pub fn is_waiting(job: &TreeJob) -> bool {
    job.state != JOB_TERMINAL_STATE && job.manifest.extra.contains_key(MARKER)
}

/// The predecessor the job waits on, if it waits.
pub fn predecessor_of(job: &TreeJob) -> Option<String> {
    if !is_waiting(job) {
        return None;
    }
    job.manifest.extra[MARKER]["tree"]
        .as_str()
        .map(str::to_owned)
}

/// The `waiting_after` view (`{tree, since, reason}`) of a waiting job, `null` otherwise.
pub fn view(job: &TreeJob) -> Value {
    if is_waiting(job) {
        job.manifest.extra[MARKER].clone()
    } else {
        Value::Null
    }
}

/// What a predecessor's state means for the job that waits on it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Verdict {
    /// The predecessor is done: the waiting job may start.
    Satisfied,
    /// Not yet: the reason is kept on the mark.
    Waiting(String),
    /// Never: the wait cannot end by itself, the owner decides.
    Refused(String),
}

/// Evaluates `pred` for a successor that will work on `successor_branch`.
pub fn evaluate(pred: &TreeJob, successor_branch: Option<&str>) -> Verdict {
    let extra = &pred.manifest.extra;
    if pred.state != JOB_TERMINAL_STATE {
        if let Some(refusal) = extra.get("land_refusal").and_then(Value::as_str) {
            return Verdict::Waiting(format!("the landing of {} was refused: {refusal}", pred.id));
        }
        if is_waiting(pred) {
            return Verdict::Waiting(format!("{} is itself waiting for another tree", pred.id));
        }
        return Verdict::Waiting(format!("{} has not landed yet", pred.id));
    }
    if extra
        .get("finish")
        .is_some_and(|finish| finish["status"] == json!("abandoned"))
    {
        return Verdict::Refused(format!("{} was abandoned", pred.id));
    }
    match extra.get("landing").and_then(Value::as_str) {
        Some("integration") => {
            if extra.get("land_sha").and_then(Value::as_str).is_some() {
                Verdict::Satisfied
            } else {
                Verdict::Refused(format!("{} finished without a landing", pred.id))
            }
        }
        Some("held") => {
            // An empty tree has nothing to wait for; held work is on its feature branch, so only a
            // successor on that same branch builds on it.
            let empty = extra.get("empty").and_then(Value::as_bool) == Some(true);
            let same_branch =
                successor_branch.is_some() && successor_branch == pred.feature_branch.as_deref();
            if empty || same_branch {
                Verdict::Satisfied
            } else {
                Verdict::Refused(format!(
                    "{} is held with work on {:?}, not on the branch of the waiting tree",
                    pred.id,
                    pred.feature_branch.as_deref().unwrap_or("")
                ))
            }
        }
        _ => Verdict::Refused(format!("{} finished without a landing", pred.id)),
    }
}

/// One driver step of a waiting job. Quiet while the predecessor has not landed; at the transition
/// to satisfied it starts the root (one feed line); when the wait can never end it asks the owner
/// once on the waiting root. Takes the job lock itself: the caller must not hold it.
pub async fn release(state: &AppState, job_id: &str) -> Result<(), String> {
    let Some(job) = store::load(&state.pool, job_id)
        .await
        .map_err(|e| e.to_string())?
    else {
        return Ok(());
    };
    let Some(pred_id) = predecessor_of(&job) else {
        return Ok(());
    };
    match verdict_on(state, &job, &pred_id).await? {
        Verdict::Waiting(reason) => note_reason(state, job_id, &reason).await,
        Verdict::Refused(reason) => {
            if answered_without(state, &job, &pred_id).await? {
                return release_root(state, job_id, &dropped_line(job_id, &pred_id))
                    .await
                    .map(|_| ());
            }
            let question = format!(
                "Tree {job_id} waits for tree {pred_id}, which will never land: {reason}. \
                 Abandon this tree, or {LAUNCH_WITHOUT}."
            );
            decisions::park_or_ask(&state.pool, job_id, &job.root_node_id, &question)
                .await
                .map(|_| ())
                .map_err(|e| e.to_string())
        }
        Verdict::Satisfied => {
            let line = format!("tree job {job_id}: {pred_id} landed, so the root run is released");
            release_root(state, job_id, &line).await.map(|_| ())
        }
    }
}

async fn verdict_on(state: &AppState, job: &TreeJob, pred_id: &str) -> Result<Verdict, String> {
    let pred = store::load(&state.pool, pred_id)
        .await
        .map_err(|e| e.to_string())?;
    Ok(match pred {
        Some(pred) => evaluate(&pred, job.feature_branch.as_deref()),
        None => Verdict::Refused(format!("tree {pred_id} does not exist")),
    })
}

/// Whether the latest refused-wait question about `pred_id` was answered with the offer to launch
/// without `after`.
async fn answered_without(state: &AppState, job: &TreeJob, pred_id: &str) -> Result<bool, String> {
    let latest: Option<(String, Option<String>)> = sqlx::query_as(
        "SELECT status, answer FROM decisions
         WHERE node_id = ? AND instr(question, ?) > 0 AND instr(question, ?) > 0
         ORDER BY rowid DESC LIMIT 1",
    )
    .bind(&job.root_node_id)
    .bind(format!("waits for tree {pred_id},"))
    .bind(LAUNCH_WITHOUT)
    .fetch_optional(&state.pool)
    .await
    .map_err(|e| e.to_string())?;
    Ok(latest.is_some_and(|(status, answer)| {
        status == decisions::STATUS_ANSWERED && answer.as_deref().is_some_and(asks_without_after)
    }))
}

/// The job whose refused wait `answer` to `decision_id` ends by launching without `after`: the
/// decision is that question, on the root of a job still waiting on a tree that will never land.
/// Read before the answer is recorded, since the sweep may act on it right after.
pub(super) async fn wants_launch_without(
    state: &AppState,
    decision_id: &str,
    answer: &str,
) -> Option<String> {
    if !asks_without_after(answer) {
        return None;
    }
    let decision = decisions::get(&state.pool, decision_id).await.ok()??;
    if !decision.question.contains(LAUNCH_WITHOUT) {
        return None;
    }
    let job = store::load(&state.pool, &decision.tree_id?).await.ok()??;
    if decision.node_id.as_deref() != Some(job.root_node_id.as_str()) {
        return None;
    }
    let pred_id = predecessor_of(&job)?;
    match verdict_on(state, &job, &pred_id).await {
        Ok(Verdict::Refused(_)) => Some(job.id),
        _ => None,
    }
}

/// Drops the mark of `job_id` and starts its root, once the answer is recorded. Answers the root's
/// run id, `None` when the start was refused (the retry takes over). A failure here is logged: the
/// next sweep reads the recorded answer and does it again.
pub(super) async fn launch_without(state: &AppState, job_id: &str) -> Option<i64> {
    match launch_without_steps(state, job_id).await {
        Ok(run_id) => run_id,
        Err(error) => {
            tracing::warn!(job = %job_id, %error, "could not launch the tree without `after`");
            None
        }
    }
}

async fn launch_without_steps(state: &AppState, job_id: &str) -> Result<Option<i64>, String> {
    let Some(job) = store::load(&state.pool, job_id)
        .await
        .map_err(|e| e.to_string())?
    else {
        return Ok(None);
    };
    if let Some(pred_id) = predecessor_of(&job)
        && let Some(run_id) = release_root(state, job_id, &dropped_line(job_id, &pred_id)).await?
    {
        return Ok(Some(run_id));
    }
    // The sweep may have started it first: the start replays and answers the same run. A refused
    // start is left to its retry.
    let _starting = STARTING.lock().await;
    let Some(job) = store::load(&state.pool, job_id)
        .await
        .map_err(|e| e.to_string())?
    else {
        return Ok(None);
    };
    if job.state == JOB_TERMINAL_STATE
        || is_waiting(&job)
        || job.manifest.extra.contains_key(super::root_pending::MARKER)
    {
        return Ok(None);
    }
    super::root::start(state, &job).await.map(Some)
}

fn dropped_line(job_id: &str, pred_id: &str) -> String {
    format!("tree job {job_id}: the owner dropped `after` {pred_id}, so the root run is released")
}

/// Starts the root of a released job, then removes the mark. Starting first means a crash in
/// between repeats the start (idempotent by its launch key) instead of leaving an open job with
/// no mark and no root. Whoever removes the mark writes `line` to the feed. Answers the run id of
/// the start made here, `None` when it was refused or the job does not wait.
async fn release_root(state: &AppState, job_id: &str, line: &str) -> Result<Option<i64>, String> {
    let _starting = STARTING.lock().await;
    let Some(job) = store::load(&state.pool, job_id)
        .await
        .map_err(|e| e.to_string())?
    else {
        return Ok(None);
    };
    if !is_waiting(&job) {
        return Ok(None);
    }
    let started = super::root_pending::start(state, &job).await;
    if let Err(reason) = &started {
        // `root_pending::start` marked the refusal: its sweep retry takes over from here.
        tracing::warn!(job = %job.id, %reason, "released tree job root run did not start");
    }
    let started = started.ok();
    {
        let lock = job_lock(job_id);
        let _guard = lock.lock().await;
        let Some(mut stored) = store::load(&state.pool, job_id)
            .await
            .map_err(|e| e.to_string())?
        else {
            return Ok(started);
        };
        if stored.manifest.extra.remove(MARKER).is_none() {
            return Ok(started);
        }
        stored.updated_at = stamp();
        store::update(&state.pool, &stored)
            .await
            .map_err(|e| e.to_string())?;
    }
    let _ = crate::feed::append(
        &state.pool,
        None,
        "work_tree_after_released",
        line,
        None,
        None,
    )
    .await;
    Ok(started)
}

/// Keeps the latest reason on the mark, so `waiting_after.reason` answers why it still waits.
async fn note_reason(state: &AppState, job_id: &str, reason: &str) -> Result<(), String> {
    let lock = job_lock(job_id);
    let _guard = lock.lock().await;
    let Some(mut job) = store::load(&state.pool, job_id)
        .await
        .map_err(|e| e.to_string())?
    else {
        return Ok(());
    };
    if !is_waiting(&job) || job.manifest.extra[MARKER]["reason"].as_str() == Some(reason) {
        return Ok(());
    }
    if let Some(mark) = job.manifest.extra.get_mut(MARKER) {
        mark["reason"] = json!(reason);
    }
    job.updated_at = stamp();
    store::update(&state.pool, &job)
        .await
        .map_err(|e| e.to_string())
}

/// The refusal `POST /trees` answers with: a status and an `{error}` body.
pub(super) type Refusal = (StatusCode, Json<Value>);

/// The rules of `after` at launch. `Ok(Some((tree, reason)))` when the job must wait,
/// `Ok(None)` when no `after` was asked (blank counts as absent) or the predecessor is already
/// satisfied (the root starts at once, no mark), a refusal otherwise.
pub(super) async fn at_launch(
    state: &AppState,
    id: &str,
    requested: Option<&str>,
    project_id: &str,
    feature_branch: &str,
) -> Result<Option<(String, String)>, Refusal> {
    let Some(pred_id) = requested.map(str::trim).filter(|after| !after.is_empty()) else {
        return Ok(None);
    };
    if pred_id == id {
        return Err(refuse(
            StatusCode::BAD_REQUEST,
            format!("tree {id} cannot wait for itself"),
        ));
    }
    let pred = store::load(&state.pool, pred_id)
        .await
        .map_err(|error| refuse(StatusCode::INTERNAL_SERVER_ERROR, error.to_string()))?;
    let Some(pred) = pred else {
        return Err(refuse(
            StatusCode::NOT_FOUND,
            format!("after: tree {pred_id} does not exist"),
        ));
    };
    if pred.project_id.as_deref() != Some(project_id) {
        return Err(refuse(
            StatusCode::BAD_REQUEST,
            format!("after: tree {pred_id} belongs to another project than {project_id}"),
        ));
    }
    match evaluate(&pred, Some(feature_branch)) {
        Verdict::Satisfied => Ok(None),
        Verdict::Waiting(reason) => Ok(Some((pred_id.to_owned(), reason))),
        Verdict::Refused(reason) => Err(refuse(
            StatusCode::CONFLICT,
            format!("after: {reason}, so tree {id} would wait for ever"),
        )),
    }
}

/// Says in the feed that job `id` was stored waiting for `pred_id` (one line per transition).
pub(super) async fn announce_waiting(state: &AppState, id: &str, pred_id: &str, reason: &str) {
    let line = format!("tree job {id} waits for tree {pred_id}: {reason}");
    let _ = crate::feed::append(
        &state.pool,
        None,
        "work_tree_waiting_after",
        &line,
        None,
        None,
    )
    .await;
}

/// The `POST /trees` answer of a waiting job, `None` when the job does not wait.
pub(super) fn summary(job: &TreeJob, replayed: bool) -> Option<Value> {
    is_waiting(job).then(|| {
        let mark = view(job);
        json!({
            "id": job.id,
            "root_node_id": job.root_node_id,
            "state": "waiting_after",
            "after": mark["tree"],
            "reason": mark["reason"],
            "replayed": replayed,
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tree_job::model::Manifest;

    fn job(id: &str, branch: &str, state: &str) -> TreeJob {
        TreeJob {
            id: id.to_owned(),
            root_node_id: format!("{id}-root"),
            project_id: Some("project-0".to_owned()),
            feature_branch: Some(branch.to_owned()),
            manifest: Manifest::new(id, branch, "goal", "/repo", &[]),
            goal: "goal".to_owned(),
            state: state.to_owned(),
            contract: None,
            created_at: "t".to_owned(),
            updated_at: "t".to_owned(),
        }
    }

    fn finished(id: &str, branch: &str, extra: &[(&str, Value)]) -> TreeJob {
        let mut pred = job(id, branch, JOB_TERMINAL_STATE);
        for (key, value) in extra {
            pred.manifest.extra.insert((*key).to_owned(), value.clone());
        }
        pred
    }

    #[test]
    fn the_offer_is_recognised_whatever_its_dressing() {
        for answer in [
            "Launch it again without `after`",
            "launch it again without after.",
            "LAUNCH AGAIN WITHOUT `AFTER`!",
            "\"Launch without after\", the other tree is gone",
        ] {
            assert!(asks_without_after(answer), "{answer}");
        }
        for answer in [
            "do not launch without after",
            "Don't launch it again without `after`",
            "Abandon this tree",
            "abandon it, do not launch it again without after",
            "launch it again",
            "launch without afterthought",
        ] {
            assert!(!asks_without_after(answer), "{answer}");
        }
    }

    #[test]
    fn a_landed_predecessor_satisfies() {
        let pred = finished(
            "a",
            "feat/a",
            &[
                ("landing", json!("integration")),
                ("land_sha", json!("abc")),
            ],
        );
        assert_eq!(evaluate(&pred, Some("feat/b")), Verdict::Satisfied);
    }

    #[test]
    fn an_integration_finish_without_a_sha_is_refused() {
        let pred = finished("a", "feat/a", &[("landing", json!("integration"))]);
        assert!(matches!(evaluate(&pred, None), Verdict::Refused(_)));
    }

    #[test]
    fn an_empty_held_predecessor_satisfies() {
        let pred = finished(
            "a",
            "feat/a",
            &[("landing", json!("held")), ("empty", json!(true))],
        );
        assert_eq!(evaluate(&pred, Some("feat/b")), Verdict::Satisfied);
    }

    #[test]
    fn a_held_predecessor_with_work_satisfies_only_on_the_same_branch() {
        let pred = finished("a", "feat/a", &[("landing", json!("held"))]);
        assert_eq!(evaluate(&pred, Some("feat/a")), Verdict::Satisfied);
        assert!(matches!(
            evaluate(&pred, Some("feat/b")),
            Verdict::Refused(_)
        ));
    }

    #[test]
    fn an_abandoned_predecessor_is_refused() {
        let pred = finished(
            "a",
            "feat/a",
            &[("finish", json!({"status": "abandoned", "reason": "x"}))],
        );
        assert!(matches!(
            evaluate(&pred, Some("feat/a")),
            Verdict::Refused(_)
        ));
    }

    #[test]
    fn an_open_predecessor_waits_and_keeps_the_land_refusal() {
        let mut pred = job("a", "feat/a", "open");
        assert!(matches!(evaluate(&pred, None), Verdict::Waiting(_)));
        pred.manifest
            .extra
            .insert("land_refusal".to_owned(), json!("the gate is red"));
        match evaluate(&pred, None) {
            Verdict::Waiting(reason) => assert!(reason.contains("the gate is red"), "{reason}"),
            other => panic!("expected Waiting, got {other:?}"),
        }
    }

    #[test]
    fn a_finished_job_is_not_waiting_even_with_a_stale_mark() {
        let mut waiting = job("b", "feat/b", "open");
        waiting
            .manifest
            .extra
            .insert(MARKER.to_owned(), mark_value("a", "t", "r"));
        assert!(is_waiting(&waiting));
        assert_eq!(predecessor_of(&waiting).as_deref(), Some("a"));
        waiting.state = JOB_TERMINAL_STATE.to_owned();
        assert!(!is_waiting(&waiting));
        assert_eq!(view(&waiting), Value::Null);
    }
}
