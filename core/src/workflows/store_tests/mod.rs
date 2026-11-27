//! Tests of the bundle store's contract (spec motor-de-workflows 12.3 and 13).
//!
//! One file per topic: `commands` (project:gate, install/update listing, overlay), `publish`
//! (immutable versions), `seeding` (the autopilot), `snapshots` (frozen graph, running vs
//! installed) and `rows13` (the §13 table of states).
mod commands;
mod publish;
mod rows13;
mod seeding;
mod snapshots;

use std::path::{Path, PathBuf};

use crate::workflows::MANIFEST;

/// Put a bundle on a shelf (a library root). Returns the library root.
pub(super) fn shelf(root: &Path, name: &str, version: &str, files: &[(&str, &str)]) -> PathBuf {
    let dir = root.join(name).join(version);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join(MANIFEST), "description: a workflow\n").unwrap();
    for (path, contents) in files {
        let target = dir.join(path);
        std::fs::create_dir_all(target.parent().unwrap()).unwrap();
        std::fs::write(target, contents).unwrap();
    }
    root.to_path_buf()
}

pub(super) fn graph_of(yaml: &str) -> crate::workflows::graph::Graph {
    crate::workflows::graph::parse(yaml).expect("the fixture graph is valid")
}
