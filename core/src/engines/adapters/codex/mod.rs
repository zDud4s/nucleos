//! The Codex engine adapter: today the stream parser; the other contract members join later.

mod parse;

use super::EngineAdapter;
use crate::engines::events::EngineEvent;

pub const ENGINE: &str = "codex";

pub struct CodexEngine;

impl EngineAdapter for CodexEngine {
    fn engine(&self) -> &'static str {
        ENGINE
    }
    fn parse(&self, line: &str) -> Vec<EngineEvent> {
        parse::parse(line)
    }
}
