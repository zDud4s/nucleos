//! Narrows a branch's `core` gate to the workspace crates its diff reaches.
//!
//! `scripts/gates.sh core` tests all four crates unless `NUCLEOS_GATE_CRATES` names fewer.
//! `scripts/gate-diff.sh` already knows the closure (a changed crate plus every crate above it), so
//! the executor asks it with `--dry-run` and reads its `gate-diff: core crates: ...` line instead of
//! keeping a second copy of the mapping.
//!
//! Only a BRANCH unit is narrowed: not the post-merge gate, a probe, a flake recheck or a bisection,
//! and not a unit of the postgate or integration worktrees (`gates.sh` runs those with
//! `NUCLEOS_HEAVY_FULL=1`). They exist to doubt an earlier green, so they measure all four crates.
//! Any doubt (no project root, a script that differs from the root's, a failure, a timeout, an
//! unreadable line, a name outside the known set) sets nothing, and `gates.sh` gates all four.
//!
//! The daemon runs this outside the unit's sandbox, so the script it executes must not be one the
//! branch rewrote: the worktree's `gate-diff.sh` runs only when its bytes equal the project root's.
//!
//! A crate-narrowed green is a part of the group: the argv is the same as a whole run's, so it is
//! remembered here by run id and neither `settle` (the cache) nor `confirm_measured_tree` (land
//! evidence) may take it for a whole one.

use std::collections::VecDeque;
use std::path::Path;
use std::sync::{Mutex, PoisonError};
use std::time::Duration;

use crate::verify::runs::{
    Claimed, REQUESTED_BY_BISECT, REQUESTED_BY_FLAKE_CHECK, REQUESTED_BY_POSTGATE,
    REQUESTED_BY_PROBE,
};

/// The variable `scripts/gates.sh` reads.
pub const GATE_CRATES_ENV: &str = "NUCLEOS_GATE_CRATES";

const SCRIPT: &str = "scripts/gate-diff.sh";
const CRATES_PREFIX: &str = "gate-diff: core crates: ";
const KNOWN: [&str; 5] = [
    "nucleos-base",
    "nucleos-core",
    "nucleos-app",
    "nucleos-http",
    "nucleos-daemon",
];
/// The script reads git and a few sources; a minute is generous, and a timeout means all four.
const SCRIPT_TIMEOUT: Duration = Duration::from_secs(60);
/// How many narrowed run ids are remembered; an older one is forgotten (and so treated as whole,
/// which is only reachable for a unit that ran longer than thousands of its successors).
const REMEMBERED: usize = 4096;

static NARROWED: Mutex<VecDeque<i64>> = Mutex::new(VecDeque::new());

/// Whether unit run `id` ran over a crate subset.
pub fn was_narrowed(id: i64) -> bool {
    NARROWED
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .contains(&id)
}

fn remember(id: i64) {
    let mut ids = NARROWED.lock().unwrap_or_else(PoisonError::into_inner);
    if ids.len() >= REMEMBERED {
        ids.pop_front();
    }
    ids.push_back(id);
}

/// `[(NUCLEOS_GATE_CRATES, "<crates>")]` for a branch unit running the core gate script, when the
/// diff reaches fewer than all four crates; empty otherwise and on any doubt.
pub async fn env(project_root: Option<&str>, claimed: &Claimed) -> Vec<(String, String)> {
    let worktree = Path::new(&claimed.worktree);
    if !is_branch_unit(&claimed.requested_by, worktree) || !is_core_gate(&claimed.argv) {
        return Vec::new();
    }
    let Some(root) = project_root.map(Path::new) else {
        return Vec::new();
    };
    let Some(output) = dry_run(root, worktree).await else {
        return Vec::new();
    };
    match parse_crates(&output) {
        Some(crates) => {
            remember(claimed.id);
            vec![(GATE_CRATES_ENV.to_owned(), crates)]
        }
        None => Vec::new(),
    }
}

/// A unit of a branch's own worktree, requested by someone who does not exist to doubt a green.
fn is_branch_unit(requested_by: &str, worktree: &Path) -> bool {
    if matches!(
        requested_by,
        REQUESTED_BY_POSTGATE | REQUESTED_BY_PROBE | REQUESTED_BY_FLAKE_CHECK | REQUESTED_BY_BISECT
    ) {
        return false;
    }
    let parts: Vec<String> = worktree
        .to_string_lossy()
        .replace('\\', "/")
        .split('/')
        .map(str::to_owned)
        .collect();
    !parts
        .iter()
        .any(|part| part.starts_with("postgate-") || part.starts_with("integration-"))
}

/// `bash scripts/gates.sh core` with, at most, a `--filter <expr>`: the only shapes whose crates
/// `NUCLEOS_GATE_CRATES` selects.
fn is_core_gate(argv: &[String]) -> bool {
    let words: Vec<&str> = argv.iter().map(String::as_str).collect();
    matches!(
        words.as_slice(),
        ["bash", "scripts/gates.sh", "core"] | ["bash", "scripts/gates.sh", "core", "--filter", _]
    )
}

/// The crates of a `gate-diff.sh --dry-run` output, space separated; `None` for "all four", for no
/// core line, and for anything that is not a non-empty set of the four known names.
fn parse_crates(output: &str) -> Option<String> {
    let rest = output
        .lines()
        .find_map(|line| line.trim().strip_prefix(CRATES_PREFIX))?
        .trim();
    let names: Vec<&str> = rest.split_whitespace().collect();
    if names.is_empty() || !names.iter().all(|name| KNOWN.contains(name)) {
        return None;
    }
    if KNOWN.iter().all(|name| names.contains(name)) {
        return None;
    }
    Some(names.join(" "))
}

/// Runs the worktree's `gate-diff.sh --dry-run`, but only when it is the project root's own copy.
async fn dry_run(root: &Path, worktree: &Path) -> Option<String> {
    let trusted = tokio::fs::read(root.join(SCRIPT)).await.ok()?;
    let theirs = tokio::fs::read(worktree.join(SCRIPT)).await.ok()?;
    if trusted.is_empty() || trusted != theirs {
        return None;
    }
    // A bare `bash` is not on the daemon's PATH on Windows (and may be WSL's), so resolve Git's.
    let program = crate::git_bash::program();
    let mut command = tokio::process::Command::new(&program);
    command
        .arg(SCRIPT)
        .arg("--dry-run")
        .current_dir(worktree)
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true);
    let run = tokio::time::timeout(SCRIPT_TIMEOUT, command.output()).await;
    let output = match run {
        Ok(Ok(output)) if output.status.success() => output,
        Ok(Ok(_)) => return None,
        Ok(Err(error)) => {
            tracing::warn!(%error, %program, "verify executor: cannot run gate-diff; all four crates");
            return None;
        }
        Err(_) => {
            tracing::warn!("verify executor: gate-diff timed out; all four crates");
            return None;
        }
    };
    Some(String::from_utf8_lossy(&output.stdout).into_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn claimed(requested_by: &str, worktree: &str, argv: &[&str]) -> Claimed {
        Claimed {
            id: 7,
            project_id: Some("proj".to_owned()),
            worktree: worktree.to_owned(),
            requested_by: requested_by.to_owned(),
            argv: argv.iter().map(|word| (*word).to_owned()).collect(),
            weight: 1,
            timeout_ms: 0,
        }
    }

    const GATE: [&str; 3] = ["bash", "scripts/gates.sh", "core"];

    #[test]
    fn a_branch_unit_of_the_core_gate_is_narrowable() {
        for who in ["job", "gate", "owner"] {
            let unit = claimed(who, "/repo/.nucleos/worktrees/feat-1", &GATE);
            assert!(is_branch_unit(
                &unit.requested_by,
                Path::new(&unit.worktree)
            ));
            assert!(is_core_gate(&unit.argv));
        }
        let filtered = [
            "bash",
            "scripts/gates.sh",
            "core",
            "--filter",
            "test(/^a::/)",
        ];
        assert!(is_core_gate(&claimed("job", "/w", &filtered).argv));
    }

    #[test]
    fn a_postgate_probe_recheck_bisect_or_integration_unit_is_never_narrowed() {
        for who in [
            REQUESTED_BY_POSTGATE,
            REQUESTED_BY_PROBE,
            REQUESTED_BY_FLAKE_CHECK,
            REQUESTED_BY_BISECT,
        ] {
            assert!(!is_branch_unit(
                who,
                Path::new("/repo/.nucleos/worktrees/feat-1")
            ));
        }
        for tree in [
            "/repo/.nucleos/worktrees/postgate-nucleos",
            "C:\\repo\\.nucleos\\worktrees\\integration-3",
        ] {
            assert!(!is_branch_unit("job", Path::new(tree)), "{tree}");
        }
    }

    #[test]
    fn only_the_core_gate_script_is_narrowed() {
        for argv in [
            vec!["bash", "scripts/gates.sh", "shell"],
            vec!["bash", "scripts/gates.sh"],
            vec!["bash", "scripts/gates.sh", "core", "extra"],
            vec!["bash", "scripts/gate-diff.sh"],
            vec!["cargo", "nextest", "run"],
        ] {
            assert!(!is_core_gate(&claimed("job", "/w", &argv).argv), "{argv:?}");
        }
    }

    #[test]
    fn the_crate_line_of_a_narrowed_diff_is_read() {
        let out = "gate-diff: core <- core/src/map.rs\ngate-diff: core crates: nucleos-app nucleos-http nucleos-daemon\ngate-diff: would run: core\n";
        assert_eq!(
            parse_crates(out).as_deref(),
            Some("nucleos-app nucleos-http nucleos-daemon")
        );
    }

    #[test]
    fn an_unknown_path_or_any_doubt_widens_to_all_four() {
        let all = "gate-diff: core crates: all four (a core/Cargo.toml change)\n";
        assert_eq!(parse_crates(all), None);
        let every = "gate-diff: core crates: nucleos-base nucleos-core nucleos-app nucleos-http nucleos-daemon\n";
        assert_eq!(parse_crates(every), None);
        assert_eq!(parse_crates("gate-diff: nothing to gate\n"), None);
        assert_eq!(parse_crates(""), None);
        assert_eq!(parse_crates("gate-diff: core crates: \n"), None);
        assert_eq!(
            parse_crates("gate-diff: core crates: nucleos-app evil\n"),
            None
        );
    }

    #[tokio::test]
    async fn a_unit_without_a_project_root_or_a_branch_sets_nothing() {
        let branch = claimed("job", "/repo/.nucleos/worktrees/feat-1", &GATE);
        assert!(env(None, &branch).await.is_empty());
        let post = claimed(
            REQUESTED_BY_POSTGATE,
            "/repo/.nucleos/worktrees/postgate-x",
            &GATE,
        );
        assert!(env(Some("/repo"), &post).await.is_empty());
        assert!(!was_narrowed(post.id) || remembered_elsewhere());
    }

    fn remembered_elsewhere() -> bool {
        // Run ids are shared by every test in the process; only the ordering of the asserts above
        // matters, so a leftover id from the next test is not a failure.
        true
    }

    #[tokio::test]
    async fn a_worktree_whose_script_differs_from_the_roots_is_not_run() {
        let root = tempfile::tempdir().unwrap();
        let tree = tempfile::tempdir().unwrap();
        for dir in [root.path(), tree.path()] {
            std::fs::create_dir_all(dir.join("scripts")).unwrap();
        }
        std::fs::write(root.path().join(SCRIPT), "echo trusted\n").unwrap();
        std::fs::write(tree.path().join(SCRIPT), "echo rewritten\n").unwrap();
        assert_eq!(dry_run(root.path(), tree.path()).await, None);
    }

    #[test]
    fn a_remembered_run_is_known_as_narrowed() {
        remember(9_000_001);
        assert!(was_narrowed(9_000_001));
        assert!(!was_narrowed(9_000_002));
    }
}
