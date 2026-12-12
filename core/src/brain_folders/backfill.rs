//! Where a new item goes by default, and the background fill of `folder_id` on the rows that
//! existed before migration 0408.
//!
//! The default folder (spec section 5): a note goes to the Inbox; a project lesson to
//! `Projects/<scope_id>` (created on first use); a machine lesson to `General`; every other lesson
//! (area, team, agent, job, observation, ...) to the Inbox. The default only ever picks a place: it
//! never reads or changes scope or status.

use std::collections::HashMap;

use sqlx::{SqliteConnection, SqlitePool};

use super::{
    FolderError, GENERAL_NAME, INBOX_NAME, KIND_INBOX, KIND_ROOT, KIND_USER, MAX_NAME_CHARS,
    PROJECTS_NAME, items, notes, ops, tree,
};

/// Name of the backfill in `crate::backfill`'s registry.
pub const BACKFILL_NAME: &str = "brain_folders_fill";

/// Rows filed per batch.
const BATCH: i64 = 500;

/// Name of a project folder whose `scope_id` leaves nothing usable.
const FALLBACK_PROJECT: &str = "project";

/// Registers the fill with `crate::backfill`; the daemon runs it in the background at start-up
/// (`main.rs` calls this next to `fts_kinds::register()`). Until it has run, an item with no
/// folder reads as being in the Inbox.
pub fn register_backfill() {
    crate::backfill::register(
        BACKFILL_NAME,
        |pool| async move { backfill_batch(&pool).await },
    );
}

/// Files one batch of items that have no folder: notes to the Inbox, lessons to
/// [`default_for`] their scope. Touches only rows whose `folder_id` is `NULL`, writes `folder_id`
/// only, and returns how many rows it filed: 0 means done. Records no events (it is the
/// migration's fill, not anyone's move).
pub async fn backfill_batch(pool: &SqlitePool) -> Result<u64, sqlx::Error> {
    let mut tx = crate::storage::begin_write(pool).await?;
    let conn = &mut *tx;
    let inbox = ensure_fixed(conn, INBOX_NAME, KIND_INBOX)
        .await
        .map_err(to_sqlx)?;
    let mut filed = notes::fill_batch(conn, inbox, BATCH).await?;

    let lessons: Vec<(i64, String, Option<String>)> = sqlx::query_as(
        "SELECT id, scope_kind, scope_id FROM knowledge WHERE folder_id IS NULL ORDER BY id LIMIT ?",
    )
    .bind(BATCH)
    .fetch_all(&mut *conn)
    .await?;
    let mut folders: HashMap<(String, Option<String>), i64> = HashMap::new();
    for (id, scope_kind, scope_id) in lessons {
        let key = (scope_kind, scope_id);
        let folder = match folders.get(&key) {
            Some(folder) => *folder,
            None => {
                let folder = default_for(conn, &key.0, key.1.as_deref())
                    .await
                    .map_err(to_sqlx)?;
                folders.insert(key, folder);
                folder
            }
        };
        items::set_lesson_folder(conn, id, folder).await?;
        filed += 1;
    }
    tx.commit().await?;
    Ok(filed)
}

fn to_sqlx(error: FolderError) -> sqlx::Error {
    sqlx::Error::Protocol(error.to_string())
}

/// The folder a new lesson of this scope goes to, creating `Projects/<scope_id>` on first use.
/// `project` with an id → `Projects/<scope_id>`; `machine` → `General`; anything else (or a
/// project with no id) → the Inbox. Runs on the caller's connection, inside the caller's write.
///
/// The project folder's name is the `scope_id` with `/`, `\` and control characters turned into
/// `-`, trimmed, cut to [`MAX_NAME_CHARS`] characters. It is an ordinary `user` folder found by
/// name: if the owner renames it, the next default creates a fresh one, and if the owner made a
/// folder of that name under `Projects` first, that folder is used. Creating it records no event.
pub async fn default_for(
    conn: &mut SqliteConnection,
    scope_kind: &str,
    scope_id: Option<&str>,
) -> Result<i64, FolderError> {
    match (scope_kind, scope_id) {
        ("project", Some(scope_id)) => {
            let projects = ensure_fixed(conn, PROJECTS_NAME, KIND_ROOT).await?;
            let name = project_folder_name(scope_id);
            if let Some(id) = tree::child_named(conn, Some(projects), &name).await? {
                return Ok(id);
            }
            Ok(ops::insert_folder(conn, Some(projects), &name, KIND_USER).await?)
        }
        ("machine", _) => ensure_fixed(conn, GENERAL_NAME, KIND_ROOT).await,
        _ => ensure_fixed(conn, INBOX_NAME, KIND_INBOX).await,
    }
}

/// The folder a new note goes to: the Inbox. Not a second rule: it is [`default_for`] with the
/// `note` scope, which falls through to the Inbox.
pub async fn default_for_note(conn: &mut SqliteConnection) -> Result<i64, FolderError> {
    default_for(conn, "note", None).await
}

/// Lets a writer `?` a [`FolderError`] inside a function that returns `sqlx::Result`.
impl From<FolderError> for sqlx::Error {
    fn from(error: FolderError) -> Self {
        to_sqlx(error)
    }
}

/// The top-level fixed folder of that name, recreated if it is somehow missing.
async fn ensure_fixed(
    conn: &mut SqliteConnection,
    name: &str,
    kind: &str,
) -> Result<i64, FolderError> {
    if let Some(id) = tree::child_named(conn, None, name).await? {
        return Ok(id);
    }
    if kind == KIND_INBOX
        && let Ok(id) = tree::inbox_id(conn).await
    {
        return Ok(id);
    }
    Ok(ops::insert_folder(conn, None, name, kind).await?)
}

/// A valid folder name for a project's `scope_id`.
pub(super) fn project_folder_name(scope_id: &str) -> String {
    let cleaned: String = scope_id
        .chars()
        .map(|c| {
            if c == '/' || c == '\\' || c.is_control() {
                '-'
            } else {
                c
            }
        })
        .collect();
    let cut: String = cleaned.trim().chars().take(MAX_NAME_CHARS).collect();
    let name = cut.trim();
    if name.is_empty() || name == "." || name == ".." {
        FALLBACK_PROJECT.to_string()
    } else {
        name.to_string()
    }
}
