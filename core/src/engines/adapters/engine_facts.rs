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
}
