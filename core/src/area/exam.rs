//! The exam task bank: key validation, pure scoring and the exam constants.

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

fn non_blank(v: Option<&serde_json::Value>) -> bool {
    v.and_then(|v| v.as_str()).is_some_and(|s| !s.trim().is_empty())
}

/// Whether the answer key can be scored without a judge.
pub fn key_is_mechanical(kind: TaskKind, key: &serde_json::Value) -> bool {
    let Some(obj) = key.as_object() else {
        return false;
    };
    match kind {
        TaskKind::Coding => {
            obj.get("language").and_then(|v| v.as_str()) == Some("python")
                && obj.get("tests").and_then(|v| v.as_array()).is_some_and(|tests| {
                    !tests.is_empty()
                        && tests.iter().all(|t| {
                            t.get("input").is_some_and(|v| v.is_string())
                                && t.get("expected").is_some_and(|v| v.is_string())
                        })
                })
        }
        TaskKind::Review => {
            obj.get("seeded").and_then(|v| v.as_array()).is_some_and(|seeded| {
                !seeded.is_empty()
                    && seeded.iter().all(|s| {
                        non_blank(s.get("id"))
                            && s.get("match")
                                .and_then(|v| v.as_str())
                                .is_some_and(|m| {
                                    // A pattern matching "" would score every output as found.
                                    regex::Regex::new(m).is_ok_and(|re| !re.is_match(""))
                                })
                    })
            })
        }
        TaskKind::Research => {
            obj.get("answers").and_then(|v| v.as_array()).is_some_and(|answers| {
                // Under 3 normalised characters would match almost any output.
                !answers.is_empty()
                    && answers.iter().all(|a| {
                        non_blank(Some(a))
                            && a.as_str().is_some_and(|s| normalise(s).chars().count() >= 3)
                    })
            }) && non_blank(obj.get("quote"))
        }
    }
}

fn normalise(text: &str) -> String {
    text.to_lowercase().split_whitespace().collect::<Vec<_>>().join(" ")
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
            let hit = answers.iter().filter_map(|a| a.as_str()).map(normalise).any(|a| {
                !a.is_empty() && haystack.contains(&a)
            });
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
        tracing::warn!(area, kind = t.kind.as_str(), "rejected an exam task with a malformed answer key");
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

#[cfg(test)]
mod tests;
