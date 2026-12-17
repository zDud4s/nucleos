//! The exam's tests, split by what they check. The fixtures more than one of them needs live here;
//! each child module reaches them (and everything `exam` imports) through `use super::*`.

use super::*;
use chrono::{TimeZone, Utc};
use serde_json::json;

mod aa;
mod calibration;
mod design;
mod e2e;
mod expiry;
mod filter;
mod gate;
mod history;
mod kit;
mod launch;
mod launch_config;
mod notices;
mod pairs;
mod protocol_v3;
mod recurrence;
mod scoring;
mod sprt;
mod sprt_sim;
mod stats;
mod suspension;
mod switches;
mod taskgen;
mod tasks;
mod validity;
mod verdict_v3;
mod verdicts;

/// `run_due_with_promotion` with the exam effects live: the tests of promotion, expiry and retirement exercise
/// those effects, whatever the process-wide gate says.
async fn run_due_live(
    pool: &sqlx::SqlitePool,
    runner: &dyn ExamRunner,
    exec: &dyn CodeExec,
    now: chrono::DateTime<chrono::Utc>,
    due: &(dyn Fn(i64) -> bool + Sync),
) -> sqlx::Result<ExamReport> {
    run_due_with_promotion(pool, runner, exec, now, due, ExamPromotion::Active).await
}

/// `expire_area_trials` with the exam live, for the tests of expiry by age and idleness.
async fn expire_live(
    pool: &sqlx::SqlitePool,
    now: chrono::DateTime<chrono::Utc>,
) -> sqlx::Result<usize> {
    expire_area_trials(pool, now, ExamPromotion::Active).await
}

/// A scripted [`CodeExec`]: replies, fails, records the dir it was given, or panics when called.
struct FakeExec {
    reply: Option<Result<String, String>>,
    seen: std::sync::Mutex<Option<std::path::PathBuf>>,
    unavailable: bool,
}

impl FakeExec {
    fn panicking() -> Self {
        Self {
            reply: None,
            seen: Default::default(),
            unavailable: false,
        }
    }
    fn replying(text: &str) -> Self {
        Self {
            reply: Some(Ok(text.to_string())),
            seen: Default::default(),
            unavailable: false,
        }
    }
    fn failing(why: &str) -> Self {
        Self {
            reply: Some(Err(why.to_string())),
            seen: Default::default(),
            unavailable: false,
        }
    }
    /// An exec whose sandboxed run is unavailable on this platform; `run` must never be reached.
    fn unavailable() -> Self {
        Self {
            unavailable: true,
            ..Self::panicking()
        }
    }
    fn recording_dir() -> Self {
        Self::replying("{\"passed\":1,\"total\":1}")
    }
    fn seen_dir(&self) -> Option<std::path::PathBuf> {
        self.seen.lock().unwrap().clone()
    }
}

#[async_trait::async_trait]
impl CodeExec for FakeExec {
    async fn run(
        &self,
        dir: &std::path::Path,
        _timeout: std::time::Duration,
    ) -> Result<String, String> {
        *self.seen.lock().unwrap() = Some(dir.to_path_buf());
        self.reply.clone().expect("run() must not be called")
    }
    fn available(&self) -> bool {
        !self.unavailable
    }
}

// ---- exam runner --------------------------------------------------------------------------------

async fn seed_agent(pool: &sqlx::SqlitePool, id: &str, area: Option<&str>, source: &str) {
    sqlx::query(
        "INSERT INTO agents
           (id, name, speciality, prompt, engine, capabilities, source, package_ref, area, created_at, updated_at)
         VALUES (?, ?, 's', 'p', NULL, '[]', ?, ?, ?, 't', 't')",
    )
    .bind(id)
    .bind(id)
    .bind(source)
    .bind((source == "package").then(|| format!("pkg/{id}")))
    .bind(area)
    .execute(pool)
    .await
    .unwrap();
}

/// `n` runs of `agent`, counted through `run_loadout`.
async fn seed_runs_for_agent(pool: &sqlx::SqlitePool, agent: &str, n: usize) {
    for _ in 0..n {
        let run_id = sqlx::query(
            "INSERT INTO runs (prompt, status, created_at) VALUES ('p', 'completed', 't')",
        )
        .execute(pool)
        .await
        .unwrap()
        .last_insert_rowid();
        sqlx::query("INSERT INTO run_loadout (run_id, agent_id, tools, resolved_at) VALUES (?, ?, '[]', 't')")
            .bind(run_id)
            .bind(agent)
            .execute(pool)
            .await
            .unwrap();
    }
}

/// An active trial row in the area's scope; returns its id.
async fn trial_row(pool: &sqlx::SqlitePool, area: &str, title: &str) -> i64 {
    sqlx::query(
        "INSERT INTO knowledge
           (layer, scope_kind, scope_id, source, kind, title, body, fingerprint, status, trial, created_at, folder_id)
         VALUES ('procedural', 'area', ?, 'owner', 'memory', ?, 'a body', ?, 'active', 1, '2026-11-30T00:00:00+00:00',
                 (SELECT id FROM brain_folders WHERE kind = 'inbox'))",
    )
    .bind(area)
    .bind(title)
    .bind(crate::knowledge::title_fingerprint(title))
    .execute(pool)
    .await
    .unwrap()
    .last_insert_rowid()
}

async fn row_state(pool: &sqlx::SqlitePool, id: i64) -> (String, i64) {
    sqlx::query_as("SELECT status, trial FROM knowledge WHERE id = ?")
        .bind(id)
        .fetch_one(pool)
        .await
        .unwrap()
}

async fn row_status(pool: &sqlx::SqlitePool, id: i64) -> String {
    row_state(pool, id).await.0
}

/// An active trial row of the area that entered its trial at `started`.
async fn trial_row_at(pool: &sqlx::SqlitePool, area: &str, title: &str, started: &str) -> i64 {
    let id = trial_row(pool, area, title).await;
    sqlx::query("UPDATE knowledge SET trial_started_at = ? WHERE id = ?")
        .bind(started)
        .bind(id)
        .execute(pool)
        .await
        .unwrap();
    id
}

async fn set_counts(pool: &sqlx::SqlitePool, id: i64, shown: i64, outcomes: i64, green: i64) {
    sqlx::query(
        "UPDATE knowledge SET shown_count = ?, outcome_count = ?, green_count = ? WHERE id = ?",
    )
    .bind(shown)
    .bind(outcomes)
    .bind(green)
    .bind(id)
    .execute(pool)
    .await
    .unwrap();
}
