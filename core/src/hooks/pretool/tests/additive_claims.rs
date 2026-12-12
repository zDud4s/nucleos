//! `nucleos.tests.yaml` edits that only add claims inside the run's own paths pass without a
//! ticket; every other edit keeps asking for the owner's approval.

use super::*;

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

struct Fixture {
    state: AppState,
    run_id: i64,
    root: std::path::PathBuf,
    _tmp: tempfile::TempDir,
}

impl Fixture {
    async fn new(owned: &[&str]) -> Self {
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
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::write(root.join("src/new.rs"), "").unwrap();
        std::fs::write(root.join("other.rs"), "").unwrap();
        Self {
            state,
            run_id,
            root,
            _tmp: tmp,
        }
    }

    fn file(&self) -> String {
        self.root
            .join("nucleos.tests.yaml")
            .to_str()
            .unwrap()
            .to_owned()
    }

    async fn edit(&self, old: &str, new: &str) -> Decision {
        let input = json!({"file_path": self.file(), "old_string": old, "new_string": new});
        decide(&self.state, self.run_id, "Edit", input).await
    }

    async fn write(&self, content: &str) -> Decision {
        let input = json!({"file_path": self.file(), "content": content});
        decide(&self.state, self.run_id, "Write", input).await
    }
}

fn allowed(decision: &Decision) {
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
    let multi = json!({"file_path": fixture.file(), "edits": [
        {"old_string": "Cargo.toml]", "new_string": "Cargo.toml, src/new.rs]"},
    ]});
    allowed(&decide(&fixture.state, fixture.run_id, "MultiEdit", multi).await);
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
