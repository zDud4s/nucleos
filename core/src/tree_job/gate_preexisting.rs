//! A red that is not the branch's: its groups are already red on the base and nothing in it names a
//! file the branch changed.
//!
//! Repo-wide checks (`file_size`, `engine_names`, clippy, the hook mirror) go red for a file the
//! branch never touched, and each such red used to spend a fix relaunch on a node that could do
//! nothing about it. A failed unit counts as pre-existing when its group is already red on the
//! target (`UnitReport::already_failing`) and neither its failed files nor its output tail name any
//! path of the branch's diff. A single failed unit that does not fit keeps the whole red the
//! branch's own.

use std::collections::BTreeSet;

use crate::verify::plan::{Ticket, UnitReport};

/// Whether `text` names `path` (either slash style).
fn names(text: &str, path: &str) -> bool {
    text.contains(path) || text.contains(&path.replace('/', "\\"))
}

fn touches_diff(unit: &UnitReport, diff: &BTreeSet<String>) -> bool {
    let tail = unit.output_tail.as_deref().unwrap_or("");
    diff.iter()
        .any(|path| unit.failed_files.iter().any(|file| file == path) || names(tail, path))
}

/// The note for a red `ticket` whose every failed unit is pre-existing against the branch's `diff`
/// (repo-relative, `/`-separated); `None` when any failed unit is, or may be, the branch's own.
pub(super) fn preexisting_note(ticket: &Ticket, diff: &BTreeSet<String>) -> Option<String> {
    if !ticket.done
        || ticket.verdict.as_deref() != Some("failed")
        || ticket.units.iter().any(|unit| {
            matches!(
                unit.status.as_str(),
                "errored" | "infra" | "unknown" | "superseded"
            )
        })
    {
        return None;
    }
    let mut base = Vec::new();
    for unit in ticket.units.iter().filter(|unit| unit.status == "failed") {
        let already = unit.already_failing.as_deref()?;
        if touches_diff(unit, diff) {
            return None;
        }
        base.push(already.to_owned());
    }
    let first = base.first()?;
    Some(format!(
        "pre-existing: red on the base ({first}) and outside the files this branch changed"
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::verify::plan::Progress;

    fn unit(already: Option<&str>, tail: &str) -> UnitReport {
        UnitReport {
            group: Some("core".to_owned()),
            argv: Vec::new(),
            why: String::new(),
            status: "failed".to_owned(),
            duration_ms: None,
            exit_code: Some(1),
            output_tail: Some(tail.to_owned()),
            skipped_reason: None,
            run_id: None,
            cached_from: None,
            already_failing: already.map(str::to_owned),
            failed_tests: None,
            failed_files: Vec::new(),
            inherited: None,
            pending: None,
            not_inherited: None,
        }
    }

    fn ticket(units: Vec<UnitReport>) -> Ticket {
        Ticket {
            ticket: 1,
            done: true,
            verdict: Some("failed".to_owned()),
            project_id: "p".to_owned(),
            worktree: "w".to_owned(),
            kind: "test".to_owned(),
            scope: "scope".to_owned(),
            base: None,
            note: None,
            unclaimed: Vec::new(),
            progress: Progress {
                total: 1,
                finished: 1,
                queued: 0,
                running: Vec::new(),
            },
            units,
            inherited_task_ids: Vec::new(),
        }
    }

    fn diff(paths: &[&str]) -> BTreeSet<String> {
        paths.iter().map(|p| (*p).to_owned()).collect()
    }

    #[test]
    fn a_red_on_the_base_that_names_no_branch_file_is_pre_existing() {
        let t = ticket(vec![unit(
            Some("already failing on master@abc"),
            "core/src/old.rs holds 2000 lines",
        )]);
        let note = preexisting_note(&t, &diff(&["core/src/mine.rs"])).expect("pre-existing");
        assert!(note.contains("pre-existing"), "{note}");
    }

    #[test]
    fn a_red_that_names_a_branch_file_stays_the_branchs_own() {
        let t = ticket(vec![unit(
            Some("already failing on master@abc"),
            "core/src/mine.rs holds 2000 lines",
        )]);
        assert_eq!(preexisting_note(&t, &diff(&["core/src/mine.rs"])), None);
        let windows = ticket(vec![unit(
            Some("already failing on master@abc"),
            r"core\src\mine.rs holds 2000 lines",
        )]);
        assert_eq!(
            preexisting_note(&windows, &diff(&["core/src/mine.rs"])),
            None
        );
    }

    #[test]
    fn a_red_the_base_does_not_have_stays_the_branchs_own() {
        let t = ticket(vec![unit(None, "core/src/old.rs holds 2000 lines")]);
        assert_eq!(preexisting_note(&t, &diff(&["core/src/mine.rs"])), None);
    }

    #[test]
    fn one_unit_of_the_branchs_own_keeps_the_whole_red() {
        let t = ticket(vec![
            unit(Some("already failing on master@abc"), "elsewhere"),
            unit(None, "elsewhere"),
        ]);
        assert_eq!(preexisting_note(&t, &diff(&[])), None);
    }

    #[test]
    fn an_errored_unit_is_not_a_pre_existing_red() {
        let mut errored = unit(Some("already failing on master@abc"), "x");
        errored.status = "errored".to_owned();
        let t = ticket(vec![
            unit(Some("already failing on master@abc"), "x"),
            errored,
        ]);
        assert_eq!(preexisting_note(&t, &diff(&[])), None);
    }
}
