//! An area is gated once, in full, after its children merged into it. So the merge of a child into
//! its area's branch is not gated on its own: the child already ran its own gate, and the area's
//! gate measures the merged result before any of it reaches a parent.

use crate::tree_job::gate_role::{GateRole, gate_role};
use crate::tree_job::model::Manifest;
use crate::tree_job::store;

/// Whether merging `source` into `target` (git branch names) puts a child of an area into that
/// area. Never for a docs area, which is not gated, so nothing would measure the merge later.
fn child_into_area(manifest: &Manifest, source: &str, target: &str) -> bool {
    manifest.branches.iter().any(|(name, area)| {
        area.git_branch.as_deref() == Some(target)
            && area.layer != "docs"
            && gate_role(manifest, name) == GateRole::AreaFull
            && manifest.branches.values().any(|child| {
                child.parent.as_deref() == Some(name.as_str())
                    && child.git_branch.as_deref() == Some(source)
            })
    })
}

/// [`child_into_area`] over the live trees of `project_id`. Read from the store, so it holds across
/// a restart. Fails closed (`false`, the merge is gated) on a storage error.
pub(crate) async fn merges_child_into_area(
    pool: &sqlx::SqlitePool,
    project_id: &str,
    source: &str,
    target: &str,
) -> bool {
    let Ok(jobs) = store::list_non_terminal(pool).await else {
        return false;
    };
    jobs.iter().any(|job| {
        job.project_id.as_deref() == Some(project_id)
            && child_into_area(&job.manifest, source, target)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tree_job::model::Branch;
    use crate::tree_job::root::ROOT_BRANCH;

    fn four_leaf_area(layer: &str) -> Manifest {
        let mut manifest = Manifest::new("t", "feat/t", "goal", "C:/p", &[]);
        let branches = [
            (ROOT_BRANCH, None),
            ("area", Some(ROOT_BRANCH)),
            ("one", Some("area")),
            ("two", Some("area")),
            ("three", Some("area")),
            ("four", Some("area")),
            ("lone", Some(ROOT_BRANCH)),
        ];
        for (name, parent) in branches {
            let mut branch = Branch::new(name, &[], "backend", None);
            branch.parent = parent.map(str::to_owned);
            branch.git_branch = Some(format!("tree/t/{name}"));
            if name == "area" {
                branch.layer = layer.to_owned();
            }
            manifest.branches.insert(name.to_owned(), branch);
        }
        manifest
    }

    #[test]
    fn only_the_merge_of_a_child_into_its_area_skips_the_merge_gate() {
        let tree = four_leaf_area("backend");
        for leaf in ["one", "two", "three", "four"] {
            assert!(child_into_area(
                &tree,
                &format!("tree/t/{leaf}"),
                "tree/t/area"
            ));
        }
        for (source, target) in [
            ("tree/t/area", "tree/t/root"),
            ("tree/t/lone", "tree/t/root"),
            ("feat/t", "tree/t/area"),
            ("tree/t/lone", "tree/t/area"),
            ("tree/t/one", "feat/t"),
        ] {
            assert!(
                !child_into_area(&tree, source, target),
                "{source} -> {target}"
            );
        }
    }

    #[test]
    fn a_docs_area_keeps_its_merge_gates() {
        let tree = four_leaf_area("docs");
        assert!(!child_into_area(&tree, "tree/t/one", "tree/t/area"));
    }
}
