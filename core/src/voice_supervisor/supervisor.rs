//! The supervisor loop (spec §5, §6, D3): a voice session, its loopback client and one turn.
//!
//! The supervisor is an HTTP client of the daemon's own public API and nothing else: every effect
//! goes through [`DaemonClient`] over loopback, with the session's Admin token
//! ([`super::token`]) and `x-nucleos-origin: voice`, so the route's own auth, scope, cost ceilings
//! and accounting apply exactly as for any other caller and the call is recorded as `origin=voice`.
//! The large model is reached the same way — a read-only `POST /runs` (`phase: plan`) — so its
//! turn is a run like any other, under the same ceilings and on the same ledger, and the process
//! that runs it never sees the token. It is woken only for `ask` and `create`.
//!
//! What a turn says is stored as a synthetic turn (`POST /voice/turns/synthetic`) and spoken by
//! the shell through the speech route; the token itself never leaves this process.

use std::sync::{Arc, Mutex as StdMutex, OnceLock};
use std::time::Duration;

use reqwest::Method;
use serde::Serialize;
use serde_json::{Value, json};
use sqlx::SqlitePool;

use super::live_state::{Destination, Intent, LiveState};
use super::prompt::{self, Plan, PlannedAction};
use super::router::{ModelOutput, RoutePolicy, RouterUnavailable, route};
use super::token::{self, SessionToken};
use crate::execution::runs::ORIGIN_HEADER;

/// The `origin` every supervisor call carries.
pub const ORIGIN: &str = "voice";

/// Said once when the router model is down and turns fall back to the focused chat.
pub const DEGRADED_NOTICE: &str =
    "The local router is unavailable; I'll send what you say to the focused chat.";

/// How long the supervisor model's run may take before the turn gives up on it.
const MODEL_TURN_TIMEOUT: Duration = Duration::from_secs(120);
const MODEL_TURN_POLL: Duration = Duration::from_millis(750);

/// One call the supervisor made, as recorded.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CallRecord {
    pub method: String,
    pub path: String,
    pub status: u16,
    pub origin: &'static str,
}

/// A reply from the daemon.
#[derive(Debug, Clone)]
pub struct Reply {
    pub status: u16,
    pub body: Value,
}

impl Reply {
    pub fn ok(&self) -> bool {
        (200..300).contains(&self.status)
    }

    /// The refusal as text, to be read aloud: the body's `error` or `message`, else the body.
    pub fn text(&self) -> String {
        for key in ["error", "message", "detail"] {
            if let Some(text) = self.body.get(key).and_then(Value::as_str) {
                return text.to_string();
            }
        }
        match &self.body {
            Value::String(text) if !text.trim().is_empty() => text.clone(),
            Value::Null => format!("status {}", self.status),
            other => other.to_string(),
        }
    }
}

/// The loopback client. Holds the session's bearer; `Debug` hides it.
#[derive(Clone)]
pub struct DaemonClient {
    base_url: String,
    bearer: String,
    http: reqwest::Client,
    log: Arc<StdMutex<Vec<CallRecord>>>,
}

impl std::fmt::Debug for DaemonClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DaemonClient")
            .field("base_url", &self.base_url)
            .field("bearer", &"<redacted>")
            .finish()
    }
}

impl DaemonClient {
    pub fn new(base_url: impl Into<String>, bearer: impl Into<String>) -> Self {
        let http = reqwest::Client::builder()
            .timeout(Duration::from_secs(30))
            .build()
            .unwrap_or_default();
        Self {
            base_url: base_url.into().trim_end_matches('/').to_string(),
            bearer: bearer.into(),
            http,
            log: Arc::default(),
        }
    }

    /// Every call made through this client (and its clones), oldest first.
    pub fn calls(&self) -> Vec<CallRecord> {
        self.log.lock().map(|log| log.clone()).unwrap_or_default()
    }

    fn record(&self, method: &Method, path: &str, status: u16) {
        tracing::info!(origin = ORIGIN, %method, path, status, "voice supervisor call");
        if let Ok(mut log) = self.log.lock() {
            log.push(CallRecord {
                method: method.to_string(),
                path: path.to_string(),
                status,
                origin: ORIGIN,
            });
        }
    }

    /// One call to the daemon's public API. `Err` only when no reply came at all.
    pub async fn call(
        &self,
        method: Method,
        path: &str,
        body: Option<&Value>,
    ) -> Result<Reply, String> {
        let mut request = self
            .http
            .request(method.clone(), format!("{}{path}", self.base_url))
            .bearer_auth(&self.bearer)
            .header(ORIGIN_HEADER, ORIGIN);
        if let Some(body) = body {
            request = request.json(body);
        }
        let response = match request.send().await {
            Ok(response) => response,
            Err(error) => {
                self.record(&method, path, 0);
                return Err(error.to_string());
            }
        };
        let status = response.status().as_u16();
        self.record(&method, path, status);
        let text = response.text().await.unwrap_or_default();
        let body = if text.trim().is_empty() {
            Value::Null
        } else {
            serde_json::from_str(&text).unwrap_or(Value::String(text))
        };
        Ok(Reply { status, body })
    }

    pub async fn get(&self, path: &str) -> Result<Reply, String> {
        self.call(Method::GET, path, None).await
    }

    pub async fn post(&self, path: &str, body: &Value) -> Result<Reply, String> {
        self.call(Method::POST, path, Some(body)).await
    }

    /// Stores `text` as a synthetic turn for the shell to speak; answers its turn id.
    pub async fn speak(&self, text: &str) -> Result<i64, String> {
        let reply = self
            .post("/voice/turns/synthetic", &json!({ "text": text }))
            .await?;
        if !reply.ok() {
            return Err(reply.text());
        }
        reply
            .body
            .get("turn_id")
            .and_then(Value::as_i64)
            .ok_or_else(|| "no turn_id".to_string())
    }
}

/// What a session remembers between turns.
#[derive(Debug, Clone, Default)]
pub struct SessionMemo {
    /// A create the model proposed, waiting for the spoken confirmation.
    pub pending_create: Option<PlannedAction>,
    /// The degradation notice was said and the router has not come back since.
    pub degraded_spoken: bool,
}

/// One live voice session. Held only in daemon memory.
#[derive(Debug)]
struct Session {
    id: String,
    token: SessionToken,
    client: DaemonClient,
    memo: SessionMemo,
}

fn registry() -> &'static tokio::sync::Mutex<Option<Session>> {
    static SESSION: OnceLock<tokio::sync::Mutex<Option<Session>>> = OnceLock::new();
    SESSION.get_or_init(|| tokio::sync::Mutex::new(None))
}

/// Enters voice mode: mints a fresh Admin token (revoking any earlier one) and answers the new
/// session's id. The token stays here.
pub async fn enter(pool: &SqlitePool, base_url: &str) -> Result<String, sqlx::Error> {
    let mut slot = registry().lock().await;
    let token = token::mint(pool).await?;
    let id = crate::auth::generate_uuid_v4();
    let client = DaemonClient::new(base_url, token.bearer());
    *slot = Some(Session {
        id: id.clone(),
        token,
        client,
        memo: SessionMemo::default(),
    });
    Ok(id)
}

/// Leaves voice mode: forgets the session and revokes every voice session token. `true` when a
/// session was live.
pub async fn leave(pool: &SqlitePool) -> Result<bool, sqlx::Error> {
    let mut slot = registry().lock().await;
    let was = slot.take();
    if let Some(session) = &was {
        token::revoke(pool, &session.token.name).await?;
    }
    token::revoke_all(pool).await?;
    Ok(was.is_some())
}

/// The live session's id, if any.
pub async fn current_session_id() -> Option<String> {
    registry().lock().await.as_ref().map(|s| s.id.clone())
}

/// Runs one turn on the live session. `None` when no session is live or `session_id` is not it.
/// The registry is not held across the turn's HTTP calls; the memo is written back only if the
/// same session is still live afterwards.
pub async fn turn_on_session(
    session_id: &str,
    ctx: &TurnContext<'_>,
    input: TurnInput,
) -> Option<TurnOutcome> {
    let (client, mut memo) = {
        let slot = registry().lock().await;
        let session = slot.as_ref().filter(|s| s.id == session_id)?;
        (session.client.clone(), session.memo.clone())
    };
    let outcome = run_turn(&client, &mut memo, ctx, input).await;
    let mut slot = registry().lock().await;
    if let Some(session) = slot.as_mut().filter(|s| s.id == session_id) {
        session.memo = memo;
    }
    Some(outcome)
}

/// What a turn needs besides the sentence.
pub struct TurnContext<'a> {
    /// `route_index::render_prompt_block()`, verbatim.
    pub hot_block: &'a str,
    pub confirm_words: &'a [String],
    pub policy: RoutePolicy,
}

/// One turn's input: the sentence, the live state and the router model's answer.
pub struct TurnInput {
    pub sentence: String,
    pub state: LiveState,
    pub router: Result<ModelOutput, RouterUnavailable>,
}

/// What a turn did.
#[derive(Debug, Clone, Default, Serialize)]
pub struct TurnOutcome {
    /// Synthetic turns to speak, in order.
    pub speech_turns: Vec<i64>,
    /// The same text, for the screen.
    pub speech: Vec<String>,
    /// The long field, shown and never spoken.
    pub detail: String,
    /// The router fell back: the shell sends the sentence to the focused chat itself.
    pub to_focused_chat: bool,
    pub degraded: bool,
    /// A create is waiting for the confirm word.
    pub awaiting_confirmation: bool,
}

impl TurnOutcome {
    async fn speak(&mut self, client: &DaemonClient, text: impl Into<String>) {
        let text = text.into();
        match client.speak(&text).await {
            Ok(turn) => self.speech_turns.push(turn),
            Err(error) => tracing::warn!(%error, "voice supervisor could not store speech"),
        }
        self.speech.push(text);
    }
}

/// Decides and acts on one turn.
pub async fn run_turn(
    client: &DaemonClient,
    memo: &mut SessionMemo,
    ctx: &TurnContext<'_>,
    input: TurnInput,
) -> TurnOutcome {
    let mut out = TurnOutcome::default();
    let TurnInput {
        sentence,
        state,
        router,
    } = input;

    // A create waits for exactly one thing: the confirm word. Anything else drops it unopened.
    if let Some(action) = memo.pending_create.take() {
        if prompt::is_confirmation(&sentence, ctx.confirm_words) {
            execute(client, &mut out, &action, "Opened.").await;
            return out;
        }
        out.speak(client, "Not opened.").await;
    }

    let decision = route(&state, &sentence, router, &ctx.policy);
    if decision.degraded {
        out.degraded = true;
        out.to_focused_chat = true;
        if !memo.degraded_spoken {
            memo.degraded_spoken = true;
            out.speak(client, DEGRADED_NOTICE).await;
        }
        return out;
    }
    memo.degraded_spoken = false;

    if let Some(question) = decision.question() {
        out.speak(client, question.to_string()).await;
        return out;
    }
    if let Some(steer) = decision.steer_call() {
        // The raw sentence, once. A refusal is read aloud and not retried.
        match client
            .post(&steer.path(), &json!({ "message": steer.message }))
            .await
        {
            Ok(reply) if reply.ok() => {}
            Ok(reply) => out.speak(client, reply.text()).await,
            Err(error) => out.speak(client, error).await,
        }
        return out;
    }
    match decision.destination {
        Destination::Supervisor => {
            supervise(
                client,
                memo,
                ctx,
                &mut out,
                &state,
                decision.intent,
                &sentence,
            )
            .await
        }
        _ => out.to_focused_chat = true,
    }
    out
}

/// The large model's turn: a read-only run, then at most one hot operation.
async fn supervise(
    client: &DaemonClient,
    memo: &mut SessionMemo,
    ctx: &TurnContext<'_>,
    out: &mut TurnOutcome,
    state: &LiveState,
    intent: Intent,
    sentence: &str,
) {
    let text = prompt::build(ctx.hot_block, state, intent, sentence);
    let plan = match model_turn(client, &text).await {
        Ok(plan) => plan,
        Err(error) => {
            out.detail = error;
            out.speak(client, "The supervisor did not answer.").await;
            return;
        }
    };
    out.detail = plan.detail.clone();
    let Some(action) = plan.action.clone() else {
        out.speak(client, plan.speech).await;
        return;
    };
    if action.route().is_none() {
        out.speak(client, format!("I can't do {}.", action.op))
            .await;
        return;
    }
    if action.is_create() {
        let word = ctx.confirm_words.first().map_or("yes", String::as_str);
        out.speak(
            client,
            format!("{} Say {word} to open it.", plan.speech.trim()),
        )
        .await;
        memo.pending_create = Some(action);
        out.awaiting_confirmation = true;
        return;
    }
    if action.op == "approve_proposal" {
        approve(client, out, &action).await;
        return;
    }
    execute(client, out, &action, &plan.speech).await;
}

/// Approval by id: the proposal is looked up and named aloud before the approve call is made.
async fn approve(client: &DaemonClient, out: &mut TurnOutcome, action: &PlannedAction) {
    let id = action.id.clone().unwrap_or_default();
    let listed = match client.get("/proposals").await {
        Ok(reply) if reply.ok() => reply.body,
        Ok(reply) => return out.speak(client, reply.text()).await,
        Err(error) => return out.speak(client, error).await,
    };
    let found = listed.as_array().and_then(|all| {
        all.iter()
            .find(|p| p.get("id").map(|v| v.to_string().trim_matches('"') == id) == Some(true))
    });
    let Some(proposal) = found else {
        out.speak(client, format!("There is no pending proposal {id}."))
            .await;
        return;
    };
    out.speak(client, naming(&id, proposal)).await;
    execute(client, out, action, "Approved.").await;
}

/// The sentence that names a proposal before it is approved.
pub fn naming(id: &str, proposal: &Value) -> String {
    let kind = proposal
        .get("kind")
        .and_then(Value::as_str)
        .unwrap_or("proposal");
    let mut text = format!("Approving proposal {id}, {kind}");
    if let Some(tool) = proposal.get("tool_name").and_then(Value::as_str) {
        text.push_str(&format!(", {tool}"));
    }
    if let Some(run) = proposal.get("run_id").and_then(Value::as_i64) {
        text.push_str(&format!(", on run {run}"));
    }
    text.push('.');
    text
}

/// Makes the planned call once; says `done` on success and the refusal otherwise.
async fn execute(client: &DaemonClient, out: &mut TurnOutcome, action: &PlannedAction, done: &str) {
    let Some((method, path)) = action.route() else {
        return out
            .speak(client, format!("I can't do {}.", action.op))
            .await;
    };
    let body = match (method, &action.body) {
        ("GET", _) => None,
        (_, Some(body)) => Some(body.clone()),
        (_, None) => Some(json!({})),
    };
    let method = if method == "GET" {
        Method::GET
    } else {
        Method::POST
    };
    match client.call(method, &path, body.as_ref()).await {
        Ok(reply) if reply.ok() => out.speak(client, done.to_string()).await,
        Ok(reply) => out.speak(client, reply.text()).await,
        Err(error) => out.speak(client, error).await,
    }
}

/// The supervisor model's turn as a read-only run through `POST /runs`, polled to its end.
async fn model_turn(client: &DaemonClient, text: &str) -> Result<Plan, String> {
    let reply = client
        .post("/runs", &json!({ "prompt": text, "phase": "plan" }))
        .await?;
    if !reply.ok() {
        return Err(reply.text());
    }
    let id = reply
        .body
        .get("id")
        .and_then(Value::as_i64)
        .ok_or("the run has no id")?;
    let deadline = tokio::time::Instant::now() + MODEL_TURN_TIMEOUT;
    loop {
        let run = client.get(&format!("/runs/{id}")).await?;
        let status = run.body.get("status").and_then(Value::as_str).unwrap_or("");
        if !matches!(status, "queued" | "pending" | "running" | "starting" | "") {
            let stdout = run.body.get("stdout").and_then(Value::as_str).unwrap_or("");
            return prompt::parse_plan(stdout).ok_or_else(|| format!("run {id} ended {status}"));
        }
        if tokio::time::Instant::now() >= deadline {
            return Err(format!("run {id} took too long"));
        }
        tokio::time::sleep(MODEL_TURN_POLL).await;
    }
}
