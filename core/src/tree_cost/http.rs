//! HTTP routes for tree spending and cache observations.

use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::routing::{get, post, put};
use axum::{Json, Router};
use chrono::Utc;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::state::AppState;

#[derive(Debug, Deserialize)]
struct BudgetRequest {
    limit_usd: f64,
}

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/trees/{id}/cost", get(get_cost))
        .route("/trees/{id}/leaf-costs", get(get_leaf_costs))
        .route("/trees/{id}/budget", put(put_budget))
        .route("/cost/cache-report", get(get_cache_report))
        .route(
            "/cost/wait-advice",
            get(crate::tree_cost::wait_policy::wait_advice_handler),
        )
        .route(
            "/cost/wait-advice/{id}/outcome",
            post(crate::tree_cost::wait_policy::wait_outcome_handler),
        )
}

/// Budgets, spending and refusal key on the tree's root node id, but callers also know the tree
/// job id: a job id maps to its root node id, anything else is taken as a root id already.
async fn resolve_root_id(pool: &sqlx::SqlitePool, id: &str) -> Result<String, StatusCode> {
    let root: Option<String> =
        sqlx::query_scalar("SELECT root_node_id FROM tree_jobs WHERE id = ?")
            .bind(id)
            .fetch_optional(pool)
            .await
            .map_err(|error| {
                tracing::warn!(%error, "could not resolve tree id");
                StatusCode::INTERNAL_SERVER_ERROR
            })?;
    Ok(root
        .filter(|root| !root.is_empty())
        .unwrap_or_else(|| id.to_owned()))
}

async fn get_cost(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<Json<Value>, StatusCode> {
    let id = resolve_root_id(&state.pool, &id).await?;
    let spend = crate::tree_cost::budget::tree_spend(&state.pool, &id, Utc::now())
        .await
        .map_err(|error| {
            tracing::warn!(%error, "could not read tree cost");
            StatusCode::INTERNAL_SERVER_ERROR
        })?;
    let cost = crate::tree_cost::ledger::tree_cost(&state.pool, &id, Utc::now())
        .await
        .map_err(|error| {
            tracing::warn!(%error, "could not read tree cost breakdown");
            StatusCode::INTERNAL_SERVER_ERROR
        })?;
    Ok(Json(json!({
        "spent_usd": spend.total_usd,
        "measured_usd": cost.measured_usd,
        // Priced by the governance rule for runs whose CLI reported no cost: never zero.
        "unmeasured_usd": cost.unmeasured_usd,
        "unmeasured_runs": cost.unmeasured_runs,
        "judge_spend": cost.judges_usd,
        "runs": cost.runs,
        // The unmeasured part is an estimate; the token estimate for top-level subagent sessions
        // (`devtime_messages`) is not part of the figure yet.
        "estimated": cost.unmeasured_runs > 0,
        "budget": {
            "limit_usd": spend.limit_usd,
            "soft_pct": spend.soft_pct,
            "soft_crossed": spend.soft_crossed,
            "hard_crossed": spend.hard_crossed,
        },
    })))
}

/// Each leaf of the tree with its attempts and their sums, by model (`tree_cost::leaf`).
async fn get_leaf_costs(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<Json<Value>, StatusCode> {
    let id = resolve_root_id(&state.pool, &id).await?;
    let leaves = crate::tree_cost::leaf::leaf_costs(&state.pool, &id)
        .await
        .map_err(|error| {
            tracing::warn!(%error, "could not read leaf costs");
            StatusCode::INTERNAL_SERVER_ERROR
        })?;
    Ok(Json(json!({ "root_id": id, "leaves": leaves })))
}

async fn put_budget(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Json(request): Json<BudgetRequest>,
) -> Result<Json<Value>, StatusCode> {
    // A limit of zero or less would refuse every node from the start; it is a mistake, not a ceiling.
    if !request.limit_usd.is_finite() || request.limit_usd <= 0.0 {
        return Err(StatusCode::UNPROCESSABLE_ENTITY);
    }
    let id = resolve_root_id(&state.pool, &id).await?;
    let now = Utc::now().to_rfc3339();
    sqlx::query(
        "INSERT INTO tree_budgets (tree_id, limit_usd, soft_pct, created_at, updated_at) \
         VALUES (?, ?, 80.0, ?, ?) \
         ON CONFLICT(tree_id) DO UPDATE SET limit_usd = excluded.limit_usd, updated_at = excluded.updated_at",
    )
    .bind(&id)
    .bind(request.limit_usd)
    .bind(&now)
    .bind(&now)
    .execute(&state.pool)
    .await
    .map_err(|error| {
        tracing::warn!(%error, "could not save tree budget");
        StatusCode::INTERNAL_SERVER_ERROR
    })?;
    Ok(Json(json!({ "limit_usd": request.limit_usd })))
}

async fn get_cache_report(State(state): State<AppState>) -> Result<Json<Value>, StatusCode> {
    let report = crate::tree_cost::report::cache_report(&state.pool)
        .await
        .map_err(|error| {
            tracing::warn!(%error, "could not build cache report");
            StatusCode::INTERNAL_SERVER_ERROR
        })?;
    Ok(Json(report_json(&report)))
}

/// Multipliers over the input price (spec 6.1.3): read, 5 minute write, 1 hour write. The report is
/// not tied to one model, so it states them as an assumption instead of reading a model's price.
const READ_MULTIPLIER: f64 = 0.1;
const WRITE_5M_MULTIPLIER: f64 = 1.25;
const WRITE_1H_MULTIPLIER: f64 = 2.0;

/// The cache report as the route answers it: the granted TTL, the misses per gap bucket, the prices
/// and P(resume). Figures read from `devtime_messages` carry `estimated`.
fn report_json(report: &crate::tree_cost::report::CacheReport) -> Value {
    let rates = &report.miss_rates.value;
    let buckets: Vec<Value> = report
        .gap_counts
        .value
        .iter()
        .map(|count| {
            let rate = rates
                .iter()
                .find(|rate| rate.bucket == count.bucket)
                .and_then(|rate| rate.rate);
            json!({
                "bucket_min": count.bucket.label(),
                "total": count.total,
                "misses": count.misses,
                "miss_rate": rate,
            })
        })
        .collect();
    let ttl = &report.ttl_distribution;
    json!({
        "has_data": report.has_data,
        "ttl_granted": {
            "one_hour": ttl.one_hour,
            "five_minutes": ttl.five_minutes,
            "unknown": ttl.unknown,
        },
        "buckets": buckets,
        "buckets_estimated": report.gap_counts.estimated,
        "effective_ttl": report.effective_ttl_s.value,
        "effective_ttl_estimated": report.effective_ttl_s.estimated,
        "prices": {
            "source": "assumed multipliers over the input price",
            "read": READ_MULTIPLIER,
            "write_5m": WRITE_5M_MULTIPLIER,
            "write_1h": WRITE_1H_MULTIPLIER,
            "assumed": true,
        },
        "p_resume": report.p_resume,
    })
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
    async fn cost_route_reports_spent() {
        let state = state().await;
        sqlx::query(
            "INSERT INTO runs (id, prompt, status, mode, cost_usd, created_at) \
             VALUES (901, 'costed run', 'completed', 'shadow', 2.5, '2026-10-30T00:00:00Z')",
        )
        .execute(&state.pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO work_nodes (id, root_id, depth, kind, title, goal, status, run_id, created_at, updated_at) \
             VALUES ('node-1', 'tree-1', 0, 'root', 'title', 'goal', 'done', '901', \
                     '2026-10-30T00:00:00Z', '2026-10-30T00:00:00Z')",
        )
        .execute(&state.pool)
        .await
        .unwrap();

        let (status, cost) = request(&app(&state), "GET", "/trees/tree-1/cost", Value::Null).await;

        assert_eq!(status, StatusCode::OK);
        assert_eq!(cost["spent_usd"], 2.5, "{cost:?}");
    }

    #[tokio::test]
    async fn budget_put_roundtrips() {
        let state = state().await;
        let app = app(&state);

        let (status, saved) = request(
            &app,
            "PUT",
            "/trees/tree-1/budget",
            json!({ "limit_usd": 12.5 }),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{saved:?}");
        assert_eq!(saved["limit_usd"], 12.5);
        let (status, cost) = request(&app, "GET", "/trees/tree-1/cost", Value::Null).await;
        assert_eq!(status, StatusCode::OK, "{cost:?}");
        assert_eq!(cost["budget"]["limit_usd"], 12.5);
    }

    /// Links job `job` to root node `root` and gives the root one costed run of `cost` USD.
    async fn seed_job_with_spend(state: &AppState, job: &str, root: &str, cost: f64) {
        sqlx::query(
            "INSERT INTO tree_jobs (id, root_node_id, goal, state, manifest, created_at, updated_at) \
             VALUES (?, ?, 'g', 'open', '{}', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')",
        )
        .bind(job)
        .bind(root)
        .execute(&state.pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO runs (id, prompt, status, mode, cost_usd, created_at) \
             VALUES (902, 'costed run', 'completed', 'shadow', ?, '2026-10-30T00:00:00Z')",
        )
        .bind(cost)
        .execute(&state.pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO work_nodes (id, root_id, depth, kind, title, goal, status, run_id, created_at, updated_at) \
             VALUES (?, ?, 0, 'root', 'title', 'goal', 'done', '902', \
                     '2026-10-30T00:00:00Z', '2026-10-30T00:00:00Z')",
        )
        .bind(root)
        .bind(root)
        .execute(&state.pool)
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn a_budget_set_by_job_id_applies_to_the_trees_root() {
        let state = state().await;
        let app = app(&state);
        seed_job_with_spend(&state, "proof-slugify-3", "root-uuid-1", 2.5).await;

        let (status, saved) = request(
            &app,
            "PUT",
            "/trees/proof-slugify-3/budget",
            json!({ "limit_usd": 7.0 }),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{saved:?}");

        let (status, by_root) = request(&app, "GET", "/trees/root-uuid-1/cost", Value::Null).await;
        assert_eq!(status, StatusCode::OK, "{by_root:?}");
        assert_eq!(by_root["budget"]["limit_usd"], 7.0, "{by_root:?}");

        let (status, by_job) =
            request(&app, "GET", "/trees/proof-slugify-3/cost", Value::Null).await;
        assert_eq!(status, StatusCode::OK, "{by_job:?}");
        assert_eq!(by_job["budget"]["limit_usd"], 7.0, "{by_job:?}");
        assert_eq!(by_job["spent_usd"], 2.5, "{by_job:?}");
    }

    #[tokio::test]
    async fn a_budget_of_zero_or_less_is_refused() {
        let state = state().await;
        let app = app(&state);

        for limit in [0.0, -1.0] {
            let (status, refused) = request(
                &app,
                "PUT",
                "/trees/tree-1/budget",
                json!({ "limit_usd": limit }),
            )
            .await;
            assert_eq!(
                status,
                StatusCode::UNPROCESSABLE_ENTITY,
                "limit {limit}: {refused:?}"
            );
        }

        let stored: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM tree_budgets WHERE tree_id = 'tree-1'")
                .fetch_one(&state.pool)
                .await
                .unwrap();
        assert_eq!(stored, 0);
    }

    #[tokio::test]
    async fn a_budget_set_by_root_id_still_applies() {
        let state = state().await;
        let app = app(&state);
        seed_job_with_spend(&state, "proof-slugify-3", "root-uuid-1", 2.5).await;

        let (status, saved) = request(
            &app,
            "PUT",
            "/trees/root-uuid-1/budget",
            json!({ "limit_usd": 9.0 }),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{saved:?}");

        let (status, cost) = request(&app, "GET", "/trees/root-uuid-1/cost", Value::Null).await;
        assert_eq!(status, StatusCode::OK, "{cost:?}");
        assert_eq!(cost["budget"]["limit_usd"], 9.0, "{cost:?}");
        assert_eq!(cost["spent_usd"], 2.5, "{cost:?}");
    }

    #[tokio::test]
    async fn cost_route_breaks_the_total_into_its_parts() {
        let state = state().await;
        seed_job_with_spend(&state, "proof-1", "root-uuid-2", 2.5).await;

        let (status, cost) =
            request(&app(&state), "GET", "/trees/root-uuid-2/cost", Value::Null).await;

        assert_eq!(status, StatusCode::OK, "{cost:?}");
        assert_eq!(cost["measured_usd"], 2.5, "{cost:?}");
        assert_eq!(cost["unmeasured_usd"], 0.0, "{cost:?}");
        assert_eq!(cost["judge_spend"], 0.0, "{cost:?}");
        assert_eq!(cost["estimated"], false, "{cost:?}");
        assert_eq!(cost["spent_usd"], 2.5, "{cost:?}");
    }

    #[tokio::test]
    async fn cache_report_route_with_no_data() {
        let state = state().await;

        let (status, report) =
            request(&app(&state), "GET", "/cost/cache-report", Value::Null).await;

        assert_eq!(status, StatusCode::OK, "{report:?}");
        assert!(report["effective_ttl"].is_null(), "{report:?}");
        let buckets = report["buckets"].as_array().expect("buckets");
        let labels: Vec<&str> = buckets
            .iter()
            .map(|b| b["bucket_min"].as_str().unwrap())
            .collect();
        assert_eq!(labels, ["<5", "5-10", "10-30", "30-55", "55-65", ">65"]);
        assert_eq!(report["prices"]["read"], 0.1, "{report:?}");
        assert_eq!(report["prices"]["write_1h"], 2.0, "{report:?}");
        assert!(report["p_resume"].is_null(), "{report:?}");
    }

    #[tokio::test]
    async fn wait_advice_records_the_decision_and_its_outcome() {
        let state = state().await;
        let app = app(&state);

        let (status, advice) = request(
            &app,
            "GET",
            "/cost/wait-advice?context_tokens=100000&expected_wait_s=900&session_id=s1",
            Value::Null,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{advice:?}");
        assert_eq!(advice["action"], "rotate", "{advice:?}");
        let id = advice["wait_id"].as_i64().expect("wait_id");

        let (status, _) = request(
            &app,
            "POST",
            &format!("/cost/wait-advice/{id}/outcome"),
            json!({"returned": true}),
        )
        .await;
        assert_eq!(status, StatusCode::OK);

        let row: (String, i64, Option<i64>) = sqlx::query_as(
            "SELECT action, expected_wait_s, returned FROM cache_waits WHERE id = ?",
        )
        .bind(id)
        .fetch_one(&state.pool)
        .await
        .unwrap();
        assert_eq!(row, ("rotate".to_string(), 900, Some(1)));
    }

    #[tokio::test]
    async fn wait_advice_without_a_wait_records_nothing() {
        let state = state().await;
        request(&app(&state), "GET", "/cost/wait-advice", Value::Null).await;
        let n: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM cache_waits")
            .fetch_one(&state.pool)
            .await
            .unwrap();
        assert_eq!(n, 0);
    }

    #[tokio::test]
    async fn wait_advice_route_returns_the_action() {
        let state = state().await;

        let (status, advice) = request(&app(&state), "GET", "/cost/wait-advice", Value::Null).await;

        assert_eq!(status, StatusCode::OK, "{advice:?}");
        assert_eq!(advice["action"], "park", "{advice:?}");
    }
}
