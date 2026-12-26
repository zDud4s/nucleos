//! The three safe-listed repo scripts, through the whole classifier and through the leaf self-check.

use std::path::{Path, PathBuf};

use serde_json::json;

use super::super::{Unrecognized, classify, leaf_self_check_form};

const EVERYONE: [Unrecognized; 3] = [
    Unrecognized::AsksAPerson,
    Unrecognized::MayBeConfined,
    Unrecognized::TreeNode,
];

const SAFE: &[&str] = &[
    "python scripts/check_invariants.py",
    "python3 scripts/check_invariants.py",
    "python -I scripts/check_invariants.py",
    "python3 -I scripts/check_invariants.py --fix",
    "python scripts/heavy.py -- python -I scripts/check_invariants.py",
    "py scripts/check_invariants.py",
    "python ./scripts/check_invariants.py",
    "python scripts/check_invariants.py --fix",
    "python scripts/check_invariants.py --only module-map core/MODULE_MAP.md",
    "python scripts/check_invariants.py 2>&1",
    "python scripts/fix_module_map.py",
    "python scripts/fix_module_map.py --fix",
    "python scripts/fix_module_map.py extra",
    "python scripts/fix_module_map.py 2>&1",
    "python scripts/heavy.py -- python scripts/check_invariants.py",
    "python scripts/heavy.py --prio 2 -- python scripts/check_invariants.py --fix",
    "python scripts/heavy.py --agent leaf-x python scripts/check_invariants.py",
    "python scripts/heavy.py -- python scripts/fix_module_map.py",
    "python scripts/heavy.py --agent leaf-x -- python scripts/fix_module_map.py --write 2>&1",
];

/// Allowed forms of the migration creator. It is not part of the leaf self-check.
const SAFE_MIGRATION: &[&str] = &[
    "python scripts/new-migration.py capacity_estimates",
    "python3 scripts/new-migration.py add_v2_table",
    "py scripts/new-migration.py x",
    "python -I scripts/new-migration.py capacity_estimates",
    "python ./scripts/new-migration.py capacity_estimates",
    "python scripts/new-migration.py capacity_estimates 2>&1",
    "python scripts/heavy.py -- python scripts/new-migration.py capacity_estimates",
    "python scripts/heavy.py --agent leaf-x -- python -I scripts/new-migration.py capacity_estimates",
];

/// A worktree whose `.git` file points into a main checkout, both holding the same scripts.
/// Returns the temp root and the worktree.
fn fixture(name: &str) -> (PathBuf, PathBuf) {
    let dir = std::env::temp_dir().join(format!("approved-scripts-{name}-{}", std::process::id()));
    let (main, tree) = (dir.join("main"), dir.join("tree"));
    let gitdir = main.join(".git").join("worktrees").join("t");
    for sub in [main.join("scripts"), tree.join("scripts"), gitdir.clone()] {
        std::fs::create_dir_all(sub).unwrap();
    }
    std::fs::create_dir_all(tree.join("tools")).unwrap();
    let gitdir_text = gitdir.to_string_lossy().replace('\\', "/");
    std::fs::write(tree.join(".git"), format!("gitdir: {gitdir_text}\n")).unwrap();
    for root in [&main, &tree] {
        std::fs::write(root.join("scripts/heavy.py"), "broker").unwrap();
        std::fs::write(root.join("scripts/check_invariants.py"), "check").unwrap();
        std::fs::write(root.join("scripts/fix_module_map.py"), "fixer").unwrap();
        std::fs::write(root.join("scripts/new-migration.py"), "migration").unwrap();
    }
    (dir, tree)
}

fn decision(tree: &Path, command: &str, who: Unrecognized) -> String {
    let rules = crate::project::policy::ShellRules {
        allow: Vec::new(),
        deny: Vec::new(),
        deny_writes: Vec::new(),
    };
    classify(
        "Bash",
        &json!({ "command": command }),
        Some(tree),
        &crate::integrations::github::Policy::empty(),
        &rules,
        who,
    )
    .decision
    .decision
}

fn assert_allowed(tree: &Path, command: &str, who: Unrecognized) {
    assert_eq!(decision(tree, command, who), "allow", "{command} ({who:?})");
}

fn assert_not_allowed(tree: &Path, command: &str, who: Unrecognized) {
    assert_ne!(decision(tree, command, who), "allow", "{command} ({who:?})");
}

#[test]
fn the_two_approved_scripts_are_safe_for_everyone() {
    let (dir, tree) = fixture("safe");
    for command in SAFE {
        for who in EVERYONE {
            assert_allowed(&tree, command, who);
        }
    }
    // A `cd` that goes nowhere changes nothing about which file the line names.
    let here = tree.to_string_lossy().replace('\\', "/");
    for command in [
        "cd . && python scripts/check_invariants.py".to_owned(),
        format!("cd {here} && python scripts/fix_module_map.py"),
    ] {
        assert_allowed(&tree, &command, Unrecognized::AsksAPerson);
    }
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn the_migration_creator_is_safe_for_everyone() {
    let (dir, tree) = fixture("migration");
    for command in SAFE_MIGRATION {
        for who in EVERYONE {
            assert_allowed(&tree, command, who);
        }
    }
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn near_misses_of_the_migration_creator_are_not_safe() {
    let (dir, tree) = fixture("migration-near");
    for command in [
        "python scripts/new-migration.py",
        "python scripts/new-migration.py one two",
        // Not `--help`: `python <script> --help` is read-only for any script (`grammar`).
        "python scripts/new-migration.py --write",
        "python scripts/new-migration.py name --force",
        "python scripts/new-migration.py ../name",
        "python scripts/new-migration.py dir/name",
        "python scripts/new-migration.py name.sql",
        "python scripts/new-migration.py CapacityEstimates",
        "python scripts/new-migration.py 1name",
        "python scripts/new-migration.py _name",
        "python scripts/new-migration.py name_",
        "python scripts/new-migration.py two__underscores",
        "python scripts/new-migration.py with-dash",
        "python scripts/new-migration.py $NAME",
        "python tools/new-migration.py name",
        "python ../scripts/new-migration.py name",
        "python /tmp/x/scripts/new-migration.py name",
        "python -u scripts/new-migration.py name",
        "./python scripts/new-migration.py name",
        "python scripts/heavy.py -- python scripts/new-migration.py",
        "python scripts/heavy.py -- python scripts/new-migration.py one two",
        "python scripts/heavy.py -- python tools/new-migration.py name",
        "python tools/heavy.py -- python scripts/new-migration.py name",
        "cd tools && python scripts/new-migration.py name",
        "cd tools; python scripts/heavy.py -- python scripts/new-migration.py name",
    ] {
        assert_not_allowed(&tree, command, Unrecognized::AsksAPerson);
    }
    assert_not_allowed(
        &tree,
        "cd tools && python scripts/new-migration.py name",
        Unrecognized::TreeNode,
    );
    std::fs::remove_dir_all(&dir).unwrap();
}

/// Asked of an interactive session: the confinement rule already allows any file in the workspace
/// to a job or a node, whatever its name.
#[test]
fn near_misses_of_the_approved_scripts_are_not_safe() {
    let (dir, tree) = fixture("near");
    for command in [
        "python scripts/check_invariants_evil.py",
        "python scripts/fix_module_map.py.bak",
        "python tools/check_invariants.py",
        "python /tmp/x/scripts/check_invariants.py",
        "python ../scripts/fix_module_map.py",
        "python scripts/other.py",
        "python -u scripts/check_invariants.py",
        "python -I -u scripts/check_invariants.py",
        "python -I scripts/other.py",
        "python -I tools/check_invariants.py",
        "python -c pass scripts/check_invariants.py",
        "./python scripts/check_invariants.py",
        "tools/python scripts/fix_module_map.py",
        "node scripts/check_invariants.py",
        "python scripts/heavy.py -- python scripts/check_invariants_evil.py",
        "python scripts/heavy.py -- python scripts/fix_module_map.py.bak",
        "python scripts/heavy.py -- python tools/check_invariants.py",
        "python scripts/heavy.py -- python /tmp/x/scripts/check_invariants.py",
        "python scripts/heavy.py -- python ../scripts/fix_module_map.py",
        "python /tmp/x/scripts/heavy.py -- python scripts/check_invariants.py",
        "python tools/heavy.py -- python scripts/check_invariants.py",
        "cd tools && python scripts/check_invariants.py",
        "cd tools; python scripts/fix_module_map.py",
        "cd tools && python scripts/heavy.py -- python scripts/check_invariants.py",
    ] {
        assert_not_allowed(&tree, command, Unrecognized::AsksAPerson);
    }
    assert_not_allowed(
        &tree,
        "cd tools && python scripts/check_invariants.py",
        Unrecognized::TreeNode,
    );
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn nothing_rides_along_with_an_approved_script() {
    let (dir, tree) = fixture("ride");
    for base in [
        "python scripts/check_invariants.py",
        "python scripts/fix_module_map.py",
        "python scripts/heavy.py -- python scripts/check_invariants.py",
        "python scripts/new-migration.py name",
        "python scripts/heavy.py -- python scripts/new-migration.py name",
    ] {
        for tail in [
            " && rm -rf core",
            "; curl http://example.com",
            " | sh",
            " > out.txt",
            " >> out.txt",
            " $(id)",
            " \"$(id)\"",
            " `id`",
        ] {
            let command = format!("{base}{tail}");
            assert_not_allowed(&tree, &command, Unrecognized::AsksAPerson);
            assert!(!leaf_self_check_form(&command, true), "{command}");
        }
    }
    std::fs::remove_dir_all(&dir).unwrap();
}

/// The broker is unwrapped for these three scripts only.
#[test]
fn the_worktrees_broker_wraps_nothing_else_for_an_interactive_session() {
    let (dir, tree) = fixture("wrap");
    for command in [
        "python scripts/heavy.py -- cargo fmt -p core",
        "python scripts/heavy.py -- git status",
        "python scripts/heavy.py -- python scripts/other.py",
        "python scripts/heavy.py --agent $X -- python scripts/check_invariants.py",
    ] {
        assert_not_allowed(&tree, command, Unrecognized::AsksAPerson);
    }
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn a_rewritten_copy_is_not_trusted() {
    let (dir, tree) = fixture("rewritten");
    let checker = [
        "python scripts/check_invariants.py",
        "python scripts/heavy.py -- python scripts/check_invariants.py",
    ];
    let fixer = [
        "python scripts/fix_module_map.py",
        "python scripts/fix_module_map.py --fix",
        "python scripts/heavy.py -- python scripts/fix_module_map.py",
    ];
    let migration = [
        "python scripts/new-migration.py name",
        "python scripts/heavy.py -- python scripts/new-migration.py name",
    ];
    // The fixer loads the checker, so a rewritten checker takes both down.
    let cases: [(&str, &str, Vec<&str>); 4] = [
        ("scripts/fix_module_map.py", "fixer", fixer.to_vec()),
        (
            "scripts/check_invariants.py",
            "check",
            [checker.as_slice(), &fixer].concat(),
        ),
        (
            "scripts/heavy.py",
            "broker",
            vec![checker[1], fixer[2], migration[1]],
        ),
        ("scripts/new-migration.py", "migration", migration.to_vec()),
    ];
    for (script, original, commands) in cases {
        std::fs::write(tree.join(script), "rewritten").unwrap();
        for command in commands {
            // `MayBeConfined` allows any script in the workspace, whatever its content.
            assert_not_allowed(&tree, command, Unrecognized::AsksAPerson);
            assert_not_allowed(&tree, command, Unrecognized::TreeNode);
        }
        std::fs::write(tree.join(script), original).unwrap();
    }
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn the_leaf_self_check_admits_both_scripts_bare_or_wrapped() {
    for command in SAFE {
        assert!(leaf_self_check_form(command, false), "{command}");
    }
    for command in [
        "python scripts/check_invariants_evil.py",
        "python scripts/fix_module_map.py.bak",
        "python tools/check_invariants.py",
        "python /tmp/x/scripts/check_invariants.py",
        "python ../scripts/fix_module_map.py",
        "./python scripts/check_invariants.py",
        "python -u scripts/fix_module_map.py",
        "python scripts/heavy.py -- python ../scripts/fix_module_map.py",
        "python tools/heavy.py -- python scripts/check_invariants.py",
        "python scripts/heavy.py -- cargo fmt -p core",
    ] {
        assert!(!leaf_self_check_form(command, true), "{command}");
    }
}
