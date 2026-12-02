//! Query shapes, resolvers and refusals shared by more than one route family.

use super::*;

#[derive(Serialize)]
pub(super) struct Home {
    /// Where NucleOS itself lives: the folder the daemon was started from. `None` when the
    /// working directory was unreadable, never a guess.
    pub(super) root: Option<String>,
}

#[derive(Deserialize)]
pub(super) struct ProjectQuery {
    pub(super) project_id: String,
}

/// A read of a project, optionally as one run sees it: with `run`, every reader answers from that
/// run's worktree, not from the trunk.
#[derive(Deserialize)]
pub(super) struct ReadQuery {
    pub(super) path: Option<String>,
    pub(super) run: Option<i64>,
}

/// Reads an absent list, a `null` list and an empty list as the same thing: nothing.
///
/// `#[serde(default)]` alone covers only the absent case, and Go's `encoding/json` writes a nil
/// slice as `null` rather than omitting it.
pub(super) fn absent_or_null_is_empty<'de, D, T>(deserializer: D) -> Result<Vec<T>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Deserialize<'de>,
{
    Ok(Option::<Vec<T>>::deserialize(deserializer)?.unwrap_or_default())
}

/// PURE: builds a `Content-Disposition` for a filename chosen by a stranger.
///
/// Always `attachment`, never `inline`: the bytes came from outside. The name goes out as an ASCII
/// form and an RFC 6266 `filename*` form, both built from `safe_filename`'s output, so a carriage
/// return cannot end this header and begin one of the sender's choosing.
pub(super) fn content_disposition(filename: &str) -> String {
    let safe = crate::integrations::email::safe_filename(filename);
    // Anything outside a plain set becomes an underscore rather than being escaped; the faithful
    // name travels in `filename*`.
    let ascii: String = safe
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-') {
                c
            } else {
                '_'
            }
        })
        .collect();
    let mut encoded = String::with_capacity(safe.len());
    for byte in safe.as_bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-' | b'~') {
            encoded.push(*byte as char);
        } else {
            encoded.push_str(&format!("%{byte:02X}"));
        }
    }
    format!("attachment; filename=\"{ascii}\"; filename*=UTF-8''{encoded}")
}

/// Turns a folder refusal into a status. `Escapes` and `Unsafe` are both 400, so the response does
/// not reveal which rule of the guard caught the request. The 409s are told apart by the route the
/// caller asked.
pub(super) fn folder_status(error: crate::files::PathError) -> StatusCode {
    use crate::files::PathError;
    match error {
        PathError::Escapes | PathError::Unsafe => StatusCode::BAD_REQUEST,
        PathError::NotFound => StatusCode::NOT_FOUND,
        PathError::NotADirectory | PathError::NotEmpty | PathError::Exists => StatusCode::CONFLICT,
        PathError::Io(_) => StatusCode::INTERNAL_SERVER_ERROR,
    }
}

#[derive(serde::Serialize)]
pub(super) struct SavedFile {
    /// The name it was actually stored under, which can differ from the one it arrived with
    /// (made safe, or renamed on collision).
    pub(super) filename: String,
    pub(super) folder: String,
}

pub(super) fn inspect_status(error: inspect::InspectError) -> StatusCode {
    match error {
        inspect::InspectError::NotFound => StatusCode::NOT_FOUND,
        inspect::InspectError::UnsafePath => StatusCode::BAD_REQUEST,
        // The only one the caller cannot diagnose from the status, so the only one logged.
        inspect::InspectError::Io(error) => {
            tracing::warn!(%error, "project inspection failed");
            StatusCode::INTERNAL_SERVER_ERROR
        }
    }
}

/// Where a read of this project should happen: the project itself, or one run's worktree.
///
/// Without `run` readers answer from the project root; with it, from that run's checkout.
///
/// **The `project_id` in the lookup is the security guard.** The daemon holds worktrees for every
/// project in one table, so the row must match the project being asked, not merely exist. A
/// released worktree (`removed_at` set) is refused too: a stale path could hold anything.
pub(super) async fn resolve_read_root(
    state: &AppState,
    id: &str,
    run: Option<i64>,
) -> Result<PathBuf, StatusCode> {
    let Some(run) = run else {
        return resolve_project_root(state, id).await;
    };
    let path: Option<String> = sqlx::query_scalar(
        "SELECT path FROM worktrees \
          WHERE owner_kind = 'run' AND owner_id = ? AND project_id = ? AND removed_at IS NULL",
    )
    .bind(run)
    .bind(id)
    .fetch_optional(&state.pool)
    .await
    .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;

    path.map(PathBuf::from).ok_or(StatusCode::NOT_FOUND)
}

pub(super) async fn resolve_project_root(
    state: &AppState,
    id: &str,
) -> Result<PathBuf, StatusCode> {
    match inspect::project_root(&state.pool, id).await {
        Ok(Some(root)) => Ok(PathBuf::from(root)),
        Ok(None) => Err(StatusCode::NOT_FOUND),
        Err(_) => Err(StatusCode::INTERNAL_SERVER_ERROR),
    }
}

/* --------------------------------------------------- this machine's settings -- */

/// The root every row in [`crate::machine_config`] is relative to, or a refusal when startup could
/// not name one. See [`crate::state::AppState::machine_config_root`].
pub(super) fn machine_config_root(
    state: &AppState,
) -> Result<std::path::PathBuf, (StatusCode, Json<serde_json::Value>)> {
    state
        .machine_config_root
        .clone()
        .ok_or_else(|| refusal(StatusCode::INTERNAL_SERVER_ERROR, "no_machine_root"))
}

/// This project's state directory, `~/.nucleos/projects/<id>/`, or the refusal saying why there is
/// none.
///
/// `no_machine_root` means no home directory; `bad_project_id` means an id that cannot name a
/// directory without meaning another one (`project::state::valid_id`).
pub(super) fn project_state_dir(
    state: &AppState,
    id: &str,
) -> Result<PathBuf, (StatusCode, Json<serde_json::Value>)> {
    let root = machine_config_root(state)?;
    crate::project::state::dir(&root, id)
        .ok_or_else(|| refusal(StatusCode::UNPROCESSABLE_ENTITY, "bad_project_id"))
}

/// The fence in force in one project, read off the disk on the thread pool.
///
/// `spawn_blocking`, because assembling it does filesystem work. A machine with no home directory,
/// or a project with no stored pins, has an empty library, not a failure: the núcleo's own rows
/// still stand, so the write boundary never disappears.
pub(super) async fn claims_for_project(
    state: &AppState,
    id: &str,
    root: PathBuf,
) -> Result<Vec<crate::ownership::Claim>, StatusCode> {
    let library = state.workflow_library.clone();
    let project_id = id.to_string();
    tokio::task::spawn_blocking(move || match library {
        Some(library) => crate::ownership::claims_for(&root, &project_id, &library),
        None => crate::ownership::CLAIMS.to_vec(),
    })
    .await
    .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)
}

/// A refusal with its reason beside its name — the shape a refusal with a reason uses.
pub(super) fn refusal_with_detail(
    status: StatusCode,
    name: &'static str,
    detail: String,
) -> (StatusCode, Json<serde_json::Value>) {
    (
        status,
        Json(serde_json::json!({ "refusal": name, "detail": detail })),
    )
}

/* ------------------------------------------ the reach a project declares -- */

/// The longest prefix, op kind or branch one declaration may carry.
///
/// A route limit because the hook's hot path (`ShellRules`) re-folds every stored prefix on every
/// tool call, and nothing else bounds what one POST can put there. Real prefixes are tens of
/// characters.
pub(super) const MAX_DECLARATION_LEN: usize = 512;

/// Refuses a project this daemon has never heard of, without requiring it to be switched ON.
///
/// Deliberately not `resolve_project_root`: that reads `autopilot_state.project_root`, which is
/// `NULL` for `Mode::Off`, so it would 404 a paused project. This only asks whether a row exists,
/// and still refuses a mistyped id so a declaration is never confirmed for a project that is not
/// there.
pub(super) async fn project_is_on_the_roster(
    state: &AppState,
    id: &str,
) -> Result<(), (StatusCode, Json<serde_json::Value>)> {
    let known: Option<i64> =
        sqlx::query_scalar("SELECT 1 FROM autopilot_state WHERE project_id = ?")
            .bind(id)
            .fetch_optional(&state.pool)
            .await
            .map_err(|error| {
                tracing::warn!(%error, project_id = %id, "checking the roster failed");
                refusal(StatusCode::INTERNAL_SERVER_ERROR, "internal")
            })?;
    if known.is_none() {
        return Err((
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({
                "refusal": "no_such_project",
                "detail": format!("this daemon has no project called `{id}`"),
            })),
        ));
    }
    Ok(())
}

/// The emergency stop, asked only of the declarations that WIDEN.
///
/// Unlike `post_project_command`, these rows are read by `hooks.rs` per decision with no
/// `kill_switch_engaged` check, and the stop cancels nothing already running, so an `allow` declared
/// with the stop engaged would still bind the next tool call of every in-flight run.
///
/// **Only widenings are gated.** A `deny` and all DELETEs stay open with the stop engaged, because
/// narrowing autonomy must never be blocked (as in `hooks::downgrade_if_unreadable`).
/// `POST /land-targets` is not gated: a target binds nothing until a landing, which goes through the
/// queue the stop already governs.
///
/// Both switches and `unwrap_or(true)`, as in `post_project_command_run`: a stop nobody can read is
/// a stop.
pub(super) async fn declaration_halted(
    state: &AppState,
    id: &str,
) -> Result<(), (StatusCode, Json<serde_json::Value>)> {
    let halted = crate::governance::autopilot::kill_switch_engaged(&state.pool)
        .await
        .unwrap_or(true)
        || crate::governance::autopilot::scoped_kill_engaged(&state.pool, "project", id)
            .await
            .unwrap_or(true);
    if halted {
        return Err(refusal(StatusCode::LOCKED, "kill_switch"));
    }
    Ok(())
}

/// Refuses a declared value longer than anything a real one is, naming the length.
pub(super) fn within_length(
    what: &'static str,
    value: &str,
) -> Result<(), (StatusCode, Json<serde_json::Value>)> {
    if value.len() > MAX_DECLARATION_LEN {
        return Err((
            StatusCode::UNPROCESSABLE_ENTITY,
            Json(serde_json::json!({
                "refusal": "too_long",
                "detail": format!(
                    "this {what} is {} bytes; the most one may carry is {MAX_DECLARATION_LEN}",
                    value.len()
                ),
            })),
        ));
    }
    Ok(())
}

/// How long the three git reads get, together.
///
/// Short on purpose: a person waits on a wizard, and a `.git` on a disconnected network share would
/// otherwise hold the request open. Missing git facts degrade to `None` ("not read", not "no
/// remote"). `get_project_github_repo` shares it.
pub(super) const DETECT_GIT_BUDGET: std::time::Duration = std::time::Duration::from_secs(10);

/// The git config write that records the integration branch gets its own budget, not what is left
/// of `DETECT_GIT_BUDGET` after the DB read; the read of the current value is short.
pub(super) const INTEGRATION_CONFIG_WRITE_BUDGET: std::time::Duration =
    std::time::Duration::from_secs(10);
pub(super) const INTEGRATION_CONFIG_READ_BUDGET: std::time::Duration =
    std::time::Duration::from_secs(5);

/// A switched-off pillar and an absent `gh` are 503 (the machine cannot serve the request); a
/// missing token is 403; a timeout is 504.
pub(super) fn github_failure_status(failure: &crate::integrations::github::Failure) -> StatusCode {
    match failure {
        crate::integrations::github::Failure::NotConfigured
        | crate::integrations::github::Failure::MissingCli => StatusCode::SERVICE_UNAVAILABLE,
        crate::integrations::github::Failure::MissingToken => StatusCode::FORBIDDEN,
        crate::integrations::github::Failure::TimedOut => StatusCode::GATEWAY_TIMEOUT,
        crate::integrations::github::Failure::Unknown(_) => StatusCode::INTERNAL_SERVER_ERROR,
    }
}

/// The longest query the name completion will act on.
///
/// Not a safety limit: past this, the input is not somebody typing a filename.
pub(super) const MENTION_QUERY_LIMIT: usize = 100;

#[derive(serde::Deserialize)]
pub(super) struct MentionQuery {
    /// What has been typed after the `@`. Absent or empty asks for the top level.
    #[serde(default)]
    pub(super) q: String,
}

pub(super) fn chars(text: &str) -> Vec<char> {
    text.chars().collect()
}

/// The `models` document from the settings snapshot, read per request so a written choice is live
/// without a restart. Unreadable or absent answers the defaults.
pub(super) fn models_config() -> crate::config::ModelsConfig {
    crate::config::models_config_now()
}

/// How long the `/api/tags` menu probe waits, and no more.
///
/// Not `runner::OLLAMA_EXCHANGE_TIMEOUT`, which is sized for a cold model load. Menus open often, so
/// a wedged Ollama must cost a brief pause and then the catalogue menu, never a hung window.
pub(super) const OLLAMA_TAGS_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(2);

/// The one shared client every `/api/tags` probe goes through, built once: a client per request
/// would rebuild a connection pool and TLS backend each time.
pub(super) static OLLAMA_TAGS_CLIENT: std::sync::OnceLock<reqwest::Client> =
    std::sync::OnceLock::new();

/// Builds `OLLAMA_TAGS_CLIENT` on first use and returns the same client afterwards.
pub(super) fn ollama_tags_client() -> &'static reqwest::Client {
    OLLAMA_TAGS_CLIENT.get_or_init(|| {
        reqwest::Client::builder()
            .timeout(OLLAMA_TAGS_TIMEOUT)
            .build()
            .expect("HTTP client for the /api/tags probe (check TLS and proxy environment)")
    })
}

/// The menu both the picker and the door work from: the configured catalogue, merged with what
/// this machine actually has pulled.
///
/// The one place `models_config()` and `installed_local_models` are joined, so `chosen_brain` and
/// `get_assistant_models` cannot drift apart. Read on every call, not cached in `AppState`.
///
/// Any Ollama trouble (unreachable, non-2xx, unreadable body) yields `catalogue()`'s own menu, and
/// `OLLAMA_TAGS_TIMEOUT` bounds the wait.
pub(super) async fn menu(
    asking: Asking,
) -> (
    crate::config::ModelsConfig,
    Vec<crate::config::AssistantChoice>,
) {
    let config = models_config();
    // `/api/tags` is served only by Ollama. On any other engine (or a refused one, whose local rows
    // `catalogue_scoped` drops) the probe would be wasted, so the list is empty.
    let installed = if matches!(
        config.local_engine(),
        Ok(crate::config::ResolvedLocalEngine {
            engine: crate::config::LocalEngine::Ollama,
            ..
        })
    ) {
        crate::capabilities::installed_local_models(
            ollama_tags_client(),
            crate::execution::runner::OLLAMA_BASE_URL,
        )
        .await
    } else {
        Vec::new()
    };
    let choices = match asking {
        Asking::Daemon => config.catalogue_with_installed(&installed),
        Asking::Chat => config.catalogue_for_chat(&installed),
    };
    (config, choices)
}

/// Why `chosen_brain` could not hand back a route the caller may actually use.
pub(super) enum BrainRefusal {
    /// No catalogue entry — the current `menu()`, installed models included — names this id.
    UnknownModel,
    /// The id names a real choice this machine cannot serve; carries `Assistants::can_serve`'s
    /// reason verbatim into the refusal body.
    CannotServe(String),
}

/// The caller whose available models are being selected.
#[derive(Clone, Copy, Debug)]
pub(super) enum Asking {
    /// The daemon's project-independent model menu.
    Daemon,
    /// A chat menu: any chat, rooted or not, may use either CLI.
    Chat,
}

/// Whether the asker may use either CLI: `None` for the daemon's own menu, which follows the
/// active runner.
pub(super) fn rooted_of(asking: Asking) -> Option<bool> {
    match asking {
        Asking::Daemon => None,
        Asking::Chat => Some(true),
    }
}

/// Which route a choice id names and can actually run, or a refusal.
///
/// Shares `menu()` with `get_assistant_models`, so the menu the picker is served and the one the
/// door validates against are the same read.
///
/// Checks the cheap, file-only `catalogue()` first and only calls `menu()` (with the Ollama probe)
/// when the id is not there. This is safe because `catalogue_with_installed` always returns a
/// superset of `catalogue()`. Do not drop this fast path or flip the order: it keeps the Ollama
/// probe off every chat creation and patch, cloud models included.
///
/// Once the id resolves, `state.assistants.can_serve` is asked; only `Refusal::CannotServe` is
/// surfaced. The other variants answer whether the route is configured at all, which is `serves`'s
/// question at turn time, and a double such as `assistants::NoAssistants` may return them, which
/// must not refuse every cloud pick.
pub(super) async fn chosen_brain(
    state: &AppState,
    id: &str,
    asking: Asking,
) -> Result<crate::chats::Brain, BrainRefusal> {
    chosen_brain_in(state, &models_config(), id, asking).await
}

/// Resolves a model choice for one caller using a supplied model configuration.
pub(super) async fn chosen_brain_in(
    state: &AppState,
    config: &crate::config::ModelsConfig,
    id: &str,
    asking: Asking,
) -> Result<crate::chats::Brain, BrainRefusal> {
    let cheap_choices = match asking {
        Asking::Daemon => config.catalogue(),
        Asking::Chat => config.catalogue_for_chat(&[]),
    };
    let brain = if let Some(choice) = cheap_choices.into_iter().find(|choice| choice.id == id) {
        crate::chats::Brain::from_wire(&choice.brain)
    } else if crate::models::model_catalog::cached_or_fallback()
        .iter()
        .any(|found| {
            found.id == id
                && crate::models::model_catalog::admits(
                    config.active_runner(),
                    rooted_of(asking),
                    found.runner,
                )
        })
    {
        // A model the vendor lists (or the built-in catalogue names) that no config row does.
        // Looked up without the network, like the cheap catalogue above.
        crate::chats::Brain::Cloud
    } else {
        let (_, choices) = menu(asking).await;
        choices
            .into_iter()
            .find(|choice| choice.id == id)
            .map(|choice| crate::chats::Brain::from_wire(&choice.brain))
            .ok_or(BrainRefusal::UnknownModel)?
    };

    if let Err(crate::assistants::Refusal::CannotServe(reason)) =
        state.assistants.can_serve(brain, id).await
    {
        return Err(BrainRefusal::CannotServe(reason));
    }

    Ok(brain)
}

/// Tells an absent field from one explicitly sent as `null`.
///
/// `Option<Option<T>>` alone does not: serde maps a JSON `null` onto the outer option, so
/// `{"model": null}` and `{}` both arrive as `None`. Wrapping the inner option in `Some` makes
/// `null` come back `Some(None)`, while an absent field never calls this and falls to `Default`.
pub(super) fn sent_even_if_null<'de, T, D>(deserializer: D) -> Result<Option<Option<T>>, D::Error>
where
    T: serde::Deserialize<'de>,
    D: serde::Deserializer<'de>,
{
    <Option<T> as serde::Deserialize>::deserialize(deserializer).map(Some)
}

/// The scope a refinement approval asked for, or `None` when `raw` names none a refinement can
/// live in (`machine`, `job:7`, a missing id, no colon at all).
pub(super) fn refinement_target(raw: &str) -> Option<crate::knowledge::Scope> {
    let (kind, id) = raw.split_once(':')?;
    if id.is_empty() {
        return None;
    }
    match kind {
        "area" => Some(crate::knowledge::Scope::Area(id.to_owned())),
        "project" => Some(crate::knowledge::Scope::Project(id.to_owned())),
        "team" => Some(crate::knowledge::Scope::Team(id.to_owned())),
        "agent" => Some(crate::knowledge::Scope::Agent(id.to_owned())),
        _ => None,
    }
}
