//! A branch whose red gate is its base's: whose red it is, and the hold that keeps the branch waiting
//! for the base.
//!
//! The red is the branch's own when a failing file is in its diff, when a failed unit names no file
//! and is not already red on the base, or when there is no diff to compare with. Otherwise the caller's base-red evidence decides. A held
//! branch stays `gating` with a [`MARKER`] record: no gate, fix, rescue, decision or merge, and no
//! slot. Removing the record makes the driver gate it again.

use std::collections::BTreeSet;

use serde_json::{Value, json};

use super::model::{Branch, Manifest};
use crate::verify::plan::Ticket;
use crate::verify::runs::STATUS_FAILED;

/// The branch key holding `{note, base_sha, at}`.
pub(super) const MARKER: &str = "base_red_hold";

/// Whether the red of `ticket` is the branch's own, given the files the branch changed (`None` when
/// there is no diff base).
pub(super) fn own_red(ticket: &Ticket, diff: Option<&BTreeSet<String>>) -> bool {
    let Some(diff) = diff else {
        return true;
    };
    let mut failed = ticket
        .units
        .iter()
        .filter(|unit| unit.status == STATUS_FAILED)
        .peekable();
    if failed.peek().is_none() {
        return true;
    }
    failed.any(|unit| {
        let files = &unit.failed_files;
        let tests = unit.failed_tests.as_deref().unwrap_or_default();
        let tail = unit.output_tail.as_deref().map(path_tokens);
        let tail = tail.unwrap_or_default();
        // A unit that names nothing is the branch's own unless its group is already red on the base:
        // Go test output often names no file, and the base evidence then decides.
        if files.is_empty() && tests.is_empty() && tail.is_empty() && unit.already_failing.is_none()
        {
            return true;
        }
        files
            .iter()
            .map(|file| file.replace('\\', "/"))
            .chain(tail)
            .any(|path| diff.iter().any(|changed| same_file(changed, &path)))
            || tests
                .iter()
                .any(|id| diff.iter().any(|changed| test_in_file(id, changed)))
    })
}

/// The words of `text` that look like a file path, `/`-separated and without a `:line` suffix.
fn path_tokens(text: &str) -> Vec<String> {
    text.replace('\\', "/")
        .split(|c: char| c.is_whitespace() || "\"'`()[]<>,;|=".contains(c))
        .filter_map(|word| {
            let word = word.split(':').next()?.trim_end_matches('.');
            let (_, name) = word.rsplit_once('/')?;
            let (stem, ext) = name.rsplit_once('.')?;
            let ext_like =
                (1..=6).contains(&ext.len()) && ext.chars().all(|c| c.is_ascii_alphanumeric());
            (!stem.is_empty() && ext_like).then(|| word.trim_start_matches("./").to_owned())
        })
        .collect()
}

/// Whether `path`, possibly relative to a package directory, is the repo file `changed`.
fn same_file(changed: &str, path: &str) -> bool {
    changed == path
        || changed.ends_with(&format!("/{path}"))
        || path.ends_with(&format!("/{changed}"))
}

/// Whether test `id` lives in `changed`: the id spells the path, or its module path (`a::b::test`)
/// is the file or its parent (an inline `mod tests`).
fn test_in_file(id: &str, changed: &str) -> bool {
    if id.replace('\\', "/").contains(changed) {
        return true;
    }
    let mut segments: Vec<&str> = id.split("::").collect();
    segments.pop();
    let shortest = segments.len().saturating_sub(1).max(1);
    (shortest..=segments.len())
        .filter(|&length| length > 0)
        .any(|length| {
            let module = segments[..length].join("/");
            same_file(changed, &format!("{module}.rs"))
                || same_file(changed, &format!("{module}/mod.rs"))
        })
}

/// Whether `branch` waits for its base to go green.
pub(super) fn is_held(branch: &Branch) -> bool {
    branch.state == "gating" && branch.extra.contains_key(MARKER)
}

/// Whether the tree only waits for a base: a branch is held, and no other live branch could move
/// without it (the rest are held or still queued).
pub(super) fn only_waits_on_base(manifest: &Manifest) -> bool {
    let mut live = manifest
        .branches
        .values()
        .filter(|branch| !super::model::TERMINAL_STATES.contains(&branch.state.as_str()));
    manifest.branches.values().any(is_held)
        && live.all(|branch| is_held(branch) || branch.state == "queued")
}

/// Holds `branch` on a red its base has: state `gating`, the [`MARKER`] record and a gate entry.
pub(super) fn hold(
    branch: &mut Branch,
    note: &str,
    base_sha: Option<&str>,
    at: &str,
) -> Result<(), String> {
    if branch.state != "gating" {
        super::engine::apply_transition(branch, "gating").map_err(|e| e.to_string())?;
    }
    branch
        .gates
        .push(json!({"at": at, "verdict": "inherited", "inherited": note, "base_sha": base_sha}));
    let record: Value = json!({"note": note, "base_sha": base_sha, "at": at});
    branch.extra.insert(MARKER.to_owned(), record);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::verify::plan::{Progress, UnitReport};

    fn red(files: &[&str], tests: &[&str], tail: &str) -> Ticket {
        let strings = |list: &[&str]| list.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>();
        let unit = UnitReport {
            group: None,
            argv: Vec::new(),
            why: String::new(),
            status: STATUS_FAILED.into(),
            duration_ms: None,
            exit_code: Some(1),
            output_tail: (!tail.is_empty()).then(|| tail.to_owned()),
            skipped_reason: None,
            run_id: None,
            cached_from: None,
            already_failing: None,
            failed_tests: (!tests.is_empty()).then(|| strings(tests)),
            failed_files: strings(files),
            inherited: None,
            pending: None,
            not_inherited: None,
        };
        Ticket {
            ticket: 1,
            done: true,
            verdict: Some("failed".into()),
            project_id: "p".into(),
            worktree: "w".into(),
            kind: "scope".into(),
            scope: "branch".into(),
            base: None,
            note: None,
            unclaimed: Vec::new(),
            progress: Progress {
                total: 1,
                finished: 1,
                queued: 0,
                running: Vec::new(),
            },
            units: vec![unit],
            inherited_task_ids: Vec::new(),
        }
    }

    fn diff(files: &[&str]) -> BTreeSet<String> {
        files.iter().map(|f| (*f).to_owned()).collect()
    }

    #[test]
    fn only_a_tree_with_nothing_else_to_move_waits_on_its_base() {
        let branch = |state: &str| {
            json!({"name": "b", "paths": [], "layer": "core", "base": null, "state": state,
                "git_branch": null, "worktree": null, "target_dir": null, "node_id": null,
                "gates": [], "reviews": [], "park": null})
        };
        let mut held: Branch = serde_json::from_value(branch("building")).unwrap();
        hold(&mut held, "incident #4", Some("abc"), "now").unwrap();
        assert!(is_held(&held));

        let mut manifest: Manifest = serde_json::from_value(json!({
            "version": 1, "tree_id": "t", "feature_branch": "f", "goal": "g",
            "created_at": "now", "state": "running", "project_root": "r",
            "dirty_owner_files": [], "branches": {}, "records": [], "attempts": {},
            "costs_gb": {}, "disk_samples": [], "park": null
        }))
        .unwrap();
        manifest.branches.insert("a".to_owned(), held.clone());
        assert!(only_waits_on_base(&manifest));
        let other = serde_json::from_value(branch("building")).unwrap();
        manifest.branches.insert("b".to_owned(), other);
        assert!(!only_waits_on_base(&manifest));

        super::super::engine::apply_transition(&mut held, "green").unwrap();
        assert!(!held.extra.contains_key(MARKER));
    }

    #[test]
    fn a_failing_file_in_the_diff_is_the_branch_s_own_red() {
        let changed = diff(&["core/src/tree_job/gate.rs", "docs/a.md"]);
        for ticket in [
            red(&["docs/a.md"], &[], ""),
            red(&[], &[], "docs\\a.md:3: broken reference"),
            red(&[], &[], "panicked at src\\tree_job\\gate.rs:12:5"),
            red(&[], &["tree_job::gate::tests::stays_red"], ""),
        ] {
            assert!(own_red(&ticket, Some(&changed)));
        }
    }

    #[test]
    fn a_red_on_files_outside_the_diff_is_not_its_own() {
        let changed = diff(&["core/src/tree_job/mod.rs"]);
        for ticket in [
            red(&["docs/b.md"], &[], ""),
            red(&[], &[], "docs/b.md:3: broken reference"),
            red(&[], &["tree_job::gate::tests::stays_red"], ""),
        ] {
            assert!(!own_red(&ticket, Some(&changed)));
        }
    }

    fn base_red(mut ticket: Ticket) -> Ticket {
        for unit in &mut ticket.units {
            unit.already_failing = Some("already failing on master@abc".into());
        }
        ticket
    }

    #[test]
    fn a_base_red_that_names_no_file_is_not_the_branch_s_own() {
        let changed = diff(&["docs/a.md"]);
        assert!(!own_red(&base_red(red(&[], &[], "")), Some(&changed)));
        assert!(!own_red(
            &base_red(red(&[], &[], "something failed")),
            Some(&changed)
        ));
    }

    #[test]
    fn a_nameless_red_the_base_does_not_have_is_the_branch_s_own() {
        let changed = diff(&["docs/a.md"]);
        assert!(own_red(&red(&[], &[], ""), Some(&changed)));
    }

    #[test]
    fn a_diff_path_in_the_tail_is_own_red_even_when_the_base_is_red() {
        let changed = diff(&["docs/a.md"]);
        let ticket = base_red(red(&[], &[], "docs/a.md:3: broken reference"));
        assert!(own_red(&ticket, Some(&changed)));
    }

    #[test]
    fn no_file_or_no_diff_base_leaves_the_red_with_the_branch() {
        let changed = diff(&["docs/a.md"]);
        assert!(own_red(&red(&[], &[], "something failed"), Some(&changed)));
        assert!(own_red(&red(&["docs/b.md"], &[], ""), None));
    }
}
