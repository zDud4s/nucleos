//! The voice supervisor's HTTP handlers (`/voice/supervisor/*`), mounted in `http/relay.rs`.
//!
//! Entering mints the session's Admin token and answers only `{session_id}`: the bearer stays in
//! the daemon (`supervisor.rs`), so the webview never sees it. Leaving revokes it. A turn asks the
//! small router model (Ollama), then hands its answer to the supervisor loop, which acts only as
//! an HTTP client over loopback with that token and `x-nucleos-origin: voice`. Owner-only by
//! omission: these routes sit in no scope table in `auth.rs`.

use axum::Json;
use axum::extract::State;
use axum::http::StatusCode;
use serde::Deserialize;
use serde_json::{Value, json};

use super::live_state::{Focus, LiveState, RecentTurn, WorkingRow};
use super::router::{ModelOutput, RoutePolicy, RouterUnavailable, build_prompt, output_schema};
use super::supervisor::{self, TurnContext, TurnInput, TurnOutcome};
use crate::state::AppState;

/// `POST /voice/supervisor/session`: enters voice mode with a fresh Admin token (any earlier one
/// revoked), kept in the daemon.
pub async fn post_session(
    State(state): State<AppState>,
) -> Result<Json<Value>, (StatusCode, String)> {
    let id = supervisor::enter(&state.pool, &crate::daemon_client::daemon_url())
        .await
        .map_err(|error| (StatusCode::INTERNAL_SERVER_ERROR, error.to_string()))?;
    Ok(Json(json!({ "session_id": id })))
}

/// `DELETE /voice/supervisor/session`: leaves voice mode; every voice session token is revoked.
pub async fn delete_session(
    State(state): State<AppState>,
) -> Result<Json<Value>, (StatusCode, String)> {
    let was_live = supervisor::leave(&state.pool)
        .await
        .map_err(|error| (StatusCode::INTERNAL_SERVER_ERROR, error.to_string()))?;
    Ok(Json(json!({ "left": was_live })))
}

/// `POST /voice/supervisor/turn`: one closed sentence and what the shell shows while it was said.
#[derive(Debug, Deserialize)]
pub struct TurnRequest {
    pub session_id: String,
    pub sentence: String,
    #[serde(default)]
    pub working: Vec<WorkingRow>,
    #[serde(default)]
    pub focus: Focus,
    #[serde(default)]
    pub recent: Vec<RecentTurn>,
}

/// Runs one turn. `hot_block` is `route_index::render_prompt_block()`, which the daemon binary
/// passes in because the route index is not part of this library.
pub async fn turn(
    state: &AppState,
    req: TurnRequest,
    hot_block: &str,
) -> Result<Json<TurnOutcome>, (StatusCode, String)> {
    let live = LiveState::build(req.working, req.focus, req.recent);
    let router = ask_router(state, &live, &req.sentence).await;
    let ctx = TurnContext {
        hot_block,
        confirm_words: &state.voice.confirm_words,
        policy: RoutePolicy::from_config(&voice_config()),
    };
    let input = TurnInput {
        sentence: req.sentence,
        state: live,
        router,
    };
    supervisor::turn_on_session(&req.session_id, &ctx, input)
        .await
        .map(Json)
        .ok_or((
            StatusCode::NOT_FOUND,
            "no live voice session with that id".to_string(),
        ))
}

/// The small router model's answer, constrained by its JSON schema. No model configured, Ollama
/// down, or an answer that does not parse: all mean the router is unavailable.
async fn ask_router(
    state: &AppState,
    live: &LiveState,
    sentence: &str,
) -> Result<ModelOutput, RouterUnavailable> {
    let voice = &state.voice;
    let model = voice.cleanup_model.as_deref().ok_or(RouterUnavailable)?;
    let answer = crate::execution::runner::ollama_chat(
        &voice.client,
        &voice.ollama_base_url,
        model,
        &build_prompt(live, sentence),
        json!({ "temperature": 0 }),
        Some(output_schema()),
        false,
    )
    .await
    .map_err(|error| {
        tracing::warn!(%error, "voice router model unreachable");
        RouterUnavailable
    })?;
    serde_json::from_str(&answer).map_err(|_| RouterUnavailable)
}

/// The voice config as it is on disk now, so the router threshold follows the file.
fn voice_config() -> crate::config::VoiceConfig {
    crate::machine_config::root()
        .map(|root| crate::config::load_voice_config(&root.join(crate::machine_config::VOICE_FILE)))
        .unwrap_or_default()
}
