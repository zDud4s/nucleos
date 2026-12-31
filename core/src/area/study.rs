//! The study queue: which areas wait for a research pass, and the in-flight guard that keeps one
//! area from being studied twice at once. The queue and the guard are one SQLite transaction each,
//! so a crash leaves either the old state or the new one, never half.

use chrono::{DateTime, Utc};
use sqlx::SqlitePool;

mod ingest;
mod parse;
mod prompt;

use std::sync::Arc;

use super::agent_run::{AgentRunError, AgentText, RunsAgentText};
use crate::embed::Embedder;
use crate::state::AppState;

pub use ingest::{IngestReport, ingest};
#[allow(unused_imports)] // the item types are part of the module's surface
pub use parse::{ParseError, StudyOutput, StudyPrinciple, StudyTask, parse_output};
#[allow(unused_imports)] // the caps are part of the module's surface
pub use prompt::{MAX_PRINCIPLES, MAX_TASKS, STUDY_CONTRACT, STUDY_TARGET, study_task};

/// A study still `running` after this long belongs to a daemon that died: `reset_stale` fails it.
pub const STUDY_STALE_SECS: i64 = 3600;

const REASONS: [&str; 3] = ["new_area", "few_permanent", "stale"];
const ERROR_CHARS: usize = 500;

/// How a claimed study ended.
pub(crate) enum Finish {
    Done,
    Failed(String),
    /// Not the study's fault (a deferral): back to `queued`, to be claimed again.
    Requeue,
}

/// A queue row this process now owns.
pub(crate) struct Claimed {
    pub(crate) id: i64,
    pub(crate) area: String,
    pub(crate) display_name: String,
}

/// Queues a study of `area`. `Ok(false)` when the area is unknown, the reason is not one of the
/// three, or the area already has an open (queued or running) row. There is no cool-down on
/// purpose: a failed study may be retried at once.
pub async fn enqueue_study(pool: &SqlitePool, area: &str, reason: &str) -> sqlx::Result<bool> {
    if !REASONS.contains(&reason) || super::get_area(pool, area).await?.is_none() {
        return Ok(false);
    }
    let done = sqlx::query(
        "INSERT OR IGNORE INTO area_study_queue (area, reason, state, enqueued_at)
         VALUES (?, ?, 'queued', ?)",
    )
    .bind(area)
    .bind(reason)
    .bind(Utc::now().to_rfc3339())
    .execute(pool)
    .await?;
    Ok(done.rows_affected() == 1)
}

/// Fails every `running` row older than `STUDY_STALE_SECS` and frees its area. Returns the count.
pub async fn reset_stale(pool: &SqlitePool, now: DateTime<Utc>) -> sqlx::Result<usize> {
    let cutoff = (now - chrono::Duration::seconds(STUDY_STALE_SECS)).to_rfc3339();
    let mut tx = crate::storage::begin_write(pool).await?;
    sqlx::query(
        "UPDATE areas SET study_in_flight = 0, study_started_at = NULL
         WHERE slug IN (SELECT area FROM area_study_queue
                        WHERE state = 'running' AND started_at < ?)",
    )
    .bind(&cutoff)
    .execute(&mut *tx)
    .await?;
    let done = sqlx::query(
        "UPDATE area_study_queue SET state = 'failed', error = 'stale: reset', finished_at = ?
         WHERE state = 'running' AND started_at < ?",
    )
    .bind(now.to_rfc3339())
    .bind(&cutoff)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(done.rows_affected() as usize)
}

/// Daemon start: nothing can still be running after a restart (its run was interrupted), so every
/// `running` row becomes `failed` and every in-flight flag is cleared.
pub async fn recover_on_start(pool: &SqlitePool) -> sqlx::Result<usize> {
    let mut tx = crate::storage::begin_write(pool).await?;
    let done = sqlx::query(
        "UPDATE area_study_queue SET state = 'failed', error = 'interrupted: daemon restart',
                finished_at = ?
         WHERE state = 'running'",
    )
    .bind(Utc::now().to_rfc3339())
    .execute(&mut *tx)
    .await?;
    sqlx::query(
        "UPDATE areas SET study_in_flight = 0, study_started_at = NULL WHERE study_in_flight = 1",
    )
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(done.rows_affected() as usize)
}

/// Takes the oldest queued row whose area is not already being studied and marks both the row and
/// the area as running, in one transaction.
pub(crate) async fn claim_next(
    pool: &SqlitePool,
    now: DateTime<Utc>,
) -> sqlx::Result<Option<Claimed>> {
    let mut tx = pool.begin().await?;
    let row: Option<(i64, String, String)> = sqlx::query_as(
        "SELECT q.id, q.area, a.display_name
         FROM area_study_queue q JOIN areas a ON a.slug = q.area
         WHERE q.state = 'queued' AND a.study_in_flight = 0
         ORDER BY q.id LIMIT 1",
    )
    .fetch_optional(&mut *tx)
    .await?;
    let Some((id, area, display_name)) = row else {
        return Ok(None);
    };
    let stamp = now.to_rfc3339();
    let flagged = sqlx::query(
        "UPDATE areas SET study_in_flight = 1, study_started_at = ?
         WHERE slug = ? AND study_in_flight = 0",
    )
    .bind(&stamp)
    .bind(&area)
    .execute(&mut *tx)
    .await?;
    if flagged.rows_affected() != 1 {
        return Ok(None);
    }
    sqlx::query("UPDATE area_study_queue SET state = 'running', started_at = ? WHERE id = ?")
        .bind(&stamp)
        .bind(id)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(Some(Claimed {
        id,
        area,
        display_name,
    }))
}

/// Ends a claimed study and frees its area, in one transaction.
pub(crate) async fn finish(
    pool: &SqlitePool,
    claimed: &Claimed,
    outcome: Finish,
    now: DateTime<Utc>,
) -> sqlx::Result<()> {
    let stamp = now.to_rfc3339();
    let mut tx = pool.begin().await?;
    // Every update is guarded by `state = 'running'`: a late finish after `reset_stale` (the row is
    // already failed, the area may be claimed again) touches nothing.
    let ended = match &outcome {
        Finish::Done => {
            sqlx::query(
                "UPDATE area_study_queue SET state = 'done', finished_at = ?
                 WHERE id = ? AND state = 'running'",
            )
            .bind(&stamp)
            .bind(claimed.id)
            .execute(&mut *tx)
            .await?
        }
        Finish::Failed(message) => {
            let message: String = message.chars().take(ERROR_CHARS).collect();
            sqlx::query(
                "UPDATE area_study_queue SET state = 'failed', error = ?, finished_at = ?
                 WHERE id = ? AND state = 'running'",
            )
            .bind(message)
            .bind(&stamp)
            .bind(claimed.id)
            .execute(&mut *tx)
            .await?
        }
        Finish::Requeue => {
            sqlx::query(
                "UPDATE area_study_queue SET state = 'queued', started_at = NULL
                 WHERE id = ? AND state = 'running'",
            )
            .bind(claimed.id)
            .execute(&mut *tx)
            .await?
        }
    };
    if ended.rows_affected() != 1 {
        return Ok(());
    }
    if matches!(outcome, Finish::Done) {
        sqlx::query("UPDATE areas SET last_study_at = ? WHERE slug = ?")
            .bind(&stamp)
            .bind(&claimed.area)
            .execute(&mut *tx)
            .await?;
    }
    sqlx::query("UPDATE areas SET study_in_flight = 0, study_started_at = NULL WHERE slug = ?")
        .bind(&claimed.area)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(())
}

/// How often the study loop looks at the queue.
pub const STUDY_POLL_SECS: u64 = 60;

/// Claims the oldest queued study and runs it. `Ok(true)` when one was claimed and ended one way or
/// another (done, failed or requeued), `Ok(false)` when nothing was queued.
pub async fn run_next_study(state: &AppState) -> sqlx::Result<bool> {
    run_next_study_with(
        &state.pool,
        Arc::new(RunsAgentText::new(state.clone())),
        crate::embed::installed(),
    )
    .await
}

pub async fn run_next_study_with(
    pool: &SqlitePool,
    driver: Arc<dyn AgentText>,
    embedder: Option<Arc<dyn Embedder>>,
) -> sqlx::Result<bool> {
    let Some(claimed) = claim_next(pool, Utc::now()).await? else {
        return Ok(false);
    };
    // The body runs in its own task: a panic comes back as a `JoinError` here instead of unwinding
    // past the cleanup below, so the row is always ended and the in-flight flag always cleared.
    let body_pool = pool.clone();
    let (area, display_name) = (claimed.area.clone(), claimed.display_name.clone());
    let joined = tokio::spawn(async move {
        study_body(
            &body_pool,
            driver.as_ref(),
            embedder.as_deref(),
            &area,
            &display_name,
        )
        .await
    })
    .await;
    let outcome = match joined {
        Ok(outcome) => outcome,
        Err(error) => Finish::Failed(format!("the study task died: {error}")),
    };
    if let Err(error) = finish(pool, &claimed, outcome, Utc::now()).await {
        // One more try; if the database is down the stale reset frees the row within the hour.
        tracing::warn!(area = %claimed.area, "could not end the study, retrying: {error}");
        finish(
            pool,
            &claimed,
            Finish::Failed(format!("could not record the end: {error}")),
            Utc::now(),
        )
        .await?;
    }
    Ok(true)
}

/// The study itself: task, researcher run, parse, ingest. Never panics on its own and never touches
/// the queue; the caller maps the outcome.
async fn study_body(
    pool: &SqlitePool,
    driver: &dyn AgentText,
    embedder: Option<&dyn Embedder>,
    area: &str,
    display_name: &str,
) -> Finish {
    // Permanent principles first, then trial ones: the researcher deepens instead of repeating.
    let titles: Vec<String> = match sqlx::query_scalar(
        "SELECT title FROM knowledge
         WHERE scope_kind = 'area' AND scope_id = ? AND status = 'active'
         ORDER BY trial ASC, id ASC",
    )
    .bind(area)
    .fetch_all(pool)
    .await
    {
        Ok(titles) => titles,
        Err(error) => return Finish::Failed(error.to_string()),
    };
    let task = study_task(area, display_name, &titles);
    let reply = match driver.run("researcher", &task, STUDY_CONTRACT).await {
        Ok(reply) => reply,
        Err(AgentRunError::Deferred(_)) => return Finish::Requeue,
        Err(AgentRunError::Failed(message)) => return Finish::Failed(message),
    };
    let output = match parse_output(&reply) {
        Ok(output) => output,
        Err(error) => return Finish::Failed(format!("the study reply is unusable: {error:?}")),
    };
    match ingest(pool, driver, embedder, area, output).await {
        Ok(_) => Finish::Done,
        Err(message) => Finish::Failed(message),
    }
}

/// Recovers what a dead daemon left running, then studies one queued area per tick. Cloud runs, so
/// no local-gate wrapper.
pub async fn run_study_loop(state: AppState) {
    match recover_on_start(&state.pool).await {
        Ok(0) => {}
        Ok(count) => tracing::info!("failed {count} study run(s) left running by the last daemon"),
        Err(error) => tracing::warn!("could not recover the study queue: {error}"),
    }
    let mut tick = tokio::time::interval(std::time::Duration::from_secs(STUDY_POLL_SECS));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        tick.tick().await;
        if let Err(error) = reset_stale(&state.pool, Utc::now()).await {
            tracing::warn!("could not reset stale studies: {error}");
        }
        // The owner's switches are read at each tick. Study off: nothing is queued or launched, and
        // the exam (which is only effective with study on) does not run either.
        let config = crate::area::settings::current();
        if !config.study_on() {
            continue;
        }
        // Studies run on cloud agents, so queueing them must not depend on the distill model.
        // Idempotent and a cheap read: the guards keep a study from being queued twice.
        if let Err(error) = crate::area::study_trigger::tick(&state.pool, Utc::now()).await {
            tracing::warn!(%error, "could not check the areas for study");
        }
        if let Err(error) = run_next_study(&state).await {
            tracing::warn!("the study loop could not run a study: {error}");
        }
        // Study on, exam off: `run_due` itself does nothing.
        if config.exam_on()
            && let Err(error) = crate::area::exam::run_due(&state).await
        {
            tracing::warn!(%error, "area exam: round failed");
        }
    }
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod writer_tests {
    use super::*;

    /// Both recoveries write on the write connection, so they finish while the shared pool is
    /// exhausted.
    #[tokio::test]
    async fn the_recoveries_write_without_a_shared_connection() {
        let db = crate::storage::TempDb::new().await;
        let pool = crate::storage::open_split_for_test(
            &db.path().join("nucleos.db"),
            std::time::Duration::from_secs(5),
        )
        .await
        .unwrap();
        let mut held = Vec::new();
        for _ in 0..pool.options().get_max_connections() {
            held.push(pool.acquire().await.unwrap());
        }

        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            assert_eq!(reset_stale(&pool, Utc::now()).await.unwrap(), 0);
            assert_eq!(recover_on_start(&pool).await.unwrap(), 0);
        })
        .await
        .expect("a recovery asked the shared pool for a connection");

        drop(held);
        crate::storage::close_pools(&pool).await;
        db.close().await;
    }
}
