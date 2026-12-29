//! The record of subagent spawns and how each one ended: what the `agents` router surface decided,
//! and the evidence escalation and the cost report read back. A failed or re-dispatched task is the
//! signal that the next spawn of the same description should start one rung higher.
//!
//! Nothing here fails the hook: callers log and carry on, a missing row only means less evidence.

use sqlx::SqlitePool;
use std::collections::{BTreeMap, HashSet};

use super::agent_route::{Rung, rung_of_model_id};
use crate::config::ModelsConfig;
use serde_json::Value;

/// Descriptions at or above this word overlap are the same task dispatched again.
const SIMILAR_JACCARD: f64 = 0.8;

/// How a spawn ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SpawnOutcome {
    Ok,
    Error,
}

impl SpawnOutcome {
    fn as_str(self) -> &'static str {
        match self {
            SpawnOutcome::Ok => "ok",
            SpawnOutcome::Error => "error",
        }
    }
}

/// A spawn about to be recorded.
#[derive(Debug, Clone)]
pub struct NewSpawn {
    pub session_id: String,
    pub subagent_type: String,
    pub description: String,
    pub model: Option<String>,
    pub source: &'static str,
    pub mode: &'static str,
    pub advised_model: Option<String>,
    pub route_decision_id: Option<String>,
    pub failed: Vec<String>,
}

/// What a finished subagent's transcript says it ran on and what that cost.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Spent {
    pub model: Option<String>,
    pub cost_usd: Option<f64>,
}

/// The [`Spent`] in the transcript the hook names; unknown when it cannot be read.
pub async fn spent_by(transcript_path: Option<String>, agent_id: Option<String>) -> Spent {
    let (Some(path), Some(agent_id)) = (transcript_path, agent_id) else {
        return Spent::default();
    };
    tokio::task::spawn_blocking(move || {
        crate::sessions::transcript_bytes(std::path::Path::new(&path))
            .map(|bytes| spent_in(&bytes, &agent_id, &crate::config::models_config_now()))
            .unwrap_or_default()
    })
    .await
    .unwrap_or_default()
}

/// PURE: reads [`Spent`] from a transcript, counting only the messages of subagent `agent_id`, so a
/// parent session's transcript is never billed to its child. One message without a price leaves the
/// cost unknown.
fn spent_in(transcript: &[u8], agent_id: &str, models: &ModelsConfig) -> Spent {
    // A message is repeated once per content block; its last line carries the final counts.
    let mut messages: BTreeMap<String, (String, Value)> = BTreeMap::new();
    let mut last_model = None;
    for line in transcript.split(|byte| *byte == b'\n') {
        let Ok(mut line) = serde_json::from_slice::<Value>(line) else {
            continue;
        };
        if line["type"] != "assistant" || line["isSidechain"] != true || line["agentId"] != agent_id
        {
            continue;
        }
        let message = line["message"].take();
        let (Some(id), Some(model)) = (message["id"].as_str(), message["model"].as_str()) else {
            continue;
        };
        if model == "<synthetic>" {
            continue;
        }
        last_model = Some(model.to_owned());
        messages.insert(id.to_owned(), (model.to_owned(), message["usage"].clone()));
    }
    let cost_usd = messages
        .values()
        .map(|(model, usage)| message_cost(models, model, usage))
        .sum::<Option<f64>>()
        .filter(|_| !messages.is_empty());
    Spent {
        model: last_model,
        cost_usd,
    }
}

/// One message at its own tier and mode. Cache writes of an unknown duration are priced as 1-hour
/// ones, as the devtime cost report's best figure does.
fn message_cost(models: &ModelsConfig, model: &str, usage: &Value) -> Option<f64> {
    let count = |key: &str| usage[key].as_i64().unwrap_or(0);
    let (input, output) = (count("input_tokens"), count("output_tokens"));
    let cache_read = count("cache_read_input_tokens");
    let cache_creation = count("cache_creation_input_tokens");
    let rates = models.price_of(model)?.rates_for(
        u64::try_from(input + cache_read + cache_creation).unwrap_or(0),
        usage["speed"] == "fast",
        usage["inference_geo"] == "us",
    );
    let (one_hour, one_hour_rate) =
        match usage["cache_creation"]["ephemeral_1h_input_tokens"].as_i64() {
            Some(tokens) => (tokens, rates.cache_write_1h),
            None => (cache_creation, rates.cache_write_1h.or(rates.cache_write)),
        };
    let mut usd = 0.0;
    for (tokens, rate) in [
        (input, rates.input),
        (output, rates.output),
        (cache_read, rates.cache_read),
        ((cache_creation - one_hour).max(0), rates.cache_write),
        (one_hour, one_hour_rate),
    ] {
        if tokens > 0 {
            usd += tokens as f64 * rate? / 1_000_000.0;
        }
    }
    Some(usd)
}

fn unix_now() -> i64 {
    chrono::Utc::now().timestamp()
}

fn word_set(text: &str) -> HashSet<String> {
    text.to_lowercase()
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
        .map(str::to_owned)
        .collect()
}

/// Whether two descriptions read as the same task: word sets with Jaccard overlap of at least 0.8.
pub fn similar(a: &str, b: &str) -> bool {
    let (a, b) = (word_set(a), word_set(b));
    if a.is_empty() || b.is_empty() {
        return a.is_empty() && b.is_empty();
    }
    let both = a.intersection(&b).count() as f64;
    let either = a.union(&b).count() as f64;
    both / either >= SIMILAR_JACCARD
}

pub(crate) fn rung_of(model: &str) -> Option<Rung> {
    Rung::parse_alias(&model.to_ascii_lowercase()).or_else(|| rung_of_model_id(model))
}

/// Records a spawn and returns its row id.
pub async fn record_spawn(pool: &SqlitePool, spawn: &NewSpawn) -> Result<i64, sqlx::Error> {
    record_spawn_at(pool, spawn, unix_now()).await
}

async fn record_spawn_at(
    pool: &SqlitePool,
    spawn: &NewSpawn,
    now: i64,
) -> Result<i64, sqlx::Error> {
    let failed = serde_json::to_string(&spawn.failed).unwrap_or_else(|_| "[]".into());
    let done = sqlx::query(
        "INSERT INTO agent_spawns (session_id, subagent_type, description, model, source, mode,
                                   advised_model, route_decision_id, failed, spawned_at)
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(&spawn.session_id)
    .bind(&spawn.subagent_type)
    .bind(&spawn.description)
    .bind(&spawn.model)
    .bind(spawn.source)
    .bind(spawn.mode)
    .bind(&spawn.advised_model)
    .bind(&spawn.route_decision_id)
    .bind(failed)
    .bind(now)
    .execute(pool)
    .await?;
    Ok(done.last_insert_rowid())
}

/// Links an outcome to the most recent still-open spawn of the session (of `agent_type` when given).
/// A failure only warns: the hook that reports this must never be held up by it.
pub async fn record_outcome(
    pool: &SqlitePool,
    session_id: &str,
    agent_id: Option<&str>,
    agent_type: Option<&str>,
    outcome: SpawnOutcome,
    spent: &Spent,
) -> bool {
    let recorded = record_outcome_at(
        pool,
        session_id,
        agent_id,
        agent_type,
        outcome,
        spent,
        unix_now(),
    )
    .await;
    if recorded {
        super::agent_report::guard_apply(pool).await;
        crate::agent_report::guard_runs_surface(pool).await;
    }
    recorded
}

async fn record_outcome_at(
    pool: &SqlitePool,
    session_id: &str,
    agent_id: Option<&str>,
    agent_type: Option<&str>,
    outcome: SpawnOutcome,
    spent: &Spent,
    now: i64,
) -> bool {
    let _ = agent_id; // Claude Code's id is not known at spawn time, so it cannot key the link.
    let done = sqlx::query(
        "UPDATE agent_spawns SET ended_at = ?, outcome = ?, cost_usd = ?,
             model = COALESCE(model, ?)
         WHERE id = (SELECT id FROM agent_spawns
                     WHERE session_id = ? AND ended_at IS NULL
                       AND (? IS NULL OR subagent_type = ?)
                     ORDER BY spawned_at DESC, id DESC LIMIT 1)",
    )
    .bind(now)
    .bind(outcome.as_str())
    .bind(spent.cost_usd)
    .bind(&spent.model)
    .bind(session_id)
    .bind(agent_type)
    .bind(agent_type)
    .execute(pool)
    .await;
    match done {
        Ok(r) => r.rows_affected() > 0,
        Err(e) => {
            tracing::warn!("agent spawn outcome not recorded: {e}");
            false
        }
    }
}

/// The rungs that already failed this task in this session: spawns of a near-identical description
/// that ended in error, or that were dispatched again afterwards.
pub async fn recent_failures(
    pool: &SqlitePool,
    session_id: &str,
    description: &str,
    window_secs: i64,
) -> Vec<Rung> {
    recent_failures_at(pool, session_id, description, window_secs, unix_now()).await
}

async fn recent_failures_at(
    pool: &SqlitePool,
    session_id: &str,
    description: &str,
    window_secs: i64,
    now: i64,
) -> Vec<Rung> {
    let rows: Vec<(Option<String>, Option<String>, Option<String>)> = match sqlx::query_as(
        "SELECT description, model, outcome FROM agent_spawns
         WHERE session_id = ? AND spawned_at >= ? ORDER BY spawned_at, id",
    )
    .bind(session_id)
    .bind(now - window_secs)
    .fetch_all(pool)
    .await
    {
        Ok(rows) => rows,
        Err(e) => {
            tracing::warn!("agent spawn failures not read: {e}");
            return Vec::new();
        }
    };
    let same: Vec<_> = rows
        .iter()
        .filter(|(d, _, _)| similar(d.as_deref().unwrap_or(""), description))
        .collect();
    let mut out = Vec::new();
    for (pos, (_, model, outcome)) in same.iter().enumerate() {
        let redispatched = pos + 1 < same.len();
        if (outcome.as_deref() == Some("error") || redispatched)
            && let Some(rung) = model.as_deref().and_then(rung_of)
            && !out.contains(&rung)
        {
            out.push(rung);
        }
    }
    out
}

/// Marks spawns that never reported an outcome and are older than `older_than_secs` as `lost`, so a
/// dead agent is not "in progress" for ever. Returns how many.
pub async fn sweep_lost(pool: &SqlitePool, older_than_secs: i64) -> u64 {
    sweep_lost_at(pool, older_than_secs, unix_now()).await
}

async fn sweep_lost_at(pool: &SqlitePool, older_than_secs: i64, now: i64) -> u64 {
    sqlx::query(
        "UPDATE agent_spawns SET outcome = 'lost', ended_at = ?
         WHERE ended_at IS NULL AND spawned_at < ?",
    )
    .bind(now)
    .bind(now - older_than_secs)
    .execute(pool)
    .await
    .map(|r| r.rows_affected())
    .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::agent_route::{SOURCE_LADDER, SOURCE_ROUTER};

    const NOW: i64 = 1_800_000_000;
    const WINDOW: i64 = 600;

    async fn pool() -> SqlitePool {
        crate::testdb::fresh_pool().await
    }

    fn spawn(session: &str, description: &str, model: &str) -> NewSpawn {
        NewSpawn {
            session_id: session.into(),
            subagent_type: "worker".into(),
            description: description.into(),
            model: Some(model.into()),
            source: SOURCE_LADDER,
            mode: "shadow",
            advised_model: None,
            route_decision_id: None,
            failed: Vec::new(),
        }
    }

    fn priced() -> ModelsConfig {
        let mut models = ModelsConfig::default();
        models.model_prices.insert(
            "claude-x".into(),
            crate::config::ModelPrice {
                input: Some(1.0),
                output: Some(10.0),
                cache_read: Some(0.1),
                cache_write: Some(2.0),
                cache_write_1h: Some(4.0),
                ..Default::default()
            },
        );
        models
    }

    fn line(agent: &str, id: &str, model: &str, output: i64) -> String {
        format!(
            r#"{{"type":"assistant","timestamp":"2026-10-04T10:00:00.000Z","sessionId":"s","isSidechain":true,"agentId":"{agent}","message":{{"id":"{id}","model":"{model}","usage":{{"input_tokens":1000000,"output_tokens":{output},"cache_creation_input_tokens":2000000,"cache_creation":{{"ephemeral_1h_input_tokens":1000000}}}},"content":[]}}}}"#
        )
    }

    #[test]
    fn a_transcript_bills_only_its_agents_messages_once_each() {
        let transcript = [
            line("a1", "m1", "claude-x", 1),
            line("a1", "m1", "claude-x", 100_000),
            line("other", "m2", "claude-x", 100_000),
        ]
        .join("\n");
        let spent = spent_in(transcript.as_bytes(), "a1", &priced());
        assert_eq!(spent.model.as_deref(), Some("claude-x"));
        // 1 input + 2 five-minute write + 4 one-hour write + 1 output.
        assert!((spent.cost_usd.unwrap() - 8.0).abs() < 1e-9, "{spent:?}");
        assert_eq!(
            spent_in(transcript.as_bytes(), "absent", &priced()),
            Spent::default()
        );
    }

    #[test]
    fn an_unpriced_message_leaves_the_cost_unknown() {
        let transcript = [
            line("a1", "m1", "claude-x", 1),
            line("a1", "m2", "claude-unlisted", 1),
        ]
        .join("\n");
        let spent = spent_in(transcript.as_bytes(), "a1", &priced());
        assert_eq!(spent.model.as_deref(), Some("claude-unlisted"));
        assert_eq!(spent.cost_usd, None);
    }

    #[tokio::test]
    async fn an_outcome_fills_a_missing_model_and_keeps_a_recorded_one() {
        let pool = pool().await;
        let mut unknown = spawn("s1", "first", "haiku");
        unknown.model = None;
        record_spawn_at(&pool, &unknown, NOW).await.unwrap();
        record_spawn_at(&pool, &spawn("s2", "second", "haiku"), NOW)
            .await
            .unwrap();
        let spent = Spent {
            model: Some("claude-x".into()),
            cost_usd: None,
        };
        for session in ["s1", "s2"] {
            record_outcome_at(
                &pool,
                session,
                None,
                None,
                SpawnOutcome::Ok,
                &spent,
                NOW + 1,
            )
            .await;
        }
        let models: Vec<String> =
            sqlx::query_scalar("SELECT model FROM agent_spawns ORDER BY session_id")
                .fetch_all(&pool)
                .await
                .unwrap();
        assert_eq!(models, ["claude-x", "haiku"]);
    }

    #[tokio::test]
    async fn a_spawn_and_its_outcome_land_in_one_row() {
        let pool = pool().await;
        let mut s = spawn("s1", "find the retry code", "haiku");
        s.source = SOURCE_ROUTER;
        s.advised_model = Some("haiku".into());
        record_spawn_at(&pool, &s, NOW).await.unwrap();
        assert!(
            record_outcome_at(
                &pool,
                "s1",
                None,
                Some("worker"),
                SpawnOutcome::Ok,
                &Spent {
                    model: None,
                    cost_usd: Some(0.5),
                },
                NOW + 5
            )
            .await
        );
        let row: (i64, String, f64, String, Option<String>) = sqlx::query_as(
            "SELECT ended_at, outcome, cost_usd, source, advised_model FROM agent_spawns",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(
            row,
            (
                NOW + 5,
                "ok".into(),
                0.5,
                "router".into(),
                Some("haiku".into())
            )
        );
        let rows: (i64,) = sqlx::query_as("SELECT COUNT(*) FROM agent_spawns")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(rows.0, 1);
    }

    #[tokio::test]
    async fn an_errored_agent_is_a_failure_for_the_next_request() {
        let pool = pool().await;
        record_spawn_at(&pool, &spawn("s1", "fix the parser", "sonnet"), NOW)
            .await
            .unwrap();
        record_outcome_at(
            &pool,
            "s1",
            None,
            None,
            SpawnOutcome::Error,
            &Spent::default(),
            NOW + 10,
        )
        .await;
        let got = recent_failures_at(&pool, "s1", "fix the parser", WINDOW, NOW + 20).await;
        assert_eq!(got, vec![Rung::Sonnet]);
    }

    #[tokio::test]
    async fn a_near_identical_redispatch_counts_as_the_first_having_failed() {
        let pool = pool().await;
        record_spawn_at(
            &pool,
            &spawn("s1", "fix the parser for nested lists", "haiku"),
            NOW,
        )
        .await
        .unwrap();
        record_spawn_at(
            &pool,
            &spawn("s1", "Fix the parser for nested lists.", "sonnet"),
            NOW + 30,
        )
        .await
        .unwrap();
        let got = recent_failures_at(
            &pool,
            "s1",
            "fix the parser for nested lists",
            WINDOW,
            NOW + 40,
        )
        .await;
        // Only the first spawn failed: the redispatch is the attempt in flight, not a failure.
        assert_eq!(got, vec![Rung::Haiku]);
    }

    #[tokio::test]
    async fn a_different_description_or_session_is_not_a_failure() {
        let pool = pool().await;
        record_spawn_at(&pool, &spawn("s1", "fix the parser", "sonnet"), NOW)
            .await
            .unwrap();
        record_outcome_at(
            &pool,
            "s1",
            None,
            None,
            SpawnOutcome::Error,
            &Spent::default(),
            NOW + 1,
        )
        .await;
        assert!(
            recent_failures_at(&pool, "s2", "fix the parser", WINDOW, NOW + 2)
                .await
                .is_empty()
        );
        assert!(
            recent_failures_at(&pool, "s1", "write the release notes", WINDOW, NOW + 2)
                .await
                .is_empty()
        );
    }

    #[tokio::test]
    async fn failures_outside_the_window_are_forgotten() {
        let pool = pool().await;
        record_spawn_at(&pool, &spawn("s1", "fix the parser", "sonnet"), NOW)
            .await
            .unwrap();
        record_outcome_at(
            &pool,
            "s1",
            None,
            None,
            SpawnOutcome::Error,
            &Spent::default(),
            NOW + 1,
        )
        .await;
        assert!(
            recent_failures_at(&pool, "s1", "fix the parser", WINDOW, NOW + WINDOW + 5)
                .await
                .is_empty()
        );
    }

    #[tokio::test]
    async fn a_spawn_with_no_outcome_for_too_long_is_not_counted_as_open_forever() {
        let pool = pool().await;
        record_spawn_at(&pool, &spawn("s1", "fix the parser", "sonnet"), NOW)
            .await
            .unwrap();
        let later = NOW + WINDOW + 5;
        assert!(
            recent_failures_at(&pool, "s1", "fix the parser", WINDOW, later)
                .await
                .is_empty()
        );
        assert_eq!(sweep_lost_at(&pool, WINDOW, later).await, 1);
        let outcome: (String,) = sqlx::query_as("SELECT outcome FROM agent_spawns")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(outcome.0, "lost");
        assert_eq!(sweep_lost_at(&pool, WINDOW, later).await, 0);
    }

    #[test]
    fn similarity_is_word_overlap_not_substring() {
        assert!(similar("Fix the parser!", "fix the parser"));
        assert!(!similar("fix the parser", "fix the lexer"));
        assert!(!similar("fix", ""));
    }
}
