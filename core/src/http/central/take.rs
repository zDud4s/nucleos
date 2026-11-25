//! `POST /central/projects/{uid}/take` and `GET /central/clone-default`: taking a project over on
//! this daemon ("continue elsewhere") and the folder a first-time clone would go into. Both act on
//! the daemon they hit and no other machine, so the control token and an owner device (Ruling 10)
//! may call them; every other `/central` route stays with `require_control`. Thin over
//! `crate::central::take` and `crate::central::clone`.

use super::*;

use crate::auth::RemoteDevice;
use crate::central::clone::{self as clone_domain, CloneRequest};
use crate::central::link::{NodeCredentials, OsNodeCredentials};
use crate::central::sender::{Central, HttpCentral};
use crate::central::take::{self as domain, TakeEnv, TakeError};
use crate::http::projects::pin_default_workflow;

pub(super) fn routes() -> Router<AppState> {
    Router::new()
        .route(
            "/central/projects/{uid}/take",
            post(post_take).layer(DefaultBodyLimit::max(TAKE_BODY_LIMIT)),
        )
        .route("/central/clone-default", get(get_clone_default))
}

/// A folder path at most: well under this.
const TAKE_BODY_LIMIT: usize = 16 * 1024;

#[derive(Deserialize)]
struct TakeBody {
    #[serde(default)]
    clone: Option<CloneRequest>,
}

fn take_refusal(error: TakeError) -> axum::response::Response {
    let (status, name) = match error {
        TakeError::NotLinked => (StatusCode::CONFLICT, "not_linked"),
        TakeError::CentralUnreachable => (StatusCode::CONFLICT, "central_unreachable"),
        TakeError::StaleEpoch(current) => {
            return (
                StatusCode::CONFLICT,
                Json(serde_json::json!({ "refusal": "stale_epoch", "holder": current })),
            )
                .into_response();
        }
        TakeError::UnknownProject => (StatusCode::NOT_FOUND, "unknown_project"),
        TakeError::NoRemote => (StatusCode::CONFLICT, "no_remote"),
        TakeError::SlugTaken => (StatusCode::CONFLICT, "slug_taken"),
        TakeError::TargetNotEmpty => (StatusCode::CONFLICT, "target_not_empty"),
        TakeError::NoParentDir => (StatusCode::BAD_REQUEST, "no_parent_dir"),
        TakeError::CloneFailed(detail) => {
            return (
                StatusCode::CONFLICT,
                Json(serde_json::json!({ "refusal": "clone_failed", "detail": detail })),
            )
                .into_response();
        }
        TakeError::Storage(error) => return storage_failure(error).into_response(),
    };
    refusal(status, name).into_response()
}

/// `POST /central/projects/{uid}/take {clone?: {parent_dir?}}`: the project's holder becomes this
/// machine, after its context was pulled (and the project cloned, when this machine never had it).
/// 200 `{epoch, pulled, conflicts, cloned}`; 409 `not_linked`, `central_unreachable`,
/// `stale_epoch` (with the holder), `no_remote`, `slug_taken`, `target_not_empty`, `clone_failed`;
/// 400 `no_parent_dir`; 404 `unknown_project`.
async fn post_take(
    State(state): State<AppState>,
    Extension(scope): Extension<Scope>,
    device: Option<Extension<RemoteDevice>>,
    Path(uid): Path<String>,
    Json(body): Json<TakeBody>,
) -> axum::response::Response {
    if let Err(denied) = require_control_or_owner_device(&scope, device.as_ref().map(|d| &d.0)) {
        return denied.into_response();
    }
    let machine_root = match machine_config_root(&state) {
        Ok(root) => root,
        Err(denied) => return denied.into_response(),
    };
    let role = match role::get(&state.pool).await {
        Ok(role) => role,
        Err(error) => return storage_failure(error).into_response(),
    };
    // The central has no client. A node reads its link from the OS credential store.
    let client = if role == Role::Central {
        None
    } else {
        let link = match tokio::task::spawn_blocking(|| OsNodeCredentials.load()).await {
            Ok(Ok(Some(link))) => link,
            _ => return take_refusal(TakeError::NotLinked),
        };
        match HttpCentral::new(link) {
            Ok(client) => Some(client),
            Err(_) => return take_refusal(TakeError::NotLinked),
        }
    };
    let home = crate::commands::home();
    let env = TakeEnv {
        machine_root: &machine_root,
        home: home.as_deref(),
    };
    let report = domain::take_in(
        &state.pool,
        client.as_ref().map(|client| client as &dyn Central),
        &uid,
        body.clone,
        &env,
    )
    .await;
    match report {
        Ok(report) => {
            if report.cloned {
                pin_cloned_project(&state, &uid, machine_root).await;
            }
            Json(report).into_response()
        }
        Err(error) => take_refusal(error),
    }
}

/// A project just cloned gets the default workflow, as a project onboarded by the wizard does.
/// Best effort: the take already happened.
async fn pin_cloned_project(state: &AppState, uid: &str, machine_root: std::path::PathBuf) {
    let Some(library) = state.workflow_library.clone() else {
        return;
    };
    let slug: Option<String> = sqlx::query_scalar(
        "SELECT slug FROM registry_copy WHERE project_uid = ? \
         UNION SELECT slug FROM central_projects WHERE project_uid = ? LIMIT 1",
    )
    .bind(uid)
    .bind(uid)
    .fetch_optional(&state.pool)
    .await
    .unwrap_or(None);
    let Some(slug) = slug else {
        return;
    };
    let root: Option<Option<String>> =
        sqlx::query_scalar("SELECT project_root FROM autopilot_state WHERE project_id = ?")
            .bind(&slug)
            .fetch_optional(&state.pool)
            .await
            .unwrap_or(None);
    if let Some(root) = root.flatten().filter(|root| !root.is_empty()) {
        pin_default_workflow(
            state,
            &slug,
            std::path::Path::new(&root),
            machine_root,
            library,
        )
        .await;
    }
}

#[derive(Serialize)]
struct CloneDefault {
    parent_dir: Option<String>,
}

/// `GET /central/clone-default`: `{parent_dir}`, the folder a first-time clone would go into now
/// (the machine setting, else `<home>/NucleOS/Projects`), or `null` when there is none.
async fn get_clone_default(
    State(state): State<AppState>,
    Extension(scope): Extension<Scope>,
    device: Option<Extension<RemoteDevice>>,
) -> axum::response::Response {
    if let Err(denied) = require_control_or_owner_device(&scope, device.as_ref().map(|d| &d.0)) {
        return denied.into_response();
    }
    let parent_dir = clone_domain::clone_parent_dir(&state.pool, None)
        .await
        .ok()
        .map(|dir| dir.to_string_lossy().into_owned());
    Json(CloneDefault { parent_dir }).into_response()
}

#[cfg(test)]
mod tests {
    use super::super::tests::{CONTROL, json, pair_admin, pair_node, router, send, test_state};
    use super::*;
    use crate::auth::{ApiTokenLevel, Service, mint_service_token};
    use crate::settings::{Settings, Snapshot, testing};

    async fn pair_owner(state: &AppState) -> String {
        let created = crate::remote::create_pairing_code_of_kind(
            &state.pool,
            ApiTokenLevel::Admin,
            true,
            crate::remote::KIND_BROWSER,
            "owner laptop",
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
    async fn take_and_clone_default_accept_the_control_token_and_an_owner_device() {
        let state = test_state().await;
        let key = mint_service_token(&state.pool, Service::Remote)
            .await
            .unwrap();
        let owner = pair_owner(&state).await;
        let app = router(state);
        let body = serde_json::json!({});
        let attempts = [
            (CONTROL.to_string(), None),
            (key.clone(), Some(owner.clone())),
        ];
        for (bearer, session) in &attempts {
            let (status, text) = send(
                &app,
                "GET",
                "/central/clone-default",
                bearer,
                session.as_deref(),
                None,
            )
            .await;
            assert_eq!(status, StatusCode::OK, "{text}");
            let (status, text) = send(
                &app,
                "POST",
                "/central/projects/some-uid/take",
                bearer,
                session.as_deref(),
                Some(body.clone()),
            )
            .await;
            // Past the guard: this test daemon has no machine root, which is its own refusal.
            assert_ne!(status, StatusCode::FORBIDDEN, "{text}");
        }
    }

    #[tokio::test]
    async fn take_and_clone_default_refuse_a_node_device_an_admin_device_and_an_api_key() {
        let state = test_state().await;
        let key = mint_service_token(&state.pool, Service::Remote)
            .await
            .unwrap();
        let node = pair_node(&state).await;
        let admin = pair_admin(&state).await;
        let app = router(state);
        for session in [&node, &admin] {
            let (status, _) = send(
                &app,
                "GET",
                "/central/clone-default",
                &key,
                Some(session),
                None,
            )
            .await;
            assert_eq!(status, StatusCode::FORBIDDEN);
            let (status, _) = send(
                &app,
                "POST",
                "/central/projects/some-uid/take",
                &key,
                Some(session),
                Some(serde_json::json!({})),
            )
            .await;
            assert_eq!(status, StatusCode::FORBIDDEN);
        }
        // The handler's own guard, for the callers the middleware lets through by level.
        for scope in [
            Scope::ApiToken(ApiTokenLevel::Admin),
            Scope::ApiToken(ApiTokenLevel::ReadOnly),
        ] {
            assert!(require_control_or_owner_device(&scope, None).is_err());
        }
        assert!(require_control_or_owner_device(&Scope::Control, None).is_ok());
    }

    #[tokio::test]
    async fn clone_default_route_returns_the_resolved_parent() {
        let state = test_state().await;
        let app = router(state);
        let chosen = std::env::temp_dir().join("clone-default-code");
        let _setting = testing::scope(Settings::from_snapshot(Snapshot::default().with_document(
            &crate::settings::Scope::Machine,
            crate::config::CentralConfig {
                clone_parent_dir: chosen.to_string_lossy().into_owned(),
            },
        )));
        let (status, text) = send(&app, "GET", "/central/clone-default", CONTROL, None, None).await;
        assert_eq!(status, StatusCode::OK, "{text}");
        assert_eq!(
            json(&text)["parent_dir"],
            serde_json::json!(chosen.to_string_lossy())
        );
    }
}
