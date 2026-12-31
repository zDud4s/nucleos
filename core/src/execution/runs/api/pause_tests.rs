//! A paused project (`governance::project_pause`) refuses run creation at the `create_run_inner`
//! choke point and writes nothing; a person's `POST /runs` is held queued instead.

use super::*;
use crate::execution::runs::testkit::test_state_with_runner;
use axum::Router;
use axum::body::Body;
use axum::http::Request;
use axum::routing::post;
use tower::ServiceExt;

async fn state() -> AppState {
    test_state_with_runner(None, crate::state::DEFAULT_RUN_TIMEOUT)
        .await
        .0
}

async fn runs_of(pool: &sqlx::SqlitePool, project: &str) -> i64 {
    sqlx::query_scalar("SELECT COUNT(*) FROM runs WHERE project_id = ?")
        .bind(project)
        .fetch_one(pool)
        .await
        .unwrap()
}

#[tokio::test]
async fn create_run_is_refused_with_paused_for_a_paused_project_and_writes_no_row() {
    let state = state().await;
    crate::governance::project_pause::set_paused(&state.pool, "proj-paused", None)
        .await
        .unwrap();

    let refused = crate::execution::runs::create_run_inner(
        &state,
        "work".into(),
        Some("proj-paused".into()),
        None,
        "shadow",
        false,
    )
    .await;

    assert!(
        matches!(refused, Err(CreateRunError::Paused)),
        "{refused:?}"
    );
    assert_eq!(runs_of(&state.pool, "proj-paused").await, 0);
}

#[tokio::test]
async fn another_project_is_not_affected() {
    let state = state().await;
    crate::governance::project_pause::set_paused(&state.pool, "proj-paused", None)
        .await
        .unwrap();

    let started = crate::execution::runs::create_run_inner(
        &state,
        "work".into(),
        Some("proj-other".into()),
        None,
        "shadow",
        false,
    )
    .await;

    assert!(
        !matches!(started, Err(CreateRunError::Paused)),
        "{started:?}"
    );
}

#[tokio::test]
async fn a_persons_post_runs_is_queued_while_paused() {
    let state = state().await;
    crate::governance::project_pause::set_paused(&state.pool, "proj-paused", None)
        .await
        .unwrap();
    let pool = state.pool.clone();
    let app = Router::new()
        .route("/runs", post(create_run_route))
        .with_state(state);

    let response = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/runs")
                .header("content-type", "application/json")
                .body(Body::from(
                    serde_json::json!({"prompt": "work", "project_id": "proj-paused"}).to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    let text = String::from_utf8_lossy(&bytes);

    assert_eq!(status, StatusCode::OK, "{text}");
    let body: serde_json::Value = serde_json::from_str(&text).unwrap();
    assert_eq!(body["queued"], true, "{text}");
    assert!(body["reason"].as_str().unwrap().contains("project_paused"));
    let queued: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM runs WHERE status = 'queued'")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(queued, 1);
}

/// A real error stays a refusal, and answers as `{error, code}` rather than plain text.
#[tokio::test]
async fn a_refused_post_runs_answers_json() {
    let app = Router::new()
        .route("/runs", post(create_run_route))
        .with_state(state().await);

    let response = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/runs")
                .header("content-type", "application/json")
                .body(Body::from(
                    serde_json::json!({"prompt": "work", "account_choice": "sideways"}).to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(body["code"], "unprocessable", "{body}");
    assert!(body["error"].as_str().unwrap().contains("account_choice"));
}
