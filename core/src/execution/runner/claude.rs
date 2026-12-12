//! The Claude CLI backend: `ClaudeCliRunner`.

use super::*;

pub struct ClaudeCliRunner {
    pub model: String,
    /// Where a job's `plan` stage runs, when an operator has named somewhere. `None` keeps `model`.
    pub plan_model: Option<String>,
    /// Where a job's `review` stage runs. `None` keeps `model`.
    pub review_model: Option<String>,
    /// Where the queue's conflict resolution runs ([`RESOLVE_STAGE`]). `None` keeps `model`.
    pub resolve_model: Option<String>,
    /// The effort a conflict resolution is launched with. `None` sends no `--effort`.
    pub resolve_effort: Option<String>,
}

/// Reads the next stdout line, giving up after `silence` without one.
///
/// Not while a tool call is open: that quiet is work in progress. `Err` carries the deadline that
/// expired.
#[cfg(test)]
pub(super) async fn next_line_unless_silent<R>(
    lines: &mut tokio::io::Lines<R>,
    silence: Option<Duration>,
    open_tools: &std::collections::HashSet<String>,
) -> Result<std::io::Result<Option<String>>, Duration>
where
    R: tokio::io::AsyncBufRead + Unpin,
{
    unless_silent(lines.next_line(), silence, open_tools, OPEN_TOOL_SILENCE).await
}

/// `next_line_unless_silent` with the open-tool deadline named, so a test can shrink it.
#[cfg(test)]
pub(super) async fn next_line_unless_silent_with<R>(
    lines: &mut tokio::io::Lines<R>,
    silence: Option<Duration>,
    open_tools: &std::collections::HashSet<String>,
    open_tool_silence: Duration,
) -> Result<std::io::Result<Option<String>>, Duration>
where
    R: tokio::io::AsyncBufRead + Unpin,
{
    unless_silent(lines.next_line(), silence, open_tools, open_tool_silence).await
}

/// How long an open tool call (a Bash, an Agent) may print nothing before the run is cut off.
///
/// Longer than the ordinary progress deadline and well above the child's own Bash ceiling
/// (`bash_timeout_env`), so a tool that honours its timeout never meets it.
pub(crate) const OPEN_TOOL_SILENCE: Duration = Duration::from_secs(30 * 60);

/// `read`, given up after `silence` unless a tool call is open — the rule of
/// `next_line_unless_silent`, for any read of the next line. With a tool open the deadline is
/// `open_tool_silence` instead, and only for a run that has a silence deadline at all.
pub(crate) async fn unless_silent<F, T>(
    read: F,
    silence: Option<Duration>,
    open_tools: &std::collections::HashSet<String>,
    open_tool_silence: Duration,
) -> Result<T, Duration>
where
    F: std::future::Future<Output = T>,
{
    let deadline = match silence {
        Some(deadline) if open_tools.is_empty() => deadline,
        Some(_) => open_tool_silence,
        None => return Ok(read.await),
    };
    tokio::time::timeout(deadline, read)
        .await
        .map_err(|_| deadline)
}

/// The stage name a conflict resolution is routed by. Not a job stage — no node carries it — but
/// the resolution is the daemon's own read-and-merge turn, and naming it lets the same
/// `model_for_stage` seam route it without a second mechanism.
pub const RESOLVE_STAGE: &str = "resolve";

/// How long stdout and stderr are still drained once the CLI process itself has exited.
///
/// EOF waits on every holder of the pipe, so a grandchild (a background shell, an MCP server) would
/// otherwise keep the read open after the CLI is gone.
const CHILD_EXIT_STDIO_GRACE: Duration = Duration::from_millis(1500);

/// The next stdout line, or `Ok(None)` once the stream is over — which is EOF, or the direct child
/// having exited `grace` ago, whichever comes first.
///
/// `child_exit` must be cancel safe (tokio's `Child::wait` is): a fresh one is passed on every call
/// and dropped unfinished when a line arrives first. Lines win ties.
async fn next_line_until_exit_grace<R, E>(
    lines: &mut tokio::io::Lines<R>,
    child_exit: E,
    exited_at: &mut Option<tokio::time::Instant>,
    grace: Duration,
) -> std::io::Result<Option<String>>
where
    R: tokio::io::AsyncBufRead + Unpin,
    E: std::future::Future,
{
    if exited_at.is_none() {
        tokio::select! {
            biased;
            line = lines.next_line() => return line,
            _ = child_exit => *exited_at = Some(tokio::time::Instant::now()),
        }
    }
    let deadline = (*exited_at).expect("set above") + grace;
    match tokio::time::timeout_at(deadline, lines.next_line()).await {
        Ok(line) => line,
        // Treated as EOF: the CLI has gone, and nothing it wrote can still be on the way.
        Err(_) => Ok(None),
    }
}

/// The variable a run's daemon key arrives in on `RunRequest::env` (`runs::run_env`).
const DAEMON_TOKEN_VAR: &str = "NUCLEOS_DAEMON_TOKEN";

/// The request's environment without the daemon key, and the key. Case-insensitive like agy's
/// filter, because Windows reads environment names that way. An empty key is no key.
pub(crate) fn split_daemon_token(
    env: &[(String, String)],
) -> (Vec<&(String, String)>, Option<&str>) {
    let mut token = None;
    let mut rest = Vec::with_capacity(env.len());
    for entry in env {
        if entry.0.eq_ignore_ascii_case(DAEMON_TOKEN_VAR) {
            if !entry.1.is_empty() {
                token = Some(entry.1.as_str());
            }
        } else if entry
            .0
            .eq_ignore_ascii_case(crate::daemon_client::TOKEN_FILE_VAR)
        {
            // Only the path this runner writes may name a key file.
        } else {
            rest.push(entry);
        }
    }
    (rest, token)
}

/// One run's daemon key, on disk for as long as the run's CLI lives; removed on drop.
///
/// Per-user temp directory, fresh-UUID name, `create_new` (a planted file is refused, not reused),
/// `0600` off Windows; outside every worktree, so it can never be committed.
pub(crate) struct RunTokenFile {
    pub(crate) path: PathBuf,
}

impl RunTokenFile {
    pub(crate) fn write(token: &str) -> std::io::Result<Self> {
        let path = std::env::temp_dir().join(format!(
            "nucleos-run-token-{}-{}",
            std::process::id(),
            crate::auth::generate_uuid_v4()
        ));
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options.open(&path)?;
        // Owned from here on, so a failed write still removes what it created.
        let staged = Self { path };
        std::io::Write::write_all(&mut file, token.as_bytes())?;
        Ok(staged)
    }
}

impl Drop for RunTokenFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

/// The session id a run starts with: the caller's, else the resumed one.
fn initial_session_id(request: &RunRequest) -> Option<String> {
    request
        .session_id
        .clone()
        .or_else(|| request.resume_session_id.clone())
}

#[async_trait]
impl CommandRunner for ClaudeCliRunner {
    /// Only `plan` and `review` are routable: both are read-mostly turns with short output.
    /// `implement` is the turn that writes the code, and answering `Some(_)` for it would move real
    /// work onto whatever a config file happens to name. An unnamed stage is every non-job run.
    fn model_for_stage(&self, stage: Option<&str>) -> Option<String> {
        match stage {
            Some("plan") => self.plan_model.clone(),
            Some("review") => self.review_model.clone(),
            Some(RESOLVE_STAGE) => self.resolve_model.clone(),
            _ => None,
        }
    }

    /// Only the resolution carries a configured effort; every other stage keeps the CLI default.
    fn effort_for_stage(&self, stage: Option<&str>) -> Option<String> {
        match stage {
            Some(RESOLVE_STAGE) => self.resolve_effort.clone(),
            _ => None,
        }
    }

    /// The one runner that authors a prompt this daemon can price, because it is the one whose
    /// argument vector `cli_args` builds. See the trait's default for why nobody else answers.
    fn authored_prompt(
        &self,
        request: &RunRequest,
    ) -> Option<crate::prompt_budget::AuthoredPrompt> {
        Some(authored_prompt(request))
    }

    /// `cli_args` writes the ceiling as `--max-budget-usd`, and the CLI stops itself at it.
    fn honours_max_budget(&self) -> bool {
        true
    }

    /// The stream loop below fires `request_tx` on the CLI's `system/init` line.
    fn reports_model_request(&self) -> bool {
        true
    }

    async fn run_prompt(
        &self,
        request: RunRequest,
        session_tx: UnboundedSender<String>,
        transcript: std::sync::Arc<std::sync::Mutex<String>>,
    ) -> std::io::Result<RunOutcome> {
        self.run_prompt_with_context_fill(
            request,
            session_tx,
            transcript,
            std::sync::Arc::new(std::sync::Mutex::new(None)),
        )
        .await
    }

    async fn run_prompt_with_context_fill(
        &self,
        request: RunRequest,
        session_tx: UnboundedSender<String>,
        transcript: std::sync::Arc<std::sync::Mutex<String>>,
        context_fill: std::sync::Arc<std::sync::Mutex<Option<i64>>>,
    ) -> std::io::Result<RunOutcome> {
        // Nobody listening for turns, which is every caller but a conversation keeping its process.
        self.run_prompt_with_turns(request, session_tx, transcript, context_fill, None)
            .await
    }

    async fn run_prompt_with_turns(
        &self,
        request: RunRequest,
        session_tx: UnboundedSender<String>,
        transcript: std::sync::Arc<std::sync::Mutex<String>>,
        context_fill: std::sync::Arc<std::sync::Mutex<Option<i64>>>,
        turn_events: Option<UnboundedSender<TurnEvent>>,
    ) -> std::io::Result<RunOutcome> {
        use crate::execution::runs::limit_brake;
        // The exec gate: every claude process start passes it. No installed pool = fail open.
        let Some(pool) = limit_brake::installed_pool() else {
            return self
                .exec_cli(request, session_tx, transcript, context_fill, turn_events)
                .await;
        };
        let settings = crate::accounts::settings::current();
        let limits = limit_brake::Limits {
            max_per_hour: settings.max_claude_runs_per_hour,
            max_per_day: settings.max_claude_runs_per_day,
        };
        let admitted = limit_brake::admit(&pool, chrono::Utc::now(), "claude", limits)
            .await
            .map_err(std::io::Error::other)?;
        // Dropped mid-way (wall-clock timeout, cancel, abort), the guard records `error`.
        let guard = admitted.map(|id| limit_brake::LaunchGuard::new(pool.clone(), id));
        let result = self
            .exec_cli(request, session_tx, transcript, context_fill, turn_events)
            .await;
        if let Some(guard) = guard {
            guard.finish(outcome_errored(&result)).await;
        }
        result
    }
}

/// Whether an exec counts as errored in the launch ledger: it never ran, exited non-zero, or ended
/// on the plan's usage limit.
fn outcome_errored(result: &std::io::Result<RunOutcome>) -> bool {
    match result {
        Err(_) => true,
        Ok(outcome) => {
            outcome.exit_code != 0
                || usage_limit_reset(&outcome.stdout, chrono::Utc::now()).is_some()
        }
    }
}

impl ClaudeCliRunner {
    /// The CLI process itself, without the exec gate.
    async fn exec_cli(
        &self,
        mut request: RunRequest,
        session_tx: UnboundedSender<String>,
        transcript: std::sync::Arc<std::sync::Mutex<String>>,
        context_fill: std::sync::Arc<std::sync::Mutex<Option<i64>>>,
        turn_events: Option<UnboundedSender<TurnEvent>>,
    ) -> std::io::Result<RunOutcome> {
        // The Claude Code CLI binary. Overridable via `NUCLEOS_CLAUDE_BIN` because on Windows the
        // npm-installed `claude` is a `.cmd` shim that Rust's `Command` can't spawn by name — the
        // daemon points this at the real `claude.exe`. Defaults to `claude` where it's on PATH.
        let claude_bin =
            std::env::var("NUCLEOS_CLAUDE_BIN").unwrap_or_else(|_| "claude".to_string());
        let mut cmd = Command::new(&claude_bin);
        // Lean for every automated launch, not for owner-typed turns (same marker as the brake).
        let lean = lean_for_launch(crate::accounts::settings::current().lean_claude_runs);
        cmd.args(cli_args_with(&request, &self.model, lean));
        // Before `request.env` and not after, so an explicit entry still wins. That is what a test
        // needs to force a window the CLI would otherwise clamp away, and it costs nothing here:
        // no caller sets both.
        if let Some((name, value)) = window_env(&request) {
            cmd.env(name, value);
        }
        // Read now, while `request.messages` is still there to be asked about: the steering task
        // takes it once the process is running.
        if !request.background_tasks {
            for (name, value) in bash_timeout_env() {
                cmd.env(name, value);
            }
        }
        let background_off = background_env(&request);
        if let Some((name, value)) = background_off {
            cmd.env(name, value);
        }
        if super::auth_watch::inherited_key_to_strip(
            super::auth_watch::has_subscription_login(),
            request
                .env
                .iter()
                .any(|(k, _)| k.as_str() == "ANTHROPIC_API_KEY"),
        ) {
            cmd.env_remove("ANTHROPIC_API_KEY");
        }
        // The run's daemon key never enters the CLI's environment, from the request or inherited:
        // every shell command the agent runs inherits that environment, and `echo $VAR` is a
        // `read-local` action. The key goes to a per-run file instead, and the CLI gets only its
        // path, which the hook and the MCP server read (`ask_daemon.py`'s `run_token`,
        // `DaemonClient::from_env`). Written before the spawn, so a failure to write is the `Err`
        // that means the CLI never ran; held until the CLI has been reaped.
        let (child_env, daemon_token) = split_daemon_token(&request.env);
        let token_file = match daemon_token {
            Some(token) => Some(RunTokenFile::write(token)?),
            None => None,
        };
        cmd.env_remove(DAEMON_TOKEN_VAR);
        cmd.env_remove(crate::daemon_client::TOKEN_FILE_VAR);
        for (k, v) in child_env {
            cmd.env(k, v);
        }
        if let Some(file) = &token_file {
            cmd.env(crate::daemon_client::TOKEN_FILE_VAR, &file.path);
        }
        if let Some(dir) = &request.cwd {
            cmd.current_dir(dir);
        }
        // Always piped: the prompt travels on stdin, never argv (`os error 206` on Windows). A run
        // that did not opt in to steering gets its stdin closed right after the prompt is written,
        // so there is still no channel for a second author to arrive on, which is the property the
        // email pillar's triage runs depend on.
        cmd.stdin(Stdio::piped());
        cmd.stdout(Stdio::piped());
        cmd.stderr(Stdio::piped());
        // kill_on_drop turns an aborted awaiting-task (cancel/timeout) into the OS `claude`
        // process actually dying. Direct child only; the tree is the `TreeKiller`'s job.
        cmd.kill_on_drop(true);

        // The ONLY `?` from here on. Everything below turns a failure into a failed RunOutcome
        // instead of an `Err`, because `runs::spawn_run` reads `Err` as "the CLI never ran, so a
        // retry cannot double-apply a mutation". A non-UTF-8 byte on stdout or a broken pipe used
        // to share that type with a spawn failure, so a run that had already worked for minutes
        // inside a worktree — and committed — was re-run from the top.
        // The sandbox door also makes the child lead its own process group, so off Windows the
        // `TreeKiller` kills a GROUP.
        let crate::sandbox::Contained { killer, child } = super::request::start_cli(cmd, &request)?;
        // Re-bound child first, killer second: locals drop in reverse declaration order, and the
        // pattern above declares them the other way round.
        let mut child = child;
        use crate::sandbox::ChildStdio as _;
        let mut tree_killer: Option<TreeKiller> = killer;

        // Dropped BEFORE `child` (reverse declaration order), which is what keeps this sound: tokio
        // holds the process handle for as long as `child` lives, and Windows will not reuse a pid
        // while a handle to it is open. So an armed killer always names the process we spawned.
        // `kill_on_drop` alone orphans the CLI's own tools (bash, cargo, git), which keep file locks
        // in the worktree; the killer takes the whole tree.
        // Registered after the killer so it drops first; lets the liveness sweep ask the OS about it.
        let _cli_pid = super::cli_pids::register(&request.env, child.id());

        // A process meant to outlive its TURN must not outlive the DAEMON.
        // `TreeKiller` only runs on drop; a hard-killed daemon runs no destructor. `KEPT_ALIVE` is a
        // `Litter`, so the kernel takes the whole tree down with this process. Every run is enrolled.
        // Adopted AFTER the sandbox door made the `TreeKiller`, so Windows may refuse (the child
        // already sits in the killer's job); surface it rather than leave a silent leak.
        if let Some(pid) = child.id()
            && !KEPT_ALIVE.adopt(pid)
        {
            tracing::warn!(pid, "CLI not held by the kill-on-close litter");
        }

        // A steerable run's turns are written in their OWN task, concurrently with the stdout loop
        // below, for the same reason stderr is drained in one: a turn written while the CLI is
        // mid-answer must not stop anything reading what it is saying.
        // The task owns the writer, so its end closes the CLI's stdin: it ends after the opening
        // turn with no channel, or when the sender is dropped or the abort below reaps it.
        let mut steering_task;
        if !request.steerable {
            // Plain-text prompt, then EOF. In its own task so a prompt larger than the pipe buffer
            // cannot block the stdout loop; dropping the writer at the end of the task is the EOF.
            let mut stdin = child.take_stdin().expect("stdin piped above");
            let prompt = request.prompt.clone();
            steering_task = Some(tokio::spawn(async move {
                let _ = stdin.write_all(prompt.as_bytes()).await;
            }));
        } else {
            let mut stdin = child
                .take_stdin()
                .expect("stdin piped above when steerable");
            let opening = user_message_line(&request.prompt, &request.images);
            // A process started ahead of its first message (a conversation opened in the window):
            // nothing to say yet, so no opening line is written and the CLI waits on its stdin for
            // the first turn to arrive down `messages`.
            let warmed = request.prompt.is_empty() && request.images.is_empty();
            let mut messages = request.messages.take();
            steering_task = Some(tokio::spawn(async move {
                // `ChildStdin` writes straight to the OS pipe, so a completed `write_all` has
                // already been handed over — there is no buffer left to flush. A failed one means
                // the CLI is gone, which the exit code and stderr below already report; there is
                // nothing this task could add and nobody awaiting it to tell.
                if !warmed && stdin.write_all(opening.as_bytes()).await.is_err() {
                    return;
                }
                let Some(messages) = messages.as_mut() else {
                    return;
                };
                while let Some(turn) = messages.recv().await {
                    // Each turn carries its own pictures. An interrupt is not a turn: it is one
                    // control line and carries no text.
                    let line = if turn.interrupt {
                        interrupt_line()
                    } else if let Some(task) = &turn.stop_task {
                        stop_task_line(task)
                    } else {
                        user_message_line(&turn.text, &turn.images)
                    };
                    if stdin.write_all(line.as_bytes()).await.is_err() {
                        return;
                    }
                }
            }));
        }

        let stdout = child.take_stdout().expect("stdout piped above");
        let stderr = child.take_stderr().expect("stderr piped above");

        // Drain stderr in a *concurrent* task — reading only stdout while the child writes stderr would
        // deadlock the moment the OS stderr pipe buffer fills. Read chunk by chunk into a shared
        // buffer: a grandchild can hold stderr open, and an abandoned task must keep what it read.
        let stderr_buf = std::sync::Arc::new(std::sync::Mutex::new(Vec::<u8>::new()));
        let mut stderr_task = tokio::spawn({
            let stderr_buf = stderr_buf.clone();
            async move {
                let mut reader = stderr;
                let mut chunk = [0u8; 8192];
                loop {
                    match reader.read(&mut chunk).await {
                        Ok(0) | Err(_) => break,
                        Ok(n) => {
                            if let Ok(mut buf) = stderr_buf.lock() {
                                buf.extend_from_slice(&chunk[..n]);
                            }
                        }
                    }
                }
            }
        });

        let mut lines = BufReader::new(stdout).lines();
        let mut stdout_acc = String::new();
        let mut session_id = initial_session_id(&request);
        let mut cli_session_seen = false;
        let mut cost_usd: Option<f64> = None;
        // Where one answer ends and the next begins. Held across the whole stream because that is
        // the only place the running total lives.
        let mut splitter = TurnSplitter::new();
        let mut usage = RunUsage::default();
        let mut turn_ended = false;
        let mut running_context_fill: Option<i64> = None;
        let mut compacted = false;

        let mut post_launch_error: Option<std::io::Error> = None;
        let mut policy_violation: Option<String> = None;
        let mut init_seen = false;
        // Taken out of the request so the first `init` can consume it: one signal at most, and a
        // stream that ends before any `init` drops it unsent.
        let mut request_tx = request.request_tx.take();
        let mut progress_timeout_elapsed: Option<Duration> = None;
        let mut turns = TurnCounter::default();
        let mut turns_exceeded: Option<i64> = None;
        // Tool calls the CLI has started and not yet answered. While any is open the stream is
        // quiet because a tool is working, not because the run stalled.
        let mut open_tools = std::collections::HashSet::new();
        // When the CLI itself was seen to exit. From then on stdout is only drained, for at most
        // `CHILD_EXIT_STDIO_GRACE`: a grandchild that inherited the pipe can hold it open forever.
        let mut child_exited_at: Option<tokio::time::Instant> = None;

        loop {
            let read = next_line_until_exit_grace(
                &mut lines,
                child.wait(),
                &mut child_exited_at,
                CHILD_EXIT_STDIO_GRACE,
            );
            let next_line = match unless_silent(
                read,
                request.progress_timeout,
                &open_tools,
                OPEN_TOOL_SILENCE,
            )
            .await
            {
                Ok(result) => result,
                Err(deadline) => {
                    progress_timeout_elapsed = Some(deadline);
                    break;
                }
            };
            let line = match next_line {
                Ok(Some(line)) => line,
                Ok(None) => break,
                Err(error) => {
                    post_launch_error = Some(error);
                    break;
                }
            };
            stdout_acc.push_str(&line);
            stdout_acc.push('\n');
            track_open_tools(&line, &mut open_tools);
            // Mirrored as it arrives, not at the end: the end is exactly what a wall-clock timeout
            // never reaches. A poisoned lock would mean another thread panicked mid-write, which
            // says nothing about this run — keep going rather than take the run down with it.
            if let Ok(mut shared) = transcript.lock() {
                shared.push_str(&line);
                shared.push('\n');
            }
            running_context_fill = context_fill_from_line(&line, running_context_fill);
            if let Ok(mut shared) = context_fill.lock() {
                *shared = running_context_fill;
            }
            // Read on every line and NOT only near the end: the CLI decides to compact before it
            // answers. A run cut short here — a timeout, a turn ceiling — has still had its context
            // summarised, and the record should say so.
            compacted = compacted_from_line(&line, compacted);
            // After the line is accumulated and mirrored, never before: a run stopped here still has
            // to leave the transcript of the turn that stopped it, or the evidence for why it was
            // stopped is the one thing missing from the record.
            turns.line(&line);
            if over_turn_ceiling(turns.count(), request.max_turns) {
                turns_exceeded = Some(turns.count());
                break;
            }
            if let Ok(v) = serde_json::from_str::<serde_json::Value>(&line) {
                if !cli_session_seen && let Some(sid) = v.get("session_id").and_then(|x| x.as_str())
                {
                    cli_session_seen = true;
                    session_id = Some(sid.to_string());
                    // Best-effort: the receiver may already be gone if the run was cancelled.
                    let _ = session_tx.send(sid.to_string());
                }
                if v.get("type").and_then(|x| x.as_str()) == Some("system")
                    && v.get("subtype").and_then(|x| x.as_str()) == Some("init")
                {
                    init_seen = true;
                    // The earliest point a model request may be in flight — not `session_id`
                    // above, which a `hook_started` line can carry before any request. Sent before
                    // the policy check, since a run stopped by it may already have asked.
                    // Best-effort: the watcher may be gone.
                    if let Some(request_tx) = request_tx.take() {
                        let _ = request_tx.send(());
                    }
                    if let Some(source) = super::auth_watch::api_key_source(&v) {
                        super::auth_watch::report(super::auth_watch::AuthSignal::Source(
                            source.to_string(),
                        ));
                    }
                    let advertised = advertised_tools_from_init(&v);
                    if let Some(reason) =
                        advertised_tools_violate(request.tool_policy, advertised.as_deref())
                    {
                        policy_violation = Some(reason);
                        break;
                    }
                }
                // Every `result` is the end of a TURN, which is the same thing as the end of the
                // process only while a process serves one. `TurnSplitter` is where that distinction
                // is written down — the cost a result carries is a running total and the counts
                // beside it are not — so it is read here even when nobody is listening for turns,
                // rather than kept as a second account that can drift from this one.
                // `cost_usd` stays the process's whole bill; `usage` the turn that ended last.
                for event in splitter.line(line.clone()) {
                    if let TurnEvent::Ended(turn) = &event {
                        // A turn that ended has no tool call left running, whatever it opened.
                        open_tools.clear();
                        turn_ended = true;
                        // `line` is the `result` that ended the turn, which is all the 429 test reads.
                        let reset = usage_limit_reset(&line, chrono::Utc::now());
                        let rate_limited = failed_on_rate_limit(&line) || reset.is_some();
                        super::auth_watch::report(super::auth_watch::AuthSignal::TurnEnded {
                            rate_limited,
                        });
                        // A plan-limit end ("You've hit your 5-hour limit · resets ...") pauses every
                        // claude launch until its reset; the watch persists it and the gate in
                        // `create_run_with_policy` refuses with "try later".
                        if let Some(until) = crate::execution::runs::limit_brake::pause_until(
                            &line,
                            chrono::Utc::now(),
                        ) {
                            super::auth_watch::report(
                                super::auth_watch::AuthSignal::UsageLimited { until },
                            );
                        } else if !rate_limited
                            && serde_json::from_str::<serde_json::Value>(line.trim())
                                .ok()
                                .and_then(|event| event.get("is_error").and_then(|f| f.as_bool()))
                                != Some(true)
                        {
                            // A turn that succeeded proves the limit is over, so a pause set on a
                            // guessed reset does not outlive it.
                            super::auth_watch::report(super::auth_watch::AuthSignal::UsageOk);
                        }
                        // A pooled account that hit its limit mid-session is marked exhausted, so
                        // the next pick skips it; the reset is the CLI's when it named one.
                        if rate_limited
                            && let (Some(engine), _) = super::fold::events_of(&line)
                            && let Some(account) = crate::accounts::account_of(&request.env)
                        {
                            super::auth_watch::report(
                                super::auth_watch::AuthSignal::AccountLimited {
                                    engine,
                                    account: account.to_owned(),
                                    resets_at: reset.flatten(),
                                },
                            );
                        }
                        usage = turn.usage;
                        if turn.cost_usd.is_some() {
                            cost_usd = Some(splitter.spent());
                        }
                    }
                    // Best-effort, like `session_tx` above it: a listener that has gone away is a
                    // conversation that stopped caring, and this stream has a process to keep
                    // draining either way.
                    if let Some(turn_events) = &turn_events {
                        let _ = turn_events.send(event);
                    }
                }
            }
        }

        // Only once the stream has ENDED ON ITS OWN can absence of an `init` be read as the CLI
        // never having sent one. A progress timeout or a mid-stream read error means we stopped
        // listening, not that the event was never coming, and asserting otherwise would swap a true
        // diagnosis for a false one.
        if policy_violation.is_none()
            && progress_timeout_elapsed.is_none()
            && post_launch_error.is_none()
        {
            policy_violation = policy_unverified_after_stream(request.tool_policy, init_seen);
        }

        // A stdout read error stops this loop listening, and nothing else ever will: the CLI may be
        // alive and still writing into a pipe nobody drains, so `wait()` below would block until it
        // chose to exit — or, with a full pipe, forever. Stopping it is the only way to reach the
        // terminal write the error already decided on.
        if policy_violation.is_some()
            || progress_timeout_elapsed.is_some()
            || turns_exceeded.is_some()
            || post_launch_error.is_some()
        {
            // Kill the whole tree first so terminating the supervisor cannot orphan its tools.
            drop(tree_killer.take());
            let _ = child.start_kill();
        }

        // Before `wait()`, and unconditionally: dropping the writer the task owns is the only way a
        // steerable run is told no more turns are coming, and a CLI still listening for one has not
        // finished — so waiting first would be waiting on a process this call is what releases.
        if let Some(steering) = steering_task.take() {
            steering.abort();
        }

        let status = match child.wait().await {
            Ok(status) => Some(status),
            Err(error) => {
                post_launch_error.get_or_insert(error);
                None
            }
        };
        // The CLI is reaped and stdout has ended, so terminate whatever it left running (a tool's
        // background process) rather than letting it outlive the run. Bytes the CLI already wrote
        // to stderr stay readable in the pipe after its writers die, so the drain below loses none.
        if let Some(killer) = tree_killer.as_mut() {
            killer.reap();
        }

        // The CLI has been reaped, so whatever still holds stderr open is a descendant of it; give the
        // pipe the same grace stdout got and then stop listening.
        if tokio::time::timeout(CHILD_EXIT_STDIO_GRACE, &mut stderr_task)
            .await
            .is_err()
        {
            stderr_task.abort();
        }
        let mut stderr_str = stderr_buf
            .lock()
            .map(|buf| String::from_utf8_lossy(&buf).into_owned())
            .unwrap_or_default();
        if let Some(reason) = &policy_violation {
            if !stderr_str.is_empty() && !stderr_str.ends_with('\n') {
                stderr_str.push('\n');
            }
            stderr_str.push_str(&format!("nucleos: {reason}\n"));
        }
        if let Some(deadline) = progress_timeout_elapsed {
            if !stderr_str.is_empty() && !stderr_str.ends_with('\n') {
                stderr_str.push('\n');
            }
            stderr_str.push_str(&format!(
                "nucleos: run went silent for {deadline:?}; progress deadline expired\n"
            ));
        }
        if let Some(reached) = turns_exceeded {
            if !stderr_str.is_empty() && !stderr_str.ends_with('\n') {
                stderr_str.push('\n');
            }
            // Says what was reached AND what the limit was. "stopped at 200" alone leaves the reader
            // unable to tell a ceiling that is too low from a run that was never going to finish.
            stderr_str.push_str(&format!(
                "nucleos: stopped after {reached} turns; this run's ceiling was {}\n",
                request.max_turns.unwrap_or_default()
            ));
        }
        // Only for a run nothing can wake, which is the run background tasks were taken from: a
        // conversation that keeps its process is still there when its task finishes.
        let orphaned = if background_off.is_some() {
            orphaned_background_tasks(&stdout_acc)
        } else {
            Vec::new()
        };
        if !orphaned.is_empty() {
            if !stderr_str.is_empty() && !stderr_str.ends_with('\n') {
                stderr_str.push('\n');
            }
            stderr_str.push_str(&format!(
                "nucleos: this run ended its turn with background task(s) {} still running, and \
                 they died with the process; nothing can deliver their result to a run with no \
                 later turn, so the work they were doing never finished\n",
                orphaned.join(", ")
            ));
        }
        let exit_code = match (
            progress_timeout_elapsed,
            turns_exceeded,
            &policy_violation,
            &post_launch_error,
        ) {
            (Some(_), _, _, _) => PROGRESS_TIMEOUT_EXIT_CODE,
            // After the deadline and before the rest: a run killed for looping may well also be a
            // run whose stream then stopped, and the ceiling is the diagnosis that explains the
            // other rather than the other way round.
            (None, Some(_), _, _) => TURN_CEILING_EXIT_CODE,
            (None, None, Some(_), _) => -1,
            // A stream that failed mid-run is a failed run, never a zero exit: the transcript is
            // incomplete, so "succeeded" is a claim this cannot make.
            (None, None, None, Some(error)) => {
                stderr_str.push_str(&format!("\nnucleos: stream failed after launch: {error}\n"));
                -1
            }
            // The CLI's zero is a claim about the turn, and says nothing about the work it left
            // running when the turn ended.
            (None, None, None, None) if !orphaned.is_empty() => -1,
            (None, None, None, None) => {
                let code = status.and_then(|status| status.code());
                if super::fold::exits_zero_without_a_result(code, turn_ended, request.steerable) {
                    stderr_str.push_str(super::fold::NO_RESULT_NOTE);
                    -1
                } else {
                    code.unwrap_or(-1)
                }
            }
        };

        // Only when no turn ended: a `result` is the CLI's own account and is never second-guessed,
        // and a stream without one still said, message by message, what it read.
        if !turn_ended {
            usage = usage_without_a_result(&stdout_acc);
        }

        Ok(RunOutcome {
            exit_code,
            stdout: stdout_acc,
            stderr: stderr_str,
            session_id,
            cost_usd,
            input_tokens: usage.input_tokens,
            output_tokens: usage.output_tokens,
            cache_read_tokens: usage.cache_read_tokens,
            cache_creation_tokens: usage.cache_creation_tokens,
            num_turns: usage.num_turns,
            compacted,
            model_requested: init_seen,
        })
    }
}

#[cfg(test)]
mod stdio_grace_tests {
    use super::*;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

    /// The finding this guards: a pipe whose write end outlives the CLI, as it does when a
    /// grandchild inherited it. The writer is kept alive to the end of the test, so EOF never comes.
    #[tokio::test]
    async fn a_pipe_held_open_after_the_child_exited_ends_after_the_grace() {
        let (reader, mut writer) = tokio::io::duplex(1024);
        writer.write_all(b"first\nsecond\n").await.unwrap();
        let mut lines = BufReader::new(reader).lines();
        let mut exited_at = None;
        let grace = Duration::from_millis(200);
        let started = std::time::Instant::now();

        let mut read = Vec::new();
        loop {
            let next = next_line_until_exit_grace(
                &mut lines,
                std::future::ready(()),
                &mut exited_at,
                grace,
            )
            .await
            .unwrap();
            match next {
                Some(line) => read.push(line),
                None => break,
            }
        }

        // Buffered lines are drained before the exit is noticed, and the stream then ends on its
        // own, well before anything like a progress deadline.
        assert_eq!(read, vec!["first".to_string(), "second".to_string()]);
        assert!(exited_at.is_some());
        assert!(
            started.elapsed() < Duration::from_secs(30),
            "{:?}",
            started.elapsed()
        );
        drop(writer);
    }

    /// What the CLI wrote just before exiting can land a moment after the exit is seen; the grace
    /// is there so it is still read.
    #[tokio::test]
    async fn a_line_arriving_within_the_grace_is_still_read() {
        let (reader, mut writer) = tokio::io::duplex(1024);
        let mut lines = BufReader::new(reader).lines();
        let mut exited_at = None;
        let late = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(50)).await;
            writer.write_all(b"late\n").await.unwrap();
            writer
        });

        let first = next_line_until_exit_grace(
            &mut lines,
            std::future::ready(()),
            &mut exited_at,
            Duration::from_secs(2),
        )
        .await
        .unwrap();

        assert_eq!(first.as_deref(), Some("late"));
        drop(late.await.unwrap());
    }

    /// Normal EOF is unchanged: a closed pipe ends the stream at once, with the child still running.
    #[tokio::test]
    async fn eof_before_the_child_exits_ends_the_stream() {
        let (reader, mut writer) = tokio::io::duplex(1024);
        writer.write_all(b"only\n").await.unwrap();
        drop(writer);
        let mut lines = BufReader::new(reader).lines();
        let mut exited_at = None;

        let mut read = Vec::new();
        for _ in 0..2 {
            read.push(
                next_line_until_exit_grace(
                    &mut lines,
                    std::future::pending::<()>(),
                    &mut exited_at,
                    Duration::from_secs(60),
                )
                .await
                .unwrap(),
            );
        }
        assert_eq!(read, vec![Some("only".to_string()), None]);
        assert!(exited_at.is_none());
    }

    /// End to end, with a real process: the shell prints, leaves a sleeper holding its stdout and
    /// exits. Needs `sh` on PATH (Git's under Git bash on Windows); skipped where there is none.
    #[tokio::test]
    async fn a_real_child_leaving_a_sleeper_on_its_stdout_does_not_stall_the_read() {
        let mut cmd = Command::new("sh");
        cmd.args(["-c", "echo hi; sleep 30 &"])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true);
        let Ok(mut child) = cmd.spawn() else {
            eprintln!("no `sh` on PATH; skipping");
            return;
        };
        let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
        let mut exited_at = None;
        let started = std::time::Instant::now();

        let mut read = Vec::new();
        while let Some(line) = next_line_until_exit_grace(
            &mut lines,
            child.wait(),
            &mut exited_at,
            CHILD_EXIT_STDIO_GRACE,
        )
        .await
        .unwrap()
        {
            read.push(line);
        }

        assert_eq!(read, vec!["hi".to_string()]);
        assert!(exited_at.is_some());
        assert!(
            started.elapsed() < Duration::from_secs(10),
            "{:?}",
            started.elapsed()
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Claude takes its session id from the caller (the pre-generated uuid of the run row) before
    /// any stream line arrives; only without one does it fall back to the resumed id.
    #[test]
    fn claude_keeps_its_pregenerated_id() {
        let mut request = crate::execution::runner::request::neutral_request("hi");
        request.session_id = Some("pregenerated-uuid".to_string());
        request.resume_session_id = Some("resumed".to_string());
        assert_eq!(
            initial_session_id(&request).as_deref(),
            Some("pregenerated-uuid")
        );
        request.session_id = None;
        assert_eq!(initial_session_id(&request).as_deref(), Some("resumed"));
    }

    /// A workflow node id the runner has no role for (finding 8: "the default of each") routes
    /// nowhere, even when every configured role is set.
    #[test]
    fn a_stage_it_does_not_know_has_no_configured_model() {
        let configured = ClaudeCliRunner {
            model: "claude-sonnet-5".to_string(),
            plan_model: Some("claude-opus-4-8".to_string()),
            review_model: Some("claude-haiku-4-5".to_string()),
            resolve_model: Some("opus".to_string()),
            resolve_effort: Some("high".to_string()),
        };

        assert_eq!(configured.model_for_stage(Some("triage")), None);
        assert_eq!(configured.effort_for_stage(Some("triage")), None);
    }

    /// The runner starts its CLI through the sandbox door (`start_cli`), exactly once.
    #[test]
    fn the_claude_runner_starts_through_the_door() {
        let runner = ClaudeCliRunner {
            model: "claude-sonnet-5".to_string(),
            plan_model: None,
            review_model: None,
            resolve_model: None,
            resolve_effort: None,
        };
        let (session_tx, _session_rx) = tokio::sync::mpsc::unbounded_channel();
        let transcript = std::sync::Arc::new(std::sync::Mutex::new(String::new()));
        let launches =
            super::super::request::launches_with_missing_bin("NUCLEOS_CLAUDE_BIN", async {
                let outcome = runner
                    .run_prompt(
                        super::super::request::neutral_request("hello"),
                        session_tx,
                        transcript,
                    )
                    .await;
                assert!(outcome.is_err(), "the missing binary fails the spawn");
            });
        assert_eq!(launches, 1);
    }

    fn test_runner() -> ClaudeCliRunner {
        ClaudeCliRunner {
            model: "claude-sonnet-5".to_string(),
            plan_model: None,
            review_model: None,
            resolve_model: None,
            resolve_effort: None,
        }
    }

    /// A refusal from the exec gate is an `Err("try later: ...")` and nothing is launched.
    #[test]
    fn refused_exec_returns_try_later_and_spawns_nothing() {
        let runner = test_runner();
        let launches =
            super::super::request::launches_with_missing_bin("NUCLEOS_CLAUDE_BIN", async {
                use crate::execution::runs::limit_brake;
                let pool = crate::testdb::fresh_pool().await;
                limit_brake::record_pause(&pool, chrono::Utc::now() + chrono::Duration::hours(1))
                    .await
                    .unwrap();
                let (session_tx, _session_rx) = tokio::sync::mpsc::unbounded_channel();
                let transcript = std::sync::Arc::new(std::sync::Mutex::new(String::new()));

                let outcome = limit_brake::with_test_pool(
                    pool,
                    runner.run_prompt(
                        super::super::request::neutral_request("hello"),
                        session_tx,
                        transcript,
                    ),
                )
                .await;

                let error = outcome.expect_err("a paused gate refuses the exec");
                assert!(error.to_string().contains("try later"), "{error}");
            });
        assert_eq!(launches, 0, "a refused exec never reaches the CLI door");
    }

    /// An admitted exec leaves its ledger row finished with the outcome. The missing binary makes
    /// the exec fail, and a failed exec is recorded as `error`.
    #[test]
    fn finished_exec_updates_its_ledger_row() {
        let runner = test_runner();
        let launches =
            super::super::request::launches_with_missing_bin("NUCLEOS_CLAUDE_BIN", async {
                use crate::execution::runs::limit_brake;
                let pool = crate::testdb::fresh_pool().await;
                let (session_tx, _session_rx) = tokio::sync::mpsc::unbounded_channel();
                let transcript = std::sync::Arc::new(std::sync::Mutex::new(String::new()));

                let outcome = limit_brake::with_test_pool(
                    pool.clone(),
                    runner.run_prompt(
                        super::super::request::neutral_request("hello"),
                        session_tx,
                        transcript,
                    ),
                )
                .await;
                assert!(outcome.is_err(), "the missing binary fails the exec");

                let rows: Vec<(i64, Option<String>)> =
                    sqlx::query_as("SELECT user_turn, outcome FROM claude_launches")
                        .fetch_all(&pool)
                        .await
                        .unwrap();
                assert_eq!(rows, vec![(0, Some("error".to_string()))]);
            });
        assert_eq!(launches, 1);
    }
}
