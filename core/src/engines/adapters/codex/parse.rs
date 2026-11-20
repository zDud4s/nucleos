//! `codex exec --json` lines as `EngineEvent`s. Read from `execution/runner/codex.rs`
//! (`codex_thread_id`, `codex_extract_usage`) and the account side's limit text classifier.

use serde_json::Value;

use crate::engines::events::EngineEvent;

fn str_of<'a>(value: &'a Value, key: &str) -> Option<&'a str> {
    value.get(key).and_then(Value::as_str)
}

/// One stream line, as events. See `engines::events` for the contract.
pub(super) fn parse(line: &str) -> Vec<EngineEvent> {
    let Ok(value) = serde_json::from_str::<Value>(line.trim()) else {
        return vec![EngineEvent::Raw];
    };
    let events = match str_of(&value, "type") {
        Some("thread.started") => str_of(&value, "thread_id")
            .map(|id| vec![EngineEvent::Session { id: id.to_owned() }])
            .unwrap_or_default(),
        Some("turn.started") => vec![EngineEvent::TurnStarted],
        Some("item.started") => tool_name(&value)
            .map(|name| {
                vec![EngineEvent::ToolStarted {
                    name,
                    id: item_id(&value),
                }]
            })
            .unwrap_or_default(),
        Some("item.completed") => tool_name(&value)
            .map(|name| {
                vec![EngineEvent::ToolEnded {
                    name,
                    id: item_id(&value),
                }]
            })
            .unwrap_or_default(),
        Some("turn.completed") => completed(&value),
        Some("turn.failed") => {
            let message = value
                .pointer("/error/message")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let mut events = failure_signals(message);
            events.push(EngineEvent::Result {
                ok: false,
                text: message.to_owned(),
            });
            events
        }
        Some("error") => failure_signals(str_of(&value, "message").unwrap_or_default()),
        _ => Vec::new(),
    };
    if events.is_empty() {
        vec![EngineEvent::Raw]
    } else {
        events
    }
}

fn item_id(value: &Value) -> Option<String> {
    value
        .pointer("/item/id")
        .and_then(Value::as_str)
        .map(str::to_owned)
}

/// The tool an item stands for, named as Claude names it for MCP calls (`mcp__server__tool`);
/// None for items that are not tool calls (`agent_message`, `reasoning`, ...).
fn tool_name(value: &Value) -> Option<String> {
    let item = value.get("item")?;
    match str_of(item, "type")? {
        "mcp_tool_call" => Some(format!(
            "mcp__{}__{}",
            str_of(item, "server").unwrap_or_default(),
            str_of(item, "tool").unwrap_or_default()
        )),
        kind @ ("command_execution" | "file_change" | "web_search") => Some(kind.to_owned()),
        _ => None,
    }
}

/// `turn.completed`: the usage (when present) and the end of the run. The reply text is in the
/// `agent_message` item, so `Result.text` is empty here.
fn completed(value: &Value) -> Vec<EngineEvent> {
    let mut events = Vec::new();
    if let Some(usage) = value.get("usage") {
        let int = |key: &str| usage.get(key).and_then(Value::as_i64);
        events.push(EngineEvent::Usage {
            input: int("input_tokens").unwrap_or(0),
            output: int("output_tokens").unwrap_or(0),
            cache_read: int("cached_input_tokens"),
            cache_write: None,
        });
    }
    events.push(EngineEvent::Result {
        ok: true,
        text: String::new(),
    });
    events
}

/// `RateLimited` / `AuthProblem` from an error message. The reset comes from the "try again in"
/// text when the message has one; the account side's classifier reads it.
fn failure_signals(message: &str) -> Vec<EngineEvent> {
    let mut events = Vec::new();
    if let Some(hit) =
        crate::accounts::adapters::classify_codex_text(message, "", chrono::Utc::now())
    {
        events.push(EngineEvent::RateLimited {
            reset_at: hit.resets_at,
        });
    }
    let lower = message.to_ascii_lowercase();
    if lower.contains("401")
        || lower.contains("unauthorized")
        || lower.contains("not logged in")
        || lower.contains("log in again")
        || lower.contains("refresh token")
    {
        events.push(EngineEvent::AuthProblem {
            kind: "unauthorized".to_owned(),
        });
    }
    events
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn thread_and_turn_start() {
        assert_eq!(
            parse(r#"{"type":"thread.started","thread_id":"0199a213-81c0"}"#),
            vec![EngineEvent::Session {
                id: "0199a213-81c0".into()
            }]
        );
        assert_eq!(
            parse(r#"{"type":"turn.started"}"#),
            vec![EngineEvent::TurnStarted]
        );
    }

    #[test]
    fn a_command_and_an_mcp_call_open_and_close_as_tools() {
        let started = r#"{"type":"item.started","item":{"id":"item_1","type":"command_execution","command":"ls","status":"in_progress"}}"#;
        let ended = r#"{"type":"item.completed","item":{"id":"item_1","type":"command_execution","command":"ls","exit_code":0,"status":"completed"}}"#;
        let mcp = r#"{"type":"item.started","item":{"id":"item_2","type":"mcp_tool_call","server":"nucleos","tool":"record","status":"in_progress"}}"#;
        assert_eq!(
            parse(started),
            vec![EngineEvent::ToolStarted {
                name: "command_execution".into(),
                id: Some("item_1".into())
            }]
        );
        assert_eq!(
            parse(ended),
            vec![EngineEvent::ToolEnded {
                name: "command_execution".into(),
                id: Some("item_1".into())
            }]
        );
        assert_eq!(
            parse(mcp),
            vec![EngineEvent::ToolStarted {
                name: "mcp__nucleos__record".into(),
                id: Some("item_2".into())
            }]
        );
    }

    #[test]
    fn an_agent_message_is_raw() {
        let line = r#"{"type":"item.completed","item":{"id":"item_0","type":"agent_message","text":"done"}}"#;
        assert_eq!(parse(line), vec![EngineEvent::Raw]);
    }

    #[test]
    fn turn_completed_gives_usage_then_result() {
        let line = r#"{"type":"turn.completed","usage":{"input_tokens":24763,"cached_input_tokens":24448,"output_tokens":122}}"#;
        assert_eq!(
            parse(line),
            vec![
                EngineEvent::Usage {
                    input: 24763,
                    output: 122,
                    cache_read: Some(24448),
                    cache_write: None
                },
                EngineEvent::Result {
                    ok: true,
                    text: String::new()
                },
            ]
        );
    }

    #[test]
    fn turn_completed_without_usage_still_gives_a_result() {
        assert_eq!(
            parse(r#"{"type":"turn.completed"}"#),
            vec![EngineEvent::Result {
                ok: true,
                text: String::new()
            }]
        );
    }

    #[test]
    fn a_usage_limit_error_is_rate_limited_with_its_reset() {
        let line = r#"{"type":"error","message":"You've hit your usage limit. Try again in 2 days 3 hours."}"#;
        let events = parse(line);
        assert_eq!(events.len(), 1);
        let EngineEvent::RateLimited { reset_at } = &events[0] else {
            panic!("expected RateLimited, got {events:?}");
        };
        assert!(reset_at.is_some_and(|at| at > chrono::Utc::now()));
    }

    #[test]
    fn turn_failed_ends_the_run_with_the_message() {
        let line =
            r#"{"type":"turn.failed","error":{"message":"unexpected status 401 Unauthorized"}}"#;
        assert_eq!(
            parse(line),
            vec![
                EngineEvent::AuthProblem {
                    kind: "unauthorized".into()
                },
                EngineEvent::Result {
                    ok: false,
                    text: "unexpected status 401 Unauthorized".into()
                },
            ]
        );
    }

    #[test]
    fn a_plain_error_and_junk_are_raw() {
        assert_eq!(
            parse(r#"{"type":"error","message":"Reconnecting... 1/5"}"#),
            vec![EngineEvent::Raw]
        );
        assert_eq!(parse("not json"), vec![EngineEvent::Raw]);
    }
}
