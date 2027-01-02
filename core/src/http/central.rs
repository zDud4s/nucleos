//! Central and nodes (`/central/*`): this daemon's role, and the rules the central publishes.
//! Thin over `crate::central`; the owner's routes here take the control token only. Each area of
//! the surface lives in its own child module (`central/rules.rs`, ...).

use super::*;

use axum::routing::{post, put};

use crate::central::role::{self, Role};

mod context;
mod handoff;
mod hello;
mod holder;
mod ingest;
mod join;
mod machines;
mod registry;
mod rules;
mod take;

/// Role bodies are a single word.
const ROLE_BODY_LIMIT: usize = 1024;

pub(super) fn routes() -> Router<AppState> {
    Router::new()
        .route("/central/state", get(get_state))
        .route(
            "/central/role",
            put(put_role).layer(DefaultBodyLimit::max(ROLE_BODY_LIMIT)),
        )
        .merge(rules::routes())
        .merge(join::routes())
        .merge(context::routes())
        .merge(hello::routes())
        .merge(holder::routes())
        .merge(ingest::routes())
        .merge(registry::routes())
        .merge(machines::routes())
        .merge(take::routes())
        .merge(handoff::routes())
}

/// Only the control token: not an API key of any level, not a run, not a paired device. The same
/// lock as `/remote/setup`.
fn require_control(scope: &Scope) -> Result<(), (StatusCode, Json<serde_json::Value>)> {
    if *scope == Scope::Control {
        Ok(())
    } else {
        tracing::warn!(
            ?scope,
            "refused a caller other than the control token on /central"
        );
        Err(refusal(StatusCode::FORBIDDEN, "control_only"))
    }
}

/// The control token, or an owner device: for the two routes that act only on this daemon.
/// Never a node device (it is a machine, not the owner), an admin device without the owner flag, an
/// API key, or a run.
fn require_control_or_owner_device(
    scope: &Scope,
    device: Option<&crate::auth::RemoteDevice>,
) -> Result<(), (StatusCode, Json<serde_json::Value>)> {
    if *scope == Scope::Control || device.is_some_and(|device| device.owner && !device.node) {
        Ok(())
    } else {
        tracing::warn!(
            ?scope,
            "refused a caller that is neither the control token nor an owner device on /central"
        );
        Err(refusal(StatusCode::FORBIDDEN, "owner_only"))
    }
}

fn storage_failure(error: impl std::fmt::Display) -> (StatusCode, Json<serde_json::Value>) {
    tracing::warn!("central storage failed: {error}");
    refusal(StatusCode::INTERNAL_SERVER_ERROR, "storage_failed")
}

#[derive(Serialize)]
struct StateView {
    role: &'static str,
    protocol_version: u32,
    machine_id: String,
    /// On a node: the central it is linked to.
    link: Option<LinkView>,
}

#[derive(Serialize)]
struct LinkView {
    origin: String,
    /// The central stopped accepting this machine: it was removed there, or its session ended.
    refused: bool,
}

async fn link_view(pool: &sqlx::SqlitePool, role: Role) -> sqlx::Result<Option<LinkView>> {
    if role != Role::Node {
        return Ok(None);
    }
    let Some(origin) = crate::central::link::origin(pool).await? else {
        return Ok(None);
    };
    let refused = crate::central::link::session_refused(pool).await?;
    Ok(Some(LinkView { origin, refused }))
}

/// `GET /central/state`: this daemon's role, protocol version, machine id and, on a node, its link.
async fn get_state(
    State(state): State<AppState>,
    Extension(scope): Extension<Scope>,
) -> impl IntoResponse {
    if let Err(denied) = require_control(&scope) {
        return denied.into_response();
    }
    let role = match role::get(&state.pool).await {
        Ok(role) => role,
        Err(error) => return storage_failure(error).into_response(),
    };
    let link = match link_view(&state.pool, role).await {
        Ok(link) => link,
        Err(error) => return storage_failure(error).into_response(),
    };
    match crate::machine_id::get_or_create(&state.pool).await {
        Ok(machine_id) => Json(StateView {
            role: role.as_str(),
            protocol_version: crate::central::PROTOCOL_VERSION,
            machine_id,
            link,
        })
        .into_response(),
        Err(error) => storage_failure(error).into_response(),
    }
}

#[derive(Deserialize)]
struct RoleBody {
    role: String,
}

/// `PUT /central/role {role}`: `central`, `node` or `unset`.
async fn put_role(
    State(state): State<AppState>,
    Extension(scope): Extension<Scope>,
    Json(body): Json<RoleBody>,
) -> impl IntoResponse {
    if let Err(denied) = require_control(&scope) {
        return denied.into_response();
    }
    let Some(role) = Role::from_str(&body.role) else {
        return refusal(StatusCode::BAD_REQUEST, "invalid_role").into_response();
    };
    match role::set(&state.pool, role).await {
        Ok(()) => Json(serde_json::json!({ "role": role.as_str() })).into_response(),
        Err(error) => storage_failure(error).into_response(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::auth::{DEVICE_SESSION_HEADER, Service, Token, mint_service_token};
    use crate::execution::runner::FakeCommandRunner;
    use axum::body::Body;
    use axum::http::Request as HttpRequest;
    use std::sync::Arc;
    use tower::ServiceExt;

    pub(super) const CONTROL: &str = "control-token";

    pub(super) async fn test_state() -> AppState {
        let pool = crate::testdb::fresh_pool().await;
        AppState {
            startup_config: Default::default(),
            token: Token(CONTROL.to_string()),
            pool,
            channels: Default::default(),
            runner: Arc::new(FakeCommandRunner::default()),
            triage_runner: None,
            local_triage_disabled: None,
            utility_model: None,
            assistants: std::sync::Arc::new(crate::assistants::NoAssistants),
            run_handles: Arc::new(std::sync::Mutex::new(std::collections::HashMap::new())),
            run_messages: Arc::new(std::sync::Mutex::new(std::collections::HashMap::new())),
            run_tails: Default::default(),
            fleet: Default::default(),
            turns: Default::default(),
            files_root: None,
            files_trash: None,
            workflow_library: None,
            machine_config_root: None,
            secrets: std::sync::Arc::new(crate::secrets::InMemorySecrets::default()),
            email: std::sync::Arc::new(crate::state::EmailRuntime::default()),
            voice: std::sync::Arc::new(crate::integrations::voice::VoiceRuntime::default()),
            browser: std::sync::Arc::new(crate::browser::BrowserRuntime::disabled()),
            github: std::sync::Arc::new(crate::integrations::github::GithubRuntime::default()),
            web: std::sync::Arc::new(crate::integrations::web::WebRuntime::disabled()),
            quota: std::sync::Arc::new(crate::quota::QuotaRuntime::disabled()),
            judge: std::sync::Arc::new(crate::judge::JudgeRuntime::disabled()),
            calendar: std::sync::Arc::new(crate::integrations::calendar::CalendarRuntime::default()),
            council: std::sync::Arc::new(crate::council::CouncilRuntime::default()),
            progress_timeout: crate::state::DEFAULT_PROGRESS_TIMEOUT,
            run_timeout: crate::state::DEFAULT_RUN_TIMEOUT,
        }
    }

    /// This file's routes behind the real token check, as `build_router` mounts them.
    pub(super) fn router(state: AppState) -> Router {
        routes()
            .layer(axum::middleware::from_fn_with_state(
                state.clone(),
                crate::auth::require_token,
            ))
            .with_state(state)
    }

    pub(super) async fn send(
        app: &Router,
        method: &str,
        uri: &str,
        bearer: &str,
        session: Option<&str>,
        body: Option<serde_json::Value>,
    ) -> (StatusCode, String) {
        let mut request = HttpRequest::builder()
            .method(method)
            .uri(uri)
            .header("Authorization", format!("Bearer {bearer}"));
        if let Some(session) = session {
            request = request.header(DEVICE_SESSION_HEADER, session);
        }
        let body = match body {
            Some(value) => {
                request = request.header("Content-Type", "application/json");
                Body::from(value.to_string())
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
        (status, String::from_utf8_lossy(&bytes).into_owned())
    }

    pub(super) fn json(text: &str) -> serde_json::Value {
        serde_json::from_str(text).unwrap_or(serde_json::Value::Null)
    }

    /// Pairs an admin device through the domain module and returns its session secret.
    pub(super) async fn pair_admin(state: &AppState) -> String {
        let created = crate::remote::create_pairing_code(
            &state.pool,
            ApiTokenLevel::Admin,
            "test phone",
            chrono::Utc::now(),
        )
        .await
        .unwrap();
        match crate::remote::exchange(&state.pool, &created.code, chrono::Utc::now()).await {
            Ok(paired) => paired.session,
            Err(_) => panic!("a fresh code must exchange"),
        }
    }

    #[tokio::test]
    async fn put_rules_is_refused_unless_this_daemon_is_the_central() {
        let state = test_state().await;
        let pool = state.pool.clone();
        let app = router(state);
        let body = serde_json::json!({ "min_protocol": 1, "max_protocol": 1 });
        let (status, text) = send(
            &app,
            "PUT",
            "/central/rules",
            CONTROL,
            None,
            Some(body.clone()),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(json(&text)["refusal"], "not_central");

        role::set(&pool, Role::Central).await.unwrap();
        let (status, _) = send(&app, "PUT", "/central/rules", CONTROL, None, Some(body)).await;
        assert_eq!(status, StatusCode::OK);
        let (status, text) = send(&app, "GET", "/central/rules", CONTROL, None, None).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(json(&text)["protocol"], crate::central::PROTOCOL_VERSION);
    }

    #[tokio::test]
    async fn put_rules_refuses_an_inverted_window() {
        let state = test_state().await;
        role::set(&state.pool, Role::Central).await.unwrap();
        let app = router(state);
        let body = serde_json::json!({ "min_protocol": 2, "max_protocol": 1 });
        let (status, text) = send(&app, "PUT", "/central/rules", CONTROL, None, Some(body)).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(json(&text)["refusal"], "invalid_window");
    }

    /// Pairs a node device (read-only, kind `node`) and returns its session secret.
    pub(super) async fn pair_node(state: &AppState) -> String {
        let created = crate::remote::create_pairing_code_of_kind(
            &state.pool,
            ApiTokenLevel::ReadOnly,
            false,
            crate::remote::KIND_NODE,
            "tower",
            chrono::Utc::now(),
        )
        .await
        .unwrap();
        match crate::remote::exchange(&state.pool, &created.code, chrono::Utc::now()).await {
            Ok(paired) => paired.session,
            Err(_) => panic!("a fresh code must exchange"),
        }
    }

    #[tokio::test]
    async fn hello_binds_the_machine_id_once_and_refuses_a_different_one() {
        let state = test_state().await;
        role::set(&state.pool, Role::Central).await.unwrap();
        let key = mint_service_token(&state.pool, Service::Remote)
            .await
            .unwrap();
        let session = pair_node(&state).await;
        let pool = state.pool.clone();
        let app = router(state);
        let hello = |id: &'static str| {
            let app = app.clone();
            let key = key.clone();
            let session = session.clone();
            async move {
                send(
                    &app,
                    "POST",
                    "/central/hello",
                    &key,
                    Some(&session),
                    Some(serde_json::json!({ "machine_id": id, "protocol": crate::central::PROTOCOL_VERSION })),
                )
                .await
            }
        };
        let (status, text) = hello("machine-a").await;
        assert_eq!(status, StatusCode::OK, "{text}");
        assert_eq!(json(&text)["protocol"], crate::central::PROTOCOL_VERSION);
        let (status, _) = hello("machine-a").await;
        assert_eq!(status, StatusCode::OK);
        let (status, text) = hello("machine-b").await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(json(&text)["refusal"], "machine_mismatch");
        let bound: Option<String> = sqlx::query_scalar("SELECT machine_id FROM remote_devices")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(bound.as_deref(), Some("machine-a"));
    }

    #[tokio::test]
    async fn a_bound_node_device_reads_the_rules_but_others_cannot() {
        let state = test_state().await;
        role::set(&state.pool, Role::Central).await.unwrap();
        let key = mint_service_token(&state.pool, Service::Remote)
            .await
            .unwrap();
        let node = pair_node(&state).await;
        let admin = pair_admin(&state).await;
        let app = router(state);

        // A node that has not said hello yet is not bound: refused.
        let (status, _) = send(&app, "GET", "/central/rules", &key, Some(&node), None).await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        let hello = serde_json::json!({ "machine_id": "node-a", "protocol": crate::central::PROTOCOL_VERSION });
        let (status, _) = send(
            &app,
            "POST",
            "/central/hello",
            &key,
            Some(&node),
            Some(hello),
        )
        .await;
        assert_eq!(status, StatusCode::OK);

        let (status, text) = send(&app, "GET", "/central/rules", &key, Some(&node), None).await;
        assert_eq!(status, StatusCode::OK, "{text}");
        assert_eq!(json(&text)["protocol"], crate::central::PROTOCOL_VERSION);
        // A node never writes the rules, and a browser device never reads them.
        let body = serde_json::json!({ "min_protocol": 1, "max_protocol": 1 });
        let (status, _) = send(&app, "PUT", "/central/rules", &key, Some(&node), Some(body)).await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        let (status, _) = send(&app, "GET", "/central/rules", &key, Some(&admin), None).await;
        assert_eq!(status, StatusCode::FORBIDDEN);
    }

    #[tokio::test]
    async fn ingest_needs_a_bound_node_and_applies_idempotently() {
        let state = test_state().await;
        role::set(&state.pool, Role::Central).await.unwrap();
        let key = mint_service_token(&state.pool, Service::Remote)
            .await
            .unwrap();
        let session = pair_node(&state).await;
        let app = router(state);
        let batch = serde_json::json!({
            "protocol": crate::central::PROTOCOL_VERSION,
            "items": [{ "kind": "runs", "source_id": "1", "seq": 1,
                        "payload": { "status": "done", "cost_usd": 0.5 } }],
        });
        let ingest = |body: serde_json::Value| {
            let (app, key, session) = (app.clone(), key.clone(), session.clone());
            async move {
                send(
                    &app,
                    "POST",
                    "/central/ingest",
                    &key,
                    Some(&session),
                    Some(body),
                )
                .await
            }
        };
        let (status, text) = ingest(batch.clone()).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(json(&text)["refusal"], "not_bound");

        let hello = serde_json::json!({ "machine_id": "node-a", "protocol": crate::central::PROTOCOL_VERSION });
        let (status, _) = send(
            &app,
            "POST",
            "/central/hello",
            &key,
            Some(&session),
            Some(hello),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        for _ in 0..2 {
            let (status, text) = ingest(batch.clone()).await;
            assert_eq!(status, StatusCode::OK, "{text}");
            assert_eq!(json(&text)["accepted"].as_array().unwrap().len(), 1);
        }
        let (status, text) = send(
            &app,
            "GET",
            "/central/totals?machine_id=node-a",
            CONTROL,
            None,
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(json(&text)["runs"], 1);

        let mut old = batch.clone();
        old["protocol"] = serde_json::json!(9);
        let (status, text) = ingest(old).await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(json(&text)["refusal"], "protocol_outdated");
        assert!(json(&text)["rules"]["max_protocol"].is_number());
    }

    #[tokio::test]
    async fn a_node_lists_projects_from_its_copy_with_pending_and_the_verdict() {
        let state = test_state().await;
        role::set(&state.pool, Role::Node).await.unwrap();
        let view = crate::central::registry::RegistryView {
            projects: vec![crate::central::registry::RegistryProject {
                project_uid: "u1".into(),
                slug: "app".into(),
                remote: None,
                machines: Vec::new(),
                holder: None,
            }],
            synced_at: None,
        };
        crate::central::registry::store_copy(&state.pool, &view, "2026-11-21T10:00:00.000Z")
            .await
            .unwrap();
        sqlx::query(
            "INSERT INTO outbox (kind, source_id, seq, enqueued_at) VALUES ('runs', '1', 1, 't')",
        )
        .execute(&state.pool)
        .await
        .unwrap();
        let pool = state.pool.clone();
        let app = router(state);
        let (status, text) = send(&app, "GET", "/central/projects", CONTROL, None, None).await;
        assert_eq!(status, StatusCode::OK, "{text}");
        let body = json(&text);
        assert_eq!(body["projects"][0]["slug"], "app");
        assert_eq!(body["synced_at"], "2026-11-21T10:00:00.000Z");
        assert_eq!(body["pending"], 1);
        assert_eq!(body["outdated"], false);

        crate::central::rules::store_verdict(&pool, crate::central::rules::Verdict::Outdated)
            .await
            .unwrap();
        let (_, text) = send(&app, "GET", "/central/projects", CONTROL, None, None).await;
        let body = json(&text);
        assert_eq!(body["outdated"], true);
        assert!(body["outdated_reason"].is_string());
    }

    #[tokio::test]
    async fn the_central_lists_its_registry_and_serves_it_to_a_bound_node_only() {
        let state = test_state().await;
        role::set(&state.pool, Role::Central).await.unwrap();
        crate::central::registry::assign(
            &state.pool,
            "app",
            Some("https://h/x/app"),
            "node-a",
            "2026-11-21T10:00:00.000Z",
        )
        .await
        .unwrap();
        let key = mint_service_token(&state.pool, Service::Remote)
            .await
            .unwrap();
        let node = pair_node(&state).await;
        let admin = pair_admin(&state).await;
        let app = router(state);

        let (status, text) = send(&app, "GET", "/central/projects", CONTROL, None, None).await;
        assert_eq!(status, StatusCode::OK, "{text}");
        let body = json(&text);
        assert_eq!(body["projects"][0]["machines"][0]["machine_id"], "node-a");
        assert_eq!(body["projects"][0]["holder"]["machine_id"], "node-a");
        assert_eq!(body["projects"][0]["holder"]["epoch"], 1);
        assert_eq!(body["pending"], 0);
        assert!(body["synced_at"].is_string());

        let (status, _) = send(&app, "GET", "/central/registry", &key, Some(&node), None).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "not bound yet");
        let hello = serde_json::json!({ "machine_id": "node-a", "protocol": crate::central::PROTOCOL_VERSION });
        send(
            &app,
            "POST",
            "/central/hello",
            &key,
            Some(&node),
            Some(hello),
        )
        .await;
        let (status, text) = send(&app, "GET", "/central/registry", &key, Some(&node), None).await;
        assert_eq!(status, StatusCode::OK, "{text}");
        assert_eq!(json(&text)["projects"][0]["slug"], "app");
        let (status, _) = send(&app, "GET", "/central/registry", &key, Some(&admin), None).await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        let (status, _) = send(&app, "GET", "/central/projects", &key, Some(&node), None).await;
        assert_eq!(status, StatusCode::FORBIDDEN);
    }

    #[tokio::test]
    async fn the_registry_route_includes_the_central_s_own_projects() {
        let state = test_state().await;
        role::set(&state.pool, Role::Central).await.unwrap();
        sqlx::query("INSERT INTO autopilot_state (project_id, mode) VALUES ('own-app', 'off')")
            .execute(&state.pool)
            .await
            .unwrap();
        let app = router(state);
        let (status, text) = send(&app, "GET", "/central/registry", CONTROL, None, None).await;
        assert_eq!(status, StatusCode::OK, "{text}");
        assert_eq!(json(&text)["projects"][0]["slug"], "own-app");
    }

    /// A central with project `app` registered by `node-a` then `node-b`, and a node device bound
    /// to each. Returns the state, the gateway key, the two sessions and the project uid.
    pub(super) async fn holder_fixture() -> (AppState, String, String, String, String) {
        let state = test_state().await;
        role::set(&state.pool, Role::Central).await.unwrap();
        let remote = Some("https://h/x/app");
        let stamp = "2026-11-22T10:00:00.000Z";
        let uid = crate::central::registry::assign(&state.pool, "app", remote, "node-a", stamp)
            .await
            .unwrap();
        crate::central::registry::assign(&state.pool, "app", remote, "node-b", stamp)
            .await
            .unwrap();
        let key = mint_service_token(&state.pool, Service::Remote)
            .await
            .unwrap();
        let a = pair_node(&state).await;
        let b = pair_node(&state).await;
        let app = router(state.clone());
        for (session, id) in [(&a, "node-a"), (&b, "node-b")] {
            let hello = serde_json::json!({ "machine_id": id, "protocol": crate::central::PROTOCOL_VERSION });
            let (status, _) = send(
                &app,
                "POST",
                "/central/hello",
                &key,
                Some(session),
                Some(hello),
            )
            .await;
            assert_eq!(status, StatusCode::OK);
        }
        (state, key, a, b, uid)
    }

    fn move_body(uid: &str, to: &str, epoch: i64) -> serde_json::Value {
        serde_json::json!({ "project_uid": uid, "to_machine_id": to, "expected_epoch": epoch })
    }

    #[tokio::test]
    async fn a_node_device_cannot_move_the_holder_to_another_machine() {
        let (state, key, a, _b, uid) = holder_fixture().await;
        let pool = state.pool.clone();
        let app = router(state);
        let (status, text) = send(
            &app,
            "POST",
            "/central/holder/move",
            &key,
            Some(&a),
            Some(move_body(&uid, "node-b", 1)),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{text}");
        assert_eq!(json(&text)["refusal"], "own_machine_only");
        let holder = crate::central::holder::central_holder(&pool, &uid)
            .await
            .unwrap()
            .unwrap();
        assert_eq!((holder.machine_id.as_str(), holder.epoch), ("node-a", 1));
    }

    #[tokio::test]
    async fn a_node_device_moves_the_holder_to_its_own_machine() {
        let (state, key, _a, b, uid) = holder_fixture().await;
        let app = router(state);
        let (status, text) = send(
            &app,
            "POST",
            "/central/holder/move",
            &key,
            Some(&b),
            Some(move_body(&uid, "node-b", 1)),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{text}");
        assert_eq!(json(&text)["machine_id"], "node-b");
        assert_eq!(json(&text)["epoch"], 2);
        // The same take again is stale and names the current holder.
        let (status, text) = send(
            &app,
            "POST",
            "/central/holder/move",
            &key,
            Some(&b),
            Some(move_body(&uid, "node-b", 1)),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "{text}");
        assert_eq!(json(&text)["refusal"], "stale_epoch");
        assert_eq!(json(&text)["holder"]["epoch"], 2);
    }

    #[tokio::test]
    async fn the_control_token_may_name_any_machine() {
        let (state, _key, _a, _b, uid) = holder_fixture().await;
        let app = router(state);
        let (status, text) = send(
            &app,
            "POST",
            "/central/holder/move",
            CONTROL,
            None,
            Some(move_body(&uid, "node-b", 1)),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{text}");
        assert_eq!(json(&text)["machine_id"], "node-b");
        let (status, text) = send(
            &app,
            "POST",
            "/central/holder/move",
            CONTROL,
            None,
            Some(move_body(&uid, "node-z", 2)),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{text}");
        assert_eq!(json(&text)["refusal"], "unknown_machine");
    }

    #[tokio::test]
    async fn the_holder_move_is_refused_on_a_node_daemon() {
        let state = test_state().await;
        role::set(&state.pool, Role::Node).await.unwrap();
        let app = router(state);
        let (status, text) = send(
            &app,
            "POST",
            "/central/holder/move",
            CONTROL,
            None,
            Some(move_body("u1", "node-a", 1)),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "{text}");
        assert_eq!(json(&text)["refusal"], "not_central");
    }

    #[tokio::test]
    async fn the_machines_route_lists_this_machine_first_for_the_control_token_only() {
        let state = test_state().await;
        let own = crate::machine_id::get_or_create(&state.pool).await.unwrap();
        let app = router(state);
        let (status, text) = send(&app, "GET", "/central/machines", CONTROL, None, None).await;
        assert_eq!(status, StatusCode::OK, "{text}");
        assert_eq!(json(&text)["machines"][0]["machine_id"], own);
        let (status, _) = send(
            &app,
            "GET",
            "/central/machines",
            "not-the-token",
            None,
            None,
        )
        .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn the_control_token_sets_and_reads_the_role() {
        let state = test_state().await;
        let app = router(state);
        let (status, text) = send(&app, "GET", "/central/state", CONTROL, None, None).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(json(&text)["role"], "unset");
        let (status, _) = send(
            &app,
            "PUT",
            "/central/role",
            CONTROL,
            None,
            Some(serde_json::json!({ "role": "node" })),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let (_, text) = send(&app, "GET", "/central/state", CONTROL, None, None).await;
        assert_eq!(json(&text)["role"], "node");
        assert!(json(&text)["link"].is_null(), "a role without a link");
        let (status, _) = send(
            &app,
            "PUT",
            "/central/role",
            CONTROL,
            None,
            Some(serde_json::json!({ "role": "boss" })),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn a_node_reads_which_central_it_is_linked_to_and_whether_it_was_refused() {
        let state = test_state().await;
        let pool = state.pool.clone();
        let app = router(state);
        role::set(&pool, Role::Node).await.unwrap();
        let origin = "https://central.example";
        crate::central::meta_set(&pool, crate::central::LINK_KEY, origin)
            .await
            .unwrap();
        for refused in [false, true] {
            crate::central::link::note_session_refused(&pool, refused)
                .await
                .unwrap();
            let (_, text) = send(&app, "GET", "/central/state", CONTROL, None, None).await;
            assert_eq!(
                json(&text)["link"],
                serde_json::json!({ "origin": origin, "refused": refused })
            );
        }
        let (status, _) = send(&app, "DELETE", "/central/join", CONTROL, None, None).await;
        assert_eq!(status, StatusCode::NO_CONTENT);
        assert!(
            !crate::central::link::session_refused(&pool).await.unwrap(),
            "leaving forgets the refusal"
        );
    }

    #[tokio::test]
    async fn a_device_cannot_set_the_role() {
        let state = test_state().await;
        // The gateway's key plus a paired Admin device's session, as a device reaches the daemon.
        let key = mint_service_token(&state.pool, Service::Remote)
            .await
            .unwrap();
        let session = pair_admin(&state).await;
        let pool = state.pool.clone();
        let app = router(state);
        let (status, _) = send(
            &app,
            "PUT",
            "/central/role",
            &key,
            Some(&session),
            Some(serde_json::json!({ "role": "central" })),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        assert_eq!(role::get(&pool).await.unwrap(), Role::Unset);
    }

    #[tokio::test]
    async fn the_real_router_refuses_new_runs_with_409_while_the_node_is_outdated() {
        let state = test_state().await;
        let pool = state.pool.clone();
        crate::central::role::set(&pool, Role::Node).await.unwrap();
        crate::central::meta_set(&pool, crate::central::LINK_KEY, "https://central.example")
            .await
            .unwrap();
        crate::central::rules::store_verdict(&pool, crate::central::rules::Verdict::Outdated)
            .await
            .unwrap();
        let app = crate::http::build_router(state);
        let (status, text) = send(
            &app,
            "POST",
            "/runs",
            CONTROL,
            None,
            Some(serde_json::json!({ "prompt": "hello" })),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "{text}");
        assert_eq!(json(&text)["error"], "protocol_outdated");
    }
}
