use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};

/// The package this test is *running in*, resolved at runtime and validated by its layout.
///
/// **`env!("CARGO_MANIFEST_DIR")` is baked at compile time, and with a shared target directory that
/// makes it a claim about a different checkout.** A test binary compiled inside a worktree can be
/// reused by the main checkout (or the reverse) whenever the hashes line up. Comparing the baked
/// path to the working directory therefore failed spuriously for unrelated branches, so the baked
/// path is not used at all.
///
/// Cargo sets the working directory of an integration test to the package root, so
/// `current_dir` is the honest answer to *which checkout am I looking at*. It is checked to be the
/// daemon package (`Cargo.toml` here, `MODULE_MAP.md` and `src/main.rs` in `core/` two levels up) so the test never reads from some
/// unrelated directory it happened to be launched in.
fn package_root() -> PathBuf {
    let running_in = std::env::current_dir().expect("the working directory should be readable");
    assert!(
        running_in.join("Cargo.toml").is_file()
            && running_in.join("../../MODULE_MAP.md").is_file()
            && running_in.join("../../src/main.rs").is_file(),
        "this test runs in {}, which is not the nucleos-daemon package root (no Cargo.toml, or no \
         MODULE_MAP.md and src/main.rs two levels up); cargo sets the working directory to the \
         package root, so run it through cargo.",
        running_in.display(),
    );
    running_in
}

/// `core/`, the directory the map and every source root hang from, checked by [`package_root`].
///
/// This file compiles into the `nucleos-daemon` binary's unit tests (see `src/main.rs`), whose
/// package is `core/crates/nucleos-daemon`, two levels below `core/`.
fn core_root() -> PathBuf {
    let package = package_root();
    package
        .parent()
        .and_then(Path::parent)
        .expect("the daemon package sits two levels below core/")
        .to_path_buf()
}

/// Every directory of top-level modules in this package, each with the prefix its files carry in
/// the map: `src/` bare (`runs.rs`), and each crate under `crates/` by its path from here
/// (`crates/nucleos-base/src/storage.rs`), so two crate roots both called `lib.rs` stay two rows.
/// Without the crates a module that moved down would vanish from this check rather than fail it.
fn source_dirs(root: &Path) -> Vec<(String, PathBuf)> {
    let mut dirs = vec![(String::new(), root.join("src"))];
    if let Ok(crates) = fs::read_dir(root.join("crates")) {
        let mut names = crates
            .map(|entry| entry.expect("crate directory entries should be readable"))
            .filter(|entry| entry.path().join("src").is_dir())
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .collect::<Vec<_>>();
        names.sort();
        for name in names {
            dirs.push((
                format!("crates/{name}/src/"),
                root.join("crates").join(&name).join("src"),
            ));
        }
    }
    dirs
}

/// Every `.rs` file under `dir`, at any depth, as its path from `dir` with `/` between folders
/// (`verify/batch.rs`), sorted so a failure lists them in the same order every time.
///
/// Recursive on purpose: a one-level read would miss every file in a module folder and still
/// pass — the quiet green this file exists to refuse.
fn rust_files(dir: &Path) -> Vec<(String, PathBuf)> {
    let mut found = Vec::new();
    let mut pending = vec![(String::new(), dir.to_path_buf())];
    while let Some((prefix, at)) = pending.pop() {
        for entry in fs::read_dir(&at).expect("the source directory should be readable") {
            let entry = entry.expect("source directory entries should be readable");
            let name = entry.file_name().to_string_lossy().into_owned();
            let kind = entry
                .file_type()
                .expect("source file types should be readable");
            if kind.is_dir() {
                pending.push((format!("{prefix}{name}/"), entry.path()));
            } else if kind.is_file() && name.ends_with(".rs") {
                found.push((format!("{prefix}{name}"), entry.path()));
            }
        }
    }
    found.sort();
    found
}

/// The longest responsibility cell a map row may have, in characters (not bytes).
const MODULE_MAP_CELL_MAX_CHARS: usize = 300;

/// The problem with one map row (`| `path` | cell |`), or `None` when its cell fits the cap.
///
/// The cell is the text between the second `|` and the final `|`, stripped.
fn row_cap_problem(line: &str) -> Option<String> {
    let (key, rest) = line.strip_prefix("| `")?.split_once("` |")?;
    let rest = rest.trim_end();
    let cell = rest.strip_suffix('|').unwrap_or(rest).trim();
    let length = cell.chars().count();
    (length > MODULE_MAP_CELL_MAX_CHARS).then(|| {
        format!(
            "core/MODULE_MAP.md row `{key}` has a responsibility cell of {length} characters \
             (max {MODULE_MAP_CELL_MAX_CHARS}): cut the row to one sentence of responsibility; \
             design notes belong in the file's //! comment"
        )
    })
}

/// Every row problem in `rows`, one message per offending row, in row order.
fn row_cap_problems<'a>(rows: impl IntoIterator<Item = &'a str>) -> Vec<String> {
    rows.into_iter().filter_map(row_cap_problem).collect()
}

#[test]
fn every_over_long_row_is_reported_not_just_the_first() {
    let long = "x".repeat(MODULE_MAP_CELL_MAX_CHARS + 1);
    let rows = [
        format!("| `a.rs` | {long} |"),
        "| `b.rs` | short |".to_owned(),
        format!("| `c.rs` | {long} |"),
    ];
    let problems = row_cap_problems(rows.iter().map(String::as_str));
    assert_eq!(problems.len(), 2, "{problems:?}");
    assert!(problems[0].contains("`a.rs`") && problems[1].contains("`c.rs`"));
}

#[test]
fn a_row_cell_of_the_cap_passes_and_one_past_it_fails() {
    let row = |n: usize| format!("| `a.rs` | {} |", "x".repeat(n));
    assert_eq!(row_cap_problem(&row(MODULE_MAP_CELL_MAX_CHARS)), None);
    let problem = row_cap_problem(&row(MODULE_MAP_CELL_MAX_CHARS + 1))
        .expect("a cell one past the cap should be flagged");
    assert!(
        problem.contains("`a.rs`") && problem.contains("301 characters"),
        "{problem}"
    );
    // Characters, not bytes: 300 two-byte characters are within the cap.
    assert_eq!(
        row_cap_problem(&format!("| `a.rs` | {} |", "é".repeat(300))),
        None
    );
}

#[test]
fn the_module_map_matches_the_files_on_disk() {
    let manifest_dir = core_root();
    let map_path = manifest_dir.join("MODULE_MAP.md");

    // No early return for an absent map, on purpose: the map is tracked, so its absence is a broken
    // checkout and `read_to_string` below says so loudly instead of this passing quietly.

    // Only the `## Module map` section counts: a table row elsewhere in the file (a later section, a
    // changelog) must not be able to vouch for a file that has no row in the map itself.
    let whole = fs::read_to_string(&map_path).expect("the module map should be readable");
    let mut in_map = false;
    let map_rows = whole
        .lines()
        .filter(|line| {
            if let Some(heading) = line.strip_prefix("## ") {
                in_map = heading.starts_with("Module map");
            }
            in_map
        })
        .collect::<Vec<_>>();
    let too_long = row_cap_problems(map_rows.iter().copied());
    assert!(too_long.is_empty(), "{}", too_long.join("\n"));
    let mapped_files = map_rows
        .into_iter()
        .filter_map(|line| {
            let field = line.strip_prefix("| `")?.split_once("` |")?.0;
            field.ends_with(".rs").then_some(field.to_owned())
        })
        .collect::<BTreeSet<_>>();

    let source_files = source_dirs(&manifest_dir)
        .into_iter()
        .flat_map(|(prefix, dir)| {
            rust_files(&dir)
                .into_iter()
                .map(move |(file, _)| format!("{prefix}{file}"))
        })
        .collect::<BTreeSet<_>>();

    let on_disk_not_in_map = source_files
        .difference(&mapped_files)
        .cloned()
        .collect::<Vec<_>>();
    let in_map_not_on_disk = mapped_files
        .difference(&source_files)
        .cloned()
        .collect::<Vec<_>>();

    assert!(
        on_disk_not_in_map.is_empty() && in_map_not_on_disk.is_empty(),
        "on disk but not in the map: {on_disk_not_in_map:?}\nin the map but not on disk: {in_map_not_on_disk:?}"
    );
}

/// **The process-wide worktree root is only ever set through something that puts it back.**
///
/// `worktree_root` returns `NUCLEOS_WORKTREE_ROOT` verbatim when it is set, and only falls back to a
/// sibling of the project root when it is not. So a test that sets it with a bare `set_var` and
/// never restores it does not affect only itself: every test that runs afterwards in the same
/// process and provisions a worktree WITHOUT naming a root of its own inherits that one — usually a
/// `TempDir` that has since been deleted. They then share a root, and two of them creating a job
/// with the same id collide on `nucleos/job-<id>`.
///
/// The failure that would produce reads as a bug in worktree adoption and is not one. The hazard
/// reads straight off `worktree_root`; how often it would bite is unknown.
///
/// Each module that needs the variable carries its own `WorktreeRootEnv` guard, which records the
/// previous value and restores it on drop — two `set_var` calls, one in `set` and one in `drop`. So
/// the rule this checks is arithmetic: a file may name the variable twice if it defines the guard,
/// and not at all otherwise. Taking the lock is a separate obligation and a separate check; this one
/// is only about putting the value back.
///
/// A text check because there is no type to hang it on: `std::env::set_var` is available to every
/// module and the thing being forbidden is calling it directly.
#[test]
fn nothing_sets_the_worktree_root_without_restoring_it() {
    // `package_root` and not `env!`, for the reason it documents: a binary built elsewhere would
    // read the other checkout's modules and report on those.
    let files = source_dirs(&core_root())
        .into_iter()
        .flat_map(|(_, dir)| rust_files(&dir))
        .collect::<Vec<_>>();
    let mut offenders = Vec::new();

    for (name, path) in files {
        let text = fs::read_to_string(&path).expect("a source file should be readable");
        // BOTH verbs, and counting `remove_var` is not symmetry for its own sake: the guard's
        // `drop` restores by SETTING the old value or by REMOVING it when there was none, so a
        // module that only ever removed the variable would have zero `set_var` and slip past this
        // check entirely.
        let sets = text.matches(r#"set_var("NUCLEOS_WORKTREE_ROOT""#).count();
        let removes = text
            .matches(r#"remove_var("NUCLEOS_WORKTREE_ROOT""#)
            .count();
        if sets == 0 && removes == 0 {
            continue;
        }
        // Two sets and one remove: `set` writes once, `drop` writes once or removes once.
        let guards = text.contains("struct WorktreeRootEnv");
        if !guards || sets > 2 || removes > 1 {
            offenders.push(format!(
                "{name}: {sets} set(s), {removes} remove(s), guard present: {guards}"
            ));
        }
    }

    assert!(
        offenders.is_empty(),
        "the worktree root is set somewhere that does not restore it: {offenders:?}\n\
         Use that module's `WorktreeRootEnv::set`, which records the previous value and puts it \
         back on drop."
    );
}
