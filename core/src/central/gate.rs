//! The protocol gate: a node whose central has said "outdated" starts no new work until a later
//! push is accepted. The gate trusts the last stored verdict, so it works offline and makes no
//! network call.

use axum::extract::{Request, State};
use axum::http::{Method, StatusCode};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use sqlx::{SqliteConnection, SqlitePool};

use super::role::Role;
use super::rules::Verdict;
use super::{LINK_KEY, ROLE_KEY, VERDICT_KEY};

const REASON: &str =
    "this node's protocol is outdated for its central; update NucleOS to start new work";

/// Why this daemon may start no work, or `None` when it may. `Some` only for a node that holds a
/// link and whose last verdict is `Outdated`; a daemon that never reached a central is not gated.
pub async fn refusal(pool: &SqlitePool) -> sqlx::Result<Option<String>> {
    refusal_on(&mut *pool.acquire().await?).await
}

/// [`refusal`] on a connection, for `concurrency::claim_on`, which may run inside a transaction.
pub(crate) async fn refusal_on(conn: &mut SqliteConnection) -> sqlx::Result<Option<String>> {
    let rows: Vec<(String, String)> =
        sqlx::query_as("SELECT key, value FROM schema_meta WHERE key IN (?, ?, ?)")
            .bind(ROLE_KEY)
            .bind(LINK_KEY)
            .bind(VERDICT_KEY)
            .fetch_all(&mut *conn)
            .await?;
    let get = |key: &str| rows.iter().find(|(k, _)| k == key).map(|(_, v)| v.as_str());
    let is_node = get(ROLE_KEY).and_then(Role::from_str) == Some(Role::Node);
    let outdated = get(VERDICT_KEY).and_then(Verdict::from_stored) == Some(Verdict::Outdated);
    if is_node && get(LINK_KEY).is_some() && outdated {
        return Ok(Some(REASON.to_owned()));
    }
    Ok(None)
}

/// Whether a request starts a run or project work, which the gate refuses while outdated. A list on
/// purpose: `/assistant/*` is local chat and stays open.
pub fn gated(method: &Method, path: &str) -> bool {
    if *method != Method::POST {
        return false;
    }
    let segments: Vec<&str> = path.trim_matches('/').split('/').collect();
    matches!(
        segments.as_slice(),
        ["runs"]
            | ["jobs"]
            | ["concurrency", "waves"]
            | ["teams", _, "runs"]
            | ["presets", _, "run"]
            | ["projects", _, "commands", _, "run"]
    )
}

/// The project a gated route names in its path (`POST /projects/{p}/commands/{c}/run`). The other
/// gated routes carry it in the body, which the middleware does not parse: `POST /runs` checks
/// `readonly::refusal` in its handler and the rest reach `concurrency::room_for_on`.
fn project_in_path(path: &str) -> Option<&str> {
    match path
        .trim_matches('/')
        .split('/')
        .collect::<Vec<_>>()
        .as_slice()
    {
        ["projects", project, "commands", _, "run"] => Some(project),
        _ => None,
    }
}

async fn refuse_on(pool: &SqlitePool, request: Request, next: Next) -> Response {
    if gated(request.method(), request.uri().path())
        && let Some(project) = project_in_path(request.uri().path())
        && let Ok(Some(reason)) = super::readonly::refusal(pool, project).await
    {
        return (
            StatusCode::CONFLICT,
            axum::Json(serde_json::json!({"error": "read_only_node", "reason": reason})),
        )
            .into_response();
    }
    if gated(request.method(), request.uri().path())
        // A database that cannot answer must not stop local work on a guess.
        && let Ok(Some(reason)) = refusal(pool).await
    {
        return (
            StatusCode::CONFLICT,
            axum::Json(serde_json::json!({"error": "protocol_outdated", "reason": reason})),
        )
            .into_response();
    }
    next.run(request).await
}

/// The middleware: 409 `protocol_outdated` for a gated route while this node is outdated.
pub async fn refuse_outdated(
    State(state): State<crate::state::AppState>,
    request: Request,
    next: Next,
) -> Response {
    refuse_on(&state.pool, request, next).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::central::{meta_set, role, rules};
    use axum::Router;
    use axum::body::Body;
    use axum::routing::post;
    use tower::ServiceExt;

    async fn node(pool: &SqlitePool, verdict: Option<Verdict>, linked: bool) {
        role::set(pool, Role::Node).await.unwrap();
        if linked {
            meta_set(pool, LINK_KEY, "https://central.example")
                .await
                .unwrap();
        }
        if let Some(v) = verdict {
            rules::store_verdict(pool, v).await.unwrap();
        }
    }

    async fn status(pool: &SqlitePool, path: &str) -> StatusCode {
        let app = Router::new()
            .route("/runs", post(|| async { "ok" }))
            .route("/assistant/message", post(|| async { "ok" }))
            .layer(axum::middleware::from_fn_with_state(
                pool.clone(),
                |State(pool): State<SqlitePool>, request: Request, next: Next| async move {
                    refuse_on(&pool, request, next).await
                },
            ));
        let request = axum::http::Request::post(path).body(Body::empty()).unwrap();
        app.oneshot(request).await.unwrap().status()
    }

    #[tokio::test]
    async fn no_link_and_no_verdict_means_not_gated() {
        let pool = crate::testdb::fresh_pool().await;
        assert_eq!(refusal(&pool).await.unwrap(), None);
        node(&pool, None, false).await;
        assert_eq!(refusal(&pool).await.unwrap(), None);
        // A verdict without a link (stale leftover) does not gate either.
        rules::store_verdict(&pool, Verdict::Outdated)
            .await
            .unwrap();
        assert_eq!(refusal(&pool).await.unwrap(), None);
    }

    #[tokio::test]
    async fn an_outdated_verdict_refuses_runs_but_not_local_chats() {
        let pool = crate::testdb::fresh_pool().await;
        node(&pool, Some(Verdict::Outdated), true).await;
        assert_eq!(status(&pool, "/runs").await, StatusCode::CONFLICT);
        assert_eq!(status(&pool, "/assistant/message").await, StatusCode::OK);
    }

    #[tokio::test]
    async fn a_later_ok_verdict_reopens_work() {
        let pool = crate::testdb::fresh_pool().await;
        node(&pool, Some(Verdict::Outdated), true).await;
        assert_eq!(status(&pool, "/runs").await, StatusCode::CONFLICT);
        rules::store_verdict(&pool, Verdict::Ok).await.unwrap();
        assert_eq!(status(&pool, "/runs").await, StatusCode::OK);
    }

    #[tokio::test]
    async fn the_gate_trusts_the_last_verdict_while_offline() {
        // The link points at an address nobody serves; `refusal` only reads the database.
        let pool = crate::testdb::fresh_pool().await;
        node(&pool, Some(Verdict::Outdated), true).await;
        assert!(refusal(&pool).await.unwrap().is_some());
    }

    #[tokio::test]
    async fn room_for_reports_protocol_outdated_to_the_scheduler() {
        let pool = crate::testdb::fresh_pool().await;
        node(&pool, Some(Verdict::Outdated), true).await;
        assert_eq!(
            crate::execution::concurrency::room_for(&pool, "p")
                .await
                .unwrap(),
            Some(crate::execution::concurrency::NoRoom::ProtocolOutdated)
        );
    }

    #[tokio::test]
    async fn the_central_itself_is_never_gated() {
        let pool = crate::testdb::fresh_pool().await;
        role::set(&pool, Role::Central).await.unwrap();
        meta_set(&pool, LINK_KEY, "x").await.unwrap();
        rules::store_verdict(&pool, Verdict::Outdated)
            .await
            .unwrap();
        assert_eq!(refusal(&pool).await.unwrap(), None);
    }

    #[test]
    fn only_run_starting_routes_are_gated() {
        assert!(gated(&Method::POST, "/projects/p/commands/c/run"));
        assert!(gated(&Method::POST, "/teams/t/runs"));
        assert!(!gated(&Method::GET, "/runs"));
        assert!(!gated(&Method::POST, "/assistant/message"));
    }
}
