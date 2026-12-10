//! A resolved graph frozen with its bundle hash, and the "running version differs" report.
use std::collections::BTreeMap;

use super::graph_of;
use crate::workflows::effective::{RunningVersion, freeze, running_vs_installed};
use crate::workflows::{NodeOverlay, Pin};

fn pin(name: &str, version: &str, hash: &str) -> Pin {
    Pin {
        name: name.to_string(),
        version: version.to_string(),
        origin: format!("library:{name}"),
        hash: hash.to_string(),
        ejected_at: None,
        path: None,
        nodes: BTreeMap::new(),
    }
}

fn frozen() -> crate::workflows::effective::Frozen {
    let graph = graph_of("nodes:\n  - {id: t, type: command, command: pytest}\n");
    let overlay: BTreeMap<String, NodeOverlay> = [(
        "t".to_string(),
        NodeOverlay {
            command: Some("pytest -x".to_string()),
            ..NodeOverlay::default()
        },
    )]
    .into();
    freeze(&graph, &overlay, "flow", "1.0.0", "sha256:aa")
}

#[test]
fn a_frozen_graph_carries_the_overlay_and_the_bundle_hash() {
    let frozen = frozen();
    assert_eq!(frozen.bundle_ref, "flow/1.0.0");
    assert_eq!(frozen.bundle_hash, "sha256:aa");
    assert_eq!(
        frozen.effective.node("t").unwrap().command.as_deref(),
        Some("pytest -x")
    );
}

#[test]
fn the_same_version_and_hash_report_no_difference() {
    assert_eq!(
        running_vs_installed(&frozen(), Some(&pin("flow", "1.0.0", "sha256:aa"))),
        RunningVersion::Same
    );
}

#[test]
fn a_newer_installed_version_is_reported() {
    assert_eq!(
        running_vs_installed(&frozen(), Some(&pin("flow", "1.1.0", "sha256:bb"))),
        RunningVersion::VersionDiffers {
            running: "flow/1.0.0".to_string(),
            installed: "flow/1.1.0".to_string(),
        }
    );
}

#[test]
fn an_edited_directory_under_the_same_version_is_reported() {
    assert_eq!(
        running_vs_installed(&frozen(), Some(&pin("flow", "1.0.0", "sha256:cc"))),
        RunningVersion::HashDiffers {
            running_hash: "sha256:aa".to_string(),
            installed_hash: "sha256:cc".to_string(),
        }
    );
}

#[test]
fn an_uninstalled_workflow_is_reported() {
    assert_eq!(
        running_vs_installed(&frozen(), None),
        RunningVersion::NotInstalled
    );
}
