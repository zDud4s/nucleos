//! What the devtime pillar says to a Claude Code session through its hooks.
//!
//! Also here: `POST /hooks/devtime-summary` and its per-project switch
//! (`autopilot_state.devtime_summary_enabled`, off by default, migration 0383): the short top-leaks
//! summary alone, with no pending deliveries and no marking.

mod session_start;

pub use self::session_start::*;

use std::path::Path;
use std::time::{Duration, Instant};

use axum::Json;
use axum::extract::State;
use axum::http::StatusCode;
use serde::{Deserialize, Serialize};
use sqlx::SqlitePool;

use crate::config::{DevtimeActionsConfig, DevtimeConfig, DevtimeRulesConfig};
use crate::state::AppState;

#[derive(Deserialize)]
pub struct DevtimeSummaryRequest {
    pub cwd: String,
}

/// `summary` is empty when there is nothing to say.
#[derive(Serialize)]
pub struct DevtimeSummaryAnswer {
    pub summary: String,
}

#[derive(Deserialize)]
pub struct DevtimeSummaryToggleRequest {
    pub project_id: String,
    pub enabled: bool,
}

/// Whether `project` asked for the summary. A project that is not rostered is off.
pub async fn summary_enabled(pool: &SqlitePool, project: &str) -> sqlx::Result<bool> {
    let on: Option<bool> = sqlx::query_scalar(
        "SELECT devtime_summary_enabled FROM autopilot_state WHERE project_id = ?",
    )
    .bind(project)
    .fetch_optional(pool)
    .await?;
    Ok(on == Some(true))
}

/// Records the owner's choice. `false` when no rostered project has that id.
pub async fn set_summary_enabled(
    pool: &SqlitePool,
    project: &str,
    enabled: bool,
) -> sqlx::Result<bool> {
    let done =
        sqlx::query("UPDATE autopilot_state SET devtime_summary_enabled = ? WHERE project_id = ?")
            .bind(enabled)
            .bind(project)
            .execute(pool)
            .await?;
    Ok(done.rows_affected() > 0)
}

/// The summary for `project`, empty unless devtime actions are on and the project switched it on.
pub async fn session_summary(
    pool: &SqlitePool,
    actions: &DevtimeActionsConfig,
    rules: &DevtimeRulesConfig,
    project: &str,
    now: chrono::DateTime<chrono::Utc>,
) -> sqlx::Result<String> {
    if !actions.enabled || !summary_enabled(pool, project).await? {
        return Ok(String::new());
    }
    Ok(
        crate::devtime::actions::summary::prompt_block(pool, actions, rules, project, now)
            .await
            .map(|block| block.trim().to_owned())
            .unwrap_or_default(),
    )
}

/// The devtime summary for the project `cwd` belongs to. Every failure answers an empty summary.
pub async fn devtime_summary(
    State(state): State<AppState>,
    Json(body): Json<DevtimeSummaryRequest>,
) -> Json<DevtimeSummaryAnswer> {
    let nothing = || {
        Json(DevtimeSummaryAnswer {
            summary: String::new(),
        })
    };
    let actions = crate::devtime::current_actions(&DevtimeActionsConfig::default());
    if !actions.enabled {
        return nothing();
    }
    let deadline = Instant::now() + Duration::from_secs(5);
    let Ok(project) =
        crate::execution::vcs::project_for_worktree(&state.pool, Path::new(&body.cwd), deadline)
            .await
    else {
        return nothing();
    };
    let rules = crate::settings::get_opt::<DevtimeConfig>(&crate::settings::Scope::Machine)
        .map_or_else(DevtimeRulesConfig::default, |doc| doc.rules.clone());
    match session_summary(&state.pool, &actions, &rules, &project, chrono::Utc::now()).await {
        Ok(summary) => Json(DevtimeSummaryAnswer { summary }),
        Err(error) => {
            tracing::warn!(%error, "devtime: could not answer a summary request");
            nothing()
        }
    }
}

/// Turns the devtime summary on or off for one project.
pub async fn devtime_summary_toggle(
    State(state): State<AppState>,
    Json(body): Json<DevtimeSummaryToggleRequest>,
) -> Result<StatusCode, StatusCode> {
    match set_summary_enabled(&state.pool, &body.project_id, body.enabled).await {
        Ok(true) => Ok(StatusCode::NO_CONTENT),
        Ok(false) => Err(StatusCode::NOT_FOUND),
        Err(error) => {
            tracing::warn!(%error, "devtime: could not record the summary switch");
            Err(StatusCode::INTERNAL_SERVER_ERROR)
        }
    }
}

#[cfg(test)]
mod summary_tests {
    use super::*;

    async fn roster_alpha(pool: &SqlitePool) {
        sqlx::query("INSERT INTO autopilot_state (project_id, mode) VALUES ('alpha', 'off')")
            .execute(pool)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn the_switch_is_off_until_set_and_unknown_projects_are_refused() {
        let pool = crate::testdb::fresh_pool().await;
        roster_alpha(&pool).await;
        assert!(!summary_enabled(&pool, "alpha").await.unwrap());
        assert!(set_summary_enabled(&pool, "alpha", true).await.unwrap());
        assert!(summary_enabled(&pool, "alpha").await.unwrap());
        assert!(!set_summary_enabled(&pool, "nobody", true).await.unwrap());
        assert!(!summary_enabled(&pool, "nobody").await.unwrap());
    }

    #[tokio::test]
    async fn only_a_switched_on_project_with_actions_on_gets_a_summary() {
        let pool = crate::testdb::fresh_pool().await;
        roster_alpha(&pool).await;
        sqlx::query(
            "INSERT INTO devtime_findings (finding_key, project_id, session_id, scope, rule_id,
                 rule_version, level, waste, lever, confidence, lane, started_at, ended_at,
                 cost_ms, count, rules_version, parser_version)
             VALUES ('k1', 'alpha', 's1', 'session', 'A1', 1, 'base', 'rework', 'spec_gap',
                     'inferred', 'main', ?1, ?1, 10, 1, 'v1', 1)",
        )
        .bind("2026-10-15T09:00:00.000Z")
        .execute(&pool)
        .await
        .unwrap();
        let now = chrono::DateTime::parse_from_rfc3339("2026-10-17T12:00:00Z")
            .unwrap()
            .with_timezone(&chrono::Utc);
        let on = DevtimeActionsConfig {
            enabled: true,
            ..Default::default()
        };
        let off = DevtimeActionsConfig {
            enabled: false,
            ..Default::default()
        };
        let rules = DevtimeRulesConfig::default();

        let before = session_summary(&pool, &on, &rules, "alpha", now).await;
        assert_eq!(before.unwrap(), "", "switched off");

        set_summary_enabled(&pool, "alpha", true).await.unwrap();
        let after = session_summary(&pool, &on, &rules, "alpha", now).await;
        assert!(after.unwrap().contains("A1"));
        let disabled = session_summary(&pool, &off, &rules, "alpha", now).await;
        assert_eq!(disabled.unwrap(), "");
    }
}
