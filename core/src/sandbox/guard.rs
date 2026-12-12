//! Source guard for the single spawn door: an agent or gate process is started by
//! `sandbox.rs` and by nothing else.
//!
//! A text scan, because there is no type that stops a module from calling `Command::new`. It looks
//! for the primitives that start a tracked child (`spawn_in_own_group`, `TreeKiller::new`) and for
//! a `Command::new` naming an engine CLI. The sites that have not moved behind the door yet sit in
//! [`PENDING_MIGRATION`], which is now empty; the stale check below fails the day an entry stops
//! spawning, so the list can only shrink.

use crate::source_scan;

/// Agent and gate spawn sites still outside the door. The CLI runners and the gate are through it
/// (the gate runner takes its launcher from `sandbox/gate.rs`), so nothing is pending.
const PENDING_MIGRATION: &[(&str, &str)] = &[];

/// Users of the same primitives that start neither an agent nor a gate: git and `gh` transport, and
/// a kill-only sweep. They stay outside the door on purpose.
const NOT_AGENT_OR_GATE: &[(&str, &str)] = &[
    ("execution/git_exec/transport.rs", "git transport"),
    ("integrations/github/exec.rs", "gh transport"),
    ("conductor/sweep.rs", "kill-only sweep of a stale pid"),
];

/// Files that may spawn freely: the door itself and the home of the primitives.
fn is_door_or_primitive(module: &str) -> bool {
    module == "sandbox.rs" || module.starts_with("sandbox/") || module == "process_tree.rs"
}

/// Whether a code line starts a tracked child or an engine CLI.
fn spawns_in_line(line: &str) -> bool {
    let line = line.trim_start();
    if line.starts_with("//") {
        return false;
    }
    line.contains("spawn_in_own_group(")
        || line.contains("TreeKiller::new(")
        || ["claude", "codex", "agy"]
            .iter()
            .any(|cli| line.contains(&format!("Command::new(\"{cli}\"")))
}

/// Whether `source` (production code only) holds a spawn site.
fn spawns_in(source: &str) -> bool {
    source.lines().any(spawns_in_line)
}

/// Every module that spawns, as its `module_path`, outside the door.
fn spawners() -> Vec<String> {
    let mut found = Vec::new();
    for path in source_scan::rust_files() {
        let module = source_scan::module_path(&path);
        if is_door_or_primitive(&module) || source_scan::is_test_only_module(&path) {
            continue;
        }
        let source = std::fs::read_to_string(&path).expect("a source file should be readable");
        if spawns_in(&source_scan::production_code(&source)) {
            found.push(module);
        }
    }
    found.sort();
    found
}

#[test]
fn the_detector_sees_a_spawn_and_ignores_a_comment() {
    assert!(spawns_in("spawn_in_own_group(&mut cmd);"));
    assert!(spawns_in("    let k = TreeKiller::new(pid);"));
    assert!(spawns_in("let c = Command::new(\"codex\");"));
    assert!(!spawns_in(
        "// spawn_in_own_group(&mut cmd) is the door's job"
    ));
    assert!(!spawns_in("let c = Command::new(\"git\");"));
    assert!(!spawns_in("fn spawn_in_own_group_tests() {}"));
}

#[test]
fn no_agent_or_gate_spawn_exists_outside_the_sandbox_door() {
    let allowed: Vec<&str> = PENDING_MIGRATION
        .iter()
        .chain(NOT_AGENT_OR_GATE)
        .map(|(file, _)| *file)
        .collect();
    let offenders: Vec<String> = spawners()
        .into_iter()
        .filter(|module| !allowed.contains(&module.as_str()))
        .collect();
    assert!(
        offenders.is_empty(),
        "these modules start a tracked child outside sandbox.rs: {offenders:?}\n\
         Go through `sandbox::spawn` (spec 2026-09-14, D3). A git/gh transport or a kill-only \
         site belongs in NOT_AGENT_OR_GATE in sandbox/guard.rs, with the reason."
    );
}

/// True when `needle` occurs in `source` not as the tail of a longer identifier
/// (`kill_switch_is_off(` is not `switch_is_off(`).
fn names_standalone(source: &str, needle: &str) -> bool {
    source.match_indices(needle).any(|(at, _)| {
        !source[..at]
            .chars()
            .next_back()
            .is_some_and(|c| c.is_alphanumeric() || c == '_')
    })
}

/// Spec A6: no child CLI survives an ungraceful daemon death, so every module that starts one also
/// puts its pid in the kill-on-close litter (`KEPT_ALIVE`).
#[test]
fn every_module_that_starts_a_cli_holds_it_in_the_litter() {
    let mut callers = Vec::new();
    let mut door_adopts = false;
    for path in source_scan::rust_files() {
        let module = source_scan::module_path(&path);
        if is_door_or_primitive(&module) || source_scan::is_test_only_module(&path) {
            continue;
        }
        let source = std::fs::read_to_string(&path).expect("a source file should be readable");
        let source: String = source_scan::production_code(&source)
            .lines()
            .filter(|line| !line.trim_start().starts_with("//"))
            .collect::<Vec<_>>()
            .join("\n");
        if source.contains("fn start_cli(") {
            // The one launch enrols the child BEFORE its tree killer exists.
            door_adopts = source.contains("spawn_prepared_into(") && source.contains("KEPT_ALIVE");
        } else if names_standalone(&source, "start_cli(") {
            callers.push(module);
        }
    }
    assert!(callers.len() >= 3, "claude, agy and codex: {callers:?}");
    assert!(
        door_adopts,
        "start_cli must put the child in KEPT_ALIVE through the door, or a CLI outlives the daemon"
    );
}

/// The switch is read from the daemon's config directory and no route can change it, so no
/// module outside the sandbox may name the file or the functions that read it.
#[test]
fn nothing_outside_the_sandbox_names_the_switch() {
    let mut offenders = Vec::new();
    for path in source_scan::rust_files() {
        let module = source_scan::module_path(&path);
        if is_door_or_primitive(&module) {
            continue;
        }
        let source = std::fs::read_to_string(&path).expect("a source file should be readable");
        if ["\"sandbox.conf\"", "switch_dir(", "switch_is_off("]
            .iter()
            .any(|needle| names_standalone(&source, needle))
        {
            offenders.push(module);
        }
    }
    assert!(
        offenders.is_empty(),
        "these modules touch the sandbox switch: {offenders:?}"
    );
}

/// Names that only a sandbox repository's folder goes by. The owner's git must never be given one
/// as its working directory: a repository the sandbox account wrote may carry config, hooks and
/// attributes that name programs, and the owner's git would run them as the owner.
const SANDBOX_REPO_MARKERS: &[&str] = &[
    "unit_dir",
    "queue_repo",
    "sandbox_repo",
    "create_unit_repo",
    "create_queue_repo",
    "nucleos-sbx",
];

/// The statement (up to its `;`) of every `Command::new("git")` in `source`.
fn git_statements(source: &str) -> Vec<&str> {
    source
        .match_indices("Command::new(\"git\")")
        .map(|(at, _)| {
            let rest = &source[at..];
            &rest[..rest.find(';').unwrap_or(rest.len())]
        })
        .collect()
}

#[test]
fn the_detector_sees_a_git_pointed_at_a_sandbox_repo() {
    let bad = "let out = Command::new(\"git\").arg(\"-C\").arg(&unit_dir).output();";
    let good = "let out = Command::new(\"git\").arg(\"-C\").arg(root).output();";
    let marked = |source: &str| {
        git_statements(source)
            .iter()
            .any(|s| SANDBOX_REPO_MARKERS.iter().any(|m| s.contains(m)))
    };
    assert!(marked(bad));
    assert!(!marked(good));
}

/// The owner never runs git in a sandbox repository. Outside `sandbox/` (where git goes
/// through the door) no production `Command::new("git")` names a sandbox repo's folder, and the
/// transport git stays on the list of spawners that are neither agent nor gate.
#[test]
fn the_owner_never_runs_git_in_a_sandbox_repo() {
    let mut offenders = Vec::new();
    for path in source_scan::rust_files() {
        let module = source_scan::module_path(&path);
        if is_door_or_primitive(&module) || source_scan::is_test_only_module(&path) {
            continue;
        }
        let source = std::fs::read_to_string(&path).expect("a source file should be readable");
        let production = source_scan::production_code(&source);
        for statement in git_statements(&production) {
            if let Some(marker) = SANDBOX_REPO_MARKERS
                .iter()
                .find(|m| statement.contains(**m))
            {
                offenders.push(format!("{module}: git names `{marker}`"));
            }
        }
    }
    assert!(
        offenders.is_empty(),
        "the owner's git is pointed at a sandbox repo: {offenders:?}\n\
         Go through `sandbox::repo::git_output` (the door), spec 2026-09-14 D11."
    );
    assert!(
        NOT_AGENT_OR_GATE
            .iter()
            .any(|(file, _)| *file == "execution/git_exec/transport.rs"),
        "transport git is the one owner-side spawner that stays on the list"
    );
}

#[test]
fn every_allow_list_entry_still_spawns() {
    let current = spawners();
    let stale: Vec<&str> = PENDING_MIGRATION
        .iter()
        .chain(NOT_AGENT_OR_GATE)
        .map(|(file, _)| *file)
        .filter(|file| !current.iter().any(|module| module == file))
        .collect();
    assert!(
        stale.is_empty(),
        "these allow-list entries no longer spawn, so delete them: {stale:?}"
    );
}
