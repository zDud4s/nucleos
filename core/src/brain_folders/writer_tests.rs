//! The writers of `knowledge` and `owner_notes` place every row in a folder, and a folder is only
//! a place: moving an item changes `folder_id` and nothing that reaches a prompt.
//!
//! Four checks (the brain folders spec, sections 4, 6 and 10 F1): a source sweep over every
//! non-test `INSERT` into the two tables, the writers themselves, the readers across a move, and
//! the orphan count after writer operations.

use sqlx::SqlitePool;

use super::tests::{add_lesson, add_note, assert_no_orphans, lesson, note};
use super::*;
use crate::brief;
use crate::knowledge::{self, Scope};
use crate::source_scan;
use crate::testdb::fresh_pool;

// ---- the sweep ----

/// `source` without its `#[cfg(test)] mod ... { }` blocks, whatever the module is called.
/// A block ends at the first line that is just `}` at the indent of its `mod` line.
fn without_test_modules(source: &str) -> String {
    let lines: Vec<&str> = source.lines().collect();
    let mut kept = Vec::new();
    let mut i = 0;
    while i < lines.len() {
        let next = lines.get(i + 1).map(|line| line.trim_start());
        let opens_module = lines[i].trim() == "#[cfg(test)]"
            && next.is_some_and(|line| {
                let line = line.strip_prefix("pub ").unwrap_or(line);
                let line = line.strip_prefix("pub(crate) ").unwrap_or(line);
                line.starts_with("mod ") && line.trim_end().ends_with('{')
            });
        if !opens_module {
            kept.push(lines[i]);
            i += 1;
            continue;
        }
        let mod_line = lines[i + 1];
        let indent = &mod_line[..mod_line.len() - mod_line.trim_start().len()];
        let closing = format!("{indent}}}");
        i += 2;
        while i < lines.len() && lines[i].trim_end() != closing {
            i += 1;
        }
        i += 1;
    }
    kept.join("\n")
}

/// The statements in `source` that insert into exactly `table` and never name `folder_id`.
///
/// A statement is the text from `INSERT` to the closing quote of its string literal. The table name
/// is matched whole: `knowledge_fts`, `knowledge_events` and `owner_note_links` are other tables.
fn inserts_without_folder(source: &str, table: &str) -> Vec<String> {
    let mut found = Vec::new();
    let mut rest = source;
    while let Some(at) = rest.find("INSERT ") {
        let statement_start = &rest[at..];
        let end = statement_start.find('"').unwrap_or(statement_start.len());
        let statement = &statement_start[..end];
        rest = &statement_start[end..];
        let words: Vec<&str> = statement.split_whitespace().collect();
        let after_into = words
            .iter()
            .position(|word| *word == "INTO")
            .and_then(|position| words.get(position + 1));
        let Some(name) = after_into else {
            continue;
        };
        let name = name.split('(').next().unwrap_or(name);
        if name == table && !statement.contains("folder_id") {
            found.push(statement.to_string());
        }
    }
    found
}

#[test]
fn the_sweep_matches_a_table_whole_and_reads_or_ignore_variants() {
    let missing = |sql: &str| inserts_without_folder(sql, "knowledge").len();
    let insert = ["INSERT", " INTO"].concat();
    let ignore = ["INSERT", " OR IGNORE INTO"].concat();
    let replace = ["INSERT", " OR REPLACE INTO"].concat();
    assert_eq!(
        missing(&format!("\"{insert} knowledge (title) VALUES (?)\"")),
        1
    );
    assert_eq!(
        missing(&format!("\"{ignore} knowledge (title) VALUES (?)\"")),
        1
    );
    assert_eq!(
        missing(&format!("\"{replace} knowledge(title) VALUES (?)\"")),
        1
    );
    assert_eq!(
        missing(&format!(
            "\"{insert} knowledge (title, folder_id) VALUES (?, ?)\""
        )),
        0
    );
    assert_eq!(
        missing(&format!("\"{insert} knowledge_fts (rowid) VALUES (?)\"")),
        0
    );
    assert_eq!(
        missing(&format!("\"{insert} knowledge_events (note) VALUES (?)\"")),
        0
    );
}

#[test]
fn every_non_test_writer_of_knowledge_and_owner_notes_names_folder_id() {
    // Same guard as the other source scans: refuse to scan another checkout's sources.
    let built_in = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    let running_in = std::env::current_dir().expect("the working directory must be readable");
    assert_eq!(
        built_in,
        running_in.as_path(),
        "built and running checkouts differ"
    );
    let mut scanned = 0;
    let mut offenders = Vec::new();
    for path in source_scan::rust_files() {
        if source_scan::is_test_only_module(&path)
            || path.components().any(|part| part.as_os_str() == "tests")
        {
            continue;
        }
        let Ok(source) = std::fs::read_to_string(&path) else {
            continue;
        };
        scanned += 1;
        let production = without_test_modules(&source_scan::production_code(&source));
        for table in ["knowledge", "owner_notes"] {
            for statement in inserts_without_folder(&production, table) {
                offenders.push(format!(
                    "{}: {}",
                    source_scan::module_path(&path),
                    statement.lines().next().unwrap_or_default()
                ));
            }
        }
    }
    assert!(scanned > 0, "the sweep found no source file");
    assert!(
        offenders.is_empty(),
        "these writers leave `folder_id` unset, so the row is in no folder (set it through \
         `brain_folders::default_for`): {offenders:#?}"
    );
}

// ---- the writers ----

async fn null_folders(pool: &SqlitePool) -> i64 {
    sqlx::query_scalar(
        "SELECT (SELECT COUNT(*) FROM knowledge WHERE folder_id IS NULL)
              + (SELECT COUNT(*) FROM owner_notes WHERE folder_id IS NULL)",
    )
    .fetch_one(pool)
    .await
    .unwrap()
}

#[tokio::test]
async fn default_for_note_is_default_for_with_the_note_scope() {
    let pool = fresh_pool().await;
    let mut conn = pool.acquire().await.unwrap();
    let by_helper = default_for_note(&mut conn).await.unwrap();
    let by_rule = default_for(&mut conn, "note", None).await.unwrap();
    assert_eq!(by_helper, by_rule);
}

#[tokio::test]
async fn writer_operations_leave_no_item_without_a_folder() {
    let pool = fresh_pool().await;

    // An owner note goes to the Inbox.
    let note_id = crate::owner_notes::create(&pool, "remember the milk", "shell")
        .await
        .unwrap();

    // A lesson proposed for a project, one observation, and one finding-style row, through the
    // transactional doors the runs use.
    let mut tx = crate::storage::begin_write(&pool).await.unwrap();
    let (lesson_id, _proposal) = knowledge::propose_in_with(
        &mut tx,
        knowledge::Declaration {
            project_id: Some("p1"),
            origin_run_id: None,
            kind: knowledge::Kind::Memory,
            title: "a proposed lesson",
            body: "body",
            reasoning: "because",
            supersedes: None,
        },
        &knowledge::Provenance::default(),
    )
    .await
    .unwrap();
    tx.commit().await.unwrap();

    // The craft principles seeded for the areas.
    crate::area::seed_craft_principles(&pool).await.unwrap();

    let note_folder: i64 = sqlx::query_scalar("SELECT folder_id FROM owner_notes WHERE id = ?")
        .bind(note_id)
        .fetch_one(&pool)
        .await
        .unwrap();
    let mut conn = pool.acquire().await.unwrap();
    assert_eq!(
        note_folder,
        default_for(&mut conn, "note", None).await.unwrap(),
        "a note lands where the rule puts notes"
    );
    drop(conn);
    let lesson_folder: Option<i64> =
        sqlx::query_scalar("SELECT folder_id FROM knowledge WHERE id = ?")
            .bind(lesson_id)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert!(lesson_folder.is_some(), "a proposed lesson has a folder");

    assert_eq!(
        null_folders(&pool).await,
        0,
        "no writer leaves a NULL folder"
    );
    assert_no_orphans(&pool).await;
}

// ---- the readers ----

type Row = (
    i64,
    String,
    String,
    Option<String>,
    String,
    String,
    String,
    Option<i64>,
);

async fn rows(pool: &SqlitePool) -> Vec<Row> {
    sqlx::query_as(
        "SELECT id, layer, scope_kind, scope_id, status, title, body, folder_id
           FROM knowledge ORDER BY id",
    )
    .fetch_all(pool)
    .await
    .unwrap()
}

async fn reached(pool: &SqlitePool, scope: &Scope) -> (Vec<(i64, String)>, Vec<i64>) {
    let known = knowledge::for_scope(pool, scope).await.unwrap();
    let recalled = brief::recall(pool, scope, "zebra", None).await.unwrap();
    (
        known.into_iter().map(|row| (row.id, row.status)).collect(),
        recalled.into_iter().map(|row| row.id).collect(),
    )
}

#[tokio::test]
async fn moving_an_item_changes_only_its_folder_and_not_what_reaches_a_prompt() {
    let pool = fresh_pool().await;
    let mine = add_lesson(&pool, "project", Some("p1"), "zebra mine").await;
    let other_project = add_lesson(&pool, "project", Some("p2"), "zebra elsewhere").await;
    let retired = add_lesson(&pool, "project", Some("p1"), "zebra retired").await;
    sqlx::query("UPDATE knowledge SET status = 'rejected' WHERE id = ?")
        .bind(retired)
        .execute(&pool)
        .await
        .unwrap();
    let a_note = add_note(&pool, "zebra in a note").await;
    let scope = Scope::Project("p1".to_string());

    let before_rows = rows(&pool).await;
    let before = reached(&pool, &scope).await;
    assert!(before.0.iter().any(|(id, _)| *id == mine));
    assert!(before.1.contains(&mine));
    for left_out in [other_project, retired] {
        assert!(before.0.iter().all(|(id, _)| *id != left_out));
        assert!(!before.1.contains(&left_out));
    }

    let target = create_folder(&pool, &Who::Owner, None, "Elsewhere")
        .await
        .unwrap();
    move_item(&pool, &Who::Owner, lesson(mine), target)
        .await
        .unwrap();
    move_item(&pool, &Who::Owner, note(a_note), target)
        .await
        .unwrap();

    // Only `folder_id` of the moved row differs.
    let after_rows = rows(&pool).await;
    assert_eq!(before_rows.len(), after_rows.len());
    for (was, now) in before_rows.iter().zip(&after_rows) {
        if now.0 == mine {
            assert_eq!(now.7, Some(target));
            assert_eq!(
                (&was.1, &was.2, &was.3, &was.4, &was.5, &was.6),
                (&now.1, &now.2, &now.3, &now.4, &now.5, &now.6)
            );
        } else {
            assert_eq!(was, now, "a row that was not moved changed");
        }
    }

    // What the readers return is the same: scope and `status = 'active'` still decide.
    assert_eq!(before, reached(&pool, &scope).await);
    assert_no_orphans(&pool).await;
}
