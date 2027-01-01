//! Items in folders: moving one, its path, and reading a path back. The lesson (`knowledge`)
//! queries live here; the note queries live in `notes.rs`.
//!
//! An item's path is `<folder path>/<slug>~<k|n><id>`, e.g. `Projects/nucleos/use-wal-mode~k42`.
//! The slug is the title folded to ASCII, at most [`MAX_SLUG_CHARS`] characters, for a reader's
//! eye only: [`resolve_item_path`] reads the `~k42` suffix and nothing else, so a path whose folder
//! part or slug went stale (the item moved, the title changed) still finds the item, and the answer
//! carries the current path.

use serde::Serialize;
use sqlx::{SqliteConnection, SqlitePool};

use super::{
    EVENT_ITEM_MOVE, FolderError, FolderErrorCode, ItemKind, ItemRef, MAX_SLUG_CHARS, Who, notes,
    record_event, tree,
};

// ---- lesson queries ----

/// `None` when the lesson does not exist, else its stored `folder_id`.
pub(super) async fn lesson_folder(
    conn: &mut SqliteConnection,
    id: i64,
) -> Result<Option<Option<i64>>, sqlx::Error> {
    let row: Option<(Option<i64>,)> =
        sqlx::query_as("SELECT folder_id FROM knowledge WHERE id = ?")
            .bind(id)
            .fetch_optional(conn)
            .await?;
    Ok(row.map(|(folder,)| folder))
}

async fn lesson_title(conn: &mut SqliteConnection, id: i64) -> Result<Option<String>, sqlx::Error> {
    sqlx::query_scalar("SELECT title FROM knowledge WHERE id = ?")
        .bind(id)
        .fetch_optional(conn)
        .await
}

/// Sets the lesson's `folder_id` and nothing else.
pub(super) async fn set_lesson_folder(
    conn: &mut SqliteConnection,
    id: i64,
    folder_id: i64,
) -> Result<(), sqlx::Error> {
    sqlx::query("UPDATE knowledge SET folder_id = ? WHERE id = ?")
        .bind(folder_id)
        .bind(id)
        .execute(conn)
        .await?;
    Ok(())
}

/// Ids of the lessons in a folder; the Inbox also holds the lessons with no folder.
pub(super) async fn lesson_ids_in(
    conn: &mut SqliteConnection,
    folder_id: i64,
    is_inbox: bool,
) -> Result<Vec<i64>, sqlx::Error> {
    let rows: Vec<(i64,)> = sqlx::query_as(
        "SELECT id FROM knowledge WHERE folder_id = ? OR (? AND folder_id IS NULL) ORDER BY id",
    )
    .bind(folder_id)
    .bind(is_inbox)
    .fetch_all(conn)
    .await?;
    Ok(rows.into_iter().map(|(id,)| id).collect())
}

/// How many lessons sit in a folder (counting no-folder lessons in the Inbox).
pub(super) async fn lesson_count_in(
    conn: &mut SqliteConnection,
    folder_id: i64,
    is_inbox: bool,
) -> Result<i64, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT COUNT(*) FROM knowledge WHERE folder_id = ? OR (? AND folder_id IS NULL)",
    )
    .bind(folder_id)
    .bind(is_inbox)
    .fetch_one(conn)
    .await
}

/// The knowledge statuses that end a row, the same as the ones `themes::member_states` leaves out.
/// A test of the counts route fails if the two come to differ.
const ENDED_STATUSES: [&str; 6] = [
    "rejected",
    "expired",
    "reverted",
    "superseded",
    "archived",
    "closed",
];

/// How many live lessons sit in the Inbox, counting the lessons with no folder. Live is any status
/// outside [`ENDED_STATUSES`].
pub(super) async fn live_lesson_count_in_inbox(
    conn: &mut SqliteConnection,
    inbox: i64,
) -> Result<i64, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT COUNT(*) FROM knowledge
          WHERE (folder_id = ? OR folder_id IS NULL)
            AND status NOT IN (SELECT value FROM json_each(?))",
    )
    .bind(inbox)
    .bind(serde_json::json!(ENDED_STATUSES).to_string())
    .fetch_one(conn)
    .await
}

/// How many lessons wait for the owner's approval: `proposed` and not an observation, the rows the
/// shell's queue picks out of `GET /knowledge`.
pub(super) async fn proposed_lesson_count(conn: &mut SqliteConnection) -> Result<i64, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT COUNT(*) FROM knowledge WHERE status = 'proposed' AND scope_kind <> 'observation'",
    )
    .fetch_one(conn)
    .await
}

/// One lesson as the tree lists it.
pub(super) struct LessonRow {
    pub id: i64,
    pub folder_id: Option<i64>,
    pub title: String,
    pub status: String,
}

/// Every lesson, by id.
pub(super) async fn list_lessons(
    conn: &mut SqliteConnection,
) -> Result<Vec<LessonRow>, sqlx::Error> {
    let rows: Vec<(i64, Option<i64>, String, String)> =
        sqlx::query_as("SELECT id, folder_id, title, status FROM knowledge ORDER BY id")
            .fetch_all(conn)
            .await?;
    Ok(rows
        .into_iter()
        .map(|(id, folder_id, title, status)| LessonRow {
            id,
            folder_id,
            title,
            status,
        })
        .collect())
}

/// Lessons whose `folder_id` names a folder that does not exist.
pub(super) async fn lesson_orphans(conn: &mut SqliteConnection) -> Result<i64, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT COUNT(*) FROM knowledge k
          WHERE k.folder_id IS NOT NULL
            AND NOT EXISTS (SELECT 1 FROM brain_folders f WHERE f.id = k.folder_id)",
    )
    .fetch_one(conn)
    .await
}

/// `None` when the item does not exist, else its stored `folder_id`.
pub(super) async fn item_folder(
    conn: &mut SqliteConnection,
    item: ItemRef,
) -> Result<Option<Option<i64>>, sqlx::Error> {
    match item.kind {
        ItemKind::Note => notes::folder_of(conn, item.id).await,
        ItemKind::Lesson => lesson_folder(conn, item.id).await,
    }
}

/// Sets the item's `folder_id` and nothing else.
pub(super) async fn set_item_folder(
    conn: &mut SqliteConnection,
    item: ItemRef,
    folder_id: i64,
) -> Result<(), sqlx::Error> {
    match item.kind {
        ItemKind::Note => notes::set_folder(conn, item.id, folder_id).await,
        ItemKind::Lesson => set_lesson_folder(conn, item.id, folder_id).await,
    }
}

// ---- moving one item ----

/// Moves one item to a folder, in its own write transaction. See [`move_item_in`].
pub async fn move_item(
    pool: &SqlitePool,
    who: &Who,
    item: ItemRef,
    folder_id: i64,
) -> Result<(), FolderError> {
    let mut tx = crate::storage::begin_write(pool).await?;
    move_item_in(&mut tx, who, item, folder_id).await?;
    tx.commit().await?;
    Ok(())
}

/// Moves one item to a folder on a connection the caller holds (inside the caller's
/// transaction). Changes the item's `folder_id` and nothing else: never scope, status,
/// `updated_at` or the embedding. Writes one [`EVENT_ITEM_MOVE`] event with the from and to folder
/// paths. A move to the folder the item is already in does nothing and writes no event.
///
/// Errors: `not_found` for a missing item or folder; `forbidden` when an agent moves a note (B1:
/// agents never move the owner's notes; they may move lessons and work on folders).
pub async fn move_item_in(
    conn: &mut SqliteConnection,
    who: &Who,
    item: ItemRef,
    folder_id: i64,
) -> Result<(), FolderError> {
    if item.kind == ItemKind::Note && matches!(who, Who::Agent(_)) {
        return Err(FolderError::forbidden(
            "an agent cannot move the owner's notes",
        ));
    }
    tree::require_folder(conn, folder_id).await?;
    let stored = item_folder(conn, item)
        .await?
        .ok_or_else(|| FolderError::not_found(format!("{} {}", item.kind.as_str(), item.id)))?;
    if stored == Some(folder_id) {
        return Ok(());
    }
    let from = match stored {
        Some(id) => id,
        None => tree::inbox_id(conn).await?,
    };
    let from_path = tree::path_or_blank(conn, Some(from)).await?;
    let to_path = tree::folder_path(conn, folder_id).await?;
    set_item_folder(conn, item, folder_id).await?;
    record_event(
        conn,
        who,
        EVENT_ITEM_MOVE,
        Some(folder_id),
        Some(item),
        serde_json::json!({ "from": from_path, "to": to_path }),
    )
    .await?;
    Ok(())
}

/// Files a lesson an agent has just proposed in `folder_id` and records it: one
/// [`EVENT_ITEM_MOVE`] event by `who`, with `from` null (the lesson had no place yet) and the
/// folder's path. Unlike [`move_item_in`] it writes the event even when the folder is the one the
/// writer chose by default, so the owner sees every agent proposal in the folder's history.
pub async fn file_proposed_in(
    conn: &mut SqliteConnection,
    who: &Who,
    lesson_id: i64,
    folder_id: i64,
) -> Result<(), FolderError> {
    let item = ItemRef {
        kind: ItemKind::Lesson,
        id: lesson_id,
    };
    tree::require_folder(conn, folder_id).await?;
    let to_path = tree::folder_path(conn, folder_id).await?;
    set_item_folder(conn, item, folder_id).await?;
    record_event(
        conn,
        who,
        EVENT_ITEM_MOVE,
        Some(folder_id),
        Some(item),
        serde_json::json!({ "from": null, "to": to_path, "proposed": true }),
    )
    .await?;
    Ok(())
}

// ---- paths ----

/// Folds a title into a path slug: ASCII only, lower case, runs of anything but letters and digits
/// become one `-`, no `-` at either end, at most [`MAX_SLUG_CHARS`] characters. Common accented
/// Latin letters fold to their base letter. An empty result is `item`.
pub fn item_slug(text: &str) -> String {
    let mut slug = String::new();
    let mut dash = false;
    for c in text.chars() {
        match fold_char(c) {
            Some(c) if c.is_ascii_alphanumeric() => {
                if dash && !slug.is_empty() {
                    slug.push('-');
                }
                dash = false;
                slug.push(c.to_ascii_lowercase());
            }
            _ => dash = true,
        }
        if slug.len() >= MAX_SLUG_CHARS {
            break;
        }
    }
    slug.truncate(MAX_SLUG_CHARS);
    let slug = slug.trim_end_matches('-').to_string();
    if slug.is_empty() {
        "item".to_string()
    } else {
        slug
    }
}

/// ASCII as is; the common accented Latin letters to their base letter; anything else `None`.
fn fold_char(c: char) -> Option<char> {
    if c.is_ascii() {
        return Some(c);
    }
    let lower = c.to_lowercase().next().unwrap_or(c);
    let base = match lower {
        '\u{e0}'..='\u{e5}' => 'a',
        '\u{e7}' => 'c',
        '\u{e8}'..='\u{eb}' => 'e',
        '\u{ec}'..='\u{ef}' => 'i',
        '\u{f1}' => 'n',
        '\u{f2}'..='\u{f6}' => 'o',
        '\u{f9}'..='\u{fc}' => 'u',
        _ => return None,
    };
    Some(base)
}

async fn item_title(conn: &mut SqliteConnection, item: ItemRef) -> Result<String, FolderError> {
    let title = match item.kind {
        ItemKind::Note => notes::title_of(conn, item.id).await?,
        ItemKind::Lesson => lesson_title(conn, item.id).await?,
    };
    title.ok_or_else(|| FolderError::not_found(format!("{} {}", item.kind.as_str(), item.id)))
}

/// The item's current path: `<folder path>/<slug>~<k|n><id>`. An item with no folder is in the
/// Inbox. `not_found` for a missing item.
pub async fn item_path(conn: &mut SqliteConnection, item: ItemRef) -> Result<String, FolderError> {
    let stored = item_folder(conn, item)
        .await?
        .ok_or_else(|| FolderError::not_found(format!("{} {}", item.kind.as_str(), item.id)))?;
    let folder = match stored {
        Some(id) => id,
        None => tree::inbox_id(conn).await?,
    };
    let title = item_title(conn, item).await?;
    let folder_path = tree::path_or_blank(conn, Some(folder)).await?;
    Ok(format!(
        "{folder_path}/{}~{}{}",
        item_slug(&title),
        item.kind.path_letter(),
        item.id
    ))
}

/// An item a path named, with where it is now.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ResolvedItem {
    pub kind: ItemKind,
    pub id: i64,
    /// The folder it is in (the Inbox for a stored `NULL`).
    pub folder_id: i64,
    /// Its current canonical path, which may differ from the one asked for.
    pub path: String,
}

/// Reads an item path back from its `~k<id>` / `~n<id>` suffix alone; the folder part and the slug
/// are ignored. `invalid_path` when there is no such suffix, `not_found` when the item is gone.
pub async fn resolve_item_path(
    conn: &mut SqliteConnection,
    path: &str,
) -> Result<ResolvedItem, FolderError> {
    let item = parse_suffix(path).ok_or_else(|| {
        FolderError::new(
            FolderErrorCode::InvalidPath,
            "an item path ends in ~k<id> or ~n<id>",
        )
    })?;
    let stored = item_folder(conn, item)
        .await?
        .ok_or_else(|| FolderError::not_found(format!("{} {}", item.kind.as_str(), item.id)))?;
    let folder_id = match stored {
        Some(id) => id,
        None => tree::inbox_id(conn).await?,
    };
    let path = item_path(conn, item).await?;
    Ok(ResolvedItem {
        kind: item.kind,
        id: item.id,
        folder_id,
        path,
    })
}

/// The `ItemRef` of a path's `~k<id>` / `~n<id>` suffix.
pub(super) fn parse_suffix(path: &str) -> Option<ItemRef> {
    let (_, suffix) = path.trim().rsplit_once('~')?;
    let mut chars = suffix.chars();
    let kind = match chars.next()? {
        'k' | 'K' => ItemKind::Lesson,
        'n' | 'N' => ItemKind::Note,
        _ => return None,
    };
    let digits = chars.as_str();
    if digits.is_empty() || !digits.chars().all(|c| c.is_ascii_digit()) {
        return None;
    }
    let id = digits.parse::<i64>().ok()?;
    Some(ItemRef { kind, id })
}
