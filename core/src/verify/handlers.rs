//! The HTTP handlers of verification: `POST /verify` and `POST /verify/status`.
//!
//! They turn a request into a call of the verify core (`submit`, `wait_ticket`, `read_ticket_with`)
//! and a ticket into a response: who may read which ticket, how long a `wait` request is held, and
//! which run is woken once the verdict is done. The planning and queuing live in `verify.rs`, which
//! re-exports the two handlers so their `crate::verify::` paths are unchanged.

use std::time::Duration;

use axum::Json;
use axum::extract::{Extension, State};
use axum::http::StatusCode;
use sqlx::SqlitePool;

use super::plan::Ticket;
use super::runs as verify_runs;
use super::{
    Caller, HOLD, StatusArgs, VerifyArgs, VerifyError, installed, may_read, read_ticket_with,
    submit, wait_ticket, wake,
};
use crate::auth::Scope;
use crate::state::AppState;

/// The longest a `wait_secs` request on `POST /verify/status` is held.
pub(super) const MAX_STATUS_WAIT: Duration = Duration::from_secs(60);

fn refused(error: &VerifyError) -> (StatusCode, String) {
    (error.status(), error.message().to_owned())
}

fn database_error(error: sqlx::Error) -> (StatusCode, String) {
    (
        StatusCode::INTERNAL_SERVER_ERROR,
        format!("could not read the ticket: {error}"),
    )
}

/// How long a `wait` request is held for the status the caller asked for: `wait_secs` capped at
/// `MAX_STATUS_WAIT` when given, `HOLD` otherwise, nothing when `wait` is false.
pub(super) fn status_hold(wait: bool, wait_secs: Option<u64>) -> Duration {
    if !wait {
        return Duration::ZERO;
    }
    wait_secs.map_or(HOLD, |secs| Duration::from_secs(secs).min(MAX_STATUS_WAIT))
}

/// The run to push `ticket`'s verdict to once it is done, if any: only a run that asked for it and
/// was not handed the verdict by the hold. The owner and the daemon's own callers read theirs.
pub(super) fn watcher_for(caller: Caller, ticket: &Ticket) -> Option<i64> {
    match caller {
        Caller::Run(run_id) if !ticket.done => Some(run_id),
        _ => None,
    }
}

/// `POST /verify`: plans and queues, then waits up to `HOLD` for the verdict.
pub async fn post_verify(
    State(state): State<AppState>,
    Extension(scope): Extension<Scope>,
    Json(args): Json<VerifyArgs>,
) -> Result<Json<Ticket>, (StatusCode, String)> {
    let caller = Caller::from_scope(&scope).ok_or_else(|| {
        refused(&VerifyError::Forbidden(
            "this key cannot ask for verification".to_owned(),
        ))
    })?;
    let executor = installed().ok_or_else(|| {
        refused(&VerifyError::Unavailable(
            "the verify executor is not running".to_owned(),
        ))
    })?;
    let wait = if args.wait { HOLD } else { Duration::ZERO };
    // Its own task: a dropped connection cancels this handler's future, and a request cut off
    // between queuing units and recording its plan would leave work nobody can see.
    let id = tokio::spawn(async move { submit(&executor, caller, &args).await })
        .await
        .map_err(|error| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("the verify request did not finish: {error}"),
            )
        })?
        .map_err(|error| refused(&error))?;
    match wait_ticket(&state.pool, id, wait).await {
        Ok(Some((ticket, _))) => {
            mark_seen(&state.pool, caller, &ticket).await;
            // The verdict of a ticket the hold left unfinished is pushed once it is done, not
            // polled for. One that finished within the hold is in this response already.
            if let Some(run_id) = watcher_for(caller, &ticket) {
                wake::spawn_watch(state.clone(), id, run_id);
            }
            Ok(Json(ticket))
        }
        Ok(None) => Err((
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("ticket {id} vanished after it was created"),
        )),
        Err(error) => Err(database_error(error)),
    }
}

/// `POST /verify/status`: one ticket, waited on like `post_verify` unless `wait` is false.
pub async fn post_verify_status(
    State(state): State<AppState>,
    Extension(scope): Extension<Scope>,
    Json(args): Json<StatusArgs>,
) -> Result<Json<serde_json::Value>, (StatusCode, String)> {
    let caller = Caller::from_scope(&scope).ok_or_else(|| {
        (
            StatusCode::FORBIDDEN,
            "this key cannot read verification".to_owned(),
        )
    })?;
    let ticket = status_ticket(&state, caller, args).await?;
    let mut body = serde_json::to_value(&ticket).map_err(|error| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("could not render the ticket: {error}"),
        )
    })?;
    // Queue depth rides along so a reader can tell a slow queue from a stuck ticket. Best effort:
    // a failed read leaves the ticket as it was.
    match verify_runs::queue_depth(&state.pool, chrono::Utc::now().timestamp_millis()).await {
        Ok(depth) => {
            if let (Some(map), Ok(depth)) = (body.as_object_mut(), serde_json::to_value(depth)) {
                map.insert("queue".to_owned(), depth);
            }
        }
        Err(error) => tracing::warn!(%error, "could not read the verify queue depth"),
    }
    Ok(Json(body))
}

async fn status_ticket(
    state: &AppState,
    caller: Caller,
    args: StatusArgs,
) -> Result<Ticket, (StatusCode, String)> {
    // 404 rather than 403 for another run's ticket, so a run cannot learn which ids exist.
    let not_found = || (StatusCode::NOT_FOUND, format!("no ticket {}", args.ticket));
    // Access is checked before waiting, so a refused caller is not held for the whole wait first.
    match read_ticket_with(&state.pool, None, args.ticket, false)
        .await
        .map_err(database_error)?
    {
        Some((_, owner)) if may_read(caller, &owner) => {}
        Some((_, owner)) if run_reads_tree_gate(&state.pool, caller, &owner).await => {}
        _ => return Err(not_found()),
    }
    let wait = status_hold(args.wait, args.wait_secs);
    match wait_ticket(&state.pool, args.ticket, wait)
        .await
        .map_err(database_error)?
    {
        Some((ticket, _)) => {
            mark_seen(&state.pool, caller, &ticket).await;
            Ok(ticket)
        }
        None => Err(not_found()),
    }
}

/// The tree gate files its tickets as `job:<scope_caller_id(tree_job_id)>`, not as the run that
/// launched it, so `may_read` alone would hide a tree's own gate verdict from the node's run. A run
/// reads such a row when a tree its work nodes belong to is the one the label names; another
/// tree's gate, or any other `job:` row, stays unreadable.
async fn run_reads_tree_gate(pool: &SqlitePool, caller: Caller, row_caller: &str) -> bool {
    let Caller::Run(run_id) = caller else {
        return false;
    };
    if !row_caller.starts_with("job:") {
        return false;
    }
    let trees: Vec<Option<String>> = match sqlx::query_scalar(
        "SELECT tree_job_id FROM work_nodes WHERE run_id = CAST(? AS TEXT)",
    )
    .bind(run_id)
    .fetch_all(pool)
    .await
    {
        Ok(trees) => trees,
        Err(error) => {
            tracing::warn!(%error, run_id, "could not look up the tree of a run");
            return false;
        }
    };
    trees.into_iter().flatten().any(|tree| {
        Caller::Job(crate::tree_job::landing::scope_caller_id(&tree)).label() == row_caller
    })
}

/// A finished ticket handed back to the run that asked for it is a verdict that run has seen, so
/// the daemon does not wake it for that ticket (`seen_at`, read by `verify_wake::deliver`).
async fn mark_seen(pool: &SqlitePool, caller: Caller, ticket: &Ticket) {
    if !ticket.done || !matches!(caller, Caller::Run(_)) {
        return;
    }
    if let Err(error) =
        sqlx::query("UPDATE verify_requests SET seen_at = ? WHERE id = ? AND seen_at IS NULL")
            .bind(chrono::Utc::now().to_rfc3339())
            .bind(ticket.ticket)
            .execute(pool)
            .await
    {
        tracing::warn!(%error, ticket = ticket.ticket, "could not record that a verdict was read");
    }
}
