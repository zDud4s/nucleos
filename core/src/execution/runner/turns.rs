//! Cutting a long-lived session into turns, and the usage each turn and run reports.

use super::*;

/// One turn's own numbers, out of a process that may answer more than once.
///
/// `RunOutcome` describes a PROCESS; this describes one answer inside it, the unit a conversation
/// is billed and recorded by.
// `cost_usd` is an `f64`, which is not `Eq`, for the reason `RunOutcome` gives above its own derive.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct TurnOutcome {
    pub session_id: Option<String>,
    /// What THIS turn added, never what the process has spent altogether.
    pub cost_usd: Option<f64>,
    pub usage: RunUsage,
    /// Whether the CLI summarised its context while producing THIS turn, not the process.
    pub compacted: bool,
}

/// What one line of a live process's stream means to whoever is recording turns.
///
/// A process serving several turns needs somebody to say where one answer ends: the CLI does so
/// only with a `result` line that looks like any other until parsed.
#[derive(Debug, Clone, PartialEq)]
pub enum TurnEvent {
    /// One line belonging to the turn that has not ended yet.
    Line(String),
    /// The turn that was in flight has ended, with its own numbers.
    Ended(TurnOutcome),
}

/// Splits one process's stdout into turns, a line at a time.
///
/// Only this knows that a `result` is a boundary and that the cost on it is cumulative.
pub struct TurnSplitter {
    pub(super) spent: f64,
    /// Belongs to the turn IN FLIGHT, and is cleared when that turn ends.
    ///
    /// Accumulated, not read off the `result` line, because it is not on it. Cleared at the
    /// boundary so a later turn does not inherit it.
    pub(super) compacted: bool,
}

impl TurnSplitter {
    pub fn new() -> Self {
        Self {
            spent: 0.0,
            compacted: false,
        }
    }

    /// The events this line produces, in the order a consumer must see them.
    ///
    /// A `result` line produces BOTH: it is the last line of the turn it ends, so the line is
    /// delivered before the end.
    pub fn line(&mut self, line: String) -> Vec<TurnEvent> {
        self.compacted = compacted_from_line(&line, self.compacted);
        match turn_from_result(&line, self.spent) {
            Some((mut turn, total)) => {
                self.spent = total;
                turn.compacted = std::mem::take(&mut self.compacted);
                vec![TurnEvent::Line(line), TurnEvent::Ended(turn)]
            }
            None => vec![TurnEvent::Line(line)],
        }
    }

    /// Everything the process has reported spending so far, which is what bills the PROCESS rather
    /// than any one turn inside it.
    pub fn spent(&self) -> f64 {
        self.spent
    }
}

/// What one `result` line added, given what the process has already reported spending — and the new
/// running total to carry into the next one. `None` for every line that does not end a turn.
///
/// Read differently on purpose: `total_cost_usd` is a running total over the process, so the cost
/// is differenced, while `num_turns` and `usage` describe only the turn and are not (differencing
/// counts could go negative). The session id is one for the whole live process, which is what lets
/// a conversation resume by it afterwards.
pub fn turn_from_result(line: &str, already_spent: f64) -> Option<(TurnOutcome, f64)> {
    let line = line.trim();
    let value = serde_json::from_str::<serde_json::Value>(line).ok()?;
    if value.get("type").and_then(|kind| kind.as_str()) != Some("result") {
        return None;
    }
    // `cost_usd` as the fallback spelling for the same reason the stdout loop accepts both: older
    // CLI builds emit it, and a turn whose cost silently read `None` would be a free turn in the
    // ledger.
    let spent = value
        .get("total_cost_usd")
        .or_else(|| value.get("cost_usd"))
        .and_then(serde_json::Value::as_f64);
    let turn = TurnOutcome {
        session_id: value
            .get("session_id")
            .and_then(serde_json::Value::as_str)
            .map(str::to_owned),
        cost_usd: spent.map(|total| total - already_spent),
        usage: extract_usage(line),
        // The SPLITTER's to fill: the fact is not on the `result` line this function parses, and
        // inventing it here from nothing would be a quieter way of saying `false`.
        compacted: false,
    };
    // A result carrying no cost at all must not reset the total: the next turn would then be
    // differenced against zero and billed for the whole conversation.
    Some((turn, spent.unwrap_or(already_spent)))
}

pub fn extract_usage(stdout: &str) -> RunUsage {
    let mut usage = RunUsage::default();
    for line in stdout.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        if let Ok(value) = serde_json::from_str::<serde_json::Value>(line)
            && value.get("type").and_then(|kind| kind.as_str()) == Some("result")
        {
            usage = RunUsage {
                input_tokens: value
                    .get("usage")
                    .and_then(|result_usage| result_usage.get("input_tokens"))
                    .and_then(serde_json::Value::as_i64),
                output_tokens: value
                    .get("usage")
                    .and_then(|result_usage| result_usage.get("output_tokens"))
                    .and_then(serde_json::Value::as_i64),
                cache_read_tokens: value
                    .get("usage")
                    .and_then(|result_usage| result_usage.get("cache_read_input_tokens"))
                    .and_then(serde_json::Value::as_i64),
                cache_creation_tokens: value
                    .get("usage")
                    .and_then(|result_usage| result_usage.get("cache_creation_input_tokens"))
                    .and_then(serde_json::Value::as_i64),
                num_turns: value.get("num_turns").and_then(serde_json::Value::as_i64),
            };
        }
    }
    usage
}

/// PURE: what a stream that never reached a `result` still says it used.
///
/// Sums the input-side figures once per `assistant` message (its blocks repeat them); those are
/// exact. `output_tokens` stays `None`: on an `assistant` event it is taken mid-write and far too
/// small. `num_turns` is counted by the same [`TurnCounter`] the ceiling reads. No cost: the budget
/// already charges a run with none by how long it ran (`budget::compute_spend`).
pub fn usage_without_a_result(stdout: &str) -> RunUsage {
    let mut turns = TurnCounter::default();
    let mut usage = RunUsage::default();
    for line in stdout.lines() {
        if !turns.line(line) {
            continue;
        }
        let Ok(value) = serde_json::from_str::<serde_json::Value>(line.trim()) else {
            continue;
        };
        let Some(reported) = value
            .get("message")
            .and_then(|message| message.get("usage"))
        else {
            continue;
        };
        let add = |total: &mut Option<i64>, field: &str| {
            if let Some(tokens) = reported.get(field).and_then(serde_json::Value::as_i64) {
                *total = Some(total.unwrap_or(0).saturating_add(tokens));
            }
        };
        add(&mut usage.input_tokens, "input_tokens");
        add(&mut usage.cache_read_tokens, "cache_read_input_tokens");
        add(
            &mut usage.cache_creation_tokens,
            "cache_creation_input_tokens",
        );
    }
    usage.num_turns = (turns.count() > 0).then_some(turns.count());
    usage
}
