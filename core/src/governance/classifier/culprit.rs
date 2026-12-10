//! The culprit of a parked line: which piece stopped it, and why.

use super::*;

/// The piece of a parked line that stopped it, and why, in words a person can act on.
#[derive(serde::Serialize, serde::Deserialize, Clone, Debug, PartialEq)]
pub struct Culprit {
    pub segment: String,
    pub reason: String,
}

impl Classification {
    /// Names the segment and the reason it parked.
    pub(super) fn with_culprit(mut self, segment: &str, reason: String) -> Self {
        self.culprit = Some(Culprit {
            segment: segment.to_owned(),
            reason,
        });
        self
    }
}

/// The text of `segment` as the owner wrote it in `command`. The parser stands a placeholder where
/// each command substitution was; a culprit must show the original, so the pieces between
/// placeholders are located in `command` and the balanced `$(…)` / backtick span skipped. A segment
/// with no placeholder, or one that cannot be located, comes back unchanged.
pub(super) fn original_segment_text(command: &str, segment: &str) -> String {
    let placeholder = crate::command_reader::SUBSTITUTION_PLACEHOLDER;
    if !segment.contains(placeholder) {
        return segment.to_owned();
    }
    let first = segment.split(placeholder).next().unwrap_or("");
    let mut search_from = 0;
    'start: while let Some(rel) = command[search_from..].find(first) {
        let start = search_from + rel;
        search_from = start + first.len().max(1);
        let mut cur = start + first.len();
        for piece in segment.split(placeholder).skip(1) {
            let rest = &command[cur..];
            let bytes = rest.as_bytes();
            let end = if rest.starts_with("$(") {
                let mut depth = 0usize;
                let mut found = None;
                for (i, b) in bytes.iter().enumerate() {
                    match b {
                        b'(' => depth += 1,
                        b')' => {
                            depth -= 1;
                            if depth == 0 {
                                found = Some(i + 1);
                                break;
                            }
                        }
                        _ => {}
                    }
                }
                found
            } else if let Some(stripped) = rest.strip_prefix('`') {
                stripped.find('`').map(|i| i + 2)
            } else {
                None
            };
            let Some(end) = end else { continue 'start };
            cur += end;
            if !command[cur..].starts_with(piece) {
                continue 'start;
            }
            cur += piece.len();
        }
        return command[start..cur].to_owned();
    }
    segment.to_owned()
}

/// The path a write tool names, for a culprit's reason.
pub(super) fn target_of(tool_input: &Value) -> &str {
    ["file_path", "notebook_path", "path"]
        .iter()
        .find_map(|key| tool_input.get(key).and_then(Value::as_str))
        .unwrap_or("(no path)")
}

/// The non-shell parks have no segment to point at: the tool call itself is the culprit.
pub(super) fn parked_tool(
    class: &'static str,
    reason: &str,
    what: &str,
    why: String,
) -> Classification {
    classification("pending_approval", class, reason).with_culprit(what, why)
}
