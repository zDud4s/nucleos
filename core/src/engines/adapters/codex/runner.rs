//! The Codex CLI backend: its arguments, MCP overrides, staged images, usage and `CodexCliRunner`.
//!
//! `usage` here is the session's running total, good for costs and analytics but NOT for context
//! occupancy; that comes from the rollout file (see `rollout`).

use crate::engines::adapters::ExecutionAdapter as _;
use crate::execution::runner::claude::{RunTokenFile, split_daemon_token};
use crate::execution::runner::request::start_cli;
use crate::execution::runner::stream::KEPT_ALIVE;
use crate::execution::runner::*;
use crate::process_tree::TreeKiller;
use async_trait::async_trait;
use base64::Engine as _;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::process::Command;
use tokio::sync::mpsc::UnboundedSender;

mod mcp;
mod rollout;

pub use self::mcp::*;
pub use self::rollout::*;

/// What `run_prompt` prepared before building argv: MCP overrides, staged image paths and the
/// sandbox the runner pins.
#[derive(Debug, Default)]
pub struct CodexStaged {
    pub mcp_overrides: Vec<String>,
    pub images: Vec<std::path::PathBuf>,
    /// The sandbox this launch pins, or `None` to leave Codex's own resolution.
    pub sandbox_mode: Option<&'static str>,
    /// The `web_search` mode this launch pins (`"live"`), or `None` to leave Codex's own default.
    /// An `McpOnly` run is always `"disabled"`, whatever this says.
    pub web_search: Option<&'static str>,
}

/// The npm package that ships the native Codex binary for this platform, and its target triple, as
/// `@openai/codex/bin/codex.js` picks them. `None` on a platform this resolver does not know.
fn codex_native_target() -> Option<(&'static str, &'static str)> {
    if cfg!(target_arch = "x86_64") {
        Some(("@openai/codex-win32-x64", "x86_64-pc-windows-msvc"))
    } else if cfg!(target_arch = "aarch64") {
        Some(("@openai/codex-win32-arm64", "aarch64-pc-windows-msvc"))
    } else {
        None
    }
}

/// PURE (filesystem reads only): the native `codex.exe` an npm shim in `shim_dir` wraps, or `None`
/// when `shim_dir` holds no `node_modules/@openai/codex` or the binary is not under it.
///
/// Mirrors `node_modules/@openai/codex/bin/codex.js`: the platform package nested under the codex
/// package first, then the `vendor` directory shipped inside the codex package itself.
pub fn codex_native_from_shim(shim_dir: &Path) -> Option<std::path::PathBuf> {
    let (package, triple) = codex_native_target()?;
    let root = shim_dir.join("node_modules").join("@openai").join("codex");
    let tail = Path::new("vendor")
        .join(triple)
        .join("bin")
        .join("codex.exe");
    [
        root.join("node_modules").join(package).join(&tail),
        root.join(&tail),
    ]
    .into_iter()
    .find(|candidate| candidate.is_file())
}

/// The first `codex` along `path_var` (`codex.exe`, then the npm `codex.cmd`, then the bare script).
fn find_codex_on(path_var: &std::ffi::OsStr) -> Option<std::path::PathBuf> {
    std::env::split_paths(path_var).find_map(|directory| {
        ["codex.exe", "codex.cmd", "codex"]
            .into_iter()
            .map(|name| directory.join(name))
            .find(|candidate| candidate.is_file())
    })
}

/// The program that launches Codex: `NUCLEOS_CODEX_BIN` when set (an override, taken as given), else
/// the `codex` found on `PATH`, looking past an npm shim to the native binary it wraps. `None` when
/// Codex is not installed. Resolves only; nothing is run.
pub fn codex_program() -> Option<std::path::PathBuf> {
    if let Some(configured) = std::env::var_os("NUCLEOS_CODEX_BIN") {
        return Some(std::path::PathBuf::from(configured));
    }
    let found = find_codex_on(&std::env::var_os("PATH")?)?;
    let is_exe = found
        .extension()
        .is_some_and(|extension| extension.eq_ignore_ascii_case("exe"));
    if is_exe {
        return Some(found);
    }
    match found.parent().and_then(codex_native_from_shim) {
        Some(native) => Some(native),
        None => Some(found),
    }
}

/// Reads the thread id from Codex's thread-started event.
pub fn codex_thread_id(line: &str) -> Option<String> {
    let value = serde_json::from_str::<serde_json::Value>(line).ok()?;
    (value.get("type").and_then(serde_json::Value::as_str) == Some("thread.started"))
        .then(|| value.get("thread_id").and_then(serde_json::Value::as_str))
        .flatten()
        .map(str::to_string)
}

/// Decodes opening-turn images into files readable by the Codex CLI.
pub fn stage_codex_images(
    dir: &std::path::Path,
    stem: &str,
    images: &[Attachment],
) -> std::io::Result<Vec<std::path::PathBuf>> {
    images
        .iter()
        .enumerate()
        .map(|(index, image)| {
            let extension = match image.media_type.as_str() {
                "image/png" => "png",
                "image/jpeg" => "jpg",
                "image/gif" => "gif",
                "image/webp" => "webp",
                _ => {
                    return Err(std::io::Error::other(
                        "codex exec cannot honour images: unsupported media type",
                    ));
                }
            };
            let bytes = base64::engine::general_purpose::STANDARD
                .decode(&image.data)
                .map_err(|error| {
                    std::io::Error::other(format!("codex exec cannot honour images: {error}"))
                })?;
            let path = dir.join(format!("{stem}-{index}.{extension}"));
            std::fs::write(&path, bytes)?;
            Ok(path)
        })
        .collect()
}

/// The model a Codex launch runs: the request's own when it names one, else the runner's
/// configured model. A routed run names its model on the request, so this is where that choice
/// reaches the command line.
pub fn codex_model<'a>(request: &'a RunRequest, configured: &'a str) -> &'a str {
    request.model.as_deref().unwrap_or(configured)
}

/// The full `codex exec` argument vector for one run, or the reason this tool cannot perform the
/// run that was asked for. Pure for the same reason `cli_args` is: the flags deciding which model
/// answers and where it is allowed to work are asserted in tests instead of inspected on a live
/// process.
///
/// The `Result` is what differs from `cli_args`. Claude's CLI has a flag for every control
/// `RunRequest` carries, so building that vector cannot fail. `codex exec` has no counterpart for a
/// forked session or for a stdin later turns arrive on, and each of those decides what a run IS
/// rather than how it is decorated — so a vector that quietly dropped one would hand the caller a
/// different run than it asked for (one that loses the history it was meant to branch from, or that
/// answers once and then ignores every steering message) while `runs.rs` recorded it as completed.
/// Naming the field in the refusal is what tells an operator which request cannot take this path.
pub fn codex_cli_args(
    request: &RunRequest,
    model: &str,
    staged: &CodexStaged,
) -> Result<Vec<String>, String> {
    if request.fork_session {
        return Err(
            "codex exec cannot honour fork_session: it has no way to branch an existing session"
                .to_string(),
        );
    }
    if request.steerable && request.messages.is_some() {
        return Err(
            "codex exec cannot honour steerable: it has no stdin a later turn can arrive on"
                .to_string(),
        );
    }

    if !request.images.is_empty() && staged.images.len() != request.images.len() {
        return Err(
            "codex exec cannot honour images: staging did not produce every image".to_string(),
        );
    }

    let mut args = vec![
        // The non-interactive subcommand leads the vector; anything else opens a TUI, and a
        // daemon-spawned run has no terminal for one.
        "exec".to_string(),
        // A run works inside a worktree or a plain folder, and the CLI otherwise refuses to start
        // over the shape of that directory — a refusal about the ground rather than about the work.
        if request.resume_session_id.is_some() {
            "resume".to_string()
        } else {
            "--json".to_string()
        },
    ];
    if request.resume_session_id.is_some() {
        args.push("--json".to_string());
    }
    args.push("--skip-git-repo-check".to_string());
    if request.tool_policy == ToolPolicy::McpOnly {
        // Codex has no allow-list flag, so everything but the daemon's own MCP tools is switched
        // off one by one. `-c`, not `--disable`: `codex exec resume` lacks several exec flags.
        args.push("--ignore-user-config".to_string());
        args.push("--dangerously-bypass-hook-trust".to_string());
        for feature in CODEX_MCP_ONLY_DISABLED_FEATURES {
            args.push("-c".to_string());
            args.push(format!("features.{feature}=false"));
        }
        args.push("-c".to_string());
        args.push(r#"web_search="disabled""#.to_string());
        // A governed run's gate hook carries the restriction (`codex_gate_decision`); a second
        // `hooks.PreToolUse` would silently replace it. Only an ungoverned run gets the deny hook.
        if !request.classifier_governs_tools {
            args.push("-c".to_string());
            args.push(codex_deny_hook_override(DAEMON_MCP_TOOL_PREFIX));
        }
    } else if let Some(mode) = staged.web_search {
        // An agent that declares `web` asks for it; `McpOnly` above stays the stricter word.
        args.push("-c".to_string());
        args.push(format!(
            "web_search={}",
            serde_json::to_string(mode).expect("serializing a string cannot fail")
        ));
    }
    for image in &staged.images {
        args.push("-i".to_string());
        args.push(image.to_string_lossy().into_owned());
    }
    args.extend(["-m".to_string(), model.to_string()]);
    if request.resume_session_id.is_none() {
        // `-C` is the only thing keeping a fresh run inside its project.
        if let Some(dir) = &request.cwd {
            args.push("-C".to_string());
            args.push(dir.to_string_lossy().into_owned());
        }
        for dir in &request.add_dirs {
            args.push("--add-dir".to_string());
            args.push(dir.to_string_lossy().into_owned());
        }
    }
    /// The `-c` value that makes every extra directory writable under `workspace-write`. `--add-dir`
    /// alone only widens what a fresh run can read; the Windows sandbox does not honour it for writes.
    fn writable_roots_override(dirs: &[PathBuf]) -> Option<String> {
        if dirs.is_empty() {
            return None;
        }
        let roots: Vec<String> = dirs
            .iter()
            .map(|dir| dir.to_string_lossy().into_owned())
            .collect();
        Some(format!(
            "sandbox_workspace_write.writable_roots={}",
            serde_json::to_string(&roots).expect("serializing paths cannot fail")
        ))
    }
    // On native Windows, Codex writes nothing under `workspace-write` unless `windows.sandbox` names
    // a Windows sandbox; with it unset the turn ran read-only and every apply_patch was rejected.
    fn windows_sandbox_override(mode: &str, windows_host: bool) -> Option<String> {
        (windows_host && mode == "workspace-write")
            .then(|| "windows.sandbox=\"unelevated\"".to_string())
    }
    // Use `-c`, not `-s`, because `codex exec resume` has no `-s` flag.
    // It beats `sandbox_mode` in the user's `~/.codex/config.toml`, which exec's default does not.
    // An `McpOnly` turn pins read-only itself when the runner pins nothing, so a no-project chat
    // never inherits the user's sandbox config.
    // A tree-node / worktree run (a daemon MCP config plus a project cwd, or a resume of one) must
    // write its report file, so with nothing pinned it gets `workspace-write` instead of falling
    // back to the user's config or exec's read-only default.
    let sandbox_mode = staged
        .sandbox_mode
        .or((request.tool_policy == ToolPolicy::McpOnly).then_some("read-only"))
        .or((request.tool_policy != ToolPolicy::McpOnly
            && request.mcp_config.is_some()
            && (request.cwd.is_some() || request.resume_session_id.is_some()))
        .then_some("workspace-write"));
    if let Some(mode) = sandbox_mode {
        args.extend([
            "-c".to_string(),
            format!(
                "sandbox_mode={}",
                serde_json::to_string(mode).expect("serializing a string cannot fail")
            ),
        ]);
        if let Some(value) = windows_sandbox_override(mode, cfg!(windows)) {
            args.extend(["-c".to_string(), value]);
        }
    }
    // A resume always names the roots (it has no `--add-dir`); a fresh run only when it can write.
    if (request.resume_session_id.is_some() || sandbox_mode == Some("workspace-write"))
        && let Some(value) = writable_roots_override(&request.add_dirs)
    {
        args.extend(["-c".to_string(), value]);
    }
    if let Some(effort) = &request.effort {
        args.extend([
            "-c".to_string(),
            format!(
                "model_reasoning_effort={}",
                serde_json::to_string(effort).expect("serializing a string cannot fail")
            ),
        ]);
    }
    for override_value in &staged.mcp_overrides {
        args.push("-c".to_string());
        args.push(override_value.clone());
    }
    if let Some(session_id) = &request.resume_session_id {
        args.push(session_id.clone());
    }
    // Trailing positional, after every flag that takes a value. `-` tells `codex exec` to read the
    // prompt from stdin: the text itself never rides on the command line, where Windows caps the
    // whole line at 32767 characters (`os error 206`). The caller writes `prompt_with_filter_rule`.
    args.push("-".to_string());
    Ok(args)
}

/// PURE: what the gate means for this launch, given whether the installed CLI can carry its hook
/// (`ready` is the adapter's `pretool_ready`, passed in so tests need no global probe state).
///
/// `Ok(args)` are the flags to add: empty for an ungoverned run (it gets NO gate hook), the hook
/// trust flag plus the gate override for a governed one. `Err` is the refusal, named.
///
/// `classifier_governs_tools` here means "the gate governs this run". `Bypass` only stands down the
/// CLI's own barrier (`codex exec` runs with approval `never` regardless), which is sound exactly
/// when the gate is wired and ready; `Plan` and `AcceptEdits` have no counterpart and stay refused.
pub fn codex_gate_decision(
    request: &RunRequest,
    ready: &Result<(), String>,
) -> Result<Vec<String>, String> {
    let governed = request.classifier_governs_tools;
    match request.permission {
        Permission::Default => {}
        Permission::Bypass if governed => {}
        other => {
            return Err(format!(
                "codex exec cannot honour Permission::{other:?}: it has no permission mode that says this"
            ));
        }
    }
    if !governed {
        return Ok(Vec::new());
    }
    if let Err(reason) = ready {
        return Err(format!(
            "codex exec cannot honour classifier_governs_tools: the gate hook is not ready ({reason})"
        ));
    }
    // Codex keeps exactly one `hooks.PreToolUse` per launch, so an `McpOnly` governed run carries
    // its restriction INSIDE the gate hook (`mcp_only` in the posted body) instead of a second hook.
    Ok(super::engine::gate_cli_args(
        request.tool_policy == ToolPolicy::McpOnly,
    ))
}

/// Errors when `args` carries more than one `-c hooks.PreToolUse=` (or `hooks.PostToolUse=`) value:
/// Codex keeps only the last one, so a second hook would silently replace the first barrier.
pub fn assert_single_hook_key(args: &[String]) -> Result<(), String> {
    for key in ["hooks.PreToolUse=", "hooks.PostToolUse="] {
        let count = args.iter().filter(|arg| arg.starts_with(key)).count();
        if count > 1 {
            return Err(format!(
                "codex launch refused: {count} `-c {key}...` overrides, Codex keeps only one per launch"
            ));
        }
    }
    Ok(())
}

/// The vector with the gate flags added right after `--skip-git-repo-check`, so they stay among
/// the options and never land after the session id or the trailing `-` positional. A flag the
/// vector already carries (the hook trust flag of an `McpOnly` run) is not added a second time.
fn with_gate_args(mut args: Vec<String>, gate: Vec<String>) -> Vec<String> {
    let gate: Vec<String> = gate
        .into_iter()
        .filter(|arg| !(arg.starts_with("--") && args.contains(arg)))
        .collect();
    if !gate.is_empty() {
        let at = args
            .iter()
            .position(|arg| arg == "--skip-git-repo-check")
            .map_or(args.len().saturating_sub(1), |index| index + 1);
        args.splice(at..at, gate);
    }
    args
}

/// PURE: `codex_gate_decision` and `codex_cli_args` joined, the vector a launch spawns.
pub fn codex_launch_args(
    request: &RunRequest,
    model: &str,
    staged: &CodexStaged,
    ready: &Result<(), String>,
) -> Result<Vec<String>, String> {
    let gate = codex_gate_decision(request, ready)?;
    let args = with_gate_args(codex_cli_args(request, model, staged)?, gate);
    assert_single_hook_key(&args)?;
    Ok(args)
}

/// The prompt, plus the instruction to route test and build commands through the output filter.
///
/// Codex has no PreToolUse hook to rewrite a command, so the rule travels in the prompt. Only a run
/// with a shell (`Unrestricted`) and a run id gets it; anything else, or a missing executable or data
/// directory, leaves the prompt exactly as it was.
fn prompt_with_filter_rule(request: &RunRequest) -> String {
    if request.tool_policy != crate::execution::runner::ToolPolicy::Unrestricted {
        return request.prompt.clone();
    }
    let run_id = request
        .env
        .iter()
        .find(|(key, _)| key == "NUCLEOS_RUN_ID")
        .and_then(|(_, value)| value.parse::<i64>().ok());
    let (Some(id), Some(exe), Some(data)) = (
        run_id,
        std::env::current_exe().ok().filter(|p| p.is_file()),
        crate::daemon_client::data_dir(),
    ) else {
        return request.prompt.clone();
    };
    let instruction = crate::execution::output_filter::codex_instruction(
        &exe,
        &crate::execution::output_filter::run_log_dir(&data, id),
        cfg!(windows),
    );
    format!("{}\n\n{instruction}", request.prompt)
}

/// Usage reported by a `codex exec` transcript's final `turn.completed` event.
///
/// Absent measurements stay `None` rather than becoming measured zeroes, exactly as `extract_usage`
/// keeps them for the Claude CLI. `budget.rs` bills autonomy against these fields, and this runner
/// exists to be the cheaper path once a spend ceiling has paused the first one — so a `Some(0)`
/// standing in for a tool that said nothing would make every run on this path look free and leave
/// the ceiling with nothing to pause on.
///
/// A plain-text transcript and a structured event carrying no `usage` object are the same silence:
/// unknown in both, and unknown is not zero. `num_turns` and `cache_creation_tokens` have no
/// counterpart in this stream and stay `None` for that reason — counting the events that happened to
/// be read is not the tool reporting a turn count.
pub fn codex_extract_usage(stdout: &str) -> RunUsage {
    let mut usage = RunUsage::default();
    for line in stdout.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        if let Ok(value) = serde_json::from_str::<serde_json::Value>(line)
            && value.get("type").and_then(serde_json::Value::as_str) == Some("turn.completed")
        {
            let reported = value.get("usage");
            usage = RunUsage {
                input_tokens: reported
                    .and_then(|reported| reported.get("input_tokens"))
                    .and_then(serde_json::Value::as_i64),
                output_tokens: reported
                    .and_then(|reported| reported.get("output_tokens"))
                    .and_then(serde_json::Value::as_i64),
                cache_read_tokens: reported
                    .and_then(|reported| reported.get("cached_input_tokens"))
                    .and_then(serde_json::Value::as_i64),
                // Codex reports what it read from the cache and never what it wrote there. Unknown,
                // not zero — and unknown is what disqualifies a Codex run from the cache signal
                // rather than making every one of them look like a miss.
                cache_creation_tokens: None,
                num_turns: None,
            };
        }
    }
    usage
}

/// A Codex run's cost: its tokens priced against the model's table entry. Codex's `input_tokens`
/// includes the cached ones, which `price_outcome` is told. Unknown model: `None`, never free.
fn codex_cost(models: &crate::config::ModelsConfig, model: &str, usage: &RunUsage) -> Option<f64> {
    crate::config::price_outcome(models, Some(model), true, usage)
}

/// The Codex child's run environment: the daemon key is removed from whatever the child would
/// inherit, the stale key-file path too, then the request's entries (already without the key, see
/// `split_daemon_token`) are set and, when a key file was written, its path alone.
fn apply_run_env(cmd: &mut Command, child_env: Vec<&(String, String)>, token_file: Option<&Path>) {
    cmd.env_remove("NUCLEOS_DAEMON_TOKEN");
    cmd.env_remove(crate::daemon_client::TOKEN_FILE_VAR);
    for (k, v) in &child_env {
        cmd.env(k, v);
    }
    if let Some(path) = token_file {
        cmd.env(crate::daemon_client::TOKEN_FILE_VAR, path);
    }
    #[cfg(windows)]
    apply_path_without_windowsapps(cmd, &child_env, std::env::var("PATH").ok());
}

/// `path` without the Microsoft Store App Execution Alias directory (`...\Microsoft\WindowsApps`).
/// Codex resolves `pwsh` through it, and the restricted sandbox token cannot launch an alias
/// (`CreateProcessAsUserW failed: 5`). The MSIX package dirs under it
/// (`...\WindowsApps\Microsoft.PowerShell_<id>`) hold the alias too, so they are dropped as well.
/// Order is kept and empty entries are dropped.
#[cfg_attr(not(windows), allow(dead_code))]
fn without_windowsapps(path: &str) -> String {
    path.split(';')
        .filter(|entry| !entry.is_empty())
        .filter(|entry| {
            let normal = entry.to_lowercase().replace('/', "\\");
            !(normal
                .trim_end_matches('\\')
                .ends_with("\\microsoft\\windowsapps")
                || normal.contains("\\microsoft\\windowsapps\\"))
        })
        .collect::<Vec<_>>()
        .join(";")
}

/// Sets the child's `PATH` to the request's own `PATH` entry (matched case-insensitively), else
/// `process_path`, minus the Store alias directory. Nothing is set when neither exists.
#[cfg_attr(not(windows), allow(dead_code))]
fn apply_path_without_windowsapps(
    cmd: &mut Command,
    child_env: &[&(String, String)],
    process_path: Option<String>,
) {
    let base = child_env
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case("PATH"))
        .map(|(_, v)| v.clone())
        .or(process_path);
    if let Some(base) = base {
        cmd.env("PATH", without_windowsapps(&base));
    }
}

/// The second agent CLI, reached only when configuration names it.
///
/// A separate `CommandRunner` rather than a mode on `ClaudeCliRunner`, for the reason `OllamaRunner`
/// is one: the two tools share neither a launch surface nor an output format, and a mode flag would
/// let a control only one of them honours look enforced on both.
pub struct CodexCliRunner {
    pub model: String,
    /// The sandbox every launch of this runner pins; `None` leaves Codex's own resolution (the
    /// user's config, else exec's read-only default).
    pub sandbox_mode: Option<&'static str>,
    /// The `web_search` mode every launch of this runner pins; `None` leaves Codex's own default.
    pub web_search: Option<&'static str>,
}

/// The line recorded on a run whose `schema_diet` this runner skipped, or `None` when it carried
/// none. `codex exec` cannot start without a tool's schema, and the hint is only an economy, so the
/// run goes ahead; what must not happen is the hint vanishing unnoticed.
fn schema_diet_note(request: &RunRequest) -> Option<String> {
    if request.schema_diet.is_empty() {
        return None;
    }
    Some(format!(
        "[nucleos] schema_diet not applied by codex exec: {}",
        request.schema_diet.join(",")
    ))
}

impl CodexCliRunner {
    /// Builds the runner used for a chat turn answered by Codex (`Assistants::cli_runner`).
    /// Chat turns are pinned read-only by owner decision; an `McpOnly` turn is pinned
    /// read-only by `codex_cli_args` too, whichever runner it goes through.
    /// KNOWN LIMITATION: a daemon whose primary runner is Codex uses its run runner through
    /// `assistant::runner_for_turn`, so it keeps the user's Codex config as before this branch.
    pub fn for_chat(model: String) -> Self {
        Self {
            model,
            sandbox_mode: Some("read-only"),
            web_search: None,
        }
    }
}

#[async_trait]
impl CommandRunner for CodexCliRunner {
    fn codex_pins(&self) -> Option<(Option<&'static str>, Option<&'static str>)> {
        Some((self.sandbox_mode, self.web_search))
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
        // `McpOnly` is applied by the flags and the deny hook `codex_cli_args` adds. `None` is
        // refused before anything is sent, exactly as `OllamaRunner` refuses a policy it cannot
        // apply: `codex exec` has no way to express "no tools at all" and no init event advertising
        // which ones survived — so a run launched here under it would hold every tool while
        // `runs.rs` recorded the restriction as applied.
        if request.tool_policy != ToolPolicy::Unrestricted
            && request.tool_policy != ToolPolicy::McpOnly
        {
            return Err(std::io::Error::other(format!(
                "codex exec cannot honour ToolPolicy::{:?}: it has no tool-restriction flag",
                request.tool_policy
            )));
        }
        // The same guard, extended to the other controls this launch surface has no counterpart for.
        // Each was accepted and dropped, which is the one outcome a control must never have: the
        // caller is told the run it asked for started, and the record says so too.
        //
        // `Plan` and `AcceptEdits` are refused always: `Plan` is how a run is made unable to act, and
        // a runner that ignores it turns a restrained run into an unrestrained one; `AcceptEdits` is
        // a per-conversation control that would be dropped silently. `Bypass` only stands down the
        // CLI's own permission barrier, and that is sound exactly when the daemon's gate hook is
        // wired into this launch and ready (`codex exec` itself runs with approval `never`); it is
        // refused otherwise. `Default` passes by writing nothing.
        //
        // `classifier_governs_tools` means "the gate governs this run". A governed run gets the
        // gate hook (`codex_gate_decision`); one whose CLI cannot carry it is refused with the probe's
        // reason, so the daemon never believes in a governor that never ran. An ungoverned run gets
        // no hook. The probe is refreshed here (async, may spawn `codex --version`) only for a
        // governed run; readiness itself is a sync read of the cache.
        if request.classifier_governs_tools {
            super::probe::refresh_if_stale().await;
        }
        let gate_args = codex_gate_decision(&request, &super::engine::CodexEngine.pretool_ready())
            .map_err(std::io::Error::other)?;
        // MCP config is honoured through `codex_mcp_overrides`, which translates it into
        // `-c mcp_servers.<name>...` overrides.
        // The daemon's own servers are pre-approved (`default_tools_approval_mode = "approve"`).
        // Under `McpOnly` the user's servers no longer load (`--ignore-user-config`). Under
        // `Unrestricted`, servers in the user's `~/.codex/config.toml` still load with that file's
        // approval because `codex exec` has no counterpart to the Claude CLI's `--strict-mcp-config`.
        // Every per-conversation control this launch surface has no counterpart for, refused in
        // one place and named individually so the message says which one.
        //
        // They are not one kind of thing, but they fail the same way: the chat row says a
        // conversation is pinned to a model, capped at a dollar a turn, barred from `Bash` and
        // carrying standing instructions, the window draws all four, and none of them would reach
        // the process.
        //
        // A tree node reaches the runner through `spawn_run`
        // (`runs/spawn.rs`, the request build), which sets every control below to its empty value for
        // each background run: `fallback_model: Vec::new()`, `max_budget_usd: None`,
        // `agents: Vec::new()`, `append_system_prompt: None`, `denied_tools: Vec::new()`. The node
        // launch (`tree_job/node_run.rs`) never sets any of them. So none of the five is set by a
        // tree node, and these refusals do not trip for one; they guard chat turns.
        //
        // `denied_tools` is the sharpest of them. It passes the `ToolPolicy` guard above — a
        // conversation can be `Unrestricted` and still have barred a tool for itself — so without
        // this it would be a restriction somebody set, saw drawn back at them, and never had.
        for (asked, control) in [
            (!request.fallback_model.is_empty(), "fallback_model"),
            (request.max_budget_usd.is_some(), "max_budget_usd"),
            (!request.agents.is_empty(), "agents"),
            (
                request.append_system_prompt.is_some(),
                "append_system_prompt",
            ),
            (!request.denied_tools.is_empty(), "denied_tools"),
        ] {
            if asked {
                return Err(std::io::Error::other(format!(
                    "codex exec cannot honour {control}: it has no counterpart for it, and dropping one would leave the chat row claiming a control the run never had"
                )));
            }
        }
        // KNOWN LIMITATION, left un-refused on purpose, beside `session_name` below:
        // `context_window` is not honoured here, and it is the one control on this list that is
        // safe to lose. It is exported as `CLAUDE_CODE_AUTO_COMPACT_WINDOW`, which is a Claude
        // Code environment variable that `codex exec` reads no meaning into; a run that loses it
        // compacts on whatever schedule Codex has of its own, which is the schedule every run on
        // this path has always had. Nothing is loosened and no record claims otherwise — the
        // window a chat row names is drawn from the row, and the row is still true about the
        // Claude path it was written for.

        // KNOWN LIMITATION, left un-refused on purpose, beside `resume_session_id` below:
        // `session_name` is not honoured here. It reaches the Claude CLI's `--resume` picker and
        // nothing else — no decision anywhere depends on it, and no record claims it was applied —
        // so a run that loses it is a run with a nameless session, which is what every run on this
        // path has always had.

        // Partial messages are accepted and degrade: Codex's stream has no partial-message events,
        // so the reply arrives when the turn completes.
        // Resume is honoured through `codex exec resume`, which has its own argument shape.
        //
        // The args are built before anything is spawned so a refusal reaches the caller as the `Err` that means
        // the CLI never ran — which `runs::spawn_run` reads as "a retry cannot double-apply a
        // mutation", and that is precisely true of a launch that did not happen.
        // `codex_cli_args` honours MCP config, effort, and extra directories; partial messages
        // degrade because the reply arrives when the turn completes.
        //
        // The run's daemon key never enters the Codex child's environment, from the request or
        // inherited, for the reason `ClaudeCliRunner` spells out: every shell command the agent
        // runs inherits that environment. It goes to a per-run file and the child gets only the
        // path (`NUCLEOS_DAEMON_TOKEN_FILE`), which the MCP server reads (`DaemonClient::from_env`).
        // Written before anything else is spawned or staged, so a failure to write is the `Err`
        // that means the CLI never ran; the file lives until this function returns, after the CLI
        // has been reaped.
        let (child_env, daemon_token) = split_daemon_token(&request.env);
        let token_file = match daemon_token {
            Some(token) => Some(RunTokenFile::write(token)?),
            None => None,
        };
        let (mcp_overrides, mcp_env) = match &request.mcp_config {
            Some(path) => {
                let contents = std::fs::read(path).map_err(|error| {
                    std::io::Error::other(format!("codex exec cannot honour mcp_config: {error}"))
                })?;
                let config = serde_json::from_slice(&contents).map_err(|error| {
                    std::io::Error::other(format!("codex exec cannot honour mcp_config: {error}"))
                })?;
                // The names the MCP server may inherit: the request's own, minus the key (which
                // is no longer in the environment), plus the path of the key file.
                let mut env_names: Vec<String> =
                    child_env.iter().map(|(name, _)| name.clone()).collect();
                if token_file.is_some() {
                    env_names.push(crate::daemon_client::TOKEN_FILE_VAR.to_string());
                }
                env_names.sort();
                let refuse = |why: String| {
                    std::io::Error::other(format!("codex exec cannot honour mcp_config: {why}"))
                };
                let overrides = codex_mcp_overrides(&config, &env_names).map_err(refuse)?;
                let env = codex_mcp_env(&config, &env_names).map_err(refuse)?;
                (overrides, env)
            }
            None => (Vec::new(), Vec::new()),
        };
        struct StagedFiles(Vec<PathBuf>);
        impl Drop for StagedFiles {
            fn drop(&mut self) {
                for path in &self.0 {
                    let _ = std::fs::remove_file(path);
                }
            }
        }
        let staged_files = if request.images.is_empty() {
            StagedFiles(Vec::new())
        } else {
            let stem = format!(
                "nucleos-codex-{}-{}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_nanos()
            );
            StagedFiles(stage_codex_images(
                std::env::temp_dir().as_path(),
                &stem,
                &request.images,
            )?)
        };
        let staged = CodexStaged {
            mcp_overrides,
            images: staged_files.0.clone(),
            sandbox_mode: self.sandbox_mode,
            web_search: self.web_search,
        };
        let args = with_gate_args(
            codex_cli_args(&request, codex_model(&request, &self.model), &staged)
                .map_err(std::io::Error::other)?,
            gate_args,
        );

        // The Codex CLI binary, resolved by `codex_program`: `NUCLEOS_CODEX_BIN` when set, else the
        // `codex` on PATH. On Windows the npm-installed `codex` is a `.cmd` shim that Rust's `Command`
        // can't spawn by name, so the resolver looks past it to the native executable the shim
        // wraps. Falls back to the bare name when nothing is found, so the spawn error names it.
        let codex_bin = codex_program().unwrap_or_else(|| std::path::PathBuf::from("codex"));
        let mut cmd = Command::new(&codex_bin);
        cmd.args(args);
        apply_run_env(
            &mut cmd,
            child_env,
            token_file.as_ref().map(|file| file.path.as_path()),
        );
        // The registry servers' env values: only here, in the child env, never in an argument.
        for (k, v) in &mcp_env {
            cmd.env(k, v);
        }
        if let Some(dir) = &request.cwd {
            cmd.current_dir(dir);
        }
        // Nothing steerable survives `codex_cli_args`. Stdin carries the prompt (the `-` positional)
        // and is closed right after it, so there is still no channel for a second author.
        cmd.stdin(Stdio::piped());
        cmd.stdout(Stdio::piped());
        cmd.stderr(Stdio::piped());

        // The ONLY `?` from here on, for the reason spelled out in `ClaudeCliRunner`: past the spawn
        // a failure becomes a failed `RunOutcome`, because an `Err` claims no work was done.
        // Through the sandbox door, which sets kill-on-drop and the own process group.
        let crate::sandbox::Contained { killer, child } = start_cli(cmd, &request)?;
        let mut child = child;
        use crate::sandbox::ChildStdio as _;

        // Declared after the child so it drops FIRST, which is what keeps the pid it names ours —
        // see `TreeKiller`. `codex` supervises its own tools, so terminating just the parent orphans
        // a build still holding locks inside the worktree the run was supposed to release.
        let mut tree_killer: Option<TreeKiller> = killer;
        let _cli_pid = crate::execution::runner::cli_pids::register(&request.env, child.id());
        // Held by the kernel so a hard-killed daemon takes the CLI's whole tree with it.
        // Adopted after the door's `TreeKiller`, so Windows may refuse; surface it, never silent.
        if let Some(pid) = child.id()
            && !KEPT_ALIVE.adopt(pid)
        {
            tracing::warn!(pid, "CLI not held by the kill-on-close litter");
        }

        // The prompt, then EOF, from its own task so a large one cannot block the stdout loop. The
        // writer drops at the end of the task, which is the EOF `codex exec` waits for.
        if let Some(mut stdin) = child.take_stdin() {
            let prompt = prompt_with_filter_rule(&request);
            tokio::spawn(async move {
                let _ = stdin.write_all(prompt.as_bytes()).await;
            });
        }

        let stdout = child.take_stdout().expect("stdout piped above");
        let stderr = child.take_stderr().expect("stderr piped above");

        // A schema diet is a hint this runner cannot apply: say so on the run instead of refusing
        // it (the way `denied_tools` is) or dropping it without a word.
        if let Some(note) = schema_diet_note(&request) {
            tracing::warn!("{note}");
            if let Ok(mut shared) = transcript.lock() {
                shared.push_str(&note);
                shared.push('\n');
            }
        }

        // Concurrent, because reading only stdout while the child writes stderr deadlocks the moment
        // the OS stderr pipe buffer fills.
        let stderr_task = tokio::spawn(async move {
            let mut buf = String::new();
            let mut reader = BufReader::new(stderr);
            let _ = reader.read_to_string(&mut buf).await;
            buf
        });

        let mut lines = BufReader::new(stdout).lines();
        let mut stdout_acc = String::new();
        let mut post_launch_error: Option<std::io::Error> = None;
        let mut progress_timeout_elapsed: Option<Duration> = None;
        let mut turns = TurnCounter::default();
        let mut turns_exceeded: Option<i64> = None;
        let mut thread_id = None;
        // Feeds `runs.context_fill` from the rollout while the run works; dropped (aborted) with
        // the body on every way out.
        let mut _fill_mirror: Option<RolloutFillMirror> = None;
        // The same open-tool exemption and terminal-event rule as the Claude body, read from the
        // normalised events, so a long `cargo test` is not mistaken for a hang and a stream that
        // stops before `turn.completed` is not a success.
        let mut open_tools = std::collections::HashSet::<String>::new();
        let mut turn_ended = false;
        let account = crate::accounts::account_of(&request.env).map(str::to_owned);

        loop {
            let next_line = match crate::execution::runner::claude::unless_silent(
                lines.next_line(),
                request.progress_timeout,
                &open_tools,
                crate::execution::runner::claude::OPEN_TOOL_SILENCE,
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
            // Mirrored as it arrives rather than at the end, because the end is exactly what a
            // wall-clock timeout never reaches, and the transcript is all a dropped run leaves.
            if let Ok(mut shared) = transcript.lock() {
                shared.push_str(&line);
                shared.push('\n');
            }
            if thread_id.is_none() {
                thread_id = codex_thread_id(&line);
                if let Some(id) = &thread_id {
                    let _ = session_tx.send(id.clone());
                    // The child's own CODEX_HOME (per-account) wins over the daemon's.
                    let env_of = |key: &str| {
                        request
                            .env
                            .iter()
                            .rev()
                            .find(|(k, _)| k == key)
                            .map(|(_, v)| v.clone())
                            .or_else(|| std::env::var(key).ok())
                    };
                    if let Some(home) = codex_home_dir(
                        env_of("CODEX_HOME"),
                        env_of("USERPROFILE").or_else(|| env_of("HOME")),
                    ) {
                        _fill_mirror = Some(mirror_rollout_fill(
                            home,
                            id.clone(),
                            std::sync::Arc::clone(&context_fill),
                            Duration::from_millis(500),
                        ));
                    }
                }
            }
            // The same brake as the Claude body above, counting `turn.completed` instead of
            // `assistant` — `TurnCounter` knows both, so this path cannot drift out of step
            // with the other by being edited on its own.
            turns.line(&line);
            let events = crate::execution::runner::fold::events_of(&line).1;
            crate::execution::runner::fold::fold_open_tools(&events, &mut open_tools);
            if crate::execution::runner::fold::ends_the_turn(&events) {
                // A turn that ended has no tool call left running, whatever it opened.
                open_tools.clear();
                turn_ended = true;
            }
            crate::execution::runner::auth_watch::report_stream(
                crate::engines::CODEX,
                account.as_deref(),
                &events,
            );
            if over_turn_ceiling(turns.count(), request.max_turns) {
                turns_exceeded = Some(turns.count());
                break;
            }
        }

        // A read error is in the list for the Claude body's reason: nothing is listening any more,
        // and a CLI still alive behind a broken pipe would hold `wait()` until it chose to exit.
        if progress_timeout_elapsed.is_some()
            || turns_exceeded.is_some()
            || post_launch_error.is_some()
        {
            // Kill the whole tree first, so terminating the supervisor cannot orphan its tools.
            drop(tree_killer.take());
            let _ = child.start_kill();
        }

        let status = match child.wait().await {
            Ok(status) => Some(status),
            Err(error) => {
                post_launch_error.get_or_insert(error);
                None
            }
        };
        // The CLI is reaped and stdout has ended, so terminate whatever it left running rather than
        // letting it outlive the run. Bytes already written to stderr stay readable in the pipe after
        // its writers die, so the drain below loses none (and a leftover holding stderr can no
        // longer stall it).
        if let Some(killer) = tree_killer.as_mut() {
            killer.reap();
        }

        let mut stderr_str = stderr_task.await.unwrap_or_default();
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
            stderr_str.push_str(&format!(
                "nucleos: stopped after {reached} turns; this run's ceiling was {}\n",
                request.max_turns.unwrap_or_default()
            ));
        }
        let exit_code = match (progress_timeout_elapsed, turns_exceeded, &post_launch_error) {
            (Some(_), _, _) => PROGRESS_TIMEOUT_EXIT_CODE,
            (None, Some(_), _) => TURN_CEILING_EXIT_CODE,
            // A stream that failed mid-run is a failed run, never a zero exit: the transcript is
            // incomplete, so "succeeded" is a claim this cannot make.
            (None, None, Some(error)) => {
                stderr_str.push_str(&format!("\nnucleos: stream failed after launch: {error}\n"));
                -1
            }
            (None, None, None) => {
                let code = status.and_then(|status| status.code());
                if crate::execution::runner::fold::exits_zero_without_a_result(
                    code,
                    turn_ended,
                    request.steerable,
                ) {
                    stderr_str.push_str(crate::execution::runner::fold::NO_RESULT_NOTE);
                    -1
                } else {
                    code.unwrap_or(-1)
                }
            }
        };

        let usage = codex_extract_usage(&stdout_acc);
        let cost_usd = codex_cost(
            &crate::config::models_config_now(),
            codex_model(&request, &self.model),
            &usage,
        );
        Ok(RunOutcome {
            exit_code,
            stdout: stdout_acc,
            stderr: stderr_str,
            // The thread id from `thread.started` when the stream carried one, else the resumed
            // thread. Never `request.session_id`: that is the run row's pre-generated uuid, which
            // Codex does not know and `codex exec resume` would reject.
            session_id: thread_id.or_else(|| request.resume_session_id.clone()),
            // This tool reports no price, so it is tokens x the model's table entry. A model the
            // table does not know stays unknown, not free — `budget.rs` bills against this field,
            // and a `Some(0.0)` would make every run on this path look like it spent nothing.
            cost_usd,
            input_tokens: usage.input_tokens,
            output_tokens: usage.output_tokens,
            cache_read_tokens: usage.cache_read_tokens,
            cache_creation_tokens: usage.cache_creation_tokens,
            num_turns: usage.num_turns,
            compacted: false,
            model_requested: false,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The outcome's cost is the stream's tokens priced against the model's entry, with Codex's
    /// cached tokens inside `input_tokens`. `models_config_now` is global, so the pure part is tested.
    #[test]
    fn codex_runner_outcome_carries_cost() {
        let usage = codex_extract_usage(
            r#"{"type":"turn.completed","usage":{"input_tokens":1000000,"cached_input_tokens":500000,"output_tokens":100000}}"#,
        );
        let mut models = crate::config::ModelsConfig::default();
        models.model_prices.insert(
            "gpt-test".to_owned(),
            crate::config::ModelPrice {
                input: Some(2.0),
                output: Some(10.0),
                cache_read: Some(0.5),
                ..Default::default()
            },
        );
        // 500k fresh x $2 + 500k cached x $0.5 + 100k out x $10, per million.
        let cost = codex_cost(&models, "gpt-test", &usage).unwrap();
        assert!((cost - 2.25).abs() < 1e-9, "{cost}");
        assert_eq!(codex_cost(&models, "gpt-unknown", &usage), None);
    }

    /// The runner starts its CLI through the sandbox door (`start_cli`), exactly once.
    #[test]
    fn the_codex_runner_starts_through_the_door() {
        let runner = CodexCliRunner {
            model: "gpt-test".to_string(),
            sandbox_mode: None,
            web_search: None,
        };
        let (session_tx, _session_rx) = tokio::sync::mpsc::unbounded_channel();
        let transcript = std::sync::Arc::new(std::sync::Mutex::new(String::new()));
        let launches = crate::execution::runner::request::launches_with_missing_bin(
            "NUCLEOS_CODEX_BIN",
            async {
                let outcome = runner
                    .run_prompt(
                        crate::execution::runner::request::neutral_request("hello"),
                        session_tx,
                        transcript,
                    )
                    .await;
                assert!(outcome.is_err(), "the missing binary fails the spawn");
            },
        );
        assert_eq!(launches, 1);
    }

    /// The Codex child's environment carries the path of the key file, never the key itself.
    #[test]
    fn the_codex_child_env_carries_no_daemon_key() {
        let request_env = vec![
            (
                "NUCLEOS_DAEMON_TOKEN".to_string(),
                "7.request-secret".to_string(),
            ),
            ("NUCLEOS_RUN_ID".to_string(), "42".to_string()),
        ];
        let (child_env, token) = crate::execution::runner::claude::split_daemon_token(&request_env);
        assert_eq!(token, Some("7.request-secret"));
        let file = crate::execution::runner::claude::RunTokenFile::write(token.unwrap()).unwrap();
        let path = file.path.clone();

        let mut cmd = Command::new("codex");
        apply_run_env(&mut cmd, child_env, Some(path.as_path()));
        let envs: std::collections::HashMap<String, Option<String>> = cmd
            .as_std()
            .get_envs()
            .map(|(k, v)| {
                (
                    k.to_string_lossy().into_owned(),
                    v.map(|v| v.to_string_lossy().into_owned()),
                )
            })
            .collect();
        assert_eq!(
            envs.get("NUCLEOS_DAEMON_TOKEN"),
            Some(&None),
            "the key must be explicitly removed from the child: {envs:?}"
        );
        assert!(
            !envs
                .values()
                .flatten()
                .any(|value| value.contains("7.request-secret")),
            "no env value may carry the key: {envs:?}"
        );
        assert_eq!(envs.get("NUCLEOS_RUN_ID"), Some(&Some("42".to_string())));
        assert_eq!(
            envs.get(crate::daemon_client::TOKEN_FILE_VAR),
            Some(&Some(path.display().to_string()))
        );
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "7.request-secret");
        drop(file);
        assert!(!path.exists(), "the key file must not outlive the run");
    }

    fn touch(path: &Path) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, b"").unwrap();
    }

    #[test]
    fn a_shim_dir_resolves_to_the_native_binary_in_the_nested_platform_package() {
        let Some((package, triple)) = codex_native_target() else {
            return;
        };
        let dir = tempfile::tempdir().unwrap();
        let native = dir
            .path()
            .join("node_modules/@openai/codex/node_modules")
            .join(package)
            .join("vendor")
            .join(triple)
            .join("bin/codex.exe");
        touch(&native);
        assert_eq!(codex_native_from_shim(dir.path()), Some(native));
    }

    #[test]
    fn a_shim_dir_falls_back_to_the_vendor_dir_inside_the_codex_package() {
        let Some((_, triple)) = codex_native_target() else {
            return;
        };
        let dir = tempfile::tempdir().unwrap();
        let native = dir
            .path()
            .join("node_modules/@openai/codex/vendor")
            .join(triple)
            .join("bin/codex.exe");
        touch(&native);
        assert_eq!(codex_native_from_shim(dir.path()), Some(native));
    }

    #[test]
    fn a_shim_dir_without_the_native_binary_resolves_to_nothing() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(codex_native_from_shim(dir.path()), None);
        std::fs::create_dir_all(dir.path().join("node_modules/@openai/codex")).unwrap();
        assert_eq!(codex_native_from_shim(dir.path()), None);
    }

    #[test]
    fn codex_is_found_along_a_path_by_its_shim_or_executable_name() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(find_codex_on(dir.path().as_os_str()), None);
        touch(&dir.path().join("codex.cmd"));
        assert_eq!(
            find_codex_on(dir.path().as_os_str()),
            Some(dir.path().join("codex.cmd"))
        );
    }

    fn request_with(tool_policy: ToolPolicy, env: Vec<(String, String)>) -> RunRequest {
        RunRequest {
            prompt: "run the tests".to_string(),
            env,
            cwd: None,
            permission: Permission::Default,
            resume_session_id: None,
            mcp_config: None,
            mcp_job: None,
            mcp_team_run: None,
            tool_policy,
            progress_timeout: None,
            max_turns: None,
            session_id: None,
            fork_session: false,
            include_partial_messages: false,
            images: Vec::new(),
            steerable: false,
            classifier_governs_tools: false,
            mcp_servers: Vec::new(),
            model: None,
            effort: None,
            fallback_model: Vec::new(),
            add_dirs: Vec::new(),
            max_budget_usd: None,
            agents: Vec::new(),
            append_system_prompt: None,
            denied_tools: Vec::new(),
            schema_diet: Vec::new(),
            session_name: None,
            context_window: None,
            messages: None,
            request_tx: None,
            allowed_mcp_tools: None,
            background_tasks: false,
        }
    }

    /// The id the runner sends on `session_tx` is the one `thread.started` carries.
    #[test]
    fn the_thread_id_is_stored_when_it_arrives() {
        assert_eq!(
            codex_thread_id(r#"{"type":"thread.started","thread_id":"T1"}"#).as_deref(),
            Some("T1")
        );
        assert_eq!(
            codex_thread_id(r#"{"type":"turn.started","thread_id":"T1"}"#),
            None
        );
        assert_eq!(codex_thread_id("not json"), None);
    }

    /// A node resuming a stored Codex thread runs `codex exec resume ... <thread>`.
    #[test]
    fn a_codex_node_resume_uses_the_stored_thread() {
        let mut request = request_with(ToolPolicy::Unrestricted, Vec::new());
        request.resume_session_id = Some("T1".to_string());
        let args = codex_cli_args(&request, "gpt-5.6-terra", &CodexStaged::default()).unwrap();
        let exec = args.iter().position(|a| a == "exec").expect("exec");
        assert_eq!(
            args.get(exec + 1).map(String::as_str),
            Some("resume"),
            "{args:?}"
        );
        assert!(args.iter().any(|a| a == "T1"), "{args:?}");
    }

    #[test]
    fn an_unpinned_tree_node_run_gets_workspace_write_fresh_and_resumed() {
        let pinned = |args: &[String]| {
            args.iter()
                .any(|a| a == r#"sandbox_mode="workspace-write""#)
        };
        let mut request = request_with(ToolPolicy::Unrestricted, Vec::new());
        request.cwd = Some(PathBuf::from("work"));
        request.mcp_config = Some(PathBuf::from("mcp.json"));
        let fresh = codex_cli_args(&request, "m", &CodexStaged::default()).unwrap();
        assert!(pinned(&fresh), "{fresh:?}");
        request.resume_session_id = Some("T1".to_string());
        let resumed = codex_cli_args(&request, "m", &CodexStaged::default()).unwrap();
        assert!(pinned(&resumed), "{resumed:?}");
        // No MCP box: nothing is pinned. A pinned sandbox and a chat turn keep their own word.
        request.mcp_config = None;
        let bare = codex_cli_args(&request, "m", &CodexStaged::default()).unwrap();
        assert!(
            !bare.iter().any(|a| a.starts_with("sandbox_mode=")),
            "{bare:?}"
        );
        request.mcp_config = Some(PathBuf::from("mcp.json"));
        let staged = CodexStaged {
            sandbox_mode: Some("read-only"),
            ..CodexStaged::default()
        };
        let own = codex_cli_args(&request, "m", &staged).unwrap();
        assert!(
            own.iter().any(|a| a == r#"sandbox_mode="read-only""#),
            "{own:?}"
        );
        assert!(!pinned(&own), "{own:?}");
        request.tool_policy = ToolPolicy::McpOnly;
        let chat = codex_cli_args(&request, "m", &CodexStaged::default()).unwrap();
        assert!(
            chat.iter().any(|a| a == r#"sandbox_mode="read-only""#),
            "{chat:?}"
        );
    }

    const HANDOFF_ROOTS: &str = r#"sandbox_workspace_write.writable_roots=["C:/x/nodes/r"]"#;

    fn has_override_pair(args: &[String], value: &str) -> bool {
        args.windows(2).any(|w| w[0] == "-c" && w[1] == value)
    }

    #[test]
    fn a_fresh_workspace_write_codex_run_names_its_add_dirs_as_writable_roots() {
        let mut request = request_with(ToolPolicy::Unrestricted, Vec::new());
        request.cwd = Some(PathBuf::from("work"));
        request.mcp_config = Some(PathBuf::from("mcp.json"));
        request.add_dirs = vec![PathBuf::from("C:/x/nodes/r")];
        let args = codex_cli_args(&request, "m", &CodexStaged::default()).unwrap();
        assert!(
            args.iter()
                .any(|a| a == r#"sandbox_mode="workspace-write""#),
            "{args:?}"
        );
        assert!(has_override_pair(&args, HANDOFF_ROOTS), "{args:?}");
        // The directory stays readable through `--add-dir` on a fresh run.
        assert!(
            args.windows(2)
                .any(|w| w[0] == "--add-dir" && w[1] == "C:/x/nodes/r"),
            "{args:?}"
        );
    }

    #[test]
    fn a_read_only_codex_run_gets_no_writable_roots() {
        let mut request = request_with(ToolPolicy::McpOnly, Vec::new());
        request.cwd = Some(PathBuf::from("work"));
        request.mcp_config = Some(PathBuf::from("mcp.json"));
        request.add_dirs = vec![PathBuf::from("C:/x/nodes/r")];
        let args = codex_cli_args(&request, "m", &CodexStaged::default()).unwrap();
        assert!(
            args.iter().any(|a| a == r#"sandbox_mode="read-only""#),
            "{args:?}"
        );
        assert!(
            !args.iter().any(|a| a.contains("writable_roots")),
            "{args:?}"
        );
    }

    #[test]
    fn a_resumed_codex_run_keeps_its_writable_roots() {
        let mut request = request_with(ToolPolicy::Unrestricted, Vec::new());
        request.cwd = Some(PathBuf::from("work"));
        request.mcp_config = Some(PathBuf::from("mcp.json"));
        request.resume_session_id = Some("T1".to_string());
        request.add_dirs = vec![PathBuf::from("C:/x/nodes/r")];
        let args = codex_cli_args(&request, "m", &CodexStaged::default()).unwrap();
        assert!(has_override_pair(&args, HANDOFF_ROOTS), "{args:?}");
    }

    #[test]
    fn without_windowsapps_drops_only_the_store_alias_dir() {
        assert_eq!(
            without_windowsapps(r"C:\a;C:\Users\U\AppData\Local\Microsoft\WindowsApps;C:\b"),
            r"C:\a;C:\b"
        );
        // Case-insensitive, either separator, a trailing slash, empty entries dropped.
        assert_eq!(
            without_windowsapps(r"C:\a;;C:/Users/U/AppData/Local/MICROSOFT/windowsapps/;C:\b\"),
            r"C:\a;C:\b\"
        );
        assert_eq!(
            without_windowsapps(r"C:\Users\U\AppData\Local\Microsoft\WindowsApps\"),
            ""
        );
    }

    #[test]
    fn without_windowsapps_leaves_other_microsoft_dirs() {
        let path =
            r"C:\Program Files\Microsoft\WindowsApps2;C:\Windows\System32\WindowsPowerShell\v1.0";
        assert_eq!(without_windowsapps(path), path);
    }

    #[test]
    fn without_windowsapps_drops_the_msix_package_dir() {
        let msix =
            r"C:\Users\U\AppData\Local\Microsoft\WindowsApps\Microsoft.PowerShell_8wekyb3d8bbwe";
        assert_eq!(
            without_windowsapps(&format!(r"C:\a;{msix};C:\b")),
            r"C:\a;C:\b"
        );
        assert_eq!(
            without_windowsapps(
                r"C:\a;C:\USERS\U\APPDATA\LOCAL\MICROSOFT\WINDOWSAPPS\Microsoft.PowerShell_8wekyb3d8bbwe;C:\b"
            ),
            r"C:\a;C:\b"
        );
        assert_eq!(
            without_windowsapps(
                r"C:\a;C:/Users/U/AppData/Local/Microsoft/WindowsApps/Microsoft.PowerShell_8wekyb3d8bbwe/;C:\b"
            ),
            r"C:\a;C:\b"
        );
    }

    #[test]
    fn without_windowsapps_keeps_windowsapps_lookalikes() {
        let path = r"C:\x\Microsoft\WindowsApps2;C:\Windows\System32\WindowsPowerShell\v1.0\";
        assert_eq!(without_windowsapps(path), path);
    }

    #[test]
    fn without_windowsapps_of_a_clean_path_is_identity() {
        let path = r"C:\Windows\System32;C:\Windows;C:\Projects\cargo\bin";
        assert_eq!(without_windowsapps(path), path);
        assert_eq!(without_windowsapps(""), "");
    }

    #[cfg(windows)]
    #[test]
    fn the_codex_child_env_carries_a_path_without_the_alias() {
        let alias = r"C:\Users\U\AppData\Local\Microsoft\WindowsApps";
        let mut cmd = Command::new("codex");
        apply_path_without_windowsapps(&mut cmd, &[], Some(format!(r"C:\a;{alias};C:\b")));
        let path = cmd
            .as_std()
            .get_envs()
            .find(|(k, _)| k.eq_ignore_ascii_case("PATH"))
            .and_then(|(_, v)| v.map(|v| v.to_string_lossy().into_owned()));
        assert_eq!(path.as_deref(), Some(r"C:\a;C:\b"));

        // The request's own PATH wins over the process one.
        let own = ("PATH".to_string(), format!(r"C:\c;{alias}"));
        let mut cmd = Command::new("codex");
        apply_path_without_windowsapps(&mut cmd, &[&own], Some(r"C:\ignored".to_string()));
        let path = cmd
            .as_std()
            .get_envs()
            .find(|(k, _)| k.eq_ignore_ascii_case("PATH"))
            .and_then(|(_, v)| v.map(|v| v.to_string_lossy().into_owned()));
        assert_eq!(path.as_deref(), Some(r"C:\c"));
    }

    #[cfg(windows)]
    #[test]
    fn the_codex_child_path_keeps_system32_powershell_after_the_strip() {
        let msix =
            r"C:\Users\U\AppData\Local\Microsoft\WindowsApps\Microsoft.PowerShell_8wekyb3d8bbwe";
        let ps = r"C:\WINDOWS\System32\WindowsPowerShell\v1.0\";
        let alias = r"C:\Users\U\AppData\Local\Microsoft\WindowsApps";
        let mut cmd = Command::new("codex");
        apply_path_without_windowsapps(&mut cmd, &[], Some(format!("{msix};{ps};{alias}")));
        let path = cmd
            .as_std()
            .get_envs()
            .find(|(k, _)| k.eq_ignore_ascii_case("PATH"))
            .and_then(|(_, v)| v.map(|v| v.to_string_lossy().into_owned()))
            .expect("a PATH is set");
        assert!(path.contains(r"WindowsPowerShell\v1.0"), "{path}");
        assert!(!path.to_lowercase().contains("windowsapps"), "{path}");
    }

    #[test]
    fn a_codex_request_with_a_schema_diet_builds_args_and_records_the_skipped_hint() {
        let mut request = request_with(ToolPolicy::Unrestricted, Vec::new());
        assert_eq!(schema_diet_note(&request), None);
        request.schema_diet = vec!["PowerShell".to_string(), "Agent".to_string()];
        let args = codex_cli_args(&request, "gpt-5.6-terra", &CodexStaged::default()).unwrap();
        assert!(
            !args.iter().any(|a| a.contains("PowerShell")),
            "the hint is skipped, not passed on: {args:?}"
        );
        let note = schema_diet_note(&request).expect("a skipped hint leaves a note");
        assert!(note.contains("schema_diet not applied"), "{note}");
        assert!(note.contains("PowerShell,Agent"), "{note}");
    }

    #[tokio::test]
    async fn a_codex_request_with_denied_tools_is_still_refused() {
        let mut request = request_with(ToolPolicy::Unrestricted, Vec::new());
        request.denied_tools = vec!["Bash".to_string()];
        let (session_tx, _session_rx) = tokio::sync::mpsc::unbounded_channel();
        let error = CodexCliRunner::for_chat("gpt-5.6-terra".to_string())
            .run_prompt(request, session_tx, Default::default())
            .await
            .expect_err("denied_tools has no counterpart on codex exec");
        assert!(error.to_string().contains("denied_tools"), "{error}");
    }

    fn governed(permission: Permission) -> RunRequest {
        let mut request = request_with(ToolPolicy::Unrestricted, Vec::new());
        request.classifier_governs_tools = true;
        request.permission = permission;
        request
    }

    fn launch(request: &RunRequest, ready: &Result<(), String>) -> Result<Vec<String>, String> {
        codex_launch_args(request, "gpt-5.6-terra", &CodexStaged::default(), ready)
    }

    fn gate_overrides(args: &[String]) -> usize {
        args.iter()
            .filter(|arg| arg.starts_with("hooks.PreToolUse="))
            .count()
    }

    #[test]
    fn a_governed_codex_run_gets_the_gate_hook_and_trust_flag() {
        let args = launch(&governed(Permission::Default), &Ok(())).unwrap();
        assert_eq!(gate_overrides(&args), 1, "{args:?}");
        assert!(
            args.iter().any(|a| a == "--dangerously-bypass-hook-trust"),
            "{args:?}"
        );
        let hook = args
            .iter()
            .position(|a| a.starts_with("hooks.PreToolUse="))
            .unwrap();
        assert_eq!(args[hook - 1], "-c", "{args:?}");
        // The flags stay among the options: the prompt marker is still last.
        assert_eq!(args.last().map(String::as_str), Some("-"), "{args:?}");
        assert!(hook < args.len() - 1, "{args:?}");
    }

    #[test]
    fn a_governed_codex_run_is_refused_when_the_probe_fails() {
        let not_ready = Err("Codex 0.165.2 is installed".to_string());
        let error = launch(&governed(Permission::Default), &not_ready).unwrap_err();
        assert!(error.contains("classifier_governs_tools"), "{error}");
        assert!(error.contains("0.165.2"), "{error}");
    }

    #[test]
    fn an_mcp_only_run_has_exactly_one_pretooluse_override() {
        for governed_run in [true, false] {
            let mut request = governed(Permission::Default);
            request.tool_policy = ToolPolicy::McpOnly;
            request.classifier_governs_tools = governed_run;
            let args = launch(&request, &Ok(())).unwrap();
            assert_eq!(
                gate_overrides(&args),
                1,
                "governed={governed_run}: {args:?}"
            );
            let hook = args
                .iter()
                .find(|a| a.starts_with("hooks.PreToolUse="))
                .unwrap();
            // Only the governed run's hook is the gate wrapper, and it carries the restriction.
            assert_eq!(
                hook.contains("node-gate"),
                governed_run,
                "governed={governed_run}"
            );
            if governed_run {
                assert!(hook.contains("mcp_only"), "{hook}");
            }
            assert!(args.iter().any(|a| a == "--ignore-user-config"), "{args:?}");
            assert!(
                args.iter().any(|a| a == "--dangerously-bypass-hook-trust"),
                "{args:?}"
            );
        }
    }

    #[test]
    fn no_codex_args_contain_two_hooks_pretooluse_keys() {
        for policy in [
            ToolPolicy::Unrestricted,
            ToolPolicy::McpOnly,
            ToolPolicy::None,
        ] {
            for governed_run in [true, false] {
                let mut request = governed(Permission::Default);
                request.tool_policy = policy;
                request.classifier_governs_tools = governed_run;
                let Ok(args) = launch(&request, &Ok(())) else {
                    continue;
                };
                assert!(
                    gate_overrides(&args) <= 1,
                    "{policy:?}/{governed_run}: {args:?}"
                );
                let trust = args
                    .iter()
                    .filter(|a| *a == "--dangerously-bypass-hook-trust")
                    .count();
                assert!(trust <= 1, "{policy:?}/{governed_run}: {args:?}");
            }
        }
    }

    #[test]
    fn assert_single_hook_key_refuses_a_duplicate() {
        let hook = |key: &str| format!("{key}=[]");
        let one = vec!["-c".to_string(), hook("hooks.PreToolUse")];
        assert!(assert_single_hook_key(&one).is_ok());
        let two = vec![
            "-c".to_string(),
            hook("hooks.PreToolUse"),
            "-c".to_string(),
            hook("hooks.PreToolUse"),
        ];
        assert!(
            assert_single_hook_key(&two)
                .unwrap_err()
                .contains("hooks.PreToolUse")
        );
        let post_two = vec![hook("hooks.PostToolUse"), hook("hooks.PostToolUse")];
        assert!(assert_single_hook_key(&post_two).is_err());
        let mixed = vec![hook("hooks.PreToolUse"), hook("hooks.PostToolUse")];
        assert!(assert_single_hook_key(&mixed).is_ok());
    }

    #[test]
    fn bypass_is_accepted_only_with_the_gate_ready() {
        let args = launch(&governed(Permission::Bypass), &Ok(())).unwrap();
        assert_eq!(gate_overrides(&args), 1, "{args:?}");
        let not_ready = Err("never probed".to_string());
        assert!(launch(&governed(Permission::Bypass), &not_ready).is_err());
        // Ungoverned Bypass stays refused, ready or not.
        let mut ungoverned = governed(Permission::Bypass);
        ungoverned.classifier_governs_tools = false;
        let error = launch(&ungoverned, &Ok(())).unwrap_err();
        assert!(error.contains("Permission::Bypass"), "{error}");
    }

    #[test]
    fn plan_and_accept_edits_stay_refused() {
        for permission in [Permission::Plan, Permission::AcceptEdits] {
            for governed_run in [true, false] {
                let mut request = governed(permission);
                request.classifier_governs_tools = governed_run;
                let error = launch(&request, &Ok(())).unwrap_err();
                assert!(error.contains("Permission::"), "{error}");
            }
        }
    }

    #[test]
    fn an_ungoverned_run_gets_no_gate_hook() {
        let request = request_with(ToolPolicy::Unrestricted, Vec::new());
        let args = launch(&request, &Ok(())).unwrap();
        assert_eq!(gate_overrides(&args), 0, "{args:?}");
        assert!(
            !args.iter().any(|a| a == "--dangerously-bypass-hook-trust"),
            "{args:?}"
        );
    }

    #[test]
    fn a_codex_run_with_a_shell_is_told_to_filter_its_test_commands() {
        let request = request_with(
            ToolPolicy::Unrestricted,
            vec![("NUCLEOS_RUN_ID".to_string(), "42".to_string())],
        );
        let args = codex_cli_args(&request, "gpt-5.6-terra", &CodexStaged::default()).unwrap();
        assert_eq!(args.last().map(String::as_str), Some("-"), "{args:?}");
        assert!(
            !args.iter().any(|a| a.contains("run the tests")),
            "{args:?}"
        );
        // The prompt now travels on stdin; this is the text the caller writes there.
        let sent = prompt_with_filter_rule(&request);
        assert!(sent.starts_with("run the tests"), "{sent}");
        assert!(sent.contains("--filter-run"), "{sent}");
    }

    #[test]
    fn an_mcp_only_codex_turn_gets_no_filter_instruction() {
        let request = request_with(
            ToolPolicy::McpOnly,
            vec![("NUCLEOS_RUN_ID".to_string(), "42".to_string())],
        );
        let args = codex_cli_args(&request, "gpt-5.6-terra", &CodexStaged::default()).unwrap();
        assert_eq!(args.last().map(String::as_str), Some("-"), "{args:?}");
        assert_eq!(prompt_with_filter_rule(&request), "run the tests");
    }
}
