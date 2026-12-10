//! The Codex adapter: the CLI runner (with its MCP and rollout helpers), the account adapter and
//! the execution adapter.

pub mod account;
pub mod engine;
pub mod gate_wrapper;
pub mod probe;
pub mod runner;

mod parse;

/// One line of the Codex CLI's run stream as normalised events (see `engines::events`).
pub fn parse(line: &str) -> Vec<crate::engines::events::EngineEvent> {
    parse::parse(line)
}
