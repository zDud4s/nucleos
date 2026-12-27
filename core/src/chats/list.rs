//! What the chat list says beyond the chat's own columns: the running turn's tool, the oldest
//! pending question, and how many conversations are archived.

use std::collections::HashMap;
use std::sync::{LazyLock, Mutex, Weak};

use sqlx::SqlitePool;

use crate::execution::runner::LiveStream;
use crate::state::RunTails;

/// The pending question a list row previews.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct AskPeek {
    pub tool: String,
    pub detail: Option<String>,
}

/// The body of `GET /assistant/chats/archived-count`.
#[derive(Debug, serde::Serialize)]
pub struct ArchivedCount {
    pub count: i64,
}

/// How many conversations are archived, as many as `list_archived` returns.
pub async fn archived_count(pool: &SqlitePool) -> sqlx::Result<ArchivedCount> {
    let count = sqlx::query_scalar("SELECT COUNT(*) FROM chats WHERE archived_at IS NOT NULL")
        .fetch_one(pool)
        .await?;
    Ok(ArchivedCount { count })
}

/// How far one turn's tail has been read, and what it said.
struct Reader {
    buffer: Weak<Mutex<String>>,
    cursor: usize,
    /// The unfinished last line.
    pending: String,
    stream: LiveStream,
    doing: Option<String>,
}

/// One reader per tail buffer, keyed by its address: the `Weak` keeps the allocation from being
/// reused, and a retry (a fresh buffer under the same run id) starts from zero.
static READERS: LazyLock<Mutex<HashMap<usize, Reader>>> = LazyLock::new(Default::default);

/// `LiveTurn::doing` of a turn still being written, or `None` when nothing is writing it or the
/// model is not inside a tool.
///
/// Polled once per working chat per list request, so only the bytes written since the last call are
/// read and distilled.
pub fn doing_of(tails: &RunTails, run_id: i64) -> Option<String> {
    let buffer = tails.lock().ok()?.get(&run_id).cloned()?;
    let mut readers = READERS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    readers.retain(|_, reader| reader.buffer.strong_count() > 0);
    let reader = readers
        .entry(std::sync::Arc::as_ptr(&buffer) as usize)
        .or_insert_with(|| Reader {
            buffer: std::sync::Arc::downgrade(&buffer),
            cursor: 0,
            pending: String::new(),
            stream: LiveStream::default(),
            doing: None,
        });

    let chunk = crate::execution::runs::read_tail(tails, run_id, reader.cursor)?;
    if chunk.is_empty() {
        return reader.doing.clone();
    }
    reader.cursor += chunk.len();
    reader.pending.push_str(&chunk);

    let mut pushed = false;
    if let Some(end) = reader.pending.rfind('\n').map(|at| at + 1) {
        for line in reader.pending[..end].lines() {
            reader.stream.push_line(line);
        }
        reader.pending.drain(..end);
        pushed = true;
    }
    // A last line that is already whole JSON counts before its newline arrives, as it does in
    // `live_from_stream`. A JSON object cannot grow and stay valid, so it is consumed here.
    if reader.pending.trim_end().ends_with('}')
        && serde_json::from_str::<serde_json::Value>(reader.pending.trim()).is_ok()
    {
        reader.stream.push_line(&reader.pending);
        reader.pending.clear();
        pushed = true;
    }
    if pushed {
        reader.doing = reader.stream.snapshot().doing;
    }
    reader.doing.clone()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::chats::{Brain, ChatSummary};
    use std::sync::Arc;

    const TOOL: &str = r#"{"type":"assistant","message":{"content":[{"type":"tool_use","id":"t1","name":"Edit","input":{"file_path":"a.rs"}}]}}"#;
    const ANSWER: &str = r#"{"type":"user","message":{"content":[{"type":"tool_result","tool_use_id":"t1","content":"ok"}]}}"#;

    fn tail(tails: &RunTails, run_id: i64) -> Arc<Mutex<String>> {
        let buffer = Arc::new(Mutex::new(String::new()));
        tails.lock().unwrap().insert(run_id, buffer.clone());
        buffer
    }

    fn write(buffer: &Arc<Mutex<String>>, text: &str) {
        buffer.lock().unwrap().push_str(text);
    }

    /// Where the reader of this buffer has got to, or `None` when it was never read.
    fn read_up_to(buffer: &Arc<Mutex<String>>) -> Option<usize> {
        READERS
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(&(Arc::as_ptr(buffer) as usize))
            .map(|reader| reader.cursor)
    }

    async fn turn(
        pool: &SqlitePool,
        chat: &str,
        mode: &str,
        status: &str,
        cost: Option<f64>,
    ) -> i64 {
        sqlx::query(
            "INSERT INTO runs (prompt, status, mode, chat_id, cost_usd, created_at)
             VALUES ('p', ?, ?, ?, ?, ?)",
        )
        .bind(status)
        .bind(mode)
        .bind(chat)
        .bind(cost)
        .bind(chrono::Utc::now().to_rfc3339())
        .execute(pool)
        .await
        .unwrap()
        .last_insert_rowid()
    }

    async fn row(pool: &SqlitePool, chat: &str) -> ChatSummary {
        crate::chats::get(pool, chat).await.unwrap().unwrap()
    }

    #[test]
    fn doing_follows_the_tail_and_reads_only_what_is_new() {
        let tails = RunTails::default();
        let buffer = tail(&tails, 1);
        assert_eq!(doing_of(&tails, 1), None);

        // Half a line says nothing yet.
        write(&buffer, &TOOL[..40]);
        assert_eq!(doing_of(&tails, 1), None);
        assert_eq!(read_up_to(&buffer), Some(40));

        // Whole JSON counts before its newline, as for `LiveTurn`.
        write(&buffer, &TOOL[40..]);
        assert_eq!(doing_of(&tails, 1).as_deref(), Some("Edit"));
        assert_eq!(
            doing_of(&tails, 1),
            crate::execution::runner::live_from_stream(&buffer.lock().unwrap()).doing
        );
        assert_eq!(read_up_to(&buffer), Some(TOOL.len()));

        write(&buffer, &format!("\n{ANSWER}\n"));
        assert_eq!(doing_of(&tails, 1), None);
        assert_eq!(read_up_to(&buffer), Some(TOOL.len() + ANSWER.len() + 2));
    }

    #[test]
    fn a_new_buffer_under_the_same_run_starts_from_zero_and_a_gone_one_says_nothing() {
        let tails = RunTails::default();
        let first = tail(&tails, 1);
        write(&first, &format!("{TOOL}\n"));
        assert_eq!(doing_of(&tails, 1).as_deref(), Some("Edit"));

        let retry = tail(&tails, 1);
        assert_eq!(doing_of(&tails, 1), None);
        assert_eq!(read_up_to(&retry), Some(0));

        tails.lock().unwrap().remove(&1);
        assert_eq!(doing_of(&tails, 1), None);
    }

    #[tokio::test]
    async fn only_a_working_chat_names_a_turn_to_read() {
        let pool = crate::testdb::fresh_pool().await;
        let idle = crate::chats::create(&pool, Brain::Cloud, None)
            .await
            .unwrap();
        let busy = crate::chats::create(&pool, Brain::Cloud, None)
            .await
            .unwrap();
        turn(&pool, &idle, "assistant", "completed", None).await;
        let running = turn(&pool, &busy, "assistant", "running", None).await;

        let idle = row(&pool, &idle).await;
        assert!(!idle.working);
        assert_eq!(idle.running_turn_id, None);
        let busy = row(&pool, &busy).await;
        assert!(busy.working);
        assert_eq!(busy.running_turn_id, Some(running));
    }

    #[tokio::test]
    async fn spent_usd_sums_this_chats_turns_only() {
        let pool = crate::testdb::fresh_pool().await;
        let chat = crate::chats::create(&pool, Brain::Cloud, None)
            .await
            .unwrap();
        let other = crate::chats::create(&pool, Brain::Cloud, None)
            .await
            .unwrap();
        assert_eq!(row(&pool, &chat).await.spent_usd, 0.0);
        turn(&pool, &chat, "assistant", "completed", None).await;
        assert_eq!(row(&pool, &chat).await.spent_usd, 0.0);

        turn(&pool, &chat, "assistant", "completed", Some(0.10)).await;
        turn(&pool, &chat, "assistant", "failed", Some(0.25)).await;
        turn(&pool, &chat, "worktree", "completed", Some(5.0)).await;
        turn(&pool, &other, "assistant", "completed", Some(9.0)).await;

        assert!((row(&pool, &chat).await.spent_usd - 0.35).abs() < 1e-9);
        let listed = crate::chats::list(&pool).await.unwrap();
        let listed = listed.iter().find(|row| row.chat_id == chat).unwrap();
        assert!((listed.spent_usd - 0.35).abs() < 1e-9);
    }

    #[tokio::test]
    async fn the_new_fields_default_to_no_data() {
        let pool = crate::testdb::fresh_pool().await;
        let chat = crate::chats::create(&pool, Brain::Cloud, None)
            .await
            .unwrap();
        let body = serde_json::to_value(row(&pool, &chat).await).unwrap();
        assert_eq!(body["doing"], serde_json::Value::Null);
        assert_eq!(body["asking"], serde_json::Value::Null);
        assert_eq!(body["spent_usd"], serde_json::json!(0.0));
        assert!(body.get("running_turn_id").is_none());
    }

    #[tokio::test]
    async fn the_archived_count_is_the_archived_lists_length() {
        let pool = crate::testdb::fresh_pool().await;
        let chat = crate::chats::create(&pool, Brain::Cloud, None)
            .await
            .unwrap();
        crate::chats::create(&pool, Brain::Cloud, None)
            .await
            .unwrap();
        assert_eq!(archived_count(&pool).await.unwrap().count, 0);

        crate::chats::archive(&pool, &chat).await.unwrap();
        assert_eq!(archived_count(&pool).await.unwrap().count, 1);
        assert_eq!(crate::chats::list_archived(&pool).await.unwrap().len(), 1);

        crate::chats::restore(&pool, &chat).await.unwrap();
        assert_eq!(archived_count(&pool).await.unwrap().count, 0);
    }
}
