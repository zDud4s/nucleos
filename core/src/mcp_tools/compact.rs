//! Compact-by-default answers for the MCP tools whose full output is large (`tree_status`,
//! `get_run`, and `node_tree` after them). `detail: "full"` always bypasses all of this.
//!
//! The reusable part is [`cap_value`] / [`compact_value`]: they bring a JSON value under a
//! character cap and attach a `truncated` note saying what was dropped and how to get more.

use std::collections::BTreeMap;

use serde_json::{Map, Value, json};

/// The cap on a summary answer, in characters of its JSON text.
pub const DEFAULT_CAP: usize = 8000;
/// Room kept free under the cap for the `truncated` note.
const NOTE_RESERVE: usize = 700;
/// Longest `dropped` list the note spells out.
const MAX_NOTE_ITEMS: usize = 6;
/// The hint a `tree_status` / `get_run` note gives for getting the whole answer.
pub const FULL_HINT: &str = "call again with detail:\"full\" for the complete answer";

/// How much a tool answers: a bounded summary (the default) or everything.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Detail {
    #[default]
    Summary,
    Full,
}

impl Detail {
    /// `None` and `"summary"` are the summary; `"full"` is everything; anything else is refused.
    pub fn parse(raw: Option<&str>) -> Result<Detail, String> {
        match raw {
            None | Some("summary") => Ok(Detail::Summary),
            Some("full") => Ok(Detail::Full),
            Some(other) => Err(format!(
                "detail must be \"summary\" or \"full\", not {other:?}"
            )),
        }
    }
}

/// `text` cut to `max` characters, with how much was cut said at the end.
pub fn truncate_text(text: &str, max: usize) -> String {
    let total = text.chars().count();
    if total <= max {
        return text.to_owned();
    }
    let kept: String = text.chars().take(max).collect();
    format!("{kept}… [+{} chars]", total - max)
}

fn size(value: &Value) -> usize {
    value.to_string().chars().count()
}

#[derive(Default)]
struct Cuts {
    strings: usize,
    arrays: BTreeMap<String, usize>,
    removed: Vec<String>,
}

fn shrink(value: &mut Value, str_max: usize, arr_max: usize, path: &str, cuts: &mut Cuts) {
    match value {
        Value::String(text) if text.chars().count() > str_max => {
            *text = truncate_text(text, str_max);
            cuts.strings += 1;
        }
        Value::Array(items) => {
            if items.len() > arr_max {
                *bump(&mut cuts.arrays, path) += items.len() - arr_max;
                items.truncate(arr_max);
            }
            for item in items {
                shrink(item, str_max, arr_max, path, cuts);
            }
        }
        Value::Object(map) => {
            for (key, child) in map.iter_mut() {
                shrink(child, str_max, arr_max, &format!("{path}.{key}"), cuts);
            }
        }
        _ => {}
    }
}

fn bump<'a>(map: &'a mut BTreeMap<String, usize>, path: &str) -> &'a mut usize {
    map.entry(path.to_owned()).or_insert(0)
}

/// Drops the tail of the biggest array, or the biggest key, once. False when nothing is left.
fn trim_once(value: &mut Value, path: &str, cuts: &mut Cuts) -> bool {
    match value {
        Value::Array(items) => {
            if items.is_empty() {
                return false;
            }
            let drop = if items.len() > 8 { items.len() / 4 } else { 1 };
            let keep = items.len() - drop;
            items.truncate(keep);
            *bump(&mut cuts.arrays, path) += drop;
            true
        }
        Value::Object(map) => {
            let Some(biggest) = map
                .iter()
                .max_by_key(|(_, child)| size(child))
                .map(|(key, _)| key.clone())
            else {
                return false;
            };
            let child_path = format!("{path}.{biggest}");
            if let Some(child) = map.get_mut(&biggest)
                && trim_once(child, &child_path, cuts)
            {
                return true;
            }
            map.remove(&biggest);
            cuts.removed.push(child_path);
            true
        }
        _ => false,
    }
}

/// `value` with long strings cut to `str_max` characters and arrays to `arr_max` items, then
/// brought under `cap` characters, with a `truncated` note when anything was cut. A value that
/// needed nothing comes back untouched.
pub fn compact_value(
    mut value: Value,
    str_max: usize,
    arr_max: usize,
    cap: usize,
    how_to_get_more: &str,
) -> Value {
    let mut cuts = Cuts::default();
    shrink(&mut value, str_max, arr_max, "$", &mut cuts);
    let budget = cap.saturating_sub(NOTE_RESERVE);
    for limit in [1000, 300, 120, 60] {
        if size(&value) <= budget {
            break;
        }
        shrink(&mut value, limit.min(str_max), arr_max, "$", &mut cuts);
    }
    while size(&value) > budget && trim_once(&mut value, "$", &mut cuts) {}

    if cuts.strings == 0 && cuts.arrays.is_empty() && cuts.removed.is_empty() {
        return value;
    }
    let mut dropped: Vec<String> = cuts
        .arrays
        .iter()
        .map(|(path, n)| format!("{path}: {n} more items"))
        .chain(cuts.removed.iter().map(|path| format!("{path}: removed")))
        .collect();
    let more = dropped.len().saturating_sub(MAX_NOTE_ITEMS);
    dropped.truncate(MAX_NOTE_ITEMS);
    if more > 0 {
        dropped.push(format!("and {more} more cuts"));
    }
    let note = json!({
        "cut_texts": cuts.strings,
        "dropped": dropped,
        "how_to_get_more": how_to_get_more,
    });
    let mut out = match value {
        Value::Object(map) => map,
        other => {
            let mut map = Map::new();
            map.insert("value".to_owned(), other);
            map
        }
    };
    out.insert("truncated".to_owned(), note.clone());
    let out = Value::Object(out);
    if size(&out) <= cap {
        return out;
    }
    json!({
        "truncated": note,
        "preview": truncate_text(&out.to_string(), cap / 2),
    })
}

/// [`compact_value`] with no per-string or per-array limit: only the overall cap.
pub fn cap_value(value: Value, cap: usize, how_to_get_more: &str) -> Value {
    compact_value(value, usize::MAX, usize::MAX, cap, how_to_get_more)
}

// ----- tree_status -----

/// Branch states that are over: such a branch is counted, not listed.
const FINISHED: &[&str] = &["merged", "dropped", "done", "landed", "abandoned"];

fn text_of(value: Option<&Value>, max: usize) -> Option<String> {
    match value? {
        Value::Null => None,
        Value::String(text) => Some(truncate_text(text, max)),
        other => Some(truncate_text(&other.to_string(), max)),
    }
}

fn last_of(branch: &Value, key: &str) -> Value {
    match branch
        .get(key)
        .and_then(Value::as_array)
        .and_then(|a| a.last())
    {
        Some(last) => compact_value(last.clone(), 200, 4, 1500, FULL_HINT),
        None => Value::Null,
    }
}

/// The queued resume of a parked branch whose decision is answered and which waits for a slot.
fn queued_resume(branch: &Value) -> Option<&Value> {
    if branch.get("state").and_then(Value::as_str) != Some("parked") {
        return None;
    }
    branch
        .get("park")
        .and_then(|park| park.get("queued_resume"))
}

/// Why a branch is in the state it is in: that it waits for a slot, the question it is parked on,
/// or why it was dropped.
fn reason_of(branch: &Value) -> Option<String> {
    if queued_resume(branch).is_some() {
        return Some("queued_for_slot".to_owned());
    }
    let park = branch.get("park").filter(|park| !park.is_null());
    text_of(park.and_then(|p| p.get("question")), 300)
        .or_else(|| text_of(park.and_then(|p| p.get("reason")), 300))
        .or_else(|| text_of(branch.get("drop_reason"), 300))
        .or_else(|| text_of(park, 300))
}

fn branch_entry(name: &str, branch: &Value, nodes: &[Value], deep: bool) -> Value {
    let mut entry = Map::new();
    entry.insert("branch".to_owned(), json!(name));
    for key in ["node_id", "state", "parent", "layer"] {
        if let Some(value) = branch.get(key).filter(|value| !value.is_null()) {
            entry.insert(key.to_owned(), value.clone());
        }
    }
    if let Some(reason) = text_of(branch.get("base_reason"), 200) {
        entry.insert("base_reason".to_owned(), json!(reason));
    }
    let waiting = branch
        .get("gate_progress")
        .and_then(Value::as_array)
        .filter(|views| {
            views
                .iter()
                .any(|view| view.get("waiting_on_verify") == Some(&json!(true)))
        });
    let turn_since = branch
        .get("gate_turn_waiting_since")
        .filter(|since| !since.is_null());
    if let Some(since) = turn_since {
        entry.insert("gate_turn_waiting_since".to_owned(), since.clone());
    }
    if let Some(at) = queued_resume(branch).and_then(|queued| queued.get("queued_at")) {
        entry.insert("queued_at".to_owned(), at.clone());
    }
    if let Some(reason) = reason_of(branch) {
        entry.insert("reason".to_owned(), json!(reason));
    } else if turn_since.is_some() {
        entry.insert("reason".to_owned(), json!("waiting_gate_turn"));
    } else if waiting.is_some() {
        entry.insert("reason".to_owned(), json!("waiting_on_verify"));
    }
    if let Some(views) = branch.get("gate_progress").filter(|v| !v.is_null()) {
        entry.insert(
            "gate_progress".to_owned(),
            compact_value(views.clone(), 400, 6, 3000, FULL_HINT),
        );
    }
    entry.insert("last_gate".to_owned(), last_of(branch, "gates"));
    entry.insert("last_review".to_owned(), last_of(branch, "reviews"));
    if let Some(object) = branch.as_object() {
        for (key, value) in object {
            if key.ends_with("_at") && !value.is_null() {
                entry.insert(key.clone(), value.clone());
            }
        }
    }
    if let Some(node) = nodes
        .iter()
        .find(|node| node.get("branch").and_then(Value::as_str) == Some(name))
    {
        for key in ["kind", "depth"] {
            if let Some(value) = node.get(key) {
                entry.insert(key.to_owned(), value.clone());
            }
        }
        if let Some(reason) = text_of(node.get("descent").and_then(|d| d.get("reason")), 200) {
            entry.insert("descent_reason".to_owned(), json!(reason));
        }
        if node
            .get("degraded")
            .is_some_and(|d| !d.is_null() && d != &json!(false))
        {
            entry.insert("degraded".to_owned(), node["degraded"].clone());
        }
    }
    if deep {
        entry.insert(
            "gates".to_owned(),
            compact_value(
                branch.get("gates").cloned().unwrap_or(json!([])),
                300,
                5,
                3000,
                FULL_HINT,
            ),
        );
    }
    Value::Object(entry)
}

/// The bounded view of `GET /trees/{id}`: ids, states, counts per state, every unfinished branch
/// with its reason and latest gate/review, finished branches collapsed to a count. With `node_id`
/// only the branch bound to that node (or named so) is answered, finished or not.
pub fn summarize_tree(status: Value, node_id: Option<&str>) -> Value {
    let nodes: Vec<Value> = status
        .get("nodes")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let branches = status
        .get("manifest")
        .and_then(|m| m.get("branches"))
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();

    let mut counts: BTreeMap<String, usize> = BTreeMap::new();
    let mut live = Vec::new();
    let mut finished = 0usize;
    let mut picked = Vec::new();
    for (name, branch) in &branches {
        let state = branch.get("state").and_then(Value::as_str).unwrap_or("?");
        *counts.entry(state.to_owned()).or_insert(0) += 1;
        if let Some(wanted) = node_id {
            let bound = branch.get("node_id").and_then(Value::as_str) == Some(wanted);
            if bound || name == wanted {
                picked.push(branch_entry(name, branch, &nodes, true));
            }
        } else if FINISHED.contains(&state) {
            finished += 1;
        } else {
            live.push(branch_entry(name, branch, &nodes, false));
        }
    }

    let mut out = Map::new();
    out.insert("detail".to_owned(), json!("summary"));
    for key in [
        "id",
        "root_node_id",
        "project_id",
        "feature_branch",
        "state",
        "capacity",
        "parallelism_possible",
        "parallelism_observed",
        "created_at",
        "updated_at",
    ] {
        if let Some(value) = status.get(key).filter(|value| !value.is_null()) {
            out.insert(key.to_owned(), value.clone());
        }
    }
    if let Some(goal) = text_of(status.get("goal"), 400) {
        out.insert("goal".to_owned(), json!(goal));
    }
    if let Some(failure) = text_of(status.get("root_start_failure"), 300) {
        out.insert("root_start_failure".to_owned(), json!(failure));
    }
    if let Some(advice) = status
        .get("advice")
        .filter(|advice| advice.as_array().is_some_and(|list| !list.is_empty()))
    {
        out.insert(
            "advice".to_owned(),
            compact_value(advice.clone(), 200, 6, 1500, FULL_HINT),
        );
    }
    out.insert("counts".to_owned(), json!(counts));
    if node_id.is_some() {
        out.insert("node_filter".to_owned(), json!(node_id));
        out.insert("branches".to_owned(), Value::Array(picked));
    } else {
        out.insert("branches".to_owned(), Value::Array(live));
        out.insert("finished_collapsed".to_owned(), json!(finished));
    }
    let decisions: Vec<Value> = status
        .get("open_decisions")
        .and_then(Value::as_array)
        .map(|list| {
            list.iter()
                .map(|d| {
                    json!({
                        "id": d.get("id"),
                        "branch": d.get("branch"),
                        "node_id": d.get("node_id"),
                        "question": text_of(d.get("question"), 300),
                    })
                })
                .collect()
        })
        .unwrap_or_default();
    out.insert("open_decisions".to_owned(), Value::Array(decisions));
    if let Some(pending) = status.get("pending_starts").and_then(Value::as_array)
        && !pending.is_empty()
    {
        // `get_tree` already orders them by `queued_at`; the reason is clipped like a question.
        let rows: Vec<Value> = pending
            .iter()
            .map(|p| {
                let mut row = json!({
                    "name": p.get("name"),
                    "since": p.get("since"),
                    "reason": text_of(p.get("reason"), 300),
                });
                if let Some(base_reason) = text_of(p.get("base_reason"), 200) {
                    row["base_reason"] = json!(base_reason);
                }
                row
            })
            .collect();
        out.insert("pending_starts".to_owned(), Value::Array(rows));
    }
    if let Some(refusals) = status.get("start_refusals").and_then(Value::as_array) {
        let recent: Vec<Value> = refusals
            .iter()
            .rev()
            .take(3)
            .map(|r| compact_value(r.clone(), 200, 4, 1200, FULL_HINT))
            .collect();
        out.insert(
            "start_refusals".to_owned(),
            json!({"count": refusals.len(), "latest": recent}),
        );
    }
    cap_value(Value::Object(out), DEFAULT_CAP, FULL_HINT)
}

/// Adds `spent_usd` (from `GET /trees/{id}/cost`) to a tree summary. A cost that is absent, an
/// error, or without a number leaves the summary as it was: the endpoint may not exist yet.
/// The field is one small number, added after the cap, so the summary stays well under 16000.
pub fn with_spent_usd(mut summary: Value, cost: Option<&Value>) -> Value {
    let spent = cost
        .and_then(|cost| cost.get("spent_usd"))
        .filter(|spent| spent.is_number());
    if let (Some(spent), Some(map)) = (spent, summary.as_object_mut()) {
        map.insert("spent_usd".to_owned(), spent.clone());
    }
    summary
}

// ----- node_tree -----

/// Work-node statuses that are still in play: such a node is listed, the `done` ones are counted.
const NODE_FINISHED: &[&str] = &["done"];
/// Longest rendered `text` a summary keeps; the full rendering is up to 16000 characters.
const NODE_TEXT_MAX: usize = 2500;
/// Longest `owned_paths` / `pointers` list a summarized node spells out.
const NODE_PATHS_MAX: usize = 6;

fn short_list(node: &Value, key: &str) -> Option<Value> {
    let list = node.get(key).and_then(Value::as_array)?;
    if list.is_empty() {
        return None;
    }
    let mut shown: Vec<Value> = list
        .iter()
        .take(NODE_PATHS_MAX)
        .map(|item| match item {
            Value::String(text) => json!(truncate_text(text, 120)),
            other => other.clone(),
        })
        .collect();
    if list.len() > NODE_PATHS_MAX {
        shown.push(json!(format!("… +{} more", list.len() - NODE_PATHS_MAX)));
    }
    Some(Value::Array(shown))
}

/// The bounded view of `GET /nodes/tree/{root_id}`: the root's goal and decisions, counts per
/// status, every node that is not `done` (ids, parent, depth, status, short summary), the done
/// ones collapsed to a count, and the rendered `text` cut. Callers that parse the node list
/// (`tree.py`, `tree_record.py`) need `detail: "full"`.
pub fn summarize_node_tree(tree: Value) -> Value {
    let nodes: Vec<Value> = tree
        .get("nodes")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let mut counts: BTreeMap<String, usize> = BTreeMap::new();
    let mut live = Vec::new();
    let mut finished = 0usize;
    for node in &nodes {
        let status = node.get("status").and_then(Value::as_str).unwrap_or("?");
        *counts.entry(status.to_owned()).or_insert(0) += 1;
        if NODE_FINISHED.contains(&status) {
            finished += 1;
            continue;
        }
        let mut entry = Map::new();
        for key in ["id", "parent_id", "depth", "kind", "status", "updated_at"] {
            if let Some(value) = node.get(key).filter(|value| !value.is_null()) {
                entry.insert(key.to_owned(), value.clone());
            }
        }
        if let Some(title) = text_of(node.get("title"), 120) {
            entry.insert("title".to_owned(), json!(title));
        }
        if let Some(summary) = text_of(node.get("summary"), 300) {
            entry.insert("summary".to_owned(), json!(summary));
        }
        for key in ["owned_paths", "pointers"] {
            if let Some(list) = short_list(node, key) {
                entry.insert(key.to_owned(), list);
            }
        }
        live.push(Value::Object(entry));
    }

    let mut out = Map::new();
    out.insert("detail".to_owned(), json!("summary"));
    for key in ["root_id", "status"] {
        if let Some(value) = tree.get(key).filter(|value| !value.is_null()) {
            out.insert(key.to_owned(), value.clone());
        }
    }
    if let Some(goal) = text_of(tree.get("goal"), 400) {
        out.insert("goal".to_owned(), json!(goal));
    }
    if let Some(list) = tree.get("decisions").and_then(Value::as_array) {
        let shown: Vec<Value> = list
            .iter()
            .take(8)
            .map(|d| json!(text_of(Some(d), 300)))
            .collect();
        out.insert(
            "decisions".to_owned(),
            json!({"count": list.len(), "latest": shown}),
        );
    }
    out.insert("counts".to_owned(), json!(counts));
    out.insert("nodes".to_owned(), Value::Array(live));
    out.insert("finished_collapsed".to_owned(), json!(finished));
    let full_text = tree.get("text").and_then(Value::as_str).unwrap_or_default();
    if let Some(text) = text_of(tree.get("text"), NODE_TEXT_MAX) {
        out.insert("text".to_owned(), json!(text));
    }
    let how_to_get_more =
        "call again with detail:\"full\" for every node and the whole rendered text";
    if finished > 0 || full_text.chars().count() > NODE_TEXT_MAX {
        out.insert(
            "note".to_owned(),
            json!(format!(
                "{finished} done node(s) counted, not listed; text cut to {NODE_TEXT_MAX} chars; \
                 {how_to_get_more}"
            )),
        );
    }
    cap_value(Value::Object(out), DEFAULT_CAP, how_to_get_more)
}

// ----- get_run -----

/// The bounded view of a run: scalars and timestamps kept, long text (logs, transcripts, output)
/// cut, long lists cut to their head.
pub fn summarize_run(run: Value) -> Value {
    let mut out = compact_value(run, 500, 10, DEFAULT_CAP, FULL_HINT);
    if let Value::Object(map) = &mut out {
        map.insert("detail".to_owned(), json!("summary"));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_small_value_comes_back_untouched() {
        let value = json!({"id": 1, "status": "done"});
        assert_eq!(cap_value(value.clone(), DEFAULT_CAP, FULL_HINT), value);
    }

    #[test]
    fn a_huge_value_is_capped_with_a_note_saying_how_to_get_more() {
        let items: Vec<Value> = (0..2000)
            .map(|i| json!({"n": i, "text": "x".repeat(200)}))
            .collect();
        let out = cap_value(json!({"id": 7, "items": items}), DEFAULT_CAP, FULL_HINT);
        assert!(size(&out) <= DEFAULT_CAP, "was {}", size(&out));
        assert_eq!(out["id"], json!(7));
        let note = &out["truncated"];
        assert!(note["how_to_get_more"].as_str().unwrap().contains("full"));
        assert!(!note["dropped"].as_array().unwrap().is_empty());
    }

    #[test]
    fn a_non_object_root_is_wrapped_to_carry_the_note() {
        let out = cap_value(
            Value::Array(vec![json!("y".repeat(100)); 400]),
            2000,
            FULL_HINT,
        );
        assert!(size(&out) <= 2000);
        assert!(out.get("truncated").is_some());
    }

    #[test]
    fn detail_parses_summary_full_and_refuses_the_rest() {
        assert_eq!(Detail::parse(None), Ok(Detail::Summary));
        assert_eq!(Detail::parse(Some("summary")), Ok(Detail::Summary));
        assert_eq!(Detail::parse(Some("full")), Ok(Detail::Full));
        assert!(Detail::parse(Some("everything")).is_err());
    }

    #[test]
    fn a_branch_waiting_on_a_gate_ticket_says_so_and_shows_its_units() {
        let status = json!({"manifest": {"branches": {"api": {
            "state": "green",
            "gate_progress": [{"ticket": 9, "waiting_on_verify": true,
                "units": [{"status": "queued"}], "last_failing_output_tail": "Diff in a.rs"}],
        }}}, "nodes": []});
        let out = summarize_tree(status, None);
        let text = out.to_string();
        assert!(text.contains("waiting_on_verify"), "{text}");
        assert!(text.contains("Diff in a.rs"), "{text}");
    }

    #[test]
    fn a_branch_waiting_for_a_gate_turn_says_so_and_since_when() {
        let status = json!({"manifest": {"branches": {
            "api": {
                "state": "green", "gate_turn_waiting_since": 1700,
                "gate_progress": [{"ticket": 9, "waiting_on_verify": true}],
            },
            "held": {
                "state": "parked", "gate_turn_waiting_since": 1800,
                "park": {"question": "which way?"},
            },
        }}, "nodes": []});

        let out = summarize_tree(status, None);

        let entry = |name: &str| {
            out["branches"]
                .as_array()
                .unwrap()
                .iter()
                .find(|branch| branch["branch"] == json!(name))
                .unwrap()
                .clone()
        };
        assert_eq!(entry("api")["reason"], json!("waiting_gate_turn"));
        assert_eq!(entry("api")["gate_turn_waiting_since"], json!(1700));
        assert_eq!(entry("held")["reason"], json!("which way?"));
        assert_eq!(entry("held")["gate_turn_waiting_since"], json!(1800));
    }

    #[test]
    fn a_branch_queued_for_a_slot_says_so_instead_of_the_answered_question() {
        let status = json!({"manifest": {"branches": {"api": {
            "state": "parked",
            "park": {
                "question": "which way?",
                "queued_resume": {"text": "go", "origin": "owner", "queued_at": "t1"},
            },
        }}}, "nodes": []});

        let out = summarize_tree(status, None);

        let entry = &out["branches"][0];
        assert_eq!(entry["reason"], json!("queued_for_slot"));
        assert_eq!(entry["queued_at"], json!("t1"));
    }

    fn big_tree() -> Value {
        let mut branches = Map::new();
        for i in 0..60 {
            branches.insert(
                format!("done-{i}"),
                json!({"name": format!("done-{i}"), "state": "merged", "node_id": format!("n{i}"),
                       "gates": [{"log": "g".repeat(500)}], "merged_at": "t"}),
            );
        }
        branches.insert(
            "stuck".to_owned(),
            json!({"name": "stuck", "state": "parked", "node_id": "nx",
                   "park": {"question": "q".repeat(2000)},
                   "gates": [{"log": "old"}, {"log": "new".repeat(900)}]}),
        );
        json!({
            "id": "tree-1", "state": "running", "goal": "g".repeat(5000),
            "manifest": {"branches": branches},
            "nodes": [{"branch": "stuck", "kind": "leaf", "depth": 1}],
            "open_decisions": [], "start_refusals": [],
        })
    }

    #[test]
    fn tree_summary_keeps_the_planned_and_the_observed_parallelism() {
        let status = json!({"parallelism_possible": 3, "parallelism_observed": 2});
        let out = summarize_tree(status, None);
        assert_eq!(out["parallelism_possible"], 3);
        assert_eq!(out["parallelism_observed"], 2);
    }

    #[test]
    fn tree_summary_collapses_finished_branches_and_keeps_the_stuck_one() {
        let out = summarize_tree(big_tree(), None);
        assert!(size(&out) <= DEFAULT_CAP);
        assert_eq!(out["finished_collapsed"], json!(60));
        assert_eq!(out["counts"]["merged"], json!(60));
        let branches = out["branches"].as_array().unwrap();
        assert_eq!(branches.len(), 1);
        assert_eq!(branches[0]["branch"], json!("stuck"));
        assert_eq!(branches[0]["kind"], json!("leaf"));
        assert!(branches[0]["reason"].as_str().unwrap().contains("chars]"));
        assert!(out["goal"].as_str().unwrap().len() < 600);
    }

    #[test]
    fn tree_brief_with_spend_stays_under_16000_even_for_a_huge_tree() {
        let mut tree = big_tree();
        for i in 0..400 {
            tree["manifest"]["branches"][format!("live-{i}")] = json!({
                "state": "running", "node_id": format!("l{i}"),
                "park": {"question": "q".repeat(3000)},
            });
        }
        let brief = with_spent_usd(
            summarize_tree(tree, None),
            Some(&json!({"spent_usd": 12.25})),
        );
        assert!(size(&brief) <= 16_000, "{}", size(&brief));
        assert_eq!(brief["spent_usd"], json!(12.25));
    }

    #[test]
    fn tree_summary_carries_pending_starts_clipped_and_omits_them_when_empty() {
        assert!(
            summarize_tree(big_tree(), None)
                .get("pending_starts")
                .is_none()
        );

        let mut tree = big_tree();
        tree["pending_starts"] = json!([
            {"name": "api", "since": "2026-11-21T09:00:00Z", "reason": "r".repeat(2000)},
            {"name": "ui", "since": null, "reason": null},
        ]);
        let out = summarize_tree(tree, None);

        let pending = out["pending_starts"].as_array().unwrap();
        assert_eq!(pending.len(), 2);
        assert_eq!(pending[0]["name"], json!("api"));
        assert_eq!(pending[0]["since"], json!("2026-11-21T09:00:00Z"));
        assert!(pending[0]["reason"].as_str().unwrap().len() < 600);
        assert_eq!(pending[1]["since"], Value::Null);
        assert_eq!(pending[1]["reason"], Value::Null);
    }

    #[test]
    fn spent_usd_is_added_when_the_cost_answers_and_skipped_otherwise() {
        let base = summarize_tree(big_tree(), None);
        let with = with_spent_usd(base.clone(), Some(&json!({"spent_usd": 1.5, "budget": {}})));
        assert_eq!(with["spent_usd"], json!(1.5));
        assert!(size(&with) <= 16_000);
        assert_eq!(with_spent_usd(base.clone(), None), base);
        assert_eq!(
            with_spent_usd(base.clone(), Some(&json!({"error": "gone"}))),
            base
        );
        assert_eq!(
            with_spent_usd(base.clone(), Some(&json!({"spent_usd": "x"}))),
            base
        );
    }

    #[test]
    fn tree_summary_filters_to_one_node_even_when_finished() {
        let out = summarize_tree(big_tree(), Some("n3"));
        let branches = out["branches"].as_array().unwrap();
        assert_eq!(branches.len(), 1);
        assert_eq!(branches[0]["branch"], json!("done-3"));
        assert!(out.get("finished_collapsed").is_none());
    }

    #[test]
    fn tree_summary_shows_each_branchs_depth_and_why_it_descended() {
        let reason = "piece api-x estimated 180000 tokens > leaf_budget 120000";
        let status = json!({
            "id": "tree-1", "state": "running", "goal": "g",
            "manifest": {"branches": {
                "api": {"state": "running", "node_id": "n1"},
                "api-x": {"state": "running", "node_id": "n2", "parent": "api"},
            }},
            "nodes": [
                {"branch": "api", "kind": "leaf", "depth": 1, "descent": null},
                {"branch": "api-x", "kind": "orchestrator", "depth": 2,
                 "descent": {"kind": "orchestrator", "depth": 2, "reason": reason}},
            ],
            "open_decisions": [],
        });

        let out = summarize_tree(status, None);

        let branches = out["branches"].as_array().unwrap();
        let find = |name: &str| branches.iter().find(|b| b["branch"] == name).unwrap();
        assert_eq!(find("api")["depth"], json!(1));
        assert!(find("api").get("descent_reason").is_none(), "a plain leaf");
        assert_eq!(find("api-x")["depth"], json!(2));
        assert_eq!(find("api-x")["kind"], json!("orchestrator"));
        assert_eq!(find("api-x")["descent_reason"], json!(reason));
    }

    fn big_node_tree() -> Value {
        let mut nodes = vec![
            json!({"id": "root", "parent_id": null, "depth": 0, "kind": "root",
            "title": "root", "status": "running", "summary": null,
            "owned_paths": [], "pointers": [], "updated_at": "t"}),
        ];
        for i in 0..80 {
            nodes.push(
                json!({"id": format!("d{i}"), "parent_id": "root", "depth": 1,
                "kind": "leaf", "title": "t".repeat(300), "status": "done",
                "summary": "s".repeat(1500), "owned_paths": ["a/b.rs"], "pointers": [],
                "updated_at": "t"}),
            );
        }
        nodes.push(
            json!({"id": "bad", "parent_id": "root", "depth": 1, "kind": "leaf",
            "title": "broken", "status": "blocked", "summary": "x".repeat(2000),
            "owned_paths": (0..20).map(|i| format!("p/{i}.rs")).collect::<Vec<_>>(),
            "pointers": [], "updated_at": "t9"}),
        );
        json!({"root_id": "root", "goal": "g".repeat(5000), "status": "running",
               "decisions": ["use x"], "nodes": nodes, "text": "T".repeat(16_000)})
    }

    #[test]
    fn node_tree_summary_lists_the_unfinished_and_counts_the_done() {
        let out = summarize_node_tree(big_node_tree());
        assert!(size(&out) <= DEFAULT_CAP, "was {}", size(&out));
        assert_eq!(out["finished_collapsed"], json!(80));
        assert_eq!(out["counts"]["done"], json!(80));
        assert_eq!(out["counts"]["blocked"], json!(1));
        let ids: Vec<&str> = out["nodes"]
            .as_array()
            .unwrap()
            .iter()
            .map(|n| n["id"].as_str().unwrap())
            .collect();
        assert_eq!(ids, ["root", "bad"]);
        assert_eq!(out["nodes"][1]["updated_at"], json!("t9"));
        assert_eq!(out["nodes"][1]["owned_paths"].as_array().unwrap().len(), 7);
        assert!(out["note"].as_str().unwrap().contains("full"));
        assert_eq!(out["decisions"]["count"], json!(1));
    }

    #[test]
    fn run_summary_cuts_logs_and_keeps_the_scalars() {
        let run = json!({"id": 5, "status": "failed", "created_at": "t0",
                         "log": "L".repeat(50_000), "events": vec![json!({"a": 1}); 100]});
        let out = summarize_run(run.clone());
        assert!(size(&out) <= DEFAULT_CAP);
        assert_eq!(out["id"], json!(5));
        assert_eq!(out["status"], json!("failed"));
        assert_eq!(out["events"].as_array().unwrap().len(), 10);
        assert!(out["truncated"]["how_to_get_more"].is_string());
        assert_eq!(out["detail"], json!("summary"));
    }
}
