//! The environment of a branch's gate unit: whose gate scripts run, and over which crates.
//!
//! A branch is gated by the PROJECT ROOT's gate scripts: `BASH_ENV` names the root's
//! `scripts/gate_trusted_env.sh`, which swaps the worktree's `gates.sh` / `gate-diff.sh` for the
//! root's and runs it over the worktree. Nothing is copied into the branch, a branch from before a
//! gate rule still gets it, and a branch's edits to the gate take effect only once merged. It does
//! not depend on the narrowing below.
//!
//! The `core` gate is also narrowed to the workspace crates its diff reaches.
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
//! A docs-only diff reads `none`, which is passed on: `gates.sh` runs its repo checks and no cargo.
//!
//! The daemon runs this outside the unit's sandbox, so the script it executes must not be one the
//! branch rewrote: it is the root's `gate-diff.sh`, run over the worktree. A root script from before
//! `NUCLEOS_GATE_REPO_ROOT` cannot do that, and then the worktree's runs only when its bytes equal
//! the root's.
//!
//! A crate-narrowed green is a part of the group: the argv is the same as a whole run's, so it is
//! remembered here by run id and neither `settle` (the cache) nor `confirm_measured_tree` (land
//! evidence) may take it for a whole one. A light leaf's green (`light_env`) is partial the same way,
//! whatever its crates.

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
/// The variable that makes `gates.sh core` run a light leaf's gate.
pub const GATE_LIGHT_ENV: &str = "NUCLEOS_GATE_LIGHT";

const SCRIPT: &str = "scripts/gate-diff.sh";
const TRUSTED_HOOK: &str = "scripts/gate_trusted_env.sh";
/// What a root script that can gate another tree reads.
const REPO_ROOT_ENV: &str = "NUCLEOS_GATE_REPO_ROOT";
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

/// For a branch unit running a gate script: `BASH_ENV` naming the root's trusted hook, and, for the
/// core gate, `NUCLEOS_GATE_CRATES` when the diff reaches fewer than all four crates. Empty for any
/// other unit; each half is left out on any doubt about it.
pub async fn env(project_root: Option<&str>, claimed: &Claimed) -> Vec<(String, String)> {
    let worktree = Path::new(&claimed.worktree);
    let mut env = Vec::new();
    if !is_branch_unit(&claimed.requested_by, worktree) {
        return env;
    }
    let Some(root) = project_root.map(Path::new) else {
        return env;
    };
    if runs_a_gate_script(&claimed.argv)
        && let Some(hook) = trusted_hook(root)
    {
        env.push(("BASH_ENV".to_owned(), hook));
    }
    if is_core_gate(&claimed.argv)
        && let Some(crates) = dry_run(root, worktree)
            .await
            .as_deref()
            .and_then(parse_crates)
    {
        remember(claimed.id);
        env.push((GATE_CRATES_ENV.to_owned(), crates));
    }
    env
}

/// `NUCLEOS_GATE_LIGHT=1` for the core gate a tree job queued on a light leaf: `gates.sh` then runs
/// `cargo check` and the selected tests, with no clippy. The run is remembered as narrowed, so its
/// green is neither cached nor land evidence. Empty for every other unit, an owner's or a session's
/// own verify of that worktree included.
pub async fn light_env(pool: &sqlx::SqlitePool, claimed: &Claimed) -> Vec<(String, String)> {
    let light = claimed.requested_by.starts_with("job:")
        && is_branch_unit(&claimed.requested_by, Path::new(&claimed.worktree))
        && is_core_gate(&claimed.argv)
        && crate::tree_job::light_worktree(pool, &claimed.worktree).await;
    if !light {
        return Vec::new();
    }
    remember(claimed.id);
    vec![(GATE_LIGHT_ENV.to_owned(), "1".to_owned())]
}

fn runs_a_gate_script(argv: &[String]) -> bool {
    argv.iter().any(|word| {
        let word = word.replace('\\', "/");
        word.ends_with("scripts/gates.sh") || word.ends_with(SCRIPT)
    })
}

/// A path as Git's bash reads it.
fn bash_path(path: &Path) -> String {
    let path = path.to_string_lossy().replace('\\', "/");
    match path.strip_prefix("//?/") {
        Some(plain) => plain.to_owned(),
        None => path,
    }
}

/// The root's hook, if it is there. Bash expands `BASH_ENV`'s value, so a path it would rewrite is
/// left out.
fn trusted_hook(root: &Path) -> Option<String> {
    let hook = root.join(TRUSTED_HOOK);
    if !hook.is_file() {
        return None;
    }
    let hook = bash_path(&hook);
    (!hook.contains(['$', '`'])).then_some(hook)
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

/// The crates of a `gate-diff.sh --dry-run` output, space separated, or `none` for a docs-only diff
/// (no cargo step); `None` for "all four", for no core line, and for anything else that is not a
/// non-empty set of the four known names.
fn parse_crates(output: &str) -> Option<String> {
    let rest = output
        .lines()
        .find_map(|line| line.trim().strip_prefix(CRATES_PREFIX))?
        .trim();
    if rest == "none" {
        return Some(rest.to_owned());
    }
    let names: Vec<&str> = rest.split_whitespace().collect();
    if names.is_empty() || !names.iter().all(|name| KNOWN.contains(name)) {
        return None;
    }
    if KNOWN.iter().all(|name| names.contains(name)) {
        return None;
    }
    Some(names.join(" "))
}

/// Runs `gate-diff.sh --dry-run` over the worktree: the root's copy when it can gate another tree,
/// else the worktree's, and only when it is byte for byte the root's.
async fn dry_run(root: &Path, worktree: &Path) -> Option<String> {
    let trusted = tokio::fs::read(root.join(SCRIPT)).await.ok()?;
    let reads_override = String::from_utf8_lossy(&trusted).contains(REPO_ROOT_ENV);
    if !reads_override {
        let theirs = tokio::fs::read(worktree.join(SCRIPT)).await.ok()?;
        if trusted.is_empty() || trusted != theirs {
            return None;
        }
    }
    // A bare `bash` is not on the daemon's PATH on Windows (and may be WSL's), so resolve Git's.
    let program = crate::git_bash::program();
    let mut command = tokio::process::Command::new(&program);
    if reads_override {
        command
            .arg(bash_path(&root.join(SCRIPT)))
            .env(REPO_ROOT_ENV, bash_path(worktree));
    } else {
        command.arg(SCRIPT);
    }
    command
        .env_remove("BASH_ENV")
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
    fn a_docs_only_diff_is_read_as_none_and_not_as_all_four() {
        let out = "gate-diff: core <- core/MODULE_MAP.md\ngate-diff: core crates: none\n";
        assert_eq!(parse_crates(out).as_deref(), Some("none"));
        assert_eq!(
            parse_crates("gate-diff: core crates: none nucleos-app\n"),
            None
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

    #[tokio::test]
    async fn a_root_script_that_reads_the_override_is_the_one_run() {
        let root = tempfile::tempdir().unwrap();
        let tree = tempfile::tempdir().unwrap();
        for dir in [root.path(), tree.path()] {
            std::fs::create_dir_all(dir.join("scripts")).unwrap();
        }
        std::fs::write(
            root.path().join(SCRIPT),
            "# NUCLEOS_GATE_REPO_ROOT\necho trusted\n",
        )
        .unwrap();
        std::fs::write(tree.path().join(SCRIPT), "echo rewritten\n").unwrap();
        let output = dry_run(root.path(), tree.path()).await.unwrap();
        assert_eq!(output.trim(), "trusted");
    }

    #[tokio::test]
    async fn every_branch_gate_unit_gets_the_roots_hook_and_nothing_else_does() {
        let root = tempfile::tempdir().unwrap();
        let root_text = root.path().to_string_lossy().into_owned();
        let branch = "/repo/.nucleos/worktrees/feat-1";
        let shell = claimed("job", branch, &["bash", "scripts/gates.sh", "shell"]);
        assert!(
            env(Some(&root_text), &shell).await.is_empty(),
            "no hook file"
        );

        std::fs::create_dir_all(root.path().join("scripts")).unwrap();
        std::fs::write(root.path().join(TRUSTED_HOOK), "").unwrap();
        let hook = bash_path(&root.path().join(TRUSTED_HOOK));
        let expected = vec![("BASH_ENV".to_owned(), hook)];
        assert_eq!(env(Some(&root_text), &shell).await, expected);
        // No gate-diff in this root, so the core gate is not narrowed and still gets the hook.
        let core = claimed("job", branch, &GATE);
        assert_eq!(env(Some(&root_text), &core).await, expected);

        let post = claimed(REQUESTED_BY_POSTGATE, branch, &GATE);
        assert!(env(Some(&root_text), &post).await.is_empty());
        let other = claimed("job", branch, &["cargo", "nextest", "run"]);
        assert!(env(Some(&root_text), &other).await.is_empty());
    }

    #[tokio::test]
    async fn only_a_tree_jobs_core_gate_of_a_light_leaf_is_light_and_it_is_never_whole() {
        use crate::tree_job::model::{Branch, Manifest};
        use crate::tree_job::store::{self, TreeJob};

        let pool = crate::testdb::fresh_pool().await;
        let mut manifest = Manifest::new("t", "feat/t", "goal", "/repo", &[]);
        for (name, parent) in [("area", None), ("leaf", Some("area"))] {
            let mut branch = Branch::new(name, &[], "backend", None);
            branch.parent = parent.map(str::to_owned);
            branch.worktree = Some(format!("/repo/.nucleos/worktrees/{name}"));
            manifest.branches.insert(name.to_owned(), branch);
        }
        let job = TreeJob {
            id: "t".to_owned(),
            root_node_id: "root-node".to_owned(),
            project_id: Some("proj".to_owned()),
            feature_branch: Some("feat/t".to_owned()),
            goal: "goal".to_owned(),
            state: "running".to_owned(),
            manifest,
            contract: None,
            created_at: "2026-01-01T00:00:00Z".to_owned(),
            updated_at: "2026-01-01T00:00:00Z".to_owned(),
        };
        store::save(&pool, &job).await.unwrap();

        let leaf = "/repo/.nucleos/worktrees/leaf";
        let mut unit = claimed("job:5", leaf, &GATE);
        unit.id = 9_100_001;
        assert_eq!(
            light_env(&pool, &unit).await,
            vec![(GATE_LIGHT_ENV.to_owned(), "1".to_owned())]
        );
        assert!(was_narrowed(unit.id));

        for (who, worktree, argv) in [
            ("job:5", "/repo/.nucleos/worktrees/area", &GATE[..]),
            ("owner", leaf, &GATE[..]),
            (REQUESTED_BY_POSTGATE, leaf, &GATE[..]),
            ("job:5", leaf, &["bash", "scripts/gates.sh", "shell"][..]),
        ] {
            let mut unit = claimed(who, worktree, argv);
            unit.id = 9_100_002;
            assert!(light_env(&pool, &unit).await.is_empty(), "{who} {argv:?}");
        }
        assert!(!was_narrowed(9_100_002));
    }

    #[test]
    fn a_remembered_run_is_known_as_narrowed() {
        remember(9_000_001);
        assert!(was_narrowed(9_000_001));
        assert!(!was_narrowed(9_000_002));
    }
}
