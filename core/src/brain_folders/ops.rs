//! Changing the tree: create, rename, move and delete a folder, move everything out of a folder at
//! once, and the owner's folder text and visibility. Each runs in one write transaction
//! (`storage::begin_write`, `BEGIN IMMEDIATE`), so its checks and its writes see the same tree; an
//! error rolls the whole operation back. Each writes its event in the same transaction.

use serde::Serialize;
use sqlx::{SqliteConnection, SqlitePool};

use super::{
    EVENT_CREATE, EVENT_DELETE, EVENT_MOVE, EVENT_RENAME, EVENT_TEXT, EVENT_VISIBILITY,
    FolderError, FolderErrorCode, ItemKind, ItemRef, KIND_USER, MAX_TEXT_CHARS, Visibility, Who,
    items, name_key, notes, now, record_event, tree, validate_name,
};

fn exists(name: &str) -> FolderError {
    FolderError::new(
        FolderErrorCode::Exists,
        format!("a folder named {name} is already there"),
    )
}

fn fixed(row: &tree::FolderRow) -> FolderError {
    FolderError::forbidden(format!("{} is a fixed folder", row.name))
}

fn owner_only(who: &Who, what: &str) -> Result<(), FolderError> {
    if who.is_owner() {
        Ok(())
    } else {
        Err(FolderError::forbidden(format!(
            "only the owner sets {what}"
        )))
    }
}

async fn child_ids(conn: &mut SqliteConnection, parent: i64) -> Result<Vec<i64>, sqlx::Error> {
    let rows: Vec<(i64,)> =
        sqlx::query_as("SELECT id FROM brain_folders WHERE parent_id = ? ORDER BY id")
            .bind(parent)
            .fetch_all(conn)
            .await?;
    Ok(rows.into_iter().map(|(id,)| id).collect())
}

/// Creates a `user` folder under `parent_id` (top level for `None`) and returns its id.
///
/// Errors: `invalid_name` / `too_long` ([`validate_name`]); `not_found` for a missing parent;
/// `too_deep` past [`super::MAX_DEPTH`]; `exists` when a sibling has the name, ignoring case.
/// Folders may be created under the fixed folders.
pub async fn create_folder(
    pool: &SqlitePool,
    who: &Who,
    parent_id: Option<i64>,
    name: &str,
) -> Result<i64, FolderError> {
    validate_name(name)?;
    let mut tx = crate::storage::begin_write(pool).await?;
    let conn = &mut *tx;
    let level = match parent_id {
        Some(parent) => tree::depth(conn, parent).await? + 1,
        None => 1,
    };
    tree::check_depth(level)?;
    if tree::child_named(conn, parent_id, name).await?.is_some() {
        return Err(exists(name));
    }
    let id = insert_folder(conn, parent_id, name, KIND_USER).await?;
    let parent_path = tree::path_or_blank(conn, parent_id).await?;
    record_event(
        conn,
        who,
        EVENT_CREATE,
        Some(id),
        None,
        serde_json::json!({ "name": name, "parent": parent_path }),
    )
    .await?;
    tx.commit().await?;
    Ok(id)
}

/// Inserts a folder row with no checks; the callers check.
pub(super) async fn insert_folder(
    conn: &mut SqliteConnection,
    parent_id: Option<i64>,
    name: &str,
    kind: &str,
) -> Result<i64, sqlx::Error> {
    let at = now();
    sqlx::query_scalar(
        "INSERT INTO brain_folders (parent_id, name, name_key, kind, created_at, updated_at)
         VALUES (?, ?, ?, ?, ?, ?) RETURNING id",
    )
    .bind(parent_id)
    .bind(name)
    .bind(name_key(name))
    .bind(kind)
    .bind(&at)
    .bind(&at)
    .fetch_one(conn)
    .await
}

/// Renames a folder. A change of case only is allowed; the same name is a no-op with no event.
///
/// Errors: `invalid_name` / `too_long`; `not_found`; `forbidden` for a fixed folder; `exists` when
/// another sibling has the name, ignoring case.
pub async fn rename_folder(
    pool: &SqlitePool,
    who: &Who,
    folder_id: i64,
    name: &str,
) -> Result<(), FolderError> {
    validate_name(name)?;
    let mut tx = crate::storage::begin_write(pool).await?;
    let conn = &mut *tx;
    let row = tree::require_folder(conn, folder_id).await?;
    if row.is_fixed() {
        return Err(fixed(&row));
    }
    if row.name == name {
        return Ok(());
    }
    if let Some(other) = tree::child_named(conn, row.parent_id, name).await? {
        if other != folder_id {
            return Err(exists(name));
        }
    }
    sqlx::query("UPDATE brain_folders SET name = ?, name_key = ?, updated_at = ? WHERE id = ?")
        .bind(name)
        .bind(name_key(name))
        .bind(now())
        .bind(folder_id)
        .execute(&mut *conn)
        .await?;
    record_event(
        conn,
        who,
        EVENT_RENAME,
        Some(folder_id),
        None,
        serde_json::json!({ "from": row.name, "to": name }),
    )
    .await?;
    tx.commit().await?;
    Ok(())
}

/// Moves a folder, with everything in it, under `new_parent` (top level for `None`). Moving to
/// the parent it already has is a no-op with no event.
///
/// Errors: `not_found`; `forbidden` for a fixed folder; `cycle` when `new_parent` is the folder or
/// one of its descendants (a recursive CTE in the same transaction); `too_deep` when the deepest
/// folder of the moved subtree would pass [`super::MAX_DEPTH`]; `exists` on a name clash.
pub async fn move_folder(
    pool: &SqlitePool,
    who: &Who,
    folder_id: i64,
    new_parent: Option<i64>,
) -> Result<(), FolderError> {
    let mut tx = crate::storage::begin_write(pool).await?;
    let row = tree::require_folder(&mut *tx, folder_id).await?;
    if row.is_fixed() {
        return Err(fixed(&row));
    }
    move_folder_in(&mut *tx, who, &row, new_parent).await?;
    tx.commit().await?;
    Ok(())
}

/// The checks and the write of a folder move, on the caller's transaction. Fixed folders are the
/// caller's check.
async fn move_folder_in(
    conn: &mut SqliteConnection,
    who: &Who,
    row: &tree::FolderRow,
    new_parent: Option<i64>,
) -> Result<(), FolderError> {
    if row.parent_id == new_parent {
        return Ok(());
    }
    let base = match new_parent {
        Some(parent) => {
            tree::require_folder(conn, parent).await?;
            if tree::is_in_subtree(conn, row.id, parent).await? {
                return Err(FolderError::new(
                    FolderErrorCode::Cycle,
                    format!("{} cannot go inside itself", row.name),
                ));
            }
            tree::depth(conn, parent).await?
        }
        None => 0,
    };
    tree::check_depth(base + tree::subtree_height(conn, row.id).await?)?;
    if tree::child_named(conn, new_parent, &row.name)
        .await?
        .is_some()
    {
        return Err(exists(&row.name));
    }
    let from = tree::path_or_blank(conn, row.parent_id).await?;
    let to = tree::path_or_blank(conn, new_parent).await?;
    sqlx::query("UPDATE brain_folders SET parent_id = ?, updated_at = ? WHERE id = ?")
        .bind(new_parent)
        .bind(now())
        .bind(row.id)
        .execute(&mut *conn)
        .await?;
    record_event(
        conn,
        who,
        EVENT_MOVE,
        Some(row.id),
        None,
        serde_json::json!({ "name": row.name, "from": from, "to": to }),
    )
    .await?;
    Ok(())
}

/// Deletes an empty folder.
///
/// Errors: `not_found`; `forbidden` for a fixed folder; `not_empty` while it holds a subfolder or
/// an item ([`move_contents`] empties it first). Never leaves an item pointing at it.
pub async fn delete_folder(
    pool: &SqlitePool,
    who: &Who,
    folder_id: i64,
) -> Result<(), FolderError> {
    let mut tx = crate::storage::begin_write(pool).await?;
    let conn = &mut *tx;
    let row = tree::require_folder(conn, folder_id).await?;
    if row.is_fixed() {
        return Err(fixed(&row));
    }
    let folders = child_ids(conn, folder_id).await?.len();
    let item_count = notes::count_in(conn, folder_id, false).await?
        + items::lesson_count_in(conn, folder_id, false).await?;
    if folders > 0 || item_count > 0 {
        return Err(FolderError::new(
            FolderErrorCode::NotEmpty,
            format!(
                "{} holds {folders} folders and {item_count} items",
                row.name
            ),
        ));
    }
    let parent = tree::path_or_blank(conn, row.parent_id).await?;
    sqlx::query("DELETE FROM brain_folders WHERE id = ?")
        .bind(folder_id)
        .execute(&mut *conn)
        .await?;
    record_event(
        conn,
        who,
        EVENT_DELETE,
        Some(folder_id),
        None,
        serde_json::json!({ "name": row.name, "parent": parent }),
    )
    .await?;
    tx.commit().await?;
    Ok(())
}

/// What [`move_contents`] moved.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
pub struct MovedCounts {
    /// Notes and lessons moved.
    pub items: u64,
    /// Subfolders moved (each with its own subtree).
    pub folders: u64,
}

/// Moves everything directly in `from_id` (its subfolders, with their subtrees, and its items;
/// for the Inbox that includes the items with no folder) into `to_id`, in one transaction: all of
/// it moves or none of it. One event per subfolder and per item. `from_id == to_id` moves nothing.
///
/// Errors: `not_found` for either folder; `forbidden` when an agent's move would carry notes;
/// `cycle` when `to_id` is inside `from_id`; `too_deep`; `exists` when a subfolder's name is taken
/// in `to_id`.
pub async fn move_contents(
    pool: &SqlitePool,
    who: &Who,
    from_id: i64,
    to_id: i64,
) -> Result<MovedCounts, FolderError> {
    let mut tx = crate::storage::begin_write(pool).await?;
    let conn = &mut *tx;
    let from = tree::require_folder(conn, from_id).await?;
    tree::require_folder(conn, to_id).await?;
    if from_id == to_id {
        return Ok(MovedCounts::default());
    }
    let note_ids = notes::ids_in(conn, from_id, from.is_inbox()).await?;
    if !note_ids.is_empty() && matches!(who, Who::Agent(_)) {
        return Err(FolderError::forbidden(
            "an agent cannot move the owner's notes",
        ));
    }
    let lesson_ids = items::lesson_ids_in(conn, from_id, from.is_inbox()).await?;
    let mut moved = MovedCounts::default();
    for child in child_ids(conn, from_id).await? {
        let row = tree::require_folder(conn, child).await?;
        move_folder_in(conn, who, &row, Some(to_id)).await?;
        moved.folders += 1;
    }
    let note_refs = note_ids.into_iter().map(|id| ItemRef {
        kind: ItemKind::Note,
        id,
    });
    let lesson_refs = lesson_ids.into_iter().map(|id| ItemRef {
        kind: ItemKind::Lesson,
        id,
    });
    for item in note_refs.chain(lesson_refs) {
        items::move_item_in(conn, who, item, to_id).await?;
        moved.items += 1;
    }
    tx.commit().await?;
    Ok(moved)
}

/// Sets a folder's own visibility to agents (owner only). See [`Visibility`] and
/// [`super::effective_agent_visible`] for how it is inherited. Allowed on the fixed folders.
///
/// Errors: `forbidden` for anyone but the owner; `not_found`.
pub async fn set_agent_visible(
    pool: &SqlitePool,
    who: &Who,
    folder_id: i64,
    visibility: Visibility,
) -> Result<(), FolderError> {
    owner_only(who, "what agents see")?;
    let mut tx = crate::storage::begin_write(pool).await?;
    let conn = &mut *tx;
    let row = tree::require_folder(conn, folder_id).await?;
    if row.agent_visible == visibility.as_db() {
        return Ok(());
    }
    sqlx::query("UPDATE brain_folders SET agent_visible = ?, updated_at = ? WHERE id = ?")
        .bind(visibility.as_db())
        .bind(now())
        .bind(folder_id)
        .execute(&mut *conn)
        .await?;
    record_event(
        conn,
        who,
        EVENT_VISIBILITY,
        Some(folder_id),
        None,
        serde_json::json!({
            "name": row.name,
            "from": Visibility::from_db(row.agent_visible),
            "to": visibility,
        }),
    )
    .await?;
    tx.commit().await?;
    Ok(())
}

/// Sets a folder's text (B5, owner only); `None` or an empty text clears it. The event records
/// the folder name and the length, never the text.
///
/// Errors: `forbidden` for anyone but the owner; `too_long` past [`MAX_TEXT_CHARS`]; `not_found`.
pub async fn set_folder_text(
    pool: &SqlitePool,
    who: &Who,
    folder_id: i64,
    text: Option<&str>,
) -> Result<(), FolderError> {
    owner_only(who, "a folder's text")?;
    let text = text.filter(|text| !text.is_empty());
    let chars = text.map(|text| text.chars().count()).unwrap_or(0);
    if chars > MAX_TEXT_CHARS {
        return Err(FolderError::new(
            FolderErrorCode::TooLong,
            format!("a folder text has at most {MAX_TEXT_CHARS} characters"),
        ));
    }
    let mut tx = crate::storage::begin_write(pool).await?;
    let conn = &mut *tx;
    let row = tree::require_folder(conn, folder_id).await?;
    sqlx::query("UPDATE brain_folders SET text = ?, updated_at = ? WHERE id = ?")
        .bind(text)
        .bind(now())
        .bind(folder_id)
        .execute(&mut *conn)
        .await?;
    record_event(
        conn,
        who,
        EVENT_TEXT,
        Some(folder_id),
        None,
        serde_json::json!({ "name": row.name, "chars": chars }),
    )
    .await?;
    tx.commit().await?;
    Ok(())
}

/// A folder's text, `None` when it has none. `not_found` for a missing folder.
pub async fn folder_text(
    conn: &mut SqliteConnection,
    folder_id: i64,
) -> Result<Option<String>, FolderError> {
    let row: Option<(Option<String>,)> =
        sqlx::query_as("SELECT text FROM brain_folders WHERE id = ?")
            .bind(folder_id)
            .fetch_optional(conn)
            .await?;
    row.map(|(text,)| text)
        .ok_or_else(|| FolderError::not_found(format!("folder {folder_id}")))
}
