//! The rules read/write model: findings, cross-session comparisons, feedback, rates and turn statistics.

use std::collections::{BTreeMap, HashMap, HashSet};

use sqlx::{FromRow, Row};

use super::*;

/// What the rules pass needs to know about a session before it reads the rest: its project, its
/// span of time, and the two stamps that decide whether the rules still owe it work.
#[derive(Debug, Clone, Default, sqlx::FromRow)]
pub struct SessionHead {
    pub session_id: String,
    pub project_id: String,
    pub started_at: Option<String>,
    pub ended_at: Option<String>,
    pub updated_at: String,
    /// 1 until `write_rule_results` has seen the rows as they are now.
    pub dirty: i64,
    pub rules_version: Option<String>,
}

pub async fn session_head(
    pool: &SqlitePool,
    session_id: &str,
) -> sqlx::Result<Option<SessionHead>> {
    sqlx::query_as::<_, SessionHead>(
        "SELECT session_id, project_id, started_at, ended_at, updated_at, dirty, rules_version
         FROM devtime_sessions WHERE session_id = ?",
    )
    .bind(session_id)
    .fetch_optional(pool)
    .await
}

/// A session's spans, with their ids, in lane and time order.
pub async fn session_spans(pool: &SqlitePool, session_id: &str) -> sqlx::Result<Vec<SpanRow>> {
    sqlx::query_as::<_, SpanRow>(
        "SELECT id, session_id, lane, kind, started_at, ended_at, attempt_id, attempt_ids,
                context_tokens, waste, rule_id, confidence, parser_version
         FROM devtime_spans WHERE session_id = ? ORDER BY lane, started_at, id",
    )
    .bind(session_id)
    .fetch_all(pool)
    .await
}

/// The sessions whose rule results are missing or out of date, newest first: dirty ones, ones never
/// ruled, and ones ruled under another `rules_version` fingerprint.
pub async fn sessions_needing_rules(
    pool: &SqlitePool,
    fingerprint: &str,
    limit: u32,
) -> sqlx::Result<Vec<String>> {
    sqlx::query_scalar(
        "SELECT session_id FROM devtime_sessions
         WHERE dirty = 1 OR rules_version IS NULL OR rules_version <> ?
         ORDER BY updated_at DESC, session_id LIMIT ?",
    )
    .bind(fingerprint)
    .bind(i64::from(limit))
    .fetch_all(pool)
    .await
}

/// One rule finding, session-scoped or cross-session. The two version columns are the engine's
/// stamps, carried on the row so a cross finding (written without a session pass) has them too.
#[derive(Debug, Clone, Default, PartialEq, sqlx::FromRow)]
pub struct FindingRow {
    pub finding_key: String,
    pub project_id: String,
    pub session_id: String,
    /// One of [`FINDING_SCOPES`].
    pub scope: String,
    pub rule_id: String,
    pub rule_version: i64,
    /// One of [`LEVELS`].
    pub level: String,
    /// One of [`WASTES`].
    pub waste: String,
    /// One of [`LEVERS`]: the rule's first lever.
    pub lever: String,
    /// One of [`CONFIDENCE`].
    pub confidence: String,
    pub lane: String,
    pub started_at: String,
    pub ended_at: String,
    pub cost_ms: i64,
    pub count: i64,
    /// JSON array; empty is written as `[]`.
    pub attempt_ids: String,
    /// JSON array of the sessions a cross finding spans; empty is written as `[]`.
    pub sessions: String,
    pub rules_version: String,
    pub parser_version: i64,
}

/// The winning annotation of one span.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct SpanMark {
    pub span_id: i64,
    pub waste: Option<String>,
    pub rule_id: Option<String>,
    pub lever: Option<String>,
    pub finding_key: Option<String>,
}

/// One attempt's winning annotation and its three-valued verification result.
#[derive(Debug, Clone, Default, PartialEq, sqlx::FromRow)]
pub struct AttemptMarkRow {
    pub attempt_id: String,
    pub session_id: String,
    pub waste: Option<String>,
    pub rule_id: Option<String>,
    pub lever: Option<String>,
    pub finding_key: Option<String>,
    /// One of [`VERIFIED`].
    pub verified: String,
    /// The rule that set `verified`, when one did.
    pub verified_by: Option<String>,
}

/// One main-lane turn's time, and how much of it a rule explains.
#[derive(Debug, Clone, Default, PartialEq, sqlx::FromRow)]
pub struct TurnStatRow {
    pub session_id: String,
    pub turn_seq: i64,
    pub project_id: String,
    pub turn_class: String,
    pub started_at: String,
    pub calls: i64,
    pub active_ms: i64,
    pub explained_ms: i64,
}

/// Everything one session's rules pass concluded, to be stored.
#[derive(Debug, Clone, Default)]
pub struct RuleWrite {
    pub findings: Vec<FindingRow>,
    pub span_marks: Vec<SpanMark>,
    pub attempt_marks: Vec<AttemptMarkRow>,
    pub turn_stats: Vec<TurnStatRow>,
}

/// Inserts findings, several rows to a statement: the caller's transaction holds the one write
/// connection, so a statement per row would keep every other writer waiting. A key already stored
/// is left as it is.
async fn insert_findings(conn: &mut SqliteConnection, rows: &[FindingRow]) -> sqlx::Result<()> {
    for batch in rows.chunks(SPAN_STMT_ROWS) {
        let mut sql = sqlx::QueryBuilder::<Sqlite>::new(
            "INSERT INTO devtime_findings
                (finding_key, project_id, session_id, scope, rule_id, rule_version, level, waste,
                 lever, confidence, lane, started_at, ended_at, cost_ms, count, attempt_ids,
                 sessions, rules_version, parser_version, run_id, node_id) ",
        );
        sql.push_values(batch, |mut values, row| {
            values
                .push_bind(&row.finding_key)
                .push_bind(&row.project_id)
                .push_bind(&row.session_id)
                .push_bind(&row.scope)
                .push_bind(&row.rule_id)
                .push_bind(row.rule_version)
                .push_bind(&row.level)
                .push_bind(&row.waste)
                .push_bind(&row.lever)
                .push_bind(&row.confidence)
                .push_bind(&row.lane)
                .push_bind(&row.started_at)
                .push_bind(&row.ended_at)
                .push_bind(row.cost_ms)
                .push_bind(row.count)
                .push_bind(json_or_empty(&row.attempt_ids))
                .push_bind(json_or_empty(&row.sessions))
                .push_bind(&row.rules_version)
                .push_bind(row.parser_version);
            // A tree-node session's findings carry its run and node (migration 0305).
            values
                .push("(SELECT run_id FROM devtime_sessions WHERE session_id = ")
                .push_bind_unseparated(&row.session_id)
                .push_unseparated(")");
            values
                .push("(SELECT node_id FROM devtime_sessions WHERE session_id = ")
                .push_bind_unseparated(&row.session_id)
                .push_unseparated(")");
        });
        sql.push(" ON CONFLICT(finding_key) DO NOTHING");
        sql.build().execute(&mut *conn).await?;
    }
    Ok(())
}

/// A span's `(waste, rule_id, lever, finding_key)`.
type Annotation = (
    Option<String>,
    Option<String>,
    Option<String>,
    Option<String>,
);

/// One multi-row statement's worth of difference between the stored rule results and new ones.
enum RuleChange {
    DeleteFindings(Vec<String>),
    /// New and changed findings, with the session's run and node stamps.
    PutFindings(Vec<FindingRow>, Option<i64>, Option<String>),
    /// Spans that take the same annotation (all `None` clears it).
    MarkSpans(Annotation, Vec<i64>),
    DeleteAttemptMarks(Vec<String>),
    PutAttemptMarks(Vec<AttemptMarkRow>),
    DeleteTurnStats(Vec<i64>),
    PutTurnStats(Vec<TurnStatRow>),
}

impl RuleChange {
    fn rows(&self) -> usize {
        match self {
            Self::DeleteFindings(keys) | Self::DeleteAttemptMarks(keys) => keys.len(),
            Self::PutFindings(rows, ..) => rows.len(),
            Self::MarkSpans(_, ids) | Self::DeleteTurnStats(ids) => ids.len(),
            Self::PutAttemptMarks(rows) => rows.len(),
            Self::PutTurnStats(rows) => rows.len(),
        }
    }

    async fn apply(
        &self,
        conn: &mut SqliteConnection,
        session_id: &str,
        fingerprint: &str,
    ) -> sqlx::Result<()> {
        let mut sql = sqlx::QueryBuilder::<Sqlite>::new("");
        match self {
            Self::DeleteFindings(keys) => {
                sql.push("DELETE FROM devtime_findings WHERE session_id = ")
                    .push_bind(session_id)
                    .push(" AND scope = 'session' AND finding_key IN (");
                let mut list = sql.separated(", ");
                for key in keys {
                    list.push_bind(key);
                }
                sql.push(")");
            }
            Self::PutFindings(rows, run_id, node_id) => {
                sql.push(
                    "INSERT INTO devtime_findings
                        (finding_key, project_id, session_id, scope, rule_id, rule_version, level,
                         waste, lever, confidence, lane, started_at, ended_at, cost_ms, count,
                         attempt_ids, sessions, rules_version, parser_version, run_id, node_id) ",
                );
                sql.push_values(rows, |mut values, row| {
                    values
                        .push_bind(&row.finding_key)
                        .push_bind(&row.project_id)
                        .push_bind(&row.session_id)
                        .push_bind(&row.scope)
                        .push_bind(&row.rule_id)
                        .push_bind(row.rule_version)
                        .push_bind(&row.level)
                        .push_bind(&row.waste)
                        .push_bind(&row.lever)
                        .push_bind(&row.confidence)
                        .push_bind(&row.lane)
                        .push_bind(&row.started_at)
                        .push_bind(&row.ended_at)
                        .push_bind(row.cost_ms)
                        .push_bind(row.count)
                        .push_bind(&row.attempt_ids)
                        .push_bind(&row.sessions)
                        .push_bind(&row.rules_version)
                        .push_bind(row.parser_version)
                        .push_bind(*run_id)
                        .push_bind(node_id);
                });
                // A key held by another session or scope is left as it is.
                sql.push(
                    " ON CONFLICT(finding_key) DO UPDATE SET
                        project_id = excluded.project_id, rule_id = excluded.rule_id,
                        rule_version = excluded.rule_version, level = excluded.level,
                        waste = excluded.waste, lever = excluded.lever,
                        confidence = excluded.confidence, lane = excluded.lane,
                        started_at = excluded.started_at, ended_at = excluded.ended_at,
                        cost_ms = excluded.cost_ms, count = excluded.count,
                        attempt_ids = excluded.attempt_ids, sessions = excluded.sessions,
                        rules_version = excluded.rules_version,
                        parser_version = excluded.parser_version,
                        run_id = excluded.run_id, node_id = excluded.node_id
                      WHERE devtime_findings.session_id = excluded.session_id
                        AND devtime_findings.scope = excluded.scope",
                );
            }
            Self::MarkSpans((waste, rule_id, lever, finding_key), ids) => {
                sql.push("UPDATE devtime_spans SET waste = ")
                    .push_bind(waste)
                    .push(", rule_id = ")
                    .push_bind(rule_id)
                    .push(", lever = ")
                    .push_bind(lever)
                    .push(", finding_key = ")
                    .push_bind(finding_key)
                    .push(" WHERE session_id = ")
                    .push_bind(session_id)
                    .push(" AND id IN (");
                let mut list = sql.separated(", ");
                for id in ids {
                    list.push_bind(*id);
                }
                sql.push(")");
            }
            Self::DeleteAttemptMarks(attempts) => {
                sql.push("DELETE FROM devtime_attempt_marks WHERE session_id = ")
                    .push_bind(session_id)
                    .push(" AND attempt_id IN (");
                let mut list = sql.separated(", ");
                for attempt in attempts {
                    list.push_bind(attempt);
                }
                sql.push(")");
            }
            Self::PutAttemptMarks(rows) => {
                sql.push(
                    "INSERT OR REPLACE INTO devtime_attempt_marks
                        (attempt_id, session_id, waste, rule_id, lever, finding_key, verified,
                         verified_by, rules_version) ",
                );
                sql.push_values(rows, |mut values, mark| {
                    values
                        .push_bind(&mark.attempt_id)
                        .push_bind(&mark.session_id)
                        .push_bind(&mark.waste)
                        .push_bind(&mark.rule_id)
                        .push_bind(&mark.lever)
                        .push_bind(&mark.finding_key)
                        .push_bind(&mark.verified)
                        .push_bind(&mark.verified_by)
                        .push_bind(fingerprint);
                });
            }
            Self::DeleteTurnStats(turns) => {
                sql.push("DELETE FROM devtime_turn_stats WHERE session_id = ")
                    .push_bind(session_id)
                    .push(" AND turn_seq IN (");
                let mut list = sql.separated(", ");
                for turn in turns {
                    list.push_bind(*turn);
                }
                sql.push(")");
            }
            Self::PutTurnStats(rows) => {
                sql.push(
                    "INSERT OR REPLACE INTO devtime_turn_stats
                        (session_id, turn_seq, project_id, turn_class, started_at, calls,
                         active_ms, explained_ms, rules_version) ",
                );
                sql.push_values(rows, |mut values, stat| {
                    values
                        .push_bind(&stat.session_id)
                        .push_bind(stat.turn_seq)
                        .push_bind(&stat.project_id)
                        .push_bind(&stat.turn_class)
                        .push_bind(&stat.started_at)
                        .push_bind(stat.calls)
                        .push_bind(stat.active_ms)
                        .push_bind(stat.explained_ms)
                        .push_bind(fingerprint);
                });
            }
        }
        sql.build().execute(conn).await?;
        Ok(())
    }
}

/// `items` cut into statements of at most [`SPAN_STMT_ROWS`].
fn statements<T: Clone>(items: &[T]) -> impl Iterator<Item = Vec<T>> + '_ {
    items.chunks(SPAN_STMT_ROWS).map(<[T]>::to_vec)
}

/// Reads what is stored for the session, outside any write transaction, and returns what has to
/// change for it to equal `write` stamped with `fingerprint`.
async fn rule_changes(
    pool: &SqlitePool,
    session_id: &str,
    write: &RuleWrite,
    fingerprint: &str,
) -> sqlx::Result<Vec<RuleChange>> {
    let mut changes = Vec::new();

    // Findings, by `finding_key`.
    let (run_id, node_id): (Option<i64>, Option<String>) =
        sqlx::query_as("SELECT run_id, node_id FROM devtime_sessions WHERE session_id = ?")
            .bind(session_id)
            .fetch_optional(pool)
            .await?
            .unwrap_or_default();
    let stored = sqlx::query(
        "SELECT finding_key, project_id, session_id, scope, rule_id, rule_version, level, waste,
                lever, confidence, lane, started_at, ended_at, cost_ms, count, attempt_ids, sessions,
                rules_version, parser_version, run_id, node_id
         FROM devtime_findings WHERE session_id = ? AND scope = 'session'",
    )
    .bind(session_id)
    .fetch_all(pool)
    .await?;
    let mut current = HashMap::new();
    for row in &stored {
        let finding = FindingRow::from_row(row)?;
        let stamps: (Option<i64>, Option<String>) =
            (row.try_get("run_id")?, row.try_get("node_id")?);
        current.insert(finding.finding_key.clone(), (finding, stamps));
    }
    let stamps = (run_id, node_id.clone());
    let mut seen = HashSet::new();
    let mut put = Vec::new();
    for finding in &write.findings {
        // The first of two findings with one key is the one stored.
        if !seen.insert(finding.finding_key.as_str()) {
            continue;
        }
        let mut want = finding.clone();
        want.attempt_ids = json_or_empty(&finding.attempt_ids).to_owned();
        want.sessions = json_or_empty(&finding.sessions).to_owned();
        match current.remove(&want.finding_key) {
            Some((have, have_stamps)) if have == want && have_stamps == stamps => {}
            _ => put.push(want),
        }
    }
    let gone: Vec<String> = current.into_keys().collect();
    changes.extend(statements(&gone).map(RuleChange::DeleteFindings));
    changes.extend(
        statements(&put).map(|rows| RuleChange::PutFindings(rows, run_id, node_id.clone())),
    );

    // Span annotations, by span id. Only annotated spans are read: a session holds tens of
    // thousands of spans and the rules mark a few.
    type AnnotatedSpan = (
        i64,
        Option<String>,
        Option<String>,
        Option<String>,
        Option<String>,
    );
    let annotated: Vec<AnnotatedSpan> = sqlx::query_as(
        "SELECT id, waste, rule_id, lever, finding_key FROM devtime_spans
             WHERE session_id = ?
               AND (waste IS NOT NULL OR rule_id IS NOT NULL OR lever IS NOT NULL
                    OR finding_key IS NOT NULL)",
    )
    .bind(session_id)
    .fetch_all(pool)
    .await?;
    let mut current: HashMap<i64, Annotation> = annotated
        .into_iter()
        .map(|(id, waste, rule_id, lever, finding_key)| (id, (waste, rule_id, lever, finding_key)))
        .collect();
    let mut marks: BTreeMap<Annotation, Vec<i64>> = BTreeMap::new();
    for mark in &write.span_marks {
        let want: Annotation = (
            mark.waste.clone(),
            mark.rule_id.clone(),
            mark.lever.clone(),
            mark.finding_key.clone(),
        );
        let unchanged = match current.remove(&mark.span_id) {
            Some(have) => have == want,
            None => want == Annotation::default(),
        };
        if !unchanged {
            marks.entry(want).or_default().push(mark.span_id);
        }
    }
    // What is left was annotated before and is not marked now.
    marks
        .entry(Annotation::default())
        .or_default()
        .extend(current.into_keys());
    for (annotation, ids) in &marks {
        changes.extend(statements(ids).map(|ids| RuleChange::MarkSpans(annotation.clone(), ids)));
    }

    // Attempt marks, by attempt id.
    let stored = sqlx::query(
        "SELECT attempt_id, session_id, waste, rule_id, lever, finding_key, verified, verified_by,
                rules_version
         FROM devtime_attempt_marks WHERE session_id = ?",
    )
    .bind(session_id)
    .fetch_all(pool)
    .await?;
    let mut current = HashMap::new();
    for row in &stored {
        let mark = AttemptMarkRow::from_row(row)?;
        let version: String = row.try_get("rules_version")?;
        current.insert(mark.attempt_id.clone(), (mark, version));
    }
    let wanted: BTreeMap<&str, &AttemptMarkRow> = write
        .attempt_marks
        .iter()
        .map(|mark| (mark.attempt_id.as_str(), mark))
        .collect();
    let mut put = Vec::new();
    for (attempt_id, want) in wanted {
        match current.remove(attempt_id) {
            Some((have, version)) if have == *want && version == fingerprint => {}
            _ => put.push(want.clone()),
        }
    }
    let gone: Vec<String> = current.into_keys().collect();
    changes.extend(statements(&gone).map(RuleChange::DeleteAttemptMarks));
    changes.extend(statements(&put).map(RuleChange::PutAttemptMarks));

    // Turn stats, by turn.
    let stored = sqlx::query(
        "SELECT session_id, turn_seq, project_id, turn_class, started_at, calls, active_ms,
                explained_ms, rules_version
         FROM devtime_turn_stats WHERE session_id = ?",
    )
    .bind(session_id)
    .fetch_all(pool)
    .await?;
    let mut current = HashMap::new();
    for row in &stored {
        let stat = TurnStatRow::from_row(row)?;
        let version: String = row.try_get("rules_version")?;
        current.insert(stat.turn_seq, (stat, version));
    }
    let wanted: BTreeMap<i64, &TurnStatRow> = write
        .turn_stats
        .iter()
        .map(|stat| (stat.turn_seq, stat))
        .collect();
    let mut put = Vec::new();
    for (turn_seq, want) in wanted {
        match current.remove(&turn_seq) {
            Some((have, version)) if have == *want && version == fingerprint => {}
            _ => put.push(want.clone()),
        }
    }
    let gone: Vec<i64> = current.into_keys().collect();
    changes.extend(statements(&gone).map(RuleChange::DeleteTurnStats));
    changes.extend(statements(&put).map(RuleChange::PutTurnStats));

    Ok(changes)
}

/// Makes what is stored about one session equal what the rules concluded: its session-scoped
/// findings, the annotations on its spans, its attempt marks and its turn stats. Only the
/// difference is written, and it is computed before the write lock is taken. Then stamps the session
/// with `fingerprint` and clears `dirty`, but only if `updated_at` is still what `head` read: rows
/// ingested while the rules ran leave it dirty, so the next cycle runs again. A result equal to the
/// stored one, on a session already clean under `fingerprint`, writes nothing.
///
/// The difference is applied in transactions of at most [`SPAN_TX_ROWS`] rows each, the stamp in the
/// last one. A difference that needs several marks the session dirty in the first, so one
/// interrupted half way is run again. The ingest cycle's task is the only writer of these rows
/// besides retention's deletes, so what was read does not move under the diff.
pub async fn write_rule_results(
    pool: &SqlitePool,
    head: &SessionHead,
    write: &RuleWrite,
    fingerprint: &str,
) -> sqlx::Result<()> {
    let changes = rule_changes(pool, &head.session_id, write, fingerprint).await?;
    if changes.is_empty() && head.dirty == 0 && head.rules_version.as_deref() == Some(fingerprint) {
        return Ok(());
    }
    let mut batches: Vec<Vec<RuleChange>> = vec![Vec::new()];
    let mut rows = 0;
    for change in changes {
        if rows > 0 && rows + change.rows() > SPAN_TX_ROWS {
            batches.push(Vec::new());
            rows = 0;
        }
        rows += change.rows();
        if let Some(batch) = batches.last_mut() {
            batch.push(change);
        }
    }
    let last = batches.len() - 1;
    for (n, batch) in batches.iter().enumerate() {
        let mut tx = super::begin_chunk(pool).await?;
        if n == 0 && last > 0 && head.dirty == 0 {
            sqlx::query("UPDATE devtime_sessions SET dirty = 1 WHERE session_id = ?")
                .bind(&head.session_id)
                .execute(&mut *tx)
                .await?;
        }
        for change in batch {
            change.apply(&mut tx, &head.session_id, fingerprint).await?;
        }
        if n == last {
            sqlx::query(
                "UPDATE devtime_sessions SET rules_version = ?, rules_at = ?,
                    dirty = CASE WHEN updated_at = ? THEN 0 ELSE dirty END
                 WHERE session_id = ?",
            )
            .bind(fingerprint)
            .bind(now())
            .bind(&head.updated_at)
            .bind(&head.session_id)
            .execute(&mut *tx)
            .await?;
        }
        tx.commit().await?;
    }
    Ok(())
}

/// Replaces a project's cross-session findings for the given rules. Session-scoped findings and
/// other rules' cross findings are untouched.
pub async fn replace_cross_findings(
    pool: &SqlitePool,
    project_id: &str,
    rule_ids: &[&str],
    rows: &[FindingRow],
) -> sqlx::Result<()> {
    let mut tx = super::begin_chunk(pool).await?;
    for rule_id in rule_ids {
        sqlx::query(
            "DELETE FROM devtime_findings WHERE project_id = ? AND scope = 'cross' AND rule_id = ?",
        )
        .bind(project_id)
        .bind(*rule_id)
        .execute(&mut *tx)
        .await?;
    }
    insert_findings(&mut tx, rows).await?;
    tx.commit().await
}

/// What the cross-session rules (F) read of one attempt.
#[derive(Debug, Clone, Default, PartialEq, sqlx::FromRow)]
pub struct CrossAttempt {
    pub session_id: String,
    pub started_at: String,
    pub ended_at: Option<String>,
    pub tool_name: String,
    pub cmd_program: Option<String>,
    pub cmd_hash: Option<String>,
    pub outcome: String,
    pub error_class: Option<String>,
    /// A JSON array of `{path, offset}`.
    pub reads: String,
}

/// The main-lane attempts of a project's sessions since `since` (a UTC timestamp), in session and
/// time order.
pub async fn cross_session_rows(
    pool: &SqlitePool,
    project_id: &str,
    since: &str,
) -> sqlx::Result<Vec<CrossAttempt>> {
    sqlx::query_as::<_, CrossAttempt>(
        "SELECT a.session_id, a.started_at, a.ended_at, a.tool_name, a.cmd_program, a.cmd_hash,
                a.outcome, a.error_class, a.reads
         FROM devtime_attempts a
         JOIN devtime_sessions s ON s.session_id = a.session_id
         WHERE s.project_id = ? AND a.lane = 'main' AND a.started_at >= ?
         ORDER BY a.session_id, a.started_at, a.attempt_id",
    )
    .bind(project_id)
    .bind(since)
    .fetch_all(pool)
    .await
}

pub async fn finding_by_key(pool: &SqlitePool, key: &str) -> sqlx::Result<Option<FindingRow>> {
    sqlx::query_as::<_, FindingRow>(
        "SELECT finding_key, project_id, session_id, scope, rule_id, rule_version, level, waste,
                lever, confidence, lane, started_at, ended_at, cost_ms, count, attempt_ids, sessions,
                rules_version, parser_version
         FROM devtime_findings WHERE finding_key = ?",
    )
    .bind(key)
    .fetch_optional(pool)
    .await
}

/// The owner's standing mark on one finding.
#[derive(Debug, Clone, Default, PartialEq, sqlx::FromRow)]
pub struct FeedbackRow {
    pub finding_key: String,
    pub rule_id: String,
    pub session_id: Option<String>,
    /// One of [`FEEDBACK_VERDICTS`].
    pub verdict: String,
    /// One of [`FEEDBACK_CAUSES`] or [`LEVERS`].
    pub cause: Option<String>,
    pub rule_version: Option<i64>,
    /// Empty on write means now.
    pub marked_at: String,
}

/// One standing mark per finding: marking again replaces the earlier mark.
pub async fn upsert_feedback(pool: &SqlitePool, row: &FeedbackRow) -> sqlx::Result<()> {
    let marked_at = if row.marked_at.is_empty() {
        now()
    } else {
        row.marked_at.clone()
    };
    sqlx::query(
        "INSERT INTO devtime_feedback
            (finding_key, rule_id, session_id, verdict, cause, rule_version, marked_at)
         VALUES (?, ?, ?, ?, ?, ?, ?)
         ON CONFLICT(finding_key) DO UPDATE SET
            rule_id = excluded.rule_id, session_id = excluded.session_id,
            verdict = excluded.verdict, cause = excluded.cause,
            rule_version = excluded.rule_version, marked_at = excluded.marked_at",
    )
    .bind(&row.finding_key)
    .bind(&row.rule_id)
    .bind(&row.session_id)
    .bind(&row.verdict)
    .bind(&row.cause)
    .bind(row.rule_version)
    .bind(marked_at)
    .execute(pool)
    .await?;
    Ok(())
}

/// How many current findings of a rule exist and how many of them the owner has judged.
#[derive(Debug, Clone, Default, PartialEq, sqlx::FromRow)]
pub struct RuleCaseCounts {
    pub rule_id: String,
    /// Findings whose confidence is `exact`.
    pub exact: i64,
    /// Findings that are not `exact` but carry a mark.
    pub inferred_marked: i64,
    /// Findings marked `not_rework`.
    pub not_rework: i64,
    pub total: i64,
}

/// The whole-history computation: the answer until the counters are seeded, and their reference.
const RULE_CASES_FULL: &str = "SELECT f.rule_id AS rule_id,
        COALESCE(SUM(CASE WHEN f.confidence = 'exact' THEN 1 ELSE 0 END), 0) AS exact,
        COALESCE(SUM(CASE WHEN f.confidence <> 'exact' AND b.finding_key IS NOT NULL
                          THEN 1 ELSE 0 END), 0) AS inferred_marked,
        COALESCE(SUM(CASE WHEN b.verdict = 'not_rework' THEN 1 ELSE 0 END), 0) AS not_rework,
        COUNT(*) AS total
    FROM devtime_findings f
    LEFT JOIN devtime_feedback b ON b.finding_key = f.finding_key
    WHERE (?1 IS NULL OR f.started_at >= ?1)
    GROUP BY f.rule_id
    ORDER BY f.rule_id";

/// The days after `?1`'s day come from `devtime_rule_case_days`; `?1`'s own day, only partly inside
/// the window, is read from the findings. `?1 = ''` is no window. A `?1` shorter than a day has no
/// partial day, so its range is empty.
const RULE_CASES_COUNTED: &str = "SELECT rule_id, SUM(exact) AS exact,
        SUM(inferred_marked) AS inferred_marked, SUM(not_rework) AS not_rework, SUM(total) AS total
    FROM (
        SELECT rule_id, exact, inferred_marked, not_rework, total
        FROM devtime_rule_case_days
        WHERE day > substr(?1, 1, 10)
        UNION ALL
        SELECT f.rule_id, f.confidence = 'exact',
               f.confidence <> 'exact' AND b.finding_key IS NOT NULL,
               b.verdict IS 'not_rework', 1
        FROM devtime_findings f
        LEFT JOIN devtime_feedback b ON b.finding_key = f.finding_key
        WHERE f.started_at >= ?1
          AND f.started_at < CASE WHEN length(?1) >= 10
                                  THEN substr(?1, 1, 10) || char(1114111) ELSE ?1 END
    )
    GROUP BY rule_id
    HAVING SUM(total) > 0
    ORDER BY rule_id";

const RULE_CASES_SEEDED: &str =
    "SELECT 1 FROM devtime_rule_case_seed WHERE id = 1 AND seeded_at IS NOT NULL";

/// The first day after `?1` (`''` = from the start) that has a finding.
const RULE_CASES_NEXT_DAY: &str = "SELECT substr(started_at, 1, 10) FROM devtime_findings
    WHERE started_at >= CASE WHEN ?1 = '' THEN '' ELSE ?1 || char(1114111) END
    ORDER BY started_at
    LIMIT 1";

/// Drops what the triggers alone counted for the days after `?1` up to `?2`, before they are refilled.
const RULE_CASES_CLEAR_DAYS: &str =
    "DELETE FROM devtime_rule_case_days WHERE day > ?1 AND day <= ?2";

const RULE_CASES_FILL_DAY: &str = "INSERT INTO devtime_rule_case_days
        (day, rule_id, total, exact, inferred_marked, not_rework)
    SELECT ?1, f.rule_id, COUNT(*), SUM(f.confidence = 'exact'),
           SUM(f.confidence <> 'exact' AND b.finding_key IS NOT NULL),
           SUM(b.verdict IS 'not_rework')
    FROM devtime_findings f
    LEFT JOIN devtime_feedback b ON b.finding_key = f.finding_key
    WHERE f.started_at >= ?1 AND f.started_at < ?1 || char(1114111)
    GROUP BY f.rule_id";

/// Per rule, over the findings that exist now: a mark whose finding was recomputed away is kept in
/// `devtime_feedback` for history but is no longer a case, so the join runs from the findings.
///
/// Reads the counters that the triggers of migration `devtime_rule_case_days` maintain, plus the
/// one day `since` cuts; before the seed backfill is done, it computes over the whole history.
pub async fn rule_case_counts(
    pool: &SqlitePool,
    since: Option<&str>,
) -> sqlx::Result<Vec<RuleCaseCounts>> {
    let seeded = sqlx::query(RULE_CASES_SEEDED)
        .fetch_optional(pool)
        .await?
        .is_some();
    let query = if seeded {
        sqlx::query_as::<_, RuleCaseCounts>(RULE_CASES_COUNTED).bind(since.unwrap_or(""))
    } else {
        sqlx::query_as::<_, RuleCaseCounts>(RULE_CASES_FULL).bind(since)
    };
    query.fetch_all(pool).await
}

/// Registers the seed of `devtime_rule_case_days` with the background backfill runner.
pub fn register_rule_case_backfill() {
    crate::backfill::register("devtime_rule_case_days_seed", |pool| async move {
        seed_rule_case_days(&pool).await
    });
}

/// One batch of the seed: fills the counters of one day, in one write transaction with the progress
/// it records. `Ok(0)` once every day is filled.
async fn seed_rule_case_days(pool: &SqlitePool) -> sqlx::Result<u64> {
    let mut tx = crate::storage::begin_write(pool).await?;
    sqlx::query(
        "INSERT INTO devtime_rule_case_seed (id, next_after) VALUES (1, '')
         ON CONFLICT (id) DO NOTHING",
    )
    .execute(&mut *tx)
    .await?;
    let (after, seeded_at): (String, Option<String>) =
        sqlx::query_as("SELECT next_after, seeded_at FROM devtime_rule_case_seed WHERE id = 1")
            .fetch_one(&mut *tx)
            .await?;
    if seeded_at.is_some() {
        return Ok(0);
    }
    let day: Option<String> = sqlx::query_scalar(RULE_CASES_NEXT_DAY)
        .bind(&after)
        .fetch_optional(&mut *tx)
        .await?;
    match day {
        Some(day) => {
            sqlx::query(RULE_CASES_CLEAR_DAYS)
                .bind(&after)
                .bind(&day)
                .execute(&mut *tx)
                .await?;
            sqlx::query(RULE_CASES_FILL_DAY)
                .bind(&day)
                .execute(&mut *tx)
                .await?;
            sqlx::query("UPDATE devtime_rule_case_seed SET next_after = ? WHERE id = 1")
                .bind(&day)
                .execute(&mut *tx)
                .await?;
        }
        None => {
            sqlx::query("DELETE FROM devtime_rule_case_days WHERE day > ?")
                .bind(&after)
                .execute(&mut *tx)
                .await?;
            sqlx::query("UPDATE devtime_rule_case_seed SET seeded_at = ? WHERE id = 1")
                .bind(now())
                .execute(&mut *tx)
                .await?;
        }
    }
    tx.commit().await?;
    Ok(1)
}

/// How many sessions fired each rule, out of the sessions that have at least one attempt (a session
/// with none could not have fired anything, so it is not the denominator). Cross findings belong to
/// no single session's run and are left out.
#[cfg_attr(not(test), allow(dead_code))] // SP4's endpoint is the reader
pub async fn rule_base_rates(
    pool: &SqlitePool,
    project_id: Option<&str>,
    since: Option<&str>,
) -> sqlx::Result<(i64, Vec<(String, i64)>)> {
    let with_tools: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM devtime_sessions s
         WHERE EXISTS (SELECT 1 FROM devtime_attempts a WHERE a.session_id = s.session_id)
           AND (? IS NULL OR s.project_id = ?)
           AND (? IS NULL OR s.started_at >= ?)",
    )
    .bind(project_id)
    .bind(project_id)
    .bind(since)
    .bind(since)
    .fetch_one(pool)
    .await?;
    let fired: Vec<(String, i64)> = sqlx::query_as(
        "SELECT f.rule_id, COUNT(DISTINCT f.session_id)
         FROM devtime_findings f
         JOIN devtime_sessions s ON s.session_id = f.session_id
         WHERE f.scope = 'session'
           AND EXISTS (SELECT 1 FROM devtime_attempts a WHERE a.session_id = s.session_id)
           AND (? IS NULL OR s.project_id = ?)
           AND (? IS NULL OR s.started_at >= ?)
         GROUP BY f.rule_id
         ORDER BY f.rule_id",
    )
    .bind(project_id)
    .bind(project_id)
    .bind(since)
    .bind(since)
    .fetch_all(pool)
    .await?;
    Ok((with_tools, fired))
}

/// Stored per-turn stats, for the unexplained listing.
#[cfg_attr(not(test), allow(dead_code))] // SP4's endpoint is the reader
pub async fn turn_stats_rows(
    pool: &SqlitePool,
    project_id: Option<&str>,
    since: Option<&str>,
) -> sqlx::Result<Vec<TurnStatRow>> {
    sqlx::query_as::<_, TurnStatRow>(
        "SELECT session_id, turn_seq, project_id, turn_class, started_at, calls, active_ms,
                explained_ms
         FROM devtime_turn_stats
         WHERE (? IS NULL OR project_id = ?) AND (? IS NULL OR started_at >= ?)
         ORDER BY session_id, turn_seq",
    )
    .bind(project_id)
    .bind(project_id)
    .bind(since)
    .bind(since)
    .fetch_all(pool)
    .await
}

#[cfg(test)]
mod rule_case_tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicU64, Ordering};

    use sqlx::{Connection, Row, SqlitePool};

    use super::*;

    const INSERT: &str = "INSERT INTO devtime_findings (finding_key, project_id, session_id,
        scope, rule_id, rule_version, level, waste, lever, confidence, lane, started_at, ended_at,
        cost_ms, rules_version, parser_version)
        VALUES (?1, 'p1', 's1', 'session', ?2, 1, 'l', 'w', 'v', ?3, 'main', ?4, ?4, 0, 'r', 1)";
    const REPLACE: &str = "INSERT OR REPLACE INTO devtime_findings (finding_key, project_id,
        session_id, scope, rule_id, rule_version, level, waste, lever, confidence, lane,
        started_at, ended_at, cost_ms, rules_version, parser_version)
        VALUES (?1, 'p1', 's1', 'session', ?2, 1, 'l', 'w', 'v', ?3, 'main', ?4, ?4, 0, 'r', 1)";
    const UPSERT: &str = "INSERT INTO devtime_findings (finding_key, project_id, session_id,
        scope, rule_id, rule_version, level, waste, lever, confidence, lane, started_at, ended_at,
        cost_ms, rules_version, parser_version)
        VALUES (?1, 'p1', 's1', 'session', ?2, 1, 'l', 'w', 'v', ?3, 'main', ?4, ?4, 0, 'r', 1)
        ON CONFLICT (finding_key) DO UPDATE SET rule_id = excluded.rule_id,
            confidence = excluded.confidence, started_at = excluded.started_at";
    const UPSERT_NOTHING: &str = "INSERT INTO devtime_findings (finding_key, project_id,
        session_id, scope, rule_id, rule_version, level, waste, lever, confidence, lane,
        started_at, ended_at, cost_ms, rules_version, parser_version)
        VALUES (?1, 'p1', 's1', 'session', ?2, 1, 'l', 'w', 'v', ?3, 'main', ?4, ?4, 0, 'r', 1)
        ON CONFLICT (finding_key) DO NOTHING";
    const MARK: &str = "INSERT INTO devtime_feedback (finding_key, rule_id, verdict, marked_at)
        VALUES (?1, 'A1', ?2, '2026-01-01T00:00:00.000Z')
        ON CONFLICT (finding_key) DO UPDATE SET verdict = excluded.verdict";

    const SINCES: [Option<&str>; 9] = [
        None,
        Some(""),
        Some("2026-03-01"),
        Some("2026-03-02"),
        Some("2026-03-02T10:00:00.000Z"),
        Some("2026-03-02T10:00:00.001Z"),
        Some("2026-03-02T23:59:59.999Z"),
        Some("2026"),
        Some("2999"),
    ];

    async fn run(pool: &SqlitePool, sql: &'static str, binds: &[&str]) {
        let mut query = sqlx::query(sql);
        for bind in binds {
            query = query.bind(bind.to_string());
        }
        query.execute(pool).await.unwrap();
    }

    async fn seed_all(pool: &SqlitePool) {
        while seed_rule_case_days(pool).await.unwrap() > 0 {}
    }

    async fn full(pool: &SqlitePool, since: Option<&str>) -> Vec<RuleCaseCounts> {
        sqlx::query_as(RULE_CASES_FULL)
            .bind(since)
            .fetch_all(pool)
            .await
            .unwrap()
    }

    type Bucket = (String, String, i64, i64, i64, i64);

    /// The counters are exactly the fold of the two tables, and every answer matches.
    async fn assert_exact(pool: &SqlitePool, step: &str) {
        let kept: Vec<Bucket> = sqlx::query_as(
            "SELECT day, rule_id, total, exact, inferred_marked, not_rework
             FROM devtime_rule_case_days ORDER BY day, rule_id",
        )
        .fetch_all(pool)
        .await
        .unwrap();
        let folded: Vec<Bucket> = sqlx::query_as(
            "SELECT substr(f.started_at, 1, 10) AS day, f.rule_id, COUNT(*),
                    SUM(f.confidence = 'exact'),
                    SUM(f.confidence <> 'exact' AND b.finding_key IS NOT NULL),
                    SUM(b.verdict IS 'not_rework')
             FROM devtime_findings f
             LEFT JOIN devtime_feedback b ON b.finding_key = f.finding_key
             GROUP BY day, f.rule_id ORDER BY day, f.rule_id",
        )
        .fetch_all(pool)
        .await
        .unwrap();
        assert_eq!(kept, folded, "counters after: {step}");
        for since in SINCES {
            assert_eq!(
                rule_case_counts(pool, since).await.unwrap(),
                full(pool, since).await,
                "since {since:?} after: {step}"
            );
        }
    }

    #[tokio::test]
    async fn triggers_keep_the_counters_exact_on_every_write_path() {
        let pool = crate::testdb::fresh_pool().await;
        seed_all(&pool).await;
        let d1 = "2026-03-01T09:00:00.000Z";
        let d2 = "2026-03-02T10:00:00.000Z";
        let d3 = "2026-03-03T11:00:00.000Z";
        let steps: [(&str, &'static str, Vec<&str>); 20] = [
            ("insert exact", INSERT, vec!["k1", "A1", "exact", d1]),
            ("mark after finding", MARK, vec!["k1", "not_rework"]),
            ("insert inferred", INSERT, vec!["k2", "A1", "inferred", d2]),
            ("mark inferred", MARK, vec!["k2", "rework"]),
            ("mark before finding", MARK, vec!["k9", "not_rework"]),
            (
                "finding after mark",
                INSERT,
                vec!["k9", "B2", "inferred", d2],
            ),
            ("finding upsert", UPSERT, vec!["k2", "B2", "exact", d3]),
            (
                "upsert that does nothing",
                UPSERT_NOTHING,
                vec!["k1", "B2", "inferred", d3],
            ),
            ("insert after it", INSERT, vec!["k3", "A1", "inferred", d1]),
            (
                "confidence update",
                "UPDATE devtime_findings SET confidence = 'inferred' WHERE finding_key = ?1",
                vec!["k2"],
            ),
            ("mark upsert", MARK, vec!["k2", "not_rework"]),
            (
                "mark update",
                "UPDATE devtime_feedback SET verdict = 'rework' WHERE finding_key = ?1",
                vec!["k9"],
            ),
            ("finding replace", REPLACE, vec!["k1", "B2", "inferred", d3]),
            (
                "mark replace",
                "INSERT OR REPLACE INTO devtime_feedback
                    (finding_key, rule_id, verdict, marked_at) VALUES (?1, 'A1', ?2, '')",
                vec!["k9", "not_rework"],
            ),
            (
                "mark moves to another finding",
                "UPDATE devtime_feedback SET finding_key = ?2 WHERE finding_key = ?1",
                vec!["k1", "k3"],
            ),
            (
                "finding key changes",
                "UPDATE devtime_findings SET finding_key = ?2 WHERE finding_key = ?1",
                vec!["k3", "k4"],
            ),
            (
                "mark delete",
                "DELETE FROM devtime_feedback WHERE finding_key = ?1",
                vec!["k2"],
            ),
            (
                "finding delete",
                "DELETE FROM devtime_findings WHERE finding_key = ?1",
                vec!["k9"],
            ),
            ("finding returns", INSERT, vec!["k9", "B2", "inferred", d1]),
            (
                "delete all findings",
                "DELETE FROM devtime_findings",
                vec![],
            ),
        ];
        for (step, sql, binds) in steps {
            run(&pool, sql, &binds).await;
            assert_exact(&pool, step).await;
        }
    }

    #[tokio::test]
    async fn replace_with_recursive_triggers_is_not_counted_twice() {
        let pool = crate::testdb::fresh_pool().await;
        seed_all(&pool).await;
        run(
            &pool,
            INSERT,
            &["k1", "A1", "exact", "2026-03-01T09:00:00.000Z"],
        )
        .await;
        run(&pool, MARK, &["k1", "not_rework"]).await;
        let mut conn = pool.acquire().await.unwrap();
        sqlx::query("PRAGMA recursive_triggers = ON")
            .execute(&mut *conn)
            .await
            .unwrap();
        sqlx::query(REPLACE)
            .bind("k1")
            .bind("B2")
            .bind("inferred")
            .bind("2026-03-02T10:00:00.000Z")
            .execute(&mut *conn)
            .await
            .unwrap();
        sqlx::query("PRAGMA recursive_triggers = OFF")
            .execute(&mut *conn)
            .await
            .unwrap();
        drop(conn);
        assert_exact(&pool, "recursive replace").await;
    }

    #[tokio::test]
    async fn the_seed_answers_like_the_full_computation_with_writes_between_batches() {
        let pool = crate::testdb::fresh_pool().await;
        for (key, confidence, at) in [
            ("a", "exact", "2026-03-01T09:00:00.000Z"),
            ("b", "inferred", "2026-03-02T09:59:59.999Z"),
            ("c", "inferred", "2026-03-02T10:00:00.000Z"),
            ("d", "exact", "2026-03-03T00:00:00.000Z"),
        ] {
            run(&pool, INSERT, &[key, "A1", confidence, at]).await;
        }
        run(&pool, MARK, &["c", "not_rework"]).await;
        // As if these rows were older than the triggers.
        run(&pool, "DELETE FROM devtime_rule_case_days", &[]).await;
        let unseeded = rule_case_counts(&pool, None).await.unwrap();
        assert_eq!(unseeded[0].total, 4);

        assert_eq!(seed_rule_case_days(&pool).await.unwrap(), 1);
        // One day done, two to go: a write on each side of the cursor.
        run(
            &pool,
            INSERT,
            &["e", "B2", "inferred", "2026-03-01T12:00:00.000Z"],
        )
        .await;
        run(
            &pool,
            INSERT,
            &["f", "B2", "exact", "2026-03-03T12:00:00.000Z"],
        )
        .await;
        run(
            &pool,
            "DELETE FROM devtime_findings WHERE finding_key = ?1",
            &["d"],
        )
        .await;
        assert_eq!(
            rule_case_counts(&pool, None).await.unwrap(),
            full(&pool, None).await
        );
        seed_all(&pool).await;

        assert_eq!(seed_rule_case_days(&pool).await.unwrap(), 0);
        let marker = sqlx::query(RULE_CASES_SEEDED)
            .fetch_optional(&pool)
            .await
            .unwrap();
        assert!(marker.is_some());
        assert_exact(&pool, "seed").await;
    }

    #[tokio::test]
    async fn no_counted_statement_scans_a_history_table() {
        let pool = crate::testdb::fresh_pool().await;
        for sql in [
            RULE_CASES_SEEDED,
            RULE_CASES_COUNTED,
            RULE_CASES_NEXT_DAY,
            RULE_CASES_CLEAR_DAYS,
            RULE_CASES_FILL_DAY,
        ] {
            let explain = sqlx::AssertSqlSafe(format!("EXPLAIN QUERY PLAN {sql}"));
            let plan: Vec<String> = sqlx::query(explain)
                .fetch_all(&pool)
                .await
                .unwrap()
                .iter()
                .map(|row| row.get("detail"))
                .collect();
            for line in &plan {
                for table in [
                    "f",
                    "b",
                    "devtime_findings",
                    "devtime_feedback",
                    "devtime_rule_case_days",
                ] {
                    assert!(
                        !format!("{line} ").starts_with(&format!("SCAN {table} ")),
                        "{sql}\n{plan:#?}"
                    );
                }
            }
        }
    }

    /// The virtual machine instructions one statement takes, its changes rolled back.
    async fn vm_steps(pool: &SqlitePool, sql: &'static str, binds: &[&str]) -> u64 {
        let mut conn = pool.acquire().await.unwrap();
        let steps = Arc::new(AtomicU64::new(0));
        let counter = steps.clone();
        conn.lock_handle()
            .await
            .unwrap()
            .set_progress_handler(1, move || {
                counter.fetch_add(1, Ordering::Relaxed);
                true
            });
        let mut tx = conn.begin().await.unwrap();
        let mut query = sqlx::query(sql);
        for bind in binds {
            query = query.bind(bind.to_string());
        }
        query.fetch_all(&mut *tx).await.unwrap();
        tx.rollback().await.unwrap();
        conn.lock_handle()
            .await
            .unwrap()
            .set_progress_handler(0, || true);
        steps.load(Ordering::Relaxed)
    }

    /// `rows` marked findings spread over ten days of history, keys starting at `from`.
    async fn history(pool: &SqlitePool, from: i64, rows: i64) {
        for sql in [
            "WITH RECURSIVE n(i) AS (SELECT ?1 UNION ALL SELECT i + 1 FROM n WHERE i < ?2)
             INSERT INTO devtime_findings (finding_key, project_id, session_id, scope, rule_id,
                rule_version, level, waste, lever, confidence, lane, started_at, ended_at,
                cost_ms, rules_version, parser_version)
             SELECT 'h' || i, 'p1', 's1', 'session', 'A1', 1, 'l', 'w', 'v', 'inferred', 'main',
                printf('2026-01-%02dT00:00:00.000Z', 1 + i % 10), '', 0, 'r', 1 FROM n",
            "WITH RECURSIVE n(i) AS (SELECT ?1 UNION ALL SELECT i + 1 FROM n WHERE i < ?2)
             INSERT INTO devtime_feedback (finding_key, rule_id, verdict, marked_at)
             SELECT 'h' || i, 'A1', 'rework', '' FROM n",
        ] {
            sqlx::query(sql)
                .bind(from)
                .bind(from + rows - 1)
                .execute(pool)
                .await
                .unwrap();
        }
    }

    #[tokio::test]
    async fn step_counts_stay_flat_as_history_grows() {
        let pool = crate::testdb::fresh_pool().await;
        let boundary = "2026-03-02T10:00:00.000Z";
        history(&pool, 0, 100).await;
        run(&pool, INSERT, &["x", "A1", "exact", boundary]).await;
        run(
            &pool,
            INSERT,
            &["y", "A1", "exact", "2026-03-03T10:00:00.000Z"],
        )
        .await;
        seed_all(&pool).await;

        let statements: [(&'static str, Vec<&str>); 6] = [
            (RULE_CASES_SEEDED, vec![]),
            (RULE_CASES_COUNTED, vec![""]),
            (RULE_CASES_COUNTED, vec![boundary]),
            (RULE_CASES_NEXT_DAY, vec!["2026-03-02"]),
            (RULE_CASES_CLEAR_DAYS, vec!["2026-03-02", "2026-03-03"]),
            (RULE_CASES_FILL_DAY, vec!["2026-03-04"]),
        ];
        let mut before = Vec::new();
        for (sql, binds) in &statements {
            before.push(vm_steps(&pool, sql, binds).await);
        }
        let full_before = vm_steps(&pool, RULE_CASES_FULL, &[""]).await;

        history(&pool, 100, 9_900).await;

        for ((sql, binds), before) in statements.iter().zip(before) {
            let after = vm_steps(&pool, sql, binds).await;
            assert!(before > 0, "{sql}");
            assert!(
                after <= before + before / 10 + 16,
                "{before} -> {after}: {sql}"
            );
        }
        // The measure does see growth: the whole-history computation pays for every row.
        assert!(vm_steps(&pool, RULE_CASES_FULL, &[""]).await > full_before * 10);
        assert_exact(&pool, "grown").await;
    }
}
