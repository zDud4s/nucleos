//! The daemon seeds `autopilot/1.0.0` (spec 12.3). The feed line is the caller's, see the handoff.
use crate::seed::{NAME, Seeded, VERSION, digest, seed};
use crate::workflows::{library, read_bundle};

#[test]
fn first_start_writes_autopilot_one_zero_zero() {
    let library_root = tempfile::tempdir().unwrap();
    assert_eq!((NAME, VERSION), ("autopilot", "1.0.0"));
    assert_eq!(seed(library_root.path()).unwrap(), Seeded::Written);

    let bundle = read_bundle(&library_root.path().join(NAME).join(VERSION), NAME, VERSION)
        .unwrap()
        .expect("the seeded directory is a bundle");
    assert_eq!(bundle.hash, digest());
}

#[test]
fn a_missing_directory_is_seeded_again() {
    let library_root = tempfile::tempdir().unwrap();
    seed(library_root.path()).unwrap();
    std::fs::remove_dir_all(library_root.path().join(NAME).join(VERSION)).unwrap();

    assert_eq!(seed(library_root.path()).unwrap(), Seeded::Written);
    assert_eq!(library(library_root.path()).unwrap().len(), 1);
}

#[test]
fn a_hash_mismatch_is_restored_and_an_untouched_directory_stays_silent() {
    let library_root = tempfile::tempdir().unwrap();
    seed(library_root.path()).unwrap();
    assert_eq!(seed(library_root.path()).unwrap(), Seeded::Unchanged);

    let graph = library_root
        .path()
        .join(NAME)
        .join(VERSION)
        .join(crate::workflows::graph::GRAPH_FILE);
    std::fs::write(&graph, "nodes: []\n").unwrap();
    assert_eq!(seed(library_root.path()).unwrap(), Seeded::Restored);
    assert_eq!(seed(library_root.path()).unwrap(), Seeded::Unchanged);
}
