//! The folder routes, in process: tree, create, patch, delete, move-contents, events, the two item
//! moves, the error mapping, and that no scope but the owner's reaches them.

use axum::http::{Method, StatusCode};
use serde_json::{Value, json};

use super::super::tests::{test_state, workflow_call};
use crate::auth::{ApiTokenLevel, Scope, permits};
use crate::state::AppState;

async fn call(
    state: &AppState,
    method: &str,
    uri: &str,
    body: Option<Value>,
) -> (StatusCode, Value) {
    workflow_call(state.clone(), method, uri, body).await
}

async fn make(state: &AppState, parent: Option<i64>, name: &str) -> i64 {
    let (status, body) = call(
        state,
        "POST",
        "/brain/folders",
        Some(json!({ "parent_id": parent, "name": name })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    body["id"].as_i64().unwrap()
}

async fn inbox(state: &AppState) -> i64 {
    let (_, tree) = call(state, "GET", "/brain/folders", None).await;
    tree["inbox_id"].as_i64().unwrap()
}

async fn lesson(state: &AppState) -> i64 {
    sqlx::query(
        "INSERT INTO knowledge
           (layer, scope_kind, source, kind, title, body, status, created_at, folder_id)
         VALUES ('semantic', 'machine', 'owner', 'memory', 'a lesson', 'body', 'active',
                 '2026-12-01T00:00:00+00:00', (SELECT id FROM brain_folders WHERE kind = 'inbox'))",
    )
    .execute(&state.pool)
    .await
    .unwrap()
    .last_insert_rowid()
}

async fn note(state: &AppState, text: &str) -> i64 {
    let (status, body) = call(state, "POST", "/owner-notes", Some(json!({ "text": text }))).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    body["id"].as_i64().unwrap()
}

fn error_of(body: &Value) -> &str {
    body["error"].as_str().unwrap_or_default()
}

#[tokio::test]
async fn the_tree_lists_the_fixed_folders_and_what_a_new_folder_adds() {
    let state = test_state().await;
    let (status, tree) = call(&state, "GET", "/brain/folders", None).await;
    assert_eq!(status, StatusCode::OK);
    let names: Vec<&str> = tree["folders"]
        .as_array()
        .unwrap()
        .iter()
        .map(|folder| folder["name"].as_str().unwrap())
        .collect();
    for fixed in ["Inbox", "Projects", "General"] {
        assert!(names.contains(&fixed), "{names:?}");
    }
    assert_eq!(tree["unfiled"], 0);

    let id = make(&state, None, "Recipes").await;
    let (_, tree) = call(&state, "GET", "/brain/folders", None).await;
    let folder = tree["folders"]
        .as_array()
        .unwrap()
        .iter()
        .find(|folder| folder["id"] == id)
        .unwrap();
    assert_eq!(folder["path"], "Recipes");
    assert_eq!(folder["items"], 0);
}

#[tokio::test]
async fn a_note_and_a_lesson_show_in_the_tree_and_the_inbox_count() {
    let state = test_state().await;
    let note_id = note(&state, "buy a plumber's wrench").await;
    let lesson_id = lesson(&state).await;
    let (_, tree) = call(&state, "GET", "/brain/folders", None).await;
    let items = tree["items"].as_array().unwrap();
    assert!(
        items
            .iter()
            .any(|i| i["id"] == note_id && i["kind"] == "note")
    );
    assert!(
        items
            .iter()
            .any(|i| i["id"] == lesson_id && i["kind"] == "lesson")
    );
    assert_eq!(tree["unfiled"], 2);
}

#[tokio::test]
async fn create_maps_each_failure_to_its_code_and_status() {
    let state = test_state().await;
    let first = make(&state, None, "Alpha").await;

    let (status, body) = call(
        &state,
        "POST",
        "/brain/folders",
        Some(json!({"name": "alpha"})),
    )
    .await;
    assert_eq!((status, error_of(&body)), (StatusCode::CONFLICT, "exists"));
    assert!(body["detail"].is_string());

    let (status, body) = call(
        &state,
        "POST",
        "/brain/folders",
        Some(json!({"name": "a/b"})),
    )
    .await;
    assert_eq!(
        (status, error_of(&body)),
        (StatusCode::BAD_REQUEST, "invalid_name")
    );

    let long = "x".repeat(61);
    let (status, body) = call(
        &state,
        "POST",
        "/brain/folders",
        Some(json!({"name": long})),
    )
    .await;
    assert_eq!(
        (status, error_of(&body)),
        (StatusCode::BAD_REQUEST, "too_long")
    );

    let (status, body) = call(
        &state,
        "POST",
        "/brain/folders",
        Some(json!({"parent_id": 99999, "name": "Orphan"})),
    )
    .await;
    assert_eq!(
        (status, error_of(&body)),
        (StatusCode::NOT_FOUND, "not_found")
    );

    let mut parent = first;
    for depth in 2..=8 {
        parent = make(&state, Some(parent), &format!("level {depth}")).await;
    }
    let (status, body) = call(
        &state,
        "POST",
        "/brain/folders",
        Some(json!({"parent_id": parent, "name": "too deep"})),
    )
    .await;
    assert_eq!(
        (status, error_of(&body)),
        (StatusCode::BAD_REQUEST, "too_deep")
    );
}

#[tokio::test]
async fn patch_renames_moves_sets_text_and_visibility() {
    let state = test_state().await;
    let a = make(&state, None, "A").await;
    let b = make(&state, None, "B").await;
    let uri = format!("/brain/folders/{a}");

    let (status, body) = call(&state, "PATCH", &uri, Some(json!({"name": "A2"}))).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, _) = call(&state, "PATCH", &uri, Some(json!({"parent_id": b}))).await;
    assert_eq!(status, StatusCode::OK);
    let (status, _) = call(
        &state,
        "PATCH",
        &uri,
        Some(json!({"text": "what this is", "agent_visible": "on"})),
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    let (_, tree) = call(&state, "GET", "/brain/folders", None).await;
    let folder = tree["folders"]
        .as_array()
        .unwrap()
        .iter()
        .find(|folder| folder["id"] == a)
        .unwrap();
    assert_eq!(folder["path"], "B/A2");
    assert_eq!(folder["has_text"], true);
    assert_eq!(folder["visibility"], "on");
    assert_eq!(folder["agent_visible"], true);

    // null parent moves it back to the top level; null text clears it.
    let (status, _) = call(
        &state,
        "PATCH",
        &uri,
        Some(json!({"parent_id": null, "text": null})),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let (_, tree) = call(&state, "GET", "/brain/folders", None).await;
    let folder = tree["folders"]
        .as_array()
        .unwrap()
        .iter()
        .find(|folder| folder["id"] == a)
        .unwrap();
    assert_eq!(folder["path"], "A2");
    assert_eq!(folder["has_text"], false);
}

#[tokio::test]
async fn patch_refuses_cycles_fixed_folders_clashes_and_empty_or_bad_bodies() {
    let state = test_state().await;
    let a = make(&state, None, "A").await;
    let child = make(&state, Some(a), "Child").await;
    let _taken = make(&state, None, "Taken").await;

    let (status, body) = call(
        &state,
        "PATCH",
        &format!("/brain/folders/{a}"),
        Some(json!({"parent_id": child})),
    )
    .await;
    assert_eq!((status, error_of(&body)), (StatusCode::CONFLICT, "cycle"));

    let (status, body) = call(
        &state,
        "PATCH",
        &format!("/brain/folders/{a}"),
        Some(json!({"name": "TAKEN"})),
    )
    .await;
    assert_eq!((status, error_of(&body)), (StatusCode::CONFLICT, "exists"));

    let inbox = inbox(&state).await;
    let (status, body) = call(
        &state,
        "PATCH",
        &format!("/brain/folders/{inbox}"),
        Some(json!({"name": "Mail"})),
    )
    .await;
    assert_eq!(
        (status, error_of(&body)),
        (StatusCode::FORBIDDEN, "forbidden")
    );

    let (status, body) = call(
        &state,
        "PATCH",
        "/brain/folders/99999",
        Some(json!({"name": "x"})),
    )
    .await;
    assert_eq!(
        (status, error_of(&body)),
        (StatusCode::NOT_FOUND, "not_found")
    );

    let (status, body) = call(
        &state,
        "PATCH",
        &format!("/brain/folders/{a}"),
        Some(json!({})),
    )
    .await;
    assert_eq!(
        (status, error_of(&body)),
        (StatusCode::BAD_REQUEST, "invalid_request")
    );

    let (status, body) = call(
        &state,
        "PATCH",
        &format!("/brain/folders/{a}"),
        Some(json!({"agent_visible": "sometimes"})),
    )
    .await;
    assert_eq!(
        (status, error_of(&body)),
        (StatusCode::BAD_REQUEST, "invalid_request")
    );

    let text = "t".repeat(4001);
    let (status, body) = call(
        &state,
        "PATCH",
        &format!("/brain/folders/{a}"),
        Some(json!({ "text": text })),
    )
    .await;
    assert_eq!(
        (status, error_of(&body)),
        (StatusCode::BAD_REQUEST, "too_long")
    );
}

#[tokio::test]
async fn delete_needs_an_empty_folder_and_move_contents_empties_it() {
    let state = test_state().await;
    let from = make(&state, None, "From").await;
    let to = make(&state, None, "To").await;
    let sub = make(&state, Some(from), "Sub").await;
    let lesson_id = lesson(&state).await;
    let (status, _) = call(
        &state,
        "PATCH",
        &format!("/knowledge/{lesson_id}/folder"),
        Some(json!({"folder_id": from})),
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    let (status, body) = call(&state, "DELETE", &format!("/brain/folders/{from}"), None).await;
    assert_eq!(
        (status, error_of(&body)),
        (StatusCode::CONFLICT, "not_empty")
    );
    assert!(body["detail"].is_string());

    let (status, moved) = call(
        &state,
        "POST",
        &format!("/brain/folders/{from}/move-contents"),
        Some(json!({"dest_id": to})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{moved}");
    assert_eq!(moved["items"], 1);
    assert_eq!(moved["folders"], 1);

    let (status, _) = call(&state, "DELETE", &format!("/brain/folders/{from}"), None).await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let (_, tree) = call(&state, "GET", "/brain/folders", None).await;
    let subfolder = tree["folders"]
        .as_array()
        .unwrap()
        .iter()
        .find(|folder| folder["id"] == sub)
        .unwrap();
    assert_eq!(subfolder["path"], "To/Sub");

    let (status, body) = call(&state, "DELETE", "/brain/folders/99999", None).await;
    assert_eq!(
        (status, error_of(&body)),
        (StatusCode::NOT_FOUND, "not_found")
    );
    let inbox = inbox(&state).await;
    let (status, body) = call(&state, "DELETE", &format!("/brain/folders/{inbox}"), None).await;
    assert_eq!(
        (status, error_of(&body)),
        (StatusCode::FORBIDDEN, "forbidden")
    );

    let (status, body) = call(
        &state,
        "POST",
        &format!("/brain/folders/{to}/move-contents"),
        Some(json!({"dest_id": sub})),
    )
    .await;
    assert_eq!((status, error_of(&body)), (StatusCode::CONFLICT, "cycle"));
}

#[tokio::test]
async fn an_item_moves_by_its_own_route_changing_only_the_folder() {
    let state = test_state().await;
    let target = make(&state, None, "Kitchen").await;
    let note_id = note(&state, "descale the kettle").await;
    let lesson_id = lesson(&state).await;

    let (status, body) = call(
        &state,
        "PATCH",
        &format!("/owner-notes/{note_id}/folder"),
        Some(json!({"folder_id": target})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (state_after, updated_at): (String, String) =
        sqlx::query_as("SELECT state, updated_at FROM owner_notes WHERE id = ?")
            .bind(note_id)
            .fetch_one(&state.pool)
            .await
            .unwrap();
    assert_eq!(state_after, "active");
    let stored: i64 = sqlx::query_scalar("SELECT folder_id FROM owner_notes WHERE id = ?")
        .bind(note_id)
        .fetch_one(&state.pool)
        .await
        .unwrap();
    assert_eq!(stored, target);
    assert!(!updated_at.is_empty());

    let (status, _) = call(
        &state,
        "PATCH",
        &format!("/knowledge/{lesson_id}/folder"),
        Some(json!({"folder_id": target})),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let (scope, status_col, stored): (String, String, i64) =
        sqlx::query_as("SELECT scope_kind, status, folder_id FROM knowledge WHERE id = ?")
            .bind(lesson_id)
            .fetch_one(&state.pool)
            .await
            .unwrap();
    assert_eq!(
        (scope.as_str(), status_col.as_str(), stored),
        ("machine", "active", target)
    );

    for uri in [
        "/owner-notes/99999/folder".to_string(),
        "/knowledge/99999/folder".to_string(),
    ] {
        let (status, body) = call(&state, "PATCH", &uri, Some(json!({"folder_id": target}))).await;
        assert_eq!(
            (status, error_of(&body)),
            (StatusCode::NOT_FOUND, "not_found")
        );
    }
    let (status, body) = call(
        &state,
        "PATCH",
        &format!("/owner-notes/{note_id}/folder"),
        Some(json!({"folder_id": 99999})),
    )
    .await;
    assert_eq!(
        (status, error_of(&body)),
        (StatusCode::NOT_FOUND, "not_found")
    );
}

#[tokio::test]
async fn the_events_route_lists_what_was_done_to_a_folder_newest_first() {
    let state = test_state().await;
    let id = make(&state, None, "Logged").await;
    call(
        &state,
        "PATCH",
        &format!("/brain/folders/{id}"),
        Some(json!({"name": "Logged2"})),
    )
    .await;

    let (status, body) = call(&state, "GET", &format!("/brain/folders/{id}/events"), None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let events = body["events"].as_array().unwrap();
    let kinds: Vec<&str> = events.iter().map(|e| e["kind"].as_str().unwrap()).collect();
    assert_eq!(kinds, ["folder_rename", "folder_create"]);
    assert_eq!(events[0]["who"], "owner");
    assert!(events[0]["detail"].is_object());

    let (_, limited) = call(
        &state,
        "GET",
        &format!("/brain/folders/{id}/events?limit=1"),
        None,
    )
    .await;
    assert_eq!(limited["events"].as_array().unwrap().len(), 1);

    let (status, body) = call(&state, "GET", "/brain/folders/99999/events", None).await;
    assert_eq!(
        (status, error_of(&body)),
        (StatusCode::NOT_FOUND, "not_found")
    );
}

#[test]
fn the_error_codes_map_to_the_documented_statuses() {
    use crate::brain_folders::FolderErrorCode as Code;
    for (code, status) in [
        (Code::NotFound, StatusCode::NOT_FOUND),
        (Code::Forbidden, StatusCode::FORBIDDEN),
        (Code::Exists, StatusCode::CONFLICT),
        (Code::Cycle, StatusCode::CONFLICT),
        (Code::NotEmpty, StatusCode::CONFLICT),
        (Code::TooDeep, StatusCode::BAD_REQUEST),
        (Code::InvalidName, StatusCode::BAD_REQUEST),
        (Code::InvalidPath, StatusCode::BAD_REQUEST),
        (Code::TooLong, StatusCode::BAD_REQUEST),
        (Code::Internal, StatusCode::INTERNAL_SERVER_ERROR),
    ] {
        assert_eq!(super::status_of(code), status, "{code:?}");
    }
}

/// Owner only: a read-only, run-creating or sandbox scope is refused every route; Control and
/// Admin are let in (see also the table in `auth.rs`).
#[test]
fn a_non_owner_scope_reaches_none_of_the_folder_routes() {
    let routes = [
        (Method::GET, "/brain/folders"),
        (Method::POST, "/brain/folders"),
        (Method::PATCH, "/brain/folders/7"),
        (Method::DELETE, "/brain/folders/7"),
        (Method::POST, "/brain/folders/7/move-contents"),
        (Method::GET, "/brain/folders/7/events"),
        (Method::PATCH, "/owner-notes/7/folder"),
        (Method::PATCH, "/knowledge/7/folder"),
    ];
    let refused = [
        Scope::Run(1),
        Scope::TeamRun("t".to_owned()),
        Scope::Assistant,
        Scope::ApiToken(ApiTokenLevel::ReadOnly),
        Scope::ApiToken(ApiTokenLevel::RunCreating),
    ];
    for (method, path) in &routes {
        for scope in &refused {
            assert!(
                !permits(scope, method, path),
                "{scope:?} reached {method} {path}"
            );
        }
        assert!(
            permits(&Scope::Control, method, path),
            "Control: {method} {path}"
        );
        assert!(
            permits(&Scope::ApiToken(ApiTokenLevel::Admin), method, path),
            "Admin: {method} {path}"
        );
    }
}
