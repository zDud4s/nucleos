//! Which groups of a project's test map a set of changed paths activates.
//!
//! [`select`] is pure: the map and the paths in, the units out. The one question that needs the
//! filesystem — which paths are safe to hand a test runner as arguments — is [`vet`], which the
//! caller asks first and passes in.

use std::collections::BTreeSet;
use std::path::Path;

use serde::Serialize;

use crate::tests_map::{DIRS, FILES, FILTER, Group, TestsMap, matches};

/// One command to run, and why it was chosen.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Unit {
    pub group: String,
    pub argv: Vec<String>,
    pub reason: Reason,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Reason {
    /// A path in `full_sweep` (or the map itself) was touched: every group runs.
    FullSweep { path: String },
    /// A path no group claims and `no_test` does not excuse was touched: every group runs.
    Unclaimed,
    /// These paths, all claimed by the group.
    Paths { paths: Vec<String> },
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Selection {
    pub units: Vec<Unit>,
    /// Paths nothing in the map accounts for. Not an error — the map is a conservative superset
    /// — but a sign it is incomplete, which the caller reports.
    pub unclaimed: Vec<String>,
    pub full: bool,
}

/// The module map and the tests that read it (`core/tests/module_map.rs`, compiled into the
/// daemon's unit tests by `core/src/test_wiring.rs`). Built in, see [`filtered`].
const MODULE_MAP: &str = "core/MODULE_MAP.md";
const MODULE_MAP_EXPR: &str = "test(/^test_wiring::module_map::/)";

/// The units `changed` needs, in this order:
/// 1. a path in `full_sweep` runs every group's `command`;
/// 2. a path a group claims activates that group — before `no_test` is consulted;
/// 3. a path in `no_test` is ignored;
/// 4. any other path is unclaimed and runs every group's `command`.
///
/// A group with `sweep: false` sits out 1 and 4: only the paths it claims activate it.
///
/// An active group with a `select` template runs it filled with its paths that are in
/// `fillable` (see [`vet`]); with none of them fillable — every one deleted, say — it runs
/// `command`, which tests at least as much.
///
/// With `filters` on, an active group that declares `filters` whose claimed paths ALL match some
/// filter runs its `select` with `{filter}` set to the union of the matched `expr`s; one path
/// outside every filter runs `command`. Iteration runs and a tree branch's own gate
/// (`submit_narrowed`) turn it on. The postgate, probe, flake-check, integration and any run that
/// leaves land evidence pass `false`: they measure the whole group. A group whose `select` is the
/// gate script (`gates.sh core --filter {filter}`) keeps fmt, clippy and the invariants in a
/// filtered run; only its test step is narrowed, and a filter that matches no test stays red.
/// Such a group also has one built-in filter: `core/MODULE_MAP.md` runs the tests that read it.
pub fn select(
    map: &TestsMap,
    changed: &[String],
    fillable: &BTreeSet<String>,
    filters: bool,
) -> Selection {
    let changed: BTreeSet<String> = changed.iter().map(|path| normalize(path)).collect();
    let sweep = changed.iter().find(|path| map.sweeps(path)).cloned();
    let unclaimed: Vec<String> = changed
        .iter()
        .filter(|path| {
            !map.sweeps(path)
                && !map.tests.groups.values().any(|group| group.claims(path))
                && !map.untested(path)
        })
        .cloned()
        .collect();
    let full = sweep.is_some() || !unclaimed.is_empty();

    let mut units = Vec::new();
    for (name, group) in &map.tests.groups {
        let command = || crate::gate::split_command(&group.command).unwrap_or_default();
        if full && group.sweep {
            let reason = match &sweep {
                Some(path) => Reason::FullSweep { path: path.clone() },
                None => Reason::Unclaimed,
            };
            units.push(Unit {
                group: name.clone(),
                argv: command(),
                reason,
            });
            continue;
        }
        let claimed: Vec<String> = changed
            .iter()
            .filter(|path| group.claims(path))
            .cloned()
            .collect();
        if claimed.is_empty() {
            continue;
        }
        if filters && let Some(argv) = filtered(group, &claimed) {
            units.push(Unit {
                group: name.clone(),
                argv,
                reason: Reason::Paths { paths: claimed },
            });
            continue;
        }
        let files: Vec<&String> = claimed
            .iter()
            .filter(|path| fillable.contains(*path))
            .collect();
        let argv = match &group.select {
            Some(template) if !files.is_empty() => fill(template, &files).unwrap_or_else(command),
            _ => command(),
        };
        units.push(Unit {
            group: name.clone(),
            argv,
            reason: Reason::Paths { paths: claimed },
        });
    }
    Selection {
        units,
        unclaimed,
        full,
    }
}

/// The group's `select` filled with the union of the filters its claimed paths hit, or `None`
/// when the group has no filters or some path hits none (the caller then runs `command`). The
/// union is one argv word, each expression parenthesised when there are several.
///
/// [`MODULE_MAP`] hits [`MODULE_MAP_EXPR`] without being declared, but only for a `select` that is
/// `scripts/gates.sh core`: that runs the daemon's tests whatever crates it narrows to, and runs no
/// test step at all for a docs-only diff. Any other command may not build those tests.
fn filtered(group: &Group, claimed: &[String]) -> Option<Vec<String>> {
    let template = group.select.as_deref()?;
    if group.filters.is_empty() {
        return None;
    }
    let words = crate::gate::split_command(template).ok()?;
    let gate_script = words
        .windows(2)
        .any(|pair| pair == ["scripts/gates.sh", "core"]);
    let mut exprs: Vec<&str> = Vec::new();
    let mut module_map = false;
    for path in claimed {
        let mut hit = gate_script && path == MODULE_MAP;
        module_map |= hit;
        for filter in &group.filters {
            if filter.paths.iter().any(|pattern| matches(pattern, path)) {
                hit = true;
                let expr = filter.expr.trim();
                if !exprs.contains(&expr) {
                    exprs.push(expr);
                }
            }
        }
        if !hit {
            return None;
        }
    }
    // Keep the filters' declaration order whatever order the paths hit them in.
    exprs.sort_by_key(|expr| {
        group
            .filters
            .iter()
            .position(|filter| filter.expr.trim() == *expr)
    });
    if module_map && !exprs.contains(&MODULE_MAP_EXPR) {
        exprs.push(MODULE_MAP_EXPR);
    }
    let union = match exprs.as_slice() {
        [one] => (*one).to_string(),
        many => many
            .iter()
            .map(|expr| format!("({expr})"))
            .collect::<Vec<_>>()
            .join(" | "),
    };
    let mut argv = Vec::new();
    for word in words {
        argv.push(if word == FILTER { union.clone() } else { word });
    }
    Some(argv)
}

/// The most test ids one recheck names; a longer list is not worth a filter expression.
const RECHECK_MAX_IDS: usize = 200;

/// The group's `select` filled to run exactly the tests `ids` name (a fix re-gate re-measures what
/// failed before it measures anything else), or `None` when the group cannot do that: no `select`
/// with a `{filter}` marker, no ids, too many, or an id that is not a plain test path. An id comes
/// out of a runner's output, so it is checked rather than trusted: only `[A-Za-z0-9_:]` passes.
pub fn recheck_argv(group: &Group, ids: &[String]) -> Option<Vec<String>> {
    let template = group.select.as_deref()?;
    if ids.is_empty() || ids.len() > RECHECK_MAX_IDS {
        return None;
    }
    let plain = |id: &String| {
        !id.is_empty()
            && id
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == ':')
    };
    if !ids.iter().all(plain) {
        return None;
    }
    let expr = ids
        .iter()
        .map(|id| format!("test(={id})"))
        .collect::<Vec<_>>()
        .join(" | ");
    let words = crate::gate::split_command(template).ok()?;
    if !words.iter().any(|word| word == FILTER) {
        return None;
    }
    Some(
        words
            .into_iter()
            .map(|word| if word == FILTER { expr.clone() } else { word })
            .collect(),
    )
}

/// A template's words with each marker replaced by its paths, every one prefixed `./` so none
/// can begin with `-` (rule 2). `{dirs}` is each path's directory once, `.` for the
/// root.
fn fill(template: &str, files: &[&String]) -> Option<Vec<String>> {
    let dirs: BTreeSet<String> = files
        .iter()
        .map(|path| match path.rsplit_once('/') {
            Some((dir, _)) => format!("./{dir}"),
            None => ".".to_string(),
        })
        .collect();
    let mut argv = Vec::new();
    for word in crate::gate::split_command(template).ok()? {
        match word.as_str() {
            // Only `filtered` fills this one; without a filter hit the group runs whole.
            FILTER => return None,
            FILES => argv.extend(files.iter().map(|path| format!("./{path}"))),
            DIRS => argv.extend(dirs.iter().cloned()),
            _ => argv.push(word),
        }
    }
    Some(argv)
}

fn normalize(path: &str) -> String {
    let path = path.replace('\\', "/");
    path.strip_prefix("./").unwrap_or(&path).to_string()
}

/// The paths among `paths` that may be handed to a test runner as arguments: relative, without
/// `..`, existing in `worktree`, and still inside it once symlinks are resolved (rule 1).
/// They come from agents, so anything else is refused here rather than trusted. A deleted
/// path is not refused as an error — it still activates its group in [`select`] — it just cannot
/// be an argument.
pub fn vet(worktree: &Path, paths: &[String]) -> BTreeSet<String> {
    let Ok(root) = worktree.canonicalize() else {
        return BTreeSet::new();
    };
    paths
        .iter()
        .map(|path| normalize(path))
        .filter(|path| {
            !path.is_empty()
                && !path.starts_with('/')
                && !path.contains(':')
                && path
                    .split('/')
                    .all(|segment| segment != ".." && !segment.is_empty())
        })
        .filter(|path| {
            worktree
                .join(path)
                .canonicalize()
                .is_ok_and(|resolved| resolved.starts_with(&root))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tests_map::parse;

    const MAP: &str = "version: 1
tests:
  groups:
    core:
      paths: [core/]
      command: cargo test -p nucleos-core
    py:
      paths: ['**/*.py']
      command: pytest
      select: pytest -q -- {files}
    go:
      paths: [sidecars/]
      command: go test ./...
      select: go test {dirs}
  full_sweep: [scripts/gates.sh]
  no_test: [docs/, core/README.md]
";

    fn map() -> TestsMap {
        parse(MAP).unwrap()
    }

    fn paths(list: &[&str]) -> Vec<String> {
        list.iter().map(|p| p.to_string()).collect()
    }

    fn all_fillable(list: &[&str]) -> BTreeSet<String> {
        list.iter().map(|p| p.to_string()).collect()
    }

    #[test]
    fn a_path_in_one_group_runs_only_that_group() {
        let changed = paths(&["core/src/main.rs"]);
        let selection = select(
            &map(),
            &changed,
            &all_fillable(&["core/src/main.rs"]),
            false,
        );
        assert!(!selection.full);
        assert_eq!(selection.units.len(), 1);
        assert_eq!(selection.units[0].group, "core");
        assert_eq!(
            selection.units[0].argv,
            ["cargo", "test", "-p", "nucleos-core"]
        );
    }

    #[test]
    fn a_select_template_gets_its_files_prefixed_so_none_reads_as_a_flag() {
        let changed = paths(&["tools/-rf.py", "a.py"]);
        let selection = select(
            &map(),
            &changed,
            &all_fillable(&["tools/-rf.py", "a.py"]),
            false,
        );
        assert_eq!(
            selection.units[0].argv,
            ["pytest", "-q", "--", "./a.py", "./tools/-rf.py"]
        );
    }

    #[test]
    fn dirs_are_listed_once_each() {
        let changed = paths(&[
            "sidecars/echo/a.go",
            "sidecars/echo/b.go",
            "sidecars/web/c.go",
        ]);
        let selection = select(
            &map(),
            &changed,
            &all_fillable(&[
                "sidecars/echo/a.go",
                "sidecars/echo/b.go",
                "sidecars/web/c.go",
            ]),
            false,
        );
        assert_eq!(
            selection.units[0].argv,
            ["go", "test", "./sidecars/echo", "./sidecars/web"]
        );
    }

    #[test]
    fn a_deleted_path_still_activates_its_group_and_falls_back_to_the_whole_command() {
        let changed = paths(&["sidecars/echo/gone.go"]);
        let selection = select(&map(), &changed, &BTreeSet::new(), false);
        assert_eq!(selection.units[0].argv, ["go", "test", "./..."]);
    }

    #[test]
    fn a_group_claims_a_path_before_no_test_can_excuse_it() {
        let selection = select(&map(), &paths(&["core/README.md"]), &BTreeSet::new(), false);
        assert_eq!(selection.units.len(), 1);
        assert_eq!(selection.units[0].group, "core");
    }

    #[test]
    fn a_path_in_no_test_runs_nothing() {
        let selection = select(&map(), &paths(&["docs/x.md"]), &BTreeSet::new(), false);
        assert!(selection.units.is_empty() && !selection.full);
    }

    #[test]
    fn an_unclaimed_path_runs_every_group_whole_and_is_reported() {
        let selection = select(&map(), &paths(&["README.md"]), &BTreeSet::new(), false);
        assert!(selection.full);
        assert_eq!(selection.unclaimed, ["README.md"]);
        assert_eq!(selection.units.len(), 3);
        assert!(
            selection
                .units
                .iter()
                .all(|unit| unit.reason == Reason::Unclaimed)
        );
        assert!(selection.units.iter().all(|unit| {
            !unit
                .argv
                .iter()
                .any(|w| w.starts_with("./") && w != "./...")
        }));
    }

    #[test]
    fn touching_the_map_or_a_full_sweep_path_runs_every_group() {
        for path in [crate::tests_map::MAP_FILE, "scripts/gates.sh"] {
            let selection = select(&map(), &paths(&[path]), &BTreeSet::new(), false);
            assert!(selection.full, "{path}");
            assert_eq!(selection.units.len(), 3);
        }
    }

    const NO_SWEEP: &str = "version: 1
tests:
  groups:
    core:
      paths: [core/]
      command: cargo test
    broker:
      paths: [scripts/heavy.py, scripts/gates.sh, scripts/heavy_tests/]
      command: bash scripts/gates.sh broker
      sweep: false
  full_sweep: [scripts/gates.sh, .github/workflows/]
";

    fn groups_for(changed: &[&str]) -> Vec<String> {
        let map = parse(NO_SWEEP).unwrap();
        select(&map, &paths(changed), &BTreeSet::new(), false)
            .units
            .into_iter()
            .map(|unit| unit.group)
            .collect()
    }

    #[test]
    fn a_no_sweep_group_sits_out_unrelated_and_swept_branches() {
        assert_eq!(groups_for(&["core/src/a.rs"]), ["core"]);
        assert_eq!(groups_for(&["README.md"]), ["core"]);
        assert_eq!(groups_for(&[".github/workflows/ci.yml"]), ["core"]);
    }

    #[test]
    fn a_no_sweep_group_still_runs_on_its_own_paths() {
        for path in ["scripts/heavy.py", "scripts/heavy_tests/x.py"] {
            assert_eq!(groups_for(&[path]), ["broker"], "{path}");
        }
        // gates.sh is a full-sweep path too, so core runs with it.
        assert_eq!(groups_for(&["scripts/gates.sh"]), ["broker", "core"]);
    }

    #[test]
    fn vet_keeps_only_existing_paths_inside_the_worktree() {
        let temp = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(temp.path().join("core")).unwrap();
        std::fs::write(temp.path().join("core/a.rs"), "").unwrap();
        let vetted = vet(
            temp.path(),
            &paths(&[
                "core/a.rs",
                "core/gone.rs",
                "../x",
                "/etc/passwd",
                "core//a.rs",
            ]),
        );
        assert_eq!(vetted.into_iter().collect::<Vec<_>>(), ["core/a.rs"]);
    }

    const FILTERED: &str = "version: 1
tests:
  groups:
    core:
      paths: [core/]
      command: cargo nextest run -p nucleos-core
      select: cargo nextest run -p nucleos-core -E {filter}
      filters:
        - paths: [core/src/channels/**]
          expr: 'test(/^channels::/)'
        - paths: [core/src/verify/**, core/src/verify.rs]
          expr: 'test(/^verify::/)'
        - paths: [core/src/hooks/**]
          expr: 'test(/^channels::/)'
    go:
      paths: [sidecars/]
      command: go test ./...
";

    fn filtered_map() -> TestsMap {
        parse(FILTERED).unwrap()
    }

    fn run(map: &TestsMap, list: &[&str], filters: bool) -> Vec<String> {
        select(map, &paths(list), &all_fillable(list), filters).units[0]
            .argv
            .clone()
    }

    #[test]
    fn a_recheck_runs_the_select_with_exactly_the_failed_tests() {
        let map = filtered_map();
        let group = &map.tests.groups["core"];
        let ids = vec!["verify::tests::a".to_owned(), "verify::tests::b".to_owned()];
        let argv = recheck_argv(group, &ids).expect("core has a select");
        assert_eq!(
            argv.last().map(String::as_str),
            Some("test(=verify::tests::a) | test(=verify::tests::b)")
        );
        assert_eq!(argv[0], "cargo");
    }

    #[test]
    fn a_recheck_is_refused_without_a_select_or_with_an_unsafe_id() {
        let map = filtered_map();
        let ok = vec!["a::b".to_owned()];
        assert_eq!(recheck_argv(&map.tests.groups["go"], &ok), None);
        let core = &map.tests.groups["core"];
        assert_eq!(recheck_argv(core, &[]), None);
        for bad in ["a b", "a::b) | test(c", "x\"y", ""] {
            assert_eq!(recheck_argv(core, &[bad.to_owned()]), None, "{bad:?}");
        }
        let many: Vec<String> = (0..201).map(|n| format!("t::n{n}")).collect();
        assert_eq!(recheck_argv(core, &many), None);
    }

    #[test]
    fn every_path_matching_a_filter_runs_the_select_with_the_expression() {
        let argv = run(&filtered_map(), &["core/src/channels/mod.rs"], true);
        assert_eq!(
            argv,
            [
                "cargo",
                "nextest",
                "run",
                "-p",
                "nucleos-core",
                "-E",
                "test(/^channels::/)"
            ]
        );
    }

    #[test]
    fn several_filters_become_one_parenthesised_union_word_without_duplicates() {
        let argv = run(
            &filtered_map(),
            &[
                "core/src/channels/a.rs",
                "core/src/verify.rs",
                "core/src/hooks/x.rs",
            ],
            true,
        );
        assert_eq!(argv.len(), 7);
        assert_eq!(argv[6], "(test(/^channels::/)) | (test(/^verify::/))");
    }

    #[test]
    fn one_path_outside_every_filter_runs_the_whole_command() {
        let argv = run(
            &filtered_map(),
            &["core/src/channels/mod.rs", "core/src/other.rs"],
            true,
        );
        assert_eq!(argv, ["cargo", "nextest", "run", "-p", "nucleos-core"]);
    }

    #[test]
    fn the_land_path_never_applies_filters() {
        let argv = run(&filtered_map(), &["core/src/channels/mod.rs"], false);
        assert_eq!(argv, ["cargo", "nextest", "run", "-p", "nucleos-core"]);
    }

    #[test]
    fn a_group_without_filters_is_unchanged_whatever_the_flag() {
        let changed = paths(&["sidecars/echo/a.go"]);
        let fillable = all_fillable(&["sidecars/echo/a.go"]);
        let on = select(&filtered_map(), &changed, &fillable, true);
        let off = select(&filtered_map(), &changed, &fillable, false);
        assert_eq!(on, off);
        assert_eq!(on.units[0].argv, ["go", "test", "./..."]);
    }

    const GATED: &str = "version: 1
tests:
  groups:
    core:
      paths: [core/, Cargo.toml, Cargo.lock]
      command: bash scripts/gates.sh core
      select: bash scripts/gates.sh core --filter {filter}
      filters:
        - paths: [core/src/channels/**]
          expr: 'test(/^channels::/)'
";

    fn gated_map() -> TestsMap {
        parse(GATED).unwrap()
    }

    #[test]
    fn the_module_map_joins_the_union_with_the_tests_that_read_it() {
        let argv = run(
            &gated_map(),
            &["core/MODULE_MAP.md", "core/src/channels/mod.rs"],
            true,
        );
        assert_eq!(
            argv,
            [
                "bash",
                "scripts/gates.sh",
                "core",
                "--filter",
                "(test(/^channels::/)) | (test(/^test_wiring::module_map::/))"
            ]
        );
    }

    #[test]
    fn the_module_map_alone_runs_only_the_tests_that_read_it() {
        let argv = run(&gated_map(), &["core/MODULE_MAP.md"], true);
        assert_eq!(
            argv.last().map(String::as_str),
            Some("test(/^test_wiring::module_map::/)")
        );
    }

    #[test]
    fn the_module_map_does_not_narrow_past_a_path_outside_every_filter() {
        for other in [
            "core/src/lib.rs",
            "core/Cargo.toml",
            "Cargo.lock",
            "core/migrations/0001_a.sql",
        ] {
            let argv = run(&gated_map(), &["core/MODULE_MAP.md", other], true);
            assert_eq!(argv, ["bash", "scripts/gates.sh", "core"], "{other}");
        }
    }

    #[test]
    fn the_land_path_runs_the_whole_command_for_the_module_map() {
        let argv = run(
            &gated_map(),
            &["core/MODULE_MAP.md", "core/src/channels/mod.rs"],
            false,
        );
        assert_eq!(argv, ["bash", "scripts/gates.sh", "core"]);
    }

    #[test]
    fn a_select_that_is_not_the_gate_script_has_no_built_in_filter() {
        let argv = run(
            &filtered_map(),
            &["core/MODULE_MAP.md", "core/src/channels/mod.rs"],
            true,
        );
        assert_eq!(argv, ["cargo", "nextest", "run", "-p", "nucleos-core"]);
    }

    /// The nextest test-groups a filter's `serial` may name, from the repository's own config.
    fn nextest_groups(text: &str) -> Vec<String> {
        text.lines()
            .filter_map(|line| line.trim().strip_prefix("[test-groups.")?.strip_suffix(']'))
            .map(|name| name.trim_matches('"').to_string())
            .collect()
    }

    /// A tree branch whose only change was this file ran the whole
    /// core suite as its gate. With filters on (a tree branch's gate) the core group runs its module
    /// alone; the hooks group claims all of `core/`, so it runs beside it.
    #[test]
    fn the_repository_s_map_narrows_a_model_adapter_change_to_its_module() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR"))
            .ancestors()
            .nth(3)
            .unwrap();
        let map = match crate::tests_map::load(root) {
            crate::tests_map::MapState::Valid(map) => map,
            other => panic!("{}: {other:?}", crate::tests_map::MAP_FILE),
        };
        let changed = ["core/MODULE_MAP.md", "core/src/models/openai_compatible.rs"];
        let selection = select(&map, &paths(&changed), &all_fillable(&changed), true);
        assert!(!selection.full);
        let groups: Vec<&str> = selection.units.iter().map(|u| u.group.as_str()).collect();
        // The shell group builds the docs site, which reads the module map.
        assert_eq!(groups, ["core", "hooks", "shell"], "{:?}", selection.units);
        assert_eq!(
            selection.units[0].argv.last().map(String::as_str),
            Some("(test(/^models::/)) | (test(/^test_wiring::module_map::/))"),
            "{:?}",
            selection.units[0].argv
        );
    }

    #[test]
    fn every_serial_a_filter_names_is_a_nextest_test_group() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR"))
            .ancestors()
            .nth(3)
            .unwrap();
        let map = match crate::tests_map::load(root) {
            crate::tests_map::MapState::Valid(map) => map,
            other => panic!("{}: {other:?}", crate::tests_map::MAP_FILE),
        };
        let config = std::fs::read_to_string(root.join(".config/nextest.toml")).unwrap();
        let groups = nextest_groups(&config);
        for (name, group) in &map.tests.groups {
            for filter in &group.filters {
                if let Some(serial) = &filter.serial {
                    assert!(
                        groups.contains(serial),
                        "groups.{name}: serial `{serial}` is not a [test-groups.*] in .config/nextest.toml ({groups:?})"
                    );
                }
            }
        }
    }

    /// This repository's own map, read from the checkout the tests were compiled in. It must parse,
    /// and every tracked file must be accounted for: an unclaimed path is legal (it runs everything)
    /// but in this repository it means the map fell behind the tree.
    #[test]
    fn this_repository_map_claims_every_tracked_file() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR"))
            .ancestors()
            .nth(3)
            .unwrap();
        let map = match crate::tests_map::load(root) {
            crate::tests_map::MapState::Valid(map) => map,
            other => panic!("{}: {other:?}", crate::tests_map::MAP_FILE),
        };
        let output = std::process::Command::new("git")
            .args(["ls-files", "-z"])
            .current_dir(root)
            .output()
            .unwrap();
        assert!(output.status.success());
        let tracked: Vec<String> = String::from_utf8(output.stdout)
            .unwrap()
            .split('\0')
            .filter(|p| !p.is_empty())
            .map(str::to_string)
            .collect();
        let unclaimed = map.unclaimed(tracked.iter().map(String::as_str));
        assert!(
            unclaimed.is_empty(),
            "add these to a group or to no_test in {}: {unclaimed:?}",
            crate::tests_map::MAP_FILE
        );
    }
}
