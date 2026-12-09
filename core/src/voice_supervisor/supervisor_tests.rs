//! Tests of the supervisor loop: origin=voice on a real `POST /runs`, the session token's
//! rotation and revocation, and the turn engine against a fake daemon on loopback.

use std::sync::{Arc, Mutex};

use axum::Json;
use axum::Router;
use axum::extract::{Path, State as AxState};
use axum::http::{HeaderMap, StatusCode};
use axum::routing::{get, post};
use serde_json::{Value, json};

use super::live_state::{Focus, Intent, LiveState, WorkingRow};
use super::prompt;
use super::router::{ModelOutput, RoutePolicy, RouterUnavailable, TargetRef};
use super::supervisor::{
    self, DEGRADED_NOTICE, DaemonClient, SessionMemo, TurnContext, TurnInput, run_turn,
};
use super::token;

async fn serve(app: Router) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    format!("http://{addr}")
}

#[tokio::test]
async fn a_supervisor_call_is_recorded_with_origin_voice() {
    let (state, _runner) = crate::execution::runs::testkit::test_state_with_runner(
        None,
        crate::state::DEFAULT_RUN_TIMEOUT,
    )
    .await;
    let pool = state.pool.clone();
    let app = Router::new()
        .route("/runs", post(crate::execution::runs::api::create_run_route))
        .with_state(state);
    let client = DaemonClient::new(serve(app).await, "api:unused.secret");

    let reply = client
        .post("/runs", &json!({ "prompt": "say hello", "phase": "plan" }))
        .await
        .unwrap();
    assert!(reply.ok(), "{reply:?}");
    let id = reply.body["id"].as_i64().unwrap();

    let origin: Option<String> = sqlx::query_scalar("SELECT origin FROM runs WHERE id = ?")
        .bind(id)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(origin.as_deref(), Some("voice"));
    let calls = client.calls();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].path, "/runs");
    assert_eq!(calls[0].origin, "voice");
}

async fn token_rows(pool: &sqlx::SqlitePool) -> Vec<(String, String)> {
    sqlx::query_as("SELECT name, access_level FROM api_tokens WHERE name LIKE 'voice-session-%'")
        .fetch_all(pool)
        .await
        .unwrap()
}

#[tokio::test]
async fn the_session_token_is_admin_rotated_on_enter_and_revoked_on_leave() {
    let pool = crate::testdb::fresh_pool().await;

    let first = token::mint(&pool).await.unwrap();
    assert!(first.bearer().starts_with(&format!("api:{}.", first.name)));
    assert!(!format!("{first:?}").contains(first.bearer()));
    let rows = token_rows(&pool).await;
    assert_eq!(rows, vec![(first.name.clone(), "admin".to_string())]);

    let second = token::mint(&pool).await.unwrap();
    assert_ne!(first.name, second.name);
    assert_eq!(
        token_rows(&pool).await,
        vec![(second.name.clone(), "admin".to_string())]
    );

    assert!(token::revoke(&pool, &second.name).await.unwrap());
    assert!(token_rows(&pool).await.is_empty());
}

#[tokio::test]
async fn leaving_voice_mode_revokes_the_token() {
    let pool = crate::testdb::fresh_pool().await;
    let session = supervisor::enter(&pool, "http://127.0.0.1:9")
        .await
        .unwrap();
    assert_eq!(supervisor::current_session_id().await, Some(session));
    assert_eq!(token_rows(&pool).await.len(), 1);

    assert!(supervisor::leave(&pool).await.unwrap());
    assert!(token_rows(&pool).await.is_empty());
    assert_eq!(supervisor::current_session_id().await, None);
}

/// A fake daemon: answers the routes the supervisor calls and records every hit.
#[derive(Clone, Default)]
struct Fake {
    hits: Arc<Mutex<Vec<(String, Value)>>>,
    plan: Arc<Mutex<String>>,
    proposals: Arc<Mutex<Value>>,
}

impl Fake {
    fn hit(&self, path: impl Into<String>, body: Value) {
        self.hits.lock().unwrap().push((path.into(), body));
    }
    fn paths(&self) -> Vec<String> {
        self.hits
            .lock()
            .unwrap()
            .iter()
            .map(|(p, _)| p.clone())
            .collect()
    }
    fn said(&self) -> Vec<String> {
        self.hits
            .lock()
            .unwrap()
            .iter()
            .filter(|(p, _)| p == "/voice/turns/synthetic")
            .map(|(_, b)| b["text"].as_str().unwrap().to_string())
            .collect()
    }
}

async fn fake_daemon(fake: Fake) -> String {
    let app = Router::new()
        .route(
            "/voice/turns/synthetic",
            post(|AxState(f): AxState<Fake>, headers: HeaderMap, Json(b): Json<Value>| async move {
                assert_eq!(headers["x-nucleos-origin"], "voice");
                f.hit("/voice/turns/synthetic", b);
                Json(json!({ "turn_id": 7 }))
            }),
        )
        .route(
            "/runs",
            post(|AxState(f): AxState<Fake>, Json(b): Json<Value>| async move {
                f.hit("/runs", b);
                Json(json!({ "id": 1 }))
            }),
        )
        .route(
            "/runs/{id}",
            get(|AxState(f): AxState<Fake>| async move {
                let plan = f.plan.lock().unwrap().clone();
                Json(json!({ "status": "completed", "stdout": plan }))
            }),
        )
        .route(
            "/runs/{id}/message",
            post(|AxState(f): AxState<Fake>, Path(id): Path<String>, Json(b): Json<Value>| async move {
                f.hit(format!("/runs/{id}/message"), b);
                (StatusCode::CONFLICT, Json(json!({ "error": "run is not steerable" })))
            }),
        )
        .route(
            "/jobs",
            post(|AxState(f): AxState<Fake>, Json(b): Json<Value>| async move {
                f.hit("/jobs", b);
                Json(json!({ "id": 2 }))
            }),
        )
        .route(
            "/proposals",
            get(|AxState(f): AxState<Fake>| async move {
                f.hit("/proposals", Value::Null);
                Json(f.proposals.lock().unwrap().clone())
            }),
        )
        .route(
            "/proposals/{id}/approve",
            post(|AxState(f): AxState<Fake>, Path(id): Path<String>, Json(b): Json<Value>| async move {
                f.hit(format!("/proposals/{id}/approve"), b);
                Json(json!({ "ok": true }))
            }),
        )
        .with_state(fake);
    serve(app).await
}

fn words() -> Vec<String> {
    vec!["sim".to_string()]
}

fn ctx<'a>(confirm: &'a [String]) -> TurnContext<'a> {
    TurnContext {
        hot_block: "- create_run: POST /runs\n",
        confirm_words: confirm,
        policy: RoutePolicy { threshold: 0.5 },
    }
}

fn working() -> LiveState {
    LiveState::build(
        vec![WorkingRow {
            id: "41".into(),
            label: "fix the build".into(),
        }],
        Focus::default(),
        Vec::new(),
    )
}

fn input(sentence: &str, router: Result<ModelOutput, RouterUnavailable>) -> TurnInput {
    TurnInput {
        sentence: sentence.into(),
        state: working(),
        router,
    }
}

fn model(intent: Intent, targets: Vec<TargetRef>) -> Result<ModelOutput, RouterUnavailable> {
    Ok(ModelOutput {
        intent,
        targets,
        confidence: 0.95,
    })
}

#[tokio::test]
async fn degradation_is_spoken_once() {
    let fake = Fake::default();
    let client = DaemonClient::new(fake_daemon(fake.clone()).await, "t");
    let words = words();
    let mut memo = SessionMemo::default();

    let first = run_turn(
        &client,
        &mut memo,
        &ctx(&words),
        input("hello", Err(RouterUnavailable)),
    )
    .await;
    let second = run_turn(
        &client,
        &mut memo,
        &ctx(&words),
        input("again", Err(RouterUnavailable)),
    )
    .await;

    assert!(first.to_focused_chat && second.to_focused_chat);
    assert_eq!(fake.said(), vec![DEGRADED_NOTICE.to_string()]);
}

#[tokio::test]
async fn steer_posts_the_raw_sentence_once_and_reads_the_refusal() {
    let fake = Fake::default();
    let client = DaemonClient::new(fake_daemon(fake.clone()).await, "t");
    let words = words();
    let mut memo = SessionMemo::default();

    run_turn(
        &client,
        &mut memo,
        &ctx(&words),
        input(
            "also update the changelog",
            model(Intent::Steer, vec![TargetRef::Row(1)]),
        ),
    )
    .await;

    let hits = fake.hits.lock().unwrap().clone();
    let steers: Vec<_> = hits
        .iter()
        .filter(|(p, _)| p == "/runs/41/message")
        .collect();
    assert_eq!(steers.len(), 1, "no retry");
    assert_eq!(
        steers[0].1,
        json!({ "message": "also update the changelog" })
    );
    assert_eq!(fake.said(), vec!["run is not steerable".to_string()]);
    assert!(client.calls().iter().all(|c| c.origin == "voice"));
}

#[tokio::test]
async fn create_opens_only_after_the_confirm_word() {
    let fake = Fake::default();
    *fake.plan.lock().unwrap() = json!({
        "speech": "I would open a job to fix the build in nucleos.",
        "detail": "",
        "action": { "op": "create_job", "body": { "project_id": "nucleos", "prompt": "Fix the build." } }
    })
    .to_string();
    let client = DaemonClient::new(fake_daemon(fake.clone()).await, "t");
    let words = words();
    let mut memo = SessionMemo::default();
    let create = || model(Intent::Create, Vec::new());

    let asked = run_turn(
        &client,
        &mut memo,
        &ctx(&words),
        input("open a job", create()),
    )
    .await;
    assert!(asked.awaiting_confirmation);
    assert!(!fake.paths().contains(&"/jobs".to_string()));
    assert_eq!(
        fake.said(),
        vec!["I would open a job to fix the build in nucleos. Say sim to open it.".to_string()]
    );
    // The model's turn was a read-only run.
    let runs = fake
        .hits
        .lock()
        .unwrap()
        .iter()
        .find(|(p, _)| p == "/runs")
        .cloned()
        .unwrap();
    assert_eq!(runs.1["phase"], "plan");

    // Anything but the confirm word drops it.
    run_turn(
        &client,
        &mut memo,
        &ctx(&words),
        input("sim, mas depois", Err(RouterUnavailable)),
    )
    .await;
    assert!(memo.pending_create.is_none());
    assert!(!fake.paths().contains(&"/jobs".to_string()));

    run_turn(
        &client,
        &mut memo,
        &ctx(&words),
        input("open a job", create()),
    )
    .await;
    run_turn(&client, &mut memo, &ctx(&words), input("Sim.", create())).await;
    let jobs: Vec<_> = fake.paths().into_iter().filter(|p| p == "/jobs").collect();
    assert_eq!(jobs.len(), 1);
}

#[tokio::test]
async fn approve_names_the_proposal_before_approving() {
    let fake = Fake::default();
    *fake.plan.lock().unwrap() =
        json!({ "speech": "Approving.", "action": { "op": "approve_proposal", "id": "12" } })
            .to_string();
    *fake.proposals.lock().unwrap() =
        json!([{ "id": 12, "kind": "action_approval", "tool_name": "Bash", "run_id": 41 }]);
    let client = DaemonClient::new(fake_daemon(fake.clone()).await, "t");
    let words = words();
    let mut memo = SessionMemo::default();

    run_turn(
        &client,
        &mut memo,
        &ctx(&words),
        input("approve twelve", model(Intent::Ask, Vec::new())),
    )
    .await;

    let paths = fake.paths();
    let named = paths
        .iter()
        .position(|p| p == "/voice/turns/synthetic")
        .unwrap();
    let approved = paths
        .iter()
        .position(|p| p == "/proposals/12/approve")
        .unwrap();
    assert!(named < approved, "{paths:?}");
    assert_eq!(
        fake.said()[0],
        "Approving proposal 12, action_approval, Bash, on run 41."
    );
}

#[tokio::test]
async fn approving_an_unknown_id_makes_no_call() {
    let fake = Fake::default();
    *fake.plan.lock().unwrap() =
        json!({ "speech": "ok", "action": { "op": "approve_proposal", "id": "99" } }).to_string();
    *fake.proposals.lock().unwrap() = json!([]);
    let client = DaemonClient::new(fake_daemon(fake.clone()).await, "t");
    let words = words();
    let mut memo = SessionMemo::default();

    run_turn(
        &client,
        &mut memo,
        &ctx(&words),
        input("approve 99", model(Intent::Ask, Vec::new())),
    )
    .await;

    assert!(!fake.paths().iter().any(|p| p.ends_with("/approve")));
    assert_eq!(
        fake.said(),
        vec!["There is no pending proposal 99.".to_string()]
    );
}

#[test]
fn the_prompt_carries_the_hot_block_verbatim() {
    let block = "- create_run: POST /runs - Start a run. body: CreateRunRequest {} example: {}\n";
    let text = prompt::build(block, &working(), Intent::Create, "open a run");
    assert!(text.contains(block));
    assert!(text.contains("1. 41 fix the build"));
    assert!(text.contains("Intent: create"));
}

#[test]
fn confirmation_is_the_whole_sentence() {
    let words = words();
    assert!(prompt::is_confirmation(" Sim! ", &words));
    assert!(!prompt::is_confirmation("sim mas não", &words));
    assert!(!prompt::is_confirmation("", &words));
}

#[test]
fn a_plan_with_an_unknown_op_has_no_route() {
    let plan =
        prompt::parse_plan("text {\"speech\":\"x\",\"action\":{\"op\":\"drop_db\"}} more").unwrap();
    assert!(plan.action.unwrap().route().is_none());
}
