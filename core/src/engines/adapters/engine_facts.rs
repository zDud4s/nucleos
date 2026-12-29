//! Per-engine facts the daemon core needs but must not branch on a name for (the engine-name guard,
//! `tests/engine_names.rs`): the caller passes an engine id and gets a plain answer. The one place
//! outside an engine's own directory that may compare ids, because it lives under `adapters/`.

use std::path::{Path, PathBuf};

use crate::engines::CODEX;

/// Whether the engine's `input_tokens` already INCLUDES its cached tokens (Codex), so the fresh
/// input billed at the full rate is `input - cache_read`. Claude's excludes them.
pub fn input_tokens_include_cache(engine: &str) -> bool {
    engine == CODEX
}

/// Whether the engine's hook can park a call until the owner answers (Claude's `ask`). An engine
/// whose gate is a wrapper process (Codex) cannot wait, so an `asking` or `pending_approval`
/// answer must be refused outright.
pub fn gate_can_wait_for_owner(engine: &str) -> bool {
    engine != CODEX
}

/// Whether the engine's CLI has no tool walls of its own, so the node gate must apply the role
/// table itself. Claude keeps its cockpit tool walls.
pub fn gate_enforces_roles(engine: &str) -> bool {
    engine == CODEX
}

/// Whether a tree node's launch path can continue a session of `engine` once the launch is held to
/// that engine (`keep_engine`): the default runner reads its own session ids, and the Codex runner
/// continues a stored thread with `codex exec resume`. Any other engine restarts cold.
pub fn node_resume_supported(engine: &str) -> bool {
    engine == crate::engines::CLAUDE || engine == CODEX
}

/// Whether the engine's models sit on the tier ladder a retry climbs (haiku, sonnet, opus). Only
/// the default engine's do; no other engine's launch is ever raised to one of them.
pub fn models_are_ranked(engine: &str) -> bool {
    engine == crate::engines::CLAUDE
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
    if base == "cmd" {
        return unwrapped_cmd_command(it);
    }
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

/// The inner command of `cmd [/d] [/s] /c "<inner>"` (the arguments after the program), as a
/// PowerShell line, or `None`. Exactly one argument must follow `/c`. An inner command that uses
/// a cmd or PowerShell escape (`^`, `%`, `!`, a backtick, `$(`) does not unwrap, because the two
/// shells would read it differently. A lone `&` outside quotes (cmd's "run both") becomes `;`,
/// which means the same in PowerShell; `&&`, `||` and `|` are kept.
fn unwrapped_cmd_command(mut it: std::vec::IntoIter<String>) -> Option<String> {
    loop {
        match it.next()?.to_ascii_lowercase().as_str() {
            "/d" | "/s" => {}
            "/c" => break,
            _ => return None,
        }
    }
    let inner = it.next()?;
    if it.next().is_some() || inner.contains(['^', '%', '!', '`']) || inner.contains("$(") {
        return None;
    }
    // Root cause: cmd has no single quotes, so an operator inside `'...'` is still a cmd operator
    // while PowerShell would read it as text. Track only `"` and refuse that combination.
    if inner.contains('\'') {
        let mut in_double = false;
        for c in inner.chars() {
            if c == '"' {
                in_double = !in_double;
            } else if !in_double && matches!(c, '&' | '|' | '<' | '>' | '(' | ')') {
                return None;
            }
        }
    }
    let mut out = String::new();
    let mut quote: Option<char> = None;
    let mut chars = inner.chars().peekable();
    while let Some(c) = chars.next() {
        match quote {
            Some(q) => {
                if c == q {
                    quote = None;
                }
                out.push(c);
            }
            None if c == '\'' || c == '"' => {
                quote = Some(c);
                out.push(c);
            }
            None if c == '&' && chars.peek() == Some(&'&') => {
                chars.next();
                out.push_str("&&");
            }
            None if c == '&' => {
                // `2>&1` and `<&` are redirections, not separators.
                if out.ends_with(['>', '<']) {
                    return None;
                }
                out.truncate(out.trim_end().len());
                out.push(';');
            }
            None => out.push(c),
        }
    }
    Some(out)
}

/// Takes one argument off the front of `s` the way `split_args` reads it, returning it and the
/// text after it (leading whitespace of the rest removed). `None` for an unterminated quote or a
/// closing quote that is not followed by whitespace.
fn take_arg(s: &str) -> Option<(String, &str)> {
    let s = s.trim_start();
    let first = s.chars().next()?;
    let mut arg = String::new();
    if first == '\'' || first == '"' {
        let mut iter = s.char_indices().skip(1).peekable();
        let end = loop {
            let (i, next) = iter.next()?;
            if next != first {
                arg.push(next);
            } else if first == '\'' && iter.peek().is_some_and(|&(_, n)| n == '\'') {
                iter.next();
                arg.push('\'');
            } else {
                break i + next.len_utf8();
            }
        };
        let rest = &s[end..];
        if rest.chars().next().is_some_and(|n| !n.is_whitespace()) {
            return None;
        }
        return Some((arg, rest.trim_start()));
    }
    let end = s.find(char::is_whitespace).unwrap_or(s.len());
    Some((s[..end].to_owned(), s[end..].trim_start()))
}

/// A path as one comparable string: `/` for `\`, lower case, no trailing separator.
fn comparable_path(path: &str) -> String {
    path.replace('\\', "/")
        .to_ascii_lowercase()
        .trim_end_matches('/')
        .to_owned()
}

/// The command a NucleOS run wrapper line runs, or `None`. The line is
/// `[&] <exe> --filter-run --log <dir> -- <command>`, and it unwraps only when `<exe>` is
/// `trusted_exe` and `<dir>` lies under `run_output_root` with no `..` in it (compared with `/`
/// equal to `\` and ignoring case). The command after `--` is returned as written, to be judged as
/// the whole line.
pub fn unwrapped_filter_run(
    command: &str,
    trusted_exe: &Path,
    run_output_root: &Path,
) -> Option<String> {
    let mut rest = command.trim();
    if let Some(after) = rest.strip_prefix('&')
        && after.starts_with(char::is_whitespace)
    {
        rest = after.trim_start();
    }
    let (exe, rest) = take_arg(rest)?;
    if comparable_path(&exe) != comparable_path(&trusted_exe.to_string_lossy()) {
        return None;
    }
    let (flag, rest) = take_arg(rest)?;
    if flag != "--filter-run" {
        return None;
    }
    let (flag, rest) = take_arg(rest)?;
    if flag != "--log" {
        return None;
    }
    let before_dir = rest;
    let (dir, rest) = take_arg(rest)?;
    // Root cause: the log dir was only blocklist-checked, so a character the blocklist missed (a
    // quote, a comma, a typographic quote PowerShell treats as a quote) survived into the line
    // PowerShell later runs. Allow only plain path characters, and no quote in the raw token other
    // than one enclosing pair.
    if !dir
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | ' ' | '.' | ':' | '\\' | '/' | '-'))
    {
        return None;
    }
    let raw = before_dir[..before_dir.len() - rest.len()].trim();
    let bare = match raw.chars().next() {
        Some(q @ ('"' | '\'')) if raw.len() >= 2 && raw.ends_with(q) => &raw[1..raw.len() - 1],
        _ => raw,
    };
    if bare.contains(['\'', '"']) {
        return None;
    }
    let dir = comparable_path(&dir);
    let root = comparable_path(&run_output_root.to_string_lossy());
    if dir.split('/').any(|part| part == "..") || !dir.starts_with(&format!("{root}/")) {
        return None;
    }
    let (separator, inner) = take_arg(rest)?;
    (separator == "--" && !inner.is_empty() && !inner.contains(['\n', '\r']))
        .then(|| inner.to_owned())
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

    #[test]
    fn a_cmd_wrapper_unwraps_to_a_semicolon_sequence() {
        assert_eq!(
            unwrapped_shell_command(
                "codex",
                r#"cmd.exe /d /c "rg -n -C 12 x core\src\a.rs & git status --short""#,
                true
            )
            .as_deref(),
            Some(r"rg -n -C 12 x core\src\a.rs; git status --short")
        );
        // `/s`, a bare `cmd`, and the operators that mean the same in both shells stay as they are.
        assert_eq!(
            unwrapped_shell_command(
                "codex",
                r#"cmd /s /c "git status && git log -1 | rg x""#,
                true
            )
            .as_deref(),
            Some("git status && git log -1 | rg x")
        );
        assert_eq!(
            unwrapped_shell_command("codex", r#"cmd /c "ls""#, true).as_deref(),
            Some("ls")
        );
        // cmd has no single quotes, so a `&` inside them is still an operator: no unwrap.
        assert_eq!(
            unwrapped_shell_command("codex", r#"cmd /c "rg 'a & b' f & ls""#, true),
            None
        );
    }

    #[test]
    fn a_cmd_wrapper_with_a_single_quoted_operator_does_not_unwrap() {
        for line in [
            r#"cmd /d /c "rg 'x & calc' f""#,
            r#"cmd /c "rg 'a > out.txt' f""#,
            r#"cmd /c "rg 'a | b' f""#,
            r#"cmd /c "rg 'a < b' f""#,
            r#"cmd /c "rg '(a)' f""#,
        ] {
            assert_eq!(unwrapped_shell_command("codex", line, true), None, "{line}");
        }
    }

    #[test]
    fn the_run_wrapper_refuses_shell_metacharacters_in_the_log_dir_and_a_newline_tail() {
        use std::path::Path;
        let exe = Path::new(r"C:\nucleos-dev\run\nucleos-core.exe");
        let root = Path::new(r"C:\Users\x\AppData\Local\nucleos\run-output");
        let own_exe = r"C:\nucleos-dev\run\nucleos-core.exe";
        let base = r"C:\Users\x\AppData\Local\nucleos\run-output";
        let inner = r"python scripts\heavy.py x";
        // Positive control.
        let ok = format!(r"{own_exe} --filter-run --log {base}\7 -- {inner}");
        assert_eq!(unwrapped_filter_run(&ok, exe, root).as_deref(), Some(inner));
        for line in [
            format!(r"{own_exe} --filter-run --log {base}\7;calc -- {inner}"),
            format!(r"{own_exe} --filter-run --log {base}\$(calc) -- {inner}"),
            format!(r#"{own_exe} --filter-run --log "{base}\$(calc)" -- {inner}"#),
            format!(r#"{own_exe} --filter-run --log '{base}\7`calc' -- {inner}"#),
            format!(r#"{own_exe} --filter-run --log "{base}\7&calc" -- {inner}"#),
            format!(r#"{own_exe} --filter-run --log "{base}\7|calc" -- {inner}"#),
            format!(r#"{own_exe} --filter-run --log "{base}\7>x" -- {inner}"#),
            format!(r#"{own_exe} --filter-run --log "{base}\{{7}}" -- {inner}"#),
            format!("{own_exe} --filter-run --log \"{base}\\7\ncalc\" -- {inner}"),
            format!("{own_exe} --filter-run --log {base}\\7 -- a\nb"),
        ] {
            assert_eq!(unwrapped_filter_run(&line, exe, root), None, "{line:?}");
        }
    }

    #[test]
    fn the_run_wrapper_accepts_only_plain_path_characters_in_the_log_dir() {
        use std::path::Path;
        let exe = Path::new(r"C:\nucleos-dev\run\nucleos-core.exe");
        let root = Path::new(r"C:\Users\x\AppData\Local\nucleos\run-output");
        let own_exe = r"C:\nucleos-dev\run\nucleos-core.exe";
        let base = r"C:\Users\x\AppData\Local\nucleos\run-output";
        let inner = r"python scripts\heavy.py x";
        // Positive controls: only `[A-Za-z0-9_ .:\\/-]`, unquoted and quoted (a space needs quotes).
        let ok = format!(r"{own_exe} --filter-run --log {base}\Run_7-a.b -- {inner}");
        assert_eq!(unwrapped_filter_run(&ok, exe, root).as_deref(), Some(inner));
        let ok_spaced = format!(r#"{own_exe} --filter-run --log "{base}\run 7" -- {inner}"#);
        assert_eq!(
            unwrapped_filter_run(&ok_spaced, exe, root).as_deref(),
            Some(inner)
        );
        let mut lines = vec![format!(
            r"{own_exe} --filter-run --log {base}\a'b -- ls ' ; calc ; ' '' -- {inner}"
        )];
        for bad in [
            "'", "\"", ",", "#", "@", "%", "!", "=", "+", "\u{2018}", "\u{2019}", "\u{201C}",
            "\u{201D}", "\u{2013}", "\u{2014}",
        ] {
            lines.push(format!(
                r#"{own_exe} --filter-run --log "{base}\7{bad}x" -- {inner}"#
            ));
            lines.push(format!(
                r"{own_exe} --filter-run --log {base}\7{bad}x -- {inner}"
            ));
        }
        for line in lines {
            assert_eq!(unwrapped_filter_run(&line, exe, root), None, "{line:?}");
        }
    }

    #[test]
    fn a_cmd_wrapper_with_caret_percent_or_bang_does_not_unwrap() {
        for inner in [
            "echo a^&b",
            "echo %PATH%",
            "echo hi!",
            "echo `id`",
            "echo $(whoami)",
        ] {
            let line = format!(r#"cmd.exe /d /c "{inner}""#);
            assert_eq!(
                unwrapped_shell_command("codex", &line, true),
                None,
                "{line}"
            );
        }
        // Not a single quoted argument after `/c`.
        assert_eq!(
            unwrapped_shell_command("codex", "cmd /c ls & whoami", true),
            None
        );
        assert_eq!(
            unwrapped_shell_command("codex", r#"cmd /c "ls" extra"#, true),
            None
        );
    }

    #[test]
    fn a_cmd_wrapper_is_unwrapped_for_codex_on_windows_only() {
        let line = r#"cmd.exe /d /c "git status & git log -1""#;
        assert_eq!(unwrapped_shell_command("claude", line, true), None);
        assert_eq!(unwrapped_shell_command("codex", line, false), None);
        assert!(unwrapped_shell_command("codex", line, true).is_some());
    }

    #[test]
    fn the_run_wrapper_unwraps_only_for_the_daemons_own_exe_and_log_dir() {
        use std::path::Path;
        let exe = Path::new(r"C:\nucleos-dev\run\nucleos-core.exe");
        let root = Path::new(r"C:\Users\x\AppData\Local\nucleos\run-output");
        let inner = r"python scripts\heavy.py --agent leaf-x cargo fmt -p nucleos-core";
        let log = r"C:\Users\x\AppData\Local\nucleos\run-output\7";
        let log_fwd = log.replace('\\', "/");
        let own_exe = r"C:\nucleos-dev\run\nucleos-core.exe";
        for line in [
            // Quoted and unquoted, with and without the call operator, `/` for `\`, any case.
            format!(r#""{own_exe}" --filter-run --log "{log}" -- {inner}"#),
            format!(
                "& 'C:/nucleos-dev/run/nucleos-core.exe' --filter-run --log '{log}' -- {inner}"
            ),
            format!(r"C:\NUCLEOS-DEV\run\nucleos-core.exe --filter-run --log {log} -- {inner}"),
            format!(
                r#"& "c:/nucleos-dev/run/nucleos-core.exe" --filter-run --log {log_fwd} -- {inner}"#
            ),
        ] {
            assert_eq!(
                unwrapped_filter_run(&line, exe, root).as_deref(),
                Some(inner),
                "{line}"
            );
        }
        for line in [
            // Another executable.
            format!(r"C:\evil\nucleos-core.exe --filter-run --log {log} -- {inner}"),
            format!(r"C:\nucleos-dev\run\other.exe --filter-run --log {log} -- {inner}"),
            // A log directory outside the run-output root, or one that climbs out of it.
            format!(r"{own_exe} --filter-run --log C:\elsewhere\7 -- {inner}"),
            format!(
                r"{own_exe} --filter-run --log C:\Users\x\AppData\Local\nucleos\run-output\..\..\x -- {inner}"
            ),
            // No `--`.
            format!(r"{own_exe} --filter-run --log {log} {inner}"),
            // `--log` only after the `--`.
            format!(r"{own_exe} --filter-run -- --log {log} {inner}"),
            // No `--filter-run`.
            format!(r"{own_exe} --log {log} -- {inner}"),
            // Nothing to run after the `--`.
            format!(r"{own_exe} --filter-run --log {log} --"),
        ] {
            assert_eq!(unwrapped_filter_run(&line, exe, root), None, "{line}");
        }
    }
}
