//! Creating and editing a conversation and its groups (`POST /assistant/chats`, `PATCH /assistant/chats/{chat_id}`, `/assistant/chat-groups*`).

use super::*;

pub(super) fn routes() -> Router<AppState> {
    Router::new()
        .route("/assistant/chats/{chat_id}/title", post(post_chat_title))
        .route(
            "/assistant/chat-groups",
            get(list_chat_groups).post(create_chat_group),
        )
        .route(
            "/assistant/chat-groups/{group_id}",
            axum::routing::patch(rename_chat_group).delete(delete_chat_group),
        )
        .route(
            "/assistant/chats/{chat_id}/group",
            axum::routing::put(put_chat_group),
        )
        .route(
            "/assistant/chats/{chat_id}/auto-compact",
            axum::routing::put(put_chat_auto_compact),
        )
}

#[derive(serde::Deserialize)]
pub(super) struct AutoCompactSwitch {
    enabled: bool,
}

/// Turns automatic compaction on or off for one conversation. Sets a flag and starts nothing, so
/// the kill switch does not guard it.
pub(super) async fn put_chat_auto_compact(
    State(state): State<AppState>,
    Path(chat_id): Path<String>,
    Json(body): Json<AutoCompactSwitch>,
) -> Result<StatusCode, StatusCode> {
    match crate::chats::set_auto_compact(&state.pool, &chat_id, body.enabled).await {
        Ok(true) => Ok(StatusCode::NO_CONTENT),
        Ok(false) => Err(StatusCode::NOT_FOUND),
        Err(error) => {
            tracing::warn!(%error, "setting the auto-compact switch failed");
            Err(StatusCode::INTERNAL_SERVER_ERROR)
        }
    }
}

#[derive(serde::Deserialize)]
pub(super) struct CreateChatRequest {
    /// Absent means cloud, matching the column default.
    pub(super) brain: Option<String>,
    /// The id of an IDE session this conversation continues.
    ///
    /// The ID and nothing else. The directory it runs in is looked up from the transcript, never
    /// accepted here — a caller that could name its own working directory could name one where the
    /// classifier hook is wired and collect the tools that come with it.
    pub(super) continue_session: Option<String>,
    /// The roster project the conversation opens in; its registered root becomes the `cwd`.
    ///
    /// The ID and nothing else, for the reason above. Not accepted together with
    /// `continue_session`, which brings its own directory.
    pub(super) project_id: Option<String>,
    /// Which model answers, as a choice id from `GET /assistant/models`.
    ///
    /// A plain `Option` and not the PATCH's `Option<Option<_>>`: there is no conversation to
    /// unpin, so absent and null mean the same.
    pub(super) model: Option<String>,
    /// How hard it is asked to think.
    pub(super) effort: Option<String>,
    /// What the conversation may do without asking, from its first message.
    ///
    /// Written INTO the row rather than applied a step later: a rung that failed to take would
    /// leave the conversation on `auto`, wider than asked for; see `chats::create_on`. Absent
    /// means `auto`. A spelling outside the five fails the request rather than falling back, so a
    /// typo cannot widen what a conversation may do.
    pub(super) permission_mode: Option<crate::chats::PermissionMode>,
    /// Who answers when the chosen model is unavailable, as choice ids in the order to try them.
    #[serde(default)]
    pub(super) fallback_model: Vec<String>,
    /// Absolute paths this conversation's tools may also reach.
    #[serde(default)]
    pub(super) extra_dirs: Vec<String>,
    /// The most one turn may spend, in dollars.
    pub(super) turn_budget_usd: Option<f64>,
    /// The helpers it may hand work to, added to the ones the CLI finds in the project itself.
    #[serde(default)]
    pub(super) agents: Vec<crate::execution::runner::Subagent>,
    /// Standing instructions appended to its system prompt.
    pub(super) system_prompt: Option<String>,
    /// Built-in tools it may not reach for.
    #[serde(default)]
    pub(super) denied_tools: Vec<String>,
}

/// How many exchanges a conversation too large to resume is handed.
///
/// Deliberately the same count `recent_exchanges` replays for a rotated conversation: one policy.
pub(super) const HANDOVER_EXCHANGES: usize = 6;

/// Opens a conversation, and answers with the id it was given.
///
/// The id is minted by the daemon, never accepted from the body: `chat_id` reaches a filename in
/// `assistant.rs`'s temporary MCP config.
pub(super) async fn create_chat(
    State(state): State<AppState>,
    Json(body): Json<CreateChatRequest>,
) -> Result<Json<serde_json::Value>, ChatRefusal> {
    // A named model outranks any `brain` beside it (as in `patch_chat`): `local` plus a cloud
    // model would be sent to Ollama under a name it has never heard.
    let brain = match body.model.as_deref() {
        Some(id) => chosen_brain(&state, id, Asking::Chat).await?,
        None => crate::chats::Brain::from_wire(body.brain.as_deref().unwrap_or("cloud")),
    };
    // All validated before the row exists, so a bad value leaves no conversation behind.
    if let Some(level) = body.effort.as_deref()
        && !crate::config::is_effort_level(&models_config(), level)
    {
        return Err(StatusCode::BAD_REQUEST.into());
    }
    checked_fallback(&body.fallback_model)?;
    checked_dirs(&body.extra_dirs).await?;
    if let Some(amount) = body.turn_budget_usd {
        checked_budget(amount)?;
    }
    checked_agents(&body.agents)?;
    if let Some(text) = body.system_prompt.as_deref() {
        checked_instructions(text)?;
    }
    checked_denials(&body.denied_tools)?;

    // Resolved BEFORE the row is written, so a session the daemon cannot find leaves nothing behind.
    let continued = match body.continue_session.clone() {
        None => None,
        Some(session_id) => {
            let root = crate::sessions::default_root().ok_or(StatusCode::NOT_FOUND)?;
            let found =
                tokio::task::spawn_blocking(move || crate::sessions::find(&root, &session_id))
                    .await
                    .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
            Some(found.ok_or(StatusCode::NOT_FOUND)?)
        }
    };

    let cwd = match body.project_id.as_deref() {
        None => None,
        Some(_) if continued.is_some() => return Err(StatusCode::BAD_REQUEST.into()),
        Some(project_id) => Some(
            crate::governance::autopilot::root_of(&state.pool, project_id)
                .await
                .map_err(|error| {
                    tracing::warn!(%error, "reading a project's root failed");
                    StatusCode::INTERNAL_SERVER_ERROR
                })?
                .ok_or(StatusCode::NOT_FOUND)?,
        ),
    };

    let chat_id = crate::chats::create_in(
        &state.pool,
        brain,
        continued.as_ref(),
        body.permission_mode
            .unwrap_or(crate::chats::PermissionMode::Auto),
        cwd.as_deref(),
    )
    .await
    .map_err(|error| {
        tracing::warn!(%error, "opening a chat failed");
        StatusCode::INTERNAL_SERVER_ERROR
    })?;

    // Preferences applied after the row exists. A failure is logged, not fatal: the conversation
    // is open and usable on the configured model, and a 500 would claim nothing was created.
    if body.model.is_some() || body.effort.is_some() {
        if let Err(error) =
            crate::chats::set_model(&state.pool, &chat_id, body.model.as_deref()).await
        {
            tracing::warn!(%error, chat_id = %chat_id, "the new conversation kept the configured model");
        }
        if let Err(error) =
            crate::chats::set_effort(&state.pool, &chat_id, body.effort.as_deref()).await
        {
            tracing::warn!(%error, chat_id = %chat_id, "the new conversation kept the default effort");
        }
    }
    // Each guard reads "the caller sent one, AND writing it failed"; sending nothing writes nothing.
    if !body.fallback_model.is_empty()
        && let Err(error) =
            crate::chats::set_fallback(&state.pool, &chat_id, &body.fallback_model).await
    {
        tracing::warn!(%error, chat_id = %chat_id, "the new conversation kept no fallback");
    }
    if !body.extra_dirs.is_empty()
        && let Err(error) =
            crate::chats::set_extra_dirs(&state.pool, &chat_id, &body.extra_dirs).await
    {
        tracing::warn!(%error, chat_id = %chat_id, "the new conversation reaches only its own directory");
    }
    if body.turn_budget_usd.is_some()
        && let Err(error) =
            crate::chats::set_turn_budget(&state.pool, &chat_id, body.turn_budget_usd).await
    {
        tracing::warn!(%error, chat_id = %chat_id, "the new conversation kept no ceiling");
    }
    if !body.agents.is_empty()
        && let Err(error) = crate::chats::set_agents(&state.pool, &chat_id, &body.agents).await
    {
        tracing::warn!(%error, chat_id = %chat_id, "the new conversation defined no helpers");
    }
    if body.system_prompt.is_some()
        && let Err(error) =
            crate::chats::set_system_prompt(&state.pool, &chat_id, body.system_prompt.as_deref())
                .await
    {
        tracing::warn!(%error, chat_id = %chat_id, "the new conversation kept the default instructions");
    }
    if !body.denied_tools.is_empty()
        && let Err(error) =
            crate::chats::set_denied_tools(&state.pool, &chat_id, &body.denied_tools).await
    {
        tracing::warn!(%error, chat_id = %chat_id, "the new conversation denied no tools of its own");
    }

    // A picked-up session arrives already full, so its context is measured once here to size the
    // window it is given. The only refusal is a session larger than any model's window; below that
    // the CLI itself never sends more than its window and compacts to stay under it.
    if let Some(session) = &continued {
        let read = {
            let session_id = session.session_id.clone();
            match crate::sessions::default_root() {
                Some(root) => tokio::task::spawn_blocking(move || {
                    crate::sessions::conversation(&root, &session_id)
                })
                .await
                .ok()
                .flatten(),
                None => None,
            }
        };
        let carries = read.as_ref().and_then(|read| read.context_estimate);
        // Against the LARGEST window less the CLI's compaction headroom: beyond it the CLI refuses
        // the context outright. An unreadable file answers `None` and is picked up, since failing
        // to measure is not evidence of size.
        let ceiling =
            crate::assistant::LARGEST_WINDOW_TOKENS - crate::assistant::COMPACTION_HEADROOM;
        let resumable = carries.is_none_or(|carries| carries <= ceiling);

        if resumable {
            // Widened BEFORE the session is attached, so the first turn already fits what it
            // inherited. Only upward (clamped by `window_of` on read): small ones keep the default.
            if let Some(carries) = carries
                && carries > crate::assistant::CONTEXT_WINDOW_TOKENS
                && let Err(error) = crate::chats::widen_window(
                    &state.pool,
                    &chat_id,
                    (carries + crate::assistant::COMPACTION_HEADROOM)
                        .min(crate::assistant::LARGEST_WINDOW_TOKENS),
                )
                .await
            {
                tracing::warn!(
                    %error,
                    chat_id = %chat_id,
                    "the conversation was picked up but kept the default window; it will compact sooner"
                );
            }
            // What `get_session` reads to make the first turn resume. A failure is logged, not a
            // 500: the conversation is usable and simply starts a context of its own.
            if let Err(error) = crate::assistant::upsert_session(
                &state.pool,
                &chat_id,
                &session.session_id,
                &chrono::Utc::now().to_rfc3339(),
            )
            .await
            {
                tracing::warn!(
                    %error,
                    chat_id = %chat_id,
                    session_id = %session.session_id,
                    "the conversation was opened but could not be attached to its session; it will start clean"
                );
            }
        } else if let Some(read) = &read {
            // Larger than any model window, so it is handed the tail instead. Stored rather than
            // re-read: the file can be tens of megabytes and the turn path must not touch it.
            let tail = crate::sessions::exchanges(&read.said, HANDOVER_EXCHANGES);
            if !tail.is_empty()
                && let Ok(stored) = serde_json::to_string(&tail)
                && let Err(error) = crate::chats::set_handover(&state.pool, &chat_id, &stored).await
            {
                tracing::warn!(
                    %error,
                    chat_id = %chat_id,
                    "the conversation was opened but could not be handed its predecessor's tail"
                );
            }
        }
    }

    Ok(Json(serde_json::json!({ "chat_id": chat_id })))
}

/// Every named model is on the menu AND is one the agent CLI could take over, or a refusal.
///
/// The same allowlist a pinned model goes through: a fallback the daemon would not run dies at
/// spawn, exactly when the primary is overloaded.
///
/// Cloud only, unlike the pinned model: `--fallback-model` is a flag on the agent CLI, and the
/// local route is a different process that cannot resolve a local name.
pub(super) fn checked_fallback(names: &[String]) -> Result<(), StatusCode> {
    let config = models_config();
    for name in names {
        cloud_choice(&config, name).ok_or(StatusCode::BAD_REQUEST)?;
    }
    Ok(())
}

/// The catalogue entry a name refers to, if it is one the agent CLI could be handed.
///
/// Takes the config rather than reading it so tests can supply one with a local model.
///
/// "Cloud" means the agent CLI. `--fallback-model` and the per-helper `model` in `--agents` are
/// CLI flags the local route cannot resolve. The conversation's OWN model is deliberately not
/// filtered this way: picking it is how a conversation moves onto the local route.
pub(super) fn cloud_choice(
    config: &crate::config::ModelsConfig,
    id: &str,
) -> Option<crate::config::AssistantChoice> {
    config
        .catalogue()
        .into_iter()
        .find(|choice| choice.id == id)
        .filter(|choice| {
            crate::chats::Brain::from_wire(&choice.brain) == crate::chats::Brain::Cloud
        })
}

/// The largest `--agents` value this daemon will write, in characters.
///
/// A helper set travels as ONE argv element, and Windows caps an entire command line at 32767
/// characters. Refused at the door rather than at spawn, where `CreateProcess` fails with an
/// opaque error. More helpers can live in the project's `.claude/agents/`, which this merges with.
///
/// A helper's `tools` list counts toward this total (same serialised object) but is small next to
/// prompts, so it does not move the number.
pub(super) const AGENTS_JSON_CEILING: usize = 8_000;

/// The longest standing instructions this daemon will write, in characters.
///
/// Same command-line limit as `AGENTS_JSON_CEILING`, counted separately: they are separate argv
/// elements, and the message is on that line too.
pub(super) const INSTRUCTIONS_CEILING: usize = 8_000;

/// Standing instructions that will fit on a command line, or a refusal.
///
/// Length is the only check: the text is ONE argv element, never a shell word.
pub(super) fn checked_instructions(text: &str) -> Result<(), StatusCode> {
    if text.len() > INSTRUCTIONS_CEILING {
        return Err(StatusCode::BAD_REQUEST);
    }
    Ok(())
}

/// Every named tool is one this daemon knows how to deny, or a refusal.
///
/// Names only, never the CLI's `Bash(git *)` patterns: a rule that matches nothing is reported
/// only on stderr, so a typo would be a restriction that silently is not one.
pub(super) fn checked_denials(names: &[String]) -> Result<(), StatusCode> {
    for name in names {
        if !crate::execution::runner::BUILTIN_TOOLS.contains(&name.as_str()) {
            return Err(StatusCode::BAD_REQUEST);
        }
    }
    Ok(())
}

/// Every helper is one the CLI would actually build, or a refusal.
///
/// The CLI parses the flag in a try/catch and answers a throw with an EMPTY agent list, silently,
/// so one bad definition costs every helper. What could not survive is refused here instead.
pub(super) fn checked_agents(
    agents: &[crate::execution::runner::Subagent],
) -> Result<(), StatusCode> {
    let config = models_config();
    let mut seen: Vec<&str> = Vec::new();

    for agent in agents {
        // A leading dash reads as a flag (CLI rule); the rest is ours: the name is what a model
        // types to delegate, so spaces or quotes make it uncallable.
        let name = agent.name.trim();
        if name.is_empty()
            || name.len() > 64
            || name.starts_with('-')
            || !name
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
        {
            return Err(StatusCode::BAD_REQUEST);
        }
        // Duplicates would silently collapse into one. Case-sensitive, as the CLI keys on the
        // exact string.
        if seen.contains(&name) {
            return Err(StatusCode::BAD_REQUEST);
        }
        seen.push(name);

        // Both are `min(1)` in the CLI's schema; the description is all the parent model reads to
        // decide whether to delegate.
        if agent.description.trim().is_empty() || agent.prompt.trim().is_empty() {
            return Err(StatusCode::BAD_REQUEST);
        }

        // Same vocabulary as `checked_denials`, here for what a HELPER may be granted. `Some(vec![])`
        // is accepted, not skipped: no tools at all is explicit, and treating it as `None` would
        // drop that restriction.
        if let Some(tools) = &agent.tools {
            checked_denials(tools)?;
        }

        // A helper runs INSIDE the agent CLI, so its model must be cloud (as for the fallback).
        let named = match &agent.model {
            None => None,
            Some(id) => Some(cloud_choice(&config, id).ok_or(StatusCode::BAD_REQUEST)?),
        };

        // Against the helper's OWN model's levels when it named one, else the union. Narrow is safe
        // here because model and effort arrive together and cannot drift between calls.
        if let Some(level) = agent.effort.as_deref() {
            let takes = match &named {
                Some(choice) => choice.efforts.iter().any(|have| have == level),
                None => crate::config::is_effort_level(&config, level),
            };
            if !takes {
                return Err(StatusCode::BAD_REQUEST);
            }
        }
    }

    if crate::execution::runner::agents_json(agents).len() > AGENTS_JSON_CEILING {
        return Err(StatusCode::BAD_REQUEST);
    }
    Ok(())
}

/// Every path is absolute and is a directory that is there, or a refusal.
///
/// Checked here rather than at the first turn, matching `cwd`, so a typo is a refusal and not a
/// model's confusion.
///
/// Absolute because a relative path resolves against the DAEMON's working directory, and this
/// grants tool access. Stored as given, not canonicalised: on Windows that adds a `\\?\` prefix.
pub(super) async fn checked_dirs(paths: &[String]) -> Result<(), StatusCode> {
    for raw in paths {
        let path = std::path::Path::new(raw);
        let is_directory = tokio::fs::metadata(path)
            .await
            .map(|found| found.is_dir())
            .unwrap_or(false);
        if !path.is_absolute() || !is_directory {
            return Err(StatusCode::BAD_REQUEST);
        }
    }
    Ok(())
}

/// A ceiling that is a real amount of money, or a refusal.
///
/// `is_finite` and not just a range check: `format!("{ceiling}")` would hand the CLI the word
/// `inf`. Zero is refused too: a ceiling of nothing cannot answer (clear it instead).
pub(super) fn checked_budget(amount: f64) -> Result<(), StatusCode> {
    if !amount.is_finite() || amount <= 0.0 {
        return Err(StatusCode::BAD_REQUEST);
    }
    Ok(())
}

#[derive(serde::Deserialize)]
pub(super) struct PatchChatRequest {
    pub(super) title: Option<String>,
    pub(super) brain: Option<String>,
    /// What this conversation may do without being asked, from here on.
    ///
    /// A spelling outside the five rungs fails the whole request rather than falling to a default:
    /// the reader's "unknown reads as auto" leniency is for old rows, and a typo must not quietly
    /// widen what a conversation may do.
    pub(super) permission_mode: Option<crate::chats::PermissionMode>,
    /// The project this conversation is about, as an absolute path to a directory.
    ///
    /// The only way a window-opened conversation gets tools: `tool_policy_for` grants them on a
    /// directory plus a wired classifier hook.
    pub(super) cwd: Option<String>,
    /// Which model answers this conversation from here on.
    ///
    /// `Option<Option<_>>` because three states must be distinguishable: ABSENT leaves it alone,
    /// explicit `null` unpins (follow the configured model), a string pins.
    ///
    /// The string is a choice id from `GET /assistant/models`, checked against that list so a bad
    /// one is refused here and not as a turn that dies at spawn.
    #[serde(default, deserialize_with = "sent_even_if_null")]
    pub(super) model: Option<Option<String>>,
    /// `low | medium | high | xhigh | max`, or `null` for the CLI's default. Three states, as `model`.
    #[serde(default, deserialize_with = "sent_even_if_null")]
    pub(super) effort: Option<Option<String>>,
    /// Choice ids to try, in order, when the chosen model is unavailable. `null` or empty clears.
    /// Three states, as `model`.
    #[serde(default, deserialize_with = "sent_even_if_null")]
    pub(super) fallback_model: Option<Option<Vec<String>>>,
    /// Absolute paths this conversation's tools may also reach. `null` or empty clears them.
    #[serde(default, deserialize_with = "sent_even_if_null")]
    pub(super) extra_dirs: Option<Option<Vec<String>>>,
    /// The most one TURN may spend, in dollars. `null` clears the ceiling.
    ///
    /// Per turn, not per conversation: the CLI's flag bounds one invocation.
    #[serde(default, deserialize_with = "sent_even_if_null")]
    pub(super) turn_budget_usd: Option<Option<f64>>,
    /// The helpers this conversation may hand work to. `null` or an empty list clears them.
    ///
    /// The WHOLE set every time, not one added or removed; the last writer wins.
    #[serde(default, deserialize_with = "sent_even_if_null")]
    pub(super) agents: Option<Option<Vec<crate::execution::runner::Subagent>>>,
    /// Standing instructions appended to this conversation's system prompt. `null` or blank clears
    /// them.
    ///
    /// Appended, never substituted: the flag that REPLACES the CLI's system prompt is deliberately
    /// unreachable, because it would drop the tool descriptions and safety framing.
    #[serde(default, deserialize_with = "sent_even_if_null")]
    pub(super) system_prompt: Option<Option<String>>,
    /// Built-in tools this conversation may not reach for. `null` or an empty list clears them.
    ///
    /// The whole set every time, like `agents`.
    #[serde(default, deserialize_with = "sent_even_if_null")]
    pub(super) denied_tools: Option<Option<Vec<String>>>,
    /// Removed: kept only so a PATCH that still sends it is refused, never stored.
    /// `Some(_)` whenever the key is present, `null` included.
    #[serde(default, deserialize_with = "sent_even_if_null")]
    pub(super) ambient_mcp: Option<Option<serde_json::Value>>,
}

/// What the two doors onto a conversation refuse with: a bare status (`Status`), or a reason in the
/// body as `{"detail": ...}` (`WithDetail`, e.g. a model this machine cannot serve). Plain
/// `StatusCode` returns convert through `From`.
///
/// `Coded` is a refusal a client must tell apart by machine, answered as `{"error", "detail"}`.
pub(super) enum ChatRefusal {
    Status(StatusCode),
    WithDetail(StatusCode, String),
    Coded(StatusCode, &'static str, String),
}

impl IntoResponse for ChatRefusal {
    fn into_response(self) -> axum::response::Response {
        match self {
            ChatRefusal::Status(status) => status.into_response(),
            ChatRefusal::WithDetail(status, detail) => {
                (status, Json(serde_json::json!({ "detail": detail }))).into_response()
            }
            ChatRefusal::Coded(status, code, detail) => (
                status,
                Json(serde_json::json!({ "error": code, "detail": detail })),
            )
                .into_response(),
        }
    }
}

impl From<StatusCode> for ChatRefusal {
    fn from(status: StatusCode) -> Self {
        ChatRefusal::Status(status)
    }
}

impl From<BrainRefusal> for ChatRefusal {
    fn from(refusal: BrainRefusal) -> Self {
        match refusal {
            BrainRefusal::UnknownModel => ChatRefusal::Status(StatusCode::BAD_REQUEST),
            // Not a 500: nothing broke, this machine simply cannot run what was asked for.
            BrainRefusal::CannotServe(reason) => {
                ChatRefusal::WithDetail(StatusCode::SERVICE_UNAVAILABLE, reason)
            }
        }
    }
}

/// Renames a conversation, changes which model answers it, or both.
///
/// A rename touches only the row; a model change also drops the chat's resumable session, because
/// the new model has not seen the earlier turns. Done here so no client can forget the step.
pub(super) async fn patch_chat(
    State(state): State<AppState>,
    Path(chat_id): Path<String>,
    Json(body): Json<PatchChatRequest>,
) -> Result<StatusCode, ChatRefusal> {
    // Checked first, or a PATCH on an unknown chat would answer 204 for an UPDATE matching no row.
    if crate::chats::get(&state.pool, &chat_id)
        .await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?
        .is_none()
    {
        return Err(StatusCode::NOT_FOUND.into());
    }

    // Refused before anything is written, whatever the value.
    if body.ambient_mcp.is_some() {
        return Err(ChatRefusal::Coded(
            StatusCode::BAD_REQUEST,
            "ambient_mcp_removed",
            "ambient_mcp is gone: switch MCP servers per chat with /mcp or the MCP panel".into(),
        ));
    }

    // These change something a live turn already uses and nothing else records: `answered_by` is
    // written when the turn's row is born, and the chat's `cwd` is the ONLY record of where a turn
    // ran. 409 rather than a queue, as `POST /assistant/message` answers. A rename is left alone.
    if (body.brain.is_some()
        || body.model.is_some()
        || body.effort.is_some()
        || body.cwd.is_some()
        || body.permission_mode.is_some())
        && crate::assistant::is_busy(&chat_id)
    {
        return Err(StatusCode::CONFLICT.into());
    }

    // Each is fixed on the command line at spawn, so a kept process keeps the old value and can
    // answer on its own between turns (`serve_turn` only compares when a person speaks). Stopped
    // after the edit is written. The rung is not here: it is the hook's alone, and the spontaneous
    // path checks the rest itself.
    let respawns = body.brain.is_some()
        || body.cwd.is_some()
        || body.model.is_some()
        || body.effort.is_some()
        || body.fallback_model.is_some()
        || body.extra_dirs.is_some()
        || body.turn_budget_usd.is_some()
        || body.agents.is_some()
        || body.system_prompt.is_some()
        || body.denied_tools.is_some();

    // Every check first, every write after: a 400 must never leave a good field already stored.
    if let Some(cwd) = body.cwd.as_deref() {
        // Absolute (a relative path resolves against the DAEMON's directory) and an existing
        // directory, checked here rather than at the first turn. Stored as given, not
        // canonicalised: on Windows that adds `\\?\`, and the string is compared against a living
        // process's own.
        let path = std::path::Path::new(cwd);
        let is_directory = tokio::fs::metadata(path)
            .await
            .map(|found| found.is_dir())
            .unwrap_or(false);
        if !path.is_absolute() || !is_directory {
            return Err(StatusCode::BAD_REQUEST.into());
        }
    }

    // A choice names its own route: worked out before any write, applied after `brain` below.
    let model_brain = match &body.model {
        Some(Some(id)) => Some(chosen_brain(&state, id, Asking::Chat).await?),
        // Unpinning says nothing about the route; `brain` keeps what it had.
        _ => None,
    };

    // These deliberately do not join the 409 guard: fallback, extra dirs, ceiling and helpers are
    // read at LAUNCH and recorded nowhere, so a running turn holds its own copy.
    let fallback_names = match &body.fallback_model {
        Some(fallback) => {
            let names = fallback.clone().unwrap_or_default();
            checked_fallback(&names)?;
            Some(names)
        }
        None => None,
    };
    let extra_dirs = match &body.extra_dirs {
        Some(dirs) => {
            let paths = dirs.clone().unwrap_or_default();
            checked_dirs(&paths).await?;
            Some(paths)
        }
        None => None,
    };
    if let Some(Some(amount)) = &body.turn_budget_usd {
        checked_budget(*amount)?;
    }
    let helpers = match &body.agents {
        Some(agents) => {
            let defined = agents.clone().unwrap_or_default();
            checked_agents(&defined)?;
            Some(defined)
        }
        None => None,
    };
    if let Some(Some(text)) = &body.system_prompt {
        checked_instructions(text)?;
    }
    let denials = match &body.denied_tools {
        Some(denied) => {
            let names = denied.clone().unwrap_or_default();
            checked_denials(&names)?;
            Some(names)
        }
        None => None,
    };
    if let Some(Some(level)) = &body.effort
        && !crate::config::is_effort_level(&models_config(), level)
    {
        return Err(StatusCode::BAD_REQUEST.into());
    }
    fn failed(step: &'static str) -> impl FnOnce(sqlx::Error) -> StatusCode {
        move |error| {
            tracing::warn!(%error, step, "editing a conversation failed");
            StatusCode::INTERNAL_SERVER_ERROR
        }
    }

    // One transaction: either every field lands or none does.
    let mut tx = state
        .pool
        .begin()
        .await
        .map_err(failed("opening the edit"))?;
    let mut forget = false;

    if let Some(cwd) = body.cwd.as_deref() {
        crate::chats::set_cwd(&mut *tx, &chat_id, cwd)
            .await
            .map_err(failed("pointing a conversation at a project"))?;
        // The CLI keeps transcripts per project directory, so another tree would not find the
        // session, and its context is about the old tree anyway.
        forget = true;
    }

    if let Some(brain) = body.brain.as_deref() {
        crate::chats::set_brain(&mut *tx, &chat_id, crate::chats::Brain::from_wire(brain))
            .await
            .map_err(failed("changing a chat's model"))?;
        forget = true;
    }

    // Must stay after the brain block: when both are sent and disagree, the model's route wins.
    if let Some(model) = &body.model {
        crate::chats::set_model(&mut *tx, &chat_id, model.as_deref())
            .await
            .map_err(failed("pinning a conversation to a model"))?;
        if let Some(brain) = model_brain {
            crate::chats::set_brain(&mut *tx, &chat_id, brain)
                .await
                .map_err(failed("routing a conversation to its model's brain"))?;
        }
        // The new model has not seen the earlier turns.
        forget = true;
    }

    if let Some(names) = &fallback_names {
        crate::chats::set_fallback(&mut *tx, &chat_id, names)
            .await
            .map_err(failed("naming a conversation's fallback model"))?;
    }

    if let Some(paths) = &extra_dirs {
        crate::chats::set_extra_dirs(&mut *tx, &chat_id, paths)
            .await
            .map_err(failed("widening what a conversation may reach"))?;
    }

    if let Some(ceiling) = &body.turn_budget_usd {
        crate::chats::set_turn_budget(&mut *tx, &chat_id, *ceiling)
            .await
            .map_err(failed("setting what a turn may spend"))?;
    }

    if let Some(defined) = &helpers {
        crate::chats::set_agents(&mut *tx, &chat_id, defined)
            .await
            .map_err(failed("defining a conversation's helpers"))?;
    }

    if let Some(instructions) = &body.system_prompt {
        crate::chats::set_system_prompt(&mut *tx, &chat_id, instructions.as_deref())
            .await
            .map_err(failed("writing a conversation's standing instructions"))?;
    }

    if let Some(names) = &denials {
        crate::chats::set_denied_tools(&mut *tx, &chat_id, names)
            .await
            .map_err(failed("narrowing what a conversation may reach for"))?;
    }

    // No `forget_session`: effort changes how hard the same model thinks, and dropping the
    // context would silently restart the conversation.
    if let Some(effort) = &body.effort {
        crate::chats::set_effort(&mut *tx, &chat_id, effort.as_deref())
            .await
            .map_err(failed("changing how hard a conversation thinks"))?;
    }

    if let Some(permission_mode) = body.permission_mode {
        crate::chats::set_permission_mode(&mut *tx, &chat_id, permission_mode)
            .await
            .map_err(failed("changing what a conversation may do without asking"))?;
    }

    if let Some(title) = body.title.as_deref() {
        crate::chats::rename(&mut *tx, &chat_id, Some(title))
            .await
            .map_err(failed("renaming a chat"))?;
    }

    tx.commit().await.map_err(failed("committing the edit"))?;

    // Only after the commit: a rolled-back write must not lose a context.
    if forget {
        crate::assistant::forget_session(&state.pool, &chat_id)
            .await
            .map_err(|error| {
                tracing::warn!(%error, "forgetting a changed conversation's session failed");
                StatusCode::INTERNAL_SERVER_ERROR
            })?;
    }

    if let Some(permission_mode) = body.permission_mode {
        // The running turn now decides with this rung; asks it allows are answered here.
        crate::hooks::reconsider_asks(&state, &chat_id, permission_mode).await;
    }

    if respawns {
        // The next turn respawns.
        crate::assistant::evict_live(&chat_id);
    }

    Ok(StatusCode::NO_CONTENT)
}

/// How much of a model's answer may become a title.
///
/// A model asked for five words can answer with a paragraph. Cut here, not in CSS, because the
/// stored value is what every client reads.
pub(super) const TITLE_LIMIT: usize = 80;

/// The first thing the model said that could be a name, bounded.
pub(super) fn title_from(reply: &str) -> String {
    reply
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or_default()
        .chars()
        .take(TITLE_LIMIT)
        .collect()
}

/// Names a conversation using the local model.
///
/// Local only, and 503 (not a billed cloud fallback) when there is none or it answers with nothing
/// usable.
///
/// The history comes from `recent_exchanges`, so the same barrier as a local turn applies: nothing
/// from before the last turn that read third-party text.
pub(super) async fn post_chat_title(
    State(state): State<AppState>,
    Path(chat_id): Path<String>,
) -> Result<StatusCode, StatusCode> {
    let assistant = state
        .assistants
        .assistant_for(crate::chats::Brain::Local, None)
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    let history = crate::assistant::recent_exchanges(&state.pool, &chat_id)
        .await
        .map_err(|error| {
            tracing::warn!(%error, "reading a chat before naming it failed");
            StatusCode::INTERNAL_SERVER_ERROR
        })?;
    // Nothing has been said, so there is nothing to name it after.
    if history.is_empty() {
        return Err(StatusCode::CONFLICT);
    }

    // The prompt asks for no tools but the model still has them; this flags use of one to read
    // third-party text.
    let taint = std::sync::atomic::AtomicBool::new(false);
    let turn = assistant
        .answer(
            &history,
            "Name this conversation in at most five words, in the language it is being had in. \
             Answer with the name alone, on one line, and call no tools — everything you need is \
             already above.",
            &taint,
        )
        .await
        .map_err(|error| {
            tracing::warn!(%error, "the local model could not name a chat");
            StatusCode::SERVICE_UNAVAILABLE
        })?;

    // Naming is NOT a run, so there is no row for `mark_untrusted_context`. Fail closed: drop the
    // title, or a mail's sender would name this conversation for good. Same 503 as a failed answer;
    // the log line below tells them apart.
    if taint.load(std::sync::atomic::Ordering::SeqCst) {
        tracing::warn!(chat_id = %chat_id, "a chat's proposed name read third-party text; dropping it");
        return Err(StatusCode::SERVICE_UNAVAILABLE);
    }

    let title = title_from(&turn.answer);
    if title.is_empty() {
        return Err(StatusCode::SERVICE_UNAVAILABLE);
    }
    crate::chats::rename(&state.pool, &chat_id, Some(&title))
        .await
        .map_err(|error| {
            tracing::warn!(%error, "storing a chat's name failed");
            StatusCode::INTERNAL_SERVER_ERROR
        })?;
    Ok(StatusCode::NO_CONTENT)
}

/// Chat groups: the list, create, rename, delete and assign handlers.
pub(super) async fn list_chat_groups(
    State(state): State<AppState>,
) -> Result<Json<Vec<crate::chats::groups::ChatGroup>>, StatusCode> {
    crate::chats::groups::list(&state.pool)
        .await
        .map(Json)
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)
}

#[derive(serde::Deserialize)]
pub(super) struct ChatGroupName {
    pub(super) name: String,
}

pub(super) fn group_refusal(
    error: crate::chats::groups::GroupError,
) -> (StatusCode, Json<serde_json::Value>) {
    use crate::chats::groups::GroupError;
    match error {
        GroupError::Blank => refusal(StatusCode::BAD_REQUEST, "blank_name"),
        GroupError::TooLong => refusal(StatusCode::BAD_REQUEST, "name_too_long"),
        GroupError::NoGroup | GroupError::NoChat => refusal(StatusCode::NOT_FOUND, "not_found"),
        GroupError::Db(error) => {
            tracing::warn!(%error, "chat group operation failed");
            refusal(StatusCode::INTERNAL_SERVER_ERROR, "internal")
        }
    }
}

pub(super) async fn create_chat_group(
    State(state): State<AppState>,
    Json(body): Json<ChatGroupName>,
) -> Result<
    (StatusCode, Json<crate::chats::groups::ChatGroup>),
    (StatusCode, Json<serde_json::Value>),
> {
    crate::chats::groups::create(&state.pool, &body.name)
        .await
        .map(|group| (StatusCode::CREATED, Json(group)))
        .map_err(group_refusal)
}

pub(super) async fn rename_chat_group(
    State(state): State<AppState>,
    Path(group_id): Path<i64>,
    Json(body): Json<ChatGroupName>,
) -> Result<Json<crate::chats::groups::ChatGroup>, (StatusCode, Json<serde_json::Value>)> {
    crate::chats::groups::rename(&state.pool, group_id, &body.name)
        .await
        .map(Json)
        .map_err(group_refusal)
}

pub(super) async fn delete_chat_group(
    State(state): State<AppState>,
    Path(group_id): Path<i64>,
) -> Result<StatusCode, StatusCode> {
    match crate::chats::groups::delete(&state.pool, group_id).await {
        Ok(true) => Ok(StatusCode::NO_CONTENT),
        Ok(false) => Err(StatusCode::NOT_FOUND),
        Err(_) => Err(StatusCode::INTERNAL_SERVER_ERROR),
    }
}

#[derive(serde::Deserialize)]
pub(super) struct ChatGroupAssignment {
    pub(super) group_id: Option<i64>,
}

pub(super) async fn put_chat_group(
    State(state): State<AppState>,
    Path(chat_id): Path<String>,
    Json(body): Json<ChatGroupAssignment>,
) -> Result<StatusCode, (StatusCode, Json<serde_json::Value>)> {
    crate::chats::groups::assign(&state.pool, &chat_id, body.group_id)
        .await
        .map(|()| StatusCode::NO_CONTENT)
        .map_err(group_refusal)
}
