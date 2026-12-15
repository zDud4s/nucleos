//! A node's report: parse it, list what makes it unacceptable, and render it as a handoff.

use std::collections::{HashMap, HashSet};

/// Each outcome a node can report, with the status that outcome requires.
pub const OUTCOME_STATUS: [(&str, &str); 6] = [
    ("done", "done"),
    ("split", "done"),
    ("contract_request", "blocked"),
    ("blocked", "blocked"),
    ("failed", "failed"),
    ("handoff", "handoff"),
];

/// The longest accepted summary, in characters.
pub const SUMMARY_MAX: usize = 1500;

const ROLES: [&str; 3] = ["leaf", "orchestrator", "review"];
const HEADER_NAMES: [&str; 6] = [
    "Node ID",
    "Root ID",
    "Status",
    "Role",
    "Outcome",
    "Contract used",
];

/// One `file:line[-line]` citation of an evidence line. Lines count from 1 and `end >= start`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EvidenceRange {
    pub path: String,
    pub start: u32,
    pub end: u32,
}

/// Where the report says one acceptance criterion of its spec is proven.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CriterionEvidence {
    /// The criterion's ordinal in the spec.
    pub ordinal: i64,
    pub ranges: Vec<EvidenceRange>,
    pub tests: Vec<String>,
    pub commit: Option<String>,
}

/// A filled node handoff. A field the report leaves out or fills with `none` is empty.
#[derive(Debug, Clone, PartialEq)]
pub struct Report {
    pub node_id: String,
    pub root_id: String,
    pub status: String,
    pub role: String,
    pub outcome: String,
    pub contract_used: Vec<String>,
    pub contract_used_raw: String,
    pub summary: String,
    pub done: Vec<String>,
    pub decisions: Vec<String>,
    pub files: Vec<String>,
    pub commands: Vec<String>,
    /// The citations under `## Evidence`, one per line that reads as evidence.
    pub evidence: Vec<CriterionEvidence>,
    /// Whether the report has an `## Evidence` section at all; one that says `none` counts.
    pub evidence_declared: bool,
    /// The paths a leaf asks the daemon to delete (it may not delete them itself).
    pub pending_deletions: Vec<String>,
    /// The new `tests.groups` groups a leaf asks the daemon to add to `nucleos.tests.yaml` (it may
    /// not edit that governed file): one fenced yaml block each, the group as it sits under
    /// `tests.groups`.
    pub shared_rows: Vec<String>,
    pub open_items: String,
    pub contract_request: String,
    pub blocked_reason: String,
    pub line_count: usize,
}

/// Parses a filled handoff. HTML comments count as absent, so an unfilled template yields empty
/// fields. Headers are only read before the first `## ` section.
pub fn parse_report(text: &str) -> Report {
    let cleaned = strip_comments(text);
    let lines: Vec<&str> = cleaned.lines().map(str::trim_end).collect();

    let mut headers: HashMap<&str, &str> = HashMap::new();
    let mut sections: HashMap<String, Vec<&str>> = HashMap::new();
    let mut current: Option<String> = None;
    for &line in &lines {
        if let Some(name) = line.strip_prefix("## ") {
            let name = name.trim().to_lowercase();
            sections.insert(name.clone(), Vec::new());
            current = Some(name);
        } else if let Some(name) = &current {
            if let Some(section) = sections.get_mut(name) {
                section.push(line);
            }
        } else if let Some((name, value)) = line.split_once(':')
            && HEADER_NAMES.contains(&name)
        {
            headers.insert(name, value.trim_matches([' ', '\t']));
        }
    }

    let header = |name: &str| headers.get(name).copied().unwrap_or("");
    let body = |name: &str| {
        sections
            .get(name)
            .map(|section| section.join("\n"))
            .unwrap_or_default()
            .trim()
            .to_string()
    };
    let prose = |name: &str| {
        let text = body(name);
        if is_none(&text) { String::new() } else { text }
    };

    let raw = header("Contract used");
    let mut contract_used: Vec<String> = raw
        .split(|c: char| c == ',' || c.is_whitespace())
        .filter(|token| !token.is_empty())
        .map(str::to_string)
        .collect();
    if contract_used.len() == 1 && contract_used[0].to_lowercase() == "none" {
        contract_used.clear();
    }

    let mut report = Report {
        node_id: header("Node ID").to_string(),
        root_id: header("Root ID").to_string(),
        status: header("Status").to_lowercase(),
        role: header("Role").to_lowercase(),
        outcome: header("Outcome").to_lowercase(),
        contract_used,
        contract_used_raw: raw.to_string(),
        summary: body("summary"),
        done: items(&body("what was done")),
        decisions: items(&body("decisions")),
        files: items(&body("files touched")),
        commands: items(&body("commands for the root")),
        evidence: parse_evidence(&body("evidence")),
        evidence_declared: sections.contains_key("evidence"),
        pending_deletions: items(&body("pending deletions")),
        shared_rows: fenced_blocks(&body("shared rows")),
        open_items: prose("open items / next step"),
        contract_request: prose("contract request"),
        blocked_reason: prose("blocked reason"),
        line_count: lines.iter().filter(|line| !line.trim().is_empty()).count(),
    };
    keep_red_expected(&mut report, &cleaned);
    report
}

impl Report {
    /// The tests the node declared as red on purpose (`red_expected: [a, b]`); empty when none.
    pub fn red_expected(&self) -> Vec<String> {
        parse_red_expected(&render_handoff(self))
    }
}

/// The names on every `red_expected: [a, b]` line of `text`, without repeats. The line may be a
/// bullet and may be wrapped in backticks, and so may each name.
fn parse_red_expected(text: &str) -> Vec<String> {
    let mut names: Vec<String> = Vec::new();
    for line in text.lines() {
        let line = strip_bullet(line.trim()).trim_start_matches('`');
        let Some((list, _)) = line
            .strip_prefix("red_expected:")
            .and_then(|rest| rest.trim_start_matches([' ', '\t', '`']).strip_prefix('['))
            .and_then(|rest| rest.rsplit_once(']'))
        else {
            continue;
        };
        for name in list.split(',') {
            let name = name.trim_matches([' ', '\t', '`', '"', '\'']);
            if !is_none(name) && !names.iter().any(|known| known == name) {
                names.push(name.to_owned());
            }
        }
    }
    names
}

/// The evidence lines of an `## Evidence` body; a line that is not `<ordinal> -> ...` is skipped.
fn parse_evidence(body: &str) -> Vec<CriterionEvidence> {
    body.lines().filter_map(parse_evidence_line).collect()
}

/// One line, like `- 3 -> src/x.rs:40-62, src/y.rs:7; test: x::tests::a; commit abc1234`.
pub fn parse_evidence_line(line: &str) -> Option<CriterionEvidence> {
    let (ordinal, rest) = strip_bullet(line.trim()).split_once("->")?;
    let mut evidence = CriterionEvidence {
        ordinal: ordinal.trim().parse().ok()?,
        ranges: Vec::new(),
        tests: Vec::new(),
        commit: None,
    };
    for part in rest.split(';') {
        let part = part.trim().trim_matches('`');
        if let Some(names) = part
            .strip_prefix("tests:")
            .or_else(|| part.strip_prefix("test:"))
        {
            evidence.tests.extend(cited(names).map(str::to_owned));
        } else if let Some(commit) = part
            .strip_prefix("commit:")
            .or_else(|| part.strip_prefix("commit "))
        {
            evidence.commit = cited(commit).next().map(str::to_owned);
        } else {
            evidence.ranges.extend(cited(part).filter_map(parse_range));
        }
    }
    Some(evidence)
}

/// The entries of a comma-separated list, without backticks, blanks and `none`.
fn cited(list: &str) -> impl Iterator<Item = &str> {
    list.split(',')
        .map(|entry| entry.trim_matches([' ', '\t', '`']))
        .filter(|entry| !is_none(entry))
}

fn parse_range(text: &str) -> Option<EvidenceRange> {
    let (path, lines) = text.rsplit_once(':')?;
    let (start, end) = lines.split_once('-').unwrap_or((lines, lines));
    let start: u32 = start.parse().ok()?;
    let end: u32 = end.parse().ok()?;
    (!path.is_empty() && start >= 1 && end >= start).then(|| EvidenceRange {
        path: path.to_owned(),
        start,
        end,
    })
}

fn render_evidence_line(evidence: &CriterionEvidence) -> String {
    let ranges: Vec<String> = evidence
        .ranges
        .iter()
        .map(|range| {
            if range.start == range.end {
                format!("{}:{}", range.path, range.start)
            } else {
                format!("{}:{}-{}", range.path, range.start, range.end)
            }
        })
        .collect();
    let mut line = format!("{} -> {}", evidence.ordinal, ranges.join(", "));
    if !evidence.tests.is_empty() {
        line.push_str(&format!("; test: {}", evidence.tests.join(", ")));
    }
    if let Some(commit) = &evidence.commit {
        line.push_str(&format!("; commit {commit}"));
    }
    line
}

/// The `## Evidence` section with its trailing blank line, or nothing for a report without one: the
/// presence of the section is part of what the report says.
fn render_evidence(report: &Report) -> String {
    if !report.evidence_declared && report.evidence.is_empty() {
        return String::new();
    }
    let lines: Vec<String> = report.evidence.iter().map(render_evidence_line).collect();
    format!("## Evidence\n{}\n\n", bullets(&lines))
}

/// The daemon rewrites a handoff with [`render_handoff`], which drops a header line or a section it
/// does not know; a declaration found only there is repeated under the decisions so it survives.
fn keep_red_expected(report: &mut Report, text: &str) {
    let declared = parse_red_expected(text);
    let kept = report.red_expected();
    if declared.iter().any(|name| !kept.contains(name)) {
        report
            .decisions
            .push(format!("red_expected: [{}]", declared.join(", ")));
    }
}

/// The problem text for a root leaf that closes `done` on a spec with criteria and no evidence.
pub const EVIDENCE_REQUIRED: &str = "the spec has acceptance criteria: add an '## Evidence' section, one line per criterion (`<ordinal> -> <file:line[-line]>; test: <name>; commit <sha>`), or `none`";

/// Every reason the report is not acceptable, worded for the agent that wrote it; empty means
/// valid. `known_ids` is the contract's id set, or `None` to check only the shape of each id.
/// `evidence_required` is true when the report is a root leaf's on a spec that has acceptance
/// criteria, so a `done` without an `## Evidence` section (`none` counts as one) is a problem.
pub fn report_problems(
    report: &Report,
    max_lines: usize,
    known_ids: Option<&HashSet<String>>,
    evidence_required: bool,
) -> Vec<String> {
    let mut problems = Vec::new();
    let role = report.role.as_str();
    let outcome = report.outcome.as_str();
    let status = report.status.as_str();

    if report.node_id.is_empty() {
        problems.push("node_id is empty (header line `Node ID:`)".to_string());
    }
    if report.root_id.is_empty() {
        problems.push("root_id is empty (header line `Root ID:`)".to_string());
    }
    if !ROLES.contains(&role) {
        let roles = quoted_list(ROLES.iter().copied());
        problems.push(format!("Role must be one of {roles}, not '{role}'"));
    }
    match expected_status(outcome) {
        None => {
            let outcomes = quoted_list(OUTCOME_STATUS.iter().map(|&(name, _)| name));
            problems.push(format!(
                "Outcome must be one of {outcomes}, not '{outcome}'"
            ));
        }
        Some(expected) if status != expected => problems.push(format!(
            "Status '{status}' does not match Outcome '{outcome}' (expected '{expected}')"
        )),
        Some(_) => {}
    }
    if outcome == "split" && matches!(role, "leaf" | "review") {
        problems.push(format!("only an orchestrator can split, not a {role}"));
    }
    if matches!(role, "orchestrator" | "review") && !report.files.is_empty() {
        problems.push(format!(
            "a {role} edits no file, yet Files touched lists {}",
            report.files.len()
        ));
    }
    if report.contract_used_raw.trim().is_empty() {
        problems.push("Contract used is empty: write the ids or `none`".to_string());
    }
    for id in &report.contract_used {
        if !is_contract_id(id) {
            problems.push(format!("Contract used '{id}' is not an id like A3 or E2"));
        } else if known_ids.is_some_and(|known| !known.contains(id)) {
            problems.push(format!("Contract used {id} is not in contract.md"));
        }
    }
    let summary_len = report.summary.chars().count();
    if summary_len == 0 {
        problems.push("summary is empty".to_string());
    } else if summary_len > SUMMARY_MAX {
        problems.push(format!(
            "summary is {summary_len} characters; the limit is {SUMMARY_MAX}"
        ));
    }
    if outcome == "contract_request" && report.contract_request.is_empty() {
        problems
            .push("Outcome contract_request needs text under `## Contract request`".to_string());
    }
    if outcome != "contract_request" && !report.contract_request.is_empty() {
        problems
            .push("`## Contract request` has text but Outcome is not contract_request".to_string());
    }
    if matches!(outcome, "blocked" | "failed") && report.blocked_reason.is_empty() {
        problems.push(format!(
            "Outcome {outcome} needs text under `## Blocked reason`"
        ));
    }
    if evidence_required && outcome == "done" && !report.evidence_declared {
        problems.push(EVIDENCE_REQUIRED.to_owned());
    }
    if report.line_count > max_lines {
        problems.push(format!(
            "report has {} lines; the limit is {max_lines} (HTML comments not counted)",
            report.line_count
        ));
    }
    problems
}

/// A filled handoff, the inverse of [`parse_report`]. Empty lists and prose are written as `none`;
/// an empty summary stays empty, because `none` is not special there.
pub fn render_handoff(report: &Report) -> String {
    let contract_used = if report.contract_used.is_empty() {
        "none".to_string()
    } else {
        report.contract_used.join(", ")
    };
    format!(
        "# Node Handoff\n\nNode ID: {}\nRoot ID: {}\nStatus: {}\nRole: {}\nOutcome: {}\n\
         Contract used: {}\n\n## Summary\n{}\n\n## What was done\n{}\n\n## Decisions\n{}\n\n\
         ## Files touched\n{}\n\n## Commands for the root\n{}\n\n\
         {}## Pending deletions\n{}\n\n\
         ## Open items / next step\n{}\n\n## Contract request\n{}\n\n## Blocked reason\n{}\n\n\
         ## Shared rows\n{}\n",
        report.node_id,
        report.root_id,
        report.status,
        report.role,
        report.outcome,
        contract_used,
        report.summary,
        bullets(&report.done),
        bullets(&report.decisions),
        bullets(&report.files),
        bullets(&report.commands),
        render_evidence(report),
        bullets(&report.pending_deletions),
        or_none(&report.open_items),
        or_none(&report.contract_request),
        or_none(&report.blocked_reason),
        render_blocks(&report.shared_rows),
    )
}

/// The body of each fenced code block of `text`, in order, without the fence lines. An unclosed
/// fence ends at the end of the text; an empty block is dropped.
fn fenced_blocks(text: &str) -> Vec<String> {
    let mut blocks = Vec::new();
    let mut open: Option<Vec<&str>> = None;
    for line in text.lines() {
        if line.trim_start().starts_with("```") {
            match open.take() {
                Some(lines) => blocks.push(lines),
                None => open = Some(Vec::new()),
            }
        } else if let Some(lines) = open.as_mut() {
            lines.push(line);
        }
    }
    blocks.extend(open);
    blocks
        .into_iter()
        .map(|lines| lines.join("\n").trim_matches('\n').to_owned())
        .filter(|block| !block.trim().is_empty())
        .collect()
}

/// The inverse of [`fenced_blocks`]: each block fenced as yaml, or `none` when there are none.
fn render_blocks(blocks: &[String]) -> String {
    if blocks.is_empty() {
        return "none".to_owned();
    }
    blocks
        .iter()
        .map(|block| format!("```yaml\n{block}\n```"))
        .collect::<Vec<_>>()
        .join("\n\n")
}

/// Removes every closed `<!-- ... -->`, across lines. An unclosed `<!--` stays as text.
pub(super) fn strip_comments(text: &str) -> String {
    let mut kept = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(start) = rest.find("<!--") {
        let inside = &rest[start + "<!--".len()..];
        let Some(end) = inside.find("-->") else {
            break;
        };
        kept.push_str(&rest[..start]);
        rest = &inside[end + "-->".len()..];
    }
    kept.push_str(rest);
    kept
}

fn is_none(text: &str) -> bool {
    let text = text.trim().trim_end_matches('.').to_lowercase();
    text.is_empty() || text == "none"
}

/// The lines of a list section, without their bullets. `none` only means an empty list when it is
/// the sole item.
fn items(text: &str) -> Vec<String> {
    let items: Vec<String> = text
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(|line| strip_bullet(line).to_string())
        .collect();
    if items.len() == 1 && is_none(&items[0]) {
        return Vec::new();
    }
    items
}

/// The findings a reviewer's report lists under `## Findings`, one per bullet or line, in order
/// (R12). The section is optional and is not part of the handoff shape: a report without it, or
/// with only `none`, has no findings. HTML comments count as absent.
pub fn parse_findings(text: &str) -> Vec<String> {
    let cleaned = strip_comments(text);
    let mut body = String::new();
    let mut inside = false;
    for line in cleaned.lines() {
        if let Some(name) = line.strip_prefix("## ") {
            inside = name.trim().eq_ignore_ascii_case("findings");
        } else if inside {
            body.push_str(line);
            body.push('\n');
        }
    }
    items(&body)
}

/// Drops a leading `- ` or `* `. A bullet with no whitespace after it is ordinary text.
fn strip_bullet(line: &str) -> &str {
    match line.strip_prefix(['-', '*']) {
        Some(rest) if rest.starts_with(char::is_whitespace) => rest.trim_start(),
        _ => line,
    }
}

fn expected_status(outcome: &str) -> Option<&'static str> {
    OUTCOME_STATUS
        .iter()
        .find(|(name, _)| *name == outcome)
        .map(|&(_, status)| status)
}

/// One uppercase ASCII letter followed by at least one digit, like `A3`.
fn is_contract_id(id: &str) -> bool {
    let mut chars = id.chars();
    chars.next().is_some_and(|first| first.is_ascii_uppercase())
        && !chars.as_str().is_empty()
        && chars.all(|c| c.is_ascii_digit())
}

fn quoted_list<'a>(names: impl Iterator<Item = &'a str>) -> String {
    let quoted: Vec<String> = names.map(|name| format!("'{name}'")).collect();
    format!("[{}]", quoted.join(", "))
}

fn bullets(items: &[String]) -> String {
    if items.is_empty() {
        return "none".to_string();
    }
    let lines: Vec<String> = items.iter().map(|item| format!("- {item}")).collect();
    lines.join("\n")
}

fn or_none(text: &str) -> &str {
    if text.is_empty() { "none" } else { text }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    const MAX_LINES: usize = 60;

    const FILLED: &str = "\
# Node Handoff

Node ID: n-1
Root ID: r-1
Status: DONE
Role: Leaf
Outcome: Done
Contract used: A1, E2 B3

## Summary
Added the parser.
Status: failed

## WHAT WAS DONE
- wrote the parser
* wrote the tests
plain line

## Decisions
- kept it pure

## Files touched
- core/src/tree_job/report.rs

## Commands for the root
- cargo test -p nucleos-core --lib tree_job::report

## Open items / next step
Wire it into the close path.

## Contract request
none

## Blocked reason
None.
";

    /// A valid report with one edit applied, for tests that add a single defect.
    fn filled_with(edit: impl FnOnce(&mut Report)) -> Report {
        let mut report = parse_report(FILLED);
        edit(&mut report);
        report
    }

    fn problems(report: &Report) -> Vec<String> {
        report_problems(report, MAX_LINES, None, false)
    }

    fn known(ids: &[&str]) -> HashSet<String> {
        ids.iter().map(|id| id.to_string()).collect()
    }

    fn assert_single_problem(report: &Report, fragment: &str) {
        let found = problems(report);
        assert_eq!(found.len(), 1, "expected one problem, got {found:?}");
        assert!(
            found[0].contains(fragment),
            "expected {fragment:?} in {:?}",
            found[0]
        );
    }

    fn with_decision(line: &str) -> String {
        FILLED.replace("- kept it pure", line)
    }

    #[test]
    fn red_expected_is_read_from_a_line_in_a_section() {
        let report = parse_report(&with_decision("- red_expected: [a::one, two]"));
        assert_eq!(report.red_expected(), ["a::one", "two"]);
    }

    #[test]
    fn red_expected_is_empty_when_absent_or_none() {
        assert!(parse_report(FILLED).red_expected().is_empty());
        for line in [
            "red_expected: []",
            "red_expected: none",
            "red_expected: [none]",
            "close with `red_expected: [<names>]`",
        ] {
            let report = parse_report(&with_decision(line));
            assert!(report.red_expected().is_empty(), "{line}");
        }
    }

    #[test]
    fn red_expected_ignores_whitespace_and_backticks() {
        for line in [
            "- `red_expected: [ a::one ,two ]`",
            "red_expected:   [`a::one`, `two`,]",
        ] {
            let report = parse_report(&with_decision(line));
            assert_eq!(report.red_expected(), ["a::one", "two"], "{line}");
        }
    }

    #[test]
    fn a_red_expected_header_line_survives_the_rewrite_of_the_handoff() {
        let text = FILLED.replace(
            "Contract used: A1, E2 B3",
            "Contract used: A1, E2 B3\nred_expected: [two]",
        );
        let report = parse_report(&text);
        assert_eq!(report.red_expected(), ["two"]);
        let rewritten = parse_report(&render_handoff(&report));
        assert_eq!(rewritten.red_expected(), ["two"]);
        assert_eq!(rewritten.decisions, report.decisions);
    }

    #[test]
    fn parse_report_reads_every_field_of_a_filled_report() {
        let report = parse_report(FILLED);

        assert_eq!(report.node_id, "n-1");
        assert_eq!(report.root_id, "r-1");
        // Status, Role and Outcome are lowercased, and a header-like line inside a section
        // stays in that section's text.
        assert_eq!(report.status, "done");
        assert_eq!(report.role, "leaf");
        assert_eq!(report.outcome, "done");
        assert_eq!(report.contract_used, vec!["A1", "E2", "B3"]);
        assert_eq!(report.contract_used_raw, "A1, E2 B3");
        assert_eq!(report.summary, "Added the parser.\nStatus: failed");
        assert_eq!(
            report.done,
            vec!["wrote the parser", "wrote the tests", "plain line"]
        );
        assert_eq!(report.decisions, vec!["kept it pure"]);
        assert_eq!(report.files, vec!["core/src/tree_job/report.rs"]);
        assert_eq!(
            report.commands,
            vec!["cargo test -p nucleos-core --lib tree_job::report"]
        );
        assert_eq!(report.open_items, "Wire it into the close path.");
        assert_eq!(report.contract_request, "");
        assert_eq!(report.blocked_reason, "");
        assert_eq!(report.line_count, 26);
    }

    #[test]
    fn parse_report_leaves_missing_headers_and_sections_empty() {
        let report = parse_report("Node ID: n-1\n\n## Summary\nOnly a summary.\n");

        assert_eq!(report.node_id, "n-1");
        assert_eq!(report.summary, "Only a summary.");
        assert_eq!(report.root_id, "");
        assert_eq!(report.status, "");
        assert_eq!(report.role, "");
        assert_eq!(report.outcome, "");
        assert!(report.contract_used.is_empty());
        assert_eq!(report.contract_used_raw, "");
        assert!(report.done.is_empty());
        assert!(report.decisions.is_empty());
        assert!(report.files.is_empty());
        assert!(report.commands.is_empty());
        assert_eq!(report.open_items, "");
        assert_eq!(report.contract_request, "");
        assert_eq!(report.blocked_reason, "");
        assert_eq!(report.line_count, 3);

        assert_eq!(parse_report("").line_count, 0);
    }

    #[test]
    fn parse_report_reads_html_comments_and_none_as_absent() {
        let report = parse_report(
            "\
Node ID: <!-- the id -->
Status: done
Contract used: None
<!-- a comment
Status: failed
## Decisions
- hidden
-->
## Summary
<!-- write here -->

## What was done
none

## Decisions
- None.

## Files touched
- none
- a.rs

## Open items / next step
none

## Contract request
None.

## Blocked reason
",
        );

        assert_eq!(report.node_id, "");
        assert_eq!(report.status, "done");
        assert_eq!(report.summary, "");
        // `none` empties the id list, while the raw text still shows the field was filled in.
        assert!(report.contract_used.is_empty());
        assert_eq!(report.contract_used_raw, "None");
        assert!(report.done.is_empty());
        assert!(report.decisions.is_empty());
        // `none` only means an empty list when it is the sole item.
        assert_eq!(report.files, vec!["none", "a.rs"]);
        assert_eq!(report.open_items, "");
        assert_eq!(report.contract_request, "");
        assert_eq!(report.blocked_reason, "");
        // Lines inside comments and blank lines do not count.
        assert_eq!(report.line_count, 16);

        // The summary is plain text: `none` is not special there.
        assert_eq!(parse_report("## Summary\nnone\n").summary, "none");
    }

    #[test]
    fn report_problems_is_empty_for_a_valid_report() {
        let report = parse_report(FILLED);

        assert_eq!(problems(&report), Vec::<String>::new());
        let ids = known(&["A1", "E2", "B3"]);
        assert_eq!(
            report_problems(&report, MAX_LINES, Some(&ids), false),
            Vec::<String>::new()
        );

        let split = filled_with(|r| {
            r.role = "orchestrator".into();
            r.outcome = "split".into();
            r.files.clear();
        });
        assert_eq!(problems(&split), Vec::<String>::new());
    }

    #[test]
    fn report_problems_flags_each_contract_id_that_is_unknown_or_malformed() {
        let report = parse_report(FILLED);

        // Only E2 and B3 are missing from the contract, one problem each.
        let found = report_problems(&report, MAX_LINES, Some(&known(&["A1"])), false);
        assert_eq!(
            found,
            vec![
                "Contract used E2 is not in contract.md",
                "Contract used B3 is not in contract.md",
            ]
        );

        // Without a known set, a well-formed id is accepted and a malformed one is not.
        let malformed = filled_with(|r| r.contract_used = vec!["A1".into(), "a1".into()]);
        assert_single_problem(&malformed, "is not an id like A3 or E2");
        assert!(problems(&malformed)[0].contains("a1"));

        // A malformed id is reported as malformed, not also as unknown.
        let found = report_problems(&malformed, MAX_LINES, Some(&known(&["A1"])), false);
        assert_eq!(found.len(), 1, "got {found:?}");
    }

    #[test]
    fn report_problems_requires_evidence_on_a_spec_with_criteria() {
        let missing = filled_with(|r| r.evidence_declared = false);
        let flagged = report_problems(&missing, MAX_LINES, None, true);
        assert_eq!(flagged, vec![EVIDENCE_REQUIRED.to_owned()]);
        // `none` is a declared section.
        let none = filled_with(|r| r.evidence_declared = true);
        assert!(report_problems(&none, MAX_LINES, None, true).is_empty());
        // A spec without criteria, or a caller that is not a root leaf, passes `false`.
        assert!(report_problems(&missing, MAX_LINES, None, false).is_empty());
        // Only `done` needs evidence.
        let blocked = filled_with(|r| {
            r.evidence_declared = false;
            r.outcome = "blocked".into();
            r.status = "blocked".into();
            r.blocked_reason = "x".into();
        });
        assert!(report_problems(&blocked, MAX_LINES, None, true).is_empty());
    }

    #[test]
    fn report_problems_flags_an_unknown_outcome_once_and_lists_the_valid_ones() {
        let report = filled_with(|r| r.outcome = "shipped".into());

        assert_single_problem(&report, "Outcome must be one of");
        let message = &problems(&report)[0];
        assert!(message.contains("shipped"), "got {message:?}");
        for (outcome, _) in OUTCOME_STATUS.iter().copied() {
            assert!(
                message.contains(outcome),
                "{outcome} missing from {message:?}"
            );
        }
    }

    #[test]
    fn report_problems_gives_one_problem_per_defect_of_a_sparse_report() {
        let sparse = parse_report("Node ID: n-1\n\n## Summary\nOnly a summary.\n");
        let found = problems(&sparse);
        assert_eq!(found.len(), 4, "got {found:?}");
        for fragment in [
            "root_id is empty (header line `Root ID:`)",
            "Role must be one of",
            "Outcome must be one of",
            "Contract used is empty: write the ids or `none`",
        ] {
            let matches = found.iter().filter(|p| p.contains(fragment)).count();
            assert_eq!(matches, 1, "{fragment:?} in {found:?}");
        }

        let empty = problems(&parse_report(""));
        assert_eq!(empty.len(), 6, "got {empty:?}");
        assert!(empty.iter().any(|p| p.contains("node_id is empty")));
        assert!(empty.iter().any(|p| p == "summary is empty"));

        assert_single_problem(&filled_with(|r| r.role = "boss".into()), "boss");
    }

    #[test]
    fn report_problems_enforces_the_rules_between_role_outcome_and_sections() {
        let split_by = |role: &str| {
            let role = role.to_string();
            filled_with(move |r| {
                r.role = role;
                r.outcome = "split".into();
                r.files.clear();
            })
        };
        assert_single_problem(
            &split_by("leaf"),
            "only an orchestrator can split, not a leaf",
        );
        assert_single_problem(
            &split_by("review"),
            "only an orchestrator can split, not a review",
        );

        for role in ["orchestrator", "review"] {
            let report = filled_with(|r| r.role = role.into());
            assert_single_problem(&report, "edits no file, yet Files touched lists 1");
        }

        let request_without_text = filled_with(|r| {
            r.outcome = "contract_request".into();
            r.status = "blocked".into();
        });
        assert_single_problem(
            &request_without_text,
            "Outcome contract_request needs text under `## Contract request`",
        );

        let text_without_request = filled_with(|r| r.contract_request = "need A9".into());
        assert_single_problem(
            &text_without_request,
            "`## Contract request` has text but Outcome is not contract_request",
        );

        for (outcome, status) in [("blocked", "blocked"), ("failed", "failed")] {
            let report = filled_with(|r| {
                r.outcome = outcome.into();
                r.status = status.into();
            });
            let expected = format!("Outcome {outcome} needs text under `## Blocked reason`");
            assert_single_problem(&report, &expected);
        }
    }

    #[test]
    fn report_problems_caps_the_summary_in_characters_and_the_report_in_lines() {
        // A multi-byte character proves the cap counts characters, not bytes.
        let at_cap = filled_with(|r| r.summary = "é".repeat(SUMMARY_MAX));
        assert_eq!(SUMMARY_MAX, 1500);
        assert_eq!(problems(&at_cap), Vec::<String>::new());

        let over_cap = filled_with(|r| r.summary = "é".repeat(SUMMARY_MAX + 1));
        assert_single_problem(&over_cap, "summary is 1501 characters; the limit is 1500");

        let at_limit = filled_with(|r| r.line_count = MAX_LINES);
        assert_eq!(problems(&at_limit), Vec::<String>::new());

        let over_limit = filled_with(|r| r.line_count = MAX_LINES + 1);
        assert_single_problem(
            &over_limit,
            "report has 61 lines; the limit is 60 (HTML comments not counted)",
        );
    }

    #[test]
    fn render_handoff_writes_the_handoff_template_filled_in() {
        let rendered = render_handoff(&parse_report(FILLED));

        assert_eq!(
            rendered,
            "\
# Node Handoff

Node ID: n-1
Root ID: r-1
Status: done
Role: leaf
Outcome: done
Contract used: A1, E2, B3

## Summary
Added the parser.
Status: failed

## What was done
- wrote the parser
- wrote the tests
- plain line

## Decisions
- kept it pure

## Files touched
- core/src/tree_job/report.rs

## Commands for the root
- cargo test -p nucleos-core --lib tree_job::report

## Pending deletions
none

## Open items / next step
Wire it into the close path.

## Contract request
none

## Blocked reason
none

## Shared rows
none
"
        );
    }

    #[test]
    fn render_handoff_writes_none_for_empty_fields_and_parses_back_to_the_same_report() {
        let sparse = parse_report("Node ID: n-1\n\n## Summary\nOnly a summary.\n");
        let rendered = render_handoff(&sparse);
        for expected in [
            "Contract used: none\n",
            "## What was done\nnone\n",
            "## Decisions\nnone\n",
            "## Files touched\nnone\n",
            "## Commands for the root\nnone\n",
            "## Pending deletions\nnone\n",
            "## Open items / next step\nnone\n",
            "## Contract request\nnone\n",
            "## Blocked reason\nnone\n",
            "## Shared rows\nnone\n",
        ] {
            assert!(rendered.contains(expected), "{expected:?} in {rendered:?}");
        }

        for original in [sparse, parse_report(FILLED)] {
            let mut back = parse_report(&render_handoff(&original));
            // Rendering normalizes the raw id list and adds the template's lines.
            back.contract_used_raw = original.contract_used_raw.clone();
            back.line_count = original.line_count;
            assert_eq!(back, original);
        }
    }

    #[test]
    fn evidence_section_is_parsed() {
        let text = format!(
            "{FILLED}\n## Evidence\n\
             - 3 -> core/src/x.rs:40-62; test: x::tests::rejects_empty; commit abc1234\n\
             4 -> `core/src/y.rs:7`, core/src/z.rs:1-2; tests: y::tests::a, y::tests::b\n\
             prose that cites nothing\n"
        );
        let range = |path: &str, start, end| EvidenceRange {
            path: path.to_owned(),
            start,
            end,
        };
        let parsed = parse_report(&text);
        assert!(parsed.evidence_declared);
        assert_eq!(
            parsed.evidence,
            vec![
                CriterionEvidence {
                    ordinal: 3,
                    ranges: vec![range("core/src/x.rs", 40, 62)],
                    tests: vec!["x::tests::rejects_empty".to_owned()],
                    commit: Some("abc1234".to_owned()),
                },
                CriterionEvidence {
                    ordinal: 4,
                    ranges: vec![range("core/src/y.rs", 7, 7), range("core/src/z.rs", 1, 2)],
                    tests: vec!["y::tests::a".to_owned(), "y::tests::b".to_owned()],
                    commit: None,
                },
            ]
        );
        assert_eq!(
            parse_report(&render_handoff(&parsed)).evidence,
            parsed.evidence
        );

        // `none` is an empty list in a section that is there, and stays there once rendered.
        let none = parse_report("## Evidence\nnone\n");
        assert!(none.evidence.is_empty() && none.evidence_declared);
        assert!(parse_report(&render_handoff(&none)).evidence_declared);

        // No section: an empty list, and the rendering does not invent one.
        let absent = parse_report(FILLED);
        assert!(absent.evidence.is_empty() && !absent.evidence_declared);
        assert!(!render_handoff(&absent).contains("## Evidence"));
    }

    /// A leaf may not delete files, so it lists them; the daemon's rewrite of the handoff must keep
    /// that list (ticket #761), or nothing ever runs the deletions.
    #[test]
    fn pending_deletions_survive_parse_then_render() {
        let text = format!(
            "{FILLED}\n## Pending deletions\n- `core/src/old.rs`\n* core/src/old_dir/ (leftover)\n"
        );
        let parsed = parse_report(&text);
        assert_eq!(
            parsed.pending_deletions,
            vec!["`core/src/old.rs`", "core/src/old_dir/ (leftover)"]
        );

        let rendered = render_handoff(&parsed);
        assert!(
            rendered.contains(
                "## Pending deletions\n- `core/src/old.rs`\n- core/src/old_dir/ (leftover)\n\n\
                 ## Open items / next step\n"
            ),
            "got {rendered:?}"
        );
        assert_eq!(
            parse_report(&rendered).pending_deletions,
            parsed.pending_deletions
        );

        // `none` is an empty list, and a report without the section has none either.
        assert!(
            parse_report("## Pending deletions\nnone\n")
                .pending_deletions
                .is_empty()
        );
        assert!(parse_report(FILLED).pending_deletions.is_empty());
    }

    /// A leaf may not edit `nucleos.tests.yaml`, so it declares its new groups as fenced yaml blocks;
    /// the daemon's rewrite of the handoff must keep them.
    #[test]
    fn shared_rows_survive_parse_then_render() {
        let text = format!(
            "{FILLED}\n## Shared rows\n```yaml\n    extra:\n      paths: [core/src/x.rs]\n```\n\n\
             ```yaml\n    other:\n      paths: [core/src/y.rs]\n```\n"
        );
        let parsed = parse_report(&text);
        assert_eq!(
            parsed.shared_rows,
            vec![
                "    extra:\n      paths: [core/src/x.rs]",
                "    other:\n      paths: [core/src/y.rs]"
            ]
        );

        let rendered = render_handoff(&parsed);
        assert!(
            rendered.contains("## Shared rows\n```yaml\n    extra:\n"),
            "got {rendered:?}"
        );
        assert_eq!(parse_report(&rendered).shared_rows, parsed.shared_rows);

        assert!(
            parse_report("## Shared rows\nnone\n")
                .shared_rows
                .is_empty()
        );
        assert!(parse_report(FILLED).shared_rows.is_empty());
        let empty = render_handoff(&parse_report(FILLED));
        assert!(empty.ends_with("## Shared rows\nnone\n"), "got {empty:?}");
    }

    #[test]
    fn outcome_status_maps_the_six_outcomes_and_report_problems_enforces_it() {
        assert_eq!(
            OUTCOME_STATUS.to_vec(),
            vec![
                ("done", "done"),
                ("split", "done"),
                ("contract_request", "blocked"),
                ("blocked", "blocked"),
                ("failed", "failed"),
                ("handoff", "handoff"),
            ]
        );

        for (outcome, status) in OUTCOME_STATUS.iter().copied() {
            let mut report = filled_with(|r| {
                r.role = "orchestrator".into();
                r.files.clear();
                r.outcome = outcome.into();
                r.status = status.into();
                r.blocked_reason = "stuck".into();
                if outcome == "contract_request" {
                    r.contract_request = "need A9".into();
                }
            });
            assert_eq!(problems(&report), Vec::<String>::new(), "outcome {outcome}");

            report.status = "wrong".into();
            assert_single_problem(&report, "does not match Outcome");
        }
    }

    /// A node that ran out of room reports `handoff` so the daemon can relaunch it with a wrap
    /// prompt; the status it carries is `handoff`, the value `work_nodes` already knows.
    #[test]
    fn handoff_is_an_accepted_outcome_with_status_handoff() {
        assert!(
            OUTCOME_STATUS.contains(&("handoff", "handoff")),
            "got {OUTCOME_STATUS:?}"
        );

        let report = filled_with(|r| {
            r.outcome = "handoff".into();
            r.status = "handoff".into();
        });
        assert_eq!(problems(&report), Vec::<String>::new());

        // The pairing is enforced like any other: `done` does not go with `handoff`.
        let mismatched = filled_with(|r| r.outcome = "handoff".into());
        assert_single_problem(&mismatched, "does not match Outcome");
        assert!(
            problems(&mismatched)[0].contains("expected 'handoff'"),
            "got {:?}",
            problems(&mismatched)
        );

        // And the outcome list the agent is shown names it.
        let unknown = filled_with(|r| r.outcome = "shipped".into());
        assert!(
            problems(&unknown)[0].contains("handoff"),
            "got {:?}",
            problems(&unknown)
        );
    }

    #[test]
    fn findings_are_the_bullets_of_the_findings_section_in_order() {
        let text = format!(
            "{FILLED}\n## Findings\n- first thing\n* second thing\nthird, plain\n\n## Later\n- not one\n"
        );

        assert_eq!(
            parse_findings(&text),
            ["first thing", "second thing", "third, plain"]
        );
    }

    #[test]
    fn a_report_without_findings_none_or_only_a_comment_has_no_findings() {
        assert!(parse_findings(FILLED).is_empty());
        assert!(parse_findings("## Findings\nnone\n").is_empty());
        assert!(parse_findings("## FINDINGS\n<!-- list them -->\n").is_empty());
        assert!(parse_findings("").is_empty());
    }

    #[test]
    fn the_findings_section_does_not_change_what_the_report_parses_to() {
        let with = format!("{FILLED}\n## Findings\n- x\n");

        let mut parsed = parse_report(&with);
        parsed.line_count = parse_report(FILLED).line_count;

        assert_eq!(parsed, parse_report(FILLED));
    }
}
