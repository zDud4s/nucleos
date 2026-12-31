//! A non-2xx answer reaches the caller as its status and body, and a queued run says so.

use super::{CreatedRun, DaemonClient, RunExtras};
use crate::governance::autopilot::{Mode, ProjectSummary};

/// A daemon with one active project whose `POST /runs` answers `status` and `body`, and which
/// refuses every other route with a bare 404.
async fn runs_daemon(status: axum::http::StatusCode, body: &'static str) -> String {
    let roster = serde_json::to_string(&[ProjectSummary {
        project_id: "live-project".into(),
        mode: Mode::Active,
        project_root: Some("C:/projects/live".into()),
        pending: 0,
        classes_ready: 0,
        classes_total: 0,
        withheld_classes_ready: 0,
        promotable: false,
        open_review_items: 0,
        open_proposals: 0,
        open_shadow_decisions: 0,
        wip_limit: None,
        queue_full: false,
        last_gate: None,
        last_gate_at: None,
        remote: None,
    }])
    .unwrap();
    let app = axum::Router::new()
        .route(
            "/projects",
            axum::routing::get(move || async move { roster }),
        )
        .route(
            "/runs",
            axum::routing::post(move || async move { (status, body) }),
        )
        .fallback(|| async { axum::http::StatusCode::NOT_FOUND });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    format!("http://{address}")
}

async fn create(url: String) -> Result<CreatedRun, String> {
    DaemonClient::new(url, "test-token".to_string())
        .create_run_in_session("live-project", "do it", None, RunExtras::default())
        .await
}

#[tokio::test]
async fn a_refused_create_run_says_the_status_and_the_body() {
    let url = runs_daemon(
        axum::http::StatusCode::CONFLICT,
        "no free slot: the house limit is reached",
    )
    .await;

    let refusal = create(url).await.expect_err("a 409 is not a run");

    assert!(refusal.contains("409"), "said {refusal:?}");
    assert!(refusal.contains("house limit"), "said {refusal:?}");
    assert!(!refusal.contains("decoding"), "said {refusal:?}");
}

#[tokio::test]
async fn a_queued_create_run_carries_its_reason() {
    let url = runs_daemon(
        axum::http::StatusCode::OK,
        r#"{"id":5,"queued":true,"reason":"house_limit"}"#,
    )
    .await;

    let created = create(url).await.expect("a queued run is not a refusal");

    assert_eq!(
        created,
        CreatedRun {
            id: 5,
            queued: true,
            reason: Some("house_limit".to_string()),
        }
    );
}

#[tokio::test]
async fn a_bodyless_refusal_of_a_read_or_a_cancel_is_an_error() {
    let url = runs_daemon(axum::http::StatusCode::OK, "{}").await;
    let client = DaemonClient::new(url, "test-token".to_string());

    let read = client.get_run(9).await.expect_err("a 404 is not a run");
    let cancel = client
        .cancel_run(9)
        .await
        .expect_err("a 404 is not a cancellation");

    assert!(read.contains("404"), "said {read:?}");
    assert!(cancel.contains("404"), "said {cancel:?}");
}
