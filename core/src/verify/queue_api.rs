//! `POST /verify/queue` and `POST /verify/cancel`: the owner's diagnostic view of the verify queue,
//! and the way to end a unit or a whole ticket. Both are owner-only (absent from the `auth.rs` scope
//! tables, like `/verify/box/beat`): a run key must not see or cancel another run's units.
//!
//! **Ids.** `unit` is the `verify_runs` id (what `verify_cancel` takes). `ticket` is the
//! `verify_requests` id, the one `verify_status` takes, and is present only for a unit whose origin
//! is `verify`; a unit of another origin (`job_item`, `job_node`, `run`, `merge`) has `origin_id` in
//! another table, so its `ticket` is `null` ("no ticket").
//!
//! **`overdue`** is the stuck sweep's own test (`started_at + timeout + STUCK_GRACE_MS`), not a
//! stricter one: a unit shown as overdue is one the sweep ends the next time nothing in the daemon
//! owns it. A unit past its timeout but inside the grace is not overdue yet.

use axum::Json;
use axum::extract::{Extension, State};
use axum::http::StatusCode;
use serde::Deserialize;
use serde_json::{Value, json};
use sqlx::SqlitePool;

use crate::auth::Scope;
use crate::state::AppState;
use crate::verify::Caller;
use crate::verify::exec::STUCK_GRACE_MS;
use crate::verify::runs::{self as verify_runs, QueueFilter, QueueRow};

/// The most units one view lists.
const DEFAULT_LIMIT: i64 = 50;
/// Longest command text a row shows.
const COMMAND_CHARS: usize = 200;
/// Why an owner's cancel ended a unit; the unit's `output_tail`.
const CANCEL_REASON: &str = "cancelled by the owner";

/// The body of `POST /verify/queue`.
#[derive(Debug, Default, Deserialize)]
pub struct QueueArgs {
    pub project: Option<String>,
    pub worktree: Option<String>,
    pub status: Option<String>,
    #[serde(default)]
    pub include_finished: bool,
    pub limit: Option<i64>,
}

/// The body of `POST /verify/cancel`: one unit, or every open unit of one ticket.
#[derive(Debug, Default, Deserialize)]
pub struct CancelArgs {
    pub unit: Option<i64>,
    pub ticket: Option<i64>,
}

/// The command a row shows: its argv joined, cut to a readable length.
fn command_text(argv: &str) -> String {
    let words: Vec<String> = serde_json::from_str(argv).unwrap_or_else(|_| vec![argv.to_owned()]);
    let text = words.join(" ");
    if text.chars().count() <= COMMAND_CHARS {
        return text;
    }
    let mut cut: String = text.chars().take(COMMAND_CHARS).collect();
    cut.push('…');
    cut
}

fn item(row: &QueueRow, default_timeout_ms: i64, now_ms: i64) -> Value {
    let overdue = row.status == verify_runs::STATUS_RUNNING
        && verify_runs::is_overdue(
            row.started_at.as_deref(),
            row.timeout_ms,
            default_timeout_ms,
            STUCK_GRACE_MS,
            now_ms,
        );
    json!({
        "unit": row.id,
        "ticket": row.ticket(),
        "origin": row.origin,
        "origin_id": row.origin_id,
        "project": row.project_id,
        "worktree": row.worktree,
        "requested_by": row.requested_by,
        "group": row.group_name,
        "kind": row.kind,
        "command": command_text(&row.argv),
        "status": row.status,
        "started_at": row.started_at,
        "finished_at": row.finished_at,
        "timeout_ms": row.timeout_ms.filter(|t| *t > 0).unwrap_or(default_timeout_ms),
        "exit_code": row.exit_code,
        "duration_ms": row.duration_ms,
        "overdue": overdue,
    })
}

/// The queue as JSON: live units first (running, then queued), then recently finished ones when
/// asked. `overdue` is a running unit past `started_at + timeout + STUCK_GRACE_MS`: the same bound
/// the stuck sweep uses (which then still leaves a unit this process owns alone).
pub async fn queue_view(
    pool: &SqlitePool,
    args: &QueueArgs,
    default_timeout_ms: i64,
    now_ms: i64,
) -> sqlx::Result<Value> {
    let limit = args.limit.unwrap_or(DEFAULT_LIMIT).clamp(1, 200);
    let filter = QueueFilter {
        project_id: args.project.clone(),
        worktree: args.worktree.clone(),
        status: args.status.clone(),
        include_finished: args.include_finished,
        // One more than asked, so a cut-off view says so.
        limit: limit + 1,
    };
    let mut rows = verify_runs::queue(pool, &filter).await?;
    let truncated = i64::try_from(rows.len()).unwrap_or(i64::MAX) > limit;
    rows.truncate(usize::try_from(limit).unwrap_or(usize::MAX));
    let units: Vec<Value> = rows
        .iter()
        .map(|row| item(row, default_timeout_ms, now_ms))
        .collect();
    Ok(json!({ "units": units, "truncated": truncated }))
}

fn owner_only(scope: &Scope, what: &str) -> Result<(), (StatusCode, String)> {
    if Caller::from_scope(scope) == Some(Caller::Owner) {
        Ok(())
    } else {
        Err((
            StatusCode::FORBIDDEN,
            format!("only the owner's key can {what}"),
        ))
    }
}

/// `POST /verify/queue`.
pub async fn post_verify_queue(
    State(state): State<AppState>,
    Extension(scope): Extension<Scope>,
    Json(args): Json<QueueArgs>,
) -> Result<Json<Value>, (StatusCode, String)> {
    owner_only(&scope, "read the verify queue")?;
    let executor = crate::verify::installed().ok_or_else(|| {
        (
            StatusCode::SERVICE_UNAVAILABLE,
            "the verify executor is not running".to_owned(),
        )
    })?;
    let default_ms = i64::try_from(executor.unit_timeout_seconds())
        .unwrap_or(i64::MAX)
        .saturating_mul(1000);
    queue_view(
        &state.pool,
        &args,
        default_ms,
        chrono::Utc::now().timestamp_millis(),
    )
    .await
    .map(Json)
    .map_err(|error| (StatusCode::INTERNAL_SERVER_ERROR, error.to_string()))
}

/// `POST /verify/cancel`.
pub async fn post_verify_cancel(
    State(_state): State<AppState>,
    Extension(scope): Extension<Scope>,
    Json(args): Json<CancelArgs>,
) -> Result<Json<Value>, (StatusCode, String)> {
    owner_only(&scope, "cancel verification")?;
    let executor = crate::verify::installed().ok_or_else(|| {
        (
            StatusCode::SERVICE_UNAVAILABLE,
            "the verify executor is not running".to_owned(),
        )
    })?;
    cancel(&executor, &args).await.map(Json)
}

/// Cancels what `args` names. Exactly one of `unit` and `ticket` must be given.
pub async fn cancel(
    executor: &crate::verify::exec::Executor,
    args: &CancelArgs,
) -> Result<Value, (StatusCode, String)> {
    let result = match (args.unit, args.ticket) {
        (Some(unit), None) => executor.cancel_units(&[unit], CANCEL_REASON).await,
        (None, Some(ticket)) => executor.cancel_ticket(ticket, CANCEL_REASON).await,
        _ => {
            return Err((
                StatusCode::BAD_REQUEST,
                "give exactly one of unit and ticket".to_owned(),
            ));
        }
    };
    let cancelled =
        result.map_err(|error| (StatusCode::INTERNAL_SERVER_ERROR, error.to_string()))?;
    Ok(json!({
        "cancelled_queued": cancelled.queued,
        "cancelled_running": cancelled.running,
        "skipped": cancelled.skipped,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::verify::runs::{ORIGIN_VERIFY, PRIORITY_INTERACTIVE, Request, SCOPE_FULL, enqueue};

    async fn pool() -> SqlitePool {
        crate::testdb::fresh_pool().await
    }

    fn request(origin: &str, origin_id: i64, worktree: &str, timeout_ms: i64) -> Request {
        Request {
            project_id: Some("alpha".to_owned()),
            worktree: worktree.to_owned(),
            scope: SCOPE_FULL.to_owned(),
            origin: origin.to_owned(),
            origin_id: Some(origin_id),
            requested_by: "agent".to_owned(),
            group_name: Some("core".to_owned()),
            kind: Some("test".to_owned()),
            argv: vec![format!("cmd-{origin_id}")],
            fingerprint: None,
            priority: PRIORITY_INTERACTIVE,
            weight: 1,
            timeout_ms,
        }
    }

    fn executor(pool: SqlitePool) -> std::sync::Arc<crate::verify::exec::Executor> {
        crate::verify::exec::Executor::new(pool, crate::config::VerifyConfig::default(), None)
    }

    /// Claims a unit and backdates its start by `minutes`.
    async fn running_since(pool: &SqlitePool, id: i64, minutes: i64) {
        verify_runs::claim(pool, id).await.unwrap().unwrap();
        let started = (chrono::Utc::now() - chrono::Duration::minutes(minutes)).to_rfc3339();
        sqlx::query("UPDATE verify_runs SET started_at = ? WHERE id = ?")
            .bind(&started)
            .bind(id)
            .execute(pool)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn the_view_gives_a_ticket_only_for_a_verify_unit_and_flags_an_overdue_one() {
        let pool = pool().await;
        let a = enqueue(&pool, &request(ORIGIN_VERIFY, 7, "wt-a", 1_000), 1)
            .await
            .unwrap()
            .id;
        let b = enqueue(&pool, &request("job_item", 4885, "wt-b", 1_000), 2)
            .await
            .unwrap()
            .id;
        // Started far past its one-second timeout AND the sweep's grace: overdue.
        running_since(&pool, a, 30).await;
        let now = chrono::Utc::now().timestamp_millis();
        let view = queue_view(&pool, &QueueArgs::default(), 60_000, now)
            .await
            .unwrap();
        let units = view["units"].as_array().unwrap();
        assert_eq!(units.len(), 2);
        // Running first.
        assert_eq!(units[0]["unit"], a);
        assert_eq!(units[0]["ticket"], 7);
        assert_eq!(units[0]["overdue"], true);
        assert_eq!(units[1]["unit"], b);
        assert!(
            units[1]["ticket"].is_null(),
            "a job_item unit has no ticket"
        );
        assert_eq!(units[1]["origin_id"], 4885);
        assert_eq!(units[1]["overdue"], false);
        assert_eq!(view["truncated"], false);
    }

    /// Review point 2: `overdue` is the sweeper's bound, grace included. A unit past its timeout but
    /// still inside `STUCK_GRACE_MS` is not shown as overdue, since the sweep would not end it.
    #[tokio::test]
    async fn overdue_uses_the_sweepers_grace() {
        let pool = pool().await;
        let id = enqueue(&pool, &request(ORIGIN_VERIFY, 1, "wt", 1_000), 1)
            .await
            .unwrap()
            .id;
        // Two minutes in with a one-second timeout: past the timeout, inside the five-minute grace.
        running_since(&pool, id, 2).await;
        let now = chrono::Utc::now().timestamp_millis();
        let view = queue_view(&pool, &QueueArgs::default(), 60_000, now)
            .await
            .unwrap();
        assert_eq!(view["units"][0]["overdue"], false);

        // The same unit, evaluated once the grace has elapsed, is overdue.
        let later = now + STUCK_GRACE_MS;
        let view = queue_view(&pool, &QueueArgs::default(), 60_000, later)
            .await
            .unwrap();
        assert_eq!(view["units"][0]["overdue"], true);
    }

    #[tokio::test]
    async fn the_view_is_bounded_and_says_when_it_cut() {
        let pool = pool().await;
        for n in 0..3 {
            enqueue(&pool, &request(ORIGIN_VERIFY, n, "wt", 1_000), n)
                .await
                .unwrap();
        }
        let args = QueueArgs {
            limit: Some(2),
            ..QueueArgs::default()
        };
        let view = queue_view(&pool, &args, 60_000, 0).await.unwrap();
        assert_eq!(view["units"].as_array().unwrap().len(), 2);
        assert_eq!(view["truncated"], true);
    }

    #[tokio::test]
    async fn a_cancel_must_name_exactly_one_target() {
        let ex = executor(pool().await);
        for args in [
            CancelArgs::default(),
            CancelArgs {
                unit: Some(1),
                ticket: Some(2),
            },
        ] {
            let (status, _) = cancel(&ex, &args).await.unwrap_err();
            assert_eq!(status, StatusCode::BAD_REQUEST);
        }
    }

    #[tokio::test]
    async fn cancelling_a_ticket_answers_which_units_it_ended() {
        let pool = pool().await;
        let ex = executor(pool.clone());
        let queued = enqueue(&pool, &request(ORIGIN_VERIFY, 9, "wt", 1_000), 1)
            .await
            .unwrap()
            .id;
        let answer = cancel(
            &ex,
            &CancelArgs {
                unit: None,
                ticket: Some(9),
            },
        )
        .await
        .unwrap();
        assert_eq!(answer["cancelled_queued"], json!([queued]));
        let status: String = sqlx::query_scalar("SELECT status FROM verify_runs WHERE id = ?")
            .bind(queued)
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(status, verify_runs::STATUS_ERRORED);
    }

    /// A run key (or any non-owner scope) is refused: the 403 stays as defence even though the
    /// tool is not offered to worktree boxes.
    #[test]
    fn a_non_owner_scope_is_refused() {
        for scope in [Scope::Run(7), Scope::TeamRun("t".to_owned())] {
            let (status, _) = owner_only(&scope, "cancel verification").unwrap_err();
            assert_eq!(status, StatusCode::FORBIDDEN);
        }
        assert!(owner_only(&Scope::Control, "cancel verification").is_ok());
    }
}
