//! `POST /hooks/devtime-session` and its opt-in: what a session nobody launched is told about its
//! project's rework when it starts. Opt-in per project (`autopilot_state.devtime_session_hook`,
//! off by default). A run's key reaches neither route: an app chat gets the summary in its prompt.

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
pub struct DevtimeSessionRequest {
    pub cwd: String,
}

/// `text` is empty when there is nothing to add, and the hook then prints nothing.
#[derive(Serialize)]
pub struct DevtimeSessionAnswer {
    pub text: String,
}

#[derive(Deserialize)]
pub struct DevtimeOptInRequest {
    pub project_id: String,
    pub enabled: bool,
}

/// The summary and the pending `inject` lines for `project`, or nothing. Delivery marks its rows
/// delivered, so it is asked for only once the project is known to be opted in.
async fn session_text(
    pool: &SqlitePool,
    actions: &DevtimeActionsConfig,
    rules: &DevtimeRulesConfig,
    project: &str,
    now: chrono::DateTime<chrono::Utc>,
) -> sqlx::Result<String> {
    if !actions.enabled {
        return Ok(String::new());
    }
    let opted_in: Option<bool> =
        sqlx::query_scalar("SELECT devtime_session_hook FROM autopilot_state WHERE project_id = ?")
            .bind(project)
            .fetch_optional(pool)
            .await?;
    if opted_in != Some(true) {
        return Ok(String::new());
    }
    let mut text =
        crate::devtime::actions::summary::prompt_block(pool, actions, rules, project, now)
            .await
            .map(|block| block.trim().to_owned())
            .unwrap_or_default();
    let deliveries = crate::devtime::actions::deliver::inject_deliveries(
        pool,
        actions,
        project,
        now.timestamp_millis(),
    )
    .await?;
    for delivery in deliveries {
        if !text.is_empty() {
            text.push('\n');
        }
        text.push_str(&delivery.line);
    }
    Ok(text)
}

/// Records the owner's choice. `false` when no rostered project has that id.
async fn set_opt_in(pool: &SqlitePool, project: &str, enabled: bool) -> sqlx::Result<bool> {
    let done =
        sqlx::query("UPDATE autopilot_state SET devtime_session_hook = ? WHERE project_id = ?")
            .bind(enabled)
            .bind(project)
            .execute(pool)
            .await?;
    Ok(done.rows_affected() > 0)
}

/// Adds the devtime summary to a starting session of an opted-in project. Every failure answers
/// empty text: a session never fails to start over this.
pub async fn devtime_session(
    State(state): State<AppState>,
    Json(body): Json<DevtimeSessionRequest>,
) -> Json<DevtimeSessionAnswer> {
    let nothing = || {
        Json(DevtimeSessionAnswer {
            text: String::new(),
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
    match session_text(&state.pool, &actions, &rules, &project, chrono::Utc::now()).await {
        Ok(text) => Json(DevtimeSessionAnswer { text }),
        Err(error) => {
            tracing::warn!(%error, "devtime: could not answer a starting session");
            nothing()
        }
    }
}

/// Turns the devtime SessionStart delivery on or off for one project.
pub async fn devtime_session_opt_in(
    State(state): State<AppState>,
    Json(body): Json<DevtimeOptInRequest>,
) -> Result<StatusCode, StatusCode> {
    match set_opt_in(&state.pool, &body.project_id, body.enabled).await {
        Ok(true) => Ok(StatusCode::NO_CONTENT),
        Ok(false) => Err(StatusCode::NOT_FOUND),
        Err(error) => {
            tracing::warn!(%error, "devtime: could not record the session hook opt-in");
            Err(StatusCode::INTERNAL_SERVER_ERROR)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn roster_alpha(pool: &SqlitePool) {
        sqlx::query("INSERT INTO autopilot_state (project_id, mode) VALUES ('alpha', 'off')")
            .execute(pool)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn a_project_is_off_until_it_opts_in() {
        let pool = crate::testdb::fresh_pool().await;
        roster_alpha(&pool).await;

        let opted: bool = sqlx::query_scalar(
            "SELECT devtime_session_hook FROM autopilot_state WHERE project_id = 'alpha'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert!(!opted, "off by default");

        assert!(set_opt_in(&pool, "alpha", true).await.unwrap());
        assert!(!set_opt_in(&pool, "nobody", true).await.unwrap());
    }

    #[tokio::test]
    async fn only_an_opted_in_project_with_actions_on_is_told_anything() {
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

        let before = session_text(&pool, &on, &rules, "alpha", now).await;
        assert_eq!(before.unwrap(), "", "not opted in");

        set_opt_in(&pool, "alpha", true).await.unwrap();
        let after = session_text(&pool, &on, &rules, "alpha", now).await;
        assert!(after.unwrap().contains("A1"));
        let disabled = session_text(&pool, &off, &rules, "alpha", now).await;
        assert_eq!(disabled.unwrap(), "");
    }
}
