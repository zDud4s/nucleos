//! Which gate a branch of a tree gets, by its place in the tree.

use crate::tree_job::model::Manifest;
use crate::tree_job::root::ROOT_BRANCH;
use crate::tree_job::slots::normalize_root;
use crate::tree_job::store;

/// The gate a branch gets.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum GateRole {
    /// A leaf under an orchestrator branch: compiles and tests only what its diff touches.
    LightLeaf,
    /// A non-root branch with child branches.
    AreaFull,
    /// The root, a branch directly under it, and any branch the manifest does not know.
    Default,
}

/// The role of `branch`, from the parents the manifest records.
pub(super) fn gate_role(manifest: &Manifest, branch: &str) -> GateRole {
    let Some(entry) = manifest.branches.get(branch) else {
        return GateRole::Default;
    };
    if branch == ROOT_BRANCH {
        return GateRole::Default;
    }
    if manifest
        .branches
        .values()
        .any(|other| other.parent.as_deref() == Some(branch))
    {
        return GateRole::AreaFull;
    }
    match entry.parent.as_deref() {
        Some(parent) if parent != ROOT_BRANCH && manifest.branches.contains_key(parent) => {
            GateRole::LightLeaf
        }
        _ => GateRole::Default,
    }
}

/// Whether `worktree` is the checkout of a light leaf of a live tree. Read from the store, so it
/// holds across a restart. Fails closed (`false`, the full gate) on a storage error.
pub(crate) async fn light_worktree(pool: &sqlx::SqlitePool, worktree: &str) -> bool {
    let wanted = normalize_root(worktree);
    let Ok(jobs) = store::list_non_terminal(pool).await else {
        return false;
    };
    jobs.iter().any(|job| {
        job.manifest.branches.iter().any(|(name, branch)| {
            branch
                .worktree
                .as_deref()
                .is_some_and(|path| normalize_root(path) == wanted)
                && gate_role(&job.manifest, name) == GateRole::LightLeaf
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tree_job::model::Branch;

    fn manifest(branches: &[(&str, Option<&str>)]) -> Manifest {
        let mut manifest = Manifest::new("t", "feat/t", "goal", "C:/p", &[]);
        for (name, parent) in branches {
            let mut branch = Branch::new(name, &[], "backend", None);
            branch.parent = parent.map(str::to_owned);
            manifest.branches.insert((*name).to_owned(), branch);
        }
        manifest
    }

    #[test]
    fn the_role_follows_the_place_in_the_tree() {
        let tree = manifest(&[
            (ROOT_BRANCH, None),
            ("area", Some(ROOT_BRANCH)),
            ("leaf", Some("area")),
            ("sub", Some("area")),
            ("deep", Some("sub")),
            ("lone", Some(ROOT_BRANCH)),
            ("flat", None),
        ]);
        for (branch, role) in [
            (ROOT_BRANCH, GateRole::Default),
            ("area", GateRole::AreaFull),
            ("sub", GateRole::AreaFull),
            ("leaf", GateRole::LightLeaf),
            ("deep", GateRole::LightLeaf),
            ("lone", GateRole::Default),
            ("flat", GateRole::Default),
            ("unknown", GateRole::Default),
        ] {
            assert_eq!(gate_role(&tree, branch), role, "{branch}");
        }
    }
}
