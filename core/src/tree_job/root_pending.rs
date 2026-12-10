//! A tree job whose root run has not started yet ("root pending").
//!
//! `POST /trees` stores the job and then starts the root run. When that start is refused (the disk
//! floor, a git failure), the job stays `open` and carries a marker in `manifest.extra` with the
//! reason. The driver retries the start on each sweep until it works; the marker is then cleared.

use chrono::{SecondsFormat, Utc};
use serde_json::json;

use super::http::job_lock;
use super::model::JOB_TERMINAL_STATE;
use super::store::{self, TreeJob};
use crate::state::AppState;

/// The key of the marker in `manifest.extra`.
pub const MARKER: &str = "root_start";

/// Why the root run has not started, if the job is waiting for it.
pub fn reason_of(job: &TreeJob) -> Option<String> {
    job.manifest
        .extra
        .get(MARKER)
        .and_then(|marker| marker["reason"].as_str())
        .map(str::to_owned)
}

fn stamp() -> String {
    Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true)
}

/// Starts the root run. A refusal is recorded on the job (the earliest `since` is kept) and
/// returned; a success clears an earlier mark. A failed marker write never masks the result.
/// Takes the job lock itself, after `root::start` is done: the caller must not hold it.
pub async fn start(state: &AppState, job: &TreeJob) -> Result<i64, String> {
    let result = super::root::start(state, job).await;
    let marked = match &result {
        Ok(_) => clear(state, &job.id).await,
        Err(reason) => mark(state, &job.id, reason).await,
    };
    if let Err(error) = marked {
        tracing::warn!(job = %job.id, %error, "tree job root start marker was not updated");
    }
    result
}

async fn mark(state: &AppState, job_id: &str, reason: &str) -> Result<(), String> {
    let lock = job_lock(job_id);
    let _guard = lock.lock().await;
    let Some(mut job) = store::load(&state.pool, job_id)
        .await
        .map_err(|e| e.to_string())?
    else {
        return Ok(());
    };
    let now = stamp();
    let since = job
        .manifest
        .extra
        .get(MARKER)
        .and_then(|marker| marker["since"].as_str())
        .map_or_else(|| now.clone(), str::to_owned);
    job.manifest.extra.insert(
        MARKER.to_owned(),
        json!({ "reason": reason, "since": since, "at": now }),
    );
    job.updated_at = now;
    store::update(&state.pool, &job)
        .await
        .map_err(|e| e.to_string())
}

async fn clear(state: &AppState, job_id: &str) -> Result<(), String> {
    let lock = job_lock(job_id);
    let _guard = lock.lock().await;
    let Some(mut job) = store::load(&state.pool, job_id)
        .await
        .map_err(|e| e.to_string())?
    else {
        return Ok(());
    };
    if job.manifest.extra.remove(MARKER).is_none() {
        return Ok(());
    }
    job.updated_at = stamp();
    store::update(&state.pool, &job)
        .await
        .map_err(|e| e.to_string())
}

/// Seconds a root start refused for admission waits before its next try. A full admission book
/// does not free up in a few seconds, and hundreds of queued roots retrying every sweep flood it.
pub const ADMISSION_BACKOFF_SECS: i64 = 120;

/// Whether `job`'s last start was refused by admission (`not admitted`) less than
/// [`ADMISSION_BACKOFF_SECS`] before `now`: the sweep then leaves it alone.
pub fn admission_backoff_active(job: &TreeJob, now: chrono::DateTime<Utc>) -> bool {
    let Some(marker) = job.manifest.extra.get(MARKER) else {
        return false;
    };
    if !marker["reason"]
        .as_str()
        .is_some_and(|reason| reason.contains("not admitted"))
    {
        return false;
    }
    marker["at"]
        .as_str()
        .and_then(|at| chrono::DateTime::parse_from_rfc3339(at).ok())
        .is_some_and(|at| (now - at.with_timezone(&Utc)).num_seconds() < ADMISSION_BACKOFF_SECS)
}

/// One driver retry of a pending root start. Quiet while it is still refused: the reason is
/// already on the job, so nothing is announced on every sweep.
pub async fn retry(state: &AppState, job_id: &str) -> Result<(), String> {
    let Some(job) = store::load(&state.pool, job_id)
        .await
        .map_err(|e| e.to_string())?
    else {
        return Ok(());
    };
    if job.state == JOB_TERMINAL_STATE || reason_of(&job).is_none() {
        return Ok(());
    }
    // Past the cap `root::retry_failed_starts` asks the owner (`park_or_ask`); retrying here every
    // sweep would never let it stop, and its answer is the fresh allowance.
    if super::root::start_exhausted(&job) {
        return Ok(());
    }
    if admission_backoff_active(&job, Utc::now()) {
        return Ok(());
    }
    match start(state, &job).await {
        Ok(_) => {
            let line = format!(
                "tree job {}: root run started after an earlier refusal",
                job.id
            );
            let _ = crate::feed::append(
                &state.pool,
                None,
                "work_tree_root_started",
                &line,
                None,
                None,
            )
            .await;
        }
        Err(reason) => {
            tracing::warn!(job = %job_id, %reason, "tree job root run still not started");
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tree_job::model::Manifest;

    fn job_marked(reason: &str, at: &str) -> TreeJob {
        let mut manifest = Manifest::new("j", "feat/t", "goal", "C:/p", &[]);
        manifest.extra.insert(
            MARKER.to_owned(),
            json!({ "reason": reason, "since": at, "at": at }),
        );
        TreeJob {
            id: "j".to_owned(),
            root_node_id: "r".to_owned(),
            project_id: None,
            feature_branch: None,
            goal: "goal".to_owned(),
            state: "open".to_owned(),
            manifest,
            contract: None,
            created_at: at.to_owned(),
            updated_at: at.to_owned(),
        }
    }

    fn at_time(at: &str) -> chrono::DateTime<Utc> {
        chrono::DateTime::parse_from_rfc3339(at)
            .unwrap()
            .with_timezone(&Utc)
    }

    #[test]
    fn an_admission_refusal_backs_off_then_lets_the_retry_through() {
        let at = "2026-11-22T10:00:00+00:00";
        let job = job_marked("the branch is not admitted: units 8/8", at);
        let t0 = at_time(at);
        assert!(admission_backoff_active(
            &job,
            t0 + chrono::Duration::seconds(5)
        ));
        assert!(!admission_backoff_active(
            &job,
            t0 + chrono::Duration::seconds(ADMISSION_BACKOFF_SECS + 1)
        ));
    }

    #[test]
    fn another_refusal_is_not_backed_off() {
        let at = "2026-11-22T10:00:00+00:00";
        let job = job_marked("git failed", at);
        assert!(!admission_backoff_active(&job, at_time(at)));
    }
}
