//! `claude -p --output-format stream-json` lines as `EngineEvent`s. Read from the runner's own
//! readers (`execution/runner/{stream,wire}.rs`), which stay the consumers until they migrate.

use serde_json::Value;

use crate::engines::events::EngineEvent;

fn str_of<'a>(value: &'a Value, key: &str) -> Option<&'a str> {
    value.get(key).and_then(Value::as_str)
}

fn int_of(value: &Value, key: &str) -> Option<i64> {
    value.get(key).and_then(Value::as_i64)
}

/// One stream line, as events. See `engines::events` for the contract.
pub(super) fn parse(line: &str) -> Vec<EngineEvent> {
    let Ok(value) = serde_json::from_str::<Value>(line.trim()) else {
        return vec![EngineEvent::Raw];
    };
    let events = match str_of(&value, "type") {
        Some("system") => system(&value),
        Some("assistant") => assistant(&value),
        Some("user") => user(&value),
        Some("result") => result(&value),
        _ => Vec::new(),
    };
    if events.is_empty() {
        vec![EngineEvent::Raw]
    } else {
        events
    }
}

fn system(value: &Value) -> Vec<EngineEvent> {
    match str_of(value, "subtype") {
        Some("init") => {
            let mut events = Vec::new();
            if let Some(id) = str_of(value, "session_id") {
                events.push(EngineEvent::Session { id: id.to_owned() });
            }
            let tools = value.get("tools").and_then(Value::as_array).map(|tools| {
                tools
                    .iter()
                    .filter_map(|tool| tool.as_str().map(str::to_owned))
                    .collect()
            });
            events.push(EngineEvent::Init { tools });
            events
        }
        Some("status") if str_of(value, "status") == Some("compacting") => {
            vec![EngineEvent::Compacted]
        }
        Some("api_retry") if int_of(value, "error_status") == Some(429) => {
            vec![EngineEvent::RateLimited { reset_at: None }]
        }
        _ => Vec::new(),
    }
}

fn assistant(value: &Value) -> Vec<EngineEvent> {
    let mut events = vec![EngineEvent::ModelRequest];
    let message = value.get("message");
    if let Some(used) = message.and_then(context_used) {
        events.push(EngineEvent::ContextFill { used, window: None });
    }
    let blocks = message
        .and_then(|m| m.get("content"))
        .and_then(Value::as_array);
    for block in blocks.into_iter().flatten() {
        if str_of(block, "type") == Some("tool_use") {
            events.push(EngineEvent::ToolStarted {
                name: str_of(block, "name").unwrap_or_default().to_owned(),
                id: str_of(block, "id").map(str::to_owned),
            });
        }
    }
    events
}

/// Input + cache read + cache creation of an assistant message: what occupies the window (the
/// same sum as `context_fill_from_line`; the creation counter is optional in older streams).
fn context_used(message: &Value) -> Option<i64> {
    let usage = message.get("usage")?;
    let input = int_of(usage, "input_tokens")?;
    let read = int_of(usage, "cache_read_input_tokens")?;
    let created = int_of(usage, "cache_creation_input_tokens").unwrap_or(0);
    input.checked_add(read)?.checked_add(created)
}

fn user(value: &Value) -> Vec<EngineEvent> {
    let blocks = value
        .pointer("/message/content")
        .and_then(Value::as_array)
        .into_iter()
        .flatten();
    blocks
        .filter(|block| str_of(block, "type") == Some("tool_result"))
        .map(|block| EngineEvent::ToolEnded {
            name: String::new(),
            id: str_of(block, "tool_use_id").map(str::to_owned),
        })
        .collect()
}

fn result(value: &Value) -> Vec<EngineEvent> {
    let mut events = Vec::new();
    if let Some(usage) = value.get("usage") {
        events.push(EngineEvent::Usage {
            input: int_of(usage, "input_tokens").unwrap_or(0),
            output: int_of(usage, "output_tokens").unwrap_or(0),
            cache_read: int_of(usage, "cache_read_input_tokens"),
            cache_write: int_of(usage, "cache_creation_input_tokens"),
        });
    }
    let failed = value.get("is_error").and_then(Value::as_bool) == Some(true);
    let text = str_of(value, "result").unwrap_or_default();
    if failed {
        events.extend(failure_signals(value, text));
    }
    events.push(EngineEvent::Result {
        ok: !failed,
        text: text.to_owned(),
    });
    events
}

/// The rate-limit and auth signals of a failed `result`. A usage-limit text carries its reset
/// (read by the runner's `usage_limit_reset`); a 429 status is a limit with no reset.
fn failure_signals(value: &Value, text: &str) -> Vec<EngineEvent> {
    let mut events = Vec::new();
    let status = value.get("api_error_status").and_then(Value::as_u64);
    let line = value.to_string();
    if let Some(reset) = crate::execution::runner::usage_limit_reset(&line, chrono::Utc::now()) {
        events.push(EngineEvent::RateLimited { reset_at: reset });
    } else if status == Some(429) {
        events.push(EngineEvent::RateLimited { reset_at: None });
    }
    let lower = text.to_ascii_lowercase();
    if status == Some(401)
        || lower.contains("invalid api key")
        || lower.contains("/login")
        || lower.contains("authentication_error")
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

    const INIT: &str = r#"{"type":"system","subtype":"init","cwd":"/w","session_id":"6f1c-aa","tools":["Read","Edit","mcp__nucleos__record"],"model":"claude-opus-4"}"#;
    const ASSISTANT: &str = r#"{"type":"assistant","message":{"id":"m1","role":"assistant","content":[{"type":"text","text":"ok"},{"type":"tool_use","id":"toolu_1","name":"Read","input":{}}],"usage":{"input_tokens":6,"cache_creation_input_tokens":100,"cache_read_input_tokens":48000,"output_tokens":20}}}"#;
    const TOOL_RESULT: &str = r#"{"type":"user","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"toolu_1","content":"x"}]}}"#;
    const RESULT: &str = r#"{"type":"result","subtype":"success","is_error":false,"result":"done","num_turns":2,"session_id":"6f1c-aa","usage":{"input_tokens":10,"cache_creation_input_tokens":100,"cache_read_input_tokens":48000,"output_tokens":55}}"#;

    #[test]
    fn init_gives_the_session_and_the_advertised_tools() {
        assert_eq!(
            parse(INIT),
            vec![
                EngineEvent::Session {
                    id: "6f1c-aa".into()
                },
                EngineEvent::Init {
                    tools: Some(vec![
                        "Read".into(),
                        "Edit".into(),
                        "mcp__nucleos__record".into()
                    ])
                },
            ]
        );
    }

    #[test]
    fn an_assistant_line_gives_context_fill_and_tool_starts() {
        assert_eq!(
            parse(ASSISTANT),
            vec![
                EngineEvent::ModelRequest,
                EngineEvent::ContextFill {
                    used: 48106,
                    window: None
                },
                EngineEvent::ToolStarted {
                    name: "Read".into(),
                    id: Some("toolu_1".into())
                },
            ]
        );
    }

    #[test]
    fn a_tool_result_closes_the_call_by_id() {
        assert_eq!(
            parse(TOOL_RESULT),
            vec![EngineEvent::ToolEnded {
                name: String::new(),
                id: Some("toolu_1".into())
            }]
        );
    }

    #[test]
    fn the_result_line_gives_usage_then_result() {
        assert_eq!(
            parse(RESULT),
            vec![
                EngineEvent::Usage {
                    input: 10,
                    output: 55,
                    cache_read: Some(48000),
                    cache_write: Some(100)
                },
                EngineEvent::Result {
                    ok: true,
                    text: "done".into()
                },
            ]
        );
    }

    #[test]
    fn compaction_status_is_compacted() {
        let line = r#"{"type":"system","subtype":"status","status":"compacting","session_id":"s"}"#;
        assert_eq!(parse(line), vec![EngineEvent::Compacted]);
    }

    #[test]
    fn a_usage_limit_result_is_rate_limited_before_the_failed_result() {
        let line = r#"{"type":"result","subtype":"success","is_error":true,"result":"5-hour limit reached ∙ resets 3pm","usage":{"input_tokens":0,"output_tokens":0}}"#;
        let events = parse(line);
        assert!(matches!(events[0], EngineEvent::Usage { .. }));
        assert!(matches!(events[1], EngineEvent::RateLimited { .. }));
        assert_eq!(
            events[2],
            EngineEvent::Result {
                ok: false,
                text: "5-hour limit reached ∙ resets 3pm".into()
            }
        );
    }

    #[test]
    fn a_429_result_is_rate_limited_without_a_reset() {
        let line =
            r#"{"type":"result","is_error":true,"api_error_status":429,"result":"API Error: 429"}"#;
        assert_eq!(
            parse(line),
            vec![
                EngineEvent::RateLimited { reset_at: None },
                EngineEvent::Result {
                    ok: false,
                    text: "API Error: 429".into()
                },
            ]
        );
    }

    #[test]
    fn a_401_result_is_an_auth_problem() {
        let line = r#"{"type":"result","is_error":true,"api_error_status":401,"result":"Invalid API key · Please run /login"}"#;
        let events = parse(line);
        assert_eq!(
            events[0],
            EngineEvent::AuthProblem {
                kind: "unauthorized".into()
            }
        );
    }

    #[test]
    fn unknown_and_non_json_lines_are_raw() {
        assert_eq!(parse("not json"), vec![EngineEvent::Raw]);
        assert_eq!(parse(""), vec![EngineEvent::Raw]);
        assert_eq!(parse(r#"{"type":"stream_event"}"#), vec![EngineEvent::Raw]);
    }
}
