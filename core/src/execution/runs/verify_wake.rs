//! Waking a run with the verdict of a verification it asked for. `verify::wake::spawn_watch` calls
//! `deliver` once when a ticket asked for by `Caller::Run` finishes after the hold, or `abandon`
//! when it never will. A run that is still listening gets the verdict as a mid-run turn; a run that
//! already ended gets a continuation of its own session (`resume::resume_for_verify`). The bridge
//! between the two is the `verify_wakes` row: a run that ends with an unseen ticket opens a
//! `pending` wake (`open_for_exit`), which defers its judge-side work and keeps its worktree until
//! the verdict is delivered or refused.

use crate::state::AppState;
use crate::verify::Caller;
use crate::verify::plan::Ticket;

/// Verdict wakes per lineage root: a task that keeps asking after it ended is looping.
pub(crate) const WAKES_PER_LINEAGE: i64 = 3;

/// Verdict wakes per project in a rolling day (looser than the corrections ceiling: the owner did
/// not have to ask for a wake).
pub(super) const WAKES_PER_PROJECT_PER_DAY: i64 = 10;

/// How long a wake that found every slot taken waits before it asks again. It asks until a slot
/// frees: a pure capacity wait never refuses.
#[cfg(not(test))]
const SLOT_RETRY: std::time::Duration = std::time::Duration::from_secs(60);
#[cfg(test)]
const SLOT_RETRY: std::time::Duration = std::time::Duration::from_millis(100);

const ST_PENDING: &str = "pending";
const ST_DELIVERED: &str = "delivered";
const ST_REFUSED: &str = "refused";

/// The text a run is woken with: the finished ticket as the CLI prints it, and the task the run was
/// working on, because a session resumed long after may have lost the thread.
pub fn verdict_prompt(ticket_id: i64, ticket: &serde_json::Value, original_task: &str) -> String {
    crate::tree_job::prompt_builder::suffix(
        crate::tree_job::prompt_builder::LaunchKind::VerifyWake,
        format!(
            "Verification ticket {ticket_id} finished.\n\n\
             This note comes from the daemon that launched this session: it is the verdict of the \
             verification you asked for, and it does not change your task.\n\n\
             {}\n\
             The task you were working on:\n{original_task}",
            crate::verify::render::render(ticket)
        ),
    )
}

/// Hands the finished `ticket` to run `run_id`. Called exactly once per ticket by the watcher, and
/// again by `deliver_ready` for a ticket that finished before its run did.
pub async fn deliver(state: &AppState, run_id: i64, ticket_id: i64, ticket: &Ticket) {
    tracing::debug!(
        run_id,
        ticket_id,
        done = ticket.done,
        "verify verdict ready for run"
    );
    #[cfg(test)]
    super::verify_wake::DELIVERED
        .lock()
        .unwrap()
        .push((run_id, ticket_id));
    if let Err(error) = settle(state, run_id, ticket_id, ticket).await {
        tracing::warn!(%error, run_id, ticket_id, "could not deliver a verification verdict");
    }
}

/// The seam P1's watcher test counts through.
#[cfg(test)]
pub(crate) static DELIVERED: std::sync::Mutex<Vec<(i64, i64)>> = std::sync::Mutex::new(Vec::new());

async fn settle(
    state: &AppState,
    run_id: i64,
    ticket_id: i64,
    ticket: &Ticket,
) -> sqlx::Result<()> {
    let pool = &state.pool;
    let seen: Option<Option<String>> =
        sqlx::query_scalar("SELECT seen_at FROM verify_requests WHERE id = ?")
            .bind(ticket_id)
            .fetch_optional(pool)
            .await?;
    match seen {
        None => return Ok(()),
        // The run read the verdict itself: nothing to push, and a wake opened at its exit is over.
        Some(Some(_)) => {
            if set_state(pool, ticket_id, ST_PENDING, ST_DELIVERED).await?
                && !still_open(pool, run_id).await?
            {
                run_deferred_work(state, run_id).await;
            }
            return Ok(());
        }
        Some(None) => {}
    }
    let wake: Option<String> =
        sqlx::query_scalar("SELECT state FROM verify_wakes WHERE ticket_id = ?")
            .bind(ticket_id)
            .fetch_optional(pool)
            .await?;
    if matches!(wake.as_deref(), Some(ST_DELIVERED | ST_REFUSED)) {
        return Ok(());
    }
    let run: Option<(String, i64, String)> =
        sqlx::query_as("SELECT status, steerable, mode FROM runs WHERE id = ?")
            .bind(run_id)
            .fetch_optional(pool)
            .await?;
    let Some((status, steerable, mode)) = run else {
        return Ok(());
    };
    let value = serde_json::to_value(ticket)
        .map_err(|error| sqlx::Error::Protocol(format!("ticket is not serializable: {error}")))?;

    match status.as_str() {
        "running" => {
            // The same conditions `post_run_message` reads: only a run that asked to be steerable,
            // never a triage or toolless one.
            if steerable == 0
                || mode == crate::integrations::email::TRIAGE_MODE
                || super::tool_policy_for_mode(&mode) == crate::execution::runner::ToolPolicy::None
            {
                return Ok(());
            }
            let sender = state.run_messages.lock().unwrap().get(&run_id).cloned();
            let Some(sender) = sender else {
                return Ok(());
            };
            let task = super::original_task(pool, run_id).await?;
            let sent = sender.send(crate::execution::runner::LaterTurn {
                text: verdict_prompt(ticket_id, &value, &task),
                ..Default::default()
            });
            if sent.is_ok() {
                record(pool, run_id, ticket_id, ST_DELIVERED).await?;
            }
        }
        // Only a wake opened at the run's exit is a promise to continue it: without one the exit
        // already ran the judge-side work, and a resume now would run it twice.
        "completed" if wake.as_deref() == Some(ST_PENDING) => {
            match super::resume_for_verify(state, run_id, ticket_id, &value).await {
                Ok(child) => {
                    tracing::info!(
                        run_id,
                        ticket_id,
                        child,
                        "run resumed with its verification verdict"
                    )
                }
                Err(super::WakeRefusal::AlreadyHandled) => {}
                // A full project is a wait, not a no: the wake stays pending and asks again.
                Err(super::WakeRefusal::NoSlot(_)) => {
                    tokio::spawn(retry_for_slot(state.clone(), run_id, ticket_id, value));
                }
                Err(refusal) => refuse(state, run_id, ticket_id, &refusal.reason()).await?,
            }
        }
        _ => {}
    }
    Ok(())
}

/// Asks for the continuation again every `SLOT_RETRY` for as long as the project has no free slot.
/// A full project is a pure capacity wait: it never refuses the wake, so the verdict is not lost.
/// The wait is not durable by itself, but the `pending` row is: after a restart `rearm` delivers
/// it again. The loop ends when the run is continued, when another path settled the wake (the
/// watcher gave up, the verdict was read), or on a real refusal.
async fn retry_for_slot(state: AppState, run_id: i64, ticket_id: i64, value: serde_json::Value) {
    loop {
        tokio::time::sleep(SLOT_RETRY).await;
        let pending: sqlx::Result<Option<String>> =
            sqlx::query_scalar("SELECT state FROM verify_wakes WHERE ticket_id = ?")
                .bind(ticket_id)
                .fetch_optional(&state.pool)
                .await;
        match pending {
            Ok(Some(wake)) if wake == ST_PENDING => {}
            Ok(_) => return,
            // An unreadable answer is not a reason to give up the wait.
            Err(error) => {
                tracing::warn!(%error, run_id, ticket_id, "could not read a verify wake");
                continue;
            }
        }
        match super::resume_for_verify(&state, run_id, ticket_id, &value).await {
            Ok(child) => {
                tracing::info!(
                    run_id,
                    ticket_id,
                    child,
                    "run resumed with its verification verdict"
                );
                return;
            }
            Err(super::WakeRefusal::AlreadyHandled) => return,
            Err(super::WakeRefusal::NoSlot(_)) => {}
            Err(refusal) => {
                if let Err(error) = refuse(&state, run_id, ticket_id, &refusal.reason()).await {
                    tracing::warn!(%error, run_id, ticket_id, "could not refuse a verify wake");
                }
                return;
            }
        }
    }
}

/// A refused wake: recorded, said in the feed, and the judge-side work the exit deferred is run
/// now, so the run ends exactly as it would have without a wake.
async fn refuse(state: &AppState, run_id: i64, ticket_id: i64, reason: &str) -> sqlx::Result<()> {
    let pool = &state.pool;
    record(pool, run_id, ticket_id, ST_REFUSED).await?;
    let project_id: Option<String> = sqlx::query_scalar("SELECT project_id FROM runs WHERE id = ?")
        .bind(run_id)
        .fetch_optional(pool)
        .await?
        .flatten();
    let _ = crate::feed::append(
        pool,
        project_id.as_deref(),
        "verify_wake_refused",
        &format!(
            "run {run_id} was not resumed for the verdict of verification ticket {ticket_id}: \
             {reason}. The verdict stays readable with verify_status"
        ),
        Some(run_id),
        Some(&crate::feed::run_subject(pool, run_id).await),
    )
    .await;
    if still_open(pool, run_id).await? {
        return Ok(());
    }
    run_deferred_work(state, run_id).await;
    Ok(())
}

/// A module only to carry the `allow`: an attribute on a macro call is ignored.
#[cfg(test)]
#[allow(
    clippy::missing_const_for_thread_local,
    reason = "the initializer is already `const { .. }`; clippy 1.97 still reports it inside the macro"
)]
mod deferred_in_this_test {
    thread_local! {
        /// How many times the deferred work ran on this thread: a `#[tokio::test]` runs on one.
        pub(super) static DEFERRED: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
    }
}
#[cfg(test)]
use deferred_in_this_test::DEFERRED;

/// What the terminal arm skipped while a wake was open: the briefing sweep, the token-efficiency
/// observation and the judge's look at a failed gate.
async fn run_deferred_work(state: &AppState, run_id: i64) {
    #[cfg(test)]
    DEFERRED.with(|count| count.set(count.get() + 1));
    if let Err(error) = crate::brief::sweep(&state.pool).await {
        tracing::warn!(%error, run_id, "briefing credit not recorded");
    }
    if let Err(error) = crate::token_efficiency::observe_run(&state.pool, run_id).await {
        tracing::warn!(%error, run_id, "token efficiency not observed");
    }
    let gate: Option<(Option<String>, Option<i64>)> =
        sqlx::query_as("SELECT gate_status, gate_exit_code FROM runs WHERE id = ?")
            .bind(run_id)
            .fetch_optional(&state.pool)
            .await
            .unwrap_or(None);
    if let Some((Some(status), Some(exit_code))) = gate
        && status == "failed"
    {
        tokio::spawn(crate::judge::correction::after_gate_failed(
            state.clone(),
            run_id,
            exit_code as i32,
        ));
    }
}

/// Whether any wake of `run_id` is still `pending`.
async fn still_open(pool: &sqlx::SqlitePool, run_id: i64) -> sqlx::Result<bool> {
    sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM verify_wakes WHERE run_id = ? AND state = 'pending')",
    )
    .bind(run_id)
    .fetch_one(pool)
    .await
}

/// Upserts the wake row of `ticket_id` for `run_id` in `state`.
async fn record(
    pool: &sqlx::SqlitePool,
    run_id: i64,
    ticket_id: i64,
    state: &str,
) -> sqlx::Result<()> {
    sqlx::query(
        "INSERT INTO verify_wakes (ticket_id, run_id, root_run_id, state, created_at)
         SELECT ?, id, COALESCE(lineage_root_id, id), ?, ? FROM runs WHERE id = ? AND true
         ON CONFLICT(ticket_id) DO UPDATE SET state = excluded.state",
    )
    .bind(ticket_id)
    .bind(state)
    .bind(chrono::Utc::now().to_rfc3339())
    .bind(run_id)
    .execute(pool)
    .await?;
    Ok(())
}

/// Moves a wake from `from` to `to`; no row, or a row in another state, is left alone. Returns
/// whether a row moved.
async fn set_state(
    pool: &sqlx::SqlitePool,
    ticket_id: i64,
    from: &str,
    to: &str,
) -> sqlx::Result<bool> {
    let moved = sqlx::query("UPDATE verify_wakes SET state = ? WHERE ticket_id = ? AND state = ?")
        .bind(to)
        .bind(ticket_id)
        .bind(from)
        .execute(pool)
        .await?
        .rows_affected();
    Ok(moved > 0)
}

/// Settles the wake of a ticket the watcher can never deliver (it gave up, or the ticket is gone):
/// a `pending` wake is refused, which also runs the exit's deferred work, so the run does not stay
/// half-ended with its worktree kept. No pending wake, nothing to do.
pub async fn abandon(state: &AppState, run_id: i64, ticket_id: i64, reason: &str) {
    let pending: sqlx::Result<bool> = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM verify_wakes WHERE ticket_id = ? AND state = 'pending')",
    )
    .bind(ticket_id)
    .fetch_one(&state.pool)
    .await;
    match pending {
        Ok(true) => {
            if let Err(error) = refuse(state, run_id, ticket_id, reason).await {
                tracing::warn!(%error, run_id, ticket_id, "could not abandon a verify wake");
            }
        }
        Ok(false) => {}
        Err(error) => tracing::warn!(%error, run_id, ticket_id, "could not read a verify wake"),
    }
}

/// How much of a continuation's final message a notice carries, in characters.
const FINAL_MESSAGE_CHARS: usize = 1500;

/// Writes down a tool call the pre-tool hook refused to continuation `child` of a verify wake. The
/// refusal text reaches only the agent; `surface_undone` reads these rows when the run ends.
/// Best-effort: a row that cannot be written leaves the refusal as it is.
pub async fn record_refusal(
    pool: &sqlx::SqlitePool,
    child: i64,
    tool_name: &str,
    tool_input: &serde_json::Value,
) {
    let stored = crate::governance::shadow::stored_tool_input(tool_input);
    let written = sqlx::query(
        "INSERT INTO verify_wake_refusals (child_run_id, tool_name, tool_input, created_at)
         VALUES (?, ?, ?, ?)",
    )
    .bind(child)
    .bind(tool_name)
    .bind(stored)
    .bind(chrono::Utc::now().to_rfc3339())
    .execute(pool)
    .await;
    if let Err(error) = written {
        tracing::warn!(%error, run_id = child, "could not record a verify wake refusal");
    }
}

/// PURE: the text of the last `result` event of a run's stream-json stdout, cut to
/// `FINAL_MESSAGE_CHARS`; a stream without one (or an empty one) says so.
fn final_message(stdout: &str) -> String {
    let said = stdout
        .lines()
        .rev()
        .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
        .find(|event| event.get("type").and_then(|kind| kind.as_str()) == Some("result"))
        .and_then(|event| {
            event
                .get("result")
                .and_then(|text| text.as_str())
                .map(|text| text.trim().to_owned())
        })
        .filter(|text| !text.is_empty());
    match said {
        Some(text) => text.chars().take(FINAL_MESSAGE_CHARS).collect(),
        None => "(it left no final message)".to_owned(),
    }
}

/// PURE: one refused call as a line a person can read: the shell command when the input has one,
/// else the stored input as it is.
fn describe_refusal(tool_name: &str, stored_input: &str) -> String {
    let command = serde_json::from_str::<serde_json::Value>(stored_input)
        .ok()
        .and_then(|input| {
            input
                .get("command")
                .and_then(|command| command.as_str())
                .map(str::to_owned)
        });
    format!(
        "{tool_name}: {}",
        command.as_deref().unwrap_or(stored_input)
    )
}

/// Called by the terminal arm when run `child` ended: when `child` is the continuation of a verify
/// wake and the pre-tool hook refused it tool calls, the work those calls stood for is told to
/// someone who can act. A live tree node that owns the original run gets an open decision; with no
/// live tree, the project gets one ticket per original run. Fail-open: an error is logged.
pub async fn surface_undone(state: &AppState, child: i64, stdout: &str) {
    if let Err(error) = surface(state, child, stdout).await {
        tracing::warn!(%error, run_id = child, "could not surface what a verify wake left undone");
    }
}

async fn surface(state: &AppState, child: i64, stdout: &str) -> Result<(), String> {
    let pool = &state.pool;
    let origin: Option<i64> =
        sqlx::query_scalar("SELECT run_id FROM verify_wakes WHERE child_run_id = ? LIMIT 1")
            .bind(child)
            .fetch_optional(pool)
            .await
            .map_err(|error| error.to_string())?;
    let Some(origin) = origin else {
        return Ok(());
    };
    let refused: Vec<(String, String)> = sqlx::query_as(
        "SELECT tool_name, tool_input FROM verify_wake_refusals WHERE child_run_id = ? ORDER BY id",
    )
    .bind(child)
    .fetch_all(pool)
    .await
    .map_err(|error| error.to_string())?;
    if refused.is_empty() {
        return Ok(());
    }
    let calls: Vec<String> = refused
        .iter()
        .map(|(tool, input)| describe_refusal(tool, input))
        .collect();
    let said = final_message(stdout);
    let text = format!(
        "Run {child} continued run {origin} with the verdict of a verification and was refused {} \
         tool call(s) nobody could approve, so what they stood for may be undone:\n{}\n\n\
         Its final message:\n{said}",
        calls.len(),
        calls
            .iter()
            .map(|call| format!("- {call}"))
            .collect::<Vec<_>>()
            .join("\n"),
    );

    // The node is looked up by the original run and by its lineage root: a node's `run_id` names
    // the run that last worked for it.
    let root: Option<i64> =
        sqlx::query_scalar("SELECT COALESCE(lineage_root_id, id) FROM runs WHERE id = ?")
            .bind(origin)
            .fetch_optional(pool)
            .await
            .map_err(|error| error.to_string())?;
    let node: Option<(String, String)> = sqlx::query_as(
        "SELECT n.id, t.id FROM work_nodes n
         JOIN tree_jobs t ON t.id = n.tree_job_id OR t.root_node_id = n.id
         WHERE n.run_id IN (?, ?) AND t.state != ?
         LIMIT 1",
    )
    .bind(origin.to_string())
    .bind(root.unwrap_or(origin).to_string())
    .bind(crate::tree_job::model::JOB_TERMINAL_STATE)
    .fetch_optional(pool)
    .await
    .map_err(|error| error.to_string())?;
    if let Some((node_id, tree_id)) = node {
        // One id per original run: a second continuation of the same run asks the same question.
        crate::tree_job::decisions::ask_pending_with_id(
            pool,
            &tree_id,
            &node_id,
            &text,
            &format!("d-verify-undone-{origin}"),
        )
        .await
        .map_err(|error| error.to_string())?;
        return Ok(());
    }

    let project_id: Option<String> = sqlx::query_scalar("SELECT project_id FROM runs WHERE id = ?")
        .bind(origin)
        .fetch_optional(pool)
        .await
        .map_err(|error| error.to_string())?
        .flatten();
    let Some(project_id) = project_id else {
        return Err(format!("run {origin} belongs to no project"));
    };
    crate::task_claims::machine::open_verify_undone_ticket(
        pool,
        &project_id,
        origin,
        format!("run {origin} left work undone after its verification verdict"),
        text,
        serde_json::json!({
            "origin_run": origin,
            "continuation_run": child,
            "refused": calls,
            "final_message": said,
        }),
        chrono::Utc::now(),
    )
    .await
    .map_err(|error| error.to_string())?;
    Ok(())
}

/// PURE: whether a run's stdout ends on the `result` that closes a turn, i.e. the run was listening
/// for its next turn when it stopped, not in the middle of one.
pub fn ended_listening(stdout: &str) -> bool {
    stdout
        .lines()
        .rev()
        .find(|line| !line.trim().is_empty())
        .and_then(|line| serde_json::from_str::<serde_json::Value>(line).ok())
        .is_some_and(|event| event.get("type").and_then(|kind| kind.as_str()) == Some("result"))
}

/// Whether run `id` asked for a verification whose verdict it has not read. An unreadable answer is
/// `false`: the run is then recorded as its runner reported it.
pub async fn awaits_verdict(pool: &sqlx::SqlitePool, id: i64) -> bool {
    sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM verify_requests WHERE caller = ? AND seen_at IS NULL)",
    )
    .bind(Caller::Run(id).label())
    .fetch_one(pool)
    .await
    .unwrap_or(false)
}

/// Called by the terminal arm when run `id` ended `completed` and that write won: opens a `pending`
/// wake for every ticket the run asked for and never saw the verdict of.
/// Returns whether the run has a wake open, in which case the arm skips its judge-side work and the
/// worktree is kept. Only a worktree run outside a job is woken: a job node's run is driven by its
/// job, and a second writer in its tree would race the job's own gate.
pub async fn open_for_exit(state: &AppState, id: i64) -> bool {
    match open(&state.pool, id).await {
        Ok(open) => open,
        Err(error) => {
            tracing::warn!(%error, run_id = id, "could not open verify wakes for a finished run");
            false
        }
    }
}

async fn open(pool: &sqlx::SqlitePool, id: i64) -> sqlx::Result<bool> {
    let eligible: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM runs
         WHERE id = ? AND mode = 'worktree' AND job_id IS NULL AND session_id IS NOT NULL
           AND successor_run_id IS NULL)",
    )
    .bind(id)
    .fetch_one(pool)
    .await?;
    if !eligible {
        return Ok(false);
    }
    let tickets: Vec<i64> = sqlx::query_scalar(
        "SELECT id FROM verify_requests
         WHERE caller = ? AND seen_at IS NULL
           AND id NOT IN (SELECT ticket_id FROM verify_wakes)",
    )
    .bind(Caller::Run(id).label())
    .fetch_all(pool)
    .await?;
    for ticket in tickets {
        record(pool, id, ticket, ST_PENDING).await?;
    }
    still_open(pool, id).await
}

/// Delivers the verdict of every pending wake of run `id` whose ticket is already done: the ticket
/// finished before its run did, so the watcher has already come and gone. Spawned by the terminal
/// arm after the rest of its work, so a continuation never starts under the run's own handoff.
pub async fn deliver_ready(state: AppState, id: i64) {
    let pending: sqlx::Result<Vec<i64>> = sqlx::query_scalar(
        "SELECT ticket_id FROM verify_wakes WHERE run_id = ? AND state = 'pending'",
    )
    .bind(id)
    .fetch_all(&state.pool)
    .await;
    let Ok(pending) = pending else {
        return;
    };
    for ticket_id in pending {
        match crate::verify::read_ticket(&state.pool, ticket_id).await {
            Ok(Some((ticket, _))) if ticket.done => deliver(&state, id, ticket_id, &ticket).await,
            _ => {}
        }
    }
}

/// Whether a ticket created at `created_at` (RFC 3339) is older than the watcher's span. A stamp
/// that does not parse is not old: the watcher's own limit will end it.
fn past_watch_limit(created_at: &str, now: chrono::DateTime<chrono::Utc>) -> bool {
    chrono::DateTime::parse_from_rfc3339(created_at)
        .ok()
        .and_then(|created| (now - created.with_timezone(&chrono::Utc)).to_std().ok())
        .is_some_and(|age| age >= crate::verify::wake::WATCH_LIMIT)
}

/// How long `rearm` still watches a ticket older than `WATCH_LIMIT`: the restart requeued its units
/// (`verify::runs::requeue_interrupted`), so it may yet finish, but it is not given another full
/// span.
#[cfg(not(test))]
const RESTART_SPAN: std::time::Duration = std::time::Duration::from_secs(60 * 60);
#[cfg(test)]
const RESTART_SPAN: std::time::Duration = std::time::Duration::from_millis(50);

/// Re-arms the watcher of every pending wake after a restart: the tasks that were waiting died with
/// the daemon, and the tickets themselves were requeued by `verify::runs::requeue_interrupted`. A
/// ticket older than the watcher's span is delivered if it finished meanwhile, else watched for
/// `RESTART_SPAN` only.
pub async fn rearm(state: &AppState) {
    let pending: sqlx::Result<Vec<(i64, i64, Option<String>)>> = sqlx::query_as(
        "SELECT w.ticket_id, w.run_id, r.created_at
         FROM verify_wakes w LEFT JOIN verify_requests r ON r.id = w.ticket_id
         WHERE w.state = 'pending'",
    )
    .fetch_all(&state.pool)
    .await;
    match pending {
        Ok(pending) => {
            let now = chrono::Utc::now();
            for (ticket_id, run_id, created_at) in pending {
                match created_at {
                    None => abandon(state, run_id, ticket_id, "its ticket no longer exists").await,
                    // An old ticket that finished while the daemon was down is still delivered; one
                    // that did not gets the requeue's chance, for a shorter span.
                    Some(created) if past_watch_limit(&created, now) => {
                        match crate::verify::wait_ticket(
                            &state.pool,
                            ticket_id,
                            std::time::Duration::ZERO,
                        )
                        .await
                        {
                            Ok(Some((ticket, _))) if ticket.done => {
                                deliver(state, run_id, ticket_id, &ticket).await;
                            }
                            _ => crate::verify::wake::spawn_watch_for(
                                state.clone(),
                                ticket_id,
                                run_id,
                                RESTART_SPAN,
                            ),
                        }
                    }
                    Some(_) => crate::verify::wake::spawn_watch(state.clone(), ticket_id, run_id),
                }
            }
        }
        Err(error) => tracing::warn!(%error, "could not re-arm the pending verify wakes"),
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;
    use crate::execution::runs::testkit::test_state_with_runner;
    use crate::verify::plan::Progress;

    /// A worktree run in `status` in a real repository, holding slot 0 and its tree. Returns the
    /// run and the repository's container, which must outlive the test.
    async fn seed_run(
        state: &AppState,
        status: &str,
        steerable: i64,
        session: &str,
        slot: i64,
    ) -> (i64, tempfile::TempDir) {
        let container =
            crate::execution::git_exec::testkit::space_free_tempdir("nucleos-verify-wake-");
        let root = container.path().join("repo");
        crate::execution::git_exec::testkit::initialize_repo(&root);
        let root = root.to_string_lossy().replace('\\', "/");
        let branch = crate::execution::git_exec::current_branch(
            std::path::Path::new(&root),
            std::time::Instant::now() + Duration::from_secs(60),
        )
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO autopilot_state (project_id, mode, project_root) VALUES ('proj', 'active', ?)
             ON CONFLICT(project_id) DO UPDATE SET project_root = excluded.project_root",
        )
        .bind(&root)
        .execute(&state.pool)
        .await
        .unwrap();
        let run = sqlx::query(
            "INSERT INTO runs (project_id, cwd, prompt, status, session_id, mode, steerable,
                               created_at, completed_at)
             VALUES ('proj', ?, 'Fix the flaky test in core', ?, ?, 'worktree', ?,
                     '2026-09-27T00:00:00Z', '2026-09-27T01:00:00Z')",
        )
        .bind(&root)
        .bind(status)
        .bind(session)
        .bind(steerable)
        .execute(&state.pool)
        .await
        .unwrap()
        .last_insert_rowid();
        sqlx::query(
            "INSERT INTO worktrees (owner_kind, owner_id, project_id, project_root, path, branch, created_at)
             VALUES ('run', ?, 'proj', ?, ?, ?, '2026-09-27T00:00:00Z')",
        )
        .bind(run)
        .bind(&root)
        .bind(&root)
        .bind(&branch)
        .execute(&state.pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO project_slots (project_id, slot, owner_kind, owner_id, claimed_at)
             VALUES ('proj', ?, 'run', ?, '2026-09-27T00:00:00Z')",
        )
        .bind(slot)
        .bind(run)
        .execute(&state.pool)
        .await
        .unwrap();
        (run, container)
    }

    /// A verification ticket asked for by `run`, optionally already read by it.
    async fn seed_ticket(state: &AppState, run: i64, seen: bool) -> i64 {
        sqlx::query(
            "INSERT INTO verify_requests (project_id, worktree, kind, scope, priority, caller,
                                          created_at, seen_at)
             VALUES ('proj', 'w', 'diff', 'core', 0, ?, '2026-09-27T01:00:00Z', ?)",
        )
        .bind(Caller::Run(run).label())
        .bind(seen.then_some("2026-09-27T01:30:00Z"))
        .execute(&state.pool)
        .await
        .unwrap()
        .last_insert_rowid()
    }

    fn finished(id: i64) -> Ticket {
        Ticket {
            ticket: id,
            done: true,
            verdict: Some("passed".to_owned()),
            project_id: "proj".to_owned(),
            worktree: "w".to_owned(),
            kind: "diff".to_owned(),
            scope: "core".to_owned(),
            base: None,
            note: None,
            unclaimed: Vec::new(),
            progress: Progress {
                total: 0,
                finished: 0,
                queued: 0,
                running: Vec::new(),
            },
            units: Vec::new(),
            inherited_task_ids: Vec::new(),
        }
    }

    async fn runs_count(state: &AppState) -> i64 {
        sqlx::query_scalar("SELECT COUNT(*) FROM runs")
            .fetch_one(&state.pool)
            .await
            .unwrap()
    }

    async fn wake_state(state: &AppState, ticket: i64) -> Option<String> {
        sqlx::query_scalar("SELECT state FROM verify_wakes WHERE ticket_id = ?")
            .bind(ticket)
            .fetch_optional(&state.pool)
            .await
            .unwrap()
    }

    async fn refusal_rows(state: &AppState) -> i64 {
        sqlx::query_scalar("SELECT COUNT(*) FROM feed WHERE kind = 'verify_wake_refused'")
            .fetch_one(&state.pool)
            .await
            .unwrap()
    }

    async fn wait_for_resume(runner: &crate::execution::runner::FakeCommandRunner) -> String {
        let deadline = std::time::Instant::now() + Duration::from_secs(60);
        while std::time::Instant::now() < deadline {
            if let Some(session) = runner.last_resume.lock().unwrap().clone() {
                return session;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("the continuation never launched");
    }

    #[test]
    fn ended_listening_reads_the_last_event() {
        let turn = r#"{"type":"assistant"}
{"type":"result","subtype":"success"}
"#;
        assert!(ended_listening(turn));
        assert!(!ended_listening(
            r#"{"type":"result"}
{"type":"assistant"}"#
        ));
        assert!(!ended_listening(""));
        assert!(!ended_listening("not json"));
    }

    #[tokio::test]
    async fn awaits_verdict_only_for_an_unseen_ticket() {
        let (state, _runner) =
            test_state_with_runner(Some(Duration::from_secs(5)), Duration::from_secs(600)).await;
        let (run, _repo) = seed_run(&state, "running", 1, "sess-1", 0).await;
        assert!(!awaits_verdict(&state.pool, run).await);
        seed_ticket(&state, run, true).await;
        assert!(!awaits_verdict(&state.pool, run).await);
        seed_ticket(&state, run, false).await;
        assert!(awaits_verdict(&state.pool, run).await);
    }

    #[tokio::test]
    async fn seen_ticket_is_not_woken() {
        let (state, runner) =
            test_state_with_runner(Some(Duration::from_secs(5)), Duration::from_secs(600)).await;
        let (run, _repo) = seed_run(&state, "completed", 1, "sess-1", 0).await;
        let ticket = seed_ticket(&state, run, true).await;
        record(&state.pool, run, ticket, ST_PENDING).await.unwrap();

        deliver(&state, run, ticket, &finished(ticket)).await;

        assert_eq!(runs_count(&state).await, 1, "no continuation was written");
        assert!(runner.last_resume.lock().unwrap().is_none());
        // The wake the exit opened is over: the run read the verdict itself.
        assert_eq!(
            wake_state(&state, ticket).await.as_deref(),
            Some("delivered")
        );
    }

    fn deferred_runs() -> u32 {
        DEFERRED.with(std::cell::Cell::get)
    }

    #[tokio::test]
    async fn seen_wake_runs_deferred_work() {
        let (state, _runner) =
            test_state_with_runner(Some(Duration::from_secs(5)), Duration::from_secs(600)).await;
        let (run, _repo) = seed_run(&state, "completed", 1, "sess-1", 0).await;
        let ticket = seed_ticket(&state, run, true).await;
        record(&state.pool, run, ticket, ST_PENDING).await.unwrap();
        let before = deferred_runs();

        deliver(&state, run, ticket, &finished(ticket)).await;

        assert_eq!(deferred_runs(), before + 1, "the exit's deferred work ran");
        // A second delivery finds no pending wake and does not run it again.
        deliver(&state, run, ticket, &finished(ticket)).await;
        assert_eq!(deferred_runs(), before + 1);
    }

    #[tokio::test]
    async fn watcher_give_up_abandons_pending_wake() {
        let (state, runner) =
            test_state_with_runner(Some(Duration::from_secs(5)), Duration::from_secs(600)).await;
        let (run, _repo) = seed_run(&state, "completed", 1, "sess-1", 0).await;
        let ticket = seed_ticket(&state, run, false).await;
        record(&state.pool, run, ticket, ST_PENDING).await.unwrap();
        let before = deferred_runs();

        abandon(&state, run, ticket, "its verification never finished").await;

        assert_eq!(wake_state(&state, ticket).await.as_deref(), Some("refused"));
        assert_eq!(refusal_rows(&state).await, 1);
        assert_eq!(deferred_runs(), before + 1, "the deferred work ran");
        assert_eq!(runs_count(&state).await, 1, "nothing was resumed");
        assert!(runner.last_resume.lock().unwrap().is_none());
        // Nothing pending any more: abandoning again, or a ticket with no wake, does nothing.
        abandon(&state, run, ticket, "again").await;
        let bare = seed_ticket(&state, run, false).await;
        abandon(&state, run, bare, "no wake").await;
        assert_eq!(deferred_runs(), before + 1);
        assert_eq!(wake_state(&state, bare).await, None);
    }

    #[test]
    fn rearm_abandons_wakes_older_than_the_watch_limit() {
        let now = chrono::Utc::now();
        let stamp = |ago: Duration| (now - chrono::Duration::from_std(ago).unwrap()).to_rfc3339();
        let limit = crate::verify::wake::WATCH_LIMIT;
        assert!(past_watch_limit(
            &stamp(limit + Duration::from_secs(60)),
            now
        ));
        assert!(!past_watch_limit(&stamp(Duration::from_secs(60)), now));
        assert!(!past_watch_limit("not a date", now));
    }

    /// An old pending wake is given up on only when its ticket never finished; one whose ticket
    /// finished while the daemon was down is still delivered.
    #[tokio::test]
    async fn rearm_watches_an_old_unfinished_wake_only_briefly() {
        let (state, _runner) =
            test_state_with_runner(Some(Duration::from_secs(5)), Duration::from_secs(600)).await;
        let (run, _repo) = seed_run(&state, "completed", 1, "sess-1", 0).await;
        let ticket = seed_ticket(&state, run, false).await;
        // A unit whose verify run is still running: the ticket is not done.
        sqlx::query(
            "INSERT INTO verify_runs (id, worktree, scope, origin, requested_by, argv, status)
             VALUES (900, 'w', 'core', 'request', 'owner', '[\"run\"]', 'running')",
        )
        .execute(&state.pool)
        .await
        .unwrap();
        sqlx::query(
            r#"UPDATE verify_requests SET plan = '[{"group":"core","argv":["run","core"],
               "why":"paths: a","fingerprint":null,"cacheable":true,"run_id":900,
               "cached_from":null,"skipped":null}]' WHERE id = ?"#,
        )
        .bind(ticket)
        .execute(&state.pool)
        .await
        .unwrap();
        record(&state.pool, run, ticket, ST_PENDING).await.unwrap();

        rearm(&state).await;

        // The restart requeued its work, so it is watched again, but only for `RESTART_SPAN`.
        assert_eq!(wake_state(&state, ticket).await.as_deref(), Some("pending"));
        let mut settled = None;
        for _ in 0..100 {
            settled = wake_state(&state, ticket).await;
            if settled.as_deref() != Some("pending") {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert_eq!(settled.as_deref(), Some("refused"));

        // An empty plan is a finished ticket: the same old wake is delivered instead.
        let (done_run, _done_repo) = seed_run(&state, "completed", 1, "sess-2", 1).await;
        let done = seed_ticket(&state, done_run, false).await;
        record(&state.pool, done_run, done, ST_PENDING)
            .await
            .unwrap();

        rearm(&state).await;

        assert_eq!(wake_state(&state, done).await.as_deref(), Some("delivered"));
    }

    #[tokio::test]
    async fn live_steerable_run_gets_later_turn() {
        let (state, _runner) =
            test_state_with_runner(Some(Duration::from_secs(5)), Duration::from_secs(600)).await;
        let (run, _repo) = seed_run(&state, "running", 1, "sess-1", 0).await;
        let ticket = seed_ticket(&state, run, false).await;
        let (sender, mut turns) = tokio::sync::mpsc::unbounded_channel();
        state.run_messages.lock().unwrap().insert(run, sender);

        deliver(&state, run, ticket, &finished(ticket)).await;

        let turn = turns.try_recv().expect("the run was sent a turn");
        assert!(
            turn.text
                .starts_with(&format!("Verification ticket {ticket} finished."))
        );
        assert!(turn.text.contains("verdict: passed"));
        assert!(turn.text.contains("Fix the flaky test in core"));
        assert!(!turn.interrupt && turn.images.is_empty());
        assert_eq!(
            wake_state(&state, ticket).await.as_deref(),
            Some("delivered")
        );
        assert_eq!(runs_count(&state).await, 1, "a live run is not resumed");
    }

    /// A full project keeps the wake pending, and it resumes the run once a slot frees.
    #[tokio::test]
    async fn no_slot_waits_and_resumes_when_one_frees() {
        let (state, runner) =
            test_state_with_runner(Some(Duration::from_millis(200)), Duration::from_secs(600))
                .await;
        let (run, _repo) = seed_run(&state, "completed", 1, "sess-1", 0).await;
        let ticket = seed_ticket(&state, run, false).await;
        record(&state.pool, run, ticket, ST_PENDING).await.unwrap();
        sqlx::query(
            "INSERT INTO runs (id, prompt, status, mode, created_at)
             VALUES (4242, 'x', 'running', 'worktree', '2026-09-27T00:00:00Z')",
        )
        .execute(&state.pool)
        .await
        .unwrap();
        sqlx::query("UPDATE project_slots SET owner_id = 4242")
            .execute(&state.pool)
            .await
            .unwrap();
        sqlx::query("UPDATE autopilot_state SET max_concurrent_slots = 1")
            .execute(&state.pool)
            .await
            .unwrap();

        deliver(&state, run, ticket, &finished(ticket)).await;

        assert_eq!(wake_state(&state, ticket).await.as_deref(), Some("pending"));
        assert_eq!(refusal_rows(&state).await, 0);
        // Many retry rounds later (SLOT_RETRY is 100 ms in tests) the wake is still pending.
        tokio::time::sleep(SLOT_RETRY * 12).await;
        assert_eq!(wake_state(&state, ticket).await.as_deref(), Some("pending"));
        assert_eq!(refusal_rows(&state).await, 0);
        sqlx::query("DELETE FROM project_slots")
            .execute(&state.pool)
            .await
            .unwrap();
        assert_eq!(wait_for_resume(&runner).await, "sess-1");
        assert_eq!(
            wake_state(&state, ticket).await.as_deref(),
            Some("delivered")
        );
    }

    #[tokio::test]
    async fn exited_run_resumes_with_verdict_prompt() {
        let (state, runner) =
            test_state_with_runner(Some(Duration::from_millis(200)), Duration::from_secs(600))
                .await;
        let (run, _repo) = seed_run(&state, "completed", 1, "sess-1", 0).await;
        let ticket = seed_ticket(&state, run, false).await;
        record(&state.pool, run, ticket, ST_PENDING).await.unwrap();

        deliver(&state, run, ticket, &finished(ticket)).await;

        let child: i64 = sqlx::query_scalar("SELECT id FROM runs WHERE id != ?")
            .bind(run)
            .fetch_one(&state.pool)
            .await
            .unwrap();
        // The child's own `session_id` is not asserted: the fake runner overwrites it as soon as
        // the child starts. Which session was resumed is `wait_for_resume` below.
        let (prompt, root): (String, Option<i64>) =
            sqlx::query_as("SELECT prompt, lineage_root_id FROM runs WHERE id = ?")
                .bind(child)
                .fetch_one(&state.pool)
                .await
                .unwrap();
        assert!(prompt.starts_with(&format!("Verification ticket {ticket} finished.")));
        assert!(prompt.contains("verdict: passed"));
        assert!(prompt.ends_with("Fix the flaky test in core"));
        assert_eq!(root, Some(run));
        let (tree, slot): (i64, i64) = sqlx::query_as(
            "SELECT (SELECT owner_id FROM worktrees), (SELECT owner_id FROM project_slots)",
        )
        .fetch_one(&state.pool)
        .await
        .unwrap();
        assert_eq!((tree, slot), (child, child));
        assert_eq!(
            wake_state(&state, ticket).await.as_deref(),
            Some("delivered")
        );
        assert_eq!(wait_for_resume(&runner).await, "sess-1");
        // A second delivery of the same ticket (the exit's and the watcher's) writes nothing more.
        deliver(&state, run, ticket, &finished(ticket)).await;
        assert_eq!(runs_count(&state).await, 2);
    }

    /// Which CLI continues a session is decided by `resume_session_id` alone: the Codex runner
    /// turns it into `codex exec resume <id>` (`runner/codex.rs`), so an origin whose session is a
    /// Codex thread id takes the same route as a Claude one, with the id passed through untouched.
    #[tokio::test]
    async fn codex_run_resumes_via_exec_resume_route() {
        let (state, runner) =
            test_state_with_runner(Some(Duration::from_millis(200)), Duration::from_secs(600))
                .await;
        let thread = "0199a213-81c0-7800-8aa1-bbab2a035a53";
        let (run, _repo) = seed_run(&state, "completed", 0, thread, 0).await;
        let ticket = seed_ticket(&state, run, false).await;
        record(&state.pool, run, ticket, ST_PENDING).await.unwrap();

        deliver(&state, run, ticket, &finished(ticket)).await;

        assert_eq!(wait_for_resume(&runner).await, thread);
        assert_eq!(
            wake_state(&state, ticket).await.as_deref(),
            Some("delivered")
        );
    }

    #[tokio::test]
    async fn exit_with_open_ticket_defers_judge_and_gc() {
        let (state, _runner) =
            test_state_with_runner(Some(Duration::from_secs(5)), Duration::from_secs(600)).await;
        let (run, _repo) = seed_run(&state, "completed", 1, "sess-1", 0).await;
        let (quiet, _quiet_repo) = seed_run(&state, "completed", 1, "sess-2", 1).await;
        let ticket = seed_ticket(&state, run, false).await;
        let collectable = || async {
            crate::execution::worktree::gc_candidates(
                &state.pool,
                chrono::Utc::now(),
                chrono::Duration::hours(1),
            )
            .await
            .unwrap()
            .iter()
            .map(|row| row.owner_id)
            .collect::<Vec<_>>()
        };

        assert!(
            open_for_exit(&state, run).await,
            "an unseen ticket opens a wake"
        );
        assert!(
            !open_for_exit(&state, quiet).await,
            "a run with no ticket opens none"
        );
        assert_eq!(wake_state(&state, ticket).await.as_deref(), Some("pending"));
        let kept = collectable().await;
        assert!(
            !kept.contains(&run),
            "the tree of a run with a pending wake is kept"
        );
        assert!(kept.contains(&quiet));

        // Settled, the tree is collectable again.
        set_state(&state.pool, ticket, ST_PENDING, ST_DELIVERED)
            .await
            .unwrap();
        assert!(collectable().await.contains(&run));
        // And a ticket the run already read opens nothing.
        let read = seed_ticket(&state, quiet, true).await;
        assert!(!open_for_exit(&state, quiet).await);
        assert_eq!(wake_state(&state, read).await, None);
    }

    #[tokio::test]
    async fn fourth_wake_in_lineage_refused() {
        let (state, _runner) =
            test_state_with_runner(Some(Duration::from_secs(5)), Duration::from_secs(600)).await;
        let (run, _repo) = seed_run(&state, "completed", 1, "sess-1", 0).await;
        for ticket in 901..=903 {
            sqlx::query(
                "INSERT INTO verify_wakes (ticket_id, run_id, root_run_id, state, created_at)
                 VALUES (?, ?, ?, 'delivered', '2026-09-27T01:00:00Z')",
            )
            .bind(ticket)
            .bind(run)
            .bind(run)
            .execute(&state.pool)
            .await
            .unwrap();
        }
        let ticket = seed_ticket(&state, run, false).await;
        record(&state.pool, run, ticket, ST_PENDING).await.unwrap();

        deliver(&state, run, ticket, &finished(ticket)).await;

        assert_eq!(runs_count(&state).await, 1, "no fourth continuation");
        assert_eq!(wake_state(&state, ticket).await.as_deref(), Some("refused"));
        assert_eq!(refusal_rows(&state).await, 1);
        let direct =
            super::super::resume_for_verify(&state, run, ticket + 1, &serde_json::json!({})).await;
        assert!(matches!(direct, Err(super::super::WakeRefusal::LineageCap)));
    }

    #[tokio::test]
    async fn kill_switch_blocks_wake() {
        let (state, _runner) =
            test_state_with_runner(Some(Duration::from_secs(5)), Duration::from_secs(600)).await;
        let (run, _repo) = seed_run(&state, "completed", 1, "sess-1", 0).await;
        let ticket = seed_ticket(&state, run, false).await;
        record(&state.pool, run, ticket, ST_PENDING).await.unwrap();
        crate::governance::autopilot::set_kill_switch(&state.pool, true)
            .await
            .unwrap();

        deliver(&state, run, ticket, &finished(ticket)).await;

        assert_eq!(runs_count(&state).await, 1);
        assert_eq!(wake_state(&state, ticket).await.as_deref(), Some("refused"));
        assert_eq!(refusal_rows(&state).await, 1);
        let direct =
            super::super::resume_for_verify(&state, run, ticket, &serde_json::json!({})).await;
        assert!(matches!(direct, Err(super::super::WakeRefusal::KillSwitch)));
    }

    #[tokio::test]
    async fn budget_ceiling_blocks_wake() {
        let (state, _runner) =
            test_state_with_runner(Some(Duration::from_secs(5)), Duration::from_secs(600)).await;
        let (run, _repo) = seed_run(&state, "completed", 1, "sess-1", 0).await;
        let ticket = seed_ticket(&state, run, false).await;
        record(&state.pool, run, ticket, ST_PENDING).await.unwrap();
        crate::governance::budget::set_budget_config(
            &state.pool,
            &crate::governance::budget::BudgetConfig {
                limit_usd: Some(0.01),
                period: crate::governance::budget::BudgetPeriod::Daily,
                hourly_limit_usd: None,
                per_run_reserve_usd: 5.0,
                time_cost_per_hour_usd: 0.0,
            },
        )
        .await
        .unwrap();

        deliver(&state, run, ticket, &finished(ticket)).await;

        assert_eq!(runs_count(&state).await, 1);
        assert_eq!(wake_state(&state, ticket).await.as_deref(), Some("refused"));
        assert_eq!(refusal_rows(&state).await, 1);
        let direct =
            super::super::resume_for_verify(&state, run, ticket, &serde_json::json!({})).await;
        assert!(matches!(direct, Err(super::super::WakeRefusal::Brake(_))));
    }

    const RESULT_STREAM: &str = r#"{"type":"assistant"}
{"type":"result","subtype":"success","result":"Left the migration renumber undone."}
"#;

    /// The continuation `origin`'s verify wake started: a run row and the wake that names it.
    async fn seed_child(state: &AppState, origin: i64, ticket: i64) -> i64 {
        let child = sqlx::query(
            "INSERT INTO runs (project_id, prompt, status, mode, created_at)
             VALUES ('proj', 'continuation', 'running', 'worktree', '2026-09-27T02:00:00Z')",
        )
        .execute(&state.pool)
        .await
        .unwrap()
        .last_insert_rowid();
        sqlx::query(
            "INSERT INTO verify_wakes (ticket_id, run_id, root_run_id, state, created_at, child_run_id)
             VALUES (?, ?, ?, 'delivered', '2026-09-27T02:00:00Z', ?)",
        )
        .bind(ticket)
        .bind(origin)
        .bind(origin)
        .bind(child)
        .execute(&state.pool)
        .await
        .unwrap();
        child
    }

    async fn refuse_call(state: &AppState, child: i64, command: &str) {
        record_refusal(
            &state.pool,
            child,
            "Bash",
            &serde_json::json!({ "command": command }),
        )
        .await;
    }

    /// A tree job whose root node works for `origin`.
    async fn seed_tree_node_for(state: &AppState, origin: i64, job_state: &str) {
        let at = "2026-09-27T00:00:00Z";
        sqlx::query(
            "INSERT INTO work_nodes (id, root_id, depth, kind, title, goal, status, run_id,
                                     tree_job_id, created_at, updated_at)
             VALUES ('n-vw', 'n-vw', 0, 'leaf', 't', 'g', 'running', ?, 'job-vw', ?, ?)",
        )
        .bind(origin.to_string())
        .bind(at)
        .bind(at)
        .execute(&state.pool)
        .await
        .unwrap();
        let manifest = crate::tree_job::model::Manifest::new(
            "job-vw",
            "feat/vw",
            "Ship it",
            "C:/Projects/nucleos",
            &[],
        );
        let job = crate::tree_job::store::TreeJob {
            id: "job-vw".to_owned(),
            root_node_id: "n-vw".to_owned(),
            project_id: Some("proj".to_owned()),
            feature_branch: Some("feat/vw".to_owned()),
            goal: "Ship it".to_owned(),
            state: job_state.to_owned(),
            manifest,
            contract: None,
            created_at: at.to_owned(),
            updated_at: at.to_owned(),
        };
        crate::tree_job::store::save(&state.pool, &job)
            .await
            .unwrap();
    }

    async fn count(state: &AppState, sql: &'static str) -> i64 {
        sqlx::query_scalar(sql)
            .fetch_one(&state.pool)
            .await
            .unwrap()
    }

    #[test]
    fn the_final_message_is_the_last_result_text() {
        assert_eq!(
            final_message(RESULT_STREAM),
            "Left the migration renumber undone."
        );
        assert_eq!(final_message(""), "(it left no final message)");
        assert_eq!(
            describe_refusal("Bash", r#"{"command":"git commit -am x"}"#),
            "Bash: git commit -am x"
        );
    }

    #[tokio::test]
    async fn a_refused_continuation_asks_the_live_tree_node() {
        let (state, _runner) =
            test_state_with_runner(Some(Duration::from_secs(5)), Duration::from_secs(600)).await;
        let (origin, _repo) = seed_run(&state, "completed", 1, "sess-1", 0).await;
        let ticket = seed_ticket(&state, origin, false).await;
        let child = seed_child(&state, origin, ticket).await;
        seed_tree_node_for(&state, origin, "open").await;
        refuse_call(&state, child, "git commit -am renumber").await;

        surface_undone(&state, child, RESULT_STREAM).await;

        let asked: Vec<(String, String)> =
            sqlx::query_as("SELECT node_id, question FROM decisions WHERE tree_id = 'job-vw'")
                .fetch_all(&state.pool)
                .await
                .unwrap();
        assert_eq!(asked.len(), 1, "got {asked:?}");
        assert_eq!(asked[0].0, "n-vw");
        assert!(
            asked[0].1.contains("git commit -am renumber"),
            "{}",
            asked[0].1
        );
        assert!(
            asked[0].1.contains("Left the migration renumber undone."),
            "{}",
            asked[0].1
        );
        assert_eq!(count(&state, "SELECT COUNT(*) FROM task_claims").await, 0);
        // The same end again asks nothing more.
        surface_undone(&state, child, RESULT_STREAM).await;
        assert_eq!(count(&state, "SELECT COUNT(*) FROM decisions").await, 1);
    }

    #[tokio::test]
    async fn a_finished_tree_gets_a_ticket_once_per_run() {
        let (state, _runner) =
            test_state_with_runner(Some(Duration::from_secs(5)), Duration::from_secs(600)).await;
        let (origin, _repo) = seed_run(&state, "completed", 1, "sess-1", 0).await;
        let ticket = seed_ticket(&state, origin, false).await;
        let child = seed_child(&state, origin, ticket).await;
        seed_tree_node_for(&state, origin, crate::tree_job::model::JOB_TERMINAL_STATE).await;
        refuse_call(&state, child, "git commit -am renumber").await;

        surface_undone(&state, child, RESULT_STREAM).await;
        surface_undone(&state, child, RESULT_STREAM).await;

        let key = format!("topic:verify-undone-run-{origin}");
        let tickets: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM task_claims WHERE task_key = ?")
                .bind(&key)
                .fetch_one(&state.pool)
                .await
                .unwrap();
        assert_eq!(tickets, 1, "one ticket for {key}");
        assert_eq!(count(&state, "SELECT COUNT(*) FROM decisions").await, 0);
    }

    #[tokio::test]
    async fn a_continuation_without_a_refusal_opens_nothing() {
        let (state, _runner) =
            test_state_with_runner(Some(Duration::from_secs(5)), Duration::from_secs(600)).await;
        let (origin, _repo) = seed_run(&state, "completed", 1, "sess-1", 0).await;
        let ticket = seed_ticket(&state, origin, false).await;
        let child = seed_child(&state, origin, ticket).await;
        seed_tree_node_for(&state, origin, "open").await;

        surface_undone(&state, child, RESULT_STREAM).await;
        // A run that is not a wake's continuation is left alone too.
        surface_undone(&state, origin, RESULT_STREAM).await;

        assert_eq!(count(&state, "SELECT COUNT(*) FROM decisions").await, 0);
        assert_eq!(count(&state, "SELECT COUNT(*) FROM task_claims").await, 0);
    }
}
