//! The one governance exception: a branch may add NEW test groups to `nucleos.tests.yaml` without
//! the owner. The verdict is read off the real diff, never off a
//! question's wording, and is conservative: anything not provably a whole new group under
//! `tests.groups` is "not an append" and stays owner-only.

use super::fence_scope::auto_widen_ok;

/// The repo-root manifest this exception covers.
pub(super) const MANIFEST: &str = "nucleos.tests.yaml";

/// The feed line written when new groups were accepted automatically.
pub(super) fn accepted_note(goal: &str, branch: &str) -> String {
    format!(
        "{goal}: tests manifest: new entries accepted automatically (append-only) — branch {branch} \
         added groups to {MANIFEST} and changed nothing that was there"
    )
}

/// Whether the fence may widen `outside` by itself, given whether the manifest's diff is
/// `manifest_appends`. The manifest does not count toward [`AUTO_WIDEN_MAX`] (it is not an unowned
/// source file, it is the verified exception); every other file follows the usual rule, and any
/// other governance file refuses the whole widen.
pub(super) fn widen_ok(outside: &[String], taken: &[String], manifest_appends: bool) -> bool {
    let has_manifest = outside.iter().any(|file| file == MANIFEST);
    if has_manifest && !manifest_appends {
        return false;
    }
    let rest: Vec<String> = outside
        .iter()
        .filter(|file| *file != MANIFEST)
        .cloned()
        .collect();
    if rest.is_empty() {
        has_manifest && taken.is_empty()
    } else {
        auto_widen_ok(&rest, taken)
    }
}

fn indent(line: &str) -> usize {
    line.len() - line.trim_start_matches(' ').len()
}

/// A line that carries structure: not blank, not a comment.
fn significant(line: &str) -> bool {
    let t = line.trim();
    !t.is_empty() && !t.starts_with('#')
}

/// `name:` with nothing after the colon: the opening of a group.
fn group_name(line: &str) -> Option<&str> {
    let name = line.trim_end().strip_suffix(':')?.trim_start();
    let first = name.chars().next()?;
    let valid = (first.is_ascii_alphanumeric() || first == '_')
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-'));
    valid.then_some(name)
}

/// Opening keys (indent, name) enclosing the end of `lines`, and the indent of the first child of
/// `groups` seen so far.
fn chain_of(lines: &[&str]) -> (Vec<(usize, String)>, Option<usize>) {
    let mut stack: Vec<(usize, String)> = Vec::new();
    let mut group_indent = None;
    for line in lines.iter().filter(|l| significant(l)) {
        let n = indent(line);
        while stack.last().is_some_and(|(top, _)| *top >= n) {
            stack.pop();
        }
        if group_indent.is_none()
            && stack.len() == 2
            && stack[0].1 == "tests"
            && stack[1].1 == "groups"
        {
            group_indent = Some(n);
        }
        if !line.trim_start().starts_with("- ")
            && let Some(name) = group_name(line)
        {
            stack.push((n, name.to_owned()));
        }
    }
    (stack, group_indent)
}

/// Whether `block`, inserted where master has `before` ahead of it and `after` behind it, is one or
/// more whole new groups of `tests.groups`.
fn is_new_groups(before: &[&str], block: &[&str], after: &[&str]) -> bool {
    let Some(first) = block.iter().find(|l| significant(l)) else {
        return false;
    };
    let depth = indent(first);
    let (mut chain, group_indent) = chain_of(before);
    // A group inserted first has no sibling ahead of it; its sibling behind it gives the indent.
    let group_indent = group_indent.or_else(|| {
        after
            .iter()
            .find(|l| significant(l))
            .map(|l| indent(l))
            .filter(|n| *n == depth)
    });
    while chain.last().is_some_and(|(top, _)| *top >= depth) {
        chain.pop();
    }
    let names: Vec<&str> = chain.iter().map(|(_, name)| name.as_str()).collect();
    if names != ["tests", "groups"] || group_indent != Some(depth) {
        return false;
    }
    if after
        .iter()
        .find(|l| significant(l))
        .is_some_and(|next| indent(next) > depth)
    {
        return false;
    }
    let existing: Vec<&str> = before
        .iter()
        .chain(after)
        .filter(|l| significant(l) && indent(l) == depth)
        .map(|l| l.trim())
        .collect();
    let mut added: Vec<&str> = Vec::new();
    for line in block.iter().filter(|l| significant(l)) {
        if line.contains('\t') || indent(line) < depth {
            return false;
        }
        if indent(line) == depth {
            if group_name(line).is_none() {
                return false;
            }
            let key = line.trim();
            if existing.contains(&key) || added.contains(&key) {
                return false;
            }
            added.push(key);
        }
    }
    true
}

/// Whether `branch` is `master` plus whole new groups under `tests.groups` and nothing else: every
/// master line kept verbatim and in order, each run of added lines forming complete new groups at
/// the groups' own indentation. Identical content is not an append. Unsure answers `false`.
pub(super) fn appends_only(master: &str, branch: &str) -> bool {
    let master: Vec<&str> = master.lines().map(|l| l.trim_end_matches('\r')).collect();
    let branch: Vec<&str> = branch.lines().map(|l| l.trim_end_matches('\r')).collect();
    let mut kept = 0;
    // (index in master the run is inserted before, the run)
    let mut runs: Vec<(usize, Vec<&str>)> = Vec::new();
    for line in &branch {
        if master.get(kept) == Some(line) {
            kept += 1;
        } else {
            match runs.last_mut() {
                Some((at, run)) if *at == kept => run.push(*line),
                _ => runs.push((kept, vec![*line])),
            }
        }
    }
    if kept != master.len() || runs.is_empty() {
        return false;
    }
    runs.iter()
        .all(|(at, run)| is_new_groups(&master[..*at], run, &master[*at..]))
}

#[cfg(test)]
mod tests {
    use super::*;

    const MASTER: &str = "version: 1\ntests:\n  groups:\n    core:\n      paths: [core/]\n      command: bash a\n    shell:\n      paths: [shell/]\n  tools:\n    go: {}\n";

    fn s(items: &[&str]) -> Vec<String> {
        items.iter().map(|item| (*item).to_owned()).collect()
    }

    #[test]
    fn a_new_group_at_the_end_of_the_groups_is_an_append() {
        let branch = MASTER.replace(
            "  tools:",
            "    extra:\n      paths: [x/]\n      command: bash x\n  tools:",
        );
        assert!(appends_only(MASTER, &branch));
    }

    #[test]
    fn a_new_group_in_the_middle_at_a_boundary_is_an_append() {
        let branch = MASTER.replace("    shell:", "    extra:\n      paths: [x/]\n    shell:");
        assert!(appends_only(MASTER, &branch));
    }

    #[test]
    fn a_line_added_inside_an_existing_group_is_not() {
        let inside = MASTER.replace(
            "      command: bash a\n",
            "      command: bash a\n      check: x\n",
        );
        assert!(!appends_only(MASTER, &inside));
        let between = MASTER.replace(
            "      paths: [core/]\n",
            "      paths: [core/]\n      check: x\n",
        );
        assert!(!appends_only(MASTER, &between));
    }

    #[test]
    fn a_changed_or_removed_line_is_not() {
        let changed = MASTER.replace("bash a", "bash b");
        assert!(!appends_only(MASTER, &changed));
        let changed_with_add = format!("{}    extra:\n      paths: [x/]\n", changed);
        assert!(!appends_only(MASTER, &changed_with_add));
        let removed = MASTER.replace("      command: bash a\n", "");
        assert!(!appends_only(MASTER, &removed));
    }

    #[test]
    fn identical_content_is_not_a_change() {
        assert!(!appends_only(MASTER, MASTER));
    }

    #[test]
    fn crlf_master_against_lf_branch_is_compared_by_lines() {
        let crlf = MASTER.replace('\n', "\r\n");
        let branch = MASTER.replace("  tools:", "    extra:\n      paths: [x/]\n  tools:");
        assert!(appends_only(&crlf, &branch));
    }

    #[test]
    fn entries_outside_the_groups_or_with_a_taken_name_are_not_appends() {
        let tools = format!("{MASTER}  more:\n    a: 1\n");
        assert!(!appends_only(MASTER, &tools));
        let dup = MASTER.replace("  tools:", "    shell:\n      paths: [y/]\n  tools:");
        assert!(!appends_only(MASTER, &dup));
        let deep = MASTER.replace("  tools:", "      extra:\n        a: 1\n  tools:");
        assert!(!appends_only(MASTER, &deep));
    }

    #[test]
    fn the_fence_accepts_an_append_with_one_unowned_file_only() {
        let both = s(&["core/src/a.rs", MANIFEST]);
        assert!(widen_ok(&both, &[], true));
        assert!(widen_ok(&s(&[MANIFEST]), &[], true));
        // Modified manifest: refused.
        assert!(!widen_ok(&both, &[], false));
        // Another governance file refuses the whole widen.
        assert!(!widen_ok(&s(&[MANIFEST, "core/Cargo.toml"]), &[], true));
        // A sibling still working on a file keeps the owner in the loop.
        assert!(!widen_ok(&both, &s(&["core/src/a.rs"]), true));
        assert!(!widen_ok(&[], &[], true));
    }

    #[test]
    fn the_note_names_the_branch() {
        assert!(accepted_note("g", "leaf-1").contains("append-only"));
    }
}
