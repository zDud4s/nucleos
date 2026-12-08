//! GitHub CLI execution, outcomes, proposals and approvals.

use super::*;

/// How long one `gh` invocation may take before its whole process tree goes down.
///
/// Shorter than `git_exec::OPERATION_TIMEOUT`: every operation here is one HTTP request wrapped in
/// a CLI, so two minutes is generous and a wedged call does not hold a caller long.
pub const OPERATION_TIMEOUT: Duration = Duration::from_secs(120);

/// The Credential Manager key the token lives under (`secrets.rs`).
///
/// **`gh auth login` is not an alternative:** it writes to the interactive session's keyring while
/// this daemon runs as a scheduled task, and a green `gh auth status` would read "healthy" while the
/// module could not act. The health probe asks about the token the module will USE.
pub const TOKEN_KEY: &str = "github-token";

/// What comes back with the answer, before any of it reaches a caller's context.
///
/// `stdout` is capped (a run's context is bounded) and says when the cap bit. Truncation is at the
/// START: the tail of a failing log is where the error is.
pub(super) const MAX_OUTPUT_BYTES: usize = 256 * 1024;

/// The result of one `gh` invocation.
///
/// Not persisted in a requests table: the answer is synchronous and the caller holds it. A
/// `github-action` proposal records its own outcome on its own row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Outcome {
    pub kind: &'static str,
    pub exit_code: Option<i32>,
    /// Standard output, capped and already through `redact.rs`.
    pub stdout: String,
    /// stdout then stderr, for the caller that wants to see why a non-zero exit happened.
    pub output_tail: String,
}

/// Why an invocation did not happen, in the vocabulary `health.rs` already has.
///
/// The three that look alike are kept apart: `MissingCli` this computer cannot do; `MissingToken`
/// it could with a credential; `NotConfigured` is a pillar nobody asked for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Failure {
    /// `enabled: false`. Not a fault.
    NotConfigured,
    /// No `gh` on PATH.
    MissingCli,
    /// No `github-token` in the Credential Manager, or it could not be read.
    MissingToken,
    /// The command outlived `OPERATION_TIMEOUT` and its tree was killed.
    TimedOut,
    Unknown(String),
}

impl Failure {
    pub fn category(&self) -> crate::health::FailureCategory {
        match self {
            Failure::NotConfigured => crate::health::FailureCategory::NotConfigured,
            Failure::MissingCli => crate::health::FailureCategory::Missing,
            Failure::MissingToken => crate::health::FailureCategory::PermissionDenied,
            Failure::TimedOut => crate::health::FailureCategory::Timeout,
            Failure::Unknown(_) => crate::health::FailureCategory::Unknown,
        }
    }
}

impl std::fmt::Display for Failure {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Failure::NotConfigured => write!(formatter, "the github pillar is switched off"),
            Failure::MissingCli => write!(formatter, "gh is not on this machine's PATH"),
            Failure::MissingToken => write!(
                formatter,
                "no github token is stored; run the daemon with --set-github-token"
            ),
            Failure::TimedOut => {
                write!(formatter, "gh did not finish within {OPERATION_TIMEOUT:?}")
            }
            Failure::Unknown(reason) => write!(formatter, "{reason}"),
        }
    }
}

/// Reads the token out of the Credential Manager.
///
/// `spawn_blocking` because `keyring` is a blocking OS call. A read error and an empty store are the
/// same answer: neither yields a token.
pub async fn load_token() -> Option<String> {
    tokio::task::spawn_blocking(|| crate::secrets::load_secret(TOKEN_KEY))
        .await
        .ok()?
        .ok()?
        .filter(|token| !token.trim().is_empty())
}

/// Runs one operation and returns what `gh` said.
///
/// **It decides HOW, never WHETHER.** `Policy` and `auth.rs` decide whether it may run; nothing here
/// consults either, so a second caller cannot acquire permission by calling this instead.
///
/// 1. **The argv is built and never interpreted:** no shell is on the path, so a `;` inside a PR
///    body is one more character in an argument.
/// 2. **The token goes in by ENVIRONMENT, never as an argument** (argv is readable by any local
///    process). `GITHUB_TOKEN` is removed: `gh` prefers `GH_TOKEN`, and an inherited variable that
///    cannot win would be assumed to be in use.
/// 3. **The whole process tree goes down on a deadline:** `gh` may spawn a credential helper or
///    editor, so the direct child is not all that was started.
/// 4. **A non-zero exit is returned and never retried:** a retried `PrComment` that failed halfway
///    posts twice, and halfway cannot be told from not-at-all.
pub async fn execute(runtime: &GithubRuntime, op: &Op) -> Result<Outcome, Failure> {
    if !runtime.enabled {
        return Err(Failure::NotConfigured);
    }
    let token = load_token().await.ok_or(Failure::MissingToken)?;
    spawn_gh(runtime, op, &token, OPERATION_TIMEOUT).await
}

/// Everything `execute` does once it holds a credential and a deadline.
///
/// Split out because **the keyring and the production deadline are what a test cannot have**; with
/// both passed in, the four obligations in `execute`'s doc are exercised against a stub program.
pub(super) async fn spawn_gh(
    runtime: &GithubRuntime,
    op: &Op,
    token: &str,
    deadline: Duration,
) -> Result<Outcome, Failure> {
    spawn_gh_argv(runtime, op.kind(), op.argv(), token, deadline).await
}

/// `spawn_gh` for an argv the caller already built: internal operations (`ci_ops`) that are not an
/// [`Op`] share every obligation above by going through here. `kind` only labels outcome and logs.
pub(super) async fn spawn_gh_argv(
    runtime: &GithubRuntime,
    kind: &'static str,
    argv: Vec<String>,
    token: &str,
    deadline: Duration,
) -> Result<Outcome, Failure> {
    let mut command = tokio::process::Command::new(&runtime.binary);
    command
        .args(&argv)
        .env("GH_TOKEN", token)
        .env_remove("GITHUB_TOKEN")
        // `gh` may open a prompt or pager, and nobody is here to answer one.
        .env("GH_PROMPT_DISABLED", "1")
        .env("GH_PAGER", "cat")
        .env("GH_NO_UPDATE_NOTIFIER", "1")
        // Otherwise answers arrive wrapped in escape sequences, which `Body::new` would refuse.
        .env("NO_COLOR", "1")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true);
    crate::process_tree::spawn_in_own_group(&mut command);

    let mut child = match command.spawn() {
        Ok(child) => child,
        // A machine without `gh` is not a fault; every other spawn error is a real failure.
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Err(Failure::MissingCli);
        }
        Err(error) => return Err(Failure::Unknown(format!("could not run gh: {error}"))),
    };

    // Declared AFTER the child so it drops FIRST, while tokio's handle still pins the pid (the
    // `TreeKiller` invariant).
    let mut killer = child.id().map(crate::process_tree::TreeKiller::new);

    let stdout_bytes = Arc::new(Mutex::new(Vec::new()));
    let stderr_bytes = Arc::new(Mutex::new(Vec::new()));
    let stdout_task = tokio::spawn(drain(
        child.stdout.take().expect("stdout was piped"),
        Arc::clone(&stdout_bytes),
    ));
    let stderr_task = tokio::spawn(drain(
        child.stderr.take().expect("stderr was piped"),
        Arc::clone(&stderr_bytes),
    ));

    let status = match tokio::time::timeout(deadline, child.wait()).await {
        Ok(Ok(status)) => status,
        Ok(Err(error)) => {
            if let Some(killer) = killer.as_mut() {
                killer.kill_now();
            }
            return Err(Failure::Unknown(format!("could not wait for gh: {error}")));
        }
        Err(_) => {
            // The tree goes down HERE, not at drop: the live `child` handle stops pid reuse.
            if let Some(killer) = killer.as_mut() {
                killer.kill_now();
            }
            let _ = child.kill().await;
            let _ = child.wait().await;
            stdout_task.abort();
            stderr_task.abort();
            tracing::warn!(kind, "gh timed out; its process tree was killed");
            return Err(Failure::TimedOut);
        }
    };

    let drained = async {
        for task in [stdout_task, stderr_task] {
            let _ = task.await;
        }
    };
    if tokio::time::timeout(DRAIN_GRACE, drained).await.is_ok() {
        if let Some(killer) = killer.as_mut() {
            // Both pipes are drained: take down anything `gh` left in the tree.
            killer.reap();
        }
    } else {
        // The exit code survives a stuck drain; the killer stays ARMED so dropping it takes down
        // whatever still holds the pipe.
        tracing::warn!(
            kind,
            "gh's output did not finish draining; reporting the result with a truncated tail"
        );
    }

    let stdout = std::mem::take(&mut *stdout_bytes.lock().expect("the buffer is not poisoned"));
    let stderr = std::mem::take(&mut *stderr_bytes.lock().expect("the buffer is not poisoned"));
    let stdout = clip(&String::from_utf8_lossy(&stdout));
    let stderr = clip(&String::from_utf8_lossy(&stderr));

    let exit_code = status.code();
    if exit_code != Some(0) {
        // A log line, not a row: the kind and the code, deliberately not the output (a stranger's
        // prose does not belong in a log file).
        tracing::warn!(kind, ?exit_code, "a gh operation failed");
    }

    Ok(Outcome {
        kind,
        exit_code,
        // Through `redact.rs` (the `gh*_` prefixes and `github_pat_`): a token can come back out of
        // `gh`'s own diagnostics.
        stdout: crate::governance::redact::redact_secrets(&stdout),
        output_tail: crate::governance::redact::redact_secrets(&format!("{stdout}{stderr}")),
    })
}

/// How long the pipes get to finish after the process has exited.
pub(super) const DRAIN_GRACE: Duration = Duration::from_secs(5);

/// Reads one pipe to EOF into a buffer the caller keeps, so a drain that has to be abandoned still
/// leaves behind what it managed to read.
///
/// A `std::sync::Mutex` never held across an `await`: taken per chunk, released before the next read.
pub(super) async fn drain<R: tokio::io::AsyncRead + Unpin>(
    mut reader: R,
    into: Arc<Mutex<Vec<u8>>>,
) {
    use tokio::io::AsyncReadExt;
    let mut chunk = [0_u8; 8192];
    loop {
        match reader.read(&mut chunk).await {
            Ok(0) | Err(_) => return,
            Ok(read) => {
                let mut buffer = into.lock().expect("the buffer is not poisoned");
                buffer.extend_from_slice(&chunk[..read]);
                // A sliding TAIL, because `clip` promises one: stopping at the cap would keep the
                // head and lose a failing log's errors.
                //
                // Trimmed in one step at twice the cap, not per chunk (avoids a large memmove per
                // read). What is left is never smaller than `MAX_OUTPUT_BYTES + 1`, so `clip`
                // still sees that something was cut.
                if buffer.len() > MAX_OUTPUT_BYTES * 2 {
                    let excess = buffer.len() - (MAX_OUTPUT_BYTES + 1);
                    buffer.drain(..excess);
                }
            }
        }
    }
}

/// PURE: keeps the LAST `MAX_OUTPUT_BYTES` and says so when that clipped anything.
///
/// The tail, because a failing log's error is there. Cuts on characters, never mid-codepoint.
pub(super) fn clip(text: &str) -> String {
    if text.len() <= MAX_OUTPUT_BYTES {
        return text.to_owned();
    }
    let kept: String = text
        .chars()
        .rev()
        .take(MAX_OUTPUT_BYTES)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect();
    format!("[... clipped to the last {MAX_OUTPUT_BYTES} characters ...]\n{kept}")
}

/// What a door gets back: the operation ran, or it is waiting for a person.
///
/// **Neither outcome blocks the caller:** a run waiting on a human would sit in `working` for days
/// holding a concurrency slot, so filing answers immediately and the turn carries on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Submitted {
    Ran(Outcome),
    Filed {
        proposal_id: i64,
        kind: &'static str,
    },
}

/// Something went wrong deciding what to do, as opposed to doing it.
#[derive(Debug)]
pub enum DecisionError {
    NotFound,
    NotPending,
    /// The proposal carries nothing this module can read as an operation.
    Malformed,
    /// It was claimed and then `gh` would not run it.
    Failed(Failure),
    Db(sqlx::Error),
}

impl From<sqlx::Error> for DecisionError {
    fn from(error: sqlx::Error) -> Self {
        Self::Db(error)
    }
}

/// The single place that answers "does this run now, or does it wait for a person".
///
/// Shared by the HTTP route and any internal trigger, so they cannot disagree about the same
/// `~/.nucleos/github.yaml`.
///
/// **A READ never files a proposal.** Reads are limited by EFFECT (`ReadOp::effect`), not the
/// autonomy list: a read returning a stranger's prose marks the turn and burns its right to act,
/// a stronger brake than an approval. `autonomous_actions` governs the acting half alone.
pub async fn submit(
    pool: &sqlx::SqlitePool,
    runtime: &GithubRuntime,
    op: Op,
) -> Result<Submitted, Failure> {
    if !runtime.enabled {
        return Err(Failure::NotConfigured);
    }
    match &op {
        Op::Read(_) => execute(runtime, &op).await.map(Submitted::Ran),
        Op::Act(act) if runtime.policy.action_is_autonomous(act.kind()) => {
            execute(runtime, &op).await.map(Submitted::Ran)
        }
        Op::Act(act) => {
            let kind = act.kind();
            let why = act.describe();
            let payload = serde_json::to_string(&op).map_err(|error| {
                Failure::Unknown(format!("the operation could not be recorded: {error}"))
            })?;
            let proposal_id = crate::proposals::create_github_action(pool, kind, &why, &payload)
                .await
                .map_err(|error| {
                    tracing::warn!(kind, %error, "filing a github action for approval failed");
                    Failure::Unknown("the operation could not be filed for approval".to_owned())
                })?;
            Ok(Submitted::Filed { proposal_id, kind })
        }
    }
}

/// Runs a `github-action` a person has just approved.
///
/// **The claim comes BEFORE the run:** a second approval racing this one loses at the
/// compare-and-set and cannot post the same comment twice. The cost is that a `gh` failure leaves a
/// row reading `approved` with nothing published, which its note says.
///
/// The outcome goes on the proposal's own row.
pub async fn approve_proposed_operation(
    pool: &sqlx::SqlitePool,
    runtime: &GithubRuntime,
    proposal_id: i64,
) -> Result<Outcome, DecisionError> {
    let proposal = crate::proposals::get(pool, proposal_id)
        .await?
        .ok_or(DecisionError::NotFound)?;
    if proposal.kind != "github-action" || proposal.status != "pending" {
        return Err(DecisionError::NotPending);
    }
    let op: Op = proposal
        .tool_input
        .as_deref()
        .and_then(|raw| serde_json::from_str(raw).ok())
        .ok_or(DecisionError::Malformed)?;
    // Read back through the same validating `Deserialize`, so a hand-edited row cannot put a dashed
    // string on a command line.

    if !crate::proposals::transition(pool, proposal_id, "approved", "approved by user").await? {
        return Err(DecisionError::NotPending);
    }

    match execute(runtime, &op).await {
        Ok(outcome) => {
            let note = match outcome.exit_code {
                Some(0) => format!("gh {} ran and succeeded", outcome.kind),
                Some(code) => format!("gh {} ran and exited {code}", outcome.kind),
                None => format!("gh {} was terminated by a signal", outcome.kind),
            };
            crate::proposals::note(pool, proposal_id, &note).await?;
            Ok(outcome)
        }
        Err(failure) => {
            crate::proposals::note(
                pool,
                proposal_id,
                &format!("gh {} did not run: {failure}", op.kind()),
            )
            .await?;
            Err(DecisionError::Failed(failure))
        }
    }
}
