//! HTTP routes for the owner tabs a person lends to the agent. The state lives in [`super::owner_tabs`].
//!
//! # Routes for the shell (control token only; the pillar must be on, else 409 `pillar_off`)
//!
//! - `POST /browser/embedded/tabs/{tab}/bind` — body `{conversation_id | tree_id (exactly one),
//!   target_id, url, project?}`. `project` is the scope the tab's shell registered under: absent or
//!   null (no project) lets the tab bind to any project; a project binds only to a holder of that
//!   project (409 `project_mismatch`). 200 `{tab, project, conversation_id | tree_id}`, `project`
//!   null for a holder with no project. 400 bad body or tab name, 404 unknown conversation / tree,
//!   409 `conversation_archived` / `tree_finished` / `project_mismatch`.
//! - `DELETE /browser/embedded/tabs/{tab}/bind` — 204, also when nothing was bound.
//! - `GET /browser/embedded/tabs` — `{tabs: [{tab, project, conversation_id, tree_id, title, url,
//!   site, state}]}`, `state` one of `idle | leased | busy | human`.
//! - `POST /browser/embedded/tabs/{tab}/pause` (Retomar) — 200 `{tab, state: "human"}`; 404 `tab_gone`.
//! - `POST /browser/embedded/tabs/{tab}/resume` (Devolver) — 200 `{tab, state: "idle"}`; 404 `tab_gone`.
//! - `GET /browser/embedded/bindable?project=<key>` — `{conversations: [{id, title}], trees: [{id,
//!   title, state}]}`; no `project` means the no-project scope.
//! - `POST /browser/embedded/tabs/{tab}/conversation` — body `{project?, target_id, url}`; creates a
//!   conversation in the project and binds the tab to it. 200 `{conversation_id, tab}`.
//!
//! # Routes for the agent (a run key; the control token is refused with 403)
//!
//! - `GET /browser/tabs` — `{tabs: [{tab, title, url, site, state}]}`, the tabs bound to the caller.
//! - `POST /browser/tabs/{tab}/snapshot` — `{changes_only?, text_from?, controls_from?, find?}`.
//! - `POST /browser/tabs/{tab}/act` — `{kind, ref, text?, filename?}`. `upload` is refused here.
//! - `POST /browser/tabs/{tab}/look`, `/handoff` (`{reason?}`) and `/close` (drops the lease; the
//!   page stays open and bound).
//!
//! The first command opens the lease (sidecar attach by `target_id`); it idles out after 30 s. Errors
//! on the agent routes: 404 `{"error":"tab_gone"}`, 409 `{"error":"tab_busy"}`, and the 200
//! `{"outcome":"refused","refusal":{"consequence":"owner_has_control",..}}` while the person holds
//! the tab.
//!
//! # Sites
//!
//! A binding starts authorized for the tab's own eTLD+1. The daemon asks the sidecar for the
//! cross-site top-level navigations it suspended, before each verb (those are an earlier act's) and
//! after it, and decides both lists after the verb:
//!
//! - **tab visible** (the shell named it in `visible=` within the last 10 s): the verb waits up to 2
//!   minutes for the owner. The 200 answer then carries `navigation: {site, allowed}`. Silence denies.
//! - **tab hidden or shell absent**: the navigation is denied at once. The question
//!   "Permitir <site> na aba <tab>?" is an open row of the decision inbox (`decision_list` /
//!   `decision_answer`, origin `browser`); an answer starting with "permitir" authorizes the site on
//!   the agent's next verb, any other answer refuses it. The 200 answer carries
//!   `navigation: {site, allowed: false, decision_id, detail}`.
//!
//! What a denial does to the answer of an act (`site_denied`, `site_pending`, `stopped`) is
//! [`super::owner_verdicts`].
//!
//! An approved site joins the binding until the binding ends. Shell routes for the AgentPanel:
//!
//! - `GET /browser/embedded/approvals?visible=<tab>,<tab>` — `{approvals: [{id, tab, conversation_id,
//!   tree_id, site, url, expires_in_secs}]}`; poll it about every 2 s while a bound tab is on screen.
//! - `POST /browser/embedded/approvals/{id}` — body `{allow: bool}`; 204, or 404 `approval_gone`.

use std::path::Path;
use std::time::{Duration, Instant};

use axum::Json;
use axum::extract::{Path as UrlPath, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use serde::Deserialize;
use serde_json::json;
use sqlx::SqlitePool;

use super::embedded::{bad_request, pillar_off, sidecar_error};
use super::owner_tabs::{Caller, Claim, Holder, Lease, TabError, valid_tab};
use super::owner_verdicts::{self, Decided, Verdict};
use crate::auth::Scope;
use crate::browser_client::{BrowserError, SuspendedNavigation, is_tab_busy};
use crate::state::AppState;

/// How long the project lookup of a conversation's folder may run (it shells out to git).
const PROJECT_LOOKUP: Duration = Duration::from_secs(5);

// ---------------------------------------------------------------------------------------------
// Identity and liveness
// ---------------------------------------------------------------------------------------------

/// Who a run key speaks for: a node of a tree (a leaf or orchestrator run), else the conversation
/// the run belongs to. `None` for a run that is neither.
pub async fn resolve_caller(pool: &SqlitePool, run_id: i64) -> Option<Caller> {
    let node: Option<(String, String)> = sqlx::query_as(
        "SELECT n.id, t.id FROM work_nodes n
           JOIN tree_jobs t ON t.root_node_id = n.root_id
          WHERE n.run_id = ? LIMIT 1",
    )
    .bind(run_id.to_string())
    .fetch_optional(pool)
    .await
    .ok()
    .flatten();
    if let Some((node_id, tree_id)) = node {
        return Some(Caller::Node { tree_id, node_id });
    }
    let chat: Option<Option<String>> = sqlx::query_scalar("SELECT chat_id FROM runs WHERE id = ?")
        .bind(run_id)
        .fetch_optional(pool)
        .await
        .ok()
        .flatten();
    match chat.flatten() {
        Some(chat_id) if !chat_id.is_empty() => Some(Caller::Chat { chat_id }),
        _ => None,
    }
}

/// Whether a conversation is unarchived / a tree has not finished.
async fn holder_alive(pool: &SqlitePool, holder: &Holder) -> bool {
    match holder {
        Holder::Chat(id) => sqlx::query_scalar::<_, i64>(
            "SELECT 1 FROM chats WHERE chat_id = ? AND archived_at IS NULL",
        )
        .bind(id)
        .fetch_optional(pool)
        .await
        .map(|row| row.is_some())
        // A failed lookup must not unlend a tab: keep it until the next successful look.
        .unwrap_or(true),
        Holder::Tree(id) => {
            sqlx::query_scalar::<_, String>("SELECT state FROM tree_jobs WHERE id = ?")
                .bind(id)
                .fetch_optional(pool)
                .await
                .map(|state| state.is_some_and(|state| state != "finished"))
                .unwrap_or(true)
        }
    }
}

/// Drops the bindings of conversations archived and trees finished since the last look. There is no
/// archive hook, so every access sweeps lazily.
async fn sweep(state: &AppState) {
    for holder in state.browser.embedded.bound_holders() {
        if !holder_alive(&state.pool, &holder).await {
            let leases = state.browser.embedded.drop_holder(&holder);
            detach_all(state, leases).await;
        }
    }
}

async fn detach_all(state: &AppState, leases: impl IntoIterator<Item = Lease>) {
    for lease in leases {
        // Best effort: the sidecar's own 30 s idle timeout is the backstop.
        let _ = state.browser.client.owner_detach(&lease.session_id).await;
    }
}

/// The scope a holder works in: its project, or `None` for none.
async fn project_of(pool: &SqlitePool, holder: &Holder) -> Option<String> {
    match holder {
        Holder::Chat(chat_id) => {
            let cwd = crate::chats::cwd_of(pool, chat_id)
                .await
                .ok()
                .flatten()
                .filter(|cwd| !cwd.is_empty());
            crate::execution::vcs::project_for_worktree(
                pool,
                Path::new(&cwd?),
                Instant::now() + PROJECT_LOOKUP,
            )
            .await
            .ok()
        }
        Holder::Tree(tree_id) => {
            sqlx::query_scalar::<_, Option<String>>("SELECT project_id FROM tree_jobs WHERE id = ?")
                .bind(tree_id)
                .fetch_optional(pool)
                .await
                .ok()
                .flatten()
                .flatten()
                .filter(|project| !project.is_empty())
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Error shapes
// ---------------------------------------------------------------------------------------------

fn owner_has_control() -> Response {
    Json(json!({
        "outcome": "refused",
        "performed": "no",
        "refusal": {
            "consequence": "owner_has_control",
            "detail": "the owner took this tab back, so it is not the agent's to use until they hand it back",
            "next": "none",
        },
    }))
    .into_response()
}

fn upload_refused() -> Response {
    Json(json!({
        "outcome": "refused",
        "performed": "no",
        "refusal": {
            "consequence": "upload_refused",
            "detail": "a lent tab does not take uploads",
            "next": "none",
        },
    }))
    .into_response()
}

fn tab_error(error: TabError) -> Response {
    match error {
        TabError::TabGone => {
            (StatusCode::NOT_FOUND, Json(json!({ "error": "tab_gone" }))).into_response()
        }
        TabError::TabBusy => {
            (StatusCode::CONFLICT, Json(json!({ "error": "tab_busy" }))).into_response()
        }
        TabError::OwnerHasControl => owner_has_control(),
        TabError::BadTab => bad_request("tab must match [A-Za-z0-9_-]{1,64}"),
    }
}

fn forbidden() -> Response {
    (
        StatusCode::FORBIDDEN,
        Json(json!({ "error": "owner tabs belong to a run's conversation or tree" })),
    )
        .into_response()
}

/// The caller of an agent route, or the response that refuses it.
async fn caller_of(state: &AppState, scope: &Scope) -> Result<Caller, Response> {
    let Scope::Run(run_id) = scope else {
        return Err(forbidden());
    };
    resolve_caller(&state.pool, *run_id)
        .await
        .ok_or_else(forbidden)
}

// ---------------------------------------------------------------------------------------------
// The lease
// ---------------------------------------------------------------------------------------------

/// The sidecar session the caller may use on `tab`, attaching on demand.
async fn lease_for(state: &AppState, tab: &str, caller: &Caller) -> Result<String, Response> {
    if !valid_tab(tab) {
        return Err(tab_error(TabError::BadTab));
    }
    sweep(state).await;
    let registry = &state.browser.embedded;
    let (claim, expired) = registry.claim_tab(tab, caller);
    detach_all(state, expired).await;
    let binding = match claim {
        Err(error) => return Err(tab_error(error)),
        Ok(Claim::Ready { session_id }) => return Ok(session_id),
        Ok(Claim::NeedAttach { binding }) => binding,
    };
    for cdp in registry.owner_cdp_candidates(binding.project.as_deref()) {
        match state
            .browser
            .client
            .owner_attach(&cdp, &binding.target_id)
            .await
        {
            Ok(attached) => {
                let session_id = attached.session.id;
                if registry.finish_attach(tab, caller, &session_id, &cdp, &attached.site) {
                    // A new lease starts with the sites the binding already earned.
                    let sites = registry.authorized_sites(tab);
                    if sites.iter().any(|site| *site != attached.site) {
                        let _ = state.browser.client.owner_sites(&session_id, &sites).await;
                    }
                    return Ok(session_id);
                }
                // Unbound or paused while the attach was in flight: nobody may hold it.
                let _ = state.browser.client.owner_detach(&session_id).await;
                return Err(tab_error(if registry.binding_of(tab).is_some() {
                    TabError::OwnerHasControl
                } else {
                    TabError::TabGone
                }));
            }
            // This browser does not hold the page: the next one may.
            Err(BrowserError::NoSuchSession(_)) => continue,
            Err(error) if is_tab_busy(&error) => {
                registry.fail_attach(tab);
                return Err(tab_error(TabError::TabBusy));
            }
            Err(error) => {
                registry.fail_attach(tab);
                return Err(sidecar_error(error));
            }
        }
    }
    registry.fail_attach(tab);
    Err(tab_error(TabError::TabGone))
}

// ---------------------------------------------------------------------------------------------
// Sites
// ---------------------------------------------------------------------------------------------

/// How often a waiting approval looks at its verdict.
const APPROVAL_POLL: Duration = Duration::from_millis(100);

/// The inbox `origin` of a decision a lent tab opened.
const ORIGIN_BROWSER: &str = "browser";

/// Whether an inbox answer reads as a yes to "Permitir <site>".
fn answer_allows(answer: &str) -> bool {
    let answer = answer.trim().to_lowercase();
    ["permit", "allow", "sim", "yes", "ok"]
        .iter()
        .any(|yes| answer.starts_with(yes))
}

/// The holder as text for the audit line and the inbox question.
fn holder_text(holder: &Holder) -> String {
    match holder {
        Holder::Chat(id) => format!("conversation {id}"),
        Holder::Tree(id) => format!("tree {id}"),
    }
}

/// Opens (or reuses) the inbox decision for a navigation to `site` on a tab the owner is not
/// looking at. Tree-less on purpose: it only carries the question, the answer is free text.
async fn open_site_decision(
    pool: &SqlitePool,
    registry: &super::embedded::Registry,
    tab: &str,
    holder: &Holder,
    site: &str,
) -> Option<String> {
    use rand::RngExt;
    if let Some(existing) = registry.pending_site(tab, site) {
        return Some(existing);
    }
    let id = format!("d-{:08x}", rand::rng().random::<u32>());
    let question = format!(
        "Permitir {site} na aba {tab}? ({}) Answer \"permitir\" to allow it, anything else refuses.",
        holder_text(holder)
    );
    let at = chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, false);
    sqlx::query(
        "INSERT INTO decisions (id, tree_id, node_id, question, answer, origin, at, status) \
         VALUES (?, NULL, NULL, ?, NULL, ?, ?, 'open')",
    )
    .bind(&id)
    .bind(question)
    .bind(ORIGIN_BROWSER)
    .bind(at)
    .execute(pool)
    .await
    .ok()?;
    registry.set_pending_site(tab, site, &id);
    Some(id)
}

/// Settles the inbox decisions of a tab's hidden-tab navigations: an answered "permitir" authorizes
/// the site (and tells the lease), any other answer drops the question. Open ones stay.
async fn settle_pending(state: &AppState, tab: &str, session: &str) {
    let registry = &state.browser.embedded;
    if settle_decisions(&state.pool, registry, tab).await {
        let _ = state
            .browser
            .client
            .owner_sites(session, &registry.authorized_sites(tab))
            .await;
    }
}

/// The database half of [`settle_pending`]: `true` when a site was authorized.
async fn settle_decisions(
    pool: &SqlitePool,
    registry: &super::embedded::Registry,
    tab: &str,
) -> bool {
    let mut authorized = false;
    for (site, decision_id) in registry.pending_sites_of(tab) {
        let row: Option<(String, Option<String>)> =
            sqlx::query_as("SELECT status, answer FROM decisions WHERE id = ?")
                .bind(&decision_id)
                .fetch_optional(pool)
                .await
                .ok()
                .flatten();
        match row {
            Some((status, _)) if status == "open" => {}
            Some((status, Some(answer))) if status == "answered" && answer_allows(&answer) => {
                authorized |= registry.authorize_site(tab, &site);
                registry.clear_pending_site(tab, &site);
                tracing::info!(tab, site = %site, decision = %decision_id, "owner tab: site allowed from the inbox");
            }
            // Refused, obsolete or gone: the question is over.
            Some(_) | None => registry.clear_pending_site(tab, &site),
        }
    }
    authorized
}

/// Waits for the owner's `[Permitir <site>] [Recusar]` on a visible tab. Silence for
/// [`super::owner_tabs::APPROVAL_WAIT`] is a refusal.
async fn await_approval(
    state: &AppState,
    tab: &str,
    session: &str,
    nav: &crate::browser_client::SuspendedNavigation,
) -> bool {
    use super::owner_tabs::ApprovalState;
    let registry = &state.browser.embedded;
    let client = &state.browser.client;
    let Some(approval) = registry.open_approval(tab, &nav.site, &nav.url) else {
        let _ = client.owner_answer(session, &nav.id, false).await;
        return false;
    };
    let verdict = loop {
        match registry.approval_state(&approval) {
            ApprovalState::Waiting => tokio::time::sleep(APPROVAL_POLL).await,
            settled => break settled,
        }
    };
    registry.close_approval(&approval);
    // A joined waiter finds the approval collected already: the binding then tells.
    let allow = verdict == ApprovalState::Allowed
        || (verdict == ApprovalState::Gone && registry.authorized_sites(tab).contains(&nav.site));
    // A 404 is the sidecar's own two-minute hold running out first: the navigation is denied already.
    let accepted = client.owner_answer(session, &nav.id, allow).await.is_ok();
    if allow {
        let _ = client
            .owner_sites(session, &registry.authorized_sites(tab))
            .await;
    }
    Verdict::answered(allow, accepted) == Verdict::Allowed
}

/// The navigations the sidecar is holding on the lease. Listing takes them off its queue, so
/// whoever lists them must decide them.
async fn held_navigations(state: &AppState, session: &str) -> Vec<SuspendedNavigation> {
    state
        .browser
        .client
        .owner_navigations(session, 0)
        .await
        .unwrap_or_default()
}

/// Decides held navigations. An authorized site goes through; a visible tab asks the owner and
/// waits; a hidden one is refused at once and opens an inbox decision.
async fn decide_navigations(
    state: &AppState,
    tab: &str,
    session: &str,
    navigations: Vec<SuspendedNavigation>,
    earlier: bool,
) -> Vec<Decided> {
    let registry = &state.browser.embedded;
    let client = &state.browser.client;
    let holder = registry.binding_of(tab).map(|binding| binding.holder);
    let mut decided = Vec::new();
    for nav in navigations {
        let mut asked = false;
        let verdict = if registry.authorized_sites(tab).contains(&nav.site) {
            let accepted = client.owner_answer(session, &nav.id, true).await.is_ok();
            Verdict::answered(true, accepted)
        } else if let Some(holder) = holder.as_ref() {
            if registry.tab_watched(tab) {
                asked = true;
                let allowed = await_approval(state, tab, session, &nav).await;
                // The audit line: tab, holder and site. Never page, cookie or storage content.
                tracing::info!(tab, holder = %holder_text(holder), site = %nav.site, allowed, "owner tab: cross-site navigation decided by the owner");
                Verdict::answered(allowed, true)
            } else {
                let _ = client.owner_answer(session, &nav.id, false).await;
                let decision =
                    open_site_decision(&state.pool, registry, tab, holder, &nav.site).await;
                if let Some(decision_id) = decision.as_deref() {
                    tracing::info!(tab, holder = %holder_text(holder), site = %nav.site, decision = %decision_id, "owner tab: cross-site navigation refused, decision opened");
                }
                Verdict::hidden(decision)
            }
        } else {
            let _ = client.owner_answer(session, &nav.id, false).await;
            Verdict::Denied
        };
        decided.push(Decided {
            site: nav.site,
            url: nav.url,
            verdict,
            earlier,
            asked,
        });
    }
    decided
}

enum Verb {
    Snapshot(SnapshotBody),
    Act(ActBody),
    Look,
    Handoff(String),
}

async fn run_verb(state: &AppState, tab: &str, caller: &Caller, verb: Verb) -> Response {
    let client = &state.browser.client;
    // One retry: the sidecar may have dropped the session (its 30 s idle) before our clock did.
    for attempt in 0..2 {
        let session = match lease_for(state, tab, caller).await {
            Ok(session) => session,
            Err(response) => return response,
        };
        // Held by the lease from here on, however long the verb and the owner take.
        let _running = state.browser.embedded.running_verb(tab);
        settle_pending(state, tab, &session).await;
        // Held before this verb: an earlier act's doing. Decided after it, not answered now.
        let earlier = held_navigations(state, &session).await;
        let outcome: Result<serde_json::Value, BrowserError> = match &verb {
            Verb::Snapshot(body) => client
                .snapshot(
                    &session,
                    body.changes_only,
                    body.text_from,
                    body.controls_from,
                    &body.find,
                )
                .await
                .map(|value| serde_json::to_value(value).unwrap_or_default()),
            Verb::Act(body) => client
                .act(
                    &session,
                    &body.kind,
                    &body.element_ref,
                    &body.text,
                    &body.filename,
                )
                .await
                .map(|value| serde_json::to_value(value).unwrap_or_default()),
            Verb::Look => client
                .look(&session)
                .await
                .map(|value| serde_json::to_value(value).unwrap_or_default()),
            Verb::Handoff(reason) => client
                .handoff(&session, reason)
                .await
                .map(|value| serde_json::to_value(value).unwrap_or_default()),
        };
        match outcome {
            Ok(mut value) => {
                state.browser.embedded.touch_lease(tab);
                let during = held_navigations(state, &session).await;
                let mut decided = decide_navigations(state, tab, &session, earlier, true).await;
                decided.extend(decide_navigations(state, tab, &session, during, false).await);
                owner_verdicts::apply(&mut value, &decided, matches!(verb, Verb::Act(_)));
                return Json(value).into_response();
            }
            Err(BrowserError::NoSuchSession(_)) => {
                state.browser.embedded.drop_lease(tab, &session);
                if attempt == 1 {
                    return tab_error(TabError::TabGone);
                }
            }
            Err(error) => {
                // Listed, so only this verb can still answer them; a failed verb reports none. Those
                // held while it ran are listed first, before any wait on the owner.
                let during = held_navigations(state, &session).await;
                decide_navigations(state, tab, &session, earlier, true).await;
                decide_navigations(state, tab, &session, during, false).await;
                return sidecar_error(error);
            }
        }
    }
    tab_error(TabError::TabGone)
}

// ---------------------------------------------------------------------------------------------
// Agent routes
// ---------------------------------------------------------------------------------------------

#[derive(Debug, Default, Deserialize)]
pub struct SnapshotBody {
    #[serde(default)]
    pub changes_only: bool,
    #[serde(default)]
    pub text_from: i64,
    #[serde(default)]
    pub controls_from: i64,
    #[serde(default)]
    pub find: String,
}

#[derive(Debug, Deserialize)]
pub struct ActBody {
    pub kind: String,
    #[serde(rename = "ref", default)]
    pub element_ref: String,
    #[serde(default)]
    pub text: String,
    #[serde(default)]
    pub filename: String,
}

#[derive(Debug, Default, Deserialize)]
pub struct HandoffBody {
    #[serde(default)]
    pub reason: String,
}

/// `GET /browser/tabs`.
pub async fn get_agent_tabs(
    State(state): State<AppState>,
    axum::Extension(scope): axum::Extension<Scope>,
) -> Response {
    if !state.browser.enabled {
        return pillar_off();
    }
    let caller = match caller_of(&state, &scope).await {
        Ok(caller) => caller,
        Err(response) => return response,
    };
    sweep(&state).await;
    let tabs: Vec<serde_json::Value> = state
        .browser
        .embedded
        .tab_views(Some(&caller))
        .into_iter()
        .map(|view| {
            json!({
                "tab": view.tab,
                "title": view.title,
                "url": view.url,
                "site": view.site,
                "state": view.state,
            })
        })
        .collect();
    Json(json!({ "tabs": tabs })).into_response()
}

/// `POST /browser/tabs/{tab}/snapshot`.
pub async fn post_tab_snapshot(
    State(state): State<AppState>,
    axum::Extension(scope): axum::Extension<Scope>,
    UrlPath(tab): UrlPath<String>,
    Json(body): Json<SnapshotBody>,
) -> Response {
    tab_verb(&state, &scope, &tab, Verb::Snapshot(body)).await
}

/// `POST /browser/tabs/{tab}/act`.
pub async fn post_tab_act(
    State(state): State<AppState>,
    axum::Extension(scope): axum::Extension<Scope>,
    UrlPath(tab): UrlPath<String>,
    Json(body): Json<ActBody>,
) -> Response {
    if body.kind == "upload" {
        // A person's file never leaves a lent tab on the agent's say-so.
        return upload_refused();
    }
    tab_verb(&state, &scope, &tab, Verb::Act(body)).await
}

/// `POST /browser/tabs/{tab}/look`.
pub async fn post_tab_look(
    State(state): State<AppState>,
    axum::Extension(scope): axum::Extension<Scope>,
    UrlPath(tab): UrlPath<String>,
) -> Response {
    tab_verb(&state, &scope, &tab, Verb::Look).await
}

/// `POST /browser/tabs/{tab}/handoff`.
pub async fn post_tab_handoff(
    State(state): State<AppState>,
    axum::Extension(scope): axum::Extension<Scope>,
    UrlPath(tab): UrlPath<String>,
    Json(body): Json<HandoffBody>,
) -> Response {
    tab_verb(&state, &scope, &tab, Verb::Handoff(body.reason)).await
}

async fn tab_verb(state: &AppState, scope: &Scope, tab: &str, verb: Verb) -> Response {
    if !state.browser.enabled {
        return pillar_off();
    }
    let caller = match caller_of(state, scope).await {
        Ok(caller) => caller,
        Err(response) => return response,
    };
    run_verb(state, tab, &caller, verb).await
}

/// `POST /browser/tabs/{tab}/close` — ends the caller's lease. The page stays open and bound.
pub async fn post_tab_close(
    State(state): State<AppState>,
    axum::Extension(scope): axum::Extension<Scope>,
    UrlPath(tab): UrlPath<String>,
) -> Response {
    if !state.browser.enabled {
        return pillar_off();
    }
    let caller = match caller_of(&state, &scope).await {
        Ok(caller) => caller,
        Err(response) => return response,
    };
    match state.browser.embedded.binding_of(&tab) {
        Some(binding) if binding.holder == caller.holder() => {}
        _ => return tab_error(TabError::TabGone),
    }
    if let Some(lease) = state.browser.embedded.lease_of(&tab)
        && lease.caller == caller
    {
        state.browser.embedded.drop_lease(&tab, &lease.session_id);
        detach_all(&state, [lease]).await;
    }
    Json(json!({ "closed": true })).into_response()
}

// ---------------------------------------------------------------------------------------------
// Routes for the shell
// ---------------------------------------------------------------------------------------------

#[derive(Debug, Deserialize)]
pub struct BindBody {
    #[serde(default)]
    pub conversation_id: Option<String>,
    #[serde(default)]
    pub tree_id: Option<String>,
    pub target_id: String,
    #[serde(default)]
    pub url: String,
    /// The scope of the tab's shell registration; see the module doc.
    #[serde(default)]
    pub project: Option<String>,
}

/// A project tab binds only to its own project; a no-project tab binds to any.
fn project_allows(tab_scope: Option<&str>, holder_project: Option<&str>) -> bool {
    match tab_scope {
        None | Some("") => true,
        Some(scope) => holder_project == Some(scope),
    }
}

fn target_ok(target_id: &str, url: &str) -> Result<(), Box<Response>> {
    if target_id.is_empty() || target_id.len() > 256 {
        return Err(Box::new(bad_request("target_id is empty or too long")));
    }
    if url.len() > 4096 {
        return Err(Box::new(bad_request("url is too long")));
    }
    Ok(())
}

/// `POST /browser/embedded/tabs/{tab}/bind`.
pub async fn post_bind(
    State(state): State<AppState>,
    UrlPath(tab): UrlPath<String>,
    Json(body): Json<BindBody>,
) -> Response {
    if !state.browser.enabled {
        return pillar_off();
    }
    if !valid_tab(&tab) {
        return tab_error(TabError::BadTab);
    }
    if let Err(response) = target_ok(&body.target_id, &body.url) {
        return *response;
    }
    let holder = match (body.conversation_id.as_deref(), body.tree_id.as_deref()) {
        (Some(id), None) if !id.is_empty() => Holder::Chat(id.to_owned()),
        (None, Some(id)) if !id.is_empty() => Holder::Tree(id.to_owned()),
        _ => return bad_request("exactly one of conversation_id and tree_id"),
    };
    if let Err(response) = holder_bindable(&state.pool, &holder).await {
        return response;
    }
    let project = project_of(&state.pool, &holder).await;
    if !project_allows(body.project.as_deref(), project.as_deref()) {
        return (
            StatusCode::CONFLICT,
            Json(json!({ "error": "project_mismatch" })),
        )
            .into_response();
    }
    bind_to(
        &state,
        &tab,
        project.as_deref(),
        holder,
        &body.target_id,
        &body.url,
    )
    .await
}

async fn holder_bindable(pool: &SqlitePool, holder: &Holder) -> Result<(), Response> {
    let conflict =
        |what: &str| (StatusCode::CONFLICT, Json(json!({ "error": what }))).into_response();
    let not_found =
        |what: &str| (StatusCode::NOT_FOUND, Json(json!({ "error": what }))).into_response();
    match holder {
        Holder::Chat(id) => {
            let archived: Option<Option<String>> =
                sqlx::query_scalar("SELECT archived_at FROM chats WHERE chat_id = ?")
                    .bind(id)
                    .fetch_optional(pool)
                    .await
                    .map_err(|_| bad_request("could not read the conversation"))?;
            match archived {
                None => Err(not_found("conversation_not_found")),
                Some(Some(_)) => Err(conflict("conversation_archived")),
                Some(None) => Ok(()),
            }
        }
        Holder::Tree(id) => {
            let tree: Option<String> =
                sqlx::query_scalar("SELECT state FROM tree_jobs WHERE id = ?")
                    .bind(id)
                    .fetch_optional(pool)
                    .await
                    .map_err(|_| bad_request("could not read the tree"))?;
            match tree {
                None => Err(not_found("tree_not_found")),
                Some(state) if state == "finished" => Err(conflict("tree_finished")),
                Some(_) => Ok(()),
            }
        }
    }
}

async fn bind_to(
    state: &AppState,
    tab: &str,
    project: Option<&str>,
    holder: Holder,
    target_id: &str,
    url: &str,
) -> Response {
    let wire = match &holder {
        Holder::Chat(id) => json!({ "conversation_id": id }),
        Holder::Tree(id) => json!({ "tree_id": id }),
    };
    match state
        .browser
        .embedded
        .bind_tab(tab, project, holder, target_id, url)
    {
        Ok(stale) => {
            detach_all(state, stale).await;
            let mut out = json!({ "tab": tab, "project": project });
            if let (Some(out), Some(wire)) = (out.as_object_mut(), wire.as_object()) {
                out.extend(wire.clone());
            }
            Json(out).into_response()
        }
        Err(error) => tab_error(error),
    }
}

/// `DELETE /browser/embedded/tabs/{tab}/bind`.
pub async fn delete_bind(State(state): State<AppState>, UrlPath(tab): UrlPath<String>) -> Response {
    if !state.browser.enabled {
        return pillar_off();
    }
    if !valid_tab(&tab) {
        return tab_error(TabError::BadTab);
    }
    let lease = state.browser.embedded.unbind_tab(&tab);
    detach_all(&state, lease).await;
    StatusCode::NO_CONTENT.into_response()
}

/// `GET /browser/embedded/tabs`.
pub async fn get_tabs(State(state): State<AppState>) -> Response {
    if !state.browser.enabled {
        return pillar_off();
    }
    sweep(&state).await;
    Json(json!({ "tabs": state.browser.embedded.tab_views(None) })).into_response()
}

/// `POST /browser/embedded/tabs/{tab}/pause` (Retomar). The tab is marked human before the sidecar is
/// told to detach, so a command racing the detach is refused.
pub async fn post_pause(State(state): State<AppState>, UrlPath(tab): UrlPath<String>) -> Response {
    if !state.browser.enabled {
        return pillar_off();
    }
    match state.browser.embedded.pause_tab(&tab) {
        Ok(lease) => {
            detach_all(&state, lease).await;
            Json(json!({ "tab": tab, "state": "human" })).into_response()
        }
        Err(error) => tab_error(error),
    }
}

/// `POST /browser/embedded/tabs/{tab}/resume` (Devolver).
pub async fn post_resume(State(state): State<AppState>, UrlPath(tab): UrlPath<String>) -> Response {
    if !state.browser.enabled {
        return pillar_off();
    }
    match state.browser.embedded.resume_tab(&tab) {
        Ok(()) => Json(json!({ "tab": tab, "state": "idle" })).into_response(),
        Err(error) => tab_error(error),
    }
}

#[derive(Debug, Default, Deserialize)]
pub struct ApprovalsQuery {
    /// Comma-separated tab names the shell shows on screen right now.
    #[serde(default)]
    pub visible: String,
}

/// `GET /browser/embedded/approvals?visible=<tab>,<tab>` — the cross-site navigations waiting for the
/// owner, `{approvals: [{id, tab, conversation_id, tree_id, site, url, expires_in_secs}]}`. The
/// `visible` list is the shell's "on screen" report: a tab named in a poll within the last 10 s is
/// visible, so its navigations wait here for the owner; any other tab sends them to the decision inbox.
pub async fn get_approvals(
    State(state): State<AppState>,
    Query(query): Query<ApprovalsQuery>,
) -> Response {
    if !state.browser.enabled {
        return pillar_off();
    }
    let visible: Vec<String> = query
        .visible
        .split(',')
        .map(str::trim)
        .filter(|tab| valid_tab(tab))
        .map(str::to_owned)
        .collect();
    state.browser.embedded.watch_tabs(&visible);
    Json(json!({ "approvals": state.browser.embedded.approval_views() })).into_response()
}

#[derive(Debug, Deserialize)]
pub struct ApprovalAnswer {
    pub allow: bool,
}

/// `POST /browser/embedded/approvals/{id}` — body `{allow: bool}` (`[Permitir <site>]` / `[Recusar]`).
/// 204; 404 when the approval is unknown, answered already or past its two minutes.
pub async fn post_approval(
    State(state): State<AppState>,
    UrlPath(id): UrlPath<String>,
    Json(body): Json<ApprovalAnswer>,
) -> Response {
    if !state.browser.enabled {
        return pillar_off();
    }
    if state.browser.embedded.answer_approval(&id, body.allow) {
        StatusCode::NO_CONTENT.into_response()
    } else {
        (
            StatusCode::NOT_FOUND,
            Json(json!({ "error": "approval_gone" })),
        )
            .into_response()
    }
}

#[derive(Debug, Deserialize)]
pub struct BindableQuery {
    #[serde(default)]
    pub project: Option<String>,
}

fn same_folder_tree(cwd: &str, root: &str) -> bool {
    let norm = |path: &str| path.replace('\\', "/").trim_end_matches('/').to_lowercase();
    let (cwd, root) = (norm(cwd), norm(root));
    !root.is_empty() && (cwd == root || cwd.starts_with(&format!("{root}/")))
}

fn short(text: &str, max: usize) -> String {
    let line = text.lines().next().unwrap_or("").trim();
    if line.chars().count() <= max {
        return line.to_owned();
    }
    let cut: String = line.chars().take(max.saturating_sub(1)).collect();
    format!("{cut}…")
}

/// The conversations and trees a tab of `project` may be bound to.
pub async fn bindable(pool: &SqlitePool, project: Option<&str>) -> serde_json::Value {
    let root = match project {
        None => None,
        Some(project) => crate::governance::autopilot::root_of(pool, project)
            .await
            .ok()
            .flatten(),
    };
    let chats = crate::chats::list(pool).await.unwrap_or_default();
    let conversations: Vec<serde_json::Value> = chats
        .into_iter()
        .filter(|chat| match (project, &root) {
            (None, _) => true,
            (Some(_), Some(root)) => chat
                .cwd
                .as_deref()
                .is_some_and(|cwd| same_folder_tree(cwd, root)),
            (Some(_), None) => false,
        })
        .map(|chat| {
            let title = chat
                .title
                .as_deref()
                .filter(|title| !title.trim().is_empty())
                .map(|title| short(title, 80))
                .or_else(|| chat.first_message.as_deref().map(|text| short(text, 80)))
                .unwrap_or_default();
            json!({ "id": chat.chat_id, "title": title })
        })
        .collect();
    // `IS` matches NULL against NULL, so one statement serves both scopes.
    let rows: Vec<(String, String, String)> = sqlx::query_as(
        "SELECT id, goal, state FROM tree_jobs
          WHERE state != 'finished' AND project_id IS ? ORDER BY created_at DESC",
    )
    .bind(project)
    .fetch_all(pool)
    .await
    .unwrap_or_default();
    let trees: Vec<serde_json::Value> = rows
        .into_iter()
        .map(|(id, goal, state)| json!({ "id": id, "title": short(&goal, 80), "state": state }))
        .collect();
    json!({ "conversations": conversations, "trees": trees })
}

/// `GET /browser/embedded/bindable`.
pub async fn get_bindable(
    State(state): State<AppState>,
    Query(query): Query<BindableQuery>,
) -> Response {
    if !state.browser.enabled {
        return pillar_off();
    }
    let project = query.project.filter(|project| !project.is_empty());
    Json(bindable(&state.pool, project.as_deref()).await).into_response()
}

#[derive(Debug, Deserialize)]
pub struct NewConversationBody {
    #[serde(default)]
    pub project: Option<String>,
    pub target_id: String,
    #[serde(default)]
    pub url: String,
}

/// `POST /browser/embedded/tabs/{tab}/conversation` — create a conversation and bind the tab to it.
pub async fn post_new_conversation(
    State(state): State<AppState>,
    UrlPath(tab): UrlPath<String>,
    Json(body): Json<NewConversationBody>,
) -> Response {
    if !state.browser.enabled {
        return pillar_off();
    }
    if !valid_tab(&tab) {
        return tab_error(TabError::BadTab);
    }
    if let Err(response) = target_ok(&body.target_id, &body.url) {
        return *response;
    }
    let project = body.project.filter(|project| !project.is_empty());
    let created = crate::chats::create_on(
        &state.pool,
        crate::chats::Brain::Cloud,
        None,
        crate::chats::PermissionMode::Auto,
    )
    .await;
    let chat_id = match created {
        Ok(id) => id,
        Err(error) => {
            tracing::warn!(%error, "could not create a conversation for an owner tab");
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({ "error": "could not create the conversation" })),
            )
                .into_response();
        }
    };
    if let Some(project) = project.as_deref()
        && let Ok(Some(root)) = crate::governance::autopilot::root_of(&state.pool, project).await
        && Path::new(&root).is_dir()
    {
        let _ = crate::chats::set_cwd(&state.pool, &chat_id, &root).await;
    }
    let host = super::owner_tabs::host_of(&body.url);
    let host = if host.is_empty() { tab.clone() } else { host };
    let _ = crate::chats::rename(&state.pool, &chat_id, Some(&format!("Browser · {host}"))).await;
    let response = bind_to(
        &state,
        &tab,
        project.as_deref(),
        Holder::Chat(chat_id.clone()),
        &body.target_id,
        &body.url,
    )
    .await;
    if response.status() != StatusCode::OK {
        return response;
    }
    Json(json!({ "conversation_id": chat_id, "tab": tab })).into_response()
}

#[cfg(test)]
#[path = "owner_tabs_routes_verb_tests.rs"]
pub(in crate::browser) mod verb_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::Value;

    async fn exec(pool: &SqlitePool, sql: &'static str, binds: &[&str]) {
        let mut query = sqlx::query(sql);
        for value in binds {
            query = query.bind((*value).to_owned());
        }
        query.execute(pool).await.unwrap();
    }

    async fn seed_tree(
        pool: &SqlitePool,
        tree: &str,
        root: &str,
        state: &str,
        project: Option<&str>,
    ) {
        sqlx::query(
            "INSERT INTO tree_jobs (id, root_node_id, goal, state, manifest, project_id, created_at, updated_at)
             VALUES (?, ?, 'ship it', ?, '{}', ?, '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')",
        )
        .bind(tree)
        .bind(root)
        .bind(state)
        .bind(project)
        .execute(pool)
        .await
        .unwrap();
    }

    async fn seed_node(pool: &SqlitePool, id: &str, root: &str, run: i64) {
        sqlx::query(
            "INSERT INTO work_nodes (id, root_id, depth, kind, title, goal, status, run_id,
                                     created_at, updated_at)
             VALUES (?, ?, 0, 'leaf', 't', 'g', 'running', ?, '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')",
        )
        .bind(id)
        .bind(root)
        .bind(run.to_string())
        .execute(pool)
        .await
        .unwrap();
    }

    async fn seed_run(pool: &SqlitePool, chat: Option<&str>) -> i64 {
        sqlx::query_scalar(
            "INSERT INTO runs (prompt, status, mode, chat_id, created_at)
             VALUES ('p', 'running', 'worktree', ?, '2026-01-01T00:00:00Z') RETURNING id",
        )
        .bind(chat)
        .fetch_one(pool)
        .await
        .unwrap()
    }

    #[tokio::test]
    async fn a_run_resolves_to_its_tree_node_or_its_conversation() {
        let pool = crate::testdb::fresh_pool().await;
        seed_tree(&pool, "tree-1", "root-1", "open", None).await;
        let node_run = seed_run(&pool, None).await;
        seed_node(&pool, "node-1", "root-1", node_run).await;
        let chat_run = seed_run(&pool, Some("chat-1")).await;
        let plain_run = seed_run(&pool, None).await;

        assert_eq!(
            resolve_caller(&pool, node_run).await,
            Some(Caller::Node {
                tree_id: "tree-1".into(),
                node_id: "node-1".into()
            })
        );
        assert_eq!(
            resolve_caller(&pool, chat_run).await,
            Some(Caller::Chat {
                chat_id: "chat-1".into()
            })
        );
        assert_eq!(resolve_caller(&pool, plain_run).await, None);
        assert_eq!(resolve_caller(&pool, 9999).await, None);
    }

    #[tokio::test]
    async fn a_finished_tree_and_an_archived_chat_are_not_alive() {
        let pool = crate::testdb::fresh_pool().await;
        seed_tree(&pool, "open-tree", "r1", "open", None).await;
        seed_tree(&pool, "done-tree", "r2", "finished", None).await;
        let live = crate::chats::create_on(
            &pool,
            crate::chats::Brain::Cloud,
            None,
            crate::chats::PermissionMode::Auto,
        )
        .await
        .unwrap();
        let archived = crate::chats::create_on(
            &pool,
            crate::chats::Brain::Cloud,
            None,
            crate::chats::PermissionMode::Auto,
        )
        .await
        .unwrap();
        exec(
            &pool,
            "UPDATE chats SET archived_at = '2026-01-02T00:00:00Z' WHERE chat_id = ?",
            &[&archived],
        )
        .await;

        assert!(holder_alive(&pool, &Holder::Tree("open-tree".into())).await);
        assert!(!holder_alive(&pool, &Holder::Tree("done-tree".into())).await);
        assert!(!holder_alive(&pool, &Holder::Tree("nope".into())).await);
        assert!(holder_alive(&pool, &Holder::Chat(live)).await);
        assert!(!holder_alive(&pool, &Holder::Chat(archived.clone())).await);
        assert!(matches!(
            holder_bindable(&pool, &Holder::Chat(archived)).await,
            Err(response) if response.status() == StatusCode::CONFLICT
        ));
        assert!(matches!(
            holder_bindable(&pool, &Holder::Tree("done-tree".into())).await,
            Err(response) if response.status() == StatusCode::CONFLICT
        ));
        assert!(matches!(
            holder_bindable(&pool, &Holder::Tree("nope".into())).await,
            Err(response) if response.status() == StatusCode::NOT_FOUND
        ));
        assert!(
            holder_bindable(&pool, &Holder::Tree("open-tree".into()))
                .await
                .is_ok()
        );
    }

    #[tokio::test]
    async fn a_tree_binds_to_its_own_project() {
        let pool = crate::testdb::fresh_pool().await;
        seed_tree(&pool, "t-proj", "r1", "open", Some("proj-a")).await;
        seed_tree(&pool, "t-none", "r2", "open", None).await;

        assert_eq!(
            project_of(&pool, &Holder::Tree("t-proj".into()))
                .await
                .as_deref(),
            Some("proj-a")
        );
        assert_eq!(
            project_of(&pool, &Holder::Tree("t-none".into())).await,
            None
        );
        assert_eq!(
            project_of(&pool, &Holder::Chat("no-such-chat".into())).await,
            None
        );
    }

    #[test]
    fn a_project_tab_binds_only_to_its_own_project() {
        assert!(project_allows(None, Some("proj-a")));
        assert!(project_allows(None, None));
        assert!(project_allows(Some("proj-a"), Some("proj-a")));
        assert!(!project_allows(Some("proj-a"), Some("proj-b")));
        assert!(!project_allows(Some("proj-a"), None));
    }

    #[tokio::test]
    async fn bindable_lists_open_trees_of_the_project_only() {
        let pool = crate::testdb::fresh_pool().await;
        seed_tree(&pool, "t-a", "r1", "open", Some("proj-a")).await;
        seed_tree(&pool, "t-b", "r2", "open", Some("proj-b")).await;
        seed_tree(&pool, "t-done", "r3", "finished", Some("proj-a")).await;
        seed_tree(&pool, "t-none", "r4", "open", None).await;

        let a = bindable(&pool, Some("proj-a")).await;
        let ids: Vec<&str> = a["trees"]
            .as_array()
            .unwrap()
            .iter()
            .map(|tree| tree["id"].as_str().unwrap())
            .collect();
        assert_eq!(ids, ["t-a"]);
        let none = bindable(&pool, None).await;
        assert_eq!(none["trees"][0]["id"], "t-none");
        assert_eq!(none["trees"][0]["title"], "ship it");
    }

    #[test]
    fn a_folder_match_ignores_separators_and_case() {
        assert!(same_folder_tree(r"C:\Projects\App\sub", "c:/projects/app"));
        assert!(same_folder_tree("/work/app", "/work/app/"));
        assert!(!same_folder_tree("/work/app-two", "/work/app"));
        assert!(!same_folder_tree("/work/app", ""));
    }

    #[test]
    fn long_titles_are_cut_to_one_line() {
        assert_eq!(short("first\nsecond", 80), "first");
        assert_eq!(short(&"x".repeat(100), 10).chars().count(), 10);
    }

    #[test]
    fn tab_errors_map_to_their_wire_status() {
        assert_eq!(tab_error(TabError::TabGone).status(), StatusCode::NOT_FOUND);
        assert_eq!(tab_error(TabError::TabBusy).status(), StatusCode::CONFLICT);
        assert_eq!(
            tab_error(TabError::OwnerHasControl).status(),
            StatusCode::OK
        );
        assert_eq!(
            tab_error(TabError::BadTab).status(),
            StatusCode::BAD_REQUEST
        );
    }

    async fn body_of(response: Response) -> Value {
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        serde_json::from_slice(&bytes).unwrap()
    }

    fn bound_registry() -> super::super::embedded::Registry {
        let registry = super::super::embedded::Registry::new();
        registry
            .bind_tab(
                "t1",
                "p",
                Holder::Chat("c1".into()),
                "T1",
                "https://example.com/a",
            )
            .unwrap();
        registry
    }

    #[tokio::test]
    async fn upload_is_refused_at_the_daemon() {
        let body = body_of(upload_refused()).await;
        assert_eq!(body["outcome"], "refused");
        assert_eq!(body["refusal"]["consequence"], "upload_refused");
    }

    fn held(verdict: Verdict, earlier: bool) -> Decided {
        Decided {
            site: "other.org".into(),
            url: "https://user:pw@other.org:8443/a/b?token=secret#frag".into(),
            verdict,
            earlier,
            asked: false,
        }
    }

    fn clicked() -> serde_json::Value {
        json!({
            "outcome": "done",
            "performed": "yes",
            "writes": [{"origin": "https://example.com"}],
            "dialogs": [{"kind": "alert", "answer": "dismissed"}],
            "field_matches": true,
        })
    }

    #[test]
    fn site_pending_keeps_what_the_act_did() {
        let mut value = clicked();
        owner_verdicts::apply(
            &mut value,
            &[held(Verdict::hidden(Some("d-1".into())), false)],
            true,
        );
        assert_eq!(value["outcome"], "refused");
        assert_eq!(value["refusal"]["consequence"], "site_pending");
        assert_eq!(value["refusal"]["next"], "none");
        assert_eq!(value["refusal"]["site"], "other.org");
        assert_eq!(value["refusal"]["decision_id"], "d-1");
        assert_eq!(value["performed"], "yes");
        assert_eq!(value["writes"], clicked()["writes"]);
        assert_eq!(value["dialogs"], clicked()["dialogs"]);
        let detail = value["refusal"]["detail"].as_str().unwrap();
        assert!(!detail.to_lowercase().contains("retry"));

        // Another verb keeps its result and only gains the note.
        let mut snapshot = json!({"url": "https://example.com/"});
        owner_verdicts::apply(
            &mut snapshot,
            &[held(Verdict::Pending("d-1".into()), false)],
            false,
        );
        assert!(snapshot.get("outcome").is_none());
        assert_eq!(snapshot["url"], "https://example.com/");
        assert_eq!(snapshot["navigation"]["decision_id"], "d-1");
    }

    #[test]
    fn a_denied_navigation_is_never_done() {
        // The owner says no, no decision can be opened, the approval arrives too late.
        for verdict in [
            Verdict::answered(false, true),
            Verdict::hidden(None),
            Verdict::answered(true, false),
            Verdict::Denied,
        ] {
            let mut value = clicked();
            owner_verdicts::apply(&mut value, &[held(verdict, false)], true);
            assert_eq!(value["outcome"], "refused");
            assert_eq!(value["refusal"]["consequence"], "site_denied");
            assert_eq!(value["refusal"]["next"], "none");
            assert_eq!(value["performed"], "yes");
            assert_eq!(value["writes"], clicked()["writes"]);
            assert!(value.get("field_matches").is_none());
        }

        // A deadline refusal gives way to the denial.
        let mut value = json!({"outcome": "refused", "refusal": {"consequence": "act-timeout"}});
        owner_verdicts::apply(&mut value, &[held(Verdict::Denied, false)], true);
        assert_eq!(value["refusal"]["consequence"], "site_denied");

        let mut value = clicked();
        owner_verdicts::apply(&mut value, &[held(Verdict::Allowed, false)], true);
        assert_eq!(value, clicked());
    }

    #[test]
    fn an_earlier_navigation_is_not_this_acts() {
        for (verdict, consequence) in [
            (Verdict::Denied, "site_denied"),
            (Verdict::Pending("d-1".into()), "site_pending"),
        ] {
            let mut value = clicked();
            owner_verdicts::apply(&mut value, &[held(verdict, true)], true);
            assert_eq!(value["outcome"], "done");
            assert!(value.get("refusal").is_none());
            assert_eq!(
                value["stopped"],
                json!([{
                    "consequence": consequence,
                    "url": "https://other.org:8443/a/b",
                    "attribution": "previous-act",
                }])
            );
        }
    }

    #[test]
    fn only_a_yes_in_the_inbox_allows_the_site() {
        for yes in ["permitir", "Permitir", " sim", "allow", "yes please", "ok"] {
            assert!(answer_allows(yes), "{yes}");
        }
        for no in ["", "recusar", "no", "deny", "talvez"] {
            assert!(!answer_allows(no), "{no}");
        }
    }

    #[tokio::test]
    async fn a_hidden_tab_opens_one_inbox_decision_per_site() {
        let pool = crate::testdb::fresh_pool().await;
        let registry = bound_registry();
        let holder = Holder::Chat("c1".into());
        let id = open_site_decision(&pool, &registry, "t1", &holder, "other.org")
            .await
            .unwrap();
        let again = open_site_decision(&pool, &registry, "t1", &holder, "other.org")
            .await
            .unwrap();
        assert_eq!(id, again);

        let rows: Vec<(String, Option<String>, String, String)> =
            sqlx::query_as("SELECT id, tree_id, origin, status FROM decisions")
                .fetch_all(&pool)
                .await
                .unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].0, id);
        assert!(rows[0].1.is_none());
        assert_eq!(rows[0].2, ORIGIN_BROWSER);
        assert_eq!(rows[0].3, "open");
        let question: String = sqlx::query_scalar("SELECT question FROM decisions WHERE id = ?")
            .bind(&id)
            .fetch_one(&pool)
            .await
            .unwrap();
        assert!(question.contains("other.org") && question.contains("t1"));
        assert_eq!(registry.pending_site("t1", "other.org"), Some(id));
    }

    #[tokio::test]
    async fn an_open_question_changes_nothing_and_a_yes_authorizes_the_site() {
        let pool = crate::testdb::fresh_pool().await;
        let registry = bound_registry();
        let holder = Holder::Chat("c1".into());
        let id = open_site_decision(&pool, &registry, "t1", &holder, "other.org")
            .await
            .unwrap();

        // Unanswered: still pending, still refused.
        assert!(!settle_decisions(&pool, &registry, "t1").await);
        assert_eq!(registry.pending_site("t1", "other.org"), Some(id.clone()));
        assert!(registry.authorized_sites("t1").is_empty());

        sqlx::query("UPDATE decisions SET status = 'answered', answer = 'permitir' WHERE id = ?")
            .bind(&id)
            .execute(&pool)
            .await
            .unwrap();
        assert!(settle_decisions(&pool, &registry, "t1").await);
        assert!(registry.pending_site("t1", "other.org").is_none());
        assert_eq!(registry.authorized_sites("t1"), vec!["other.org"]);
    }

    #[tokio::test]
    async fn a_refusal_or_a_vanished_row_ends_the_question_without_the_site() {
        let pool = crate::testdb::fresh_pool().await;
        let registry = bound_registry();
        let holder = Holder::Chat("c1".into());
        let id = open_site_decision(&pool, &registry, "t1", &holder, "other.org")
            .await
            .unwrap();
        sqlx::query("UPDATE decisions SET status = 'answered', answer = 'recusar' WHERE id = ?")
            .bind(&id)
            .execute(&pool)
            .await
            .unwrap();
        assert!(!settle_decisions(&pool, &registry, "t1").await);
        assert!(registry.pending_site("t1", "other.org").is_none());
        assert!(registry.authorized_sites("t1").is_empty());

        // A retry opens a fresh question; deleting its row also ends it.
        let second = open_site_decision(&pool, &registry, "t1", &holder, "other.org")
            .await
            .unwrap();
        sqlx::query("DELETE FROM decisions WHERE id = ?")
            .bind(&second)
            .execute(&pool)
            .await
            .unwrap();
        assert!(!settle_decisions(&pool, &registry, "t1").await);
        assert!(registry.pending_site("t1", "other.org").is_none());
    }
}
