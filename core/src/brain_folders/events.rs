//! Reading the event log of one folder, for the shell's "what agents touched" view. Who, which
//! event, when, and the folder names or paths the event carries (never the text of a note).

use serde::Serialize;
use sqlx::SqlitePool;

use super::FolderError;

/// Most events one read returns.
pub const MAX_EVENTS: i64 = 500;

/// One `brain_folder_events` row.
#[derive(Debug, Clone, Serialize)]
pub struct FolderEvent {
    pub id: i64,
    /// One of [`super::EVENT_KINDS`].
    pub event: String,
    /// `owner`, `theme` or `agent:<id>`.
    pub who: String,
    pub at: String,
    /// `note` or `lesson` for an item move.
    pub item_kind: Option<String>,
    pub item_id: Option<i64>,
    /// Folder names and paths only; `null` when the row has none.
    pub detail: Option<serde_json::Value>,
}

type EventRow = (
    i64,
    String,
    String,
    String,
    Option<String>,
    Option<i64>,
    Option<String>,
);

/// The events of one folder (those written with its id), newest first, at most `limit` (clamped to
/// `1..=`[`MAX_EVENTS`]). A folder with no events, or one that does not exist, reads as empty.
pub async fn list_events(
    pool: &SqlitePool,
    folder_id: i64,
    limit: i64,
) -> Result<Vec<FolderEvent>, FolderError> {
    let rows: Vec<EventRow> = sqlx::query_as(
        "SELECT id, kind, who, at, item_kind, item_id, detail
           FROM brain_folder_events WHERE folder_id = ? ORDER BY id DESC LIMIT ?",
    )
    .bind(folder_id)
    .bind(limit.clamp(1, MAX_EVENTS))
    .fetch_all(pool)
    .await?;
    Ok(rows
        .into_iter()
        .map(
            |(id, event, who, at, item_kind, item_id, detail)| FolderEvent {
                id,
                event,
                who,
                at,
                item_kind,
                item_id,
                detail: detail.and_then(|text| serde_json::from_str(&text).ok()),
            },
        )
        .collect())
}
