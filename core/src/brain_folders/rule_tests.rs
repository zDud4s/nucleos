//! The folder rules that need their own proof: the schema, "never NULL, never orphan" after each
//! operation, atomic bulk moves, what a move leaves alone, who is logged and the registered fill.

use sqlx::SqlitePool;

use super::tests::{
    AT, add_lesson, add_note, assert_no_orphans, events, item_folder_path, lesson, note, path_of,
    run_backfill, top,
};
use super::*;
use crate::testdb::fresh_pool;

async fn unfiled_rows(pool: &SqlitePool) -> i64 {
    sqlx::query_scalar(
        "SELECT (SELECT COUNT(*) FROM owner_notes WHERE folder_id IS NULL)
              + (SELECT COUNT(*) FROM knowledge WHERE folder_id IS NULL)",
    )
    .fetch_one(pool)
    .await
    .unwrap()
}

/// Every item is still in exactly one existing folder, and nothing wrote `NULL` back.
async fn assert_all_filed(pool: &SqlitePool, after: &str) {
    assert_eq!(unfiled_rows(pool).await, 0, "NULL folder_id after {after}");
    assert_no_orphans(pool).await;
}

async fn event_count(pool: &SqlitePool) -> i64 {
    sqlx::query_scalar("SELECT COUNT(*) FROM brain_folder_events")
        .fetch_one(pool)
        .await
        .unwrap()
}

/// `(name, notnull)` of each column of a table.
async fn columns(pool: &SqlitePool, table: &str) -> Vec<(String, i64)> {
    sqlx::query_as("SELECT name, \"notnull\" FROM pragma_table_info(?)")
        .bind(table)
        .fetch_all(pool)
        .await
        .unwrap()
}

/// Every column of one row except `folder_id`, as one string.
async fn row_without_folder(pool: &SqlitePool, table: &str, id: i64) -> String {
    let parts: Vec<String> = columns(pool, table)
        .await
        .into_iter()
        .filter(|(name, _)| name != "folder_id")
        .map(|(name, _)| format!("quote(\"{name}\")"))
        .collect();
    // Table and column names come from the schema, not from outside input.
    let sql = format!(
        "SELECT {} FROM {table} WHERE id = ?",
        parts.join(" || '|' || ")
    );
    sqlx::query_scalar(sqlx::AssertSqlSafe(sql))
        .bind(id)
        .fetch_one(pool)
        .await
        .unwrap()
}

/// Every stored vector, of notes and of lessons.
async fn embeddings(pool: &SqlitePool) -> Vec<(i64, String, Vec<u8>, String)> {
    sqlx::query_as(
        "SELECT note_id, model, vector, created_at FROM owner_note_embeddings
         UNION ALL
         SELECT knowledge_id, model, vector, created_at FROM knowledge_embeddings",
    )
    .fetch_all(pool)
    .await
    .unwrap()
}

#[tokio::test]
async fn migration_creates_the_tables_columns_and_indexes() {
    let pool = fresh_pool().await;
    let names = |cols: Vec<(String, i64)>| -> Vec<String> {
        cols.into_iter().map(|(name, _)| name).collect()
    };
    let folders = names(columns(&pool, "brain_folders").await);
    for column in [
        "id",
        "parent_id",
        "name",
        "name_key",
        "kind",
        "text",
        "agent_visible",
        "created_at",
        "updated_at",
    ] {
        assert!(
            folders.iter().any(|c| c == column),
            "brain_folders.{column}"
        );
    }
    let log = names(columns(&pool, "brain_folder_events").await);
    for column in [
        "id",
        "folder_id",
        "item_kind",
        "item_id",
        "kind",
        "detail",
        "who",
        "at",
    ] {
        assert!(
            log.iter().any(|c| c == column),
            "brain_folder_events.{column}"
        );
    }
    for table in ["owner_notes", "knowledge"] {
        let cols = columns(&pool, table).await;
        assert!(
            cols.contains(&("folder_id".to_string(), 0)),
            "{table}.folder_id exists and is nullable"
        );
    }
    let indexes: Vec<String> =
        sqlx::query_scalar("SELECT name FROM sqlite_master WHERE type = 'index'")
            .fetch_all(&pool)
            .await
            .unwrap();
    for index in [
        "brain_folders_sibling",
        "owner_notes_folder",
        "knowledge_folder",
    ] {
        assert!(indexes.iter().any(|i| i == index), "{index}");
    }
    // The sibling index is unique even at the top level, where parent_id is NULL.
    let duplicate = sqlx::query(
        "INSERT INTO brain_folders (parent_id, name, name_key, kind, created_at, updated_at)
         VALUES (NULL, 'INBOX', 'inbox', 'user', ?, ?)",
    )
    .bind(AT)
    .bind(AT)
    .execute(&pool)
    .await;
    assert!(duplicate.is_err());
}

#[tokio::test]
async fn every_item_stays_filed_after_each_operation() {
    let pool = fresh_pool().await;
    let owner = Who::Owner;
    let n = add_note(&pool, "a note").await;
    let k = add_lesson(&pool, "project", Some("p1"), "A lesson").await;
    // Before the fill, NULL reads as the Inbox.
    assert_eq!(item_folder_path(&pool, note(n)).await, "Inbox");
    assert_eq!(item_folder_path(&pool, lesson(k)).await, "Inbox");
    assert_no_orphans(&pool).await;
    run_backfill(&pool).await;
    assert_all_filed(&pool, "the fill").await;

    let a = create_folder(&pool, &owner, None, "A").await.unwrap();
    assert_all_filed(&pool, "create").await;
    let b = create_folder(&pool, &owner, None, "B").await.unwrap();
    move_item(&pool, &owner, note(n), a).await.unwrap();
    assert_all_filed(&pool, "moving a note").await;
    move_item(&pool, &owner, lesson(k), a).await.unwrap();
    assert_all_filed(&pool, "moving a lesson").await;
    rename_folder(&pool, &owner, a, "A2").await.unwrap();
    assert_all_filed(&pool, "rename").await;
    move_folder(&pool, &owner, a, Some(b)).await.unwrap();
    assert_all_filed(&pool, "moving a folder").await;
    delete_folder(&pool, &owner, a).await.unwrap_err();
    assert_all_filed(&pool, "a refused delete").await;
    move_contents(&pool, &owner, a, b).await.unwrap();
    assert_all_filed(&pool, "moving contents").await;
    delete_folder(&pool, &owner, a).await.unwrap();
    assert_all_filed(&pool, "delete").await;
    set_agent_visible(&pool, &owner, b, Visibility::On)
        .await
        .unwrap();
    set_folder_text(&pool, &owner, b, Some("text"))
        .await
        .unwrap();
    assert_all_filed(&pool, "visibility and text").await;
}

#[tokio::test]
async fn a_failed_bulk_move_leaves_nothing_moved() {
    let pool = fresh_pool().await;
    let owner = Who::Owner;
    let from = create_folder(&pool, &owner, None, "From").await.unwrap();
    let to = create_folder(&pool, &owner, None, "To").await.unwrap();
    // Subfolders move in id order, so Alpha has already moved when Beta clashes.
    let alpha = create_folder(&pool, &owner, Some(from), "Alpha")
        .await
        .unwrap();
    let beta = create_folder(&pool, &owner, Some(from), "Beta")
        .await
        .unwrap();
    create_folder(&pool, &owner, Some(to), "beta")
        .await
        .unwrap();
    let k = add_lesson(&pool, "area", Some("x"), "A lesson").await;
    move_item(&pool, &owner, lesson(k), from).await.unwrap();
    let logged = event_count(&pool).await;

    let err = move_folder(&pool, &owner, beta, Some(to))
        .await
        .unwrap_err();
    assert_eq!(err.code(), FolderErrorCode::Exists);
    let err = move_contents(&pool, &owner, from, to).await.unwrap_err();
    assert_eq!(err.code(), FolderErrorCode::Exists);

    assert_eq!(path_of(&pool, alpha).await, "From/Alpha");
    assert_eq!(path_of(&pool, beta).await, "From/Beta");
    assert_eq!(item_folder_path(&pool, lesson(k)).await, "From");
    assert_eq!(event_count(&pool).await, logged);
    assert_no_orphans(&pool).await;
}

#[tokio::test]
async fn a_move_changes_folder_id_and_no_other_column_or_embedding() {
    let pool = fresh_pool().await;
    let owner = Who::Owner;
    let n = add_note(&pool, "a note").await;
    let k = add_lesson(&pool, "project", Some("p1"), "Lesson").await;
    sqlx::query(
        "INSERT INTO owner_note_embeddings (note_id, model, dim, vector, text_hash, created_at)
         VALUES (?, 'm', 1, x'0000803f', 'h', ?)",
    )
    .bind(n)
    .bind(AT)
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO knowledge_embeddings (knowledge_id, model, dim, vector, created_at)
         VALUES (?, 'm', 1, x'0000803f', ?)",
    )
    .bind(k)
    .bind(AT)
    .execute(&pool)
    .await
    .unwrap();
    let note_before = row_without_folder(&pool, "owner_notes", n).await;
    let lesson_before = row_without_folder(&pool, "knowledge", k).await;
    let vectors_before = embeddings(&pool).await;
    assert_eq!(vectors_before.len(), 2);

    let dest = create_folder(&pool, &owner, None, "Dest").await.unwrap();
    let other = create_folder(&pool, &owner, None, "Other").await.unwrap();
    move_item(&pool, &owner, note(n), dest).await.unwrap();
    move_item(&pool, &owner, lesson(k), dest).await.unwrap();
    move_contents(&pool, &owner, dest, other).await.unwrap();

    assert_eq!(item_folder_path(&pool, note(n)).await, "Other");
    assert_eq!(
        row_without_folder(&pool, "owner_notes", n).await,
        note_before
    );
    assert_eq!(
        row_without_folder(&pool, "knowledge", k).await,
        lesson_before
    );
    assert_eq!(embeddings(&pool).await, vectors_before);
}

#[tokio::test]
async fn old_item_paths_keep_working_after_renames() {
    let pool = fresh_pool().await;
    let owner = Who::Owner;
    let a = create_folder(&pool, &owner, None, "Before").await.unwrap();
    let k = add_lesson(&pool, "area", Some("x"), "Old title").await;
    move_item(&pool, &owner, lesson(k), a).await.unwrap();
    let mut conn = pool.acquire().await.unwrap();
    let old = item_path(&mut conn, lesson(k)).await.unwrap();
    assert_eq!(old, format!("Before/old-title~k{k}"));
    drop(conn);

    rename_folder(&pool, &owner, a, "After").await.unwrap();
    sqlx::query("UPDATE knowledge SET title = 'New title' WHERE id = ?")
        .bind(k)
        .execute(&pool)
        .await
        .unwrap();

    let mut conn = pool.acquire().await.unwrap();
    let found = resolve_item_path(&mut conn, &old).await.unwrap();
    assert_eq!((found.id, found.folder_id), (k, a));
    assert_eq!(found.path, format!("After/new-title~k{k}"));
}

#[tokio::test]
async fn every_folder_change_logs_who_made_it() {
    let pool = fresh_pool().await;
    for (n, who) in [Who::Owner, Who::Agent("a9".to_string()), Who::Theme]
        .into_iter()
        .enumerate()
    {
        let parent = create_folder(&pool, &who, None, &format!("P{n}"))
            .await
            .unwrap();
        let child = create_folder(&pool, &who, None, &format!("C{n}"))
            .await
            .unwrap();
        rename_folder(&pool, &who, child, &format!("R{n}"))
            .await
            .unwrap();
        move_folder(&pool, &who, child, Some(parent)).await.unwrap();
        delete_folder(&pool, &who, child).await.unwrap();
        for kind in [EVENT_CREATE, EVENT_RENAME, EVENT_MOVE, EVENT_DELETE] {
            let last = events(&pool, kind).await.pop().unwrap();
            assert_eq!(
                (last.0, last.2),
                (Some(child), who.as_db()),
                "{kind} by {who:?}"
            );
        }
    }
}

#[tokio::test]
async fn only_the_owner_changes_what_agents_see() {
    let pool = fresh_pool().await;
    let a = create_folder(&pool, &Who::Owner, None, "A").await.unwrap();
    for who in [Who::Agent("a1".to_string()), Who::Theme] {
        let err = set_agent_visible(&pool, &who, a, Visibility::On)
            .await
            .unwrap_err();
        assert_eq!(err.code(), FolderErrorCode::Forbidden, "{who:?}");
    }
    let stored: i64 = sqlx::query_scalar("SELECT agent_visible FROM brain_folders WHERE id = ?")
        .bind(a)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(stored, 0);
    assert!(events(&pool, EVENT_VISIBILITY).await.is_empty());
}

#[tokio::test]
async fn note_text_never_reaches_folder_names_or_events() {
    let pool = fresh_pool().await;
    let owner = Who::Owner;
    let n = add_note(&pool, "zebra-secret first line\nzebra-secret body").await;
    run_backfill(&pool).await;
    let from = create_folder(&pool, &owner, None, "From").await.unwrap();
    let to = create_folder(&pool, &owner, None, "To").await.unwrap();
    move_item(&pool, &owner, note(n), from).await.unwrap();
    move_contents(&pool, &owner, from, to).await.unwrap();
    let inbox = top(&pool, "Inbox").await;
    move_item(&pool, &owner, note(n), inbox).await.unwrap();

    let written: Vec<String> = sqlx::query_scalar(
        "SELECT name || ' ' || name_key || ' ' || COALESCE(text, '') FROM brain_folders
         UNION ALL
         SELECT COALESCE(detail, '') FROM brain_folder_events",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    assert!(written.iter().all(|value| !value.contains("zebra")));
}

/// The path `main` takes: register, then run everything registered. No other test touches the
/// process-wide registry.
#[tokio::test]
async fn the_registered_backfill_runs_and_marks_itself_done() {
    let pool = fresh_pool().await;
    let n = add_note(&pool, "a note").await;
    let k = add_lesson(&pool, "project", Some("p1"), "A lesson").await;

    register_backfill();
    crate::backfill::run_registered(pool.clone()).await;

    assert!(
        crate::backfill::is_done(&pool, BACKFILL_NAME)
            .await
            .unwrap()
    );
    assert_eq!(unfiled_rows(&pool).await, 0);
    assert_eq!(item_folder_path(&pool, note(n)).await, "Inbox");
    assert_eq!(item_folder_path(&pool, lesson(k)).await, "Projects/p1");
    assert_eq!(backfill_batch(&pool).await.unwrap(), 0);
    assert_no_orphans(&pool).await;
}
