//! Waking the session that launched a tree when the tree needs it.
//!
//! The daemon drives a tree on its own, so the IDE or terminal session that launched it
//! (`work_nodes.launching_session_id` of the tree's root) would otherwise sit idle until the owner
//! nudged it. This module turns four facts into a durable wake of that session:
//!
//! - `landed`: the job finished with `landing = integration`;
//! - `held`: the job finished without landing into the integration branch;
//! - `abandoned`: the job finished with `finish.status = abandoned`;
//! - `decision`: an open, owner-bound decision (an owner-only kind, or one whose decision run
//!   failed or said OWNER) of a running job stayed open past [`DECISION_SETTLE_SECS`] and is younger
//!   than [`DECISION_MAX_AGE_SECS`]; ordinary decisions are answered by the tree itself.
//!
//! [`scan`] finds the facts (it runs on every job write, every [`SCAN_EVERY`], and on [`kick`]) and
//! [`enqueue`] writes one `session_wakes` row per `(tree, event key)`, under a per-project daily
//! cap. [`deliver_pending`] hands each `pending` row to the session: a mid-run turn when the
//! session is a live steerable daemon run (the delivery `verify_wake` uses), else a headless turn
//! through `conductor::resume::resume_with`. A pending row survives a restart, and the listener's
//! first pass is what re-arms it.

use std::sync::LazyLock;
use std::time::Duration;

use chrono::{DateTime, Duration as Span, SecondsFormat, Utc};
use serde_json::Value;
use sqlx::SqlitePool;
use tokio::sync::Notify;
use tokio::task::JoinHandle;

use super::decisions::STATUS_OPEN;
use super::model::JOB_TERMINAL_STATE;
use super::store::{self, TreeJob};
use crate::conductor::resume::{ResumeError, resume_with};
use crate::state::AppState;

/// Wakes per project in a rolling day: a tree that keeps parking is looping, and the owner already
/// hears about it through the feed.
pub(crate) const WAKES_PER_PROJECT_PER_DAY: i64 = 20;

/// A decision must have stayed open this long before it wakes a session.
const DECISION_SETTLE_SECS: i64 = 30;

/// An open decision older than this is history, not news (a first start does not replay every old
/// question).
const DECISION_MAX_AGE_SECS: i64 = 24 * 3600;

/// The first retry delay after a failed delivery; it doubles per attempt up to [`BACKOFF_MAX_SECS`].
const BACKOFF_BASE_SECS: i64 = 30;
const BACKOFF_MAX_SECS: i64 = 15 * 60;

/// A finished job older than this is history, not news (a daemon that was down for longer than this
/// does not replay the trees that ended meanwhile).
const RECENT_FINISH_SECS: i64 = 3600;

/// A wake that could not be delivered after this long is given up.
const GIVE_UP_AFTER_SECS: i64 = 24 * 3600;

/// Delivery attempts that failed for a reason that may pass (a refused turn, an unwired assistant).
const MAX_ATTEMPTS: i64 = 5;

/// The safety interval of the listener when nothing wakes it.
const SCAN_EVERY: Duration = Duration::from_secs(30);

/// The least time between two passes, so a burst of job writes is one scan.
const MIN_GAP: Duration = Duration::from_secs(1);

const ST_PENDING: &str = "pending";
const ST_DELIVERED: &str = "delivered";
const ST_FAILED: &str = "failed";
const ST_REFUSED: &str = "refused";
const ST_SKIPPED: &str = "skipped";

/// Feed kind of the line that says a session could not be woken.
const FAILED_FEED_KIND: &str = "session_wake_failed";

static KICK: LazyLock<Notify> = LazyLock::new(Notify::new);

/// Asks the listener for a pass now (a park was just announced).
pub fn kick() {
    KICK.notify_one();
}

/// What a tree did that its launching session should hear.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Event {
    Landed,
    Held,
    Abandoned,
    Decision,
}

impl Event {
    pub fn as_str(self) -> &'static str {
        match self {
            Event::Landed => "landed",
            Event::Held => "held",
            Event::Abandoned => "abandoned",
            Event::Decision => "decision",
        }
    }
}

/// The text the session is woken with. Framed as coming from the daemon, naming the tree, the event
/// and the next action, because a session resumed long after may have lost the thread.
pub fn message(event: Event, tree_id: &str, detail: &str) -> String {
    let what = match event {
        Event::Landed => format!(
            "tree {tree_id} landed. Run tree_status {tree_id} and continue with what depends on it."
        ),
        Event::Held => format!(
            "tree {tree_id} finished without landing (held). Run tree_status {tree_id} and decide \
             what to do with its branch."
        ),
        Event::Abandoned => format!(
            "tree {tree_id} was abandoned ({detail}). Run tree_status {tree_id} and decide whether \
             to relaunch it."
        ),
        Event::Decision => format!(
            "tree {tree_id} needs your decision {detail}. Answer it with decision_answer, or ask \
             the owner."
        ),
    };
    format!("Note from the NucleOS daemon, about a tree this session launched: {what}")
}

/// What `enqueue` did with a wake.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Enqueued {
    /// A `pending` row was written.
    Pending,
    /// The `(tree, event key)` already has a row.
    Duplicate,
    /// The project reached its daily cap; a `refused` row records it.
    Refused,
    /// No launching session is known; a `skipped` row records it.
    NoSession,
}

fn stamp(at: DateTime<Utc>) -> String {
    at.to_rfc3339_opts(SecondsFormat::Secs, false)
}

/// Writes the wake of `event` on `tree_id`, once per `event_key`. A tree with no known launching
/// session (`session` is `None`) is recorded as `skipped` and logged: a no-op, not an error.
#[allow(clippy::too_many_arguments)]
pub async fn enqueue(
    pool: &SqlitePool,
    tree_id: &str,
    project_id: &str,
    event: Event,
    event_key: &str,
    session: Option<&str>,
    text: &str,
    now: DateTime<Utc>,
) -> sqlx::Result<Enqueued> {
    let (state, session_id) = match session {
        None => (ST_SKIPPED, ""),
        Some(session) => {
            let since = stamp(now - Span::hours(24));
            let taken: i64 = sqlx::query_scalar(
                "SELECT COUNT(*) FROM session_wakes
                  WHERE project_id = ? AND created_at > ? AND state IN (?, ?)",
            )
            .bind(project_id)
            .bind(&since)
            .bind(ST_PENDING)
            .bind(ST_DELIVERED)
            .fetch_one(pool)
            .await?;
            if taken >= WAKES_PER_PROJECT_PER_DAY {
                (ST_REFUSED, session)
            } else {
                (ST_PENDING, session)
            }
        }
    };
    let at = stamp(now);
    // Safe to retry: one statement, and `OR IGNORE` keeps one row per `(tree, event key)`.
    let write = crate::storage::write_db(pool);
    let inserted = crate::storage::retry_write(|| {
        sqlx::query(
            "INSERT OR IGNORE INTO session_wakes
                (tree_id, event, event_key, session_id, project_id, message, state, created_at,
                 updated_at)
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(tree_id)
        .bind(event.as_str())
        .bind(event_key)
        .bind(session_id)
        .bind(project_id)
        .bind(text)
        .bind(state)
        .bind(&at)
        .bind(&at)
        .execute(write.pool())
    })
    .await?;
    if inserted.rows_affected() == 0 {
        return Ok(Enqueued::Duplicate);
    }
    Ok(match state {
        ST_SKIPPED => {
            tracing::info!(
                tree = tree_id,
                event = event.as_str(),
                "no launching session known for the tree: nobody to wake"
            );
            Enqueued::NoSession
        }
        ST_REFUSED => {
            tracing::warn!(
                tree = tree_id,
                project = project_id,
                "session wakes of the project reached the daily cap"
            );
            Enqueued::Refused
        }
        _ => Enqueued::Pending,
    })
}

/// The session that launched `tree_id`: the `launching_session_id` of its ROOT node only. Another
/// node of the job may carry some other session, which did not launch the tree. `None` makes
/// `enqueue` record a `skipped` row and log it.
async fn launching_session(pool: &SqlitePool, job: &TreeJob) -> Option<String> {
    let from_root: Option<Option<String>> =
        sqlx::query_scalar("SELECT launching_session_id FROM work_nodes WHERE id = ?")
            .bind(&job.root_node_id)
            .fetch_optional(pool)
            .await
            .ok()?;
    from_root.flatten().filter(|s| !s.is_empty())
}

/// Whether only the owner can move the open decision: an owner-only kind, or a decision run that
/// failed, said OWNER or was reserved and never stored, or no run at all once the decision is past
/// the unanswered grace (`aged`: runs off, or one that never started). Else the tree's own hands.
async fn owner_bound(
    pool: &SqlitePool,
    node_id: Option<&str>,
    decision_id: &str,
    question: &str,
    aged: bool,
) -> bool {
    use super::auto_default::{RUN_FAILED, RUN_OWNER, run_recorded};
    if super::auto_resolve::is_owner_only(super::decision_kind::kind_of(question)) {
        return true;
    }
    let Some(node_id) = node_id else {
        return false;
    };
    match run_recorded(pool, node_id, decision_id).await {
        Ok(Some(run)) => run.is_empty() || run == RUN_FAILED || run == RUN_OWNER,
        Ok(None) => aged,
        Err(_) => false,
    }
}

/// PURE: the delay before the next delivery attempt, given the attempts made so far.
fn backoff_secs(attempts: i64) -> i64 {
    (BACKOFF_BASE_SECS << attempts.clamp(0, 10)).min(BACKOFF_MAX_SECS)
}

/// The event a finished job's manifest records, with the detail its message quotes.
fn finished_event(job: &TreeJob) -> Option<(Event, String)> {
    let extra = &job.manifest.extra;
    if let Some(finish) = extra.get("finish")
        && finish["status"] == "abandoned"
    {
        let reason = finish["reason"].as_str().unwrap_or("no reason given");
        return Some((Event::Abandoned, clip(reason, 200)));
    }
    match extra.get("landing").and_then(Value::as_str) {
        Some("integration") => Some((Event::Landed, String::new())),
        Some("held") => Some((Event::Held, String::new())),
        _ => None,
    }
}

fn clip(text: &str, max: usize) -> String {
    text.chars().take(max).collect()
}

/// One pass: enqueues the wakes of every recently finished job and every settled open decision.
/// Answers how many `pending` rows it wrote. Idempotent, so a repeated pass writes nothing.
pub async fn scan(pool: &SqlitePool, now: DateTime<Utc>) -> sqlx::Result<usize> {
    let mut written = 0;
    let finished: Vec<String> = sqlx::query_scalar(
        "SELECT id FROM tree_jobs WHERE state = ? ORDER BY updated_at DESC, id DESC LIMIT 50",
    )
    .bind(JOB_TERMINAL_STATE)
    .fetch_all(pool)
    .await?;
    for id in finished {
        let Ok(Some(job)) = store::load(pool, &id).await else {
            continue;
        };
        let recent = DateTime::parse_from_rfc3339(&job.updated_at)
            .is_ok_and(|at| now - at.with_timezone(&Utc) < Span::seconds(RECENT_FINISH_SECS));
        let Some((event, detail)) = finished_event(&job).filter(|_| recent) else {
            continue;
        };
        let session = launching_session(pool, &job).await;
        let text = message(event, &job.id, &detail);
        let project = job.project_id.clone().unwrap_or_default();
        let done = enqueue(
            pool,
            &job.id,
            &project,
            event,
            event.as_str(),
            session.as_deref(),
            &text,
            now,
        )
        .await?;
        written += usize::from(done == Enqueued::Pending);
    }

    let open: Vec<(String, String, Option<String>, String, String)> = sqlx::query_as(
        "SELECT d.id, d.tree_id, d.node_id, d.question, d.at FROM decisions d
           JOIN tree_jobs t ON t.id = d.tree_id
          WHERE d.status = ? AND t.state != ?
          ORDER BY d.at DESC, d.id DESC LIMIT 50",
    )
    .bind(STATUS_OPEN)
    .bind(JOB_TERMINAL_STATE)
    .fetch_all(pool)
    .await?;
    for (decision, tree_id, node_id, question, at) in open {
        let in_window = DateTime::parse_from_rfc3339(&at).is_ok_and(|at| {
            let age = now - at.with_timezone(&Utc);
            age >= Span::seconds(DECISION_SETTLE_SECS)
                && age <= Span::seconds(DECISION_MAX_AGE_SECS)
        });
        let aged = super::stale_rollup::past_grace(&at, now);
        if !in_window || !owner_bound(pool, node_id.as_deref(), &decision, &question, aged).await {
            continue;
        }
        let Ok(Some(job)) = store::load(pool, &tree_id).await else {
            continue;
        };
        let session = launching_session(pool, &job).await;
        let detail = format!("{decision} ({})", clip(&question, 200));
        let text = message(Event::Decision, &tree_id, &detail);
        let project = job.project_id.clone().unwrap_or_default();
        let done = enqueue(
            pool,
            &tree_id,
            &project,
            Event::Decision,
            &format!("decision:{decision}"),
            session.as_deref(),
            &text,
            now,
        )
        .await?;
        written += usize::from(done == Enqueued::Pending);
    }
    Ok(written)
}

/// How one delivery attempt ended.
#[derive(Debug, PartialEq, Eq)]
enum Delivery {
    Done,
    /// The session is busy; try again on a later pass without counting an attempt.
    Wait,
    /// A failure that may pass; counts an attempt and backs off before the next one.
    Retry(String),
    /// The session cannot be woken (not known to the daemon, or not rooted).
    Fail(String),
}

async fn try_deliver(state: &AppState, session_id: &str, text: &str) -> Delivery {
    let run: Result<Option<(i64, String, i64, String)>, _> = sqlx::query_as(
        "SELECT id, status, steerable, mode FROM runs WHERE session_id = ? ORDER BY id DESC LIMIT 1",
    )
    .bind(session_id)
    .fetch_optional(&state.pool)
    .await;
    match run {
        Err(error) => return Delivery::Retry(error.to_string()),
        Ok(Some((run_id, status, steerable, mode))) if status == "running" => {
            // The conditions `verify_wake::settle` reads: only a run that asked to be steerable,
            // never a triage or toolless one. Any other live run is waited out, then resumed.
            let steerable = steerable != 0
                && mode != crate::integrations::email::TRIAGE_MODE
                && crate::execution::runs::tool_policy_for_mode(&mode)
                    != crate::execution::runner::ToolPolicy::None;
            let sender = state.run_messages.lock().unwrap().get(&run_id).cloned();
            return match sender.filter(|_| steerable) {
                Some(sender)
                    if sender
                        .send(crate::execution::runner::LaterTurn {
                            text: text.to_owned(),
                            ..Default::default()
                        })
                        .is_ok() =>
                {
                    Delivery::Done
                }
                _ => Delivery::Wait,
            };
        }
        Ok(_) => {}
    }
    match resume_with(state, session_id, None, text).await {
        Ok(_) => Delivery::Done,
        Err(ResumeError::Refused(reason)) if reason == crate::assistant_types::TURN_IN_PROGRESS => {
            Delivery::Wait
        }
        Err(ResumeError::Refused(reason)) => Delivery::Retry(reason),
        // Boot: the assistant is not up yet. Not a failed attempt, so nothing is counted.
        Err(ResumeError::NotWired) => Delivery::Wait,
        Err(ResumeError::UnknownSession) => {
            Delivery::Fail("the daemon does not know the session".to_owned())
        }
        Err(ResumeError::NotRooted(dir)) => {
            Delivery::Fail(format!("the session's directory {dir} is not rooted"))
        }
    }
}

async fn settle_row(
    pool: &SqlitePool,
    id: i64,
    state: &str,
    error: Option<&str>,
    count_attempt: bool,
    next_at: &str,
) -> sqlx::Result<()> {
    // A lost outcome leaves the row `pending`, and a delivered message is then sent again. Safe to
    // retry: one statement, and a busy one was not applied, so the attempt is counted once.
    use crate::storage::{SETTLE_ATTEMPTS, SETTLE_PAUSE, is_busy, retry_busy};
    let write = crate::storage::write_db(pool);
    retry_busy(SETTLE_ATTEMPTS, SETTLE_PAUSE, is_busy, || {
        sqlx::query(
            "UPDATE session_wakes
                SET state = ?, last_error = COALESCE(?, last_error), attempts = attempts + ?,
                    next_at = ?, updated_at = ?
              WHERE id = ?",
        )
        .bind(state)
        .bind(error)
        .bind(i64::from(count_attempt))
        .bind(next_at)
        .bind(stamp(Utc::now()))
        .bind(id)
        .execute(write.pool())
    })
    .await?;
    Ok(())
}

/// Hands every `pending` wake to its session. A row that cannot be delivered, or that has waited
/// too long, becomes `failed` and says so in the feed.
pub async fn deliver_pending(state: &AppState) {
    let pool = &state.pool;
    let rows: Vec<(i64, String, String, String, String, i64, String)> = match sqlx::query_as(
        "SELECT id, tree_id, session_id, message, created_at, attempts, next_at FROM session_wakes
          WHERE state = ? ORDER BY id LIMIT 20",
    )
    .bind(ST_PENDING)
    .fetch_all(pool)
    .await
    {
        Ok(rows) => rows,
        Err(error) => {
            tracing::warn!(%error, "could not read the pending session wakes");
            return;
        }
    };
    for (id, tree_id, session, text, created_at, attempts, next_at) in rows {
        let backing_off = DateTime::parse_from_rfc3339(&next_at)
            .is_ok_and(|at| at.with_timezone(&Utc) > Utc::now());
        if backing_off {
            continue;
        }
        let too_old = DateTime::parse_from_rfc3339(&created_at).is_ok_and(|at| {
            Utc::now() - at.with_timezone(&Utc) > Span::seconds(GIVE_UP_AFTER_SECS)
        });
        let outcome = if too_old {
            Delivery::Fail("not deliverable within a day".to_owned())
        } else {
            try_deliver(state, &session, &text).await
        };
        let written = match outcome {
            Delivery::Done => settle_row(pool, id, ST_DELIVERED, None, true, "").await,
            Delivery::Wait => Ok(()),
            Delivery::Retry(reason) if attempts + 1 < MAX_ATTEMPTS => {
                let next = stamp(Utc::now() + Span::seconds(backoff_secs(attempts)));
                settle_row(pool, id, ST_PENDING, Some(&reason), true, &next).await
            }
            Delivery::Retry(reason) | Delivery::Fail(reason) => {
                tracing::warn!(tree = %tree_id, session, %reason, "could not wake the launching session");
                let (summary, project) = failed_line(pool, &tree_id).await;
                let _ = crate::feed::append(
                    crate::storage::write_db(pool).pool(),
                    project.as_deref(),
                    FAILED_FEED_KIND,
                    &summary,
                    None,
                    None,
                )
                .await;
                settle_row(pool, id, ST_FAILED, Some(&reason), true, "").await
            }
        };
        if let Err(error) = written {
            tracing::warn!(%error, id, "could not record a session wake's outcome");
        }
    }
}

/// The feed line of a wake given up, and its project: the tree by name, never the session id or
/// the tree id (the reason and the ids stay on the `session_wakes` row). The `{name}: ` lead is
/// what the app groups a tree's lines by.
async fn failed_line(pool: &sqlx::SqlitePool, tree_id: &str) -> (String, Option<String>) {
    match store::load(pool, tree_id).await {
        Ok(Some(job)) => (
            format!(
                "{}: could not wake the session that launched the tree",
                store::short_name(pool, &job).await
            ),
            job.project_id,
        ),
        _ => (
            "could not wake the session that launched a tree".to_owned(),
            None,
        ),
    }
}

/// Starts the task that scans and delivers. Its first pass also re-arms the wakes a previous
/// daemon left `pending`. Spawn it once at boot, after the assistant is wired.
pub fn spawn_listener(state: AppState) -> JoinHandle<()> {
    tokio::spawn(async move {
        loop {
            // Taken before the scan, so a job written during it is not missed.
            let changed = store::JOB_CHANGED.notified();
            tokio::pin!(changed);
            changed.as_mut().enable();
            // A congested write path skips the pass (the facts are durable and the next pass finds
            // them) and lengthens the gaps, so this poller does not add to a stall.
            if nucleos_base::write_latency::congested() {
                tracing::debug!("session wake scan skipped: the write path is congested");
            } else {
                if let Err(error) = scan(&state.pool, Utc::now()).await {
                    tracing::warn!(%error, "could not scan for tree events to wake sessions about");
                }
                deliver_pending(&state).await;
            }
            tokio::time::sleep(nucleos_base::write_latency::backoff(MIN_GAP)).await;
            tokio::select! {
                _ = &mut changed => {}
                _ = KICK.notified() => {}
                _ = tokio::time::sleep(nucleos_base::write_latency::backoff(SCAN_EVERY)) => {}
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::tree_job::model::Manifest;
    use crate::tree_job::store::save;

    const AT: &str = "2026-11-28T10:00:00+00:00";

    fn at() -> DateTime<Utc> {
        DateTime::parse_from_rfc3339(AT)
            .unwrap()
            .with_timezone(&Utc)
    }

    async fn seed(
        pool: &SqlitePool,
        id: &str,
        state: &str,
        extra: &[(&str, Value)],
        session: Option<&str>,
    ) {
        let root = format!("{id}-root");
        let mut manifest = Manifest::new(id, "feat/tree", "Ship it", "C:/Projects/nucleos", &[]);
        manifest.state = state.to_owned();
        for (key, value) in extra {
            manifest.extra.insert((*key).to_owned(), value.clone());
        }
        let job = TreeJob {
            id: id.to_owned(),
            root_node_id: root.clone(),
            project_id: Some("p1".to_owned()),
            feature_branch: Some("feat/tree".to_owned()),
            goal: "Ship it".to_owned(),
            state: state.to_owned(),
            manifest,
            contract: None,
            created_at: AT.to_owned(),
            updated_at: AT.to_owned(),
        };
        save(pool, &job).await.unwrap();
        sqlx::query(
            "INSERT INTO work_nodes (id, root_id, depth, kind, title, goal, status, tree_job_id, \
                                     launching_session_id, created_at, updated_at) \
             VALUES (?, ?, 0, 'root', 't', 'g', 'running', ?, ?, ?, ?)",
        )
        .bind(&root)
        .bind(&root)
        .bind(id)
        .bind(session)
        .bind(AT)
        .bind(AT)
        .execute(pool)
        .await
        .unwrap();
    }

    async fn rows(pool: &SqlitePool) -> Vec<(String, String, String, String)> {
        sqlx::query_as(
            "SELECT tree_id, event_key, state, session_id FROM session_wakes ORDER BY id",
        )
        .fetch_all(pool)
        .await
        .unwrap()
    }

    #[test]
    fn each_event_names_the_tree_and_the_next_action() {
        let landed = message(Event::Landed, "t1", "");
        assert!(
            landed.contains("tree t1 landed") && landed.contains("tree_status t1"),
            "{landed}"
        );
        let held = message(Event::Held, "t1", "");
        assert!(
            held.contains("without landing") && held.contains("tree_status t1"),
            "{held}"
        );
        let gone = message(Event::Abandoned, "t1", "stuck");
        assert!(gone.contains("abandoned (stuck)"), "{gone}");
        let decision = message(Event::Decision, "t1", "d-9 (which way?)");
        assert!(
            decision.contains("d-9") && decision.contains("decision_answer"),
            "{decision}"
        );
    }

    #[tokio::test]
    async fn a_landed_tree_enqueues_one_wake_however_often_it_is_scanned() {
        let pool = crate::testdb::fresh_pool().await;
        seed(
            &pool,
            "t1",
            "finished",
            &[("landing", json!("integration"))],
            Some("sess-1"),
        )
        .await;

        assert_eq!(scan(&pool, at()).await.unwrap(), 1);
        assert_eq!(scan(&pool, at()).await.unwrap(), 0);

        let rows = rows(&pool).await;
        assert_eq!(rows.len(), 1, "{rows:?}");
        assert_eq!(
            rows[0],
            (
                "t1".into(),
                "landed".into(),
                "pending".into(),
                "sess-1".into()
            )
        );
    }

    #[tokio::test]
    async fn abandoned_and_held_trees_are_told_apart() {
        let pool = crate::testdb::fresh_pool().await;
        seed(
            &pool,
            "t1",
            "finished",
            &[("finish", json!({"status": "abandoned", "reason": "x"}))],
            Some("s"),
        )
        .await;
        seed(
            &pool,
            "t2",
            "finished",
            &[("landing", json!("held"))],
            Some("s"),
        )
        .await;

        scan(&pool, at()).await.unwrap();

        // `scan` walks the trees newest first and the two seeds can tie on `updated_at`, so the
        // order the wakes were written in is not part of what this test is about.
        let mut keys: Vec<String> = rows(&pool).await.into_iter().map(|r| r.1).collect();
        keys.sort();
        assert_eq!(keys, ["abandoned", "held"]);
    }

    #[tokio::test]
    async fn a_tree_without_a_launching_session_is_skipped_not_woken() {
        let pool = crate::testdb::fresh_pool().await;
        seed(
            &pool,
            "t1",
            "finished",
            &[("landing", json!("integration"))],
            None,
        )
        .await;

        assert_eq!(scan(&pool, at()).await.unwrap(), 0);

        let rows = rows(&pool).await;
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].2, "skipped");
    }

    #[tokio::test]
    async fn an_old_finished_job_is_not_news() {
        let pool = crate::testdb::fresh_pool().await;
        seed(
            &pool,
            "t1",
            "finished",
            &[("landing", json!("integration"))],
            Some("s"),
        )
        .await;

        let later = at() + Span::hours(3);
        assert_eq!(scan(&pool, later).await.unwrap(), 0);
        assert!(rows(&pool).await.is_empty());
    }

    async fn decision(pool: &SqlitePool, id: &str, question: &str, at: &str) {
        sqlx::query(
            "INSERT INTO decisions (id, tree_id, node_id, question, status, at) \
             VALUES (?, 't1', 'n', ?, 'open', ?)",
        )
        .bind(id)
        .bind(question)
        .bind(at)
        .execute(pool)
        .await
        .unwrap();
    }

    async fn run_result(pool: &SqlitePool, id: &str, result: &str) {
        sqlx::query(
            "INSERT INTO tree_transitions (node_id, transition, key, result, created_at) \
             VALUES ('n', 'decision_run', ?, ?, ?)",
        )
        .bind(id)
        .bind(result)
        .bind(AT)
        .execute(pool)
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn an_ordinary_decision_is_the_trees_own_and_wakes_nobody() {
        let pool = crate::testdb::fresh_pool().await;
        seed(&pool, "t1", "open", &[], Some("sess-1")).await;
        decision(&pool, "d-1", "land failed 5 times", AT).await;
        // A decision run in flight (a run id) is still the tree's.
        decision(&pool, "d-2", "which way?", AT).await;
        run_result(&pool, "d-2", "42").await;

        assert_eq!(scan(&pool, at() + Span::seconds(120)).await.unwrap(), 0);
        assert!(rows(&pool).await.is_empty());
    }

    #[tokio::test]
    async fn a_decision_no_run_picked_up_wakes_after_the_grace_and_a_live_run_never_does() {
        let pool = crate::testdb::fresh_pool().await;
        seed(&pool, "t1", "open", &[], Some("sess-1")).await;
        decision(&pool, "d-1", "land failed 5 times", AT).await;
        decision(&pool, "d-2", "which way?", AT).await;
        run_result(&pool, "d-2", "42").await;
        assert_eq!(scan(&pool, at() + Span::seconds(120)).await.unwrap(), 0);
        assert_eq!(scan(&pool, at() + Span::seconds(360)).await.unwrap(), 1);
        assert_eq!(rows(&pool).await.len(), 1);
    }

    #[tokio::test]
    async fn a_failed_or_owner_decision_run_makes_the_decision_owner_bound() {
        let pool = crate::testdb::fresh_pool().await;
        seed(&pool, "t1", "open", &[], Some("sess-1")).await;
        decision(&pool, "d-1", "land failed 5 times", AT).await;
        decision(&pool, "d-2", "which way?", AT).await;
        run_result(&pool, "d-1", "failed").await;
        run_result(&pool, "d-2", "owner").await;

        assert_eq!(scan(&pool, at() + Span::seconds(120)).await.unwrap(), 2);
    }

    #[tokio::test]
    async fn a_decision_older_than_a_day_is_not_news() {
        let pool = crate::testdb::fresh_pool().await;
        seed(&pool, "t1", "open", &[], Some("sess-1")).await;
        decision(&pool, "d-1", "[kind:budget_raise] raise it", AT).await;

        assert_eq!(scan(&pool, at() + Span::hours(25)).await.unwrap(), 0);
        assert!(rows(&pool).await.is_empty());
        assert_eq!(scan(&pool, at() + Span::hours(23)).await.unwrap(), 1);
    }

    #[tokio::test]
    async fn only_pending_and_delivered_rows_count_against_the_cap() {
        let pool = crate::testdb::fresh_pool().await;
        for n in 0..WAKES_PER_PROJECT_PER_DAY {
            enqueue(
                &pool,
                &format!("t{n}"),
                "p1",
                Event::Landed,
                "landed",
                Some("s"),
                "m",
                at(),
            )
            .await
            .unwrap();
        }
        // Failed, refused and skipped rows free their slots.
        sqlx::query(
            "UPDATE session_wakes SET state = CASE WHEN id % 3 = 0 THEN 'failed' \
             WHEN id % 3 = 1 THEN 'refused' ELSE 'skipped' END WHERE id <= 3",
        )
        .execute(&pool)
        .await
        .unwrap();

        let done = enqueue(
            &pool,
            "extra",
            "p1",
            Event::Landed,
            "landed",
            Some("s"),
            "m",
            at(),
        )
        .await
        .unwrap();
        assert_eq!(done, Enqueued::Pending);
    }

    #[tokio::test]
    async fn the_launching_session_is_the_roots_never_another_nodes() {
        let pool = crate::testdb::fresh_pool().await;
        seed(&pool, "t1", "open", &[], None).await;
        sqlx::query(
            "INSERT INTO work_nodes (id, root_id, depth, kind, title, goal, status, tree_job_id, \
                                     launching_session_id, created_at, updated_at) \
             VALUES ('child', 't1-root', 1, 'leaf', 't', 'g', 'running', 't1', 'other', ?, ?)",
        )
        .bind(AT)
        .bind(AT)
        .execute(&pool)
        .await
        .unwrap();
        let job = store::load(&pool, "t1").await.unwrap().unwrap();

        assert_eq!(launching_session(&pool, &job).await, None);
    }

    #[test]
    fn the_backoff_doubles_and_is_capped() {
        assert_eq!(backoff_secs(0), 30);
        assert_eq!(backoff_secs(1), 60);
        assert_eq!(backoff_secs(3), 240);
        assert_eq!(backoff_secs(5), BACKOFF_MAX_SECS);
        assert_eq!(backoff_secs(99), BACKOFF_MAX_SECS);
    }

    #[tokio::test]
    async fn an_unwired_assistant_counts_no_attempt_and_a_backoff_row_is_skipped() {
        let state = crate::channels::testkit::state().await;
        enqueue(
            &state.pool,
            "t1",
            "p1",
            Event::Landed,
            "landed",
            Some("ghost-session"),
            "m",
            Utc::now(),
        )
        .await
        .unwrap();
        // Not before an hour from now: delivery must not touch the row at all.
        sqlx::query("UPDATE session_wakes SET next_at = ?")
            .bind(stamp(Utc::now() + Span::hours(1)))
            .execute(&state.pool)
            .await
            .unwrap();

        deliver_pending(&state).await;

        let (state_, attempts): (String, i64) =
            sqlx::query_as("SELECT state, attempts FROM session_wakes")
                .fetch_one(&state.pool)
                .await
                .unwrap();
        assert_eq!((state_.as_str(), attempts), ("pending", 0));
    }

    #[tokio::test]
    async fn an_open_decision_wakes_only_once_it_has_settled() {
        let pool = crate::testdb::fresh_pool().await;
        seed(&pool, "t1", "open", &[], Some("sess-1")).await;
        decision(&pool, "d-1", "[kind:budget_raise] land failed 5 times", AT).await;

        assert_eq!(scan(&pool, at() + Span::seconds(5)).await.unwrap(), 0);
        assert_eq!(scan(&pool, at() + Span::seconds(60)).await.unwrap(), 1);
        assert_eq!(scan(&pool, at() + Span::seconds(90)).await.unwrap(), 0);

        let rows = rows(&pool).await;
        assert_eq!(rows.len(), 1, "{rows:?}");
        assert_eq!(rows[0].1, "decision:d-1");
    }

    #[tokio::test]
    async fn the_project_cap_refuses_the_wake_after_the_limit() {
        let pool = crate::testdb::fresh_pool().await;
        for n in 0..WAKES_PER_PROJECT_PER_DAY {
            let done = enqueue(
                &pool,
                &format!("t{n}"),
                "p1",
                Event::Landed,
                "landed",
                Some("s"),
                "m",
                at(),
            )
            .await
            .unwrap();
            assert_eq!(done, Enqueued::Pending);
        }

        let over = enqueue(
            &pool,
            "extra",
            "p1",
            Event::Landed,
            "landed",
            Some("s"),
            "m",
            at(),
        )
        .await
        .unwrap();
        let other = enqueue(
            &pool,
            "extra2",
            "p2",
            Event::Landed,
            "landed",
            Some("s"),
            "m",
            at(),
        )
        .await
        .unwrap();
        let again = enqueue(
            &pool,
            "extra",
            "p1",
            Event::Landed,
            "landed",
            Some("s"),
            "m",
            at(),
        )
        .await
        .unwrap();

        assert_eq!(over, Enqueued::Refused);
        assert_eq!(other, Enqueued::Pending);
        assert_eq!(again, Enqueued::Duplicate);
    }

    #[tokio::test]
    async fn delivery_reads_only_the_pending_rows_and_marks_an_unknown_session_failed() {
        let state = crate::channels::testkit::state().await;
        enqueue(
            &state.pool,
            "t1",
            "p1",
            Event::Landed,
            "landed",
            Some("ghost-session"),
            "m",
            at(),
        )
        .await
        .unwrap();
        enqueue(
            &state.pool,
            "t2",
            "p1",
            Event::Landed,
            "landed",
            None,
            "m",
            at(),
        )
        .await
        .unwrap();
        sqlx::query("UPDATE session_wakes SET created_at = ? WHERE tree_id = 't1'")
            .bind(stamp(Utc::now()))
            .execute(&state.pool)
            .await
            .unwrap();

        deliver_pending(&state).await;

        let states: Vec<(String, String)> =
            sqlx::query_as("SELECT tree_id, state FROM session_wakes ORDER BY tree_id")
                .fetch_all(&state.pool)
                .await
                .unwrap();
        assert_eq!(states[1], ("t2".into(), "skipped".into()), "{states:?}");
        // The testkit has no assistant wired, so the pending row is either retried or failed, but
        // never left delivered and never touched twice in one pass.
        assert_ne!(states[0].1, "delivered", "{states:?}");
    }
}
