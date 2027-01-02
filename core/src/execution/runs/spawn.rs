//! Spawning a run's process: registration, the terminal-write helpers, and `spawn_run`.

use super::*;

use super::transient::account_park::{self, relaunch_after_limit};

mod route_report;

/// Releases a run's abort handle when its task ends — by returning, by panicking, or by being
/// aborted, including aborted before its first poll, when the task drops its captured state without
/// running a line of the body.
pub(super) struct Registration {
    pub(super) handles: crate::state::RunHandles,
    /// Released here rather than by the steering endpoint or the runner, because the same three
    /// ways a task can end are the three ways a run stops listening — and a sender outliving its
    /// receiver would let `post_run_message` accept a turn nothing will ever read.
    pub(super) messages: crate::state::RunMessages,
    /// Released here for the same reason as the two above, and the cost of getting it wrong is
    /// different in kind: an abort handle is a word, a transcript is the run's entire output.
    pub(super) tails: crate::state::RunTails,
    pub(super) id: i64,
}

impl Drop for Registration {
    // Poison is recovered rather than unwrapped: a second panic in a destructor during unwinding
    // aborts the daemon.
    fn drop(&mut self) {
        self.handles
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&self.id);
        self.messages
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&self.id);
        self.tails
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&self.id);
        crate::execution::runner::cli_pids::forget(self.id);
    }
}

/// What a live run has written so far, from `since` bytes in. `None` means there is no live tail —
/// the run finished, or this daemon never started it, and is not "wrote nothing" — a finished run's
/// output lives in the database. `since` is in BYTES: a line count would move backwards as the last
/// line grows.
pub fn read_tail(tails: &crate::state::RunTails, run_id: i64, since: usize) -> Option<String> {
    let buffer = tails.lock().ok()?.get(&run_id).cloned()?;
    let text = buffer.lock().ok()?;
    // Saturating rather than slicing: `since` past the end is what every poll of a run that wrote
    // nothing since the last one looks like, so it is the common path, and `&text[since..]` would
    // panic on it inside the daemon's HTTP thread.
    Some(text.get(since..).unwrap_or("").to_owned())
}

/// Tells a steerable run that no more turns are coming. `--input-format stream-json` ends the CLI's
/// turn at stdin EOF, and the writing task reaches EOF only once the last sender is gone — so a
/// sender kept for the run's whole life is not neutral bookkeeping: it holds stdin open and the run
/// could only end by its progress deadline. Idempotent; a run with no channel is already closed.
pub fn close_steering_channel(state: &AppState, id: i64) {
    state.run_messages.lock().unwrap().remove(&id);
}

/// Spawn a run's driver task and register its abort handle so an in-flight run can be terminated
/// (cancel / `pending_approval`). The handle is released by a guard the task captures, because
/// `hooks::pretooluse_decision` reads this map as its "is this run in flight" check and a stale
/// entry would let a finished run be terminated again. Registration holds the map lock across the
/// spawn so a body finishing before the insert cannot release a handle that is inserted afterwards.
pub fn spawn_registered<F>(state: &AppState, id: i64, body: F)
where
    F: std::future::Future<Output = ()> + Send + 'static,
{
    let registration = Registration {
        handles: state.run_handles.clone(),
        messages: state.run_messages.clone(),
        tails: state.run_tails.clone(),
        id,
    };
    let mut handles = state
        .run_handles
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let join = tokio::spawn(async move {
        let _registration = registration;
        body.await;
    });
    handles.insert(id, join.abort_handle());

    // A supervisor (writing the status needs an await, which `Drop` cannot do): a panic unwinds past
    // every terminal write and would leave the run `running` behind a dead task. Cancellation is
    // ignored here because `finalize_termination` already wrote its status.
    let pool = state.pool.clone();
    tokio::spawn(async move {
        let Err(error) = join.await else {
            // A normal end: the body already wrote its terminal state before returning. Claims go
            // back before the wake, so a woken reader finds them tidy.
            super::lifecycle::release_claims_if_over(&pool, id).await;
            nucleos_base::wake::bump(nucleos_base::wake::Topic::Runs);
            crate::tree_job::advance_queue::run_ended(&pool, id);
            return;
        };
        // A cancel: `finalize_termination` wrote the status and signalled; the wake below is a
        // spurious-safe extra (every outcome of the join wakes).
        if !error.is_cancelled() {
            tracing::error!(run_id = id, %error, "run task panicked; recording it as failed");
            let failed = sqlx::query(
                "UPDATE runs SET status = 'failed', completed_at = ? WHERE id = ? AND status = 'running'",
            )
            .bind(chrono::Utc::now().to_rfc3339())
            .bind(id)
            .execute(&pool)
            .await;
            crate::transition::run_ended(&pool, &failed, id, "failed").await;
            warn_on_terminal_write_err(&failed, id, "failed");
            super::lifecycle::release_claims_if_over(&pool, id).await;
        }
        // After the UPDATE, so a woken reader finds the run already `failed`.
        nucleos_base::wake::bump(nucleos_base::wake::Topic::Runs);
        crate::tree_job::advance_queue::run_ended(&pool, id);
    });
}

/// A terminal-status UPDATE failing is not the same severity as a feed write failing: a feed insert
/// is genuinely best-effort, but a lost terminal write leaves the run `running` behind a dead task
/// — the exact jam class this crate guards against elsewhere, reached here through a DB error
/// instead of a dropped future.
pub fn warn_on_terminal_write_err(
    result: &Result<sqlx::sqlite::SqliteQueryResult, sqlx::Error>,
    run_id: i64,
    target_status: &str,
) {
    if let Err(error) = result {
        tracing::warn!(run_id, target_status, %error, "terminal-status update failed");
    }
}

/// Records how much of this run's prompt the daemon itself wrote, in characters. `None` writes
/// nothing: NULL means "not authored here", which `0` would misstate. Best effort, and `pub`
/// because the assistant-turn launcher writes a `runs` row too.
pub async fn record_authored_prompt(
    pool: &sqlx::SqlitePool,
    run_id: i64,
    authored: Option<crate::prompt_budget::AuthoredPrompt>,
) {
    let Some(authored) = authored else {
        return;
    };
    let _ = sqlx::query("UPDATE runs SET authored_prompt_chars = ? WHERE id = ?")
        .bind(authored.total_chars() as i64)
        .bind(run_id)
        .execute(pool)
        .await;
}

/// Arms `runs.model_watch` and hands back the sender a runner fires once a model request may be in
/// flight, with a task that records it in `runs.model_requested_at`. Armed only for a runner that
/// reports the request (an armed run that never records one is priced at zero); a failed arming
/// write returns `None`, leaving the run unknown.
pub async fn watch_model_request(
    pool: &sqlx::SqlitePool,
    run_id: i64,
    runner: &dyn crate::execution::runner::CommandRunner,
) -> Option<tokio::sync::oneshot::Sender<()>> {
    if !runner.reports_model_request() {
        return None;
    }
    let armed = sqlx::query("UPDATE runs SET model_watch = COALESCE(model_watch, ?) WHERE id = ?")
        .bind(chrono::Utc::now().to_rfc3339())
        .bind(run_id)
        .execute(pool)
        .await;
    if let Err(error) = armed {
        tracing::warn!(
            run_id,
            %error,
            "could not arm the model-request watch; the run keeps the time estimate"
        );
        return None;
    }
    let (request_tx, request_rx) = tokio::sync::oneshot::channel::<()>();
    let pool = pool.clone();
    tokio::spawn(async move {
        // `Err` is a stream that ended before any request: there is nothing to record.
        if request_rx.await.is_err() {
            return;
        }
        let marked = sqlx::query(
            "UPDATE runs SET model_requested_at = ? WHERE id = ? AND model_requested_at IS NULL",
        )
        .bind(chrono::Utc::now().to_rfc3339())
        .bind(run_id)
        .execute(&pool)
        .await;
        if let Err(error) = marked {
            tracing::warn!(
                run_id,
                %error,
                "could not record that the run requested a model; its terminal write repairs it"
            );
        }
    });
    Some(request_tx)
}

/// PURE. A launch error no retry can cure: Windows os error 206 (command line or file name too
/// long) and 267 (invalid directory name). Matched on the text, case-insensitively.
pub(super) fn is_permanent_launch_error(e: &std::io::Error) -> bool {
    let text = e.to_string().to_lowercase();
    text.contains("os error 206") || text.contains("os error 267")
}

/// Whether a run can be a conflict resolution, decided from what the spawner already holds. A
/// resolution is created never steerable (`NewRun::provisioned`) and its resume and handoff
/// successors copy `steerable` from it, nothing ever sets it later, so a steerable run is never
/// one, so it skips the `vcs_requests` lookup entirely.
fn may_be_resolution(steerable: bool) -> bool {
    !steerable
}

#[allow(clippy::too_many_arguments)]
pub(super) fn spawn_run(
    state: &AppState,
    runner: std::sync::Arc<dyn crate::execution::runner::CommandRunner>,
    id: i64,
    prompt: String,
    project_id: Option<String>,
    spawn_cwd: Option<std::path::PathBuf>,
    // The whole of "what `--permission-mode` does this run launch with".
    permission: crate::execution::runner::Permission,
    resume_session_id: Option<String>,
    session_id: String,
    fork_session: bool,
    completion_feed: Option<(String, String)>,
    gate_config: GateConfig,
    max_attempts: u32,
    tool_policy: crate::execution::runner::ToolPolicy,
    // The environment, built by the caller rather than from a token here: a job node needs the
    // handoff directory alongside the key, and only the caller knows whether this run is one.
    env: Vec<(String, String)>,
    steerable: bool,
    run_timeout: std::time::Duration,
    // Decided by the caller for `run_timeout`'s reason: the mode is what sets it, and the mode is
    // not a fact this function has.
    progress_timeout: std::time::Duration,
    classifier_governs_tools: bool,
    // Which model answers this run, or `None` for the runner's own. Decided by the caller, because
    // only it knows the stage — `spawn_run` must not learn to read job nodes.
    model: Option<String>,
    // The reasoning effort, or `None` for the CLI's own default.
    effort: Option<String>,
    // What the llm-router is told about this run, or `None` for a run that is never routed (a
    // triage run, whose mail must not leave the machine, and a handoff successor).
    route: Option<crate::models::route_advice::RouteQuery>,
    job_mcp: Option<JobNodeMcp>,
    // The project's own turn ceiling, or `None` for the house one.
    max_turns: Option<i64>,
) {
    let pool = state.pool.clone();
    // A conflict resolution gets six tools, not the whole built-in surface. Asked of the database
    // (the claim names this run id) and joined only where used, so it cannot delay the runner's
    // first session write; a failed read leaves the run unrestricted. Asked only of a run that can
    // be a resolution at all (`may_be_resolution`): any other run neither spawns the query nor
    // awaits it.
    let resolution_lookup = may_be_resolution(steerable).then(|| {
        let pool = pool.clone();
        tokio::spawn(async move {
            match sqlx::query_scalar::<_, i64>(
                "SELECT EXISTS(SELECT 1 FROM vcs_requests WHERE resolution_run_id = ?)",
            )
            .bind(id)
            .fetch_one(&pool)
            .await
            {
                Ok(1) => crate::resolver::resolver_denied_tools(),
                _ => Vec::new(),
            }
        })
    });
    let feed_project_id = project_id.clone();
    let handoff_state = state.clone();
    let run_messages = state.run_messages.clone();
    let run_tails = state.run_tails.clone();

    // Whether a gate will judge this run's work: its own (`gate_config`) or the job's, run after it
    // ends. Read before `resolve` takes the query.
    let job_gate_will_judge = route
        .as_ref()
        .is_some_and(crate::models::route_advice::judged_by_a_job_gate);
    let judged_by_a_gate = !matches!(gate_config, GateConfig::NotConfigured) || job_gate_will_judge;
    // Read before the spawn: a task-local does not cross it.
    let mut owner_approved = super::limit_brake::is_owner_approval();

    spawn_registered(state, id, async move {
        // The router is asked HERE, inside the run's own task and before its first attempt, so
        // neither the HTTP handler nor the job tick ever waits on it.
        let route = if job_mcp.is_some() || steerable || fork_session {
            route.map(crate::models::route_advice::RouteQuery::without_agy)
        } else {
            route
        };
        let resolved = crate::models::route_advice::resolve(
            &pool,
            id,
            runner,
            model,
            effort,
            route,
            crate::models::route_advice::RunShape {
                permission,
                classifier_governs_tools,
                tool_policy,
                resume: resume_session_id.is_some(),
                gate_ready: crate::models::route_advice::codex_gate_ready(),
            },
            crate::models::route_advice::speed_of(&env),
        )
        .await;
        let runner = resolved.runner;
        let model = resolved.model;
        let effort = resolved.effort;
        // What an outcome is reported against once the run has ended: both `Some` only for a run
        // that launched what the router advised (`route_advice::reportable_decision`), so an
        // unrouted run, a fallback or a launch that differs from the advice reports nothing.
        let route_decision = resolved.decision_id.zip(resolved.router);
        // A launch the router plumbing cannot honour (a pin to an engine this daemon does not hold)
        // ends the run here, before any CLI exists: the sentence goes in `stderr`, the node above
        // it lands `failed`, and nothing is retried because nothing ran.
        if let Some(reason) = resolved.refused {
            let failed = sqlx::query(
                "UPDATE runs SET status = 'failed', stderr = ?, completed_at = ?, attempt = 1 WHERE id = ? AND status = 'running'",
            )
            .bind(&reason)
            .bind(chrono::Utc::now().to_rfc3339())
            .bind(id)
            .execute(&pool)
            .await;
            crate::transition::run_ended(&pool, &failed, id, "failed").await;
            warn_on_terminal_write_err(&failed, id, "failed");
            if matches!(&failed, Ok(result) if result.rows_affected() == 1) {
                let _ = crate::feed::append(
                    &pool,
                    feed_project_id.as_deref(),
                    "run_failed_final",
                    &format!("run {id} could not start: {reason}"),
                    Some(id),
                    Some(&crate::feed::run_subject(&pool, id).await),
                )
                .await;
            }
            return;
        }
        // The account this launch runs under. With no accounts (or an engine outside the pool) this
        // is today's launch: no env, no reservation, no write.
        let (account, env) = match account_for_launch(
            &pool,
            id,
            resume_session_id.as_deref(),
            env,
            feed_project_id.as_deref(),
        )
        .await
        {
            Ok(launch) => launch,
            Err(()) => return,
        };
        // The last await before the CLI starts: from here on a resume is an ordinary run that a
        // restart interrupts, not an approval that never got delivered (migration 0292).
        if resume_session_id.is_some()
            && let Err(error) = sqlx::query(
                "UPDATE runs SET pending_resume_proposal_id = NULL
                 WHERE id = ? AND pending_resume_proposal_id IS NOT NULL",
            )
            .bind(id)
            .execute(&pool)
            .await
        {
            tracing::warn!(run_id = id, %error, "could not record that a resume has launched");
        }
        let mut attempt: u32 = 1;
        // Joined later, after the steering sender is registered: a caller that steers right after
        // creating a run must find that sender, and this read must not move its registration.
        let mut resolution_lookup = resolution_lookup;
        let mut resolution_denials: Vec<String> = Vec::new();
        let mut account = account;
        // The launch env before the account added its own: a re-pick starts from this, so a switch
        // never carries the exhausted account's credentials along.
        let base_env = {
            let held = account.as_ref().map_or(0, |held| held.env_len);
            env[..env.len() - held].to_vec()
        };
        let mut env = env;
        // Cold after a switch: a session belongs to the account that opened it.
        let mut resume_for_attempt = resume_session_id.clone();
        let mut limit_counts = account_park::LimitCounts::default();
        loop {
            let (session_tx, mut session_rx) = tokio::sync::mpsc::unbounded_channel::<String>();
            {
                let pool = pool.clone();
                tokio::spawn(async move {
                    if let Some(session_id) = session_rx.recv().await
                        && let Err(error) =
                            sqlx::query("UPDATE runs SET session_id = ? WHERE id = ?")
                                .bind(&session_id)
                                .bind(id)
                                .execute(&pool)
                                .await
                    {
                        tracing::warn!(run_id = id, %error, "could not persist the run's session id");
                    }
                });
            }

            // Owned out here so it survives the timeout below dropping the run future.
            let transcript = std::sync::Arc::new(std::sync::Mutex::new(String::new()));
            // Published so `GET /runs/{id}/tail` can read it while the CLI is still writing. A retry
            // replaces the previous attempt's buffer; `Registration`'s `Drop` removes it.
            if let Ok(mut map) = run_tails.lock() {
                map.insert(id, std::sync::Arc::clone(&transcript));
            }
            // The liveness sweep measures silence from here, not from the run's `created_at`: a
            // retry is a fresh CLI with an empty transcript and must not inherit the earlier age.
            crate::execution::runner::cli_pids::begin_attempt(id);
            let context_fill = std::sync::Arc::new(std::sync::Mutex::new(None));
            // Held for this attempt only: a retry starts a fresh CLI on a fresh context, so the
            // previous attempt's mirror has nothing left to say; dropped on every exit path.
            let _live_context_fill =
                mirror_context_fill(&pool, id, std::sync::Arc::clone(&context_fill));
            // The pair is on the row seconds into the run, not only once it has ended.
            let _live_given =
                super::context_given::mirror(&pool, id, std::sync::Arc::clone(&transcript));
            let _watch = crate::tree_job::heartbeat::watch_run(
                &pool,
                id,
                std::sync::Arc::clone(&transcript),
            );
            let mut request = crate::execution::runner::RunRequest {
                prompt: prompt.clone(),
                // A background run carries no pictures: nobody is here to attach one.
                images: Vec::new(),
                env: env.clone(),
                cwd: spawn_cwd.clone(),
                permission,
                resume_session_id: resume_for_attempt.clone(),
                mcp_config: job_mcp.as_ref().map(|mcp| mcp.path.clone()),
                mcp_job: job_mcp
                    .as_ref()
                    .and_then(|mcp| (mcp.job_id != 0).then_some(mcp.job_id)),
                mcp_team_run: None,
                tool_policy,
                progress_timeout: Some(progress_timeout),
                // Always `Some`: a project may move the turn ceiling, never remove it, since a fast
                // looping run reaches neither the wall clock nor the job's money ceiling.
                max_turns: Some(max_turns.unwrap_or(crate::execution::runner::DEFAULT_MAX_TURNS)),
                session_id: Some(session_id.clone()),
                fork_session,
                include_partial_messages: false,
                steerable,
                classifier_governs_tools,
                messages: None,
                request_tx: None,
                // Autopilot runs pay for the ambient surface and call none of it.
                mcp_servers: Vec::new(),
                // Cloned rather than moved: the request is built once per attempt.
                model: model.clone(),
                effort: effort.clone(),
                fallback_model: Vec::new(),
                // The directories its loadout's context references name; none without one.
                add_dirs: job_mcp
                    .as_ref()
                    .map(|mcp| mcp.add_dirs.clone())
                    .unwrap_or_default(),
                max_budget_usd: None,
                agents: Vec::new(),
                append_system_prompt: None,
                // Filled in below, once the steering sender is registered.
                denied_tools: Vec::new(),
                schema_diet: job_mcp
                    .as_ref()
                    .map(|mcp| mcp.schema_diet.clone())
                    .unwrap_or_default(),
                session_name: None,
                context_window: None,
                // A job node sees exactly the tools its loadout lists (the box's fixed list when it
                // has none); every other run still has no server and therefore nothing to narrow.
                allowed_mcp_tools: job_mcp.as_ref().map(|mcp| mcp.allowed.clone()),
                background_tasks: false,
            };
            // Driven by the request's own flag, and beside the spawn that decides it: which run may
            // be spoken to is settled where its argument vector is chosen, not by whatever later
            // change opens the door. A fresh channel per attempt: `insert` replaces the previous
            // attempt's sender, so none outlives its attempt.
            if request.steerable {
                let (messages_tx, messages_rx) =
                    tokio::sync::mpsc::unbounded_channel::<crate::execution::runner::LaterTurn>();
                run_messages.lock().unwrap().insert(id, messages_tx);
                request.messages = Some(messages_rx);
            }
            if let Some(lookup) = resolution_lookup.take() {
                resolution_denials = lookup.await.unwrap_or_default();
            }
            request.denied_tools = resolution_denials.clone();
            // Armed before the runner holds the sender, so no request can precede its watch. A
            // fresh channel per attempt, for the reason the two above give: a oneshot fires once.
            request.request_tx = watch_model_request(&pool, id, runner.as_ref()).await;
            // What this launch itself wrote into the model's prompt, priced from the request that
            // is about to become an argument vector — and priced HERE, in the last statement before
            // the spawn, because `request` is moved into the runner on the very next line and
            // nothing downstream ever sees those values again. Re-written on every attempt, since a
            // retry pays for the whole prompt again.
            record_authored_prompt(&pool, id, runner.authored_prompt(&request)).await;
            // The wall clock does not charge the time this run spent queued for heavy-command
            // admission, so it runs through the admission book rather than a bare timeout.
            let admission = crate::execution::admission::installed();
            let result = crate::execution::admission::with_wall_clock(
                admission.as_deref(),
                id,
                run_timeout,
                // Taken: the owner approved one launch, so every relaunch keeps the caps.
                super::limit_brake::as_owner_approval(
                    std::mem::take(&mut owner_approved),
                    runner.run_prompt_with_context_fill(
                        request,
                        session_tx,
                        std::sync::Arc::clone(&transcript),
                        std::sync::Arc::clone(&context_fill),
                    ),
                ),
            )
            .await;
            // Every attempt: a dead attempt must never keep holding a grant or a queue place.
            if let Some(book) = admission.as_ref() {
                book.release_run(id);
            }
            let completed_at = chrono::Utc::now().to_rfc3339();
            // Every terminal write below is guarded on the run still being `running`: a cancel or
            // approval-pause may have written its status first, and no rows is an outcome, not a
            // failure.
            match result {
                Ok(Ok(mut o)) => {
                    // A steerable run that ended its turn to wait for a verdict, as it is told to,
                    // then sits listening until its progress deadline. That silence is the wait, not
                    // a stall, so the run ends `completed`.
                    if o.exit_code == crate::execution::runner::PROGRESS_TIMEOUT_EXIT_CODE
                        && steerable
                        && crate::execution::runs::verify_wake::ended_listening(&o.stdout)
                        && crate::execution::runs::verify_wake::awaits_verdict(&pool, id).await
                    {
                        o.exit_code = 0;
                    }
                    // A CLI that exited non-zero did not do the work, and recording it `completed`
                    // announced a success its own exit code denies — including in the feed row the
                    // user reads. An exit of -1 (a stream that broke after launch) lands here as a
                    // failure, not a retried launch failure.
                    let terminal_status =
                        if o.exit_code == crate::execution::runner::PROGRESS_TIMEOUT_EXIT_CODE {
                            "timed_out"
                        } else if o.exit_code == 0 {
                            "completed"
                        } else {
                            "failed"
                        };
                    let context_fill = observed_context_fill(&context_fill, &o.stdout);
                    // A limit error marks the account's window exhausted, so the next pick skips
                    // it; the run relaunches cold on another account or parks, never retrying the
                    // exhausted one blindly.
                    if o.exit_code != 0 {
                        let output = (o.stdout.as_str(), o.stderr.as_str());
                        match relaunch_after_limit(
                            &pool,
                            id,
                            feed_project_id.as_deref(),
                            &transcript,
                            &mut account,
                            output,
                            &base_env,
                            &mut limit_counts,
                        )
                        .await
                        {
                            Err(()) => return,
                            Ok(Some(next)) => {
                                account = Some(next.account);
                                env = next.env;
                                resume_for_attempt = None;
                                continue;
                            }
                            Ok(None) => {}
                        }
                    }
                    // Read from the same stream everything else came from, and kept here because
                    // here is where an agent run ends. An empty list is stored as `[]` ("used no
                    // tools"); NULL stays reserved for "nobody asked".
                    let tools_used = tools_of(&o.stdout);
                    // The peak comes off the whole stream, at full fidelity.
                    let context_peak = peak_of(&o.stdout);
                    append_run_events(&pool, id, &o.stdout).await;
                    super::context_given::record(&pool, id, &o.stdout).await;
                    // `run_prompt` does not return until the CLI process is dead and reaped, so the
                    // gate runs after it: an orphaned build could hold worktree file locks. The gate
                    // writes no transcript, so the marker makes the liveness sweep wait instead of
                    // reading the quiet as a stall; it is held until the terminal write.
                    let gate_marker = (terminal_status == "completed"
                        && matches!(&gate_config, GateConfig::Command { .. }))
                    .then(|| crate::execution::runner::cli_pids::begin_gate(id));
                    let gate_outcome = match (terminal_status, &gate_config, spawn_cwd.as_deref()) {
                        (
                            "completed",
                            GateConfig::Command {
                                command,
                                project_root,
                                scoped_final,
                            },
                            Some(worktree),
                        ) => Some(
                            match crate::resolver::derived::before_gate(
                                &pool,
                                id,
                                worktree,
                                project_root,
                            )
                            .await
                            {
                                Some(refused) => refused,
                                None => {
                                    crate::resolver::prefmt::before_run_gate(&pool, id, worktree)
                                        .await;
                                    gate_run_with(
                                        &pool,
                                        id,
                                        project_id.as_deref(),
                                        worktree,
                                        std::path::Path::new(project_root),
                                        command,
                                        *scoped_final,
                                        crate::verify::installed(),
                                    )
                                    .await
                                }
                            },
                        ),
                        ("completed", GateConfig::Unreadable(reason), _) => {
                            Some(crate::gate::GateOutcome::Errored {
                                reason: reason.clone(),
                            })
                        }
                        _ => None,
                    };
                    let (gate_status, gate_exit_code, gate_output) = match &gate_outcome {
                        Some(crate::gate::GateOutcome::Passed) => (Some("passed"), None, None),
                        Some(crate::gate::GateOutcome::Failed { exit_code, output }) => {
                            (Some("failed"), Some(*exit_code), Some(output.as_str()))
                        }
                        Some(crate::gate::GateOutcome::Errored { reason }) => {
                            (Some("errored"), None, Some(reason.as_str()))
                        }
                        None => (None, None, None),
                    };
                    // The engine's own reported cost wins (Claude); the table fills engines that
                    // report none (Codex), and a >1% divergence between the two is only logged.
                    let stored_cost = {
                        let models = crate::config::models_config_now();
                        let engine: Option<String> = sqlx::query_scalar::<_, Option<String>>(
                            "SELECT runner FROM runs WHERE id = ?",
                        )
                        .bind(id)
                        .fetch_optional(&pool)
                        .await
                        .ok()
                        .flatten()
                        .flatten();
                        let input_includes_cache =
                            crate::engines::adapters::engine_facts::input_tokens_include_cache(
                                engine.as_deref().unwrap_or_else(|| models.active_runner()),
                            );
                        let usage = crate::execution::runner::RunUsage {
                            input_tokens: o.input_tokens,
                            output_tokens: o.output_tokens,
                            cache_read_tokens: o.cache_read_tokens,
                            cache_creation_tokens: o.cache_creation_tokens,
                            num_turns: o.num_turns,
                        };
                        let priced = crate::config::price_outcome(
                            &models,
                            model.as_deref(),
                            input_includes_cache,
                            &usage,
                        );
                        if let (Some(table), Some(cli)) = (priced, o.cost_usd)
                            && (table - cli).abs() > 0.01 * cli.abs().max(table.abs())
                        {
                            tracing::debug!(
                                run = id,
                                table_usd = table,
                                cli_usd = cli,
                                "table cost and CLI-reported cost differ by more than 1%"
                            );
                        }
                        o.cost_usd.or(priced)
                    };
                    // Large streams go to a blob file BEFORE the row that points at it.
                    let out =
                        super::run_output::prepare_both(&pool, id, &o.stdout, &o.stderr).await;
                    let completed = sqlx::query(
                        "UPDATE runs SET status = ?, exit_code = ?, stdout = ?, stderr = ?, stdout_ref = ?, stderr_ref = ?, session_id = COALESCE(?, session_id), model = CASE WHEN harness_profile IS NULL THEN model ELSE COALESCE(model, ?) END, cost_usd = ?, input_tokens = ?, output_tokens = ?, cache_read_tokens = ?, cache_creation_tokens = ?, num_turns = ?, context_fill = ?, context_peak = ?, compacted = ?, model_requested_at = COALESCE(model_requested_at, CASE WHEN ? THEN ? END), tools_used = ?, completed_at = ?, attempt = ?, gate_status = ?, gate_exit_code = ?, gate_output = ? WHERE id = ? AND status = 'running'",
                    )
                    .bind(terminal_status)
                    .bind(o.exit_code)
                    .bind(&out.stdout)
                    .bind(&out.stderr)
                    .bind(&out.stdout_ref)
                    .bind(&out.stderr_ref)
                    .bind(&o.session_id)
                    // A tree node run no route or pin named a model for records what it ran on.
                    .bind(crate::execution::runner::model_from_stream(&o.stdout))
                    .bind(stored_cost)
                    .bind(o.input_tokens)
                    .bind(o.output_tokens)
                    .bind(o.cache_read_tokens)
                    .bind(o.cache_creation_tokens)
                    .bind(o.num_turns)
                    .bind(context_fill)
                    .bind(context_peak)
                    .bind(o.compacted)
                    // Repairs a lost marker write: `COALESCE` keeps the recorder's own time.
                    .bind(o.model_requested)
                    .bind(&completed_at)
                    .bind(&tools_used)
                    .bind(&completed_at)
                    .bind(attempt as i64)
                    .bind(gate_status)
                    .bind(gate_exit_code)
                    .bind(gate_output)
                    .bind(id)
                    .execute(&pool)
                    .await;
                    drop(gate_marker);
                    crate::transition::run_ended(&pool, &completed, id, terminal_status).await;
                    warn_on_terminal_write_err(&completed, id, terminal_status);
                    if completed.is_ok() {
                        super::run_events::wake(id);
                    }
                    let terminal_write_won =
                        matches!(&completed, Ok(result) if result.rows_affected() == 1);
                    // The router hears how this run ended, under the same CAS as every other
                    // announcement of it: the gate's verdict when there is one; `error` for a run
                    // its progress deadline killed; for a run no gate judges (a plan, a review),
                    // its own exit; otherwise what a failed CLI says about its infrastructure.
                    if terminal_write_won && let Some((decision_id, router)) = &route_decision {
                        route_report::at_run_end(
                            &pool,
                            router,
                            decision_id,
                            crate::models::route_advice::outcome_at_run_end(
                                terminal_status,
                                o.exit_code,
                                &o.stdout,
                                gate_outcome.as_ref(),
                                judged_by_a_gate,
                            ),
                            job_gate_will_judge,
                            o.session_id.as_deref().unwrap_or(&session_id),
                        );
                    }
                    // A run that failed on its work is kept on its row for the retry to escalate
                    // above, whether or not it was routed.
                    if terminal_write_won
                        && crate::models::route_advice::is_model_failure(
                            terminal_status,
                            o.exit_code,
                            &o.stdout,
                            gate_outcome.as_ref(),
                        )
                    {
                        crate::models::route_advice::record_failure(&pool, id).await;
                    }
                    // Taken before `gate_outcome` is consumed by the feed `match` below.
                    let gate_failed_exit = match &gate_outcome {
                        Some(crate::gate::GateOutcome::Failed { exit_code, .. }) => {
                            Some(*exit_code)
                        }
                        _ => None,
                    };
                    // A progress deadline kills the CLI before it can report what it spent, so the
                    // write above just recorded that NULL as final; the cost is approximated from the
                    // duration below. Inside the won-the-race guard: a lost CAS means another
                    // terminator owns the row.
                    if terminal_status == "timed_out" && terminal_write_won {
                        // The agent was killed and will never collect what it queued, so its
                        // unstarted vcs requests go with it. Best-effort.
                        if let Err(error) = crate::execution::vcs::cancel_for_run(&pool, id).await {
                            tracing::warn!(
                                run_id = id,
                                %error,
                                "could not cancel the timed-out run's queued vcs requests"
                            );
                        }
                        record_time_approx_cost(&pool, id).await;
                    }
                    // A failed run's unstarted vcs requests are cancelled too, so work nobody looked
                    // at never reaches master; only for the write that won, never for `completed`.
                    // Its branch stays, so a human can still land it deliberately.
                    if terminal_status == "failed"
                        && terminal_write_won
                        && let Err(error) = crate::execution::vcs::cancel_for_run(&pool, id).await
                    {
                        tracing::warn!(
                            run_id = id,
                            %error,
                            "could not cancel the failed run's queued vcs requests"
                        );
                    }
                    // The feed row announces this run *finished* — only true if this write won the
                    // CAS race: 0 rows means a concurrent terminator got there first, and announcing
                    // anyway would announce a completion the runs table denies.
                    if terminal_status == "completed" && terminal_write_won {
                        match gate_outcome {
                            Some(crate::gate::GateOutcome::Failed { exit_code, .. }) => {
                                let _ = crate::feed::append(
                                    &pool,
                                    feed_project_id.as_deref(),
                                    "worktree_gate_failed",
                                    &format!("worktree gate failed with exit code {exit_code}"),
                                    Some(id),
                                    Some(&crate::feed::run_subject(&pool, id).await),
                                )
                                .await;
                            }
                            Some(crate::gate::GateOutcome::Errored { reason }) => {
                                let kind = super::transient::feed_kind_for(
                                    "worktree_gate_failed",
                                    &reason,
                                );
                                let summary = format!("worktree gate errored: {reason}");
                                let subject = crate::feed::run_subject(&pool, id).await;
                                let _ = super::transient::retry_transient(|| {
                                    crate::feed::append(
                                        &pool,
                                        feed_project_id.as_deref(),
                                        kind,
                                        &summary,
                                        Some(id),
                                        Some(&subject),
                                    )
                                })
                                .await;
                            }
                            Some(crate::gate::GateOutcome::Passed) | None => {
                                if let Some((kind, summary)) = completion_feed.as_ref() {
                                    let _ = crate::feed::append(
                                        &pool,
                                        feed_project_id.as_deref(),
                                        kind,
                                        summary,
                                        Some(id),
                                        Some(&crate::feed::run_subject(&pool, id).await),
                                    )
                                    .await;
                                }
                            }
                        }
                        // Said after the completion row above, not instead of it. See
                        // `proposals::unconsumed_grant` for the two runs that produced this.
                        if let Ok(Some((tool_name, proposal_id))) =
                            crate::proposals::unconsumed_grant(&pool, id).await
                        {
                            let _ = crate::feed::append(
                                &pool,
                                feed_project_id.as_deref(),
                                "resume_did_not_act",
                                &format!(
                                    "resumed for the {tool_name} action approved in proposal \
                                     #{proposal_id}, and finished without attempting it"
                                ),
                                Some(id),
                                Some(&crate::feed::run_subject(&pool, id).await),
                            )
                            .await;
                        }
                    }
                    if terminal_write_won {
                        Box::pin(spawn_handoff_if_needed(
                            handoff_state.clone(),
                            runner.clone(),
                            id,
                            project_id.clone(),
                            spawn_cwd.clone(),
                            permission,
                            completion_feed.clone(),
                            gate_config.clone(),
                            max_attempts,
                            tool_policy,
                            run_timeout,
                            progress_timeout,
                            classifier_governs_tools,
                            model.clone(),
                            effort.clone(),
                            max_turns,
                        ))
                        .await;
                    }
                    // A refused hop (`handoff::refuse_handoff`) turned this row from `completed`
                    // into `failed` after the terminal write, so what follows reads the row, not
                    // the status this arm wrote: a run whose task did not finish gets no verify
                    // wake and no gate-failed correction.
                    let terminal_status = if terminal_status == "completed" && terminal_write_won {
                        match sqlx::query_scalar::<_, String>(
                            "SELECT status FROM runs WHERE id = ?",
                        )
                        .bind(id)
                        .fetch_one(&pool)
                        .await
                        {
                            Ok(status) if status == "failed" => "failed",
                            _ => terminal_status,
                        }
                    } else {
                        terminal_status
                    };

                    // A handed-off run starts a chain that is still live, so sweep only after the
                    // handoff has had the chance to link its successor. A run that asked for a
                    // verification and ended before its verdict opens a wake, and the judge-side work
                    // below is deferred to the wake's outcome.
                    let wake_open = terminal_status == "completed"
                        && terminal_write_won
                        && crate::execution::runs::verify_wake::open_for_exit(&handoff_state, id)
                            .await;
                    if terminal_write_won
                        && !wake_open
                        && let Err(error) = crate::brief::sweep(&pool).await
                    {
                        tracing::warn!(%error, run_id = id, "briefing credit not recorded");
                    }

                    // Judged from the row the terminal write just put there, so it is gated on the
                    // same CAS: losing the race means the numbers in `runs` belong to whoever won,
                    // and reading them here would count another attempt's spending as this one's.
                    // Last inline work on this arm, after the handoff (`successor_run_id` tells
                    // `ContextSwelling` it happened): a panic here skips the supervisor's recovery,
                    // which matches nothing once `completed` is written.
                    if terminal_write_won
                        && !wake_open
                        && let Err(error) = crate::token_efficiency::observe_run(&pool, id).await
                    {
                        // Warned rather than swallowed, like every other best-effort call on this
                        // arm.
                        tracing::warn!(%error, run_id = id, "token efficiency not observed");
                    }
                    // Detached, after the handoff, so a run that handed off reads its
                    // `successor_run_id` and two agents never share a tree. Only for a gate that
                    // FAILED: `errored` is a gate that did not run.
                    if terminal_status == "completed"
                        && terminal_write_won
                        && !wake_open
                        && let Some(exit_code) = gate_failed_exit
                    {
                        tokio::spawn(crate::judge::correction::after_gate_failed(
                            handoff_state.clone(),
                            id,
                            exit_code,
                        ));
                    }
                    // Last, so a continuation never starts while this arm is still working on the
                    // run: a ticket that finished before its run did is delivered now.
                    if wake_open {
                        tokio::spawn(crate::execution::runs::verify_wake::deliver_ready(
                            handoff_state.clone(),
                            id,
                        ));
                    }
                    // A verify-wake continuation the hook refused tool calls tells someone what it
                    // may have left undone: nothing reads its final message.
                    if terminal_write_won {
                        crate::execution::runs::verify_wake::surface_undone(
                            &handoff_state,
                            id,
                            &o.stdout,
                        )
                        .await;
                    }
                    break;
                }
                Ok(Err(e)) => {
                    // A launch failure means the CLI never ran — no work happened — so retrying
                    // cannot double-apply a mutation. A permanent launch error (Windows
                    // 206/267) cannot be cured by another try.
                    let permanent = is_permanent_launch_error(&e)
                        || super::transient::is_permanent_launch_error(&e.to_string());
                    if attempt < max_attempts && !permanent {
                        let _ = crate::feed::append(
                            &pool,
                            feed_project_id.as_deref(),
                            "run_retry",
                            &format!("run {id} attempt {attempt} failed to launch, retrying: {e}"),
                            Some(id),
                            Some(&crate::feed::run_subject(&pool, id).await),
                        )
                        .await;
                        attempt += 1;
                        let _ = sqlx::query("UPDATE runs SET attempt = ? WHERE id = ?")
                            .bind(attempt as i64)
                            .bind(id)
                            .execute(&pool)
                            .await;
                        continue;
                    }
                    let failed = sqlx::query(
                        "UPDATE runs SET status = 'failed', stderr = ?, completed_at = ?, attempt = ? WHERE id = ? AND status = 'running'",
                    )
                    .bind(e.to_string())
                    .bind(&completed_at)
                    .bind(attempt as i64)
                    .bind(id)
                    .execute(&pool)
                    .await;
                    crate::transition::run_ended(&pool, &failed, id, "failed").await;
                    warn_on_terminal_write_err(&failed, id, "failed");
                    // The CLI never ran on any attempt: infrastructure, not the model's work.
                    if matches!(&failed, Ok(result) if result.rows_affected() == 1)
                        && let Some((decision_id, router)) = &route_decision
                    {
                        crate::models::route_advice::report_detached(
                            std::sync::Arc::clone(router),
                            decision_id.clone(),
                            crate::models::route_advice::Outcome::Error,
                        );
                    }
                    // Same principle as the completion feed row above: this announces the run's
                    // terminal outcome, so it must only fire when this write actually won the race.
                    if max_attempts > 1
                        && matches!(&failed, Ok(result) if result.rows_affected() == 1)
                    {
                        let _ = crate::feed::append(
                            &pool,
                            feed_project_id.as_deref(),
                            "run_failed_final",
                            &format!("run {id} failed after {attempt} attempts"),
                            Some(id),
                            Some(&crate::feed::run_subject(&pool, id).await),
                        )
                        .await;
                    }
                    break;
                }
                Err(_elapsed) => {
                    // The wall clock dropped the run future, so there is no `RunOutcome` to read —
                    // no stdout, no usage, no session id.
                    let seen = transcript
                        .lock()
                        .map(|shared| shared.clone())
                        .unwrap_or_default();
                    let context_fill = observed_context_fill(&context_fill, &seen);
                    // Off the partial transcript, which is the whole record of this run and the one
                    // most worth reading afterwards. `compacted` cannot be known from it, so it is
                    // not written.
                    let context_peak = peak_of(&seen);
                    let tools_used = tools_of(&seen);
                    append_run_events(&pool, id, &seen).await;
                    super::context_given::record(&pool, id, &seen).await;
                    // A timeout is not a launch failure — retrying would likely time out again.
                    let (seen_col, seen_ref) = {
                        let store = if seen.len() >= nucleos_base::blob_store::BLOB_THRESHOLD_BYTES
                        {
                            super::run_output::store_for(&pool).await
                        } else {
                            None
                        };
                        super::run_output::prepare(store.as_ref(), id, "stdout", &seen)
                    };
                    let timed_out = sqlx::query(
                        "UPDATE runs SET status = 'timed_out', stdout = ?, stdout_ref = ?, context_fill = ?, context_peak = ?, tools_used = ?, completed_at = ?, attempt = ?, model = CASE WHEN harness_profile IS NULL THEN model ELSE COALESCE(model, ?) END WHERE id = ? AND status = 'running'",
                    )
                    .bind(&seen_col)
                    .bind(&seen_ref)
                    .bind(context_fill)
                    .bind(context_peak)
                    .bind(&tools_used)
                    .bind(&completed_at)
                    .bind(attempt as i64)
                    .bind(crate::execution::runner::model_from_stream(&seen))
                    .bind(id)
                    .execute(&pool)
                    .await;
                    crate::transition::run_ended(&pool, &timed_out, id, "timed_out").await;
                    warn_on_terminal_write_err(&timed_out, id, "timed_out");
                    if matches!(&timed_out, Ok(result) if result.rows_affected() == 1) {
                        // A deadline is not a verdict on the work, so the router hears `error`
                        // (`route_advice::outcome_at_run_end` argues it), first and detached, so
                        // nothing below can hold it up.
                        if let Some((decision_id, router)) = &route_decision {
                            crate::models::route_advice::report_detached(
                                std::sync::Arc::clone(router),
                                decision_id.clone(),
                                crate::models::route_advice::Outcome::Error,
                            );
                        }
                        // The run's unstarted vcs requests go with it, inside the won-the-race guard:
                        // another terminator may have chosen `awaiting_approval`
                        // (`pause_for_approval`), a run that RESUMES, and sweeping would cancel the
                        // merge it paused to have approved. Best-effort: a stale row is cancellable.
                        if let Err(error) = crate::execution::vcs::cancel_for_run(&pool, id).await {
                            tracing::warn!(
                                run_id = id,
                                %error,
                                "could not cancel the timed-out run's queued vcs requests"
                            );
                        }
                        // This is the run that reports no cost at all, so its spend has to be
                        // approximated from the duration the write above just made final.
                        record_time_approx_cost(&pool, id).await;
                        // No context handoff here: a deadline is a brake, and a successor would
                        // relaunch the work it just stopped (`handoff::ends_in_a_handoff`).
                    }
                    break;
                }
            }
        }
    });
}

/// The account slot a run holds until its task ends, and the engine it was picked for.
pub(in crate::execution::runs) struct HeldAccount {
    /// How many entries of the launch env the account added (so a re-pick can strip them).
    pub(in crate::execution::runs) env_len: usize,
    pub(in crate::execution::runs) engine: String,
    pub(in crate::execution::runs) reservation: crate::accounts::pool::Reservation,
}

/// Picks the run's account and records it. `Err(())` means the run was failed here because its
/// pinned account cannot take work: a pin is never replaced silently. Any other outcome without an
/// account launches as today.
pub(in crate::execution::runs) async fn account_for_launch(
    pool: &sqlx::SqlitePool,
    id: i64,
    resume_session_id: Option<&str>,
    env: Vec<(String, String)>,
    feed_project_id: Option<&str>,
) -> Result<(Option<HeldAccount>, Vec<(String, String)>), ()> {
    let accounts = crate::accounts::pool::PoolState::global();
    if accounts.view().candidates.is_empty() {
        return Ok((None, env));
    }
    // The router writes `runs.runner` when it decides; an unrouted run runs the active one.
    let engine: String =
        sqlx::query_scalar::<_, Option<String>>("SELECT runner FROM runs WHERE id = ?")
            .bind(id)
            .fetch_optional(pool)
            .await
            .ok()
            .flatten()
            .flatten()
            .unwrap_or_else(|| {
                crate::config::models_config_now()
                    .active_runner()
                    .to_owned()
            });
    let mut pick = crate::accounts::launch_chat::pick_for_run_launch(
        pool,
        &accounts,
        id,
        &engine,
        resume_session_id,
        chrono::Utc::now(),
    )
    .await;
    if let Some(decision) = pick.blocked.take() {
        use crate::accounts::choose::Decision;
        // A pinned account that cannot run, or a session stuck on an exhausted one, ends the run
        // with the reason. No candidate at all falls back to today's launch.
        let reason = match decision {
            Decision::PinnedBlocked { pinned, why, .. } => Some(format!(
                "the pinned account {} cannot take this run ({why:?})",
                pinned.as_str()
            )),
            Decision::SessionStuck { current, .. } => Some(format!(
                "the account {} holding this session is at its limit",
                current.as_str()
            )),
            _ => None,
        };
        if let Some(reason) = reason {
            let failed = sqlx::query(
                "UPDATE runs SET status = 'failed', stderr = ?, completed_at = ?, attempt = 1 WHERE id = ? AND status = 'running'",
            )
            .bind(&reason)
            .bind(chrono::Utc::now().to_rfc3339())
            .bind(id)
            .execute(pool)
            .await;
            crate::transition::run_ended(pool, &failed, id, "failed").await;
            warn_on_terminal_write_err(&failed, id, "failed");
            if matches!(&failed, Ok(result) if result.rows_affected() == 1) {
                let _ = crate::feed::append(
                    pool,
                    feed_project_id,
                    "run_failed_final",
                    &format!("run {id} could not start: {reason}"),
                    Some(id),
                    Some(&crate::feed::run_subject(pool, id).await),
                )
                .await;
            }
            return Err(());
        }
    }
    let (Some(account_id), Some(reservation)) = (pick.account_id.take(), pick.reservation.take())
    else {
        return Ok((None, env));
    };
    if let Err(error) = crate::accounts::store::record_run_account(pool, id, &account_id).await {
        tracing::warn!(run_id = id, %error, "could not record the account a run launched under");
    }
    let mut env = env;
    let added = std::mem::take(&mut pick.env);
    let env_len = added.len();
    env.extend(added);
    Ok((
        Some(HeldAccount {
            env_len,
            engine,
            reservation,
        }),
        env,
    ))
}

/// Retires a run that failed somewhere in worktree provisioning, and says so in the feed. The run
/// row would otherwise stay `running` with no task; compare-and-set so a cancel keeps the last word.
pub(super) async fn fail_provisioning(
    state: &AppState,
    id: i64,
    project_id: Option<&str>,
    summary: &str,
) {
    use super::transient::{feed_kind_for, retry_transient};
    let completed_at = chrono::Utc::now().to_rfc3339();
    // A burst of writers ("database is locked", "pool timed out") is ridden out with a short retry;
    // both statements are safe to repeat (compare-and-set, and an append that never landed).
    let failed = retry_transient(|| {
        sqlx::query(
            "UPDATE runs SET status = 'failed', completed_at = ? WHERE id = ? AND status = 'running'",
        )
        .bind(&completed_at)
        .bind(id)
        .execute(&state.pool)
    })
    .await;
    crate::transition::run_ended(&state.pool, &failed, id, "failed").await;
    warn_on_terminal_write_err(&failed, id, "failed");
    let subject = crate::feed::run_subject(&state.pool, id).await;
    // Still locked after the retries: that is the database being busy, not the worktree being
    // impossible, so it goes out as the held kind rather than a danger line.
    let kind = feed_kind_for("worktree_provision_failed", summary);
    let _ = retry_transient(|| {
        crate::feed::append(
            &state.pool,
            project_id,
            kind,
            summary,
            Some(id),
            Some(&subject),
        )
    })
    .await;
}

#[cfg(test)]
mod resolution_scope_tests {
    use super::may_be_resolution;

    #[test]
    fn a_steerable_run_never_does_the_resolution_lookup() {
        assert!(!may_be_resolution(true));
        assert!(may_be_resolution(false));
    }
}

#[cfg(test)]
mod wake_tests {
    use std::time::Duration;

    use crate::execution::runs::{finalize_termination, spawn_registered};

    async fn seed_running(pool: &sqlx::SqlitePool) -> i64 {
        sqlx::query(
            "INSERT INTO runs (prompt, status, mode, created_at)
             VALUES ('x', 'running', 'real', '2026-10-19T00:00:00Z')",
        )
        .execute(pool)
        .await
        .unwrap()
        .last_insert_rowid()
    }

    async fn status_of(pool: &sqlx::SqlitePool, id: i64) -> String {
        sqlx::query_scalar("SELECT status FROM runs WHERE id = ?")
            .bind(id)
            .fetch_one(pool)
            .await
            .unwrap()
    }

    /// A run body that returns normally wakes the runs topic. The wake bus is process-global, so
    /// the assertion is `>= 1`, never an exact delta.
    #[tokio::test]
    async fn wake_signal_runs_on_normal_end() {
        let state = crate::channels::testkit::state().await;
        let id = seed_running(&state.pool).await;
        let mut rx = nucleos_base::wake::subscribe(nucleos_base::wake::Topic::Runs);
        let before = *rx.borrow_and_update();

        spawn_registered(&state, id, async {});

        tokio::time::timeout(Duration::from_secs(60), rx.changed())
            .await
            .expect("the supervisor never signalled the normal end")
            .unwrap();
        assert!(rx.borrow().wrapping_sub(before) >= 1);
    }

    /// When the receiver wakes after a panic, the run already reads `failed`.
    #[tokio::test]
    async fn wake_signal_runs_after_a_panic_update() {
        let state = crate::channels::testkit::state().await;
        let id = seed_running(&state.pool).await;
        let mut rx = nucleos_base::wake::subscribe(nucleos_base::wake::Topic::Runs);
        rx.borrow_and_update();

        spawn_registered(&state, id, async { panic!("run body blew up") });

        // Poll until the row is terminal, then require a signal that is not older than the write.
        let deadline = std::time::Instant::now() + Duration::from_secs(60);
        while status_of(&state.pool, id).await != "failed" {
            assert!(std::time::Instant::now() < deadline, "the run never failed");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        tokio::time::timeout(Duration::from_secs(60), rx.changed())
            .await
            .expect("the supervisor never signalled the panic")
            .unwrap();
        assert_eq!(status_of(&state.pool, id).await, "failed");
    }

    /// A cancel is signalled by `finalize_termination`, which won the status write.
    #[tokio::test]
    async fn wake_signal_runs_on_cancel_via_finalize_termination() {
        let state = crate::channels::testkit::state().await;
        let id = seed_running(&state.pool).await;
        spawn_registered(&state, id, std::future::pending::<()>());
        let rx = nucleos_base::wake::subscribe(nucleos_base::wake::Topic::Runs);
        let before = *rx.borrow();

        assert!(finalize_termination(&state, id, "cancelled").await);

        assert!(rx.borrow().wrapping_sub(before) >= 1);
    }

    /// The bump never comes before the `UPDATE`: a receiver that wakes finds `cancelled`.
    #[tokio::test]
    async fn wake_signal_runs_not_before_the_cancel_update() {
        let state = crate::channels::testkit::state().await;
        let id = seed_running(&state.pool).await;
        spawn_registered(&state, id, std::future::pending::<()>());
        let mut rx = nucleos_base::wake::subscribe(nucleos_base::wake::Topic::Runs);
        rx.borrow_and_update();
        let pool = state.pool.clone();
        let watcher = tokio::spawn(async move {
            rx.changed().await.unwrap();
            status_of(&pool, id).await
        });

        assert!(finalize_termination(&state, id, "cancelled").await);

        let seen = tokio::time::timeout(Duration::from_secs(60), watcher)
            .await
            .expect("the watcher never woke")
            .unwrap();
        assert_eq!(seen, "cancelled");
    }

    use crate::task_claims::{Holder, HolderKind, testing};

    fn run_holder(id: i64) -> Holder {
        Holder {
            kind: HolderKind::Run,
            id: id.to_string(),
            worktree: "/w".into(),
        }
    }

    /// The claim's status reads back as `open`, or the test fails after the 60s hang guard.
    async fn wait_until_open(pool: &sqlx::SqlitePool, task: i64) {
        let deadline = std::time::Instant::now() + Duration::from_secs(60);
        while testing::state_of(pool, task).await.0 != "open" {
            assert!(
                std::time::Instant::now() < deadline,
                "the claim was never handed back"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    /// A body that writes `status` for its own run, as the real one does at its terminal writes.
    async fn body_ending_in(pool: sqlx::SqlitePool, id: i64, status: &'static str) {
        sqlx::query("UPDATE runs SET status = ? WHERE id = ?")
            .bind(status)
            .bind(id)
            .execute(&pool)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn task_claims_of_one_run_do_not_release_another() {
        let state = crate::channels::testkit::state().await;
        let (a, b) = (
            seed_running(&state.pool).await,
            seed_running(&state.pool).await,
        );
        let first = testing::claimed_by(&state.pool, &run_holder(a), "file:a.rs").await;
        let second = testing::claimed_by(&state.pool, &run_holder(b), "file:b.rs").await;

        crate::execution::runs::lifecycle::release_claims_of_run(&state.pool, a).await;

        assert_eq!(
            testing::state_of(&state.pool, first).await,
            ("open".to_owned(), None)
        );
        assert_eq!(
            testing::state_of(&state.pool, second).await,
            ("claimed".to_owned(), Some(b.to_string()))
        );
    }

    /// Reached through `spawn_registered`, which every real run goes through.
    #[tokio::test]
    async fn task_claims_go_back_when_the_body_ends_the_run() {
        for status in ["completed", "failed", "timed_out"] {
            let state = crate::channels::testkit::state().await;
            let id = seed_running(&state.pool).await;
            let task = testing::claimed_by(&state.pool, &run_holder(id), "file:core/a.rs").await;

            spawn_registered(&state, id, body_ending_in(state.pool.clone(), id, status));

            wait_until_open(&state.pool, task).await;
        }
    }

    #[tokio::test]
    async fn task_claims_go_back_when_the_body_panics() {
        let state = crate::channels::testkit::state().await;
        let id = seed_running(&state.pool).await;
        let task = testing::claimed_by(&state.pool, &run_holder(id), "file:core/a.rs").await;

        spawn_registered(&state, id, async { panic!("run body blew up") });

        wait_until_open(&state.pool, task).await;
        assert_eq!(status_of(&state.pool, id).await, "failed");
    }

    /// `awaiting_approval` is a run that resumes: it keeps what it claimed.
    #[tokio::test]
    async fn task_claims_stay_with_a_body_that_ends_in_a_pause() {
        let state = crate::channels::testkit::state().await;
        let id = seed_running(&state.pool).await;
        let task = testing::claimed_by(&state.pool, &run_holder(id), "file:core/a.rs").await;

        spawn_registered(
            &state,
            id,
            body_ending_in(state.pool.clone(), id, "awaiting_approval"),
        );

        // The supervisor finishes after the handle is released; give it a beat to (not) act.
        let deadline = std::time::Instant::now() + Duration::from_secs(60);
        while state
            .run_handles
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .contains_key(&id)
        {
            assert!(std::time::Instant::now() < deadline, "the run never ended");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert_eq!(testing::state_of(&state.pool, task).await.0, "claimed");
    }

    #[tokio::test]
    async fn task_claims_go_back_when_a_run_is_cancelled() {
        let state = crate::channels::testkit::state().await;
        let id = seed_running(&state.pool).await;
        let task = testing::claimed_by(&state.pool, &run_holder(id), "file:core/a.rs").await;
        spawn_registered(&state, id, std::future::pending::<()>());

        assert!(finalize_termination(&state, id, "cancelled").await);

        // Inline in `finalize_termination`: no waiting.
        assert_eq!(testing::state_of(&state.pool, task).await.0, "open");
    }

    #[tokio::test]
    async fn task_claims_stay_with_a_run_that_pauses_for_approval() {
        let state = crate::channels::testkit::state().await;
        let id = seed_running(&state.pool).await;
        let task = testing::claimed_by(&state.pool, &run_holder(id), "file:core/a.rs").await;
        spawn_registered(&state, id, std::future::pending::<()>());

        assert!(finalize_termination(&state, id, "awaiting_approval").await);

        assert_eq!(testing::state_of(&state.pool, task).await.0, "claimed");
    }
}
