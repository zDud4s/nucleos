//! What the consumers of a finished (or running) stream ask of its normalised events (spec
//! motor-por-contrato §6.4): the context fill, whether the CLI compacted, and whether the account
//! was limited. Each reads `adapters::parse_line(engine, line)`, so a new engine's parser serves
//! every consumer at once instead of each one carrying a `claude.or_else(codex)` chain.

use chrono::{DateTime, Utc};

use super::adapters::parse_line;
use super::events::EngineEvent;

/// The events of every line of `stdout`, in stream order; empty for an engine without a parser.
fn events_of<'a>(engine: &'a str, stdout: &'a str) -> impl Iterator<Item = EngineEvent> + 'a {
    stdout
        .lines()
        .filter_map(move |line| parse_line(engine, line))
        .flatten()
}

/// The context the stream's last measurement says is occupied. `None` when the engine's stream
/// carries no per-request figure (Codex's `turn.completed` is a running total, not the window).
pub fn context_fill(engine: &str, stdout: &str) -> Option<i64> {
    events_of(engine, stdout).fold(None, |fill, event| match event {
        EngineEvent::ContextFill { used, .. } => Some(used),
        _ => fill,
    })
}

/// The fill of a turn: the stream's own figure when it has one, else what the engine keeps outside
/// the stream (Codex: the last `token_count` of the thread's rollout under `codex_home`). The
/// stream's figure wins, so a Claude turn never touches the disk.
pub fn context_fill_or_session(
    engine: &str,
    stdout: &str,
    thread_id: Option<&str>,
    codex_home: &std::path::Path,
) -> Option<i64> {
    context_fill(engine, stdout).or_else(|| match (engine, thread_id) {
        (super::CODEX, Some(thread_id)) => {
            crate::execution::runner::codex_rollout_fill(codex_home, thread_id)
        }
        _ => None,
    })
}

/// Whether the CLI reported compacting its context anywhere in the stream.
pub fn compacted(engine: &str, stdout: &str) -> bool {
    events_of(engine, stdout).any(|event| event == EngineEvent::Compacted)
}

/// The account limit the stream ended on: `Some(reset_at)` (itself `None` when no reset is
/// named) for the last `RateLimited` that no successful `Result` follows. A limit the CLI got past
/// by retrying (a 429 `api_retry`, then an answer) is not one.
pub fn rate_limited(engine: &str, stdout: &str) -> Option<Option<DateTime<Utc>>> {
    events_of(engine, stdout).fold(None, |limited, event| match event {
        EngineEvent::RateLimited { reset_at } => Some(reset_at),
        EngineEvent::Result { ok: true, .. } => None,
        _ => limited,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const CLAUDE_FILL: &str = r#"{"type":"assistant","message":{"content":[],"usage":{"input_tokens":6,"cache_creation_input_tokens":100,"cache_read_input_tokens":48000,"output_tokens":20}}}"#;
    const CLAUDE_OK: &str = r#"{"type":"result","is_error":false,"result":"done","usage":{"input_tokens":10,"output_tokens":5}}"#;
    const CODEX_DONE: &str = r#"{"type":"turn.completed","usage":{"input_tokens":130000,"cached_input_tokens":1,"output_tokens":4}}"#;

    #[test]
    fn claude_fill_is_the_last_assistant_sum_and_codex_stream_has_none() {
        let two = format!("{CLAUDE_FILL}\n{CLAUDE_OK}\n");
        assert_eq!(context_fill("claude", &two), Some(48_106));
        // The cumulative `turn.completed` figure must not stand in for the window.
        assert_eq!(context_fill("codex", CODEX_DONE), None);
        assert_eq!(context_fill("local", CLAUDE_FILL), None);
        assert_eq!(context_fill("claude", "not json\n"), None);
    }

    #[test]
    fn the_stream_figure_wins_and_codex_falls_back_to_its_rollout() {
        let home = tempfile::tempdir().unwrap();
        assert_eq!(
            context_fill_or_session("claude", CLAUDE_FILL, Some("t"), home.path()),
            Some(48_106)
        );
        assert_eq!(
            context_fill_or_session("codex", CODEX_DONE, Some("t"), home.path()),
            None
        );
        assert_eq!(
            context_fill_or_session("codex", CODEX_DONE, None, home.path()),
            None
        );
    }

    #[test]
    fn claude_compaction_is_read_from_the_status_line() {
        let started = r#"{"type":"system","subtype":"status","status":"compacting"}"#;
        assert!(compacted("claude", &format!("{CLAUDE_FILL}\n{started}\n")));
        assert!(!compacted("claude", CLAUDE_FILL));
        assert!(!compacted("codex", started));
    }

    #[test]
    fn a_limit_counts_only_when_the_run_did_not_get_past_it() {
        let retry = r#"{"type":"system","subtype":"api_retry","error_status":429}"#;
        let limit =
            r#"{"type":"result","is_error":true,"api_error_status":429,"result":"rate limited"}"#;
        assert_eq!(
            rate_limited("claude", &format!("{retry}\n{limit}\n")),
            Some(None)
        );
        assert_eq!(
            rate_limited("claude", &format!("{retry}\n{CLAUDE_OK}\n")),
            None
        );
        let codex =
            r#"{"type":"error","message":"You've hit your usage limit. Try again in 2 hours."}"#;
        let hit = rate_limited("codex", codex).expect("a Codex usage limit");
        assert!(hit.is_some(), "the reset is read from the message");
        assert_eq!(rate_limited("codex", CODEX_DONE), None);
    }
}
