//! Request handling behind the `/resources` routes.
//!
//! `POST /resources/sites` lets a client outside the daemon (a tool, a sidecar) register a
//! directory it writes to; the two `GET`s read the ledger. The routes sit behind the default
//! control-token auth and answer whatever `NUCLEOS_RESOURCES` says: the ledger is a record, and
//! registering a row is harmless even while the manager is switched off.

use std::path::{Component, Path as FsPath, PathBuf};
use std::sync::Arc;

use axum::extract::rejection::{JsonRejection, QueryRejection};
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Extension, Json, Router};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::resources::kinds::{Creator, Owner, OwnerKind, Retention, SiteKind, SiteSpec};
use crate::resources::ledger::{self, SiteFilter};
use crate::resources::reconcile;
use crate::resources::sampler::{self, Sampler};
use crate::resources::telemetry::{Resolution, SeriesQuery};
use crate::state::AppState;

/// The listing size when the query names none, and the most it may ask for.
const DEFAULT_LIMIT: i64 = 100;
const MAX_LIMIT: i64 = 1000;

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/resources/sites", get(list_sites).post(post_site))
        .route("/resources/sites/{id}", get(get_site))
        .route("/resources/status", get(get_status))
        .route("/resources/series", get(get_series))
}

/// The sampler a request reads: the one layered on the router, else the process's own.
fn telemetry_of(layered: Option<Extension<Arc<Sampler>>>) -> Option<Arc<Sampler>> {
    layered.map(|Extension(s)| s).or_else(sampler::current)
}

/// `GET /resources/status`: latest values, each probe's health and the sampler's own cost.
async fn get_status(layered: Option<Extension<Arc<Sampler>>>) -> Response {
    let body = match telemetry_of(layered) {
        Some(sampler) => sampler.status(),
        None => json!({ "telemetry": "off", "values": [], "probes": [], "overhead": null }),
    };
    Json(body).into_response()
}

#[derive(Debug, Default, Deserialize)]
struct SeriesParams {
    series: Option<String>,
    scope: Option<String>,
    from: Option<i64>,
    to: Option<i64>,
    res: Option<String>,
}

/// `GET /resources/series?series=&from=&to=&res=` (plus an optional `scope`).
async fn get_series(
    layered: Option<Extension<Arc<Sampler>>>,
    params: Result<Query<SeriesParams>, QueryRejection>,
) -> Response {
    let Some(sampler) = telemetry_of(layered) else {
        return Json(json!({ "telemetry": "off", "points": [], "truncated": false }))
            .into_response();
    };
    let params = match params {
        Ok(Query(params)) => params,
        Err(rejection) => return bad_request(rejection.body_text()),
    };
    let Some(series) = params.series.filter(|s| !s.is_empty()) else {
        return bad_request("`series` is required");
    };
    let resolution = match params.res.map(|res| {
        serde_json::from_value::<Resolution>(Value::String(res.clone())).map_err(|_| res)
    }) {
        None => None,
        Some(Ok(resolution)) => Some(resolution),
        Some(Err(res)) => return bad_request(format!("unknown res `{res}`: ring, m1, m15 or d1")),
    };
    let query = SeriesQuery {
        series,
        scope: params.scope,
        from: params.from,
        to: params.to,
        resolution,
    };
    match sampler.series(&query, chrono::Utc::now().timestamp()).await {
        Ok(Some(result)) => {
            let mut body = json!(result);
            body["telemetry"] = json!("on");
            Json(body).into_response()
        }
        Ok(None) => Json(json!({
            "telemetry": "on",
            "points": [],
            "truncated": false,
            "reason": "resources.db is not open",
        }))
        .into_response(),
        Err(err) => internal(err),
    }
}

#[derive(Debug, Deserialize)]
struct SiteBody {
    kind: String,
    path: String,
    project_id: Option<String>,
    owner_kind: String,
    owner_id: Option<String>,
    created_by: Option<String>,
    cap_bytes: Option<u64>,
    retention: Option<Value>,
}

#[derive(Debug, Default, Deserialize)]
struct ListQuery {
    kind: Option<String>,
    project: Option<String>,
    state: Option<String>,
    limit: Option<i64>,
}

fn bad_request(message: impl Into<String>) -> Response {
    (
        StatusCode::BAD_REQUEST,
        Json(json!({ "error": message.into() })),
    )
        .into_response()
}

fn internal(err: impl std::fmt::Display) -> Response {
    tracing::warn!(error = %err, "resources: request failed");
    (
        StatusCode::INTERNAL_SERVER_ERROR,
        Json(json!({ "error": err.to_string() })),
    )
        .into_response()
}

/// `nucleos`, `tool:<name>` or anything else (`unknown`).
fn parse_creator(raw: Option<&str>) -> Creator {
    match raw {
        Some("nucleos") => Creator::Nucleos,
        Some(raw) => match raw.strip_prefix("tool:") {
            Some(name) if !name.is_empty() => Creator::Tool(name.to_string()),
            _ => Creator::Unknown,
        },
        None => Creator::Unknown,
    }
}

/// The directories a registered path may live under: the dev home, the data dir (which holds
/// `<data dir>/browsers`) and every project root the daemon has made worktrees for.
fn allowed_prefixes(roots: &reconcile::ManagedRoots) -> Vec<PathBuf> {
    let mut prefixes = vec![
        roots.dev_home.clone(),
        roots.data_dir.clone(),
        roots.data_dir.join("browsers"),
    ];
    prefixes.extend(roots.project_roots.iter().cloned());
    // An empty prefix would match every path.
    prefixes.retain(|p| p.is_absolute());
    prefixes
}

/// Why a path cannot be registered, or `None` when it can: it must be absolute, free of `..`,
/// and strictly inside one of the managed roots.
pub(crate) fn path_rejection(roots: &reconcile::ManagedRoots, path: &FsPath) -> Option<String> {
    if !path.is_absolute() {
        return Some(format!("path must be absolute: {}", path.display()));
    }
    if path.components().any(|c| matches!(c, Component::ParentDir)) {
        return Some(format!("path must not contain '..': {}", path.display()));
    }
    let normalized = ledger::normalize_path(&path.to_string_lossy());
    let inside = allowed_prefixes(roots).iter().any(|root| {
        let root = ledger::normalize_path(&root.to_string_lossy());
        let root = root.trim_end_matches('/');
        let rest = if cfg!(windows) {
            // Windows paths compare without regard to case.
            normalized
                .to_ascii_lowercase()
                .strip_prefix(&root.to_ascii_lowercase())
                .map(str::to_string)
        } else {
            normalized.strip_prefix(root).map(str::to_string)
        };
        rest.is_some_and(|rest| rest.starts_with('/') && rest.len() > 1)
    });
    if inside {
        None
    } else {
        Some(format!(
            "path is outside the managed roots: {}",
            path.display()
        ))
    }
}

/// The roots as the daemon sees them right now.
async fn current_roots(state: &AppState) -> Result<reconcile::ManagedRoots, String> {
    Ok(reconcile::ManagedRoots {
        dev_home: crate::tree_job::open::dev_home(),
        data_dir: crate::data_dir::data_dir()?,
        project_roots: reconcile::project_roots(&state.pool).await,
    })
}

fn spec_from(body: SiteBody) -> Result<SiteSpec, String> {
    let kind = SiteKind::parse(&body.kind).ok_or_else(|| format!("unknown kind: {}", body.kind))?;
    let owner_kind: OwnerKind = serde_json::from_value(Value::String(body.owner_kind.clone()))
        .map_err(|_| format!("unknown owner_kind: {}", body.owner_kind))?;
    let retention: Retention = match body.retention {
        Some(raw) => serde_json::from_value(raw).map_err(|e| format!("invalid retention: {e}"))?,
        None => kind.default_retention(),
    };
    Ok(SiteSpec {
        kind,
        path: PathBuf::from(&body.path),
        project_id: body.project_id,
        owner: Owner {
            kind: owner_kind,
            id: body.owner_id,
        },
        created_by: parse_creator(body.created_by.as_deref()),
        cap_bytes: body.cap_bytes.or_else(|| kind.default_cap_bytes()),
        retention,
    })
}

/// Registers a site without creating its directory. Idempotent by path: a second call answers
/// the same id with `created: false`.
async fn post_site(
    State(state): State<AppState>,
    body: Result<Json<SiteBody>, JsonRejection>,
) -> Response {
    let Json(body) = match body {
        Ok(body) => body,
        Err(rejection) => return bad_request(rejection.body_text()),
    };
    let spec = match spec_from(body) {
        Ok(spec) => spec,
        Err(message) => return bad_request(message),
    };
    let roots = match current_roots(&state).await {
        Ok(roots) => roots,
        Err(err) => return internal(err),
    };
    if let Some(message) = path_rejection(&roots, &spec.path) {
        return bad_request(message);
    }
    let existed = match ledger::get_by_path(&state.pool, &spec.path.to_string_lossy()).await {
        Ok(row) => row.is_some(),
        Err(err) => return internal(err),
    };
    let now = chrono::Utc::now().timestamp();
    match ledger::register(&state.pool, &spec, now).await {
        Ok(id) => Json(json!({ "id": id, "created": !existed })).into_response(),
        Err(err) => internal(err),
    }
}

async fn list_sites(
    State(state): State<AppState>,
    query: Result<Query<ListQuery>, QueryRejection>,
) -> Response {
    let query = match query {
        Ok(Query(query)) => query,
        Err(rejection) => return bad_request(rejection.body_text()),
    };
    let kind = match query.kind.as_deref() {
        Some(raw) => match SiteKind::parse(raw) {
            Some(kind) => Some(kind),
            None => return bad_request(format!("unknown kind: {raw}")),
        },
        None => None,
    };
    let site_state = match query.state.as_deref() {
        Some(raw) => match ledger::parse_state(raw) {
            Some(s) => Some(s),
            None => return bad_request(format!("unknown state: {raw}")),
        },
        None => None,
    };
    let filter = SiteFilter {
        kind,
        project: query.project,
        state: site_state,
    };
    let limit = query.limit.unwrap_or(DEFAULT_LIMIT).clamp(1, MAX_LIMIT);
    match ledger::list(&state.pool, &filter, limit).await {
        Ok(sites) => Json(json!({ "sites": sites })).into_response(),
        Err(err) => internal(err),
    }
}

async fn get_site(State(state): State<AppState>, Path(id): Path<i64>) -> Response {
    match ledger::get(&state.pool, id).await {
        Ok(Some(site)) => Json(site).into_response(),
        Ok(None) => (
            StatusCode::NOT_FOUND,
            Json(json!({ "error": format!("no site {id}") })),
        )
            .into_response(),
        Err(err) => internal(err),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::time::Duration;

    use axum::body::Body;
    use axum::http::Request;
    use tower::ServiceExt;

    async fn test_state() -> AppState {
        let (state, _runner) = crate::execution::runs::testkit::test_state_with_runner(
            Some(Duration::from_secs(5)),
            Duration::from_secs(600),
        )
        .await;
        state
    }

    /// Makes `root` a managed root the way the daemon learns one: a worktree row under it.
    async fn add_project_root(state: &AppState, root: &FsPath) {
        sqlx::query(
            "INSERT INTO worktrees (owner_kind, owner_id, project_id, project_root, path, branch, created_at)
             VALUES ('run', 1, 'alpha', ?, ?, 'run/1', '2026-12-01 00:00:00')",
        )
        .bind(root.to_string_lossy().into_owned())
        .bind(root.join("wt1").to_string_lossy().into_owned())
        .execute(&state.pool)
        .await
        .expect("insert a worktree row");
    }

    async fn send(state: &AppState, method: &str, uri: &str, body: Body) -> (StatusCode, Value) {
        let request = Request::builder()
            .method(method)
            .uri(uri)
            .header("Authorization", "Bearer test-token")
            .header("Content-Type", "application/json")
            .body(body)
            .unwrap();
        let response = routes()
            .with_state(state.clone())
            .oneshot(request)
            .await
            .unwrap();
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        (
            status,
            serde_json::from_slice(&bytes).unwrap_or(Value::Null),
        )
    }

    async fn post(state: &AppState, body: Value) -> (StatusCode, Value) {
        send(
            state,
            "POST",
            "/resources/sites",
            Body::from(body.to_string()),
        )
        .await
    }

    async fn get(state: &AppState, uri: &str) -> (StatusCode, Value) {
        send(state, "GET", uri, Body::empty()).await
    }

    fn site_body(path: &FsPath, kind: &str, project: Option<&str>) -> Value {
        json!({
            "kind": kind,
            "path": path.to_string_lossy(),
            "project_id": project,
            "owner_kind": "tool_shared",
            "created_by": "tool:browser",
        })
    }

    #[tokio::test]
    async fn external_client_registers_and_lists_a_site() {
        let state = test_state().await;
        let root = tempfile::tempdir().unwrap();
        add_project_root(&state, root.path()).await;
        let path = root.path().join("profiles").join("p1");

        let (status, first) = post(&state, site_body(&path, "browser_profile", None)).await;
        assert_eq!(status, StatusCode::OK, "{first}");
        assert_eq!(first["created"], json!(true));
        let id = first["id"].as_i64().unwrap();
        // Registering never creates the directory.
        assert!(!path.exists());

        let (status, list) = get(&state, "/resources/sites?kind=browser_profile").await;
        assert_eq!(status, StatusCode::OK);
        let sites = list["sites"].as_array().unwrap();
        assert!(sites.iter().any(|s| s["id"] == json!(id)), "{list}");

        let (status, site) = get(&state, &format!("/resources/sites/{id}")).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(site["kind"], json!("browser_profile"));
        assert_eq!(site["created_by"], json!("tool:browser"));
        assert_eq!(site["owner_kind"], json!("tool_shared"));
        // The kind's defaults apply when the body names none.
        let defaults: Value =
            serde_json::to_value(SiteKind::BrowserProfile.default_retention()).unwrap();
        assert_eq!(site["retention"], defaults);

        let (status, second) = post(&state, site_body(&path, "browser_profile", None)).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(second["created"], json!(false));
        assert_eq!(second["id"], json!(id));
    }

    #[tokio::test]
    async fn post_rejects_a_relative_path_an_unknown_kind_and_a_path_outside_managed_roots() {
        let state = test_state().await;
        let root = tempfile::tempdir().unwrap();
        add_project_root(&state, root.path()).await;
        // Not a tempdir: the temp dir may itself live under the dev home (a managed root).
        let outside = if cfg!(windows) {
            PathBuf::from(r"C:\Windows\nucleos-outside-managed-roots")
        } else {
            PathBuf::from("/usr/nucleos-outside-managed-roots")
        };

        let (status, _) = post(
            &state,
            site_body(FsPath::new("relative/dir"), "scratch", None),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);

        let (status, _) = post(
            &state,
            site_body(&root.path().join("x"), "no_such_kind", None),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);

        let (status, _) = post(&state, site_body(&outside.join("x"), "scratch", None)).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);

        // A `..` that climbs out of a managed root is outside it too.
        let climbing = root.path().join("..").join("elsewhere");
        let (status, _) = post(&state, site_body(&climbing, "scratch", None)).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);

        // The root itself is not a site inside it. The dev home is used rather than the tempdir
        // root, because the temp dir may itself live under the dev home and so be a site inside it.
        let dev_home = crate::tree_job::open::dev_home();
        let (status, _) = post(&state, site_body(&dev_home, "scratch", None)).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);

        let (_, list) = get(&state, "/resources/sites").await;
        assert_eq!(list["sites"], json!([]));
    }

    #[tokio::test]
    async fn get_unknown_id_is_404() {
        let state = test_state().await;
        let (status, _) = get(&state, "/resources/sites/987654").await;
        assert_eq!(status, StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn list_filters_by_project_and_state() {
        let state = test_state().await;
        let root = tempfile::tempdir().unwrap();
        add_project_root(&state, root.path()).await;
        let (_, a) = post(
            &state,
            site_body(&root.path().join("a"), "scratch", Some("alpha")),
        )
        .await;
        let (_, b) = post(
            &state,
            site_body(&root.path().join("b"), "scratch", Some("beta")),
        )
        .await;
        let b_id = b["id"].as_i64().unwrap();
        ledger::set_state(&state.pool, b_id, crate::resources::kinds::SiteState::Idle)
            .await
            .unwrap();

        let (_, alpha) = get(&state, "/resources/sites?project=alpha").await;
        let ids: Vec<_> = alpha["sites"]
            .as_array()
            .unwrap()
            .iter()
            .map(|s| s["id"].clone())
            .collect();
        assert_eq!(ids, vec![a["id"].clone()]);

        let (_, idle) = get(&state, "/resources/sites?state=idle").await;
        let ids: Vec<_> = idle["sites"]
            .as_array()
            .unwrap()
            .iter()
            .map(|s| s["id"].clone())
            .collect();
        assert_eq!(ids, vec![json!(b_id)]);

        let (_, none) = get(&state, "/resources/sites?project=alpha&state=idle").await;
        assert_eq!(none["sites"], json!([]));

        let (status, _) = get(&state, "/resources/sites?state=bogus").await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn endpoints_work_when_resources_enabled_is_false() {
        // The handlers never consult `ResourceConfig`: the ledger answers with the manager off,
        // which is the default configuration this test runs under.
        assert!(!crate::resources::config::ResourceConfig::defaults().enabled);
        let state = test_state().await;
        let root = tempfile::tempdir().unwrap();
        add_project_root(&state, root.path()).await;
        let (status, posted) =
            post(&state, site_body(&root.path().join("c"), "scratch", None)).await;
        assert_eq!(status, StatusCode::OK, "{posted}");
        let (status, _) = get(&state, &format!("/resources/sites/{}", posted["id"])).await;
        assert_eq!(status, StatusCode::OK);
        let (status, _) = get(&state, "/resources/sites").await;
        assert_eq!(status, StatusCode::OK);
    }

    #[test]
    fn data_dir_and_dev_home_are_managed_roots() {
        let base = std::env::temp_dir();
        let roots = reconcile::ManagedRoots {
            dev_home: base.join("dev-home"),
            data_dir: base.join("data-dir"),
            project_roots: vec![],
        };
        assert!(
            path_rejection(&roots, &base.join("data-dir").join("browsers").join("p")).is_none()
        );
        assert!(path_rejection(&roots, &base.join("dev-home").join("scratch")).is_none());
        // A sibling sharing a name prefix is not inside the root.
        assert!(path_rejection(&roots, &base.join("dev-home-2").join("x")).is_some());
    }

    async fn get_with_sampler(
        state: &AppState,
        sampler: Arc<Sampler>,
        uri: &str,
    ) -> (StatusCode, Value) {
        let request = Request::builder().uri(uri).body(Body::empty()).unwrap();
        let response = routes()
            .layer(Extension(sampler))
            .with_state(state.clone())
            .oneshot(request)
            .await
            .unwrap();
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        (
            status,
            serde_json::from_slice(&bytes).unwrap_or(Value::Null),
        )
    }

    #[tokio::test]
    async fn telemetry_routes_answer_and_say_so_when_telemetry_is_off() {
        let state = test_state().await;
        let (status, body) = get(&state, "/resources/status").await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["telemetry"], "off");
        assert_eq!(body["probes"], json!([]));
        let (status, body) = get(&state, "/resources/series?series=cpu_pct").await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["telemetry"], "off");
        assert_eq!(body["points"], json!([]));
    }

    #[tokio::test]
    async fn status_and_series_answer_from_the_sampler() {
        let state = test_state().await;
        let dir = tempfile::tempdir().unwrap();
        let sampler = Arc::new(Sampler::new(&[]));
        sampler.attach_db(
            crate::resources::samples_db::open(dir.path())
                .await
                .unwrap(),
        );

        let (status, body) = get_with_sampler(&state, sampler.clone(), "/resources/status").await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["telemetry"], "on");
        assert_eq!(body["overhead"]["cpu_limit_pct"], sampler::CPU_LIMIT_PCT);
        for later in ["budget", "grants", "queue", "ladder"] {
            assert!(
                body.get(later).is_none(),
                "{later} belongs to a later phase"
            );
        }

        let uri = "/resources/series?series=cpu_pct&from=0&to=100&res=m1";
        let (status, body) = get_with_sampler(&state, sampler.clone(), uri).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["resolution"], "m1");
        assert_eq!(body["points"], json!([]));

        for uri in [
            "/resources/series",
            "/resources/series?series=cpu_pct&res=hourly",
            "/resources/series?series=cpu_pct&from=yesterday",
        ] {
            let (status, _) = get_with_sampler(&state, sampler.clone(), uri).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{uri}");
        }
    }
}
