//! Publishing is append-only (spec 7.1, 7.2).
use std::cmp::Ordering;

use super::shelf;
use crate::workflows::{Refused, compare_versions, library, publish};

#[test]
fn publishing_over_an_existing_version_is_refused() {
    let temp = tempfile::tempdir().unwrap();
    let source = shelf(
        &temp.path().join("src"),
        "flow",
        "x",
        &[("graph.yaml", "nodes: []\n")],
    );
    let library_root = temp.path().join("lib");
    let source_dir = source.join("flow").join("x");

    publish(&library_root, &source_dir, "flow", "1.0.0").unwrap();
    // Changed contents make no difference: there is no force.
    std::fs::write(source_dir.join("graph.yaml"), "nodes: [] # changed\n").unwrap();
    assert!(matches!(
        publish(&library_root, &source_dir, "flow", "1.0.0"),
        Err(Refused::AlreadyPublished)
    ));

    let kept = std::fs::read_to_string(library_root.join("flow/1.0.0/graph.yaml")).unwrap();
    assert_eq!(kept, "nodes: []\n", "the published bytes did not move");
}

#[test]
fn a_new_version_beside_an_old_one_is_accepted_and_both_are_listed() {
    let temp = tempfile::tempdir().unwrap();
    let source = shelf(&temp.path().join("src"), "flow", "x", &[])
        .join("flow")
        .join("x");
    let library_root = temp.path().join("lib");

    publish(&library_root, &source, "flow", "1.0.0").unwrap();
    publish(&library_root, &source, "flow", "1.0.1").unwrap();
    // Pre-releases are not refused for their shape either.
    publish(&library_root, &source, "flow", "1.1.0-rc1").unwrap();

    let listed = library(&library_root).unwrap();
    assert_eq!(listed.len(), 3);
}

#[test]
fn only_names_that_cannot_be_directories_are_refused() {
    let temp = tempfile::tempdir().unwrap();
    let source = shelf(&temp.path().join("src"), "flow", "x", &[])
        .join("flow")
        .join("x");
    let library_root = temp.path().join("lib");

    for (name, version) in [
        ("../escape", "1.0.0"),
        ("flow", "../1.0.0"),
        ("flow", ""),
        ("", "1.0.0"),
        (".hidden", "1.0.0"),
        ("a/b", "1.0.0"),
    ] {
        assert!(
            matches!(
                publish(&library_root, &source, name, version),
                Err(Refused::BadName)
            ),
            "{name:?}/{version:?}"
        );
    }
    // Odd but usable.
    assert!(publish(&library_root, &source, "flow", "9").is_ok());
    assert!(publish(&library_root, &source, "flow", "2024.11_final").is_ok());
}

#[test]
fn a_folder_without_a_manifest_is_not_published() {
    let temp = tempfile::tempdir().unwrap();
    let scratch = temp.path().join("scratch");
    std::fs::create_dir_all(&scratch).unwrap();
    assert!(matches!(
        publish(&temp.path().join("lib"), &scratch, "flow", "1.0.0"),
        Err(Refused::NoSuchBundle)
    ));
}

#[test]
fn versions_are_ordered_by_compare_versions() {
    assert_eq!(compare_versions("1.0.1", "1.0.0"), Ordering::Greater);
    assert_eq!(compare_versions("1.10.0", "1.9.0"), Ordering::Greater);
    assert_eq!(compare_versions("1.0", "1.0.0"), Ordering::Equal);
    assert_eq!(compare_versions("1.0-rc1", "1.0"), Ordering::Less);
}
