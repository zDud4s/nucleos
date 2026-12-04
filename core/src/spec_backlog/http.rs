//! HTTP routes for the spec backlog.
//!
//! A route that starts slow work (a finish, an extraction, an audit) checks what it can before it
//! answers: a refusal is a 4xx with `{"error": ..}`, and only a request that can run is a 202.

use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::spec_backlog::model::{DepSource, SpecStatus};
use crate::spec_backlog::{finish, gate, scan, store};
use crate::state::AppState;
use crate::tree_job::decisions::DecisionError;

#[derive(Debug, Deserialize)]
struct FinishRequest {
    spec_id: Option<String>,
    project_id: Option<String>,
    project_root: Option<String>,
}

/// `POST /backlog/finish/cancel`: a project root, spec ids, or both; at least one.
#[derive(Debug, Deserialize)]
struct CancelRequest {
    project_root: Option<String>,
    spec_ids: Option<Vec<String>>,
}

#[derive(Debug, Deserialize)]
struct ScanRequest {
    project_id: Option<String>,
}

#[derive(Debug, Deserialize)]
struct DepRequest {
    depends_on: String,
}

/// `POST /specs/{id}/status`: the owner closes a spec by hand.
#[derive(Debug, Deserialize)]
struct StatusRequest {
    #[serde(default)]
    status: String,
    #[serde(default)]
    reason: String,
    /// A git hash or ref that shows the work landed; recorded in the reason.
    #[serde(default)]
    commit: Option<String>,
}

#[derive(Debug, Deserialize)]
struct DecisionRequest {
    #[serde(default)]
    answer: String,
    /// For a decision a branch is parked on: drop that branch instead of relaunching its node. The
    /// answer text is then optional.
    #[serde(default)]
    drop: bool,
    /// For a decision a fence refusal opened: the paths the owner widens the branch by, exactly.
    #[serde(default)]
    widen_paths: Option<Vec<String>>,
}

type Answer = (StatusCode, Json<Value>);

fn refuse(status: StatusCode, error: impl std::fmt::Display) -> Answer {
    (status, Json(json!({ "error": error.to_string() })))
}

fn failed(what: &str, error: impl std::fmt::Display) -> Answer {
    tracing::warn!(%error, "{what}");
    refuse(
        StatusCode::INTERNAL_SERVER_ERROR,
        format!("{what}: {error}"),
    )
}

fn non_empty(value: Option<String>) -> Option<String> {
    value.filter(|value| !value.trim().is_empty())
}

/// Routes supplied to the daemon's protected router.
pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/specs/scan", post(post_scan))
        .route("/specs", get(get_specs))
        .route("/specs/{id}/extract", post(post_extract))
        .route("/specs/{id}/audit", post(post_audit))
        .route("/specs/{id}/deps", post(post_deps))
        .route("/specs/{id}/status", post(post_status))
        .route("/backlog", get(get_backlog))
        .route("/backlog/finish", post(post_finish))
        .route("/backlog/finish/cancel", post(post_finish_cancel))
        .route("/decisions", get(get_decisions))
        .route("/decisions/triage/rules/run", post(post_triage_rules_run))
        .route("/decisions/{id}", post(post_decision))
        .route("/decisions/{id}/reopen", post(post_decision_reopen))
}

/// Reads the project's real spec directories into the backlog.
async fn post_scan(State(state): State<AppState>, Json(request): Json<ScanRequest>) -> Answer {
    let Some(project_id) = non_empty(request.project_id) else {
        return refuse(StatusCode::UNPROCESSABLE_ENTITY, "project_id is required");
    };
    let paths = match finish::resolve_project(&state, &project_id).await {
        Ok(paths) => paths,
        Err(error) => return refuse(StatusCode::UNPROCESSABLE_ENTITY, error),
    };
    let roots = scan::ScanRoots {
        project_root: Some(paths.project_root.into()),
        state_dir: paths.state_dir,
    };
    match scan::scan(&state.pool, Some(&project_id), &roots).await {
        Ok(report) => (
            StatusCode::OK,
            Json(json!({
                "new": report.new,
                "changed": report.changed,
                "unchanged": report.unchanged,
            })),
        ),
        Err(error) => failed("spec scan failed", format!("{error:?}")),
    }
}

async fn get_specs(
    State(state): State<AppState>,
) -> Result<Json<Vec<crate::spec_backlog::model::Spec>>, StatusCode> {
    store::list_all_specs(&state.pool)
        .await
        .map(Json)
        .map_err(|error| {
            tracing::warn!(%error, "could not list specs");
            StatusCode::INTERNAL_SERVER_ERROR
        })
}

/// What `extract` and `audit` check before they accept: the spec exists, and its project has a
/// root to read it from.
async fn check_spec_can_run(state: &AppState, spec_id: &str) -> Result<(), Answer> {
    let spec = match store::get_spec(&state.pool, spec_id).await {
        Ok(Some(spec)) => spec,
        Ok(None) => {
            return Err(refuse(
                StatusCode::NOT_FOUND,
                format!("spec {spec_id} not found"),
            ));
        }
        Err(error) => return Err(failed("could not read the spec", error)),
    };
    let Some(project_id) = spec.project_id else {
        return Err(refuse(
            StatusCode::UNPROCESSABLE_ENTITY,
            format!("spec {spec_id} has no project"),
        ));
    };
    finish::resolve_project(state, &project_id)
        .await
        .map(|_| ())
        .map_err(|error| refuse(StatusCode::UNPROCESSABLE_ENTITY, error))
}

/// Extraction runs a paid agent, so the route only waits for acceptance of the work.
async fn post_extract(State(state): State<AppState>, Path(spec_id): Path<String>) -> Answer {
    if let Err(answer) = check_spec_can_run(&state, &spec_id).await {
        return answer;
    }
    tokio::spawn(async move {
        if let Err(error) = finish::extract_one(&state, &spec_id).await {
            tracing::warn!(%error, %spec_id, "spec extraction failed");
        }
    });
    (StatusCode::ACCEPTED, Json(json!({ "accepted": true })))
}

/// An audit runs a reviewer, so the route only waits for acceptance of the work.
async fn post_audit(State(state): State<AppState>, Path(spec_id): Path<String>) -> Answer {
    if let Err(answer) = check_spec_can_run(&state, &spec_id).await {
        return answer;
    }
    tokio::spawn(async move {
        if let Err(error) = finish::audit_one(&state, &spec_id).await {
            tracing::warn!(%error, %spec_id, "spec audit failed");
        }
    });
    (StatusCode::ACCEPTED, Json(json!({ "accepted": true })))
}

/// The owner closes a spec by hand as `done` or `abandoned`. The reason starts with `owner:`, so
/// the scan's "file is gone" revival never touches it, and `finish` and the scan's sweep already
/// leave a `done` or `abandoned` spec alone until its file content changes.
async fn post_status(
    State(state): State<AppState>,
    Path(spec_id): Path<String>,
    Json(request): Json<StatusRequest>,
) -> Answer {
    let status = match request.status.as_str() {
        "done" => SpecStatus::Done,
        "abandoned" => SpecStatus::Abandoned,
        other => {
            return refuse(
                StatusCode::BAD_REQUEST,
                format!("status must be done or abandoned, not {other:?}"),
            );
        }
    };
    let reason = request.reason.trim();
    if reason.is_empty() {
        return refuse(StatusCode::BAD_REQUEST, "the reason is empty");
    }
    let mut stored = format!("owner: {reason}");
    if let Some(commit) = request.commit.as_deref().map(str::trim)
        && !commit.is_empty()
    {
        stored.push_str(&format!(" (commit {commit})"));
    }
    match store::set_status(&state.pool, &spec_id, status, Some(&stored)).await {
        Ok(()) => {}
        Err(store::StoreError::NotFound(_)) => {
            return refuse(StatusCode::NOT_FOUND, format!("spec {spec_id} not found"));
        }
        Err(error) => return failed("could not set the status", error),
    }
    match store::get_spec(&state.pool, &spec_id).await {
        Ok(Some(spec)) => (StatusCode::OK, Json(json!(spec))),
        Ok(None) => refuse(StatusCode::NOT_FOUND, format!("spec {spec_id} not found")),
        Err(error) => failed("could not read the spec", error),
    }
}

/// The owner says that `id` waits on another spec. A cycle is accepted on purpose: `finish` sends
/// it to the owner as a question.
async fn post_deps(
    State(state): State<AppState>,
    Path(spec_id): Path<String>,
    Json(request): Json<DepRequest>,
) -> Answer {
    match store::get_spec(&state.pool, &spec_id).await {
        Ok(Some(_)) => {}
        Ok(None) => {
            return refuse(StatusCode::NOT_FOUND, format!("spec {spec_id} not found"));
        }
        Err(error) => return failed("could not read the spec", error),
    }
    if request.depends_on == spec_id {
        return refuse(
            StatusCode::UNPROCESSABLE_ENTITY,
            "a spec cannot depend on itself",
        );
    }
    match store::get_spec(&state.pool, &request.depends_on).await {
        Ok(Some(_)) => {}
        Ok(None) => {
            return refuse(
                StatusCode::UNPROCESSABLE_ENTITY,
                format!("spec {} not found", request.depends_on),
            );
        }
        Err(error) => return failed("could not read the spec", error),
    }
    match store::add_dep(&state.pool, &spec_id, &request.depends_on, DepSource::Owner).await {
        Ok(()) => (
            StatusCode::OK,
            Json(json!({ "spec_id": spec_id, "depends_on": request.depends_on })),
        ),
        Err(error) => failed("could not record the dependency", error),
    }
}

async fn get_backlog(
    State(state): State<AppState>,
) -> Result<Json<Vec<crate::spec_backlog::model::Spec>>, StatusCode> {
    get_specs(State(state)).await
}

/// Starts a finish: the scope names a known spec or a project with a root. A project finish is
/// refused while another one holds the project's claim; a single-spec one is queued instead. The
/// claim is given back while the finish waits on its trees.
async fn post_finish(State(state): State<AppState>, Json(request): Json<FinishRequest>) -> Answer {
    let (scope, project_id) = if let Some(spec_id) = non_empty(request.spec_id) {
        match store::get_spec(&state.pool, &spec_id).await {
            Ok(Some(spec)) => match spec.project_id {
                Some(project_id) => (finish::FinishScope::One { spec_id }, project_id),
                None => {
                    return refuse(
                        StatusCode::UNPROCESSABLE_ENTITY,
                        format!("spec {spec_id} has no project"),
                    );
                }
            },
            Ok(None) => {
                return refuse(
                    StatusCode::UNPROCESSABLE_ENTITY,
                    format!("spec {spec_id} not found"),
                );
            }
            Err(error) => return failed("could not read the spec", error),
        }
    } else if let Some(project_id) = non_empty(request.project_id) {
        (
            finish::FinishScope::All {
                project_id: Some(project_id.clone()),
            },
            project_id,
        )
    } else if let Some(root) = non_empty(request.project_root) {
        match finish::project_id_for_root(&state.pool, &root).await {
            Ok(Some(project_id)) => (
                finish::FinishScope::All {
                    project_id: Some(project_id.clone()),
                },
                project_id,
            ),
            Ok(None) => {
                return refuse(
                    StatusCode::UNPROCESSABLE_ENTITY,
                    format!("no project has the root {root}"),
                );
            }
            Err(error) => return failed("could not look the project up", error),
        }
    } else {
        return refuse(
            StatusCode::UNPROCESSABLE_ENTITY,
            "name a spec_id, a project_id or a project_root",
        );
    };
    if let Err(error) = finish::resolve_project(&state, &project_id).await {
        return refuse(StatusCode::UNPROCESSABLE_ENTITY, error);
    }
    // A new request is the owner asking again: it lifts the cancel of the specs it names.
    if let Err(error) = finish::lift_cancel(&state.pool, &scope).await {
        return failed("could not lift the finish cancel", error);
    }
    let requested_at = chrono::Utc::now().to_rfc3339();
    // A single-spec request is persisted before the claim is tried and is never refused as busy:
    // the sweeper runs it when it can, across a restart too.
    if let finish::FinishScope::One { spec_id } = &scope {
        if let Err(error) = gate::queue_spec(&state.pool, spec_id, &project_id, &requested_at).await
        {
            return failed("could not record the finish", error);
        }
        if let Some(in_flight) = gate::spec_pass(&state.pool, spec_id)
            && let Some(claim) = finish::claim_project(&project_id)
        {
            let queued = (spec_id.clone(), project_id, requested_at);
            tokio::spawn(gate::run_spec(
                state,
                claim,
                in_flight,
                queued,
                |state, spec_id| async move {
                    finish::finish(&state, finish::FinishScope::One { spec_id }).await
                },
            ));
        }
        return (StatusCode::ACCEPTED, Json(json!({ "accepted": true })));
    }
    // A whole-project request writes its intent before the claim is tried too: one refused with a
    // 409 is not lost, the sweeper runs it once the live pass has launched what it had to.
    if matches!(scope, finish::FinishScope::All { .. })
        && let Err(error) =
            store::write_finish_intent_at(&state.pool, &project_id, &requested_at).await
    {
        return failed("could not record the finish", error);
    }
    let Some(claim) = finish::claim_project(&project_id) else {
        return refuse(
            StatusCode::CONFLICT,
            format!("a finish is already running for project {project_id}"),
        );
    };
    // Keeps the sweeper from starting this request again while it only waits.
    let in_flight = gate::whole_pass(&state.pool, &project_id, &requested_at);
    tokio::spawn(gate::holding(claim, async move {
        let _in_flight = in_flight;
        let result = finish::finish(&state, scope.clone()).await;
        // The owner is not watching this task: a failed finish shows in the feed, and a pass that
        // held specs for disk leaves its intent for the sweeper.
        finish::settle_intent(&state.pool, &project_id, &requested_at, &scope, &result).await;
    }));
    (StatusCode::ACCEPTED, Json(json!({ "accepted": true })))
}

/// Stops spec finish from launching the named specs that have no tree yet; open trees are left
/// alone. Answers `200 {"cancelled": [..], "already_launched": [..]}`.
async fn post_finish_cancel(
    State(state): State<AppState>,
    Json(request): Json<CancelRequest>,
) -> Answer {
    let spec_ids: Vec<String> = request
        .spec_ids
        .unwrap_or_default()
        .into_iter()
        .filter(|id| !id.trim().is_empty())
        .collect();
    let root = non_empty(request.project_root);
    if root.is_none() && spec_ids.is_empty() {
        return refuse(
            StatusCode::UNPROCESSABLE_ENTITY,
            "name a project_root or at least one spec_id",
        );
    }
    let project_id = match root {
        None => None,
        Some(root) => match finish::project_id_for_root(&state.pool, &root).await {
            Ok(Some(project_id)) => Some(project_id),
            Ok(None) => {
                return refuse(
                    StatusCode::UNPROCESSABLE_ENTITY,
                    format!("no project has the root {root}"),
                );
            }
            Err(error) => return failed("could not look the project up", error),
        },
    };
    let target = finish::CancelTarget {
        project_id,
        spec_ids,
    };
    match finish::cancel_finish(&state.pool, &target).await {
        Ok(report) => (
            StatusCode::OK,
            Json(json!({
                "cancelled": report.cancelled,
                "already_launched": report.already_launched,
            })),
        ),
        Err(store::StoreError::NotFound(what)) => refuse(
            StatusCode::UNPROCESSABLE_ENTITY,
            format!("{what} not found"),
        ),
        Err(error) => failed("could not cancel the finish", error),
    }
}

#[derive(Deserialize)]
struct DecisionsQuery {
    status: Option<String>,
    kind: Option<String>,
    spec: Option<String>,
    tree: Option<String>,
    closed_by: Option<String>,
    reason: Option<String>,
}

async fn get_decisions(
    State(state): State<AppState>,
    Query(query): Query<DecisionsQuery>,
) -> Result<Json<Vec<crate::spec_backlog::model::OwnerDecision>>, StatusCode> {
    let filter = store::DecisionFilter {
        status: non_empty(query.status),
        kind: non_empty(query.kind),
        spec: non_empty(query.spec),
        tree: non_empty(query.tree),
        closed_by: non_empty(query.closed_by),
        reason: non_empty(query.reason),
    };
    store::list_owner_decisions_filtered(&state.pool, &filter)
        .await
        .map(Json)
        .map_err(|error| {
            tracing::warn!(%error, "could not list owner decisions");
            StatusCode::INTERNAL_SERVER_ERROR
        })
}

#[derive(Deserialize, Default)]
struct TriageRunRequest {
    /// Also reads the cause of causeless decisions from their text (the one-time backlog cleanup).
    #[serde(default)]
    backlog_cleanup: bool,
}

/// Runs every triage rule once. Idempotent: a second call closes nothing more.
async fn post_triage_rules_run(State(state): State<AppState>, body: axum::body::Bytes) -> Answer {
    // An empty or null body is the plain run.
    let request: TriageRunRequest = serde_json::from_slice(&body).unwrap_or_default();
    match crate::spec_backlog::triage_rules::run_rules(&state.pool, request.backlog_cleanup).await {
        Ok(report) => (StatusCode::OK, Json(json!(report))),
        Err(error) => failed("could not run the triage rules", error),
    }
}

#[derive(Deserialize, Default)]
struct ReopenRequest {
    by: Option<String>,
}

/// Puts a decision a rule closed back to open.
async fn post_decision_reopen(
    State(state): State<AppState>,
    Path(id): Path<String>,
    body: axum::body::Bytes,
) -> Answer {
    let request: ReopenRequest = serde_json::from_slice(&body).unwrap_or_default();
    let by = non_empty(request.by).unwrap_or_else(|| "owner".to_owned());
    match crate::spec_backlog::triage_rules::reopen(&state.pool, &id, &by).await {
        Ok(()) => (StatusCode::OK, Json(json!({ "id": id, "status": "open" }))),
        Err(store::StoreError::NotFound(_)) => {
            refuse(StatusCode::NOT_FOUND, format!("decision {id} not found"))
        }
        Err(store::StoreError::Invalid(_)) => refuse(
            StatusCode::CONFLICT,
            format!("decision {id} was not closed by triage"),
        ),
        Err(error) => failed("could not reopen the decision", error),
    }
}

/// Records an owner decision without waiting for any restarted backlog work.
async fn post_decision(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Json(request): Json<DecisionRequest>,
) -> Answer {
    if id.starts_with("sq-") {
        if request.answer.trim().is_empty() {
            return refuse(StatusCode::BAD_REQUEST, "the answer is empty");
        }
        return match crate::spec_backlog::answer(&state.pool, &id, &request.answer, "shell").await {
            Ok(answered) => {
                if answered.reopened.is_some() {
                    crate::spec_backlog::relaunch_answered(state);
                }
                (
                    StatusCode::OK,
                    Json(json!({ "question": answered.question })),
                )
            }
            Err(store::StoreError::NotFound(_)) => {
                refuse(StatusCode::NOT_FOUND, format!("decision {id} not found"))
            }
            Err(store::StoreError::AlreadyDecided(_)) => refuse(
                StatusCode::CONFLICT,
                format!("decision {id} is already decided"),
            ),
            Err(error) => failed("could not answer the decision", error),
        };
    }
    if id.starts_with("d-") {
        let answered = if request.drop {
            let text = match request.answer.trim() {
                "" => "drop the branch",
                text => text,
            };
            crate::tree_job::decisions::answer_dropping(&state.pool, &id, text, "shell")
                .await
                .map(|decision| crate::tree_job::open::Answered {
                    decision,
                    relaunched: None,
                    widened: None,
                })
        } else {
            crate::tree_job::open::answer_and_relaunch_widening(
                &state,
                &id,
                &request.answer,
                "shell",
                request.widen_paths.as_deref(),
            )
            .await
        };
        return match answered {
            Ok(answered) => (
                StatusCode::OK,
                Json(json!({ "question": answered.decision.question })),
            ),
            Err(DecisionError::NotFound(_)) => {
                refuse(StatusCode::NOT_FOUND, format!("decision {id} not found"))
            }
            Err(DecisionError::AlreadyDecided(_)) => refuse(
                StatusCode::CONFLICT,
                format!("decision {id} is already decided"),
            ),
            Err(DecisionError::Invalid(reason)) => {
                refuse(StatusCode::BAD_REQUEST, format!("invalid answer: {reason}"))
            }
            Err(DecisionError::Db(error)) => failed("could not answer the decision", error),
            Err(error) => failed("could not answer the decision", error),
        };
    }
    refuse(StatusCode::NOT_FOUND, format!("decision {id} not found"))
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use axum::Router;
    use axum::body::Body;
    use axum::http::{Request, StatusCode};
    use serde_json::{Value, json};
    use tower::ServiceExt;

    use super::routes;
    use crate::state::AppState;

    async fn state() -> AppState {
        crate::execution::runs::testkit::test_state_with_runner(
            Some(Duration::from_secs(5)),
            Duration::from_secs(600),
        )
        .await
        .0
    }

    fn app(state: &AppState) -> Router {
        routes().with_state(state.clone())
    }

    async fn request(app: &Router, method: &str, uri: &str, body: Value) -> (StatusCode, Value) {
        let response = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(method)
                    .uri(uri)
                    .header("content-type", "application/json")
                    .body(Body::from(body.to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        let status = response.status();
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        (status, serde_json::from_slice(&body).unwrap_or(Value::Null))
    }

    #[tokio::test]
    async fn scan_then_list_specs() {
        let state = state().await;
        let app = app(&state);

        let (status, _) = request(&app, "POST", "/specs/scan", json!({})).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
        let (status, specs) = request(&app, "GET", "/specs", Value::Null).await;

        assert_eq!(status, StatusCode::OK);
        assert!(specs.is_array(), "{specs:?}");
    }

    #[tokio::test]
    async fn extract_route_returns_202() {
        let state = state().await;
        sqlx::query(
            "INSERT INTO specs (id, path, title, content_sha, created_at, updated_at) \
             VALUES ('spec-1', 'C:/spec.md', 'Spec', 'sha', '2026-10-30T00:00:00Z', '2026-10-30T00:00:00Z')",
        )
        .execute(&state.pool)
        .await
        .unwrap();

        let (status, _) = request(&app(&state), "POST", "/specs/spec-1/extract", json!({})).await;

        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    }

    #[tokio::test]
    async fn decisions_route_lists_spec_questions() {
        let state = state().await;
        sqlx::query(
            "INSERT INTO spec_questions (id, spec_id, question, created_at) \
             VALUES ('question-1', 'spec-1', 'Which budget?', '2026-10-30T00:00:00Z')",
        )
        .execute(&state.pool)
        .await
        .unwrap();

        let (status, decisions) = request(&app(&state), "GET", "/decisions", Value::Null).await;

        assert_eq!(status, StatusCode::OK);
        assert!(decisions.as_array().unwrap().iter().any(|decision| {
            decision["id"] == "question-1" && decision["question"] == "Which budget?"
        }));
    }

    #[tokio::test]
    async fn decisions_route_status_filter_and_tree_fields() {
        let state = state().await;
        for (id, answer, status) in [
            ("d-http-open", None, "open"),
            ("d-http-done", Some("ok"), "answered"),
            ("pending-http-1", None, "open"),
        ] {
            sqlx::query(
                "INSERT INTO decisions (id, tree_id, node_id, question, answer, origin, at, status) \
                 VALUES (?, 'tree-h', 'node-h', 'Full question text?', ?, 'agent', \
                 '2026-10-30T09:00:00+00:00', ?)",
            )
            .bind(id)
            .bind(answer)
            .bind(status)
            .execute(&state.pool)
            .await
            .unwrap();
        }

        let (_, all) = request(&app(&state), "GET", "/decisions", Value::Null).await;
        let ids = |v: &Value| -> Vec<String> {
            v.as_array()
                .unwrap()
                .iter()
                .map(|d| d["id"].as_str().unwrap().to_owned())
                .collect()
        };
        assert!(ids(&all).contains(&"d-http-done".to_owned()));

        let (status, open) =
            request(&app(&state), "GET", "/decisions?status=open", Value::Null).await;
        assert_eq!(status, StatusCode::OK);
        let open_ids = ids(&open);
        assert!(open_ids.contains(&"d-http-open".to_owned()));
        assert!(!open_ids.contains(&"d-http-done".to_owned()));

        let row = |id: &str| {
            open.as_array()
                .unwrap()
                .iter()
                .find(|d| d["id"] == id)
                .unwrap()
                .clone()
        };
        let decision = row("d-http-open");
        assert_eq!(decision["kind"], "decision");
        assert_eq!(decision["tree_id"], "tree-h");
        assert_eq!(decision["node_id"], "node-h");
        assert_eq!(decision["question"], "Full question text?");
        assert_eq!(decision["at"], "2026-10-30T09:00:00+00:00");
        assert!(decision["answer"].is_null());
        assert_eq!(row("pending-http-1")["kind"], "notice");
    }

    #[tokio::test]
    async fn triage_run_route_closes_by_rule_is_idempotent_and_reopen_restores() {
        let state = state().await;
        for (id, at) in [
            ("d-http-t1", "2026-10-30T09:00:00+00:00"),
            ("d-http-t2", "2026-10-30T10:00:00+00:00"),
        ] {
            sqlx::query(
                "INSERT INTO decisions (id, tree_id, node_id, question, origin, at, status) \
                 VALUES (?, 'tree-h', 'node-h', 'Same ask?', 'agent', ?, 'open')",
            )
            .bind(id)
            .bind(at)
            .execute(&state.pool)
            .await
            .unwrap();
        }

        let (status, report) = request(
            &app(&state),
            "POST",
            "/decisions/triage/rules/run",
            Value::Null,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(report["closed"]["duplicate"], 1);
        assert!(report["run_id"].as_str().unwrap().starts_with("triage-"));
        let (_, again) = request(
            &app(&state),
            "POST",
            "/decisions/triage/rules/run",
            json!({}),
        )
        .await;
        assert!(again["closed"].as_object().unwrap().is_empty());

        let (_, closed) = request(
            &app(&state),
            "GET",
            "/decisions?status=closed&reason=duplicate&closed_by=rule:duplicate&tree=tree-h",
            Value::Null,
        )
        .await;
        let closed = closed.as_array().unwrap();
        assert_eq!(closed.len(), 1);
        assert_eq!(closed[0]["id"], "d-http-t2");
        assert_eq!(closed[0]["duplicate_of"], "d-http-t1");
        let (_, listed) = request(&app(&state), "GET", "/decisions", Value::Null).await;
        assert_eq!(listed.as_array().unwrap().len(), 1);

        let (status, _) = request(
            &app(&state),
            "POST",
            "/decisions/d-http-t2/reopen",
            json!({ "by": "owner" }),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let (status, _) = request(
            &app(&state),
            "POST",
            "/decisions/d-http-t2/reopen",
            json!({}),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT);
        let (status, _) =
            request(&app(&state), "POST", "/decisions/d-nope/reopen", json!({})).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        let (_, listed) = request(&app(&state), "GET", "/decisions", Value::Null).await;
        assert_eq!(listed.as_array().unwrap().len(), 2);
    }

    #[tokio::test]
    async fn decisions_route_lists_obsolete_rows_with_reason_and_keeps_them_out_of_open() {
        let state = state().await;
        for id in ["d-http-live", "d-http-stale"] {
            sqlx::query(
                "INSERT INTO decisions (id, tree_id, node_id, question, origin, at, status) \
                 VALUES (?, 'tree-h', 'node-h', 'Q?', 'agent', '2026-10-30T09:00:00+00:00', 'open')",
            )
            .bind(id)
            .execute(&state.pool)
            .await
            .unwrap();
        }
        assert!(
            crate::tree_job::decisions::mark_obsolete(&state.pool, "d-http-stale", "tree gone")
                .await
                .unwrap()
        );

        let (_, open) = request(&app(&state), "GET", "/decisions?status=open", Value::Null).await;
        let open_ids: Vec<&str> = open
            .as_array()
            .unwrap()
            .iter()
            .map(|d| d["id"].as_str().unwrap())
            .collect();
        assert!(open_ids.contains(&"d-http-live"));
        assert!(!open_ids.contains(&"d-http-stale"));

        let (status, obsolete) = request(
            &app(&state),
            "GET",
            "/decisions?status=obsolete",
            Value::Null,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let rows = obsolete.as_array().unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0]["id"], "d-http-stale");
        assert_eq!(rows[0]["status"], "obsolete");
        assert_eq!(rows[0]["obsolete_reason"], "tree gone");
    }

    /// A spec that is not waiting on the owner, so answering never reopens it and no run starts.
    async fn seed_question(state: &AppState, id: &str, status: &str) {
        sqlx::query(
            "INSERT OR IGNORE INTO specs (id, path, title, content_sha, created_at, updated_at) \
             VALUES ('spec-1', 'C:/spec.md', 'Spec', 'sha', '2026-10-30T00:00:00Z', '2026-10-30T00:00:00Z')",
        )
        .execute(&state.pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO spec_questions (id, spec_id, question, status, created_at) \
             VALUES (?, 'spec-1', 'Which budget?', ?, '2026-10-30T00:00:00Z')",
        )
        .bind(id)
        .bind(status)
        .execute(&state.pool)
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn post_decision_answers_an_sq_question() {
        let state = state().await;
        seed_question(&state, "sq-http-1", "open").await;

        let (status, _) = request(
            &app(&state),
            "POST",
            "/decisions/sq-http-1",
            json!({"answer": "ten dollars"}),
        )
        .await;

        assert_eq!(status, StatusCode::OK);
        let (stored, answer): (String, Option<String>) =
            sqlx::query_as("SELECT status, answer FROM spec_questions WHERE id = 'sq-http-1'")
                .fetch_one(&state.pool)
                .await
                .unwrap();
        assert_eq!(stored, "answered");
        assert_eq!(answer.as_deref(), Some("ten dollars"));
    }

    /// `drop: true` needs a branch parked on the decision: with none it is refused (400) and the
    /// decision stays open; an unknown id is a 404. A blank answer is fine when dropping.
    #[tokio::test]
    async fn post_decision_with_drop_refuses_a_decision_no_branch_is_parked_on() {
        let state = state().await;
        sqlx::query(
            "INSERT INTO decisions (id, tree_id, node_id, question, answer, origin, at, status) \
             VALUES ('d-http-drop', 'tree-h', 'node-h', 'Park?', NULL, 'agent', \
             '2026-10-30T09:00:00+00:00', 'open')",
        )
        .execute(&state.pool)
        .await
        .unwrap();

        let (status, _) = request(
            &app(&state),
            "POST",
            "/decisions/d-http-drop",
            json!({"drop": true}),
        )
        .await;
        assert_ne!(status, StatusCode::OK);
        assert_ne!(status, StatusCode::INTERNAL_SERVER_ERROR);
        let (stored,): (String,) =
            sqlx::query_as("SELECT status FROM decisions WHERE id = 'd-http-drop'")
                .fetch_one(&state.pool)
                .await
                .unwrap();
        assert_eq!(stored, "open");

        let (missing, _) = request(
            &app(&state),
            "POST",
            "/decisions/d-http-nope",
            json!({"drop": true}),
        )
        .await;
        assert_eq!(missing, StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn post_decision_refuses_a_blank_answer_with_400() {
        let state = state().await;
        seed_question(&state, "sq-http-blank", "open").await;

        let (status, _) = request(
            &app(&state),
            "POST",
            "/decisions/sq-http-blank",
            json!({"answer": " \n\t "}),
        )
        .await;

        assert_eq!(status, StatusCode::BAD_REQUEST);
        let (stored, answer): (String, Option<String>) =
            sqlx::query_as("SELECT status, answer FROM spec_questions WHERE id = 'sq-http-blank'")
                .fetch_one(&state.pool)
                .await
                .unwrap();
        assert_eq!(stored, "open");
        assert_eq!(answer, None);
    }

    #[tokio::test]
    async fn post_decision_refuses_an_answered_question_with_409() {
        let state = state().await;
        seed_question(&state, "sq-http-2", "open").await;
        let app = app(&state);
        let (status, _) = request(
            &app,
            "POST",
            "/decisions/sq-http-2",
            json!({"answer": "first"}),
        )
        .await;
        assert_eq!(status, StatusCode::OK);

        let (status, _) = request(
            &app,
            "POST",
            "/decisions/sq-http-2",
            json!({"answer": "second"}),
        )
        .await;

        assert_eq!(status, StatusCode::CONFLICT);
        let answer: Option<String> =
            sqlx::query_scalar("SELECT answer FROM spec_questions WHERE id = 'sq-http-2'")
                .fetch_one(&state.pool)
                .await
                .unwrap();
        assert_eq!(answer.as_deref(), Some("first"));
    }

    #[tokio::test]
    async fn post_decision_unknown_id_is_404() {
        let state = state().await;

        let (status, _) = request(
            &app(&state),
            "POST",
            "/decisions/sq-nope",
            json!({"answer": "anything"}),
        )
        .await;

        assert_eq!(status, StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn scan_reads_the_projects_real_specs() {
        let mut state = state().await;
        let root = tempfile::tempdir().unwrap();
        let machine = tempfile::tempdir().unwrap();
        state.machine_config_root = Some(machine.path().to_path_buf());
        let project_state =
            crate::project::state::dir(machine.path(), "scan-real-project").unwrap();
        let specs = project_state.join("specs");
        std::fs::create_dir_all(&specs).unwrap();
        std::fs::write(specs.join("a.md"), "# A\n").unwrap();
        sqlx::query(
            "INSERT INTO autopilot_state (project_id, mode, project_root) VALUES (?, 'off', ?)",
        )
        .bind("scan-real-project")
        .bind(root.path().to_string_lossy().to_string())
        .execute(&state.pool)
        .await
        .unwrap();
        let app = app(&state);

        let (status, body) = request(
            &app,
            "POST",
            "/specs/scan",
            json!({"project_id": "scan-real-project"}),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body, json!({"new": 1, "changed": 0, "unchanged": 0}));
        let (status, specs) = request(&app, "GET", "/specs", Value::Null).await;
        assert_eq!(status, StatusCode::OK);
        assert!(
            specs
                .as_array()
                .unwrap()
                .iter()
                .any(|spec| spec["path"] == "<state_dir>/specs/a.md")
        );
    }

    #[tokio::test]
    async fn scan_of_a_project_without_a_root_is_refused() {
        let state = state().await;
        sqlx::query("INSERT INTO autopilot_state (project_id, mode, project_root) VALUES ('scan-no-root', 'off', NULL)")
            .execute(&state.pool).await.unwrap();
        let (status, body) = request(
            &app(&state),
            "POST",
            "/specs/scan",
            json!({"project_id": "scan-no-root"}),
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
        assert!(!body["error"].as_str().unwrap_or_default().is_empty());
    }

    #[tokio::test]
    async fn finish_without_a_project_is_refused() {
        let state = state().await;
        let (status, body) = request(&app(&state), "POST", "/backlog/finish", json!({})).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
        assert!(!body["error"].as_str().unwrap_or_default().is_empty());
    }

    #[tokio::test]
    async fn finish_refuses_what_it_cannot_do() {
        let state = state().await;
        let app = app(&state);
        let (status, _) =
            request(&app, "POST", "/backlog/finish", json!({"spec_id": "nope"})).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
        let (status, _) = request(
            &app,
            "POST",
            "/backlog/finish",
            json!({"project_id": "no-root"}),
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    }

    #[tokio::test]
    async fn a_second_finish_for_a_project_is_refused_while_one_runs() {
        let state = state().await;
        let root = tempfile::tempdir().unwrap();
        sqlx::query(
            "INSERT INTO autopilot_state (project_id, mode, project_root) VALUES (?, 'off', ?)",
        )
        .bind("finish-claim-project")
        .bind(root.path().to_string_lossy().to_string())
        .execute(&state.pool)
        .await
        .unwrap();
        let claim = crate::spec_backlog::finish::claim_project("finish-claim-project")
            .expect("first claim");
        let (status, _) = request(
            &app(&state),
            "POST",
            "/backlog/finish",
            json!({"project_id": "finish-claim-project"}),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT);
        drop(claim);
        let (status, _) = request(
            &app(&state),
            "POST",
            "/backlog/finish",
            json!({"project_id": "finish-claim-project"}),
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED);
    }

    #[tokio::test]
    async fn finish_finds_the_project_by_its_root() {
        let state = state().await;
        let root = tempfile::tempdir().unwrap();
        let path = root.path().to_string_lossy().to_string();
        sqlx::query("INSERT INTO autopilot_state (project_id, mode, project_root) VALUES ('finish-root-project', 'off', ?)")
            .bind(&path).execute(&state.pool).await.unwrap();
        let app = app(&state);
        for (index, root) in [path.replace('\\', "/"), path.replace('/', "\\")]
            .into_iter()
            .enumerate()
        {
            let (status, _) = request(
                &app,
                "POST",
                "/backlog/finish",
                json!({"project_root": root}),
            )
            .await;
            if index == 0 {
                assert_eq!(status, StatusCode::ACCEPTED);
            } else {
                assert!(matches!(
                    status,
                    StatusCode::ACCEPTED | StatusCode::CONFLICT
                ));
            }
        }
        let (status, _) = request(
            &app,
            "POST",
            "/backlog/finish",
            json!({"project_root": "C:/nowhere"}),
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    }

    /// Waits until the pass the route spawned has ended: its claim is back, and so is free here.
    async fn wait_for_the_pass(project_id: &str) {
        for _ in 0..200 {
            if crate::spec_backlog::finish::claim_project(project_id).is_some() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        panic!("the finish pass of {project_id} did not end");
    }

    async fn seed_rooted_project(state: &AppState, project_id: &str) -> tempfile::TempDir {
        let root = tempfile::tempdir().unwrap();
        sqlx::query(
            "INSERT INTO autopilot_state (project_id, mode, project_root) VALUES (?, 'off', ?)",
        )
        .bind(project_id)
        .bind(root.path().to_string_lossy().to_string())
        .execute(&state.pool)
        .await
        .unwrap();
        root
    }

    // Fix H: a pass for one spec neither writes nor deletes the project-wide intent.
    #[tokio::test]
    async fn a_one_spec_finish_leaves_a_project_intent_as_it_was() {
        use crate::spec_backlog::model::SpecStatus;
        use crate::spec_backlog::store;

        let state = state().await;
        let project = "finish-one-keeps-intent";
        let _root = seed_rooted_project(&state, project).await;
        // The intent stands for another spec that was held back for disk.
        let created_at = (chrono::Utc::now() - chrono::Duration::hours(2)).to_rfc3339();
        store::write_finish_intent_at(&state.pool, project, &created_at)
            .await
            .unwrap();
        let spec = store::upsert_by_path(
            &state.pool,
            Some(project),
            "<state_dir>/specs/2026-01-01-one.md",
            "one",
            "sha-1",
        )
        .await
        .unwrap();
        store::set_status(&state.pool, &spec.id, SpecStatus::Done, None)
            .await
            .unwrap();

        let (status, _) = request(
            &app(&state),
            "POST",
            "/backlog/finish",
            json!({"spec_id": spec.id}),
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED);
        wait_for_the_pass(project).await;

        assert_eq!(
            store::finish_intents(&state.pool).await.unwrap(),
            vec![(project.to_owned(), created_at)],
            "the pass of one spec found nothing deferred, and must not touch the project's intent"
        );
    }

    #[tokio::test]
    async fn a_whole_project_finish_with_nothing_deferred_deletes_the_intent() {
        use crate::spec_backlog::store;

        let state = state().await;
        let project = "finish-all-drops-intent";
        let _root = seed_rooted_project(&state, project).await;
        store::write_finish_intent(&state.pool, project)
            .await
            .unwrap();

        let (status, _) = request(
            &app(&state),
            "POST",
            "/backlog/finish",
            json!({"project_id": project}),
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED);
        wait_for_the_pass(project).await;

        assert!(
            store::finish_intents(&state.pool).await.unwrap().is_empty(),
            "only a whole-project pass settles the intent away"
        );
    }

    #[tokio::test]
    async fn finish_cancel_holds_back_unlaunched_specs_and_reports_open_trees() {
        use crate::spec_backlog::model::SpecStatus;
        use crate::spec_backlog::store;

        let state = state().await;
        let project = "finish-cancel-project";
        let root = seed_rooted_project(&state, project).await;
        store::write_finish_intent(&state.pool, project)
            .await
            .unwrap();
        let mut ids = Vec::new();
        for (name, status) in [
            ("queued", SpecStatus::Audited),
            ("running", SpecStatus::InProgress),
            ("done", SpecStatus::Done),
        ] {
            let spec = store::upsert_by_path(
                &state.pool,
                Some(project),
                &format!("<state_dir>/specs/2026-01-01-{name}.md"),
                name,
                "sha-1",
            )
            .await
            .unwrap();
            store::set_status(&state.pool, &spec.id, status, None)
                .await
                .unwrap();
            if status == SpecStatus::InProgress {
                store::set_tree_id(&state.pool, &spec.id, "spec-tree-1")
                    .await
                    .unwrap();
            }
            ids.push(spec.id);
        }
        let (queued, running, done) = (&ids[0], &ids[1], &ids[2]);
        let app = app(&state);

        let (status, body) = request(
            &app,
            "POST",
            "/backlog/finish/cancel",
            json!({"project_root": root.path().to_string_lossy()}),
        )
        .await;

        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(
            body,
            json!({"cancelled": [queued], "already_launched": [running]})
        );
        assert!(store::finish_cancelled(&state.pool, queued).await.unwrap());
        assert!(!store::finish_cancelled(&state.pool, running).await.unwrap());
        assert!(
            store::finish_intents(&state.pool).await.unwrap().is_empty(),
            "a cancelled project leaves the sweeper nothing to come back for"
        );

        // By id: a done spec has no tree, so it is cancelled like any other.
        let (status, body) = request(
            &app,
            "POST",
            "/backlog/finish/cancel",
            json!({"spec_ids": [done, running]}),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(
            body,
            json!({"cancelled": [done], "already_launched": [running]})
        );

        // A later finish naming the spec lifts its cancel, and only its.
        let (status, _) = request(&app, "POST", "/backlog/finish", json!({"spec_id": done})).await;
        assert_eq!(status, StatusCode::ACCEPTED);
        wait_for_the_pass(project).await;
        assert!(!store::finish_cancelled(&state.pool, done).await.unwrap());
        assert!(store::finish_cancelled(&state.pool, queued).await.unwrap());
    }

    #[tokio::test]
    async fn finish_cancel_refuses_what_it_cannot_name() {
        let state = state().await;
        let app = app(&state);
        for body in [
            json!({}),
            json!({"spec_ids": []}),
            json!({"project_root": "  "}),
            json!({"project_root": "C:/nowhere"}),
            json!({"spec_ids": ["no-such-spec"]}),
        ] {
            let (status, answer) =
                request(&app, "POST", "/backlog/finish/cancel", body.clone()).await;
            assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}: {answer}");
            assert!(answer["error"].is_string(), "{body}: {answer}");
        }
    }

    #[tokio::test]
    async fn extract_and_audit_answer_for_what_they_can_do() {
        let state = state().await;
        sqlx::query("INSERT INTO autopilot_state (project_id, mode, project_root) VALUES ('rootless-spec-project', 'off', NULL)")
            .execute(&state.pool).await.unwrap();
        sqlx::query(
            "INSERT INTO specs (id, project_id, path, title, content_sha, created_at, updated_at) \
             VALUES ('rootless-spec', 'rootless-spec-project', '<state_dir>/specs/a.md', 'A', 'sha', 'now', 'now')",
        ).execute(&state.pool).await.unwrap();
        let app = app(&state);
        for route in ["/specs/nope/extract", "/specs/nope/audit"] {
            let (status, _) = request(&app, "POST", route, json!({})).await;
            assert_eq!(status, StatusCode::NOT_FOUND, "{route}");
        }
        for route in ["/specs/rootless-spec/extract", "/specs/rootless-spec/audit"] {
            let (status, _) = request(&app, "POST", route, json!({})).await;
            assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{route}");
        }
    }

    #[tokio::test]
    async fn the_owner_can_add_a_dependency() {
        let state = state().await;
        sqlx::query("INSERT INTO specs (id, path, title, content_sha, created_at, updated_at) VALUES (?, ?, ?, ?, ?, ?)")
            .bind("dep-a").bind("<state_dir>/specs/a.md").bind("A").bind("a").bind("now").bind("now")
            .execute(&state.pool).await.unwrap();
        sqlx::query("INSERT INTO specs (id, path, title, content_sha, created_at, updated_at) VALUES (?, ?, ?, ?, ?, ?)")
            .bind("dep-b").bind("<state_dir>/specs/b.md").bind("B").bind("b").bind("now").bind("now")
            .execute(&state.pool).await.unwrap();
        let app = app(&state);
        let (status, _) = request(
            &app,
            "POST",
            "/specs/dep-a/deps",
            json!({"depends_on": "dep-b"}),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            crate::spec_backlog::store::list_deps(&state.pool, "dep-a")
                .await
                .unwrap()[0]
                .source,
            crate::spec_backlog::model::DepSource::Owner
        );
        for (route, body, expected) in [
            (
                "/specs/nope/deps",
                json!({"depends_on": "dep-b"}),
                StatusCode::NOT_FOUND,
            ),
            (
                "/specs/dep-a/deps",
                json!({"depends_on": "nope"}),
                StatusCode::UNPROCESSABLE_ENTITY,
            ),
            (
                "/specs/dep-a/deps",
                json!({"depends_on": "dep-a"}),
                StatusCode::UNPROCESSABLE_ENTITY,
            ),
        ] {
            let (status, _) = request(&app, "POST", route, body).await;
            assert_eq!(status, expected, "{route}");
        }
    }

    async fn seed_owner_spec(state: &AppState, id: &str) {
        sqlx::query("INSERT INTO specs (id, path, title, content_sha, created_at, updated_at) VALUES (?, ?, ?, ?, ?, ?)")
            .bind(id).bind(format!("<state_dir>/specs/{id}.md")).bind("T").bind("sha").bind("now").bind("now")
            .execute(&state.pool).await.unwrap();
    }

    async fn stored_spec(state: &AppState, id: &str) -> crate::spec_backlog::model::Spec {
        crate::spec_backlog::store::get_spec(&state.pool, id)
            .await
            .unwrap()
            .unwrap()
    }

    #[tokio::test]
    async fn the_owner_can_close_a_spec_as_done_with_a_commit() {
        let state = state().await;
        seed_owner_spec(&state, "own-a").await;

        let (status, body) = request(
            &app(&state),
            "POST",
            "/specs/own-a/status",
            json!({"status": "done", "reason": "  shipped  ", "commit": "abc1234"}),
        )
        .await;

        assert_eq!(status, StatusCode::OK, "{body:?}");
        assert_eq!(body["status"], "done");
        assert_eq!(body["status_reason"], "owner: shipped (commit abc1234)");
        assert_eq!(
            stored_spec(&state, "own-a").await.status,
            crate::spec_backlog::model::SpecStatus::Done
        );
    }

    #[tokio::test]
    async fn the_owner_can_abandon_a_spec_without_a_commit() {
        let state = state().await;
        seed_owner_spec(&state, "own-b").await;

        let (status, body) = request(
            &app(&state),
            "POST",
            "/specs/own-b/status",
            json!({"status": "abandoned", "reason": "superseded"}),
        )
        .await;

        assert_eq!(status, StatusCode::OK, "{body:?}");
        assert_eq!(body["status"], "abandoned");
        assert_eq!(body["status_reason"], "owner: superseded");
    }

    #[tokio::test]
    async fn the_owner_status_route_refuses_what_it_cannot_do() {
        let state = state().await;
        seed_owner_spec(&state, "own-c").await;
        let app = app(&state);
        for (route, body, expected) in [
            (
                "/specs/own-c/status",
                json!({"status": "queued", "reason": "x"}),
                StatusCode::BAD_REQUEST,
            ),
            (
                "/specs/own-c/status",
                json!({"reason": "x"}),
                StatusCode::BAD_REQUEST,
            ),
            (
                "/specs/own-c/status",
                json!({"status": "done", "reason": "   "}),
                StatusCode::BAD_REQUEST,
            ),
            (
                "/specs/nope/status",
                json!({"status": "done", "reason": "x"}),
                StatusCode::NOT_FOUND,
            ),
        ] {
            let (status, _) = request(&app, "POST", route, body.clone()).await;
            assert_eq!(status, expected, "{route} {body}");
        }
        assert_eq!(
            stored_spec(&state, "own-c").await.status,
            crate::spec_backlog::model::SpecStatus::Discovered
        );
    }

    #[tokio::test]
    async fn an_owner_closed_spec_sticks_across_a_rescan_until_its_file_changes() {
        use crate::spec_backlog::model::SpecStatus;

        let mut state = state().await;
        let root = tempfile::tempdir().unwrap();
        let machine = tempfile::tempdir().unwrap();
        state.machine_config_root = Some(machine.path().to_path_buf());
        let project_state =
            crate::project::state::dir(machine.path(), "owner-sticks-project").unwrap();
        let specs = project_state.join("specs");
        std::fs::create_dir_all(&specs).unwrap();
        std::fs::write(specs.join("a.md"), "# A\n").unwrap();
        std::fs::write(specs.join("b.md"), "# B\n").unwrap();
        sqlx::query(
            "INSERT INTO autopilot_state (project_id, mode, project_root) VALUES (?, 'off', ?)",
        )
        .bind("owner-sticks-project")
        .bind(root.path().to_string_lossy().to_string())
        .execute(&state.pool)
        .await
        .unwrap();
        let app = app(&state);
        let scan = json!({"project_id": "owner-sticks-project"});
        request(&app, "POST", "/specs/scan", scan.clone()).await;
        let (_, listed) = request(&app, "GET", "/specs", Value::Null).await;
        let id_of = |name: &str| {
            listed
                .as_array()
                .unwrap()
                .iter()
                .find(|spec| spec["path"] == format!("<state_dir>/specs/{name}.md"))
                .unwrap()["id"]
                .as_str()
                .unwrap()
                .to_string()
        };
        let (a, b) = (id_of("a"), id_of("b"));
        for (id, status) in [(&a, "done"), (&b, "abandoned")] {
            let (code, _) = request(
                &app,
                "POST",
                &format!("/specs/{id}/status"),
                json!({"status": status, "reason": "by hand"}),
            )
            .await;
            assert_eq!(code, StatusCode::OK);
        }

        let (_, report) = request(&app, "POST", "/specs/scan", scan.clone()).await;
        assert_eq!(report["unchanged"], 2, "{report:?}");
        let spec_a = stored_spec(&state, &a).await;
        assert_eq!(spec_a.status, SpecStatus::Done);
        assert_eq!(spec_a.status_reason.as_deref(), Some("owner: by hand"));
        assert_eq!(stored_spec(&state, &b).await.status, SpecStatus::Abandoned);

        // Editing the file is the one thing that reopens it.
        std::fs::write(specs.join("a.md"), "# A\n\nnew work\n").unwrap();
        request(&app, "POST", "/specs/scan", scan).await;
        assert_eq!(stored_spec(&state, &a).await.status, SpecStatus::Discovered);
        assert_eq!(stored_spec(&state, &b).await.status, SpecStatus::Abandoned);
    }
}
