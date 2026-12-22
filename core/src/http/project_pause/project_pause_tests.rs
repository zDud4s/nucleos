//! The pause switch end to end: what it cuts, what it leaves, and the three routes.

use axum::body::Body;
use axum::http::{Request, StatusCode};
use tower::ServiceExt;

use super::super::build_router;
use super::super::tests::test_state;
use crate::state::AppState;

async fn register(state: &AppState, id: &str) {
    sqlx::query(
        "INSERT INTO autopilot_state (project_id, mode, project_root, integration_branch) \
         VALUES (?, 'off', 'C:/nowhere', 'main')",
    )
    .bind(id)
    .execute(&state.pool)
    .await
    .unwrap();
}

async fn running_run(state: &AppState, project: &str) -> i64 {
    sqlx::query(
        "INSERT INTO runs (project_id, prompt, status, created_at) VALUES (?, 'p', 'running', ?)",
    )
    .bind(project)
    .bind(chrono::Utc::now().to_rfc3339())
    .execute(&state.pool)
    .await
    .unwrap()
    .last_insert_rowid()
}

async fn status_of(state: &AppState, run: i64) -> String {
    sqlx::query_scalar("SELECT status FROM runs WHERE id = ?")
        .bind(run)
        .fetch_one(&state.pool)
        .await
        .unwrap()
}

async fn running_unit(state: &AppState, project: &str) -> i64 {
    let now = chrono::Utc::now().to_rfc3339();
    crate::verify::runs::record(
        &state.pool,
        &crate::verify::runs::Row {
            project_id: Some(project),
            worktree: "C:/nowhere",
            sha: None,
            scope: "unit",
            origin: "verify",
            origin_id: None,
            ordinal: None,
            requested_by: "test",
            group_name: None,
            kind: None,
            argv: "[]",
            fingerprint: None,
            status: "running",
            exit_code: None,
            duration_ms: 0,
            started_at: &now,
            finished_at: &now,
            output_tail: None,
        },
    )
    .await
    .unwrap()
}

async fn call(
    app: &axum::Router,
    method: &str,
    uri: &str,
    body: Option<&str>,
) -> (StatusCode, serde_json::Value) {
    let mut request = Request::builder()
        .method(method)
        .uri(uri)
        .header("Authorization", "Bearer test-token");
    let body = match body {
        Some(text) => {
            request = request.header("content-type", "application/json");
            Body::from(text.to_owned())
        }
        None => Body::empty(),
    };
    let response = app
        .clone()
        .oneshot(request.body(body).unwrap())
        .await
        .unwrap();
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(serde_json::Value::Null),
    )
}

#[tokio::test]
async fn pause_cuts_the_projects_run_and_leaves_another_projects_alone() {
    let state = test_state().await;
    let mine = running_run(&state, "p1").await;
    let theirs = running_run(&state, "p2").await;
    let applied = crate::governance::project_pause::apply(&state, "p1", Some("holiday"))
        .await
        .unwrap();
    assert_eq!(applied.cut_runs, vec![mine]);
    assert_eq!(status_of(&state, mine).await, "interrupted");
    assert_eq!(status_of(&state, theirs).await, "running");
    assert!(
        crate::governance::project_pause::project_paused(&state.pool, "p1")
            .await
            .unwrap()
    );
}

#[tokio::test]
async fn the_cut_run_is_marked_before_it_is_interrupted() {
    let state = test_state().await;
    let run = running_run(&state, "p1").await;
    sqlx::query(
        "INSERT INTO work_nodes (id, root_id, depth, kind, title, goal, status, run_id, \
                                 handoff_path, created_at, updated_at) \
         VALUES ('n1', 'n1', 1, 'orchestrator', 't', 'g', 'running', ?, 'C:/h.md', 'x', 'x')",
    )
    .bind(run.to_string())
    .execute(&state.pool)
    .await
    .unwrap();
    crate::governance::project_pause::apply(&state, "p1", None)
        .await
        .unwrap();
    let marked: String = sqlx::query_scalar(
        "SELECT created_at FROM tree_transitions WHERE node_id = 'n1' AND transition = 'pause_cut'",
    )
    .fetch_one(&state.pool)
    .await
    .unwrap();
    let ended: String = sqlx::query_scalar("SELECT completed_at FROM runs WHERE id = ?")
        .bind(run)
        .fetch_one(&state.pool)
        .await
        .unwrap();
    assert!(
        marked <= ended,
        "marked {marked} after the run ended {ended}"
    );
    assert_eq!(status_of(&state, run).await, "interrupted");
}

#[tokio::test]
async fn a_running_verify_unit_goes_back_to_queued() {
    let state = test_state().await;
    let mine = running_unit(&state, "p1").await;
    let theirs = running_unit(&state, "p2").await;
    let applied = crate::governance::project_pause::apply(&state, "p1", None)
        .await
        .unwrap();
    assert_eq!(applied.requeued_verify, vec![mine]);
    let status = |id: i64| {
        let pool = state.pool.clone();
        async move {
            sqlx::query_scalar::<_, String>("SELECT status FROM verify_runs WHERE id = ?")
                .bind(id)
                .fetch_one(&pool)
                .await
                .unwrap()
        }
    };
    assert_eq!(status(mine).await, "queued");
    assert_eq!(status(theirs).await, "running");
}

#[tokio::test]
async fn pausing_twice_cuts_nothing_the_second_time() {
    let state = test_state().await;
    let run = running_run(&state, "p1").await;
    let first = crate::governance::project_pause::apply(&state, "p1", None)
        .await
        .unwrap();
    let second = crate::governance::project_pause::apply(&state, "p1", Some("again"))
        .await
        .unwrap();
    assert_eq!(first.cut_runs, vec![run]);
    assert!(second.cut_runs.is_empty() && second.requeued_verify.is_empty());
    assert_eq!(
        crate::governance::project_pause::list_paused(&state.pool)
            .await
            .unwrap()
            .len(),
        1
    );
}

#[tokio::test]
async fn pause_list_and_unpause_through_the_router() {
    let state = test_state().await;
    register(&state, "p1").await;
    let run = running_run(&state, "p1").await;
    let app = build_router(state.clone());

    let (status, body) = call(&app, "POST", "/projects/nope/pause", None).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");

    let (status, body) = call(
        &app,
        "POST",
        "/projects/p1/pause",
        Some(r#"{"reason":"away"}"#),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["paused"], true);
    assert_eq!(body["cut_runs"], serde_json::json!([run]));
    assert_eq!(body["requeued_verify"], serde_json::json!([]));

    let (status, body) = call(&app, "GET", "/projects/paused", None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body[0]["project_id"], "p1");
    assert_eq!(body[0]["reason"], "away");

    let (status, body) = call(&app, "POST", "/projects/p1/unpause", None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        body,
        serde_json::json!({ "project_id": "p1", "paused": false })
    );

    let (_, body) = call(&app, "GET", "/projects/paused", None).await;
    assert_eq!(body, serde_json::json!([]));
}

#[tokio::test]
async fn pause_without_a_body_is_accepted() {
    let state = test_state().await;
    register(&state, "p1").await;
    let app = build_router(state);
    let (status, body) = call(&app, "POST", "/projects/p1/pause", None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
}
