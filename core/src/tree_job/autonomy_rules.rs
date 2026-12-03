//! The autonomy rules every daemon tree node prompt carries, and the spec pointer line.
//!
//! A daemon tree run is a plain CLI run: the `wf-leaf` cockpit text never reaches it, so the
//! "decide yourself" rule has to ride in the prompt itself. Pure text, no I/O.

/// The marker a node writes as the first line of `## Blocked reason` when it waits on a sibling
/// branch that has not landed. Decision routing matches `WAITS_FOR_PREFIX` followed by a branch name.
pub(super) const WAITS_FOR_PREFIX: &str = "waits-for: ";

/// What every node, root included, is told about deciding for itself and about when `blocked` is
/// allowed. Appended once by `node_prompt` and `root_prompt`.
pub(super) const AUTONOMY_RULES: &str = "Autonomy. Anything inside your goal and your owned paths is yours to decide: take the smallest reasonable reading and record it under `## Decisions`. Do not ask and do not escalate. Before you close `blocked`, answer the question yourself from the spec or plan named below and from the repo state. Closing `blocked` is allowed ONLY for one of these four reasons, and `## Blocked reason` must name which: (1) a sibling's files are needed, (2) a shared contract or interface must change, (3) a credential or resource is missing, (4) a gate is red because of files outside your paths. Defaults that are not blockers: a prerequisite that lives on a sibling branch that has not landed yet: close `blocked` with the FIRST line of `## Blocked reason` exactly `waits-for: <sibling-branch>` (the sibling's branch name) and nothing else on that line, and do the part of your work that does not depend on it first; tests red outside your diff: run them on master, and if they are red there too treat them as pre-existing, record that under `## Decisions` and continue; a missing core/MODULE_MAP.md row: run `python scripts/fix_module_map.py`; the route index gate reporting drift: run `python scripts/route_index_gate.py --write`; your context running out: write the handoff with Status `handoff` and describe the work left under `## Open items / next step`. Never put the words \"budget\" or \"widen paths\" in a blocked reason: describe the work left instead.";

/// The line that points a node at the tree's spec, when the job has one.
pub(super) fn spec_line(spec_path: Option<&str>) -> String {
    match spec_path.map(str::trim).filter(|p| !p.is_empty()) {
        Some(path) => format!(
            "Spec: {path} \u{2014} read the sections your task names before deciding anything."
        ),
        None => "Spec: none for this tree; decide from your goal and the repo state.".to_owned(),
    }
}

/// The autonomy block followed by the spec line: what `node_prompt` and `root_prompt` append.
pub(super) fn autonomy_block(spec_path: Option<&str>) -> String {
    format!("{AUTONOMY_RULES}\n\n{}", spec_line(spec_path))
}

/// The spec path a job's goal names, if any: the `spec_finish` goal opens "Finish the spec at
/// <path> (<title>)."; otherwise the first whitespace-separated token that ends in `.md` and sits
/// under a `specs/` or `plans/` directory.
pub(super) fn spec_path_from_goal(goal: &str) -> Option<String> {
    if let Some(rest) = goal.strip_prefix("Finish the spec at ") {
        let end = rest
            .find(" (")
            .unwrap_or_else(|| rest.find(char::is_whitespace).unwrap_or(rest.len()));
        let path = rest[..end].trim();
        if !path.is_empty() {
            return Some(path.to_owned());
        }
    }
    goal.split_whitespace()
        .map(|t| t.trim_matches(|c: char| matches!(c, '`' | '"' | '\'' | ',' | ';' | '(' | ')')))
        .find(|t| {
            let t = t.replace('\\', "/");
            t.ends_with(".md") && (t.contains("specs/") || t.contains("plans/"))
        })
        .map(str::to_owned)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn spec_finish_goal_yields_its_path() {
        let goal = "Finish the spec at C:/state/specs/2026-x.md (Title). Make every one true.";
        assert_eq!(
            spec_path_from_goal(goal).as_deref(),
            Some("C:/state/specs/2026-x.md")
        );
    }

    #[test]
    fn free_goal_with_a_plan_path_yields_it() {
        let goal = "Implement chunk 2 of `docs/plans/foo.md`, then stop.";
        assert_eq!(
            spec_path_from_goal(goal).as_deref(),
            Some("docs/plans/foo.md")
        );
        assert_eq!(spec_path_from_goal("Fix the bug in README.md"), None);
    }

    #[test]
    fn block_names_marker_and_never_says_budget_as_a_reason() {
        let block = autonomy_block(Some("specs/a.md"));
        assert!(block.contains("waits-for: <sibling-branch>"));
        assert!(block.contains("Spec: specs/a.md"));
        assert!(block.contains("fix_module_map.py"));
        assert!(block.contains("Status `handoff`"));
        assert!(autonomy_block(None).contains("Spec: none"));
    }
}
