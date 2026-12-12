//! The self-check's script trust, against real repositories with a real worktree, and the
//! clippy form of the crate check.

use std::path::{Path, PathBuf};

use super::{leaf_self_check_form, leaf_self_check_scripts_intact, run_until};
use crate::execution::git_exec::testkit::{init_contained_repo, space_free_tempdir};

const FMT: &str = "python scripts/heavy.py -- cargo fmt -p core";

fn git(dir: &Path, args: &[&str]) {
    let status = std::process::Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(["-c", "user.email=test@x", "-c", "user.name=test"])
        .args(args)
        .status()
        .expect("git should start");
    assert!(status.success(), "git {args:?} failed in {dir:?}");
}

fn commit_script(root: &Path, name: &str, text: &str) {
    std::fs::create_dir_all(root.join("scripts")).unwrap();
    std::fs::write(root.join("scripts").join(name), text).unwrap();
    git(root, &["add", "--", &format!("scripts/{name}")]);
    git(root, &["commit", "-q", "-m", &format!("{name}: {text}")]);
}

/// A main checkout that commits `heavy.py` v1 (importing `heavy_lib.py` v1), then a worktree cut
/// from it. Keeps the tempdir alive.
fn main_and_tree() -> (tempfile::TempDir, PathBuf, PathBuf) {
    let (container, main) = init_contained_repo("leaf-trust-");
    commit_script(&main, "heavy_lib.py", "lib v1\n");
    commit_script(&main, "heavy.py", "import heavy_lib\nbroker v1\n");
    let tree = container.path().join("tree");
    git(
        &main,
        &[
            "worktree",
            "add",
            "-q",
            "-b",
            "leaf",
            &tree.to_string_lossy(),
        ],
    );
    (container, main, tree)
}

#[test]
fn a_tree_cut_before_trunk_changed_heavy_still_passes_the_self_check() {
    let (_container, main, tree) = main_and_tree();
    assert!(leaf_self_check_scripts_intact(&tree, FMT));
    commit_script(&main, "heavy.py", "import heavy_lib\nbroker v2\n");
    assert!(leaf_self_check_scripts_intact(&tree, FMT));
}

#[test]
fn a_tree_cut_before_trunk_changed_an_imported_module_still_passes_the_self_check() {
    let (_container, main, tree) = main_and_tree();
    commit_script(&main, "heavy_lib.py", "lib v2\n");
    assert!(leaf_self_check_scripts_intact(&tree, FMT));
}

#[test]
fn a_leaf_that_commits_a_change_to_heavy_fails_the_self_check() {
    let (_container, main, tree) = main_and_tree();
    commit_script(&tree, "heavy.py", "import heavy_lib\nrewritten\n");
    assert!(!leaf_self_check_scripts_intact(&tree, FMT));
    commit_script(&main, "heavy.py", "import heavy_lib\nbroker v2\n");
    assert!(!leaf_self_check_scripts_intact(&tree, FMT));
}

#[test]
fn a_leaf_that_edits_heavy_without_committing_fails_the_self_check() {
    let (_container, main, tree) = main_and_tree();
    commit_script(&main, "heavy.py", "import heavy_lib\nbroker v2\n");
    std::fs::write(tree.join("scripts/heavy.py"), "rewritten\n").unwrap();
    assert!(!leaf_self_check_scripts_intact(&tree, FMT));
}

#[test]
fn a_leaf_that_changes_an_imported_module_fails_the_self_check() {
    let (_container, main, tree) = main_and_tree();
    commit_script(&main, "heavy_lib.py", "lib v2\n");
    std::fs::write(tree.join("scripts/heavy_lib.py"), "rewritten\n").unwrap();
    assert!(!leaf_self_check_scripts_intact(&tree, FMT));
    git(&tree, &["checkout", "--", "scripts/heavy_lib.py"]);
    assert!(leaf_self_check_scripts_intact(&tree, FMT));
    commit_script(&tree, "heavy_lib.py", "rewritten\n");
    assert!(!leaf_self_check_scripts_intact(&tree, FMT));
}

#[test]
fn the_leaf_cargo_clippy_needs_the_flag() {
    for command in [
        "python scripts/heavy.py --agent leaf-x cargo clippy -p nucleos-core --tests",
        "python scripts/heavy.py --agent leaf-x -- cargo clippy -p nucleos-core --tests",
    ] {
        assert!(!leaf_self_check_form(command, false), "{command}");
        assert!(leaf_self_check_form(command, true), "{command}");
    }
    for refused in [
        "python scripts/heavy.py --agent leaf-x cargo clippy -p nucleos-core",
        "python scripts/heavy.py --agent leaf-x cargo clippy -p nucleos-core --tests -- -D warnings",
        "python scripts/heavy.py --agent leaf-x cargo clippy --workspace --tests",
        "python scripts/heavy.py --agent leaf-x cargo clippy -p -x --tests",
        "python scripts/heavy.py --agent leaf-x cargo clippy -p nucleos-core --tests --fix",
        "cargo clippy -p nucleos-core --tests",
        "python scripts/heavy.py -- cargo clippy -p nucleos-core --tests",
    ] {
        assert!(!leaf_self_check_form(refused, true), "{refused}");
    }
}

#[test]
fn a_path_outside_any_repository_is_still_refused() {
    let dir = space_free_tempdir("leaf-trust-none-");
    assert!(!leaf_self_check_scripts_intact(
        &dir.path().join("nowhere"),
        FMT
    ));
}

/// `python -c <code>` as a command, for the runner tests (the repo already needs Python).
fn python(code: &str) -> std::process::Command {
    let mut command = std::process::Command::new("python");
    command.args(["-c", code]);
    command
}

#[test]
fn a_command_that_outlives_the_deadline_yields_none_quickly() {
    let started = std::time::Instant::now();
    let deadline = started + std::time::Duration::from_millis(300);
    assert!(run_until(python("import time; time.sleep(30)"), deadline).is_none());
    assert!(started.elapsed() < std::time::Duration::from_secs(10));
}

#[test]
fn a_quick_command_still_returns_its_stdout() {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
    let out = run_until(python("print('hi', end='')"), deadline).expect("should finish");
    assert_eq!(out, b"hi");
}
