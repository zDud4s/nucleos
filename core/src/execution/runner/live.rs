//! The live view of a turn read off its stream: tool calls, the plan, details and `live_from_stream`.

use super::*;

/// A turn as it stands PART WAY THROUGH: what has been written, and what is being done.
#[derive(Debug, Default, PartialEq, Eq, serde::Serialize)]
pub struct LiveTurn {
    /// The answer so far. Empty means nothing has been said yet, which on a live turn is not the
    /// same claim as a turn that answered with nothing.
    pub text: String,
    /// The tool being run right now, or `None` when the model is writing rather than acting.
    pub doing: Option<String>,
    /// Roughly how many tokens the model spent thinking, or `None` when it did not think or the
    /// stream never said.
    ///
    /// The CLI's own running estimate: it withholds the thinking text, so this is all there is.
    pub thought_tokens: Option<i64>,
    /// What the model thought before it answered, oldest first.
    ///
    /// Empty is the ordinary case, not a failure. Never joined to `text`: thinking is not the reply.
    pub thought: Vec<String>,
    /// Every tool the turn ran, oldest first. Kept beside the text: it is the only place a turn's
    /// actions are visible.
    pub did: Vec<ToolCall>,
}

/// One tool call, as much of it as is worth showing.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ToolCall {
    pub name: String,
    /// The one argument that says what this call was about, or `None` when none of them does.
    ///
    /// A path, command, pattern or URL, deliberately not the whole input: a `Write`'s content must
    /// not be echoed into the chat.
    pub detail: Option<String>,
    /// The plan this call wrote, when the call was one that writes plans. Empty for every other.
    ///
    /// The exception to "the one argument": a `TodoWrite` carries no path or command, so
    /// `detail_of` finds nothing and the plan is what the call actually said.
    ///
    /// Defaulted on the way in: `tools_used` is stored JSON, and a row without this field reads as
    /// a call that wrote no plan.
    #[serde(default)]
    pub todos: Vec<Todo>,
    /// What the tool answered, cut to `RESULT_LIMIT` characters, or `None` when nothing came back.
    ///
    /// Cut because a `Read` answers with a whole file; the full length is kept in `result_chars` so
    /// a truncation is not shown as the whole answer. Not on the transcript:
    /// `ToolCall::without_result` strips it before the turn list is serialised, and answers are
    /// fetched per turn, since the transcript route is polled at a live turn's cadence.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result: Option<String>,
    /// How long the whole answer was, in characters. `None` when nothing came back.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result_chars: Option<i64>,
    /// Whether the tool answered with an error rather than an answer.
    ///
    /// Its own field, not inferred from the text. False on rows recorded before it existed.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub result_failed: bool,
    // Everything below is what the agent map draws: who made the call, when, and what became of
    // it. Every field is defaulted and skipped when empty, so rows recorded before them still
    // parse and an ordinary call costs nothing extra on the wire.
    /// The CLI's `tool_use` id, which is what `parent` on a subagent's calls points at.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    /// The `parent_tool_use_id` of the message that made this call: the `Task`/`Agent` call whose
    /// subagent made it. `None` for the main agent's own calls.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent: Option<String>,
    /// A `Task`/`Agent` call's `subagent_type`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subagent_type: Option<String>,
    /// A `Task`/`Agent` call's `model` input, when it named one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// Whether the call asked to run in the background (`run_in_background: true`), or the CLI
    /// reported its task as backgrounded.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub background: bool,
    /// RFC 3339: when the `tool_use` was seen.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub started_at: Option<String>,
    /// RFC 3339: when its answer was seen — for a background call, when its task ended, since the
    /// answer only acknowledges the launch.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub finished_at: Option<String>,
    /// A `Task`/`Agent` call's total tokens, as its result or its task events report them.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tokens: Option<u64>,
    /// A background call's task: `running`, `completed`, `failed` or `killed`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<String>,
    /// The CLI's id for this call's task (`task_id` on its task events, `backgroundTaskId` on a
    /// launch's answer). What `chat_tasks` matches an end event on when it names no tool call.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub task_id: Option<String>,
    /// How long the call took, in milliseconds, or `None` when the stream does not say reliably.
    ///
    /// Only what the stream itself records: the CLI's own measurement (the answer, or a background
    /// task's end), else the gap between two of its timestamps. Never this daemon's clock, so
    /// `started_at` to `finished_at` is not a substitute. Never zero.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<i64>,
}

impl ToolCall {
    /// The same call with its answer removed, for the transcript. See `result`.
    pub fn without_result(self) -> Self {
        Self {
            result: None,
            result_chars: None,
            result_failed: false,
            ..self
        }
    }
}

/// One line of a plan.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Todo {
    pub text: String,
    /// As the CLI words it: `pending`, `in_progress`, `completed`. Kept as it arrives rather than
    /// mapped to something of this daemon's own — a fourth state invented upstream would otherwise
    /// silently become one of the three here.
    pub status: String,
}

/// The plan inside a `TodoWrite` input, or nothing at all for every other tool.
///
/// Anything shaped wrong is skipped rather than guessed at: a plan drawn from a half-understood
/// input is a list of work nobody planned.
pub(super) fn plan_of(name: &str, input: Option<&serde_json::Value>) -> Vec<Todo> {
    if name != "TodoWrite" {
        return Vec::new();
    }
    let Some(items) = input
        .and_then(|input| input.get("todos"))
        .and_then(|v| v.as_array())
    else {
        return Vec::new();
    };
    items
        .iter()
        .filter_map(|item| {
            let text = item.get("content").and_then(|v| v.as_str())?.trim();
            if text.is_empty() {
                return None;
            }
            Some(Todo {
                text: cut_detail(text),
                status: item
                    .get("status")
                    .and_then(|v| v.as_str())
                    .unwrap_or("pending")
                    .to_string(),
            })
        })
        .collect()
}

/// The longest detail kept. A command line can be a heredoc.
pub(super) const DETAIL_LIMIT: usize = 120;

/// The longest tool answer kept: about thirty lines, enough for a test summary or a short diff.
pub(super) const RESULT_LIMIT: usize = 2000;

/// What a `tool_result` block actually said, flattened.
///
/// `content` is a bare string or an array of blocks; any other shape is `None`, not a JSON dump.
pub(super) fn result_text(content: Option<&serde_json::Value>) -> Option<String> {
    match content? {
        serde_json::Value::String(text) => Some(text.clone()),
        serde_json::Value::Array(blocks) => {
            let joined = blocks
                .iter()
                .filter_map(|block| block.get("text").and_then(|t| t.as_str()))
                .collect::<Vec<_>>()
                .join("\n");
            (!joined.is_empty()).then_some(joined)
        }
        _ => None,
    }
}

/// The argument of a tool call worth showing beside its name.
///
/// A fixed list of keys tried in order, not "the first string in the object", so the answer is
/// stable across runs of the same call.
pub fn detail_of(input: &serde_json::Value) -> Option<String> {
    // `description` last, and last on purpose: it is what a `Task` carries and nothing else does,
    // and a tool that also says where it acted must answer with that instead. A key ordered above
    // it would make the sentence a model wrote win over the file it opened. `notebook_path` is
    // `NotebookEdit`'s spelling of the file path, so an approval names what it writes.
    const KEYS: [&str; 8] = [
        "file_path",
        "notebook_path",
        "path",
        "command",
        "pattern",
        "url",
        "query",
        "description",
    ];
    // `AskUserQuestion` names no path or command; what it is about is the question it asks.
    if let Some(q) = input
        .pointer("/questions/0/question")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|q| !q.is_empty())
    {
        return Some(cut_detail(q));
    }
    let found = KEYS
        .iter()
        .find_map(|key| input.get(key).and_then(|value| value.as_str()))?;
    let trimmed = found.trim();
    if trimmed.is_empty() {
        return None;
    }
    Some(cut_detail(trimmed))
}

/// The same ceiling for a detail and for a line of a plan: both are one line beside a tool's name,
/// and a plan item can be a paragraph somebody pasted.
pub(super) fn cut_detail(text: &str) -> String {
    let mut out: String = text.chars().take(DETAIL_LIMIT).collect();
    if text.chars().count() > DETAIL_LIMIT {
        out.push('…');
    }
    out
}

/// Distils a stream still being written into the two things worth showing while it is.
///
/// With `--include-partial-messages` the text arrives twice: as `text_delta`s, then in the completed
/// `assistant` message. Deltas fill a buffer and a completed message REPLACES it; completed messages
/// accumulate, so text, a tool call, then more text is one answer.
pub fn live_from_stream(stream: &str) -> LiveTurn {
    stream
        .lines()
        .fold(LiveStream::default(), |mut live, line| {
            live.push_line(line);
            live
        })
        .snapshot()
}

/// `live_from_stream`'s state, kept between lines so a reader that is handed a stream a piece at a
/// time (the SSE tail, one per subscriber) distils only what is new instead of re-reading all of it
/// on every tick. Fed every line in order, `snapshot` is exactly what `live_from_stream` answers for
/// the whole text — which is the one definition, since `live_from_stream` is a fold over this.
#[derive(Debug, Default, Clone)]
pub struct LiveStream {
    finished: Vec<String>,
    writing: String,
    thought: Vec<String>,
    thought_tokens: Option<i64>,
    pondering: String,
    doing: Option<String>,
    did: Vec<ToolCall>,
    // The `tool_use` id of each call in `did`, by the same index: the pairing key for answers and
    // task events, kept beside `ToolCall::id` so a call sent without an id still holds its place.
    called: Vec<Option<String>>,
    // The stream's own timestamp on each call's `tool_use` line, by the same index; `None` when
    // the line had none. `ToolCall::started_at` cannot say which clock it was read from.
    stamped: Vec<Option<String>>,
    // Background task ids to the index of the call that launched them, learned from the task
    // events and from the launch's own answer.
    tasks: std::collections::HashMap<String, usize>,
}

impl LiveStream {
    /// Reads one line of the stream. A line that is not JSON changes nothing.
    pub fn push_line(&mut self, line: &str) {
        let Self {
            finished,
            writing,
            thought,
            thought_tokens,
            pondering,
            doing,
            did,
            called,
            stamped,
            tasks,
        } = self;
        let Ok(value) = serde_json::from_str::<serde_json::Value>(line.trim()) else {
            return;
        };
        // Set on every line a subagent wrote: the `Task`/`Agent` call that spawned it.
        let parent = value
            .get("parent_tool_use_id")
            .and_then(|p| p.as_str())
            .map(str::to_string);
        // The stream's own clock, which the CLI puts on `user` lines and not on `assistant` ones.
        let stamp = value.get("timestamp").and_then(|t| t.as_str());
        match value.get("type").and_then(|t| t.as_str()) {
            // Only `text_delta` carries a `text`. A tool call's arguments stream as
            // `input_json_delta` under `partial_json`, and reading that as speech would put a
            // half-written JSON object in the middle of a sentence.
            // A subagent's own words stream on the same channel, marked with the call that spawned
            // it. They are not this turn's answer, and reading them would splice them into it.
            Some("stream_event") if parent.is_some() => {}
            Some("stream_event") => {
                if let Some(text) = value.pointer("/event/delta/text").and_then(|t| t.as_str()) {
                    writing.push_str(text);
                }
                // Thinking streams on the same channel under its own key — and arrives EMPTY.
                // The CLI sends `thinking_delta`s carrying `"thinking": ""` and a token estimate,
                // never the words. Read anyway, so the day it stops withholding them they appear;
                // measured below, because the measurement is the part that exists.
                if let Some(text) = value
                    .pointer("/event/delta/thinking")
                    .and_then(|t| t.as_str())
                {
                    pondering.push_str(text);
                }
                *thought_tokens = larger(
                    *thought_tokens,
                    value.pointer("/event/delta/estimated_tokens"),
                );
            }
            // The one line that says anything real about a thought. A running total, and it arrives
            // even on the turns whose thinking block came through with its text stripped out —
            // which, so far, is all of them.
            Some("system")
                if value.get("subtype").and_then(|s| s.as_str()) == Some("thinking_tokens") =>
            {
                *thought_tokens = larger(*thought_tokens, value.get("estimated_tokens"));
            }
            Some("system") => task_event(&value, stamp, did, called, tasks),
            Some("assistant") => {
                let blocks = value
                    .pointer("/message/content")
                    .and_then(|c| c.as_array())
                    .cloned()
                    .unwrap_or_default();
                let text = blocks
                    .iter()
                    .filter(|block| block.get("type").and_then(|t| t.as_str()) == Some("text"))
                    .filter_map(|block| block.get("text").and_then(|t| t.as_str()))
                    .collect::<Vec<_>>()
                    .join(
                        "

",
                    );
                // A subagent's message contributes its tool calls and nothing else: its text and
                // its thinking belong to the subagent, and the deltas being buffered are the main
                // agent's, so they must not be cleared by it either.
                let own = parent.is_none();
                if own && !text.trim().is_empty() {
                    finished.push(text);
                }
                thought.extend(
                    blocks
                        .iter()
                        .filter(|_| own)
                        .filter(|block| {
                            block.get("type").and_then(|t| t.as_str()) == Some("thinking")
                        })
                        .filter_map(|block| block.get("thinking").and_then(|t| t.as_str()))
                        .filter(|text| !text.trim().is_empty())
                        .map(str::to_string),
                );
                for block in blocks
                    .iter()
                    .filter(|block| block.get("type").and_then(|t| t.as_str()) == Some("tool_use"))
                {
                    let Some(name) = block.get("name").and_then(|n| n.as_str()) else {
                        continue;
                    };
                    let input = block.get("input");
                    let id = block
                        .get("id")
                        .and_then(|id| id.as_str())
                        .map(str::to_string);
                    let spawns = matches!(name, "Task" | "Agent");
                    let spawn_field = |key: &str| {
                        input
                            .filter(|_| spawns)
                            .and_then(|input| input.get(key))
                            .and_then(|v| v.as_str())
                            .map(str::to_string)
                    };
                    let background = input
                        .and_then(|input| input.get("run_in_background"))
                        .and_then(serde_json::Value::as_bool)
                        .unwrap_or(false);
                    did.push(ToolCall {
                        name: name.to_string(),
                        detail: input.and_then(detail_of),
                        todos: plan_of(name, input),
                        subagent_type: spawn_field("subagent_type"),
                        model: spawn_field("model"),
                        background,
                        status: background.then(|| "running".to_string()),
                        started_at: Some(seen_at(
                            stamp,
                            id.as_deref().map(|id| format!("use:{id}")),
                        )),
                        parent: parent.clone(),
                        id: id.clone(),
                        ..ToolCall::default()
                    });
                    called.push(id);
                    stamped.push(stamp.map(str::to_string));
                    if own {
                        *doing = Some(name.to_string());
                    }
                }
                // The message that just completed is the one those deltas were writing — both
                // kinds of them. The CLI sends one `assistant` event per API message carrying every
                // block of it, so a message that ended a thought carries that thought, and keeping
                // the buffer as well would show it twice.
                if own {
                    writing.clear();
                    pondering.clear();
                }
            }
            // A tool answering is the only thing that ends a tool call. Clearing this anywhere else
            // would show the model as writing while a command is still running.
            Some("user") => {
                let mut returned = false;
                for block in value
                    .pointer("/message/content")
                    .and_then(|c| c.as_array())
                    .into_iter()
                    .flatten()
                    .filter(|block| {
                        block.get("type").and_then(|t| t.as_str()) == Some("tool_result")
                    })
                {
                    returned = true;
                    // Paired by id and never by position. A turn can have two tool calls in flight
                    // at once — the CLI runs them concurrently — and answers arrive in whatever
                    // order the tools finish, so "the most recent call" is wrong exactly when it
                    // matters. An answer whose id names no call this stream made is dropped: it
                    // belongs to something that is not in this list.
                    let Some(index) = block
                        .get("tool_use_id")
                        .and_then(|id| id.as_str())
                        .and_then(|id| called.iter().position(|made| made.as_deref() == Some(id)))
                    else {
                        continue;
                    };
                    let call = &mut did[index];
                    // A background call's answer only acknowledges the launch; it finishes when
                    // its task does (`task_event`).
                    if !call.background {
                        call.finished_at = Some(seen_at(
                            stamp,
                            call.id.as_deref().map(|id| format!("result:{id}")),
                        ));
                    }
                    let reported = value.get("tool_use_result");
                    // A launch's acknowledgement times the launch, not the work.
                    let launched = reported.is_some_and(|r| {
                        r.get("backgroundTaskId").is_some()
                            || r.get("isAsync").and_then(serde_json::Value::as_bool) == Some(true)
                    });
                    if !call.background && !launched {
                        let measured = reported_duration(&call.name, reported)
                            .or_else(|| stamp_gap(stamped[index].as_deref(), stamp));
                        // A task's end may already have said, and an answer that says nothing
                        // must not unsay it.
                        call.duration_ms = measured.or(call.duration_ms);
                    }
                    if matches!(call.name.as_str(), "Task" | "Agent")
                        && let Some(total) = reported
                            .and_then(|r| r.get("totalTokens"))
                            .and_then(serde_json::Value::as_u64)
                    {
                        call.tokens = Some(total);
                    }
                    if let Some(task) = reported
                        .and_then(|r| r.get("backgroundTaskId"))
                        .and_then(|t| t.as_str())
                    {
                        call.task_id.get_or_insert_with(|| task.to_string());
                        tasks.insert(task.to_string(), index);
                    }
                    let Some(text) = result_text(block.get("content")) else {
                        continue;
                    };
                    call.result_chars = Some(text.chars().count() as i64);
                    call.result = Some(text.chars().take(RESULT_LIMIT).collect());
                    call.result_failed = block
                        .get("is_error")
                        .and_then(|flag| flag.as_bool())
                        .unwrap_or(false);
                }
                if returned {
                    *doing = None;
                }
            }
            _ => {}
        }
    }

    /// What the stream read so far says: the answer, the thought and the tool calls.
    ///
    /// Open buffers count without being closed, since a thought or answer still being typed is worth showing.
    pub fn snapshot(&self) -> LiveTurn {
        let mut finished = self.finished.clone();
        if !self.writing.trim().is_empty() {
            finished.push(self.writing.clone());
        }
        let mut thought = self.thought.clone();
        if !self.pondering.trim().is_empty() {
            thought.push(self.pondering.clone());
        }

        LiveTurn {
            text: finished.join("\n\n"),
            thought_tokens: self.thought_tokens,
            thought,
            doing: self.doing.clone(),
            did: self.did.clone(),
        }
    }
}

/// The larger of what is known and what a line claims, ignoring a line that claims nothing.
///
/// `estimated_tokens` is a RUNNING total, sometimes null on one of the two line kinds that carry it.
pub(super) fn larger(known: Option<i64>, claimed: Option<&serde_json::Value>) -> Option<i64> {
    match claimed.and_then(serde_json::Value::as_i64) {
        Some(seen) => Some(known.map_or(seen, |known| known.max(seen))),
        None => known,
    }
}

/// The CLI's own measurement of a call, out of its `tool_use_result`.
///
/// Read per tool, and never from an MCP tool: that object is the tool's own payload, where a
/// `durationMs` may mean the length of a video.
fn reported_duration(name: &str, reported: Option<&serde_json::Value>) -> Option<i64> {
    if name.starts_with("mcp__") {
        return None;
    }
    let reported = reported?;
    let millis = match name {
        "Task" | "Agent" => reported.get("totalDurationMs")?.as_f64()?,
        "WebSearch" => reported.get("durationSeconds")?.as_f64()? * 1000.0,
        _ => reported.get("durationMs")?.as_f64()?,
    };
    positive_millis(millis.round() as i64)
}

/// The time between two of the stream's timestamps, when both are there and in order.
fn stamp_gap(from: Option<&str>, to: Option<&str>) -> Option<i64> {
    let read = |stamp: Option<&str>| chrono::DateTime::parse_from_rfc3339(stamp?).ok();
    positive_millis((read(to)? - read(from)?).num_milliseconds())
}

/// Zero and below are not durations: they are shown as unknown rather than as instant.
pub(super) fn positive_millis(millis: i64) -> Option<i64> {
    (millis > 0).then_some(millis)
}

/// When this daemon first saw each keyed event, for lines that carry no clock of their own.
///
/// The stream is re-parsed on every poll, so the first parse fixes the time by key (a `tool_use`
/// id) and later ones repeat it.
pub(super) static FIRST_SEEN: std::sync::LazyLock<
    std::sync::Mutex<std::collections::HashMap<String, String>>,
> = std::sync::LazyLock::new(Default::default);

/// Above this many remembered keys the memory starts over. Keys are only needed while their turn
/// is being read, so forgetting old ones costs nothing that is still shown.
pub(super) const FIRST_SEEN_LIMIT: usize = 4096;

/// The stream's own timestamp when the line has one, else when this daemon first saw `key`.
pub(super) fn seen_at(stamp: Option<&str>, key: Option<String>) -> String {
    if let Some(stamp) = stamp.filter(|stamp| !stamp.is_empty()) {
        return stamp.to_string();
    }
    let now = chrono::Utc::now().to_rfc3339();
    let Some(key) = key else {
        return now;
    };
    let Ok(mut seen) = FIRST_SEEN.lock() else {
        return now;
    };
    if seen.len() >= FIRST_SEEN_LIMIT && !seen.contains_key(&key) {
        seen.clear();
    }
    seen.entry(key).or_insert(now).clone()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A recorded stream: partial text, a thought estimate, a tool call and its answer, more text.
    /// Every line carries a timestamp and every call an id, so that the two readers cannot differ
    /// by the clock of the moment they read.
    fn recorded() -> Vec<String> {
        [
            r#"{"type":"system","subtype":"init","timestamp":"2026-10-17T10:00:00Z"}"#,
            r#"{"type":"stream_event","timestamp":"2026-10-17T10:00:01Z","event":{"delta":{"thinking":"","estimated_tokens":12}}}"#,
            r#"{"type":"stream_event","timestamp":"2026-10-17T10:00:02Z","event":{"delta":{"text":"Looking at "}}}"#,
            r#"{"type":"stream_event","timestamp":"2026-10-17T10:00:03Z","event":{"delta":{"text":"the file."}}}"#,
            r#"{"type":"assistant","timestamp":"2026-10-17T10:00:04Z","message":{"content":[{"type":"text","text":"Looking at the file."},{"type":"tool_use","id":"toolu_1","name":"Read","input":{"file_path":"src/main.rs"}}]}}"#,
            r#"this line is not json at all"#,
            r#"{"type":"user","timestamp":"2026-10-17T10:00:05Z","message":{"content":[{"type":"tool_result","tool_use_id":"toolu_1","content":"fn main() {}"}]}}"#,
            r#"{"type":"stream_event","timestamp":"2026-10-17T10:00:06Z","event":{"delta":{"text":"It is empty."}}}"#,
            r#"{"type":"assistant","timestamp":"2026-10-17T10:00:07Z","message":{"content":[{"type":"text","text":"It is empty."}]}}"#,
        ]
        .into_iter()
        .map(str::to_string)
        .collect()
    }

    /// The incremental reader that the live tail keeps per subscriber must read a stream exactly
    /// as the one-shot reader reads it whole — at every prefix, not only at the end, since each
    /// tick shows whatever has arrived so far.
    #[test]
    fn a_stream_fed_line_by_line_reads_as_the_whole_stream() {
        let lines = recorded();
        let mut stream = LiveStream::default();

        for (n, line) in lines.iter().enumerate() {
            stream.push_line(line);
            let whole = lines[..=n].join("\n");
            assert_eq!(
                stream.snapshot(),
                live_from_stream(&whole),
                "after {} line(s)",
                n + 1
            );
        }

        let end = stream.snapshot();
        assert!(!end.text.is_empty(), "the recorded stream says something");
        assert_eq!(end, live_from_stream(&lines.join("\n")));
    }

    fn call_line(name: &str, stamp: Option<&str>) -> String {
        let mut line = serde_json::json!({"type": "assistant", "message": {"content": [
            {"type": "tool_use", "id": "toolu_d", "name": name, "input": {}}
        ]}});
        if let Some(stamp) = stamp {
            line["timestamp"] = stamp.into();
        }
        line.to_string()
    }

    fn answer_line(stamp: Option<&str>, reported: serde_json::Value) -> String {
        let mut line = serde_json::json!({"type": "user", "tool_use_result": reported,
        "message": {"content": [
            {"type": "tool_result", "tool_use_id": "toolu_d", "content": "done"}
        ]}});
        if let Some(stamp) = stamp {
            line["timestamp"] = stamp.into();
        }
        line.to_string()
    }

    fn duration_of(lines: &[String]) -> Option<i64> {
        live_from_stream(&lines.join("\n")).did[0].duration_ms
    }

    const FROM: Option<&str> = Some("2026-10-17T10:00:00Z");
    const TO: Option<&str> = Some("2026-10-17T10:00:02.500Z");

    #[test]
    fn a_step_duration_is_serialised_when_known_and_omitted_when_not() {
        let known = ToolCall {
            duration_ms: Some(1200),
            ..ToolCall::default()
        };
        assert_eq!(serde_json::to_value(&known).unwrap()["duration_ms"], 1200);
        assert_eq!(known.without_result().duration_ms, Some(1200));

        let unknown = serde_json::to_value(ToolCall::default()).unwrap();
        assert!(unknown.get("duration_ms").is_none());
    }

    #[test]
    fn a_stored_tools_used_row_without_a_step_duration_still_reads() {
        let row = r#"[{"name":"Read","detail":"a.rs","started_at":"2026-10-17T10:00:00Z"}]"#;
        let calls: Vec<ToolCall> = serde_json::from_str(row).unwrap();
        assert_eq!(calls[0].duration_ms, None);
    }

    #[test]
    fn a_step_duration_prefers_the_clis_own_measurement() {
        for (name, reported, expected) in [
            ("WebFetch", serde_json::json!({"durationMs": 310}), 310),
            ("Agent", serde_json::json!({"totalDurationMs": 4100}), 4100),
            (
                "WebSearch",
                serde_json::json!({"durationSeconds": 1.25}),
                1250,
            ),
        ] {
            let lines = [call_line(name, FROM), answer_line(TO, reported)];
            assert_eq!(duration_of(&lines), Some(expected), "{name}");
        }
    }

    #[test]
    fn a_step_duration_falls_back_to_two_stream_timestamps() {
        let lines = [
            call_line("Read", FROM),
            answer_line(TO, serde_json::Value::Null),
        ];
        assert_eq!(duration_of(&lines), Some(2500));
    }

    #[test]
    fn a_step_duration_is_never_made_up_from_the_daemons_clock_or_zero() {
        let null = serde_json::Value::Null;
        for (from, to) in [
            (None, TO),
            (FROM, None),
            (None, None),
            (FROM, FROM),
            (TO, FROM),
        ] {
            let lines = [call_line("Read", from), answer_line(to, null.clone())];
            assert_eq!(duration_of(&lines), None, "{from:?} to {to:?}");
        }
        let zero = serde_json::json!({"durationMs": 0});
        let lines = [call_line("Glob", None), answer_line(TO, zero)];
        assert_eq!(duration_of(&lines), None);
        let payload = serde_json::json!({"durationMs": 90000});
        let lines = [
            call_line("mcp__media__probe", None),
            answer_line(TO, payload),
        ];
        assert_eq!(duration_of(&lines), None);
    }

    #[test]
    fn a_background_step_is_timed_by_its_tasks_end_and_not_by_the_launch() {
        let launch = [
            call_line("Agent", FROM),
            r#"{"type":"system","subtype":"task_started","task_id":"t1","tool_use_id":"toolu_d","is_backgrounded":true}"#.to_string(),
            answer_line(TO, serde_json::json!({"isAsync": true, "totalDurationMs": 10})),
            r#"{"type":"system","subtype":"task_progress","task_id":"t1","usage":{"duration_ms":700}}"#.to_string(),
        ];
        assert_eq!(duration_of(&launch), None);

        let mut ended = launch.to_vec();
        ended.push(
            r#"{"type":"system","subtype":"task_notification","task_id":"t1","status":"completed","usage":{"duration_ms":9000}}"#
                .to_string(),
        );
        assert_eq!(duration_of(&ended), Some(9000));
    }

    /// A stored stream is read again on every request, so reading it twice must say the same.
    #[test]
    fn a_recompute_of_a_stored_stream_gives_the_same_step_durations() {
        let stored = recorded().join("\n");
        let durations = || {
            live_from_stream(&stored)
                .did
                .iter()
                .map(|call| call.duration_ms)
                .collect::<Vec<_>>()
        };
        assert_eq!(durations(), vec![Some(1000)]);
        assert_eq!(durations(), durations());
    }
}
