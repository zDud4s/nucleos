//! Reading a conversation and the state around it (`/assistant/chats*`).

use super::*;
use crate::assistant::slash::capabilities::engine_of;

mod builtins;
mod builtins_config;
mod command;
mod compact;
mod mcp;

pub(super) fn routes() -> Router<AppState> {
    Router::new()
        .route("/assistant/chats", get(list_chats).post(create_chat))
        .route("/assistant/chats/archived-count", get(get_archived_count))
        .route(
            "/assistant/chats/{chat_id}",
            get(get_assistant_chat)
                .patch(patch_chat)
                .delete(delete_chat),
        )
        // `@` completion; rooted at the chat's own directory, never at anything the caller sends.
        .route("/assistant/chats/{chat_id}/files", get(get_chat_files))
        // `/` completion.
        .route(
            "/assistant/chats/{chat_id}/commands",
            get(get_chat_commands),
        )
        // Running one: expanded here, so every engine receives the same prompt.
        .route(
            "/assistant/chats/{chat_id}/command",
            post(command::post_chat_command),
        )
        // On demand and never polled: a timer would walk the working tree in the background forever.
        .route("/assistant/chats/{chat_id}/diff", get(get_chat_diff))
        // Its own read: a filesystem question, so on the list it would be a stat per chat per poll.
        .route("/assistant/chats/{chat_id}/project", get(read_chat_project))
        // Work this conversation's turns launched, including what outlived them. Control/Admin
        // like every chat route: no `auth.rs` entry.
        .route("/assistant/chats/{chat_id}/tasks", get(get_chat_tasks))
        // Stops one subagent or background shell by the CLI's task id. See `assistant::stop_task`.
        .route(
            "/assistant/chats/{chat_id}/tasks/{task_id}/stop",
            post(post_stop_task),
        )
        // Gives a conversation with a directory its tools (as `wire_ide_session_tools` does).
        .route("/assistant/chats/{chat_id}/tools", post(wire_chat_tools))
        // Copies the AI workflow into a conversation's worktree; only ever on an explicit confirm.
        .route(
            "/assistant/chats/{chat_id}/workflow",
            post(seed_chat_workflow),
        )
        // Takes back a queued message that has not been sent.
        .route(
            "/assistant/chats/{chat_id}/queue/{queued_id}",
            delete(delete_queued),
        )
        // Sends that one now instead of in its turn: see `assistant::say_queued_now`.
        .route(
            "/assistant/chats/{chat_id}/queue/{queued_id}/say-now",
            post(post_queued_say_now),
        )
        .route("/assistant/chats/{chat_id}/seen", post(post_chat_seen))
        .route(
            "/assistant/chats/{chat_id}/restore",
            post(post_chat_restore),
        )
        // Separate routes, not one with a flag: a flag got backwards would silently discard memory.
        .route(
            "/assistant/chats/{chat_id}/fresh-context",
            post(post_fresh_context),
        )
        .route("/assistant/chats/{chat_id}/clear", post(post_clear_context))
        // The MCP panel and its registry: see `mcp.rs`.
        .merge(mcp::routes())
}

/// One exchange in a chat, as it is read back.
///
/// The reply is the run's stdout and the failure its stderr, so reopening a conversation does not
/// cost one request per turn.
#[derive(serde::Serialize, sqlx::FromRow)]
pub(super) struct AssistantTurn {
    pub(super) id: i64,
    pub(super) asked: String,
    /// Not selected: filled from the run-output reader after the fetch.
    #[sqlx(default)]
    pub(super) answer: Option<String>,
    /// Not selected, like `answer`.
    #[sqlx(default)]
    pub(super) error: Option<String>,
    pub(super) status: String,
    pub(super) cost_usd: Option<f64>,
    /// Which model answered. Null when unknown; the window must keep that distinction so no
    /// "changed model here" mark is drawn against a turn of unknown model.
    pub(super) answered_by: Option<String>,
    /// The CLI session this turn ran in.
    ///
    /// A change here marks where the conversation RESTARTED: `get_session` refuses to resume a
    /// session that read third-party text, and `POST /fresh-context` drops one on request, so the
    /// next turn mints a fresh id and the model stops remembering what came before. A full context
    /// is compacted in place instead; see `compacted`.
    pub(super) session_id: Option<String>,
    pub(super) created_at: String,
    /// When the turn ended, in `created_at`'s format, or null while it runs. The Chats window
    /// counts the prompt cache down from here.
    pub(super) completed_at: Option<String>,
    /// The model the CLI reported answering with, or null when the stream never said. Distinct
    /// from `answered_by`, which says WHO.
    pub(super) model: Option<String>,
    /// How long this turn's prompt cache lives: `"5m"`, `"1h"`, or null when unknown.
    pub(super) cache_ttl: Option<String>,
    /// Absolute token count of context this turn ran with; null when the stream never reported one.
    pub(super) context_fill: Option<i64>,
    /// The JSON `tools_used` holds. Not serialized: the window gets the parsed list, so the
    /// column's shape stays private to this daemon.
    #[serde(skip)]
    pub(super) tools_used: Option<String>,
    /// The JSON `thought` holds. Not serialized, as `tools_used`.
    #[serde(skip)]
    pub(super) thought: Option<String>,
    /// The JSON `prompt_images` holds. Not serialized, as `tools_used`.
    #[serde(skip)]
    pub(super) prompt_images: Option<String>,
    /// Roughly how many tokens the turn spent thinking, or null when it did not think.
    pub(super) thought_tokens: Option<i64>,
    /// Whether the CLI summarised its own context while producing this turn: older exchanges were
    /// summarised here, not forgotten (a conversation is compacted in place, not re-sessioned).
    pub(super) compacted: bool,
    /// Whether this turn was a `/compact` turn (it has a `chat_compactions` row, any status).
    pub(super) compaction: bool,
    /// The conversation that handed this turn its words, or null when somebody typed them here.
    ///
    /// Without it the window would attribute relayed words to the reader, a false record of who
    /// said what. Id and title are separate: the id is always present on a relayed turn, the title
    /// is null for unnamed conversations (a title is written only once a chat is summarised).
    pub(super) relayed_from_chat_id: Option<String>,
    /// What that conversation is called, or null when it has no title yet.
    pub(super) relayed_from_title: Option<String>,
    /// Who started this turn: `task` when the assistant woke on its own because a background task
    /// ended, null for everything a person or another conversation said.
    pub(super) origin: Option<String>,
}

/// One relay a turn sent: where it went, and what it said.
///
/// Read off `chat_relays`, not the CLI's tool call: the row is what the daemon ADMITTED, while the
/// tool call is what the model asked for and differs whenever `relay::admit` refuses (cycle, chain
/// too deep, owner gone). Built from asks, a transcript would show messages that never arrived.
#[derive(serde::Serialize, sqlx::FromRow)]
pub(super) struct RelaySent {
    /// The conversation the message went to. Always present; the title beside it may not be.
    pub(super) chat_id: String,
    /// What that conversation is called, or null when nobody has named it yet.
    pub(super) title: Option<String>,
    /// The words that travelled, whole; the same string the destination's own turn was created with.
    pub(super) body: String,
    /// Which turn sent it. Not serialized: the window receives relays already grouped by turn.
    #[serde(skip)]
    pub(super) sending_run_id: i64,
}

/// One turn as the window receives it: the row, plus what the turn did.
///
/// Parsed here, not in the window, so the private column serialisation has one reader. A column
/// that will not parse reads as an empty list rather than losing the turn.
#[derive(serde::Serialize)]
pub(super) struct AssistantTurnOut {
    #[serde(flatten)]
    pub(super) turn: AssistantTurn,
    pub(super) did: Vec<crate::execution::runner::ToolCall>,
    /// The pictures this turn was sent with, as paths under the files root (not bytes).
    pub(super) images: Vec<String>,
    /// What the turn thought before it answered, oldest first.
    pub(super) thought: Vec<String>,
    /// The context window this conversation runs in, in tokens.
    ///
    /// Constant within a conversation but not across them (an editor pick-up runs in a wider
    /// window), so it rides on each row instead of being a constant in the window.
    pub(super) context_window: i64,
    /// The relays this turn sent, oldest first; the sending-side mirror of `relayed_from_chat_id`.
    pub(super) relayed_to: Vec<RelaySent>,
    /// What was said INTO this turn while it ran ("Send now"), oldest first. The CLI folds such a
    /// line into the running turn, so the stream never shows it and this is the only record.
    pub(super) said_now: Vec<crate::assistant::SaidDuring>,
}

/// A conversation as it is read back: its turns, and whatever it was handed before the first one.
///
/// An object, not a bare array: a chat picked up from a session too large to resume begins with
/// the verbatim tail of that session and answers from it, which the window must be able to show.
/// `handoff.rs` states the rule: context pressure must leave an auditable record.
#[derive(serde::Serialize)]
pub(super) struct TranscriptOut {
    /// Set only the first time a `ReadsUntrusted` MCP tool is called in the chat's current session.
    /// A non-blocking notice: the shell shows that the end of the turn will rotate the session.
    pub(super) untrusted_first_call: Option<UntrustedFirstCall>,
    /// The exchanges this conversation was handed, oldest first; empty (not absent) for most chats.
    pub(super) handed: Vec<(String, String)>,
    pub(super) turns: Vec<AssistantTurnOut>,
    /// What was said while the conversation was busy and has not been sent yet, each with the name
    /// it can be taken back by. Rides the same poll as the turns.
    pub(super) queued: Vec<crate::chats::Waiting>,
    /// What this conversation is waiting to be allowed to do, nearly always nothing. Here because
    /// it is polled at a live turn's cadence, which is when a question can appear.
    pub(super) asks: Vec<crate::hooks::Ask>,
    /// Whether there are turns older than the oldest one in `turns`: the read is cut at
    /// `ASSISTANT_TRANSCRIPT_LIMIT` and this lets the window offer the rest.
    pub(super) more: bool,
    /// What departments said in this conversation, oldest first.
    ///
    /// Separate from `turns` because a notice is not a turn (no prompt, run or cost); the window
    /// interleaves the two by `created_at`.
    pub(super) notices: Vec<crate::chats::notices::ChatNotice>,
}

/// The tool whose first untrusted read this session raised the notice.
#[derive(serde::Serialize)]
pub(super) struct UntrustedFirstCall {
    pub(super) tool: String,
}

/// Which slice of a conversation to read back.
#[derive(serde::Deserialize)]
pub(super) struct TranscriptQuery {
    /// Read the turns immediately BEFORE this id; absent means the recent end.
    ///
    /// An id, not an offset: turns are only appended, so an offset would shift under a live
    /// conversation and repeat or skip a turn at a page boundary.
    pub(super) before: Option<i64>,
    /// Read only the turns AFTER this id: the poll's incremental read.
    ///
    /// `more` here means the watermark is too far behind to catch up and a full read is needed.
    pub(super) after: Option<i64>,
}

/// How many turns of a conversation are read back. A chat is read from its recent end.
pub(super) const ASSISTANT_TRANSCRIPT_LIMIT: i64 = 100;

/// The names a conversation offers, and whether it had anywhere to look at all.
///
/// `rooted` separates "nothing matches what you typed" from "this conversation has no directory",
/// which an empty list cannot.
#[derive(serde::Serialize)]
pub(super) struct MentionsOut {
    pub(super) rooted: bool,
    #[serde(flatten)]
    pub(super) found: crate::mentions::Found,
}

/// What a conversation offers for a `/`.
///
/// No `rooted`, unlike the file route: a conversation with no directory still has the person's own
/// commands and every installed plugin's.
#[derive(serde::Serialize)]
pub(super) struct CommandsOut {
    pub(super) commands: Vec<crate::commands::Command>,
}

/// The slash commands this conversation can run.
///
/// Three sources, read on the request rather than cached, so a newly written command file shows
/// up without a daemon restart.
pub(super) async fn get_chat_commands(
    State(state): State<AppState>,
    Path(chat_id): Path<String>,
    Query(query): Query<MentionQuery>,
) -> Result<Json<CommandsOut>, StatusCode> {
    let cwd = crate::chats::opened_in(&state.pool, &chat_id)
        .await
        .map_err(|error| {
            tracing::warn!(%error, "reading where a conversation runs failed");
            StatusCode::INTERNAL_SERVER_ERROR
        })?
        .ok_or(StatusCode::NOT_FOUND)?;

    let typed: String = query.q.chars().take(MENTION_QUERY_LIMIT).collect();
    // Off the async runtime: this reads several directories and every command file's front matter.
    let commands = tokio::task::spawn_blocking(move || {
        // The registry's listing, not `available`: it adds built-ins and drops shadowed entries.
        let listed = crate::assistant::slash::registry::listing(
            cwd.as_deref().map(std::path::Path::new),
            crate::commands::home().as_deref(),
        );
        let mut found = crate::commands::matching(&listed, &typed);
        // Built-ins lead whatever was typed; the sort is stable, so the match order holds inside
        // each group.
        found.sort_by_key(|command| command.source != crate::commands::Source::Builtin);
        found
    })
    .await
    .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;

    Ok(Json(CommandsOut { commands }))
}

/// What is different in a conversation's project, as `git diff` writes it.
///
/// **Not what the turn did, and never labelled as such.** The daemon takes no snapshot before a
/// turn, so this is what is different NOW.
///
/// Uses `inspect::diff`, which turns off every repository setting that could run a command string
/// as the daemon user and carries the deadline and output ceiling.
pub(super) async fn get_chat_diff(
    State(state): State<AppState>,
    Path(chat_id): Path<String>,
) -> Result<String, StatusCode> {
    let cwd = crate::chats::opened_in(&state.pool, &chat_id)
        .await
        .map_err(|error| {
            tracing::warn!(%error, "reading a conversation's project failed");
            StatusCode::INTERNAL_SERVER_ERROR
        })?
        .ok_or(StatusCode::NOT_FOUND)?
        // 409, not an empty answer: an empty diff claims "nothing has changed".
        .ok_or(StatusCode::CONFLICT)?;

    let root = std::path::PathBuf::from(cwd);
    tokio::task::spawn_blocking(move || inspect::diff(&root))
        .await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?
        // Not a repository: an empty answer, not a refusal.
        .or_else(|error| match error {
            inspect::InspectError::Io(_) => Ok(String::new()),
            other => Err(inspect_status(other)),
        })
}

/// `GET /assistant/chats/{chat_id}/tasks`. The subagents and background tasks this conversation's
/// turns launched, oldest first; 404 for a conversation that does not exist.
pub(super) async fn get_chat_tasks(
    State(state): State<AppState>,
    Path(chat_id): Path<String>,
) -> Result<Json<Vec<crate::chats::tasks::ChatTask>>, StatusCode> {
    crate::chats::opened_in(&state.pool, &chat_id)
        .await
        .map_err(|error| {
            tracing::warn!(%error, "reading a conversation failed");
            StatusCode::INTERNAL_SERVER_ERROR
        })?
        .ok_or(StatusCode::NOT_FOUND)?;
    crate::chats::tasks::for_chat(&state.pool, &chat_id)
        .await
        .map(Json)
        .map_err(|error| {
            tracing::warn!(%error, "reading a conversation's tasks failed");
            StatusCode::INTERNAL_SERVER_ERROR
        })
}

/// Stops one agent of a running conversation. 404 when no turn of it is running to ask.
pub(super) async fn post_stop_task(
    Path((chat_id, task_id)): Path<(String, String)>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    // Anything but a short plain id is refused, never written into the process's stdin.
    if task_id.is_empty()
        || task_id.len() > 128
        || !task_id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
    {
        return Err(refusal(StatusCode::BAD_REQUEST, "task_id"));
    }
    match crate::assistant::stop_task(&chat_id, &task_id) {
        crate::assistant::StoppedTask::Asked => Ok(Json(serde_json::json!({ "stopped": "asked" }))),
        crate::assistant::StoppedTask::NotRunning => {
            Err(refusal(StatusCode::NOT_FOUND, "not_running"))
        }
    }
}

/// Where a conversation runs, and whether that gives its turns tools.
#[derive(serde::Serialize)]
pub(super) struct ChatProjectOut {
    /// The project this conversation is about, or `null` for one that has none.
    pub(super) cwd: Option<String>,
    /// The session a terminal standing in `cwd` could carry this conversation on in, or `null`.
    ///
    /// `claude --resume <this>` from that directory continues it.
    ///
    /// `null` when the daemon itself would not resume it: a rotated conversation, or one that has
    /// read a stranger's text.
    pub(super) session: Option<String>,
    /// What this conversation may do without being asked.
    ///
    /// The selector's remembered position: what the NEXT message runs under, never the snapshot on
    /// a run already in flight.
    pub(super) permission_mode: crate::chats::PermissionMode,
    /// Whether a turn here would actually get Bash, Read and Write.
    ///
    /// Not implied by having a directory: `tool_policy_for` also wants the classifier hook wired
    /// there, and every fresh worktree lacks it since `.claude/` is not committed.
    pub(super) tools: bool,
    /// Whether `cwd` is a linked worktree of a project that pins a workflow which was never
    /// materialized into it — the case "Set up workflow" answers.
    pub(super) workflow_missing: bool,
}

/// Where a conversation runs, and whether that gives it tools.
pub(super) async fn read_chat_project(
    State(state): State<AppState>,
    Path(chat_id): Path<String>,
) -> Result<Json<ChatProjectOut>, StatusCode> {
    // `opened_in`, not `cwd_of`: a missing chat is a 404, but one with no directory is answerable.
    let opened_in = crate::chats::opened_in(&state.pool, &chat_id)
        .await
        .map_err(|error| {
            tracing::warn!(%error, "reading a conversation's project failed");
            StatusCode::INTERNAL_SERVER_ERROR
        })?
        .ok_or(StatusCode::NOT_FOUND)?;

    // Read for both answers below: a conversation with no directory still has a session.
    let session = crate::assistant::get_session(&state.pool, &chat_id)
        .await
        .unwrap_or(None);
    let permission_mode = crate::chats::permission_mode_of(&state.pool, &chat_id)
        .await
        .unwrap_or(crate::chats::PermissionMode::Auto);

    let Some(cwd) = opened_in else {
        return Ok(Json(ChatProjectOut {
            cwd: None,
            session,
            permission_mode,
            tools: false,
            workflow_missing: false,
        }));
    };

    // An unreadable roster offers nothing: the setup writes files, so it fails closed.
    let roster = crate::governance::autopilot::rostered_projects(&state.pool)
        .await
        .unwrap_or_default();
    let dir = std::path::PathBuf::from(&cwd);
    let machine_root = state.machine_config_root.clone();
    let (wired, workflow_missing) = tokio::task::spawn_blocking(move || {
        (
            crate::governance::autopilot::classifier_hook_is_wired(&dir),
            crate::governance::autopilot::workflow_missing(&dir, &roster, machine_root.as_deref()),
        )
    })
    .await
    .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;

    // The same function the turn path asks, so the answer agrees with the run. `Typed`: what the
    // person's OWN next message would get; a relayed turn's policy is decided per turn.
    let tools = crate::assistant::tool_policy_for(
        Some(cwd.as_str()),
        crate::assistant::Origin::Shell,
        wired,
        crate::relay::Handover::Typed,
    ) == crate::execution::runner::ToolPolicy::Unrestricted;

    Ok(Json(ChatProjectOut {
        cwd: Some(cwd),
        session,
        permission_mode,
        tools,
        workflow_missing,
    }))
}

/// Wires the classifier hook in a conversation's project, which is what gives its turns tools.
pub(super) async fn wire_chat_tools(
    State(state): State<AppState>,
    Path(chat_id): Path<String>,
) -> Result<StatusCode, StatusCode> {
    let cwd = crate::chats::opened_in(&state.pool, &chat_id)
        .await
        .map_err(|error| {
            tracing::warn!(%error, "reading a conversation's project failed");
            StatusCode::INTERNAL_SERVER_ERROR
        })?
        .ok_or(StatusCode::NOT_FOUND)?
        // No directory: nothing to wire, so not a silent success.
        .ok_or(StatusCode::CONFLICT)?;

    let dir = std::path::PathBuf::from(&cwd);
    tokio::task::spawn_blocking(move || crate::governance::autopilot::wire_classifier_hook(&dir))
        .await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?
        .map_err(|error| {
            tracing::warn!(%error, cwd = %cwd, "could not wire a conversation's project");
            StatusCode::CONFLICT
        })?;

    Ok(StatusCode::NO_CONTENT)
}

#[derive(serde::Deserialize)]
pub(super) struct SeedWorkflowIn {
    #[serde(default)]
    pub(super) confirm: bool,
}

/// Materializes the project's pinned workflows into a conversation's worktree, then wires the
/// hook. Writes into the worktree, so it runs only on an explicit `confirm: true`.
pub(super) async fn seed_chat_workflow(
    State(state): State<AppState>,
    Path(chat_id): Path<String>,
    Json(body): Json<SeedWorkflowIn>,
) -> Result<StatusCode, StatusCode> {
    // Checked first: nothing below runs on anything but an explicit yes.
    if !body.confirm {
        return Err(StatusCode::BAD_REQUEST);
    }
    let cwd = crate::chats::opened_in(&state.pool, &chat_id)
        .await
        .map_err(|error| {
            tracing::warn!(%error, "reading a conversation's project failed");
            StatusCode::INTERNAL_SERVER_ERROR
        })?
        .ok_or(StatusCode::NOT_FOUND)?
        .ok_or(StatusCode::CONFLICT)?;

    let roster = crate::governance::autopilot::rostered_projects(&state.pool)
        .await
        .map_err(|error| {
            tracing::warn!(%error, "reading the project roster failed");
            StatusCode::INTERNAL_SERVER_ERROR
        })?;

    match crate::governance::autopilot::seed_workflow(
        std::path::Path::new(&cwd),
        &roster,
        state.machine_config_root.as_deref(),
        state.workflow_library.as_deref(),
    )
    .await
    {
        Ok(()) => Ok(StatusCode::NO_CONTENT),
        Err(
            crate::governance::autopilot::SeedRefusal::NotAWorktree
            | crate::governance::autopilot::SeedRefusal::NoPinnedWorkflow
            | crate::governance::autopilot::SeedRefusal::MainNotRostered,
        ) => Err(StatusCode::CONFLICT),
        // Same answer `wire_chat_tools` gives when the hook cannot be written.
        Err(crate::governance::autopilot::SeedRefusal::NotWired(error)) => {
            tracing::warn!(%error, cwd = %cwd, "could not wire a conversation's project after seeding it");
            Err(StatusCode::CONFLICT)
        }
        Err(crate::governance::autopilot::SeedRefusal::Failed(error)) => {
            tracing::warn!(%error, cwd = %cwd, "could not set up the workflow in a conversation's worktree");
            Err(StatusCode::INTERNAL_SERVER_ERROR)
        }
    }
}

/// Takes a message back off a conversation's queue before it is sent.
///
/// 404 when there was nothing to take: already sent, or in a different conversation. Deliberately
/// the same answer, so a caller learns nothing about another conversation's queue.
pub(super) async fn delete_queued(
    State(state): State<AppState>,
    Path((chat_id, queued_id)): Path<(String, i64)>,
) -> Result<StatusCode, StatusCode> {
    match crate::chats::drop_queued(&state.pool, &chat_id, queued_id).await {
        Ok(true) => Ok(StatusCode::NO_CONTENT),
        Ok(false) => Err(StatusCode::NOT_FOUND),
        Err(error) => {
            tracing::warn!(%error, "taking a message off a queue failed");
            Err(StatusCode::INTERNAL_SERVER_ERROR)
        }
    }
}

/// Says one waiting message now: into the running turn, or as a turn of its own.
///
/// No body: the words are the queue row's. Answers as `say-now` does; 404 when this chat has no such
/// row. Uncancellable, since the row is off the queue before the send is done with it.
pub(super) async fn post_queued_say_now(
    State(state): State<AppState>,
    Path((chat_id, queued_id)): Path<(String, i64)>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    let pool = state.pool.clone();
    let chat = chat_id.clone();
    let said =
        uncancellable(
            async move { crate::assistant::say_queued_now(&state, &chat, queued_id).await },
        )
        .await
        .map_err(|status| refusal(status, "internal"))?;

    use crate::assistant::{SaidNow, Sent};
    match said {
        Ok(Some(SaidNow::Injected)) => Ok(Json(serde_json::json!({ "said_now": true }))),
        Ok(Some(SaidNow::Sent(Sent::Turn(id)))) => Ok(Json(serde_json::json!({ "turn_id": id }))),
        Ok(Some(SaidNow::Sent(Sent::Queued))) => Ok(Json(serde_json::json!({ "queued": true }))),
        Ok(None) => Err(refusal(StatusCode::NOT_FOUND, "not_found")),
        Err(error) if error == crate::chats::transfer::CHAT_FROZEN => {
            Err(refusal(StatusCode::CONFLICT, "chat_frozen"))
        }
        Err(error) if error == crate::assistant::RELAY_DROPPED => {
            Err(refusal(StatusCode::CONFLICT, "relay_dropped"))
        }
        Err(error) => {
            if let crate::chats::transfer::Gate::Moved(_) =
                crate::chats::transfer::gate(&pool, &chat_id).await
            {
                return Err(refusal(StatusCode::CONFLICT, "chat_moved"));
            }
            tracing::warn!(%error, chat_id, "saying a waiting message now failed");
            Err(refusal(StatusCode::INTERNAL_SERVER_ERROR, "internal"))
        }
    }
}

/// Names under this conversation's own working directory, for completing an `@'`.
///
/// The root comes from the chat's row and never from the caller: a route taking a directory would
/// read any directory. Where the turns already run is the only defensible root, since the model can
/// open those files anyway.
///
/// A directory that is gone reads as `rooted: false`, like having none, not as an empty search.
pub(super) async fn get_chat_files(
    State(state): State<AppState>,
    Path(chat_id): Path<String>,
    Query(query): Query<MentionQuery>,
) -> Result<Json<MentionsOut>, StatusCode> {
    let cwd = crate::chats::opened_in(&state.pool, &chat_id)
        .await
        .map_err(|error| {
            tracing::warn!(%error, "reading where a conversation runs failed");
            StatusCode::INTERNAL_SERVER_ERROR
        })?
        .ok_or(StatusCode::NOT_FOUND)?;

    let Some(cwd) = cwd else {
        return Ok(Json(MentionsOut {
            rooted: false,
            found: crate::mentions::Found {
                hits: Vec::new(),
                truncated: false,
            },
        }));
    };

    let typed: String = query.q.chars().take(MENTION_QUERY_LIMIT).collect();
    // Off the async runtime: a directory walk on a keystroke would stall that thread.
    let answered = tokio::task::spawn_blocking(move || {
        let root = std::path::Path::new(&cwd);
        root.is_dir()
            .then(|| crate::mentions::matching(root, &typed))
    })
    .await
    .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;

    Ok(Json(match answered {
        Some(found) => MentionsOut {
            rooted: true,
            found,
        },
        None => MentionsOut {
            rooted: false,
            found: crate::mentions::Found {
                hits: Vec::new(),
                truncated: false,
            },
        },
    }))
}

/// Every relay sent by any of `turns`, in one read.
///
/// An `IN` list over the turn ids, not a query per turn: this runs on every transcript poll.
///
/// Empty turns answer empty without a query, since `IN ()` is not valid SQLite.
pub(super) async fn relays_sent_by(
    pool: &sqlx::SqlitePool,
    turns: &[AssistantTurn],
) -> sqlx::Result<Vec<RelaySent>> {
    if turns.is_empty() {
        return Ok(Vec::new());
    }
    // `push_bind` writes the placeholder and binds in one step, so their counts cannot drift apart.
    let mut query = sqlx::QueryBuilder::<sqlx::Sqlite>::new(
        "SELECT rel.to_chat_id AS chat_id, dst.title AS title, rel.body AS body,
                rel.sending_run_id AS sending_run_id
           FROM chat_relays rel
           LEFT JOIN chats dst ON dst.chat_id = rel.to_chat_id
          WHERE rel.sending_run_id IN (",
    );
    // LEFT JOIN: an unnamed destination has no title and must still resolve.
    let mut separated = query.separated(", ");
    for turn in turns {
        separated.push_bind(turn.id);
    }
    query.push(") ORDER BY rel.id");
    query.build_query_as::<RelaySent>().fetch_all(pool).await
}

/// A chat's turns, oldest first.
///
/// Ordered by id, not `created_at`: turns of one conversation can share a timestamp to the second.
/// The limit takes the LAST turns and then restores order, so a long conversation opens on its
/// recent end.
pub(super) async fn get_assistant_chat(
    State(state): State<AppState>,
    Path(chat_id): Path<String>,
    Query(query): Query<TranscriptQuery>,
    headers: axum::http::HeaderMap,
) -> Result<Json<TranscriptOut>, StatusCode> {
    // 404 for an id nothing ever used. A `chats` row, an assistant run OR a queued message is
    // enough, so archived chats, Telegram chats (no row) and chats with only a waiting message read.
    let known: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM chats WHERE chat_id = ?)
             OR EXISTS (SELECT 1 FROM runs WHERE chat_id = ? AND mode = 'assistant')
             OR EXISTS (SELECT 1 FROM chat_queue WHERE chat_id = ?)",
    )
    .bind(&chat_id)
    .bind(&chat_id)
    .bind(&chat_id)
    .fetch_one(&state.pool)
    .await
    .map_err(|error| {
        tracing::warn!(%error, "looking up an assistant chat failed");
        StatusCode::INTERNAL_SERVER_ERROR
    })?;
    if !known {
        return Err(StatusCode::NOT_FOUND);
    }
    // Only the visible transcript poll sends this header (`useChatTranscript`), so other reads
    // never keep the chat's process alive.
    if headers.get("x-nucleos-chat-open").is_some_and(|v| v == "1") {
        crate::assistant::mark_open(&chat_id);
        // Warm the opened chat's process so the first turn does not pay the spawn.
        crate::assistant::prewarm_open_chat(&state, &chat_id);
    }
    // A missing bound is no bound (`i64::MAX` / 0), so one query serves the recent end and pages.
    let before = query.before.unwrap_or(i64::MAX);
    let after = query.after.unwrap_or(0);
    // One more row than asked for, never returned: it answers `more` without a second COUNT.
    //
    // LEFT JOINs: most turns have no relay, and a relay whose source chat was archived still
    // resolves. A null `src.title` is an unnamed conversation, not a missing one.
    let mut turns = sqlx::query_as::<_, AssistantTurn>(
        "SELECT r.id, r.prompt AS asked, r.status,
                r.cost_usd, r.answered_by, r.session_id, r.created_at, r.completed_at,
                r.model, r.cache_ttl, r.context_fill,
                r.tools_used, r.thought, r.thought_tokens, r.prompt_images, r.compacted,
                EXISTS(SELECT 1 FROM chat_compactions cc WHERE cc.run_id = r.id) AS compaction,
                rel.from_chat_id AS relayed_from_chat_id,
                src.title        AS relayed_from_title,
                r.origin
           FROM runs r
           LEFT JOIN chat_relays rel ON rel.id = r.from_relay_id
           LEFT JOIN chats src ON src.chat_id = rel.from_chat_id
          WHERE r.chat_id = ? AND r.mode = 'assistant' AND r.id < ? AND r.id > ?
          ORDER BY r.id DESC
          LIMIT ?",
    )
    .bind(&chat_id)
    .bind(before)
    .bind(after)
    .bind(ASSISTANT_TRANSCRIPT_LIMIT + 1)
    .fetch_all(&state.pool)
    .await
    .map_err(|error| {
        tracing::warn!(%error, "reading an assistant chat failed");
        StatusCode::INTERNAL_SERVER_ERROR
    })?;
    let more = turns.len() as i64 > ASSISTANT_TRANSCRIPT_LIMIT;
    turns.truncate(ASSISTANT_TRANSCRIPT_LIMIT as usize);
    turns.reverse();
    for turn in &mut turns {
        let output = crate::execution::runs::run_output::get(&state.pool, turn.id)
            .await
            .map_err(|error| {
                tracing::warn!(%error, "reading an assistant turn's output failed");
                StatusCode::INTERNAL_SERVER_ERROR
            })?
            .unwrap_or_default();
        turn.answer = output.stdout;
        turn.error = output.stderr;
    }
    // One query for the whole transcript, not per turn: this is the most frequently polled route.
    // Empty on a failure rather than a 500: a missing note beats a conversation that will not open.
    let sent = relays_sent_by(&state.pool, &turns)
        .await
        .unwrap_or_default();
    // Empty on a failure, as above. Bounded to the page: only what was said into a turn at or above
    // the page's lowest one can belong to a turn this response carries.
    let said = match turns.first() {
        Some(oldest) => sqlx::query_as::<_, crate::assistant::SaidDuring>(
            "SELECT run_id, text, created_at FROM chat_said_now
              WHERE chat_id = ? AND run_id >= ? ORDER BY id",
        )
        .bind(&chat_id)
        .bind(oldest.id)
        .fetch_all(&state.pool)
        .await
        .unwrap_or_default(),
        None => Vec::new(),
    };
    // Notices from the page's own time onward, or all when the page is the whole history.
    let notices = match turns.first() {
        Some(oldest) if more => {
            crate::chats::notices::for_chat_since(&state.pool, &chat_id, &oldest.created_at).await
        }
        _ => crate::chats::notices::for_chat(&state.pool, &chat_id).await,
    }
    .unwrap_or_default();
    // `assistant::handed_over` is the one reader of the column's shape.
    let handed = crate::assistant::handed_over(&state.pool, &chat_id).await;
    // Read once per conversation, not per turn; a failure reads as the default.
    let context_window = crate::assistant::window_for(
        crate::chats::brain_of(&state.pool, &chat_id)
            .await
            .unwrap_or_default(),
        crate::chats::answering(&state.pool, &chat_id)
            .await
            .map(|answering| answering.context_window)
            .unwrap_or_default(),
    );
    // Empty on a failure rather than a 500, as above.
    let queued = crate::chats::queued(&state.pool, &chat_id)
        .await
        .unwrap_or_default();
    Ok(Json(TranscriptOut {
        untrusted_first_call: crate::hooks::untrusted_first_call_for(&chat_id)
            .map(|tool| UntrustedFirstCall { tool }),
        handed,
        queued,
        asks: crate::hooks::asks_for(&chat_id),
        more,
        notices,
        turns: turns
            .into_iter()
            .map(|turn| {
                // Without their answers (see `ToolCall::result`); `get_turn_tools` fetches them.
                let did: Vec<crate::execution::runner::ToolCall> = turn
                    .tools_used
                    .as_deref()
                    .and_then(|json| {
                        serde_json::from_str::<Vec<crate::execution::runner::ToolCall>>(json).ok()
                    })
                    .unwrap_or_default()
                    .into_iter()
                    .map(crate::execution::runner::ToolCall::without_result)
                    .collect();
                let thought = turn
                    .thought
                    .as_deref()
                    .and_then(|json| serde_json::from_str(json).ok())
                    .unwrap_or_default();
                let images = turn
                    .prompt_images
                    .as_deref()
                    .and_then(|json| serde_json::from_str(json).ok())
                    .unwrap_or_default();
                let relayed_to = sent
                    .iter()
                    .filter(|relay| relay.sending_run_id == turn.id)
                    .map(|relay| RelaySent {
                        chat_id: relay.chat_id.clone(),
                        title: relay.title.clone(),
                        body: relay.body.clone(),
                        sending_run_id: relay.sending_run_id,
                    })
                    .collect();
                let said_now = said
                    .iter()
                    .filter(|said| said.run_id == turn.id)
                    .cloned()
                    .collect();
                AssistantTurnOut {
                    turn,
                    did,
                    images,
                    thought,
                    context_window,
                    relayed_to,
                    said_now,
                }
            })
            .collect(),
    }))
}

#[derive(serde::Deserialize)]
pub(super) struct ListChatsQuery {
    /// Archived conversations instead of the live list.
    #[serde(default)]
    pub(super) archived: bool,
}

/// The conversations the app opened, most recently active first.
///
/// The Telegram sidecar's chats are absent because no row is created for them; the only door into
/// `chats` is `create_chat`.
pub(super) async fn list_chats(
    State(state): State<AppState>,
    Query(query): Query<ListChatsQuery>,
) -> Result<Json<Vec<crate::chats::ChatSummary>>, StatusCode> {
    let rows = if query.archived {
        crate::chats::list_archived(&state.pool).await
    } else {
        crate::chats::list(&state.pool).await
    };
    let config = crate::config::models_config_now();
    rows.map(|rows| {
        Json(
            rows.into_iter()
                .map(|row| {
                    let asks = crate::hooks::asks_for(&row.chat_id).len();
                    let mut row = crate::chats::settle(row, asks);
                    row.cannot_auto_compact = !engine_of(
                        &config,
                        crate::chats::Brain::from_wire(&row.brain),
                        row.model.as_deref(),
                    )
                    .measures_fill();
                    row.doing = row
                        .running_turn_id
                        .and_then(|id| crate::chats::list::doing_of(&state.run_tails, id));
                    row.asking = crate::hooks::oldest_ask_for(&row.chat_id).map(|ask| {
                        crate::chats::list::AskPeek {
                            tool: ask.tool,
                            detail: ask.detail,
                        }
                    });
                    row
                })
                .collect(),
        )
    })
    .map_err(|error| {
        tracing::warn!(%error, "listing chats failed");
        StatusCode::INTERNAL_SERVER_ERROR
    })
}

/// How many conversations are archived, without sending them.
async fn get_archived_count(
    State(state): State<AppState>,
) -> Result<Json<crate::chats::list::ArchivedCount>, StatusCode> {
    crate::chats::list::archived_count(&state.pool)
        .await
        .map(Json)
        .map_err(|error| {
            tracing::warn!(%error, "counting archived chats failed");
            StatusCode::INTERNAL_SERVER_ERROR
        })
}

/// Starts this conversation's next turn on a fresh window, with a replay of what was recently said.
///
/// Closer to `/clear` than `/compact`: the CLI SUMMARISES a full context in the same session on its
/// own, whereas this drops the session entirely. The next turn starts clean and is handed a few
/// hundred tokens of recent exchanges.
pub(super) async fn post_fresh_context(
    State(state): State<AppState>,
    Path(chat_id): Path<String>,
) -> Result<StatusCode, StatusCode> {
    chat_must_exist(&state, &chat_id).await?;
    // A live turn writes its session back when it ends (`upsert_session`), which would undo the
    // forget. 409 as `POST /assistant/message` answers.
    if crate::assistant::is_busy(&chat_id) {
        return Err(StatusCode::CONFLICT);
    }

    crate::assistant::forget_session(&state.pool, &chat_id)
        .await
        .map_err(|error| {
            tracing::warn!(%error, "starting a conversation on a fresh context failed");
            StatusCode::INTERNAL_SERVER_ERROR
        })?;
    Ok(StatusCode::NO_CONTENT)
}

/// Starts the next turn clean and tells it nothing about what came before — this app's `/clear`.
///
/// The stronger of the two: `/fresh-context` replays what was recently said; this moves the floor
/// of that replay to now. It also hides the tail an editor session was picked up with.
///
/// Turns are not deleted: they stay readable and in `runs`. Clearing decides what the MODEL is
/// shown, not what happened (as `handoff.rs` does for history).
pub(super) async fn post_clear_context(
    State(state): State<AppState>,
    Path(chat_id): Path<String>,
) -> Result<StatusCode, StatusCode> {
    chat_must_exist(&state, &chat_id).await?;
    // The floor is the id of the LAST run, and a turn in flight already has a row: clearing now
    // would put the floor above a turn that has not answered yet.
    if crate::assistant::is_busy(&chat_id) {
        return Err(StatusCode::CONFLICT);
    }

    crate::chats::clear_context(&state.pool, &chat_id)
        .await
        .map_err(|error| {
            tracing::warn!(%error, "clearing what a conversation is shown failed");
            StatusCode::INTERNAL_SERVER_ERROR
        })?;
    // Both, in this order: the cut decides what a fresh turn is TOLD; forgetting the session stops
    // the next turn resuming the old window.
    crate::assistant::forget_session(&state.pool, &chat_id)
        .await
        .map_err(|error| {
            tracing::warn!(%error, "forgetting a cleared conversation's session failed");
            StatusCode::INTERNAL_SERVER_ERROR
        })?;
    Ok(StatusCode::NO_CONTENT)
}

/// A 404 for a conversation this daemon does not have — never opened here, or archived.
///
/// Checked before anything is written, so a route never reports success for an UPDATE that matched
/// no row.
pub(super) async fn chat_must_exist(state: &AppState, chat_id: &str) -> Result<(), StatusCode> {
    match crate::chats::get(&state.pool, chat_id).await {
        Ok(Some(_)) => Ok(()),
        Ok(None) => Err(StatusCode::NOT_FOUND),
        Err(_) => Err(StatusCode::INTERNAL_SERVER_ERROR),
    }
}

/// Records that this conversation has been read.
///
/// Its own route, not a field on `PATCH`, which answers 409 while a chat is busy; reading a chat
/// mid-turn is the ordinary case.
///
/// Takes no body: `chats::mark_seen` decides the watermark, since a client-named one could mark a
/// turn it has not drawn yet and swallow the answer it was meant to announce.
pub(super) async fn post_chat_seen(
    State(state): State<AppState>,
    Path(chat_id): Path<String>,
) -> Result<StatusCode, StatusCode> {
    // 404 before writing: never `204` over an UPDATE that matched no row.
    if crate::chats::get(&state.pool, &chat_id)
        .await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?
        .is_none()
    {
        return Err(StatusCode::NOT_FOUND);
    }

    crate::chats::mark_seen(&state.pool, &chat_id)
        .await
        .map(|()| StatusCode::NO_CONTENT)
        .map_err(|error| {
            tracing::warn!(%error, "marking a chat read failed");
            StatusCode::INTERNAL_SERVER_ERROR
        })
}

/// Puts an archived conversation back on the list: 204, or 404 when it was not archived.
pub(super) async fn post_chat_restore(
    State(state): State<AppState>,
    Path(chat_id): Path<String>,
) -> Result<StatusCode, StatusCode> {
    match crate::chats::restore(&state.pool, &chat_id).await {
        Ok(true) => Ok(StatusCode::NO_CONTENT),
        Ok(false) => Err(StatusCode::NOT_FOUND),
        Err(error) => {
            tracing::warn!(%error, "restoring a chat failed");
            Err(StatusCode::INTERNAL_SERVER_ERROR)
        }
    }
}

/// Takes a conversation off the list, and leaves every turn of it in place.
///
/// Archive, not delete: every turn is a billed run, and removing rows would hide spend. The
/// transcript stays readable by chat id.
pub(super) async fn delete_chat(
    State(state): State<AppState>,
    Path(chat_id): Path<String>,
) -> Result<axum::response::Response, StatusCode> {
    let failed = |error: sqlx::Error| {
        tracing::warn!(%error, "archiving a chat failed");
        StatusCode::INTERNAL_SERVER_ERROR
    };

    // 404 rather than `204` for an archive that matched nothing.
    if crate::chats::get(&state.pool, &chat_id)
        .await
        .map_err(failed)?
        .is_none()
    {
        return Ok(refusal_with_detail(
            StatusCode::NOT_FOUND,
            "chat_not_found",
            "There is no such conversation, or it is already archived.".to_string(),
        )
        .into_response());
    }

    // Putting away a conversation that is answering would hide a turn that is still being paid
    // for, and its answer would land in a chat nobody can see.
    let answering: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM runs
                         WHERE chat_id = ? AND mode = 'assistant'
                           AND status IN ('running', 'pending'))",
    )
    .bind(&chat_id)
    .fetch_one(&state.pool)
    .await
    .map_err(failed)?;
    if answering || crate::assistant::is_busy(&chat_id) {
        return Ok(refusal_with_detail(
            StatusCode::CONFLICT,
            "chat_busy",
            "This conversation is answering right now. Stop it or wait for the answer, then archive it."
                .to_string(),
        )
        .into_response());
    }

    // Messages still waiting would be sent into a conversation nobody can see.
    if !crate::chats::queued(&state.pool, &chat_id)
        .await
        .map_err(failed)?
        .is_empty()
    {
        return Ok(refusal_with_detail(
            StatusCode::CONFLICT,
            "chat_queued",
            "This conversation has messages waiting to be sent. Remove them or let them go, then archive it."
                .to_string(),
        )
        .into_response());
    }

    crate::chats::archive(&state.pool, &chat_id)
        .await
        .map_err(failed)?;
    // The chat's agent tabs go with it.
    let now = chrono::Utc::now().to_rfc3339();
    if let Err(error) =
        crate::browser::close_sessions_of_archived_chat(&state.pool, &state.browser, &chat_id, &now)
            .await
    {
        tracing::warn!(chat = %chat_id, %error, "the archived chat's browser sessions were not closed");
    }
    Ok(StatusCode::NO_CONTENT.into_response())
}

#[cfg(test)]
mod untrusted_notice_tests {
    use super::*;

    /// The transcript carries `untrusted_first_call: {"tool": ...}` once the hook has seen the
    /// session's first `ReadsUntrusted` call, and `null` otherwise.
    #[tokio::test]
    async fn transcript_carries_untrusted_first_call_or_null() {
        let state = super::super::tests::test_state().await;
        let chat_id = crate::chats::create(&state.pool, crate::chats::Brain::Cloud, None)
            .await
            .unwrap();
        let read = |state: AppState, chat_id: String| async move {
            let Json(out) = get_assistant_chat(
                State(state),
                Path(chat_id),
                Query(serde_json::from_value(serde_json::json!({})).unwrap()),
                axum::http::HeaderMap::new(),
            )
            .await
            .unwrap();
            serde_json::to_value(&out).unwrap()
        };

        let before = read(state.clone(), chat_id.clone()).await;
        assert!(
            before
                .get("untrusted_first_call")
                .is_some_and(|v| v.is_null()),
            "no untrusted call yet, so the key must be present and null: {before}"
        );

        crate::hooks::note_untrusted_call(&chat_id, "get_email");
        let after = read(state, chat_id).await;
        assert_eq!(
            after["untrusted_first_call"],
            serde_json::json!({ "tool": "get_email" })
        );
    }
}

#[cfg(test)]
mod list_row_tests {
    use crate::http::build_router;
    use axum::body::Body;
    use axum::http::Request;
    use tower::ServiceExt;

    async fn get(state: &crate::state::AppState, uri: &str) -> serde_json::Value {
        let response = build_router(state.clone())
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri(uri)
                    .header("Authorization", "Bearer test-token")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), axum::http::StatusCode::OK, "{uri}");
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        serde_json::from_slice(&bytes).unwrap()
    }

    fn row<'a>(rows: &'a serde_json::Value, chat_id: &str) -> &'a serde_json::Value {
        rows.as_array()
            .unwrap()
            .iter()
            .find(|row| row["chat_id"] == chat_id)
            .unwrap()
    }

    #[tokio::test]
    async fn the_list_carries_the_running_tool_and_the_oldest_question() {
        let state = crate::http::tests::test_state().await;
        let busy = crate::chats::create(&state.pool, crate::chats::Brain::Cloud, None)
            .await
            .unwrap();
        let idle = crate::chats::create(&state.pool, crate::chats::Brain::Cloud, None)
            .await
            .unwrap();
        let run_id = sqlx::query(
            "INSERT INTO runs (prompt, status, mode, chat_id, cost_usd, created_at)
             VALUES ('p', 'running', 'assistant', ?, 0.5, ?)",
        )
        .bind(&busy)
        .bind(chrono::Utc::now().to_rfc3339())
        .execute(&state.pool)
        .await
        .unwrap()
        .last_insert_rowid();
        let tool = r#"{"type":"assistant","message":{"content":[{"type":"tool_use","id":"t1","name":"Edit","input":{}}]}}"#;
        state.run_tails.lock().unwrap().insert(
            run_id,
            std::sync::Arc::new(std::sync::Mutex::new(format!("{tool}\n"))),
        );
        // The registry is process-wide and holds one question per run: run ids no other test uses.
        crate::hooks::ask_about(&busy, 9_400_002, "Write", None);
        crate::hooks::ask_about(&busy, 9_400_001, "Bash", Some("ls".to_owned()));

        let rows = get(&state, "/assistant/chats").await;
        let listed = row(&rows, &busy);
        assert_eq!(listed["doing"], "Edit");
        assert_eq!(
            listed["asking"],
            serde_json::json!({ "tool": "Bash", "detail": "ls" })
        );
        assert_eq!(listed["pending_asks"], 2);
        assert_eq!(listed["spent_usd"], 0.5);
        let listed = row(&rows, &idle);
        assert_eq!(listed["doing"], serde_json::Value::Null);
        assert_eq!(listed["asking"], serde_json::Value::Null);

        crate::hooks::forget_asks_for_chat(&busy);
    }

    #[tokio::test]
    async fn the_archived_count_has_its_own_route() {
        let state = crate::http::tests::test_state().await;
        let chat = crate::chats::create(&state.pool, crate::chats::Brain::Cloud, None)
            .await
            .unwrap();
        let count = |n: i64| serde_json::json!({ "count": n });
        assert_eq!(
            get(&state, "/assistant/chats/archived-count").await,
            count(0)
        );

        crate::chats::archive(&state.pool, &chat).await.unwrap();
        assert_eq!(
            get(&state, "/assistant/chats/archived-count").await,
            count(1)
        );
    }

    async fn post(
        state: &crate::state::AppState,
        uri: &str,
        body: serde_json::Value,
    ) -> (axum::http::StatusCode, serde_json::Value) {
        let response = build_router(state.clone())
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(uri)
                    .header("Authorization", "Bearer test-token")
                    .header("Content-Type", "application/json")
                    .body(Body::from(body.to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        (status, serde_json::from_slice(&bytes).unwrap_or_default())
    }

    #[tokio::test]
    async fn a_chat_created_in_a_project_gets_its_registered_root() {
        let state = crate::http::tests::test_state().await;
        sqlx::query(
            "INSERT INTO autopilot_state (project_id, mode, project_root)
             VALUES ('roster-a', 'off', '/work/roster-a')",
        )
        .execute(&state.pool)
        .await
        .unwrap();

        // A path in the body is not a field: the root is the roster's.
        let (status, made) = post(
            &state,
            "/assistant/chats",
            serde_json::json!({ "project_id": "roster-a", "cwd": "/elsewhere" }),
        )
        .await;

        assert_eq!(status, axum::http::StatusCode::OK, "{made}");
        let cwd: Option<String> = sqlx::query_scalar("SELECT cwd FROM chats WHERE chat_id = ?")
            .bind(made["chat_id"].as_str().unwrap())
            .fetch_one(&state.pool)
            .await
            .unwrap();
        assert_eq!(cwd.as_deref(), Some("/work/roster-a"));
    }

    #[tokio::test]
    async fn an_unknown_project_is_404_and_leaves_no_chat() {
        let state = crate::http::tests::test_state().await;
        // The schema seeds a chat of its own, so the count is compared rather than expected empty.
        let count =
            || sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM chats").fetch_one(&state.pool);
        let before = count().await.unwrap();

        let (status, _) = post(
            &state,
            "/assistant/chats",
            serde_json::json!({ "project_id": "nobody" }),
        )
        .await;

        assert_eq!(status, axum::http::StatusCode::NOT_FOUND);
        assert_eq!(count().await.unwrap(), before);
    }

    #[tokio::test]
    async fn saying_a_queued_message_of_another_chat_is_404_and_keeps_it() {
        let state = crate::http::tests::test_state().await;
        let chat = crate::chats::create(&state.pool, crate::chats::Brain::Cloud, None)
            .await
            .unwrap();
        crate::chats::enqueue(&state.pool, &chat, "waiting", "shell", "[]")
            .await
            .unwrap();
        let id = crate::chats::queued(&state.pool, &chat).await.unwrap()[0].id;

        for uri in [
            format!("/assistant/chats/other/queue/{id}/say-now"),
            format!("/assistant/chats/{chat}/queue/{}/say-now", id + 1),
        ] {
            let (status, _) = post(&state, &uri, serde_json::json!({})).await;
            assert_eq!(status, axum::http::StatusCode::NOT_FOUND, "{uri}");
        }
        assert_eq!(
            crate::chats::queued(&state.pool, &chat)
                .await
                .unwrap()
                .len(),
            1
        );
    }
}
