//! The detector: the source of truth of the log. It compares `decisions` with the last event
//! logged per decision and appends the difference. It imports nothing about actions or channels.
//!
//! - `decision.created`: an `open` row with no event yet, or whose last event is
//!   `decision.answered` (a reopen by `park`; `reopened = 1`).
//! - `decision.answered`: an `answered` row whose last event is `decision.created`.
//! - `obsolete`, deleted, and answered-before-ever-seen rows: no event.
//!
//! A pass reads without the write lock, then appends in one short transaction; it is idempotent.
//! Events of one pass are ordered by `decisions.at`, then `rowid`.
//!
//! The read is incremental: open decisions come from the `decisions_status` index, answered ones
//! from the `decision.created` events above a persisted floor (`detector_scan` cursor).

use std::time::Duration;

use chrono::Utc;
use sqlx::SqlitePool;

use super::store::{self, NewEvent};
use super::{ANSWERED, CREATED, TRIAGED, kick};
use crate::tree_job::{auto_resolve, decision_kind};

/// Default period of the safety-net sweep, seconds.
pub const DEFAULT_SWEEP_SECS: u64 = 5;
/// Env var overriding it.
pub const SWEEP_ENV: &str = "NUCLEOS_DECISION_EVENTS_SWEEP_SECS";

#[derive(sqlx::FromRow)]
pub(super) struct Candidate {
    id: String,
    tree_id: Option<String>,
    node_id: Option<String>,
    question: String,
    answer: Option<String>,
    origin: Option<String>,
    status: String,
    last_event: Option<String>,
    /// Seq of the `decision.created` event when it is the decision's last event, else 0.
    created_seq: i64,
    at: String,
    row: i64,
    triage_class: Option<String>,
    proposed_answer: Option<String>,
}

impl Candidate {
    /// The class an event carries: `unclassified` (a failed or disabled triage) is no class.
    fn class(&self) -> Option<&str> {
        self.triage_class
            .as_deref()
            .filter(|c| crate::tree_job::decision_triage::Class::parse(c).is_some())
    }

    /// Open, never triaged and young enough: the triage worker may still settle it, so its
    /// `decision.created` waits (fail open once the hold is over).
    fn held(&self, hold_secs: u64, now: chrono::DateTime<Utc>) -> bool {
        hold_secs > 0
            && self.status == "open"
            && self.triage_class.is_none()
            && chrono::DateTime::parse_from_rfc3339(&self.at)
                .is_ok_and(|at| (now - at.with_timezone(&Utc)).num_seconds() < hold_secs as i64)
    }
}

/// What the read phase found: the work, and where the scan floor may move to.
pub(super) struct Scan {
    pub(super) rows: Vec<Candidate>,
    pub(super) floor: i64,
    pub(super) new_floor: i64,
}

const COLUMNS: &str = "d.id, d.tree_id, d.node_id, d.question, d.answer, d.origin, d.status,
                d.at, d.rowid AS row, d.triage_class, d.proposed_answer";

/// The read phase: no write lock. Finds the decisions that need an event.
/// - open ones whose last event is absent or `decision.answered`;
/// - answered ones whose last event is `decision.created`, found by scanning the created events
///   above the persisted floor (partial index `decision_events_created`).
///
/// The floor then moves up to just below the oldest created event whose decision is still open.
pub(super) async fn scan(pool: &SqlitePool) -> sqlx::Result<Scan> {
    let floor = store::cursor(pool, store::DETECTOR_SCAN_CURSOR).await?;
    let latest = store::latest_seq(pool).await?;
    let open: Vec<Candidate> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT {COLUMNS}, 0 AS created_seq,
                (SELECT event FROM decision_events WHERE decision_id = d.id
                   AND event != 'decision.triaged' ORDER BY seq DESC LIMIT 1) AS last_event
         FROM decisions d WHERE d.status = 'open'"
    )))
    .fetch_all(pool)
    .await?;
    let created: Vec<Candidate> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT {COLUMNS}, e.seq AS created_seq, e.event AS last_event
         FROM decision_events e JOIN decisions d ON d.id = e.decision_id
         WHERE e.event = 'decision.created' AND e.seq > ? AND e.seq <= ?
           AND e.seq = (SELECT MAX(seq) FROM decision_events
                          WHERE decision_id = e.decision_id AND event != 'decision.triaged')"
    )))
    .bind(floor)
    .bind(latest)
    .fetch_all(pool)
    .await?;
    let held = created
        .iter()
        .filter(|c| c.status == "open")
        .map(|c| c.created_seq)
        .min();
    let new_floor = held.map_or(latest, |s| s - 1).max(floor);
    let hold = super::triage_hold_secs();
    let now = Utc::now();
    let mut rows: Vec<Candidate> = open
        .into_iter()
        .filter(|c| c.last_event.as_deref() != Some(CREATED) && !c.held(hold, now))
        .chain(created.into_iter().filter(|c| c.status == "answered"))
        .collect();
    rows.sort_by(|a, b| (&a.at, a.row).cmp(&(&b.at, b.row)));
    Ok(Scan {
        rows,
        floor,
        new_floor,
    })
}

/// One detection pass. Returns the events appended. The read happens before the write lock is
/// taken; the transaction covers only the inserts (each re-checked against its decision's last
/// event, so a concurrent pass cannot double-append).
pub async fn run_once(pool: &SqlitePool) -> sqlx::Result<usize> {
    let created = emit_state_events(pool).await?;
    let triaged = emit_triaged(pool).await?;
    if triaged > 0 {
        kick::publish(store::latest_seq(pool).await?);
    }
    Ok(created + triaged)
}

/// `decision.triaged`, once per `decision.created`, for an open decision a triage run classified.
/// It is appended after the created event (which already carries the class when triage settled
/// first), so a reader of the filtered stream sees the class either way.
async fn emit_triaged(pool: &SqlitePool) -> sqlx::Result<usize> {
    let rows: Vec<Candidate> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT {COLUMNS}, 0 AS created_seq, NULL AS last_event
         FROM decisions d
         WHERE d.status = 'open' AND d.triage_class IN ('noise', 'technical', 'owner')
           AND (SELECT event FROM decision_events WHERE decision_id = d.id AND event != '{TRIAGED}'
                ORDER BY seq DESC LIMIT 1) = '{CREATED}'
           AND NOT EXISTS (SELECT 1 FROM decision_events t
                           WHERE t.decision_id = d.id AND t.event = '{TRIAGED}'
                             AND t.seq > (SELECT MAX(seq) FROM decision_events c
                                          WHERE c.decision_id = d.id AND c.event = '{CREATED}'))
         ORDER BY d.at, d.rowid"
    )))
    .fetch_all(pool)
    .await?;
    if rows.is_empty() {
        return Ok(0);
    }
    let mut tx = crate::storage::begin_write(pool).await?;
    let now = Utc::now();
    let mut done = 0;
    for row in &rows {
        let kind = decision_kind::kind_of(&row.question);
        store::insert(
            &mut tx,
            &NewEvent {
                event: TRIAGED,
                decision_id: &row.id,
                tree_id: row.tree_id.as_deref(),
                node_id: row.node_id.as_deref(),
                kind,
                owner_bound: auto_resolve::is_owner_only(kind),
                origin: row.origin.as_deref(),
                question_head: &store::question_head(&row.question),
                reopened: false,
                triage_class: row.class(),
                proposed_answer: row.proposed_answer.as_deref(),
            },
            now,
        )
        .await?;
        done += 1;
    }
    tx.commit().await?;
    Ok(done)
}

async fn emit_state_events(pool: &SqlitePool) -> sqlx::Result<usize> {
    let Scan {
        rows,
        floor,
        new_floor,
    } = scan(pool).await?;
    if rows.is_empty() {
        if new_floor > floor {
            store::advance(pool, store::DETECTOR_SCAN_CURSOR, new_floor).await?;
        }
        return Ok(0);
    }
    let mut tx = crate::storage::begin_write(pool).await?;
    let now = Utc::now();
    let mut last = None;
    let mut done = 0;
    for row in &rows {
        let current: Option<String> = sqlx::query_scalar(
            "SELECT event FROM decision_events WHERE decision_id = ? AND event != 'decision.triaged'
             ORDER BY seq DESC LIMIT 1",
        )
        .bind(&row.id)
        .fetch_optional(&mut *tx)
        .await?;
        if current != row.last_event {
            continue;
        }
        let kind = decision_kind::kind_of(&row.question);
        let head = store::question_head(&row.question);
        let (event, owner_bound, reopened) = if row.status == "open" {
            (
                CREATED,
                auto_resolve::is_owner_only(kind),
                row.last_event.is_some(),
            )
        } else {
            (
                ANSWERED,
                decision_kind::wants_owner(row.answer.as_deref().unwrap_or("")),
                false,
            )
        };
        let seq = store::insert(
            &mut tx,
            &NewEvent {
                event,
                decision_id: &row.id,
                tree_id: row.tree_id.as_deref(),
                node_id: row.node_id.as_deref(),
                kind,
                owner_bound,
                origin: row.origin.as_deref(),
                question_head: &head,
                reopened,
                triage_class: row.class(),
                proposed_answer: row.proposed_answer.as_deref(),
            },
            now,
        )
        .await?;
        last = Some(seq);
        done += 1;
    }
    if let Some(seq) = last {
        store::set_cursor(&mut tx, store::DETECTOR_CURSOR, seq).await?;
    }
    store::set_cursor(&mut tx, store::DETECTOR_SCAN_CURSOR, new_floor).await?;
    tx.commit().await?;
    if last.is_some() {
        kick::publish(store::latest_seq(pool).await?);
    }
    Ok(done)
}

/// The sweep period: [`SWEEP_ENV`] seconds when set to a positive number, else the default.
pub fn sweep_interval() -> Duration {
    let secs = std::env::var(SWEEP_ENV)
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .filter(|s| *s > 0)
        .unwrap_or(DEFAULT_SWEEP_SECS);
    Duration::from_secs(secs)
}

/// Starts the detector loop (woken by [`kick::notify`], else every sweep period) and, on sweep
/// ticks at most every ten minutes, the retention prune.
pub fn spawn(pool: SqlitePool) {
    spawn_every(pool, sweep_interval());
}

/// [`spawn`] with the sweep period given, so a test can make it too long to matter or very short.
pub(super) fn spawn_every(pool: SqlitePool, interval: Duration) {
    tokio::spawn(async move {
        // Publish what the log already holds, so a reader waiting from "now" starts right.
        if let Ok(seq) = store::latest_seq(&pool).await {
            kick::publish(seq);
        }
        let mut last_prune: Option<tokio::time::Instant> = None;
        loop {
            let swept = tokio::select! {
                () = kick::kicked() => false,
                () = tokio::time::sleep(interval) => true,
            };
            if let Err(error) = run_once(&pool).await {
                tracing::warn!(%error, "decision events: detection pass failed");
            }
            let due = last_prune.is_none_or(|t| t.elapsed() >= Duration::from_secs(600));
            if swept && due {
                last_prune = Some(tokio::time::Instant::now());
                match store::prune(&pool, Utc::now()).await {
                    Ok(0) => {}
                    Ok(n) => tracing::info!(pruned = n, "decision events: retention prune"),
                    Err(error) => tracing::warn!(%error, "decision events: prune failed"),
                }
            }
        }
    });
}
