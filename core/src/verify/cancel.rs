//! `POST /verify/cancel`: ends one verify unit by id, whatever state it is in.
//!
//! A queued row is cancelled where it stands. A running row this daemon is driving is signalled
//! through its per-id handle, so `run_unit` drops the runner future and the process tree dies with
//! it. A running row nothing drives (a ghost) is just closed. A finished row is left alone.
//!
//! Every ended-by-cancel row is `errored` with a `cancelled: ...` note in `output_tail`, the
//! convention `runs::cancel_queued` already set: there is no `cancelled` status for readers to know.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard};

use crate::execution::job::recorded::{Watch, record_on};

use axum::Json;
use axum::http::StatusCode;
use serde::{Deserialize, Serialize};
use tokio::sync::Notify;

use crate::verify::exec::Executor;
use crate::verify::runs::{self as verify_runs, STATUS_ERRORED, STATUS_QUEUED, STATUS_RUNNING};

const NOTE_QUEUED: &str = "cancelled: the unit was cancelled before it started";
const NOTE_LIVE: &str =
    "cancelled: the unit was cancelled while running; its process tree was killed";
const NOTE_GHOST: &str =
    "cancelled: the unit was cancelled; it was marked running but nothing was driving it";

/// One cancel handle per unit this executor is driving. `notify_one` keeps a permit when nobody
/// waits yet, so a cancel that lands before `run_unit` starts selecting is not lost.
#[derive(Default)]
pub(crate) struct Handles(Mutex<HashMap<i64, Arc<Notify>>>);

impl Handles {
    fn lock(&self) -> MutexGuard<'_, HashMap<i64, Arc<Notify>>> {
        self.0
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// The handle for `id`, created now; the unit's reservation owns it until it drops.
    pub(crate) fn register(&self, id: i64) -> Arc<Notify> {
        let handle = Arc::new(Notify::new());
        self.lock().insert(id, Arc::clone(&handle));
        handle
    }

    pub(crate) fn remove(&self, id: i64) {
        self.lock().remove(&id);
    }

    /// Wakes the unit's task; `false` when this executor is not driving `id`.
    fn signal(&self, id: i64) -> bool {
        let handle = self.lock().get(&id).cloned();
        match handle {
            Some(handle) => {
                handle.notify_one();
                true
            }
            None => false,
        }
    }

    /// Whether this executor is driving `id` right now.
    pub(crate) fn contains(&self, id: i64) -> bool {
        self.lock().contains_key(&id)
    }
}

/// Wakes the unit's task so `run_unit` drops its runner future and the process tree dies. `false`
/// when this executor is not driving `id`. The caller has already settled the row.
pub(crate) fn signal_unit(executor: &Executor, id: i64) -> bool {
    executor.cancels.signal(id)
}

/// What a cancel did to the row.
#[derive(Debug, PartialEq, Eq)]
pub enum Outcome {
    /// Queued row ended before it ever ran.
    Queued,
    /// Running row this daemon drives: its process tree is being killed.
    Running,
    /// Running row nothing drives: closed in place.
    Ghost,
    /// The row had already finished with this status.
    Finished(String),
    NotFound,
}

/// Cancels unit `id`. See the module docs for the four cases.
pub async fn cancel(executor: &Executor, id: i64) -> sqlx::Result<Outcome> {
    // A cancel that loses the race to a claim or a finish re-reads and answers for what it finds.
    for _ in 0..3 {
        let Some(row) = sqlx::query_as::<_, (String, Option<String>)>(
            "SELECT status, started_at FROM verify_runs WHERE id = ?",
        )
        .bind(id)
        .fetch_optional(&executor.pool)
        .await?
        else {
            return Ok(Outcome::NotFound);
        };
        let (status, started_at) = row;
        let now = chrono::Utc::now();
        let writes = executor.writes();
        match status.as_str() {
            STATUS_QUEUED => {
                let query = sqlx::query(
                    "UPDATE verify_runs SET status = ?, finished_at = ?, output_tail = ? \
                     WHERE id = ? AND status = ?",
                )
                .bind(STATUS_ERRORED)
                .bind(now.to_rfc3339())
                .bind(NOTE_QUEUED)
                .bind(id)
                .bind(STATUS_QUEUED);
                let ended = record_on(&writes, Watch::verify_run(id), "cancelled", query)
                    .await?
                    .rows_affected();
                if ended == 1 {
                    return Ok(Outcome::Queued);
                }
            }
            STATUS_RUNNING => {
                let live = executor.cancels.contains(id);
                let duration_ms = started_at
                    .as_deref()
                    .and_then(|text| chrono::DateTime::parse_from_rfc3339(text).ok())
                    .map_or(0, |started| {
                        (now - started.with_timezone(&chrono::Utc))
                            .num_milliseconds()
                            .max(0)
                    });
                let query = sqlx::query(
                    "UPDATE verify_runs SET status = ?, finished_at = ?, duration_ms = ?, \
                     output_tail = ? WHERE id = ? AND status = ?",
                )
                .bind(STATUS_ERRORED)
                .bind(now.to_rfc3339())
                .bind(duration_ms)
                .bind(if live { NOTE_LIVE } else { NOTE_GHOST })
                .bind(id)
                .bind(STATUS_RUNNING);
                let ended = record_on(&writes, Watch::verify_run(id), "cancelled", query)
                    .await?
                    .rows_affected();
                if ended == 1 {
                    // The row is closed before the kill, so the unit's own `finish` (which only
                    // writes over a `running` row) cannot overwrite the note.
                    return Ok(if executor.cancels.signal(id) {
                        Outcome::Running
                    } else {
                        Outcome::Ghost
                    });
                }
            }
            _ => return Ok(Outcome::Finished(status)),
        }
    }
    // Still changing under us after three looks: report what the row says now.
    let state = verify_runs::get(&executor.pool, id).await?;
    Ok(state.map_or(Outcome::NotFound, |state| Outcome::Finished(state.status)))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CancelArgs {
    pub id: i64,
}

#[derive(Serialize)]
pub struct CancelReply {
    pub id: i64,
    pub status: &'static str,
    /// Which case applied: `queued`, `running` or `ghost`.
    pub cancelled: &'static str,
}

/// `POST /verify/cancel {id}`: 200 with the case that applied, 404 for an unknown id, 409 with the
/// row's status when it had already finished, 503 while no executor is installed.
pub async fn post_verify_cancel(
    Json(args): Json<CancelArgs>,
) -> Result<Json<CancelReply>, (StatusCode, String)> {
    let Some(executor) = crate::verify::installed() else {
        return Err((
            StatusCode::SERVICE_UNAVAILABLE,
            "the verify executor is not running".to_owned(),
        ));
    };
    let cancelled = match cancel(&executor, args.id).await {
        Ok(Outcome::Queued) => "queued",
        Ok(Outcome::Running) => "running",
        Ok(Outcome::Ghost) => "ghost",
        Ok(Outcome::Finished(status)) => {
            return Err((
                StatusCode::CONFLICT,
                format!("verify unit {} already finished: {status}", args.id),
            ));
        }
        Ok(Outcome::NotFound) => {
            return Err((StatusCode::NOT_FOUND, format!("no verify unit {}", args.id)));
        }
        Err(error) => {
            tracing::warn!(%error, id = args.id, "verify cancel: database error");
            return Err((StatusCode::INTERNAL_SERVER_ERROR, error.to_string()));
        }
    };
    Ok(Json(CancelReply {
        id: args.id,
        status: STATUS_ERRORED,
        cancelled,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::VerifyConfig;
    use crate::verify::runs::Request;
    use std::path::Path;
    use std::time::Duration;

    fn request(worktree: &Path, argv: &[&str]) -> Request {
        Request {
            project_id: Some("proj".to_owned()),
            worktree: worktree.to_string_lossy().into_owned(),
            scope: verify_runs::SCOPE_FULL.to_owned(),
            origin: verify_runs::ORIGIN_RUN.to_owned(),
            origin_id: Some(1),
            requested_by: "agent".to_owned(),
            group_name: Some("core".to_owned()),
            kind: Some("test".to_owned()),
            argv: argv.iter().map(|s| (*s).to_owned()).collect(),
            fingerprint: None,
            priority: verify_runs::PRIORITY_INTERACTIVE,
            weight: 0,
            timeout_ms: 0,
        }
    }

    async fn executor(root: &Path) -> Arc<Executor> {
        let config = VerifyConfig {
            capacity: 4,
            ..VerifyConfig::default()
        };
        Executor::new(
            crate::testdb::fresh_pool().await,
            config,
            Some(root.to_path_buf()),
        )
    }

    async fn row(ex: &Executor, id: i64) -> (String, Option<i64>, Option<String>, Option<String>) {
        sqlx::query_as(
            "SELECT status, duration_ms, finished_at, output_tail FROM verify_runs WHERE id = ?",
        )
        .bind(id)
        .fetch_one(&ex.pool)
        .await
        .unwrap()
    }

    #[tokio::test]
    async fn a_queued_unit_is_cancelled_where_it_stands() {
        let root = tempfile::tempdir().unwrap();
        let wt = tempfile::tempdir().unwrap();
        let ex = executor(root.path()).await;
        let id = ex
            .submit(request(wt.path(), &["git", "--version"]))
            .await
            .unwrap()
            .id;
        assert_eq!(cancel(&ex, id).await.unwrap(), Outcome::Queued);
        let (status, _, finished_at, tail) = row(&ex, id).await;
        assert_eq!(status, STATUS_ERRORED);
        assert!(finished_at.is_some());
        assert!(tail.unwrap().contains("cancelled"));
        // The executor never starts a cancelled row.
        assert_eq!(ex.start_ready().await, 0);
    }

    #[tokio::test]
    async fn a_live_running_unit_is_killed_and_frees_its_slot() {
        let root = tempfile::tempdir().unwrap();
        let wt = tempfile::tempdir().unwrap();
        let ex = executor(root.path()).await;
        // Long enough that only the cancel can end it inside the test.
        let argv: &[&str] = if cfg!(windows) {
            &["ping", "-n", "300", "127.0.0.1"]
        } else {
            &["sleep", "300"]
        };
        let id = ex.submit(request(wt.path(), argv)).await.unwrap().id;
        assert_eq!(ex.start_ready().await, 1);
        // `running` is written by the claim, before the task starts.
        assert_eq!(row(&ex, id).await.0, STATUS_RUNNING);
        assert!(ex.cancels.contains(id), "a live unit has a cancel handle");

        assert_eq!(cancel(&ex, id).await.unwrap(), Outcome::Running);
        let (status, duration_ms, finished_at, tail) = row(&ex, id).await;
        assert_eq!(status, STATUS_ERRORED);
        assert!(duration_ms.is_some() && finished_at.is_some());
        assert!(tail.unwrap().contains("process tree was killed"));

        // The task drops the runner and the reservation: handle gone, slot free.
        tokio::time::timeout(Duration::from_secs(60), async {
            while ex.cancels.contains(id) {
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        })
        .await
        .expect("the cancelled unit did not release its reservation");
        assert_eq!(ex.used_weight(), 0);
        // The unit's own finish did not overwrite the cancel note.
        assert!(row(&ex, id).await.3.unwrap().contains("cancelled"));
    }

    #[tokio::test]
    async fn a_ghost_running_row_is_errored_with_its_timings() {
        let root = tempfile::tempdir().unwrap();
        let wt = tempfile::tempdir().unwrap();
        let ex = executor(root.path()).await;
        let id = ex
            .submit(request(wt.path(), &["git", "--version"]))
            .await
            .unwrap()
            .id;
        // Claimed with no task behind it: no cancel handle exists.
        verify_runs::claim(&ex.pool, id).await.unwrap().unwrap();
        assert_eq!(cancel(&ex, id).await.unwrap(), Outcome::Ghost);
        let (status, duration_ms, finished_at, tail) = row(&ex, id).await;
        assert_eq!(status, STATUS_ERRORED);
        assert!(duration_ms.is_some(), "duration_ms is set");
        assert!(finished_at.is_some(), "finished_at is set");
        assert!(tail.unwrap().contains("cancelled"));
    }

    #[tokio::test]
    async fn a_finished_unit_is_refused_with_its_status() {
        let root = tempfile::tempdir().unwrap();
        let wt = tempfile::tempdir().unwrap();
        let ex = executor(root.path()).await;
        let id = ex
            .submit(request(wt.path(), &["git", "--version"]))
            .await
            .unwrap()
            .id;
        assert_eq!(ex.start_ready().await, 1);
        let passed = tokio::time::timeout(Duration::from_secs(60), async {
            loop {
                let state = ex.get(id).await.unwrap().unwrap();
                if state.status != STATUS_QUEUED && state.status != STATUS_RUNNING {
                    return state.status;
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        })
        .await
        .unwrap();
        assert_eq!(passed, verify_runs::STATUS_PASSED);
        assert_eq!(
            cancel(&ex, id).await.unwrap(),
            Outcome::Finished(passed.clone())
        );
        // Untouched, and the HTTP layer maps it to 409.
        assert_eq!(row(&ex, id).await.0, passed);
        assert_eq!(cancel(&ex, id + 1000).await.unwrap(), Outcome::NotFound);
    }
}
