//! `POST /runs` with `phase`, `engine` and `parent_run_id`: the launch route, the tags and the
//! fleet edge.

use super::*;
use crate::engines::choice::{EngineSpec, RoleMap};
use crate::execution::runs::testkit::test_state_with_runner;
use crate::models::route_advice::RunnerKind;
use axum::Router;
use axum::body::Body;
use axum::http::Request;
use axum::routing::post;
use tower::ServiceExt;

fn app(state: AppState) -> Router {
    Router::new()
        .route("/runs", post(create_run_route))
        .with_state(state)
}

async fn post_json(app: &Router, body: serde_json::Value) -> (StatusCode, String) {
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/runs")
                .header("content-type", "application/json")
                .body(Body::from(body.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    (status, String::from_utf8_lossy(&bytes).into_owned())
}

async fn created_id(app: &Router, body: serde_json::Value) -> i64 {
    let (status, text) = post_json(app, body).await;
    assert_eq!(status, StatusCode::OK, "{text}");
    serde_json::from_str::<serde_json::Value>(&text).unwrap()["id"]
        .as_i64()
        .unwrap()
}

async fn state() -> AppState {
    test_state_with_runner(None, crate::state::DEFAULT_RUN_TIMEOUT)
        .await
        .0
}

fn short(text: &str) -> EngineSpec {
    EngineSpec::Short(text.to_owned())
}

#[tokio::test]
async fn create_run_accepts_phase_engine_and_parent() {
    let state = state().await;
    let pool = state.pool.clone();
    let app = app(state);
    let parent = created_id(&app, serde_json::json!({"prompt": "parent"})).await;
    let child = created_id(
        &app,
        serde_json::json!({
            "prompt": "child",
            "phase": "plan",
            "engine": "claude",
            "parent_run_id": parent,
        }),
    )
    .await;
    let (phase, recorded_parent): (Option<String>, Option<i64>) =
        sqlx::query_as("SELECT phase, parent_run_id FROM runs WHERE id = ?")
            .bind(child)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(phase.as_deref(), Some("plan"));
    assert_eq!(recorded_parent, Some(parent));
}

#[tokio::test]
async fn an_unknown_phase_is_a_400() {
    let app = app(state().await);
    let (status, text) = post_json(&app, serde_json::json!({"prompt": "p", "phase": "nope"})).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(text.contains("plan") && text.contains("refactor"), "{text}");
    let (status, _) = post_json(
        &app,
        serde_json::json!({"prompt": "p", "engine": "no-such-engine"}),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
}

#[test]
fn a_read_only_phase_run_gets_the_read_only_role() {
    let project = RoleMap::default();
    let pin_sandbox = |phase: &str, engine: &str| {
        phase_launch(Some(phase), Some(&short(engine)), &project)
            .unwrap()
            .unwrap()
            .pin
            .unwrap()
            .sandbox
    };
    for phase in ["plan", "review"] {
        assert_eq!(pin_sandbox(phase, "codex"), Some("read-only"), "{phase}");
    }
    // A phase that writes (rescue writes its handoff) names the workspace-write sandbox rather than
    // the user's own Codex config.
    for phase in ["execute", "rescue"] {
        assert_eq!(
            pin_sandbox(phase, "codex"),
            Some("workspace-write"),
            "{phase}"
        );
    }
}

#[test]
fn a_phase_run_engine_is_a_hard_pin() {
    let project = RoleMap::default();
    let route = phase_launch(Some("execute"), Some(&short("codex/some-model")), &project)
        .unwrap()
        .unwrap();
    assert_eq!(route.restrict_runners, Some(vec![RunnerKind::Codex]));
    let pin = route.pin.unwrap();
    assert_eq!(pin.runner, RunnerKind::Codex);
    assert_eq!(pin.model.as_deref(), Some("some-model"));

    // Neither a phase nor an engine: no route at all. A phase the project names nothing for: the
    // default route.
    assert_eq!(phase_launch(None, None, &project).unwrap(), None);
    assert_eq!(
        phase_launch(Some("plan"), None, &project).unwrap(),
        Some(NodeLaunchRoute::default())
    );

    // The project's phase pick applies when the request names no engine, and the request wins.
    let mut project = RoleMap::default();
    project.phases.insert("review".to_owned(), short("codex"));
    let from_project = phase_launch(Some("review"), None, &project)
        .unwrap()
        .unwrap();
    assert_eq!(from_project.restrict_runners, Some(vec![RunnerKind::Codex]));
    let overridden = phase_launch(Some("review"), Some(&short("claude")), &project)
        .unwrap()
        .unwrap();
    assert_eq!(overridden.restrict_runners, Some(vec![RunnerKind::Claude]));
}

#[tokio::test]
async fn a_phase_run_records_its_phase_and_parent() {
    // The Fleet edge built from `runs.parent_run_id` lives in nucleos-app; here the row is checked.
    let state = state().await;
    let pool = state.pool.clone();
    let app = app(state);
    let parent = created_id(&app, serde_json::json!({"prompt": "caller"})).await;
    let child = created_id(
        &app,
        serde_json::json!({"prompt": "phase", "phase": "review", "parent_run_id": parent}),
    )
    .await;
    let (phase, parent_id) = sqlx::query_as::<_, (Option<String>, Option<i64>)>(
        "SELECT phase, parent_run_id FROM runs WHERE id = ?",
    )
    .bind(child)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(phase.as_deref(), Some("review"));
    assert_eq!(parent_id, Some(parent));
}

#[tokio::test]
async fn a_phase_run_is_born_with_its_phase() {
    // `create_run` alone, no route and no tag call: the phase wall reads the column on the run's
    // first tool call, so the INSERT itself has to carry it.
    let state = state().await;
    let pool = state.pool.clone();
    let req: CreateRunRequest =
        serde_json::from_value(serde_json::json!({"prompt": "plan it", "phase": "plan"})).unwrap();
    let created = create_run(State(state), Json(req)).await.unwrap();
    let phase = sqlx::query_scalar::<_, Option<String>>("SELECT phase FROM runs WHERE id = ?")
        .bind(created.0.id)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(phase.as_deref(), Some("plan"));
}

#[tokio::test]
async fn a_phase_run_stores_the_role_block_and_a_plain_run_does_not() {
    let state = state().await;
    let pool = state.pool.clone();
    let app = app(state);
    let phase_run = created_id(
        &app,
        serde_json::json!({"prompt": "Judge this diff.", "phase": "review"}),
    )
    .await;
    let plain_run = created_id(&app, serde_json::json!({"prompt": "Judge this diff."})).await;
    let prompt_of = |id: i64| {
        let pool = pool.clone();
        async move {
            sqlx::query_scalar::<_, String>("SELECT prompt FROM runs WHERE id = ?")
                .bind(id)
                .fetch_one(&pool)
                .await
                .unwrap()
        }
    };
    let phase_prompt = prompt_of(phase_run).await;
    assert!(
        phase_prompt.starts_with(crate::phase_prompt::PHASE_MARKER),
        "{phase_prompt}"
    );
    assert!(
        phase_prompt.contains("Role: review phase"),
        "{phase_prompt}"
    );
    assert!(phase_prompt.ends_with("Judge this diff."), "{phase_prompt}");
    assert_eq!(prompt_of(plain_run).await, "Judge this diff.");
}
