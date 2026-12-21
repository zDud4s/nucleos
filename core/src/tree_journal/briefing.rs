//! The deterministic briefing: what happened to the owner's trees in a window, as structured data.
//!
//! No LLM and no clock inside [`build`]: the same database and the same window always give the same
//! JSON, and every wait is measured to the window's end, not to "now".
//!
//! Shape of a [`Briefing`] (JSON):
//! ```json
//! {
//!   "window": { "from": "<rfc3339>", "to": "<rfc3339>", "defaulted": false },
//!   "counts": { "finished": 1, "merge_ready": 0, "waiting": 2, "failed": 0, "brakes": 3, "runs": 40 },
//!   "finished":    [ { "tree_id", "title", "has_title", "at", "sentence" } ],
//!   "merge_ready": [ { "tree_id", "title", "has_title", "at", "sentence" } ],
//!   "failed":      [ { "tree_id", "title", "has_title", "at", "sentence", "status", "reason" } ],
//!   "waiting": [ { "tree_id", "title", "has_title", "decision_id", "branch", "since", "wait_secs",
//!                  "wait_human", "question", "open_decisions", "sentence" } ],
//!   "brakes": { "plan_limit", "breaker", "hourly_cap", "daily_cap", "other", "total" },
//!   "spend": { "usd", "runs", "unmeasured_runs",
//!              "by_origin": [ { "origin", "runs", "usd", "unmeasured_runs" } ] }
//! }
//! ```
//! `title` is the tree's human title; an old tree without one shows its id plus a shortened goal
//! (`has_title` is then false). A tree waiting on the owner is ALWAYS listed while it is open, even
//! if the question was asked before the window; its wait runs from the question's creation.
//!
//! Runs by origin: a run a tree node launched counts as `tree`; any other run counts under its
//! `origin` (chat turns, voice), else its `mode`.

use chrono::{DateTime, Duration, Timelike, Utc};
use serde::Serialize;
use serde_json::Value;
use sqlx::SqlitePool;

use super::{decode, find_snapshot, fmt_time, last_visit, save_snapshot};

/// The window of a first-ever briefing, in hours.
pub const DEFAULT_WINDOW_HOURS: i64 = 24;
/// Longest goal shown in a fallback title, in characters.
const GOAL_SHORT: usize = 80;
/// Longest question shown in a sentence, in characters.
const QUESTION_SHORT: usize = 120;
/// `finish.status` values that mean the tree did not land.
const FAILED_STATUSES: [&str; 4] = ["abandoned", "failed", "blocked", "error"];

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Window {
    pub from: String,
    pub to: String,
    /// True when there was no previous visit and the window is the last 24 hours.
    pub defaulted: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Counts {
    pub finished: usize,
    pub merge_ready: usize,
    pub waiting: usize,
    pub failed: usize,
    pub brakes: i64,
    pub runs: i64,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct TreeLine {
    pub tree_id: String,
    pub title: String,
    pub has_title: bool,
    pub at: String,
    pub sentence: String,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct FailedLine {
    #[serde(flatten)]
    pub line: TreeLine,
    pub status: String,
    pub reason: String,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct WaitLine {
    pub tree_id: String,
    pub title: String,
    pub has_title: bool,
    pub decision_id: String,
    pub branch: Option<String>,
    pub since: String,
    pub wait_secs: i64,
    pub wait_human: String,
    pub question: String,
    pub open_decisions: usize,
    pub sentence: String,
}

#[derive(Debug, Clone, PartialEq, Default, Serialize)]
pub struct Brakes {
    pub plan_limit: i64,
    pub breaker: i64,
    pub hourly_cap: i64,
    pub daily_cap: i64,
    pub other: i64,
    pub total: i64,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct OriginSpend {
    pub origin: String,
    pub runs: i64,
    pub usd: f64,
    pub unmeasured_runs: i64,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Spend {
    pub usd: f64,
    pub runs: i64,
    pub unmeasured_runs: i64,
    pub by_origin: Vec<OriginSpend>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Briefing {
    pub window: Window,
    pub counts: Counts,
    pub finished: Vec<TreeLine>,
    pub merge_ready: Vec<TreeLine>,
    pub failed: Vec<FailedLine>,
    pub waiting: Vec<WaitLine>,
    pub brakes: Brakes,
    pub spend: Spend,
}

/// `text` cut to `max` characters with `...` when it was longer.
pub fn shorten(text: &str, max: usize) -> String {
    let flat = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if flat.chars().count() <= max {
        return flat;
    }
    let cut: String = flat.chars().take(max).collect();
    format!("{}...", cut.trim_end())
}

/// A wait in the owner's words: "under a minute", "12 min", "3 h 20 min", "2 d 4 h".
pub fn human_duration(secs: i64) -> String {
    let secs = secs.max(0);
    let (d, h, m) = (secs / 86_400, secs % 86_400 / 3_600, secs % 3_600 / 60);
    if d > 0 {
        format!("{d} d {h} h")
    } else if h > 0 && m > 0 {
        format!("{h} h {m} min")
    } else if h > 0 {
        format!("{h} h")
    } else if m > 0 {
        format!("{m} min")
    } else {
        "under a minute".to_owned()
    }
}

/// The tree's title, and whether it is a real one. An old tree has none: its id plus a shortened
/// goal stands in.
pub fn title_of(id: &str, title: Option<&str>, goal: &str) -> (String, bool) {
    match title.map(str::trim).filter(|t| !t.is_empty()) {
        Some(t) => (t.to_owned(), true),
        None => (format!("{id} - {}", shorten(goal, GOAL_SHORT)), false),
    }
}

/// One `tree_jobs` row, with its manifest read loosely.
#[derive(Debug, Clone)]
pub(crate) struct JobInfo {
    pub id: String,
    pub goal: String,
    pub state: String,
    pub title: Option<String>,
    pub purpose: Option<String>,
    pub created_at: String,
    pub updated_at: String,
    pub manifest: Value,
}

impl JobInfo {
    pub fn title(&self) -> (String, bool) {
        title_of(&self.id, self.title.as_deref(), &self.goal)
    }

    pub fn is_finished(&self) -> bool {
        self.state == "finished"
    }

    pub fn finish_status(&self) -> Option<&str> {
        self.manifest.pointer("/finish/status")?.as_str()
    }

    pub fn finish_reason(&self) -> Option<&str> {
        self.manifest.pointer("/finish/reason")?.as_str()
    }

    pub fn is_failed(&self) -> bool {
        self.is_finished()
            && self
                .finish_status()
                .is_some_and(|s| FAILED_STATUSES.contains(&s))
    }

    /// When the tree finished: `finish.at`, else the row's last update.
    pub fn finished_at(&self) -> Option<DateTime<Utc>> {
        self.manifest
            .pointer("/finish/at")
            .and_then(Value::as_str)
            .and_then(parse)
            .or_else(|| parse(&self.updated_at))
    }

    pub fn branches(&self) -> Vec<(&str, &Value)> {
        match self.manifest.get("branches").and_then(Value::as_object) {
            Some(map) => map.iter().map(|(k, v)| (k.as_str(), v)).collect(),
            None => Vec::new(),
        }
    }

    /// Open, has branches, every branch is green, merged or dropped, and at least one is green:
    /// nothing is left but the merge.
    pub fn is_merge_ready(&self) -> bool {
        if self.is_finished() {
            return false;
        }
        let states: Vec<&str> = self
            .branches()
            .iter()
            .filter_map(|(_, b)| b.get("state").and_then(Value::as_str))
            .collect();
        !states.is_empty()
            && states.contains(&"green")
            && states
                .iter()
                .all(|s| matches!(*s, "green" | "merged" | "dropped"))
    }

    /// The branch whose node is `node_id`.
    pub fn branch_of_node(&self, node_id: &str) -> Option<String> {
        self.branches()
            .into_iter()
            .find(|(_, b)| b.get("node_id").and_then(Value::as_str) == Some(node_id))
            .map(|(name, _)| name.to_owned())
    }
}

fn parse(s: &str) -> Option<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(s)
        .ok()
        .map(|t| t.with_timezone(&Utc))
}

type JobRow = (
    String,
    String,
    String,
    String,
    String,
    String,
    Option<String>,
    Option<String>,
);

/// Slack under the SQL bound: `finished_at` may come from the manifest and the timestamp text
/// formats differ a little, so SQL only drops what is clearly older and Rust re-checks exactly.
const LOAD_SLACK_DAYS: i64 = 1;

/// Every open tree job plus the finished ones last touched at or after `since` (less a day of
/// slack), oldest first. A finished job older than that never shows in a briefing or an overview,
/// so it is not read, and its manifest is not parsed. Uses `tree_jobs_by_state_updated`.
pub(crate) async fn load_jobs_since(
    pool: &SqlitePool,
    since: DateTime<Utc>,
) -> sqlx::Result<Vec<JobInfo>> {
    let bound = fmt_time(since - Duration::days(LOAD_SLACK_DAYS));
    let rows: Vec<JobRow> = sqlx::query_as(
        "SELECT id, goal, state, manifest, created_at, updated_at, title, purpose \
         FROM tree_jobs WHERE state != 'finished' OR updated_at >= ?1 \
         ORDER BY created_at, id",
    )
    .bind(bound)
    .fetch_all(pool)
    .await?;
    Ok(rows
        .into_iter()
        .map(|r| JobInfo {
            manifest: serde_json::from_str(&r.3).unwrap_or(Value::Null),
            id: r.0,
            goal: r.1,
            state: r.2,
            created_at: r.4,
            updated_at: r.5,
            title: r.6,
            purpose: r.7,
        })
        .collect())
}

/// An open decision that belongs to a tree: the owner is being waited on.
#[derive(Debug, Clone)]
pub(crate) struct OpenDecision {
    pub id: String,
    pub tree_id: String,
    pub node_id: Option<String>,
    pub question: String,
    pub at: String,
}

/// Every open decision that has a tree, oldest first.
pub(crate) async fn open_decisions(pool: &SqlitePool) -> sqlx::Result<Vec<OpenDecision>> {
    let rows: Vec<(String, String, Option<String>, String, String)> = sqlx::query_as(
        "SELECT id, tree_id, node_id, question, at FROM decisions \
         WHERE status = 'open' AND tree_id IS NOT NULL ORDER BY at, id",
    )
    .fetch_all(pool)
    .await?;
    Ok(rows
        .into_iter()
        .map(|r| OpenDecision {
            id: r.0,
            tree_id: r.1,
            node_id: r.2,
            question: r.3,
            at: r.4,
        })
        .collect())
}

/// Seconds from `at` (RFC 3339 text) to `to`, never negative; 0 when `at` does not parse.
pub(crate) fn wait_secs(at: &str, to: DateTime<Utc>) -> i64 {
    parse(at).map_or(0, |t| (to - t).num_seconds().max(0))
}

/// The window of the briefing to show at `now`: since the last visit, else the last 24 hours.
pub async fn window_for(
    pool: &SqlitePool,
    now: DateTime<Utc>,
) -> sqlx::Result<(DateTime<Utc>, DateTime<Utc>, bool)> {
    Ok(match last_visit(pool).await? {
        Some(visit) => (visit, now, false),
        None => (now - Duration::hours(DEFAULT_WINDOW_HOURS), now, true),
    })
}

/// Builds the briefing of `[from, to]`. Deterministic: see the module doc.
pub async fn build(
    pool: &SqlitePool,
    from: DateTime<Utc>,
    to: DateTime<Utc>,
) -> sqlx::Result<Briefing> {
    build_window(pool, from, to, false).await
}

async fn build_window(
    pool: &SqlitePool,
    from: DateTime<Utc>,
    to: DateTime<Utc>,
    defaulted: bool,
) -> sqlx::Result<Briefing> {
    let jobs = load_jobs_since(pool, from).await?;
    let in_window = |t: Option<DateTime<Utc>>| t.is_some_and(|t| t >= from && t <= to);

    let mut finished = Vec::new();
    let mut failed = Vec::new();
    let mut merge_ready = Vec::new();
    for job in &jobs {
        let (title, has_title) = job.title();
        if job.is_finished() {
            let at = job.finished_at();
            if !in_window(at) {
                continue;
            }
            let at_text = at.map(fmt_time).unwrap_or_default();
            if job.is_failed() {
                let status = job.finish_status().unwrap_or("failed").to_owned();
                let reason = job.finish_reason().unwrap_or_default().to_owned();
                let why = if reason.is_empty() {
                    String::new()
                } else {
                    format!(": {}", shorten(&reason, QUESTION_SHORT))
                };
                failed.push(FailedLine {
                    line: TreeLine {
                        tree_id: job.id.clone(),
                        sentence: format!("\"{title}\" stopped ({status}){why}."),
                        title,
                        has_title,
                        at: at_text,
                    },
                    status,
                    reason,
                });
            } else {
                finished.push(TreeLine {
                    tree_id: job.id.clone(),
                    sentence: format!("\"{title}\" finished."),
                    title,
                    has_title,
                    at: at_text,
                });
            }
        } else if job.is_merge_ready() {
            merge_ready.push(TreeLine {
                tree_id: job.id.clone(),
                sentence: format!("\"{title}\" is ready to merge."),
                title,
                has_title,
                at: job.updated_at.clone(),
            });
        }
    }
    finished.sort_by(|a, b| (&a.at, &a.tree_id).cmp(&(&b.at, &b.tree_id)));
    failed.sort_by(|a, b| (&a.line.at, &a.line.tree_id).cmp(&(&b.line.at, &b.line.tree_id)));
    merge_ready.sort_by(|a, b| a.tree_id.cmp(&b.tree_id));

    let waiting = waiting_lines(pool, &jobs, to).await?;
    let brakes = brakes(pool, from, to).await?;
    let spend = spend(pool, from, to).await?;

    Ok(Briefing {
        counts: Counts {
            finished: finished.len(),
            merge_ready: merge_ready.len(),
            waiting: waiting.len(),
            failed: failed.len(),
            brakes: brakes.total,
            runs: spend.runs,
        },
        window: Window {
            from: fmt_time(from),
            to: fmt_time(to),
            defaulted,
        },
        finished,
        merge_ready,
        failed,
        waiting,
        brakes,
        spend,
    })
}

/// One line per open tree that has an open decision; the oldest decision speaks for the tree.
/// Not limited to the window: the owner is waited on until they answer.
async fn waiting_lines(
    pool: &SqlitePool,
    jobs: &[JobInfo],
    to: DateTime<Utc>,
) -> sqlx::Result<Vec<WaitLine>> {
    let decisions = open_decisions(pool).await?;
    let mut lines = Vec::new();
    for job in jobs.iter().filter(|j| !j.is_finished()) {
        let mine: Vec<&OpenDecision> = decisions.iter().filter(|d| d.tree_id == job.id).collect();
        let Some(first) = mine.first() else { continue };
        let (title, has_title) = job.title();
        let secs = wait_secs(&first.at, to);
        let human = human_duration(secs);
        lines.push(WaitLine {
            tree_id: job.id.clone(),
            sentence: format!(
                "\"{title}\" has waited {human} for your answer: {}",
                shorten(&first.question, QUESTION_SHORT)
            ),
            title,
            has_title,
            decision_id: first.id.clone(),
            branch: first.node_id.as_deref().and_then(|n| job.branch_of_node(n)),
            since: first.at.clone(),
            wait_secs: secs,
            wait_human: human,
            question: first.question.clone(),
            open_decisions: mine.len(),
        });
    }
    lines.sort_by(|a, b| {
        b.wait_secs
            .cmp(&a.wait_secs)
            .then_with(|| a.tree_id.cmp(&b.tree_id))
    });
    Ok(lines)
}

/// Counts the `claude_run_limit` feed lines of the window by what stopped the work.
async fn brakes(pool: &SqlitePool, from: DateTime<Utc>, to: DateTime<Utc>) -> sqlx::Result<Brakes> {
    let rows: Vec<(Option<String>, String)> = sqlx::query_as(
        "SELECT subject, summary FROM feed WHERE kind = 'claude_run_limit' \
         AND julianday(created_at) >= julianday(?1) AND julianday(created_at) <= julianday(?2)",
    )
    .bind(fmt_time(from))
    .bind(fmt_time(to))
    .fetch_all(pool)
    .await?;
    let mut b = Brakes::default();
    for (subject, summary) in rows {
        match subject.as_deref().unwrap_or_default() {
            "cap" => b.hourly_cap += 1,
            "daily-cap" => b.daily_cap += 1,
            s if s.starts_with("pause:") => {
                if summary.contains("(failure breaker)") {
                    b.breaker += 1;
                } else {
                    b.plan_limit += 1;
                }
            }
            _ => b.other += 1,
        }
        b.total += 1;
    }
    Ok(b)
}

/// Spend and runs of the window, split by origin (see the module doc).
async fn spend(pool: &SqlitePool, from: DateTime<Utc>, to: DateTime<Utc>) -> sqlx::Result<Spend> {
    let rows: Vec<(String, i64, f64, i64)> = sqlx::query_as(
        "SELECT CASE WHEN r.id IN ( \
                    SELECT CAST(n.run_id AS INTEGER) FROM work_nodes n \
                    WHERE n.tree_job_id IS NOT NULL AND n.run_id IS NOT NULL \
                    UNION \
                    SELECT h.run_id FROM work_node_runs h \
                    JOIN work_nodes n ON n.id = h.node_id WHERE n.tree_job_id IS NOT NULL) \
                THEN 'tree' ELSE COALESCE(r.origin, r.mode) END AS origin, \
                COUNT(*), \
                COALESCE(SUM(r.cost_usd), 0.0), \
                COALESCE(SUM(CASE WHEN r.cost_usd IS NULL THEN 1 ELSE 0 END), 0) \
         FROM runs r \
         WHERE julianday(r.created_at) >= julianday(?1) AND julianday(r.created_at) <= julianday(?2) \
         GROUP BY 1 ORDER BY 1",
    )
    .bind(fmt_time(from))
    .bind(fmt_time(to))
    .fetch_all(pool)
    .await?;
    let by_origin: Vec<OriginSpend> = rows
        .into_iter()
        .map(|r| OriginSpend {
            origin: r.0,
            runs: r.1,
            usd: r.2,
            unmeasured_runs: r.3,
        })
        .collect();
    Ok(Spend {
        usd: by_origin.iter().map(|o| o.usd).sum(),
        runs: by_origin.iter().map(|o| o.runs).sum(),
        unmeasured_runs: by_origin.iter().map(|o| o.unmeasured_runs).sum(),
        by_origin,
    })
}

/// The briefing to show at `now`, stored as a snapshot and reopenable by id. The window ends at the
/// whole minute, so opening it twice in a minute returns the same snapshot instead of storing two.
/// Returns the snapshot id and the briefing JSON.
pub async fn current(pool: &SqlitePool, now: DateTime<Utc>) -> sqlx::Result<(i64, Value)> {
    let (from, to, defaulted) = window_for(pool, now).await?;
    let floored = to
        .with_second(0)
        .and_then(|t| t.with_nanosecond(0))
        .unwrap_or(to);
    // A defaulted window starts a day before the floored end, so both ends are whole minutes and a
    // second open within the minute finds the same snapshot. A real last visit keeps its exact instant.
    let from = if defaulted {
        floored - Duration::hours(DEFAULT_WINDOW_HOURS)
    } else {
        from
    };
    let to = floored.max(from);
    if let Some(found) = find_snapshot(pool, from, to).await? {
        return Ok((found.id, found.body));
    }
    let briefing = build_window(pool, from, to, defaulted).await?;
    let body = serde_json::to_value(&briefing).map_err(decode)?;
    let id = save_snapshot(pool, from, to, &body).await?;
    Ok((id, body))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tree_journal::mark_seen;
    use serde_json::json;

    fn ts(s: &str) -> DateTime<Utc> {
        parse(s).unwrap()
    }

    async fn job(pool: &SqlitePool, id: &str, state: &str, manifest: Value, updated_at: &str) {
        sqlx::query(
            "INSERT INTO tree_jobs (id, root_node_id, goal, state, manifest, created_at, updated_at) \
             VALUES (?1, ?1, 'Make the thing work', ?2, ?3, '2026-11-01T00:00:00Z', ?4)",
        )
        .bind(id)
        .bind(state)
        .bind(manifest.to_string())
        .bind(updated_at)
        .execute(pool)
        .await
        .unwrap();
    }

    async fn ask(pool: &SqlitePool, id: &str, tree: &str, at: &str, status: &str) {
        sqlx::query(
            "INSERT INTO decisions (id, tree_id, question, at, status) VALUES (?1, ?2, 'Which way?', ?3, ?4)",
        )
        .bind(id)
        .bind(tree)
        .bind(at)
        .bind(status)
        .execute(pool)
        .await
        .unwrap();
    }

    async fn brake(pool: &SqlitePool, subject: &str, summary: &str, at: &str) {
        sqlx::query(
            "INSERT INTO feed (kind, summary, subject, created_at) VALUES ('claude_run_limit', ?1, ?2, ?3)",
        )
        .bind(summary)
        .bind(subject)
        .bind(at)
        .execute(pool)
        .await
        .unwrap();
    }

    async fn run(pool: &SqlitePool, at: &str, cost: Option<f64>, origin: Option<&str>) -> i64 {
        sqlx::query_scalar(
            "INSERT INTO runs (prompt, status, created_at, cost_usd, origin) \
             VALUES ('p', 'completed', ?1, ?2, ?3) RETURNING id",
        )
        .bind(at)
        .bind(cost)
        .bind(origin)
        .fetch_one(pool)
        .await
        .unwrap()
    }

    #[test]
    fn helpers_shorten_and_fall_back_without_a_title() {
        assert_eq!(human_duration(30), "under a minute");
        assert_eq!(human_duration(12 * 60), "12 min");
        assert_eq!(human_duration(3 * 3600 + 20 * 60), "3 h 20 min");
        assert_eq!(human_duration(2 * 86_400 + 4 * 3600), "2 d 4 h");
        assert_eq!(
            title_of("t1", Some("Fix login"), "g"),
            ("Fix login".into(), true)
        );
        let long = "word ".repeat(40);
        let (t, has) = title_of("t1", None, &long);
        assert!(!has);
        assert!(t.starts_with("t1 - word word"));
        assert!(t.ends_with("..."));
        assert!(t.chars().count() < 100);
    }

    #[tokio::test]
    async fn the_same_data_and_window_give_the_same_briefing() {
        let pool = crate::testdb::fresh_pool().await;
        job(
            &pool,
            "a",
            "finished",
            json!({"finish": {"status": "done", "at": "2026-11-27T12:00:00Z"}}),
            "2026-11-27T12:00:01Z",
        )
        .await;
        job(
            &pool,
            "b",
            "finished",
            json!({"finish": {"status": "done", "at": "2026-11-27T12:00:00Z"}}),
            "2026-11-27T12:00:01Z",
        )
        .await;
        ask(&pool, "d1", "c", "2026-11-27T09:00:00Z", "open").await;
        job(&pool, "c", "running", json!({}), "2026-11-27T09:00:00Z").await;
        run(&pool, "2026-11-27T10:00:00Z", Some(0.5), Some("chat")).await;
        let (from, to) = (ts("2026-11-27T00:00:00Z"), ts("2026-11-28T00:00:00Z"));
        let one = serde_json::to_value(build(&pool, from, to).await.unwrap()).unwrap();
        let two = serde_json::to_value(build(&pool, from, to).await.unwrap()).unwrap();
        assert_eq!(one, two);
        assert_eq!(one["counts"]["finished"], 2);
        assert_eq!(one["finished"][0]["tree_id"], "a");
    }

    #[tokio::test]
    async fn only_trees_finished_inside_the_window_count_and_failures_are_apart() {
        let pool = crate::testdb::fresh_pool().await;
        job(
            &pool,
            "in",
            "finished",
            json!({"finish": {"status": "done", "at": "2026-11-27T12:00:00Z"}}),
            "2026-11-27T12:00:00Z",
        )
        .await;
        job(
            &pool,
            "old",
            "finished",
            json!({"finish": {"status": "done", "at": "2026-11-20T12:00:00Z"}}),
            "2026-11-20T12:00:00Z",
        )
        .await;
        job(&pool, "bad", "finished", json!({"finish": {"status": "abandoned", "reason": "scope was wrong", "at": "2026-11-27T13:00:00Z"}}), "2026-11-27T13:00:00Z").await;
        let b = build(
            &pool,
            ts("2026-11-27T00:00:00Z"),
            ts("2026-11-28T00:00:00Z"),
        )
        .await
        .unwrap();
        assert_eq!(
            b.finished
                .iter()
                .map(|l| l.tree_id.as_str())
                .collect::<Vec<_>>(),
            vec!["in"]
        );
        assert_eq!(b.failed.len(), 1);
        assert_eq!(b.failed[0].status, "abandoned");
        assert!(b.failed[0].line.sentence.contains("scope was wrong"));
        assert!(!b.finished[0].has_title);
    }

    #[tokio::test]
    async fn a_tree_waiting_on_the_owner_is_always_shown_with_its_full_wait() {
        let pool = crate::testdb::fresh_pool().await;
        job(
            &pool,
            "w",
            "running",
            json!({"branches": {"api": {"node_id": "n9", "state": "building"}}}),
            "2026-11-10T00:00:00Z",
        )
        .await;
        sqlx::query("UPDATE decisions SET node_id = NULL")
            .execute(&pool)
            .await
            .unwrap();
        ask(&pool, "d1", "w", "2026-11-25T00:00:00Z", "open").await;
        sqlx::query("UPDATE decisions SET node_id = 'n9' WHERE id = 'd1'")
            .execute(&pool)
            .await
            .unwrap();
        ask(&pool, "d2", "w", "2026-11-26T00:00:00Z", "answered").await;
        // The window starts long after the question was asked.
        let b = build(
            &pool,
            ts("2026-11-27T00:00:00Z"),
            ts("2026-11-28T00:00:00Z"),
        )
        .await
        .unwrap();
        assert_eq!(b.waiting.len(), 1);
        let w = &b.waiting[0];
        assert_eq!(w.decision_id, "d1");
        assert_eq!(w.wait_secs, 3 * 86_400);
        assert_eq!(w.wait_human, "3 d 0 h");
        assert_eq!(w.branch.as_deref(), Some("api"));
        assert_eq!(w.open_decisions, 1);
    }

    #[tokio::test]
    async fn brakes_are_counted_by_cause_inside_the_window() {
        let pool = crate::testdb::fresh_pool().await;
        let at = "2026-11-27T10:00:00Z";
        brake(&pool, "cap", "hourly cap", at).await;
        brake(&pool, "daily-cap", "daily cap", at).await;
        brake(
            &pool,
            "pause:2026-11-27T11:00:00Z",
            "plan limit reached",
            at,
        )
        .await;
        brake(
            &pool,
            "pause:2026-11-27T11:00:00Z",
            "paused (failure breaker)",
            at,
        )
        .await;
        brake(&pool, "cap", "too old", "2026-11-01T10:00:00Z").await;
        let b = build(
            &pool,
            ts("2026-11-27T00:00:00Z"),
            ts("2026-11-28T00:00:00Z"),
        )
        .await
        .unwrap()
        .brakes;
        assert_eq!(
            (b.hourly_cap, b.daily_cap, b.plan_limit, b.breaker, b.total),
            (1, 1, 1, 1, 4)
        );
    }

    #[tokio::test]
    async fn spend_is_split_by_origin_and_tree_runs_are_their_own() {
        let pool = crate::testdb::fresh_pool().await;
        job(&pool, "t", "running", json!({}), "2026-11-27T00:00:00Z").await;
        let tree_run = run(&pool, "2026-11-27T10:00:00Z", Some(1.25), None).await;
        run(&pool, "2026-11-27T10:05:00Z", Some(0.25), Some("chat")).await;
        run(&pool, "2026-11-27T10:06:00Z", None, Some("chat")).await;
        run(&pool, "2026-11-01T10:06:00Z", Some(9.0), Some("chat")).await;
        sqlx::query(
            "INSERT INTO work_nodes (id, root_id, depth, kind, title, goal, status, created_at, updated_at, run_id, tree_job_id) \
             VALUES ('n', 't', 0, 'root', 't', 'g', 'running', 'x', 'x', ?1, 't')",
        )
        .bind(tree_run.to_string())
        .execute(&pool)
        .await
        .unwrap();
        let s = build(
            &pool,
            ts("2026-11-27T00:00:00Z"),
            ts("2026-11-28T00:00:00Z"),
        )
        .await
        .unwrap()
        .spend;
        assert_eq!(s.runs, 3);
        assert_eq!(s.unmeasured_runs, 1);
        assert!((s.usd - 1.5).abs() < 1e-9);
        let origins: Vec<(&str, i64)> = s
            .by_origin
            .iter()
            .map(|o| (o.origin.as_str(), o.runs))
            .collect();
        assert_eq!(origins, vec![("chat", 2), ("tree", 1)]);
    }

    #[tokio::test]
    async fn the_window_is_the_last_day_until_a_visit_and_then_since_it() {
        let pool = crate::testdb::fresh_pool().await;
        let now = ts("2026-11-28T10:00:30Z");
        let (from, _, defaulted) = window_for(&pool, now).await.unwrap();
        assert!(defaulted);
        assert_eq!(from, ts("2026-11-27T10:00:30Z"));
        mark_seen(&pool, ts("2026-11-28T08:00:00Z")).await.unwrap();
        let (from, to, defaulted) = window_for(&pool, now).await.unwrap();
        assert!(!defaulted);
        assert_eq!((from, to), (ts("2026-11-28T08:00:00Z"), now));
    }

    #[tokio::test]
    async fn a_shown_briefing_is_stored_once_per_minute_and_reopenable() {
        let pool = crate::testdb::fresh_pool().await;
        let (id, body) = current(&pool, ts("2026-11-28T10:00:05Z")).await.unwrap();
        let (again, same) = current(&pool, ts("2026-11-28T10:00:50Z")).await.unwrap();
        assert_eq!(id, again);
        assert_eq!(body, same);
        assert_eq!(body["window"]["to"], "2026-11-28T10:00:00.000Z");
        let stored = crate::tree_journal::load_snapshot(&pool, id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(stored.body, body);
        let (next, _) = current(&pool, ts("2026-11-28T10:01:05Z")).await.unwrap();
        assert_ne!(next, id);
    }

    #[tokio::test]
    async fn an_open_decision_older_than_the_last_visit_is_still_in_the_shown_briefing() {
        let pool = crate::testdb::fresh_pool().await;
        // Old tree: no title, so the id plus a shortened goal stands in (no backfill).
        job(
            &pool,
            "old-tree",
            "running",
            json!({}),
            "2026-11-20T00:00:00Z",
        )
        .await;
        ask(&pool, "d1", "old-tree", "2026-11-20T01:00:00Z", "open").await;
        mark_seen(&pool, ts("2026-11-28T09:00:00Z")).await.unwrap();
        let (_, body) = current(&pool, ts("2026-11-28T10:00:30Z")).await.unwrap();
        assert_eq!(body["window"]["from"], "2026-11-28T09:00:00.000Z");
        assert_eq!(body["counts"]["waiting"], 1);
        let w = &body["waiting"][0];
        assert_eq!(w["tree_id"], "old-tree");
        assert_eq!(w["has_title"], false);
        assert!(w["title"].as_str().unwrap().starts_with("old-tree - Make"));
        // The wait runs from the decision's creation to the window end, not from the last visit.
        let expected = (ts("2026-11-28T10:00:00Z") - ts("2026-11-20T01:00:00Z")).num_seconds();
        assert_eq!(w["wait_secs"], expected);
        assert_eq!(w["since"], "2026-11-20T01:00:00Z");
    }

    #[tokio::test]
    async fn building_a_briefing_starts_no_run_and_a_stored_snapshot_never_changes() {
        let pool = crate::testdb::fresh_pool().await;
        run(&pool, "2026-11-28T09:00:00Z", Some(1.0), Some("chat")).await;
        let count = || async {
            sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM runs")
                .fetch_one(&pool)
                .await
                .unwrap()
        };
        let before = count().await;
        let (id, body) = current(&pool, ts("2026-11-28T10:00:05Z")).await.unwrap();
        assert_eq!(count().await, before, "a briefing must not start a run");
        // Data that arrives after the briefing was shown does not alter its snapshot.
        run(&pool, "2026-11-28T09:30:00Z", Some(5.0), Some("chat")).await;
        let stored = crate::tree_journal::load_snapshot(&pool, id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(stored.body, body);
        assert_eq!(stored.window_to, ts("2026-11-28T10:00:00Z"));
        assert_eq!(stored.window_from, ts("2026-11-27T10:00:00Z"));
    }

    #[tokio::test]
    async fn seen_marks_the_single_global_visit_and_the_next_window_starts_there() {
        let pool = crate::testdb::fresh_pool().await;
        let (id, _) = current(&pool, ts("2026-11-28T10:00:05Z")).await.unwrap();
        let shown = crate::tree_journal::load_snapshot(&pool, id)
            .await
            .unwrap()
            .unwrap();
        assert!(mark_seen(&pool, shown.window_to).await.unwrap());
        // A second shell dismissing an older briefing does not move the mark back.
        assert!(!mark_seen(&pool, ts("2026-11-28T09:00:00Z")).await.unwrap());
        let (_, body) = current(&pool, ts("2026-11-28T12:00:10Z")).await.unwrap();
        assert_eq!(body["window"]["from"], "2026-11-28T10:00:00.000Z");
        assert_eq!(body["window"]["defaulted"], false);
    }

    #[tokio::test]
    async fn old_finished_jobs_are_not_loaded_but_open_and_recent_ones_are() {
        let pool = crate::testdb::fresh_pool().await;
        let fin = |at: &str| json!({"finish": {"status": "done", "at": at}});
        job(
            &pool,
            "old-done",
            "finished",
            fin("2026-01-01T00:00:00Z"),
            "2026-01-01T00:00:00Z",
        )
        .await;
        job(
            &pool,
            "old-open",
            "running",
            json!({}),
            "2026-01-01T00:00:00Z",
        )
        .await;
        job(
            &pool,
            "new-done",
            "finished",
            fin("2026-11-28T00:00:00Z"),
            "2026-11-28T00:00:00Z",
        )
        .await;
        let jobs = load_jobs_since(&pool, ts("2026-11-27T00:00:00Z"))
            .await
            .unwrap();
        let ids: Vec<&str> = jobs.iter().map(|j| j.id.as_str()).collect();
        // Fails on the old `load_jobs`, which returned "old-done" too.
        assert_eq!(ids, vec!["new-done", "old-open"]);
        assert_eq!(jobs[0].manifest["finish"]["status"], "done");
    }

    #[tokio::test]
    async fn the_briefing_is_the_same_with_old_history_present() {
        let pool = crate::testdb::fresh_pool().await;
        let fin = json!({"finish": {"status": "done", "at": "2026-11-28T09:00:00Z"}});
        job(&pool, "in", "finished", fin, "2026-11-28T09:00:00Z").await;
        let before = build(
            &pool,
            ts("2026-11-28T00:00:00Z"),
            ts("2026-11-28T12:00:00Z"),
        )
        .await
        .unwrap();
        let old = json!({"finish": {"status": "done", "at": "2026-01-01T00:00:00Z"}});
        job(&pool, "ancient", "finished", old, "2026-01-01T00:00:00Z").await;
        let after = build(
            &pool,
            ts("2026-11-28T00:00:00Z"),
            ts("2026-11-28T12:00:00Z"),
        )
        .await
        .unwrap();
        assert_eq!(before, after);
        assert_eq!(after.counts.finished, 1);
    }
}
