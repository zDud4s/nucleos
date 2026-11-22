//! The stream consumers of a run, reading normalised engine events instead of one CLI's JSON.
//!
//! A run's stdout is one engine's dialect; what the daemon does with it (hold the progress deadline
//! while a tool is open, count a turn against the ceiling, call a stream with no terminal event a
//! failure, report a limit to the owner) is the same for every engine. The adapters turn a line into
//! [`EngineEvent`]s (`engines::adapters::parse_line`); this module is where those events are folded
//! into the facts the runners need, so a second engine gets all of them by having a parser.

use std::collections::HashSet;

use crate::engines::adapters::parse_line;
use crate::engines::events::EngineEvent;
use crate::engines::{CLAUDE, CODEX};

/// The events of one stdout line, and the engine whose parser recognised it.
///
/// The engine is not known to every caller: a kept process's `LiveChat`, the heartbeat and the sweep
/// read a transcript without being told whose it is. Each parser answers `[Raw]` for a line that is
/// not in its dialect, and the dialects do not overlap (Claude's `assistant`/`user`/`system`/`result`,
/// Codex's `thread.*`/`turn.*`/`item.*`), so the first parser that recognises the line is the engine.
/// A line nobody recognises is `(None, [Raw])`.
pub fn events_of(line: &str) -> (Option<&'static str>, Vec<EngineEvent>) {
    for engine in [CLAUDE, CODEX] {
        if let Some(events) = parse_line(engine, line)
            && events.iter().any(|event| *event != EngineEvent::Raw)
        {
            return (Some(engine), events);
        }
    }
    (None, vec![EngineEvent::Raw])
}

/// Folds one line's events into the set of tool calls that are open and not yet answered.
///
/// A started call with no id of its own is keyed by its name, so it still holds the deadline open;
/// an end names its id (Claude's names no tool, Codex's names both) and closes it. Pure, so every
/// reader that exempts an open tool from the silence deadline shares one reading of it.
pub fn fold_open_tools(events: &[EngineEvent], open: &mut HashSet<String>) {
    for event in events {
        match event {
            EngineEvent::ToolStarted { name, id } => {
                open.insert(id.clone().unwrap_or_else(|| name.clone()));
            }
            EngineEvent::ToolEnded { id: Some(id), .. } => {
                open.remove(id);
            }
            _ => {}
        }
    }
}

/// Whether the events end the run's turn: the engine's terminal `Result`, whatever its verdict.
pub fn ends_the_turn(events: &[EngineEvent]) -> bool {
    events
        .iter()
        .any(|event| matches!(event, EngineEvent::Result { .. }))
}

/// What the stream itself said about the account behind the run.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct AccountSignals {
    /// A usage or rate limit was reported; the inner option is when it resets, if the line said.
    pub rate_limited: Option<Option<chrono::DateTime<chrono::Utc>>>,
    /// The credentials were refused; the short machine word for why.
    pub auth_problem: Option<String>,
    /// The turn ended and the engine called it a success.
    pub turn_ok: bool,
}

/// The account-level facts in one line's events.
pub fn account_signals(events: &[EngineEvent]) -> AccountSignals {
    let mut signals = AccountSignals::default();
    for event in events {
        match event {
            EngineEvent::RateLimited { reset_at } => signals.rate_limited = Some(*reset_at),
            EngineEvent::AuthProblem { kind } => signals.auth_problem = Some(kind.clone()),
            EngineEvent::Result { ok: true, .. } => signals.turn_ok = true,
            _ => {}
        }
    }
    signals
}

/// What began a response in this line, for the turn ceiling.
///
/// Each engine has its own unit, and the events say which: Claude answers a model request once per
/// content block, so its requests are joined by `message.id` (the events carry none, the caller reads
/// it off the line); Codex ends a turn with a successful `Result`. A Claude `result` is ALSO a
/// `Result`, and counting it would count the last answer twice, which is why the unit is picked by the
/// engine that recognised the line and not by the event alone.
pub fn began_a_response(
    engine: Option<&str>,
    events: &[EngineEvent],
    line: &str,
    seen: &mut HashSet<String>,
) -> bool {
    match engine {
        Some(CLAUDE) if events.contains(&EngineEvent::ModelRequest) => {
            match message_id(line) {
                Some(id) => seen.insert(id),
                // Nothing to join the blocks by: each counts, as every event did before ids.
                None => true,
            }
        }
        Some(CODEX) => events
            .iter()
            .any(|event| matches!(event, EngineEvent::Result { ok: true, .. })),
        _ => false,
    }
}

fn message_id(line: &str) -> Option<String> {
    let value = serde_json::from_str::<serde_json::Value>(line.trim()).ok()?;
    value
        .pointer("/message/id")
        .and_then(serde_json::Value::as_str)
        .map(str::to_owned)
}

/// Whether a clean exit is not to be believed: the CLI said 0 but never emitted the terminal event
/// that closes a turn, so the stream was cut short (a crash after flush, a killed pipe). A steerable
/// run is exempt because its process may legitimately be closed between turns; a cancelled run never
/// gets here, its future is dropped.
pub fn exits_zero_without_a_result(code: Option<i32>, turn_ended: bool, steerable: bool) -> bool {
    code == Some(0) && !turn_ended && !steerable
}

/// The stderr line that says why a zero exit was not recorded as completed.
pub const NO_RESULT_NOTE: &str = "\nnucleos: the CLI exited 0 without a `result` event; the turn never \
     reported an end, so the run is not recorded as completed\n";

#[cfg(test)]
mod tests {
    use super::*;

    const CLAUDE_TOOL: &str = r#"{"type":"assistant","message":{"id":"m1","content":[{"type":"tool_use","id":"toolu_1","name":"Bash","input":{}}]}}"#;
    const CLAUDE_DONE: &str = r#"{"type":"user","message":{"content":[{"type":"tool_result","tool_use_id":"toolu_1","content":"ok"}]}}"#;
    const CODEX_TOOL: &str = r#"{"type":"item.started","item":{"id":"item_1","type":"command_execution","command":"ls","status":"in_progress"}}"#;
    const CODEX_DONE: &str = r#"{"type":"item.completed","item":{"id":"item_1","type":"command_execution","command":"ls","status":"completed"}}"#;

    fn open_after(lines: &[&str]) -> HashSet<String> {
        let mut open = HashSet::new();
        for line in lines {
            fold_open_tools(&events_of(line).1, &mut open);
        }
        open
    }

    #[test]
    fn a_tool_is_open_from_its_start_to_its_end_on_either_engine() {
        for (start, end) in [(CLAUDE_TOOL, CLAUDE_DONE), (CODEX_TOOL, CODEX_DONE)] {
            assert_eq!(open_after(&[start]).len(), 1, "{start}");
            assert!(open_after(&[start, end]).is_empty(), "{end}");
        }
    }

    #[test]
    fn the_engine_is_named_by_the_parser_that_recognises_the_line() {
        assert_eq!(events_of(CLAUDE_TOOL).0, Some(CLAUDE));
        assert_eq!(events_of(CODEX_TOOL).0, Some(CODEX));
        assert_eq!(events_of("not json").0, None);
        assert_eq!(events_of("").1, vec![EngineEvent::Raw]);
    }

    #[test]
    fn a_turn_ends_on_the_terminal_result_of_either_engine() {
        let claude = r#"{"type":"result","subtype":"success","is_error":false,"result":"done"}"#;
        let codex = r#"{"type":"turn.completed","usage":{"input_tokens":1,"output_tokens":1}}"#;
        assert!(ends_the_turn(&events_of(claude).1));
        assert!(ends_the_turn(&events_of(codex).1));
        assert!(!ends_the_turn(&events_of(CLAUDE_TOOL).1));
        assert!(!ends_the_turn(&events_of(CODEX_TOOL).1));
    }

    #[test]
    fn a_zero_exit_without_a_terminal_event_is_not_a_success_on_either_engine() {
        // The loops feed `ends_the_turn` into this, so a stream cut off after a tool starts fails
        // whichever engine wrote it.
        for tool in [CLAUDE_TOOL, CODEX_TOOL] {
            let ended = ends_the_turn(&events_of(tool).1);
            assert!(exits_zero_without_a_result(Some(0), ended, false));
        }
        assert!(!exits_zero_without_a_result(Some(0), true, false));
        assert!(!exits_zero_without_a_result(Some(0), false, true));
        assert!(!exits_zero_without_a_result(Some(1), false, false));
        assert!(!exits_zero_without_a_result(None, false, false));
    }

    #[test]
    fn a_limit_or_a_refusal_in_the_stream_is_an_account_signal_on_either_engine() {
        let codex_limit = r#"{"type":"error","message":"You've hit your usage limit. Try again in 2 days 3 hours."}"#;
        let signals = account_signals(&events_of(codex_limit).1);
        assert!(signals.rate_limited.is_some(), "{signals:?}");
        assert!(!signals.turn_ok);

        let codex_refused =
            r#"{"type":"turn.failed","error":{"message":"unexpected status 401 Unauthorized"}}"#;
        let signals = account_signals(&events_of(codex_refused).1);
        assert_eq!(signals.auth_problem.as_deref(), Some("unauthorized"));
        assert!(ends_the_turn(&events_of(codex_refused).1));

        let claude_limit =
            r#"{"type":"result","is_error":true,"api_error_status":429,"result":"API Error: 429"}"#;
        assert_eq!(
            account_signals(&events_of(claude_limit).1).rate_limited,
            Some(None)
        );
    }

    /// The unit of a response differs by engine, and a Claude `result` must not count as one.
    #[test]
    fn a_response_is_a_claude_request_once_per_id_or_a_codex_successful_result() {
        let block = |id: &str| {
            format!(
                r#"{{"type":"assistant","message":{{"id":"{id}","content":[{{"type":"text","text":"x"}}]}}}}"#
            )
        };
        let result = r#"{"type":"result","subtype":"success","is_error":false,"result":"done"}"#;
        let codex = r#"{"type":"turn.completed","usage":{"input_tokens":1,"output_tokens":1}}"#;
        let failed = r#"{"type":"turn.failed","error":{"message":"boom"}}"#;
        let mut seen = HashSet::new();
        let mut count = |line: &str| {
            let (engine, events) = events_of(line);
            began_a_response(engine, &events, line, &mut seen)
        };
        assert!(count(&block("a")));
        assert!(!count(&block("a")));
        assert!(count(&block("b")));
        assert!(!count(result));
        assert!(count(codex));
        assert!(!count(failed));
    }
}
