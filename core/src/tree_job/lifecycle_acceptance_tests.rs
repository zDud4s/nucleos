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
