//! Tests of the re-key of legacy `.ai/specs/X` rows to `<state_dir>/specs/X`.

use std::fs;
use std::path::Path;

use sqlx::SqlitePool;

use crate::spec_backlog::model::{
    CriterionKind, CriterionStatus, DepSource, NewCriterion, Spec, SpecStatus, spec_id,
};
use crate::spec_backlog::scan::{ScanRoots, scan};
use crate::spec_backlog::store::{
    add_dep, add_question, get_spec, list_criteria, list_deps, list_questions,
    list_specs_by_project, replace_criteria,
};

const PROJECT: Option<&str> = Some("proj-1");
const BODY: &[u8] = b"# Alpha\nbody\n";

struct Dirs {
    project: tempfile::TempDir,
    state: tempfile::TempDir,
}

impl Dirs {
    fn new() -> Self {
        Self {
            project: tempfile::tempdir().unwrap(),
            state: tempfile::tempdir().unwrap(),
        }
    }

    fn roots(&self) -> ScanRoots {
        ScanRoots {
            project_root: Some(self.project.path().to_path_buf()),
            state_dir: Some(self.state.path().to_path_buf()),
        }
    }

    fn write_legacy(&self, name: &str) {
        write(&self.project.path().join(".ai").join("specs"), name);
    }

    fn write_state(&self, name: &str) {
        write(&self.state.path().join("specs"), name);
    }

    fn remove_legacy(&self, name: &str) {
        let specs = self.project.path().join(".ai").join("specs");
        fs::remove_file(specs.join(name)).unwrap();
    }
}

fn write(dir: &Path, name: &str) {
    fs::create_dir_all(dir).unwrap();
    fs::write(dir.join(name), BODY).unwrap();
}

fn legacy_id(name: &str) -> String {
    spec_id(PROJECT, &format!(".ai/specs/{name}"))
}

fn state_id(name: &str) -> String {
    spec_id(PROJECT, &format!("<state_dir>/specs/{name}"))
}

async fn run_scan(pool: &SqlitePool, dirs: &Dirs) {
    scan(pool, PROJECT, &dirs.roots()).await.unwrap();
}

async fn stored(pool: &SqlitePool, id: &str) -> Spec {
    get_spec(pool, id).await.unwrap().expect("spec row")
}

async fn criteria(pool: &SqlitePool, id: &str, texts: &[&str]) {
    let items: Vec<NewCriterion> = texts
        .iter()
        .map(|text| NewCriterion {
            text: (*text).to_owned(),
            kind: CriterionKind::Behavior,
            verify_hint: None,
            status: CriterionStatus::Open,
        })
        .collect();
    replace_criteria(pool, id, "sha", &items).await.unwrap();
}

async fn insert_claim(pool: &SqlitePool, key: &str) {
    sqlx::query(
        "INSERT INTO task_claims (project_id, task_key, kind, title, status, created_at) \
         VALUES ('proj-1', ?, 'declared', 'item', 'open', '2026-11-09T00:00:00Z')",
    )
    .bind(key.to_owned())
    .execute(pool)
    .await
    .unwrap();
}

async fn spec_claims(pool: &SqlitePool) -> Vec<String> {
    sqlx::query_scalar(
        "SELECT task_key FROM task_claims WHERE task_key LIKE 'spec-item:%' ORDER BY task_key",
    )
    .fetch_all(pool)
    .await
    .unwrap()
}

async fn incidents(pool: &SqlitePool) -> i64 {
    sqlx::query_scalar("SELECT COUNT(*) FROM task_claims WHERE task_key LIKE 'topic:spec-rekey-%'")
        .fetch_one(pool)
        .await
        .unwrap()
}

async fn count(pool: &SqlitePool, sql: &'static str, id: &str) -> i64 {
    sqlx::query_scalar(sql)
        .bind(id.to_owned())
        .fetch_one(pool)
        .await
        .unwrap()
}

#[tokio::test]
async fn rekey_moves_a_spec_with_all_its_children() {
    let pool = crate::testdb::fresh_pool().await;
    let dirs = Dirs::new();
    dirs.write_legacy("alpha.md");
    dirs.write_legacy("beta.md");
    run_scan(&pool, &dirs).await;
    let (old, other) = (legacy_id("alpha.md"), legacy_id("beta.md"));
    criteria(&pool, &old, &["one", "two"]).await;
    add_dep(&pool, &old, &other, DepSource::Owner)
        .await
        .unwrap();
    add_dep(&pool, &other, &old, DepSource::Owner)
        .await
        .unwrap();
    add_question(&pool, &old, "why?").await.unwrap();
    for sql in [
        "INSERT INTO spec_extraction_runs (spec_id, run_id, created_at) \
         VALUES (?, 'run-1', '2026-11-09T00:00:00Z')",
        "INSERT INTO spec_finish_cancels (spec_id, created_at) \
         VALUES (?, '2026-11-09T00:00:00Z')",
    ] {
        sqlx::query(sql)
            .bind(old.clone())
            .execute(&pool)
            .await
            .unwrap();
    }
    insert_claim(&pool, "spec-item:.ai/specs/alpha.md#1").await;
    insert_claim(&pool, "spec-item:.ai/specs/beta.md#1").await;
    dirs.remove_legacy("alpha.md");
    dirs.write_state("alpha.md");

    run_scan(&pool, &dirs).await;

    let new = state_id("alpha.md");
    assert!(get_spec(&pool, &old).await.unwrap().is_none());
    let moved = stored(&pool, &new).await;
    assert_eq!(moved.path, "<state_dir>/specs/alpha.md");
    assert_ne!(moved.status, SpecStatus::Abandoned);
    assert_eq!(list_criteria(&pool, &new).await.unwrap().len(), 2);
    assert_eq!(list_questions(&pool, &new).await.unwrap().len(), 1);
    assert_eq!(list_deps(&pool, &new).await.unwrap()[0].depends_on, other);
    assert_eq!(list_deps(&pool, &other).await.unwrap()[0].depends_on, new);
    for sql in [
        "SELECT COUNT(*) FROM spec_extraction_runs WHERE spec_id = ?",
        "SELECT COUNT(*) FROM spec_finish_cancels WHERE spec_id = ?",
    ] {
        assert_eq!(count(&pool, sql, &new).await, 1, "{sql}");
        assert_eq!(count(&pool, sql, &old).await, 0, "{sql}");
    }
    assert_eq!(
        spec_claims(&pool).await,
        [
            "spec-item:.ai/specs/beta.md#1",
            "spec-item:<state_dir>/specs/alpha.md#1",
        ]
    );
    assert_eq!(stored(&pool, &other).await.path, ".ai/specs/beta.md");
    assert_eq!(incidents(&pool).await, 0);
}

/// Both files exist before any re-key can run, so both rows get created: the state-dir file is
/// written after the first scan and its row is registered by hand under the new id.
async fn both_rows(pool: &SqlitePool, dirs: &Dirs) -> (String, String) {
    dirs.write_legacy("alpha.md");
    run_scan(pool, dirs).await;
    let (old, new) = (legacy_id("alpha.md"), state_id("alpha.md"));
    sqlx::query(
        "INSERT INTO specs (id, project_id, path, title, content_sha, created_at, updated_at) \
         VALUES (?, 'proj-1', '<state_dir>/specs/alpha.md', 'Alpha', 'sha', 'now', 'now')",
    )
    .bind(new.clone())
    .execute(pool)
    .await
    .unwrap();
    dirs.write_state("alpha.md");
    (old, new)
}

#[tokio::test]
async fn rekey_replaces_a_childless_row_at_the_new_path() {
    let pool = crate::testdb::fresh_pool().await;
    let dirs = Dirs::new();
    let (old, new) = both_rows(&pool, &dirs).await;
    criteria(&pool, &old, &["one", "two"]).await;

    run_scan(&pool, &dirs).await;

    assert!(get_spec(&pool, &old).await.unwrap().is_none());
    assert_eq!(
        list_specs_by_project(&pool, PROJECT).await.unwrap().len(),
        1
    );
    assert_eq!(list_criteria(&pool, &new).await.unwrap().len(), 2);
    assert_eq!(incidents(&pool).await, 0);
}

#[tokio::test]
async fn a_collision_with_children_keeps_both_rows_and_records_one_incident() {
    let pool = crate::testdb::fresh_pool().await;
    let dirs = Dirs::new();
    let (old, new) = both_rows(&pool, &dirs).await;
    criteria(&pool, &old, &["one", "two"]).await;
    criteria(&pool, &new, &["only"]).await;
    dirs.remove_legacy("alpha.md");

    run_scan(&pool, &dirs).await;
    run_scan(&pool, &dirs).await;

    let left = stored(&pool, &old).await;
    assert_eq!(left.path, ".ai/specs/alpha.md");
    assert_ne!(left.status, SpecStatus::Abandoned);
    assert_eq!(list_criteria(&pool, &old).await.unwrap().len(), 2);
    assert_eq!(list_criteria(&pool, &new).await.unwrap().len(), 1);
    assert_eq!(incidents(&pool).await, 1);
}

#[tokio::test]
async fn rekey_is_idempotent_and_leaves_the_legacy_file_alone() {
    let pool = crate::testdb::fresh_pool().await;
    let dirs = Dirs::new();
    dirs.write_legacy("alpha.md");
    run_scan(&pool, &dirs).await;
    criteria(&pool, &legacy_id("alpha.md"), &["one"]).await;
    insert_claim(&pool, "spec-item:.ai/specs/alpha.md#1").await;
    // The legacy file stays: the state-dir copy shadows it.
    dirs.write_state("alpha.md");

    run_scan(&pool, &dirs).await;
    run_scan(&pool, &dirs).await;

    let rows = list_specs_by_project(&pool, PROJECT).await.unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].id, state_id("alpha.md"));
    assert_eq!(list_criteria(&pool, &rows[0].id).await.unwrap().len(), 1);
    assert_eq!(
        spec_claims(&pool).await,
        ["spec-item:<state_dir>/specs/alpha.md#1"]
    );
    let legacy = dirs.project.path().join(".ai").join("specs");
    assert_eq!(fs::read(legacy.join("alpha.md")).unwrap(), BODY);
    assert_eq!(incidents(&pool).await, 0);
}

#[tokio::test]
async fn rekey_keeps_a_claim_whose_new_key_is_taken_and_records_an_incident() {
    let pool = crate::testdb::fresh_pool().await;
    let dirs = Dirs::new();
    dirs.write_legacy("alpha.md");
    run_scan(&pool, &dirs).await;
    insert_claim(&pool, "spec-item:.ai/specs/alpha.md#1").await;
    insert_claim(&pool, "spec-item:<state_dir>/specs/alpha.md#1").await;
    dirs.write_state("alpha.md");

    run_scan(&pool, &dirs).await;

    assert_eq!(spec_claims(&pool).await.len(), 2);
    assert!(
        spec_claims(&pool)
            .await
            .contains(&"spec-item:.ai/specs/alpha.md#1".to_owned())
    );
    assert_eq!(incidents(&pool).await, 1);
}

#[tokio::test]
async fn rekey_moves_a_legacy_claim_left_behind_by_an_earlier_scan() {
    let pool = crate::testdb::fresh_pool().await;
    let dirs = Dirs::new();
    dirs.write_state("alpha.md");
    run_scan(&pool, &dirs).await;
    insert_claim(&pool, "spec-item:.ai/specs/alpha.md#1").await;

    run_scan(&pool, &dirs).await;

    assert_eq!(
        spec_claims(&pool).await,
        ["spec-item:<state_dir>/specs/alpha.md#1"]
    );
}
