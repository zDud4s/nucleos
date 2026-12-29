//! `GET /route/report`: a read-only account of what the local llm-router advised, set against what
//! the daemon launched, so the owner can judge whether `shadow` is ready to become `apply`.
//!
//! A pure READ over the columns `route_advice::resolve` writes into `runs`. It
//! writes nothing, holds no state and is windowed on the run's `created_at`. A run counts as
//! passed when it ended `completed` and as failed on any ending that is not one (`failed`,
//! `timed_out`, `interrupted`); a run still running, awaiting approval, cancelled or superseded is
//! in neither column, because none of those says whether the model was good enough.
//!
//! `eval` and `arms` are stricter: they pass or fail on the GATE verdict only (`passed` / `failed`),
//! taken from the run or from the job node that last ran it. `errored`, no verdict, and a run with
//! no gate are never a result. A retried job item keeps only its last attempt's run id, so its
//! earlier failures are not seen and job pass rates lean high.

use axum::{
    Json,
    extract::{Query, State},
    http::StatusCode,
};
use serde::{Deserialize, Serialize};
use sqlx::SqlitePool;

use crate::state::AppState;

const DEFAULT_DAYS: i64 = 30;
const MAX_DAYS: i64 = 365;
const MAX_PAIRS: i64 = 50;

#[derive(Debug, Serialize, PartialEq, Eq, sqlx::FromRow)]
pub struct Pair {
    pub runner: Option<String>,
    pub model: Option<String>,
    pub effort: Option<String>,
    pub advised_runner: Option<String>,
    pub advised_model: Option<String>,
    pub advised_effort: Option<String>,
    pub runs: i64,
    pub passed: i64,
    pub failed: i64,
}

/// The eval set: advised runs with a gate verdict, per phase, launched model and advised model.
/// The outcome, cost and duration belong to the LAUNCHED model.
#[derive(Debug, Serialize, PartialEq, sqlx::FromRow)]
pub struct EvalRow {
    pub phase: Option<String>,
    pub runner: Option<String>,
    pub model: Option<String>,
    pub advised_runner: Option<String>,
    pub advised_model: Option<String>,
    /// Launched what was advised (runner and model).
    #[sqlx(skip)]
    pub matched: bool,
    pub runs: i64,
    pub passed: i64,
    pub failed: i64,
    /// Over the runs that recorded one.
    pub avg_cost_usd: Option<f64>,
    pub avg_duration_secs: Option<f64>,
}

/// One A/B arm (`apply` or `default`) in one phase. Compare arms here, not in `eval`: the arm is
/// drawn before the launch, so it is the fair comparison.
#[derive(Debug, Serialize, PartialEq, sqlx::FromRow)]
pub struct ArmRow {
    pub arm: String,
    pub phase: Option<String>,
    pub runs: i64,
    /// Runs of the arm with a gate verdict: `passed + failed`.
    pub gated: i64,
    pub passed: i64,
    pub failed: i64,
    /// Over every run of the arm that recorded one.
    pub avg_cost_usd: Option<f64>,
    pub avg_duration_secs: Option<f64>,
}

#[derive(Debug, Serialize, PartialEq)]
pub struct Report {
    pub days: i64,
    pub runs: i64,
    pub shadow: i64,
    pub apply: i64,
    pub advised: i64,
    /// Shadow runs that got usable advice: the only runs `matched` is counted among, so the
    /// match rate is `matched / shadow_advised`. Dividing by `advised` would mix in apply runs,
    /// whose advice is what launched and so cannot disagree with it.
    pub shadow_advised: i64,
    pub matched: i64,
    pub pairs: Vec<Pair>,
    pub eval: Vec<EvalRow>,
    pub arms: Vec<ArmRow>,
}

/// Routed runs of the window with their gate verdict; `NULL` when the gate gave none.
const JUDGED: &str = "WITH judged AS (
    SELECT phase, runner, model, advised_runner, advised_model, route_decision_id, route_arm,
           cost_usd,
           (julianday(completed_at) - julianday(created_at)) * 86400.0 AS duration_secs,
           COALESCE(r.gate_status,
                    (SELECT jn.gate_status FROM job_nodes jn
                     WHERE jn.run_id = r.id AND jn.gate_status IS NOT NULL LIMIT 1)) AS verdict
    FROM runs r
    WHERE route_mode IS NOT NULL AND created_at >= ?
)";

#[derive(Deserialize)]
pub struct ReportQuery {
    days: Option<i64>,
}

fn clamp_days(days: Option<i64>) -> i64 {
    days.unwrap_or(DEFAULT_DAYS).clamp(1, MAX_DAYS)
}

/// Equal models, or a launched tier alias (`sonnet`) against an advised full id of its family
/// (`claude-sonnet-5-5`). Two NULLs are equal; a NULL never matches a value.
fn model_matches(launched: &Option<String>, advised: &Option<String>) -> bool {
    if launched == advised {
        return true;
    }
    let (Some(l), Some(a)) = (launched, advised) else {
        return false;
    };
    let (l_provider, l_family) = crate::models::model_catalog::family_of(l);
    let (a_provider, a_family) = crate::models::model_catalog::family_of(a);
    // Only a bare alias is a family stand-in: a launched full id must equal the advised one.
    l_provider == "anthropic"
        && a_provider == "anthropic"
        && l_family == l.trim().to_lowercase()
        && l_family == a_family
}

pub async fn report(
    pool: &SqlitePool,
    days: i64,
    now: chrono::DateTime<chrono::Utc>,
) -> sqlx::Result<Report> {
    let since = (now - chrono::Duration::days(days)).to_rfc3339();

    let (runs, shadow, apply, advised, shadow_advised): (i64, i64, i64, i64, i64) = sqlx::query_as(
        "SELECT COUNT(*),
                COALESCE(SUM(route_mode = 'shadow'), 0),
                COALESCE(SUM(route_mode = 'apply'), 0),
                COALESCE(SUM(route_decision_id IS NOT NULL), 0),
                COALESCE(SUM(route_mode = 'shadow' AND route_decision_id IS NOT NULL), 0)
         FROM runs
         WHERE route_mode IS NOT NULL AND created_at >= ?",
    )
    .bind(&since)
    .fetch_one(pool)
    .await?;

    // `matched` is decided here rather than in SQL: a launched tier alias and an advised full id
    // name the same model, which a column comparison cannot see.
    type Combo = (
        Option<String>,
        Option<String>,
        Option<String>,
        Option<String>,
        Option<String>,
        Option<String>,
        i64,
    );
    let combos: Vec<Combo> = sqlx::query_as(
        "SELECT runner, model, effort, advised_runner, advised_model, advised_effort, COUNT(*)
             FROM runs
             WHERE route_mode = 'shadow' AND route_decision_id IS NOT NULL AND created_at >= ?
             GROUP BY runner, model, effort, advised_runner, advised_model, advised_effort",
    )
    .bind(&since)
    .fetch_all(pool)
    .await?;
    let matched: i64 = combos
        .iter()
        .filter(|(runner, model, effort, a_runner, a_model, a_effort, _)| {
            runner == a_runner && effort == a_effort && model_matches(model, a_model)
        })
        .map(|c| c.6)
        .sum();

    let pairs = sqlx::query_as::<_, Pair>(
        "SELECT runner, model, effort, advised_runner, advised_model, advised_effort,
                COUNT(*) AS runs,
                COALESCE(SUM(status = 'completed'), 0) AS passed,
                COALESCE(SUM(status IN ('failed', 'timed_out', 'interrupted')), 0) AS failed
         FROM runs
         WHERE route_mode IS NOT NULL AND route_decision_id IS NOT NULL AND created_at >= ?
         GROUP BY runner, model, effort, advised_runner, advised_model, advised_effort
         ORDER BY runs DESC, runner, model, effort, advised_runner, advised_model, advised_effort
         LIMIT ?",
    )
    .bind(&since)
    .bind(MAX_PAIRS)
    .fetch_all(pool)
    .await?;

    let eval_sql = format!(
        "{JUDGED}
         SELECT phase, runner, model, advised_runner, advised_model,
                COUNT(*) AS runs,
                SUM(verdict = 'passed') AS passed,
                SUM(verdict = 'failed') AS failed,
                AVG(cost_usd) AS avg_cost_usd,
                AVG(duration_secs) AS avg_duration_secs
         FROM judged
         WHERE route_decision_id IS NOT NULL AND verdict IN ('passed', 'failed')
         GROUP BY phase, runner, model, advised_runner, advised_model
         ORDER BY phase, runs DESC, runner, model, advised_runner, advised_model"
    );
    let mut eval = sqlx::query_as::<_, EvalRow>(sqlx::AssertSqlSafe(eval_sql))
        .bind(&since)
        .fetch_all(pool)
        .await?;
    for row in &mut eval {
        row.matched =
            row.runner == row.advised_runner && model_matches(&row.model, &row.advised_model);
    }

    let arms_sql = format!(
        "{JUDGED}
         SELECT route_arm AS arm, phase,
                COUNT(*) AS runs,
                COALESCE(SUM(verdict IN ('passed', 'failed')), 0) AS gated,
                COALESCE(SUM(verdict = 'passed'), 0) AS passed,
                COALESCE(SUM(verdict = 'failed'), 0) AS failed,
                AVG(cost_usd) AS avg_cost_usd,
                AVG(duration_secs) AS avg_duration_secs
         FROM judged
         WHERE route_arm IS NOT NULL
         GROUP BY route_arm, phase
         ORDER BY phase, route_arm"
    );
    let arms = sqlx::query_as::<_, ArmRow>(sqlx::AssertSqlSafe(arms_sql))
        .bind(&since)
        .fetch_all(pool)
        .await?;

    Ok(Report {
        days,
        runs,
        shadow,
        apply,
        advised,
        shadow_advised,
        matched,
        pairs,
        eval,
        arms,
    })
}

pub async fn get_route_report(
    State(state): State<AppState>,
    Query(query): Query<ReportQuery>,
) -> Result<Json<Report>, StatusCode> {
    report(&state.pool, clamp_days(query.days), chrono::Utc::now())
        .await
        .map(Json)
        .map_err(|err| {
            tracing::error!(error = %err, "route report query failed");
            StatusCode::INTERNAL_SERVER_ERROR
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    type Triple = (&'static str, &'static str, &'static str);

    async fn test_pool() -> SqlitePool {
        crate::testdb::fresh_pool().await
    }

    async fn seed(
        pool: &SqlitePool,
        status: &str,
        created_at: &str,
        mode: Option<&str>,
        decision: Option<&str>,
        launched: (&str, &str, &str),
        advised: Triple,
    ) {
        sqlx::query(
            "INSERT INTO runs (prompt, status, created_at, route_mode, route_decision_id,
                               runner, model, effort, advised_runner, advised_model, advised_effort)
             VALUES ('p', ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(status)
        .bind(created_at)
        .bind(mode)
        .bind(decision)
        .bind(launched.0)
        .bind(launched.1)
        .bind(launched.2)
        .bind(advised.0)
        .bind(advised.1)
        .bind(advised.2)
        .execute(pool)
        .await
        .unwrap();
    }

    fn now() -> chrono::DateTime<chrono::Utc> {
        "2026-10-01T00:00:00Z".parse().unwrap()
    }

    const SAME: Triple = ("claude", "sonnet", "high");
    const OTHER: Triple = ("codex", "gpt-5", "low");

    #[tokio::test]
    async fn an_empty_database_reports_zeros_and_no_pairs() {
        let pool = test_pool().await;
        let r = report(&pool, 30, now()).await.unwrap();
        assert_eq!(
            r,
            Report {
                days: 30,
                runs: 0,
                shadow: 0,
                apply: 0,
                advised: 0,
                shadow_advised: 0,
                matched: 0,
                pairs: vec![],
                eval: vec![],
                arms: vec![]
            }
        );
    }

    #[tokio::test]
    async fn eval_and_arms_judge_by_the_gate_only() {
        let pool = test_pool().await;
        let t = "2026-09-30T00:00:00+00:00";
        // Four completed runs: gate passed, failed, errored and none.
        for (arm, gate, cost) in [
            ("apply", Some("passed"), 1.0),
            ("apply", Some("failed"), 3.0),
            ("default", Some("errored"), 5.0),
            ("default", None, 7.0),
        ] {
            seed(&pool, "completed", t, Some("shadow"), Some("d"), SAME, SAME).await;
            sqlx::query(
                "UPDATE runs SET route_arm = ?, gate_status = ?, cost_usd = ?,
                                 completed_at = '2026-09-30T00:01:00+00:00'
                 WHERE id = (SELECT MAX(id) FROM runs)",
            )
            .bind(arm)
            .bind(gate)
            .bind(cost)
            .execute(&pool)
            .await
            .unwrap();
        }
        let r = report(&pool, 30, now()).await.unwrap();

        assert_eq!(r.eval.len(), 1);
        let row = &r.eval[0];
        assert!(row.matched);
        assert_eq!((row.runs, row.passed, row.failed), (2, 1, 1));
        assert_eq!(row.avg_cost_usd, Some(2.0));
        assert!((row.avg_duration_secs.unwrap() - 60.0).abs() < 0.01);

        let arms: Vec<_> = r
            .arms
            .iter()
            .map(|a| (a.arm.as_str(), a.runs, a.gated, a.passed, a.failed))
            .collect();
        assert_eq!(arms, [("apply", 2, 2, 1, 1), ("default", 2, 0, 0, 0)]);
        assert_eq!(r.arms[1].avg_cost_usd, Some(6.0));
    }

    #[tokio::test]
    async fn counts_modes_advice_matches_and_outcomes() {
        let pool = test_pool().await;
        let t = "2026-09-25T00:00:00+00:00";
        // Shadow and advised, advice equal to launch: two passed and one failed.
        seed(
            &pool,
            "completed",
            t,
            Some("shadow"),
            Some("d1"),
            SAME,
            SAME,
        )
        .await;
        seed(
            &pool,
            "completed",
            t,
            Some("shadow"),
            Some("d2"),
            SAME,
            SAME,
        )
        .await;
        seed(
            &pool,
            "timed_out",
            t,
            Some("shadow"),
            Some("d3"),
            SAME,
            SAME,
        )
        .await;
        // Shadow, advised something else, still running: in neither outcome column.
        seed(&pool, "running", t, Some("shadow"), Some("d4"), SAME, OTHER).await;
        // Apply, advised, cancelled: in neither outcome column.
        seed(
            &pool,
            "cancelled",
            t,
            Some("apply"),
            Some("d5"),
            OTHER,
            OTHER,
        )
        .await;
        // Shadow with no usable advice: counted in runs, not advised, not in pairs.
        seed(&pool, "completed", t, Some("shadow"), None, SAME, SAME).await;
        // Never routed, and outside the window: not in the report at all.
        seed(&pool, "completed", t, None, None, SAME, SAME).await;
        let old = "2026-01-01T00:00:00+00:00";
        seed(
            &pool,
            "completed",
            old,
            Some("shadow"),
            Some("d6"),
            SAME,
            SAME,
        )
        .await;

        let r = report(&pool, 30, now()).await.unwrap();
        assert_eq!((r.runs, r.shadow, r.apply, r.advised), (6, 5, 1, 5));
        // d1..d4 are the shadow runs with advice; d1, d2 and d3 match it. The no-advice row's
        // recorded columns also agree, and still does not count: there was no advice to match.
        assert_eq!(r.shadow_advised, 4);
        assert_eq!(r.matched, 3);
        assert_eq!(r.pairs.len(), 3);
        let first = &r.pairs[0];
        assert_eq!(
            (first.runs, first.passed, first.failed),
            (3, 2, 1),
            "{first:?}"
        );
        assert_eq!(first.runner.as_deref(), Some("claude"));
        assert_eq!(first.advised_effort.as_deref(), Some("high"));
        for p in &r.pairs[1..] {
            assert_eq!((p.runs, p.passed, p.failed), (1, 0, 0));
        }
    }

    #[tokio::test]
    async fn a_launched_alias_matches_an_advised_full_id_of_its_family() {
        let pool = test_pool().await;
        let t = "2026-09-30T00:00:00+00:00";
        let alias = ("claude", "sonnet", "high");
        let id = |m: &'static str| ("claude", m, "high");
        seed(
            &pool,
            "completed",
            t,
            Some("shadow"),
            Some("a"),
            alias,
            id("claude-sonnet-5-5"),
        )
        .await;
        seed(
            &pool,
            "completed",
            t,
            Some("shadow"),
            Some("b"),
            alias,
            id("claude-opus-4-7"),
        )
        .await;
        // A launched full id must equal the advised one exactly.
        seed(
            &pool,
            "completed",
            t,
            Some("shadow"),
            Some("c"),
            id("claude-sonnet-4-6"),
            id("claude-sonnet-5-5"),
        )
        .await;
        // The runner must still match.
        seed(
            &pool,
            "completed",
            t,
            Some("shadow"),
            Some("d"),
            alias,
            ("agy", "claude-sonnet-5-5", "high"),
        )
        .await;
        let r = report(&pool, 30, now()).await.unwrap();
        assert_eq!(r.shadow_advised, 4);
        assert_eq!(r.matched, 1);
    }

    #[tokio::test]
    async fn a_null_matches_only_a_null_and_stays_null() {
        let pool = test_pool().await;
        sqlx::query(
            "INSERT INTO runs (prompt, status, created_at, route_mode, route_decision_id, runner,
                               advised_runner, advised_model)
             VALUES ('p', 'failed', '2026-09-30T00:00:00+00:00', 'shadow', 'd', 'claude',
                     'claude', 'opus')",
        )
        .execute(&pool)
        .await
        .unwrap();
        let r = report(&pool, 30, now()).await.unwrap();
        assert_eq!(r.matched, 0, "model is NULL, advised_model is not");
        let p = &r.pairs[0];
        assert_eq!(p.model, None);
        assert_eq!(p.effort, None);
        assert_eq!(p.advised_model.as_deref(), Some("opus"));
        assert_eq!(p.advised_effort, None);
        assert_eq!(p.failed, 1);

        sqlx::query(
            "UPDATE runs SET advised_model = NULL, model = NULL, advised_runner = 'claude'",
        )
        .execute(&pool)
        .await
        .unwrap();
        let r = report(&pool, 30, now()).await.unwrap();
        assert_eq!(r.matched, 1, "all-NULL fields equal each other");
    }

    #[tokio::test]
    async fn pairs_are_capped_at_fifty_and_sorted_by_runs_then_names() {
        let pool = test_pool().await;
        let t = "2026-09-30T00:00:00+00:00";
        for i in 0..60 {
            let model = format!("m{i:02}");
            seed(
                &pool,
                "completed",
                t,
                Some("shadow"),
                Some("d"),
                ("claude", &model, "low"),
                SAME,
            )
            .await;
        }
        seed(
            &pool,
            "completed",
            t,
            Some("shadow"),
            Some("d"),
            ("claude", "m59", "low"),
            SAME,
        )
        .await;
        let r = report(&pool, 30, now()).await.unwrap();
        assert_eq!(r.pairs.len(), 50);
        assert_eq!(r.pairs[0].model.as_deref(), Some("m59"));
        assert_eq!(r.pairs[0].runs, 2);
        assert_eq!(r.pairs[1].model.as_deref(), Some("m00"));
    }

    #[test]
    fn days_default_to_thirty_and_clamp() {
        assert_eq!(clamp_days(None), 30);
        assert_eq!(clamp_days(Some(0)), 1);
        assert_eq!(clamp_days(Some(-5)), 1);
        assert_eq!(clamp_days(Some(9999)), 365);
        assert_eq!(clamp_days(Some(7)), 7);
    }
}
