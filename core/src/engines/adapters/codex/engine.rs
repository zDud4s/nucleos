//! The Codex execution adapter: its capabilities (spec `2026-11-18-motor-por-contrato-design.md`
//! §6.2) and the hooks it cannot be wired with yet.

use crate::engines::adapters::{
    EngineCapabilities, ExecutionAdapter, HookWiring, Support, WireRefusal,
};
use crate::execution::runner::Permission;

pub struct CodexEngine;

/// The codex-cli version the `PreToolUse` hook override was spiked on (2026-11-03 spec §4).
pub const PRETOOL_FROM_VERSION: &str = "0.166.0";

/// The union over the models; each model narrows it in the models file.
const EFFORTS: &[&str] = &["low", "medium", "high", "xhigh", "max", "ultra"];

const CAPABILITIES: EngineCapabilities = EngineCapabilities {
    pretool_hook: Support::FromVersion(PRETOOL_FROM_VERSION),
    // To be verified (2026-11-03 §6.8): not claimed until it is.
    posttool_hook: Support::No,
    permission_modes: &[Permission::Default],
    strict_mcp: false,
    tool_policy_none: false,
    denied_tools: false,
    fs_write_without_shell: false,
    budget_cap: false,
    system_prompt: false,
    subagents: false,
    resume: true,
    fork: false,
    steer: false,
    fallback_model: false,
    per_stage_model: false,
    efforts: EFFORTS,
    session_name: false,
    // The Codex adapter has no tool-list diet of its own yet: the run skips it and records.
    schema_diet: false,
    context_fill: true,
    init_tools: false,
};

/// PURE: the `codex exec` arguments that route every tool call through the daemon's node gate.
/// `mcp_only` makes the same single hook also refuse every non-daemon tool.
pub fn gate_cli_args(mcp_only: bool) -> Vec<String> {
    vec![
        "--dangerously-bypass-hook-trust".to_string(),
        "-c".to_string(),
        crate::engines::adapters::codex::gate_wrapper::gate_hook_override(false, mcp_only),
    ]
}

impl ExecutionAdapter for CodexEngine {
    fn capabilities(&self) -> EngineCapabilities {
        CAPABILITIES
    }

    /// The gate wrapper rides on the command line, whatever `command` is (the wrapper is fixed, it
    /// calls the daemon). Refuses while the probed CLI cannot be relied on; `WireRefusal` carries no
    /// free text, so the probe's reason is read from `pretool_ready` by the caller.
    fn wire_pretool(&self, _command: &str) -> Result<HookWiring, WireRefusal> {
        match self.pretool_ready() {
            Ok(()) => Ok(HookWiring::CliArgs(gate_cli_args(false))),
            Err(_) => Err(WireRefusal::NotWired {
                capability: "pretool_hook",
                since: Some(PRETOOL_FROM_VERSION),
            }),
        }
    }

    fn wire_posttool(&self, _command: &str) -> Result<HookWiring, WireRefusal> {
        Err(WireRefusal::Unsupported {
            capability: "posttool_hook",
        })
    }

    fn unit_config_dir_name(&self) -> &'static str {
        ".codex"
    }

    /// Follows the cached probe of the installed `codex` CLI; fails closed until it has answered.
    fn pretool_ready(&self) -> Result<(), String> {
        crate::engines::adapters::codex::probe::pretool_supported()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engines::adapters::claude::engine::ClaudeEngine;
    use crate::engines::adapters::codex::probe;

    #[test]
    fn codex_pretool_ready_follows_the_probe() {
        // The probe cache is process-global, so assert equality rather than a fixed value.
        assert_eq!(CodexEngine.pretool_ready(), probe::pretool_supported());
    }

    #[test]
    fn claude_pretool_ready_is_always_ok() {
        assert_eq!(ClaudeEngine.pretool_ready(), Ok(()));
    }
}
