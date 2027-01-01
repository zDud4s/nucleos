//! The order of a verb and the navigations held around it (criteria 29 and 29a), through the route
//! and a fake sidecar.

use super::*;
use std::sync::Arc;

use serde_json::Value;

use crate::storage::TempDb;

use fake_sidecar::{Fails, Log, sidecar};

/// The fake sidecar lives in its own test module so that the route scan in [`crate::auth`]
/// (`every_route_prefix_is_classified_for_remote_devices`) stops reading this file here: its
/// `/owner/...` and `/act` routes are a fake sidecar's, not daemon routes to classify.
#[cfg(test)]
mod fake_sidecar {
    use std::collections::VecDeque;
    use std::sync::{Arc, Mutex};

    use axum::Json;
    use axum::http::StatusCode;
    use axum::response::IntoResponse;
    use serde_json::{Value, json};

    pub(super) type Log = Arc<Mutex<Vec<String>>>;

    #[derive(Default, Clone, Copy)]
    pub(super) struct Fails {
        pub(super) act: bool,
        pub(super) answer: bool,
    }

    /// A sidecar that hands out one batch of held navigations per listing and writes down every
    /// call.
    pub(super) async fn sidecar(batches: Vec<Value>, fails: Fails) -> (String, Log) {
        use axum::routing::post;

        let log: Log = Arc::default();
        let batches = Arc::new(Mutex::new(VecDeque::from(batches)));
        let (listed, answered, acted) = (log.clone(), log.clone(), log.clone());
        let app = axum::Router::new()
            .route(
                "/owner/navigations",
                post(move || {
                    listed.lock().unwrap().push("list".into());
                    let batch = batches.lock().unwrap().pop_front();
                    async move { Json(batch.unwrap_or_else(|| json!([]))) }
                }),
            )
            .route(
                "/owner/navigation/answer",
                post(move |Json(body): Json<Value>| {
                    answered.lock().unwrap().push(format!(
                        "answer {} {}",
                        body["id"].as_str().unwrap_or_default(),
                        body["allow"]
                    ));
                    async move {
                        if fails.answer {
                            StatusCode::NOT_FOUND
                        } else {
                            StatusCode::NO_CONTENT
                        }
                    }
                }),
            )
            .route("/owner/sites", post(|| async { StatusCode::NO_CONTENT }))
            .route(
                "/act",
                post(move || {
                    acted.lock().unwrap().push("act".into());
                    async move {
                        if fails.act {
                            (StatusCode::INTERNAL_SERVER_ERROR, "boom").into_response()
                        } else {
                            Json(json!({ "outcome": "done" })).into_response()
                        }
                    }
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap().to_string();
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        (address, log)
    }
}

pub(in crate::browser) fn state_with(db: &TempDb, address: &str) -> AppState {
    AppState {
        startup_config: Default::default(),
        token: crate::auth::Token("test-token".into()),
        pool: db.pool.clone(),
        channels: Default::default(),
        runner: Arc::new(crate::execution::runner::FakeCommandRunner::default()),
        triage_runner: None,
        local_triage_disabled: None,
        utility_model: None,
        assistants: Arc::new(crate::assistants::NoAssistants),
        run_handles: Default::default(),
        run_messages: Default::default(),
        run_tails: Default::default(),
        fleet: Default::default(),
        turns: Default::default(),
        files_root: None,
        files_trash: None,
        workflow_library: None,
        machine_config_root: None,
        secrets: Arc::new(crate::secrets::InMemorySecrets::default()),
        email: Arc::new(crate::state::EmailRuntime::default()),
        voice: Arc::new(crate::integrations::voice::VoiceRuntime::default()),
        browser: Arc::new(crate::browser::BrowserRuntime {
            enabled: true,
            client: crate::browser_client::BrowserClient::new(address, "tok".into()),
            modes: Default::default(),
            seats: Default::default(),
            embedded: Default::default(),
            embedded_forced: Default::default(),
        }),
        github: Arc::new(crate::integrations::github::GithubRuntime::default()),
        web: Arc::new(crate::integrations::web::WebRuntime::disabled()),
        quota: Arc::new(crate::quota::QuotaRuntime::disabled()),
        judge: Arc::new(crate::judge::JudgeRuntime::disabled()),
        calendar: Arc::new(crate::integrations::calendar::CalendarRuntime::default()),
        council: Arc::new(crate::council::CouncilRuntime::default()),
        progress_timeout: crate::state::DEFAULT_PROGRESS_TIMEOUT,
        run_timeout: crate::state::DEFAULT_RUN_TIMEOUT,
    }
}

/// Tab `t1`, lent to a live conversation and already leased to it, and a run of that conversation.
/// Nobody is watching the tab.
async fn leased(batches: Vec<Value>, fails: Fails) -> (TempDb, AppState, i64, Log) {
    let db = TempDb::new().await;
    let (address, log) = sidecar(batches, fails).await;
    let state = state_with(&db, &address);
    let chat = crate::chats::create_on(
        &db.pool,
        crate::chats::Brain::Cloud,
        None,
        crate::chats::PermissionMode::Auto,
    )
    .await
    .unwrap();
    let run: i64 = sqlx::query_scalar(
        "INSERT INTO runs (prompt, status, mode, chat_id, created_at)
         VALUES ('p', 'running', 'worktree', ?, '2026-01-01T00:00:00Z') RETURNING id",
    )
    .bind(&chat)
    .fetch_one(&db.pool)
    .await
    .unwrap();

    let registry = &state.browser.embedded;
    registry
        .bind_tab(
            "t1",
            "p",
            Holder::Chat(chat.clone()),
            "T1",
            "https://example.com/a",
        )
        .unwrap();
    let caller = Caller::Chat { chat_id: chat };
    let _ = registry.claim_tab("t1", &caller);
    assert!(registry.finish_attach("t1", &caller, "s1", "http://127.0.0.1:1", "example.com"));
    (db, state, run, log)
}

fn held_at(id: &str, site: &str) -> Value {
    json!([{ "id": id, "url": format!("https://{site}/p?secret=1"), "site": site }])
}

async fn click(state: &AppState, run: i64) -> (StatusCode, Value) {
    let response = post_tab_act(
        State(state.clone()),
        axum::Extension(Scope::Run(run)),
        UrlPath("t1".into()),
        Json(ActBody {
            kind: "click".into(),
            element_ref: "e1".into(),
            text: String::new(),
            filename: String::new(),
        }),
    )
    .await;
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    (status, serde_json::from_slice(&bytes).unwrap_or_default())
}

#[tokio::test]
async fn a_navigation_held_before_the_act_is_listed_first_and_decided_after() {
    let (db, state, run, log) = leased(vec![held_at("n1", "other.org")], Fails::default()).await;

    let (status, value) = click(&state, run).await;

    assert_eq!(status, StatusCode::OK, "{value}");
    assert_eq!(value["outcome"], "done");
    assert_eq!(value["stopped"][0]["consequence"], "site_pending");
    assert_eq!(value["stopped"][0]["attribution"], "previous-act");
    assert_eq!(value["stopped"][0]["url"], "https://other.org/p");
    assert_eq!(
        *log.lock().unwrap(),
        ["list", "act", "list", "answer n1 false"]
    );
    db.close().await;
}

#[tokio::test]
async fn a_failed_verb_still_decides_what_was_held_before_and_during_it() {
    let batches = vec![held_at("n1", "other.org"), held_at("n2", "third.org")];
    let fails = Fails {
        act: true,
        ..Fails::default()
    };
    let (db, state, run, log) = leased(batches, fails).await;

    let (status, value) = click(&state, run).await;

    assert_ne!(status, StatusCode::OK, "{value}");
    assert_eq!(
        *log.lock().unwrap(),
        ["list", "act", "list", "answer n1 false", "answer n2 false"]
    );
    db.close().await;
}

#[tokio::test]
async fn an_approval_the_sidecar_does_not_accept_refuses_the_act() {
    let batches = vec![json!([]), held_at("n1", "other.org")];
    let fails = Fails {
        answer: true,
        ..Fails::default()
    };
    let (db, state, run, log) = leased(batches, fails).await;
    assert!(state.browser.embedded.authorize_site("t1", "other.org"));

    let (status, value) = click(&state, run).await;

    assert_eq!(status, StatusCode::OK, "{value}");
    assert_eq!(value["outcome"], "refused");
    assert_eq!(value["refusal"]["consequence"], "site_denied");
    assert_eq!(
        *log.lock().unwrap(),
        ["list", "act", "list", "answer n1 true"]
    );
    db.close().await;
}

/// The route never gets this far without a binding, so the case is asked of the deciding step.
#[tokio::test]
async fn a_navigation_with_no_holder_is_refused() {
    let db = TempDb::new().await;
    let (address, log) = sidecar(Vec::new(), Fails::default()).await;
    let state = state_with(&db, &address);
    let held = vec![SuspendedNavigation {
        id: "n1".into(),
        session_id: "s1".into(),
        url: "https://other.org/p".into(),
        site: "other.org".into(),
    }];

    let decided = decide_navigations(&state, "t1", "s1", held, false).await;

    assert_eq!(decided[0].verdict, Verdict::Denied);
    assert_eq!(*log.lock().unwrap(), ["answer n1 false"]);
    db.close().await;
}
