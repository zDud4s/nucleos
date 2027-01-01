//! Reading the tree: folder rows, paths, depth, effective visibility and the listing.

use std::collections::HashMap;

use serde::Serialize;
use sqlx::{SqliteConnection, SqlitePool};

use super::{
    FolderError, FolderErrorCode, ItemKind, KIND_INBOX, MAX_DEPTH, Visibility, items, name_key,
    notes,
};

/// Guard on every upward walk, so a bad row can never loop.
const WALK_GUARD: i64 = 64;

/// One folder row.
#[derive(Debug, Clone)]
pub(super) struct FolderRow {
    pub id: i64,
    pub parent_id: Option<i64>,
    pub name: String,
    pub kind: String,
    pub agent_visible: i64,
}

impl FolderRow {
    /// Inbox or a fixed root: cannot be renamed, moved or deleted.
    pub fn is_fixed(&self) -> bool {
        self.kind != super::KIND_USER
    }

    pub fn is_inbox(&self) -> bool {
        self.kind == KIND_INBOX
    }
}

pub(super) async fn folder_row(
    conn: &mut SqliteConnection,
    id: i64,
) -> Result<Option<FolderRow>, sqlx::Error> {
    let row: Option<(i64, Option<i64>, String, String, i64)> = sqlx::query_as(
        "SELECT id, parent_id, name, kind, agent_visible FROM brain_folders WHERE id = ?",
    )
    .bind(id)
    .fetch_optional(conn)
    .await?;
    Ok(
        row.map(|(id, parent_id, name, kind, agent_visible)| FolderRow {
            id,
            parent_id,
            name,
            kind,
            agent_visible,
        }),
    )
}

/// The folder row, or `not_found`.
pub(super) async fn require_folder(
    conn: &mut SqliteConnection,
    id: i64,
) -> Result<FolderRow, FolderError> {
    folder_row(conn, id)
        .await?
        .ok_or_else(|| FolderError::not_found(format!("folder {id}")))
}

/// The child of `parent` (top level for `None`) named `name`, ignoring case.
pub(super) async fn child_named(
    conn: &mut SqliteConnection,
    parent: Option<i64>,
    name: &str,
) -> Result<Option<i64>, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT id FROM brain_folders WHERE COALESCE(parent_id, 0) = COALESCE(?, 0) AND name_key = ?",
    )
    .bind(parent)
    .bind(name_key(name))
    .fetch_optional(conn)
    .await
}

/// The id of the Inbox. Every item with no folder reads as being here.
pub async fn inbox_id(conn: &mut SqliteConnection) -> Result<i64, FolderError> {
    let id: Option<i64> =
        sqlx::query_scalar("SELECT id FROM brain_folders WHERE kind = ? ORDER BY id LIMIT 1")
            .bind(KIND_INBOX)
            .fetch_optional(conn)
            .await?;
    id.ok_or_else(|| FolderError::new(FolderErrorCode::Internal, "the Inbox is missing"))
}

/// The folder and its ancestors, the folder first. Stops at a missing parent or the guard.
pub(super) async fn ancestors(
    conn: &mut SqliteConnection,
    folder_id: i64,
) -> Result<Vec<FolderRow>, FolderError> {
    let mut chain = vec![require_folder(conn, folder_id).await?];
    while let Some(parent) = chain.last().and_then(|row| row.parent_id) {
        if chain.len() as i64 >= WALK_GUARD || chain.iter().any(|row| row.id == parent) {
            break;
        }
        match folder_row(conn, parent).await? {
            Some(row) => chain.push(row),
            None => break,
        }
    }
    Ok(chain)
}

/// The level a folder sits at: 1 for a top-level folder.
pub(super) async fn depth(conn: &mut SqliteConnection, folder_id: i64) -> Result<i64, FolderError> {
    Ok(ancestors(conn, folder_id).await?.len() as i64)
}

/// Levels in the subtree under and including `folder_id`: 1 for a folder with no subfolders.
pub(super) async fn subtree_height(
    conn: &mut SqliteConnection,
    folder_id: i64,
) -> Result<i64, sqlx::Error> {
    sqlx::query_scalar(
        "WITH RECURSIVE sub(id, level) AS (
             SELECT id, 1 FROM brain_folders WHERE id = ?
             UNION
             SELECT f.id, sub.level + 1 FROM brain_folders f JOIN sub ON f.parent_id = sub.id
              WHERE sub.level < ?
         )
         SELECT MAX(level) FROM sub",
    )
    .bind(folder_id)
    .bind(WALK_GUARD)
    .fetch_one(conn)
    .await
}

/// Whether `candidate` is `folder_id` itself or one of its descendants (the cycle check).
pub(super) async fn is_in_subtree(
    conn: &mut SqliteConnection,
    folder_id: i64,
    candidate: i64,
) -> Result<bool, sqlx::Error> {
    let hit: i64 = sqlx::query_scalar(
        "WITH RECURSIVE sub(id) AS (
             SELECT ?
             UNION
             SELECT f.id FROM brain_folders f JOIN sub ON f.parent_id = sub.id
         )
         SELECT COUNT(*) FROM sub WHERE id = ?",
    )
    .bind(folder_id)
    .bind(candidate)
    .fetch_one(conn)
    .await?;
    Ok(hit > 0)
}

/// Checks that a folder at `level` is within [`MAX_DEPTH`].
pub(super) fn check_depth(level: i64) -> Result<(), FolderError> {
    if level > MAX_DEPTH {
        return Err(FolderError::new(
            FolderErrorCode::TooDeep,
            format!("folders nest at most {MAX_DEPTH} levels"),
        ));
    }
    Ok(())
}

/// The folder's path from the top: names joined by `/`, e.g. `Projects/nucleos/Design`.
pub async fn folder_path(
    conn: &mut SqliteConnection,
    folder_id: i64,
) -> Result<String, FolderError> {
    let chain = ancestors(conn, folder_id).await?;
    Ok(chain
        .iter()
        .rev()
        .map(|row| row.name.as_str())
        .collect::<Vec<_>>()
        .join("/"))
}

/// Path of a folder that may be missing: `""` for `None` (top level), the id for a missing row.
pub(super) async fn path_or_blank(
    conn: &mut SqliteConnection,
    folder_id: Option<i64>,
) -> Result<String, FolderError> {
    match folder_id {
        None => Ok(String::new()),
        Some(id) => match folder_path(conn, id).await {
            Err(error) if error.code == FolderErrorCode::NotFound => Ok(format!("#{id}")),
            other => other,
        },
    }
}

/// The folder a `/`-joined path names, matching each name ignoring case. `invalid_path` for an
/// empty path, `not_found` when a step is missing.
pub async fn resolve_folder_path(
    conn: &mut SqliteConnection,
    path: &str,
) -> Result<i64, FolderError> {
    let steps: Vec<&str> = path.split('/').filter(|step| !step.is_empty()).collect();
    if steps.is_empty() {
        return Err(FolderError::new(
            FolderErrorCode::InvalidPath,
            "an empty folder path",
        ));
    }
    let mut parent = None;
    for step in steps {
        match child_named(conn, parent, step).await? {
            Some(id) => parent = Some(id),
            None => return Err(FolderError::not_found(format!("folder {path}"))),
        }
    }
    parent.ok_or_else(|| FolderError::not_found(format!("folder {path}")))
}

/// Whether agents may see what is in a folder.
///
/// The rule: walk from the folder up to its top-level ancestor and take the first folder whose
/// own setting is not [`Visibility::Inherit`]: [`Visibility::On`] means visible,
/// [`Visibility::Off`] hidden. A chain that is `Inherit` all the way up is hidden: nothing is
/// visible to agents until the owner opens it. Visibility only ever adds to what scope and status
/// already allow; it never lifts a lesson into a prompt by itself.
pub async fn effective_agent_visible(
    conn: &mut SqliteConnection,
    folder_id: i64,
) -> Result<bool, FolderError> {
    for row in ancestors(conn, folder_id).await? {
        match Visibility::from_db(row.agent_visible) {
            Visibility::On => return Ok(true),
            Visibility::Off => return Ok(false),
            Visibility::Inherit => {}
        }
    }
    Ok(false)
}

/// One folder of the listing.
#[derive(Debug, Clone, Serialize)]
pub struct FolderNode {
    pub id: i64,
    pub parent_id: Option<i64>,
    pub name: String,
    /// [`super::KIND_USER`], [`super::KIND_INBOX`] or [`super::KIND_ROOT`].
    pub kind: String,
    /// The full path, e.g. `Projects/nucleos`.
    pub path: String,
    /// The folder's own setting.
    pub visibility: Visibility,
    /// What [`effective_agent_visible`] answers for it.
    pub agent_visible: bool,
    /// Whether the folder has a text (B5).
    pub has_text: bool,
    /// Items directly in it (no-folder items count in the Inbox).
    pub items: i64,
    /// Subfolders directly in it.
    pub folders: i64,
}

/// One item of the listing.
#[derive(Debug, Clone, Serialize)]
pub struct TreeItem {
    pub id: i64,
    pub kind: ItemKind,
    pub title: String,
    /// The folder it reads as being in: a stored `NULL` is reported as the Inbox.
    pub folder_id: i64,
    /// The note's `state` or the lesson's `status`, for the caller to filter on.
    pub status: String,
}

/// The whole tree: every folder with its counts, every item, and the unfiled count.
#[derive(Debug, Clone, Serialize)]
pub struct FolderTree {
    /// Folders ordered by path.
    pub folders: Vec<FolderNode>,
    /// Notes then lessons, each by id.
    pub items: Vec<TreeItem>,
    /// Items in the Inbox, counting those with no folder.
    pub unfiled: i64,
    pub inbox_id: i64,
}

/// One `brain_folders` row as [`list_tree`] reads it: id, parent_id, name, kind, stored
/// agent_visible, has text.
type TreeRow = (i64, Option<i64>, String, String, i64, bool);

/// Lists the whole tree. Every note and every lesson is listed, whatever its state or status;
/// [`TreeItem::status`] lets the caller hide the ones it does not show.
pub async fn list_tree(pool: &SqlitePool) -> Result<FolderTree, FolderError> {
    let mut conn = pool.acquire().await?;
    let conn = &mut *conn;
    let inbox = inbox_id(conn).await?;
    let rows: Vec<TreeRow> = sqlx::query_as(
        "SELECT id, parent_id, name, kind, agent_visible, text IS NOT NULL AND text <> ''
           FROM brain_folders ORDER BY id",
    )
    .fetch_all(&mut *conn)
    .await?;

    let mut items = Vec::new();
    for note in notes::list(conn).await? {
        items.push(TreeItem {
            id: note.id,
            kind: ItemKind::Note,
            title: note.title,
            folder_id: note.folder_id.unwrap_or(inbox),
            status: note.state,
        });
    }
    for lesson in items::list_lessons(conn).await? {
        items.push(TreeItem {
            id: lesson.id,
            kind: ItemKind::Lesson,
            title: lesson.title,
            folder_id: lesson.folder_id.unwrap_or(inbox),
            status: lesson.status,
        });
    }

    let mut item_counts: HashMap<i64, i64> = HashMap::new();
    for item in &items {
        *item_counts.entry(item.folder_id).or_default() += 1;
    }
    let mut child_counts: HashMap<i64, i64> = HashMap::new();
    for row in &rows {
        if let Some(parent) = row.1 {
            *child_counts.entry(parent).or_default() += 1;
        }
    }
    let by_id: HashMap<i64, &TreeRow> = rows.iter().map(|row| (row.0, row)).collect();

    let mut folders = Vec::with_capacity(rows.len());
    for row in &rows {
        let (id, parent_id, name, kind, stored, has_text) = row.clone();
        // Path and effective visibility from the rows in memory, with the same walk guard.
        let mut names = vec![name.clone()];
        let mut visible = None;
        let mut current = Some(row);
        let mut steps = 0;
        while let Some(folder) = current {
            if visible.is_none() {
                visible = match Visibility::from_db(folder.4) {
                    Visibility::On => Some(true),
                    Visibility::Off => Some(false),
                    Visibility::Inherit => None,
                };
            }
            steps += 1;
            current = match folder.1 {
                Some(parent) if steps < WALK_GUARD => by_id.get(&parent).copied(),
                _ => None,
            };
            if let Some(parent) = current {
                names.push(parent.2.clone());
            }
        }
        names.reverse();
        folders.push(FolderNode {
            id,
            parent_id,
            name,
            kind,
            path: names.join("/"),
            visibility: Visibility::from_db(stored),
            agent_visible: visible.unwrap_or(false),
            has_text,
            items: item_counts.get(&id).copied().unwrap_or(0),
            folders: child_counts.get(&id).copied().unwrap_or(0),
        });
    }
    folders.sort_by_key(|a| a.path.to_lowercase());
    let unfiled = item_counts.get(&inbox).copied().unwrap_or(0);
    Ok(FolderTree {
        folders,
        items,
        unfiled,
        inbox_id: inbox,
    })
}

/// Items (notes and lessons) whose `folder_id` names a folder that does not exist. Always 0 when
/// every change goes through this module: a folder is deleted only when empty.
pub async fn orphan_count(conn: &mut SqliteConnection) -> Result<i64, FolderError> {
    let notes = notes::orphans(conn).await?;
    let lessons = items::lesson_orphans(conn).await?;
    Ok(notes + lessons)
}

/// What waits for the owner, as the Brain page's header and queue count it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct NeedsYouCounts {
    /// Open capture requests.
    pub open_questions: i64,
    /// Proposed lessons, observations aside.
    pub lessons_to_approve: i64,
    /// Loadout tools in `proposed`.
    pub proposed_tools: i64,
    /// Themes in `proposed`.
    pub proposed_themes: i64,
    /// Live lessons and active notes in the Inbox, counting those with no folder. Unlike
    /// [`FolderTree::unfiled`], ended rows are left out.
    pub unfiled: i64,
}

impl FolderTree {
    /// The live counts, in a fixed number of queries. It sits on [`FolderTree`] so that the route
    /// reaches it through an export that already exists.
    pub async fn needs_you_counts(pool: &SqlitePool) -> Result<NeedsYouCounts, FolderError> {
        let open_questions =
            crate::capture::list(pool, crate::capture::Listing::Open, chrono::Utc::now())
                .await?
                .len() as i64;
        let proposed_tools = crate::tool_loadout::list(pool, None, None, Some("proposed"))
            .await?
            .len() as i64;
        let proposed_themes = crate::themes::proposed_count(pool).await?;
        // Acquired after the pool reads above, so this call never holds two connections.
        let mut conn = pool.acquire().await?;
        let conn = &mut *conn;
        let inbox = inbox_id(conn).await?;
        Ok(NeedsYouCounts {
            open_questions,
            lessons_to_approve: items::proposed_lesson_count(conn).await?,
            proposed_tools,
            proposed_themes,
            unfiled: items::live_lesson_count_in_inbox(conn, inbox).await?
                + notes::active_count_in_inbox(conn, inbox).await?,
        })
    }
}
