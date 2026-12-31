//! The end of a run: stop decisions, termination, cancel, orphan reconciliation at startup and
//! transcript retention.

use super::*;

/// `?leading=` on `GET /runs/{id}/stop`: how many decisions accompany the last one.
#[derive(serde::Deserialize)]
pub struct StopQuery {
    pub leading: Option<i64>,
}

pub(super) const STOP_LEADING_DEFAULT: i64 = 10;
pub(super) const STOP_LEADING_MAX: i64 = 100;

/// The `runs` columns `GET /runs/{id}/stop` needs, read in one query the way `get_run` reads its
/// own wider set. Not `RunStatusResponse`: that struct answers a different route's shape, and
/// borrowing it here would make an unrelated route's column list load-bearing for this one's.
#[derive(sqlx::FromRow)]
pub(super) struct RunStopRow {
    pub(super) status: String,
    pub(super) mode: String,
    pub(super) exit_code: Option<i64>,
    /// Not selected: filled from the run-output reader after the fetch.
    #[sqlx(default)]
    pub(super) stderr: Option<String>,
    pub(super) successor_run_id: Option<i64>,
    pub(super) created_at: String,
    pub(super) completed_at: Option<String>,
}

#[derive(sqlx::FromRow)]
pub(super) struct StopDecisionRow {
    pub(super) tool_name: String,
    pub(super) action_class: String,
    pub(super) decision: String,
    pub(super) reason: Option<String>,
    pub(super) classifier_version: i64,
    pub(super) policy_digest: Option<String>,
    pub(super) tool_input: Option<String>,
    pub(super) created_at: String,
}

impl StopDecisionRow {
    pub(super) fn into_view(self) -> crate::execution::run_stop::GateDecisionView {
        crate::execution::run_stop::gate_decision_view(
            self.tool_name,
            self.action_class,
            self.decision,
            self.reason,
            self.classifier_version,
            self.policy_digest,
            self.tool_input,
            self.created_at,
        )
    }
}

/// Seconds between `created_at` and `completed_at` — or, for a run still running, between
/// `created_at` and now. Includes any time the run spent queued, so it is an upper bound on how long
/// it ran. `None` only if `created_at` fails to parse.
pub(super) fn elapsed_seconds_since_created(
    created_at: &str,
    completed_at: Option<&str>,
) -> Option<i64> {
    let parse = |value: &str| {
        chrono::DateTime::parse_from_rfc3339(value).map(|when| when.with_timezone(&chrono::Utc))
    };
    let created = parse(created_at).ok()?;
    let end = match completed_at {
        Some(value) => parse(value).ok()?,
        None => chrono::Utc::now(),
    };
    Some((end - created).num_seconds())
}

/// `GET /runs/{id}/stop`: why a run stopped, in one call. `404` if the run does not exist; `200`
/// (never `204`) for every run that does, including one still `running`. Deriving `kind` here first — rather than inside `build_response` — is what lets this skip the
/// `shadow_decisions` query entirely for the other six kinds.
pub async fn get_run_stop(
    State(state): State<AppState>,
    Path(id): Path<i64>,
    Query(query): Query<StopQuery>,
) -> Result<Json<crate::execution::run_stop::RunStopResponse>, StatusCode> {
    let mut row = sqlx::query_as::<_, RunStopRow>(
        "SELECT status, mode, exit_code, successor_run_id, created_at, completed_at
         FROM runs WHERE id = ?",
    )
    .bind(id)
    .fetch_optional(&state.pool)
    .await
    .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?
    .ok_or(StatusCode::NOT_FOUND)?;
    row.stderr = super::run_output::stderr(&state.pool, id)
        .await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;

    let kind = crate::execution::run_stop::derive_kind(&row.status)
        .ok_or(StatusCode::INTERNAL_SERVER_ERROR)?;

    let decisions = if crate::execution::run_stop::kind_shows_leading_up(kind) {
        let leading = query
            .leading
            .unwrap_or(STOP_LEADING_DEFAULT)
            .clamp(0, STOP_LEADING_MAX);
        // `kind: gate` fetches one extra row: the newest fills `gate`, and the `leading` after it
        // fill `leading_up`; `kind: timeout` has no `gate`, so it fetches exactly `leading` rows.
        let limit = if crate::execution::run_stop::kind_shows_gate(kind) {
            leading + 1
        } else {
            leading
        };
        sqlx::query_as::<_, StopDecisionRow>(
            "SELECT tool_name, action_class, decision, reason, classifier_version, policy_digest,
                    tool_input, created_at
             FROM shadow_decisions WHERE run_id = ?
             ORDER BY id DESC LIMIT ?",
        )
        .bind(id)
        .bind(limit)
        .fetch_all(&state.pool)
        .await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?
        .into_iter()
        .map(StopDecisionRow::into_view)
        .collect()
    } else {
        Vec::new()
    };

    let elapsed_seconds =
        elapsed_seconds_since_created(&row.created_at, row.completed_at.as_deref())
            .ok_or(StatusCode::INTERNAL_SERVER_ERROR)?;

    // Time spent queued for heavy-command admission is not charged to the wall clock, so the
    // verdict's ceiling grows by it.
    let admission_wait_seconds = crate::execution::admission::installed()
        .map_or(0, |book| book.queued_time(id).as_secs() as i64);

    Ok(Json(
        crate::execution::run_stop::build_response(
            id,
            row.status,
            kind,
            &row.mode,
            elapsed_seconds,
            row.exit_code,
            row.stderr,
            row.successor_run_id,
            decisions,
        )
        .with_admission_wait(admission_wait_seconds),
    ))
}

/// PURE: whether a run status means the run is over for good. `finalize_termination` is called with
/// three distinct statuses by five callers, and one of them — `hooks.rs`'s `pause_for_approval` —
/// passes `awaiting_approval` for a run that is *pausing so a human can approve something*.
/// That run resumes: treating it as ended would cancel the merge it asked for.
pub(super) fn ends_the_run(status: &str) -> bool {
    ENDED_RUN_STATUSES.contains(&status)
}

/// The run statuses that mean the run is over for good — it will not resume, and anything it asked
/// for and never started should go with it. `awaiting_approval` is deliberately absent: a run
/// pausing for a human resumes, and its merge must survive the pause. `vcs.rs` builds a SQL `IN`
/// clause from this list, so there is no second copy.
pub const ENDED_RUN_STATUSES: &[&str] = &["cancelled", "failed", "interrupted", "timed_out"];

/// Every status a run can come to rest in: "is this run still using its worktree?" is no for all of
/// them, so `worktree::gc_candidates` must collect each one (a missing ending leaks a directory;
/// `every_ending_a_run_can_have_is_an_ending_the_gc_collects` holds the lists together).
pub const TERMINAL_RUN_STATUSES: &[&str] = &[
    "completed",
    "failed",
    "cancelled",
    "interrupted",
    "timed_out",
    "superseded",
];

/// Writes what a run's stream showed before a terminator cut it off: the transcript itself, and the
/// turns and prompt tokens `runner::usage_without_a_result` rebuilds from it. `stdout IS NULL` keeps
/// it from replacing anything a body already recorded, and the events follow only a write that
/// landed. Best-effort: the run is terminated either way.
pub(super) async fn record_the_cut_stream(pool: &sqlx::SqlitePool, id: i64, seen: &str) {
    if seen.is_empty() {
        return;
    }
    let usage = crate::execution::runner::usage_without_a_result(seen);
    let answer = cut_chat_answer(seen);
    // A chat turn's `stdout` is its answer (the chat reads it as such), so it gets the extracted
    // assistant text, or NULL when there is none; every other run keeps the raw stream.
    // Guarded by `stdout IS NULL`, so a repeat after a landed write matches nothing.
    let peak = peak_of(seen);
    let tools = tools_of(seen);
    let written = crate::storage::retry_write(|| {
        sqlx::query(
            "UPDATE runs SET stdout = CASE WHEN chat_id IS NOT NULL THEN ? ELSE ? END, num_turns = ?, input_tokens = ?, cache_read_tokens = ?, \
             cache_creation_tokens = ?, context_peak = ?, tools_used = ? WHERE id = ? AND stdout IS NULL",
        )
        .bind(answer.clone())
        .bind(seen)
        .bind(usage.num_turns)
        .bind(usage.input_tokens)
        .bind(usage.cache_read_tokens)
        .bind(usage.cache_creation_tokens)
        .bind(peak)
        .bind(tools.clone())
        .bind(id)
        .execute(pool)
    })
    .await;
    match written {
        Ok(done) if done.rows_affected() == 1 => append_run_events(pool, id, seen).await,
        Ok(_) => {}
        Err(error) => tracing::warn!(
            run_id = id,
            %error,
            "could not record the stream of a run cut off before its result"
        ),
    }
}

/// The answer a cut chat turn leaves in `runs.stdout`: the assistant text its stream showed, NULL
/// when blank (a stream of only `hook_started` / `system` lines). Never the raw stream-json.
fn cut_chat_answer(seen: &str) -> Option<String> {
    let text = crate::execution::runner::live_from_stream(seen).text;
    (!text.trim().is_empty()).then_some(text)
}

/// The compare-and-set that ends a running row: it changes the row only while it is still
/// `running`.
async fn write_terminal_status(
    pool: &sqlx::SqlitePool,
    id: i64,
    status: &str,
    now: &str,
) -> sqlx::Result<sqlx::sqlite::SqliteQueryResult> {
    // A compare-and-set: a busy attempt did not apply it, and a repeat after a landed one would
    // match no row, so retrying on a busy database is safe.
    crate::storage::retry_write(|| async move {
        // A transaction, so the transition row commits with the CAS or not at all.
        let mut tx = crate::storage::begin_write(pool).await?;
        let done = sqlx::query(
            "UPDATE runs SET status = ?, completed_at = ? WHERE id = ? AND status = 'running'",
        )
        .bind(status)
        .bind(now)
        .bind(id)
        .execute(&mut *tx)
        .await?;
        if done.rows_affected() == 1 {
            let cause = match status {
                "awaiting_approval" => "pending_approval",
                _ => "terminated",
            };
            crate::transition::record(
                &mut *tx,
                "run",
                id,
                Some("running"),
                status,
                cause,
                Some(id),
            )
            .await?;
        }
        tx.commit().await?;
        Ok(done)
    })
    .await
}

/// Terminates an in-flight run: aborts its task (which, via `kill_on_drop`, kills the CLI process)
/// and records `status`. Removing the entry from the handle map is the atomic arbiter when several
/// termination reasons race: whoever removes it first sets the final status, a later one no-ops.
/// Returns true iff this call terminated the task — not that the run ended up in `status`, since
/// the status write is compare-and-set against the run's own body.
pub async fn finalize_termination(state: &AppState, id: i64, status: &str) -> bool {
    let handle = state
        .run_handles
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .remove(&id);
    match handle {
        Some(h) => {
            // Taken BEFORE the abort: dropping the task's `Registration` removes this stream.
            let stream = state
                .run_tails
                .lock()
                .ok()
                .and_then(|tails| tails.get(&id).cloned());
            h.abort();
            let now = chrono::Utc::now().to_rfc3339();
            // First writer wins: no rows means the run finalised itself while this call was on its
            // way, which is an outcome, not a failure — nothing to retry and nothing to report. A
            // busy ERROR is retried, since no second cancel can reach the gone handle.
            // The retry on a busy database lives in `write_terminal_status`.
            let result = write_terminal_status(&state.pool, id, status, &now).await;
            warn_on_terminal_write_err(&result, id, status);
            // Only for the terminator that won: no rows means the body wrote its own real result.
            let won = matches!(&result, Ok(done) if done.rows_affected() == 1);
            // After the CAS and only for the winner: a woken reader finds the new status.
            if won {
                super::run_events::wake(id);
                nucleos_base::wake::bump(nucleos_base::wake::Topic::Runs);
                crate::tree_job::advance_queue::run_ended(&state.pool, id);
            }
            if won && let Some(stream) = stream {
                let seen = stream
                    .lock()
                    .map(|shared| shared.clone())
                    .unwrap_or_default();
                record_the_cut_stream(&state.pool, id, &seen).await;
            }
            // A routed run something stopped — the user's cancel, or the daemon's hook ending a run
            // that kept probing denied actions (`failed`) — tells the router `error`
            // (`route_advice::report_stopped` argues why not `fail`). Only after the write won, so
            // exactly one of this and the aborted body's own run-end report speaks.
            if won
                && ends_the_run(status)
                && let Some(router) = state.runner.router()
            {
                crate::models::route_advice::report_stopped(&state.pool, router, id).await;
            }
            // Only when this call won (a completed run's queued merge is its deliverable, which a
            // late cancel must not take away), after the status write, and best-effort, because the run IS terminated either way and a queue row that outlives
            // its run is a stale request a human can cancel, not a broken run.
            if won
                && ends_the_run(status)
                && let Err(error) = crate::execution::vcs::cancel_for_run(&state.pool, id).await
            {
                tracing::warn!(run_id = id, %error, "could not cancel the run's queued vcs requests");
            }
            // Task claims go back under the same condition, for the same reason: a pause resumes
            // and keeps what it claimed.
            if won && ends_the_run(status) {
                release_claims_of_run(&state.pool, id).await;
            }
            // Every terminator here stops the run before its `result`, the only line that carries a
            // cost, so every one of them leaves a run that spent money and reported none — the
            // pause included (a resume reports only its own invocation, not the earlier half).
            if won || ends_the_run(status) {
                record_time_approx_cost(&state.pool, id).await;
            }
            true
        }
        None => false,
    }
}

/// Hands back the task claims a run held when it ends. Best effort: the run is over either way, and
/// a crash that skips it is repaired by `reconcile_at_startup`.
pub(crate) async fn release_claims_of_run(pool: &sqlx::SqlitePool, run_id: i64) {
    if let Err(error) = crate::task_claims::store::release_for_owner(
        pool,
        crate::task_claims::HolderKind::Run,
        &run_id.to_string(),
        chrono::Utc::now(),
    )
    .await
    {
        tracing::warn!(run_id, %error, "could not hand back the run's task claims");
    }
}

/// The supervisor's call, once the run's body has returned or panicked: hands the claims back only
/// if the row says the run is over.
pub(super) async fn release_claims_if_over(pool: &sqlx::SqlitePool, run_id: i64) {
    let status = match sqlx::query_scalar::<_, String>("SELECT status FROM runs WHERE id = ?")
        .bind(run_id)
        .fetch_optional(pool)
        .await
    {
        Ok(status) => status,
        Err(error) => {
            tracing::warn!(run_id, %error, "could not read the run's status to hand its task claims back");
            return;
        }
    };
    if status.is_some_and(|status| TERMINAL_RUN_STATUSES.contains(&status.as_str())) {
        release_claims_of_run(pool, run_id).await;
    }
}

pub async fn cancel_run(State(state): State<AppState>, Path(id): Path<i64>) -> StatusCode {
    // Uncancellable: `finalize_termination` removes the handle and kills the process before it
    // writes the status, so a request dropped on that write leaves a `running` row nothing can
    // reach — the handle is gone, so a second `/cancel` answers 404 and the GC never collects it.
    match crate::door::uncancellable(async move {
        // A queued run has no process and no handle: leaving the queue is all there is to stop.
        let dequeued = sqlx::query(
            "UPDATE runs SET status = 'cancelled', completed_at = ?
              WHERE id = ? AND status = 'queued'",
        )
        .bind(chrono::Utc::now().to_rfc3339())
        .bind(id)
        .execute(&state.pool)
        .await;
        crate::transition::record_query(&state.pool, &dequeued, id, "queued", "cancelled").await;
        let dequeued = dequeued.map_err(|error| {
            tracing::warn!(%error, run_id = id, "could not cancel a queued run");
            StatusCode::INTERNAL_SERVER_ERROR
        })?;
        if dequeued.rows_affected() > 0 {
            return Ok(true);
        }
        Ok::<bool, StatusCode>(finalize_termination(&state, id, "cancelled").await)
    })
    .await
    .and_then(|answer| answer)
    {
        Ok(true) => StatusCode::OK,
        Ok(false) => StatusCode::NOT_FOUND,
        Err(status) => status,
    }
}

/// A run recovered from orphaned state: (id, project_id, chat_id, mode)
pub(super) type ReconcileRow = (
    i64,
    Option<String>,
    Option<String>,
    Option<String>,
    Option<String>,
    Option<i64>,
    i64,
);

/// Marks every run still `"running"` as `"interrupted"`; called once at startup to recover from a
/// crash that left in-flight rows stuck. Returns how many rows it changed.
pub async fn reconcile_orphaned_runs(pool: &sqlx::SqlitePool) -> Result<u64, sqlx::Error> {
    // First, so the UPDATE below never sees them: an approved resume that never launched goes back
    // to awaiting approval. Best effort: a failure must not stop the daemon from starting.
    match super::resume::return_unspawned_resumes(pool).await {
        Ok(0) => {}
        Ok(returned) => tracing::warn!(
            returned,
            "handed back approval(s) whose resume never launched before the restart"
        ),
        Err(error) => {
            tracing::warn!(%error, "could not hand back approvals whose resume never launched")
        }
    }
    let now = chrono::Utc::now().to_rfc3339();
    let mut tx = crate::storage::begin_write(pool).await?;
    let reconciled: Vec<ReconcileRow> = sqlx::query_as(
        "UPDATE runs SET status = 'interrupted', completed_at = ? WHERE status = 'running'
         RETURNING id, project_id, chat_id, mode, origin, from_relay_id, read_untrusted",
    )
    .bind(&now)
    .fetch_all(&mut *tx)
    .await?;
    for row in &reconciled {
        crate::transition::record(
            &mut *tx,
            "run",
            row.0,
            Some("running"),
            "interrupted",
            "startup_recovery",
            Some(row.0),
        )
        .await?;
    }
    tx.commit().await?;
    for (id, project_id, chat_id, mode, origin, from_relay_id, read_untrusted) in &reconciled {
        let _ = crate::feed::append(
            pool,
            project_id.as_deref(),
            "run_interrupted",
            "run interrupted during startup recovery",
            Some(*id),
            Some(&crate::feed::run_subject(pool, *id).await),
        )
        .await;
        // A chat turn the restart cut says so in its conversation, and below the resume limit is
        // queued to continue (drained at start-up, after this runs). A failed post never fails the
        // reconcile: the run is already `interrupted`.
        if let (Some(chat_id), Some("assistant")) = (chat_id.as_deref(), mode.as_deref()) {
            let body = match crate::chats::auto_resume::resume_or_notice(
                pool,
                chat_id,
                crate::chats::auto_resume::CutTurn {
                    origin: origin.as_deref(),
                    from_relay_id: *from_relay_id,
                    read_untrusted: *read_untrusted != 0,
                },
            )
            .await
            {
                Ok(body) => body,
                Err(error) => {
                    tracing::warn!(run_id = *id, %error, "could not queue the resume of an interrupted turn");
                    crate::chats::notices::RESTART_NOTICE
                }
            };
            if let Err(error) = crate::chats::notices::post_system(
                pool,
                chat_id,
                crate::chats::notices::KIND_RESTART,
                *id,
                body,
            )
            .await
            {
                tracing::warn!(
                    run_id = *id,
                    %error,
                    "could not tell a conversation its turn was cut by the restart"
                );
            }
        }
    }
    Ok(reconciled.len() as u64)
}

/// Marks every `"awaiting_approval"` run whose action-approval proposal is gone or already decided
/// as `"interrupted"` — the pause's counterpart to `reconcile_orphaned_runs`, run once at startup.
/// Returns how many rows it changed. Such a run is unreachable: `/approve` and `/reject` start from
/// the pending proposal row, so with none nothing can move it, yet it holds a concurrency slot (the
/// sweep spares `awaiting_approval`) and the worktree GC only collects terminal runs. A run with a
/// *pending* proposal is left alone. Worktrees are left to the GC, which collects `interrupted`.
pub async fn reconcile_stranded_approvals(pool: &sqlx::SqlitePool) -> Result<u64, sqlx::Error> {
    let now = chrono::Utc::now().to_rfc3339();
    // Single statement: the status guard and the proposal check must observe one snapshot, or an
    // approval landing mid-pass would be overwritten by a decision taken before it existed.
    let mut tx = crate::storage::begin_write(pool).await?;
    let reconciled: Vec<(i64, Option<String>)> = sqlx::query_as(
        "UPDATE runs SET status = 'interrupted', completed_at = ?
         WHERE status = 'awaiting_approval'
           AND NOT EXISTS (
               SELECT 1 FROM proposals
               WHERE proposals.run_id = runs.id
                 AND proposals.kind = 'action-approval'
                 AND proposals.status = 'pending')
         RETURNING id, project_id",
    )
    .bind(&now)
    .fetch_all(&mut *tx)
    .await?;
    for (id, _) in &reconciled {
        crate::transition::record(
            &mut *tx,
            "run",
            id,
            Some("awaiting_approval"),
            "interrupted",
            "startup_recovery",
            Some(*id),
        )
        .await?;
    }
    tx.commit().await?;
    for (id, project_id) in &reconciled {
        let _ = crate::feed::append(
            pool,
            project_id.as_deref(),
            "run_interrupted",
            "run interrupted during startup recovery: its approval request no longer exists",
            Some(*id),
            Some(&crate::feed::run_subject(pool, *id).await),
        )
        .await;
    }
    Ok(reconciled.len() as u64)
}

/// How long a finished run keeps the bulk it produced. A run's transcript is stored twice — the
/// whole stream as `runs.stdout`, and again line by line in `run_events`, which migration 0035 then
/// indexes for search. Only the transcript is dropped on this window; the row (what ran, when,
/// whether it passed, what it cost) is kept so feed entries, job items and proposals never dangle.
/// `runs.stdout` is not cleared earlier because many readers (chat history, job landing, council)
/// read it after the run ends.
pub const DEFAULT_TRANSCRIPT_RETENTION_DAYS: i64 = 14;

/// The window, overridable for an operator who wants a different one.
pub(super) fn transcript_retention_days() -> i64 {
    std::env::var("NUCLEOS_TRANSCRIPT_RETENTION_DAYS")
        .ok()
        .and_then(|value| value.parse::<i64>().ok())
        .unwrap_or(DEFAULT_TRANSCRIPT_RETENTION_DAYS)
}

/// How many `run_events` rows one DELETE of the transcript prune removes.
pub(super) const PRUNE_BATCH: u64 = 500;

/// How many runs one write of the prune empties or marks. Fewer than [`PRUNE_BATCH`]: a run's
/// transcript columns can hold megabytes, and freeing them happens under the write lock.
const PRUNE_RUN_CHUNK: u64 = 50;

/// What one retention pass removed.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct PrunedTranscripts {
    /// Runs whose transcript columns were emptied.
    pub runs: u64,
    /// Rows removed from `run_events` — and, through migration 0035's delete trigger, the terms
    /// they had put in the search index.
    pub events: u64,
}

/// Empties the transcript of every finished run past the window, leaving the row and its metadata.
/// Only terminal runs ([`TERMINAL_RUN_STATUSES`]): a run still `running` or paused will write more.
/// Every status is bound, never interpolated.
pub async fn prune_transcripts(
    pool: &sqlx::SqlitePool,
    retain_days: i64,
    now: chrono::DateTime<chrono::Utc>,
) -> sqlx::Result<PrunedTranscripts> {
    prune_transcripts_in_batches(pool, retain_days, now, PRUNE_BATCH)
        .await
        .map(|(pruned, _)| pruned)
}

/// [`prune_transcripts`] with the batch size explicit; also answers how many write statements
/// removed or emptied something (events and runs together), which is what lets a test prove the
/// work was split.
pub(super) async fn prune_transcripts_in_batches(
    pool: &sqlx::SqlitePool,
    retain_days: i64,
    now: chrono::DateTime<chrono::Utc>,
    batch: u64,
) -> sqlx::Result<(PrunedTranscripts, u64)> {
    prune_scope_in_batches(pool, retain_days, now, batch, &[]).await
}

/// The default window of the shorter pass over the modes that produce the bulk (see
/// [`BULK_MODES`]). Measured on a 5.8 GiB live database: `runs.stdout` of
/// worktree and shadow runs was 1.48 of the 1.50 GB of stdout, and `run_events` payload 1.6 GB,
/// against 2 KB for assistant runs and 2 MB for `real` ones. A later measure, at a window of a
/// week: worktree runs added about 900 MB of stdout per week (2661 runs, 906 MB inside the window;
/// shadow 15 MB), so two days holds a steady state of about 260 MB.
///
/// What a run's gate and landing need, they read within minutes. The reader that can come days
/// later is a tree node waiting out a quota reset on its dead run, which
/// [`prune_bulk_transcripts`] leaves to the general window. The others only lose history past
/// this window: distillation of a job that lands late, and the counting of repeated gate
/// failures.
pub const DEFAULT_BULK_TRANSCRIPT_RETENTION_DAYS: i64 = 2;

/// The run modes whose transcript is bulk nobody rebuilds a conversation from. Assistant turns
/// (their `stdout` is the chat's reply) and `real`/unset modes keep the general window.
pub(super) const BULK_MODES: &[&str] = &["worktree", "shadow"];

/// The shorter window, overridable like [`transcript_retention_days`]. Never longer than the
/// general window: an operator who shortens that one shortens this one too.
pub(super) fn bulk_transcript_retention_days() -> i64 {
    let bulk = std::env::var("NUCLEOS_BULK_TRANSCRIPT_RETENTION_DAYS")
        .ok()
        .and_then(|value| value.parse::<i64>().ok())
        .unwrap_or(DEFAULT_BULK_TRANSCRIPT_RETENTION_DAYS);
    let general = transcript_retention_days();
    if bulk > 0 && general > 0 {
        bulk.min(general)
    } else {
        // A non-positive value disables its pass; the general one is never overridden by it.
        bulk
    }
}

/// [`prune_transcripts`] for the [`BULK_MODES`] only, on its own window. Same rules otherwise:
/// terminal runs only, batched, the row and its metadata kept.
///
/// One exemption: a `failed` run that is still the current run of a `running` work node. The tree
/// tick reads its `stdout` to tell an account or weekly limit from a death, and a weekly reset can
/// be days away. The general pass still ends it.
pub async fn prune_bulk_transcripts(
    pool: &sqlx::SqlitePool,
    retain_days: i64,
    now: chrono::DateTime<chrono::Utc>,
) -> sqlx::Result<PrunedTranscripts> {
    prune_scope_in_batches(pool, retain_days, now, PRUNE_BATCH, BULK_MODES)
        .await
        .map(|(pruned, _)| pruned)
}

/// The shared body. `modes` empty means every mode; otherwise only runs of those modes.
///
/// The candidates are read outside any write and every write names its rows by primary key, on the
/// single writer, a chunk at a time. A pruned run is stamped `transcript_pruned_at` and leaves the
/// index the candidates come from, so a pass with nothing to do takes no write lock; the triggers
/// of the `runs_transcript_pruned` migration clear the stamp if the run gains transcript again.
pub(super) async fn prune_scope_in_batches(
    pool: &sqlx::SqlitePool,
    retain_days: i64,
    now: chrono::DateTime<chrono::Utc>,
    batch: u64,
    modes: &[&str],
) -> sqlx::Result<(PrunedTranscripts, u64)> {
    if retain_days <= 0 || batch == 0 {
        // Zero would empty every transcript on the machine at the next sweep, which is not a
        // retention policy but a typo with a plausible-looking value.
        return Ok((PrunedTranscripts::default(), 0));
    }
    let mut statements = 0u64;

    // Computed here rather than with SQLite's `datetime('now', '-N days')`, and the difference is
    // not stylistic: `completed_at` is RFC 3339 text and `datetime()` returns a space-separated
    // form, so compared as TEXT a row hours too old within the cutoff's day would survive (see
    // `web::prune`).
    let cutoff = (now - chrono::Duration::days(retain_days)).to_rfc3339();
    let placeholders = vec!["?"; TERMINAL_RUN_STATUSES.len()].join(", ");
    // `COALESCE(completed_at, created_at)` because a terminal row with no completion stamp is a row
    // some older path left half-written; ageing it from when it was created is what keeps it from
    // being immortal. Written as `OR (... IS NULL AND ...)` rather than a COALESCE, and split into
    // two arms in the candidate read, so `runs_transcript_unpruned` serves each as a range.
    // A mode filter, when asked for, goes last so its binds follow the two cutoffs.
    let mode_filter = |alias: &str| {
        if modes.is_empty() {
            String::new()
        } else {
            // The subquery is uncorrelated on purpose: an empty alias would otherwise bind a bare
            // `id` to `work_nodes.id`. See `prune_bulk_transcripts` for why these runs are kept.
            format!(
                " AND NOT ({alias}status = 'failed' AND {alias}id IN \
                 (SELECT CAST(run_id AS INTEGER) FROM work_nodes \
                   WHERE status = 'running' AND run_id IS NOT NULL)) \
                 AND {alias}mode IN ({})",
                vec!["?"; modes.len()].join(", ")
            )
        }
    };
    let past_the_window = |alias: &str| {
        format!(
            "{alias}status IN ({placeholders}) AND ({alias}completed_at < ? \
             OR ({alias}completed_at IS NULL AND {alias}created_at < ?)){}",
            mode_filter(alias)
        )
    };

    // `AssertSqlSafe` because sqlx otherwise takes only `&'static str`; only rows of `?` are
    // interpolated.
    let arm = |range: &str| {
        format!(
            "SELECT id FROM runs INDEXED BY runs_transcript_unpruned
              WHERE transcript_pruned_at IS NULL AND {range} AND status IN ({placeholders}){}",
            mode_filter("")
        )
    };
    let candidate_sql = format!(
        "{} UNION ALL {}",
        arm("completed_at < ?"),
        arm("completed_at IS NULL AND created_at < ?")
    );
    let mut read = sqlx::query_scalar::<_, i64>(sqlx::AssertSqlSafe(candidate_sql));
    for _arm in 0..2 {
        read = read.bind(&cutoff);
        for status in TERMINAL_RUN_STATUSES {
            read = read.bind(status);
        }
        for mode in modes {
            read = read.bind(*mode);
        }
    }
    let candidates = read.fetch_all(pool).await?;

    let writer = crate::storage::write_db(pool);
    let stamp = now.to_rfc3339();
    let (mut events, mut runs) = (0, 0);
    // Events go first, so a crash in the gap leaves work to redo rather than a run claiming events
    // it does not have. Each write checks the window again: the run may have moved since the read.
    for chunk in candidates.chunks(batch.min(PRUNE_RUN_CHUNK) as usize) {
        let ids = vec!["?"; chunk.len()].join(", ");
        let event_sql = format!("SELECT id FROM run_events WHERE run_id IN ({ids}) LIMIT {batch}");
        loop {
            let mut read = sqlx::query_scalar::<_, i64>(sqlx::AssertSqlSafe(event_sql.clone()));
            for id in chunk {
                read = read.bind(id);
            }
            let found = read.fetch_all(pool).await?;
            if found.is_empty() {
                break;
            }
            let delete_sql = format!(
                "DELETE FROM run_events
                  WHERE id IN ({}) AND EXISTS (SELECT 1 FROM runs r
                        WHERE r.id = run_events.run_id AND {})",
                vec!["?"; found.len()].join(", "),
                past_the_window("r.")
            );
            let removed = crate::storage::retry_write(|| {
                prune_write(writer.pool(), &delete_sql, None, &found, &cutoff, modes)
            })
            .await?;
            events += removed;
            statements += u64::from(removed > 0);
            tokio::task::yield_now().await;
            // Nothing removed means the runs left the window; reading again would not end.
            if removed == 0 || (found.len() as u64) < batch {
                break;
            }
        }

        // The `IS NOT NULL` guard is what makes the count mean something: a run with nothing to
        // empty is not reported as pruned. Assistant turns are exempt from this half: their
        // `stdout` is the reply the chat history is rebuilt from.
        let clear_sql = format!(
            "UPDATE runs SET stdout = NULL, stderr = NULL, stdout_ref = NULL, stderr_ref = NULL, gate_output = NULL
              WHERE id IN ({ids}) AND {}
                AND (mode IS NULL OR mode <> 'assistant')
                AND (stdout IS NOT NULL OR stderr IS NOT NULL OR gate_output IS NOT NULL
                     OR stdout_ref IS NOT NULL OR stderr_ref IS NOT NULL)",
            past_the_window("")
        );
        let cleared = crate::storage::retry_write(|| {
            prune_write(writer.pool(), &clear_sql, None, chunk, &cutoff, modes)
        })
        .await?;
        runs += cleared;
        statements += u64::from(cleared > 0);

        // Only a run with nothing left is marked: what arrived since the statements above waits for
        // the next pass.
        let mark_sql = format!(
            "UPDATE runs SET transcript_pruned_at = ?
              WHERE id IN ({ids}) AND {}
                AND NOT EXISTS (SELECT 1 FROM run_events e WHERE e.run_id = runs.id)
                AND (mode IS 'assistant'
                     OR (stdout IS NULL AND stderr IS NULL AND gate_output IS NULL
                         AND stdout_ref IS NULL AND stderr_ref IS NULL))",
            past_the_window("")
        );
        crate::storage::retry_write(|| {
            prune_write(
                writer.pool(),
                &mark_sql,
                Some(&stamp),
                chunk,
                &cutoff,
                modes,
            )
        })
        .await?;
        tokio::task::yield_now().await;
    }

    Ok((PrunedTranscripts { runs, events }, statements))
}

/// One write of the prune. Binds, in order: `stamp` if any, the row ids, then what the window
/// predicate takes (the terminal statuses, the cutoff twice, the modes).
async fn prune_write(
    writer: &sqlx::SqlitePool,
    sql: &str,
    stamp: Option<&str>,
    ids: &[i64],
    cutoff: &str,
    modes: &[&str],
) -> sqlx::Result<u64> {
    let mut query = sqlx::query(sqlx::AssertSqlSafe(sql.to_owned()));
    if let Some(stamp) = stamp {
        query = query.bind(stamp);
    }
    for id in ids {
        query = query.bind(id);
    }
    for status in TERMINAL_RUN_STATUSES {
        query = query.bind(status);
    }
    query = query.bind(cutoff).bind(cutoff);
    for mode in modes {
        query = query.bind(*mode);
    }
    Ok(query.execute(writer).await?.rows_affected())
}

/// How often retention runs while the daemon is up. Hourly rather than tied to a read, for the
/// reason `main.rs` gives the web cache: a transcript nobody opens again must still expire, or "30
/// days" means "30 days after the last time anyone looked".
pub(super) const RETENTION_INTERVAL: std::time::Duration = std::time::Duration::from_secs(3600);

/// How long after the retention loop starts before the first automatic backup is considered. The
/// copy reads the whole database, which on top of startup work slows every statement.
pub(super) const AUTO_BACKUP_STARTUP_GRACE: std::time::Duration =
    std::time::Duration::from_secs(30 * 60);

/// When automatic backups are considered: once the startup grace is over, then every
/// [`RETENTION_INTERVAL`].
pub(super) fn auto_backup_ticker() -> tokio::time::Interval {
    tokio::time::interval_at(
        tokio::time::Instant::now() + AUTO_BACKUP_STARTUP_GRACE,
        RETENTION_INTERVAL,
    )
}

/// `main` calls it once startup's resumes are done; [`auto_backup_gate`] waits for it.
pub use nucleos_base::maintenance::mark_startup_settled;

/// Whether an automatic backup may start now: startup has settled, the shared pool is idle and no
/// other maintenance task runs. The guard is held for the whole copy; `None` skips the tick.
pub(super) fn auto_backup_gate(
    pool: &sqlx::SqlitePool,
    lock: &nucleos_base::maintenance::MaintenanceLock,
    startup_settled: bool,
) -> Option<nucleos_base::maintenance::MaintenanceGuard> {
    if !startup_settled {
        return None;
    }
    lock.try_acquire_when_idle(pool)
}

/// The only caller of [`run_auto_backup_step`] in the daemon, always behind [`auto_backup_gate`].
async fn run_auto_backup_loop(pool: &sqlx::SqlitePool) {
    let mut ticker = auto_backup_ticker();
    let mut failing = false;
    loop {
        ticker.tick().await;
        let Some(_guard) = auto_backup_gate(
            pool,
            nucleos_base::maintenance::global(),
            nucleos_base::maintenance::startup_settled(),
        ) else {
            tracing::debug!("backup: not a quiet moment; skipping this tick");
            continue;
        };
        run_auto_backup_step(pool, chrono::Utc::now(), &mut failing).await;
    }
}

/// The retention loop's weekly database copy: takes one when the newest `auto-` copy is older than
/// [`crate::backup::AUTO_INTERVAL`] (or there is none) and says so in the feed. A failure writes a
/// feed line only when it starts (`failing` carries it between ticks).
pub(super) async fn run_auto_backup_step(
    pool: &sqlx::SqlitePool,
    now: chrono::DateTime<chrono::Utc>,
    failing: &mut bool,
) {
    match crate::backup::take_auto_backup_if_due(pool, crate::backup::AUTO_RETENTION, now).await {
        Ok(None) => {}
        Ok(Some(info)) => {
            *failing = false;
            tracing::info!(name = %info.name, size_bytes = info.size_bytes, "backup: automatic copy taken");
            let summary = format!(
                "automatic backup taken: {} ({} bytes)",
                info.name, info.size_bytes
            );
            if let Err(error) =
                crate::feed::append(pool, None, "backup_taken", &summary, None, None).await
            {
                tracing::warn!(%error, "backup: could not record the automatic copy in the feed");
            }
        }
        Err(error) => {
            tracing::warn!(%error, "backup: automatic copy failed");
            if !*failing {
                *failing = true;
                let summary = format!("automatic backup failed: {error}");
                if let Err(error) =
                    crate::feed::append(pool, None, "backup_failed", &summary, None, None).await
                {
                    tracing::warn!(%error, "backup: could not record the failed automatic copy in the feed");
                }
            }
        }
    }
}

/// The consolidation sweep of [`run_retention_loop`]. The consolidator (`consolidate.rs`) lives in
/// `nucleos-app`, which this crate cannot name, so the loop reaches it through this hook.
#[async_trait::async_trait]
pub trait Consolidation: Send + Sync {
    /// Runs one pass if one is due since `last`, and moves `last` when it does. Best-effort: logs
    /// what the pass did or why it failed, and returns nothing for the loop to act on.
    async fn step_if_due(
        &self,
        pool: &sqlx::SqlitePool,
        now: chrono::DateTime<chrono::Utc>,
        last: &mut Option<std::time::Instant>,
    );
}

/// Retention for everything finished work leaves behind: a run's transcript and events, its entries
/// in the activity feed, councils that are over, queued VCS output tails, briefing traces, and
/// shadow decisions (folded into their daily rollup before they go). Every failure is best-effort
/// and logged. `auto_backup` switches on the weekly database copy, asked for by the primary daemon
/// only, on its own timer so that it waits out startup without holding the sweeps;
/// `consolidation` is the sweep that compiles in `nucleos-app`, `None` skipping it.
pub async fn run_retention_loop(
    state: AppState,
    auto_backup: bool,
    consolidation: Option<std::sync::Arc<dyn Consolidation>>,
) {
    // Joined rather than spawned: aborting this loop stops both.
    let backups = async {
        if auto_backup {
            run_auto_backup_loop(&state.pool).await;
        }
    };
    tokio::join!(backups, run_retention_sweeps(&state, consolidation));
}

/// The hourly sweeps of [`run_retention_loop`], the first one at once.
async fn run_retention_sweeps(
    state: &AppState,
    consolidation: Option<std::sync::Arc<dyn Consolidation>>,
) {
    let mut ticker = tokio::time::interval(RETENTION_INTERVAL);
    let mut last_consolidated: Option<std::time::Instant> = None;
    let mut orphan_cursor: Option<String> = None;
    loop {
        ticker.tick().await;
        let now = chrono::Utc::now();
        match prune_transcripts(&state.pool, transcript_retention_days(), now).await {
            Ok(pruned) if pruned == PrunedTranscripts::default() => {}
            Ok(pruned) => tracing::info!(
                runs = pruned.runs,
                events = pruned.events,
                "runs: transcripts past the retention window"
            ),
            Err(error) => tracing::warn!(%error, "runs: transcript retention sweep failed"),
        }
        // The shorter window of the bulk modes (worktree, shadow); a no-op once the general
        // window above has caught up, and while it is the longer of the two.
        match prune_bulk_transcripts(&state.pool, bulk_transcript_retention_days(), now).await {
            Ok(pruned) if pruned == PrunedTranscripts::default() => {}
            Ok(pruned) => tracing::info!(
                runs = pruned.runs,
                events = pruned.events,
                "runs: worktree and shadow transcripts past the short retention window"
            ),
            Err(error) => tracing::warn!(%error, "runs: bulk transcript retention sweep failed"),
        }
        // Large JSON columns of finished tree jobs, closed work nodes and old verify output.
        match super::retention::prune_hot_rows(&state.pool, now).await {
            Ok(pruned) if pruned == super::retention::PrunedHotRows::default() => {}
            Ok(pruned) => tracing::info!(
                tree_jobs = pruned.tree_jobs,
                work_nodes = pruned.work_nodes,
                verify_outputs = pruned.verify_outputs,
                "runs: hot-table JSON columns past the retention window"
            ),
            Err(error) => tracing::warn!(%error, "runs: hot-row retention sweep failed"),
        }
        // Blob files no row refers to any more (a crash between file and row, or a row the sweep
        // above just cleared). One batch an hour, resuming from where the last one stopped.
        match super::run_output::sweep_batch(&state.pool, orphan_cursor.take()).await {
            Ok(next) => orphan_cursor = next,
            Err(error) => tracing::warn!(%error, "runs: orphan blob sweep failed"),
        }
        if let Some(data) = crate::daemon_client::data_dir() {
            match crate::execution::output_filter::prune_logs(
                &state.pool,
                &data,
                TERMINAL_RUN_STATUSES,
                transcript_retention_days(),
                now,
            )
            .await
            {
                Ok(0) => {}
                Ok(n) => tracing::info!(dirs = n, "runs: output logs past the retention window"),
                Err(error) => tracing::warn!(%error, "runs: output log sweep failed"),
            }
        }
        match crate::feed::prune(&state.pool, crate::feed::retention_days(), now).await {
            Ok(0) => {}
            Ok(pruned) => tracing::info!(pruned, "feed: entries past the retention window"),
            Err(error) => tracing::warn!(%error, "feed: retention sweep failed"),
        }
        // Unconditional, unlike the pillar's other work: a council is deleted whether or not
        // `~/.nucleos/council.yaml` still names a roster.
        match crate::council::prune(&state.pool, crate::council::retention_days(), now).await {
            Ok(0) => {}
            Ok(pruned) => {
                tracing::info!(pruned, "council: deliberations past the retention window")
            }
            Err(error) => tracing::warn!(%error, "council: retention sweep failed"),
        }
        // The fourth window, and the one that empties rather than deletes: a queued operation's row
        // is what `action_grants.queued_request_id` points at, so only what git printed goes.
        match crate::execution::vcs::prune_output_tails(
            &state.pool,
            crate::execution::vcs::output_retention_days(),
            now,
        )
        .await
        {
            Ok(0) => {}
            Ok(pruned) => tracing::info!(pruned, "vcs: outputs past the retention window"),
            Err(error) => tracing::warn!(%error, "vcs: retention sweep failed"),
        }
        crate::retention::sweep(&state.pool, now).await;
        match crate::brief::prune(&state.pool, crate::brief::retention_days(), now).await {
            Ok(0) => {}
            Ok(pruned) => {
                tracing::info!(
                    pruned,
                    "knowledge: briefing traces past the retention window"
                )
            }
            Err(error) => tracing::warn!(%error, "knowledge: trace retention sweep failed"),
        }
        // Folds, then deletes: a shadow decision past the window leaves its counts in the daily
        // rollup the scoreboard, readiness and analytics read, in the same transaction that removes
        // it.
        // Before the fold below: the blob goes at a week, the row at thirty days.
        match crate::governance::shadow::rollup::trim_outcomes(
            &state.pool,
            crate::governance::shadow::rollup::OUTCOME_RETENTION_DAYS,
            now,
        )
        .await
        {
            Ok(0) => {}
            Ok(rows) => tracing::info!(
                rows,
                "shadow: decision outcomes past the short window emptied"
            ),
            Err(error) => tracing::warn!(%error, "shadow: outcome retention sweep failed"),
        }
        match crate::governance::shadow::rollup::prune(
            &state.pool,
            crate::governance::shadow::rollup::RAW_RETENTION_DAYS,
            now,
        )
        .await
        {
            Ok(pruned) if pruned.rows == 0 => {}
            Ok(pruned) => tracing::info!(
                days = pruned.days,
                rows = pruned.rows,
                "shadow: decisions past the retention window folded into the daily rollup"
            ),
            Err(error) => tracing::warn!(%error, "shadow: decision retention sweep failed"),
        }
        match crate::knowledge::close_orphaned_working(&state.pool).await {
            Ok(0) => {}
            Ok(closed) => tracing::info!(closed, "knowledge: orphaned working findings closed"),
            Err(error) => tracing::warn!(%error, "knowledge: orphaned finding sweep failed"),
        }
        if let Some(consolidation) = &consolidation {
            consolidation
                .step_if_due(&state.pool, now, &mut last_consolidated)
                .await;
        }
        // Moves a few batches of old finished runs and trees into the archive file (docs/db-archive.md),
        // backing off whenever the write path is busy. Before the vacuum, which returns their pages.
        match crate::archive::run_pass(&state.pool).await {
            Ok(report) if report.runs + report.trees > 0 => {
                tracing::info!(?report, "archive: moved finished rows")
            }
            Ok(_) => {}
            Err(error) => tracing::warn!(%error, "archive: pass failed"),
        }
        // Hands back a slice of the freelist (G12) when the pool is idle; a no-op until a requested
        // compaction has switched the file to incremental auto-vacuum. Before the checkpoint, so
        // its pages are folded in with the rest.
        match nucleos_base::maintenance::vacuum::incremental_vacuum_step(&state.pool).await {
            Ok(nucleos_base::maintenance::vacuum::VacuumStep::Freed(pages)) => {
                tracing::info!(pages, "storage: incremental vacuum returned free pages")
            }
            Ok(_) => {}
            Err(error) => tracing::warn!(%error, "storage: incremental vacuum failed"),
        }
        // Last, so the pass's deletes are in the file before the log is folded back into it.
        // Best-effort: a reader holding the log open just means the next hour tries again.
        match crate::storage::truncate_wal(&state.pool).await {
            Ok(true) => {}
            Ok(false) => tracing::debug!("storage: WAL checkpoint skipped, a reader is active"),
            Err(error) => tracing::warn!(%error, "storage: WAL checkpoint failed"),
        }
    }
}

#[cfg(test)]
mod terminal_write_ratchet {
    use std::path::{Path, PathBuf};

    /// Statements that take a run, a team item, a job item or a distill row to a state something is
    /// waiting on. Matched against the statement with its whitespace collapsed.
    const TERMINAL: [&str; 5] = [
        "UPDATE runs SET status",
        "UPDATE job_nodes",
        "UPDATE team_items",
        "UPDATE team_runs",
        "UPDATE distill_queue",
    ];

    /// `file:line` of terminal writes that may stay discarded, each with the reason. Empty on
    /// purpose: a dropped terminal write leaves a run `running` and its waiter stuck.
    const ALLOWED: [&str; 0] = [];

    fn rust_files(dir: &Path, out: &mut Vec<PathBuf>) {
        for entry in std::fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                if path.file_name().is_some_and(|name| name == "tests") {
                    continue;
                }
                rust_files(&path, out);
            } else if path.extension().is_some_and(|ext| ext == "rs")
                && path.file_name().is_some_and(|name| name != "tests.rs")
            {
                out.push(path);
            }
        }
    }

    /// Line numbers of every `let _ = sqlx::query(` in `source` whose statement is a terminal
    /// write, ignoring everything from a `#[cfg(test)] mod` on.
    fn discarded_terminal_writes(source: &str) -> Vec<usize> {
        let lines: Vec<&str> = source.lines().collect();
        let mut found = Vec::new();
        for (index, line) in lines.iter().enumerate() {
            if line.trim() == "#[cfg(test)]"
                && lines
                    .get(index + 1)
                    .is_some_and(|next| next.trim_start().starts_with("mod "))
            {
                break;
            }
            if !line.contains("let _ = sqlx::query(") {
                continue;
            }
            let statement = lines[index..lines.len().min(index + 4)]
                .join(" ")
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" ");
            if TERMINAL.iter().any(|sql| statement.contains(sql)) {
                found.push(index + 1);
            }
        }
        found
    }

    #[test]
    fn the_detector_sees_a_discarded_terminal_write() {
        let bad = "fn f() {\n    let _ = sqlx::query(\n        \"UPDATE runs SET status = 'failed'\",\n    )\n    .execute(&pool)\n    .await;\n}\n";
        assert_eq!(discarded_terminal_writes(bad), [2]);
        let decorative = "let _ = sqlx::query(\"UPDATE runs SET session_id = ?\")";
        assert!(discarded_terminal_writes(decorative).is_empty());
        let in_tests = "fn f() {}\n#[cfg(test)]\nmod tests {\n let _ = sqlx::query(\"UPDATE runs SET status = 'x'\")\n}\n";
        assert!(discarded_terminal_writes(in_tests).is_empty());
    }

    /// A terminal write that fails must say so, and retry while the database is busy: use
    /// `storage::settle_write`. `let _ =` here once left runs `running` until the next start, team
    /// items and council seats waiting on a run that had ended, and `cost_usd` NULL.
    #[test]
    fn no_terminal_write_is_discarded() {
        let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let mut files = Vec::new();
        rust_files(&src, &mut files);
        let mut offenders = Vec::new();
        for file in files {
            let source = std::fs::read_to_string(&file).unwrap();
            let relative = file
                .strip_prefix(&src)
                .unwrap()
                .to_string_lossy()
                .replace('\\', "/");
            for line in discarded_terminal_writes(&source) {
                let at = format!("{relative}:{line}");
                if !ALLOWED.contains(&at.as_str()) {
                    offenders.push(at);
                }
            }
        }
        assert!(
            offenders.is_empty(),
            "terminal writes discarded with `let _ =`; use storage::settle_write: {offenders:#?}"
        );
    }
}

#[cfg(test)]
mod busy_retry_tests {
    use sqlx::sqlite::{SqliteConnectOptions, SqliteJournalMode, SqlitePoolOptions};
    use sqlx::{Connection, Executor};

    /// A terminal status write that meets a briefly held write lock lands on a later attempt.
    /// The pool has no busy_timeout, so the first attempt fails at once with SQLITE_BUSY.
    #[tokio::test]
    async fn the_terminal_status_write_retries_through_a_briefly_held_lock() {
        let db = crate::storage::TempDb::new().await;
        let id: i64 = sqlx::query_scalar(
            "INSERT INTO runs (project_id, cwd, prompt, status, created_at)
             VALUES ('proj', '/tmp', 'ask', 'running', '2026-01-01T00:00:00+00:00')
             RETURNING id",
        )
        .fetch_one(&db.pool)
        .await
        .unwrap();

        let options = SqliteConnectOptions::new()
            .filename(db.path().join("nucleos.db"))
            .journal_mode(SqliteJournalMode::Wal)
            .busy_timeout(std::time::Duration::ZERO);
        let impatient = SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(options.clone())
            .await
            .unwrap();
        let mut holder = sqlx::SqliteConnection::connect_with(&options)
            .await
            .unwrap();
        holder.execute("BEGIN IMMEDIATE").await.unwrap();
        let release = tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            holder.execute("COMMIT").await.unwrap();
        });

        let done =
            super::write_terminal_status(&impatient, id, "completed", "2026-01-01T00:00:01+00:00")
                .await
                .expect("the write must outlast the held lock");
        release.await.unwrap();

        assert_eq!(done.rows_affected(), 1);
        let status: String = sqlx::query_scalar("SELECT status FROM runs WHERE id = ?")
            .bind(id)
            .fetch_one(&db.pool)
            .await
            .unwrap();
        assert_eq!(status, "completed");
        impatient.close().await;
        db.close().await;
    }
}

#[cfg(test)]
mod transition_tests {
    async fn running_run(pool: &sqlx::SqlitePool) -> i64 {
        sqlx::query_scalar(
            "INSERT INTO runs (project_id, cwd, prompt, status, created_at)
             VALUES ('proj', '/tmp', 'ask', 'running', '2026-01-01T00:00:00+00:00')
             RETURNING id",
        )
        .fetch_one(pool)
        .await
        .unwrap()
    }

    #[tokio::test]
    async fn the_pause_for_approval_records_running_to_awaiting_approval() {
        let pool = crate::testdb::fresh_pool().await;
        let id = running_run(&pool).await;

        let done = super::write_terminal_status(
            &pool,
            id,
            "awaiting_approval",
            "2026-01-01T00:00:01+00:00",
        )
        .await
        .unwrap();

        assert_eq!(done.rows_affected(), 1);
        let rows = crate::transition::list_since(&pool, 0, 10).await.unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].entity_kind, "run");
        assert_eq!(rows[0].entity_id, id.to_string());
        assert_eq!(rows[0].from_state.as_deref(), Some("running"));
        assert_eq!(rows[0].to_state, "awaiting_approval");
    }

    #[tokio::test]
    async fn only_the_cas_that_applies_records_a_transition() {
        let pool = crate::testdb::fresh_pool().await;
        let id = running_run(&pool).await;
        super::write_terminal_status(&pool, id, "completed", "2026-01-01T00:00:01+00:00")
            .await
            .unwrap();
        let late = super::write_terminal_status(
            &pool,
            id,
            "awaiting_approval",
            "2026-01-01T00:00:02+00:00",
        )
        .await
        .unwrap();

        assert_eq!(late.rows_affected(), 0);
        let rows = crate::transition::list_since(&pool, 0, 10).await.unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].to_state, "completed");
    }
}

#[cfg(test)]
mod cut_chat_answer_tests {
    use super::cut_chat_answer;

    #[test]
    fn a_stream_of_only_hook_lines_leaves_no_answer() {
        let seen = concat!(
            "{\"type\":\"system\",\"subtype\":\"hook_started\",\"hook_name\":\"SessionStart:resume\"}\n",
            "{\"type\":\"system\",\"subtype\":\"init\",\"session_id\":\"s\"}\n",
        );
        assert_eq!(cut_chat_answer(seen), None);
    }

    #[test]
    fn a_stream_with_assistant_text_answers_with_that_text() {
        let seen = concat!(
            "{\"type\":\"system\",\"subtype\":\"hook_started\"}\n",
            "{\"type\":\"assistant\",\"message\":{\"content\":[{\"type\":\"text\",\"text\":\"Half an answer\"}]}}\n",
        );
        assert_eq!(cut_chat_answer(seen).as_deref(), Some("Half an answer"));
    }
}

#[cfg(test)]
mod prune_batch_tests {
    use super::*;

    async fn insert_run(
        pool: &sqlx::SqlitePool,
        status: &str,
        completed_at: &str,
        mode: Option<&str>,
    ) -> i64 {
        let id: i64 = sqlx::query_scalar(
            "INSERT INTO runs (project_id, cwd, prompt, status, stdout, stderr, gate_output,
                               created_at, completed_at)
             VALUES ('proj', '/tmp', 'ask', ?, 'out', 'err', 'gate',
                     '2026-01-01T00:00:00+00:00', ?)
             RETURNING id",
        )
        .bind(status)
        .bind(completed_at)
        .fetch_one(pool)
        .await
        .unwrap();
        if let Some(mode) = mode {
            sqlx::query("UPDATE runs SET mode = ?, chat_id = 'chat-1' WHERE id = ?")
                .bind(mode)
                .bind(id)
                .execute(pool)
                .await
                .unwrap();
        }
        sqlx::query(
            "INSERT INTO run_events (run_id, seq, kind, payload, created_at)
             VALUES (?, 0, 'assistant', 'x', ?)",
        )
        .bind(id)
        .bind(completed_at)
        .execute(pool)
        .await
        .unwrap();
        id
    }

    async fn state_of(pool: &sqlx::SqlitePool, id: i64) -> (Option<String>, i64) {
        let stdout: Option<String> = sqlx::query_scalar("SELECT stdout FROM runs WHERE id = ?")
            .bind(id)
            .fetch_one(pool)
            .await
            .unwrap();
        let events: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM run_events WHERE run_id = ?")
            .bind(id)
            .fetch_one(pool)
            .await
            .unwrap();
        (stdout, events)
    }

    /// More matching rows than one batch: all cleared over several statements; the rest untouched.
    #[tokio::test]
    async fn a_backlog_larger_than_one_batch_is_pruned_in_several() {
        let pool = crate::testdb::fresh_pool().await;
        let now = chrono::DateTime::parse_from_rfc3339("2026-08-08T12:00:00+00:00")
            .unwrap()
            .with_timezone(&chrono::Utc);
        let old_at = "2026-01-01T00:00:00+00:00";
        let mut old = Vec::new();
        for _ in 0..8 {
            old.push(insert_run(&pool, "completed", old_at, None).await);
        }
        let recent = insert_run(&pool, "completed", "2026-08-07T00:00:00+00:00", None).await;
        let running = insert_run(&pool, "running", "2020-01-01T00:00:00+00:00", None).await;
        let assistant = insert_run(&pool, "completed", old_at, Some("assistant")).await;

        // Batch of 3: 9 old runs in 3 chunks, each one DELETE of 3 events and one UPDATE.
        let (pruned, statements) = prune_transcripts_in_batches(&pool, 30, now, 3)
            .await
            .unwrap();

        assert_eq!(pruned, PrunedTranscripts { runs: 8, events: 9 });
        assert_eq!(statements, 6, "the work must have run as several batches");
        for id in old {
            assert_eq!(state_of(&pool, id).await, (None, 0));
        }
        assert_eq!(state_of(&pool, recent).await, (Some("out".into()), 1));
        assert_eq!(state_of(&pool, running).await, (Some("out".into()), 1));
        assert_eq!(state_of(&pool, assistant).await, (Some("out".into()), 0));
    }

    /// The short pass reaches worktree and shadow runs of every terminal status, in batches, and
    /// leaves what the UI shows: the assistant's reply, `real` runs, runs inside the window and
    /// runs still going.
    #[tokio::test]
    async fn the_bulk_pass_empties_worktree_and_shadow_runs_and_keeps_what_the_ui_shows() {
        let pool = crate::testdb::fresh_pool().await;
        let now = chrono::DateTime::parse_from_rfc3339("2026-08-08T12:00:00+00:00")
            .unwrap()
            .with_timezone(&chrono::Utc);
        let eight_days = "2026-07-31T00:00:00+00:00";
        let yesterday = "2026-08-07T00:00:00+00:00";

        let mut bulk = Vec::new();
        for status in ["completed", "failed", "cancelled", "superseded"] {
            bulk.push(insert_run(&pool, status, eight_days, Some("worktree")).await);
            bulk.push(insert_run(&pool, status, eight_days, Some("shadow")).await);
        }
        let in_window = insert_run(&pool, "completed", yesterday, Some("worktree")).await;
        let still_running = insert_run(&pool, "running", eight_days, Some("worktree")).await;
        let assistant = insert_run(&pool, "completed", eight_days, Some("assistant")).await;
        let real = insert_run(&pool, "completed", eight_days, Some("real")).await;
        let unset = insert_run(&pool, "completed", eight_days, None).await;

        // Batch of 3: 8 events -> 3 + 3 + 2 (short, stops) = 3 DELETEs; 8 runs -> 3 + 3 + 2 = 3 UPDATEs.
        let (pruned, statements) = prune_scope_in_batches(&pool, 7, now, 3, BULK_MODES)
            .await
            .unwrap();

        assert_eq!(pruned, PrunedTranscripts { runs: 8, events: 8 });
        assert_eq!(statements, 6, "the work must have run as several batches");
        for id in bulk {
            assert_eq!(state_of(&pool, id).await, (None, 0));
        }
        let kept = (Some("out".to_string()), 1);
        assert_eq!(state_of(&pool, in_window).await, kept);
        assert_eq!(state_of(&pool, still_running).await, kept);
        assert_eq!(state_of(&pool, real).await, kept);
        assert_eq!(state_of(&pool, unset).await, kept);
        // The assistant's stdout is the chat reply: its events are not touched by this pass either.
        assert_eq!(state_of(&pool, assistant).await, kept);

        // The general window, 14 days by default, is a separate pass and still sees none of them.
        let (general, _) = prune_transcripts_in_batches(&pool, 14, now, 3)
            .await
            .unwrap();
        assert_eq!(general, PrunedTranscripts::default());
        assert_eq!(state_of(&pool, assistant).await, kept);
    }

    /// The default window is two days: a worktree run just past it is emptied, one just inside it
    /// is kept.
    #[tokio::test]
    async fn the_default_bulk_window_is_two_days() {
        assert_eq!(DEFAULT_BULK_TRANSCRIPT_RETENTION_DAYS, 2);
        let pool = crate::testdb::fresh_pool().await;
        let now = chrono::DateTime::parse_from_rfc3339("2026-08-08T12:00:00+00:00")
            .unwrap()
            .with_timezone(&chrono::Utc);
        let past = insert_run(
            &pool,
            "completed",
            "2026-08-06T11:00:00+00:00",
            Some("worktree"),
        )
        .await;
        let inside = insert_run(
            &pool,
            "completed",
            "2026-08-06T13:00:00+00:00",
            Some("worktree"),
        )
        .await;

        prune_bulk_transcripts(&pool, DEFAULT_BULK_TRANSCRIPT_RETENTION_DAYS, now)
            .await
            .unwrap();

        assert_eq!(state_of(&pool, past).await, (None, 0));
        assert_eq!(state_of(&pool, inside).await, (Some("out".into()), 1));
    }

    /// A running node's dead run keeps its transcript through the short pass; once the node is
    /// closed the pass takes it.
    #[tokio::test]
    async fn the_bulk_pass_keeps_the_failed_run_a_running_node_still_waits_on() {
        let pool = crate::testdb::fresh_pool().await;
        let now = chrono::Utc::now();
        let id = insert_run(
            &pool,
            "failed",
            "2020-01-01T00:00:00+00:00",
            Some("worktree"),
        )
        .await;
        sqlx::query(
            "INSERT INTO work_nodes (id, root_id, depth, kind, title, goal, status, run_id,
                                     created_at, updated_at)
             VALUES ('node', 'node', 0, 'root', 't', 'g', 'running', ?,
                     '2020-01-01T00:00:00+00:00', '2020-01-01T00:00:00+00:00')",
        )
        .bind(id.to_string())
        .execute(&pool)
        .await
        .unwrap();

        let pruned = prune_bulk_transcripts(&pool, 2, now).await.unwrap();
        assert_eq!(pruned, PrunedTranscripts::default());
        assert_eq!(state_of(&pool, id).await, (Some("out".into()), 1));

        sqlx::query("UPDATE work_nodes SET status = 'done' WHERE id = 'node'")
            .execute(&pool)
            .await
            .unwrap();
        prune_bulk_transcripts(&pool, 2, now).await.unwrap();
        assert_eq!(state_of(&pool, id).await, (None, 0));
    }

    /// The bulk window never outlasts the general one, and zero disables rather than empties all.
    #[tokio::test]
    async fn a_non_positive_bulk_window_prunes_nothing() {
        let pool = crate::testdb::fresh_pool().await;
        let now = chrono::Utc::now();
        let id = insert_run(
            &pool,
            "completed",
            "2020-01-01T00:00:00+00:00",
            Some("worktree"),
        )
        .await;
        let pruned = prune_bulk_transcripts(&pool, 0, now).await.unwrap();
        assert_eq!(pruned, PrunedTranscripts::default());
        assert_eq!(state_of(&pool, id).await, (Some("out".into()), 1));
    }
}
