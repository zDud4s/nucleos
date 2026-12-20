//! Reads and writes of the `decision_events` log and its cursors.
//!
//! `kind` is `decision_kind::kind_of(question)`. `owner_bound` is, in a `decision.created`,
//! `auto_resolve::is_owner_only(kind)` (no automatic resolver may answer it); in a
//! `decision.answered`, `decision_kind::wants_owner(answer)` (the answer says "this is the
//! owner's"). `branch` is not derivable from the `decisions` row and is `null` in v1.

use std::time::Duration;

use chrono::{DateTime, SecondsFormat, Utc};
use serde::Serialize;
use sqlx::{SqliteConnection, SqlitePool};

/// Longest `question` carried by an event, in chars.
pub const QUESTION_HEAD_CHARS: usize = 300;
/// Retention: events older than this go (never below [`KEEP_MIN`], never above a live cursor).
pub const RETAIN_DAYS: i64 = 30;
/// Retention: the newest events always kept.
pub const KEEP_MIN: i64 = 5000;
/// The detector's own watermark; not a subscriber.
pub const DETECTOR_CURSOR: &str = "detector";
/// The detector's scan floor: every `decision.created` event at or below it is settled (its
/// decision is answered, obsolete or gone), so a pass only looks above it.
pub const DETECTOR_SCAN_CURSOR: &str = "detector_scan";

/// One logged event, as the JSON line of the payload.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, sqlx::FromRow)]
pub struct Event {
    pub seq: i64,
    pub event: String,
    pub decision_id: String,
    pub tree_id: Option<String>,
    pub branch: Option<String>,
    pub node_id: Option<String>,
    pub kind: String,
    pub owner_bound: bool,
    pub origin: Option<String>,
    #[sqlx(rename = "question_head")]
    pub question: String,
    pub reopened: bool,
    pub created_at: String,
    /// Triage class (`noise`, `technical`, `owner`); `None` while unclassified.
    pub triage_class: Option<String>,
    /// The answer a triage run proposed (never applied); `None` when it proposed none.
    pub proposed_answer: Option<String>,
}

impl Event {
    /// The one-line JSON of the payload.
    pub fn to_json(&self) -> String {
        serde_json::to_string(self).unwrap_or_default()
    }
}

/// Server-side filters. Empty = everything.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Filter {
    pub owner_only: bool,
    pub kinds: Vec<String>,
    /// Triage classes to keep. An event with no class (triage failed, was off or has not run)
    /// always passes: the filter fails open.
    pub classes: Vec<String>,
}

impl Filter {
    pub fn matches(&self, e: &Event) -> bool {
        (!self.owner_only || e.owner_bound)
            && (self.kinds.is_empty() || self.kinds.contains(&e.kind))
            && (self.classes.is_empty()
                || e.triage_class
                    .as_ref()
                    .is_none_or(|class| self.classes.contains(class)))
    }
}

/// A read: the matching events, and the `seq` the reader may resume from. `last_seq` advances over
/// events the filter dropped, so the reader never rescans them.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Page {
    pub events: Vec<Event>,
    pub last_seq: i64,
    /// `since` was older than the oldest retained event: the log lost some in between.
    pub truncated: bool,
}

pub(super) fn stamp(at: DateTime<Utc>) -> String {
    at.to_rfc3339_opts(SecondsFormat::Millis, true)
}

/// First line of the question (tag removed), cut at [`QUESTION_HEAD_CHARS`].
pub(super) fn question_head(question: &str) -> String {
    let body = crate::tree_job::decision_kind::strip_tag(question);
    body.lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .unwrap_or("")
        .chars()
        .take(QUESTION_HEAD_CHARS)
        .collect()
}

/// A new event, before it has a `seq`.
pub(super) struct NewEvent<'a> {
    pub event: &'a str,
    pub decision_id: &'a str,
    pub tree_id: Option<&'a str>,
    pub node_id: Option<&'a str>,
    pub kind: &'a str,
    pub owner_bound: bool,
    pub origin: Option<&'a str>,
    pub question_head: &'a str,
    pub reopened: bool,
    pub triage_class: Option<&'a str>,
    pub proposed_answer: Option<&'a str>,
}

/// Appends one event; returns its `seq`.
pub(super) async fn insert(
    conn: &mut SqliteConnection,
    e: &NewEvent<'_>,
    at: DateTime<Utc>,
) -> sqlx::Result<i64> {
    let res = sqlx::query(
        "INSERT INTO decision_events
           (event, decision_id, tree_id, branch, node_id, kind, owner_bound, origin,
            question_head, reopened, created_at, triage_class, proposed_answer)
         VALUES (?, ?, ?, NULL, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(e.event)
    .bind(e.decision_id)
    .bind(e.tree_id)
    .bind(e.node_id)
    .bind(e.kind)
    .bind(e.owner_bound)
    .bind(e.origin)
    .bind(e.question_head)
    .bind(e.reopened)
    .bind(stamp(at))
    .bind(e.triage_class)
    .bind(e.proposed_answer)
    .execute(conn)
    .await?;
    Ok(res.last_insert_rowid())
}

/// Highest `seq` in the log (0 when empty). `since` omitted means "from here".
pub async fn latest_seq(pool: &SqlitePool) -> sqlx::Result<i64> {
    let max: Option<i64> = sqlx::query_scalar("SELECT MAX(seq) FROM decision_events")
        .fetch_one(pool)
        .await?;
    Ok(max.unwrap_or(0))
}

/// Up to `limit` events with `seq > since` that pass `filter`, oldest first.
pub async fn read_since(
    pool: &SqlitePool,
    since: i64,
    limit: usize,
    filter: &Filter,
) -> sqlx::Result<Page> {
    let limit = limit.max(1);
    let batch = limit.max(200) as i64;
    let mut last_seq = since;
    let mut events = Vec::new();
    'scan: loop {
        let rows: Vec<Event> = sqlx::query_as(
            "SELECT seq, event, decision_id, tree_id, branch, node_id, kind, owner_bound, \
             origin, question_head, reopened, created_at, triage_class, proposed_answer \
             FROM decision_events WHERE seq > ? ORDER BY seq LIMIT ?",
        )
        .bind(last_seq)
        .bind(batch)
        .fetch_all(pool)
        .await?;
        let exhausted = (rows.len() as i64) < batch;
        for row in rows {
            let seq = row.seq;
            if filter.matches(&row) {
                events.push(row);
            }
            last_seq = seq;
            if events.len() >= limit {
                break 'scan;
            }
        }
        if exhausted {
            break;
        }
    }
    let truncated = since > 0 && {
        let min: Option<i64> = sqlx::query_scalar("SELECT MIN(seq) FROM decision_events")
            .fetch_one(pool)
            .await?;
        min.is_some_and(|min| min > since + 1)
    };
    Ok(Page {
        events,
        last_seq,
        truncated,
    })
}

/// [`read_since`], and when nothing matches, waits up to `wait` for the detector to publish news
/// (a woken reader that still finds nothing keeps waiting out the remaining time). Returns at once
/// when there are events or the log was truncated under `since`.
pub async fn wait_for_events(
    pool: &SqlitePool,
    since: i64,
    limit: usize,
    filter: &Filter,
    wait: Duration,
) -> sqlx::Result<Page> {
    let deadline = tokio::time::Instant::now() + wait;
    // Subscribed before the first read: an event landing between read and wait still wakes us.
    let mut rx = super::kick::subscribe();
    let mut since = since;
    loop {
        let page = read_since(pool, since, limit, filter).await?;
        if !page.events.is_empty() || page.truncated {
            return Ok(page);
        }
        // Scanned-but-filtered events move the resume point, so they are not rescanned.
        since = page.last_seq;
        if tokio::time::timeout_at(deadline, rx.changed())
            .await
            .is_err()
        {
            return Ok(Page {
                events: Vec::new(),
                last_seq: since,
                truncated: false,
            });
        }
    }
}

/// The subscriber's cursor: the last `seq` it finished (0 when it never advanced).
pub async fn cursor(pool: &SqlitePool, name: &str) -> sqlx::Result<i64> {
    let seq: Option<i64> =
        sqlx::query_scalar("SELECT seq FROM decision_event_cursors WHERE name = ?")
            .bind(name)
            .fetch_optional(pool)
            .await?;
    Ok(seq.unwrap_or(0))
}

/// Moves the cursor of `name` to `seq`; never backwards.
pub async fn advance(pool: &SqlitePool, name: &str, seq: i64) -> sqlx::Result<()> {
    let mut conn = pool.acquire().await?;
    set_cursor(&mut conn, name, seq).await
}

pub(super) async fn set_cursor(
    conn: &mut SqliteConnection,
    name: &str,
    seq: i64,
) -> sqlx::Result<()> {
    sqlx::query(
        "INSERT INTO decision_event_cursors (name, seq, updated_at) VALUES (?, ?, ?)
         ON CONFLICT(name) DO UPDATE
           SET seq = MAX(seq, excluded.seq), updated_at = excluded.updated_at",
    )
    .bind(name)
    .bind(seq)
    .bind(stamp(Utc::now()))
    .execute(conn)
    .await?;
    Ok(())
}

/// Retention. Deletes events that are older than [`RETAIN_DAYS`] **and** not among the newest
/// [`KEEP_MIN`], and never one above the lowest subscriber cursor touched in the last
/// [`RETAIN_DAYS`] (the detector's watermark is not a subscriber). It also keeps the last
/// `decision.created` of a decision that is still open or answered: the detector rebuilds each
/// decision's state from it. Returns the number deleted.
pub async fn prune(pool: &SqlitePool, now: DateTime<Utc>) -> sqlx::Result<u64> {
    let cutoff = stamp(now - chrono::Duration::days(RETAIN_DAYS));
    let min_cursor: Option<i64> = sqlx::query_scalar(
        "SELECT MIN(seq) FROM decision_event_cursors
         WHERE name != ? AND name != ? AND updated_at >= ?",
    )
    .bind(DETECTOR_CURSOR)
    .bind(DETECTOR_SCAN_CURSOR)
    .bind(&cutoff)
    .fetch_one(pool)
    .await?;
    let ceiling = latest_seq(pool).await? - KEEP_MIN;
    let ceiling = min_cursor.map_or(ceiling, |c| c.min(ceiling));
    let res = sqlx::query(
        "DELETE FROM decision_events AS e
         WHERE e.seq <= ? AND e.created_at < ?
           AND e.event != 'decision.triaged'
           AND NOT (e.event = 'decision.created'
                    AND e.seq = (SELECT MAX(seq) FROM decision_events
                                 WHERE decision_id = e.decision_id
                                   AND event != 'decision.triaged')
                    AND EXISTS (SELECT 1 FROM decisions d WHERE d.id = e.decision_id
                                AND d.status IN ('open', 'answered')))",
    )
    .bind(ceiling)
    .bind(&cutoff)
    .execute(pool)
    .await?;
    Ok(res.rows_affected())
}
