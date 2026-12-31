//! Claude Code hook decisions (`/hooks/*`).

use super::*;
use crate::workflows::hooks::HookOutcome;
use std::collections::HashMap;
use std::sync::{LazyLock, Mutex, PoisonError};
use std::time::Duration;
use tokio::sync::oneshot;

pub(super) fn routes() -> Router<AppState> {
    Router::new()
        .route(
            "/hooks/pretooluse-decision",
            post(crate::hooks::pretooluse_with_phase_wall),
        )
        // The blocking half of the same conversation: same key, same question, a moment later.
        .route("/hooks/ask-wait", post(post_ask_wait))
        // The third leg: what the tool call did, reported after the fact. Never a `Decision`: the
        // call has already run, so the handler only records and always answers OK. `Scope::Run`
        // gets it (`auth::permits`) like the two above: one run, one tool call of its own.
        .route("/hooks/posttooluse", post(posttooluse_outcome))
        // The engine-neutral pair: same key and questions, answered per engine. `auth::grants`
        // gives `Scope::Run` both, as for the legacy pair above.
        .route("/hooks/node-gate", post(crate::hooks::node_gate))
        .route("/hooks/node-gate-post", post(crate::hooks::node_gate_post))
        // The fourth leg: after the gate allowed a heavy command, the hook asks here for a place on
        // the machine. It never decides and every failure answers `none` — the hook fails open.
        .route("/hooks/admit", post(post_admit))
        // The same gate for sessions nobody launched. In no scope's table: `permits` answers every
        // scope but Control and Admin from an allowlist, so an unlisted route is reachable by the
        // control token and an Admin key only. `Scope::Run` must never arrive here: a run has its
        // own route, whose handler checks the claimed run against the token.
        .route(
            "/hooks/session-git-decision",
            post(crate::hooks::session_git_decision),
        )
        // The hooks a pinned workflow bundle declares (`workflows::hooks`), forwarded by the same
        // script for the session events. In no scope's table, as for `session-git-decision`: it runs
        // library scripts in a directory the body names.
        .route("/hooks/bundle", post(crate::workflows::hooks::bundle_hooks))
        // Claims, conductor registration and bundle hooks in one call that answers by the
        // caller's deadline. In no scope's table, like the three routes it gathers.
        .route("/hooks/session-event", post(session_event))
        // How a subagent ended, forwarded on `SubagentStop`. In no scope's table: a person's
        // session reports it, never a run. It only records, and always answers 200.
        .route("/hooks/agent-outcome", post(agent_outcome))
        // Which model an Agent tool call gets, asked by the PreToolUse hook. In no scope's table. It
        // never blocks the spawn: every failure answers `failopen` with a null model.
        .route("/hooks/agent-model", post(agent_model))
        // What a starting session of an opted-in project is told about its rework, and the opt-in
        // itself. In no scope's table either: a person's session asks, never a run.
        .route(
            "/hooks/devtime-session",
            post(crate::hooks::devtime_session),
        )
        .route(
            "/hooks/devtime-session/opt-in",
            post(crate::hooks::devtime_session_opt_in),
        )
        // The short summary alone, asked by cwd, and its per-project switch. Like `devtime-session`,
        // these are in no scope's table.
        .route(
            "/hooks/devtime-summary",
            post(crate::hooks::devtime_summary),
        )
        .route(
            "/hooks/devtime-summary/enabled",
            post(crate::hooks::devtime_summary_toggle),
        )
}

/// `POST /hooks/agent-model`: decides and records the model for one subagent spawn. Always 200.
pub(super) async fn agent_model(
    State(state): State<AppState>,
    Json(body): Json<crate::models::agent_decide::AgentModelRequest>,
) -> Json<crate::models::agent_decide::AgentModelAnswer> {
    Json(crate::models::agent_decide::decide(&state.pool, state.runner.router(), &body).await)
}

/// The hook's report of a finished subagent.
#[derive(serde::Deserialize)]
pub(super) struct AgentOutcomeRequest {
    session_id: String,
    #[serde(default)]
    agent_id: Option<String>,
    #[serde(default)]
    agent_type: Option<String>,
    #[serde(default)]
    error: bool,
    // The subagent's own transcript: where its model and cost are read from.
    #[serde(default)]
    transcript_path: Option<String>,
}

/// `POST /hooks/agent-outcome`: records how a subagent ended. Always 200 (the hook fails open).
pub(super) async fn agent_outcome(
    State(state): State<AppState>,
    Json(body): Json<AgentOutcomeRequest>,
) -> Json<serde_json::Value> {
    let outcome = if body.error {
        crate::models::agent_spawns::SpawnOutcome::Error
    } else {
        crate::models::agent_spawns::SpawnOutcome::Ok
    };
    let spent =
        crate::models::agent_spawns::spent_by(body.transcript_path, body.agent_id.clone()).await;
    let recorded = crate::models::agent_spawns::record_outcome(
        &state.pool,
        &body.session_id,
        body.agent_id.as_deref(),
        body.agent_type.as_deref(),
        outcome,
        &spent,
    )
    .await;
    Json(serde_json::json!({ "recorded": recorded }))
}

/// What the hook says while it waits.
#[derive(serde::Deserialize)]
pub(super) struct AskWaitRequest {
    pub(super) run_id: i64,
}

/// Holds the hook's call open until somebody answers for this turn's tool call.
///
/// The one route here that is SUPPOSED to block: it does not return until there is an answer or the
/// window closes.
///
/// Refuses on every path that is not a clear yes: nobody answered, the question is gone, this run
/// has none. A turn that cannot be allowed is refused, never allowed by default.
pub(super) async fn post_ask_wait(
    State(state): State<AppState>,
    Extension(scope): Extension<crate::auth::Scope>,
    Json(body): Json<AskWaitRequest>,
) -> Json<crate::hooks::Decision> {
    // The key decides which turn this is (see `pretooluse_decision`): the body is only a claim, and a
    // CLI kept alive across turns claims whatever it was spawned with.
    let run_id = match scope {
        crate::auth::Scope::Run(id) => id,
        _ => body.run_id,
    };

    // A run parked on a question is waiting, not lost: the wait keeps its node's lease renewed.
    let wait = crate::hooks::wait_for_run(run_id, crate::hooks::ASK_WINDOW);
    match crate::tree_job::heartbeat::while_waiting(&state.pool, run_id, wait).await {
        Some(true) => Json(crate::hooks::Decision {
            decision: "allow".to_owned(),
            reason: "you allowed this".to_owned(),
        }),
        Some(false) => Json(crate::hooks::Decision {
            decision: "deny".to_owned(),
            reason: "you refused this".to_owned(),
        }),
        None => Json(crate::hooks::Decision {
            decision: "deny".to_owned(),
            reason: "nobody answered for this while the session lived".to_owned(),
        }),
    }
}

/// How long one `/hooks/admit` call is held before it answers `waiting`; the hook asks again.
const ADMIT_WINDOW: std::time::Duration = std::time::Duration::from_secs(25);

/// What the hook says about the tool call it is about to let run.
#[derive(serde::Deserialize)]
pub(super) struct AdmitRequest {
    pub(super) run_id: i64,
    #[serde(default)]
    pub(super) tool_use_id: Option<String>,
    pub(super) tool_name: String,
    #[serde(default)]
    pub(super) tool_input: serde_json::Value,
}

/// `admission` is `none` | `granted` | `waiting` | `gave_up`; only `waiting` asks the hook to call
/// again, and only `none`/`gave_up` mean the command runs without a grant.
#[derive(serde::Serialize)]
pub(super) struct AdmitAnswer {
    pub(super) admission: &'static str,
    pub(super) weight: Option<u32>,
    pub(super) position: Option<usize>,
    pub(super) waited_seconds: Option<u64>,
}

impl AdmitAnswer {
    fn none() -> Self {
        Self {
            admission: "none",
            weight: None,
            position: None,
            waited_seconds: None,
        }
    }
}

/// Waits for machine capacity on behalf of a heavy command the gate already allowed.
///
/// Never a decision and never an error status: a body that parses always gets a 200, and every
/// failure on the way answers `none`.
pub(super) async fn post_admit(
    State(state): State<AppState>,
    Extension(scope): Extension<crate::auth::Scope>,
    Json(body): Json<AdmitRequest>,
) -> Json<AdmitAnswer> {
    // The key names the run, as in `post_ask_wait`: the body's claim is only used without one.
    let run_id = match scope {
        crate::auth::Scope::Run(id) => id,
        _ => body.run_id,
    };
    if !state
        .run_handles
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .contains_key(&run_id)
    {
        return Json(AdmitAnswer::none());
    }
    crate::tree_job::heartbeat::beat_run(&state.pool, run_id).await;
    let Some(book) = crate::execution::admission::installed() else {
        return Json(AdmitAnswer::none());
    };
    let row: Result<Option<(Option<String>,)>, _> =
        sqlx::query_as("SELECT project_id FROM runs WHERE id = ?")
            .bind(run_id)
            .fetch_optional(&state.pool)
            .await;
    let project_id = match row {
        Ok(Some((pid,))) => pid,
        _ => return Json(AdmitAnswer::none()),
    };
    let kinds = project_id
        .and_then(|pid| crate::project::rules::autopilot(&pid).ok())
        .map(|rules| rules.command_kinds)
        .unwrap_or_default();
    let config =
        crate::settings::get::<crate::config::VerifyConfig>(&crate::settings::Scope::Machine)
            .admission
            .clone();
    Json(admit_with(Some(&*book), run_id, body, &kinds, &config, ADMIT_WINDOW).await)
}

/// The decision itself, apart from the route so a test can hold a private book.
pub(super) async fn admit_with(
    book: Option<&crate::execution::admission::AdmissionBook>,
    run_id: i64,
    body: AdmitRequest,
    project: &crate::config::CommandKinds,
    config: &crate::config::AdmissionConfig,
    window: std::time::Duration,
) -> AdmitAnswer {
    use crate::execution::admission::Poll;

    let Some(book) = book.filter(|_| config.enabled) else {
        return AdmitAnswer::none();
    };
    let Some(tool_use_id) = body.tool_use_id.as_deref().filter(|id| !id.is_empty()) else {
        return AdmitAnswer::none();
    };
    let Some(weight) = crate::execution::admission::heavy::weight_of_call(
        &body.tool_name,
        &body.tool_input,
        project,
        config,
    ) else {
        return AdmitAnswer::none();
    };
    match book.wait(run_id, tool_use_id, weight, window).await {
        Poll::Granted { weight } => AdmitAnswer {
            admission: "granted",
            weight: Some(weight),
            position: None,
            waited_seconds: None,
        },
        Poll::Waiting { position, waited } => AdmitAnswer {
            admission: "waiting",
            weight: None,
            position: Some(position),
            waited_seconds: Some(waited.as_secs()),
        },
        Poll::GaveUp => AdmitAnswer {
            admission: "gave_up",
            weight: None,
            position: None,
            waited_seconds: None,
        },
    }
}

/// The body of `POST /hooks/session-event`.
#[derive(serde::Deserialize)]
pub(super) struct SessionEventRequest {
    /// The hook's stdin: `hook_event_name`, `cwd`, `session_id` and whatever else it carries.
    payload: serde_json::Value,
    /// How long the caller can wait for the answer.
    deadline_ms: u64,
    #[serde(default)]
    want_claims: bool,
    #[serde(default)]
    want_incidents: bool,
    #[serde(default)]
    conductor: Option<ConductorBody>,
    /// Earlier calls of the hook script that never finished.
    #[serde(default)]
    unfinished: Vec<Unfinished>,
}

#[derive(serde::Deserialize)]
struct ConductorBody {
    session_id: String,
    #[serde(default)]
    project: Option<String>,
}

#[derive(serde::Deserialize)]
struct Unfinished {
    event: String,
    session_id: String,
    started_at: String,
}

#[derive(serde::Serialize)]
pub(super) struct SessionEventAnswer {
    /// What `/tasks/session` answers, or `null` while that is not known yet.
    claims: Option<serde_json::Value>,
    others: Option<Vec<String>>,
    bundle: Vec<HookOutcome>,
}

/// What is known of one session's claims, and what it has not been told yet.
#[derive(Default)]
struct ClaimsSnapshot {
    running: bool,
    /// Asked for while a refresh was running: it runs once more.
    queued: Option<ClaimsRun>,
    /// `None` until the first refresh answers; `Some(None)` is "no project here".
    registration: Option<Option<String>>,
    /// Already taken off the database's cursor, so they live here until an answer carries them.
    notices: Vec<serde_json::Value>,
    incidents: Option<serde_json::Value>,
}

#[derive(Clone)]
struct ClaimsRun {
    cwd: String,
    want_incidents: bool,
}

impl ClaimsSnapshot {
    /// Folds in what one refresh answered.
    fn record(&mut self, answer: &serde_json::Value, want_incidents: bool) {
        if answer["registered"] != true {
            self.registration = Some(None);
            return;
        }
        let project_id = answer["project_id"].as_str().unwrap_or_default();
        self.registration = Some(Some(project_id.to_owned()));
        if let Some(notices) = answer["notices"].as_array() {
            self.notices.extend(notices.iter().cloned());
        }
        if want_incidents {
            self.incidents = Some(answer["incidents"].clone());
        }
    }

    /// The claims object for one answer; the notices it carries are not handed out again.
    fn answer(&mut self, want_incidents: bool) -> Option<serde_json::Value> {
        let Some(project_id) = self.registration.as_ref()? else {
            return Some(serde_json::json!({ "registered": false }));
        };
        // An empty list here would read as "no tickets", not as "not asked yet".
        let incidents = if want_incidents {
            self.incidents.clone()?
        } else {
            serde_json::json!([])
        };
        Some(serde_json::json!({
            "registered": true,
            "project_id": project_id,
            "notices": std::mem::take(&mut self.notices),
            "incidents": incidents,
        }))
    }
}

/// One spawned run of a session event's bundle hooks, until an answer takes its outcomes.
struct BundleRun {
    id: u64,
    outcomes: Option<Vec<HookOutcome>>,
    /// Whether the request that started it is still waiting; only it may take the outcomes then.
    waited: bool,
}

/// `(session_id, hook_event_name)`.
type BundleKey = (String, String);

#[derive(Default)]
struct SessionEvents {
    claims: HashMap<String, ClaimsSnapshot>,
    bundles: HashMap<BundleKey, Vec<BundleRun>>,
    next_run: u64,
}

/// Past this many sessions, those with nothing pending are forgotten.
const MAX_SESSIONS: usize = 256;

/// In memory: a daemon restart loses the notices and outcomes not delivered yet. The lock is never
/// held across an `.await`.
static SESSIONS: LazyLock<Mutex<SessionEvents>> = LazyLock::new(Mutex::default);

fn sessions() -> std::sync::MutexGuard<'static, SessionEvents> {
    SESSIONS.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Starts a refresh of one session's snapshot, or queues one behind the refresh already running,
/// so a held pool does not pile up tasks.
fn refresh_claims(pool: sqlx::SqlitePool, session_id: String, mut run: ClaimsRun) {
    {
        let mut all = sessions();
        if all.claims.len() >= MAX_SESSIONS && !all.claims.contains_key(&session_id) {
            all.claims.retain(|_, s| s.running || !s.notices.is_empty());
        }
        let snapshot = all.claims.entry(session_id.clone()).or_default();
        if snapshot.running {
            run.want_incidents |= snapshot.queued.as_ref().is_some_and(|q| q.want_incidents);
            snapshot.queued = Some(run);
            return;
        }
        snapshot.running = true;
    }
    tokio::spawn(async move {
        loop {
            // Its own task, so a panic cannot leave the session marked as running for ever.
            let step = tokio::spawn(claims_step(pool.clone(), session_id.clone(), run.clone()));
            let answer = step.await;
            let mut all = sessions();
            let snapshot = all.claims.entry(session_id.clone()).or_default();
            match answer {
                Ok(Ok(answer)) => snapshot.record(&answer, run.want_incidents),
                Ok(Err(error)) => {
                    tracing::warn!(%error, %session_id, "could not register the session");
                }
                Err(error) => tracing::warn!(%error, %session_id, "the claims task failed"),
            }
            match snapshot.queued.take() {
                Some(next) => run = next,
                None => {
                    snapshot.running = false;
                    break;
                }
            }
        }
    });
}

async fn claims_step(
    pool: sqlx::SqlitePool,
    session_id: String,
    run: ClaimsRun,
) -> sqlx::Result<serde_json::Value> {
    let Some((project_id, root)) = tasks::resolve_cwd(&pool, &run.cwd).await else {
        return Ok(serde_json::json!({ "registered": false }));
    };
    let executor = crate::verify::installed();
    tasks::session_step(
        &pool,
        &session_id,
        &project_id,
        &root,
        run.want_incidents,
        executor.as_ref(),
        chrono::Utc::now(),
    )
    .await
}

/// Runs `hooks` in its own task, which nothing cancels. The receiver fires when its outcomes are in.
fn start_bundle(
    key: BundleKey,
    hooks: impl Future<Output = Vec<HookOutcome>> + Send + 'static,
) -> (u64, oneshot::Receiver<()>) {
    let id = {
        let mut all = sessions();
        all.next_run += 1;
        let id = all.next_run;
        all.bundles.entry(key.clone()).or_default().push(BundleRun {
            id,
            outcomes: None,
            waited: true,
        });
        id
    };
    let (done, finished) = oneshot::channel();
    tokio::spawn(async move {
        let outcomes = tokio::spawn(hooks).await.unwrap_or_else(|error| {
            tracing::warn!(%error, session_id = %key.0, event = %key.1, "bundle hooks failed");
            Vec::new()
        });
        if let Some(run) = sessions()
            .bundles
            .get_mut(&key)
            .and_then(|runs| runs.iter_mut().find(|run| run.id == id))
        {
            run.outcomes = Some(outcomes);
        }
        // Nobody listening is the late case: the outcomes wait for the next event.
        let _ = done.send(());
    });
    (id, finished)
}

/// The outcomes one answer carries: earlier runs that finished too late for their own request, then
/// `mine` if it has finished. An unfinished `mine` is left for a later answer.
fn collect_bundle(key: &BundleKey, mine: Option<u64>) -> Vec<HookOutcome> {
    let mut all = sessions();
    let Some(runs) = all.bundles.get_mut(key) else {
        return Vec::new();
    };
    let mut outcomes = Vec::new();
    runs.retain_mut(|run| {
        if mine == Some(run.id) {
            run.waited = false;
        }
        match run.outcomes.take_if(|_| !run.waited) {
            Some(finished) => {
                outcomes.extend(finished);
                false
            }
            None => true,
        }
    });
    if runs.is_empty() {
        all.bundles.remove(key);
    }
    outcomes
}

/// Lives as long as the request does. Dropped unanswered means the client went away: it is logged,
/// and the run it was waiting for is released to the next event.
struct Unanswered {
    key: BundleKey,
    run: Option<u64>,
    answered: bool,
}

impl Drop for Unanswered {
    fn drop(&mut self) {
        if self.answered {
            return;
        }
        tracing::warn!(
            session_id = %self.key.0,
            event = %self.key.1,
            "the hook disconnected before its session event was answered"
        );
        if let Some(run) = sessions()
            .bundles
            .get_mut(&self.key)
            .and_then(|runs| runs.iter_mut().find(|run| Some(run.id) == self.run))
        {
            run.waited = false;
        }
    }
}

/// `POST /hooks/session-event`: what a session event needs from the daemon, answered within
/// `deadline_ms`. The handler never touches the database itself: claims come from a snapshot a
/// spawned task refreshes, and bundle hooks that are not done in time are answered next time.
pub(super) async fn session_event(
    State(state): State<AppState>,
    Json(body): Json<SessionEventRequest>,
) -> Json<SessionEventAnswer> {
    for lost in &body.unfinished {
        tracing::warn!(
            event = %lost.event,
            session_id = %lost.session_id,
            started_at = %lost.started_at,
            "a session hook never finished"
        );
    }
    let text = |name: &str| body.payload[name].as_str().unwrap_or_default().to_owned();
    let (session_id, event, cwd) = (text("session_id"), text("hook_event_name"), text("cwd"));
    let mut request = Unanswered {
        key: (session_id.clone(), event.clone()),
        run: None,
        answered: false,
    };

    let others = body.conductor.as_ref().and_then(|conductor| {
        let project = conductor
            .project
            .as_deref()
            .map(crate::conductor::single::project_key)
            .filter(|key| !key.is_empty())?;
        (!conductor.session_id.is_empty()).then(|| {
            crate::conductor::single::registry().register(
                &project,
                &conductor.session_id,
                chrono::Utc::now(),
            )
        })
    });

    let claims_wanted =
        body.want_claims && tasks::valid_session_id(&session_id) && !cwd.trim().is_empty();
    if claims_wanted {
        let run = ClaimsRun {
            cwd: cwd.clone(),
            want_incidents: body.want_incidents,
        };
        refresh_claims(state.pool.clone(), session_id.clone(), run);
    }

    if let Some(library) = state.workflow_library.clone()
        && !event.is_empty()
        && !cwd.is_empty()
    {
        let (pool, payload) = (state.pool.clone(), body.payload.clone());
        let (id, finished) = start_bundle(request.key.clone(), async move {
            let Some((project_id, _)) = tasks::resolve_cwd(&pool, &cwd).await else {
                return Vec::new();
            };
            crate::workflows::hooks::for_project(
                &library,
                crate::governance::autopilot::HOOK_INTERPRETER,
                &payload,
                &project_id,
            )
            .await
        });
        request.run = Some(id);
        // A tenth of the caller's deadline is left for the answer to reach it.
        let wait = Duration::from_millis(body.deadline_ms - body.deadline_ms / 10);
        let _ = tokio::time::timeout(wait, finished).await;
    }

    // No `.await` from here on: what is taken off the snapshot is what gets answered.
    request.answered = true;
    let claims = claims_wanted
        .then(|| {
            sessions()
                .claims
                .get_mut(&session_id)
                .and_then(|snapshot| snapshot.answer(body.want_incidents))
        })
        .flatten();
    Json(SessionEventAnswer {
        claims,
        others,
        bundle: collect_bundle(&request.key, request.run),
    })
}

#[cfg(test)]
mod session_event_tests {
    use super::{
        BundleKey, ClaimsSnapshot, SessionEventRequest, collect_bundle, session_event, start_bundle,
    };
    use crate::workflows::hooks::HookOutcome;
    use axum::Json;
    use axum::extract::State;
    use serde_json::{Value, json};
    use std::time::Duration;
    use tokio::sync::oneshot;

    fn request(session_id: &str, cwd: &std::path::Path, conductor: Value) -> SessionEventRequest {
        serde_json::from_value(json!({
            "payload": {
                "hook_event_name": "UserPromptSubmit",
                "cwd": cwd.to_string_lossy(),
                "session_id": session_id,
            },
            "deadline_ms": 200,
            "want_claims": true,
            "want_incidents": true,
            "conductor": conductor,
            "unfinished": [{"event": "Stop", "session_id": session_id, "started_at": "earlier"}],
        }))
        .unwrap()
    }

    fn outcome(stderr: &str) -> HookOutcome {
        HookOutcome {
            bundle: "b@1".to_owned(),
            script: "gate.py".to_owned(),
            exit_code: Some(2),
            stdout: String::new(),
            stderr: stderr.to_owned(),
        }
    }

    #[tokio::test]
    async fn answers_while_the_write_pool_is_held() {
        let library = tempfile::tempdir().unwrap();
        // A checkout outside the roster: resolving it has to ask the database.
        let away = tempfile::tempdir().unwrap();
        let init = std::process::Command::new("git")
            .args(["init", "-q"])
            .current_dir(away.path())
            .status()
            .expect("git runs");
        assert!(init.success());
        let mut state = super::super::tests::test_state().await;
        state.workflow_library = Some(library.path().to_path_buf());
        let mut held = Vec::new();
        for _ in 0..state.pool.options().get_max_connections() {
            held.push(state.pool.acquire().await.unwrap());
        }
        let session = "held-pool-session-0001";
        let conductor = |id: &str| json!({"session_id": id, "project": "C:/held-pool-project"});
        let Json(first) = session_event(
            State(state.clone()),
            Json(request(session, away.path(), conductor("first"))),
        )
        .await;
        assert_eq!(first.others, Some(Vec::new()));
        let Json(answer) = tokio::time::timeout(
            Duration::from_secs(5),
            session_event(
                State(state.clone()),
                Json(request(session, away.path(), conductor("second"))),
            ),
        )
        .await
        .expect("the answer does not wait for the pool");
        assert_eq!(
            answer.claims, None,
            "not known yet, never `registered: false`"
        );
        assert_eq!(answer.others, Some(vec!["first".to_owned()]));
        assert!(answer.bundle.is_empty());

        // The refresh was not cancelled: once the pool is free its answer reaches the snapshot.
        drop(held);
        let claims = tokio::time::timeout(Duration::from_secs(60), async {
            loop {
                let Json(answer) = session_event(
                    State(state.clone()),
                    Json(request(session, away.path(), Value::Null)),
                )
                .await;
                if let Some(claims) = answer.claims {
                    break claims;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("the background refresh finishes");
        assert_eq!(claims, json!({"registered": false}));
    }

    #[tokio::test]
    async fn a_slow_bundle_hook_is_delivered_on_the_next_event_once() {
        let key: BundleKey = ("slow-bundle-session".into(), "Stop".into());
        let (release, gate) = oneshot::channel::<()>();
        let (slow, finished) = start_bundle(key.clone(), async move {
            gate.await.unwrap();
            vec![outcome("late")]
        });
        assert!(
            collect_bundle(&key, Some(slow)).is_empty(),
            "the deadline passed before the hook finished"
        );
        release.send(()).unwrap();
        finished.await.unwrap();

        let other: BundleKey = (key.0.clone(), "UserPromptSubmit".into());
        assert!(
            collect_bundle(&other, None).is_empty(),
            "another event name"
        );
        let (next, finished) = start_bundle(key.clone(), async { vec![outcome("now")] });
        finished.await.unwrap();
        assert_eq!(
            collect_bundle(&key, Some(next)),
            vec![outcome("late"), outcome("now")]
        );
        assert!(collect_bundle(&key, None).is_empty());
    }

    #[tokio::test]
    async fn a_run_still_waited_for_is_not_taken_by_another_event() {
        let key: BundleKey = ("waited-bundle-session".into(), "SubagentStop".into());
        let (mine, finished) = start_bundle(key.clone(), async { vec![outcome("mine")] });
        finished.await.unwrap();
        assert!(collect_bundle(&key, None).is_empty());
        assert_eq!(collect_bundle(&key, Some(mine)), vec![outcome("mine")]);
    }

    #[test]
    fn notices_are_kept_until_an_answer_carries_them_and_then_only_once() {
        let mut snapshot = ClaimsSnapshot::default();
        assert_eq!(snapshot.answer(false), None);
        let refreshed = |notice: &str| json!({"registered": true, "project_id": "p", "notices": [notice], "incidents": []});
        snapshot.record(&refreshed("one"), false);
        snapshot.record(&refreshed("two"), false);
        assert_eq!(snapshot.answer(true), None, "tickets were never listed yet");
        let first = snapshot.answer(false).unwrap();
        assert_eq!(first["notices"], json!(["one", "two"]));
        assert_eq!(snapshot.answer(false).unwrap()["notices"], json!([]));
    }

    #[test]
    fn a_run_key_does_not_reach_the_session_event_route() {
        assert!(!crate::auth::permits(
            &crate::auth::Scope::Run(1),
            &axum::http::Method::POST,
            "/hooks/session-event"
        ));
    }
}

#[cfg(test)]
mod tests {
    use super::{AdmitRequest, admit_with, post_admit};
    use crate::config::{AdmissionConfig, CommandKinds};
    use crate::execution::admission::AdmissionBook;
    use serde_json::json;
    use std::time::Duration;

    fn book(capacity: u32) -> AdmissionBook {
        AdmissionBook::new(
            capacity,
            Duration::from_secs(900),
            Duration::from_secs(7200),
        )
    }

    fn call(tool_use_id: Option<&str>, command: &str) -> AdmitRequest {
        AdmitRequest {
            run_id: 1,
            tool_use_id: tool_use_id.map(str::to_owned),
            tool_name: "Bash".to_owned(),
            tool_input: json!({ "command": command }),
        }
    }

    #[tokio::test(start_paused = true)]
    async fn admit_answers_none_for_a_light_command() {
        let book = book(1);
        let answer = admit_with(
            Some(&book),
            1,
            call(Some("toolu_light"), "ls -la"),
            &CommandKinds::default(),
            &AdmissionConfig::default(),
            Duration::from_secs(5),
        )
        .await;
        assert_eq!(answer.admission, "none");
        assert_eq!(answer.weight, None);
        assert_eq!(
            book.free(),
            1,
            "a light command takes nothing from the book"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn admit_grants_a_heavy_command_that_fits() {
        let book = book(2);
        let answer = admit_with(
            Some(&book),
            1,
            call(Some("toolu_heavy"), "cargo build"),
            &CommandKinds::default(),
            &AdmissionConfig::default(),
            Duration::from_secs(5),
        )
        .await;
        assert_eq!(answer.admission, "granted");
        assert_eq!(answer.weight, Some(1));
        assert_eq!(book.free(), 1);
        // The grant is held under the call's id, so the PostToolUse hook can give it back.
        assert!(book.release(1, "toolu_heavy"));
        assert_eq!(book.free(), 2);
    }

    #[tokio::test(start_paused = true)]
    async fn admit_answers_waiting_past_capacity() {
        let book = book(1);
        // Another run already holds the only unit.
        let _held = book.request(9, "holder", 1);
        let answer = admit_with(
            Some(&book),
            1,
            call(Some("toolu_queued"), "cargo test"),
            &CommandKinds::default(),
            &AdmissionConfig::default(),
            Duration::from_secs(2),
        )
        .await;
        assert_eq!(answer.admission, "waiting");
        assert!(answer.position.is_some(), "a waiter is told its place");
        assert_eq!(answer.weight, None);
    }

    #[tokio::test(start_paused = true)]
    async fn admit_answers_none_without_a_tool_use_id_or_book() {
        let book = book(1);
        let kinds = CommandKinds::default();
        let config = AdmissionConfig::default();
        let window = Duration::from_secs(1);

        let answer = admit_with(
            Some(&book),
            1,
            call(None, "cargo build"),
            &kinds,
            &config,
            window,
        )
        .await;
        assert_eq!(answer.admission, "none", "no tool_use_id");
        let answer = admit_with(
            Some(&book),
            1,
            call(Some(""), "cargo build"),
            &kinds,
            &config,
            window,
        )
        .await;
        assert_eq!(answer.admission, "none", "an empty tool_use_id");
        let answer = admit_with(
            None,
            1,
            call(Some("toolu_nobook"), "cargo build"),
            &kinds,
            &config,
            window,
        )
        .await;
        assert_eq!(answer.admission, "none", "no book installed");
        let disabled = AdmissionConfig {
            enabled: false,
            ..AdmissionConfig::default()
        };
        let answer = admit_with(
            Some(&book),
            1,
            call(Some("toolu_off"), "cargo build"),
            &kinds,
            &disabled,
            window,
        )
        .await;
        assert_eq!(answer.admission, "none", "admission switched off");
        assert_eq!(book.free(), 1, "none of these took capacity");
    }

    /// `verify.yaml` is gone (renamed to `verify.yaml.imported`) and the `verify` document says
    /// admission is off. The first call is the control: with nothing stored the same request takes a
    /// grant. `admission::install` is process-wide and first-wins, but a book with no waiter changes
    /// nothing for the other tests.
    #[tokio::test]
    async fn post_admit_obeys_the_verify_document_with_no_file_on_disk() {
        let home = crate::project::rules::testing::Home::new();
        let mut state = super::super::tests::test_state().await;
        state.machine_config_root = Some(home.path().to_path_buf());
        crate::execution::admission::install(std::sync::Arc::new(book(64)));
        let run_id = sqlx::query(
            "INSERT INTO runs (prompt, status, mode, created_at)
             VALUES ('a prompt', 'running', 'worktree', '2026-10-30T00:00:00Z')",
        )
        .execute(&state.pool)
        .await
        .unwrap()
        .last_insert_rowid();
        state
            .run_handles
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(run_id, tokio::spawn(async {}).abort_handle());
        let admit = |tool_use_id: &'static str| {
            post_admit(
                axum::extract::State(state.clone()),
                axum::Extension(crate::auth::Scope::Run(run_id)),
                axum::Json(call(Some(tool_use_id), "cargo build")),
            )
        };

        let axum::Json(control) = admit("toolu_before_the_document").await;
        assert_eq!(
            control.admission, "granted",
            "with nothing stored, admission is on"
        );
        crate::execution::admission::installed()
            .expect("the book installed above")
            .release_run(run_id);

        crate::settings::put(
            &state.pool,
            &crate::settings::Scope::Machine,
            "verify",
            &json!({"admission": {"enabled": false}}),
            "test",
            None,
        )
        .await
        .expect("verify is a registered document");

        let axum::Json(answer) = admit("toolu_after_the_document").await;
        assert_eq!(
            answer.admission, "none",
            "the stored document switched admission off"
        );
    }
}
