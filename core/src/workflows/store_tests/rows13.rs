//! The rows of spec §13 that are distinctions rather than features, one test each:
//! disabled-by-shadow vs disabled-by-project, and newer-exists vs drifted vs ejected.
use std::collections::{BTreeMap, BTreeSet};

use super::{graph_of, shelf};
use crate::workflows::effective::{disabled_causes, effective};
use crate::workflows::walk::Disabled;
use crate::workflows::{NodeOverlay, Standing, install, installed, library, read_bundle};

const PID: &str = "wf-store-rows13";

/* --------------------------------------- disabled by shadow vs by project -- */

fn two_nodes() -> crate::workflows::graph::Graph {
    graph_of(
        "nodes:\n  \
         - {id: a, type: command, command: x}\n  \
         - {id: b, type: command, command: y}\n  \
         - {id: c, type: command, command: z}\n",
    )
}

fn off() -> NodeOverlay {
    NodeOverlay {
        disabled: Some(true),
        ..NodeOverlay::default()
    }
}

#[test]
fn disabled_by_the_mode_and_by_the_project_are_told_apart() {
    let overlay: BTreeMap<String, NodeOverlay> = [("a".to_string(), off())].into();
    let painted = effective(&two_nodes(), &overlay);
    let shadow: BTreeSet<String> = ["b".to_string()].into();

    let causes = disabled_causes(&painted, &shadow);
    assert_eq!(causes.get("a"), Some(&Disabled::Project));
    assert_eq!(causes.get("b"), Some(&Disabled::Shadow));
    assert_eq!(causes.get("c"), None);
}

#[test]
fn a_node_in_both_reads_as_the_projects() {
    let overlay: BTreeMap<String, NodeOverlay> = [("a".to_string(), off())].into();
    let painted = effective(&two_nodes(), &overlay);
    let shadow: BTreeSet<String> = ["a".to_string()].into();

    assert_eq!(
        disabled_causes(&painted, &shadow).get("a"),
        Some(&Disabled::Project),
        "the project's choice outlives a change of mode"
    );
}

/* ----------------------------- newer exists vs drifted vs ejected (§6.1) -- */

#[tokio::test]
async fn a_newer_version_is_an_offer_and_not_drift() {
    let _home = crate::project::rules::testing::Home::new();
    let pool = crate::testdb::fresh_pool().await;
    let temp = tempfile::tempdir().unwrap();
    let project = temp.path().join("project");
    std::fs::create_dir_all(&project).unwrap();
    let root = shelf(
        &temp.path().join("lib"),
        "flow",
        "1.0.0",
        &[("g.yaml", "a")],
    );
    install(&pool, PID, &pinned(&root, "flow", "1.0.0"))
        .await
        .unwrap();
    shelf(&root, "flow", "1.1.0", &[("g.yaml", "b")]);

    let row = &installed(&project, PID, &root).unwrap()[0];
    assert_eq!(row.standing, Standing::Referenced);
    assert_eq!(row.update_available.as_deref(), Some("1.1.0"));
    assert_eq!(row.version, "1.0.0", "an offer never moves the pin");
}

#[tokio::test]
async fn an_edited_origin_is_drift_with_no_update_on_offer() {
    let _home = crate::project::rules::testing::Home::new();
    let pool = crate::testdb::fresh_pool().await;
    let temp = tempfile::tempdir().unwrap();
    let project = temp.path().join("project");
    std::fs::create_dir_all(&project).unwrap();
    let root = shelf(
        &temp.path().join("lib"),
        "flow",
        "1.0.0",
        &[("g.yaml", "a")],
    );
    install(&pool, PID, &pinned(&root, "flow", "1.0.0"))
        .await
        .unwrap();

    std::fs::write(root.join("flow/1.0.0/g.yaml"), "edited").unwrap();

    let row = &installed(&project, PID, &root).unwrap()[0];
    assert_eq!(row.standing, Standing::Drifted);
    assert_eq!(row.update_available, None);
    assert_ne!(row.origin_hash.as_deref(), Some(row.hash.as_str()));
}

#[tokio::test]
async fn an_own_copy_is_ejected_whatever_the_library_does() {
    let _home = crate::project::rules::testing::Home::new();
    let pool = crate::testdb::fresh_pool().await;
    let temp = tempfile::tempdir().unwrap();
    let project = temp.path().join("project");
    let root = shelf(
        &temp.path().join("lib"),
        "flow",
        "1.0.0",
        &[("g.yaml", "a")],
    );
    install(&pool, PID, &pinned(&root, "flow", "1.0.0"))
        .await
        .unwrap();

    // The project's own copy, where an eject puts it, and a newer version in the library.
    let own = project.join(".nucleos").join("workflows").join("flow");
    std::fs::create_dir_all(&own).unwrap();
    std::fs::write(own.join("bundle.yaml"), "description: mine\n").unwrap();
    shelf(&root, "flow", "1.1.0", &[("g.yaml", "b")]);

    let row = &installed(&project, PID, &root).unwrap()[0];
    assert_eq!(row.standing, Standing::Ejected);
    assert!(row.local_hash.is_some());
    assert_eq!(
        row.update_available.as_deref(),
        Some("1.1.0"),
        "the offer is reported beside the standing, not folded into it"
    );
    assert_eq!(library(&root).unwrap().len(), 2);
}

fn pinned(root: &std::path::Path, name: &str, version: &str) -> crate::workflows::Bundle {
    read_bundle(&root.join(name).join(version), name, version)
        .unwrap()
        .unwrap()
}
