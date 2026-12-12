//! The brain's folder tree (`/brain/folders*`, `PATCH /owner-notes/{id}/folder`,
//! `PATCH /knowledge/{id}/folder`). Owner-only by omission from every scoped route table in
//! `auth.rs`; every write is the owner's (`Who::Owner`).
//!
//! Failures answer `{"error": "<code>", "detail": "..."}` with the status of [`status_of`].

use axum::response::Response;
use axum::routing::patch;
use serde::Deserializer;

use super::*;
use crate::brain_folders::{
    self, FolderError, FolderErrorCode, ItemKind, ItemRef, Visibility, Who,
};

#[cfg(test)]
mod tests;

pub(super) fn routes() -> Router<AppState> {
    Router::new()
        .route("/brain/folders", get(get_tree).post(post_folder))
        .route(
            "/brain/folders/{id}",
            patch(patch_folder).delete(delete_folder),
        )
        .route(
            "/brain/folders/{id}/move-contents",
            post(post_move_contents),
        )
        .route("/brain/folders/{id}/events", get(get_events))
        .route("/owner-notes/{id}/folder", patch(patch_note_folder))
        .route("/knowledge/{id}/folder", patch(patch_lesson_folder))
}

/// The HTTP status of a folder error: 404 `not_found`, 403 `forbidden`, 409 for a clash with the
/// tree as it is (`exists`, `cycle`, `not_empty`), 400 for a request that cannot be right
/// (`too_deep`, `invalid_name`, `invalid_path`, `too_long`), 500 `internal`.
pub(super) fn status_of(code: FolderErrorCode) -> StatusCode {
    match code {
        FolderErrorCode::NotFound => StatusCode::NOT_FOUND,
        FolderErrorCode::Forbidden => StatusCode::FORBIDDEN,
        FolderErrorCode::Exists | FolderErrorCode::Cycle | FolderErrorCode::NotEmpty => {
            StatusCode::CONFLICT
        }
        FolderErrorCode::TooDeep
        | FolderErrorCode::InvalidName
        | FolderErrorCode::InvalidPath
        | FolderErrorCode::TooLong => StatusCode::BAD_REQUEST,
        FolderErrorCode::Internal => StatusCode::INTERNAL_SERVER_ERROR,
    }
}

/// A failure as a response: `{"error", "detail"}` with a status. The database detail of an
/// internal error is logged, not sent.
struct Failure(StatusCode, serde_json::Value);

impl From<FolderError> for Failure {
    fn from(mut error: FolderError) -> Failure {
        if error.code == FolderErrorCode::Internal {
            tracing::warn!(detail = %error.detail, "a brain folder operation failed");
            error.detail = "the database failed".to_string();
        }
        let status = status_of(error.code);
        Failure(status, serde_json::to_value(&error).unwrap_or_default())
    }
}

impl From<sqlx::Error> for Failure {
    fn from(error: sqlx::Error) -> Failure {
        FolderError::from(error).into()
    }
}

impl IntoResponse for Failure {
    fn into_response(self) -> Response {
        (self.0, Json(self.1)).into_response()
    }
}

/// A request that is not shaped right: 400 `invalid_request`.
fn bad_request(detail: &str) -> Failure {
    Failure(
        StatusCode::BAD_REQUEST,
        serde_json::json!({ "error": "invalid_request", "detail": detail }),
    )
}

/// A field that may be absent (`None`), null (`Some(None)`) or a value (`Some(Some(v))`).
fn present<'de, T, D>(deserializer: D) -> Result<Option<Option<T>>, D::Error>
where
    T: Deserialize<'de>,
    D: Deserializer<'de>,
{
    Option::<T>::deserialize(deserializer).map(Some)
}

/// `GET /brain/folders`: every folder with its counts, every item, the unfiled count.
async fn get_tree(State(state): State<AppState>) -> Result<Json<serde_json::Value>, Failure> {
    let tree = brain_folders::list_tree(&state.pool).await?;
    Ok(Json(serde_json::to_value(tree).unwrap_or_default()))
}

#[derive(Deserialize)]
struct CreateBody {
    #[serde(default)]
    parent_id: Option<i64>,
    name: String,
}

/// `POST /brain/folders {parent_id?, name}` → 201 `{id}`.
async fn post_folder(
    State(state): State<AppState>,
    Json(body): Json<CreateBody>,
) -> Result<(StatusCode, Json<serde_json::Value>), Failure> {
    let id =
        brain_folders::create_folder(&state.pool, &Who::Owner, body.parent_id, &body.name).await?;
    Ok((StatusCode::CREATED, Json(serde_json::json!({ "id": id }))))
}

#[derive(Deserialize)]
struct PatchBody {
    #[serde(default)]
    name: Option<String>,
    /// Absent: leave; null: move to the top level; a number: move under that folder.
    #[serde(default, deserialize_with = "present")]
    parent_id: Option<Option<i64>>,
    /// Absent: leave; null or empty: clear.
    #[serde(default, deserialize_with = "present")]
    text: Option<Option<String>>,
    /// `"inherit"`, `"on"`, `"off"`; a bool is `on` / `off`.
    #[serde(default)]
    agent_visible: Option<serde_json::Value>,
}

fn visibility_of(value: &serde_json::Value) -> Option<Visibility> {
    match value {
        serde_json::Value::Bool(true) => Some(Visibility::On),
        serde_json::Value::Bool(false) => Some(Visibility::Off),
        serde_json::Value::String(word) => match word.as_str() {
            "inherit" => Some(Visibility::Inherit),
            "on" => Some(Visibility::On),
            "off" => Some(Visibility::Off),
            _ => None,
        },
        _ => None,
    }
}

/// `PATCH /brain/folders/{id}`: any of `name` (rename), `parent_id` (move), `text`,
/// `agent_visible`, applied in that order; the first failure stops it (what came before stays).
async fn patch_folder(
    State(state): State<AppState>,
    Path(id): Path<i64>,
    Json(body): Json<PatchBody>,
) -> Result<Json<serde_json::Value>, Failure> {
    let visibility = match &body.agent_visible {
        Some(value) => Some(
            visibility_of(value)
                .ok_or_else(|| bad_request("agent_visible is \"inherit\", \"on\" or \"off\""))?,
        ),
        None => None,
    };
    if body.name.is_none()
        && body.parent_id.is_none()
        && body.text.is_none()
        && visibility.is_none()
    {
        return Err(bad_request("nothing to change"));
    }
    if let Some(name) = &body.name {
        brain_folders::rename_folder(&state.pool, &Who::Owner, id, name).await?;
    }
    if let Some(parent) = body.parent_id {
        brain_folders::move_folder(&state.pool, &Who::Owner, id, parent).await?;
    }
    if let Some(text) = &body.text {
        brain_folders::set_folder_text(&state.pool, &Who::Owner, id, text.as_deref()).await?;
    }
    if let Some(visibility) = visibility {
        brain_folders::set_agent_visible(&state.pool, &Who::Owner, id, visibility).await?;
    }
    Ok(Json(serde_json::json!({ "id": id })))
}

/// `DELETE /brain/folders/{id}`: an empty folder only (`not_empty` → 409).
async fn delete_folder(
    State(state): State<AppState>,
    Path(id): Path<i64>,
) -> Result<StatusCode, Failure> {
    brain_folders::delete_folder(&state.pool, &Who::Owner, id).await?;
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Deserialize)]
struct MoveContentsBody {
    dest_id: i64,
}

/// `POST /brain/folders/{id}/move-contents {dest_id}` → the counts moved.
async fn post_move_contents(
    State(state): State<AppState>,
    Path(id): Path<i64>,
    Json(body): Json<MoveContentsBody>,
) -> Result<Json<brain_folders::MovedCounts>, Failure> {
    let moved = brain_folders::move_contents(&state.pool, &Who::Owner, id, body.dest_id).await?;
    Ok(Json(moved))
}

#[derive(Deserialize)]
struct EventsQuery {
    limit: Option<i64>,
}

/// How many events `GET /brain/folders/{id}/events` returns when `limit` is absent, and the most
/// it ever returns.
const EVENTS_DEFAULT: i64 = 100;
const EVENTS_MAX: i64 = 500;

type EventRow = (
    i64,
    Option<String>,
    Option<i64>,
    String,
    Option<String>,
    String,
    String,
);

/// `GET /brain/folders/{id}/events[?limit=]`: the events of the folder, newest first.
async fn get_events(
    State(state): State<AppState>,
    Path(id): Path<i64>,
    Query(query): Query<EventsQuery>,
) -> Result<Json<serde_json::Value>, Failure> {
    let known: Option<i64> = sqlx::query_scalar("SELECT id FROM brain_folders WHERE id = ?")
        .bind(id)
        .fetch_optional(&state.pool)
        .await?;
    if known.is_none() {
        return Err(
            FolderError::new(FolderErrorCode::NotFound, format!("folder {id} not found")).into(),
        );
    }
    let limit = query.limit.unwrap_or(EVENTS_DEFAULT).clamp(1, EVENTS_MAX);
    let rows: Vec<EventRow> = sqlx::query_as(
        "SELECT id, item_kind, item_id, kind, detail, who, at
           FROM brain_folder_events WHERE folder_id = ? ORDER BY id DESC LIMIT ?",
    )
    .bind(id)
    .bind(limit)
    .fetch_all(&state.pool)
    .await?;
    let events: Vec<serde_json::Value> = rows
        .into_iter()
        .map(|(event_id, item_kind, item_id, kind, detail, who, at)| {
            let detail = detail
                .and_then(|text| serde_json::from_str::<serde_json::Value>(&text).ok())
                .unwrap_or(serde_json::Value::Null);
            serde_json::json!({
                "id": event_id,
                "folder_id": id,
                "item_kind": item_kind,
                "item_id": item_id,
                "kind": kind,
                "detail": detail,
                "who": who,
                "at": at,
            })
        })
        .collect();
    Ok(Json(serde_json::json!({ "events": events })))
}

#[derive(Deserialize)]
struct ItemFolderBody {
    folder_id: i64,
}

async fn move_one(
    state: &AppState,
    kind: ItemKind,
    id: i64,
    folder_id: i64,
) -> Result<Json<serde_json::Value>, Failure> {
    brain_folders::move_item(&state.pool, &Who::Owner, ItemRef { kind, id }, folder_id).await?;
    Ok(Json(
        serde_json::json!({ "id": id, "folder_id": folder_id }),
    ))
}

/// `PATCH /owner-notes/{id}/folder {folder_id}`: changes the note's folder and nothing else.
async fn patch_note_folder(
    State(state): State<AppState>,
    Path(id): Path<i64>,
    Json(body): Json<ItemFolderBody>,
) -> Result<Json<serde_json::Value>, Failure> {
    move_one(&state, ItemKind::Note, id, body.folder_id).await
}

/// `PATCH /knowledge/{id}/folder {folder_id}`: changes the lesson's folder and nothing else.
async fn patch_lesson_folder(
    State(state): State<AppState>,
    Path(id): Path<i64>,
    Json(body): Json<ItemFolderBody>,
) -> Result<Json<serde_json::Value>, Failure> {
    move_one(&state, ItemKind::Lesson, id, body.folder_id).await
}
