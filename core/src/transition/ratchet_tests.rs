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

/// Every production file under `dir`, as `(path from root, text)`.
fn collect(root: &Path, dir: &Path, found: &mut Vec<(String, String)>) {
    for entry in std::fs::read_dir(dir).expect("read core/src") {
        let path = entry.expect("directory entry").path();
        if path.is_dir() {
            collect(root, &path, found);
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
        found.push((relative, source));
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
    let mut sources = Vec::new();
    collect(&root, &root, &mut sources);
    let found: BTreeMap<String, Vec<usize>> = sources
        .iter()
        .map(|(path, source)| (path.clone(), unrecorded(path, source)))
        .filter(|(_, lines)| !lines.is_empty())
        .collect();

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

/// The functions, besides `tree_job/store.rs`'s `update`, that may write `tree_jobs.state` or
/// `tree_jobs.manifest`, each with why.
const TREE_JOB_WRITERS: [(&str, &str, &str); 4] = [
    (
        "tree_job/decisions.rs",
        "answer_dropping",
        "finishes the job after write_manifest recorded the dropped branch; the job's own state \
         is not a logged entity",
    ),
    (
        "tree_job/store.rs",
        "update",
        "the one writer: records every branch change",
    ),
    (
        "tree_job/decisions.rs",
        "write_manifest",
        "records through store::record_branches in the same transaction",
    ),
    (
        "execution/runs/retention.rs",
        "prune_hot_rows_in_batches",
        "trims a finished job's manifest and leaves every branch and its state as they were",
    ),
];

/// The `(line, function)` of each statement in `source` that rewrites a tree job's state or
/// manifest.
fn tree_job_writes(path: &str, source: &str) -> Vec<(usize, String)> {
    let source = super::production_part(path, source);
    let write = regex::Regex::new(r"(?i)\b(?:UPDATE|REPLACE\s+INTO)\s+tree_jobs\b")
        .expect("the write pattern");
    let column =
        regex::Regex::new(r"(?i)\b(?:state|manifest)\b\s*(?:=|,|\))").expect("the column pattern");
    let function = regex::Regex::new(r"\bfn\s+(\w+)").expect("the function pattern");
    write
        .find_iter(source)
        .filter_map(|found| {
            let before = &source[..found.start()];
            let line_start = before.rfind('\n').map_or(0, |index| index + 1);
            if before[line_start..].trim_start().starts_with("//") {
                return None;
            }
            // The statement ends with its string literal; SQL quotes its own text with `'`.
            let rest = &source[found.end()..];
            let statement = &rest[..rest.find('"').unwrap_or(rest.len())];
            // What follows WHERE only reads, unless the columns came before it.
            let assigned = statement
                .split_once("WHERE")
                .map_or(statement, |(set, _)| set);
            if !column.is_match(assigned) {
                return None;
            }
            let name = function
                .captures_iter(before)
                .last()
                .map_or_else(String::new, |captures| captures[1].to_string());
            Some((before.matches('\n').count() + 1, name))
        })
        .collect()
}

fn tree_job_offenders(path: &str, source: &str) -> Vec<String> {
    tree_job_writes(path, source)
        .into_iter()
        .filter(|(_, function)| {
            !TREE_JOB_WRITERS
                .iter()
                .any(|(file, name, _)| *file == path && *name == function.as_str())
        })
        .map(|(line, function)| format!("{path}:{line} in `{function}`"))
        .collect()
}

#[test]
fn only_the_store_writes_a_tree_job_state_or_manifest() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .ancestors()
        .nth(2)
        .expect("core/")
        .join("src");
    let mut sources = Vec::new();
    collect(&root, &root, &mut sources);
    let offenders: Vec<String> = sources
        .iter()
        .flat_map(|(path, source)| tree_job_offenders(path, source))
        .collect();
    assert!(
        offenders.is_empty(),
        "write tree_jobs.state and .manifest through tree_job::store::update, which records each \
         branch transition:\n{}",
        offenders.join("\n")
    );
    // An exemption whose write is gone is deleted rather than kept for the next one.
    for (file, function, _) in TREE_JOB_WRITERS {
        assert!(
            sources.iter().any(|(path, source)| path == file
                && tree_job_writes(path, source)
                    .iter()
                    .any(|(_, name)| name == function)),
            "{file} `{function}` no longer writes tree_jobs; drop it from TREE_JOB_WRITERS"
        );
    }
}

#[test]
fn the_ratchet_sees_a_tree_job_write_outside_the_store() {
    for bare in [
        "fn f() {\n    q(\"UPDATE tree_jobs SET state = ? WHERE id = ?\");\n}\n",
        "fn f() {\n    q(\"UPDATE tree_jobs SET updated_at = ?, \\\n       manifest = ?\");\n}\n",
    ] {
        assert_eq!(tree_job_offenders("a.rs", bare), ["a.rs:2 in `f`"]);
    }
    let store = "fn update() {\n    q(\"UPDATE tree_jobs SET state = ?, manifest = ?\");\n}\n";
    assert!(tree_job_offenders("tree_job/store.rs", store).is_empty());
    let other = "fn other() {\n    q(\"UPDATE tree_jobs SET state = ?\");\n}\n";
    assert_eq!(tree_job_offenders("tree_job/store.rs", other).len(), 1);
    for quiet in [
        "fn f() {\n    q(\"UPDATE tree_jobs SET title = ? WHERE state = 'x'\");\n}\n",
        "fn f() {\n    // UPDATE tree_jobs SET state = ?\n}\n",
        "#[cfg(test)]\nmod tests {\n    fn f() { q(\"UPDATE tree_jobs SET state = 'x'\"); }\n}\n",
    ] {
        assert!(tree_job_offenders("a.rs", quiet).is_empty(), "{quiet}");
    }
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
