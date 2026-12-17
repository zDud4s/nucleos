//! Brain folders (spec "brain em árvore", phase F1): one folder tree the owner, the agents
//! and the themes organise notes and lessons in. Tables from migration 0398: `brain_folders`,
//! `brain_folder_events`, and a `folder_id` column on the notes table and on `knowledge`.
//!
//! What a folder is, and is not:
//! - **A place, never a scope (B2).** Moving an item changes its `folder_id` and nothing else: never
//!   `scope_*`, `status`, `updated_at` or the embedding. What reaches a prompt is still decided by
//!   scope and status.
//! - **One folder per item (invariant 2).** A `NULL` `folder_id` reads as the Inbox everywhere in
//!   this module ([`inbox_id`], [`list_tree`], [`item_path`]). A folder is deleted only when empty,
//!   so no item is ever left pointing at a missing folder ([`orphan_count`] = 0).
//! - **A tree (invariant 1).** No cycles (checked by a recursive CTE in the same write transaction
//!   as the move) and at most [`MAX_DEPTH`] levels, a top-level folder being level 1.
//! - **Fixed folders.** The Inbox (`kind = 'inbox'`) and the roots `Projects` and `General`
//!   (`kind = 'root'`) are seeded by the migration and cannot be renamed, moved or deleted
//!   ([`FolderErrorCode::Forbidden`]). The owner may create more top-level `user` folders.
//! - **Events (B7).** Every folder create / rename / move / delete, every item move, and every text
//!   or visibility change writes one `brain_folder_events` row, with `who` from [`Who`]. An event's
//!   `detail` holds folder names and paths only, never the text of a note (invariant 5).
//!
//! Errors are [`FolderError`], which serialises as `{"error": "<code>", "detail": "..."}`.
//!
//! The fill of `folder_id` on rows that existed before 0398 is a background backfill
//! ([`register_backfill`]), because migrations above 0358 carry DDL only.

use serde::{Deserialize, Serialize};
use sqlx::SqliteConnection;

mod backfill;
mod events;
mod items;
mod notes;
pub(crate) use notes::{AgentNote, agent_note, search_notes};
mod ops;
pub mod suggestions;
mod tree;

pub use backfill::{
    BACKFILL_NAME, backfill_batch, default_for, default_for_note, register_backfill,
};
pub use events::{FolderEvent, MAX_EVENTS, list_events};
pub use items::{
    ResolvedItem, file_proposed_in, item_path, item_slug, move_item, move_item_in,
    resolve_item_path,
};
pub use ops::{
    MovedCounts, create_folder, delete_folder, folder_text, move_contents, move_folder,
    rename_folder, set_agent_visible, set_folder_text,
};
pub use tree::{
    FolderNode, FolderTree, TreeItem, effective_agent_visible, folder_path, inbox_id, list_tree,
    orphan_count, resolve_folder_path,
};

/// `brain_folders.kind` of an ordinary folder.
pub const KIND_USER: &str = "user";
/// `brain_folders.kind` of the Inbox (one, top level).
pub const KIND_INBOX: &str = "inbox";
/// `brain_folders.kind` of the fixed roots `Projects` and `General`.
pub const KIND_ROOT: &str = "root";
/// Every folder kind.
pub const FOLDER_KINDS: [&str; 3] = [KIND_USER, KIND_INBOX, KIND_ROOT];

/// Name of the Inbox, where an unfiled item lives.
pub const INBOX_NAME: &str = "Inbox";
/// Name of the fixed root holding one folder per project (`Projects/<scope_id>`).
pub const PROJECTS_NAME: &str = "Projects";
/// Name of the fixed root holding machine-wide lessons.
pub const GENERAL_NAME: &str = "General";

/// Deepest level a folder may sit at; a top-level folder is level 1.
pub const MAX_DEPTH: i64 = 8;
/// Longest folder name, in characters.
pub const MAX_NAME_CHARS: usize = 60;
/// Longest folder text, in characters (B5).
pub const MAX_TEXT_CHARS: usize = 4000;
/// Longest item slug in a path, in characters (B4).
pub const MAX_SLUG_CHARS: usize = 40;

/// `who` of the owner.
pub const WHO_OWNER: &str = "owner";
/// `who` of the themes (suggestions accepted through a theme).
pub const WHO_THEME: &str = "theme";
/// Prefix of an agent's `who`: `agent:<id>`.
pub const WHO_AGENT_PREFIX: &str = "agent:";

/// `brain_folder_events.item_kind` of a note.
pub const ITEM_NOTE: &str = "note";
/// `brain_folder_events.item_kind` of a lesson (a `knowledge` row).
pub const ITEM_LESSON: &str = "lesson";

/// Event: a folder was created. Detail `{"name", "parent"}` (parent path, `""` for top level).
pub const EVENT_CREATE: &str = "folder_create";
/// Event: a folder was renamed. Detail `{"from", "to"}` (names).
pub const EVENT_RENAME: &str = "folder_rename";
/// Event: a folder was moved. Detail `{"name", "from", "to"}` (parent paths).
pub const EVENT_MOVE: &str = "folder_move";
/// Event: a folder was deleted. Detail `{"name", "parent"}`.
pub const EVENT_DELETE: &str = "folder_delete";
/// Event: an item was moved; `folder_id` is the destination. Detail `{"from", "to"}` (folder paths).
pub const EVENT_ITEM_MOVE: &str = "item_move";
/// Event: a folder's text was set or cleared. Detail `{"name", "chars"}`, never the text.
pub const EVENT_TEXT: &str = "folder_text";
/// Event: a folder's `agent_visible` was set. Detail `{"name", "from", "to"}` (stored values).
pub const EVENT_VISIBILITY: &str = "folder_visibility";
/// Event: the owner dismissed a folder suggestion; `folder_id` is the refused folder, which is never
/// suggested for that item again. Detail `{}`.
pub const EVENT_SUGGESTION_DISMISSED: &str = "suggestion_dismiss";
/// Every event kind.
pub const EVENT_KINDS: [&str; 8] = [
    EVENT_CREATE,
    EVENT_RENAME,
    EVENT_MOVE,
    EVENT_DELETE,
    EVENT_ITEM_MOVE,
    EVENT_TEXT,
    EVENT_VISIBILITY,
    EVENT_SUGGESTION_DISMISSED,
];

/// Stored `agent_visible`: no setting of its own, the folder follows its parent (the default).
pub const VISIBLE_INHERIT: i64 = 0;
/// Stored `agent_visible`: the owner opened this folder (and what inherits from it) to agents.
pub const VISIBLE_ON: i64 = 1;
/// Stored `agent_visible`: the owner closed this folder (and what inherits from it) to agents.
pub const VISIBLE_OFF: i64 = -1;

/// Who acts on the tree; written as `brain_folder_events.who`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Who {
    /// The owner, through the shell.
    Owner,
    /// An agent, by its id: `agent:<id>`.
    Agent(String),
    /// A theme suggestion the owner accepted.
    Theme,
}

impl Who {
    /// The stored form: `owner`, `agent:<id>` or `theme`.
    pub fn as_db(&self) -> String {
        match self {
            Who::Owner => WHO_OWNER.to_string(),
            Who::Agent(id) => format!("{WHO_AGENT_PREFIX}{id}"),
            Who::Theme => WHO_THEME.to_string(),
        }
    }

    /// Parses the stored form back; `None` for anything else.
    pub fn parse(stored: &str) -> Option<Who> {
        match stored {
            WHO_OWNER => Some(Who::Owner),
            WHO_THEME => Some(Who::Theme),
            other => other
                .strip_prefix(WHO_AGENT_PREFIX)
                .filter(|id| !id.is_empty())
                .map(|id| Who::Agent(id.to_string())),
        }
    }

    /// Whether this is the owner (the only one who may set visibility and folder text).
    pub fn is_owner(&self) -> bool {
        matches!(self, Who::Owner)
    }
}

/// A folder's own visibility setting, stored in `brain_folders.agent_visible`.
///
/// The rule [`effective_agent_visible`] applies: walk from the folder up to its top-level
/// ancestor and stop at the first folder whose setting is not [`Visibility::Inherit`]; `On`
/// means visible, `Off` hidden. A chain that is `Inherit` all the way up is hidden. So a folder the
/// owner opens is open with every subfolder below it, until a subfolder the owner closes, which
/// closes it and its own subfolders (unless one of those is opened again).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Visibility {
    /// Follow the parent ([`VISIBLE_INHERIT`], the default of every folder).
    Inherit,
    /// Open to agents ([`VISIBLE_ON`]).
    On,
    /// Closed to agents ([`VISIBLE_OFF`]).
    Off,
}

impl Visibility {
    /// The stored value.
    pub fn as_db(self) -> i64 {
        match self {
            Visibility::Inherit => VISIBLE_INHERIT,
            Visibility::On => VISIBLE_ON,
            Visibility::Off => VISIBLE_OFF,
        }
    }

    /// Reads a stored value; anything but `1` and `-1` is `Inherit`.
    pub fn from_db(value: i64) -> Visibility {
        match value {
            VISIBLE_ON => Visibility::On,
            VISIBLE_OFF => Visibility::Off,
            _ => Visibility::Inherit,
        }
    }
}

/// What kind of item a folder holds.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ItemKind {
    /// An owner note.
    Note,
    /// A lesson (a `knowledge` row).
    Lesson,
}

impl ItemKind {
    /// [`ITEM_NOTE`] or [`ITEM_LESSON`].
    pub fn as_str(self) -> &'static str {
        match self {
            ItemKind::Note => ITEM_NOTE,
            ItemKind::Lesson => ITEM_LESSON,
        }
    }

    /// The letter of an item path's suffix: `n` for a note, `k` for a lesson (`~k42`).
    pub fn path_letter(self) -> char {
        match self {
            ItemKind::Note => 'n',
            ItemKind::Lesson => 'k',
        }
    }

    /// Parses [`ItemKind::as_str`] back.
    pub fn parse(value: &str) -> Option<ItemKind> {
        match value {
            ITEM_NOTE => Some(ItemKind::Note),
            ITEM_LESSON => Some(ItemKind::Lesson),
            _ => None,
        }
    }
}

/// One item: a note or a lesson, by id.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize)]
pub struct ItemRef {
    pub kind: ItemKind,
    pub id: i64,
}

/// The error codes of the folder operations, serialised in snake case.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum FolderErrorCode {
    /// The move would put a folder inside itself or one of its descendants.
    Cycle,
    /// The folder would sit deeper than [`MAX_DEPTH`].
    TooDeep,
    /// A sibling already has that name (ignoring case).
    Exists,
    /// The folder still holds subfolders or items.
    NotEmpty,
    /// A fixed folder cannot be changed that way, or the caller may not do it.
    Forbidden,
    /// No such folder or item.
    NotFound,
    /// The folder name breaks B4.
    InvalidName,
    /// A path that cannot be read (no `~k<id>` / `~n<id>` suffix, or an empty folder path).
    InvalidPath,
    /// A name over [`MAX_NAME_CHARS`] or a text over [`MAX_TEXT_CHARS`].
    TooLong,
    /// An agent's lesson body over [`MAX_TEXT_CHARS`]: `brain_write` refuses it whole.
    TooLarge,
    /// The pending-proposals queue is full.
    QueueFull,
    /// The database failed.
    Internal,
}

impl FolderErrorCode {
    /// The code as serialised: `cycle`, `too_deep`, ...
    pub fn as_str(self) -> &'static str {
        match self {
            FolderErrorCode::Cycle => "cycle",
            FolderErrorCode::TooDeep => "too_deep",
            FolderErrorCode::Exists => "exists",
            FolderErrorCode::NotEmpty => "not_empty",
            FolderErrorCode::Forbidden => "forbidden",
            FolderErrorCode::NotFound => "not_found",
            FolderErrorCode::InvalidName => "invalid_name",
            FolderErrorCode::InvalidPath => "invalid_path",
            FolderErrorCode::TooLong => "too_long",
            FolderErrorCode::TooLarge => "too_large",
            FolderErrorCode::QueueFull => "queue_full",
            FolderErrorCode::Internal => "internal",
        }
    }
}

/// A failed folder operation. Serialises as `{"error": "<code>", "detail": "..."}`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct FolderError {
    #[serde(rename = "error")]
    pub code: FolderErrorCode,
    pub detail: String,
}

impl FolderError {
    /// An error with `code` and `detail`.
    pub fn new(code: FolderErrorCode, detail: impl Into<String>) -> FolderError {
        FolderError {
            code,
            detail: detail.into(),
        }
    }

    /// The error's code.
    pub fn code(&self) -> FolderErrorCode {
        self.code
    }

    pub(crate) fn not_found(what: impl std::fmt::Display) -> FolderError {
        FolderError::new(FolderErrorCode::NotFound, format!("{what} not found"))
    }

    pub(crate) fn forbidden(detail: impl Into<String>) -> FolderError {
        FolderError::new(FolderErrorCode::Forbidden, detail)
    }
}

impl std::fmt::Display for FolderError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.code.as_str(), self.detail)
    }
}

impl std::error::Error for FolderError {}

impl From<sqlx::Error> for FolderError {
    fn from(error: sqlx::Error) -> FolderError {
        FolderError::new(FolderErrorCode::Internal, error.to_string())
    }
}

/// Checks a folder name against B4: 1 to [`MAX_NAME_CHARS`] characters, no `/`, `\` or control
/// character, not `.` or `..`, no whitespace at either end. `too_long` past the length,
/// `invalid_name` for the rest. Sibling uniqueness is checked by the operations.
pub fn validate_name(name: &str) -> Result<(), FolderError> {
    let invalid = |why: &str| FolderError::new(FolderErrorCode::InvalidName, why.to_string());
    if name.is_empty() {
        return Err(invalid("a folder name cannot be empty"));
    }
    if name.chars().count() > MAX_NAME_CHARS {
        return Err(FolderError::new(
            FolderErrorCode::TooLong,
            format!("a folder name has at most {MAX_NAME_CHARS} characters"),
        ));
    }
    if name.contains('/') || name.contains('\\') {
        return Err(invalid("a folder name cannot contain / or \\"));
    }
    if name.chars().any(char::is_control) {
        return Err(invalid("a folder name cannot contain control characters"));
    }
    if name == "." || name == ".." {
        return Err(invalid("a folder name cannot be . or .."));
    }
    if name.trim() != name {
        return Err(invalid("a folder name cannot start or end with whitespace"));
    }
    Ok(())
}

/// The key sibling uniqueness compares: the name in lower case.
pub fn name_key(name: &str) -> String {
    name.to_lowercase()
}

pub(crate) fn now() -> String {
    chrono::Utc::now().to_rfc3339()
}

/// Writes one `brain_folder_events` row. `detail` must hold folder names or paths only.
pub(crate) async fn record_event(
    conn: &mut SqliteConnection,
    who: &Who,
    kind: &str,
    folder_id: Option<i64>,
    item: Option<ItemRef>,
    detail: serde_json::Value,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "INSERT INTO brain_folder_events (folder_id, item_kind, item_id, kind, detail, who, at)
         VALUES (?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(folder_id)
    .bind(item.map(|item| item.kind.as_str()))
    .bind(item.map(|item| item.id))
    .bind(kind)
    .bind(detail.to_string())
    .bind(who.as_db())
    .bind(now())
    .execute(conn)
    .await?;
    Ok(())
}

#[cfg(test)]
mod rule_tests;
#[cfg(test)]
mod suggestion_tests;
#[cfg(test)]
mod tests;
#[cfg(test)]
mod writer_tests;
