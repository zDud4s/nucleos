//! The folder invariant for notes and lessons: every writer files what it writes.
//!
//! A sweep over the source (a new `INSERT` that forgets `folder_id` fails here, with file and line),
//! the landing places of the default folders, and a reader test that a folder move changes nothing
//! an agent reads.

use super::*;
use crate::brain_folders::{ItemKind, ItemRef, Who};
use std::path::Path;

/// The line numbers (1-based) of every `INSERT [OR ...] INTO knowledge|owner_notes (...)` in `source`
/// whose column list leaves out `folder_id`. Comment lines are ignored.
fn inserts_without_folder(source: &str) -> Vec<usize> {
    let lower = source.to_ascii_lowercase();
    let mut missing = Vec::new();
    let mut from = 0;
    while let Some(found) = lower[from..].find("insert") {
        let start = from + found;
        from = start + "insert".len();
        let line_start = lower[..start].rfind('\n').map_or(0, |at| at + 1);
        if lower[line_start..start].trim_start().starts_with("//") {
            continue;
        }
        let after = &lower[from..];
        if !after.starts_with(char::is_whitespace) {
            continue;
        }
        let mut rest = after.trim_start();
        if let Some(tail) = rest.strip_prefix("or ") {
            let tail = tail.trim_start();
            let word = tail
                .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
                .unwrap_or(tail.len());
            rest = tail[word..].trim_start();
        }
        let Some(rest) = rest.strip_prefix("into") else {
            continue;
        };
        if !rest.starts_with(char::is_whitespace) {
            continue;
        }
        let rest = rest.trim_start();
        let Some(rest) = ["knowledge", "owner_notes"]
            .iter()
            .find_map(|table| rest.strip_prefix(table))
        else {
            continue;
        };
        if rest.starts_with(|c: char| c.is_ascii_alphanumeric() || c == '_') {
            continue; // knowledge_events, owner_notes_fts, ...
        }
        let rest = rest.trim_start();
        // A bare mention inside a string (`"INSERT INTO knowledge "`), not a statement.
        if rest.starts_with('"') {
            continue;
        }
        let has_folder = rest.starts_with('(')
            && rest
                .find(')')
                .is_some_and(|close| rest[..close].contains("folder_id"));
        if !has_folder {
            missing.push(source[..start].matches('\n').count() + 1);
        }
    }
    missing
}

fn rust_files(dir: &Path, into: &mut Vec<std::path::PathBuf>) {
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        let name = path.file_name().unwrap().to_string_lossy().into_owned();
        if path.is_dir() {
            // The folder module's own tests insert bare rows on purpose.
            if name != "brain_folders" {
                rust_files(&path, into);
            }
        } else if name.ends_with(".rs")
            && !name.starts_with("brain_folders")
            && name != "folder_sweep_tests.rs"
            // Seeds a schema frozen before the folder migration: no `folder_id` column yet.
            && name != "switch_tests.rs"
        {
            into.push(path);
        }
    }
}

#[test]
fn the_scanner_flags_a_missing_folder_and_accepts_the_rest() {
    let bad = "a\nsqlx::query(\"INSERT INTO knowledge (layer, title) VALUES ('a','b')\")\n";
    assert_eq!(inserts_without_folder(bad), vec![2]);
    let bad_or = "x\n\"insert or ignore into owner_notes (note_text) values ('n')\"";
    assert_eq!(inserts_without_folder(bad_or), vec![2]);
    let good = "\"INSERT INTO knowledge\n (layer, folder_id)\n VALUES ('a', 1)\"";
    assert!(inserts_without_folder(good).is_empty());
    let other_tables = "\"INSERT INTO knowledge_events (knowledge_id) VALUES (1)\"";
    assert!(inserts_without_folder(other_tables).is_empty());
    let comment = "// INSERT INTO knowledge (layer) is what the old door did\n";
    assert!(inserts_without_folder(comment).is_empty());
}

/// Every statement that writes a note or a lesson names `folder_id`, fixtures included. Fails
/// listing `file:line`, the HTTP layer included.
#[test]
fn every_insert_into_knowledge_or_owner_notes_names_a_folder() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let mut files = Vec::new();
    rust_files(&root, &mut files);
    assert!(!files.is_empty(), "the walk found no source");
    let mut offenders = Vec::new();
    for file in files {
        let shown = file.strip_prefix(&root).unwrap_or(&file).to_path_buf();
        let source = std::fs::read_to_string(&file).unwrap();
        for line in inserts_without_folder(&source) {
            offenders.push(format!("{}:{line}", shown.display()));
        }
    }
    assert!(
        offenders.is_empty(),
        "INSERT without folder_id (use brain_folders::default_for, or the Inbox subquery in a fixture):\n{}",
        offenders.join("\n")
    );
}

async fn path_of(pool: &SqlitePool, folder: i64) -> String {
    let mut conn = pool.acquire().await.unwrap();
    crate::brain_folders::folder_path(&mut conn, folder)
        .await
        .unwrap()
}

async fn lesson(pool: &SqlitePool, project: Option<&str>, title: &str) -> i64 {
    let (knowledge_id, proposal_id) = propose(
        pool,
        Declaration {
            project_id: project,
            origin_run_id: None,
            kind: Kind::Memory,
            title,
            body: "the body of the lesson",
            reasoning: "test",
            supersedes: None,
        },
    )
    .await
    .unwrap();
    approve(pool, proposal_id).await.unwrap();
    knowledge_id
}

async fn lesson_folder(pool: &SqlitePool, id: i64) -> i64 {
    sqlx::query_scalar("SELECT folder_id FROM knowledge WHERE id = ?")
        .bind(id)
        .fetch_one(pool)
        .await
        .unwrap()
}

#[tokio::test]
async fn a_note_lands_in_the_inbox_and_lessons_in_their_scope_folder() {
    let pool = crate::testdb::fresh_pool().await;

    let note = crate::owner_notes::create(&pool, "remember the milk", "shell")
        .await
        .unwrap();
    let folder: i64 = sqlx::query_scalar("SELECT folder_id FROM owner_notes WHERE id = ?")
        .bind(note)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(path_of(&pool, folder).await, "Inbox");

    let project = lesson(&pool, Some("alpha"), "alpha lesson").await;
    assert_eq!(
        path_of(&pool, lesson_folder(&pool, project).await).await,
        "Projects/alpha"
    );

    let machine = lesson(&pool, None, "machine lesson").await;
    assert_eq!(
        path_of(&pool, lesson_folder(&pool, machine).await).await,
        "General"
    );
}

/// A folder is for the owner's eyes. Moving a lesson between folders changes none of what an agent
/// reads: not the scope chain read, not the recall.
#[tokio::test]
async fn moving_a_lesson_changes_nothing_a_reader_returns() {
    let pool = crate::testdb::fresh_pool().await;
    let project = lesson(&pool, Some("alpha"), "quokka habitat rule").await;
    let machine = lesson(&pool, None, "quokka house rule").await;

    let columns = |pool: SqlitePool| async move {
        super::store::for_columns(&pool, &Scope::Project("alpha".into()).chain())
            .await
            .unwrap()
            .into_iter()
            .map(|known| known.id)
            .collect::<Vec<_>>()
    };
    let recalled = |pool: SqlitePool| async move {
        crate::brief::recall(&pool, &Scope::Project("alpha".into()), "quokka", None)
            .await
            .unwrap()
            .into_iter()
            .map(|hit| hit.id)
            .collect::<Vec<_>>()
    };

    let columns_before = columns(pool.clone()).await;
    let recall_before = recalled(pool.clone()).await;
    assert!(columns_before.contains(&project) && columns_before.contains(&machine));
    assert!(recall_before.contains(&project) && recall_before.contains(&machine));

    let (inbox, general) = {
        let mut conn = pool.acquire().await.unwrap();
        (
            crate::brain_folders::inbox_id(&mut conn).await.unwrap(),
            crate::brain_folders::default_for(&mut conn, "machine", None)
                .await
                .unwrap(),
        )
    };
    for (id, target) in [(project, general), (machine, inbox)] {
        crate::brain_folders::move_item(
            &pool,
            &Who::Owner,
            ItemRef {
                kind: ItemKind::Lesson,
                id,
            },
            target,
        )
        .await
        .unwrap();
    }
    assert_eq!(lesson_folder(&pool, project).await, general);
    assert_eq!(lesson_folder(&pool, machine).await, inbox);

    assert_eq!(columns(pool.clone()).await, columns_before);
    assert_eq!(recalled(pool.clone()).await, recall_before);
}
