//! The engine adapters of the contract (spec motor-por-contrato §6.1): what NucleOS needs from a
//! CLI, one adapter per engine, found by engine id.
//!
//! Phase 2 holds the `parse` half only; the other contract members join `EngineAdapter` later.
//! Not to be confused with `accounts::adapters`, which holds the account-pool side of the same
//! engines (login, credentials, limits).

pub mod claude;
pub mod codex;

use super::events::EngineEvent;

/// What one engine adapter answers. Object safe, so the registry holds `&dyn EngineAdapter`.
pub trait EngineAdapter: Send + Sync {
    /// The engine id (a row of the engine table).
    fn engine(&self) -> &'static str;
    /// One line of the CLI's run stream as normalised events (see `engines::events`).
    fn parse(&self, line: &str) -> Vec<EngineEvent>;
}

static REGISTRY: &[(&str, &dyn EngineAdapter)] = &[
    (claude::ENGINE, &claude::ClaudeEngine),
    (codex::ENGINE, &codex::CodexEngine),
];

/// The adapter of `engine`; None for an engine without one.
pub fn adapter_for(engine: &str) -> Option<&'static dyn EngineAdapter> {
    REGISTRY
        .iter()
        .find(|(name, _)| *name == engine)
        .map(|(_, adapter)| *adapter)
}

/// One line of `engine`'s stream as normalised events; None for an engine without an adapter.
pub fn parse_line(engine: &str, line: &str) -> Option<Vec<EngineEvent>> {
    adapter_for(engine).map(|adapter| adapter.parse(line))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_is_reachable_by_engine() {
        let line = r#"{"type":"turn.started"}"#;
        assert_eq!(
            parse_line("codex", line),
            Some(vec![EngineEvent::TurnStarted])
        );
        assert!(parse_line("claude", line).is_some());
        assert_eq!(parse_line("local", line), None);
        assert_eq!(adapter_for("claude").map(|a| a.engine()), Some("claude"));
    }
}
