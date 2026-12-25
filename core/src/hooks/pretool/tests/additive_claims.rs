//! `nucleos.tests.yaml` edits that only add claims inside the run's own paths, or keep both sides
//! of a merge, pass without a ticket; every other edit keeps asking for the owner's approval.

use super::*;
use crate::execution::git_exec::testkit::git_ok;
use std::ffi::OsStr;

mod merge_resolution;

const BASE: &str = "version: 1
tests:
  groups:
    core:
      paths: [core/, Cargo.toml]
      command: bash scripts/gates.sh core
    docs:
      paths:
        - docs/
      command: bash scripts/gates.sh docs
";

pub(super) struct Fixture {
    pub(super) state: AppState,
    pub(super) run_id: i64,
    pub(super) root: std::path::PathBuf,
    _tmp: tempfile::TempDir,
}

/// An empty file at `path` under the fixture's worktree, with its folders.
fn touch(root: &std::path::Path, path: &str) {
    let file = root.join(path);
    std::fs::create_dir_all(file.parent().unwrap()).unwrap();
    std::fs::write(file, "").unwrap();
}

impl Fixture {
    pub(super) async fn new(owned: &[&str]) -> Self {
        let state = test_state().await;
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().to_path_buf();
        let run_id = seed_tree_branch_run_in(&state, "code", owned, &root).await;
        sqlx::query("UPDATE runs SET cwd = ? WHERE id = ?")
            .bind(root.to_str().unwrap())
            .bind(run_id)
            .execute(&state.pool)
            .await
            .unwrap();
        sqlx::query("UPDATE work_nodes SET owned_paths = ? WHERE run_id = ?")
            .bind(serde_json::to_string(owned).unwrap())
            .bind(run_id.to_string())
            .execute(&state.pool)
            .await
            .unwrap();
        std::fs::write(root.join("nucleos.tests.yaml"), BASE).unwrap();
        touch(&root, "src/new.rs");
        touch(&root, "other.rs");
        Self {
            state,
            run_id,
            root,
            _tmp: tmp,
        }
    }

    pub(super) fn file(&self) -> String {
        self.root
            .join("nucleos.tests.yaml")
            .to_str()
            .unwrap()
            .to_owned()
    }

    pub(super) async fn edit(&self, old: &str, new: &str) -> Decision {
        let input = json!({"file_path": self.file(), "old_string": old, "new_string": new});
        decide(&self.state, self.run_id, "Edit", input).await
    }

    pub(super) async fn write(&self, content: &str) -> Decision {
        let input = json!({"file_path": self.file(), "content": content});
        decide(&self.state, self.run_id, "Write", input).await
    }
}

pub(super) fn allowed(decision: &Decision) {
    assert_eq!(decision.decision, "allow", "got {:?}", decision.reason);
    assert!(
        decision.reason.contains("only gains claims"),
        "{:?}",
        decision.reason
    );
}

#[tokio::test]
async fn one_new_file_in_own_paths_in_an_existing_group_is_allowed() {
    let fixture = Fixture::new(&["src/**", "nucleos.tests.yaml"]).await;

    allowed(
        &fixture
            .edit("[core/, Cargo.toml]", "[core/, Cargo.toml, src/new.rs]")
            .await,
    );
    allowed(
        &fixture
            .edit("- docs/\n", "- docs/\n        - src/new.rs\n")
            .await,
    );
    let written = BASE.replace("Cargo.toml]", "Cargo.toml, src/new.rs]");
    allowed(&fixture.write(&written).await);
}

#[tokio::test]
async fn an_edit_that_is_more_than_additive_claims_is_refused() {
    let fixture = Fixture::new(&["src/**", "other.rs", "nucleos.tests.yaml"]).await;
    let refused = |decision: Decision| assert_unapproved(&decision);

    // A new group.
    let group = format!("{BASE}    extra:\n      paths: [src/new.rs]\n      command: true\n");
    refused(fixture.write(&group).await);
    // A changed command.
    refused(fixture.edit("gates.sh docs", "gates.sh nothing").await);
    // A removed entry, and a removed entry hidden behind an added one.
    refused(fixture.edit("[core/, Cargo.toml]", "[core/]").await);
    refused(
        fixture
            .edit("[core/, Cargo.toml]", "[core/, src/new.rs]")
            .await,
    );
    // A moved entry.
    refused(
        fixture
            .edit("[core/, Cargo.toml]", "[Cargo.toml, core/, src/new.rs]")
            .await,
    );
    // A glob, a directory, a missing file, a path outside the fence.
    refused(fixture.edit("Cargo.toml]", "Cargo.toml, src/**]").await);
    refused(fixture.edit("Cargo.toml]", "Cargo.toml, src/]").await);
    refused(
        fixture
            .edit("Cargo.toml]", "Cargo.toml, src/missing.rs]")
            .await,
    );
    refused(
        fixture
            .edit("Cargo.toml]", "Cargo.toml, ../src/new.rs]")
            .await,
    );
    // A whole-file write carrying one more change besides the claim.
    let sneaky = BASE
        .replace("Cargo.toml]", "Cargo.toml, src/new.rs]")
        .replace("version: 1", "version: 2");
    refused(fixture.write(&sneaky).await);
    // An edit that matches nowhere, and YAML that does not parse.
    refused(fixture.edit("no such text", "src/new.rs").await);
    refused(fixture.write("tests: [unclosed").await);
}

#[tokio::test]
async fn a_path_outside_the_fence_or_a_run_without_one_is_refused() {
    let fixture = Fixture::new(&["docs/**", "nucleos.tests.yaml"]).await;
    assert_unapproved(&fixture.edit("Cargo.toml]", "Cargo.toml, src/new.rs]").await);

    let open = Fixture::new(&[]).await;
    assert_unapproved(&open.edit("Cargo.toml]", "Cargo.toml, src/new.rs]").await);
}

/// [`BASE`] with a `reads` list in `core` and a `no_test` list holding a duplicate.
pub(super) const LISTS: &str = "version: 1
tests:
  groups:
    core:
      paths: [core/]
      reads: [core/, VERSION]
      command: bash scripts/gates.sh core
    docs:
      paths: [docs/]
      command: bash scripts/gates.sh docs
  no_test:
    # Run by hand.
    - scripts/queues.py
    - scripts/queues.py
";

async fn with_lists() -> Fixture {
    let fixture = Fixture::new(&["src/**", "nucleos.tests.yaml"]).await;
    std::fs::write(fixture.root.join("nucleos.tests.yaml"), LISTS).unwrap();
    fixture
}

#[tokio::test]
async fn a_new_file_in_reads_is_allowed() {
    let fixture = with_lists().await;

    allowed(&fixture.edit("VERSION]", "VERSION, src/new.rs]").await);
    // A group with no `reads` gains one.
    allowed(
        &fixture
            .edit("[docs/]\n", "[docs/]\n      reads: [src/new.rs]\n")
            .await,
    );
    // One file read by two groups.
    let both = LISTS
        .replace("VERSION]", "VERSION, src/new.rs]")
        .replace("[docs/]\n", "[docs/]\n      reads: [src/new.rs]\n");
    allowed(&fixture.write(&both).await);
}

#[tokio::test]
async fn a_new_file_in_no_test_is_allowed_with_or_without_a_comment() {
    let fixture = with_lists().await;

    let bare = format!("{LISTS}    - src/new.rs\n");
    allowed(&fixture.write(&bare).await);
    let commented = format!("{LISTS}    # Run by hand too.\n    - src/new.rs\n");
    allowed(&fixture.write(&commented).await);
}

#[tokio::test]
async fn a_removal_or_change_around_reads_and_no_test_is_refused() {
    let fixture = with_lists().await;
    let added = format!("{LISTS}    - src/new.rs\n");

    for content in [
        // An entry, or the key, gone from `reads`.
        added.replace("[core/, VERSION]", "[core/]"),
        added.replace("      reads: [core/, VERSION]\n", ""),
        // An entry gone from `no_test`, a duplicate included.
        added.replacen("    - scripts/queues.py\n", "", 1),
        // Another key of a group.
        added.replace("gates.sh core", "gates.sh nothing"),
        added.replace("[docs/]\n", "[docs/]\n      sweep: false\n"),
        // The same file twice in one list, a missing file, a file outside the fence.
        format!("{added}    - src/new.rs\n"),
        format!("{LISTS}    - src/missing.rs\n"),
        format!("{LISTS}    - other.rs\n"),
        LISTS.replace("VERSION]", "VERSION, src/missing.rs]"),
    ] {
        assert_unapproved(&fixture.write(&content).await);
    }
}

pub(super) fn git(fixture: &Fixture, args: &[&str]) -> bool {
    let args: Vec<&OsStr> = args.iter().map(OsStr::new).collect();
    git_ok(&fixture.root, &args)
}

pub(super) fn side(entry: &str) -> String {
    LISTS.replace("VERSION]", &format!("VERSION, {entry}]"))
}

/// A run with no declared paths whose worktree holds a conflicted merge of [`LISTS`]: ours added
/// `ours.rs` to `core.reads`, theirs added `theirs.rs`. Neither file exists.
pub(super) async fn conflicted() -> Fixture {
    conflicted_between(LISTS, &side("ours.rs"), &side("theirs.rs")).await
}

/// A run with no declared paths whose worktree holds a conflicted merge of the two sides over
/// `base`.
pub(super) async fn conflicted_between(base: &str, ours: &str, theirs: &str) -> Fixture {
    let fixture = Fixture::new(&[]).await;
    let commit = |content: &str| {
        std::fs::write(fixture.root.join("nucleos.tests.yaml"), content).unwrap();
        assert!(git(&fixture, &["add", "nucleos.tests.yaml"]));
        assert!(git(&fixture, &["commit", "-qm", "map"]));
    };
    assert!(git(&fixture, &["init", "-q"]));
    for (key, value) in [
        ("user.name", "test"),
        ("user.email", "test@example.invalid"),
        ("core.autocrlf", "false"),
        ("commit.gpgsign", "false"),
    ] {
        assert!(git(&fixture, &["config", key, value]));
    }
    commit(base);
    assert!(git(&fixture, &["checkout", "-qb", "theirs"]));
    commit(theirs);
    assert!(git(&fixture, &["checkout", "-q", "-"]));
    commit(ours);
    assert!(!git(&fixture, &["merge", "theirs"]), "the merge conflicts");
    fixture
}

#[tokio::test]
async fn a_merge_resolution_keeping_both_sides_is_allowed() {
    let fixture = conflicted().await;

    allowed(&fixture.write(&side("ours.rs, theirs.rs")).await);
    allowed(&fixture.write(&side("theirs.rs, ours.rs")).await);
}

#[tokio::test]
async fn a_merge_resolution_that_is_not_the_union_is_refused() {
    let fixture = conflicted().await;
    let union = side("ours.rs, theirs.rs");

    for content in [
        // An entry of either side dropped.
        side("ours.rs"),
        side("theirs.rs"),
        // Something neither side has, and a changed scalar.
        side("ours.rs, theirs.rs, src/new.rs"),
        union.replace("gates.sh docs", "gates.sh nothing"),
        union.replace("[docs/]\n", "[docs/]\n      sweep: false\n"),
    ] {
        assert_unapproved(&fixture.write(&content).await);
    }
}

#[tokio::test]
async fn without_merge_head_the_union_rule_is_not_applied() {
    let fixture = conflicted().await;
    // The markers stay in the file; with no merge in progress the union rule is skipped.
    assert!(git(&fixture, &["merge", "--quit"]));

    assert_unapproved(&fixture.write(&side("ours.rs, theirs.rs")).await);
}
