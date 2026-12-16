//! The state machines a project's code draws, read as text.
//!
//! Every compare-and-set statement of the shape "UPDATE table, SET a status column to a value,
//! WHERE the same column holds another value" is a transition of that column's lifecycle. This
//! module reads those statements out of any scanned text file and groups them per (table, column),
//! so the lifecycle is extracted from the code and never drawn by hand.
//!
//! A Rust file may also declare a lifecycle in docs: an enum named `*State` (column `enum`), or a
//! string-array constant `<NAME>_STATES: [&str; N]` (column `const`), whose variants or elements
//! say "Arrives from `a`" or "Leaves for `b`, `c`".
//!
//! Sentinels: a transition whose guard names no literal state comes from `"*"` (any state); one
//! whose new value is bound at runtime goes to `"?"`. Test files and comment lines are not read.

use regex::Regex;
use serde::Serialize;
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::LazyLock;

/// Stands for "any state": the statement names no literal state to move from.
pub const ANY: &str = "*";
/// Stands for "computed": the new value is bound at runtime, so no literal is known.
pub const COMPUTED: &str = "?";

/// How far past the keyword a statement is followed before it is cut off.
const STATEMENT_CAP: usize = 4000;

/// One compare-and-set statement's move, with where it was found.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Transition {
    pub from: String,
    pub to: String,
    /// The `fn`, `def`, `function` or `func` that most recently opened before the statement.
    pub function: Option<String>,
    pub path: String,
    /// 1-based line of the statement's keyword.
    pub line: usize,
}

/// The lifecycle of one (table, column), as the code draws it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Machine {
    pub table: String,
    pub column: String,
    /// The literal states only, sorted: neither sentinel is listed.
    pub states: Vec<String>,
    pub transitions: Vec<Transition>,
    /// The code writes a state that the diagram of this machine does not draw
    /// ([`KNOWN_STATES`]): the diagram is shown marked, never silently wrong.
    pub stale: bool,
}

/// The states each lifecycle diagram draws, per table with a `status` column. A state the núcleo's
/// code gains marks its machine `stale` and fails the test in `ratchet_tests.rs` until it is added
/// here, together with its place in the diagram.
pub const KNOWN_STATES: [(&str, &[&str]); 5] = [
    (
        "job_nodes",
        &[
            "pending",
            "running",
            "implemented",
            "passed",
            "failed",
            "cancelled",
            "gate_failed",
            "gate_errored",
            "skipped",
            "superseded",
            "merging",
            "conflicted",
            "reverted",
            "revert_failed",
            "orphaned",
        ],
    ),
    (
        "proposals",
        &[
            "pending",
            "approved",
            "rejected",
            "expired",
            "awaiting_approval",
            "declined",
        ],
    ),
    (
        "specs",
        &[
            "discovered",
            "extracting",
            "extracted",
            "audited",
            "queued",
            "in_progress",
            "done",
            "blocked",
            "needs_owner",
            "abandoned",
        ],
    ),
    (
        "task_claims",
        &["probing", "open", "claimed", "done", "abandoned"],
    ),
    (
        "verify_runs",
        &[
            "queued",
            "running",
            "passed",
            "failed",
            "errored",
            "infra",
            "skipped_cached",
            "superseded",
        ],
    ),
];

/// Whether the diagram of `(table, column)` draws `state`. A machine nothing draws by hand is its
/// own diagram, so every state of it is known.
pub(crate) fn drawn(table: &str, column: &str, state: &str) -> bool {
    if column != "status" || state == ANY || state == COMPUTED {
        return true;
    }
    KNOWN_STATES
        .iter()
        .find(|(known, _)| *known == table)
        .is_none_or(|(_, states)| states.contains(&state))
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct States {
    pub machines: Vec<Machine>,
    pub files_read: usize,
    /// Tables holding a `status` their diagram skeleton does not draw: that diagram is outdated.
    pub outdated: Vec<String>,
}

static UPDATE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)\bUPDATE\s+([A-Za-z_][\w.]*)\s+SET\b").expect("the update pattern")
});

static TEST_TAIL: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"#\[cfg\(test\)\]\s*\n\s*mod\s").expect("the test-module pattern")
});

static EXISTS: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)\b(?:NOT\s+)?EXISTS\s*\(").expect("the exists pattern"));

static FUNCTION: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\b(?:fn|def|function)\s+([A-Za-z_]\w*)|\bfunc\s+(?:\([^)]*\)\s*)?([A-Za-z_]\w*)")
        .expect("the function pattern")
});

static QUOTED: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"'([^']*)'").expect("the quoted-value pattern"));

/// A literal `\n`, `\r` or `\t` inside a string is whitespace to the SQL it spells. Each escape is
/// swapped for two spaces, so every offset (and every real newline) stays where it was.
fn unescaped(source: &str) -> String {
    source
        .replace("\\n", "  ")
        .replace("\\r", "  ")
        .replace("\\t", "  ")
}

/// A Rust file stops being production code at its test module.
fn production_part<'a>(path: &str, text: &'a str) -> &'a str {
    if !path.ends_with(".rs") {
        return text;
    }
    TEST_TAIL
        .find(text)
        .map_or(text, |found| &text[..found.start()])
}

fn starts_as_comment(text: &str, at: usize) -> bool {
    let line_start = text[..at].rfind('\n').map_or(0, |index| index + 1);
    let line = text[line_start..].trim_start();
    ["//", "/*", "*", "#", "--"]
        .iter()
        .any(|opener| line.starts_with(opener))
}

fn statement_after(text: &str, start: usize) -> &str {
    let rest = &text[start..];
    let stop = rest.find(['"', '`', ';']).unwrap_or(rest.len());
    let mut end = stop.min(STATEMENT_CAP);
    while !rest.is_char_boundary(end) {
        end -= 1;
    }
    &rest[..end]
}

fn is_word_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || byte == b'_'
}

/// The first `word` outside every parenthesis and every `'...'` literal.
fn find_keyword(text: &str, word: &str) -> Option<usize> {
    let bytes = text.as_bytes();
    let (mut depth, mut quoted) = (0usize, false);
    for (index, &byte) in bytes.iter().enumerate() {
        match byte {
            b'\'' => quoted = !quoted,
            _ if quoted => {}
            b'(' => depth += 1,
            b')' => depth = depth.saturating_sub(1),
            _ if depth == 0 => {
                let end = index + word.len();
                let before = index == 0 || !is_word_byte(bytes[index - 1]);
                let after = end >= bytes.len() || !is_word_byte(bytes[end]);
                if before
                    && after
                    && end <= bytes.len()
                    && bytes[index..end].eq_ignore_ascii_case(word.as_bytes())
                {
                    return Some(index);
                }
            }
            _ => {}
        }
    }
    None
}

fn cut_at<'a>(text: &'a str, word: &str) -> &'a str {
    find_keyword(text, word).map_or(text, |index| &text[..index])
}

/// The SET clause and the WHERE clause of one statement (the latter empty when there is none).
fn clauses(statement: &str) -> (&str, &str) {
    let (set, filter) = match find_keyword(statement, "WHERE") {
        Some(index) => (&statement[..index], &statement[index + "WHERE".len()..]),
        None => (statement, ""),
    };
    (cut_at(set, "RETURNING"), cut_at(filter, "RETURNING"))
}

fn split_top_level(text: &str) -> Vec<&str> {
    let (mut depth, mut quoted, mut from) = (0usize, false, 0usize);
    let mut parts = Vec::new();
    for (index, byte) in text.bytes().enumerate() {
        match byte {
            b'\'' => quoted = !quoted,
            _ if quoted => {}
            b'(' => depth += 1,
            b')' => depth = depth.saturating_sub(1),
            b',' if depth == 0 => {
                parts.push(&text[from..index]);
                from = index + 1;
            }
            _ => {}
        }
    }
    parts.push(&text[from..]);
    parts
}

fn is_status_column(column: &str) -> bool {
    column == "status"
        || column == "state"
        || column.ends_with("_status")
        || column.ends_with("_state")
}

/// `'x'` and nothing else is a literal.
fn literal(value: &str) -> Option<&str> {
    let inner = value.strip_prefix('\'')?.strip_suffix('\'')?;
    (!inner.contains('\'')).then_some(inner)
}

/// (column, new value) for every status-like column the SET clause assigns.
fn assignments(set_clause: &str) -> Vec<(String, String)> {
    split_top_level(set_clause)
        .into_iter()
        .filter_map(|item| {
            let (lhs, rhs) = item.split_once('=')?;
            let column = lhs.trim().rsplit('.').next()?.to_ascii_lowercase();
            let plain = column
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '_');
            if !plain || !is_status_column(&column) {
                return None;
            }
            let rhs = rhs
                .trim_end_matches(|c: char| c.is_whitespace() || c == '\\')
                .trim();
            let to = literal(rhs).unwrap_or(COMPUTED).to_string();
            Some((column, to))
        })
        .collect()
}

/// The index of the parenthesis closing the one at `open`, ignoring `'...'` literals.
fn matching_paren(text: &str, open: usize) -> Option<usize> {
    let (mut depth, mut quoted) = (0usize, false);
    for (index, byte) in text.bytes().enumerate().skip(open) {
        match byte {
            b'\'' => quoted = !quoted,
            _ if quoted => {}
            b'(' => depth += 1,
            b')' => {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    return Some(index);
                }
            }
            _ => {}
        }
    }
    None
}

/// The WHERE clause without its `[NOT] EXISTS (...)` groups: what a subquery guards is not what
/// the row moves from.
fn strip_exists(filter: &str) -> String {
    let mut text = filter.to_string();
    while let Some(found) = EXISTS.find(&text) {
        let (start, open) = (found.start(), found.end() - 1);
        let close = matching_paren(&text, open).map_or(text.len(), |index| index + 1);
        text.replace_range(start..close, " ");
    }
    text
}

/// The literal states the WHERE clause guards `column` of `table` with, or `["*"]` for none.
fn guards(filter: &str, table: &str, column: &str) -> Vec<String> {
    let pattern = format!(
        r"(?i)(?:^|[^\w.])(?:(\w+)\.)?{}\s*(?:=\s*'([^']*)'|IN\b\s*\(([^)]*)\))",
        regex::escape(column)
    );
    let Ok(guard) = Regex::new(&pattern) else {
        return vec![ANY.to_string()];
    };
    let own = table.rsplit('.').next().unwrap_or(table);
    let mut from: Vec<String> = Vec::new();
    for caps in guard.captures_iter(&strip_exists(filter)) {
        if caps
            .get(1)
            .is_some_and(|qualifier| !qualifier.as_str().eq_ignore_ascii_case(own))
        {
            continue;
        }
        let values: Vec<String> = match (caps.get(2), caps.get(3)) {
            (Some(one), _) => vec![one.as_str().to_string()],
            (None, Some(list)) => QUOTED
                .captures_iter(list.as_str())
                .map(|value| value[1].to_string())
                .collect(),
            _ => Vec::new(),
        };
        for value in values {
            if !from.contains(&value) {
                from.push(value);
            }
        }
    }
    if from.is_empty() {
        from.push(ANY.to_string());
    }
    from
}

fn enclosing_function(before: &str) -> Option<String> {
    FUNCTION.captures_iter(before).last().and_then(|caps| {
        caps.get(1)
            .or_else(|| caps.get(2))
            .map(|name| name.as_str().to_string())
    })
}

/// Every status transition one file's text spells, as (table, column, transition).
pub fn transitions(path: &str, source: &str) -> Vec<(String, String, Transition)> {
    let normalized = unescaped(source);
    let text = production_part(path, &normalized);
    let mut found = Vec::new();
    for caps in UPDATE.captures_iter(text) {
        let keyword = caps.get(0).expect("the whole match");
        if starts_as_comment(text, keyword.start()) {
            continue;
        }
        let table = caps[1].to_string();
        let (set_clause, filter) = clauses(statement_after(text, keyword.end()));
        let assigned = assignments(set_clause);
        if assigned.is_empty() {
            continue;
        }
        let function = enclosing_function(&text[..keyword.start()]);
        let line = 1 + text[..keyword.start()].matches('\n').count();
        for (column, to) in assigned {
            for from in guards(filter, &table, &column) {
                found.push((
                    table.clone(),
                    column.clone(),
                    Transition {
                        from,
                        to: to.clone(),
                        function: function.clone(),
                        path: path.to_string(),
                        line,
                    },
                ));
            }
        }
    }
    found
}

static ENUM_HEAD: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?m)^[ \t]*(?:pub(?:\([^)]*\))?[ \t]+)?enum[ \t]+(\w+State)[ \t]*\{")
        .expect("the enum pattern")
});

/// The head of a `*_STATES` string array written one element per line, the only shape whose
/// elements can carry docs.
static CONST_HEAD: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?m)^[ \t]*(?:pub(?:\([^)]*\))?[ \t]+)?const[ \t]+(\w+_STATES)[ \t]*:[ \t]*\[[ \t]*&(?:'static[ \t]+)?str[ \t]*;[^\]\n]*\][ \t]*=[ \t]*\[[ \t]*\r?$",
    )
    .expect("the state-list pattern")
});

static ELEMENT: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#""(\w+)""#).expect("the list-element pattern"));

static DOC_EDGE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)\b(?:arrives from|leaves for)\b").expect("the doc-edge pattern")
});

static BACKTICKED: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"`(\w+)`").expect("the backticked-name pattern"));

static VARIANT: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^([A-Z]\w*)").expect("the variant pattern"));

/// One declared state (an enum variant or a list element) as written: its name, its line and its
/// doc comment on one line.
struct Declared {
    name: String,
    line: usize,
    doc: String,
}

/// The variants of the enum whose head sits on line `head_line` (0-based): whatever starts a line
/// at brace depth one. Fields of a struct-like variant sit deeper and are not read.
fn enum_variants(text: &str, head_line: usize) -> Vec<Declared> {
    let mut variants = Vec::new();
    let mut depth = 1usize;
    let mut doc: Vec<String> = Vec::new();
    for (offset, line) in text.lines().enumerate().skip(head_line + 1) {
        let trimmed = line.trim();
        if let Some(doc_line) = trimmed.strip_prefix("///") {
            if !doc_line.starts_with('/') {
                doc.push(doc_line.trim().to_string());
            }
            continue;
        }
        if trimmed.is_empty() {
            doc.clear();
            continue;
        }
        if trimmed.starts_with("//") || trimmed.starts_with("#[") {
            continue;
        }
        if depth == 1
            && let Some(caps) = VARIANT.captures(trimmed)
        {
            variants.push(Declared {
                name: caps[1].to_string(),
                line: offset + 1,
                doc: doc.join(" "),
            });
        }
        doc.clear();
        for character in trimmed.chars() {
            match character {
                '{' => depth += 1,
                '}' => {
                    depth = depth.saturating_sub(1);
                    if depth == 0 {
                        return variants;
                    }
                }
                _ => {}
            }
        }
    }
    variants
}

/// The edges the docs of `declared` states spell, each anchored at the state whose doc says it.
/// Only a backticked name that is itself declared counts.
fn doc_edges(path: &str, declared: &[Declared]) -> Vec<Transition> {
    let mut transitions: Vec<Transition> = Vec::new();
    for state in declared {
        let keywords: Vec<_> = DOC_EDGE.find_iter(&state.doc).collect();
        for (index, keyword) in keywords.iter().enumerate() {
            let rest = &state.doc[keyword.end()..];
            let next = keywords
                .get(index + 1)
                .map_or(rest.len(), |next| next.start() - keyword.end());
            let stop = [rest.find(';'), rest.find(". ")]
                .into_iter()
                .flatten()
                .min()
                .unwrap_or(rest.len())
                .min(next);
            let arrives = keyword.as_str().to_ascii_lowercase().starts_with("arrives");
            for named in BACKTICKED.captures_iter(&rest[..stop]) {
                let other = &named[1];
                if other == state.name || !declared.iter().any(|d| d.name == other) {
                    continue;
                }
                let (from, to) = if arrives {
                    (other.to_string(), state.name.clone())
                } else {
                    (state.name.clone(), other.to_string())
                };
                if transitions.iter().any(|t| t.from == from && t.to == to) {
                    continue;
                }
                transitions.push(Transition {
                    from,
                    to,
                    function: None,
                    path: path.to_string(),
                    line: state.line,
                });
            }
        }
    }
    transitions
}

/// The elements of the list whose head sits on line `head_line` (0-based), up to its `]`.
fn list_elements(text: &str, head_line: usize) -> Vec<Declared> {
    let mut elements = Vec::new();
    let mut doc: Vec<&str> = Vec::new();
    for (offset, line) in text.lines().enumerate().skip(head_line + 1) {
        let trimmed = line.trim();
        if let Some(doc_line) = trimmed.strip_prefix("///") {
            if !doc_line.starts_with('/') {
                doc.push(doc_line.trim());
            }
            continue;
        }
        if trimmed.starts_with("//") || trimmed.starts_with("#[") {
            continue;
        }
        let code = trimmed.split("//").next().unwrap_or_default();
        for caps in ELEMENT.captures_iter(code) {
            elements.push(Declared {
                name: caps[1].to_string(),
                line: offset + 1,
                doc: doc.join(" "),
            });
            doc.clear();
        }
        doc.clear();
        if code.contains(']') {
            break;
        }
    }
    elements
}

/// The Rust `*_STATES` string arrays whose elements' docs declare edges, read by the same rules as
/// [`enum_machines`]: (constant name, every element in order, edges).
fn const_machines(path: &str, source: &str) -> Vec<(String, Vec<String>, Vec<Transition>)> {
    if !path.ends_with(".rs") {
        return Vec::new();
    }
    let text = production_part(path, source);
    let mut found = Vec::new();
    for caps in CONST_HEAD.captures_iter(text) {
        let head = caps.get(0).expect("the whole match");
        let head_line = text[..head.start()].matches('\n').count();
        let elements = list_elements(text, head_line);
        let transitions = doc_edges(path, &elements);
        if !transitions.is_empty() {
            let names = elements.into_iter().map(|e| e.name).collect();
            found.push((caps[1].to_string(), names, transitions));
        }
    }
    found
}

/// The Rust enums named `*State` whose variants' docs declare edges: "Arrives from `A`" is the
/// edge A -> this variant, "Leaves for `B`, `C`" the edges this variant -> B and C. Each is
/// (enum name, every variant in declaration order, edges); an edge is anchored at the variant
/// whose doc says it and carries no function. A name in backticks that is not a variant of the
/// same enum is not a state, and an enum that declares no edge is not a machine. A clause runs to
/// the next `;` or sentence end, so a prose detour can over-read targets.
pub fn enum_machines(path: &str, source: &str) -> Vec<(String, Vec<String>, Vec<Transition>)> {
    if !path.ends_with(".rs") {
        return Vec::new();
    }
    let text = production_part(path, source);
    let mut found = Vec::new();
    for caps in ENUM_HEAD.captures_iter(text) {
        let head = caps.get(0).expect("the whole match");
        let head_line = text[..head.start()].matches('\n').count();
        let variants = enum_variants(text, head_line);
        let names: Vec<String> = variants.iter().map(|v| v.name.clone()).collect();

        let transitions = doc_edges(path, &variants);
        if !transitions.is_empty() {
            found.push((caps[1].to_string(), names, transitions));
        }
    }
    found
}

fn is_test_path(path: &str) -> bool {
    let name = path.rsplit('/').next().unwrap_or(path);
    path.starts_with("tests/")
        || path.contains("/tests/")
        || name.ends_with(".test.ts")
        || name.ends_with(".test.tsx")
        || name.ends_with("_tests.rs")
        || name.ends_with("_test.go")
        || name.ends_with("_test.py")
        || name.starts_with("test_")
}

/// The machines a project's files draw, grouped per (table, column) in sorted order.
pub fn machines(root: &Path) -> std::io::Result<States> {
    let mut files = Vec::new();
    super::collect(root, root, &mut files)?;
    files.sort();
    let mut grouped: BTreeMap<(String, String), Vec<Transition>> = BTreeMap::new();
    let mut declared_states: BTreeMap<(String, String), BTreeSet<String>> = BTreeMap::new();
    let mut files_read = 0;
    for path in files {
        if !super::scanned(&path) || is_test_path(&path) {
            continue;
        }
        let source = std::fs::read_to_string(root.join(&path)).unwrap_or_default();
        files_read += 1;
        for (table, column, transition) in transitions(&path, &source) {
            grouped.entry((table, column)).or_default().push(transition);
        }
        for (column, documented) in [
            ("enum", enum_machines(&path, &source)),
            ("const", const_machines(&path, &source)),
        ] {
            for (name, names, edges) in documented {
                let key = (name, column.to_string());
                declared_states
                    .entry(key.clone())
                    .or_default()
                    .extend(names);
                grouped.entry(key).or_default().extend(edges);
            }
        }
        // A branch's states are a declared list, not SQL literals: most of its writes bind them.
        if path.ends_with("tree_job/model.rs") {
            let declared = branch_states(&source);
            if !declared.is_empty() {
                let key = ("tree_branches".to_string(), "state".to_string());
                declared_states
                    .entry(key.clone())
                    .or_default()
                    .extend(declared);
                grouped.entry(key).or_default();
            }
        }
    }
    // The skeletons are this repository's: a mapped project that carries none is never outdated.
    let has_skeleton = root.join(SKELETON).is_file();
    let machines: Vec<Machine> = grouped
        .into_iter()
        .map(|((table, column), mut transitions)| {
            transitions.sort_by(|a, b| {
                (&a.path, a.line, &a.from, &a.to).cmp(&(&b.path, b.line, &b.from, &b.to))
            });
            transitions.dedup();
            let mut states: BTreeSet<String> = transitions
                .iter()
                .flat_map(|t| [t.from.clone(), t.to.clone()])
                .filter(|state| state != ANY && state != COMPUTED)
                .collect();
            if let Some(declared) = declared_states.remove(&(table.clone(), column.clone())) {
                states.extend(declared);
            }
            // Only the núcleo's own writes: another project's `proposals` is not the diagram's.
            let stale = transitions
                .iter()
                .filter(|t| t.path.starts_with("core/src/"))
                .flat_map(|t| [&t.from, &t.to])
                .any(|state| !drawn(&table, &column, state));
            let mut machine = Machine {
                table,
                column,
                states: states.into_iter().collect(),
                transitions,
                stale,
            };
            machine.stale |= has_skeleton && !undrawn(&machine).is_empty();
            machine
        })
        .collect();
    let outdated = if has_skeleton {
        machines
            .iter()
            .filter(|m| {
                !undrawn(m).is_empty()
                    || (m.column == "status"
                        && !crate::transition::skeleton::unknown(&m.table, &m.states).is_empty())
            })
            .map(|m| m.table.clone())
            .collect()
    } else {
        Vec::new()
    };
    Ok(States {
        machines,
        files_read,
        outdated,
    })
}

const SKELETON: &str = "core/src/transition/skeleton.rs";

/// The states and moves of `machine` that its declared skeleton (`transition/skeleton.rs`) does not
/// draw. A machine with no skeleton there has none; a move is checked only where the núcleo's own
/// code makes it, and never when one end is a sentinel.
fn undrawn(machine: &Machine) -> Vec<String> {
    let Some(skeleton) = crate::transition::skeleton::of_machine(&machine.table, &machine.column)
    else {
        return Vec::new();
    };
    let mut missing: Vec<String> = machine
        .states
        .iter()
        .filter(|state| !skeleton.draws_state(state))
        .cloned()
        .collect();
    missing.extend(
        machine
            .transitions
            .iter()
            .filter(|t| t.path.starts_with("core/src/"))
            .filter(|t| ![&t.from, &t.to].iter().any(|s| *s == ANY || *s == COMPUTED))
            .filter(|t| !skeleton.draws_transition(&t.from, &t.to))
            .map(|t| format!("{} -> {}", t.from, t.to)),
    );
    missing
}

/// The string literals of `BRANCH_STATES`.
fn branch_states(source: &str) -> Vec<String> {
    let Some((_, after)) = source.split_once("const BRANCH_STATES") else {
        return Vec::new();
    };
    let Some((_, list)) = after.split_once("= [") else {
        return Vec::new();
    };
    let list = list.split_once(']').map_or(list, |(list, _)| list);
    list.split('"')
        .skip(1)
        .step_by(2)
        .map(str::to_string)
        .collect()
}

#[cfg(test)]
#[path = "../transition/ratchet_tests.rs"]
mod transition_ratchet;

#[cfg(test)]
#[path = "ratchet_tests.rs"]
mod ratchet_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::path::{Path, PathBuf};

    fn scratch(name: &str) -> PathBuf {
        let root =
            std::env::temp_dir().join(format!("nucleos-states-{}-{name}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).expect("scratch");
        root
    }

    fn write(root: &Path, rel: &str, body: &str) {
        let full = root.join(rel);
        fs::create_dir_all(full.parent().expect("parent")).expect("dirs");
        fs::write(full, body).expect("write");
    }

    /// (from, to) pairs of what a source gives, for one table and column.
    fn pairs(path: &str, source: &str) -> Vec<(String, String)> {
        let mut out: Vec<(String, String)> = transitions(path, source)
            .into_iter()
            .map(|(_, _, t)| (t.from, t.to))
            .collect();
        out.sort();
        out
    }

    fn pair(from: &str, to: &str) -> (String, String) {
        (from.to_string(), to.to_string())
    }

    /// AC1
    #[test]
    fn a_compare_and_set_gives_its_from_to_function_and_line() {
        let source = "fn first() {}\n\nfn claim() {\n    q(\"UPDATE jobs\\n SET status = 'b', at = ?1\\n WHERE id = ?2 AND status = 'a'\");\n}\n";

        let found = transitions("core/src/jobs.rs", source);

        assert_eq!(found.len(), 1, "{found:?}");
        let (table, column, transition) = &found[0];
        assert_eq!(table, "jobs");
        assert_eq!(column, "status");
        assert_eq!(transition.from, "a");
        assert_eq!(transition.to, "b");
        assert_eq!(transition.function.as_deref(), Some("claim"));
        assert_eq!(transition.path, "core/src/jobs.rs");
        assert_eq!(transition.line, 4);
    }

    /// AC2
    #[test]
    fn an_in_list_guard_gives_one_transition_per_state_and_no_guard_is_any() {
        let listed =
            "fn drop_it() { q(\"UPDATE t SET status = 'x' WHERE status IN ('a', 'c')\"); }\n";
        let unguarded = "fn wipe() { q(\"UPDATE t SET status = 'x' WHERE id = 1\"); }\n";

        assert_eq!(pairs("a.rs", listed), vec![pair("a", "x"), pair("c", "x")]);
        assert_eq!(pairs("a.rs", unguarded), vec![pair(ANY, "x")]);
    }

    /// AC3
    #[test]
    fn a_bound_target_is_computed_and_an_update_without_the_status_is_nothing() {
        let bound = "fn finish() { q(\"UPDATE t SET status = ?1 WHERE id = ?2 AND status = 'running'\"); }\n";
        let other = "fn touch() { q(\"UPDATE t SET attempts = attempts + 1 WHERE status = 'running'\"); }\n";

        assert_eq!(pairs("a.rs", bound), vec![pair("running", COMPUTED)]);
        assert!(transitions("a.rs", other).is_empty());
    }

    /// AC4
    #[test]
    fn a_guard_inside_exists_or_negated_or_of_another_table_is_not_a_from() {
        let exists = "fn f() { q(\"UPDATE t SET status = 'x' WHERE id = 1 AND NOT EXISTS (SELECT 1 FROM t WHERE status = 'running')\"); }\n";
        let negated_in =
            "fn f() { q(\"UPDATE t SET status = 'x' WHERE status NOT IN ('a', 'b')\"); }\n";
        let not_equal = "fn f() { q(\"UPDATE t SET status = 'x' WHERE status != 'a'\"); }\n";
        let diamond = "fn f() { q(\"UPDATE t SET status = 'x' WHERE status <> 'a'\"); }\n";
        let other_table =
            "fn f() { q(\"UPDATE t SET status = 'x' WHERE runs.status = 'running'\"); }\n";

        for source in [exists, negated_in, not_equal, diamond, other_table] {
            assert_eq!(pairs("a.rs", source), vec![pair(ANY, "x")], "{source}");
        }
    }

    /// AC5
    #[test]
    fn test_modules_test_files_and_comment_lines_are_not_read() {
        let tail = "fn real() { q(\"UPDATE t SET status = 'b' WHERE status = 'a'\"); }\n\n#[cfg(test)]\nmod tests {\n    fn fixture() { q(\"UPDATE t SET status = 'z' WHERE status = 'y'\"); }\n}\n";
        assert_eq!(pairs("a.rs", tail), vec![pair("a", "b")]);

        let comments = "// UPDATE t SET status = 'b' WHERE status = 'a'\n/* UPDATE t SET status = 'b' WHERE status = 'a'\n * UPDATE t SET status = 'b' WHERE status = 'a'\n# UPDATE t SET status = 'b' WHERE status = 'a'\n-- UPDATE t SET status = 'b' WHERE status = 'a'\n";
        assert!(transitions("a.rs", comments).is_empty());

        let root = scratch("test-files");
        let statement = "fn f() { q(\"UPDATE t SET status = 'b' WHERE status = 'a'\"); }\n";
        write(&root, "src/real.rs", statement);
        write(&root, "tests/it.rs", statement);
        write(&root, "src/a.test.ts", statement);
        write(&root, "src/a.test.tsx", statement);
        write(&root, "pkg/a_test.go", statement);
        write(&root, "pkg/a_test.py", statement);
        write(&root, "pkg/test_b.py", statement);

        let found = machines(&root).expect("walk");

        let paths: Vec<&str> = found
            .machines
            .iter()
            .flat_map(|m| m.transitions.iter().map(|t| t.path.as_str()))
            .collect();
        assert_eq!(paths, vec!["src/real.rs"], "{found:?}");
        let _ = fs::remove_dir_all(&root);
    }

    /// AC6
    #[test]
    fn a_go_raw_string_and_a_sql_file_are_read_the_same_way() {
        let go = "package q\n\nfunc (r *Repo) Close(id int) {\n\tr.db.Exec(`UPDATE orders\n\t\tSET status = 'closed'\n\t\tWHERE id = ? AND status = 'open'`, id)\n}\n";
        let sql = "UPDATE orders SET status = 'open' WHERE status = 'draft';\n";

        let found = transitions("repo/orders.go", go);
        assert_eq!(found.len(), 1, "{found:?}");
        assert_eq!(found[0].2.function.as_deref(), Some("Close"));
        assert_eq!(found[0].2.line, 4);
        assert_eq!(
            (found[0].2.from.as_str(), found[0].2.to.as_str()),
            ("open", "closed")
        );

        assert_eq!(pairs("db/migrate.sql", sql), vec![pair("draft", "open")]);
    }

    /// (from, to) pairs of the one enum machine a source gives.
    fn enum_pairs(source: &str) -> Vec<(String, String)> {
        let found = enum_machines("core/src/job.rs", source);
        assert_eq!(found.len(), 1, "{found:?}");
        let mut out: Vec<(String, String)> = found[0]
            .2
            .iter()
            .map(|t| (t.from.clone(), t.to.clone()))
            .collect();
        out.sort();
        out
    }

    /// An enum named `*State` draws its edges from what its variants' docs say: "Arrives from"
    /// and "Leaves for", read as the edges they name, anchored at the variant that says it.
    #[test]
    fn an_enum_state_draws_the_edges_its_docs_declare() {
        let source = "pub enum ItemState {\n    /// Waiting.\n    Pending,\n    /// Arrives from `Pending`; leaves for `Passed` (green) or `Failed` (red).\n    Running,\n    Passed,\n    /// Terminal.\n    Failed,\n}\n";

        let found = enum_machines("core/src/job.rs", source);

        assert_eq!(found.len(), 1, "{found:?}");
        let (name, variants, transitions) = &found[0];
        assert_eq!(name, "ItemState");
        assert_eq!(variants, &["Pending", "Running", "Passed", "Failed"]);
        assert_eq!(
            enum_pairs(source),
            vec![
                pair("Pending", "Running"),
                pair("Running", "Failed"),
                pair("Running", "Passed"),
            ]
        );
        let arrives = transitions
            .iter()
            .find(|t| t.from == "Pending")
            .expect("the arrival");
        assert_eq!(arrives.function, None);
        assert_eq!(arrives.path, "core/src/job.rs");
        assert_eq!(arrives.line, 5, "the line of `Running`");
    }

    /// Two variants naming one edge from both ends give it once, and a name that is not a variant
    /// of the enum (a function, another type) is not a state.
    #[test]
    fn an_enum_edge_named_from_both_ends_is_one_and_a_non_variant_is_no_state() {
        let source = "enum JobState {\n    /// Leaves for `Done`, and `next_step` picks it up. Also see `Other::Thing`.\n    Open,\n    /// Arrives from `Open`.\n    Done,\n}\n";

        assert_eq!(enum_pairs(source), vec![pair("Open", "Done")]);
    }

    /// An enum with no declared edge, one not named `*State`, and a test-module tail are nothing;
    /// struct-like variants keep their name and not their fields.
    #[test]
    fn an_enum_without_edges_or_without_the_name_or_in_a_test_tail_is_not_a_machine() {
        let quiet = "enum PanelState {\n    Open,\n    Closed,\n}\n";
        let unnamed = "enum Mode {\n    /// Leaves for `B`.\n    A,\n    B,\n}\n";
        let tail = "fn real() {}\n\n#[cfg(test)]\nmod tests {\n    enum FixtureState {\n        /// Leaves for `B`.\n        A,\n        B,\n    }\n}\n";
        let shaped = "enum RunState {\n    /// Leaves for `Stopped`.\n    Live { pid: u32 },\n    Stopped(i32),\n}\n";

        assert!(enum_machines("a.rs", quiet).is_empty());
        assert!(enum_machines("a.rs", unnamed).is_empty());
        assert!(enum_machines("a.rs", tail).is_empty());
        assert!(enum_machines("a.ts", shaped).is_empty(), "Rust only");

        let found = enum_machines("a.rs", shaped);
        assert_eq!(found[0].1, ["Live", "Stopped"]);
    }

    /// The walk lists an enum machine beside the SQL ones: table = the enum, column = `enum`, and
    /// every variant is a state, edges or not.
    #[test]
    fn the_walk_lists_an_enum_machine_with_every_variant_as_a_state() {
        let root = scratch("enum");
        write(
            &root,
            "core/src/job.rs",
            "pub enum JobState {\n    /// Leaves for `Done`.\n    Open,\n    Done,\n    Lonely,\n}\n",
        );

        let found = machines(&root).expect("the scratch folder should be readable");

        let machine = found
            .machines
            .iter()
            .find(|m| m.table == "JobState" && m.column == "enum")
            .unwrap_or_else(|| panic!("{:#?}", found.machines));
        assert_eq!(machine.states, ["Done", "Lonely", "Open"]);
        assert_eq!(machine.transitions.len(), 1);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn a_state_the_skeleton_does_not_know_marks_the_table_outdated() {
        let root = scratch("outdated");
        write(
            &root,
            "a.rs",
            "fn one() { q(\"UPDATE runs SET status = 'levitating' WHERE status = 'running'\"); }\n",
        );
        assert!(
            machines(&root).expect("walk").outdated.is_empty(),
            "a project without the skeleton is never outdated"
        );
        write(&root, SKELETON, "");

        assert_eq!(machines(&root).expect("walk").outdated, ["runs"]);
        let _ = fs::remove_dir_all(&root);
    }

    /// Diagramas vivos spec §0.2: the code gaining a state the skeleton does not know fails here.
    #[test]
    fn this_repository_has_no_state_its_skeleton_does_not_know() {
        let found = machines(&repository()).expect("the repository should be readable");

        for machine in found.machines.iter().filter(|m| m.column == "status") {
            assert_eq!(
                crate::transition::skeleton::unknown(&machine.table, &machine.states),
                Vec::<&str>::new(),
                "add these states of {} to transition/skeleton.rs",
                machine.table
            );
        }
        for machine in &found.machines {
            assert_eq!(
                undrawn(machine),
                Vec::<String>::new(),
                "add these of {} to transition/skeleton.rs",
                machine.table
            );
        }
        assert!(found.outdated.is_empty());
        // The check above is not vacuous: each declared skeleton has a machine in the code.
        for skeleton in crate::transition::skeleton::SKELETONS {
            assert!(
                skeleton.machines.iter().all(|(table, column)| found
                    .machines
                    .iter()
                    .any(|m| m.table == *table && m.column == *column)),
                "no machine for the skeleton of {}",
                skeleton.entity
            );
        }
    }

    #[test]
    fn a_state_or_move_a_declared_skeleton_does_not_draw_marks_the_diagram_stale() {
        for source in [
            // A new state.
            "pub enum PostgateState {\n    /// Leaves for `Levitating`.\n    Idle,\n    Levitating,\n}\n",
            // Known states, a new move.
            "pub enum PostgateState {\n    /// Leaves for `Idle`.\n    Green,\n    Idle,\n}\n",
        ] {
            let root = scratch("declared-stale");
            write(&root, "core/src/gate.rs", source);
            write(&root, SKELETON, "");

            let found = machines(&root).expect("walk");

            assert_eq!(found.outdated, ["PostgateState"], "{source}");
            assert!(found.machines[0].stale);
            let _ = fs::remove_dir_all(&root);
        }
    }

    /// The tree branch skeleton is exactly what the engine allows, in either layer.
    #[test]
    fn the_tree_branch_skeleton_matches_the_engine() {
        use crate::tree_job::engine::can_transition;
        use crate::tree_job::model::BRANCH_STATES;
        let skeleton = crate::transition::skeleton::of_machine("BRANCH_STATES", "const")
            .expect("the tree branch skeleton");
        let states: Vec<&str> = BRANCH_STATES.iter().copied().chain(["done"]).collect();
        for state in &states {
            assert!(skeleton.draws_state(state), "missing {state}");
        }
        let allowed: BTreeSet<(&str, &str)> = states
            .iter()
            .flat_map(|&from| states.iter().map(move |&to| (from, to)))
            .filter(|(from, to)| {
                can_transition("code", from, to) || can_transition("docs", from, to)
            })
            .collect();
        let drawn: BTreeSet<(&str, &str)> = skeleton.transitions.iter().copied().collect();
        assert_eq!(drawn, allowed);
    }

    #[test]
    fn the_branch_states_are_read_from_their_declared_list() {
        let root = scratch("branches");
        write(
            &root,
            "tree_job/model.rs",
            "pub const BRANCH_STATES: [&str; 2] = [\n    \"queued\",\n    \"open\",\n];\n",
        );

        let found = machines(&root).expect("walk");

        assert_eq!(found.machines[0].table, "tree_branches");
        assert_eq!(found.machines[0].states, ["open", "queued"]);
        let _ = fs::remove_dir_all(&root);
    }

    /// A `*_STATES` list draws the edges its elements' docs say, and every element is a state; one
    /// with no edge, or in a test-module tail, is not a machine.
    #[test]
    fn a_documented_state_list_is_a_machine_and_a_quiet_or_test_tail_one_is_not() {
        let source = "pub const JOB_STATES: [&str; 4] = [\n    /// Leaves for `done`, `gone`.\n    \"open\",\n    /// Arrives from `open`. Also see `lonely`.\n    \"done\",\n    \"lost\",\n    \"lonely\",\n];\n";
        let quiet = "const PANEL_STATES: [&str; 2] = [\n    \"open\",\n    \"closed\",\n];\nconst LINE_STATES: [&str; 1] = [\"a\"];\n";
        let tail = format!("fn real() {{}}\n\n#[cfg(test)]\nmod tests {{\n{source}}}\n");

        let found = const_machines("a.rs", source);

        assert_eq!(found.len(), 1, "{found:?}");
        let (name, states, edges) = &found[0];
        assert_eq!(name, "JOB_STATES");
        assert_eq!(states, &["open", "done", "lost", "lonely"]);
        let edges: Vec<(&str, &str, usize)> = edges
            .iter()
            .map(|t| (t.from.as_str(), t.to.as_str(), t.line))
            .collect();
        assert_eq!(edges, [("open", "done", 3)]);
        assert!(const_machines("a.rs", quiet).is_empty());
        assert!(const_machines("a.rs", &tail).is_empty());
        assert!(const_machines("a.ts", source).is_empty(), "Rust only");
    }

    /// The tree branch lifecycle, read from this repository's docs: its declared edges are exactly
    /// the moves the engine allows a code-layer branch.
    #[test]
    fn this_repository_s_branch_state_list_is_a_machine_matching_the_engine() {
        use crate::tree_job::engine::can_transition;
        use crate::tree_job::model::BRANCH_STATES;
        let root = repository();

        let found = machines(&root).expect("the repository should be readable");

        let branch = found
            .machines
            .iter()
            .find(|m| m.table == "BRANCH_STATES" && m.column == "const")
            .expect("the BRANCH_STATES machine");
        for state in BRANCH_STATES {
            assert!(branch.states.iter().any(|s| s == state), "missing {state}");
        }
        let declared: BTreeSet<(&str, &str)> = branch
            .transitions
            .iter()
            .map(|t| (t.from.as_str(), t.to.as_str()))
            .collect();
        for edge in [
            ("open", "building"),
            ("building", "gating"),
            ("gating", "green"),
            ("green", "merged"),
        ] {
            assert!(declared.contains(&edge), "missing {edge:?}: {declared:?}");
        }
        let allowed: BTreeSet<(&str, &str)> = BRANCH_STATES
            .iter()
            .flat_map(|&from| BRANCH_STATES.iter().map(move |&to| (from, to)))
            .filter(|(from, to)| can_transition("code", from, to))
            .collect();
        assert_eq!(declared, allowed);
    }

    /// AC7
    #[test]
    fn the_walk_groups_transitions_by_table_and_column() {
        let root = scratch("group");
        write(
            &root,
            "a.rs",
            "fn one() { q(\"UPDATE zebra SET status = 'b' WHERE status = 'a'\"); }\nfn two() { q(\"UPDATE apple SET phase_state = 'y' WHERE phase_state = 'x'\"); }\nfn three() { q(\"UPDATE apple SET status = 'm' WHERE status = 'l'\"); }\n",
        );
        write(
            &root,
            "b.go",
            "package b\n\nfunc Four() {\n\tq(`UPDATE zebra SET status = 'c' WHERE status = 'b'`)\n}\n",
        );
        write(
            &root,
            "notes.bin",
            "UPDATE zebra SET status = 'q' WHERE status = 'p'",
        );

        let found = machines(&root).expect("walk");

        let keys: Vec<(&str, &str)> = found
            .machines
            .iter()
            .map(|m| (m.table.as_str(), m.column.as_str()))
            .collect();
        assert_eq!(
            keys,
            vec![
                ("apple", "phase_state"),
                ("apple", "status"),
                ("zebra", "status")
            ]
        );
        let zebra = &found.machines[2];
        assert_eq!(zebra.states, vec!["a", "b", "c"]);
        assert_eq!(zebra.transitions.len(), 2);
        assert_eq!(zebra.transitions[0].path, "a.rs");
        assert_eq!(zebra.transitions[1].path, "b.go");
        assert_eq!(
            found.files_read, 2,
            "only scanned files are read: {found:?}"
        );
        let _ = fs::remove_dir_all(&root);
    }

    /// The checkout this test is *running in*, checked against the one it was *compiled in* (the
    /// same assertion as `map::seam`'s `repository()`).
    fn repository() -> PathBuf {
        let built_in = Path::new(env!("CARGO_MANIFEST_DIR"));
        let running_in = std::env::current_dir().expect("the working directory should be readable");
        assert_eq!(
            built_in,
            running_in.as_path(),
            "this binary was compiled in {} and is running in {} - a shared target directory has handed this checkout a binary built somewhere else. Touch this file to force a rebuild.",
            built_in.display(),
            running_in.display(),
        );
        running_in
            // The package, `core/crates/nucleos-app`, sits three levels below the root.
            .ancestors()
            .nth(3)
            .expect("the package sits inside the repository")
            .to_path_buf()
    }

    /// AC8, against the repository this module ships in. A text rule meets real SQL here, and a
    /// shape it misses shows up as a missing transition.
    #[test]
    fn this_repository_s_vcs_request_machine_is_found_with_its_anchors() {
        let root = repository();

        let found = machines(&root).expect("the repository should be readable");

        assert!(found.files_read > 100, "files_read = {}", found.files_read);
        let vcs = found
            .machines
            .iter()
            .find(|m| m.table == "vcs_requests" && m.column == "status")
            .expect("the vcs_requests/status machine");
        let expected = [
            (
                "queued",
                "running",
                "claim_next",
                "core/src/execution/vcs/queue.rs",
            ),
            (
                "running",
                "interrupted",
                "reconcile_interrupted",
                "core/src/execution/vcs/reconcile.rs",
            ),
            (
                "awaiting_owner",
                "queued",
                "approve_for_owner",
                "core/src/execution/vcs/tickets.rs",
            ),
            (
                "awaiting_owner",
                "rejected",
                "refuse_for_owner",
                "core/src/execution/vcs/tickets.rs",
            ),
            (
                "queued",
                "cancelled",
                "cancel_for_run",
                "core/src/execution/vcs/reconcile.rs",
            ),
            (
                "awaiting_approval",
                "cancelled",
                "cancel_for_run",
                "core/src/execution/vcs/reconcile.rs",
            ),
            (
                "running",
                "queued",
                "requeue_after_moved_target",
                "core/src/execution/vcs/drain.rs",
            ),
            (
                "running",
                COMPUTED,
                "finish",
                "core/src/execution/vcs/queue.rs",
            ),
        ];
        for (from, to, function, path) in expected {
            let hit = vcs.transitions.iter().find(|t| {
                t.from == from
                    && t.to == to
                    && t.function.as_deref() == Some(function)
                    && t.path.ends_with(path)
            });
            let hit = hit.unwrap_or_else(|| {
                panic!(
                    "missing {from} -> {to} in {function} ({path}): {:#?}",
                    vcs.transitions
                )
            });
            let text = fs::read_to_string(root.join(&hit.path)).expect("the anchor's file");
            let line = text
                .lines()
                .nth(hit.line - 1)
                .unwrap_or_else(|| panic!("line {} is past the end of {}", hit.line, hit.path));
            assert!(
                line.contains("UPDATE"),
                "{} line {} does not hold the statement: {line}",
                hit.path,
                hit.line
            );
        }
        // Every literal status UPDATE of vcs.rs sits below its test module.
        assert!(
            vcs.transitions
                .iter()
                .all(|t| t.path != "core/src/execution/vcs.rs"),
            "a transition came from a test module: {:#?}",
            vcs.transitions
        );
        let runs = found
            .machines
            .iter()
            .find(|m| m.table == "runs" && m.column == "status")
            .expect("the runs/status machine");
        assert!(
            runs.transitions
                .iter()
                .any(|t| t.from == "running" && t.to == "failed"),
            "{:#?}",
            runs.transitions
        );
    }

    /// The job queue's own state enum, read from this repository's docs: an item reaches
    /// `Merging` from `Implemented`, and every variant is listed as a state.
    #[test]
    fn this_repository_s_item_state_enum_is_a_machine_with_its_declared_edges() {
        let root = repository();

        let found = machines(&root).expect("the repository should be readable");

        let item = found
            .machines
            .iter()
            .find(|m| m.table == "ItemState" && m.column == "enum")
            .expect("the ItemState enum machine");
        assert!(item.states.len() >= 15, "{:?}", item.states);
        for (from, to) in [
            ("Implemented", "Merging"),
            ("Merging", "Conflicted"),
            ("Reverted", "GateRetriable"),
        ] {
            let hit = item
                .transitions
                .iter()
                .find(|t| t.from == from && t.to == to)
                .unwrap_or_else(|| panic!("missing {from} -> {to}: {:#?}", item.transitions));
            let text = fs::read_to_string(root.join(&hit.path)).expect("the anchor's file");
            let line = text.lines().nth(hit.line - 1).expect("the anchor's line");
            assert!(
                line.trim_start().starts_with(hit.to.as_str())
                    || line.trim_start().starts_with(hit.from.as_str()),
                "{} line {} is not a variant: {line}",
                hit.path,
                hit.line
            );
        }
    }
}
