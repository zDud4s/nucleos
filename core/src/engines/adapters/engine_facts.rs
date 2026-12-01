//! Per-engine facts the daemon core needs but must not branch on a name for (the engine-name guard,
//! `tests/engine_names.rs`): the caller passes an engine id and gets a plain answer. The one place
//! outside an engine's own directory that may compare ids, because it lives under `adapters/`.

use std::path::PathBuf;

use crate::engines::CODEX;

/// Whether the engine's `input_tokens` already INCLUDES its cached tokens (Codex), so the fresh
/// input billed at the full rate is `input - cache_read`. Claude's excludes them.
pub fn input_tokens_include_cache(engine: &str) -> bool {
    engine == CODEX
}

/// Whether the engine's hook can park a call until the owner answers (Claude's `ask`). An engine
/// whose gate is a wrapper process (Codex) cannot wait, so an `asking` or `pending_approval`
/// answer must be refused outright (owner decision D8).
pub fn gate_can_wait_for_owner(engine: &str) -> bool {
    engine != CODEX
}

/// Whether the engine's CLI has no tool walls of its own, so the node gate must apply the role
/// table itself (D4). Claude keeps its cockpit tool walls.
pub fn gate_enforces_roles(engine: &str) -> bool {
    engine == CODEX
}

/// Whether a tree node's launch path can continue a session of `engine` once the launch is held to
/// that engine (`keep_engine`): the default runner reads its own session ids, and the Codex runner
/// continues a stored thread with `codex exec resume`. Any other engine restarts cold.
pub fn node_resume_supported(engine: &str) -> bool {
    engine == crate::engines::CLAUDE || engine == CODEX
}

/// The sandbox mode that makes the engine's run read-only, or `None` when it has no such mode of
/// its own (its read-only phases rely on the daemon gate's phase walls alone).
pub fn read_only_sandbox(engine: &str) -> Option<&'static str> {
    (engine == CODEX).then_some("read-only")
}

/// The sandbox mode a tree node runs in when it may change files, or `None` when the engine has no
/// such mode of its own. Named explicitly so the run does not depend on the user's own Codex config.
pub fn write_sandbox(engine: &str) -> Option<&'static str> {
    (engine == CODEX).then_some("workspace-write")
}

/// The tool name the gate classifies a call of `engine` under. Codex sends every shell call as
/// `Bash`, but on a Windows host the line is PowerShell, so it is read as such; a POSIX host keeps
/// `Bash`. Claude's tool names are already exact and pass through unchanged.
pub fn classified_tool_name<'a>(engine: &str, tool_name: &'a str, windows_host: bool) -> &'a str {
    if engine == CODEX && windows_host && matches!(tool_name, "Bash" | "shell") {
        "PowerShell"
    } else {
        tool_name
    }
}

/// Splits a command line into its arguments, unquoting each one: a single-quoted argument turns
/// `''` into `'`, a double-quoted one just loses its quotes. `None` for an unterminated quote or a
/// closing quote that is not followed by whitespace.
fn split_args(line: &str) -> Option<Vec<String>> {
    let mut out = Vec::new();
    let mut chars = line.chars().peekable();
    while let Some(&c) = chars.peek() {
        if c.is_whitespace() {
            chars.next();
            continue;
        }
        let mut arg = String::new();
        if c == '\'' || c == '"' {
            chars.next();
            loop {
                let next = chars.next()?;
                if next != c {
                    arg.push(next);
                } else if c == '\'' && chars.peek() == Some(&'\'') {
                    chars.next();
                    arg.push('\'');
                } else {
                    break;
                }
            }
            if chars.peek().is_some_and(|n| !n.is_whitespace()) {
                return None;
            }
        } else {
            while let Some(&n) = chars.peek() {
                if n.is_whitespace() {
                    break;
                }
                arg.push(n);
                chars.next();
            }
        }
        out.push(arg);
    }
    Some(out)
}

/// The inner command of a Codex PowerShell wrapper line on a Windows host, or `None`. Codex sends
/// every shell call as `pwsh.exe -NoProfile -Command '<code>'`; the classifier would see inline
/// code, so the gate judges the one quoted argument instead. Only the plain shape unwraps: the
/// program is `pwsh`/`powershell`, followed by `-NoProfile`/`-NoLogo`/`-NonInteractive` or
/// `-ExecutionPolicy <value>`, then `-Command`/`-c` and exactly one argument.
pub fn unwrapped_shell_command(engine: &str, command: &str, windows_host: bool) -> Option<String> {
    if engine != CODEX || !windows_host {
        return None;
    }
    let mut it = split_args(command.trim())?.into_iter();
    let program = it.next()?.to_ascii_lowercase();
    let base = program.rsplit(['/', '\\']).next().unwrap_or(&program);
    let base = base.strip_suffix(".exe").unwrap_or(base);
    if base != "pwsh" && base != "powershell" {
        return None;
    }
    loop {
        match it.next()?.to_ascii_lowercase().as_str() {
            "-noprofile" | "-nologo" | "-noninteractive" => {}
            "-executionpolicy" => {
                it.next()?;
            }
            "-command" | "-c" => break,
            _ => return None,
        }
    }
    let inner = it.next()?;
    it.next().is_none().then_some(inner)
}

/// Rewrites the Claude tool names in a refusal into the forms `engine`'s gate admits; any other
/// engine's reason is returned as it is.
pub fn engine_reason(engine: &str, reason: &str) -> String {
    if engine != CODEX {
        return reason.to_owned();
    }
    reason
        .replace(
            "read with Read/Grep/Glob",
            "read with `Get-Content`/`Select-String`",
        )
        .replace(
            "change files with Edit/Write",
            "change files with `apply_patch`",
        )
        .replace(
            "edit files with the Edit or Write tool",
            "edit files with `apply_patch`",
        )
}

/// The refusal for `tool_name` when a run is limited to the daemon's own MCP tools, or `None` when
/// the tool is one of them. Applied by the node gate to a call that claims `mcp_only`.
pub fn mcp_only_refusal(tool_name: &str) -> Option<&'static str> {
    use crate::execution::runner::{CODEX_MCP_ONLY_DENIAL, DAEMON_MCP_TOOL_PREFIX};
    (!tool_name.starts_with(DAEMON_MCP_TOOL_PREFIX)).then_some(CODEX_MCP_ONLY_DENIAL)
}

/// The directory of the Codex CLI's own config: `$CODEX_HOME` when set, else `.codex` under the
/// user's home. `None` when the machine has neither.
pub fn codex_config_dir() -> Option<PathBuf> {
    let home = std::env::var("USERPROFILE")
        .ok()
        .or_else(|| std::env::var("HOME").ok());
    crate::execution::runner::codex_home_dir(std::env::var("CODEX_HOME").ok(), home)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_wrapper_engine_cannot_wait_and_needs_roles() {
        assert!(gate_can_wait_for_owner("claude"));
        assert!(!gate_can_wait_for_owner("codex"));
        assert!(!gate_enforces_roles("claude"));
        assert!(gate_enforces_roles("codex"));
        assert!(input_tokens_include_cache("codex"));
        assert!(!input_tokens_include_cache("claude"));
        assert_eq!(read_only_sandbox("codex"), Some("read-only"));
        assert_eq!(read_only_sandbox("claude"), None);
    }

    #[test]
    fn node_resume_covers_the_default_runner_and_codex_only() {
        assert!(node_resume_supported("claude"));
        assert!(node_resume_supported("codex"));
        assert!(!node_resume_supported("agy"));
        assert!(!node_resume_supported("local"));
    }

    #[test]
    fn mcp_only_refuses_everything_but_the_daemon_tools() {
        assert!(mcp_only_refusal("mcp__nucleos__x").is_none());
        assert!(mcp_only_refusal("Bash").is_some());
        assert!(mcp_only_refusal("mcp__other__x").is_some());
        assert!(mcp_only_refusal("").is_some());
    }

    #[test]
    fn a_codex_powershell_wrapper_unwraps_to_its_inner_command() {
        let rg = r#""C:\Program Files\PowerShell\7\pwsh.exe" -NoProfile -Command 'rg -n "LaunchRoute|from_choice" core/src/execution/runs/launch_route.rs'"#;
        assert_eq!(
            unwrapped_shell_command("codex", rg, true).as_deref(),
            Some(r#"rg -n "LaunchRoute|from_choice" core/src/execution/runs/launch_route.rs"#)
        );
        let gc = r#""C:\x\pwsh.exe" -NoProfile -Command 'Get-Content -Raw .agents/skills/orchestrate-node/SKILL.md'"#;
        assert_eq!(
            unwrapped_shell_command("codex", gc, true).as_deref(),
            Some("Get-Content -Raw .agents/skills/orchestrate-node/SKILL.md")
        );
        let variant = r#"powershell -NoLogo -NonInteractive -ExecutionPolicy Bypass -c "ls""#;
        assert_eq!(
            unwrapped_shell_command("codex", variant, true).as_deref(),
            Some("ls")
        );
        assert_eq!(
            unwrapped_shell_command("codex", "pwsh -Command 'echo ''hi'''", true).as_deref(),
            Some("echo 'hi'")
        );
    }

    #[test]
    fn only_the_plain_codex_windows_wrapper_unwraps() {
        let plain = "pwsh -NoProfile -Command 'ls'";
        assert_eq!(unwrapped_shell_command("claude", plain, true), None);
        assert_eq!(unwrapped_shell_command("codex", plain, false), None);
        assert_eq!(
            unwrapped_shell_command("codex", "pwsh -EncodedCommand abc", true),
            None
        );
        assert_eq!(
            unwrapped_shell_command("codex", "pwsh -File x.ps1", true),
            None
        );
        assert_eq!(
            unwrapped_shell_command("codex", "pwsh -Command 'a' extra", true),
            None
        );
        assert_eq!(unwrapped_shell_command("codex", "bash -c 'ls'", true), None);
    }
}
