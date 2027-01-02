//! What a node sends to the central for one outbox row: a slim projection of the source row.
//!
//! The projection is an allow-list. It never carries a prompt, the streams of a run (stdout, stderr,
//! thought) or a local path (`cwd`, `worktree`): the central is a different machine and a different
//! trust boundary, and the metrics it wants do not need them. Each projection is built in SQL
//! (`json_object`), one literal query per kind.

use super::outbox::Pending;
use serde_json::Value;
use sqlx::SqlitePool;

fn decode(text: &str) -> sqlx::Result<Value> {
    serde_json::from_str(text).map_err(|error| sqlx::Error::Decode(Box::new(error)))
}

/// The payload of one outbox row, or `None` when the source row is gone (deleted since it was
/// queued; the sender just acknowledges it).
pub async fn build(pool: &SqlitePool, p: &Pending) -> sqlx::Result<Option<Value>> {
    match p.kind.as_str() {
        "runs" => run(pool, &p.source_id).await,
        "devtime_sessions" => session(pool, &p.source_id).await,
        "quota_readings" => match p.source_id.split_once('|') {
            Some((provider, window)) => quota_reading(pool, provider, window).await,
            None => Ok(None),
        },
        "quota_history" => {
            let mut parts = p.source_id.splitn(3, '|');
            match (parts.next(), parts.next(), parts.next()) {
                (Some(provider), Some(window), Some(recorded_at)) => {
                    quota_history(pool, provider, window, recorded_at).await
                }
                _ => Ok(None),
            }
        }
        "workflow_records" => workflow_record(pool, &p.source_id).await,
        "project" => super::registry::descriptor_payload(pool, &p.source_id).await,
        super::outbox::CONTEXT_ENTRY_KIND => context_entry(pool, &p.source_id).await,
        super::context::files::CONTEXT_FILE_KIND => context_file(pool, &p.source_id).await,
        super::context::lessons::LESSON_KIND => {
            super::context::lessons::payload(pool, &p.source_id).await
        }
        _ => Ok(None),
    }
}

/// The wire form of a context entry: `{entry_id, slug, remote, kind, topic, body, supersedes,
/// created_at}`. The project is named by slug and normalized remote, never by a path; the origin
/// machine is not in it, the central takes that from the authenticated device.
pub fn entry_json(e: &super::context::entries::Entry, slug: &str, remote: Option<&str>) -> Value {
    serde_json::json!({
        "entry_id": e.entry_id,
        "slug": slug,
        "remote": remote.map(super::registry::normalize_remote),
        "kind": e.kind.as_str(),
        "topic": e.topic,
        "body": e.body,
        "supersedes": e.supersedes,
        "created_at": e.created_at,
    })
}

/// One entry with its project's slug and remote from `project_descriptors`. A project the node has
/// not described yet goes out under its slug with no remote: the central then cannot resolve it
/// until the descriptor lands, and the sender builds this payload again on the retry.
async fn context_entry(pool: &SqlitePool, entry_id: &str) -> sqlx::Result<Option<Value>> {
    let Some(entry) = super::context::entries::get(pool, entry_id).await? else {
        return Ok(None);
    };
    let described: Option<(String, Option<String>)> =
        sqlx::query_as("SELECT slug, remote FROM project_descriptors WHERE project_id = ?")
            .bind(&entry.project_id)
            .fetch_optional(pool)
            .await?;
    let (slug, remote) = described.unwrap_or_else(|| (entry.project_id.clone(), None));
    Ok(Some(entry_json(&entry, &slug, remote.as_deref())))
}

/// The wire form of a file version: `{version_id, slug, remote, rel_path, sha256, content,
/// parent_version_id, created_at}`. The relative path is under the state dir; no absolute path and
/// no origin machine (the central takes that from the authenticated device).
pub fn file_json(
    v: &super::context::files::FileVersion,
    slug: &str,
    remote: Option<&str>,
) -> Value {
    serde_json::json!({
        "version_id": v.version_id,
        "slug": slug,
        "remote": remote.map(super::registry::normalize_remote),
        "rel_path": v.rel_path,
        "sha256": v.sha256,
        "content": v.content,
        "parent_version_id": v.parent_version_id,
        "created_at": v.created_at,
    })
}

/// One file version with its project's slug and remote, like `context_entry`. A version that is gone
/// yields `None` (the sender acknowledges it).
async fn context_file(pool: &SqlitePool, version_id: &str) -> sqlx::Result<Option<Value>> {
    let Some(v) = super::context::files::get_version(pool, version_id).await? else {
        return Ok(None);
    };
    let described: Option<(String, Option<String>)> =
        sqlx::query_as("SELECT slug, remote FROM project_descriptors WHERE project_id = ?")
            .bind(&v.project_id)
            .fetch_optional(pool)
            .await?;
    let (slug, remote) = described.unwrap_or_else(|| (v.project_id.clone(), None));
    Ok(Some(file_json(&v, &slug, remote.as_deref())))
}

/// Every column `analytics::sessions::RunRow` and `analytics::accounts` read, plus the identity and
/// usage the central's own screens need. No prompt, stdout, stderr, thought or cwd.
async fn run(pool: &SqlitePool, source_id: &str) -> sqlx::Result<Option<Value>> {
    let text: Option<String> = sqlx::query_scalar(
        "SELECT json_object(
             'id', id, 'project_id', project_id, 'status', status, 'cost_usd', cost_usd,
             'input_tokens', input_tokens, 'cache_read_tokens', cache_read_tokens,
             'cache_creation_tokens', cache_creation_tokens, 'output_tokens', output_tokens,
             'num_turns', num_turns, 'model', model, 'runner', runner, 'mode', mode,
             'session_id', session_id, 'account_id', account_id, 'gate_status', gate_status,
             'model_watch', model_watch, 'model_requested_at', model_requested_at,
             'imported_at', imported_at, 'created_at', created_at, 'completed_at', completed_at,
             'machine_id', machine_id)
         FROM runs WHERE id = CAST(? AS INTEGER)",
    )
    .bind(source_id)
    .fetch_optional(pool)
    .await?;
    text.map(|text| decode(&text)).transpose()
}

/// A devtime session without its `worktree`, plus `day_rows`: the session's own rows, already
/// bucketed by UTC day, in the shapes `devtime::store::reads` returns, so the central can sum them.
async fn session(pool: &SqlitePool, session_id: &str) -> sqlx::Result<Option<Value>> {
    let text: Option<String> = sqlx::query_scalar(
        "SELECT json_object(
             'session_id', session_id, 'project_id', project_id, 'chat_id', chat_id,
             'started_at', started_at, 'ended_at', ended_at, 'source', source, 'dirty', dirty,
             'parser_version', parser_version, 'updated_at', updated_at,
             'rules_version', rules_version, 'rules_at', rules_at, 'run_id', run_id,
             'node_id', node_id, 'machine_id', machine_id)
         FROM devtime_sessions WHERE session_id = ?",
    )
    .bind(session_id)
    .fetch_optional(pool)
    .await?;
    let Some(text) = text else { return Ok(None) };
    let mut value = decode(&text)?;
    let day_rows = day_rows(pool, session_id).await?;
    if let Some(object) = value.as_object_mut() {
        object.insert("day_rows".to_owned(), day_rows);
    }
    Ok(Some(value))
}

/// The session's span, message, turn and finding rows grouped by day. Spans come from the local
/// read's own query over the whole session (`span_days::session_span_day_rows`), so a span that crosses
/// a UTC midnight splits as it does locally. Message rows carry `prompt` (one request's input +
/// cache reads + cache writes) instead of the local read's `bucket`: the bucket depends on the price
/// table's thresholds, which the node's outbox does not hold, so the central buckets by `prompt`.
async fn day_rows(pool: &SqlitePool, session_id: &str) -> sqlx::Result<Value> {
    let window: (Option<String>, Option<String>) = sqlx::query_as(
        "SELECT MIN(started_at), MAX(ended_at) FROM devtime_spans WHERE session_id = ?",
    )
    .bind(session_id)
    .fetch_one(pool)
    .await?;
    let spans = match window {
        (Some(since), Some(until)) => {
            crate::central::span_days::session_span_day_rows(pool, session_id, &since, &until)
                .await?
                .into_iter()
                .map(|row| {
                    serde_json::json!({
                        "day": row.day, "kind": row.kind, "waste": row.waste,
                        "rule_id": row.rule_id, "lever": row.lever,
                        "confidence": row.confidence, "lane_class": row.lane_class,
                        "ms": row.ms,
                    })
                })
                .collect::<Vec<_>>()
        }
        _ => Vec::new(),
    };
    let messages: String = sqlx::query_scalar(
        "SELECT COALESCE(json_group_array(json_object(
                    'day', day, 'model', model, 'effort', effort, 'speed', speed,
                    'inference_geo', inference_geo, 'prompt', prompt,
                    'input', input, 'cache_read', cache_read,
                    'cache_creation', cache_creation, 'cache_creation_1h', cache_creation_1h,
                    'cache_creation_unknown', cache_creation_unknown, 'output', output,
                    'messages', messages)), '[]')
         FROM (
             SELECT substr(first_at, 1, 10) AS day, model, effort, speed, inference_geo,
                    (input_tokens + cache_read_tokens + cache_creation_tokens) AS prompt,
                    COALESCE(SUM(input_tokens), 0) AS input,
                    COALESCE(SUM(cache_read_tokens), 0) AS cache_read,
                    COALESCE(SUM(cache_creation_tokens), 0) AS cache_creation,
                    COALESCE(SUM(COALESCE(MIN(cache_creation_1h_tokens, cache_creation_tokens), 0)), 0)
                        AS cache_creation_1h,
                    COALESCE(SUM(CASE WHEN cache_creation_1h_tokens IS NULL
                                 THEN cache_creation_tokens ELSE 0 END), 0)
                        AS cache_creation_unknown,
                    COALESCE(SUM(output_tokens), 0) AS output,
                    COUNT(*) AS messages
             FROM devtime_messages WHERE session_id = ?
             GROUP BY 1, 2, 3, 4, 5, 6
         )",
    )
    .bind(session_id)
    .fetch_one(pool)
    .await?;
    let turns: String = sqlx::query_scalar(
        "SELECT COALESCE(json_group_array(json_object(
                    'day', day, 'turns', turns, 'interrupted', interrupted,
                    'corrections', corrections, 'correction_known', correction_known)), '[]')
         FROM (
             SELECT date(started_at) AS day, COUNT(*) AS turns,
                    COALESCE(SUM(interrupted <> 0), 0) AS interrupted,
                    COALESCE(SUM(COALESCE(opens_with_correction, 0) <> 0), 0) AS corrections,
                    COALESCE(SUM(opens_with_correction IS NOT NULL), 0) AS correction_known
             FROM devtime_turns WHERE session_id = ?
             GROUP BY 1
         )",
    )
    .bind(session_id)
    .fetch_one(pool)
    .await?;
    let findings: String = sqlx::query_scalar(
        "SELECT COALESCE(json_group_array(json_object(
                    'day', day, 'rule_id', rule_id, 'findings', findings)), '[]')
         FROM (
             SELECT substr(started_at, 1, 10) AS day, rule_id, COUNT(*) AS findings
             FROM devtime_findings WHERE session_id = ?
             GROUP BY 1, 2
         )",
    )
    .bind(session_id)
    .fetch_one(pool)
    .await?;
    Ok(serde_json::json!({
        "spans": spans,
        "messages": decode(&messages)?,
        "turns": decode(&turns)?,
        "findings": decode(&findings)?,
    }))
}

async fn quota_reading(
    pool: &SqlitePool,
    provider: &str,
    window: &str,
) -> sqlx::Result<Option<Value>> {
    let text: Option<String> = sqlx::query_scalar(
        "SELECT json_object(
             'provider', provider, 'window_name', window_name, 'used_fraction', used_fraction,
             'resets_at', resets_at, 'fidelity', fidelity, 'stale', stale, 'read_at', read_at,
             'machine_id', machine_id)
         FROM quota_readings WHERE provider = ? AND window_name = ?",
    )
    .bind(provider)
    .bind(window)
    .fetch_optional(pool)
    .await?;
    text.map(|text| decode(&text)).transpose()
}

/// A history point has no `machine_id`: the central knows the node from its device binding.
async fn quota_history(
    pool: &SqlitePool,
    provider: &str,
    window: &str,
    recorded_at: &str,
) -> sqlx::Result<Option<Value>> {
    let text: Option<String> = sqlx::query_scalar(
        "SELECT json_object(
             'recorded_at', recorded_at, 'provider', provider, 'window_name', window_name,
             'used_fraction', used_fraction, 'resets_at', resets_at, 'fidelity', fidelity,
             'stale', stale)
         FROM quota_history WHERE provider = ? AND window_name = ? AND recorded_at = ?",
    )
    .bind(provider)
    .bind(window)
    .bind(recorded_at)
    .fetch_optional(pool)
    .await?;
    text.map(|text| decode(&text)).transpose()
}

/// A workflow record without its `worktree`; `payload` stays the JSON text the writer stored.
async fn workflow_record(pool: &SqlitePool, source_id: &str) -> sqlx::Result<Option<Value>> {
    let text: Option<String> = sqlx::query_scalar(
        "SELECT json_object(
             'id', id, 'project_id', project_id, 'kind', kind, 'task_id', task_id, 'phase', phase,
             'caught_by', caught_by, 'created_at', created_at, 'payload', payload,
             'machine_id', machine_id)
         FROM workflow_records WHERE id = CAST(? AS INTEGER)",
    )
    .bind(source_id)
    .fetch_optional(pool)
    .await?;
    text.map(|text| decode(&text)).transpose()
}
