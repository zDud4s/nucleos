//! Questions a hook puts to a person and waits on: the ask window, the pending table and its answers.

/// How long a tool call waits for somebody to answer for it.
///
/// Thirty days less an hour, and the number is a ceiling, not a preference. The CLI holds the hook
/// call open for as long as the settings entry's `timeout` says (`HOOK_TIMEOUT_SECONDS`, thirty
/// days), so a question can stand for as long as the CLI lives and be answered hours later from
/// another machine. The hook's own wait (`ask_daemon.py`) outlasts this by half an hour, and the
/// CLI's timeout outlasts that, so the daemon, not the CLI cutting the hook off, gives the answer.
/// A hook the CLI cuts does not block the tool, it falls through to the ordinary permission flow.
///
/// It bounds a question a hook is waiting on. A question no hook ever started waiting on is bounded
/// by `ASK_WAIT_GRACE` instead.
pub const ASK_WINDOW: std::time::Duration =
    std::time::Duration::from_secs(30 * 24 * 60 * 60 - 60 * 60);

/// How long a question may stand before a hook has started waiting on it.
///
/// The gate call registers the question and the hook comes back to `/hooks/ask-wait` a moment later.
/// A hook that died in between leaves a question nobody will ever collect, while its CLI lives on,
/// so neither the hook's connection (`TakeDown`) nor the process's end (`LiveChat` drop) takes it
/// down. Past this grace such a question is a ghost and goes; one a hook waits on never expires
/// here, because its connection ends it.
pub const ASK_WAIT_GRACE: std::time::Duration = std::time::Duration::from_secs(120);

/// One tool call a conversation is waiting to be allowed.
///
/// The live wait (the hook's channel) is in memory; the record of the question is also a
/// `chat_asks` row (migration 0419), written in order by one task (`attach_ask_store`). A restart
/// reloads the pending rows (`reload_pending_asks`) so the question still shows and counts as
/// waiting on a person, even though the turn that asked is gone: such a restored question has no
/// hook behind it, and answering it only closes the row.
#[derive(Clone, Debug, serde::Serialize)]
pub struct Ask {
    pub id: String,
    pub chat_id: String,
    pub run_id: i64,
    pub tool: String,
    /// The one argument that says what this is about, or `None` when none of them does.
    ///
    /// Deliberately not the whole input, for the reason `runner::ToolCall` gives about its own: a
    /// `Write` carries the file it is writing, and a window that printed that argument would print
    /// the file.
    pub detail: Option<String>,
}

/// What the ladder needs to decide an open question again: the call itself and where it ran.
///
/// Kept beside the `Ask` and never inside it. `Ask` is what the window is shown and what goes over
/// the wire, and its `detail` is deliberately one argument for the reason given there; this carries
/// the WHOLE input (a `Write`'s content included) and so must never be serialised. It exists so that
/// moving the permission selector can re-run the same ladder over a question already standing,
/// instead of leaving it open until the window refuses it.
#[derive(Clone, Debug)]
pub struct AskedCall {
    pub tool_input: serde_json::Value,
    pub root: String,
    pub project_id: Option<String>,
    /// The rung the turn was SPAWNED on. `effective_permission` needs it to tell a turn that is on
    /// `plan` (fixed by the CLI's own flag) from one that merely was asked on another rung.
    pub snapshot: crate::chats::PermissionMode,
}

pub(super) struct Pending {
    pub(super) ask: Ask,
    /// `None` for a question opened without a call to re-decide (`ask_about`), which a rung change
    /// then leaves for a person.
    pub(super) call: Option<AskedCall>,
    /// Handed to whoever answers, and taken when they do — so a second answer finds nothing rather
    /// than overwriting the first.
    pub(super) answer: Option<tokio::sync::oneshot::Sender<bool>>,
    /// Handed to the hook call that waits, and taken for the same reason.
    pub(super) heard: Option<tokio::sync::oneshot::Receiver<bool>>,
    /// When it was asked, so a question no hook came to wait on can expire (`ASK_WAIT_GRACE`).
    pub(super) asked_at: std::time::Instant,
    /// Reloaded from its row after a restart: no hook waits on it, so only a person (or the chat
    /// ending) closes it.
    pub(super) restored: bool,
}

/// One write to the `chat_asks` table. Applied in order by the single writer task.
#[derive(Debug)]
enum Op {
    Insert(Ask),
    Answer {
        id: String,
        allow: bool,
        /// The machine that answered, or `None` for a person.
        by: Option<&'static str>,
    },
    Expire(Vec<String>),
}

async fn apply(pool: &sqlx::SqlitePool, op: &Op) -> sqlx::Result<()> {
    let now = chrono::Utc::now().to_rfc3339();
    // Each write and its transition land together.
    let mut tx = crate::storage::begin_write(pool).await?;
    match op {
        Op::Insert(ask) => {
            let written = sqlx::query(
                "INSERT OR IGNORE INTO chat_asks (id, chat_id, run_id, tool, detail, status, created_at)
                 VALUES (?, ?, ?, ?, ?, 'pending', ?)",
            )
            .bind(&ask.id)
            .bind(&ask.chat_id)
            .bind(ask.run_id)
            .bind(&ask.tool)
            .bind(&ask.detail)
            .bind(&now)
            .execute(&mut *tx)
            .await?;
            if written.rows_affected() == 1 {
                crate::transition::record(
                    &mut *tx,
                    "chat_ask",
                    &ask.id,
                    None,
                    "pending",
                    "asked",
                    Some(ask.run_id),
                )
                .await?;
            }
        }
        Op::Answer { id, allow, by } => {
            let written = sqlx::query(
                "UPDATE chat_asks SET status = 'answered', allowed = ?, answered_by = ?,
                        resolved_at = ?
                  WHERE id = ? AND status = 'pending'",
            )
            .bind(*allow)
            .bind(*by)
            .bind(&now)
            .bind(id)
            .execute(&mut *tx)
            .await?;
            crate::transition::record_on(
                &mut *tx, &written, "chat_ask", id, "pending", "answered", "answered", None,
            )
            .await?;
        }
        Op::Expire(ids) => {
            for id in ids {
                let written = sqlx::query(
                    "UPDATE chat_asks SET status = 'expired', resolved_at = ?
                      WHERE id = ? AND status = 'pending'",
                )
                .bind(&now)
                .bind(id)
                .execute(&mut *tx)
                .await?;
                crate::transition::record_on(
                    &mut *tx, &written, "chat_ask", id, "pending", "expired", "expired", None,
                )
                .await?;
            }
        }
    }
    tx.commit().await
}

static STORE: std::sync::LazyLock<
    std::sync::Mutex<Option<tokio::sync::mpsc::UnboundedSender<Op>>>,
> = std::sync::LazyLock::new(|| std::sync::Mutex::new(None));

/// Starts the one task that writes asks to `pool`, in the order they happened. Without it (tests,
/// a process with no database) asks stay in memory only. Must be called inside a runtime.
pub fn attach_ask_store(pool: sqlx::SqlitePool) {
    let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel::<Op>();
    tokio::spawn(async move {
        while let Some(op) = receiver.recv().await {
            if let Err(error) = apply(&pool, &op).await {
                tracing::warn!(%error, "writing a chat ask failed");
            }
        }
    });
    *STORE
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(sender);
}

fn record(op: Op) {
    if let Some(sender) = STORE
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .as_ref()
    {
        let _ = sender.send(op);
    }
}

fn expire(ids: Vec<String>) {
    if !ids.is_empty() {
        record(Op::Expire(ids));
    }
}

/// Writes one question's row. The path the writer task takes, public for the callers that hold a
/// pool and want the row before they go on.
pub async fn persist_ask(pool: &sqlx::SqlitePool, ask: &Ask) -> sqlx::Result<()> {
    apply(pool, &Op::Insert(ask.clone())).await
}

/// How many questions are standing in the table: what `/waiting/count` reports for asks.
pub async fn count_pending_asks(pool: &sqlx::SqlitePool) -> sqlx::Result<usize> {
    let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM chat_asks WHERE status = 'pending'")
        .fetch_one(pool)
        .await?;
    Ok(count as usize)
}

/// Brings the pending rows back into memory after a restart. A question already standing in memory
/// is left alone. Returns how many were restored.
pub async fn reload_pending_asks(pool: &sqlx::SqlitePool) -> sqlx::Result<usize> {
    let rows: Vec<(String, String, i64, String, Option<String>)> = sqlx::query_as(
        "SELECT id, chat_id, run_id, tool, detail FROM chat_asks
          WHERE status = 'pending' ORDER BY created_at, id",
    )
    .fetch_all(pool)
    .await?;
    let mut asks = ASKS.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    let mut restored = 0;
    for (id, chat_id, run_id, tool, detail) in rows {
        if asks.contains_key(&id) {
            continue;
        }
        asks.insert(
            id.clone(),
            Pending {
                ask: Ask {
                    id,
                    chat_id,
                    run_id,
                    tool,
                    detail,
                },
                call: None,
                answer: None,
                heard: None,
                asked_at: std::time::Instant::now(),
                restored: true,
            },
        );
        restored += 1;
    }
    Ok(restored)
}

/// Takes down every question whose hook never started waiting (`heard` still there) within
/// `ASK_WAIT_GRACE`. Called wherever the map is read or written to decide something, which is
/// exactly where a ghost would otherwise be seen, kept alive by `chat_has_open_ask`, or answered.
fn forget_ghosts(asks: &mut std::collections::HashMap<String, Pending>) {
    let mut gone = Vec::new();
    asks.retain(|id, pending| {
        let ghost = pending.heard.is_some() && pending.asked_at.elapsed() >= ASK_WAIT_GRACE;
        if ghost {
            gone.push(id.clone());
        }
        !ghost
    });
    expire(gone);
}

/// Makes a question look `by` older than it is, so a test can cross the grace without sleeping.
#[cfg(test)]
pub(super) fn backdate_ask(id: &str, by: std::time::Duration) {
    let mut asks = ASKS.lock().unwrap();
    let pending = asks.get_mut(id).expect("the question to age is standing");
    pending.asked_at = std::time::Instant::now()
        .checked_sub(by)
        .expect("the clock has run long enough to age a question");
}

pub(super) static ASKS: std::sync::LazyLock<
    std::sync::Mutex<std::collections::HashMap<String, Pending>>,
> = std::sync::LazyLock::new(|| std::sync::Mutex::new(std::collections::HashMap::new()));

/// Records that this turn is waiting to be allowed something, and returns the question's name.
pub fn ask_about(chat_id: &str, run_id: i64, tool: &str, detail: Option<String>) -> String {
    register_ask(chat_id, run_id, tool, detail, None)
}

/// `ask_about` for a question that remembers its call, so a change of rung can decide it again.
pub fn ask_about_call(
    chat_id: &str,
    run_id: i64,
    tool: &str,
    detail: Option<String>,
    call: AskedCall,
) -> String {
    register_ask(chat_id, run_id, tool, detail, Some(call))
}

fn register_ask(
    chat_id: &str,
    run_id: i64,
    tool: &str,
    detail: Option<String>,
    call: Option<AskedCall>,
) -> String {
    let id = crate::auth::generate_uuid_v4();
    let (answer, heard) = tokio::sync::oneshot::channel();
    let mut asks = ASKS.lock().unwrap();
    forget_ghosts(&mut asks);
    // **One question per run, the newest.** A run has one tool call in flight (see `wait_for_run`),
    // so an older question of the same run is a ghost: its hook died between asking and waiting.
    // Left standing, the judge could still answer it `true`, and `wait_for_run` — which finds a
    // question by its run — could hand that yes to THIS call, which nobody judged.
    let mut replaced = Vec::new();
    asks.retain(|old, pending| {
        let keep = pending.ask.run_id != run_id;
        if !keep {
            replaced.push(old.clone());
        }
        keep
    });
    expire(replaced);
    let ask = Ask {
        id: id.clone(),
        chat_id: chat_id.to_owned(),
        run_id,
        tool: tool.to_owned(),
        detail,
    };
    record(Op::Insert(ask.clone()));
    asks.insert(
        id.clone(),
        Pending {
            ask,
            call,
            answer: Some(answer),
            heard: Some(heard),
            asked_at: std::time::Instant::now(),
            restored: false,
        },
    );
    id
}

/// Whether this question is still standing, answered or not yet.
pub fn ask_is_open(id: &str) -> bool {
    let mut asks = ASKS.lock().unwrap();
    forget_ghosts(&mut asks);
    asks.contains_key(id)
}

/// Whether this run has a tool call parked on a question.
pub fn run_is_parked(run_id: i64) -> bool {
    let mut asks = ASKS.lock().unwrap();
    forget_ghosts(&mut asks);
    asks.values().any(|pending| pending.ask.run_id == run_id)
}

/// Whether anything of this conversation is waiting on a person, which is work for the process
/// that holds the CLI: reaping it would cut the hook's call and let the tool fall through.
pub fn chat_has_open_ask(chat_id: &str) -> bool {
    let mut asks = ASKS.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    forget_ghosts(&mut asks);
    asks.values().any(|pending| pending.ask.chat_id == chat_id)
}

/// Takes down every question of a conversation whose process is gone. The hook's connection
/// (`TakeDown`) ends a question being waited on, and `ASK_WAIT_GRACE` one whose hook never arrived
/// while its process lives; this is for a CLI that died with its hook, which nothing else would
/// ever clear.
pub fn forget_asks_for_chat(chat_id: &str) {
    let mut gone = Vec::new();
    ASKS.lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .retain(|id, pending| {
            let keep = pending.ask.chat_id != chat_id;
            if !keep {
                gone.push(id.clone());
            }
            keep
        });
    expire(gone);
}

/// The first `ReadsUntrusted` tool each chat's current session called. In memory only, like `ASKS`:
/// a restart ends the turn that raised it.
static UNTRUSTED_FIRST_CALLS: std::sync::LazyLock<
    std::sync::Mutex<std::collections::HashMap<String, String>>,
> = std::sync::LazyLock::new(Default::default);

/// Records that a `ReadsUntrusted` MCP tool was called in this chat's session. The first call is
/// remembered; later ones do not replace it.
pub fn note_untrusted_call(chat_id: &str, tool: &str) {
    let mut calls = UNTRUSTED_FIRST_CALLS.lock().unwrap();
    calls
        .entry(chat_id.to_owned())
        .or_insert_with(|| tool.to_owned());
}

/// The tool whose first `ReadsUntrusted` call this chat's current session raised the notice for,
/// or `None` when no such call was seen. Non-blocking: it never feeds a decision.
pub fn untrusted_first_call_for(chat_id: &str) -> Option<String> {
    UNTRUSTED_FIRST_CALLS.lock().unwrap().get(chat_id).cloned()
}

/// Forgets the notice when the chat's session is rotated, so the next session raises it afresh.
pub fn forget_untrusted_session(chat_id: &str) {
    UNTRUSTED_FIRST_CALLS.lock().unwrap().remove(chat_id);
}

/// What this conversation is waiting to be allowed, which is nearly always nothing or one thing.
pub fn asks_for(chat_id: &str) -> Vec<Ask> {
    let mut asks = ASKS.lock().unwrap();
    forget_ghosts(&mut asks);
    asks.values()
        .filter(|pending| pending.ask.chat_id == chat_id)
        .map(|pending| pending.ask.clone())
        .collect()
}

/// The question a conversation has been waiting on longest: the smallest `run_id` (runs are
/// numbered in order), the id only breaking a tie, since ids are random.
pub fn oldest_ask_for(chat_id: &str) -> Option<Ask> {
    asks_for(chat_id)
        .into_iter()
        .min_by(|a, b| (a.run_id, &a.id).cmp(&(b.run_id, &b.id)))
}

/// The standing questions of one conversation that can be decided again: id, run, tool and call.
///
/// Only those still unanswered (`answer` not yet taken) and only those that kept their call, so a
/// question somebody just answered, or one opened without a call, is never handed back.
pub(super) fn open_calls(chat_id: &str) -> Vec<(String, i64, String, AskedCall)> {
    let mut asks = ASKS.lock().unwrap();
    forget_ghosts(&mut asks);
    asks.values()
        .filter(|pending| pending.ask.chat_id == chat_id && pending.answer.is_some())
        .filter_map(|pending| {
            let call = pending.call.clone()?;
            Some((
                pending.ask.id.clone(),
                pending.ask.run_id,
                pending.ask.tool.clone(),
                call,
            ))
        })
        .collect()
}

/// Answers one question. `false` when there was nothing to answer, which is a race a person loses
/// harmlessly: the turn moved on, or somebody answered a moment sooner.
pub fn answer_ask(id: &str, allow: bool) -> bool {
    answer_from(id, allow, None)
}

/// `answer_ask` for an answer no person gave: `by` names the machine (`judge`, `selector`), and the
/// row keeps it so the waiting listing can say who answered.
pub fn answer_ask_as(id: &str, allow: bool, by: &'static str) -> bool {
    answer_from(id, allow, Some(by))
}

fn answer_from(id: &str, allow: bool, by: Option<&'static str>) -> bool {
    let answer = {
        let mut asks = ASKS.lock().unwrap();
        forget_ghosts(&mut asks);
        // A restored question has no hook to tell: answering it closes the row and takes it down.
        if asks.get(id).is_some_and(|pending| pending.restored) {
            asks.remove(id);
            drop(asks);
            record(Op::Answer {
                id: id.to_owned(),
                allow,
                by,
            });
            return true;
        }
        asks.get_mut(id).and_then(|pending| pending.answer.take())
    };
    match answer {
        Some(answer) => {
            record(Op::Answer {
                id: id.to_owned(),
                allow,
                by,
            });
            answer.send(allow).is_ok()
        }
        None => false,
    }
}

/// Waits for this RUN's question to be answered. `None` means refuse, whatever the reason.
///
/// Keyed on the run and not on the question's name, which is what keeps it honest without a second
/// check: a run has at most one tool call in flight, because the hook that asks is synchronous and
/// the CLI is sitting on it. So "this run's ask" names exactly one thing, and no run can name
/// another's.
///
/// The question is taken down either way. A turn whose call was refused has moved on, and a
/// question still standing in the window would be about something that is no longer happening.
/// "Either way" includes this future being dropped mid-wait — the hook's connection cut — which is
/// why the taking down is a drop guard and not a line after the `await`.
pub async fn wait_for_run(run_id: i64, window: std::time::Duration) -> Option<bool> {
    let (id, heard) = {
        let mut asks = ASKS.lock().unwrap();
        forget_ghosts(&mut asks);
        let (id, pending) = asks
            .iter_mut()
            .find(|(_, pending)| pending.ask.run_id == run_id)?;
        (id.clone(), pending.heard.take()?)
    };
    // Built only once the lock above is released: its `drop` takes the same lock.
    let taken_down = TakeDown(id);
    let answer = tokio::time::timeout(window, heard)
        .await
        .ok()
        .and_then(|heard| heard.ok());
    drop(taken_down);
    answer
}

/// Removes a question when the wait on it ends, however it ends.
struct TakeDown(String);

impl Drop for TakeDown {
    fn drop(&mut self) {
        let removed = ASKS
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .remove(&self.0);
        // A no-op when it was answered first: the row only leaves `pending` once.
        if removed.is_some() {
            expire(vec![self.0.clone()]);
        }
    }
}

#[cfg(test)]
mod persistence_tests {
    use super::*;

    #[test]
    fn the_oldest_question_is_the_smallest_run_not_the_first_asked() {
        // Its own chat and run ids: the registry is process-wide.
        let chat = "chat-oldest-ask";
        assert!(super::oldest_ask_for(chat).is_none());
        super::ask_about(chat, 9_500_002, "Write", None);
        super::ask_about(chat, 9_500_001, "Bash", None);

        let oldest = super::oldest_ask_for(chat).unwrap();
        assert_eq!((oldest.run_id, oldest.tool.as_str()), (9_500_001, "Bash"));
        assert_eq!(super::asks_for(chat).len(), 2);
        super::forget_asks_for_chat(chat);
    }

    async fn status_of(pool: &sqlx::SqlitePool, id: &str) -> (String, Option<bool>) {
        sqlx::query_as("SELECT status, allowed FROM chat_asks WHERE id = ?")
            .bind(id)
            .fetch_one(pool)
            .await
            .unwrap()
    }

    /// A pending row comes back after a "restart" (memory emptied, rows kept), counts, and is
    /// closed by an answer.
    #[tokio::test]
    async fn a_pending_ask_survives_a_restart_and_an_answer_closes_its_row() {
        let pool = crate::testdb::fresh_pool().await;
        let chat = "persist-chat-1";
        let id = ask_about(chat, 9_300_001, "Bash", Some("npm publish".to_owned()));
        let ask = asks_for(chat).pop().expect("the question stands");
        persist_ask(&pool, &ask).await.unwrap();
        assert_eq!(count_pending_asks(&pool).await.unwrap(), 1);

        // The restart: the process memory is gone, the row is not.
        ASKS.lock().unwrap().remove(&id);
        assert!(asks_for(chat).is_empty());
        assert_eq!(reload_pending_asks(&pool).await.unwrap(), 1);
        let back = asks_for(chat);
        assert_eq!(back.len(), 1);
        assert_eq!(back[0].detail.as_deref(), Some("npm publish"));
        // Loading twice does not stand the question twice.
        assert_eq!(reload_pending_asks(&pool).await.unwrap(), 0);

        assert!(answer_ask(&id, true), "a restored question can be answered");
        assert!(asks_for(chat).is_empty());
        apply(
            &pool,
            &Op::Answer {
                id: id.clone(),
                allow: true,
                by: Some("judge"),
            },
        )
        .await
        .unwrap();
        assert_eq!(
            status_of(&pool, &id).await,
            ("answered".to_owned(), Some(true))
        );
        let by: Option<String> =
            sqlx::query_scalar("SELECT answered_by FROM chat_asks WHERE id = ?")
                .bind(&id)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(by.as_deref(), Some("judge"), "the machine that answered");
        assert_eq!(count_pending_asks(&pool).await.unwrap(), 0);
        assert_eq!(reload_pending_asks(&pool).await.unwrap(), 0);
    }

    /// An expired row is not reloaded and does not count.
    #[tokio::test]
    async fn an_expired_ask_is_neither_reloaded_nor_counted() {
        let pool = crate::testdb::fresh_pool().await;
        let chat = "persist-chat-2";
        let id = ask_about(chat, 9_300_002, "Edit", None);
        let ask = asks_for(chat).pop().unwrap();
        persist_ask(&pool, &ask).await.unwrap();
        apply(&pool, &Op::Expire(vec![id.clone()])).await.unwrap();
        // A late answer cannot reopen it.
        apply(
            &pool,
            &Op::Answer {
                id: id.clone(),
                allow: true,
                by: None,
            },
        )
        .await
        .unwrap();
        assert_eq!(status_of(&pool, &id).await.0, "expired");
        // Asked, then expired; the answer that changed nothing records nothing.
        let log: Vec<(Option<String>, String)> = sqlx::query_as(
            "SELECT from_state, to_state FROM state_transitions
              WHERE entity_kind = 'chat_ask' AND entity_id = ? ORDER BY seq",
        )
        .bind(&id)
        .fetch_all(&pool)
        .await
        .unwrap();
        assert_eq!(
            log,
            [
                (None, "pending".to_owned()),
                (Some("pending".to_owned()), "expired".to_owned()),
            ]
        );
        forget_asks_for_chat(chat);
        assert_eq!(reload_pending_asks(&pool).await.unwrap(), 0);
        assert_eq!(count_pending_asks(&pool).await.unwrap(), 0);
    }
}
