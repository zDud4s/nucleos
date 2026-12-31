//! The devtime tables' only SQL (migrations 0164 and 0171): files and offsets, the cwd map, sessions,
//! turns, messages (usage deduped by message id), attempts, spans, markers and the ingest status, and
//! what the rule engine writes: findings, attempt marks, turn stats and the owner's feedback.
//!
//! Knows no transcript format and no lane rule: it stores what a parser hands it and answers what a
//! lane builder asks. The vocabularies below are checked by callers before the write, because the
//! migration carries no CHECK constraints (the house rule of 0143).
//!
//! Everything a chunk of a transcript produces goes through a `&mut SqliteConnection` taken from
//! [`begin_chunk`], so rows and the file's offset commit together or not at all: a crash between
//! them would otherwise re-read a chunk against rows that already hold it.

use sqlx::{Sqlite, SqliteConnection, SqlitePool, Transaction};

/// The parser generation a file row is stamped with when this module creates it.
pub use crate::devtime::parse::PARSER_VERSION;

mod agent_attempts;
mod attempt_failures;
mod reads;
mod rules;
mod shadow;
mod turn_stat_window;

pub use self::agent_attempts::*;
pub use self::attempt_failures::*;
pub use self::reads::*;
pub use self::rules::*;
#[allow(unused_imports)] // the actions step is the reader
pub use self::shadow::{
    ACTION_CHANGED_BY, ACTIONS, ActionStateRow, HUMAN_VERDICTS, SessionFinding, ShadowOutcome,
    ShadowRow,
};
#[allow(unused_imports)] // the actions step is the reader
pub use self::shadow::{
    SHADOW_RETENTION_DAYS, cross_reappearance, decisions_for, get_action_state, insert_decision,
    pending_due, proposal_status, prune_closed_before, resolve, session_attempt_verified,
    session_findings, set_action_state, set_human_verdict, thresholds_hash, void_pending,
    void_stale, void_stale_thresholds,
};
pub use self::turn_stat_window::*;

#[allow(dead_code)] // a table column or closed vocabulary that no reader asks for yet
pub const FILE_STATUSES: [&str; 5] = [
    "ok",
    "truncated",
    "unreadable",
    "unmapped",
    "skipped_daemon",
];

#[allow(dead_code)] // a table column or closed vocabulary that no reader asks for yet
pub const CWD_KINDS: [&str; 4] = ["project", "worktree", "daemon_worktree", "unmapped"];

#[allow(dead_code)] // a table column or closed vocabulary that no reader asks for yet
pub const SPAN_KINDS: [&str; 7] = [
    "model",
    "tool",
    "subagent",
    "wait_background",
    "wait_human",
    "wait_machine",
    "idle",
];

#[allow(dead_code)] // a table column or closed vocabulary that no reader asks for yet
pub const MARKER_KINDS: [&str; 8] = [
    "compact_boundary",
    "clear",
    "commit",
    "land",
    "chat_start",
    "interrupt",
    "bg_notification",
    "bg_ref",
];

#[allow(dead_code)] // a table column or closed vocabulary that no reader asks for yet
pub const OUTCOMES: [&str; 5] = ["ok", "error", "interrupted", "launched", "unknown"];

#[allow(dead_code)] // a table column or closed vocabulary that no reader asks for yet
pub const CONFIDENCE: [&str; 2] = ["exact", "inferred"];

// The rule engine's closed vocabularies (migration 0171). The tables carry no CHECK constraints, so
// the engine and `devtime_precision` check against these before every write.
#[cfg_attr(not(test), allow(dead_code))]
pub const WASTES: [&str; 3] = ["useful", "rework", "avoidable"];

#[cfg_attr(not(test), allow(dead_code))]
pub const LEVERS: [&str; 19] = [
    "model",
    "spec",
    "clarity",
    "verification",
    "dispatch_scope",
    "machine",
    "precision",
    "project_knowledge",
    "environment_knowledge",
    "estimation",
    "permissions",
    "discipline",
    "context",
    "delegation",
    "parallelism",
    "waiting",
    "autonomy",
    "script_skill",
    "gotcha",
];

#[allow(dead_code)] // vocabulary kept for the SP4 endpoint
pub const LEVELS: [&str; 3] = ["base", "adapter", "deferred"];

#[allow(dead_code)] // vocabulary kept for the SP4 endpoint
pub const VERIFIED: [&str; 3] = ["passed", "failed", "not_measured"];

#[allow(dead_code)] // vocabulary kept for the SP4 endpoint
pub const FINDING_SCOPES: [&str; 2] = ["session", "cross"];

#[cfg_attr(not(test), allow(dead_code))]
pub const FEEDBACK_VERDICTS: [&str; 2] = ["not_rework", "confirmed"];

/// A cause may also be any of [`LEVERS`].
#[cfg_attr(not(test), allow(dead_code))]
pub const FEEDBACK_CAUSES: [&str; 5] = ["spec_gap", "scope_creep", "gate_skip", "infra", "taste"];

#[cfg_attr(not(test), allow(dead_code))]
pub const BG_STATUSES: [&str; 3] = ["completed", "failed", "killed"];

fn now() -> String {
    chrono::Utc::now()
        .format("%Y-%m-%dT%H:%M:%S%.3fZ")
        .to_string()
}

#[derive(Debug, Clone, Default, sqlx::FromRow)]
#[allow(dead_code)] // a table column or closed vocabulary that no reader asks for yet
pub struct FileState {
    pub path: String,
    pub session_id: Option<String>,
    pub lane: Option<String>,
    pub offset: i64,
    pub size: i64,
    pub mtime: Option<String>,
    pub status: String,
    pub lines_read: i64,
    pub lines_failed: i64,
    pub unknown_records: i64,
    pub parser_version: i64,
    pub updated_at: String,
}

#[derive(Debug, Clone, Default, sqlx::FromRow)]
pub struct CwdMapping {
    pub cwd: String,
    pub project_id: Option<String>,
    pub worktree: Option<String>,
    pub kind: String,
    pub resolved_at: String,
}

#[allow(dead_code)] // a table column or closed vocabulary that no reader asks for yet
#[derive(Debug, Clone, Default, sqlx::FromRow)]
pub struct SessionRow {
    pub session_id: String,
    pub project_id: String,
    pub worktree: Option<String>,
    pub chat_id: Option<i64>,
    pub started_at: Option<String>,
    pub ended_at: Option<String>,
    pub source: Option<String>,
    pub dirty: i64,
    pub parser_version: i64,
    pub updated_at: String,
}

#[derive(Debug, Clone, Default, sqlx::FromRow)]
#[allow(dead_code)] // a table column or closed vocabulary that no reader asks for yet
pub struct TurnRow {
    pub session_id: String,
    pub seq: i64,
    pub started_at: String,
    pub ended_at: String,
    pub interrupted: i64,
    pub opens_with_correction: Option<i64>,
    pub parser_version: i64,
}

#[derive(Debug, Clone, Default, sqlx::FromRow)]
pub struct MessageRow {
    pub session_id: String,
    pub lane: String,
    pub message_id: String,
    pub first_at: String,
    pub last_at: String,
    pub model: Option<String>,
    pub effort: Option<String>,
    pub input_tokens: i64,
    pub cache_read_tokens: i64,
    pub cache_creation_tokens: i64,
    pub output_tokens: i64,
    pub has_tool_use: i64,
    pub parser_version: i64,
    /// The 1-hour part of `cache_creation_tokens`; `None` unknown (migration 0214).
    pub cache_creation_1h_tokens: Option<i64>,
    pub speed: Option<String>,
    pub inference_geo: Option<String>,
}

#[derive(Debug, Clone, Default, sqlx::FromRow)]
pub struct AttemptRow {
    pub attempt_id: String,
    pub session_id: String,
    pub lane: String,
    pub message_id: Option<String>,
    pub tool_use_id: String,
    pub kind: String,
    pub tool_name: String,
    pub agent_type: Option<String>,
    pub agent_id: Option<String>,
    pub model: Option<String>,
    pub effort: Option<String>,
    pub started_at: String,
    pub ended_at: Option<String>,
    pub outcome: String,
    pub exit_code: Option<i64>,
    pub error_class: Option<String>,
    pub cmd_program: Option<String>,
    pub cmd_hash: Option<String>,
    pub timeout_ms: Option<i64>,
    pub background: i64,
    pub bg_task_id: Option<String>,
    pub bg_ended_at: Option<String>,
    pub bg_confidence: Option<String>,
    /// JSON arrays stored as TEXT; empty is written as `[]`.
    pub files: String,
    pub edits: String,
    pub reads: String,
    pub parser_version: i64,
    /// `completed|failed|killed` ([`BG_STATUSES`]) once a background task's notification said so.
    pub bg_status: Option<String>,
    /// JSON arrays of 8-hex reference hashes (rules D4 and D5); empty is written as `[]`.
    pub refs_in: String,
    pub refs_out: String,
}

/// What a tool result adds to an attempt that was launched earlier.
#[derive(Debug, Clone, Default)]
pub struct AttemptResult {
    pub ended_at: Option<String>,
    pub outcome: String,
    pub exit_code: Option<i64>,
    pub error_class: Option<String>,
    pub agent_id: Option<String>,
    pub model: Option<String>,
    pub bg_task_id: Option<String>,
    /// A JSON array of reference hashes taken from the result; empty is written as `[]`.
    pub refs_out: String,
}

#[derive(Debug, Clone, Default, sqlx::FromRow)]
#[allow(dead_code)] // a table column or closed vocabulary that no reader asks for yet
pub struct SpanRow {
    /// Assigned by the database; ignored on write.
    pub id: i64,
    pub session_id: String,
    pub lane: String,
    pub kind: String,
    pub started_at: String,
    pub ended_at: String,
    pub attempt_id: Option<String>,
    /// A JSON array stored as TEXT; empty is written as `[]`.
    pub attempt_ids: String,
    pub context_tokens: Option<i64>,
    pub waste: Option<String>,
    pub rule_id: Option<String>,
    pub confidence: String,
    pub parser_version: i64,
}

#[derive(Debug, Clone, Default, sqlx::FromRow)]
#[allow(dead_code)] // a table column or closed vocabulary that no reader asks for yet
pub struct MarkerRow {
    /// Assigned by the database; ignored on write.
    pub id: i64,
    pub session_id: String,
    pub lane: String,
    pub ts: String,
    pub kind: String,
    pub r#ref: Option<String>,
    pub parser_version: i64,
}

/// A file's running totals so far, written as they are: the caller keeps the sum across chunks.
#[derive(Debug, Clone, Copy, Default)]
pub struct FileCounters {
    pub lines_read: i64,
    pub lines_failed: i64,
    pub unknown_records: i64,
}

// The ingestion cycle's one-row summary lives in `health`, which reads it for the readout and sits
// below this module's crate.
pub use crate::health::{IngestStatus, read_ingest_status, write_ingest_status};

/// Everything a lane builder needs about one session.
#[derive(Debug, Clone, Default)]
pub struct SessionRows {
    pub turns: Vec<TurnRow>,
    pub messages: Vec<MessageRow>,
    pub attempts: Vec<AttemptRow>,
    pub markers: Vec<MarkerRow>,
}

fn json_or_empty(text: &str) -> &str {
    if text.is_empty() { "[]" } else { text }
}

pub async fn file_state(pool: &SqlitePool, path: &str) -> sqlx::Result<Option<FileState>> {
    sqlx::query_as::<_, FileState>(
        "SELECT path, session_id, lane, offset, size, mtime, status, lines_read, lines_failed,
                unknown_records, parser_version, updated_at
         FROM devtime_files WHERE path = ?",
    )
    .bind(path)
    .fetch_optional(pool)
    .await
}

#[cfg(test)]
tokio::task_local! {
    /// A test's stand-in for the write queue, in force for the future it scopes.
    pub(crate) static TEST_WRITER: SqlitePool;
}

/// The pool devtime's background writes go to: the write queue (`crate::write_pool`), or `pool`
/// while none is installed. Reads stay on `pool`.
///
/// The queue holds one connection: whoever holds a connection or transaction from it passes that
/// down, and never asks this pool for a second one.
pub fn writer(pool: &SqlitePool) -> SqlitePool {
    #[cfg(test)]
    if let Ok(writer) = TEST_WRITER.try_with(Clone::clone) {
        return writer;
    }
    crate::write_pool::for_writes(pool)
}

/// Opens, on the [`writer`], the transaction one chunk's rows and its offset share. Dropping it
/// uncommitted rolls all of it back.
///
/// IMMEDIATE: the write lock is taken up front, waited for under the pool's busy_timeout, instead
/// of on the chunk's first write, where a deferred transaction that had read first could fail to
/// upgrade from a read to the write lock in WAL mode.
///
/// The transaction is measured against the caller: held past the write-lock warning threshold it is
/// logged with the call site, like [`crate::storage::begin_write`].
#[track_caller]
pub fn begin_chunk(
    pool: &SqlitePool,
) -> impl std::future::Future<Output = sqlx::Result<Transaction<'static, Sqlite>>> + use<> {
    crate::storage::begin_measured(&writer(pool))
}

pub async fn upsert_session(conn: &mut SqliteConnection, row: &SessionRow) -> sqlx::Result<()> {
    sqlx::query(
        "INSERT INTO devtime_sessions
            (session_id, project_id, worktree, chat_id, started_at, ended_at, source, dirty,
             parser_version, updated_at)
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
         ON CONFLICT(session_id) DO UPDATE SET
            project_id = excluded.project_id,
            worktree = excluded.worktree,
            chat_id = COALESCE(excluded.chat_id, chat_id),
            started_at = CASE WHEN started_at IS NULL OR excluded.started_at < started_at
                              THEN excluded.started_at ELSE started_at END,
            ended_at = CASE WHEN ended_at IS NULL OR excluded.ended_at > ended_at
                            THEN excluded.ended_at ELSE ended_at END,
            source = COALESCE(excluded.source, source),
            dirty = excluded.dirty,
            parser_version = excluded.parser_version,
            updated_at = excluded.updated_at",
    )
    .bind(&row.session_id)
    .bind(&row.project_id)
    .bind(&row.worktree)
    .bind(row.chat_id)
    .bind(&row.started_at)
    .bind(&row.ended_at)
    .bind(&row.source)
    .bind(row.dirty)
    .bind(row.parser_version)
    .bind(now())
    .execute(&mut *conn)
    .await?;
    Ok(())
}

/// The run and tree node a transcript's session belongs to, with the run's project: `runs.session_id`
/// joined to `work_node_runs`. The newest run wins when a session was resumed. `None` when no run
/// with a project is bound to a node, which is how a plain daemon run stays skipped.
pub async fn node_run_for_session(
    pool: &SqlitePool,
    session_id: &str,
) -> sqlx::Result<Option<(i64, String, String)>> {
    sqlx::query_as(
        "SELECT r.id, n.node_id, r.project_id FROM runs r
         JOIN work_node_runs n ON n.run_id = r.id
         WHERE r.session_id = ? AND r.project_id IS NOT NULL
         ORDER BY r.id DESC LIMIT 1",
    )
    .bind(session_id)
    .fetch_optional(pool)
    .await
}

/// Stamps a session with the run and node it belongs to; the rules pass copies them to its findings.
pub async fn set_session_node(
    pool: &SqlitePool,
    session_id: &str,
    run_id: i64,
    node_id: &str,
) -> sqlx::Result<()> {
    sqlx::query("UPDATE devtime_sessions SET run_id = ?, node_id = ? WHERE session_id = ?")
        .bind(run_id)
        .bind(node_id)
        .bind(session_id)
        .execute(&writer(pool))
        .await?;
    Ok(())
}

/// Opens the next turn of a session (`seq` = MAX + 1) and returns its `seq`.
pub async fn open_turn(
    conn: &mut SqliteConnection,
    session_id: &str,
    started_at: &str,
    opens_with_correction: Option<bool>,
    parser_version: i64,
) -> sqlx::Result<i64> {
    let seq: i64 = sqlx::query_scalar(
        "SELECT COALESCE(MAX(seq), 0) + 1 FROM devtime_turns WHERE session_id = ?",
    )
    .bind(session_id)
    .fetch_one(&mut *conn)
    .await?;
    sqlx::query(
        "INSERT INTO devtime_turns
            (session_id, seq, started_at, ended_at, interrupted, opens_with_correction, parser_version)
         VALUES (?, ?, ?, ?, 0, ?, ?)",
    )
    .bind(session_id)
    .bind(seq)
    .bind(started_at)
    .bind(started_at)
    .bind(opens_with_correction.map(i64::from))
    .bind(parser_version)
    .execute(&mut *conn)
    .await?;
    Ok(seq)
}

/// Moves a turn's `ended_at` forward to `ts`; never backwards.
pub async fn touch_turn(
    conn: &mut SqliteConnection,
    session_id: &str,
    seq: i64,
    ts: &str,
) -> sqlx::Result<()> {
    sqlx::query(
        "UPDATE devtime_turns SET ended_at = MAX(ended_at, ?) WHERE session_id = ? AND seq = ?",
    )
    .bind(ts)
    .bind(session_id)
    .bind(seq)
    .execute(&mut *conn)
    .await?;
    Ok(())
}

pub async fn mark_turn_interrupted(
    conn: &mut SqliteConnection,
    session_id: &str,
    seq: i64,
) -> sqlx::Result<()> {
    sqlx::query("UPDATE devtime_turns SET interrupted = 1 WHERE session_id = ? AND seq = ?")
        .bind(session_id)
        .bind(seq)
        .execute(&mut *conn)
        .await?;
    Ok(())
}

/// One row per message id. A message streams as several snapshots whose usage only grows, so the row
/// keeps the snapshot with the largest four-field usage sum (ties keep what is there), the earliest
/// `first_at`, the latest `last_at`, and `has_tool_use` as an OR. The 1-hour cache count travels
/// with the kept snapshot's cache total, even when unknown; `speed` and `inference_geo` like `model`.
pub async fn upsert_message(conn: &mut SqliteConnection, row: &MessageRow) -> sqlx::Result<()> {
    const BIGGER: &str = "(excluded.input_tokens + excluded.cache_read_tokens
         + excluded.cache_creation_tokens + excluded.output_tokens)
         > (input_tokens + cache_read_tokens + cache_creation_tokens + output_tokens)";
    let sql = format!(
        "INSERT INTO devtime_messages
            (session_id, lane, message_id, first_at, last_at, model, effort, input_tokens,
             cache_read_tokens, cache_creation_tokens, output_tokens, has_tool_use, parser_version,
             cache_creation_1h_tokens, speed, inference_geo)
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
         ON CONFLICT(session_id, message_id) DO UPDATE SET
            cache_creation_1h_tokens = CASE WHEN {BIGGER} THEN excluded.cache_creation_1h_tokens
                ELSE cache_creation_1h_tokens END,
            speed = CASE WHEN {BIGGER} THEN COALESCE(excluded.speed, speed) ELSE speed END,
            inference_geo = CASE WHEN {BIGGER} THEN COALESCE(excluded.inference_geo, inference_geo)
                ELSE inference_geo END,
            first_at = MIN(first_at, excluded.first_at),
            last_at = MAX(last_at, excluded.last_at),
            has_tool_use = MAX(has_tool_use, excluded.has_tool_use),
            model = CASE WHEN {BIGGER} THEN COALESCE(excluded.model, model) ELSE model END,
            effort = CASE WHEN {BIGGER} THEN COALESCE(excluded.effort, effort) ELSE effort END,
            input_tokens = CASE WHEN {BIGGER} THEN excluded.input_tokens ELSE input_tokens END,
            cache_read_tokens = CASE WHEN {BIGGER} THEN excluded.cache_read_tokens ELSE cache_read_tokens END,
            cache_creation_tokens = CASE WHEN {BIGGER} THEN excluded.cache_creation_tokens ELSE cache_creation_tokens END,
            output_tokens = CASE WHEN {BIGGER} THEN excluded.output_tokens ELSE output_tokens END,
            parser_version = excluded.parser_version"
    );
    sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(&row.session_id)
        .bind(&row.lane)
        .bind(&row.message_id)
        .bind(&row.first_at)
        .bind(&row.last_at)
        .bind(&row.model)
        .bind(&row.effort)
        .bind(row.input_tokens)
        .bind(row.cache_read_tokens)
        .bind(row.cache_creation_tokens)
        .bind(row.output_tokens)
        .bind(row.has_tool_use)
        .bind(row.parser_version)
        .bind(row.cache_creation_1h_tokens)
        .bind(&row.speed)
        .bind(&row.inference_geo)
        .execute(&mut *conn)
        .await?;
    Ok(())
}

/// Records a launch. A repeat of the same launch line changes nothing.
pub async fn upsert_attempt_launch(
    conn: &mut SqliteConnection,
    row: &AttemptRow,
) -> sqlx::Result<()> {
    sqlx::query(
        "INSERT OR IGNORE INTO devtime_attempts
            (attempt_id, session_id, lane, message_id, tool_use_id, kind, tool_name, agent_type,
             agent_id, model, effort, started_at, ended_at, outcome, exit_code, error_class,
             cmd_program, cmd_hash, timeout_ms, background, bg_task_id, bg_ended_at, bg_confidence,
             files, edits, reads, parser_version, bg_status, refs_in, refs_out)
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?,
                 ?, ?, ?)",
    )
    .bind(&row.attempt_id)
    .bind(&row.session_id)
    .bind(&row.lane)
    .bind(&row.message_id)
    .bind(&row.tool_use_id)
    .bind(&row.kind)
    .bind(&row.tool_name)
    .bind(&row.agent_type)
    .bind(&row.agent_id)
    .bind(&row.model)
    .bind(&row.effort)
    .bind(&row.started_at)
    .bind(&row.ended_at)
    .bind(&row.outcome)
    .bind(row.exit_code)
    .bind(&row.error_class)
    .bind(&row.cmd_program)
    .bind(&row.cmd_hash)
    .bind(row.timeout_ms)
    .bind(row.background)
    .bind(&row.bg_task_id)
    .bind(&row.bg_ended_at)
    .bind(&row.bg_confidence)
    .bind(json_or_empty(&row.files))
    .bind(json_or_empty(&row.edits))
    .bind(json_or_empty(&row.reads))
    .bind(row.parser_version)
    .bind(&row.bg_status)
    .bind(json_or_empty(&row.refs_in))
    .bind(json_or_empty(&row.refs_out))
    .execute(&mut *conn)
    .await?;
    Ok(())
}

/// Fills in what the tool result says. `agent_id`, `model` and `bg_task_id` only fill, never blank,
/// what the launch already knew.
pub async fn complete_attempt(
    conn: &mut SqliteConnection,
    attempt_id: &str,
    result: &AttemptResult,
) -> sqlx::Result<()> {
    sqlx::query(
        "UPDATE devtime_attempts SET
            ended_at = ?, outcome = ?, exit_code = ?, error_class = ?,
            agent_id = COALESCE(?, agent_id), model = COALESCE(?, model),
            bg_task_id = COALESCE(?, bg_task_id), refs_out = ?
         WHERE attempt_id = ?",
    )
    .bind(&result.ended_at)
    .bind(&result.outcome)
    .bind(result.exit_code)
    .bind(&result.error_class)
    .bind(&result.agent_id)
    .bind(&result.model)
    .bind(&result.bg_task_id)
    .bind(json_or_empty(&result.refs_out))
    .bind(attempt_id)
    .execute(&mut *conn)
    .await?;
    Ok(())
}

/// Records how a background attempt ended, from its notification. The exit code only fills a NULL: a
/// foreground result that already carried one is not overwritten by a later notification.
pub async fn set_bg_status(
    conn: &mut SqliteConnection,
    attempt_id: &str,
    status: &str,
    exit_code: Option<i64>,
) -> sqlx::Result<()> {
    sqlx::query(
        "UPDATE devtime_attempts SET bg_status = ?, exit_code = COALESCE(exit_code, ?)
         WHERE attempt_id = ?",
    )
    .bind(status)
    .bind(exit_code)
    .bind(attempt_id)
    .execute(&mut *conn)
    .await?;
    Ok(())
}

/// Records when a background attempt really finished, and how sure that is.
pub async fn set_bg_end(
    conn: &mut SqliteConnection,
    attempt_id: &str,
    bg_ended_at: &str,
    confidence: &str,
) -> sqlx::Result<()> {
    sqlx::query(
        "UPDATE devtime_attempts SET bg_ended_at = ?, bg_confidence = ? WHERE attempt_id = ?",
    )
    .bind(bg_ended_at)
    .bind(confidence)
    .bind(attempt_id)
    .execute(&mut *conn)
    .await?;
    Ok(())
}

/// One marker per `(session, kind, ref)` when it has a `ref`. A background notification can be seen
/// more than once, and the earliest sighting is when it arrived, so that kind keeps the minimum
/// `ts`, a `bg_ref` keeps the maximum (its last reference); any other kind keeps what it first wrote.
pub async fn insert_marker(conn: &mut SqliteConnection, row: &MarkerRow) -> sqlx::Result<()> {
    let conflict = if row.r#ref.is_none() {
        ""
    } else if row.kind == "bg_notification" {
        " ON CONFLICT(session_id, kind, ref) WHERE ref IS NOT NULL
          DO UPDATE SET ts = MIN(ts, excluded.ts)"
    } else if row.kind == "bg_ref" {
        // The inferred end of a background task is its LAST reference.
        " ON CONFLICT(session_id, kind, ref) WHERE ref IS NOT NULL
          DO UPDATE SET ts = MAX(ts, excluded.ts)"
    } else {
        " ON CONFLICT(session_id, kind, ref) WHERE ref IS NOT NULL DO NOTHING"
    };
    let sql = format!(
        "INSERT INTO devtime_markers (session_id, lane, ts, kind, ref, parser_version)
         VALUES (?, ?, ?, ?, ?, ?){conflict}"
    );
    sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(&row.session_id)
        .bind(&row.lane)
        .bind(&row.ts)
        .bind(&row.kind)
        .bind(&row.r#ref)
        .bind(row.parser_version)
        .execute(&mut *conn)
        .await?;
    Ok(())
}

/// The newest turn of a session, if it has one.
pub async fn last_turn(conn: &mut SqliteConnection, session_id: &str) -> sqlx::Result<Option<i64>> {
    sqlx::query_scalar("SELECT MAX(seq) FROM devtime_turns WHERE session_id = ?")
        .bind(session_id)
        .fetch_one(&mut *conn)
        .await
}

/// What a notification or a bg reference needs to know about the attempt that launched it.
#[derive(Debug, Clone)]
pub struct AttemptRef {
    pub attempt_id: String,
    pub lane: String,
    pub kind: String,
    pub background: i64,
    pub bg_ended_at: Option<String>,
}

pub async fn attempt_by_tool_use(
    conn: &mut SqliteConnection,
    session_id: &str,
    tool_use_id: &str,
) -> sqlx::Result<Option<AttemptRef>> {
    let row: Option<(String, String, String, i64, Option<String>)> = sqlx::query_as(
        "SELECT attempt_id, lane, kind, background, bg_ended_at FROM devtime_attempts
         WHERE session_id = ? AND tool_use_id = ?",
    )
    .bind(session_id)
    .bind(tool_use_id)
    .fetch_optional(&mut *conn)
    .await?;
    Ok(row.map(
        |(attempt_id, lane, kind, background, bg_ended_at)| AttemptRef {
            attempt_id,
            lane,
            kind,
            background,
            bg_ended_at,
        },
    ))
}

/// The background task ids a session's attempts have been given so far.
pub async fn known_bg_task_ids(
    conn: &mut SqliteConnection,
    session_id: &str,
) -> sqlx::Result<Vec<String>> {
    sqlx::query_scalar(
        "SELECT DISTINCT bg_task_id FROM devtime_attempts
         WHERE session_id = ? AND bg_task_id IS NOT NULL",
    )
    .bind(session_id)
    .fetch_all(&mut *conn)
    .await
}

/// A result that says "launched" makes the attempt a background one, whatever its input said.
pub async fn set_background(conn: &mut SqliteConnection, attempt_id: &str) -> sqlx::Result<()> {
    sqlx::query("UPDATE devtime_attempts SET background = 1 WHERE attempt_id = ?")
        .bind(attempt_id)
        .execute(&mut *conn)
        .await?;
    Ok(())
}

/// Ties an agent attempt to its transcript file (`agent-<id>.meta.json` names the launching
/// `tool_use`). Only fills what is missing; returns how many rows actually changed.
pub async fn link_agent(
    conn: &mut SqliteConnection,
    session_id: &str,
    tool_use_id: &str,
    agent_id: &str,
    agent_type: Option<&str>,
) -> sqlx::Result<u64> {
    let done = sqlx::query(
        "UPDATE devtime_attempts SET
            agent_id = COALESCE(agent_id, ?), agent_type = COALESCE(agent_type, ?)
         WHERE session_id = ? AND tool_use_id = ?
           AND (agent_id IS NULL OR (agent_type IS NULL AND ? IS NOT NULL))",
    )
    .bind(agent_id)
    .bind(agent_type)
    .bind(session_id)
    .bind(tool_use_id)
    .bind(agent_type)
    .execute(&mut *conn)
    .await?;
    Ok(done.rows_affected())
}

/// Whether the attempt a `tool_use` launched has been ingested. After [`link_agent`] has run, such a
/// row carries its link, and since the link only ever fills NULLs it can no longer change.
pub async fn attempt_exists(
    conn: &mut SqliteConnection,
    session_id: &str,
    tool_use_id: &str,
) -> sqlx::Result<bool> {
    sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM devtime_attempts WHERE session_id = ? AND tool_use_id = ?)",
    )
    .bind(session_id)
    .bind(tool_use_id)
    .fetch_one(&mut *conn)
    .await
}

/// Records which session and lane a file belongs to; `save_offset` knows neither.
pub async fn set_file_identity(
    conn: &mut SqliteConnection,
    path: &str,
    session_id: &str,
    lane: &str,
    account_id: Option<&str>,
) -> sqlx::Result<()> {
    // COALESCE: a later cycle that cannot resolve the account never erases one already stored.
    sqlx::query(
        "UPDATE devtime_files SET session_id = ?, lane = ?, account_id = COALESCE(?, account_id)
         WHERE path = ?",
    )
    .bind(session_id)
    .bind(lane)
    .bind(account_id)
    .bind(path)
    .execute(&mut *conn)
    .await?;
    Ok(())
}

/// Saves how far a file has been read, with the file's running counters. Called inside the chunk's
/// transaction so the offset moves only if the rows it covers do.
pub async fn save_offset(
    conn: &mut SqliteConnection,
    path: &str,
    offset: i64,
    size: i64,
    mtime: Option<&str>,
    counters: &FileCounters,
) -> sqlx::Result<()> {
    sqlx::query(
        "INSERT INTO devtime_files
            (path, offset, size, mtime, status, lines_read, lines_failed, unknown_records,
             parser_version, updated_at)
         VALUES (?, ?, ?, ?, 'ok', ?, ?, ?, ?, ?)
         ON CONFLICT(path) DO UPDATE SET
            offset = excluded.offset, size = excluded.size, mtime = excluded.mtime,
            lines_read = excluded.lines_read, lines_failed = excluded.lines_failed,
            unknown_records = excluded.unknown_records, updated_at = excluded.updated_at",
    )
    .bind(path)
    .bind(offset)
    .bind(size)
    .bind(mtime)
    .bind(counters.lines_read)
    .bind(counters.lines_failed)
    .bind(counters.unknown_records)
    .bind(PARSER_VERSION)
    .bind(now())
    .execute(&mut *conn)
    .await?;
    Ok(())
}

pub async fn mark_file_status(
    conn: &mut SqliteConnection,
    path: &str,
    status: &str,
) -> sqlx::Result<()> {
    sqlx::query(
        "INSERT INTO devtime_files (path, status, parser_version, updated_at)
         VALUES (?, ?, ?, ?)
         ON CONFLICT(path) DO UPDATE SET status = excluded.status, updated_at = excluded.updated_at",
    )
    .bind(path)
    .bind(status)
    .bind(PARSER_VERSION)
    .bind(now())
    .execute(&mut *conn)
    .await?;
    Ok(())
}

pub async fn cwd_mapping(pool: &SqlitePool, cwd: &str) -> sqlx::Result<Option<CwdMapping>> {
    sqlx::query_as::<_, CwdMapping>(
        "SELECT cwd, project_id, worktree, kind, resolved_at FROM devtime_cwd_map WHERE cwd = ?",
    )
    .bind(cwd)
    .fetch_optional(pool)
    .await
}

pub async fn save_cwd_mapping(pool: &SqlitePool, row: &CwdMapping) -> sqlx::Result<()> {
    sqlx::query(
        "INSERT INTO devtime_cwd_map (cwd, project_id, worktree, kind, resolved_at)
         VALUES (?, ?, ?, ?, ?)
         ON CONFLICT(cwd) DO UPDATE SET
            project_id = excluded.project_id, worktree = excluded.worktree,
            kind = excluded.kind, resolved_at = excluded.resolved_at",
    )
    .bind(&row.cwd)
    .bind(&row.project_id)
    .bind(&row.worktree)
    .bind(&row.kind)
    .bind(&row.resolved_at)
    .execute(&writer(pool))
    .await?;
    Ok(())
}

/// The worktree paths already mapped to a project.
pub async fn known_worktrees(pool: &SqlitePool, project_id: &str) -> sqlx::Result<Vec<String>> {
    sqlx::query_scalar(
        "SELECT DISTINCT worktree FROM devtime_cwd_map
         WHERE project_id = ? AND worktree IS NOT NULL ORDER BY worktree",
    )
    .bind(project_id)
    .fetch_all(pool)
    .await
}

/// A session's turns, messages, attempts and markers, each in time order.
pub async fn session_rows(pool: &SqlitePool, session_id: &str) -> sqlx::Result<SessionRows> {
    let turns = sqlx::query_as::<_, TurnRow>(
        "SELECT session_id, seq, started_at, ended_at, interrupted, opens_with_correction,
                parser_version
         FROM devtime_turns WHERE session_id = ? ORDER BY seq",
    )
    .bind(session_id)
    .fetch_all(pool)
    .await?;
    let messages = sqlx::query_as::<_, MessageRow>(
        "SELECT session_id, lane, message_id, first_at, last_at, model, effort, input_tokens,
                cache_read_tokens, cache_creation_tokens, output_tokens, has_tool_use,
                parser_version, cache_creation_1h_tokens, speed, inference_geo
         FROM devtime_messages WHERE session_id = ? ORDER BY first_at, message_id",
    )
    .bind(session_id)
    .fetch_all(pool)
    .await?;
    let attempts = sqlx::query_as::<_, AttemptRow>(
        "SELECT attempt_id, session_id, lane, message_id, tool_use_id, kind, tool_name, agent_type,
                agent_id, model, effort, started_at, ended_at, outcome, exit_code, error_class,
                cmd_program, cmd_hash, timeout_ms, background, bg_task_id, bg_ended_at,
                bg_confidence, files, edits, reads, parser_version, bg_status, refs_in, refs_out
         FROM devtime_attempts WHERE session_id = ? ORDER BY started_at, attempt_id",
    )
    .bind(session_id)
    .fetch_all(pool)
    .await?;
    let markers = sqlx::query_as::<_, MarkerRow>(
        "SELECT id, session_id, lane, ts, kind, ref, parser_version
         FROM devtime_markers WHERE session_id = ? ORDER BY ts, id",
    )
    .bind(session_id)
    .fetch_all(pool)
    .await?;
    Ok(SessionRows {
        turns,
        messages,
        attempts,
        markers,
    })
}

/// Rows one write transaction of [`replace_spans`] or [`write_rule_results`] may touch. A session
/// can hold tens of thousands of spans, and a transaction holds the one write connection until it
/// commits, so a rewrite of all of them in one go would stall every other writer for seconds. Kept
/// small: several of these run back to back, and the other writers get in between them.
const SPAN_TX_ROWS: usize = 500;

/// Rows (or ids) per multi-row statement of those two and of [`replace_cross_findings`]: at 21
/// binds a row or fewer it stays far below SQLite's variable limit.
const SPAN_STMT_ROWS: usize = 250;

/// A stored span, with the columns [`replace_spans`] compares.
#[derive(sqlx::FromRow)]
struct StoredSpan {
    id: i64,
    lane: String,
    kind: String,
    started_at: String,
    ended_at: String,
    attempt_id: Option<String>,
    attempt_ids: String,
    context_tokens: Option<i64>,
    confidence: String,
    parser_version: i64,
}

/// What makes two spans the same span: everything the lane builder derives. The annotations
/// (`waste`, `rule_id`, `lever`, `finding_key`) are not part of it.
type SpanKey = (
    String,
    String,
    String,
    String,
    Option<String>,
    String,
    Option<i64>,
    String,
    i64,
);

fn stored_key(s: &StoredSpan) -> SpanKey {
    (
        s.lane.clone(),
        s.kind.clone(),
        s.started_at.clone(),
        s.ended_at.clone(),
        s.attempt_id.clone(),
        json_or_empty(&s.attempt_ids).to_owned(),
        s.context_tokens,
        s.confidence.clone(),
        s.parser_version,
    )
}

fn span_key(s: &SpanRow) -> SpanKey {
    (
        s.lane.clone(),
        s.kind.clone(),
        s.started_at.clone(),
        s.ended_at.clone(),
        s.attempt_id.clone(),
        json_or_empty(&s.attempt_ids).to_owned(),
        s.context_tokens,
        s.confidence.clone(),
        s.parser_version,
    )
}

/// Makes a session's stored spans equal `spans` (the lane builder derives them from scratch), by
/// writing only the difference: a span already stored with the same lane, kind, window, attempts,
/// tokens, confidence and parser version stays untouched, with its id and its annotation.
/// A rebuild that changed nothing writes nothing, and one that appended to a live session writes
/// the tail.
///
/// The difference is applied in transactions of at most [`SPAN_TX_ROWS`] rows each (deletes, then
/// inserts), so one huge rewrite never holds the write lock for long. A
/// reader that looks between two of them sees a session with some obsolete spans removed or some new
/// ones missing, never a span that is half written; the next read after the call sees the final
/// set. The only caller, the ingest cycle, is the one writer of a session's spans (the rules pass
/// only annotates them), so the stored set it diffs against does not move under it.
///
/// The annotations belong to the rules pass; an inserted span starts with what `spans` carries
/// (the builder's is empty).
pub async fn replace_spans(
    pool: &SqlitePool,
    session_id: &str,
    spans: &[SpanRow],
) -> sqlx::Result<()> {
    use std::collections::{HashMap, VecDeque};

    let stored: Vec<StoredSpan> = sqlx::query_as(
        "SELECT id, lane, kind, started_at, ended_at, attempt_id, attempt_ids, context_tokens,
                confidence, parser_version
         FROM devtime_spans WHERE session_id = ? ORDER BY id",
    )
    .bind(session_id)
    .fetch_all(pool)
    .await?;
    // Equal spans pair off in id order, so a run of identical spans keeps its order.
    let mut by_key: HashMap<SpanKey, VecDeque<usize>> = HashMap::new();
    for (i, s) in stored.iter().enumerate() {
        by_key.entry(stored_key(s)).or_default().push_back(i);
    }
    let mut kept = vec![false; stored.len()];
    let mut inserts: Vec<&SpanRow> = Vec::new();
    for span in spans {
        match by_key
            .get_mut(&span_key(span))
            .and_then(VecDeque::pop_front)
        {
            Some(i) => kept[i] = true,
            None => inserts.push(span),
        }
    }
    let deletes: Vec<i64> = stored
        .iter()
        .zip(&kept)
        .filter(|(_, kept)| !**kept)
        .map(|(s, _)| s.id)
        .collect();

    for ids in deletes.chunks(SPAN_TX_ROWS) {
        let mut tx = begin_chunk(pool).await?;
        for batch in ids.chunks(SPAN_STMT_ROWS) {
            let mut sql =
                sqlx::QueryBuilder::<Sqlite>::new("DELETE FROM devtime_spans WHERE id IN (");
            let mut list = sql.separated(", ");
            for id in batch {
                list.push_bind(*id);
            }
            sql.push(") AND session_id = ").push_bind(session_id);
            sql.build().execute(&mut *tx).await?;
        }
        tx.commit().await?;
    }
    for rows in inserts.chunks(SPAN_TX_ROWS) {
        let mut tx = begin_chunk(pool).await?;
        for batch in rows.chunks(SPAN_STMT_ROWS) {
            let mut sql = sqlx::QueryBuilder::<Sqlite>::new(
                "INSERT INTO devtime_spans
                    (session_id, lane, kind, started_at, ended_at, attempt_id, attempt_ids,
                     context_tokens, waste, rule_id, confidence, parser_version) ",
            );
            sql.push_values(batch, |mut row, span| {
                row.push_bind(session_id)
                    .push_bind(&span.lane)
                    .push_bind(&span.kind)
                    .push_bind(&span.started_at)
                    .push_bind(&span.ended_at)
                    .push_bind(&span.attempt_id)
                    .push_bind(json_or_empty(&span.attempt_ids))
                    .push_bind(span.context_tokens)
                    .push_bind(&span.waste)
                    .push_bind(&span.rule_id)
                    .push_bind(&span.confidence)
                    .push_bind(span.parser_version);
            });
            sql.build().execute(&mut *tx).await?;
        }
        tx.commit().await?;
    }
    Ok(())
}

/// Deletes whole sessions whose last activity (the later of `ended_at` and `updated_at`) is before
/// `cutoff`, with their per-session rows: turns, messages, attempts, spans, markers, session-scoped
/// findings, attempt marks and turn stats. One transaction per session. Returns the sessions pruned.
///
/// Kept on purpose: `devtime_files` (its offsets keep a transcript from being re-ingested), the
/// shadow and action-state tables (the promotion report's history), the owner's feedback, and
/// cross-session findings (`scope = 'cross'`).
///
/// `cutoff` is RFC 3339 with the same shape [`now`] writes, so the text comparison is chronological.
pub async fn prune_sessions_before(pool: &SqlitePool, cutoff: &str) -> sqlx::Result<u64> {
    const PER_SESSION: [&str; 7] = [
        "DELETE FROM devtime_turns WHERE session_id = ?",
        "DELETE FROM devtime_messages WHERE session_id = ?",
        "DELETE FROM devtime_attempts WHERE session_id = ?",
        "DELETE FROM devtime_spans WHERE session_id = ?",
        "DELETE FROM devtime_markers WHERE session_id = ?",
        "DELETE FROM devtime_attempt_marks WHERE session_id = ?",
        "DELETE FROM devtime_turn_stats WHERE session_id = ?",
    ];
    let old: Vec<String> = sqlx::query_scalar(
        "SELECT session_id FROM devtime_sessions
         WHERE MAX(COALESCE(ended_at, ''), updated_at) < ?",
    )
    .bind(cutoff)
    .fetch_all(pool)
    .await?;
    let mut pruned = 0;
    let writer = writer(pool);
    for session_id in &old {
        let mut tx = crate::storage::begin_measured(&writer).await?;
        for sql in PER_SESSION {
            sqlx::query(sql).bind(session_id).execute(&mut *tx).await?;
        }
        sqlx::query("DELETE FROM devtime_findings WHERE session_id = ? AND scope = 'session'")
            .bind(session_id)
            .execute(&mut *tx)
            .await?;
        // Re-checked in the transaction: a chunk that landed since the read keeps the session.
        let gone = sqlx::query(
            "DELETE FROM devtime_sessions
             WHERE session_id = ? AND MAX(COALESCE(ended_at, ''), updated_at) < ?",
        )
        .bind(session_id)
        .bind(cutoff)
        .execute(&mut *tx)
        .await?
        .rows_affected();
        if gone == 0 {
            tx.rollback().await?;
            continue;
        }
        tx.commit().await?;
        pruned += 1;
    }
    Ok(pruned)
}

#[cfg(test)]
mod tests {
    use super::*;
    use sqlx::Row;

    async fn test_pool() -> sqlx::SqlitePool {
        crate::testdb::fresh_pool().await
    }

    #[tokio::test]
    async fn begin_chunk_takes_the_write_lock_up_front() {
        use sqlx::Connection;
        use sqlx::sqlite::SqliteConnectOptions;
        let db = crate::storage::TempDb::new().await;
        let tx = begin_chunk(&db.pool).await.unwrap();
        // A second connection that does not wait: if the chunk transaction already holds the write
        // lock, taking it must fail as busy. A deferred BEGIN holds nothing yet, so this would pass.
        let mut other = sqlx::SqliteConnection::connect_with(
            &SqliteConnectOptions::new()
                .filename(db.path().join("nucleos.db"))
                .busy_timeout(std::time::Duration::ZERO),
        )
        .await
        .unwrap();
        let err = sqlx::query("BEGIN IMMEDIATE")
            .execute(&mut other)
            .await
            .expect_err("the chunk transaction must already hold the write lock");
        assert!(crate::storage::is_busy(&err), "not a busy error: {err}");
        drop(other);
        drop(tx);
        db.close().await;
    }

    async fn columns(pool: &sqlx::SqlitePool, table: &str) -> Vec<String> {
        sqlx::query(sqlx::AssertSqlSafe(format!("PRAGMA table_info({table})")))
            .fetch_all(pool)
            .await
            .unwrap()
            .iter()
            .map(|row| row.get::<String, _>("name"))
            .collect()
    }

    fn attempt(id: &str) -> AttemptRow {
        AttemptRow {
            attempt_id: id.to_string(),
            session_id: "s1".to_string(),
            lane: "main".to_string(),
            tool_use_id: "toolu_1".to_string(),
            kind: "tool".to_string(),
            tool_name: "Bash".to_string(),
            started_at: "2026-10-04T10:00:00.000Z".to_string(),
            outcome: "launched".to_string(),
            parser_version: 1,
            ..Default::default()
        }
    }

    fn message(id: &str, first: &str, last: &str, output: i64, tool_use: i64) -> MessageRow {
        MessageRow {
            session_id: "s1".to_string(),
            lane: "main".to_string(),
            message_id: id.to_string(),
            first_at: first.to_string(),
            last_at: last.to_string(),
            output_tokens: output,
            has_tool_use: tool_use,
            parser_version: 1,
            ..Default::default()
        }
    }

    fn marker(kind: &str, reference: &str, ts: &str) -> MarkerRow {
        MarkerRow {
            session_id: "s1".to_string(),
            lane: "main".to_string(),
            ts: ts.to_string(),
            kind: kind.to_string(),
            r#ref: Some(reference.to_string()),
            parser_version: 1,
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn migration_creates_every_devtime_table_and_column() {
        let pool = test_pool().await;
        let expected: &[(&str, &[&str])] = &[
            (
                "devtime_files",
                &[
                    "path",
                    "session_id",
                    "lane",
                    "offset",
                    "size",
                    "mtime",
                    "status",
                    "lines_read",
                    "lines_failed",
                    "unknown_records",
                    "parser_version",
                    "updated_at",
                    "account_id",
                ],
            ),
            (
                "devtime_cwd_map",
                &["cwd", "project_id", "worktree", "kind", "resolved_at"],
            ),
            (
                "devtime_sessions",
                &[
                    "session_id",
                    "project_id",
                    "worktree",
                    "chat_id",
                    "started_at",
                    "ended_at",
                    "source",
                    "dirty",
                    "parser_version",
                    "updated_at",
                    "rules_version",
                    "rules_at",
                    "run_id",
                    "node_id",
                    "machine_id",
                ],
            ),
            (
                "devtime_turns",
                &[
                    "session_id",
                    "seq",
                    "started_at",
                    "ended_at",
                    "interrupted",
                    "opens_with_correction",
                    "parser_version",
                ],
            ),
            (
                "devtime_messages",
                &[
                    "session_id",
                    "lane",
                    "message_id",
                    "first_at",
                    "last_at",
                    "model",
                    "effort",
                    "input_tokens",
                    "cache_read_tokens",
                    "cache_creation_tokens",
                    "output_tokens",
                    "has_tool_use",
                    "parser_version",
                    // 0214: the billing mode, NULL on rows ingested before it.
                    "cache_creation_1h_tokens",
                    "speed",
                    "inference_geo",
                ],
            ),
            (
                "devtime_attempts",
                &[
                    "attempt_id",
                    "session_id",
                    "lane",
                    "message_id",
                    "tool_use_id",
                    "kind",
                    "tool_name",
                    "agent_type",
                    "agent_id",
                    "model",
                    "effort",
                    "started_at",
                    "ended_at",
                    "outcome",
                    "exit_code",
                    "error_class",
                    "cmd_program",
                    "cmd_hash",
                    "timeout_ms",
                    "background",
                    "bg_task_id",
                    "bg_ended_at",
                    "bg_confidence",
                    "files",
                    "edits",
                    "reads",
                    "parser_version",
                    "bg_status",
                    "refs_in",
                    "refs_out",
                ],
            ),
            (
                "devtime_spans",
                &[
                    "id",
                    "session_id",
                    "lane",
                    "kind",
                    "started_at",
                    "ended_at",
                    "attempt_id",
                    "attempt_ids",
                    "context_tokens",
                    "waste",
                    "rule_id",
                    "confidence",
                    "parser_version",
                    "lever",
                    "finding_key",
                ],
            ),
            (
                "devtime_markers",
                &[
                    "id",
                    "session_id",
                    "lane",
                    "ts",
                    "kind",
                    "ref",
                    "parser_version",
                ],
            ),
            (
                "devtime_ingest_status",
                &[
                    "id",
                    "enabled",
                    "cycle_at",
                    "files_seen",
                    "files_failed",
                    "lines_read",
                    "lines_failed",
                    "unknown_records",
                    "unmapped_sessions",
                    "skipped_daemon_sessions",
                    "failure_amber_rate",
                    "failure_min_lines",
                ],
            ),
        ];
        for (table, want) in expected {
            let got = columns(&pool, table).await;
            assert!(!got.is_empty(), "table {table} is missing");
            for column in *want {
                assert!(
                    got.iter().any(|c| c == column),
                    "{table}.{column} is missing; has {got:?}"
                );
            }
            assert_eq!(
                got.len(),
                want.len(),
                "{table} has columns the spec does not list: {got:?}"
            );
        }
    }

    #[tokio::test]
    async fn attempt_upsert_keeps_launch_then_fills_result() {
        let pool = test_pool().await;
        let mut tx = begin_chunk(&pool).await.unwrap();
        upsert_attempt_launch(&mut tx, &attempt("a1"))
            .await
            .unwrap();
        // A re-read of the same launch line must not overwrite what is there.
        let mut again = attempt("a1");
        again.tool_name = "Other".to_string();
        upsert_attempt_launch(&mut tx, &again).await.unwrap();
        complete_attempt(
            &mut tx,
            "a1",
            &AttemptResult {
                ended_at: Some("2026-10-04T10:00:05.000Z".to_string()),
                outcome: "ok".to_string(),
                exit_code: Some(0),
                error_class: None,
                agent_id: None,
                model: Some("sonnet".to_string()),
                bg_task_id: None,
                refs_out: String::new(),
            },
        )
        .await
        .unwrap();
        tx.commit().await.unwrap();
        let rows = session_rows(&pool, "s1").await.unwrap();
        assert_eq!(rows.attempts.len(), 1);
        let row = &rows.attempts[0];
        assert_eq!(
            row.tool_name, "Bash",
            "the launch row wins over a repeat launch"
        );
        assert_eq!(row.outcome, "ok");
        assert_eq!(row.exit_code, Some(0));
        assert_eq!(row.ended_at.as_deref(), Some("2026-10-04T10:00:05.000Z"));
        assert_eq!(row.started_at, "2026-10-04T10:00:00.000Z");
    }

    #[tokio::test]
    async fn message_upsert_keeps_the_largest_usage() {
        let pool = test_pool().await;
        let mut tx = begin_chunk(&pool).await.unwrap();
        upsert_message(
            &mut tx,
            &message(
                "m1",
                "2026-10-04T10:00:02.000Z",
                "2026-10-04T10:00:02.000Z",
                10,
                0,
            ),
        )
        .await
        .unwrap();
        upsert_message(
            &mut tx,
            &message(
                "m1",
                "2026-10-04T10:00:01.000Z",
                "2026-10-04T10:00:01.500Z",
                80,
                1,
            ),
        )
        .await
        .unwrap();
        // A later, smaller streaming snapshot must not shrink the usage.
        upsert_message(
            &mut tx,
            &message(
                "m1",
                "2026-10-04T10:00:03.000Z",
                "2026-10-04T10:00:03.000Z",
                40,
                0,
            ),
        )
        .await
        .unwrap();
        tx.commit().await.unwrap();
        let rows = session_rows(&pool, "s1").await.unwrap();
        assert_eq!(rows.messages.len(), 1);
        let row = &rows.messages[0];
        assert_eq!(row.output_tokens, 80);
        assert_eq!(row.first_at, "2026-10-04T10:00:01.000Z");
        assert_eq!(row.last_at, "2026-10-04T10:00:03.000Z");
        assert_eq!(row.has_tool_use, 1, "has_tool_use is an OR");
    }

    /// The billing mode is the kept snapshot's: the 1-hour count belongs to that snapshot's cache
    /// total, so a smaller snapshot never replaces it, and an unknown speed or geo never erases one.
    #[tokio::test]
    async fn message_upsert_keeps_the_billing_mode_of_the_kept_snapshot() {
        let pool = test_pool().await;
        let mut tx = begin_chunk(&pool).await.unwrap();
        let at = "2026-10-04T10:00:01.000Z";
        let snapshot = |creation: i64, one_hour: Option<i64>, speed: Option<&str>| MessageRow {
            cache_creation_tokens: creation,
            cache_creation_1h_tokens: one_hour,
            speed: speed.map(str::to_string),
            inference_geo: speed.map(|_| "us".to_string()),
            ..message("m1", at, at, 1, 0)
        };
        upsert_message(&mut tx, &snapshot(30, Some(20), Some("fast")))
            .await
            .unwrap();
        upsert_message(&mut tx, &snapshot(10, Some(0), Some("standard")))
            .await
            .unwrap();
        tx.commit().await.unwrap();
        let rows = session_rows(&pool, "s1").await.unwrap();
        let row = &rows.messages[0];
        assert_eq!(
            (
                row.cache_creation_tokens,
                row.cache_creation_1h_tokens,
                row.speed.as_deref(),
                row.inference_geo.as_deref()
            ),
            (30, Some(20), Some("fast"), Some("us"))
        );
        let mut tx = begin_chunk(&pool).await.unwrap();
        upsert_message(&mut tx, &snapshot(50, None, None))
            .await
            .unwrap();
        tx.commit().await.unwrap();
        let rows = session_rows(&pool, "s1").await.unwrap();
        let row = &rows.messages[0];
        assert_eq!(
            (
                row.cache_creation_tokens,
                row.cache_creation_1h_tokens,
                row.speed.as_deref()
            ),
            (50, None, Some("fast")),
            "a bigger snapshot's unknown split is unknown; its unknown speed keeps the known one"
        );
    }

    #[tokio::test]
    async fn chunk_rows_and_offset_commit_together() {
        let pool = test_pool().await;
        let counters = FileCounters {
            lines_read: 3,
            lines_failed: 1,
            unknown_records: 0,
        };
        let mtime = Some("2026-10-04T10:00:00.000Z");

        let mut tx = begin_chunk(&pool).await.unwrap();
        upsert_attempt_launch(&mut tx, &attempt("a1"))
            .await
            .unwrap();
        save_offset(&mut tx, "C:/x/s1.jsonl", 120, 120, mtime, &counters)
            .await
            .unwrap();
        drop(tx);
        assert!(
            file_state(&pool, "C:/x/s1.jsonl").await.unwrap().is_none(),
            "an uncommitted offset must not persist"
        );
        assert!(
            session_rows(&pool, "s1").await.unwrap().attempts.is_empty(),
            "uncommitted rows must not persist"
        );

        let mut tx = begin_chunk(&pool).await.unwrap();
        upsert_attempt_launch(&mut tx, &attempt("a1"))
            .await
            .unwrap();
        save_offset(&mut tx, "C:/x/s1.jsonl", 120, 120, mtime, &counters)
            .await
            .unwrap();
        tx.commit().await.unwrap();
        let state = file_state(&pool, "C:/x/s1.jsonl")
            .await
            .unwrap()
            .expect("committed");
        assert_eq!(state.offset, 120);
        assert_eq!(state.lines_read, 3);
        assert_eq!(state.lines_failed, 1);
        assert_eq!(session_rows(&pool, "s1").await.unwrap().attempts.len(), 1);
    }

    #[tokio::test]
    async fn bg_notification_marker_dedupes_to_earliest() {
        let pool = test_pool().await;
        let mut tx = begin_chunk(&pool).await.unwrap();
        for (reference, ts) in [
            ("task-1", "2026-10-04T10:00:09.000Z"),
            ("task-1", "2026-10-04T10:00:04.000Z"),
            ("task-1", "2026-10-04T10:00:20.000Z"),
            ("task-2", "2026-10-04T10:00:30.000Z"),
        ] {
            insert_marker(&mut tx, &marker("bg_notification", reference, ts))
                .await
                .unwrap();
        }
        tx.commit().await.unwrap();
        let rows = session_rows(&pool, "s1").await.unwrap();
        assert_eq!(rows.markers.len(), 2);
        let one = rows
            .markers
            .iter()
            .find(|m| m.r#ref.as_deref() == Some("task-1"))
            .unwrap();
        assert_eq!(one.ts, "2026-10-04T10:00:04.000Z");
    }

    const T0: &str = "2026-10-04T10:00:00.000Z";

    fn session_row(id: &str, project: &str, dirty: i64) -> SessionRow {
        SessionRow {
            session_id: id.to_string(),
            project_id: project.to_string(),
            started_at: Some(T0.to_string()),
            ended_at: Some("2026-10-04T11:00:00.000Z".to_string()),
            dirty,
            parser_version: 1,
            ..Default::default()
        }
    }

    async fn add_session(pool: &SqlitePool, id: &str, project: &str, dirty: i64) {
        let mut tx = begin_chunk(pool).await.unwrap();
        upsert_session(&mut tx, &session_row(id, project, dirty))
            .await
            .unwrap();
        tx.commit().await.unwrap();
    }

    async fn add_attempt(pool: &SqlitePool, session: &str, id: &str, lane: &str, started: &str) {
        let mut row = attempt(id);
        row.session_id = session.to_string();
        row.lane = lane.to_string();
        row.started_at = started.to_string();
        let mut tx = begin_chunk(pool).await.unwrap();
        upsert_attempt_launch(&mut tx, &row).await.unwrap();
        tx.commit().await.unwrap();
    }

    fn span(session: &str, start: &str, end: &str) -> SpanRow {
        SpanRow {
            session_id: session.to_string(),
            lane: "main".to_string(),
            kind: "tool".to_string(),
            started_at: start.to_string(),
            ended_at: end.to_string(),
            confidence: "exact".to_string(),
            parser_version: 1,
            ..Default::default()
        }
    }

    async fn span_windows(pool: &SqlitePool, session: &str) -> Vec<(String, String)> {
        sqlx::query_as(
            "SELECT started_at, ended_at FROM devtime_spans WHERE session_id = ?
             ORDER BY started_at, ended_at",
        )
        .bind(session)
        .fetch_all(pool)
        .await
        .unwrap()
    }

    fn span_at(session: &str, n: usize, len: usize) -> SpanRow {
        span(session, &format!("t{n:06}"), &format!("t{:06}", n + len))
    }

    #[tokio::test]
    async fn replace_spans_with_unchanged_spans_writes_nothing() {
        let pool = test_pool().await;
        let spans: Vec<SpanRow> = (0..5).map(|n| span_at("s1", n * 10, 5)).collect();
        replace_spans(&pool, "s1", &spans).await.unwrap();
        sqlx::query("CREATE TABLE span_writes (op TEXT)")
            .execute(&pool)
            .await
            .unwrap();
        for op in ["INSERT", "UPDATE", "DELETE"] {
            sqlx::query(sqlx::AssertSqlSafe(format!(
                "CREATE TRIGGER span_{op} AFTER {op} ON devtime_spans
                 BEGIN INSERT INTO span_writes VALUES ('{op}'); END"
            )))
            .execute(&pool)
            .await
            .unwrap();
        }
        replace_spans(&pool, "s1", &spans).await.unwrap();
        assert_eq!(count(&pool, "SELECT COUNT(*) FROM span_writes").await, 0);
        assert_eq!(span_windows(&pool, "s1").await.len(), 5);
    }

    #[tokio::test]
    async fn replace_spans_with_changes_leaves_exactly_the_new_spans() {
        let pool = test_pool().await;
        let old: Vec<SpanRow> = (0..4).map(|n| span_at("s1", n * 10, 5)).collect();
        replace_spans(&pool, "s1", &old).await.unwrap();
        replace_spans(&pool, "s2", &[span_at("s2", 0, 5)])
            .await
            .unwrap();
        // The second span is annotated, as the rules would leave it.
        sqlx::query(
            "UPDATE devtime_spans SET waste = 'w', lever = 'l' WHERE started_at = 't000010'",
        )
        .execute(&pool)
        .await
        .unwrap();
        // Keeps the spans at 0 and 10, drops 20, replaces 30..35 with 30..36 and adds 40.
        let new = vec![
            span_at("s1", 0, 5),
            span_at("s1", 10, 5),
            span_at("s1", 30, 6),
            span_at("s1", 40, 5),
        ];
        replace_spans(&pool, "s1", &new).await.unwrap();
        let windows = |a: usize, b: usize| (format!("t{a:06}"), format!("t{b:06}"));
        assert_eq!(
            span_windows(&pool, "s1").await,
            vec![
                windows(0, 5),
                windows(10, 15),
                windows(30, 36),
                windows(40, 45)
            ]
        );
        // A kept span keeps the annotation the rules left on it.
        let kept: (Option<String>, Option<String>) =
            sqlx::query_as("SELECT waste, lever FROM devtime_spans WHERE started_at = 't000010'")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(kept, (Some("w".to_string()), Some("l".to_string())));
        // Another session is untouched.
        assert_eq!(span_windows(&pool, "s2").await, vec![windows(0, 5)]);
    }

    #[tokio::test]
    async fn replace_spans_gives_the_same_rows_across_several_transactions() {
        let pool = test_pool().await;
        let n = SPAN_TX_ROWS * 2 + 123;
        let old: Vec<SpanRow> = (0..n).map(|i| span_at("s1", i * 10, 5)).collect();
        replace_spans(&pool, "s1", &old).await.unwrap();
        assert_eq!(span_windows(&pool, "s1").await.len(), n);
        // Every span changes length, so all of them are deleted and inserted again.
        let new: Vec<SpanRow> = (0..n).map(|i| span_at("s1", i * 10, 6)).collect();
        replace_spans(&pool, "s1", &new).await.unwrap();
        let windows = span_windows(&pool, "s1").await;
        assert_eq!(windows.len(), n);
        let want: Vec<(String, String)> = (0..n)
            .map(|i| (format!("t{:06}", i * 10), format!("t{:06}", i * 10 + 6)))
            .collect();
        assert_eq!(windows, want);
        replace_spans(&pool, "s1", &[]).await.unwrap();
        assert!(span_windows(&pool, "s1").await.is_empty());
    }

    #[tokio::test]
    async fn write_rule_results_rewrites_only_the_spans_whose_marks_change() {
        let pool = test_pool().await;
        add_session(&pool, "s1", "p1", 0).await;
        let spans: Vec<SpanRow> = (0..3).map(|n| span_at("s1", n * 10, 5)).collect();
        replace_spans(&pool, "s1", &spans).await.unwrap();
        let ids: Vec<i64> =
            sqlx::query_scalar("SELECT id FROM devtime_spans WHERE session_id = 's1' ORDER BY id")
                .fetch_all(&pool)
                .await
                .unwrap();
        let mark = |id: i64, waste: &str| SpanMark {
            span_id: id,
            waste: Some(waste.to_string()),
            rule_id: Some("D3".to_string()),
            lever: Some("l".to_string()),
            finding_key: Some("k".to_string()),
        };
        let write = |marks: Vec<SpanMark>| RuleWrite {
            span_marks: marks,
            ..Default::default()
        };
        let head = session_head(&pool, "s1").await.unwrap().unwrap();
        write_rule_results(
            &pool,
            &head,
            &write(vec![mark(ids[0], "a"), mark(ids[1], "b")]),
            "fp",
        )
        .await
        .unwrap();
        // The first mark is unchanged, the third span is newly marked, and the second, which the
        // second pass leaves out, is cleared.
        let head = session_head(&pool, "s1").await.unwrap().unwrap();
        write_rule_results(
            &pool,
            &head,
            &write(vec![mark(ids[0], "a"), mark(ids[2], "c")]),
            "fp",
        )
        .await
        .unwrap();
        let rows: Vec<(i64, Option<String>)> = sqlx::query_as(
            "SELECT id, waste FROM devtime_spans WHERE session_id = 's1' ORDER BY id",
        )
        .fetch_all(&pool)
        .await
        .unwrap();
        assert_eq!(
            rows,
            vec![
                (ids[0], Some("a".to_string())),
                (ids[1], None),
                (ids[2], Some("c".to_string())),
            ]
        );
    }

    fn finding(key: &str, rule: &str, session: &str, scope: &str, confidence: &str) -> FindingRow {
        FindingRow {
            finding_key: key.to_string(),
            project_id: "p1".to_string(),
            session_id: session.to_string(),
            scope: scope.to_string(),
            rule_id: rule.to_string(),
            rule_version: 1,
            level: "base".to_string(),
            waste: "rework".to_string(),
            lever: "model".to_string(),
            confidence: confidence.to_string(),
            lane: "main".to_string(),
            started_at: T0.to_string(),
            ended_at: "2026-10-04T10:05:00.000Z".to_string(),
            cost_ms: 300_000,
            count: 1,
            attempt_ids: "[\"a1\"]".to_string(),
            sessions: String::new(),
            rules_version: "fp".to_string(),
            parser_version: 2,
        }
    }

    fn span_mark(id: i64, rule: &str, key: &str) -> SpanMark {
        SpanMark {
            span_id: id,
            waste: Some("rework".to_string()),
            rule_id: Some(rule.to_string()),
            lever: Some("model".to_string()),
            finding_key: Some(key.to_string()),
        }
    }

    /// Writes `findings` as session `session`'s rule results, reading the head just before.
    async fn rule_session(pool: &SqlitePool, session: &str, findings: Vec<FindingRow>) {
        let head = session_head(pool, session).await.unwrap().unwrap();
        write_rule_results(
            pool,
            &head,
            &RuleWrite {
                findings,
                ..Default::default()
            },
            "fp",
        )
        .await
        .unwrap();
    }

    async fn count(pool: &SqlitePool, sql: &'static str) -> i64 {
        sqlx::query_scalar(sql).fetch_one(pool).await.unwrap()
    }

    #[tokio::test]
    async fn replace_cross_findings_stores_more_rows_than_one_statement_holds() {
        let pool = test_pool().await;
        add_session(&pool, "s1", "p1", 0).await;
        let n = SPAN_STMT_ROWS * 2 + 3;
        let rows: Vec<FindingRow> = (0..n)
            .map(|i| finding(&format!("fx{i}"), "F1", "s1", "cross", "exact"))
            .collect();

        replace_cross_findings(&pool, "p1", &["F1"], &rows)
            .await
            .unwrap();

        let stored = count(
            &pool,
            "SELECT COUNT(*) FROM devtime_findings
             WHERE scope = 'cross' AND sessions = '[]' AND attempt_ids = '[\"a1\"]'",
        )
        .await;
        assert_eq!(stored, n as i64);
    }

    const OLD: &str = "2025-01-01T00:00:00.000Z";
    const CUTOFF: &str = "2026-01-01T00:00:00.000Z";

    /// Session `s1` is old and fully populated; `s2` is recent. Also seeds the rows prune must keep.
    async fn seed_prune(pool: &SqlitePool) {
        add_session(pool, "s1", "p1", 0).await;
        add_session(pool, "s2", "p1", 0).await;
        add_attempt(pool, "s1", "a1", "main", T0).await;
        add_attempt(pool, "s2", "a2", "main", T0).await;
        let mut tx = begin_chunk(pool).await.unwrap();
        upsert_message(&mut tx, &message("m1", T0, T0, 1, 0))
            .await
            .unwrap();
        insert_marker(&mut tx, &marker("bg_notification", "r1", T0))
            .await
            .unwrap();
        tx.commit().await.unwrap();
        replace_spans(pool, "s1", &[span("s1", T0, T0)])
            .await
            .unwrap();
        replace_spans(pool, "s2", &[span("s2", T0, T0)])
            .await
            .unwrap();
        rule_session(
            pool,
            "s1",
            vec![finding("f1", "D3", "s1", "session", "exact")],
        )
        .await;
        replace_cross_findings(
            pool,
            "p1",
            &["F1"],
            &[finding("fx", "F1", "s1", "cross", "exact")],
        )
        .await
        .unwrap();
        for sql in [
            "INSERT INTO devtime_turns (session_id, seq, started_at, ended_at, interrupted,
                opens_with_correction, parser_version) VALUES ('s1', 1, 'a', 'b', 0, 0, 1)",
            "INSERT INTO devtime_attempt_marks (attempt_id, session_id, verified, rules_version)
                VALUES ('a1', 's1', 'unknown', 'fp')",
            "INSERT INTO devtime_turn_stats (session_id, turn_seq, project_id, turn_class,
                started_at, calls, active_ms, explained_ms, rules_version)
                VALUES ('s1', 1, 'p1', 'c0', 'a', 1, 1, 1, 'fp')",
            "INSERT INTO devtime_files (path, session_id, offset, size, parser_version, updated_at)
                VALUES ('/x', 's1', 10, 10, 1, 'a')",
            "INSERT INTO devtime_action_state (action, rule_id, mode, since, changed_by)
                VALUES ('inject', 'D3', 'shadow', 'a', 'owner')",
            "INSERT INTO devtime_shadow (action, rule_id, project_id, session_id, subject_key, mode,
                decision, template_id, rule_version, action_version, thresholds_hash, rules_version,
                decided_at, window_end_at)
                VALUES ('inject', 'D3', 'p1', 's1', 'k', 'shadow', 'fire', 't', 1, 1, 'h', 'fp',
                'a', 'b')",
        ] {
            sqlx::query(sql).execute(pool).await.unwrap();
        }
        sqlx::query(
            "UPDATE devtime_sessions SET ended_at = ?, updated_at = ? WHERE session_id = 's1'",
        )
        .bind(OLD)
        .bind(OLD)
        .execute(pool)
        .await
        .unwrap();
    }

    async fn prune_counts(pool: &SqlitePool, session: &str) -> Vec<i64> {
        let mut out = Vec::new();
        for table in [
            "devtime_sessions",
            "devtime_turns",
            "devtime_messages",
            "devtime_attempts",
            "devtime_spans",
            "devtime_markers",
            "devtime_attempt_marks",
            "devtime_turn_stats",
        ] {
            let sql =
                sqlx::AssertSqlSafe(format!("SELECT COUNT(*) FROM {table} WHERE session_id = ?"));
            out.push(
                sqlx::query_scalar(sql)
                    .bind(session)
                    .fetch_one(pool)
                    .await
                    .unwrap(),
            );
        }
        out.push(
            sqlx::query_scalar(
                "SELECT COUNT(*) FROM devtime_findings WHERE session_id = ? AND scope = 'session'",
            )
            .bind(session)
            .fetch_one(pool)
            .await
            .unwrap(),
        );
        out
    }

    #[tokio::test]
    async fn prune_removes_an_old_session_whole_and_keeps_the_history() {
        let pool = test_pool().await;
        seed_prune(&pool).await;
        assert!(prune_counts(&pool, "s1").await.iter().all(|n| *n > 0));
        assert_eq!(prune_sessions_before(&pool, CUTOFF).await.unwrap(), 1);
        assert!(prune_counts(&pool, "s1").await.iter().all(|n| *n == 0));
        // The recent session keeps its rows.
        let recent = prune_counts(&pool, "s2").await;
        assert_eq!(recent[0], 1);
        assert_eq!(recent[3], 1);
        assert_eq!(recent[4], 1);
        // Files, shadow, action state and cross findings survive.
        for sql in [
            "SELECT COUNT(*) FROM devtime_files",
            "SELECT COUNT(*) FROM devtime_shadow",
            "SELECT COUNT(*) FROM devtime_action_state",
            "SELECT COUNT(*) FROM devtime_findings WHERE scope = 'cross'",
        ] {
            assert_eq!(count(&pool, sql).await, 1, "{sql}");
        }
        // A second run has nothing left to do.
        assert_eq!(prune_sessions_before(&pool, CUTOFF).await.unwrap(), 0);
    }

    #[tokio::test]
    async fn prune_keeps_a_session_whose_updated_at_is_recent() {
        let pool = test_pool().await;
        seed_prune(&pool).await;
        sqlx::query("UPDATE devtime_sessions SET updated_at = ? WHERE session_id = 's1'")
            .bind("2026-06-01T00:00:00.000Z")
            .execute(&pool)
            .await
            .unwrap();
        assert_eq!(prune_sessions_before(&pool, CUTOFF).await.unwrap(), 0);
        assert_eq!(prune_counts(&pool, "s1").await[0], 1);
    }

    #[tokio::test]
    async fn migration_0171_adds_rule_columns_and_tables() {
        let pool = test_pool().await;
        let added: &[(&str, &[&str])] = &[
            ("devtime_sessions", &["rules_version", "rules_at"]),
            ("devtime_attempts", &["bg_status", "refs_in", "refs_out"]),
            ("devtime_spans", &["lever", "finding_key"]),
            (
                "devtime_findings",
                &[
                    "id",
                    "finding_key",
                    "project_id",
                    "session_id",
                    "scope",
                    "rule_id",
                    "rule_version",
                    "level",
                    "waste",
                    "lever",
                    "confidence",
                    "lane",
                    "started_at",
                    "ended_at",
                    "cost_ms",
                    "count",
                    "attempt_ids",
                    "sessions",
                    "rules_version",
                    "parser_version",
                    // Migration 0305 stamps a tree node's findings with its run and node.
                    "run_id",
                    "node_id",
                ],
            ),
            (
                "devtime_attempt_marks",
                &[
                    "attempt_id",
                    "session_id",
                    "waste",
                    "rule_id",
                    "lever",
                    "finding_key",
                    "verified",
                    "verified_by",
                    "rules_version",
                ],
            ),
            (
                "devtime_feedback",
                &[
                    "id",
                    "finding_key",
                    "rule_id",
                    "session_id",
                    "verdict",
                    "cause",
                    "rule_version",
                    "marked_at",
                ],
            ),
            (
                "devtime_turn_stats",
                &[
                    "session_id",
                    "turn_seq",
                    "project_id",
                    "turn_class",
                    "started_at",
                    "calls",
                    "active_ms",
                    "explained_ms",
                    "rules_version",
                ],
            ),
        ];
        for (table, want) in added {
            let got = columns(&pool, table).await;
            for column in *want {
                assert!(
                    got.iter().any(|c| c == column),
                    "{table}.{column} is missing; has {got:?}"
                );
            }
        }
        for table in [
            "devtime_findings",
            "devtime_attempt_marks",
            "devtime_feedback",
            "devtime_turn_stats",
        ] {
            let want = added.iter().find(|(name, _)| *name == table).unwrap().1;
            assert_eq!(columns(&pool, table).await.len(), want.len(), "{table}");
        }
    }

    /// Records every row written to the rule-result tables into `rule_writes`.
    async fn watch_rule_writes(pool: &SqlitePool) {
        sqlx::query("CREATE TABLE rule_writes (op TEXT)")
            .execute(pool)
            .await
            .unwrap();
        for table in [
            "devtime_findings",
            "devtime_spans",
            "devtime_attempt_marks",
            "devtime_turn_stats",
            "devtime_sessions",
        ] {
            for op in ["INSERT", "UPDATE", "DELETE"] {
                sqlx::query(sqlx::AssertSqlSafe(format!(
                    "CREATE TRIGGER watch_{table}_{op} AFTER {op} ON {table}
                     BEGIN INSERT INTO rule_writes VALUES ('{op} {table}'); END"
                )))
                .execute(pool)
                .await
                .unwrap();
            }
        }
    }

    fn full_write(span_id: i64, findings: Vec<FindingRow>) -> RuleWrite {
        RuleWrite {
            findings,
            span_marks: vec![span_mark(span_id, "A1", "k1")],
            attempt_marks: vec![AttemptMarkRow {
                attempt_id: "a1".to_string(),
                session_id: "s1".to_string(),
                verified: "failed".to_string(),
                ..Default::default()
            }],
            turn_stats: vec![TurnStatRow {
                session_id: "s1".to_string(),
                turn_seq: 1,
                project_id: "p1".to_string(),
                turn_class: "c1".to_string(),
                started_at: T0.to_string(),
                calls: 3,
                active_ms: 60_000,
                explained_ms: 60_000,
            }],
        }
    }

    async fn first_span_id(pool: &SqlitePool) -> i64 {
        replace_spans(pool, "s1", &[span_at("s1", 0, 5)])
            .await
            .unwrap();
        count(pool, "SELECT MIN(id) FROM devtime_spans").await
    }

    #[tokio::test]
    async fn write_rule_results_identical_result_takes_no_write_lock() {
        let pool = test_pool().await;
        add_session(&pool, "s1", "p1", 1).await;
        let id = first_span_id(&pool).await;
        let write = full_write(id, vec![finding("k1", "A1", "s1", "session", "exact")]);
        let head = session_head(&pool, "s1").await.unwrap().unwrap();
        write_rule_results(&pool, &head, &write, "fp")
            .await
            .unwrap();
        watch_rule_writes(&pool).await;
        let head = session_head(&pool, "s1").await.unwrap().unwrap();
        // A write queue that is closed: opening any write transaction would fail.
        let closed = test_pool().await;
        closed.close().await;
        TEST_WRITER
            .scope(closed, write_rule_results(&pool, &head, &write, "fp"))
            .await
            .unwrap();
        assert_eq!(count(&pool, "SELECT COUNT(*) FROM rule_writes").await, 0);
    }

    #[tokio::test]
    async fn write_rule_results_applies_only_added_removed_and_changed_rows() {
        let pool = test_pool().await;
        add_session(&pool, "s1", "p1", 1).await;
        let id = first_span_id(&pool).await;
        let kept = finding("kept", "A1", "s1", "session", "exact");
        let mut changed = finding("changed", "A1", "s1", "session", "exact");
        let gone = finding("gone", "A1", "s1", "session", "exact");
        let mut write = full_write(id, vec![kept.clone(), changed.clone(), gone]);
        let head = session_head(&pool, "s1").await.unwrap().unwrap();
        write_rule_results(&pool, &head, &write, "fp")
            .await
            .unwrap();
        watch_rule_writes(&pool).await;

        changed.cost_ms = 1;
        write.findings = vec![
            kept,
            changed,
            finding("new", "A1", "s1", "session", "exact"),
        ];
        write.span_marks = vec![span_mark(id, "B1", "new")];
        write.attempt_marks[0].verified = "passed".to_string();
        write.turn_stats.clear();
        let head = session_head(&pool, "s1").await.unwrap().unwrap();
        write_rule_results(&pool, &head, &write, "fp")
            .await
            .unwrap();

        let findings: Vec<(String, i64)> = sqlx::query_as(
            "SELECT finding_key, cost_ms FROM devtime_findings ORDER BY finding_key",
        )
        .fetch_all(&pool)
        .await
        .unwrap();
        assert_eq!(
            findings,
            [("changed", 1), ("kept", 300_000), ("new", 300_000)].map(|(k, c)| (k.to_string(), c))
        );
        let spans = session_spans(&pool, "s1").await.unwrap();
        assert_eq!(spans[0].rule_id.as_deref(), Some("B1"));
        let verified: String = sqlx::query_scalar("SELECT verified FROM devtime_attempt_marks")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(verified, "passed");
        assert_eq!(
            count(&pool, "SELECT COUNT(*) FROM devtime_turn_stats").await,
            0
        );
        assert_eq!(
            count(
                &pool,
                "SELECT COUNT(*) FROM rule_writes WHERE op LIKE '% devtime_findings'"
            )
            .await,
            3,
            "one delete, one update and one insert; the kept finding is not rewritten"
        );
    }

    #[tokio::test]
    async fn write_rule_results_large_write_commits_in_bounded_transactions() {
        let pool = test_pool().await;
        add_session(&pool, "s1", "p1", 0).await;
        let n = SPAN_TX_ROWS * 2 + 500;
        let spans: Vec<SpanRow> = (0..n).map(|i| span_at("s1", i * 10, 5)).collect();
        replace_spans(&pool, "s1", &spans).await.unwrap();
        let ids: Vec<i64> = sqlx::query_scalar("SELECT id FROM devtime_spans ORDER BY id")
            .fetch_all(&pool)
            .await
            .unwrap();
        // The last span refuses its mark, so the transaction that holds it rolls back.
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "CREATE TRIGGER refuse BEFORE UPDATE ON devtime_spans WHEN NEW.id = {}
             BEGIN SELECT RAISE(ABORT, 'refused'); END",
            ids[n - 1]
        )))
        .execute(&pool)
        .await
        .unwrap();
        let write = RuleWrite {
            span_marks: ids.iter().map(|id| span_mark(*id, "A1", "k1")).collect(),
            ..Default::default()
        };
        let head = session_head(&pool, "s1").await.unwrap().unwrap();
        write_rule_results(&pool, &head, &write, "fp")
            .await
            .expect_err("the last transaction fails");

        let marked = count(
            &pool,
            "SELECT COUNT(*) FROM devtime_spans WHERE rule_id IS NOT NULL",
        )
        .await;
        assert_eq!(
            marked,
            i64::try_from(SPAN_TX_ROWS * 2).unwrap(),
            "the earlier transactions stay committed"
        );
        let head = session_head(&pool, "s1").await.unwrap().unwrap();
        assert_eq!(head.dirty, 1, "an interrupted write is run again");
        assert_eq!(head.rules_version, None, "the stamp is written last");
    }

    #[tokio::test]
    async fn write_rule_results_replaces_session_scope_and_clears_dirty() {
        let pool = test_pool().await;
        add_session(&pool, "s1", "p1", 1).await;
        add_attempt(&pool, "s1", "a1", "main", T0).await;
        replace_spans(
            &pool,
            "s1",
            &[
                span("s1", T0, "2026-10-04T10:01:00.000Z"),
                span("s1", "2026-10-04T10:01:00.000Z", "2026-10-04T10:02:00.000Z"),
            ],
        )
        .await
        .unwrap();
        let ids: Vec<i64> = session_spans(&pool, "s1")
            .await
            .unwrap()
            .iter()
            .map(|s| s.id)
            .collect();
        assert_eq!(ids.len(), 2);
        // A cross finding of the same project must survive both writes.
        replace_cross_findings(
            &pool,
            "p1",
            &["F1"],
            &[finding("kc", "F1", "s1", "cross", "inferred")],
        )
        .await
        .unwrap();

        let head = session_head(&pool, "s1").await.unwrap().unwrap();
        assert_eq!(head.dirty, 1);
        assert_eq!(head.rules_version, None);
        write_rule_results(
            &pool,
            &head,
            &RuleWrite {
                findings: vec![finding("k1", "A1", "s1", "session", "exact")],
                span_marks: vec![span_mark(ids[0], "A1", "k1")],
                attempt_marks: vec![AttemptMarkRow {
                    attempt_id: "a1".to_string(),
                    session_id: "s1".to_string(),
                    waste: Some("rework".to_string()),
                    rule_id: Some("A1".to_string()),
                    lever: Some("model".to_string()),
                    finding_key: Some("k1".to_string()),
                    verified: "failed".to_string(),
                    verified_by: Some("A1".to_string()),
                }],
                turn_stats: vec![TurnStatRow {
                    session_id: "s1".to_string(),
                    turn_seq: 1,
                    project_id: "p1".to_string(),
                    turn_class: "c1".to_string(),
                    started_at: T0.to_string(),
                    calls: 3,
                    active_ms: 60_000,
                    explained_ms: 60_000,
                }],
            },
            "fp1",
        )
        .await
        .unwrap();
        assert_eq!(
            count(
                &pool,
                "SELECT COUNT(*) FROM devtime_findings WHERE scope = 'session'"
            )
            .await,
            1
        );
        assert_eq!(
            count(&pool, "SELECT COUNT(*) FROM devtime_turn_stats").await,
            1
        );
        assert_eq!(
            count(&pool, "SELECT COUNT(*) FROM devtime_attempt_marks").await,
            1
        );

        // The second write has a different finding on the other span: the first one is replaced.
        let head = session_head(&pool, "s1").await.unwrap().unwrap();
        assert_eq!(head.dirty, 0, "the first write cleared dirty");
        assert_eq!(head.rules_version.as_deref(), Some("fp1"));
        write_rule_results(
            &pool,
            &head,
            &RuleWrite {
                findings: vec![finding("k2", "B1", "s1", "session", "exact")],
                span_marks: vec![span_mark(ids[1], "B1", "k2")],
                ..Default::default()
            },
            "fp2",
        )
        .await
        .unwrap();
        let keys: Vec<String> =
            sqlx::query_scalar("SELECT finding_key FROM devtime_findings WHERE scope = 'session'")
                .fetch_all(&pool)
                .await
                .unwrap();
        assert_eq!(keys, ["k2"]);
        assert_eq!(
            count(
                &pool,
                "SELECT COUNT(*) FROM devtime_findings WHERE scope = 'cross'"
            )
            .await,
            1,
            "the cross finding is untouched"
        );
        let spans = session_spans(&pool, "s1").await.unwrap();
        assert_eq!(spans[0].rule_id, None, "the earlier annotation was reset");
        assert_eq!(spans[0].waste, None);
        assert_eq!(spans[1].rule_id.as_deref(), Some("B1"));
        let lever: Option<String> =
            sqlx::query_scalar("SELECT lever FROM devtime_spans WHERE id = ?")
                .bind(ids[1])
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(lever.as_deref(), Some("model"));
        assert_eq!(
            count(&pool, "SELECT COUNT(*) FROM devtime_attempt_marks").await,
            0
        );
        assert_eq!(
            count(&pool, "SELECT COUNT(*) FROM devtime_turn_stats").await,
            0
        );
        let head = session_head(&pool, "s1").await.unwrap().unwrap();
        assert_eq!(head.rules_version.as_deref(), Some("fp2"));
        assert_eq!(head.dirty, 0);
    }

    #[tokio::test]
    async fn dirty_survives_a_write_racing_new_rows() {
        let pool = test_pool().await;
        add_session(&pool, "s1", "p1", 1).await;
        let head = session_head(&pool, "s1").await.unwrap().unwrap();
        // Ingestion touches the session after the head was read.
        sqlx::query("UPDATE devtime_sessions SET updated_at = '2999-01-01T00:00:00.000Z'")
            .execute(&pool)
            .await
            .unwrap();
        write_rule_results(&pool, &head, &RuleWrite::default(), "fp")
            .await
            .unwrap();
        let after = session_head(&pool, "s1").await.unwrap().unwrap();
        assert_eq!(
            after.dirty, 1,
            "rows arrived mid-run, so the rules still owe a pass"
        );
        assert_eq!(after.rules_version.as_deref(), Some("fp"));
    }

    #[tokio::test]
    async fn sessions_needing_rules_selects_dirty_null_and_stale() {
        let pool = test_pool().await;
        for id in ["dirty", "current", "stale", "never"] {
            add_session(&pool, id, "p1", i64::from(id == "dirty")).await;
        }
        sqlx::query("UPDATE devtime_sessions SET rules_version = 'fp' WHERE session_id IN ('dirty', 'current')")
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query("UPDATE devtime_sessions SET rules_version = 'old' WHERE session_id = 'stale'")
            .execute(&pool)
            .await
            .unwrap();
        let mut got = sessions_needing_rules(&pool, "fp", 50).await.unwrap();
        got.sort();
        assert_eq!(got, ["dirty", "never", "stale"]);
        assert_eq!(
            sessions_needing_rules(&pool, "fp", 2).await.unwrap().len(),
            2
        );
    }

    fn feedback(key: &str, rule: &str, verdict: &str) -> FeedbackRow {
        FeedbackRow {
            finding_key: key.to_string(),
            rule_id: rule.to_string(),
            session_id: Some("s1".to_string()),
            verdict: verdict.to_string(),
            rule_version: Some(1),
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn feedback_upsert_keeps_one_mark_per_key_and_case_counts_join_current_findings() {
        let pool = test_pool().await;
        add_session(&pool, "s1", "p1", 1).await;
        rule_session(
            &pool,
            "s1",
            vec![
                finding("k1", "A1", "s1", "session", "exact"),
                finding("k2", "A1", "s1", "session", "inferred"),
                finding("k3", "A1", "s1", "session", "inferred"),
            ],
        )
        .await;
        upsert_feedback(&pool, &feedback("k1", "A1", "not_rework"))
            .await
            .unwrap();
        upsert_feedback(&pool, &feedback("k2", "A1", "not_rework"))
            .await
            .unwrap();
        // The latest mark wins: k2 is re-marked as confirmed.
        let mut again = feedback("k2", "A1", "confirmed");
        again.cause = Some("spec_gap".to_string());
        upsert_feedback(&pool, &again).await.unwrap();
        // A mark whose finding no longer exists is kept but is not a case.
        upsert_feedback(&pool, &feedback("ghost", "A1", "not_rework"))
            .await
            .unwrap();

        assert_eq!(
            count(&pool, "SELECT COUNT(*) FROM devtime_feedback").await,
            3
        );
        let verdict: String =
            sqlx::query_scalar("SELECT verdict FROM devtime_feedback WHERE finding_key = 'k2'")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(verdict, "confirmed");
        let counts = rule_case_counts(&pool, None).await.unwrap();
        assert_eq!(
            counts,
            vec![RuleCaseCounts {
                rule_id: "A1".to_string(),
                exact: 1,
                inferred_marked: 1,
                not_rework: 1,
                total: 3,
            }]
        );
        assert!(
            rule_case_counts(&pool, Some("2999-01-01T00:00:00.000Z"))
                .await
                .unwrap()
                .is_empty()
        );
        assert_eq!(
            finding_by_key(&pool, "k3").await.unwrap().unwrap().rule_id,
            "A1"
        );
        assert!(finding_by_key(&pool, "ghost").await.unwrap().is_none());
    }

    #[tokio::test]
    async fn base_rates_exclude_sessions_without_attempts() {
        let pool = test_pool().await;
        for id in ["s1", "s2", "s3"] {
            add_session(&pool, id, "p1", 1).await;
        }
        add_session(&pool, "s4", "p2", 1).await;
        add_attempt(&pool, "s1", "a1", "main", T0).await;
        add_attempt(&pool, "s3", "a3", "main", T0).await;
        add_attempt(&pool, "s4", "a4", "main", T0).await;
        rule_session(
            &pool,
            "s1",
            vec![finding("k1", "A1", "s1", "session", "exact")],
        )
        .await;
        // s2 has no attempt: its finding cannot count, and neither can the session.
        rule_session(
            &pool,
            "s2",
            vec![finding("k2", "A1", "s2", "session", "exact")],
        )
        .await;

        let (sessions, fired) = rule_base_rates(&pool, Some("p1"), None).await.unwrap();
        assert_eq!(sessions, 2);
        assert_eq!(fired, [("A1".to_string(), 1)]);
        let (all, _) = rule_base_rates(&pool, None, None).await.unwrap();
        assert_eq!(all, 3);
        let (none, fired) = rule_base_rates(&pool, Some("nobody"), None).await.unwrap();
        assert_eq!(none, 0);
        assert!(fired.is_empty());
    }

    #[tokio::test]
    async fn attempt_refs_and_bg_status_round_trip() {
        let pool = test_pool().await;
        let mut first = attempt("a1");
        first.refs_in = "[\"aaaaaaaa\"]".to_string();
        let mut second = attempt("a2");
        second.tool_use_id = "toolu_2".to_string();
        let mut tx = begin_chunk(&pool).await.unwrap();
        upsert_attempt_launch(&mut tx, &first).await.unwrap();
        upsert_attempt_launch(&mut tx, &second).await.unwrap();
        complete_attempt(
            &mut tx,
            "a1",
            &AttemptResult {
                outcome: "launched".to_string(),
                refs_out: "[\"bbbbbbbb\",\"cccccccc\"]".to_string(),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        complete_attempt(
            &mut tx,
            "a2",
            &AttemptResult {
                outcome: "ok".to_string(),
                exit_code: Some(0),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        // A NULL exit code is filled; one the result already carried is kept.
        set_bg_status(&mut tx, "a1", "failed", Some(2))
            .await
            .unwrap();
        set_bg_status(&mut tx, "a2", "failed", Some(9))
            .await
            .unwrap();
        tx.commit().await.unwrap();

        let rows = session_rows(&pool, "s1").await.unwrap();
        let a1 = rows.attempts.iter().find(|a| a.attempt_id == "a1").unwrap();
        assert_eq!(a1.refs_in, "[\"aaaaaaaa\"]");
        assert_eq!(a1.refs_out, "[\"bbbbbbbb\",\"cccccccc\"]");
        assert_eq!(a1.bg_status.as_deref(), Some("failed"));
        assert_eq!(a1.exit_code, Some(2));
        let a2 = rows.attempts.iter().find(|a| a.attempt_id == "a2").unwrap();
        assert_eq!(
            a2.refs_in, "[]",
            "an empty launch holds an empty JSON array"
        );
        assert_eq!(a2.refs_out, "[]");
        assert_eq!(a2.bg_status.as_deref(), Some("failed"));
        assert_eq!(a2.exit_code, Some(0));
    }

    #[tokio::test]
    async fn cross_session_rows_read_walks_indexes_not_tables() {
        let pool = test_pool().await;
        let plan: Vec<(i64, i64, i64, String)> = sqlx::query_as(
            "EXPLAIN QUERY PLAN SELECT a.session_id, a.started_at, a.ended_at, a.tool_name, \
                    a.cmd_program, a.cmd_hash, a.outcome, a.error_class, a.reads \
             FROM devtime_attempts a \
             JOIN devtime_sessions s ON s.session_id = a.session_id \
             WHERE s.project_id = ? AND a.lane = 'main' AND a.started_at >= ? \
             ORDER BY a.session_id, a.started_at, a.attempt_id",
        )
        .bind("p1")
        .bind("2026-10-01T00:00:00.000Z")
        .fetch_all(&pool)
        .await
        .unwrap();
        assert!(
            !plan
                .iter()
                .any(|step| step.3.trim() == "SCAN a" || step.3.trim() == "SCAN s"),
            "{plan:?}"
        );
    }

    #[tokio::test]
    async fn cross_session_rows_are_main_lane_and_windowed() {
        let pool = test_pool().await;
        add_session(&pool, "s1", "p1", 1).await;
        add_session(&pool, "s2", "p1", 1).await;
        add_session(&pool, "s3", "p2", 1).await;
        add_attempt(&pool, "s1", "old", "main", "2026-09-01T10:00:00.000Z").await;
        add_attempt(&pool, "s1", "in1", "main", "2026-10-04T10:00:00.000Z").await;
        add_attempt(&pool, "s1", "side", "agent:x", "2026-10-04T10:00:01.000Z").await;
        add_attempt(&pool, "s2", "in2", "main", "2026-10-04T09:00:00.000Z").await;
        add_attempt(&pool, "s3", "other", "main", "2026-10-04T10:00:00.000Z").await;

        let rows = cross_session_rows(&pool, "p1", "2026-10-01T00:00:00.000Z")
            .await
            .unwrap();
        let seen: Vec<(&str, &str)> = rows
            .iter()
            .map(|r| (r.session_id.as_str(), r.started_at.as_str()))
            .collect();
        assert_eq!(
            seen,
            [
                ("s1", "2026-10-04T10:00:00.000Z"),
                ("s2", "2026-10-04T09:00:00.000Z"),
            ],
            "main lane only, this project only, inside the window, in session then time order"
        );
        assert_eq!(rows[0].tool_name, "Bash");
    }

    /// The ingest's per-event lookups run inside the chunk's write transaction, so a scan of a long
    /// session's attempts there holds the write lock past busy_timeout (migration 0181).
    #[tokio::test]
    async fn the_ingest_lookups_use_their_indexes() {
        let pool = test_pool().await;
        for (query, index) in [
            (
                "SELECT attempt_id FROM devtime_attempts WHERE session_id = 's' AND tool_use_id = 't'",
                "idx_devtime_attempts_tool_use",
            ),
            (
                "SELECT DISTINCT bg_task_id FROM devtime_attempts
                  WHERE session_id = 's' AND bg_task_id IS NOT NULL",
                "idx_devtime_attempts_bg_task",
            ),
        ] {
            let plan: Vec<String> =
                sqlx::query(sqlx::AssertSqlSafe(format!("EXPLAIN QUERY PLAN {query}")))
                    .fetch_all(&pool)
                    .await
                    .unwrap()
                    .iter()
                    .map(|row| row.get::<String, _>("detail"))
                    .collect();
            assert!(
                plan.iter().any(|detail| detail.contains(index)),
                "{query} should use {index}, plan: {plan:?}"
            );
        }
    }
}
