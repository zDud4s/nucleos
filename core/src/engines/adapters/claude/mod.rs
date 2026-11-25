//! The Claude adapter: the CLI argv builder, the account adapter and the execution adapter.

pub mod account;
pub mod args;
pub mod engine;

mod parse;

/// One line of the Claude CLI's run stream as normalised events (see `engines::events`).
pub fn parse(line: &str) -> Vec<crate::engines::events::EngineEvent> {
    parse::parse(line)
}
