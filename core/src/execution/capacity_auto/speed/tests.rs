use super::*;
use crate::execution::admission::AdmissionBook;
use crate::execution::capacity_auto::{Fallback, Live, Snapshot};
use crate::tree_job::budget::Admission;
use crate::tree_job::model::{Branch, Manifest};
use crate::tree_job::slots::{branch_admission, limits_from_yaml};
use std::time::Duration;

const ROOT: &str = "C:/Projects/demo";
const AUTO_YAML: &str = "tree:\n  floor_gb: 15\n  max_live_branches: 2\n  \
                         max_live_branches_mode: auto\nnodes:\n  max_live: 3\n  max_live_mode: auto\n";
const FIXED_YAML: &str = "tree:\n  floor_gb: 15\n  max_live_branches: 2\nnodes:\n  max_live: 3\n";
const NOT_AUTO: [&str; 4] = [
    FIXED_YAML,
    "",
    "tree: [oops",
    "tree:\n  max_live_branches_mode: fast\n",
];

/// Advances `live` with slack `f` at each of `times`, on the auto numbers of `text`.
fn advance(live: &mut Live, text: &str, f: f64, times: &[f64]) {
    for t in times {
        let numbers = numbers_of(ROOT, text, 8, 32);
        live.advance_each(&numbers, Ok(Snapshot { ts: *t, f }), *t);
    }
}

/// The branch cap `live` gives the project at `root`, configured at `fixed`.
fn branch_cap(live: &Live, text: &str, root: &str, fixed: usize) -> usize {
    live_branches_with(text, root, fixed, |k, f| live.effective(k, f))
}

/// The live-node cap `live` gives the project at [`ROOT`], configured at 3.
fn live_cap(live: &Live) -> i64 {
    max_live_with(AUTO_YAML, ROOT, 3, |k, f| live.effective(k, f))
}

/// Whether a reason of `admission` names `word`.
fn names(admission: &Admission, word: &str) -> bool {
    admission.reasons.iter().any(|r| r.contains(word))
}

#[test]
fn every_mode_defaults_to_fixed() {
    // Whatever the live state would answer, a number without `auto` keeps its configured value.
    let high = |_: &str, _: i64| 99;
    for text in NOT_AUTO {
        assert!(!live_branches_auto(text), "{text:?}");
        assert!(!max_live_auto(text), "{text:?}");
        assert_eq!(live_branches_with(text, ROOT, 2, high), 2, "{text:?}");
        assert_eq!(max_live_with(text, ROOT, 3, high), 3, "{text:?}");
        assert!(numbers_of(ROOT, text, 8, 32).is_empty(), "{text:?}");
    }
}

#[test]
fn the_modes_are_read_where_their_numbers_are() {
    assert!(live_branches_auto(AUTO_YAML));
    assert!(max_live_auto(AUTO_YAML));
    // `max_live` may sit at the top level, and so may its mode.
    assert!(max_live_auto("max_live: 5\nmax_live_mode: auto\n"));
    // The branch mode belongs to `tree:` only.
    assert!(!live_branches_auto("max_live_branches_mode: auto\n"));
}

#[test]
fn auto_numbers_carry_their_configured_value_as_the_floor() {
    let numbers = numbers_of(ROOT, AUTO_YAML, 8, 32);
    let branches = (key(LIVE_BRANCHES, ROOT), AUTO.to_owned(), 2, 8);
    let live = (key(MAX_LIVE, ROOT), AUTO.to_owned(), 3, 32);
    assert_eq!(numbers, vec![branches, live]);
}

#[test]
fn a_root_is_one_key_however_it_is_spelled() {
    let forward = key(LIVE_BRANCHES, "C:/Projects/demo");
    let backward = key(LIVE_BRANCHES, "C:\\Projects\\demo\\");
    assert_eq!(forward, backward);
    assert_ne!(key(LIVE_BRANCHES, ROOT), key(MAX_LIVE, ROOT));
}

#[test]
fn auto_rises_with_slack_and_never_below_the_configured_value() {
    let mut live = Live::default();
    let caps = |live: &Live| (branch_cap(live, AUTO_YAML, ROOT, 2), live_cap(live));
    // Nothing advanced yet: the configured values.
    assert_eq!(caps(&live), (2, 3));
    // Slack held for a full rise interval: one step up each.
    advance(&mut live, AUTO_YAML, 0.9, &[0.0, 10.0, 20.0, 30.0]);
    assert_eq!(caps(&live), (3, 4));
    // The root as the settings spell it reads the same value.
    assert_eq!(branch_cap(&live, AUTO_YAML, "C:\\Projects\\demo", 2), 3);
    // In mode fixed the same live state is not asked.
    assert_eq!(branch_cap(&live, FIXED_YAML, ROOT, 2), 2);
    // Load: one step down per tick, and never below the floor.
    advance(&mut live, AUTO_YAML, 0.1, &[40.0, 50.0, 60.0]);
    assert_eq!(caps(&live), (2, 3));
}

#[test]
fn a_stale_snapshot_drops_auto_to_the_configured_value() {
    let mut live = Live::default();
    advance(&mut live, AUTO_YAML, 0.9, &[0.0, 30.0]);
    assert_eq!(live_cap(&live), 4);
    let numbers = numbers_of(ROOT, AUTO_YAML, 8, 32);
    live.advance_each(&numbers, Err(Fallback::Stale), 90.0);
    assert_eq!(live_cap(&live), 3);
    assert_eq!(branch_cap(&live, AUTO_YAML, ROOT, 2), 2);
}

fn manifest_with_live_branches(count: usize) -> Manifest {
    let mut manifest = Manifest::new("t1", "feat/tree", "Ship it", ROOT, &[]);
    for index in 0..count {
        let name = format!("b{index}");
        let mut branch = Branch::new(&name, &[format!("src/{name}.rs")], "core", None);
        branch.state = "green".to_owned();
        manifest.branches.insert(name, branch);
    }
    manifest
}

/// `floor_gb` has no mode: with the branch cap raised by `auto`, a disk below the floor still
/// refuses the start.
#[test]
fn floor_gb_keeps_blocking_in_auto() {
    let mut live = Live::default();
    advance(&mut live, AUTO_YAML, 0.9, &[0.0, 10.0, 20.0, 30.0]);
    let (floor_gb, fixed_cap) = limits_from_yaml(AUTO_YAML);
    assert_eq!((floor_gb, fixed_cap), (15.0, 2));
    let cap = branch_cap(&live, AUTO_YAML, ROOT, fixed_cap);
    assert_eq!(cap, 3);
    let book = AdmissionBook::new(8, Duration::from_secs(900), Duration::from_secs(7200));
    let manifest = manifest_with_live_branches(2);
    let sizes = BTreeMap::new();

    // The fixed cap is full; the auto cap has room.
    let fixed = branch_admission(&book, &manifest, "core", 1000.0, floor_gb, 2, &sizes);
    assert!(!fixed.admit, "{fixed:?}");
    assert!(names(&fixed, "max_live_branches"), "{fixed:?}");
    let auto = branch_admission(&book, &manifest, "core", 1000.0, floor_gb, cap, &sizes);
    assert!(auto.admit, "{auto:?}");

    // Below the disk floor the auto cap admits nothing.
    let short = branch_admission(&book, &manifest, "core", 10.0, floor_gb, cap, &sizes);
    assert!(!short.admit, "{short:?}");
    assert!(names(&short, "floor"), "{short:?}");
    assert!(!names(&short, "max_live_branches"), "{short:?}");
}

/// The loaders read the file's modes: with nothing advanced for a root, `auto` answers the
/// configured values, as `fixed` does.
#[test]
fn the_loaders_answer_the_configured_values_until_auto_advances() {
    let dir = tempfile::tempdir().unwrap();
    let workflow = dir.path().join(".nucleos/workflow");
    std::fs::create_dir_all(&workflow).unwrap();
    std::fs::write(workflow.join("speed.yaml"), AUTO_YAML).unwrap();
    let limits = crate::conductor::depth::TreeLimits::load(Some(dir.path()));
    assert_eq!(limits.max_live, 3);
    let root = dir.path().to_string_lossy().into_owned();
    assert_eq!(live_branches_in_mode(AUTO_YAML, &root, 2), 2);
    // The tick finds the same numbers in the file.
    let numbers = configured(std::slice::from_ref(&root), 8);
    assert_eq!(numbers.len(), 2);
    assert_eq!(numbers[0].0, key(LIVE_BRANCHES, &root));
    assert_eq!(numbers[0].2, 2);
}
