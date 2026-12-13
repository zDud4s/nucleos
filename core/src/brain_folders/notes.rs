//! Every query of the folder tree that touches the notes table, in one file (the owner-notes guard
//! in `owner_notes.rs` allows this file and no other in `brain_folders/`). It reads a note's
//! folder, its first line (the title the tree shows) and its state, and writes `folder_id` only:
//! never the text, the origin, the state or `updated_at`.

use sqlx::SqliteConnection;

/// Characters of a note read for its title: the tree shows the first line only.
const HEAD_CHARS: i64 = 200;

/// The first line of a note, trimmed; the note's title in the tree.
pub(super) fn first_line(head: &str) -> String {
    head.lines().next().unwrap_or("").trim().to_string()
}

/// `None` when the note does not exist, else its stored `folder_id`.
pub(super) async fn folder_of(
    conn: &mut SqliteConnection,
    id: i64,
) -> Result<Option<Option<i64>>, sqlx::Error> {
    let row: Option<(Option<i64>,)> =
        sqlx::query_as("SELECT folder_id FROM owner_notes WHERE id = ?")
            .bind(id)
            .fetch_optional(conn)
            .await?;
    Ok(row.map(|(folder,)| folder))
}

/// The note's title (first line), `None` when it does not exist.
pub(super) async fn title_of(
    conn: &mut SqliteConnection,
    id: i64,
) -> Result<Option<String>, sqlx::Error> {
    let row: Option<(String,)> =
        sqlx::query_as("SELECT substr(note_text, 1, ?) FROM owner_notes WHERE id = ?")
            .bind(HEAD_CHARS)
            .bind(id)
            .fetch_optional(conn)
            .await?;
    Ok(row.map(|(head,)| first_line(&head)))
}

/// Sets the note's `folder_id` and nothing else.
pub(super) async fn set_folder(
    conn: &mut SqliteConnection,
    id: i64,
    folder_id: i64,
) -> Result<(), sqlx::Error> {
    sqlx::query("UPDATE owner_notes SET folder_id = ? WHERE id = ?")
        .bind(folder_id)
        .bind(id)
        .execute(conn)
        .await?;
    Ok(())
}

/// Ids of the notes in a folder; the Inbox also holds the notes with no folder.
pub(super) async fn ids_in(
    conn: &mut SqliteConnection,
    folder_id: i64,
    is_inbox: bool,
) -> Result<Vec<i64>, sqlx::Error> {
    let rows: Vec<(i64,)> = sqlx::query_as(
        "SELECT id FROM owner_notes WHERE folder_id = ? OR (? AND folder_id IS NULL) ORDER BY id",
    )
    .bind(folder_id)
    .bind(is_inbox)
    .fetch_all(conn)
    .await?;
    Ok(rows.into_iter().map(|(id,)| id).collect())
}

/// How many notes sit in a folder (counting no-folder notes in the Inbox).
pub(super) async fn count_in(
    conn: &mut SqliteConnection,
    folder_id: i64,
    is_inbox: bool,
) -> Result<i64, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT COUNT(*) FROM owner_notes WHERE folder_id = ? OR (? AND folder_id IS NULL)",
    )
    .bind(folder_id)
    .bind(is_inbox)
    .fetch_one(conn)
    .await
}

/// One note as the tree lists it: id, stored folder, title, state.
pub(super) struct NoteRow {
    pub id: i64,
    pub folder_id: Option<i64>,
    pub title: String,
    pub state: String,
}

/// Every note, by id.
pub(super) async fn list(conn: &mut SqliteConnection) -> Result<Vec<NoteRow>, sqlx::Error> {
    let rows: Vec<(i64, Option<i64>, String, String)> = sqlx::query_as(
        "SELECT id, folder_id, substr(note_text, 1, ?), state FROM owner_notes ORDER BY id",
    )
    .bind(HEAD_CHARS)
    .fetch_all(conn)
    .await?;
    Ok(rows
        .into_iter()
        .map(|(id, folder_id, head, state)| NoteRow {
            id,
            folder_id,
            title: first_line(&head),
            state,
        })
        .collect())
}

/// Files up to `limit` notes with no folder in the Inbox; how many it filed.
pub(super) async fn fill_batch(
    conn: &mut SqliteConnection,
    inbox: i64,
    limit: i64,
) -> Result<u64, sqlx::Error> {
    let done = sqlx::query(
        "UPDATE owner_notes SET folder_id = ? WHERE id IN
           (SELECT id FROM owner_notes WHERE folder_id IS NULL ORDER BY id LIMIT ?)",
    )
    .bind(inbox)
    .bind(limit)
    .execute(conn)
    .await?;
    Ok(done.rows_affected())
}

/// Notes whose `folder_id` names a folder that does not exist.
pub(super) async fn orphans(conn: &mut SqliteConnection) -> Result<i64, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT COUNT(*) FROM owner_notes n
          WHERE n.folder_id IS NOT NULL
            AND NOT EXISTS (SELECT 1 FROM brain_folders f WHERE f.id = n.folder_id)",
    )
    .fetch_one(conn)
    .await
}
