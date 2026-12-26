use std::path::{Path, PathBuf};
use std::process::Command;

use super::{Action, Facts, Rename, plan, resolve};
use crate::execution::git_exec::testkit::init_contained_repo;
use crate::tree_job::decisions;
use crate::unique_keys::{Compare, FileEntry, Kind, UniqueKeySet};

fn set(kind: Kind, tool: &str) -> UniqueKeySet {
    UniqueKeySet {
        name: "migrations".to_owned(),
        paths: vec!["migrations/*".to_owned()],
        key: r"^(\d+)_".to_owned(),
        compare: Compare::Numeric,
        kind,
        tool: tool.to_owned(),
        environments: Vec::new(),
    }
}

fn entries(paths: &[&str]) -> Vec<FileEntry> {
    paths.iter().map(|p| FileEntry::new(*p)).collect()
}

fn git(repo: &Path, args: &[&str]) -> String {
    let output = Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(args)
        .output()
        .expect("git should start");
    assert!(output.status.success(), "git {args:?} failed");
    String::from_utf8_lossy(&output.stdout).trim().to_owned()
}

fn commit(repo: &Path, files: &[&str]) {
    // Already there on the second commit; a real failure shows in the write below.
    let _ = std::fs::create_dir(repo.join("migrations"));
    for file in files {
        std::fs::write(repo.join("migrations").join(file), format!("-- {file}\n")).unwrap();
    }
    git(repo, &["add", "-A"]);
    git(repo, &["commit", "-m", "migrations"]);
}

/// [`BASE`] holds `base`; the checked-out `feat` adds `branch`.
fn repo(base: &[&str], branch: &[&str]) -> (tempfile::TempDir, PathBuf) {
    let (container, repo) = init_contained_repo("uk-recipes-");
    git(&repo, &["checkout", "-b", "main-under-test"]);
    commit(&repo, base);
    git(&repo, &["checkout", "-b", "feat"]);
    commit(&repo, branch);
    (container, repo)
}

const BASE: &str = "main-under-test";

fn base_tree(repo: &Path) -> String {
    git(repo, &["ls-tree", "-r", BASE])
}

#[tokio::test]
async fn renumbering_never_alters_a_file_on_base_and_keeps_the_branch_order() {
    let pool = crate::testdb::fresh_pool().await;
    let (_dir, repo) = repo(&["0001_a.sql", "0002_b.sql"], &["0002_c.sql", "0003_d.sql"]);
    let before = base_tree(&repo);

    let resolved = resolve(&pool, &repo, BASE, &set(Kind::Sequential, "sqlx"))
        .await
        .unwrap();

    let Action::Renumber {
        renames,
        warning,
        unresolved,
    } = resolved.action
    else {
        panic!("expected a renumbering, got {:?}", resolved.action);
    };
    assert_eq!(
        renames,
        vec![
            Rename {
                from: "migrations/0002_c.sql".into(),
                to: "migrations/0003_c.sql".into()
            },
            Rename {
                from: "migrations/0003_d.sql".into(),
                to: "migrations/0004_d.sql".into()
            },
        ]
    );
    assert!(warning.contains("VersionMissing"));
    assert_eq!(unresolved, None);
    assert_eq!(resolved.decision, None);
    assert_eq!(base_tree(&repo), before);
    assert_eq!(
        git(&repo, &["ls-files", "migrations"]),
        "migrations/0001_a.sql\nmigrations/0002_b.sql\nmigrations/0003_c.sql\nmigrations/0004_d.sql"
    );
    for (file, content) in [
        ("0002_b.sql", "-- 0002_b.sql\n"),
        ("0004_d.sql", "-- 0003_d.sql\n"),
    ] {
        let now = std::fs::read_to_string(repo.join("migrations").join(file)).unwrap();
        assert_eq!(now, content);
    }
}

/// Runs `resolve` and asserts it asked one decision and touched nothing, also when run twice.
async fn assert_only_asks(repo: &Path, set: &UniqueKeySet) {
    let pool = crate::testdb::fresh_pool().await;
    let head = git(repo, &["rev-parse", "HEAD"]);

    let first = resolve(&pool, repo, BASE, set).await.unwrap();
    let again = resolve(&pool, repo, BASE, set).await.unwrap();

    assert!(matches!(first.action, Action::Decide { .. }), "{first:?}");
    assert_eq!(first.decision, again.decision);
    let open = decisions::open(&pool).await.unwrap();
    assert_eq!(open.len(), 1);
    assert_eq!(Some(&open[0].id), first.decision.as_ref());
    assert_eq!(git(repo, &["status", "--porcelain"]), "");
    assert_eq!(git(repo, &["rev-parse", "HEAD"]), head);
}

#[tokio::test]
async fn a_collision_of_base_files_only_opens_a_decision_and_moves_nothing() {
    // The branch's own file takes the next key: no repeat and no gap, so it stays where it is.
    let (_dir, repo) = repo(&["0001_a.sql", "0001_b.sql"], &["0002_c.sql"]);
    assert_only_asks(&repo, &set(Kind::Sequential, "sqlx")).await;
}

#[tokio::test]
async fn a_collision_of_applied_files_only_opens_a_decision() {
    let (_dir, repo) = repo(&["0001_a.sql"], &["0001_b.sql"]);
    // The tag makes the branch's file applied.
    git(&repo, &["tag", "v1"]);
    assert_only_asks(&repo, &set(Kind::Sequential, "sqlx")).await;
}

#[tokio::test]
async fn an_unknown_tool_opens_a_decision_and_changes_no_file() {
    let (_dir, repo) = repo(&["0001_a.sql"], &["0001_b.sql"]);
    assert_only_asks(&repo, &set(Kind::Sequential, "unknown")).await;
}

#[test]
fn a_timestamp_set_does_nothing() {
    let facts = Facts {
        base: entries(&["migrations/5_a.sql"]),
        branch: entries(&["migrations/5_b.sql"]),
        added: vec!["migrations/5_b.sql".into()],
        ..Facts::default()
    };
    assert_eq!(plan(&set(Kind::Timestamp, "sqlx"), &facts), Action::Nothing);
}

#[test]
fn a_hole_already_on_base_is_not_a_collision() {
    let base = entries(&["migrations/1_a.sql", "migrations/3_b.sql"]);
    let mut branch = base.clone();
    branch.push(FileEntry::new("migrations/4_c.sql"));
    let facts = Facts {
        base,
        branch,
        added: vec!["migrations/4_c.sql".into()],
        ..Facts::default()
    };
    assert_eq!(
        plan(&set(Kind::Sequential, "sqlx"), &facts),
        Action::Nothing
    );
}

fn revision(path: &str, id: &str, down: &str) -> FileEntry {
    FileEntry::with_content(path, format!("revision = '{id}'\ndown_revision = {down}\n"))
}

#[test]
fn two_alembic_heads_run_the_merge_command_and_a_merged_graph_does_nothing() {
    let root = revision("migrations/a.py", "a", "None");
    let left = revision("migrations/b.py", "b", "'a'");
    let right = revision("migrations/c.py", "c", "'a'");
    let mut facts = Facts {
        base: vec![root.clone(), left.clone()],
        branch: vec![root, left, right],
        ..Facts::default()
    };
    let graph = set(Kind::Graph, "alembic");

    assert_eq!(
        plan(&graph, &facts),
        Action::Merge {
            command: vec!["alembic".into(), "merge".into(), "heads".into()]
        }
    );

    facts
        .branch
        .push(revision("migrations/d.py", "d", "('b', 'c')"));
    assert_eq!(plan(&graph, &facts), Action::Nothing);
}
