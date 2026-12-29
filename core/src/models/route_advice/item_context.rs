//! What a routed run knows about the item it works on: its files, attempt, last gate output
//! and every model that already failed it. Re-exported from the parent, so the public paths stay
//! `route_advice::{ItemContext, ItemRef, failed_label, item_context}`.
//!
//! That failure history also drives escalation: a retry runs at least one tier above every model
//! that already failed, whatever the router mode. `runs.route_failed` carries it: the launcher
//! stamps a new run with what failed before it, and a run that fails on the work adds its own
//! model. Only Claude models are ranked, so no other runner is ever moved.

use sqlx::SqlitePool;

use super::{Mode, RouteQuery, Router, glob_match, outcome_of_run_end};
use crate::engines::adapters::engine_facts::models_are_ranked;
use crate::execution::runner::CommandRunner;
use crate::gate::GateOutcome;
use crate::models::agent_route::{Rung, at_least, is_critical_stage, tier};

/// The item a run works on, as the route request needs it.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ItemContext {
    pub files: Vec<String>,
    /// `gate_attempts + 1`: which attempt at the item this run is.
    pub attempt: Option<u32>,
    pub gate_output: Option<String>,
    /// `model[@effort]` of every attempt that already failed the item.
    pub failed: Vec<String>,
}

/// How a run names its item: a team item by its id, a sequential job's by its place in the queue.
#[derive(Debug, Clone, Copy)]
pub enum ItemRef {
    Id(i64),
    Ordinal { job_id: i64, ordinal: i64 },
}

/// `model[@effort]`, as the router's `failed` matches it.
pub fn failed_label(model: &str, effort: Option<&str>) -> String {
    match effort {
        Some(effort) if !effort.is_empty() => format!("{model}@{effort}"),
        _ => model.to_owned(),
    }
}

/// The item's files, attempt, last gate output, and every model that already failed it.
///
/// `failed` is a chain: the previous run recorded, in `route_failed`, what had failed before it,
/// so the whole history is that list (read unless the gate passed, so a run that errored before any
/// gate counts too) plus the previous run's own model when its gate failed. A previous run launched
/// with routing off recorded no model here and adds nothing — nothing is guessed. Every read is best-effort: a missing row is an item with no history, never a failed run.
pub async fn item_context(pool: &SqlitePool, item: ItemRef, current_run: i64) -> ItemContext {
    type Row = (
        Option<String>,
        i64,
        Option<String>,
        Option<String>,
        Option<i64>,
    );
    let row: Option<Row> = match item {
        ItemRef::Id(id) => sqlx::query_as(
            "SELECT files, gate_attempts, gate_output, gate_status, run_id FROM job_nodes WHERE id = ?",
        )
        .bind(id)
        .fetch_optional(pool)
        .await,
        ItemRef::Ordinal { job_id, ordinal } => sqlx::query_as(
            "SELECT files, gate_attempts, gate_output, gate_status, run_id
               FROM job_nodes WHERE job_id = ? AND ordinal = ?",
        )
        .bind(job_id)
        .bind(ordinal)
        .fetch_optional(pool)
        .await,
    }
    .unwrap_or_else(|error| {
        tracing::warn!(%error, "could not read a routed run's item");
        None
    });
    let Some((files, gate_attempts, gate_output, gate_status, previous)) = row else {
        return ItemContext::default();
    };
    let mut failed: Vec<String> = Vec::new();
    if gate_status.as_deref() != Some("passed")
        && let Some(previous) = previous.filter(|previous| *previous != current_run)
    {
        let prior: Option<(Option<String>, Option<String>, Option<String>)> =
            sqlx::query_as("SELECT model, effort, route_failed FROM runs WHERE id = ?")
                .bind(previous)
                .fetch_optional(pool)
                .await
                .unwrap_or_default();
        if let Some((model, effort, route_failed)) = prior {
            for label in route_failed
                .as_deref()
                .and_then(|text| serde_json::from_str::<Vec<String>>(text).ok())
                .unwrap_or_default()
            {
                if !failed.contains(&label) {
                    failed.push(label);
                }
            }
            if gate_status.as_deref() == Some("failed")
                && let Some(model) = model.filter(|model| !model.is_empty())
            {
                let label = failed_label(&model, effort.as_deref());
                if !failed.contains(&label) {
                    failed.push(label);
                }
            }
        }
    }
    ItemContext {
        files: files
            .as_deref()
            .and_then(|text| serde_json::from_str::<Vec<String>>(text).ok())
            .unwrap_or_default(),
        attempt: u32::try_from(gate_attempts + 1).ok(),
        gate_output,
        failed,
    }
}

/// Whether a finished run failed on its own work. A failed gate did; a gate that could not measure,
/// a passed one, a rate limit, a transient API error, a deadline and a killed CLI (`-1`) did not.
pub fn is_model_failure(
    terminal_status: &str,
    exit_code: i32,
    stdout: &str,
    gate: Option<&GateOutcome>,
) -> bool {
    match gate {
        Some(gate) => matches!(gate, GateOutcome::Failed { .. }),
        None => {
            terminal_status == "failed" && exit_code != -1 && outcome_of_run_end(stdout).is_none()
        }
    }
}

/// The `route_failed` labels of a run. Best-effort: an unreadable row has no history.
pub(super) async fn prior_failures(pool: &SqlitePool, run_id: i64) -> Vec<String> {
    let stored: Option<Option<String>> =
        sqlx::query_scalar("SELECT route_failed FROM runs WHERE id = ?")
            .bind(run_id)
            .fetch_optional(pool)
            .await
            .unwrap_or_else(|error| {
                tracing::warn!(run_id, %error, "could not read a run's failed models");
                None
            });
    stored
        .flatten()
        .and_then(|text| serde_json::from_str(&text).ok())
        .unwrap_or_default()
}

/// Adds `labels` to a run's `route_failed`, each one once. A failed write only warns.
pub async fn add_failures(pool: &SqlitePool, run_id: i64, labels: &[String]) {
    if labels.is_empty() {
        return;
    }
    let mut failed = prior_failures(pool, run_id).await;
    for label in labels {
        if !failed.contains(label) {
            failed.push(label.clone());
        }
    }
    if let Err(error) = sqlx::query("UPDATE runs SET route_failed = ? WHERE id = ?")
        .bind(serde_json::to_string(&failed).unwrap_or_default())
        .bind(run_id)
        .execute(pool)
        .await
    {
        tracing::warn!(run_id, %error, "could not record a run's failed models");
    }
}

/// What had failed before the latest earlier run of a tree worktree, and that run's own failure:
/// a tree node's retries all run in the worktree of its branch.
pub async fn worktree_failures(pool: &SqlitePool, worktree: &str, current_run: i64) -> Vec<String> {
    let previous: Option<i64> = sqlx::query_scalar(
        "SELECT id FROM runs WHERE cwd = ? AND id < ? ORDER BY id DESC LIMIT 1",
    )
    .bind(worktree)
    .bind(current_run)
    .fetch_optional(pool)
    .await
    .unwrap_or_else(|error| {
        tracing::warn!(run_id = current_run, %error, "could not read a worktree's previous run");
        None
    });
    match previous {
        Some(previous) => prior_failures(pool, previous).await,
        None => Vec::new(),
    }
}

/// Records that `run_id` failed on its work, under the model it ran: the recorded one, else the one
/// its stream names (an unrouted run records none). Safe to call from every place that learns of
/// the failure, the label is added once. A run whose model is unknown adds nothing.
pub async fn record_failure(pool: &SqlitePool, run_id: i64) {
    let row: Option<(Option<String>, Option<String>)> =
        sqlx::query_as("SELECT model, effort FROM runs WHERE id = ?")
            .bind(run_id)
            .fetch_optional(pool)
            .await
            .unwrap_or_default();
    let Some((model, effort)) = row else {
        return;
    };
    let model = match model.filter(|model| !model.is_empty()) {
        Some(model) => Some(model),
        None => crate::execution::runs::run_output::stdout(pool, run_id)
            .await
            .ok()
            .flatten()
            .and_then(|stdout| crate::execution::runner::model_from_stream(&stdout)),
    };
    if let Some(model) = model {
        add_failures(pool, run_id, &[failed_label(&model, effort.as_deref())]).await;
    }
}

/// The model to launch instead of `current`, or `None` to leave it: one tier above the highest
/// Claude model in `failed`, capped at opus. `allowed` is the runner's pool of globs, empty for no
/// restriction; a pool with nothing high enough leaves the model alone.
pub fn escalated(current: &str, failed: &[String], allowed: &[String]) -> Option<String> {
    let worst = failed
        .iter()
        .filter_map(|label| tier(label.split('@').next().unwrap_or(label)))
        .max()?;
    let target = (worst + 1).min(Rung::Opus as u8);
    if tier(current).is_some_and(|have| have >= target) {
        return None;
    }
    [Rung::Haiku, Rung::Sonnet, Rung::Opus]
        .into_iter()
        .filter(|rung| *rung as u8 >= target)
        .find_map(|rung| {
            let alias = rung.as_alias();
            if allowed.is_empty() || allowed.iter().any(|glob| glob_match(glob, alias)) {
                return Some(alias.to_owned());
            }
            allowed
                .iter()
                .find(|id| !id.contains(['*', '?']) && tier(id) == Some(rung as u8))
                .cloned()
        })
}

/// [`escalated`] for a Claude launch that names `model`, or runs `default` when it names none. A
/// critical stage's default is already held at the floor, so that is what it is compared with.
pub(super) fn escalated_launch(
    model: Option<&str>,
    default: &str,
    critical_floor: Option<&str>,
    failed: &[String],
    allowed: &[String],
) -> Option<String> {
    let current = model.unwrap_or(match critical_floor {
        Some(floor) => at_least(default, floor),
        None => default,
    });
    escalated(current, failed, allowed)
}

/// The floor a launch of `stage` is held to, when the stage is critical.
pub(super) fn floor_of(stage: Option<&str>) -> Option<String> {
    stage.is_some_and(is_critical_stage).then(|| {
        crate::config::models_config_now()
            .critical_floor_model
            .unwrap_or_else(|| crate::models::agent_route::DEFAULT_FLOOR_MODEL.to_owned())
    })
}

/// The model a new or continuing run hands to its runner: the one its role configures for the
/// route's stage (held at the floor for plan and review), then raised above what already failed
/// this work. Every launch that builds a [`RouteQuery`] takes its model from here, so no path names
/// one stage to the router and another to the floor. A pin is never raised. The whole order is on
/// [`super::resolve`].
pub async fn launch_model(
    pool: &SqlitePool,
    run_id: i64,
    runner: &dyn CommandRunner,
    route: Option<&RouteQuery>,
) -> Option<String> {
    let stage = route.and_then(|query| query.stage.as_deref());
    let model = runner.model_for_stage(stage);
    match route {
        Some(query) if query.pin.is_none() => {
            let router = runner.router();
            escalate_unrouted(pool, run_id, model, router.as_deref(), stage).await
        }
        _ => model,
    }
}

/// Escalation for a launch the router does not decide (no router, or routing off): the raised
/// model, written to the run, or `model` as it was. A router that does route is left to
/// `resolve`. Called while the run is created, not inside its task: a read there would delay the
/// registration of a steerable run's channel.
async fn escalate_unrouted(
    pool: &SqlitePool,
    run_id: i64,
    model: Option<String>,
    router: Option<&Router>,
    stage: Option<&str>,
) -> Option<String> {
    if router.is_some_and(|router| router.runs_mode() != Mode::Off) {
        return model;
    }
    let stage = router.and(stage);
    let failed = prior_failures(pool, run_id).await;
    if failed.is_empty() {
        return model;
    }
    let config = crate::config::models_config_now();
    let (engine, default, allowed) = match router {
        Some(router) => (
            router.primary.kind.as_str(),
            router.primary.default_model.clone(),
            router.primary.models.clone(),
        ),
        None => (
            config.active_runner(),
            config.claude_model.clone(),
            Vec::new(),
        ),
    };
    if !models_are_ranked(engine) {
        return model;
    }
    let floor = floor_of(stage);
    let Some(raised) = escalated_launch(
        model.as_deref(),
        &default,
        floor.as_deref(),
        &failed,
        &allowed,
    ) else {
        return model;
    };
    if let Err(error) = sqlx::query("UPDATE runs SET model = ? WHERE id = ?")
        .bind(&raised)
        .bind(run_id)
        .execute(pool)
        .await
    {
        tracing::warn!(run_id, %error, "could not record a run's escalated model");
    }
    Some(raised)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn labels(all: &[&str]) -> Vec<String> {
        all.iter().map(|label| (*label).to_owned()).collect()
    }

    #[test]
    fn a_retry_goes_one_tier_above_the_highest_failed_model() {
        let up = |current: &str, failed: &[&str]| escalated(current, &labels(failed), &[]);
        assert_eq!(up("haiku", &["claude-haiku-5"]).as_deref(), Some("sonnet"));
        assert_eq!(
            up("claude-sonnet-5", &["claude-sonnet-5@high"]).as_deref(),
            Some("opus")
        );
        assert_eq!(up("haiku", &["haiku", "sonnet"]).as_deref(), Some("opus"));
        // Already high enough, a capped ladder, and nothing rankable: left alone.
        assert_eq!(up("opus", &["haiku"]), None);
        assert_eq!(up("opus", &["opus"]), None);
        assert_eq!(up("haiku", &["gpt-5.6-terra"]), None);
        assert_eq!(up("haiku", &[]), None);
    }

    #[test]
    fn escalation_stays_inside_the_pool() {
        let failed = labels(&["haiku"]);
        assert_eq!(
            escalated("haiku", &failed, &labels(&["haiku", "opus"])).as_deref(),
            Some("opus")
        );
        assert_eq!(
            escalated("haiku", &failed, &labels(&["claude-sonnet-5"])).as_deref(),
            Some("claude-sonnet-5")
        );
        assert_eq!(escalated("haiku", &failed, &labels(&["haiku"])), None);
    }

    #[test]
    fn a_critical_stage_without_a_model_is_compared_at_its_floor() {
        let failed = labels(&["haiku"]);
        assert_eq!(
            escalated_launch(None, "haiku", Some("opus"), &failed, &[]),
            None
        );
        assert_eq!(
            escalated_launch(None, "haiku", None, &failed, &[]).as_deref(),
            Some("sonnet")
        );
    }

    #[test]
    fn infrastructure_failures_are_not_model_failures() {
        let failed_gate = GateOutcome::Failed {
            exit_code: 1,
            output: String::new(),
        };
        let errored_gate = GateOutcome::Errored {
            reason: "no tool".to_owned(),
        };
        assert!(is_model_failure("completed", 0, "", Some(&failed_gate)));
        assert!(!is_model_failure("failed", 1, "", Some(&errored_gate)));
        assert!(is_model_failure("failed", 1, "", None));
        assert!(!is_model_failure("failed", -1, "", None));
        assert!(!is_model_failure("timed_out", 1, "", None));
        assert!(!is_model_failure("completed", 0, "", None));
    }

    #[tokio::test]
    async fn an_unrouted_launch_goes_above_what_already_failed_the_run() {
        let pool = crate::testdb::fresh_pool().await;
        let run: i64 = sqlx::query_scalar(
            "INSERT INTO runs (project_id, prompt, mode, status, route_failed, created_at)
             VALUES ('p', 'x', 'worktree', 'running', '[\"claude-haiku-5\"]', '')
             RETURNING id",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        let runner = crate::execution::runner::ClaudeCliRunner {
            model: "sonnet".to_owned(),
            plan_model: Some("haiku".to_owned()),
            review_model: None,
            resolve_model: None,
            resolve_effort: None,
        };
        let route = RouteQuery {
            task: "x".to_owned(),
            stage: Some("plan".to_owned()),
            item: None,
            resume: true,
            restrict_runners: None,
            pin: None,
            judged_later: false,
            effort: None,
            codex_profile: None,
        };

        let model = launch_model(&pool, run, &runner, Some(&route)).await;

        assert_eq!(model.as_deref(), Some("sonnet"));
    }

    #[tokio::test]
    async fn a_failure_is_recorded_once_and_the_worktree_carries_it() {
        let pool = crate::testdb::fresh_pool().await;
        let run: i64 = sqlx::query_scalar(
            "INSERT INTO runs (project_id, prompt, mode, status, model, effort, route_failed, \
                               cwd, created_at)
             VALUES ('p', 'x', 'worktree', 'failed', 'claude-haiku-5', 'low', '[\"m\"]', 'wt', '')
             RETURNING id",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        record_failure(&pool, run).await;
        record_failure(&pool, run).await;
        assert_eq!(
            worktree_failures(&pool, "wt", run + 1).await,
            labels(&["m", "claude-haiku-5@low"])
        );
    }
}
