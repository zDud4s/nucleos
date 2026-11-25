//! `GET /central/context?project_uid=&after=&limit=`: the central serves one page of a project's
//! `context_log` to a node that is pulling it (a bound node device, or the control token for the
//! central's own app). Thin over `crate::central::context::pull::page`.

use super::*;

use crate::auth::RemoteDevice;
use crate::central::context::pull::{self as domain, MAX_PAGE_ITEMS};

pub(super) fn routes() -> Router<AppState> {
    Router::new().route("/central/context", get(get_context))
}

#[derive(Deserialize)]
struct ContextQuery {
    project_uid: String,
    #[serde(default)]
    after: i64,
    #[serde(default = "default_limit")]
    limit: u32,
}

fn default_limit() -> u32 {
    MAX_PAGE_ITEMS
}

/// `GET /central/context`: `{items, head}`, oldest first, at most 200 items and 1 MiB per page; a
/// caller that has everything gets `items: []` and the same `head`. Central only (409
/// `not_central`).
///
/// Ruling 11 (single owner): any bound node device may read any project's context, not only the
/// projects its own machine registered; every node is the owner's machine and the log holds no
/// secret (a secret is quarantined on the way in). An unbound node device and every other device
/// are refused, the latter before this handler by the node-route list.
async fn get_context(
    State(state): State<AppState>,
    Extension(scope): Extension<Scope>,
    device: Option<Extension<RemoteDevice>>,
    Query(query): Query<ContextQuery>,
) -> impl IntoResponse {
    let bound_node = device.is_some_and(|Extension(d)| d.node && d.machine_id.is_some());
    if !bound_node && let Err(denied) = require_control(&scope) {
        return denied.into_response();
    }
    match role::get(&state.pool).await {
        Ok(Role::Central) => {}
        Ok(_) => return refusal(StatusCode::CONFLICT, "not_central").into_response(),
        Err(error) => return storage_failure(error).into_response(),
    }
    match domain::page(&state.pool, &query.project_uid, query.after, query.limit).await {
        Ok(page) => Json(page).into_response(),
        Err(error) => storage_failure(error).into_response(),
    }
}

#[cfg(test)]
mod tests {
    use super::super::tests::{
        CONTROL, holder_fixture, json, pair_admin, pair_node, router, send, test_state,
    };
    use super::*;
    use crate::auth::{Service, mint_service_token};

    async fn log(pool: &sqlx::SqlitePool, uid: &str, item: &str) {
        let mut conn = pool.acquire().await.unwrap();
        crate::central::context::log::log_insert(
            &mut conn,
            uid,
            "context_entry",
            item,
            "node-a",
            &serde_json::json!({ "slug": "app", "entry_id": item }).to_string(),
            0,
        )
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn the_route_serves_items_for_the_project_only() {
        let state = test_state().await;
        role::set(&state.pool, Role::Central).await.unwrap();
        log(&state.pool, "u1", "e1").await;
        log(&state.pool, "u2", "e2").await;
        log(&state.pool, "u1", "e3").await;
        let app = router(state);
        let (status, text) = send(
            &app,
            "GET",
            "/central/context?project_uid=u1&after=0",
            CONTROL,
            None,
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{text}");
        let body = json(&text);
        let ids: Vec<&str> = body["items"]
            .as_array()
            .unwrap()
            .iter()
            .map(|i| i["item_id"].as_str().unwrap())
            .collect();
        assert_eq!(ids, ["e1", "e3"]);
        assert_eq!(body["head"], 3);
        assert_eq!(body["items"][0]["slug"], "app");

        let (_, text) = send(
            &app,
            "GET",
            "/central/context?project_uid=u1&after=3",
            CONTROL,
            None,
            None,
        )
        .await;
        assert_eq!(json(&text)["items"].as_array().unwrap().len(), 0);
        assert_eq!(json(&text)["head"], 3);
    }

    #[tokio::test]
    async fn a_browser_device_cannot_reach_the_context_route() {
        let state = test_state().await;
        role::set(&state.pool, Role::Central).await.unwrap();
        let key = mint_service_token(&state.pool, Service::Remote)
            .await
            .unwrap();
        let admin = pair_admin(&state).await;
        let app = router(state);
        let (status, _) = send(
            &app,
            "GET",
            "/central/context?project_uid=u1",
            &key,
            Some(&admin),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);
    }

    #[tokio::test]
    async fn any_bound_node_may_pull_any_projects_context() {
        let (state, key, a, b, uid) = holder_fixture().await;
        log(&state.pool, &uid, "e1").await;
        log(&state.pool, "unrelated-uid", "e2").await;
        let app = router(state);
        for session in [&a, &b] {
            let (status, text) = send(
                &app,
                "GET",
                &format!("/central/context?project_uid={uid}&after=0"),
                &key,
                Some(session),
                None,
            )
            .await;
            assert_eq!(status, StatusCode::OK, "{text}");
            assert_eq!(json(&text)["items"][0]["item_id"], "e1");
        }
        // A project neither node registered is readable too: the owner's one account (Ruling 11).
        let (status, text) = send(
            &app,
            "GET",
            "/central/context?project_uid=unrelated-uid",
            &key,
            Some(&a),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{text}");
        assert_eq!(json(&text)["items"][0]["item_id"], "e2");
    }

    #[tokio::test]
    async fn an_unbound_node_device_cannot_pull() {
        let state = test_state().await;
        role::set(&state.pool, Role::Central).await.unwrap();
        let key = mint_service_token(&state.pool, Service::Remote)
            .await
            .unwrap();
        let node = pair_node(&state).await;
        let app = router(state);
        let (status, _) = send(
            &app,
            "GET",
            "/central/context?project_uid=u1",
            &key,
            Some(&node),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);
    }
}
