//! `GET /central/handoff/export`, `POST /central/handoff/import`, `POST /central/handoff/demote`:
//! changing the central machine (spec R11). Control token only, like the rest of `/central`; the
//! work is `crate::central::handoff`. The bundle holds no path, token or session.

use super::*;

use crate::central::handoff::{self as domain, Bundle, HandoffError};
use crate::central::link::{NodeCredentials, StoreCredentials};

pub(super) fn routes() -> Router<AppState> {
    Router::new()
        .route("/central/handoff/export", get(get_export))
        .route(
            "/central/handoff/import",
            post(post_import).layer(DefaultBodyLimit::max(IMPORT_BODY_LIMIT)),
        )
        .route("/central/handoff/demote", post(post_demote))
}

/// A registry of uids, holders and three rule fields: well under this.
const IMPORT_BODY_LIMIT: usize = 4 * 1024 * 1024;

#[derive(Deserialize)]
struct ImportBody {
    bundle: Bundle,
}

fn handoff_refusal(error: HandoffError) -> axum::response::Response {
    match error {
        HandoffError::NotCentral => refusal(StatusCode::CONFLICT, "not_central").into_response(),
        HandoffError::CentralHasProjects => {
            refusal(StatusCode::CONFLICT, "central_has_projects").into_response()
        }
        HandoffError::ProtocolTooNew => {
            refusal(StatusCode::UNPROCESSABLE_ENTITY, "protocol_too_new").into_response()
        }
        HandoffError::Invalid(why) => {
            tracing::warn!("refused a handoff bundle: {why}");
            refusal(StatusCode::BAD_REQUEST, "invalid_bundle").into_response()
        }
        HandoffError::Storage(error) => storage_failure(error).into_response(),
    }
}

/// `GET /central/handoff/export`: the registry bundle of this central. 409 `not_central` elsewhere.
async fn get_export(
    State(state): State<AppState>,
    Extension(scope): Extension<Scope>,
) -> axum::response::Response {
    if let Err(denied) = require_control(&scope) {
        return denied.into_response();
    }
    match domain::export(&state.pool).await {
        Ok(bundle) => Json(bundle).into_response(),
        Err(error) => handoff_refusal(error),
    }
}

/// `POST /central/handoff/import {bundle}`: this daemon becomes the central with the bundle's
/// registry, and forgets any node link it held. 200 `{projects, holders}`; 409 `central_has_projects`;
/// 400 `invalid_bundle`; 422 `protocol_too_new`.
async fn post_import(
    State(state): State<AppState>,
    Extension(scope): Extension<Scope>,
    Json(body): Json<ImportBody>,
) -> axum::response::Response {
    if let Err(denied) = require_control(&scope) {
        return denied.into_response();
    }
    let outcome = match domain::import(&state.pool, &body.bundle).await {
        Ok(outcome) => outcome,
        Err(error) => return handoff_refusal(error),
    };
    // The credential of a former node link lives outside the database.
    if let Err(error) = StoreCredentials(state.secrets.as_ref()).forget() {
        tracing::warn!("could not forget the node link after an import: {error}");
        return refusal(StatusCode::INTERNAL_SERVER_ERROR, "credentials_failed").into_response();
    }
    Json(serde_json::json!({
        "projects": outcome.projects,
        "holders": outcome.holders,
    }))
    .into_response()
}

/// `POST /central/handoff/demote`: this central steps down after the new one imported its registry.
/// Node devices are revoked so the nodes re-pair with the new central. 200 `{revoked}`; 409
/// `not_central`.
async fn post_demote(
    State(state): State<AppState>,
    Extension(scope): Extension<Scope>,
) -> axum::response::Response {
    if let Err(denied) = require_control(&scope) {
        return denied.into_response();
    }
    match domain::demote(&state.pool, chrono::Utc::now()).await {
        Ok(revoked) => Json(serde_json::json!({ "revoked": revoked })).into_response(),
        Err(error) => handoff_refusal(error),
    }
}

#[cfg(test)]
mod tests {
    use super::super::tests::{CONTROL, json, pair_admin, pair_node, router, send, test_state};
    use super::*;
    use crate::auth::{Service, mint_service_token};
    use crate::central::registry;

    const T: &str = "2026-11-26T10:00:00.000Z";

    async fn as_central_with_a_project(state: &AppState) -> String {
        role::set(&state.pool, Role::Central).await.unwrap();
        registry::assign(&state.pool, "app", Some("https://h/x/app.git"), "node-n", T)
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn handoff_routes_refuse_every_token_but_control() {
        let state = test_state().await;
        as_central_with_a_project(&state).await;
        let bundle = serde_json::to_value(domain::export(&state.pool).await.unwrap()).unwrap();
        let key = mint_service_token(&state.pool, Service::Remote)
            .await
            .unwrap();
        let node = pair_node(&state).await;
        let admin = pair_admin(&state).await;
        let app = router(state);
        let callers: [(&str, Option<&str>); 3] =
            [(&key, None), (&key, Some(&node)), (&key, Some(&admin))];
        for (bearer, session) in callers {
            for (method, uri, body) in [
                ("GET", "/central/handoff/export", None),
                (
                    "POST",
                    "/central/handoff/import",
                    Some(serde_json::json!({ "bundle": bundle })),
                ),
                ("POST", "/central/handoff/demote", None),
            ] {
                let (status, text) = send(&app, method, uri, bearer, session, body).await;
                assert_eq!(status, StatusCode::FORBIDDEN, "{method} {uri}: {text}");
            }
        }
        // None of the refused calls changed anything.
        let (status, _) = send(&app, "GET", "/central/handoff/export", CONTROL, None, None).await;
        assert_eq!(status, StatusCode::OK);
    }

    #[tokio::test]
    async fn export_then_import_round_trips_between_two_pools() {
        let old = test_state().await;
        let uid = as_central_with_a_project(&old).await;
        let old_app = router(old);
        let (status, text) = send(
            &old_app,
            "GET",
            "/central/handoff/export",
            CONTROL,
            None,
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{text}");
        let bundle = json(&text);
        assert_eq!(bundle["projects"][0]["project_uid"], uid.as_str());

        let new = test_state().await;
        let new_pool = new.pool.clone();
        let new_app = router(new);
        let (status, text) = send(
            &new_app,
            "POST",
            "/central/handoff/import",
            CONTROL,
            None,
            Some(serde_json::json!({ "bundle": bundle })),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{text}");
        assert_eq!(json(&text)["projects"], 1);
        assert_eq!(json(&text)["holders"], 1);
        assert_eq!(role::get(&new_pool).await.unwrap(), Role::Central);
        let view = registry::snapshot(&new_pool).await.unwrap();
        assert_eq!(view.projects[0].project_uid, uid);

        // The old central steps down.
        let (status, text) = send(
            &old_app,
            "POST",
            "/central/handoff/demote",
            CONTROL,
            None,
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{text}");
        assert_eq!(json(&text)["revoked"], 0);
        let (status, text) = send(
            &old_app,
            "GET",
            "/central/handoff/export",
            CONTROL,
            None,
            None,
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "{text}");
        assert_eq!(json(&text)["refusal"], "not_central");
    }

    #[tokio::test]
    async fn import_over_a_populated_central_is_409() {
        let old = test_state().await;
        as_central_with_a_project(&old).await;
        let bundle = serde_json::to_value(domain::export(&old.pool).await.unwrap()).unwrap();
        let busy = test_state().await;
        as_central_with_a_project(&busy).await;
        let app = router(busy);
        let (status, text) = send(
            &app,
            "POST",
            "/central/handoff/import",
            CONTROL,
            None,
            Some(serde_json::json!({ "bundle": bundle })),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "{text}");
        assert_eq!(json(&text)["refusal"], "central_has_projects");
    }

    #[tokio::test]
    async fn demote_then_join_is_not_blocked_by_central_cannot_join() {
        let state = test_state().await;
        as_central_with_a_project(&state).await;
        let app = router(state);
        let join = serde_json::json!({ "origin": "not an origin", "code": "x" });
        let (status, text) = send(
            &app,
            "POST",
            "/central/join",
            CONTROL,
            None,
            Some(join.clone()),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "{text}");
        assert_eq!(json(&text)["refusal"], "central_cannot_join");
        let (status, _) = send(&app, "POST", "/central/handoff/demote", CONTROL, None, None).await;
        assert_eq!(status, StatusCode::OK);
        let (status, text) = send(&app, "POST", "/central/join", CONTROL, None, Some(join)).await;
        assert_ne!(json(&text)["refusal"], "central_cannot_join", "{text}");
        assert_ne!(status, StatusCode::CONFLICT, "{text}");
    }
}
