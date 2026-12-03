//! The exam's tests, split by what they check. The fixtures more than one of them needs live here;
//! each child module reaches them (and everything `exam` imports) through `use super::*`.

use super::*;
use chrono::{TimeZone, Utc};
use serde_json::json;

mod calibration;
mod design;
mod expiry;
mod filter;
mod gate;
mod history;
mod kit;
mod launch;
mod launch_config;
mod protocol_v3;
mod recurrence;
mod rounds;
mod scoring;
mod sprt;
mod sprt_sim;
mod stats;
mod suspension;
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

// ---- round runner -------------------------------------------------------------------------------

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
           (layer, scope_kind, scope_id, source, kind, title, body, fingerprint, status, trial, created_at)
         VALUES ('procedural', 'area', ?, 'owner', 'memory', ?, 'a body', ?, 'active', 1, '2026-11-30T00:00:00+00:00')",
    )
    .bind(area)
    .bind(title)
    .bind(crate::knowledge::title_fingerprint(title))
    .execute(pool)
    .await
    .unwrap()
    .last_insert_rowid()
}

/// `n` research tasks: prompt "question i", key "answer i".
async fn seed_research_tasks(pool: &sqlx::SqlitePool, n: usize) {
    for i in 0..n {
        let t = NewTask {
            kind: TaskKind::Research,
            prompt: format!("question {i}"),
            answer_key: json!({"answers": [format!("answer {i}")], "quote": "q"}),
            source_ref: None,
        };
        add_task(pool, "research", &t).await.unwrap().unwrap();
    }
}

/// A research area with a subject agent, `n` tasks and one trial row; returns (pool, the row's id).
async fn setup_area_with_tasks(n: usize) -> (sqlx::SqlitePool, i64) {
    let pool = crate::testdb::fresh_pool().await;
    seed_agent(&pool, "subject", Some("research"), "package").await;
    seed_research_tasks(&pool, n).await;
    let k = trial_row(&pool, "research", "Cite the source").await;
    (pool, k)
}

async fn setup_area_with_tasks_no_subject(n: usize) -> (sqlx::SqlitePool, i64) {
    let pool = crate::testdb::fresh_pool().await;
    seed_research_tasks(&pool, n).await;
    let k = trial_row(&pool, "research", "Cite the source").await;
    (pool, k)
}

enum Script {
    /// "question i" is answered right only with the principle for the listed rows; for every other row
    /// it is answered right in both conditions when `i` is even and wrong in both when odd, so such a
    /// row has an informative round and a gain of exactly 0.
    OnlyFor(Vec<i64>),
    Panic,
    CorrectOnlyWithPrinciple,
    FailOnNthCall(usize),
    /// Every call answers this text, whatever the task and the condition.
    Always(String),
}

/// A scripted [`ExamRunner`]: "question i" is answered "answer i" only when the principle is present.
struct ScriptedRunner {
    script: Script,
    calls: std::sync::atomic::AtomicUsize,
    seen: std::sync::Mutex<Vec<(Option<i64>, String)>>,
    /// The row of the last "with" call: the "without" call of a pair follows it and has no row of its own.
    last_with: std::sync::Mutex<Option<i64>>,
}

impl ScriptedRunner {
    fn new(script: Script) -> Self {
        Self {
            script,
            calls: Default::default(),
            seen: Default::default(),
            last_with: Default::default(),
        }
    }
    fn always(text: &str) -> Self {
        Self::new(Script::Always(text.to_string()))
    }
    fn panicking() -> Self {
        Self::new(Script::Panic)
    }
    fn answering_correctly_only_with_principle() -> Self {
        Self::new(Script::CorrectOnlyWithPrinciple)
    }
    fn correct_only_with_principle_of(rows: &[i64]) -> Self {
        Self::new(Script::OnlyFor(rows.to_vec()))
    }
    fn recording() -> Self {
        Self::answering_correctly_only_with_principle()
    }
    fn failing_on_nth_call(n: usize) -> Self {
        Self::new(Script::FailOnNthCall(n))
    }
    fn calls(&self) -> usize {
        self.calls.load(std::sync::atomic::Ordering::SeqCst)
    }
    fn seen(&self) -> Vec<(Option<i64>, String)> {
        self.seen.lock().unwrap().clone()
    }
}

#[async_trait::async_trait]
impl ExamRunner for ScriptedRunner {
    async fn run(
        &self,
        subject: &str,
        principle: Option<&Principle>,
        task_prompt: &str,
    ) -> Result<ExamOutput, String> {
        let nth = self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
        self.seen
            .lock()
            .unwrap()
            .push((principle.map(|p| p.id), task_prompt.to_string()));
        let text = match self.script {
            Script::Panic => panic!("no agent run was expected"),
            Script::Always(ref text) => text.clone(),
            Script::FailOnNthCall(n) if nth == n => return Err("the run broke".into()),
            Script::OnlyFor(ref winners) => {
                let index: i64 = task_prompt.trim_start_matches("question ").parse().unwrap();
                let owner = match principle {
                    Some(p) => {
                        *self.last_with.lock().unwrap() = Some(p.id);
                        Some(p.id)
                    }
                    None => *self.last_with.lock().unwrap(),
                };
                let winner = owner.is_some_and(|id| winners.contains(&id));
                let right = if winner {
                    principle.is_some()
                } else {
                    index % 2 == 0
                };
                if right {
                    task_prompt.replace("question", "answer")
                } else {
                    "no idea".to_string()
                }
            }
            _ if principle.is_some() => task_prompt.replace("question", "answer"),
            _ => "no idea".to_string(),
        };
        Ok(ExamOutput {
            text,
            run_id: None,
            // A complete synthetic audit: the database refuses a valid-looking row without one.
            audit: Some(LaunchAudit {
                subject: subject.to_string(),
                principle_id: principle.map(|p| p.id),
                principle_hash: principle.map(|p| format!("hash-{}", p.id)),
                runner: Some("scripted".to_string()),
                model: Some("scripted-model".to_string()),
                effort: None,
                prompt_hash: format!("prompt-{}-{}", principle.is_some(), task_prompt),
                context_hash: context_hash(task_prompt),
            }),
        })
    }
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
