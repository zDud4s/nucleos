//! Task boundaries: a task is a run of turns of one session.
//!
//! * **Hard markers** (`clear`, `commit`, `land`, `chat_start`, `task_named`) open a task on their
//!   own, `exact`, and always win: a `join` correction cannot remove one.
//! * **Soft signals** are scored without an LLM for each gap between two turns: a clean previous
//!   turn, a long pause, little overlap between the files touched before and after. The gap opens a
//!   task when the score reaches [`SoftConfig::threshold`], `inferred`.
//! * **Corrections** (`devtime_task_overrides`: `join`, `split`, `rename`) are applied after the
//!   inference and are never written by it, so a new inference cannot overwrite them.
//! * **Per-task metrics** are summed at query time from the spans' position among the tasks, so a
//!   correction changes the totals without re-running any rule.
//! * **Inference precision** is read from the corrections: a soft boundary the owner joined is a
//!   false positive; a `split` where no boundary was inferred is a miss.
//!
//! Stores a turn position and a short owner label only; never message text.

use std::collections::{BTreeMap, BTreeSet};

use chrono::{DateTime, Utc};
use serde::Serialize;
use sqlx::SqlitePool;

use crate::analytics::Window;
use crate::analytics::devtime::window_stamps;

/// Markers that open a task by themselves.
pub const HARD_MARKERS: [&str; 5] = ["clear", "commit", "land", "chat_start", "task_named"];
/// The correction vocabulary.
pub const OVERRIDE_KINDS: [&str; 3] = ["join", "split", "rename"];
/// Longest task label kept.
pub const NAME_MAX: usize = 120;

/// Thresholds of the soft signals; the defaults are the spec's starting values.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SoftConfig {
    /// A pause at least this long between two turns counts as a signal (spec: 30 min).
    pub pause_ms: i64,
    /// Score needed to open a task.
    pub threshold: f64,
    pub w_clean: f64,
    pub w_pause: f64,
    pub w_files: f64,
}

impl Default for SoftConfig {
    fn default() -> Self {
        Self {
            pause_ms: 30 * 60_000,
            threshold: 0.6,
            w_clean: 0.35,
            w_pause: 0.4,
            w_files: 0.25,
        }
    }
}

/// What the inference reads of one turn.
#[derive(Debug, Clone, PartialEq)]
pub struct TurnFacts {
    pub seq: i64,
    pub started_ms: i64,
    pub ended_ms: i64,
    /// No pending error and no interruption at the end of the turn.
    pub clean: bool,
    pub files: BTreeSet<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct MarkerFact {
    pub ts_ms: i64,
    pub kind: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Override {
    pub turn_seq: i64,
    pub kind: String,
    pub name: Option<String>,
}

/// Why a task opens at a turn.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Opened {
    /// The session's first turn.
    Start,
    Hard,
    Soft,
    /// The owner split here.
    Split,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Task {
    pub session_id: String,
    pub first_seq: i64,
    pub last_seq: i64,
    pub started_ms: i64,
    pub ended_ms: i64,
    pub name: Option<String>,
    pub opened: Opened,
    /// `exact` when a hard marker or the owner opened it, `inferred` for a soft score.
    pub confidence: &'static str,
    /// The soft score at the opening gap (0 for a hard or owner boundary).
    pub score: f64,
}

/// A soft boundary the inference proposed, kept for the precision reading.
#[derive(Debug, Clone, PartialEq)]
pub struct SoftDecision {
    pub turn_seq: i64,
    pub score: f64,
    pub is_boundary: bool,
}

fn jaccard_distance(a: &BTreeSet<String>, b: &BTreeSet<String>) -> Option<f64> {
    if a.is_empty() || b.is_empty() {
        return None;
    }
    let both = a.intersection(b).count() as f64;
    let any = a.union(b).count() as f64;
    Some(1.0 - both / any)
}

/// Scores the gap before `next`. Files signal only when both sides touched files.
pub fn soft_score(prev: &TurnFacts, next: &TurnFacts, cfg: &SoftConfig) -> f64 {
    let mut score = 0.0;
    if prev.clean {
        score += cfg.w_clean;
    }
    if next.started_ms - prev.ended_ms >= cfg.pause_ms {
        score += cfg.w_pause;
    }
    if let Some(distance) = jaccard_distance(&prev.files, &next.files) {
        score += cfg.w_files * distance;
    }
    score
}

/// Infers the boundaries of one session, then applies the corrections. Turns must be in order.
/// Returns the tasks and every soft decision (for [`precision`]).
pub fn infer(
    session_id: &str,
    turns: &[TurnFacts],
    markers: &[MarkerFact],
    overrides: &[Override],
    cfg: &SoftConfig,
) -> (Vec<Task>, Vec<SoftDecision>) {
    let mut tasks: Vec<Task> = Vec::new();
    let mut decisions = Vec::new();
    for (index, turn) in turns.iter().enumerate() {
        let (opened, score) = if index == 0 {
            (Some(Opened::Start), 0.0)
        } else {
            let prev = &turns[index - 1];
            // A marker in the gap, or at the turn's own start, opens the task.
            let hard = markers.iter().any(|marker| {
                HARD_MARKERS.contains(&marker.kind.as_str())
                    && marker.ts_ms >= prev.ended_ms
                    && marker.ts_ms <= turn.started_ms
            });
            let score = soft_score(prev, turn, cfg);
            let soft = score >= cfg.threshold;
            if !hard {
                decisions.push(SoftDecision {
                    turn_seq: turn.seq,
                    score,
                    is_boundary: soft,
                });
            }
            let joined = overrides
                .iter()
                .any(|o| o.kind == "join" && o.turn_seq == turn.seq);
            let split = overrides
                .iter()
                .any(|o| o.kind == "split" && o.turn_seq == turn.seq);
            if hard {
                (Some(Opened::Hard), 0.0)
            } else if split {
                (Some(Opened::Split), 0.0)
            } else if soft && !joined {
                (Some(Opened::Soft), score)
            } else {
                (None, score)
            }
        };
        match opened {
            Some(opened) => tasks.push(Task {
                session_id: session_id.to_string(),
                first_seq: turn.seq,
                last_seq: turn.seq,
                started_ms: turn.started_ms,
                ended_ms: turn.ended_ms,
                name: None,
                opened,
                confidence: if opened == Opened::Soft {
                    "inferred"
                } else {
                    "exact"
                },
                score,
            }),
            None => {
                if let Some(task) = tasks.last_mut() {
                    task.last_seq = turn.seq;
                    task.ended_ms = turn.ended_ms;
                }
            }
        }
        if let Some(task) = tasks.last_mut()
            && task.last_seq == turn.seq
        {
            task.ended_ms = task.ended_ms.max(turn.ended_ms);
        }
    }
    for task in &mut tasks {
        task.name = overrides
            .iter()
            .rev()
            .find(|o| o.kind == "rename" && o.turn_seq == task.first_seq)
            .and_then(|o| o.name.clone());
    }
    (tasks, decisions)
}

/// How well the soft inference agreed with the owner's corrections.
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct InferencePrecision {
    /// Soft boundaries proposed.
    pub proposed: i64,
    /// Proposed and then joined by the owner.
    pub joined: i64,
    /// `split` corrections where nothing was proposed.
    pub missed: i64,
    /// `(proposed - joined) / proposed`; `None` with nothing proposed.
    pub precision: Option<f64>,
    /// `(proposed - joined) / (proposed - joined + missed)`; `None` with nothing to find.
    pub recall: Option<f64>,
}

/// Reads the precision from one session's decisions and corrections.
pub fn precision(decisions: &[SoftDecision], overrides: &[Override]) -> InferencePrecision {
    let proposed: BTreeSet<i64> = decisions
        .iter()
        .filter(|d| d.is_boundary)
        .map(|d| d.turn_seq)
        .collect();
    let joined = overrides
        .iter()
        .filter(|o| o.kind == "join" && proposed.contains(&o.turn_seq))
        .count() as i64;
    let missed = overrides
        .iter()
        .filter(|o| {
            o.kind == "split"
                && decisions
                    .iter()
                    .any(|d| d.turn_seq == o.turn_seq && !d.is_boundary)
        })
        .count() as i64;
    let proposed = proposed.len() as i64;
    let kept = proposed - joined;
    InferencePrecision {
        proposed,
        joined,
        missed,
        precision: (proposed > 0).then(|| kept as f64 / proposed as f64),
        recall: (kept + missed > 0).then(|| kept as f64 / (kept + missed) as f64),
    }
}

impl InferencePrecision {
    pub fn add(&mut self, other: &InferencePrecision) {
        self.proposed += other.proposed;
        self.joined += other.joined;
        self.missed += other.missed;
        let kept = self.proposed - self.joined;
        self.precision = (self.proposed > 0).then(|| kept as f64 / self.proposed as f64);
        self.recall = (kept + self.missed > 0).then(|| kept as f64 / (kept + self.missed) as f64);
    }
}

/* ----------------------------------------------------- per-task metrics -- */

/// One span, as far as the task metrics need it.
#[derive(Debug, Clone, PartialEq)]
pub struct SpanFact {
    pub started_ms: i64,
    pub ended_ms: i64,
    pub kind: String,
    pub waste: Option<String>,
    pub confidence: String,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct TaskMetrics {
    pub active_ms: i64,
    pub useful_ms: i64,
    pub rework_ms: i64,
    pub avoidable_ms: i64,
    pub spans: i64,
    /// Share of the active time that comes from `inferred` spans.
    pub inferred_share: Option<f64>,
    pub avoidable_fraction: Option<f64>,
    pub flow_efficiency: Option<f64>,
}

const ACTIVE: [&str; 5] = [
    "model",
    "tool",
    "subagent",
    "wait_background",
    "wait_machine",
];

/// Sums the session's spans into its tasks by start time: a span belongs to the last task that
/// started at or before it. Computed on demand, so a correction moves the totals at once.
pub fn task_metrics(tasks: &[Task], spans: &[SpanFact]) -> Vec<TaskMetrics> {
    let mut out = vec![TaskMetrics::default(); tasks.len()];
    let mut inferred = vec![0_i64; tasks.len()];
    for span in spans {
        if !ACTIVE.contains(&span.kind.as_str()) {
            continue;
        }
        let Some(index) = tasks.iter().rposition(|t| t.started_ms <= span.started_ms) else {
            continue;
        };
        let ms = (span.ended_ms - span.started_ms).max(0);
        let m = &mut out[index];
        m.active_ms += ms;
        m.spans += 1;
        match span.waste.as_deref() {
            Some("rework") => m.rework_ms += ms,
            Some("avoidable") => m.avoidable_ms += ms,
            _ => m.useful_ms += ms,
        }
        if span.confidence == "inferred" {
            inferred[index] += ms;
        }
    }
    for (m, inferred_ms) in out.iter_mut().zip(inferred) {
        if m.active_ms > 0 {
            m.inferred_share = Some(inferred_ms as f64 / m.active_ms as f64);
            m.avoidable_fraction = Some((m.rework_ms + m.avoidable_ms) as f64 / m.active_ms as f64);
            m.flow_efficiency = Some(m.useful_ms as f64 / m.active_ms as f64);
        }
    }
    out
}

/* ------------------------------------------------------------ listing -- */

/// The most tasks one listing returns, the newest ones.
pub const LIST_CAP: usize = 200;

/// One span of a task, on any lane.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct TaskSpan {
    pub lane: String,
    pub kind: String,
    pub started_ms: i64,
    pub ended_ms: i64,
    pub waste: Option<String>,
    pub confidence: String,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ListedTask {
    #[serde(flatten)]
    pub task: Task,
    pub metrics: TaskMetrics,
    pub spans: Vec<TaskSpan>,
}

/// The body of `GET /analytics/devtime/tasks`.
#[derive(Debug, Default, Serialize)]
pub struct TaskList {
    /// Newest first.
    pub tasks: Vec<ListedTask>,
    /// Over the sessions read for this listing.
    pub precision: InferencePrecision,
}

/// Every lane's spans of a session, split among its tasks as [`task_metrics`] splits them.
async fn task_spans(
    pool: &SqlitePool,
    session_id: &str,
    tasks: &[Task],
) -> sqlx::Result<Vec<Vec<TaskSpan>>> {
    let rows: Vec<(String, String, String, String, Option<String>, String)> = sqlx::query_as(
        "SELECT lane, kind, started_at, ended_at, waste, confidence FROM devtime_spans
         WHERE session_id = ? ORDER BY started_at, id",
    )
    .bind(session_id)
    .fetch_all(pool)
    .await?;
    let mut out = vec![Vec::new(); tasks.len()];
    for (lane, kind, started, ended, waste, confidence) in rows {
        let (Some(started_ms), Some(ended_ms)) = (ms_of(&started), ms_of(&ended)) else {
            continue;
        };
        let Some(index) = tasks.iter().rposition(|t| t.started_ms <= started_ms) else {
            continue;
        };
        out[index].push(TaskSpan {
            lane,
            kind,
            started_ms,
            ended_ms,
            waste,
            confidence,
        });
    }
    Ok(out)
}

/// The tasks that started in the window, of every project or of one.
pub async fn window_tasks(
    pool: &SqlitePool,
    project: Option<&str>,
    window: Window,
    now: DateTime<Utc>,
) -> sqlx::Result<TaskList> {
    let (since, until) = window_stamps(window, now);
    let sessions: Vec<String> = sqlx::query_scalar(
        "SELECT t.session_id FROM devtime_turns t
         JOIN devtime_sessions s ON s.session_id = t.session_id
         WHERE t.started_at >= ?1 AND t.started_at < ?2 AND (?3 IS NULL OR s.project_id = ?3)
         GROUP BY t.session_id ORDER BY MAX(t.started_at) DESC, t.session_id",
    )
    .bind(&since)
    .bind(&until)
    .bind(project)
    .fetch_all(pool)
    .await?;
    let (Some(since_ms), Some(until_ms)) = (ms_of(&since), ms_of(&until)) else {
        return Ok(TaskList::default());
    };
    let cfg = SoftConfig::default();
    let mut out = TaskList::default();
    for session_id in sessions {
        if out.tasks.len() >= LIST_CAP {
            break;
        }
        let (tasks, metrics, precision) = session_tasks(pool, &session_id, &cfg).await?;
        out.precision.add(&precision);
        let spans = task_spans(pool, &session_id, &tasks).await?;
        out.tasks.extend(
            tasks
                .into_iter()
                .zip(metrics)
                .zip(spans)
                .filter(|((task, _), _)| (since_ms..until_ms).contains(&task.started_ms))
                .map(|((task, metrics), spans)| ListedTask {
                    task,
                    metrics,
                    spans,
                }),
        );
    }
    out.tasks
        .sort_by_key(|listed| std::cmp::Reverse(listed.task.started_ms));
    out.tasks.truncate(LIST_CAP);
    Ok(out)
}

/// Whether the session has a turn at `turn_seq`, what a correction is attached to.
pub async fn turn_exists(pool: &SqlitePool, session_id: &str, turn_seq: i64) -> sqlx::Result<bool> {
    let found: Option<i64> =
        sqlx::query_scalar("SELECT 1 FROM devtime_turns WHERE session_id = ? AND seq = ?")
            .bind(session_id)
            .bind(turn_seq)
            .fetch_optional(pool)
            .await?;
    Ok(found.is_some())
}

/* ------------------------------------------------------------ storage -- */

#[derive(Debug, PartialEq, Eq)]
pub enum OverrideError {
    BadKind,
    BadName,
    Db(String),
}

impl From<sqlx::Error> for OverrideError {
    fn from(error: sqlx::Error) -> Self {
        Self::Db(error.to_string())
    }
}

/// Records a correction. Marking the same `(session, turn, kind)` again replaces it. `join` and
/// `split` on one turn contradict each other, so the later one removes the earlier.
pub async fn put_override(
    pool: &SqlitePool,
    session_id: &str,
    turn_seq: i64,
    kind: &str,
    name: Option<&str>,
) -> Result<(), OverrideError> {
    if !OVERRIDE_KINDS.contains(&kind) {
        return Err(OverrideError::BadKind);
    }
    let name = name.map(str::trim);
    let named_ok = match (kind, name) {
        ("rename", Some(n)) => !n.is_empty() && n.chars().count() <= NAME_MAX,
        ("rename", None) => false,
        (_, None) => true,
        (_, Some(_)) => false,
    };
    if !named_ok {
        return Err(OverrideError::BadName);
    }
    let mut tx = pool.begin().await?;
    let opposite = match kind {
        "join" => Some("split"),
        "split" => Some("join"),
        _ => None,
    };
    if let Some(opposite) = opposite {
        sqlx::query(
            "DELETE FROM devtime_task_overrides WHERE session_id = ? AND turn_seq = ? AND kind = ?",
        )
        .bind(session_id)
        .bind(turn_seq)
        .bind(opposite)
        .execute(&mut *tx)
        .await?;
    }
    sqlx::query(
        "INSERT INTO devtime_task_overrides (session_id, turn_seq, kind, name, created_at)
         VALUES (?, ?, ?, ?, strftime('%Y-%m-%dT%H:%M:%fZ','now'))
         ON CONFLICT (session_id, turn_seq, kind)
         DO UPDATE SET name = excluded.name, created_at = excluded.created_at",
    )
    .bind(session_id)
    .bind(turn_seq)
    .bind(kind)
    .bind(name)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(())
}

/// Removes a correction; `true` when one existed.
pub async fn delete_override(
    pool: &SqlitePool,
    session_id: &str,
    turn_seq: i64,
    kind: &str,
) -> sqlx::Result<bool> {
    let done = sqlx::query(
        "DELETE FROM devtime_task_overrides WHERE session_id = ? AND turn_seq = ? AND kind = ?",
    )
    .bind(session_id)
    .bind(turn_seq)
    .bind(kind)
    .execute(pool)
    .await?;
    Ok(done.rows_affected() > 0)
}

fn ms_of(stamp: &str) -> Option<i64> {
    DateTime::parse_from_rfc3339(stamp)
        .ok()
        .map(|t| t.timestamp_millis())
}

/// The tasks of one session, computed from the tables now (nothing is cached).
pub async fn session_tasks(
    pool: &SqlitePool,
    session_id: &str,
    cfg: &SoftConfig,
) -> sqlx::Result<(Vec<Task>, Vec<TaskMetrics>, InferencePrecision)> {
    let turn_rows: Vec<(i64, String, String, i64)> = sqlx::query_as(
        "SELECT seq, started_at, ended_at, interrupted FROM devtime_turns
         WHERE session_id = ? ORDER BY seq",
    )
    .bind(session_id)
    .fetch_all(pool)
    .await?;
    let attempts: Vec<(String, String, String)> = sqlx::query_as(
        "SELECT started_at, outcome, files FROM devtime_attempts
         WHERE session_id = ? AND lane = 'main' ORDER BY started_at",
    )
    .bind(session_id)
    .fetch_all(pool)
    .await?;
    let mut turns: Vec<TurnFacts> = Vec::new();
    for (seq, started, ended, interrupted) in turn_rows {
        let (Some(started_ms), Some(ended_ms)) = (ms_of(&started), ms_of(&ended)) else {
            continue;
        };
        let mut files = BTreeSet::new();
        let mut errored = false;
        for (at, outcome, list) in &attempts {
            let Some(at) = ms_of(at) else { continue };
            if at < started_ms || at > ended_ms {
                continue;
            }
            // The last attempt of the turn decides "clean"; files are the union.
            errored = outcome == "error";
            if let Ok(paths) = serde_json::from_str::<Vec<String>>(list) {
                files.extend(paths);
            }
        }
        turns.push(TurnFacts {
            seq,
            started_ms,
            ended_ms,
            clean: interrupted == 0 && !errored,
            files,
        });
    }
    let markers: Vec<MarkerFact> = sqlx::query_as::<_, (String, String)>(
        "SELECT ts, kind FROM devtime_markers WHERE session_id = ? AND lane = 'main'",
    )
    .bind(session_id)
    .fetch_all(pool)
    .await?
    .into_iter()
    .filter_map(|(ts, kind)| {
        Some(MarkerFact {
            ts_ms: ms_of(&ts)?,
            kind,
        })
    })
    .collect();
    let overrides: Vec<Override> = sqlx::query_as::<_, (i64, String, Option<String>)>(
        "SELECT turn_seq, kind, name FROM devtime_task_overrides WHERE session_id = ?
         ORDER BY created_at",
    )
    .bind(session_id)
    .fetch_all(pool)
    .await?
    .into_iter()
    .map(|(turn_seq, kind, name)| Override {
        turn_seq,
        kind,
        name,
    })
    .collect();
    let (tasks, decisions) = infer(session_id, &turns, &markers, &overrides, cfg);
    let spans: Vec<SpanFact> =
        sqlx::query_as::<_, (String, String, String, Option<String>, String)>(
            "SELECT started_at, ended_at, kind, waste, confidence FROM devtime_spans
         WHERE session_id = ? AND lane = 'main' ORDER BY started_at",
        )
        .bind(session_id)
        .fetch_all(pool)
        .await?
        .into_iter()
        .filter_map(|(s, e, kind, waste, confidence)| {
            Some(SpanFact {
                started_ms: ms_of(&s)?,
                ended_ms: ms_of(&e)?,
                kind,
                waste,
                confidence,
            })
        })
        .collect();
    let metrics = task_metrics(&tasks, &spans);
    let precision = precision(&decisions, &overrides);
    Ok((tasks, metrics, precision))
}

/// Tasks keyed by session, for a caller that lists several sessions.
pub async fn tasks_of_sessions(
    pool: &SqlitePool,
    session_ids: &[String],
    cfg: &SoftConfig,
) -> sqlx::Result<BTreeMap<String, Vec<(Task, TaskMetrics)>>> {
    let mut out = BTreeMap::new();
    for id in session_ids {
        let (tasks, metrics, _) = session_tasks(pool, id, cfg).await?;
        out.insert(id.clone(), tasks.into_iter().zip(metrics).collect());
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    const MIN: i64 = 60_000;

    fn turn(seq: i64, start_min: i64, end_min: i64, clean: bool, files: &[&str]) -> TurnFacts {
        TurnFacts {
            seq,
            started_ms: start_min * MIN,
            ended_ms: end_min * MIN,
            clean,
            files: files.iter().map(|f| f.to_string()).collect(),
        }
    }

    fn ov(turn_seq: i64, kind: &str, name: Option<&str>) -> Override {
        Override {
            turn_seq,
            kind: kind.into(),
            name: name.map(str::to_string),
        }
    }

    fn firsts(tasks: &[Task]) -> Vec<i64> {
        tasks.iter().map(|t| t.first_seq).collect()
    }

    #[test]
    fn one_soft_signal_alone_opens_nothing() {
        let turns = [turn(0, 0, 5, true, &["a"]), turn(1, 6, 9, true, &["a"])];
        let (tasks, _) = infer("s", &turns, &[], &[], &SoftConfig::default());
        assert_eq!(firsts(&tasks), vec![0]);
        assert_eq!(tasks[0].last_seq, 1);
    }

    #[test]
    fn clean_turn_plus_long_pause_opens_an_inferred_task() {
        let turns = [turn(0, 0, 5, true, &["a"]), turn(1, 60, 70, true, &["a"])];
        let (tasks, _) = infer("s", &turns, &[], &[], &SoftConfig::default());
        assert_eq!(firsts(&tasks), vec![0, 1]);
        assert_eq!(tasks[1].opened, Opened::Soft);
        assert_eq!(tasks[1].confidence, "inferred");
    }

    #[test]
    fn a_dirty_turn_with_the_same_pause_and_files_stays_joined() {
        let turns = [turn(0, 0, 5, false, &["a"]), turn(1, 60, 70, false, &["a"])];
        let (tasks, _) = infer("s", &turns, &[], &[], &SoftConfig::default());
        assert_eq!(firsts(&tasks), vec![0]);
    }

    #[test]
    fn disjoint_files_and_a_clean_turn_open_a_task() {
        let turns = [turn(0, 0, 5, true, &["a"]), turn(1, 6, 9, true, &["b"])];
        let cfg = SoftConfig {
            threshold: 0.55,
            ..SoftConfig::default()
        };
        let (tasks, _) = infer("s", &turns, &[], &[], &cfg);
        assert_eq!(firsts(&tasks), vec![0, 1]);
    }

    #[test]
    fn a_hard_marker_wins_over_a_low_score_and_is_exact() {
        let turns = [turn(0, 0, 5, false, &["a"]), turn(1, 6, 9, false, &["a"])];
        let markers = [MarkerFact {
            ts_ms: 5 * MIN + 1,
            kind: "commit".into(),
        }];
        let (tasks, decisions) = infer("s", &turns, &markers, &[], &SoftConfig::default());
        assert_eq!(firsts(&tasks), vec![0, 1]);
        assert_eq!(tasks[1].opened, Opened::Hard);
        assert_eq!(tasks[1].confidence, "exact");
        assert!(decisions.is_empty(), "a hard gap is not a soft decision");
    }

    #[test]
    fn a_join_removes_a_soft_boundary_but_never_a_hard_one() {
        let turns = [
            turn(0, 0, 5, true, &["a"]),
            turn(1, 60, 70, true, &["a"]),
            turn(2, 71, 75, false, &["a"]),
        ];
        let markers = [MarkerFact {
            ts_ms: 71 * MIN,
            kind: "clear".into(),
        }];
        let overrides = [ov(1, "join", None), ov(2, "join", None)];
        let (tasks, _) = infer("s", &turns, &markers, &overrides, &SoftConfig::default());
        assert_eq!(firsts(&tasks), vec![0, 2]);
    }

    #[test]
    fn split_and_rename_apply_and_rerunning_does_not_lose_them() {
        let turns = [turn(0, 0, 5, false, &["a"]), turn(1, 6, 9, false, &["a"])];
        let overrides = [ov(1, "split", None), ov(1, "rename", Some("fix login"))];
        for _ in 0..2 {
            let (tasks, _) = infer("s", &turns, &[], &overrides, &SoftConfig::default());
            assert_eq!(firsts(&tasks), vec![0, 1]);
            assert_eq!(tasks[1].opened, Opened::Split);
            assert_eq!(tasks[1].name.as_deref(), Some("fix login"));
            assert_eq!(tasks[0].name, None);
        }
    }

    #[test]
    fn precision_counts_joins_as_false_positives_and_splits_as_misses() {
        let turns = [
            turn(0, 0, 5, true, &["a"]),
            turn(1, 60, 70, true, &["a"]),
            turn(2, 130, 140, true, &["a"]),
            turn(3, 141, 145, false, &["a"]),
        ];
        let overrides = [ov(2, "join", None), ov(3, "split", None)];
        let (_, decisions) = infer("s", &turns, &[], &overrides, &SoftConfig::default());
        let p = precision(&decisions, &overrides);
        assert_eq!((p.proposed, p.joined, p.missed), (2, 1, 1));
        assert_eq!(p.precision, Some(0.5));
        assert_eq!(p.recall, Some(0.5));
        assert_eq!(precision(&[], &[]).precision, None);
    }

    fn span(start_min: i64, end_min: i64, waste: Option<&str>, confidence: &str) -> SpanFact {
        SpanFact {
            started_ms: start_min * MIN,
            ended_ms: end_min * MIN,
            kind: "model".into(),
            waste: waste.map(str::to_string),
            confidence: confidence.into(),
        }
    }

    #[test]
    fn task_metrics_aggregate_at_query_time_and_follow_a_correction() {
        let turns = [turn(0, 0, 5, false, &["a"]), turn(1, 10, 20, false, &["a"])];
        let spans = [
            span(0, 4, None, "exact"),
            span(10, 14, Some("rework"), "inferred"),
            span(14, 20, None, "exact"),
        ];
        let (joined, _) = infer("s", &turns, &[], &[], &SoftConfig::default());
        let m = task_metrics(&joined, &spans);
        assert_eq!(m.len(), 1);
        assert_eq!(m[0].active_ms, 14 * MIN);
        assert_eq!(m[0].avoidable_fraction, Some(4.0 / 14.0));

        let (split, _) = infer(
            "s",
            &turns,
            &[],
            &[ov(1, "split", None)],
            &SoftConfig::default(),
        );
        let m = task_metrics(&split, &spans);
        assert_eq!(m[0].avoidable_fraction, Some(0.0));
        assert_eq!(m[1].rework_ms, 4 * MIN);
        assert_eq!(m[1].avoidable_fraction, Some(0.4));
        assert_eq!(m[1].flow_efficiency, Some(0.6));
        assert_eq!(m[1].inferred_share, Some(0.4));
    }

    #[test]
    fn a_task_with_no_active_time_has_no_ratio() {
        let turns = [turn(0, 0, 5, true, &[])];
        let (tasks, _) = infer("s", &turns, &[], &[], &SoftConfig::default());
        let m = task_metrics(&tasks, &[]);
        assert_eq!(m[0].avoidable_fraction, None);
        assert_eq!(m[0].flow_efficiency, None);
    }

    #[tokio::test]
    async fn put_override_validates_replaces_and_swaps_join_with_split() {
        let pool = crate::testdb::fresh_pool().await;
        assert_eq!(
            put_override(&pool, "s", 1, "nope", None).await,
            Err(OverrideError::BadKind)
        );
        assert_eq!(
            put_override(&pool, "s", 1, "rename", None).await,
            Err(OverrideError::BadName)
        );
        assert_eq!(
            put_override(&pool, "s", 1, "join", Some("x")).await,
            Err(OverrideError::BadName)
        );
        put_override(&pool, "s", 1, "rename", Some(" a "))
            .await
            .unwrap();
        put_override(&pool, "s", 1, "rename", Some("b"))
            .await
            .unwrap();
        put_override(&pool, "s", 1, "join", None).await.unwrap();
        put_override(&pool, "s", 1, "split", None).await.unwrap();
        let kinds: Vec<(String, Option<String>)> =
            sqlx::query_as("SELECT kind, name FROM devtime_task_overrides ORDER BY kind")
                .fetch_all(&pool)
                .await
                .unwrap();
        assert_eq!(
            kinds,
            vec![
                ("rename".to_string(), Some("b".to_string())),
                ("split".to_string(), None)
            ]
        );
        assert!(delete_override(&pool, "s", 1, "split").await.unwrap());
        assert!(!delete_override(&pool, "s", 1, "split").await.unwrap());
    }
}
