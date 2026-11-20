//! The normalised engine event (spec motor-por-contrato §6.4): what one line of a CLI's stream
//! means, in one vocabulary for every engine.
//!
//! # Public API (stable; sibling branches build on it)
//!
//! * [`EngineEvent`] is the vocabulary below.
//! * `crate::engines::adapters::parse_line(engine, line) -> Option<Vec<EngineEvent>>` is the
//!   by-engine entry point (None for an engine with no adapter); the trait method behind it is
//!   `EngineAdapter::parse(&self, line: &str) -> Vec<EngineEvent>`, and `adapter_for(engine)`
//!   returns the adapter.
//! * `parse` is stateless: one line in, zero or more events out, in stream order. A line that
//!   means nothing to NucleOS (blank, not JSON, an unknown type) yields `[Raw]`. Recognised lines
//!   never yield `Raw`; the caller that records a transcript keeps the line itself.
//!
//! # Minimum contract
//!
//! A run whose stream reports usage yields at least one `Usage` and exactly one terminal `Result`.
//! `Usage` is only emitted when the stream carries a usage object (unknown is not zero).
//!
//! * Claude: `Usage` and `Result` both come from the `result` line (`Usage` first). `Session` and
//!   `Init` come from `system/init`. `ContextFill` comes from each `assistant` line, with
//!   `window: None` (the stream does not name the window). `ToolEnded` carries the `tool_use_id`
//!   in `id` and an empty `name` (the stream does not repeat the name); pair it by `id`.
//! * Codex: `Usage` and a `Result` come from `turn.completed`; the `Result` text is empty because
//!   the reply travels in the `agent_message` item, which parses as `Raw`. `turn.failed` yields
//!   `Result{ok:false}`. Codex never reports cache writes. `RateLimited`/`AuthProblem` come from
//!   the `error` and `turn.failed` lines when their message says so.
//!
//! Every `AuthProblem.kind` is currently `unauthorized`.

use chrono::{DateTime, Utc};

/// One normalised event of an engine's stream.
#[derive(Debug, Clone, PartialEq)]
pub enum EngineEvent {
    /// The CLI's own session/thread id.
    Session { id: String },
    /// The session opened; `tools` is what the CLI advertises, when it says.
    Init { tools: Option<Vec<String>> },
    /// The model answered one request (a Claude `assistant` line).
    ModelRequest,
    /// A new agent turn began (Codex `turn.started`).
    TurnStarted,
    /// A tool call opened. `id` pairs it with its `ToolEnded` when the stream names one.
    ToolStarted { name: String, id: Option<String> },
    /// A tool call closed. `name` is empty when the stream only names the id.
    ToolEnded { name: String, id: Option<String> },
    /// Tokens the run used. `cache_write` is `None` when the CLI never reports it.
    Usage {
        input: i64,
        output: i64,
        cache_read: Option<i64>,
        cache_write: Option<i64>,
    },
    /// Context currently occupied; `window` is `None` when the stream does not name it.
    ContextFill { used: i64, window: Option<i64> },
    /// The CLI summarised its context.
    Compacted,
    /// The account is rate- or usage-limited; `reset_at` when the stream says when it ends.
    RateLimited { reset_at: Option<DateTime<Utc>> },
    /// The credentials were refused; `kind` is a short machine word.
    AuthProblem { kind: String },
    /// The run ended. `text` is the reply, or the error message when `ok` is false.
    Result { ok: bool, text: String },
    /// A line with no meaning to NucleOS; the caller keeps it for the transcript.
    Raw,
}
