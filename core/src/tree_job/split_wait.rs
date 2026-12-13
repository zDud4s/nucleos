//! A branch's top node that split its work waits for its children (ticket #787).
//!
//! A child is a branch whose `parent` names the branch, or a start still queued under
//! `manifest.extra["pending_starts"]` with that `parent` (a start a slot or the disk kept out of
//! the tree has no branch yet). `close` records a `split` report of a held top node only when it
//! has a child. While a child is unsettled or still pending, the driver keeps the branch waiting,
//! with no rescue and no owner question, and `wrap` does not relaunch a node whose run died without
//! a report, nor one that reported `handoff` (ticket #796): nothing is started or counted until the
//! children settle. An interrupted run (account limit, weekly quota, transient API error,
//! watchdog) is still relaunched.

use serde_json::Value;

use super::model::Manifest;
use super::nesting;

/// True when a start queued under `pending_starts` names `branch` as its parent.
pub(super) fn has_pending_child(manifest: &Manifest, branch: &str) -> bool {
    manifest
        .extra
        .get("pending_starts")
        .and_then(Value::as_object)
        .is_some_and(|pending| {
            pending
                .values()
                .any(|record| record["parent"].as_str() == Some(branch))
        })
}

/// True when `branch` has any child: a branch under it in any state, or a pending start.
pub(super) fn has_children(manifest: &Manifest, branch: &str) -> bool {
    !nesting::children(manifest, branch).is_empty() || has_pending_child(manifest, branch)
}

/// True while `branch` must wait for its children: one is not merged or dropped, or a start under
/// it is still pending.
pub(super) fn waits_for_children(manifest: &Manifest, branch: &str) -> bool {
    !nesting::children_settled(manifest, branch) || has_pending_child(manifest, branch)
}

#[cfg(test)]
mod tests {
    use super::*;

    use serde_json::json;

    use crate::tree_job::model::Branch;

    fn manifest(kids: &[(&str, &str)], pending_parent: Option<&str>) -> Manifest {
        let mut manifest = Manifest::new("t", "feature", "goal", "C:/repo", &[]);
        manifest
            .branches
            .insert("top".to_owned(), Branch::new("top", &[], "code", None));
        for (name, state) in kids {
            let mut kid = Branch::new(name, &[], "code", None);
            kid.parent = Some("top".to_owned());
            kid.state = (*state).to_owned();
            manifest.branches.insert((*name).to_owned(), kid);
        }
        if let Some(parent) = pending_parent {
            manifest.extra.insert(
                "pending_starts".to_owned(),
                json!({ "kid-queued": { "caller": "n", "parent": parent } }),
            );
        }
        manifest
    }

    #[test]
    fn a_branch_with_no_child_has_none_and_does_not_wait() {
        let m = manifest(&[], None);
        assert!(!has_children(&m, "top"));
        assert!(!waits_for_children(&m, "top"));
    }

    #[test]
    fn a_child_pending_a_slot_counts_and_holds_the_branch() {
        let m = manifest(&[], Some("top"));
        assert!(has_pending_child(&m, "top"));
        assert!(has_children(&m, "top"));
        assert!(waits_for_children(&m, "top"));
    }

    #[test]
    fn a_pending_start_under_another_parent_does_not_count() {
        let m = manifest(&[], Some("other"));
        assert!(!has_children(&m, "top"));
        assert!(!waits_for_children(&m, "top"));
    }

    #[test]
    fn a_building_child_holds_the_branch_and_settled_children_release_it() {
        let building = manifest(&[("kid", "building")], None);
        assert!(has_children(&building, "top"));
        assert!(waits_for_children(&building, "top"));

        let settled = manifest(&[("a", "merged"), ("b", "dropped")], None);
        assert!(has_children(&settled, "top"));
        assert!(!waits_for_children(&settled, "top"));
    }
}
