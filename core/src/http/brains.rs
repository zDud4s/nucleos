//! Which models and tools a conversation can use (`/assistant/models*`, `/assistant/local-model*`, `/assistant/tools`, `/assistant/ide-sessions*`).

use super::*;

pub(super) fn routes() -> Router<AppState> {
    Router::new()
        // Static segments ahead of `{turn_id}`; matchit prefers the literal, so a chat named like a
        // number cannot shadow a turn id.
        .route("/assistant/local-model", get(get_local_model))
        .route(
            "/assistant/local-model/pull",
            get(get_local_model_pull).post(post_local_model_pull),
        )
        .route("/assistant/local-model/size", get(get_local_model_size))
        .route("/assistant/ide-sessions", get(list_ide_sessions))
        .route(
            "/assistant/ide-sessions/{session_id}",
            get(read_ide_session),
        )
        // Writes this daemon's classifier hook into the session's project; the session names the
        // project, the request never names a directory.
        .route(
            "/assistant/ide-sessions/{session_id}/tools",
            post(wire_ide_session_tools),
        )
        .route("/assistant/models", get(get_assistant_models))
        .route("/assistant/models/groups", get(get_model_groups))
        .route("/assistant/tools", get(get_deniable_tools))
        .route("/assistant/commands", get(get_commands))
}

/// Whether this machine has a model that can answer a conversation.
///
/// Lets a client offer "local" only when something on this machine can answer. Reports what
/// startup resolved, not a live probe.
pub(super) async fn get_local_model(State(state): State<AppState>) -> Json<serde_json::Value> {
    let available = state.assistants.serves(crate::chats::Brain::Local).is_ok();
    Json(serde_json::json!({ "available": available }))
}

/// One download of a local model: what it is, where it has got to, and how it ended.
///
/// `outcome` is `None` while it runs; that is what "in flight" means. A finished pull is kept, so
/// a poll arriving after completion can tell "it worked" from "nothing happened".
#[derive(Clone)]
pub(super) struct Pull {
    pub(super) model: String,
    /// Ollama's own word for what it is doing, untranslated (see `capabilities::PullProgress`).
    pub(super) status: String,
    pub(super) completed: u64,
    pub(super) total: u64,
    pub(super) outcome: Option<Result<(), String>>,
}

/// The one download this machine is doing, or the last one it did.
///
/// A process-global, not an `AppState` field: it is a fact about the machine (one Ollama, one disk).
///
/// **One at a time, deliberately**: a second request while one runs is refused rather than queued.
///
/// A task that panicked before writing its outcome would leave `outcome: None` and refuse every
/// later pull until restart; `pull_local_model` returns its failures, so it has no panic path.
pub(super) static LOCAL_PULL: std::sync::LazyLock<std::sync::Mutex<Option<Pull>>> =
    std::sync::LazyLock::new(|| std::sync::Mutex::new(None));

/// PURE: a pull -> what the window is told about it.
///
/// `percent` is `null`, not `0`, when nothing has said how big the download is (every pull opens on
/// `pulling manifest`, which carries no counts). `state` is `running`, `done` or `failed`.
pub(super) fn pull_readout(pull: &Pull) -> serde_json::Value {
    serde_json::json!({
        "model": pull.model,
        "state": match &pull.outcome {
            None => "running",
            Some(Ok(())) => "done",
            Some(Err(_)) => "failed",
        },
        "status": pull.status,
        "percent": (pull.total > 0).then(|| pull.completed * 100 / pull.total),
        "error": match &pull.outcome {
            Some(Err(reason)) => serde_json::Value::String(reason.clone()),
            _ => serde_json::Value::Null,
        },
    })
}

/// The client the model registry is read over, built once and shared. Not `ollama_tags_client()`:
/// the registry is across the internet behind TLS, not a localhost probe. Ten-second budget and a
/// short connect timeout, since somebody is looking at the row.
pub(super) fn model_registry_client() -> &'static reqwest::Client {
    static CLIENT: std::sync::OnceLock<reqwest::Client> = std::sync::OnceLock::new();
    CLIENT.get_or_init(|| {
        reqwest::Client::builder()
            .connect_timeout(std::time::Duration::from_secs(5))
            .timeout(std::time::Duration::from_secs(10))
            .build()
            .expect("HTTP client for the model registry (check TLS and proxy environment)")
    })
}

/// The client a download runs on, built once and shared. Not `ollama_tags_client()`: a pull runs
/// for minutes, so it has no whole-request timeout, only a short connect timeout.
pub(super) fn ollama_pull_client() -> &'static reqwest::Client {
    static CLIENT: std::sync::OnceLock<reqwest::Client> = std::sync::OnceLock::new();
    CLIENT.get_or_init(|| {
        reqwest::Client::builder()
            .connect_timeout(std::time::Duration::from_secs(5))
            .build()
            .expect("HTTP client for the /api/pull stream (check TLS and proxy environment)")
    })
}

#[derive(serde::Deserialize)]
pub(super) struct PullRequest {
    /// A choice id from `GET /assistant/models`, checked against that list.
    pub(super) model: String,
}

#[derive(serde::Deserialize)]
pub(super) struct SizeQuery {
    pub(super) model: String,
}

/// PURE: what the window draws under a model this machine does not have yet.
///
/// Both numbers travel, not just the verdict. `null` rather than `0` on either side, as in
/// `capabilities::interpret_manifest`: a zero would grade as the most permissive verdict.
pub(super) fn size_readout(
    model: &str,
    bytes: Option<u64>,
    memory: Option<u64>,
) -> serde_json::Value {
    let fit = crate::capabilities::model_fit(bytes.unwrap_or(0), memory.unwrap_or(0));
    serde_json::json!({
        "model": model,
        "bytes": bytes,
        "memory": memory,
        "fit": match fit {
            crate::capabilities::Fit::Comfortable => "comfortable",
            crate::capabilities::Fit::Tight => "tight",
            crate::capabilities::Fit::TooBig => "too_big",
            crate::capabilities::Fit::Unknown => "unknown",
        },
        "error": serde_json::Value::Null,
    })
}

/// Whether this daemon KNOWS a model will not run here — never merely suspects it.
///
/// `true` requires two successful reads: a size from the registry and a memory figure from the OS.
/// Any other outcome (unreachable registry, unparseable manifest, unmeasurable machine) is `false`,
/// so a third party cannot switch off downloads here by failing to answer.
pub(super) async fn known_too_big(model: &str) -> bool {
    let Ok(bytes) = crate::capabilities::registry_model_size(
        model_registry_client(),
        crate::capabilities::OLLAMA_REGISTRY_URL,
        model,
    )
    .await
    else {
        return false;
    };
    let Some(memory) = crate::capabilities::total_memory_bytes() else {
        return false;
    };
    crate::capabilities::model_fit(bytes, memory) == crate::capabilities::Fit::TooBig
}

/// What a model weighs, and whether this machine can carry it.
///
/// Reads the public registry (no key needed) for a model's size.
///
/// A name `registry_path` refuses is a `400`; an unreachable registry is a `200` carrying
/// `unknown`, because it is transient and must not break the picker.
///
/// Reachable by the control token and an admin key alone: it is in no scope table, and
/// `auth::the_pull_routes_are_out_of_an_agents_reach` holds that.
pub(super) async fn get_local_model_size(
    Query(query): Query<SizeQuery>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    if crate::capabilities::registry_path(&query.model).is_none() {
        return Err(refusal(StatusCode::BAD_REQUEST, "unknown_model"));
    }
    let memory = crate::capabilities::total_memory_bytes();
    match crate::capabilities::registry_model_size(
        model_registry_client(),
        crate::capabilities::OLLAMA_REGISTRY_URL,
        &query.model,
    )
    .await
    {
        Ok(bytes) => Ok(Json(size_readout(&query.model, Some(bytes), memory))),
        Err(reason) => {
            let mut readout = size_readout(&query.model, None, memory);
            readout["error"] = serde_json::Value::String(reason);
            Ok(Json(readout))
        }
    }
}

/// Fetch a local model this machine does not have yet.
///
/// Answers `202` when the download starts, with the same readout `GET` on this path returns.
///
/// **`menu()` is the allowlist, not the request body.** This route makes the machine fetch
/// gigabytes from a name somebody sent, so the name must already be in
/// `~/.nucleos/nucleos-models.yaml` or installed in Ollama; otherwise the same `400` `patch_chat`
/// gives.
///
/// Reachable by the control token and an admin key alone: it is in no scope table, and
/// `auth::the_pull_routes_are_out_of_an_agents_reach` holds that.
pub(super) async fn post_local_model_pull(
    Json(body): Json<PullRequest>,
) -> Result<(StatusCode, Json<serde_json::Value>), (StatusCode, Json<serde_json::Value>)> {
    let (_, choices) = menu(Asking::Daemon).await;
    if !choices
        .iter()
        .any(|choice| choice.brain == "local" && choice.id == body.model)
    {
        return Err(refusal(StatusCode::BAD_REQUEST, "unknown_model"));
    }

    // Refused before the download, not discovered after it. Fails open on purpose: only a size
    // actually read and graded `TooBig` stops anything (see `known_too_big`).
    if known_too_big(&body.model).await {
        return Err(refusal(StatusCode::BAD_REQUEST, "model_too_big"));
    }

    let started = {
        // The whole check-and-claim under one lock, so two requests arriving together cannot both
        // find the slot free. Nothing is awaited inside it.
        let mut slot = LOCAL_PULL
            .lock()
            .map_err(|_| refusal(StatusCode::INTERNAL_SERVER_ERROR, "pull_state_poisoned"))?;
        if slot.as_ref().is_some_and(|pull| pull.outcome.is_none()) {
            return Err(refusal(StatusCode::CONFLICT, "pull_in_flight"));
        }
        let started = Pull {
            model: body.model.clone(),
            status: "starting".to_owned(),
            completed: 0,
            total: 0,
            outcome: None,
        };
        *slot = Some(started.clone());
        started
    };

    let model = body.model;
    // The download runs in a task of its own so a panic still closes the slot; one left with no
    // outcome would read as `pull_in_flight` until restart.
    tokio::spawn(async move {
        let outcome = tokio::spawn(async move {
            crate::capabilities::pull_local_model(
                ollama_pull_client(),
                crate::execution::runner::OLLAMA_BASE_URL,
                &model,
                |frame| {
                    if let Ok(mut slot) = LOCAL_PULL.lock()
                        && let Some(pull) = slot.as_mut()
                    {
                        pull.status = frame.status;
                        pull.completed = frame.completed;
                        pull.total = frame.total;
                    }
                },
            )
            .await
        })
        .await
        .unwrap_or_else(|error| {
            tracing::error!(%error, "the local model download's task ended without a result");
            Err(format!("the download ended without a result: {error}"))
        });
        // A panic in the progress callback poisons the lock, but the slot is still whole: take it
        // back and clear the poison so later requests are not stuck on `pull_state_poisoned`.
        let mut slot = LOCAL_PULL
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(pull) = slot.as_mut() {
            pull.outcome = Some(outcome);
        }
        drop(slot);
        LOCAL_PULL.clear_poison();
    });

    Ok((StatusCode::ACCEPTED, Json(pull_readout(&started))))
}

/// How the download is going.
///
/// `204` when this daemon has not been asked to fetch anything since it started; that is not a
/// failed download.
pub(super) async fn get_local_model_pull() -> Result<Json<serde_json::Value>, StatusCode> {
    let slot = LOCAL_PULL
        .lock()
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    let pull = slot.as_ref().ok_or(StatusCode::NO_CONTENT)?;
    Ok(Json(pull_readout(pull)))
}

/// One session as offered: what it is, plus what continuing it could do. A conversation continued
/// in a directory with no classifier hook runs on the MCP server alone (no `Read`, `Edit`, `Bash`).
#[derive(serde::Serialize)]
pub(super) struct OfferedSession {
    #[serde(flatten)]
    pub(super) session: crate::sessions::IdeSession,
    /// Whether a turn continued here would get the project's tools, answered by `tool_policy_for`,
    /// the function the turn itself asks.
    pub(super) tools: bool,
}

/// The conversations already had in the IDE that this daemon could continue.
///
/// Ones already continued are dropped: a second conversation would put two threads on one context.
pub(super) async fn list_ide_sessions(
    State(state): State<AppState>,
) -> Result<Json<Vec<OfferedSession>>, StatusCode> {
    let Some(root) = crate::sessions::default_root() else {
        return Ok(Json(Vec::new()));
    };
    let taken = crate::chats::picked_up(&state.pool)
        .await
        .map_err(|error| {
            tracing::warn!(%error, "listing the sessions already continued failed");
            StatusCode::INTERNAL_SERVER_ERROR
        })?;

    // Read per request, not cached: the store is the CLI's and changes whenever a session is used.
    let found = tokio::task::spawn_blocking(move || {
        crate::sessions::discover(&root, IDE_SESSIONS_SHOWN)
            .into_iter()
            .filter(|session| !taken.contains(&session.session_id))
            .map(|session| {
                // Never cached: the hook can be wired between two openings of this list.
                let wired = crate::governance::autopilot::classifier_hook_is_wired(
                    std::path::Path::new(&session.cwd),
                );
                // `Typed`: an offered session is one the person would type into themselves.
                let policy = crate::assistant::tool_policy_for(
                    Some(session.cwd.as_str()),
                    crate::assistant::Origin::Shell,
                    wired,
                    crate::relay::Handover::Typed,
                );
                OfferedSession {
                    session,
                    tools: policy == crate::execution::runner::ToolPolicy::Unrestricted,
                }
            })
            .collect::<Vec<_>>()
    })
    .await
    .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;

    Ok(Json(found))
}

/// Puts this daemon's classifier hook into the project a session was had in.
///
/// Afterwards every session had there has its tool calls routed through the classifier, so this is
/// an explicit POST, never inferred from picking a session up.
///
/// The directory comes from the transcript via `sessions::find`, as in `create_chat`: a caller that
/// could name the directory could have this daemon write an executable hook into any folder.
///
/// A 409 means a settings file this cannot parse; the caller must look at that file.
pub(super) async fn wire_ide_session_tools(
    Path(session_id): Path<String>,
) -> Result<StatusCode, StatusCode> {
    let root = crate::sessions::default_root().ok_or(StatusCode::NOT_FOUND)?;
    let session = tokio::task::spawn_blocking(move || crate::sessions::find(&root, &session_id))
        .await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?
        .ok_or(StatusCode::NOT_FOUND)?;

    let dir = std::path::PathBuf::from(&session.cwd);
    tokio::task::spawn_blocking(move || crate::governance::autopilot::wire_classifier_hook(&dir))
        .await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?
        .map_err(|error| {
            tracing::warn!(%error, cwd = %session.cwd, "could not wire the classifier hook");
            StatusCode::CONFLICT
        })?;

    Ok(StatusCode::NO_CONTENT)
}

/// What was said in one conversation had in the editor, oldest first.
///
/// Read off disk per request, like the list above, on the blocking pool since it reads a whole
/// file. Keyed by session, not chat id: two routes for the same bytes could disagree on bounds.
///
/// A transcript this machine does not have is a 404; an empty conversation is a 200 with nothing in
/// it.
pub(super) async fn read_ide_session(
    Path(session_id): Path<String>,
) -> Result<Json<IdeConversationOut>, StatusCode> {
    let root = crate::sessions::default_root().ok_or(StatusCode::NOT_FOUND)?;
    let found =
        tokio::task::spawn_blocking(move || crate::sessions::conversation(&root, &session_id))
            .await
            .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;

    found
        .map(|conversation| {
            Json(IdeConversationOut {
                conversation,
                largest_window: crate::assistant::LARGEST_WINDOW_TOKENS
                    - crate::assistant::COMPACTION_HEADROOM,
            })
        })
        .ok_or(StatusCode::NOT_FOUND)
}

/// A conversation had in the editor, and the largest one this daemon can pick up whole.
///
/// `largest_window` is a property of this daemon, not the session: the largest window minus the
/// CLI's compaction headroom (a picked-up conversation is given a window wide enough to hold it,
/// but never wider than the model has).
#[derive(serde::Serialize)]
pub(super) struct IdeConversationOut {
    #[serde(flatten)]
    pub(super) conversation: crate::sessions::Conversation,
    pub(super) largest_window: i64,
}

/// How many past sessions the list offers.
///
/// Ordered by recency; this bounds how far back a person reaches, not completeness.
pub(super) const IDE_SESSIONS_SHOWN: usize = 40;

/// Query parameters for the assistant model menu.
#[derive(serde::Deserialize)]
pub(super) struct ModelsQuery {
    pub(super) chat: Option<String>,
    /// `chat` asks for the chat menu without naming a chat (the front door, before a chat exists).
    /// Any other value, or none, is the daemon menu: an unknown scope never widens the answer.
    pub(super) scope: Option<String>,
}

/// Which models a conversation may be moved to, and how hard each can be asked to think.
///
/// Built from the same `menu()` as `chosen_brain`; unlike its fast path, it always pays for the
/// installed-models read because it serves the whole menu.
///
/// Each choice is marked (`config::marked_with`) with what `state.assistants.declared_for` found,
/// asked per `Brain` since that method answers for one at a time; a brain with no choices is skipped.
pub(super) async fn get_assistant_models(
    State(state): State<AppState>,
    Query(query): Query<ModelsQuery>,
) -> Json<serde_json::Value> {
    let asking = if query.chat.is_some() || query.scope.as_deref() == Some("chat") {
        Asking::Chat
    } else {
        Asking::Daemon
    };
    let (config, choices) = menu(asking).await;

    let mut declared: std::collections::HashMap<String, crate::capabilities::Declared> =
        std::collections::HashMap::new();
    for brain in [
        crate::chats::Brain::Cloud,
        crate::chats::Brain::Local,
        crate::chats::Brain::OpenRouter,
    ] {
        let ids: Vec<String> = choices
            .iter()
            .filter(|choice| crate::chats::Brain::from_wire(&choice.brain) == brain)
            .map(|choice| choice.id.clone())
            .collect();
        if ids.is_empty() {
            continue;
        }
        declared.extend(state.assistants.declared_for(brain, &ids).await);
    }
    let choices = crate::config::marked_with(choices, &declared);

    Json(serde_json::json!({
        // Each choice carries its own effort levels; they differ per model, so a union would offer
        // levels that die at spawn.
        "choices": choices,
        // What an unpinned conversation runs on.
        "configured": config.configured_model(),
        "configured_label": crate::models::model_catalog::display_name(config.configured_model()),
        // The union, for when no model is chosen yet (the front door). Unaffected by the installed
        // merge: an installed model carries no effort levels of its own.
        "efforts": config.effort_levels(),
        // Why `nucleos-models.yaml` is not the file in force, or null (a first-load typo serves the
        // built-in catalogue). Read after `menu()`, which refreshes it.
        "config_problem": crate::config::models_config_problem(),
    }))
}

/// The picker as groups: provider and family, newest first, named as a person reads them.
///
/// The config's cloud choices come first and win; the discovered models (live vendor lists, or the
/// built-in catalogue when there is no key or the vendor does not answer) are appended when the
/// runner may answer them. Never carries a key.
pub(super) async fn get_model_groups() -> Json<serde_json::Value> {
    // Only the chat picker calls this, and a chat of any kind may use either CLI. A request with no
    // `chat` is a new conversation, which `create_chat` validates as a chat.
    let asking = Asking::Chat;
    let (config, choices) = menu(asking).await;
    let mut cloud: Vec<crate::config::AssistantChoice> = choices
        .into_iter()
        .filter(|choice| choice.brain == "cloud")
        .map(|mut choice| {
            if choice.label == choice.id {
                choice.label = crate::models::model_catalog::display_name(&choice.id);
            }
            choice
        })
        .collect();
    let snapshot = crate::models::model_catalog::current().await;
    let mut created = std::collections::HashMap::new();
    for found in &snapshot.models {
        if let Some(at) = found.created {
            created.insert(found.id.clone(), at);
        }
        if cloud.iter().any(|choice| choice.id == found.id) {
            continue;
        }
        if crate::models::model_catalog::admits(
            config.active_runner(),
            rooted_of(asking),
            found.runner,
        ) {
            cloud.push(crate::models::model_catalog::as_choice(found));
        }
    }
    Json(serde_json::json!({
        "groups": crate::models::model_catalog::group(cloud, &created),
        "source": snapshot.source,
        "sources": snapshot.sources,
        "catalogue_version": crate::models::model_catalog::CATALOGUE_VERSION,
        "fetched_at": snapshot.fetched_at,
    }))
}

/// The commands a slash offers before there is a conversation to offer them for.
///
/// For the front door, where there is no chat for the chat-scoped route to answer. Calls the same
/// `available` with no project, so it offers only personal and plugin commands, which stay true
/// after the first message.
pub(super) async fn get_commands(Query(query): Query<MentionQuery>) -> Json<serde_json::Value> {
    let typed: String = query.q.chars().take(MENTION_QUERY_LIMIT).collect();
    // Off the async runtime like its chat-scoped twin: it reads several directories.
    let commands = tokio::task::spawn_blocking(move || {
        let available = crate::commands::available(None, crate::commands::home().as_deref());
        crate::commands::matching(&available, &typed)
    })
    .await
    .unwrap_or_default();

    Json(serde_json::json!({ "commands": commands }))
}

/// Which built-in tools a conversation can be told not to reach for.
///
/// Served, not hardcoded in the window: it is the one list `cli_args` writes into the flag. It is
/// deliberately wider than any single CLI version's tool set (see `BUILTIN_TOOLS`): denying an
/// unknown name costs one stderr line, missing a real one costs the restriction.
pub(super) async fn get_deniable_tools() -> Json<serde_json::Value> {
    Json(serde_json::json!({ "tools": crate::execution::runner::BUILTIN_TOOLS }))
}

#[cfg(test)]
mod tests {
    //! The chat-scoped model menu (`GET /assistant/models?scope=chat`).
    //!
    //! The Gemini key gate is a thread-local override, so the request runs on the test's own
    //! thread: a current-thread `#[tokio::test]` driving the router in-process with `oneshot`.
    //! `agy_gate` publishes a process-global settings snapshot (it holds the settings serial lock
    //! for the guard's life), so tests that install settings serialise on that lock.

    use axum::body::Body;
    use axum::http::Request;
    use tower::ServiceExt;

    use super::*;

    /// One GET through the real router; returns the status and the JSON body.
    async fn get(state: &AppState, uri: &str) -> (StatusCode, serde_json::Value) {
        let request = Request::builder()
            .method("GET")
            .uri(uri)
            .header("Authorization", "Bearer test-token")
            .body(Body::empty())
            .unwrap();
        let response = super::super::build_router(state.clone())
            .oneshot(request)
            .await
            .unwrap();
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        (
            status,
            serde_json::from_slice(&bytes).unwrap_or(serde_json::Value::Null),
        )
    }

    fn has_runner(body: &serde_json::Value, runner: &str) -> bool {
        body["choices"]
            .as_array()
            .map(|choices| choices.iter().any(|c| c["runner"] == runner))
            .unwrap_or(false)
    }

    #[tokio::test]
    async fn assistant_models_scope_chat_offers_agy_and_gemini_rows() {
        let _agy = crate::engines::agy_test_support::agy_gate(true);
        let _key = crate::engines::gemini_test_support::gemini_gate(true);
        let state = super::super::tests::test_state().await;

        let (status, body) = get(&state, "/assistant/models?scope=chat").await;
        assert_eq!(status, StatusCode::OK);
        assert!(
            has_runner(&body, "agy"),
            "no agy row in the chat scope: {body}"
        );
        assert!(
            has_runner(&body, "gemini-api"),
            "no gemini-api row in the chat scope: {body}"
        );

        // Agents ask without a scope and must keep refusing both by name.
        let (status, body) = get(&state, "/assistant/models").await;
        assert_eq!(status, StatusCode::OK);
        assert!(
            !has_runner(&body, "agy"),
            "agy leaked into the daemon scope"
        );
        assert!(
            !has_runner(&body, "gemini-api"),
            "gemini-api leaked into the daemon scope"
        );

        // An unknown scope is the daemon scope, never a wider one.
        let (status, body) = get(&state, "/assistant/models?scope=bogus").await;
        assert_eq!(status, StatusCode::OK);
        assert!(!has_runner(&body, "agy"), "agy leaked through scope=bogus");
        assert!(
            !has_runner(&body, "gemini-api"),
            "gemini-api leaked through scope=bogus"
        );
    }
}
