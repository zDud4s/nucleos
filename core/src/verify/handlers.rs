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

use super::plan::Ticket;
use super::read_access::{is_tree_gate, mark_seen, run_reads_tree_gate};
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
    let (ticket, owner) = status_ticket(&state, caller, args).await?;
    let mut body = serde_json::to_value(&ticket).map_err(|error| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("could not render the ticket: {error}"),
        )
    })?;
    // Said only by the daemon, from the request row's caller: the worktree box cannot tell a tree
    // gate ticket from another worktree's ticket by anything else in the answer.
    if is_tree_gate(&state.pool, &owner).await
        && let Some(map) = body.as_object_mut()
    {
        map.insert("tree_gate".to_owned(), serde_json::Value::Bool(true));
    }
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
) -> Result<(Ticket, String), (StatusCode, String)> {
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
        Some((ticket, owner)) => {
            mark_seen(&state.pool, caller, &ticket).await;
            Ok((ticket, owner))
        }
        None => Err(not_found()),
    }
}
