//! Every `UPDATE … SET status` in core/src records its transition beside it, except the shrink-only
//! baseline in `allowlist.rs`.
//!
//! Declared from `map/states.rs`, whose extractor finds the sites.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

mod allowlist;

const RECORDERS: [&str; 6] = [
    "transition::record(",
    "record_on(",
    "record_query(",
    "run_ended(",
    "record_unfinished(",
    "record_expiries(",
];
const BEFORE: usize = 12;
const AFTER: usize = 40;

/// Lines of the status writes in `source` with no recording call beside them.
fn unrecorded(path: &str, source: &str) -> Vec<usize> {
    let lines: Vec<&str> = source.lines().collect();
    let sites: BTreeSet<usize> = super::transitions(path, source)
        .into_iter()
        .filter(|(_, column, _)| column == "status")
        .map(|(_, _, transition)| transition.line)
        .collect();
    sites
        .into_iter()
        .filter(|line| {
            let start = line.saturating_sub(1 + BEFORE);
            let end = (line + AFTER).min(lines.len());
            !lines[start..end].iter().any(|text| {
                !text.trim_start().starts_with("//") && RECORDERS.iter().any(|r| text.contains(r))
            })
        })
        .collect()
}

fn is_test_file(relative: &str) -> bool {
    let name = relative.rsplit('/').next().unwrap_or(relative);
    relative.split('/').any(|part| part == "tests")
        || name.starts_with("tests")
        || name.ends_with("_tests.rs")
        || name.contains("_tests_")
}

fn scan(root: &Path, dir: &Path, found: &mut BTreeMap<String, Vec<usize>>) {
    for entry in std::fs::read_dir(dir).expect("read core/src") {
        let path = entry.expect("directory entry").path();
        if path.is_dir() {
            scan(root, &path, found);
            continue;
        }
        if path.extension().is_none_or(|extension| extension != "rs") {
            continue;
        }
        let relative = path
            .strip_prefix(root)
            .expect("under core/src")
            .to_string_lossy()
            .replace('\\', "/");
        if is_test_file(&relative) {
            continue;
        }
        let source = std::fs::read_to_string(&path).expect("read source");
        let lines = unrecorded(&relative, &source);
        if !lines.is_empty() {
            found.insert(relative, lines);
        }
    }
}

#[test]
fn every_status_write_records_its_transition() {
    // CARGO_MANIFEST_DIR is core/crates/nucleos-app, where `map` is compiled.
    let root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .ancestors()
        .nth(2)
        .expect("core/")
        .join("src");
    let mut found = BTreeMap::new();
    scan(&root, &root, &mut found);

    let baseline: BTreeMap<&str, usize> = allowlist::BASELINE.iter().copied().collect();
    let over: Vec<String> = found
        .iter()
        .filter(|(file, lines)| lines.len() > baseline.get(file.as_str()).copied().unwrap_or(0))
        .map(|(file, lines)| format!("{file}: unrecorded status writes at lines {lines:?}"))
        .collect();
    assert!(
        over.is_empty(),
        "call crate::transition::record (or record_on) beside each status write:\n{}",
        over.join("\n")
    );
    let gone: Vec<&str> = baseline
        .keys()
        .copied()
        .filter(|file| !root.join(file).is_file())
        .collect();
    assert!(
        gone.is_empty(),
        "delete the baseline entries of missing files: {gone:?}"
    );
}

#[test]
fn the_ratchet_sees_an_unrecorded_write() {
    let bare = "fn f() {\n    q(\"UPDATE runs SET status = 'failed'\");\n}\n";
    assert_eq!(unrecorded("a.rs", bare), [2]);
    let recorded =
        "fn f() {\n    q(\"UPDATE runs SET status = 'failed'\");\n    record_on(x);\n}\n";
    assert!(unrecorded("a.rs", recorded).is_empty());
    let commented =
        "fn f() {\n    q(\"UPDATE runs SET status = 'failed'\");\n    // record_on(x)\n}\n";
    assert_eq!(unrecorded("a.rs", commented), [2]);
}
