//! The detector: the source of truth of the log. It compares `decisions` with the last event
//! logged per decision and appends the difference. It imports nothing about actions or channels.
//!
//! - `decision.created`: an `open` row with no event yet, or whose last event is
//!   `decision.answered` (a reopen by `park`; `reopened = 1`).
//! - `decision.answered`: an `answered` row whose last event is `decision.created`.
//! - `obsolete`, deleted, and answered-before-ever-seen rows: no event.
//!
//! A pass is one transaction and is idempotent. Events of one pass are ordered by `decisions.at`,
//! then `rowid`.

use std::time::Duration;

use chrono::Utc;
use sqlx::SqlitePool;

use super::store::{self, NewEvent};
use super::{ANSWERED, CREATED, kick};
use crate::tree_job::{auto_resolve, decision_kind};

/// Default period of the safety-net sweep, seconds.
pub const DEFAULT_SWEEP_SECS: u64 = 5;
/// Env var overriding it.
pub const SWEEP_ENV: &str = "NUCLEOS_DECISION_EVENTS_SWEEP_SECS";

#[derive(sqlx::FromRow)]
struct Candidate {
    id: String,
    tree_id: Option<String>,
    node_id: Option<String>,
    question: String,
    answer: Option<String>,
    origin: Option<String>,
    status: String,
    last_event: Option<String>,
}

/// One detection pass. Returns the events appended.
pub async fn run_once(pool: &SqlitePool) -> sqlx::Result<usize> {
    let mut tx = crate::storage::begin_write(pool).await?;
    let rows: Vec<Candidate> = sqlx::query_as(
        "SELECT d.id, d.tree_id, d.node_id, d.question, d.answer, d.origin, d.status,
                e.event AS last_event
         FROM decisions d
         LEFT JOIN decision_events e
           ON e.seq = (SELECT MAX(seq) FROM decision_events WHERE decision_id = d.id)
         WHERE (d.status = 'open' AND (e.event IS NULL OR e.event = 'decision.answered'))
            OR (d.status = 'answered' AND e.event = 'decision.created')
         ORDER BY d.at, d.rowid",
    )
    .fetch_all(&mut *tx)
    .await?;
    let now = Utc::now();
    let mut last = None;
    for row in &rows {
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
            &mut *tx,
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
            },
            now,
        )
        .await?;
        last = Some(seq);
    }
    if let Some(seq) = last {
        store::set_cursor(&mut *tx, store::DETECTOR_CURSOR, seq).await?;
    }
    tx.commit().await?;
    if last.is_some() {
        kick::publish(store::latest_seq(pool).await?);
    }
    Ok(rows.len())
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
    tokio::spawn(async move {
        // Publish what the log already holds, so a reader waiting from "now" starts right.
        if let Ok(seq) = store::latest_seq(&pool).await {
            kick::publish(seq);
        }
        let interval = sweep_interval();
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
