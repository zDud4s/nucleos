//! Test-only: acceptance of the root's resume (phase 2 spec §2 L6-L9, R3) over the daemon's own
//! store: a root that comes back after a restart finds the owner's dirty files recorded and every
//! branch exactly as it left it, and a top-level branch node closes only when its branch merges.

use crate::tree_job::engine::{apply_transition, branch_node_may_close, may_attach_child};
use crate::tree_job::model::{Branch, Manifest};
use crate::tree_job::store::{self, TreeJob};

const CREATED: &str = "2026-11-27T10:00:00+00:00";

fn job_with_dirty_owner_files() -> TreeJob {
    let dirty = vec!["shell/package.json".to_owned(), "notes.txt".to_owned()];
    let mut manifest = Manifest::new(
        "job-l6",
        "feat/tree",
        "Ship it",
        "C:/Projects/nucleos",
        &dirty,
    );
    for (name, state) in [
        ("a", "building"),
        ("b", "green"),
        ("c", "parked"),
        ("d", "merged"),
    ] {
        let mut branch = Branch::new(name, &[format!("core/src/{name}.rs")], "core", None);
        branch.state = state.to_owned();
        manifest.branches.insert(name.to_owned(), branch);
    }
    TreeJob {
        id: "job-l6".to_owned(),
        root_node_id: "job-l6-root".to_owned(),
        project_id: Some("project-1".to_owned()),
        feature_branch: Some("feat/tree".to_owned()),
        goal: "Ship it".to_owned(),
        state: "open".to_owned(),
        manifest,
        contract: Some("the contract".to_owned()),
        created_at: CREATED.to_owned(),
        updated_at: CREATED.to_owned(),
    }
}

/// L6-L9: after a restart the job resumes from the stored state, lists the owner's dirty files and
/// does not touch a single branch.
#[tokio::test]
async fn a_resumed_root_keeps_the_dirty_owner_files_and_leaves_every_branch_alone() {
    let pool = crate::testdb::fresh_pool().await;
    let job = job_with_dirty_owner_files();
    store::save(&pool, &job).await.unwrap();

    let resumed = store::resume_all(&pool).await.unwrap();
    let again = store::resume_all(&pool).await.unwrap();

    assert_eq!(resumed.jobs, ["job-l6"]);
    assert_eq!(again.jobs, resumed.jobs);
    let reloaded = store::load(&pool, "job-l6").await.unwrap().unwrap();
    assert_eq!(
        reloaded.manifest.dirty_owner_files,
        ["shell/package.json", "notes.txt"]
    );
    assert_eq!(reloaded.manifest.branches, job.manifest.branches);
    assert_eq!(reloaded, job);
}

/// R3: a top-level branch node stays open through every live state, `green` included, and closes
/// at `merged`; the second wave and a correction tree can hang under it until then.
#[test]
fn a_top_level_branch_node_closes_only_at_merged_and_takes_children_until_then() {
    let mut branch = Branch::new("a", &["core/src/a.rs".to_owned()], "core", None);
    for state in ["open", "building", "gating", "green"] {
        branch.state = state.to_owned();
        assert!(!branch_node_may_close(&branch), "{state}");
        assert!(may_attach_child(&branch), "{state}");
    }
    branch.state = "green".to_owned();
    apply_transition(&mut branch, "merged").unwrap();
    assert!(branch_node_may_close(&branch));
    assert!(!may_attach_child(&branch));
}

/// Every leaf group of a grouping, in order.
fn leaves(group: &crate::tree_job::engine::Group, out: &mut Vec<Vec<usize>>) {
    match group {
        crate::tree_job::engine::Group::Items(items) => out.push(items.clone()),
        crate::tree_job::engine::Group::Children(children) => {
            for child in children {
                leaves(child, out);
            }
        }
    }
}

/// R3: past `max_width` items the daemon splits into sub-orchestrators, none wider than the cap,
/// and every item lands in exactly one of them.
#[test]
fn items_beyond_max_width_split_into_groups_that_cover_each_item_once() {
    use crate::tree_job::engine::group_items;
    let group = group_items(11, 4, 3).unwrap();
    let mut found = Vec::new();
    leaves(&group, &mut found);
    assert!(found.len() > 1);
    assert!(found.iter().all(|leaf| !leaf.is_empty() && leaf.len() <= 4));
    let mut all: Vec<usize> = found.into_iter().flatten().collect();
    all.sort_unstable();
    assert_eq!(all, (0..11).collect::<Vec<_>>());
}

/// R5: the closed list runs, with the branch's own `CARGO_TARGET_DIR`; anything else parks with a
/// decision request.
#[test]
fn only_the_closed_command_list_runs_and_the_rest_parks_with_a_decision() {
    use crate::tree_job::commands::{heavy_invocation, validate};
    use std::path::Path;
    let globs = vec!["core/**".to_owned()];
    for ok in [
        "cargo test -p nucleos-core",
        "cargo check -p nucleos-core",
        "cargo clippy -p nucleos-core",
    ] {
        assert!(validate(ok, &globs).is_ok(), "{ok}");
    }
    for bad in [
        "cargo test --workspace",
        "rm -rf core",
        "go test ./sidecars/telegram/...",
    ] {
        match validate(bad, &globs) {
            Ok(_) => panic!("{bad} must park"),
            Err(parked) => assert!(!parked.needs.trim().is_empty(), "{bad}"),
        }
    }
    let mut branch = Branch::new("a", &globs, "core", None);
    branch.worktree = Some("C:/trees/a".to_owned());
    branch.target_dir = Some("C:/targets/a".to_owned());
    let allowed = match validate("cargo test -p nucleos-core", &globs) {
        Ok(allowed) => allowed,
        Err(parked) => panic!("parked: {}", parked.needs),
    };
    let heavy = Path::new("C:/n/scripts/heavy.py");
    let invocation = match heavy_invocation(&allowed, &branch, "job-1", heavy) {
        Ok(invocation) => invocation,
        Err(parked) => panic!("parked: {}", parked.needs),
    };
    assert!(
        invocation
            .env
            .iter()
            .any(|(key, value)| key == "CARGO_TARGET_DIR" && value == "C:/targets/a")
    );
}

/// R6: a docs branch needs no worktree, costs nothing, never merges and ends `done` or `dropped`.
#[test]
fn a_docs_branch_has_no_worktree_no_cost_and_ends_done_or_dropped() {
    use crate::tree_job::budget::layer_cost_gb;
    use crate::tree_job::docs_paths::{docs_branch_merges, docs_branch_needs_worktree};
    use crate::tree_job::engine::needs_worktree;
    let mut docs = Branch::new("d", &["notes/a.md".to_owned()], "docs", None);
    assert!(!needs_worktree(&docs));
    assert!(!docs_branch_needs_worktree());
    assert!(!docs_branch_merges());
    let manifest = Manifest::new("j", "f", "g", "r", &[]);
    assert_eq!(layer_cost_gb(&manifest, "docs"), 0.0);
    for (state, closes) in [
        ("done", true),
        ("dropped", true),
        ("merged", false),
        ("green", false),
    ] {
        docs.state = state.to_owned();
        assert_eq!(branch_node_may_close(&docs), closes, "{state}");
    }
    assert!(needs_worktree(&Branch::new("c", &[], "core", None)));
}

/// R11: after the first measurement the layer's cost replaces the 8 GB seed.
#[test]
fn a_measured_layer_cost_replaces_the_seed() {
    use crate::tree_job::budget::{layer_cost_gb, record_measured_cost};
    let mut manifest = Manifest::new("j", "f", "g", "r", &[]);
    assert_eq!(layer_cost_gb(&manifest, "core"), 8.0);
    assert_eq!(
        record_measured_cost(&mut manifest, "core", 3.456),
        Some(3.46)
    );
    assert_eq!(layer_cost_gb(&manifest, "core"), 3.46);
    assert_eq!(layer_cost_gb(&manifest, "go"), 8.0);
    assert_eq!(record_measured_cost(&mut manifest, "core", 9.0), None);
    assert_eq!(layer_cost_gb(&manifest, "core"), 3.46);
}
