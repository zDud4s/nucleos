//! The exam task bank: key validation, pure scoring and the exam constants.
//!
//! Where each kind is scored (spec F7, R7.2 / R7.10), never by an LLM judge:
//! - *coding*: the hidden tests run in a throw-away directory under the OS temp dir, through the
//!   sandboxed Python interpreter (`SandboxPython`, see `coding.rs`); the candidate never sees the
//!   expected answers, and an infrastructure failure is never a score.
//! - *review*: the output is matched against the seeded defects' regexes; score = found / seeded.
//! - *research*: the normalised output must contain one of the cited answers; score 1 or 0.
//!
//! Real use only retires (`real_use.rs`): `credit_rows` records exposure, its green rate is not a
//! promotion criterion and nothing here or in the consolidator promotes on `outcome_count`.

use sqlx::SqlitePool;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TaskKind {
    Coding,
    Review,
    Research,
}

impl TaskKind {
    pub fn as_str(self) -> &'static str {
        match self {
            TaskKind::Coding => "coding",
            TaskKind::Review => "review",
            TaskKind::Research => "research",
        }
    }

    pub fn parse(text: &str) -> Option<Self> {
        match text {
            "coding" => Some(TaskKind::Coding),
            "review" => Some(TaskKind::Review),
            "research" => Some(TaskKind::Research),
            _ => None,
        }
    }
}

pub struct NewTask {
    pub kind: TaskKind,
    pub prompt: String,
    pub answer_key: serde_json::Value,
    pub source_ref: Option<String>,
}

/// Tasks sampled per exam condition and round.
pub const EXAM_K: usize = 5;
/// Gain a principle must beat to be promoted.
pub const EXAM_MARGIN: f64 = 0.2;
/// Finished rounds needed before a verdict.
pub const EXAM_ROUNDS: i64 = 2;
/// Hard cap on rounds before a trial row is given up on.
pub const EXAM_MAX_ROUNDS: i64 = 4;
/// Uninformative rounds tolerated before expiry.
pub const EXAM_MAX_UNINFORMATIVE: i64 = 3;
/// A task with at least this many results that never discriminates is retired.
pub const NON_DISCRIMINATING_MIN_RESULTS: i64 = 4;
/// Days a waiting trial row may wait for the exam.
pub const EXAM_WAIT_MAX_DAYS: i64 = 180;
/// Real-use recurrences that demote a promoted principle.
pub const REAL_USE_RECUR: i64 = 2;

/// The protocol version stamped on every result row the current binary writes. A row below it, or
/// without one (an older binary), is not evidence. The literal 2 in migrations 0360/0361 is this
/// value; a test keeps them equal.
pub const EXAM_PROTOCOL_VERSION: i64 = 2;

/// The protocol version as a string literal, so it can be spliced into `concat!`.
macro_rules! exam_protocol_version {
    () => {
        "2"
    };
}
pub(crate) use exam_protocol_version;

/// The predicate body, every column prefixed by `$p` ("" or "alias."). Private to the two macros
/// below. It is also the text of the partial unique index in migration 0360 and the logic of the
/// `trg_area_exam_results_v2_*` triggers there; `the_valid_index_uses_the_macro_predicate` pins it.
/// Mandatory audit of a v2 row: subject, principle row, runner, model and prompt hash always;
/// `principle_hash` exactly for the "with" condition. `effort` stays optional (a router may leave
/// the engine's default effort unset).
macro_rules! valid_result_body {
    ($p:expr) => {
        concat!(
            $p,
            "invalidated_at IS NULL AND ",
            $p,
            "protocol_version >= ",
            $crate::area::exam::exam_protocol_version!(),
            " AND ",
            $p,
            "subject_agent_id IS NOT NULL",
            " AND ",
            $p,
            "principle_knowledge_id IS NOT NULL",
            " AND ",
            $p,
            "runner IS NOT NULL",
            " AND ",
            $p,
            "model IS NOT NULL",
            " AND ",
            $p,
            "prompt_hash IS NOT NULL",
            " AND ((",
            $p,
            "condition = 'with' AND ",
            $p,
            "principle_hash IS NOT NULL)",
            " OR (",
            $p,
            "condition = 'without' AND ",
            $p,
            "principle_hash IS NULL))"
        )
    };
}

/// THE validity predicate of an exam result: not invalidated, written by a trusted protocol, and
/// carrying the mandatory launch audit. `valid_result_sql!()` is for a query over one table,
/// `valid_result_sql!("r")` qualifies the columns with an alias. A NULL version is not `>= 2`, so
/// old-binary rows are invalid; test the negation as `(<predicate>) IS NOT 1`, never
/// `NOT (<predicate>)` (NULL-unsafe).
macro_rules! valid_result_sql {
    () => {
        $crate::area::exam::valid_result_body!("")
    };
    ($alias:literal) => {
        $crate::area::exam::valid_result_body!(concat!($alias, "."))
    };
}
pub(crate) use valid_result_body;
pub(crate) use valid_result_sql;

/// [`valid_result_sql!`] without alias, for code that needs a `&str` value.
pub const VALID_RESULT_SQL: &str = valid_result_sql!();

/// Environment variable that switches the automatic exam side effects on (`1`/`true`/`on`).
pub const EXAM_PROMOTION_ENV: &str = "NUCLEOS_EXAM_EFFECTS";

/// Whether exam verdicts and the side effects hanging off them may act.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExamPromotion {
    /// Rounds still run and record, and the verdict is only logged: no promotion, no expiry of a
    /// trial row by exam verdict or by age, no `retire_flat_tasks`.
    Suspended,
    /// Verdicts promote or expire the trial row, and flat tasks are retired.
    Active,
}

/// The ONE switch, read by production (`run_due`, the consolidate sweep). Suspended by default:
/// every result recorded before the exam protocol was fixed was invalid, and the exam never varied
/// the prompt between its two conditions before that, so no verdict should act until the new
/// rounds have been looked at. `NUCLEOS_EXAM_EFFECTS=1` turns it on. It gates nothing outside the
/// exam subsystem.
pub fn exam_promotion() -> ExamPromotion {
    let on = std::env::var(EXAM_PROMOTION_ENV)
        .is_ok_and(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "1" | "true" | "on"));
    if on {
        ExamPromotion::Active
    } else {
        ExamPromotion::Suspended
    }
}

fn non_blank(v: Option<&serde_json::Value>) -> bool {
    v.and_then(|v| v.as_str())
        .is_some_and(|s| !s.trim().is_empty())
}

/// Whether the answer key can be scored without a judge.
pub fn key_is_mechanical(kind: TaskKind, key: &serde_json::Value) -> bool {
    let Some(obj) = key.as_object() else {
        return false;
    };
    match kind {
        TaskKind::Coding => {
            obj.get("language").and_then(|v| v.as_str()) == Some("python")
                && obj
                    .get("tests")
                    .and_then(|v| v.as_array())
                    .is_some_and(|tests| {
                        !tests.is_empty()
                            && tests.iter().all(|t| {
                                t.get("input").is_some_and(|v| v.is_string())
                                    && t.get("expected").is_some_and(|v| v.is_string())
                            })
                    })
        }
        TaskKind::Review => {
            obj.get("seeded")
                .and_then(|v| v.as_array())
                .is_some_and(|seeded| {
                    !seeded.is_empty()
                        && seeded.iter().all(|s| {
                            non_blank(s.get("id"))
                                && s.get("match").and_then(|v| v.as_str()).is_some_and(|m| {
                                    // A pattern matching "" would score every output as found.
                                    regex::Regex::new(m).is_ok_and(|re| !re.is_match(""))
                                })
                        })
                })
        }
        TaskKind::Research => {
            obj.get("answers")
                .and_then(|v| v.as_array())
                .is_some_and(|answers| {
                    // Under 3 normalised characters would match almost any output.
                    !answers.is_empty()
                        && answers.iter().all(|a| {
                            non_blank(Some(a))
                                && a.as_str()
                                    .is_some_and(|s| normalise(s).chars().count() >= 3)
                        })
                })
                && non_blank(obj.get("quote"))
        }
    }
}

fn normalise(text: &str) -> String {
    text.to_lowercase()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

/// The pure (judge-free) score in `[0, 1]`. Coding is scored by running tests, never here.
pub fn score(kind: TaskKind, answer_key: &serde_json::Value, output: &str) -> f64 {
    match kind {
        TaskKind::Coding => 0.0,
        TaskKind::Review => {
            let Some(seeded) = answer_key.get("seeded").and_then(|v| v.as_array()) else {
                return 0.0;
            };
            if seeded.is_empty() {
                return 0.0;
            }
            let found = seeded
                .iter()
                .filter(|s| {
                    s.get("match")
                        .and_then(|v| v.as_str())
                        .and_then(|m| regex::Regex::new(m).ok())
                        .is_some_and(|re| re.is_match(output))
                })
                .count();
            found as f64 / seeded.len() as f64
        }
        TaskKind::Research => {
            let Some(answers) = answer_key.get("answers").and_then(|v| v.as_array()) else {
                return 0.0;
            };
            let haystack = normalise(output);
            let hit = answers
                .iter()
                .filter_map(|a| a.as_str())
                .map(normalise)
                .any(|a| !a.is_empty() && haystack.contains(&a));
            if hit { 1.0 } else { 0.0 }
        }
    }
}

/// Retires a task so it is no longer sampled.
pub async fn retire_task(pool: &SqlitePool, task_id: i64, reason: &str) -> sqlx::Result<()> {
    sqlx::query(
        "UPDATE area_exam_tasks SET retired_at = ?, retired_reason = ?
         WHERE id = ? AND retired_at IS NULL",
    )
    .bind(chrono::Utc::now().to_rfc3339())
    .bind(reason)
    .bind(task_id)
    .execute(pool)
    .await?;
    Ok(())
}

/// The ids of the area's tasks that are not retired.
pub async fn live_tasks(pool: &SqlitePool, area: &str) -> sqlx::Result<Vec<i64>> {
    sqlx::query_scalar(
        "SELECT id FROM area_exam_tasks WHERE area = ? AND retired_at IS NULL ORDER BY id",
    )
    .bind(area)
    .fetch_all(pool)
    .await
}

/// Adds a task to the area's bank; `Ok(None)` (logged) when its key is not mechanical.
pub async fn add_task(pool: &SqlitePool, area: &str, t: &NewTask) -> sqlx::Result<Option<i64>> {
    if !key_is_mechanical(t.kind, &t.answer_key) {
        tracing::warn!(
            area,
            kind = t.kind.as_str(),
            "rejected an exam task with a malformed answer key"
        );
        return Ok(None);
    }
    let id = sqlx::query(
        "INSERT INTO area_exam_tasks (area, kind, prompt, answer_key, source_ref, created_at)
         VALUES (?, ?, ?, ?, ?, ?)",
    )
    .bind(area)
    .bind(t.kind.as_str())
    .bind(&t.prompt)
    .bind(t.answer_key.to_string())
    .bind(t.source_ref.as_deref())
    .bind(chrono::Utc::now().to_rfc3339())
    .execute(pool)
    .await?
    .last_insert_rowid();
    Ok(Some(id))
}

mod coding;
pub use coding::*;

mod round;
pub use round::*;

mod real_use;
pub use real_use::*;

mod verdict;
pub use verdict::*;

mod restore;
pub use restore::*;

/// What one `run_due` pass did.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct ExamReport {
    pub rounds_run: usize,
    pub promoted: usize,
    pub expired: usize,
    pub tasks_retired: usize,
}

/// One process-wide pass at a time: a second caller waits, then finds the round already done.
static EXAM_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// The least time between two exam attempts on one row. The study loop ticks every few minutes; an
/// attempt that ends in an infrastructure failure writes no rows and would otherwise re-run the
/// missing agent runs on every tick, and a finished round would be followed by the next at once.
pub const EXAM_RETRY_MIN_HOURS: i64 = 24;

/// When each row was last attempted; a row may be attempted again only after the minimum gap.
#[derive(Default)]
pub struct AttemptClock {
    last: std::sync::Mutex<std::collections::HashMap<i64, std::time::Instant>>,
}

impl AttemptClock {
    /// True, and records `now` as the attempt, when `id` was never attempted or its last attempt
    /// is at least [`EXAM_RETRY_MIN_HOURS`] old. False leaves the record untouched.
    pub fn try_take(&self, id: i64, now: std::time::Instant) -> bool {
        let gap = std::time::Duration::from_secs(EXAM_RETRY_MIN_HOURS as u64 * 3600);
        let mut last = self.last.lock().unwrap_or_else(|e| e.into_inner());
        if last
            .get(&id)
            .is_some_and(|at| now.saturating_duration_since(*at) < gap)
        {
            return false;
        }
        last.insert(id, now);
        true
    }
}

/// The daemon's attempt record, shared by every `run_due` call of the process.
static ATTEMPTS: std::sync::LazyLock<AttemptClock> =
    std::sync::LazyLock::new(AttemptClock::default);

/// Runs the due exam rounds of the daemon with the real agent runner and the sandboxed interpreter,
/// under the process-wide switch ([`exam_promotion`]).
pub async fn run_due(state: &crate::state::AppState) -> sqlx::Result<ExamReport> {
    let due = |id: i64| ATTEMPTS.try_take(id, std::time::Instant::now());
    run_due_with_promotion(
        &state.pool,
        &RunExamRunner { state },
        &SandboxPython,
        chrono::Utc::now(),
        &due,
        exam_promotion(),
    )
    .await
}

/// At most ONE round (of the first due in-flight trial row), then the verdict of that round.
/// `due(knowledge_id)` says whether the row may be attempted now; it is asked once per row, just
/// before the round, so the attempt is recorded whatever the outcome. When `promotion` is
/// `Suspended` the round is still run and recorded, but its verdict is only logged: no promotion,
/// no expiry, no task retirement.
pub async fn run_due_with_promotion(
    pool: &SqlitePool,
    runner: &dyn ExamRunner,
    exec: &dyn CodeExec,
    now: chrono::DateTime<chrono::Utc>,
    due: &(dyn Fn(i64) -> bool + Sync),
    promotion: ExamPromotion,
) -> sqlx::Result<ExamReport> {
    let _guard = EXAM_LOCK.lock().await;
    let mut report = ExamReport::default();
    for area in crate::area::list_areas(pool).await? {
        let slug = area.slug;
        for id in in_flight(pool, &slug).await? {
            if !has_something_to_examine(pool, &slug, id).await? {
                continue;
            }
            if !due(id) {
                continue;
            }
            match run_round(pool, runner, exec, &slug, id).await? {
                RoundOutcome::Finished { .. } => report.rounds_run += 1,
                // Nothing ran (no interpreter yet): the next row may still be tried.
                RoundOutcome::Waiting => continue,
                RoundOutcome::Infra(why) => {
                    tracing::warn!(area = %slug, knowledge_id = id, %why, "area exam: round not finished");
                    // Agent runs were spent: this tick's budget is gone.
                    return Ok(report);
                }
            }
            let gains = round_gains(pool, id).await?;
            let rounds = gains.len();
            if promotion == ExamPromotion::Suspended {
                tracing::info!(
                    area = %slug,
                    knowledge_id = id,
                    rounds,
                    verdict = ?decide(&gains),
                    "area exam: promotion suspended, verdict not applied"
                );
                return Ok(report);
            }
            match decide(&gains) {
                Decision::Promote => {
                    let g = gains.last().map_or(0.0, |r| r.gain);
                    let note = format!("exam: gain {g:.2} over {rounds} rounds");
                    if crate::knowledge::confirm_trial_noted(pool, id, &note).await? {
                        report.promoted += 1;
                    }
                }
                Decision::Expire => {
                    let note = format!("exam: no gain over {rounds} rounds");
                    if crate::knowledge::expire_trial(pool, id, &now.to_rfc3339(), &note).await? {
                        report.expired += 1;
                    }
                }
                Decision::Continue => {}
            }
            report.tasks_retired += retire_flat_tasks(pool, &slug).await?;
            // One round per call keeps each study-loop tick bounded; the next tick takes the
            // next row (the attempt clock holds this one back).
            return Ok(report);
        }
    }
    Ok(report)
}

#[cfg(test)]
mod tests;
