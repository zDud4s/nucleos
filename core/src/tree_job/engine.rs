//! The branch state machine and sub-orchestrator grouping of a tree job.

use std::fmt;

use crate::tree_job::docs_paths::is_docs_terminal_state;
use crate::tree_job::model::{BRANCH_STATES, Branch, Manifest};
use crate::work_nodes::sets_overlap;

/// The layer whose branches write only docs under `<state_dir>/{specs,spikes,plans,notes}/`.
const DOCS_LAYER: &str = "docs";

/// States from which a branch may be dropped.
const DROPPABLE: [&str; 6] = ["queued", "open", "building", "red", "fixing", "parked"];

/// States from which a branch may be parked, and to which a parked branch may resume.
const PARKABLE: [&str; 8] = [
    "queued",
    "open",
    "building",
    "gating",
    "green",
    "red",
    "reviewing",
    "fixing",
];

#[derive(Debug, PartialEq)]
pub enum EngineError {
    /// The branch may not move from `from` to `to`.
    IllegalTransition { from: String, to: String },
    /// `group_items` was given a shape it cannot split.
    InvalidGrouping(String),
}

impl fmt::Display for EngineError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            EngineError::IllegalTransition { from, to } => {
                write!(f, "illegal branch transition: {from} to {to}")
            }
            EngineError::InvalidGrouping(reason) => write!(f, "invalid grouping: {reason}"),
        }
    }
}

impl std::error::Error for EngineError {}

fn is_known_state(state: &str) -> bool {
    BRANCH_STATES.contains(&state) || state == "done"
}

/// True when a branch of `layer` may move from `from` to `to`.
///
/// `parked` resumes to any parkable state here; [`apply_transition`] narrows that to the state
/// recorded when the branch was parked. `done` exists only for the docs layer. Re-gating from
/// `red`, `green` and `reviewing` is allowed.
pub fn can_transition(layer: &str, from: &str, to: &str) -> bool {
    if !is_known_state(from) || !is_known_state(to) {
        return false;
    }
    let docs = layer == DOCS_LAYER;
    match (from, to) {
        ("merged" | "dropped" | "done", _) => false,
        (_, "done") => docs && from == "building",
        (_, "merged") => !docs && from == "green",
        (_, "dropped") => DROPPABLE.contains(&from),
        (_, "parked") => PARKABLE.contains(&from),
        ("parked", _) => PARKABLE.contains(&to),
        ("queued", "open") | ("open", "building") => true,
        ("queued", "building") => docs,
        ("building" | "fixing", "gating") => true,
        ("gating" | "building" | "fixing", "green" | "red") => true,
        ("red" | "green" | "reviewing", "gating" | "green" | "red") => from != to,
        ("red" | "green" | "reviewing", "fixing") => true,
        ("fixing", "reviewing") => true,
        ("green", "reviewing") => true,
        _ => false,
    }
}

/// Opens a `merged` branch again for a fix of what its merge broke. `merged` stays terminal for
/// [`apply_transition`]; only the area bisection goes back from it. The old merge is forgotten.
pub fn reopen_merged(branch: &mut Branch) -> Result<(), EngineError> {
    if branch.state != "merged" {
        return Err(EngineError::IllegalTransition {
            from: branch.state.clone(),
            to: "fixing".to_owned(),
        });
    }
    branch.extra.remove("merge_sha");
    branch.extra.remove("merged_at");
    branch.state = "fixing".to_owned();
    Ok(())
}

/// Moves `branch` to `to` when its layer allows it, and leaves it unchanged otherwise.
///
/// A parked branch whose `park` record carries a `prev_state` resumes only to that state (or is
/// dropped). Without such a record the plain [`can_transition`] table decides.
pub fn apply_transition(branch: &mut Branch, to: &str) -> Result<(), EngineError> {
    let mut allowed = can_transition(&branch.layer, &branch.state, to);
    if allowed && branch.state == "parked" && to != "dropped" {
        let prev = branch
            .park
            .as_ref()
            .and_then(|park| park.get("prev_state"))
            .and_then(|value| value.as_str());
        if let Some(prev) = prev {
            allowed = prev == to;
        }
    }
    if !allowed {
        return Err(EngineError::IllegalTransition {
            from: branch.state.clone(),
            to: to.to_owned(),
        });
    }
    // A hold belongs to the gate that set it: only parking and resuming carry it over.
    if to != "parked" && branch.state != "parked" {
        branch.extra.remove(super::inherited_wait::MARKER);
    }
    branch.state = to.to_owned();
    Ok(())
}

/// True when the branch's top-level node may close: `merged` or `dropped` for code, `done` or
/// `dropped` for docs.
pub fn branch_node_may_close(branch: &Branch) -> bool {
    if branch.layer == DOCS_LAYER {
        is_docs_terminal_state(&branch.state)
    } else {
        matches!(branch.state.as_str(), "merged" | "dropped")
    }
}

/// True while the branch still has work ahead, so a child node may attach to it.
pub fn may_attach_child(branch: &Branch) -> bool {
    matches!(
        branch.state.as_str(),
        "open" | "building" | "gating" | "red" | "green" | "reviewing" | "fixing"
    )
}

/// True when `parent` is parked BECAUSE it waits for `child` (its park record's `waits_for` names
/// the child by branch name or git branch): the child may attach under it, since that is the only
/// way the wait can end. A parent parked on a decision, a gate or another branch is not one.
pub fn parent_waits_for_child(manifest: &Manifest, parent: &str, child: &str) -> bool {
    let Some(target) = parked_wait_target(manifest, parent) else {
        return false;
    };
    target == child
        || manifest
            .branches
            .get(child)
            .and_then(|found| found.git_branch.as_deref())
            == Some(target)
}

/// The `waits_for` of `parent`'s park record while `parent` is parked, as written.
pub fn parked_wait_target<'a>(manifest: &'a Manifest, parent: &str) -> Option<&'a str> {
    let branch = manifest.branches.get(parent)?;
    if branch.state != "parked" {
        return None;
    }
    branch
        .park
        .as_ref()
        .and_then(|park| park.get(super::waits_for::PARK_KEY))
        .and_then(serde_json::Value::as_str)
}

/// The branch `parent`'s park record waits for, by manifest name or git branch.
pub fn parked_wait_branch<'a>(manifest: &'a Manifest, parent: &str) -> Option<&'a Branch> {
    let target = parked_wait_target(manifest, parent)?;
    manifest
        .branches
        .values()
        .find(|branch| branch.name == target || branch.git_branch.as_deref() == Some(target))
}

/// True when a parked `parent` may take `child`: the one rule every start path asks (the
/// `POST /branches` route, `branch_start`, `nesting` and the pending-start replay).
///
/// A parent parked waiting for this very child takes it ([`parent_waits_for_child`]). A parent
/// parked waiting for a child that is DEAD also takes a new one: the dead child can never end the
/// wait, and the replacement (started under a new name by the re-run parent node) is the only
/// thing that can. Without this a parent whose waited child leaked and died was refused every
/// replacement and could never unpark. The route retargets the park record's `waits_for` to the
/// replacement ([`retarget_wait`]), so every later check sees the exact match again.
///
/// The waited branch is dead when it is missing from the manifest, dropped, or when
/// `waited_node_alive` is false (its node closed or its run ended; async callers read that with
/// `waits_for::waited_node_alive`, pure callers pass `true` and judge by the manifest alone). A
/// merged waited branch is not dead: its landing resumes the parent. A parent waiting for a LIVE
/// branch other than `child`, or parked on a decision, still takes no child.
pub fn parent_takes_child(
    manifest: &Manifest,
    parent: &str,
    child: &str,
    waited_node_alive: bool,
) -> bool {
    if parent_waits_for_child(manifest, parent, child) {
        return true;
    }
    if parked_wait_target(manifest, parent).is_none() {
        return false;
    }
    match parked_wait_branch(manifest, parent) {
        None => true,
        Some(waited) => {
            waited.state == "dropped" || (waited.state != "merged" && !waited_node_alive)
        }
    }
}

/// Points `parent`'s park record at `child` when the parent takes `child` as the replacement of a
/// dead waited branch (see [`parent_takes_child`]). True when the record changed.
pub fn retarget_wait(manifest: &mut Manifest, parent: &str, child: &str) -> bool {
    if parked_wait_target(manifest, parent).is_none()
        || parent_waits_for_child(manifest, parent, child)
    {
        return false;
    }
    let Some(park) = manifest
        .branches
        .get_mut(parent)
        .and_then(|branch| branch.park.as_mut())
        .and_then(serde_json::Value::as_object_mut)
    else {
        return false;
    };
    park.insert(
        super::waits_for::PARK_KEY.to_owned(),
        serde_json::Value::String(child.to_owned()),
    );
    true
}

/// Only a code branch gets a worktree; a docs branch writes its files under `<state_dir>` in place.
pub fn needs_worktree(branch: &Branch) -> bool {
    branch.layer != DOCS_LAYER
}

/// The first branch (in name order) that still holds paths overlapping `paths`.
///
/// `merged`, `dropped` and a `done` docs branch release their paths; a parked branch and every
/// other state still hold them. The new branch's own base chain is also exempt; this signature
/// has no base, so the caller filters that chain.
pub fn overlapping_branch(manifest: &Manifest, paths: &[String]) -> Option<String> {
    manifest
        .branches
        .iter()
        .find(|(_, branch)| {
            !matches!(branch.state.as_str(), "merged" | "dropped" | "done")
                && sets_overlap(&branch.paths, paths).is_some()
        })
        .map(|(name, _)| name.clone())
}

/// A balanced split of item indices into sub-orchestrator children.
#[derive(Debug, PartialEq)]
pub enum Group {
    Items(Vec<usize>),
    Children(Vec<Group>),
}

/// Splits `items` into a balanced tree of at most
/// `max_width` children per node and at most `max_depth` levels.
pub fn group_items(items: usize, max_width: usize, max_depth: usize) -> Result<Group, EngineError> {
    if items < 1 {
        return Err(EngineError::InvalidGrouping(format!(
            "items must be at least 1, got {items}"
        )));
    }
    if max_width < 2 {
        return Err(EngineError::InvalidGrouping(format!(
            "max width must be at least 2, got {max_width}"
        )));
    }
    let depth = u32::try_from(max_depth).unwrap_or(u32::MAX);
    if max_depth < 1 || items > max_width.saturating_pow(depth) {
        return Err(EngineError::InvalidGrouping(format!(
            "{items} items do not fit in {max_depth} level(s) of width {max_width}"
        )));
    }
    Ok(split_adaptive(0, items, max_width, max_depth))
}

fn split_adaptive(start: usize, len: usize, width: usize, max_levels: usize) -> Group {
    if len <= width {
        return Group::Items((start..start + len).collect());
    }
    let mut levels: u32 = 2;
    while width.saturating_pow(levels) < len {
        levels += 1;
    }
    let levels = usize::try_from(levels)
        .unwrap_or(usize::MAX)
        .min(max_levels);
    split(start, len, width, levels)
}

fn split(start: usize, len: usize, width: usize, levels: usize) -> Group {
    if levels <= 1 {
        return Group::Items((start..start + len).collect());
    }
    let exponent = u32::try_from(levels - 1).unwrap_or(u32::MAX);
    let cap = width.saturating_pow(exponent);
    let count = width.min(len.div_ceil(cap));
    let (base, extra) = (len / count, len % count);
    let mut children = Vec::with_capacity(count);
    let mut offset = start;
    for i in 0..count {
        let size = base + usize::from(i < extra);
        children.push(split_adaptive(offset, size, width, levels - 1));
        offset += size;
    }
    Group::Children(children)
}

#[cfg(test)]
#[path = "lifecycle_acceptance_tests.rs"]
mod lifecycle_acceptance_tests;

#[cfg(test)]
mod tests {
    use std::ops::Range;

    use super::*;
    use crate::tree_job::model::{BRANCH_STATES, Branch, Manifest};

    #[test]
    fn only_a_merged_branch_is_reopened_and_its_merge_is_forgotten() {
        let mut branch = Branch::new("b1", &["core/src/a.rs".to_owned()], "backend", None);
        assert!(reopen_merged(&mut branch).is_err());
        branch.state = "merged".to_owned();
        branch.extra.insert("merge_sha".to_owned(), "abc".into());
        assert!(apply_transition(&mut branch, "fixing").is_err());
        reopen_merged(&mut branch).unwrap();
        assert_eq!(branch.state, "fixing");
        assert!(!branch.extra.contains_key("merge_sha"));
    }

    const CODE: &str = "core";
    const DOCS: &str = "docs";
    const DROPPABLE: [&str; 6] = ["queued", "open", "building", "red", "fixing", "parked"];
    const PARKABLE: [&str; 8] = [
        "queued",
        "open",
        "building",
        "gating",
        "green",
        "red",
        "reviewing",
        "fixing",
    ];

    fn branch_in(layer: &str, state: &str) -> Branch {
        let mut branch = Branch::new("b1", &["core/src/a.rs".to_owned()], layer, None);
        branch.state = state.to_owned();
        branch
    }

    fn manifest_with(holders: &[(&str, &str, &str, &[&str])]) -> Manifest {
        let mut manifest = Manifest::new("t1", "feat/tree", "Ship it", "C:/Projects/nucleos", &[]);
        for (name, layer, state, paths) in holders {
            let paths = strings(paths);
            let mut branch = Branch::new(name, &paths, layer, None);
            branch.state = (*state).to_owned();
            manifest.branches.insert((*name).to_owned(), branch);
        }
        manifest
    }

    fn strings(values: &[&str]) -> Vec<String> {
        values.iter().map(|value| (*value).to_owned()).collect()
    }

    fn items(range: Range<usize>) -> Group {
        Group::Items(range.collect())
    }

    /// Every state a transition may name: the manifest's states plus the docs-only `done`.
    fn every_state() -> Vec<&'static str> {
        let mut states = BRANCH_STATES.to_vec();
        states.push("done");
        states
    }

    fn assert_bad_grouping(items: usize, max_width: usize, max_depth: usize) {
        let result = group_items(items, max_width, max_depth);
        assert!(
            result.is_err(),
            "group_items({items}, {max_width}, {max_depth}) should be refused"
        );
        assert!(
            !matches!(result, Err(EngineError::IllegalTransition { .. })),
            "group_items({items}, {max_width}, {max_depth}) refused with a transition error"
        );
    }

    // --- transition table -------------------------------------------------------------------

    #[test]
    fn a_queued_branch_opens() {
        assert!(can_transition(CODE, "queued", "open"));
        assert!(can_transition(DOCS, "queued", "open"));
    }

    #[test]
    fn an_open_branch_starts_building() {
        assert!(can_transition(CODE, "open", "building"));
        assert!(can_transition(DOCS, "open", "building"));
    }

    #[test]
    fn only_a_docs_branch_goes_from_queued_straight_to_building() {
        assert!(can_transition(DOCS, "queued", "building"));
        assert!(!can_transition(CODE, "queued", "building"));
    }

    #[test]
    fn gate_results_lead_to_green_and_red() {
        // `gating` is never written: `building` and `fixing` go straight to the result, so both
        // the direct path and the path through `gating` are legal.
        for from in ["gating", "building", "fixing"] {
            assert!(can_transition(CODE, from, "green"), "{from} to green");
            assert!(can_transition(CODE, from, "red"), "{from} to red");
        }
        assert!(can_transition(CODE, "building", "gating"));
        assert!(can_transition(CODE, "fixing", "gating"));
    }

    #[test]
    fn a_queued_branch_has_nothing_to_gate() {
        assert!(!can_transition(CODE, "queued", "gating"));
        assert!(!can_transition(CODE, "queued", "green"));
        assert!(!can_transition(CODE, "queued", "red"));
    }

    #[test]
    fn a_red_or_reviewed_branch_goes_to_fixing_and_back() {
        for from in ["red", "green", "reviewing"] {
            assert!(can_transition(CODE, from, "fixing"), "{from} to fixing");
        }
        // A drop or defer of the last finding changes no code, so the state from before the fix
        // returns without a new gate.
        assert!(can_transition(CODE, "fixing", "green"));
        assert!(can_transition(CODE, "fixing", "reviewing"));
    }

    #[test]
    fn a_green_branch_can_enter_review() {
        assert!(can_transition(CODE, "green", "reviewing"));
    }

    #[test]
    fn only_a_green_code_branch_merges() {
        for from in every_state() {
            assert_eq!(
                can_transition(CODE, from, "merged"),
                from == "green",
                "{from} to merged"
            );
        }
    }

    #[test]
    fn a_droppable_branch_can_be_dropped_and_no_other() {
        for from in every_state() {
            assert_eq!(
                can_transition(CODE, from, "dropped"),
                DROPPABLE.contains(&from),
                "{from} to dropped"
            );
        }
    }

    #[test]
    fn a_live_branch_parks_and_resumes() {
        for state in PARKABLE {
            assert!(can_transition(CODE, state, "parked"), "{state} to parked");
            assert!(can_transition(CODE, "parked", state), "parked to {state}");
        }
    }

    #[test]
    fn merged_and_dropped_have_no_way_out() {
        for layer in [CODE, DOCS] {
            for from in ["merged", "dropped"] {
                for to in every_state() {
                    assert!(
                        !can_transition(layer, from, to),
                        "{layer}: {from} to {to} should be refused"
                    );
                }
            }
        }
    }

    #[test]
    fn an_unknown_state_is_refused_on_either_side() {
        for layer in [CODE, DOCS] {
            assert!(!can_transition(layer, "queued", "nonsense"));
            assert!(!can_transition(layer, "nonsense", "open"));
            assert!(!can_transition(layer, "nonsense", "dropped"));
            assert!(!can_transition(layer, "nonsense", "nonsense"));
            assert!(!can_transition(layer, "", "open"));
        }
    }

    // --- apply_transition -------------------------------------------------------------------

    #[test]
    fn apply_transition_moves_a_branch_on_a_legal_step() {
        let mut branch = branch_in(CODE, "queued");

        assert_eq!(apply_transition(&mut branch, "open"), Ok(()));

        assert_eq!(branch.state, "open");
    }

    #[test]
    fn apply_transition_uses_the_layer_of_the_branch() {
        let mut docs = branch_in(DOCS, "queued");
        assert_eq!(apply_transition(&mut docs, "building"), Ok(()));
        assert_eq!(docs.state, "building");

        let mut code = branch_in(CODE, "queued");
        assert!(apply_transition(&mut code, "building").is_err());
        assert_eq!(code.state, "queued");
    }

    #[test]
    fn apply_transition_refuses_and_leaves_the_branch_unchanged() {
        let mut branch = branch_in(CODE, "merged");
        let before = branch.clone();

        let refused = apply_transition(&mut branch, "building");

        assert_eq!(
            refused,
            Err(EngineError::IllegalTransition {
                from: "merged".to_owned(),
                to: "building".to_owned(),
            })
        );
        assert_eq!(branch, before);
    }

    // --- the life of a branch node ------------------------------------------------------

    #[test]
    fn a_code_branch_node_closes_on_merged_and_on_dropped_only() {
        for state in BRANCH_STATES {
            assert_eq!(
                branch_node_may_close(&branch_in(CODE, state)),
                state == "merged" || state == "dropped",
                "{state}"
            );
        }
    }

    #[test]
    fn a_child_attaches_while_a_branch_still_has_work_ahead() {
        for state in ["building", "red", "green", "reviewing", "fixing"] {
            assert!(may_attach_child(&branch_in(CODE, state)), "{state}");
        }
    }

    #[test]
    fn no_child_attaches_to_a_merged_or_dropped_branch() {
        for state in ["merged", "dropped"] {
            assert!(!may_attach_child(&branch_in(CODE, state)), "{state}");
        }
    }

    // --- docs branches ------------------------------------------------------------------

    #[test]
    fn only_a_code_branch_needs_a_worktree() {
        assert!(needs_worktree(&branch_in(CODE, "queued")));
        assert!(!needs_worktree(&branch_in(DOCS, "queued")));
    }

    #[test]
    fn a_docs_branch_never_merges() {
        for from in every_state() {
            assert!(!can_transition(DOCS, from, "merged"), "{from} to merged");
        }
    }

    #[test]
    fn a_docs_branch_ends_done_or_dropped() {
        assert!(can_transition(DOCS, "building", "done"));
        assert!(can_transition(DOCS, "building", "dropped"));
        assert!(can_transition(DOCS, "queued", "dropped"));
        for to in every_state() {
            assert!(!can_transition(DOCS, "done", to), "done to {to}");
        }
    }

    #[test]
    fn a_docs_branch_node_closes_on_done_and_on_dropped() {
        assert!(branch_node_may_close(&branch_in(DOCS, "done")));
        assert!(branch_node_may_close(&branch_in(DOCS, "dropped")));
        assert!(!branch_node_may_close(&branch_in(DOCS, "queued")));
        assert!(!branch_node_may_close(&branch_in(DOCS, "building")));
    }

    #[test]
    fn done_is_refused_for_a_non_docs_layer() {
        for layer in [CODE, "shell", "sidecar"] {
            for from in every_state() {
                assert!(
                    !can_transition(layer, from, "done"),
                    "{layer}: {from} to done"
                );
            }
        }
        let mut branch = branch_in(CODE, "building");
        assert_eq!(
            apply_transition(&mut branch, "done"),
            Err(EngineError::IllegalTransition {
                from: "building".to_owned(),
                to: "done".to_owned(),
            })
        );
        assert_eq!(branch.state, "building");
    }

    // --- path overlap -----------------------------------------------------------------------

    #[test]
    fn overlapping_branch_names_a_live_holder() {
        let manifest = manifest_with(&[("core", CODE, "building", &["core/src/**"])]);

        assert_eq!(
            overlapping_branch(&manifest, &strings(&["core/src/a.rs"])),
            Some("core".to_owned())
        );
    }

    #[test]
    fn overlapping_branch_is_none_for_disjoint_paths() {
        let manifest = manifest_with(&[("core", CODE, "building", &["core/src/**"])]);

        assert_eq!(overlapping_branch(&manifest, &strings(&["shell/**"])), None);
    }

    #[test]
    fn overlapping_branch_ignores_a_merged_or_dropped_holder() {
        for state in ["merged", "dropped"] {
            let manifest = manifest_with(&[("core", CODE, state, &["core/src/**"])]);

            assert_eq!(
                overlapping_branch(&manifest, &strings(&["core/src/a.rs"])),
                None,
                "{state}"
            );
        }
    }

    #[test]
    fn overlapping_branch_looks_past_a_finished_holder_to_a_live_one() {
        let manifest = manifest_with(&[
            ("a-merged", CODE, "merged", &["core/src/**"]),
            ("z-live", CODE, "red", &["core/src/**"]),
        ]);

        assert_eq!(
            overlapping_branch(&manifest, &strings(&["core/src/a.rs"])),
            Some("z-live".to_owned())
        );
    }

    #[test]
    fn a_parked_branch_still_holds_its_paths() {
        // Only `merged` and `dropped` release paths: a parked branch comes back to its paths.
        let manifest = manifest_with(&[("core", CODE, "parked", &["core/src/**"])]);

        assert_eq!(
            overlapping_branch(&manifest, &strings(&["core/src/a.rs"])),
            Some("core".to_owned())
        );
    }

    #[test]
    fn a_docs_branch_holds_its_paths_like_any_other() {
        let manifest = manifest_with(&[("spec", DOCS, "building", &["docs/specs/**"])]);

        assert_eq!(
            overlapping_branch(&manifest, &strings(&["docs/specs/a.md"])),
            Some("spec".to_owned())
        );
    }

    // --- grouping ----------------------------------------------------------------------

    #[test]
    fn eleven_items_of_width_six_split_into_two_children() {
        assert_eq!(
            group_items(11, 6, 3).unwrap(),
            Group::Children(vec![items(0..6), items(6..11)])
        );
    }

    #[test]
    fn items_within_the_width_fit_one_group() {
        assert_eq!(group_items(6, 6, 3).unwrap(), items(0..6));
        assert_eq!(group_items(1, 6, 3).unwrap(), items(0..1));
        assert_eq!(group_items(6, 6, 1).unwrap(), items(0..6));
    }

    #[test]
    fn eight_items_of_width_two_make_three_levels() {
        assert_eq!(
            group_items(8, 2, 3).unwrap(),
            Group::Children(vec![
                Group::Children(vec![items(0..2), items(2..4)]),
                Group::Children(vec![items(4..6), items(6..8)]),
            ])
        );
    }

    #[test]
    fn thirty_seven_items_of_width_six_use_as_few_children_as_each_level_allows() {
        assert_eq!(
            group_items(37, 6, 3).unwrap(),
            Group::Children(vec![
                Group::Children(vec![
                    items(0..5),
                    items(5..10),
                    items(10..15),
                    items(15..19)
                ]),
                Group::Children(vec![items(19..25), items(25..31), items(31..37)]),
            ])
        );
    }

    #[test]
    fn items_exactly_at_capacity_fill_every_child() {
        assert_eq!(
            group_items(36, 6, 2).unwrap(),
            Group::Children(vec![
                items(0..6),
                items(6..12),
                items(12..18),
                items(18..24),
                items(24..30),
                items(30..36),
            ])
        );
    }

    #[test]
    fn items_above_capacity_are_refused() {
        assert_bad_grouping(37, 6, 2);
        assert_bad_grouping(7, 6, 1);
        assert_bad_grouping(217, 6, 3);
    }

    #[test]
    fn zero_items_are_refused() {
        assert_bad_grouping(0, 6, 3);
    }

    #[test]
    fn a_width_below_two_is_refused() {
        assert_bad_grouping(1, 1, 3);
        assert_bad_grouping(1, 0, 3);
    }

    #[test]
    fn a_depth_of_zero_is_refused() {
        assert_bad_grouping(1, 6, 0);
    }

    #[test]
    fn a_capacity_beyond_usize_does_not_panic() {
        // The width-to-the-power-of-depth capacity is unbounded, so it must not overflow.
        assert_eq!(group_items(3, 1000, 100).unwrap(), items(0..3));
    }

    /// A tree whose `ledger` is parked waiting for its child `ledger-store-3` in `waited_state`.
    fn parked_on_child(waited_state: &str) -> Manifest {
        let mut manifest = manifest_with(&[
            ("ledger", CODE, "parked", &["core/src/ledger/"]),
            (
                "ledger-store-3",
                CODE,
                waited_state,
                &["core/src/ledger/store.rs"],
            ),
        ]);
        let ledger = manifest.branches.get_mut("ledger").unwrap();
        ledger.park = Some(serde_json::json!({
            "prev_state": "building",
            "waits_for": "ledger-store-3",
        }));
        manifest.branches.get_mut("ledger-store-3").unwrap().parent = Some("ledger".to_owned());
        manifest
    }

    fn waits_for(manifest: &Manifest, parent: &str) -> Option<String> {
        parked_wait_target(manifest, parent).map(str::to_owned)
    }

    #[test]
    fn a_parked_parent_still_takes_the_exact_child_it_waits_for() {
        let manifest = parked_on_child("building");
        assert!(parent_waits_for_child(
            &manifest,
            "ledger",
            "ledger-store-3"
        ));
        assert!(parent_takes_child(
            &manifest,
            "ledger",
            "ledger-store-3",
            true
        ));
        let mut retargeted = manifest.clone();
        assert!(!retarget_wait(&mut retargeted, "ledger", "ledger-store-3"));
        assert_eq!(
            waits_for(&retargeted, "ledger").as_deref(),
            Some("ledger-store-3")
        );
    }

    #[test]
    fn a_parked_parent_waiting_for_a_dead_child_takes_a_replacement_and_waits_for_it() {
        // Dropped in the manifest, or still `building`/`open` with a dead node.
        for (state, node_alive) in [("dropped", true), ("building", false), ("open", false)] {
            let mut manifest = parked_on_child(state);
            assert!(
                parent_takes_child(&manifest, "ledger", "ledger-store", node_alive),
                "waited child {state} (node alive: {node_alive}) should let a replacement in"
            );
            assert!(retarget_wait(&mut manifest, "ledger", "ledger-store"));
            assert_eq!(
                waits_for(&manifest, "ledger").as_deref(),
                Some("ledger-store")
            );
            assert_eq!(
                manifest.branches["ledger"].park.as_ref().unwrap()["prev_state"],
                "building"
            );
            assert!(parent_waits_for_child(&manifest, "ledger", "ledger-store"));
        }
        // Missing from the manifest altogether.
        let mut manifest = parked_on_child("building");
        manifest.branches.remove("ledger-store-3");
        assert!(parent_takes_child(
            &manifest,
            "ledger",
            "ledger-scan-4",
            true
        ));
    }

    #[test]
    fn a_parked_parent_waiting_for_a_live_child_refuses_an_unrelated_one() {
        let manifest = parked_on_child("building");
        assert!(!parent_takes_child(
            &manifest,
            "ledger",
            "ledger-other",
            true
        ));
        // A merged waited child is not dead: its landing resumes the parent.
        let merged = parked_on_child("merged");
        assert!(!parent_takes_child(
            &merged,
            "ledger",
            "ledger-other",
            false
        ));
        // A parent parked with no `waits_for` (on a decision) takes no child either.
        let mut on_decision = parked_on_child("dropped");
        on_decision.branches.get_mut("ledger").unwrap().park =
            Some(serde_json::json!({"prev_state": "building", "decision_id": 7}));
        assert!(!parent_takes_child(
            &on_decision,
            "ledger",
            "ledger-other",
            false
        ));
        assert!(!retarget_wait(&mut on_decision, "ledger", "ledger-other"));
    }
}
