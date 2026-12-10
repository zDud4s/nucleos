//! The repository's real `nucleos.tests.yaml`: a group's `reads` must cover everything its tests
//! look at, or a cached green outlives an edit to a file the tests depend on.

use nucleos_base::tests_map::{self, MAP_FILE};
use std::path::Path;

/// Root files that `core` tests read through `include_str!` or `CARGO_MANIFEST_DIR/..`, and the
/// test that does it.
const ROOT_FILES_CORE_TESTS_READ: [(&str, &str); 6] = [
    (".github/workflows/ci.yml", "automations/ci_incident.rs"),
    ("scripts/install-hooks.sh", "execution/git_exec.rs"),
    ("scripts/gates.sh", "governance/classifier.rs and config.rs"),
    ("scripts/gate-diff.sh", "config.rs"),
    ("VERSION", "main.rs"),
    ("sidecars/quota/claude/claude.go", "quota.rs"),
];

fn real_map() -> tests_map::TestsMap {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .ancestors()
        .nth(3)
        .expect("the repository root");
    let text = std::fs::read_to_string(root.join(MAP_FILE)).expect("the repository's test map");
    tests_map::parse(&text).unwrap_or_else(|errors| panic!("{MAP_FILE}: {errors:?}"))
}

#[test]
fn the_real_core_reads_cover_its_paths_and_the_root_files_its_tests_read() {
    let map = real_map();
    // A group with no `reads` hashes the whole tree, so an edit anywhere (docs, shell) busts it.
    for (name, group) in &map.tests.groups {
        if group.paths.is_empty() {
            continue;
        }
        assert!(
            group.reads.is_some(),
            "group `{name}` has `paths` but no `reads`: its fingerprint hashes the whole tree"
        );
    }
    let core = map.tests.groups.get("core").expect("a `core` group");
    let reads = core.reads.as_ref().expect("`core` has `reads`");
    for (file, read_by) in ROOT_FILES_CORE_TESTS_READ {
        assert!(
            reads.iter().any(|read| tests_map::matches(read, file)),
            "`{file}` (read by {read_by}) is not covered by the core `reads`: {reads:?}"
        );
    }
    // The module map is checked by the core gate's invariants pre-step and sits under `core/`.
    assert!(
        reads
            .iter()
            .any(|read| tests_map::matches(read, "core/MODULE_MAP.md")),
        "core/MODULE_MAP.md is not covered by the core `reads`: {reads:?}"
    );
}
