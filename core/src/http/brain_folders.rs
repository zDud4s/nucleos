//! The owner's door to the brain folders (`/brain/folders*`, plus `/owner-notes/{id}/folder`,
//! `/knowledge/{id}/folder` and the Brain page's `/needs-you/counts`). Owner-only by omission from every scoped route table in `auth.rs`
//! (default-deny): no run, service, team, assistant or narrower API token reaches it, so every
//! write here is made as [`Who::Owner`] and `agent_visible` can only be set by the owner.
//! Errors answer `{"error": "<code>", "detail": "..."}` with the module's codes.
//!
//! The exception is `/brain/tree/{ls,read,search,write,move}`, the routes behind the `brain_*` MCP
//! tools: the assistant scope reaches them, and `brain_tree` applies what an agent may see and do
//! (a write only proposes; a move is of lessons only). Their writes are made as `Who::Agent`.

use super::*;
use crate::brain_folders::{
    self as folders, FolderError, FolderErrorCode, ItemKind, ItemRef, Visibility, Who,
};
use crate::brain_tree;

pub(super) fn routes() -> Router<AppState> {
    Router::new()
        .route("/brain/tree/ls", post(brain_ls))
        .route("/brain/tree/read", post(brain_read))
        .route("/brain/tree/search", post(brain_search))
        .route("/brain/tree/write", post(brain_write))
        .route("/brain/tree/move", post(brain_move))
        .route("/needs-you/counts", get(get_counts))
        .route("/brain/folders", get(get_tree).post(create_folder))
        .route("/brain/folders/suggestions", get(get_suggestions))
        .route(
            "/brain/folders/suggestions/{kind}/{id}/accept",
            post(accept_suggestion),
        )
        .route(
            "/brain/folders/suggestions/{kind}/{id}/dismiss",
            post(dismiss_suggestion),
        )
        .route(
            "/brain/folders/{id}",
            delete(delete_folder).patch(patch_folder),
        )
        .route("/brain/folders/{id}/move-contents", post(move_contents))
        .route("/brain/folders/{id}/agent-visible", put(put_visibility))
        .route("/brain/folders/{id}/text", get(get_text).put(put_text))
        .route("/brain/folders/{id}/events", get(get_events))
        .route("/owner-notes/{id}/folder", axum::routing::patch(move_note))
        .route("/knowledge/{id}/folder", axum::routing::patch(move_lesson))
}

type Failure = (StatusCode, Json<FolderError>);

/// `not_found` 404; `exists`, `not_empty`, `cycle` 409; `too_deep`, `invalid_name`, `too_long`,
/// `invalid_path` 422; `too_large` 413; `forbidden` 403; `queue_full` 429; a database failure 500.
fn status_of(code: FolderErrorCode) -> StatusCode {
    match code {
        FolderErrorCode::NotFound => StatusCode::NOT_FOUND,
        FolderErrorCode::Exists | FolderErrorCode::NotEmpty | FolderErrorCode::Cycle => {
            StatusCode::CONFLICT
        }
        FolderErrorCode::TooDeep
        | FolderErrorCode::InvalidName
        | FolderErrorCode::TooLong
        | FolderErrorCode::InvalidPath => StatusCode::UNPROCESSABLE_ENTITY,
        FolderErrorCode::TooLarge => StatusCode::PAYLOAD_TOO_LARGE,
        FolderErrorCode::Forbidden => StatusCode::FORBIDDEN,
        FolderErrorCode::QueueFull => StatusCode::TOO_MANY_REQUESTS,
        FolderErrorCode::Internal => StatusCode::INTERNAL_SERVER_ERROR,
    }
}

fn fail(error: FolderError) -> Failure {
    (status_of(error.code()), Json(error))
}

/// Present (even as `null`) reads as `Some`; absent stays `None` through `#[serde(default)]`.
fn present<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Option<Option<i64>>, D::Error> {
    Option::<i64>::deserialize(d).map(Some)
}

#[derive(Deserialize)]
pub(super) struct CreateBody {
    name: String,
    #[serde(default)]
    parent_id: Option<i64>,
}

#[derive(Deserialize)]
pub(super) struct PatchBody {
    name: Option<String>,
    /// A parent id moves the folder there; `null` moves it to the top level; absent leaves it.
    #[serde(default, deserialize_with = "present")]
    parent_id: Option<Option<i64>>,
}

#[derive(Deserialize)]
pub(super) struct MoveContentsBody {
    to: i64,
}

#[derive(Deserialize)]
pub(super) struct VisibilityBody {
    visibility: Visibility,
}

#[derive(Deserialize)]
pub(super) struct TextBody {
    text: Option<String>,
}

#[derive(Deserialize)]
pub(super) struct ItemFolderBody {
    folder_id: i64,
}

#[derive(Deserialize)]
pub(super) struct EventsQuery {
    limit: Option<i64>,
}

#[derive(Deserialize)]
pub(super) struct BrainLsRequest {
    #[serde(default)]
    path: String,
    #[serde(default)]
    cursor: Option<String>,
}

#[derive(Deserialize)]
pub(super) struct BrainReadRequest {
    path: String,
}

#[derive(Deserialize)]
pub(super) struct BrainSearchRequest {
    q: String,
    #[serde(default)]
    path: Option<String>,
}

/// List one brain folder as an agent may see it.
pub(super) async fn brain_ls(
    State(state): State<AppState>,
    Json(request): Json<BrainLsRequest>,
) -> Result<Json<brain_tree::Listing>, Failure> {
    brain_tree::ls(&state.pool, &request.path, request.cursor.as_deref())
        .await
        .map(Json)
        .map_err(fail)
}

/// Read one brain folder's text or one item as an agent may see it.
pub(super) async fn brain_read(
    State(state): State<AppState>,
    Json(request): Json<BrainReadRequest>,
) -> Result<Json<brain_tree::Reading>, Failure> {
    brain_tree::read(&state.pool, &request.path)
        .await
        .map(Json)
        .map_err(fail)
}

/// Search the brain as an agent may see it.
pub(super) async fn brain_search(
    State(state): State<AppState>,
    Json(request): Json<BrainSearchRequest>,
) -> Result<Json<brain_tree::Hits>, Failure> {
    brain_tree::search(&state.pool, &request.q, request.path.as_deref())
        .await
        .map(Json)
        .map_err(fail)
}

#[derive(Deserialize)]
pub(super) struct BrainWriteRequest {
    #[serde(default)]
    path: String,
    title: String,
    body: String,
    #[serde(default)]
    project: Option<String>,
}

#[derive(Deserialize)]
pub(super) struct BrainMoveRequest {
    from: String,
    to: String,
}

/// Who an agent call is: `agent:run-<id>` from the run header the MCP client sends (it cannot be
/// named in the body), `agent:assistant` without one.
fn agent_of(headers: &axum::http::HeaderMap) -> Who {
    let run = headers
        .get(crate::daemon_client::RUN_ID_HEADER)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.trim().parse::<i64>().ok());
    match run {
        Some(id) => Who::Agent(format!("run-{id}")),
        None => Who::Agent("assistant".to_string()),
    }
}

/// Propose one lesson as an agent: it waits for the owner's approval, in the folder named when the
/// owner opened it to agents and in the Inbox otherwise.
pub(super) async fn brain_write(
    State(state): State<AppState>,
    headers: axum::http::HeaderMap,
    Json(request): Json<BrainWriteRequest>,
) -> Result<Json<brain_tree::Written>, Failure> {
    brain_tree::write(
        &state.pool,
        &agent_of(&headers),
        &request.path,
        &request.title,
        &request.body,
        request.project.as_deref(),
    )
    .await
    .map(Json)
    .map_err(fail)
}

/// Move one live lesson to another folder as an agent.
pub(super) async fn brain_move(
    State(state): State<AppState>,
    headers: axum::http::HeaderMap,
    Json(request): Json<BrainMoveRequest>,
) -> Result<Json<brain_tree::Moved>, Failure> {
    brain_tree::move_lesson(&state.pool, &agent_of(&headers), &request.from, &request.to)
        .await
        .map(Json)
        .map_err(fail)
}

/// The whole tree: folders, items, the unfiled count and the Inbox id.
pub(super) async fn get_tree(
    State(state): State<AppState>,
) -> Result<Json<folders::FolderTree>, Failure> {
    folders::list_tree(&state.pool)
        .await
        .map(Json)
        .map_err(fail)
}

/// What waits for the owner: the live counts of the Brain page's header and queue.
pub(super) async fn get_counts(
    State(state): State<AppState>,
) -> Result<Json<impl serde::Serialize>, Failure> {
    folders::FolderTree::needs_you_counts(&state.pool)
        .await
        .map(Json)
        .map_err(fail)
}

pub(super) async fn create_folder(
    State(state): State<AppState>,
    Json(body): Json<CreateBody>,
) -> Result<(StatusCode, Json<serde_json::Value>), Failure> {
    let id = folders::create_folder(&state.pool, &Who::Owner, body.parent_id, &body.name)
        .await
        .map_err(fail)?;
    Ok((StatusCode::CREATED, Json(serde_json::json!({ "id": id }))))
}

/// Renames and/or moves. A move runs first (it is the likelier to be refused), then the rename;
/// each is its own transaction, so a rename refused after a move leaves the move in place.
pub(super) async fn patch_folder(
    State(state): State<AppState>,
    Path(id): Path<i64>,
    Json(body): Json<PatchBody>,
) -> Result<Json<serde_json::Value>, Failure> {
    let pool = state.pool.clone();
    // Two transactions in a row: a client hanging up between them must not leave half of it done.
    uncancellable(async move {
        if let Some(parent) = body.parent_id {
            folders::move_folder(&pool, &Who::Owner, id, parent).await?;
        }
        if let Some(name) = &body.name {
            folders::rename_folder(&pool, &Who::Owner, id, name).await?;
        }
        Ok::<_, FolderError>(())
    })
    .await
    .map_err(|status| {
        (
            status,
            Json(FolderError::new(
                FolderErrorCode::Internal,
                "the request was interrupted",
            )),
        )
    })?
    .map_err(fail)?;
    Ok(Json(serde_json::json!({ "id": id })))
}

pub(super) async fn delete_folder(
    State(state): State<AppState>,
    Path(id): Path<i64>,
) -> Result<StatusCode, Failure> {
    folders::delete_folder(&state.pool, &Who::Owner, id)
        .await
        .map_err(fail)?;
    Ok(StatusCode::NO_CONTENT)
}

/// Moves everything directly in the folder into `to`, in one transaction.
pub(super) async fn move_contents(
    State(state): State<AppState>,
    Path(id): Path<i64>,
    Json(body): Json<MoveContentsBody>,
) -> Result<Json<folders::MovedCounts>, Failure> {
    folders::move_contents(&state.pool, &Who::Owner, id, body.to)
        .await
        .map(Json)
        .map_err(fail)
}

/// Owner only: the one door to a folder's `agent_visible` setting.
pub(super) async fn put_visibility(
    State(state): State<AppState>,
    Path(id): Path<i64>,
    Json(body): Json<VisibilityBody>,
) -> Result<StatusCode, Failure> {
    folders::set_agent_visible(&state.pool, &Who::Owner, id, body.visibility)
        .await
        .map_err(fail)?;
    Ok(StatusCode::NO_CONTENT)
}

pub(super) async fn put_text(
    State(state): State<AppState>,
    Path(id): Path<i64>,
    Json(body): Json<TextBody>,
) -> Result<StatusCode, Failure> {
    folders::set_folder_text(&state.pool, &Who::Owner, id, body.text.as_deref())
        .await
        .map_err(fail)?;
    Ok(StatusCode::NO_CONTENT)
}

pub(super) async fn get_text(
    State(state): State<AppState>,
    Path(id): Path<i64>,
) -> Result<Json<serde_json::Value>, Failure> {
    let mut conn = state.pool.acquire().await.map_err(|e| fail(e.into()))?;
    let text = folders::folder_text(&mut conn, id).await.map_err(fail)?;
    Ok(Json(serde_json::json!({ "text": text })))
}

/// Who did what to the folder and when; folder names and paths only, never note text.
pub(super) async fn get_events(
    State(state): State<AppState>,
    Path(id): Path<i64>,
    Query(query): Query<EventsQuery>,
) -> Result<Json<Vec<folders::FolderEvent>>, Failure> {
    folders::list_events(&state.pool, id, query.limit.unwrap_or(100))
        .await
        .map(Json)
        .map_err(fail)
}

async fn move_item(
    state: &AppState,
    kind: ItemKind,
    id: i64,
    folder_id: i64,
) -> Result<StatusCode, Failure> {
    folders::move_item(&state.pool, &Who::Owner, ItemRef { kind, id }, folder_id)
        .await
        .map_err(fail)?;
    Ok(StatusCode::NO_CONTENT)
}

pub(super) async fn move_note(
    State(state): State<AppState>,
    Path(id): Path<i64>,
    Json(body): Json<ItemFolderBody>,
) -> Result<StatusCode, Failure> {
    move_item(&state, ItemKind::Note, id, body.folder_id).await
}

pub(super) async fn move_lesson(
    State(state): State<AppState>,
    Path(id): Path<i64>,
    Json(body): Json<ItemFolderBody>,
) -> Result<StatusCode, Failure> {
    move_item(&state, ItemKind::Lesson, id, body.folder_id).await
}

/// The folders the accepted themes propose for Inbox items; ids and a score, never note text.
pub(super) async fn get_suggestions(
    State(state): State<AppState>,
) -> Result<Json<Vec<folders::suggestions::Suggestion>>, Failure> {
    folders::suggestions::list(&state.pool)
        .await
        .map(Json)
        .map_err(fail)
}

/// The item a suggestion path names; a kind that is not one has no suggestion.
fn suggested_item(kind: &str, id: i64) -> Result<ItemRef, Failure> {
    let kind = ItemKind::parse(kind).ok_or_else(|| {
        fail(FolderError::new(
            FolderErrorCode::NotFound,
            format!("suggestion for {kind} {id} not found"),
        ))
    })?;
    Ok(ItemRef { kind, id })
}

pub(super) async fn accept_suggestion(
    State(state): State<AppState>,
    Path((kind, id)): Path<(String, i64)>,
) -> Result<StatusCode, Failure> {
    folders::suggestions::accept(&state.pool, suggested_item(&kind, id)?)
        .await
        .map_err(fail)?;
    Ok(StatusCode::NO_CONTENT)
}

pub(super) async fn dismiss_suggestion(
    State(state): State<AppState>,
    Path((kind, id)): Path<(String, i64)>,
) -> Result<StatusCode, Failure> {
    folders::suggestions::dismiss(&state.pool, suggested_item(&kind, id)?)
        .await
        .map_err(fail)?;
    Ok(StatusCode::NO_CONTENT)
}

#[cfg(test)]
mod tests {
    use axum::body::Body;
    use axum::http::{Method, Request};
    use tower::ServiceExt;

    use super::*;
    use crate::auth::{Scope, Service, permits};

    async fn call(
        state: &AppState,
        method: &str,
        uri: &str,
        body: Option<&str>,
    ) -> (StatusCode, serde_json::Value) {
        let mut request = Request::builder()
            .method(method)
            .uri(uri)
            .header("Authorization", "Bearer test-token");
        let body = match body {
            Some(body) => {
                request = request.header("content-type", "application/json");
                Body::from(body.to_owned())
            }
            None => Body::empty(),
        };
        let response = super::super::build_router(state.clone())
            .oneshot(request.body(body).unwrap())
            .await
            .unwrap();
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let json = serde_json::from_slice(&bytes).unwrap_or(serde_json::Value::Null);
        (status, json)
    }

    async fn state() -> AppState {
        super::super::tests::test_state().await
    }

    async fn new_folder(state: &AppState, name: &str, parent: Option<i64>) -> i64 {
        let body = serde_json::json!({ "name": name, "parent_id": parent }).to_string();
        let (status, json) = call(state, "POST", "/brain/folders", Some(&body)).await;
        assert_eq!(status, StatusCode::CREATED, "{json}");
        json["id"].as_i64().unwrap()
    }

    async fn add_note(state: &AppState, text: &str) -> i64 {
        sqlx::query_scalar(
            "INSERT INTO owner_notes (note_text, origin, state, created_at, updated_at, folder_id)
             VALUES (?, 'shell', 'active', 't', 't',
                     (SELECT id FROM brain_folders WHERE kind = 'inbox')) RETURNING id",
        )
        .bind(text)
        .fetch_one(&state.pool)
        .await
        .unwrap()
    }

    async fn add_lesson(state: &AppState, title: &str) -> i64 {
        sqlx::query_scalar(
            "INSERT INTO knowledge
               (layer, scope_kind, source, kind, title, body, status, created_at, folder_id)
             VALUES ('semantic', 'global', 'distiller', 'memory', ?, 'b', 'active', 't',
                     (SELECT id FROM brain_folders WHERE kind = 'inbox')) RETURNING id",
        )
        .bind(title)
        .fetch_one(&state.pool)
        .await
        .unwrap()
    }

    #[tokio::test]
    async fn the_tree_and_the_folder_writes_round_trip_with_the_owner_in_the_events() {
        let state = state().await;
        let (status, tree) = call(&state, "GET", "/brain/folders", None).await;
        assert_eq!(status, StatusCode::OK);
        assert!(tree["inbox_id"].as_i64().is_some());
        for key in ["folders", "items", "unfiled"] {
            assert!(tree.get(key).is_some(), "{key}");
        }

        let a = new_folder(&state, "Alpha", None).await;
        let b = new_folder(&state, "Beta", None).await;
        let (status, error) = call(
            &state,
            "POST",
            "/brain/folders",
            Some(r#"{"name":"alpha"}"#),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(error["error"], "exists");
        assert!(error["detail"].is_string());

        let uri = format!("/brain/folders/{a}");
        let (status, _) = call(
            &state,
            "PATCH",
            &uri,
            Some(&format!(r#"{{"name":"Gamma","parent_id":{b}}}"#)),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let (_, tree) = call(&state, "GET", "/brain/folders", None).await;
        let moved = tree["folders"]
            .as_array()
            .unwrap()
            .iter()
            .find(|f| f["id"] == a)
            .unwrap();
        assert_eq!(
            (moved["name"].as_str(), moved["parent_id"].as_i64()),
            (Some("Gamma"), Some(b))
        );

        let (status, _) = call(&state, "PATCH", &uri, Some(r#"{"parent_id":null}"#)).await;
        assert_eq!(status, StatusCode::OK);
        let (_, tree) = call(&state, "GET", "/brain/folders", None).await;
        let top = tree["folders"]
            .as_array()
            .unwrap()
            .iter()
            .find(|f| f["id"] == a)
            .unwrap();
        assert!(top["parent_id"].is_null());

        let (_, events) = call(&state, "GET", &format!("{uri}/events"), None).await;
        let events = events.as_array().unwrap();
        assert!(events.len() >= 3, "{events:?}");
        assert!(events.iter().all(|e| e["who"] == "owner"));
        assert_eq!(events[0]["event"], "folder_move");
        assert!(events[0]["at"].is_string());

        let (status, _) = call(&state, "DELETE", &uri, None).await;
        assert_eq!(status, StatusCode::NO_CONTENT);
        let (status, error) = call(&state, "DELETE", &uri, None).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(error["error"], "not_found");
    }

    #[tokio::test]
    async fn the_module_codes_map_to_their_statuses() {
        let state = state().await;
        let (_, tree) = call(&state, "GET", "/brain/folders", None).await;
        let inbox = tree["inbox_id"].as_i64().unwrap();
        let (status, error) =
            call(&state, "DELETE", &format!("/brain/folders/{inbox}"), None).await;
        assert_eq!(
            (status, error["error"].as_str()),
            (StatusCode::FORBIDDEN, Some("forbidden"))
        );

        let (status, error) =
            call(&state, "POST", "/brain/folders", Some(r#"{"name":"a/b"}"#)).await;
        assert_eq!(
            (status, error["error"].as_str()),
            (StatusCode::UNPROCESSABLE_ENTITY, Some("invalid_name"))
        );

        let parent = new_folder(&state, "P", None).await;
        let child = new_folder(&state, "C", Some(parent)).await;
        let (status, error) = call(
            &state,
            "PATCH",
            &format!("/brain/folders/{parent}"),
            Some(&format!(r#"{{"parent_id":{child}}}"#)),
        )
        .await;
        assert_eq!(
            (status, error["error"].as_str()),
            (StatusCode::CONFLICT, Some("cycle"))
        );

        let (status, error) =
            call(&state, "DELETE", &format!("/brain/folders/{parent}"), None).await;
        assert_eq!(
            (status, error["error"].as_str()),
            (StatusCode::CONFLICT, Some("not_empty"))
        );

        let mut deepest = child;
        for level in 3..=8 {
            deepest = new_folder(&state, &format!("L{level}"), Some(deepest)).await;
        }
        let body = format!(r#"{{"name":"too deep","parent_id":{deepest}}}"#);
        let (status, error) = call(&state, "POST", "/brain/folders", Some(&body)).await;
        assert_eq!(
            (status, error["error"].as_str()),
            (StatusCode::UNPROCESSABLE_ENTITY, Some("too_deep"))
        );
    }

    #[test]
    fn a_full_proposals_queue_is_its_own_code_served_as_429() {
        let code = FolderErrorCode::QueueFull;
        assert_eq!(status_of(code), StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(serde_json::to_value(code).unwrap(), "queue_full");
        assert_eq!(code.as_str(), "queue_full");
    }

    #[tokio::test]
    async fn move_contents_moves_folders_and_items_together() {
        let state = state().await;
        let from = new_folder(&state, "From", None).await;
        let to = new_folder(&state, "To", None).await;
        let sub = new_folder(&state, "Sub", Some(from)).await;
        let note = add_note(&state, "a note").await;
        let lesson = add_lesson(&state, "a lesson").await;
        for (uri, id) in [("owner-notes", note), ("knowledge", lesson)] {
            let (status, _) = call(
                &state,
                "PATCH",
                &format!("/{uri}/{id}/folder"),
                Some(&format!(r#"{{"folder_id":{from}}}"#)),
            )
            .await;
            assert_eq!(status, StatusCode::NO_CONTENT, "{uri}");
        }
        let (status, moved) = call(
            &state,
            "POST",
            &format!("/brain/folders/{from}/move-contents"),
            Some(&format!(r#"{{"to":{to}}}"#)),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            (moved["items"].as_u64(), moved["folders"].as_u64()),
            (Some(2), Some(1))
        );
        let (_, tree) = call(&state, "GET", "/brain/folders", None).await;
        let in_to = tree["items"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|i| i["folder_id"] == to)
            .count();
        assert_eq!(in_to, 2);
        let sub_row = tree["folders"]
            .as_array()
            .unwrap()
            .iter()
            .find(|f| f["id"] == sub)
            .unwrap();
        assert_eq!(sub_row["parent_id"], to);

        let (status, error) = call(
            &state,
            "POST",
            &format!("/brain/folders/{from}/move-contents"),
            Some(r#"{"to":999999}"#),
        )
        .await;
        assert_eq!(
            (status, error["error"].as_str()),
            (StatusCode::NOT_FOUND, Some("not_found"))
        );
    }

    #[tokio::test]
    async fn item_moves_report_a_missing_item_or_folder() {
        let state = state().await;
        let folder = new_folder(&state, "F", None).await;
        let body = format!(r#"{{"folder_id":{folder}}}"#);
        for uri in ["/owner-notes/999999/folder", "/knowledge/999999/folder"] {
            let (status, error) = call(&state, "PATCH", uri, Some(&body)).await;
            assert_eq!(
                (status, error["error"].as_str()),
                (StatusCode::NOT_FOUND, Some("not_found")),
                "{uri}"
            );
        }
        let note = add_note(&state, "n").await;
        let (status, _) = call(
            &state,
            "PATCH",
            &format!("/owner-notes/{note}/folder"),
            Some(r#"{"folder_id":999999}"#),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        let (status, _) = call(
            &state,
            "PATCH",
            &format!("/owner-notes/{note}/folder"),
            Some(&body),
        )
        .await;
        assert_eq!(status, StatusCode::NO_CONTENT);
        let (_, events) = call(
            &state,
            "GET",
            &format!("/brain/folders/{folder}/events"),
            None,
        )
        .await;
        let item_move = events
            .as_array()
            .unwrap()
            .iter()
            .find(|e| e["event"] == "item_move")
            .unwrap();
        assert_eq!(
            (item_move["who"].as_str(), item_move["item_kind"].as_str()),
            (Some("owner"), Some("note"))
        );
        assert!(
            !item_move.to_string().contains("\"n\"") || item_move["detail"].get("text").is_none(),
            "no note text in an event"
        );
    }

    #[tokio::test]
    async fn text_and_visibility_are_set_by_the_owner_and_text_is_capped() {
        let state = state().await;
        let folder = new_folder(&state, "Docs", None).await;
        let text_uri = format!("/brain/folders/{folder}/text");
        let (status, got) = call(&state, "GET", &text_uri, None).await;
        assert_eq!((status, got["text"].is_null()), (StatusCode::OK, true));

        let (status, _) = call(
            &state,
            "PUT",
            &text_uri,
            Some(r#"{"text":"what lives here"}"#),
        )
        .await;
        assert_eq!(status, StatusCode::NO_CONTENT);
        let (_, got) = call(&state, "GET", &text_uri, None).await;
        assert_eq!(got["text"], "what lives here");

        let long = serde_json::json!({ "text": "x".repeat(4001) }).to_string();
        let (status, error) = call(&state, "PUT", &text_uri, Some(&long)).await;
        assert_eq!(
            (status, error["error"].as_str()),
            (StatusCode::UNPROCESSABLE_ENTITY, Some("too_long"))
        );
        let exact = serde_json::json!({ "text": "x".repeat(4000) }).to_string();
        let (status, _) = call(&state, "PUT", &text_uri, Some(&exact)).await;
        assert_eq!(status, StatusCode::NO_CONTENT);
        let (status, _) = call(&state, "PUT", &text_uri, Some(r#"{"text":null}"#)).await;
        assert_eq!(status, StatusCode::NO_CONTENT);
        let (_, got) = call(&state, "GET", &text_uri, None).await;
        assert!(got["text"].is_null());
        let (status, _) = call(&state, "GET", "/brain/folders/999999/text", None).await;
        assert_eq!(status, StatusCode::NOT_FOUND);

        let uri = format!("/brain/folders/{folder}/agent-visible");
        let (status, _) = call(&state, "PUT", &uri, Some(r#"{"visibility":"on"}"#)).await;
        assert_eq!(status, StatusCode::NO_CONTENT);
        let (_, tree) = call(&state, "GET", "/brain/folders", None).await;
        let row = tree["folders"]
            .as_array()
            .unwrap()
            .iter()
            .find(|f| f["id"] == folder)
            .unwrap();
        assert_eq!(
            (row["visibility"].as_str(), row["agent_visible"].as_bool()),
            (Some("on"), Some(true))
        );
        let (status, _) = call(&state, "PUT", &uri, Some(r#"{"visibility":"maybe"}"#)).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);

        let (_, events) = call(
            &state,
            "GET",
            &format!("/brain/folders/{folder}/events?limit=2"),
            None,
        )
        .await;
        let events = events.as_array().unwrap();
        assert_eq!(events.len(), 2);
        assert!(events.iter().all(|e| e["who"] == "owner"));
        assert!(
            !events
                .iter()
                .any(|e| e.to_string().contains("what lives here"))
        );
    }

    /// Every route of this module, with a concrete path.
    const ROUTES: &[(&str, &str)] = &[
        ("GET", "/needs-you/counts"),
        ("GET", "/brain/folders"),
        ("POST", "/brain/folders"),
        ("PATCH", "/brain/folders/7"),
        ("DELETE", "/brain/folders/7"),
        ("POST", "/brain/folders/7/move-contents"),
        ("PUT", "/brain/folders/7/agent-visible"),
        ("GET", "/brain/folders/7/text"),
        ("PUT", "/brain/folders/7/text"),
        ("GET", "/brain/folders/7/events"),
        ("PATCH", "/owner-notes/7/folder"),
        ("PATCH", "/knowledge/7/folder"),
        ("GET", "/brain/folders/suggestions"),
        ("POST", "/brain/folders/suggestions/note/7/accept"),
        ("POST", "/brain/folders/suggestions/lesson/7/dismiss"),
    ];

    #[tokio::test]
    async fn suggestions_are_listed_accepted_and_dismissed() {
        let state = state().await;
        let folder = new_folder(&state, "a", None).await;
        let lesson = add_lesson(&state, "waiting").await;
        sqlx::query(
            "INSERT INTO brain_folder_suggestions
               (item_kind, item_id, folder_id, theme_id, score, created_at)
             VALUES ('lesson', ?, ?, NULL, 0.75, 't')",
        )
        .bind(lesson)
        .bind(folder)
        .execute(&state.pool)
        .await
        .unwrap();

        let (status, json) = call(&state, "GET", "/brain/folders/suggestions", None).await;
        assert_eq!(status, StatusCode::OK, "{json}");
        assert_eq!(
            json,
            serde_json::json!([{
                "item_kind": "lesson", "item_id": lesson, "folder_id": folder,
                "theme_id": null, "score": 0.75, "created_at": "t",
            }])
        );

        for uri in [
            "/brain/folders/suggestions/note/999/accept".to_string(),
            "/brain/folders/suggestions/note/999/dismiss".to_string(),
            format!("/brain/folders/suggestions/knowledge/{lesson}/accept"),
        ] {
            let (status, json) = call(&state, "POST", &uri, None).await;
            assert_eq!(status, StatusCode::NOT_FOUND, "{uri}");
            assert_eq!(json["error"], "not_found", "{uri}");
        }

        let accept = format!("/brain/folders/suggestions/lesson/{lesson}/accept");
        let (status, _) = call(&state, "POST", &accept, None).await;
        assert_eq!(status, StatusCode::NO_CONTENT);
        let dismiss = format!("/brain/folders/suggestions/lesson/{lesson}/dismiss");
        let (status, _) = call(&state, "POST", &dismiss, None).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
    }

    async fn exec(state: &AppState, sql: &'static str) {
        sqlx::query(sql).execute(&state.pool).await.unwrap();
    }

    async fn counts(state: &AppState) -> serde_json::Value {
        let (status, json) = call(state, "GET", "/needs-you/counts", None).await;
        assert_eq!(status, StatusCode::OK, "{json}");
        json
    }

    #[tokio::test]
    async fn counts_are_all_zero_with_nothing_waiting() {
        let state = state().await;
        assert_eq!(
            counts(&state).await,
            serde_json::json!({
                "open_questions": 0, "lessons_to_approve": 0, "proposed_tools": 0,
                "proposed_themes": 0, "unfiled": 0,
            })
        );
    }

    #[tokio::test]
    async fn open_questions_tools_and_themes_count_only_what_is_undecided() {
        let state = state().await;
        exec(
            &state,
            "INSERT INTO capture_requests
               (job_id, project_id, causes, prompt_text, state, deadline, created_at)
             VALUES (1, 'p', '[]', 'q', 'open', 't', 't'), (2, 'p', '[]', 'q', 'open', 't', 't'),
                    (3, 'p', '[]', 'q', 'answered', 't', 't'),
                    (4, 'p', '[]', 'q', 'dismissed', 't', 't'),
                    (5, 'p', '[]', 'q', 'expired', 't', 't')",
        )
        .await;
        exec(
            &state,
            "INSERT INTO loadout_tools (owner_kind, owner_id, tool, status, source, created_at)
             VALUES ('agent', 'a', 't1', 'proposed', 'request', 't'),
                    ('agent', 'a', 't2', 'active', 'owner', 't'),
                    ('agent', 'a', 't3', 'rejected', 'request', 't'),
                    ('agent', 'a', 't4', 'revoked', 'owner', 't')",
        )
        .await;
        exec(
            &state,
            "INSERT INTO themes (name, state, model, dim, created_at)
             VALUES ('a', 'proposed', 'm', 1, 't'), ('b', 'proposed', 'm', 1, 't'),
                    ('c', 'proposed', 'm', 1, 't'), ('d', 'accepted', 'm', 1, 't'),
                    ('e', 'refused', 'm', 1, 't'), ('f', 'merged', 'm', 1, 't')",
        )
        .await;

        let json = counts(&state).await;
        assert_eq!(json["open_questions"], 2, "{json}");
        assert_eq!(json["proposed_tools"], 1, "{json}");
        assert_eq!(json["proposed_themes"], 3, "{json}");
    }

    #[tokio::test]
    async fn lessons_to_approve_leave_out_observations_and_decided_rows() {
        let state = state().await;
        exec(
            &state,
            "INSERT INTO knowledge
               (layer, scope_kind, source, kind, title, body, status, created_at)
             VALUES ('semantic', 'global', 'distiller', 'memory', 'a', 'b', 'proposed', 't'),
                    ('episodic', 'observation', 'distiller', 'memory', 'o', 'b', 'proposed', 't'),
                    ('semantic', 'global', 'distiller', 'memory', 'c', 'b', 'active', 't'),
                    ('semantic', 'global', 'distiller', 'memory', 'd', 'b', 'rejected', 't')",
        )
        .await;

        let json = counts(&state).await;
        assert_eq!(json["lessons_to_approve"], 1, "{json}");
    }

    #[tokio::test]
    async fn unfiled_counts_live_lessons_and_active_notes_in_the_inbox_only() {
        let state = state().await;
        let folder = new_folder(&state, "a", None).await;
        // Two of each in the Inbox, one of them with no folder at all.
        for title in ["in the inbox", "no folder"] {
            add_lesson(&state, title).await;
            add_note(&state, title).await;
        }
        exec(
            &state,
            "UPDATE knowledge SET folder_id = NULL WHERE title = 'no folder'",
        )
        .await;
        exec(
            &state,
            "UPDATE owner_notes SET folder_id = NULL WHERE note_text = 'no folder'",
        )
        .await;
        assert_eq!(counts(&state).await["unfiled"], 4);

        // Every ended lesson and every inactive note stays out. A theme holds one lesson of each
        // status, so the count is checked against the live rule of `themes`.
        let theme: i64 = sqlx::query_scalar(
            "INSERT INTO themes (name, state, model, dim, created_at)
             VALUES ('t', 'accepted', 'm', 3, 't') RETURNING id",
        )
        .fetch_one(&state.pool)
        .await
        .unwrap();
        for status in [
            "active",
            "proposed",
            "needs_review",
            "verified_pending",
            "anchored",
            "rejected",
            "expired",
            "reverted",
            "superseded",
            "archived",
            "closed",
        ] {
            let lesson = add_lesson(&state, status).await;
            sqlx::query("UPDATE knowledge SET status = ? WHERE id = ?")
                .bind(status)
                .bind(lesson)
                .execute(&state.pool)
                .await
                .unwrap();
            sqlx::query(
                "INSERT INTO theme_members (theme_id, member_kind, member_id, added_at)
                 VALUES (?, 'knowledge', ?, 't')",
            )
            .bind(theme)
            .bind(lesson)
            .execute(&state.pool)
            .await
            .unwrap();
        }
        let live = crate::themes::live_members(&state.pool, theme)
            .await
            .unwrap()
            .len();
        assert_eq!(live, 5);
        let note = add_note(&state, "gone").await;
        sqlx::query("UPDATE owner_notes SET state = 'archived' WHERE id = ?")
            .bind(note)
            .execute(&state.pool)
            .await
            .unwrap();
        // Filed elsewhere: not unfiled.
        let lesson = add_lesson(&state, "filed").await;
        let note = add_note(&state, "filed").await;
        for (sql, id) in [
            ("UPDATE knowledge SET folder_id = ? WHERE id = ?", lesson),
            ("UPDATE owner_notes SET folder_id = ? WHERE id = ?", note),
        ] {
            sqlx::query(sql)
                .bind(folder)
                .bind(id)
                .execute(&state.pool)
                .await
                .unwrap();
        }

        assert_eq!(counts(&state).await["unfiled"], 4 + live);
    }

    #[tokio::test]
    async fn counts_need_the_owners_token() {
        let state = state().await;
        let response = super::super::build_router(state)
            .oneshot(
                Request::builder()
                    .uri("/needs-you/counts")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    }

    #[test]
    fn only_the_owner_reaches_the_folder_routes_so_agent_visible_is_the_owners_alone() {
        use crate::auth::ApiTokenLevel;
        let scoped = [
            Scope::Run(7),
            Scope::TeamRun("t".into()),
            Scope::Assistant,
            Scope::Service(Service::Email),
            Scope::Service(Service::Council),
            Scope::Service(Service::Remote),
            Scope::ApiToken(ApiTokenLevel::ReadOnly),
            Scope::ApiToken(ApiTokenLevel::RunCreating),
        ];
        for (method, path) in ROUTES {
            let method = Method::from_bytes(method.as_bytes()).unwrap();
            for scope in &scoped {
                assert!(
                    !permits(scope, &method, path),
                    "{scope:?} must not reach {method} {path}"
                );
            }
            assert!(permits(&Scope::Control, &method, path), "{method} {path}");
        }
    }
}
