//! Every query of the folder tree that touches the notes table, in one file (the owner-notes guard
//! in `owner_notes.rs` allows this file and no other in `brain_folders/`). It reads a note's
//! folder, its first line (the title the tree shows) and its state, and writes `folder_id` only:
//! never the text, the origin, the state or `updated_at`.
//!
//! [`agent_note`] and [`search_notes`] are the one exception to "first line only": `brain_tree`
//! reads the text of a live note for an agent through them. They know nothing about visibility:
//! the caller passes only folders the owner opened to agents (spec "brain em árvore", B1), and
//! scrubs the text before it leaves.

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

/// How many active notes sit in the Inbox, counting the notes with no folder.
pub(super) async fn active_count_in_inbox(
    conn: &mut SqliteConnection,
    inbox: i64,
) -> Result<i64, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT COUNT(*) FROM owner_notes
          WHERE state = 'active' AND (folder_id = ? OR folder_id IS NULL)",
    )
    .bind(inbox)
    .fetch_one(conn)
    .await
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

/// One live note as an agent may be given it, once the caller has checked its folder.
pub(crate) struct AgentNote {
    pub id: i64,
    pub folder_id: Option<i64>,
    pub text: String,
    pub origin: String,
    pub created_at: String,
}

type AgentRow = (i64, Option<i64>, String, String, String);

fn agent_row((id, folder_id, text, origin, created_at): AgentRow) -> AgentNote {
    AgentNote {
        id,
        folder_id,
        text,
        origin,
        created_at,
    }
}

/// The note `id`, `None` when it does not exist or is not `active`.
pub(crate) async fn agent_note(
    conn: &mut SqliteConnection,
    id: i64,
) -> Result<Option<AgentNote>, sqlx::Error> {
    let row: Option<AgentRow> = sqlx::query_as(
        "SELECT id, folder_id, note_text, origin, created_at
           FROM owner_notes WHERE id = ? AND state = 'active'",
    )
    .bind(id)
    .fetch_optional(conn)
    .await?;
    Ok(row.map(agent_row))
}

/// The live notes matching `matching` in the folders `folder_ids` (a JSON array), best first with
/// their bm25 rank; `unfiled` also takes the notes with no folder.
pub(crate) async fn search_notes(
    conn: &mut SqliteConnection,
    matching: &str,
    folder_ids: &str,
    unfiled: bool,
    limit: i64,
) -> Result<Vec<(AgentNote, f64)>, sqlx::Error> {
    let rows: Vec<(i64, Option<i64>, String, String, String, f64)> = sqlx::query_as(
        "SELECT n.id, n.folder_id, n.note_text, n.origin, n.created_at, bm25(owner_notes_fts)
           FROM owner_notes_fts JOIN owner_notes n ON n.id = owner_notes_fts.rowid
          WHERE owner_notes_fts MATCH ? AND n.state = 'active'
            AND (n.folder_id IN (SELECT value FROM json_each(?)) OR (? AND n.folder_id IS NULL))
          ORDER BY bm25(owner_notes_fts), n.id LIMIT ?",
    )
    .bind(matching)
    .bind(folder_ids)
    .bind(unfiled)
    .bind(limit)
    .fetch_all(conn)
    .await?;
    Ok(rows
        .into_iter()
        .map(|(id, folder_id, text, origin, created_at, rank)| {
            (agent_row((id, folder_id, text, origin, created_at)), rank)
        })
        .collect())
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
