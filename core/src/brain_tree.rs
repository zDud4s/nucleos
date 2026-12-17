//! What an agent reads of the brain tree (spec "brain em árvore", phase F3, section 7):
//! [`ls`], [`read`] and [`search`]. The MCP tools `brain_ls`, `brain_read` and `brain_search` only
//! translate to these, through the `/brain/tree/*` routes. The reads write nothing; the two writes
//! (`brain_write`, `brain_move`) live in the `write` child module.
//!
//! What an agent may see (B1):
//! - **Lessons** by the rule of `recall`: `status = 'active'` only, in any folder.
//! - **Notes** only when `active` and in a folder that is `agent_visible`
//!   ([`effective_agent_visible`](crate::brain_folders::effective_agent_visible): none is until the
//!   owner opens it). Naming a hidden note is `forbidden`.
//! - **Folder texts** (B5) only of `agent_visible` folders.
//! - A hidden folder that holds notes, no active lesson and no subfolder has nothing for an agent:
//!   listing or searching it is `forbidden` rather than empty.
//!
//! Every title, body, snippet and folder text leaves through [`scrub`]. Paths use `/`, with no
//! leading or trailing `/`; `""` is the top. Errors are [`FolderError`], `{error, detail}`.

use std::collections::HashSet;

use serde::Serialize;
use sqlx::{SqliteConnection, SqlitePool};

use crate::brain_folders::{
    AgentNote, FolderError, FolderErrorCode, FolderNode, FolderTree, ItemKind, MAX_TEXT_CHARS,
    ResolvedItem, TreeItem, agent_note, folder_text, item_slug, list_tree, resolve_folder_path,
    resolve_item_path, search_notes,
};
use crate::distill::scrub;

mod write;
pub use write::{MAX_TITLE_CHARS, Moved, SOURCE_AGENT, Written, move_lesson, write};

/// Entries in one page of [`ls`].
pub const PAGE_SIZE: usize = 100;
/// Most hits [`search`] answers.
pub const MAX_HITS: usize = 20;
/// Characters of a digest and of a snippet.
pub const DIGEST_CHARS: usize = 160;

/// Characters of a snippet kept before the first matching term.
const SNIPPET_LEAD: usize = 40;
/// The note `state` and the lesson `status` an agent may see.
const LIVE: &str = "active";
const KIND_FOLDER: &str = "folder";

/// One line of a listing: a subfolder, a lesson or a note.
#[derive(Debug, Clone, Serialize)]
pub struct Entry {
    pub name: String,
    pub path: String,
    /// `folder`, `lesson` or `note`.
    pub kind: &'static str,
    /// Where an item came from; `null` for a folder.
    pub origin: Option<String>,
    pub created: String,
    /// The first [`DIGEST_CHARS`] characters of the body, or of a visible folder's text.
    pub digest: Option<String>,
    /// How many entries a subfolder lists; absent for an item.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub children: Option<usize>,
}

/// One page of a folder: subfolders by name, then notes, then lessons, each by id.
#[derive(Debug, Clone, Serialize)]
pub struct Listing {
    pub path: String,
    pub entries: Vec<Entry>,
    /// Pass it back to get the next page; `null` on the last one.
    pub cursor: Option<String>,
}

/// What [`read`] answers about a folder besides its text.
#[derive(Debug, Clone, Serialize)]
pub struct FolderMetadata {
    pub name: String,
    /// `user`, `inbox` or `root`.
    pub kind: String,
    pub folders: usize,
    /// Items an agent may see directly in it.
    pub items: usize,
}

/// A folder or an item, read.
#[derive(Debug, Clone, Serialize)]
#[serde(untagged)]
pub enum Reading {
    Folder {
        path: String,
        text: Option<String>,
        metadata: FolderMetadata,
    },
    Item {
        path: String,
        /// `lesson` or `note`.
        kind: &'static str,
        title: String,
        body: String,
        status: &'static str,
        /// A lesson's scope; `null` for a note.
        scope: Option<String>,
        origin: String,
        created: String,
        digest: String,
    },
}

/// One search hit.
#[derive(Debug, Clone, Serialize)]
pub struct Hit {
    pub path: String,
    pub kind: &'static str,
    pub snippet: String,
    /// The FTS5 rank, higher is better.
    pub score: f64,
}

/// The hits of a search, best first.
#[derive(Debug, Clone, Serialize)]
pub struct Hits {
    pub hits: Vec<Hit>,
}

/// A lesson as an agent may be given it.
struct Lesson {
    id: i64,
    folder_id: Option<i64>,
    title: String,
    body: String,
    scope: String,
    source: String,
    created_at: String,
}

/// What a path names.
enum Target {
    Top,
    Folder(i64),
    Item(ResolvedItem),
}

fn invalid_path(detail: &str) -> FolderError {
    FolderError::new(FolderErrorCode::InvalidPath, detail)
}

fn hidden() -> FolderError {
    FolderError::forbidden("the owner has not opened this folder to agents")
}

/// The first `max` characters of `text`.
fn cut(text: &str, max: usize) -> String {
    text.chars().take(max).collect()
}

fn digest(scrubbed: &str) -> String {
    cut(scrubbed, DIGEST_CHARS)
}

/// `<folder path>/<slug>~<k|n><id>`, the slug taken from the scrubbed title.
fn item_path(folder: &str, title: &str, kind: ItemKind, id: i64) -> String {
    format!("{folder}/{}~{}{id}", item_slug(title), kind.path_letter())
}

async fn resolve(conn: &mut SqliteConnection, path: &str) -> Result<Target, FolderError> {
    if path.is_empty() {
        return Ok(Target::Top);
    }
    if path.split('/').any(str::is_empty) {
        return Err(invalid_path(
            "a path has no leading, trailing or doubled /; the top is \"\"",
        ));
    }
    match resolve_folder_path(conn, path).await {
        Ok(id) => Ok(Target::Folder(id)),
        Err(missing) if missing.code() == FolderErrorCode::NotFound => {
            match resolve_item_path(conn, path).await {
                Ok(item) => Ok(Target::Item(item)),
                Err(error) if error.code() == FolderErrorCode::InvalidPath => Err(missing),
                Err(error) => Err(error),
            }
        }
        Err(error) => Err(error),
    }
}

fn folder_node(tree: &FolderTree, id: i64) -> Result<&FolderNode, FolderError> {
    tree.folders
        .iter()
        .find(|folder| folder.id == id)
        .ok_or_else(|| FolderError::not_found(format!("folder {id}")))
}

/// The live lessons, as `(folder, id)`; a lesson with no folder is in the Inbox.
async fn live_lessons(
    conn: &mut SqliteConnection,
    inbox: i64,
) -> Result<HashSet<(i64, i64)>, sqlx::Error> {
    let rows: Vec<(Option<i64>, i64)> =
        sqlx::query_as("SELECT folder_id, id FROM knowledge WHERE status = ?")
            .bind(LIVE)
            .fetch_all(conn)
            .await?;
    Ok(rows
        .into_iter()
        .map(|(folder, id)| (folder.unwrap_or(inbox), id))
        .collect())
}

/// The items an agent may see directly in `folder`: notes then lessons, each by id.
fn visible_items<'a>(
    tree: &'a FolderTree,
    lessons: &HashSet<(i64, i64)>,
    folder: &FolderNode,
) -> Vec<&'a TreeItem> {
    tree.items
        .iter()
        .filter(|item| item.folder_id == folder.id)
        .filter(|item| match item.kind {
            ItemKind::Note => folder.agent_visible && item.status == LIVE,
            ItemKind::Lesson => lessons.contains(&(folder.id, item.id)),
        })
        .collect()
}

/// `forbidden` for a hidden folder that holds only what an agent may not see.
fn refuse_closed(
    tree: &FolderTree,
    lessons: &HashSet<(i64, i64)>,
    folder: &FolderNode,
) -> Result<(), FolderError> {
    let holds_notes = tree.items.iter().any(|item| {
        item.kind == ItemKind::Note && item.folder_id == folder.id && item.status == LIVE
    });
    if !folder.agent_visible
        && holds_notes
        && folder.folders == 0
        && visible_items(tree, lessons, folder).is_empty()
    {
        return Err(hidden());
    }
    Ok(())
}

/// The error for an item path given where a folder is wanted. A hidden note is `forbidden` and a
/// lesson that is not live is `not_found`, so neither is confirmed by the answer.
async fn not_a_folder(
    conn: &mut SqliteConnection,
    tree: &FolderTree,
    item: &ResolvedItem,
) -> FolderError {
    let refusal = match item.kind {
        ItemKind::Note => match folder_node(tree, item.folder_id) {
            Ok(folder) if folder.agent_visible => None,
            _ => Some(hidden()),
        },
        ItemKind::Lesson => live_lesson(conn, item.id).await.err(),
    };
    refusal.unwrap_or_else(|| invalid_path("a folder path is wanted here, not an item's"))
}

async fn live_lesson(conn: &mut SqliteConnection, id: i64) -> Result<Lesson, FolderError> {
    type Row = (
        Option<i64>,
        String,
        String,
        String,
        Option<String>,
        String,
        String,
    );
    let row: Option<Row> = sqlx::query_as(
        "SELECT folder_id, title, body, scope_kind, scope_id, source, created_at
           FROM knowledge WHERE id = ? AND status = ?",
    )
    .bind(id)
    .bind(LIVE)
    .fetch_optional(conn)
    .await?;
    let (folder_id, title, body, scope_kind, scope_id, source, created_at) =
        row.ok_or_else(|| FolderError::not_found(format!("lesson {id}")))?;
    let scope = match scope_id {
        Some(scope_id) => format!("{scope_kind}:{scope_id}"),
        None => scope_kind,
    };
    Ok(Lesson {
        id,
        folder_id,
        title,
        body,
        scope,
        source,
        created_at,
    })
}

async fn live_note(conn: &mut SqliteConnection, id: i64) -> Result<AgentNote, FolderError> {
    agent_note(conn, id)
        .await?
        .ok_or_else(|| FolderError::not_found(format!("note {id}")))
}

/// A note's scrubbed title (first line) and body.
fn note_text(note: &AgentNote) -> (String, String) {
    let body = scrub(&note.text);
    let title = body.lines().next().unwrap_or("").trim().to_string();
    (title, body)
}

async fn folder_entry(
    conn: &mut SqliteConnection,
    tree: &FolderTree,
    lessons: &HashSet<(i64, i64)>,
    folder: &FolderNode,
) -> Result<Entry, FolderError> {
    let created: String = sqlx::query_scalar("SELECT created_at FROM brain_folders WHERE id = ?")
        .bind(folder.id)
        .fetch_one(&mut *conn)
        .await?;
    let text = if folder.agent_visible {
        folder_text(conn, folder.id).await?
    } else {
        None
    };
    Ok(Entry {
        name: folder.name.clone(),
        path: folder.path.clone(),
        kind: KIND_FOLDER,
        origin: None,
        created,
        digest: text.map(|text| digest(&scrub(&text))),
        children: Some(folder.folders as usize + visible_items(tree, lessons, folder).len()),
    })
}

async fn item_entry(
    conn: &mut SqliteConnection,
    folder: &str,
    item: &TreeItem,
) -> Result<Entry, FolderError> {
    let (title, body, origin, created) = match item.kind {
        ItemKind::Note => {
            let note = live_note(conn, item.id).await?;
            let (title, body) = note_text(&note);
            (title, body, note.origin, note.created_at)
        }
        ItemKind::Lesson => {
            let lesson = live_lesson(conn, item.id).await?;
            (
                scrub(&lesson.title),
                scrub(&lesson.body),
                lesson.source,
                lesson.created_at,
            )
        }
    };
    Ok(Entry {
        path: item_path(folder, &title, item.kind, item.id),
        name: title,
        kind: item.kind.as_str(),
        origin: Some(origin),
        created,
        digest: Some(digest(&body)),
        children: None,
    })
}

/// A page of the folder at `path` (`""` for the top), [`PAGE_SIZE`] entries from `cursor`.
pub async fn ls(
    pool: &SqlitePool,
    path: &str,
    cursor: Option<&str>,
) -> Result<Listing, FolderError> {
    let start = match cursor.filter(|cursor| !cursor.is_empty()) {
        None => 0,
        Some(cursor) => cursor
            .parse::<usize>()
            .map_err(|_| invalid_path("an unreadable cursor"))?,
    };
    let tree = list_tree(pool).await?;
    let mut conn = pool.acquire().await?;
    let conn = &mut *conn;
    let lessons = live_lessons(conn, tree.inbox_id).await?;
    let folder = match resolve(conn, path).await? {
        Target::Top => None,
        Target::Folder(id) => Some(folder_node(&tree, id)?),
        Target::Item(item) => return Err(not_a_folder(conn, &tree, &item).await),
    };
    let parent = folder.map(|folder| folder.id);
    let subfolders: Vec<&FolderNode> = tree
        .folders
        .iter()
        .filter(|child| child.parent_id == parent)
        .collect();
    let items = match folder {
        Some(folder) => {
            refuse_closed(&tree, &lessons, folder)?;
            visible_items(&tree, &lessons, folder)
        }
        None => Vec::new(),
    };
    let here = folder.map(|folder| folder.path.clone()).unwrap_or_default();

    let total = subfolders.len() + items.len();
    let end = start.saturating_add(PAGE_SIZE).min(total);
    let mut entries = Vec::new();
    for index in start..end {
        entries.push(match subfolders.get(index) {
            Some(child) => folder_entry(conn, &tree, &lessons, child).await?,
            None => item_entry(conn, &here, items[index - subfolders.len()]).await?,
        });
    }
    Ok(Listing {
        path: here,
        entries,
        cursor: (end < total).then(|| end.to_string()),
    })
}

/// The folder or the item at `path`.
pub async fn read(pool: &SqlitePool, path: &str) -> Result<Reading, FolderError> {
    let tree = list_tree(pool).await?;
    let mut conn = pool.acquire().await?;
    let conn = &mut *conn;
    match resolve(conn, path).await? {
        Target::Top => Ok(Reading::Folder {
            path: String::new(),
            text: None,
            metadata: FolderMetadata {
                name: String::new(),
                kind: crate::brain_folders::KIND_ROOT.to_string(),
                folders: tree
                    .folders
                    .iter()
                    .filter(|folder| folder.parent_id.is_none())
                    .count(),
                items: 0,
            },
        }),
        Target::Folder(id) => {
            let folder = folder_node(&tree, id)?;
            if !folder.agent_visible {
                return Err(hidden());
            }
            let lessons = live_lessons(conn, tree.inbox_id).await?;
            let text = folder_text(conn, id)
                .await?
                .map(|text| cut(&scrub(&text), MAX_TEXT_CHARS));
            Ok(Reading::Folder {
                path: folder.path.clone(),
                text,
                metadata: FolderMetadata {
                    name: folder.name.clone(),
                    kind: folder.kind.clone(),
                    folders: folder.folders as usize,
                    items: visible_items(&tree, &lessons, folder).len(),
                },
            })
        }
        Target::Item(item) => {
            let folder = folder_node(&tree, item.folder_id)?;
            let (title, body, scope, origin, created) = match item.kind {
                ItemKind::Note => {
                    if !folder.agent_visible {
                        return Err(hidden());
                    }
                    let note = live_note(conn, item.id).await?;
                    let (title, body) = note_text(&note);
                    (title, body, None, note.origin, note.created_at)
                }
                ItemKind::Lesson => {
                    let lesson = live_lesson(conn, item.id).await?;
                    (
                        scrub(&lesson.title),
                        scrub(&lesson.body),
                        Some(lesson.scope),
                        lesson.source,
                        lesson.created_at,
                    )
                }
            };
            Ok(Reading::Item {
                path: item_path(&folder.path, &title, item.kind, item.id),
                kind: item.kind.as_str(),
                digest: digest(&body),
                title,
                body,
                status: LIVE,
                scope,
                origin,
                created,
            })
        }
    }
}

/// `root` and every folder under it.
fn subtree(tree: &FolderTree, root: i64) -> HashSet<i64> {
    let mut ids = HashSet::from([root]);
    loop {
        let before = ids.len();
        for folder in &tree.folders {
            if folder.parent_id.is_some_and(|parent| ids.contains(&parent)) {
                ids.insert(folder.id);
            }
        }
        if ids.len() == before {
            return ids;
        }
    }
}

fn json_ids(ids: impl Iterator<Item = i64>) -> String {
    let ids: Vec<i64> = ids.collect();
    serde_json::json!(ids).to_string()
}

/// [`DIGEST_CHARS`] characters of `scrubbed` around the first of `terms` it holds. Cut after the
/// scrub, never before: the scrub cannot recognise a secret that the cut has split.
fn snippet(scrubbed: &str, terms: &str) -> String {
    let lower = |c: char| c.to_lowercase().next().unwrap_or(c);
    let text: Vec<char> = scrubbed.chars().collect();
    let folded: Vec<char> = text.iter().copied().map(lower).collect();
    let at = terms
        .split_whitespace()
        .filter_map(|term| {
            let term: Vec<char> = term.chars().map(lower).collect();
            folded.windows(term.len()).position(|window| window == term)
        })
        .min()
        .unwrap_or(0);
    text.iter()
        .skip(at.saturating_sub(SNIPPET_LEAD))
        .take(DIGEST_CHARS)
        .collect()
}

/// A hit before it is ranked: `bm25`, lower is better.
struct Ranked {
    rank: f64,
    folder_id: i64,
    kind: ItemKind,
    id: i64,
    title: String,
    body: String,
}

/// Full-text search of the subtree at `path` (the whole tree when absent or `""`): at most
/// [`MAX_HITS`] hits, live lessons and the live notes of `agent_visible` folders. FTS5 only, so
/// nothing of the query or of a note leaves the machine.
pub async fn search(pool: &SqlitePool, q: &str, path: Option<&str>) -> Result<Hits, FolderError> {
    let tree = list_tree(pool).await?;
    let mut conn = pool.acquire().await?;
    let conn = &mut *conn;
    let scope: HashSet<i64> = match resolve(conn, path.unwrap_or("")).await? {
        Target::Top => tree.folders.iter().map(|folder| folder.id).collect(),
        Target::Folder(id) => {
            let lessons = live_lessons(conn, tree.inbox_id).await?;
            refuse_closed(&tree, &lessons, folder_node(&tree, id)?)?;
            subtree(&tree, id)
        }
        Target::Item(item) => return Err(not_a_folder(conn, &tree, &item).await),
    };
    let matching = crate::search::fts_query(q);
    if matching.is_empty() {
        return Ok(Hits { hits: Vec::new() });
    }
    let open: HashSet<i64> = tree
        .folders
        .iter()
        .filter(|folder| folder.agent_visible && scope.contains(&folder.id))
        .map(|folder| folder.id)
        .collect();
    let limit = MAX_HITS as i64;

    let mut ranked = Vec::new();
    let notes = search_notes(
        conn,
        &matching,
        &json_ids(open.iter().copied()),
        open.contains(&tree.inbox_id),
        limit,
    )
    .await?;
    for (note, rank) in notes {
        let (title, body) = note_text(&note);
        ranked.push(Ranked {
            rank,
            folder_id: note.folder_id.unwrap_or(tree.inbox_id),
            kind: ItemKind::Note,
            id: note.id,
            title,
            body,
        });
    }
    let lessons: Vec<(i64, f64)> = sqlx::query_as(
        "SELECT k.id, bm25(knowledge_fts)
           FROM knowledge_fts JOIN knowledge k ON k.id = knowledge_fts.rowid
          WHERE knowledge_fts MATCH ? AND k.status = ?
            AND (k.folder_id IN (SELECT value FROM json_each(?)) OR (? AND k.folder_id IS NULL))
          ORDER BY bm25(knowledge_fts), k.id LIMIT ?",
    )
    .bind(&matching)
    .bind(LIVE)
    .bind(json_ids(scope.iter().copied()))
    .bind(scope.contains(&tree.inbox_id))
    .bind(limit)
    .fetch_all(&mut *conn)
    .await?;
    for (id, rank) in lessons {
        let lesson = live_lesson(conn, id).await?;
        let title = scrub(&lesson.title);
        let body = format!("{title}\n{}", scrub(&lesson.body));
        ranked.push(Ranked {
            rank,
            folder_id: lesson.folder_id.unwrap_or(tree.inbox_id),
            kind: ItemKind::Lesson,
            id: lesson.id,
            title,
            body,
        });
    }

    ranked.sort_by(|a, b| a.rank.total_cmp(&b.rank));
    ranked.truncate(MAX_HITS);
    let mut hits = Vec::with_capacity(ranked.len());
    for found in ranked {
        let folder = folder_node(&tree, found.folder_id)?;
        hits.push(Hit {
            path: item_path(&folder.path, &found.title, found.kind, found.id),
            kind: found.kind.as_str(),
            snippet: snippet(&found.body, q),
            score: -found.rank,
        });
    }
    Ok(Hits { hits })
}

#[cfg(test)]
mod tests;
#[cfg(test)]
mod write_tests;
