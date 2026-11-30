//! The exam task bank. STUB: chunk 03 replaces the bodies and keeps these names.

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

/// Adds a task to the area's bank. Stub: no key validation yet, so it is always `Ok(Some(id))`;
/// chunk 03 returns `Ok(None)` for a key that fails validation.
pub async fn add_task(pool: &SqlitePool, area: &str, t: &NewTask) -> sqlx::Result<Option<i64>> {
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
