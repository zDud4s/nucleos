//! `POST /runs` orders that cannot start now: held as `runs` rows in status `queued` and started
//! oldest-first by `run_starter_loop` when room appears. A queued row holds no slot, is not counted by
//! the hourly cap and, not being `running`, is left alone by the startup reconciliation.

use std::collections::HashSet;
use std::time::Duration;

use super::create::create_queued_run;
use super::{CreateRunError, CreateRunRequest, create_run_reason};
use crate::state::AppState;

const SWEEP_EVERY: Duration = Duration::from_secs(5);

/// Whether a refusal is a condition that passes, so the order waits instead of being refused.
pub(super) fn waits_for_room(error: &CreateRunError) -> bool {
    matches!(
        error,
        CreateRunError::Busy
            | CreateRunError::NoRoomOnDisk(_)
            | CreateRunError::AccountLimit(_)
            | CreateRunError::Paused
    )
}

/// Why the order waits, as specifically as can be told: `Busy` does not say which wall it hit, so the
/// slots are asked again.
pub(super) async fn waiting_reason(
    state: &AppState,
    project_id: Option<&str>,
    error: &CreateRunError,
) -> String {
    if matches!(error, CreateRunError::Busy)
        && let Some(project) = project_id
        && let Ok(Some(no_room)) = crate::execution::concurrency::room_for_as(
            &state.pool,
            project,
            crate::execution::concurrency::Class::Start,
        )
        .await
    {
        return no_room.reason().to_string();
    }
    create_run_reason(error)
}

/// Writes the order down. `prompt` is the one the run will be listed with; `request` is what it is
/// started from.
pub(super) async fn enqueue(
    pool: &sqlx::SqlitePool,
    request: &CreateRunRequest,
    prompt: &str,
    account_choice: Option<crate::accounts::AccountChoice>,
    reason: &str,
) -> Result<i64, sqlx::Error> {
    let stored =
        serde_json::to_string(request).map_err(|error| sqlx::Error::Encode(Box::new(error)))?;
    let inserted = sqlx::query(
        "INSERT INTO runs (project_id, cwd, prompt, status, mode, session_id, steerable,
                           permission_mode, account_choice, phase, created_at,
                           queued_reason, queued_request)
         VALUES (?, ?, ?, 'queued', ?, ?, ?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(&request.project_id)
    .bind(&request.cwd)
    .bind(prompt)
    .bind(&request.mode)
    .bind(crate::auth::generate_uuid_v4())
    .bind(i64::from(request.steerable))
    .bind(
        request
            .permission_mode
            .map(crate::chats::PermissionMode::as_str),
    )
    .bind(account_choice.map(|choice| choice.to_string()))
    .bind(&request.phase)
    .bind(chrono::Utc::now().to_rfc3339())
    .bind(reason)
    .bind(stored)
    .execute(pool)
    .await?;
    Ok(inserted.last_insert_rowid())
}

/// Removes the row `create_run_inner` inserted when the slot it needed was taken in the meantime; a
/// row that was queued goes back to the queue instead, keeping its id. Compare-and-set on `running`,
/// so a run something else already moved on is never touched.
pub(super) async fn discard_provisional_run(pool: &sqlx::SqlitePool, id: i64, was_queued: bool) {
    if !was_queued {
        let deleted = sqlx::query("DELETE FROM runs WHERE id = ? AND status = 'running'")
            .bind(id)
            .execute(pool)
            .await;
        if let Err(error) = deleted {
            tracing::warn!(%error, run_id = id, "could not discard a run that lost the race for a slot");
        }
        return;
    }
    let returned = sqlx::query(
        "UPDATE runs SET status = 'queued', queued_reason = 'no free slot'
          WHERE id = ? AND status = 'running'",
    )
    .bind(id)
    .execute(pool)
    .await;
    let recorded = match returned {
        Ok(done) => {
            crate::transition::record_on(
                pool,
                &done,
                "run",
                id,
                "running",
                "queued",
                "no_free_slot",
                Some(id),
            )
            .await
        }
        Err(error) => Err(error),
    };
    if let Err(error) = recorded {
        tracing::warn!(%error, run_id = id, "could not requeue a run that lost the race for a slot");
    }
}

/// One pass over the queue, oldest first. A project whose oldest order still has to wait is left
/// alone for the rest of the pass, so a later order never jumps an earlier one of the same project.
/// Returns how many started.
pub(crate) async fn start_queued_runs(state: &AppState) -> Result<usize, sqlx::Error> {
    let queued: Vec<(i64, Option<String>, Option<String>)> = sqlx::query_as(
        "SELECT id, project_id, queued_request FROM runs WHERE status = 'queued' ORDER BY id",
    )
    .fetch_all(&state.pool)
    .await?;
    let mut waiting: HashSet<Option<String>> = HashSet::new();
    let mut started = 0;
    for (id, project_id, stored) in queued {
        if waiting.contains(&project_id) {
            continue;
        }
        let request = match stored
            .as_deref()
            .map(serde_json::from_str::<CreateRunRequest>)
        {
            Some(Ok(request)) => request,
            _ => {
                give_up(state, id, "the queued request cannot be read").await;
                continue;
            }
        };
        // The door a fresh `POST /runs` passes: the emergency stop, the project's mode, and so on.
        let order = match super::api::admit(state, &request).await {
            Ok(order) => order,
            Err((_, message)) => {
                note_waiting(state, id, &message).await;
                waiting.insert(project_id);
                continue;
            }
        };
        match create_queued_run(state, order.into_new_run(&request), id).await {
            Ok(_) => started += 1,
            Err(error) if waits_for_room(&error) => {
                let reason = waiting_reason(state, project_id.as_deref(), &error).await;
                note_waiting(state, id, &reason).await;
                waiting.insert(project_id);
            }
            Err(CreateRunError::Db(error)) => {
                tracing::warn!(%error, run_id = id, "a queued run could not be started yet");
                waiting.insert(project_id);
            }
            Err(error) => give_up(state, id, &create_run_reason(&error)).await,
        }
    }
    Ok(started)
}

async fn note_waiting(state: &AppState, id: i64, reason: &str) {
    if let Err(error) = sqlx::query(
        "UPDATE runs SET queued_reason = ? WHERE id = ? AND status = 'queued' AND queued_reason IS NOT ?",
    )
    .bind(reason)
    .bind(id)
    .bind(reason)
    .execute(&state.pool)
    .await
    {
        tracing::warn!(%error, run_id = id, "could not record why a queued run waits");
    }
}

/// A queued order that can never start is a real error: the row ends `failed`, saying why. A launch
/// that already failed its own row is left as it is.
async fn give_up(state: &AppState, id: i64, reason: &str) {
    tracing::warn!(run_id = id, reason, "a queued run was refused");
    let failed = sqlx::query(
        "UPDATE runs SET status = 'failed', queued_reason = ?, completed_at = ?
          WHERE id = ? AND status = 'queued'",
    )
    .bind(reason)
    .bind(chrono::Utc::now().to_rfc3339())
    .bind(id)
    .execute(&state.pool)
    .await;
    crate::transition::record_query(&state.pool, &failed, id, "queued", "failed").await;
    if let Err(error) = failed {
        tracing::warn!(%error, run_id = id, "could not fail a refused queued run");
    }
}

/// Starts queued runs for as long as the daemon lives. The queue is in the database, so what was
/// waiting before a restart is picked up by the first pass.
pub async fn run_starter_loop(state: AppState) {
    let mut every = tokio::time::interval(SWEEP_EVERY);
    every.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        every.tick().await;
        if let Err(error) = start_queued_runs(&state).await {
            tracing::warn!(%error, "could not sweep the queued runs");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::execution::runs::testkit::test_state_with_runner;
    use crate::governance::project_pause::set_paused;

    const PROJECT: &str = "proj-queued";

    async fn state() -> AppState {
        test_state_with_runner(None, crate::state::DEFAULT_RUN_TIMEOUT)
            .await
            .0
    }

    fn order(prompt: &str) -> CreateRunRequest {
        serde_json::from_value(serde_json::json!({"prompt": prompt, "project_id": PROJECT}))
            .unwrap()
    }

    async fn row(state: &AppState, id: i64) -> (String, Option<String>) {
        sqlx::query_as("SELECT status, queued_reason FROM runs WHERE id = ?")
            .bind(id)
            .fetch_one(&state.pool)
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn a_queued_run_waits_while_paused_and_starts_with_its_id_once_resumed() {
        let state = state().await;
        set_paused(&state.pool, PROJECT, None).await.unwrap();
        let posted = super::super::create_run(
            axum::extract::State(state.clone()),
            axum::Json(order("work")),
        )
        .await
        .unwrap()
        .0;
        assert!(posted.queued);
        assert!(posted.reason.as_deref().unwrap().contains("project_paused"));

        assert_eq!(start_queued_runs(&state).await.unwrap(), 0);
        assert_eq!(row(&state, posted.id).await.0, "queued");

        crate::governance::project_pause::clear_paused(&state.pool, PROJECT)
            .await
            .unwrap();
        assert_eq!(start_queued_runs(&state).await.unwrap(), 1);
        let (status, reason) = row(&state, posted.id).await;
        assert_ne!(status, "queued");
        assert_eq!(reason, None);
        let rows: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM runs")
            .fetch_one(&state.pool)
            .await
            .unwrap();
        assert_eq!(rows, 1);
    }

    #[tokio::test]
    async fn queued_runs_start_oldest_first_and_survive_the_startup_reconciliation() {
        let state = state().await;
        let first = enqueue(&state.pool, &order("first"), "first", None, "full")
            .await
            .unwrap();
        let second = enqueue(&state.pool, &order("second"), "second", None, "full")
            .await
            .unwrap();
        crate::execution::runs::reconcile_orphaned_runs(&state.pool)
            .await
            .unwrap();
        assert_eq!(row(&state, first).await.0, "queued");
        assert_eq!(row(&state, second).await.0, "queued");

        assert_eq!(start_queued_runs(&state).await.unwrap(), 2);
        let order: Vec<i64> = sqlx::query_scalar("SELECT id FROM runs ORDER BY created_at, id")
            .fetch_all(&state.pool)
            .await
            .unwrap();
        assert_eq!(order, vec![first, second]);
    }

    #[tokio::test]
    async fn a_queued_run_can_be_cancelled_and_is_not_started_afterwards() {
        let state = state().await;
        let id = enqueue(&state.pool, &order("work"), "work", None, "full")
            .await
            .unwrap();
        let answered =
            super::super::cancel_run(axum::extract::State(state.clone()), axum::extract::Path(id))
                .await;
        assert_eq!(answered, axum::http::StatusCode::OK);
        assert_eq!(start_queued_runs(&state).await.unwrap(), 0);
        assert_eq!(row(&state, id).await.0, "cancelled");
        let recorded: (Option<String>, String) = sqlx::query_as(
            "SELECT from_state, to_state FROM state_transitions
              WHERE entity_kind = 'run' AND entity_id = ?",
        )
        .bind(id.to_string())
        .fetch_one(&state.pool)
        .await
        .unwrap();
        assert_eq!(recorded, (Some("queued".into()), "cancelled".into()));
    }

    #[tokio::test]
    async fn queued_rows_do_not_count_toward_the_hourly_cap() {
        let state = state().await;
        enqueue(&state.pool, &order("work"), "work", None, "full")
            .await
            .unwrap();
        let gate =
            crate::execution::runs::limit_brake::gate(&state.pool, chrono::Utc::now(), "claude", 1)
                .await;
        assert_eq!(gate, Ok(()));
    }

    #[test]
    fn only_conditions_that_pass_are_waited_for() {
        assert!(waits_for_room(&CreateRunError::Busy));
        assert!(waits_for_room(&CreateRunError::Paused));
        assert!(waits_for_room(&CreateRunError::AccountLimit("x".into())));
        assert!(waits_for_room(&CreateRunError::NoRoomOnDisk("x".into())));
        assert!(!waits_for_room(&CreateRunError::Invalid("x")));
    }
}
