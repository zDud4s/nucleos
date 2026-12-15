//! The leaf self-check admission: a tree leaf may run its self-check lines (see
//! `classifier::leaf_self_check_form`) that the classifier would otherwise park as unrecognized.
//!
//! And the leaf cargo refusal: in a tree leaf run, any other cargo command that compiles or tests is
//! denied, because that is the gate's work. The refusal only refuses; what it lets through still has
//! to earn its verdict from every rule after it.

use super::node_context::docs_heavy_wrapper_inner;
use super::run_cache::RunFacts;
use super::*;
use crate::command_reader::{self, Context, Parsed, Shell};

/// PURE: `autonomy.leaf_self_check` of a `speed.yaml` text. Absent, mistyped or unreadable is
/// `false`, the closed side.
pub(super) fn leaf_self_check_from_yaml(text: &str) -> bool {
    serde_yaml::from_str::<serde_yaml::Value>(text)
        .ok()
        .and_then(|doc| doc.get("autonomy")?.get("leaf_self_check")?.as_bool())
        .unwrap_or(false)
}

/// Whether the project's `speed.yaml` turns the leaf's `cargo check -p <crate> --tests` on. Read
/// from the MAIN checkout, never from the run's own worktree: the run could flip a switch it holds.
fn leaf_self_check_enabled(cwd: &Path) -> bool {
    cwd.ancestors()
        .find_map(crate::governance::autopilot::main_checkout_of)
        .is_some_and(|main| {
            std::fs::read_to_string(main.join(".nucleos/workflow/speed.yaml"))
                .is_ok_and(|text| leaf_self_check_from_yaml(&text))
        })
}

/// Whether this call is a tree leaf's self-check: an `unrecognized` shell line that is exactly
/// one of the forms `classifier::leaf_self_check_form` admits, run by a `Leaf`, with the broker
/// scripts byte-identical to the main checkout's. The cheap pure parse goes first, and the role is
/// read only once it matched. Never lifts a `deny` or a destructive class.
pub(super) async fn leaf_self_check_admitted(
    state: &AppState,
    payload: &PreToolUsePayload,
    run_id: i64,
    cwd: Option<&str>,
    classification: &classifier::Classification,
) -> bool {
    if classification.action_class != "unrecognized"
        || !matches!(payload.tool_name.as_str(), "Bash" | "PowerShell")
    {
        return false;
    }
    let (Some(command), Some(cwd)) = (
        payload.tool_input.get("command").and_then(Value::as_str),
        cwd.map(Path::new),
    ) else {
        return false;
    };
    // Off the async worker: it reads files and waits on `git`, and the caller's time limit can
    // only fire while this future yields.
    let (command, cwd) = (command.to_owned(), cwd.to_path_buf());
    // Only a line naming a self-check script is worth explaining when it is refused.
    let named = command.contains("heavy.py") || command.contains("check_invariants.py");
    let (form, intact) = tokio::task::spawn_blocking(move || {
        let form = classifier::leaf_self_check_form(&command, leaf_self_check_enabled(&cwd));
        (
            form,
            form && classifier::leaf_self_check_scripts_intact(&cwd, &command),
        )
    })
    .await
    .unwrap_or_default();
    if !intact {
        if named {
            let refused_by = if form { "scripts" } else { "form" };
            tracing::info!(run_id, refused_by, "leaf self-check not admitted");
        }
        return false;
    }
    let caller = crate::role_policy::Caller {
        agent_id: payload.agent_id.clone(),
        agent_type: payload.agent_type.clone(),
        // A call with subagent markers but no usable `agent_id` must not resolve to a leaf.
        subagent: payload.subagent,
    };
    let role = crate::role_policy::resolve(&state.pool, &caller, Some(run_id)).await;
    let leaf = matches!(role, crate::role_policy::Role::Leaf);
    if !leaf {
        tracing::info!(
            run_id,
            ?role,
            agent_id = ?caller.agent_id,
            subagent = caller.subagent,
            refused_by = "role",
            "leaf self-check not admitted"
        );
    }
    leaf
}

/// The action class of the cargo refusal. It is information about the rule, so `denials` never
/// counts it.
const LEAF_CARGO_CLASS: &str = "leaf-cargo";

/// The subcommands, with cargo's short aliases, that compile or run the code.
const COMPILING: &[&str] = &[
    "test", "t", "nextest", "build", "b", "check", "c", "clippy", "run", "r", "bench", "doc", "d",
    "rustc",
];

/// Words that stand in front of a program and run it.
const PREFIXES: &[&str] = &[
    "!", "{", "&", "if", "then", "else", "elif", "while", "until", "do", "time", "env", "command",
    "exec", "nohup", "nice", "timeout", "stdbuf",
];

/// The refusal of a leaf run's compiling cargo command, or `None` when this rule has nothing to say.
pub(super) fn leaf_cargo_decision(
    payload: &PreToolUsePayload,
    facts: Option<&RunFacts>,
    cwd: Option<&str>,
) -> Option<Json<Decision>> {
    let node = facts?.node.as_ref().filter(|node| node.kind == "leaf")?;
    if !matches!(payload.tool_name.as_str(), "Bash" | "PowerShell") {
        return None;
    }
    let command = payload.tool_input.get("command").and_then(Value::as_str)?;
    if !runs_compiling_cargo(command, classifier::shell_for(&payload.tool_name)) {
        return None;
    }
    // Read only once the line is known to compile: it is a file read.
    let self_check = cwd.is_some_and(|cwd| leaf_self_check_enabled(Path::new(cwd)));
    if classifier::leaf_self_check_form(command, self_check) {
        return None;
    }
    tracing::info!(
        run_id = payload.run_id,
        action_class = LEAF_CARGO_CLASS,
        "pretooluse-decision: refused a leaf's compiling cargo command"
    );
    Some(Json(Decision {
        decision: "deny".to_owned(),
        reason: refusal(&node.id, self_check),
    }))
}

/// PURE: the refusal text, naming what the leaf may run instead.
fn refusal(node_id: &str, self_check: bool) -> String {
    let heavy = format!("python scripts/heavy.py --agent leaf-{node_id}");
    let mut reason = format!(
        "a leaf does not run cargo test, nor any other cargo command that compiles: tests are the \
         gate's. A leaf writing failing tests declares `red_expected: [<names>]` in its report. \
         You may run `{heavy} cargo fmt -p <crate>` and `{heavy} python \
         scripts/check_invariants.py`"
    );
    if self_check {
        reason.push_str(&format!(
            ", and `{heavy} cargo check -p <crate> --tests` (or `cargo clippy` in the same form)"
        ));
    }
    reason.push('.');
    reason
}

/// PURE: whether any command the line runs compiles or tests through cargo. A line the parser
/// cannot read is still scanned, by the reader that never refuses.
pub(super) fn runs_compiling_cargo(command: &str, shell: Shell) -> bool {
    if shell == Shell::Posix
        && let Parsed::Commands(commands) = command_reader::parse(command, shell)
    {
        return commands
            .iter()
            .filter(|command| command.context != Context::ForValues)
            .any(|command| {
                segment_compiles(&command.text)
                    || command.spelled.as_deref().is_some_and(segment_compiles)
            });
    }
    command_reader::segments(command, shell)
        .into_iter()
        .any(segment_compiles)
}

/// PURE: whether one command, behind its assignments, wrappers and `heavy.py`, is a compiling cargo.
fn segment_compiles(segment: &str) -> bool {
    let mut rest = segment;
    let mut wrapped = false;
    loop {
        if let Some(inner) = docs_heavy_wrapper_inner(rest) {
            rest = inner;
            continue;
        }
        let Some((word, tail)) = classifier::split_first_token(rest) else {
            return false;
        };
        let name = word
            .rsplit(['/', '\\'])
            .next()
            .unwrap_or(&word)
            .to_ascii_lowercase();
        let name = name.strip_suffix(".exe").unwrap_or(&name);
        if name == "cargo" {
            return cargo_compiles(tail);
        }
        if PREFIXES.contains(&name) {
            wrapped = true;
        } else if (name.starts_with("python") || name == "py")
            && tail.replace('\\', "/").contains("scripts/heavy.py")
        {
            // A `heavy.py` spelling the wrapper reader does not know: judge what follows `--`.
            return tail
                .split_once(" -- ")
                .is_some_and(|(_, inner)| segment_compiles(inner));
        } else {
            // An assignment, or an option or duration of a wrapper already seen.
            let assignment = word.contains('=') && !word.starts_with('-');
            let argument = wrapped && word.starts_with(|c: char| c == '-' || c.is_ascii_digit());
            if !(assignment || argument) {
                return false;
            }
        }
        rest = tail;
    }
}

/// PURE: whether the arguments after `cargo` name a compiling subcommand. `+toolchain` and global
/// options come before it.
fn cargo_compiles(arguments: &str) -> bool {
    let mut words = classifier::shell_words(arguments).into_iter();
    while let Some(word) = words.next() {
        if ["--config", "--color", "--manifest-path", "-Z", "-C"].contains(&word.as_str()) {
            words.next();
        } else if !word.starts_with(['-', '+']) {
            let subcommand = word.split(['<', '>', ')', '}']).next().unwrap_or("");
            return COMPILING.contains(&subcommand);
        }
    }
    false
}
