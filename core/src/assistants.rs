//! The assistant factory: given a route (`chats::Brain`) and an optional pinned model, produces
//! the `LocalAssistant` that answers a turn.
//!
//! `assistant_for` reads the chat's pinned model (`chats::Answering::model`) per call; nothing here
//! is a singleton.
//!
//! `assistant_for` is SYNC and does no network work of its own: startup has already probed what a
//! model can do (`capabilities.rs`), so this module only assembles what that probe already found —
//! a network call per turn is exactly what the capability cache upstream exists to prevent. Which
//! model actually answers — the turn's pin, or the route's configured default — is the separate
//! PURE function `resolve_model`, testable with no pool, no client and no runtime.
//!
//! `ConfiguredAssistants` holds ONE `reqwest::Client` per route and hands a clone to every
//! assistant it builds for that route, rather than building a client per turn — a constructor
//! invariant, not something a test compares (two `reqwest::Client`s do not compare for equality).
//!
//! `AppState.assistants` is `Arc<dyn Assistants>`; `main.rs` builds the one `ConfiguredAssistants`
//! at startup. The trait is reached from the send path in `assistant.rs`, from `council.rs` (a
//! seat's local availability), from `team.rs` (a local member's availability), and from `http.rs`
//! (`get_local_model`, `post_chat_title`).

/// The sentence `Refusal::HostedModelNamedButNoKey` renders as.
///
/// A named constant for the reason `assistant::NO_LOCAL_MODEL` and `assistant::NO_HOSTED_MODEL`
/// are named ones: `http.rs` turns each into a status and a slug a caller can act on, and a
/// refusal recognised by a fragment of its wording stops being recognised when the sentence
/// changes. It lives HERE because the fact it reports is the factory's — `assistant.rs` never
/// reads a key.
pub const HOSTED_KEY_MISSING: &str =
    "an OpenRouter key is required before the hosted assistant can answer";

/// The sentence `Refusal::GeminiKeyMissing` renders as. It names Gemini on purpose: the OpenRouter
/// sentence above would send the operator to the wrong key.
pub const GEMINI_KEY_MISSING: &str = "a Gemini API key is required before a gemini-api model can answer; a key stored while the \
     daemon runs needs a daemon restart";

/// Whether `model` is a `gemini-api/` pick. The provider of a hosted chat is read from the id
/// prefix and never from a stored brain value (the stored brain stays `openrouter`).
fn is_gemini_pick(model: Option<&str>) -> bool {
    model.is_some_and(|id| {
        id.strip_prefix(crate::engines::GEMINI_API)
            .is_some_and(|rest| rest.starts_with('/'))
    })
}

/// Why a route could not produce an assistant for a turn.
///
/// `RouteNotConfigured` renders as the exact sentence `http.rs` compares with `==`
/// (`assistant::NO_LOCAL_MODEL`, `assistant::NO_HOSTED_MODEL`) — see `message`, below. The variant
/// itself carries no route: `resolve_model` builds it before it knows which route asked, so
/// rendering takes the route as an argument instead of the variant carrying one.
///
/// `HostedModelNamedButNoKey` is deliberately its own variant and not folded into
/// `RouteNotConfigured`: an operator who has named a hosted model but not yet stored a key is
/// half-way through setup, and a message that says "no model configured" tells them the opposite
/// of what is actually missing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Refusal {
    /// This route's config key (`config::ModelsConfig::local_assistant_model` /
    /// `hosted_assistant_model`) is absent — the route-off refusal. A pinned model never overrides
    /// it: `resolve_model`'s own doc states why the config key is the switch and the pin only
    /// chooses which model runs once the switch is on.
    RouteNotConfigured,
    /// `config::ModelsConfig::hosted_assistant_model` names a model, but no OpenRouter key is
    /// stored in the OS credential manager. Distinct from `RouteNotConfigured` on purpose — see
    /// this type's own doc comment.
    HostedModelNamedButNoKey,
    /// A `gemini-api/` model was picked but no Google key is stored. Its own variant so the
    /// sentence names Gemini; an OpenRouter key never stands in for it.
    GeminiKeyMissing,
    /// `chats::Brain::Cloud` asked this factory for an assistant. `Cloud` is the agent CLI — a
    /// different mechanism entirely (`spawn_assistant_turn`, sessions, a subprocess) — and this
    /// factory never serves it. Wrong door, not misconfiguration.
    NotServedByThisFactory,
    /// `can_serve` found this machine cannot actually run the model asked for — a capability the
    /// role needs (the context window) that the model did not declare. Carries the picker's own
    /// sentence (`capabilities::picker_refusal`), never a second, looser copy of it — see
    /// `can_serve`'s own doc.
    ///
    /// Deliberately its own variant and not folded into `RouteNotConfigured`: that one means the
    /// ROUTE has no model at all, this one means a model was named and this machine cannot run it —
    /// two different problems an operator would act on differently.
    CannotServe(String),
}

impl Refusal {
    /// The sentence this refusal renders as for `brain` — the contract `http.rs` compares against
    /// with `==`. Only `RouteNotConfigured` varies with the route
    /// (`assistant::NO_LOCAL_MODEL` for `Brain::Local`, `assistant::NO_HOSTED_MODEL` for
    /// `Brain::OpenRouter`); the other two variants already know their own wording and ignore the
    /// argument.
    pub fn message(&self, brain: crate::chats::Brain) -> String {
        match self {
            Refusal::RouteNotConfigured => match brain {
                crate::chats::Brain::Local => crate::assistant_types::NO_LOCAL_MODEL,
                crate::chats::Brain::OpenRouter => crate::assistant_types::NO_HOSTED_MODEL,
                // `message` is `pub` on a `pub` enum, so `RouteNotConfigured.message(Brain::Cloud)`
                // is a call anybody can write even though `assistant_for` never reaches here for
                // `Brain::Cloud` (it refuses with `NotServedByThisFactory` first). Returning
                // `NotServedByThisFactory`'s own wording is the honest answer for `Brain::Cloud`
                // whatever the variant, not a placeholder — a panic here would be a panicking chat
                // turn reached by a combination the type system permits.
                crate::chats::Brain::Cloud => {
                    "this route answers through the agent CLI, not this factory"
                }
            }
            .to_string(),
            Refusal::HostedModelNamedButNoKey => HOSTED_KEY_MISSING.to_string(),
            Refusal::GeminiKeyMissing => GEMINI_KEY_MISSING.to_string(),
            Refusal::NotServedByThisFactory => {
                "this route answers through the agent CLI, not this factory".to_string()
            }
            // `CannotServe` carries its own reason — the picker's own sentence
            // (`capabilities::picker_refusal`) — so this is the one arm that reads the variant's
            // field; that is why `message` returns `String`, not `&'static str`.
            Refusal::CannotServe(reason) => reason.clone(),
        }
    }
}

/// PURE: the model that answers this turn — the conversation's pin when it has one, the route's
/// configured default when it does not.
///
/// Refuses `RouteNotConfigured` when both are absent, and ALSO when a
/// pin exists but the route's config key does not: the config key is the switch, the pin only
/// chooses which model runs once the switch is on. The opposite would let an old `chats` row turn
/// on a route nobody asked for, by naming a model on it.
pub fn resolve_model(pinned: Option<&str>, configured: Option<&str>) -> Result<String, Refusal> {
    match configured {
        Some(configured) => Ok(pinned.unwrap_or(configured).to_string()),
        None => Err(Refusal::RouteNotConfigured),
    }
}

/// Which `mcp_tools::LocalToolBox` constructor a turn's `Brain` gets: `LocalToolBox::new`
/// (`LOCAL_TOOLS`, unrestricted) for `Brain::Local`, `LocalToolBox::for_hosted` (`HOSTED_TOOLS`,
/// six names) for `Brain::OpenRouter`. `LocalToolBox::with_tools` is private, so this branch is
/// the whole of "the `ToolBox` chosen by the `brain`" — `Brain::Cloud` never reaches here because
/// `assistant_for` refuses it before this runs.
fn toolbox_for(
    brain: crate::chats::Brain,
    base_url: String,
    token: String,
    pool: sqlx::SqlitePool,
) -> Box<dyn crate::models::local_agent::ToolBox> {
    match brain {
        crate::chats::Brain::Local => {
            Box::new(crate::mcp_tools::LocalToolBox::new(base_url, token, pool))
        }
        crate::chats::Brain::OpenRouter => Box::new(crate::mcp_tools::LocalToolBox::for_hosted(
            base_url, token, pool,
        )),
        crate::chats::Brain::Cloud => {
            // Fail-closed, not a reachable path: `toolbox_for` is private and its only caller,
            // `assistant_for`, already refuses `Brain::Cloud` before this runs. But that guard is
            // one match arm away — a later reorder of `assistant_for`, or a fourth `Brain` variant,
            // must not turn a live chat turn into a panic. Hand back the most restrictive box, the
            // hosted allowlist, rather than the unrestricted local one, so a route that reaches
            // this arm by mistake gets a box that cannot act.
            Box::new(crate::mcp_tools::LocalToolBox::for_hosted(
                base_url, token, pool,
            ))
        }
    }
}

/// A trait, not a bare struct: tests of `AppState` must be able to observe WHICH model a turn
/// asked for. `ConfiguredAssistants` is the one production implementor.
///
/// `#[async_trait]` because `can_serve` below is ASYNC while `assistant_for` and `serves` stay
/// sync — a plain `async fn` in a trait used behind `Arc<dyn Assistants>` (`AppState.assistants`)
/// is not object-safe without it.
#[async_trait::async_trait]
pub trait Assistants: Send + Sync {
    fn assistant_for(
        &self,
        brain: crate::chats::Brain,
        model: Option<&str>,
    ) -> Result<std::sync::Arc<crate::models::local_agent::LocalAssistant>, Refusal>;

    /// Whether this route can answer at all, without building anything to find out.
    fn serves(&self, brain: crate::chats::Brain) -> Result<(), Refusal>;

    /// Whether a turn on `brain` with this `pin` is answered through Gemini, whose price NucleOS
    /// does not know. Decided on the resolved model, as `assistant_for` does. A factory that never
    /// serves Gemini keeps this default.
    fn answers_through_gemini(&self, _brain: crate::chats::Brain, _pin: Option<&str>) -> bool {
        false
    }

    /// Whether this machine can actually serve `model` on `brain` — the picker's question, asked
    /// before a choice is stored rather than discovered at the first turn.
    ///
    /// ASYNC where `serves` and `assistant_for` above are sync: this one may do discovery (an
    /// `/api/show` probe through `capabilities::DiscoveryCache`), which is the whole reason it is a
    /// third method rather than a widening of either.
    async fn can_serve(&self, brain: crate::chats::Brain, model: &str) -> Result<(), Refusal>;

    /// What each of `models` declares, as far as this machine can tell — the question the model
    /// picker's menu marks itself with (`config::marked_with`), a different one from `can_serve`'s
    /// pass/fail: a model can be fully declared and still fail its role's requirement, and a model
    /// this daemon knows nothing about is not the same as one that declared nothing.
    ///
    /// A model absent from the returned map is one nothing here knows about — never one known to
    /// lack something; `config::marked_with`'s own doc carries that distinction onto
    /// `AssistantChoice::tools`.
    ///
    /// BATCH rather than one call per model: the misses run CONCURRENTLY, through the same
    /// `DiscoveryCache` `can_serve` uses, so a menu that opens on N unseen models costs one round
    /// trip's time, not N.
    async fn declared_for(
        &self,
        brain: crate::chats::Brain,
        models: &[String],
    ) -> std::collections::HashMap<String, crate::capabilities::Declared>;

    /// The chat client a local model is asked through — the engine half of `assistant_for`, handed
    /// out on its own for a caller that wants the ENGINE and not a whole `LocalAssistant`.
    ///
    /// `council::run_local_seat` is that caller: a seat gets its own toolbox
    /// (`mcp_tools::LocalToolBox::for_council`, which is what keeps `create_run` and `create_job`
    /// away from it) and must not be handed the chat route's box along with its client. Asking the
    /// factory for the client alone keeps the two halves of one daemon on the same engine.
    ///
    /// WITH a default body (like `cli_runner` below): the doubles in this crate answer
    /// `assistant_for` only. Refusing `NotServedByThisFactory` is the honest answer for such a
    /// double; a factory that serves the local route overrides it.
    fn local_chat(
        &self,
        _model: &str,
    ) -> Result<Box<dyn crate::models::local_agent::LocalChat>, Refusal> {
        Err(Refusal::NotServedByThisFactory)
    }

    /// Returns the configured command runner for an agent CLI.
    fn cli_runner(
        &self,
        _cli: &str,
        _model: Option<&str>,
    ) -> Option<std::sync::Arc<dyn crate::execution::runner::CommandRunner>> {
        None
    }
}

/// Assembles the assistant that answers a turn from what startup already read: one shared
/// `reqwest::Client` per route (see the module doc), each route's configured model, the OpenRouter key if one is stored, and the
/// loopback address/token/pool `mcp_tools::LocalToolBox` needs to answer its own tools.
pub struct ConfiguredAssistants {
    local_client: reqwest::Client,
    hosted_client: reqwest::Client,
    local_model: Option<String>,
    hosted_model: Option<String>,
    hosted_key: Option<String>,
    /// The loopback address of this daemon's own MCP server (e.g. `http://127.0.0.1:8791`), which
    /// `mcp_tools::LocalToolBox` calls back into to answer its own tools — unrelated to the
    /// *model* endpoints `runner::OLLAMA_BASE_URL` and `openai_compatible::OPENROUTER_BASE_URL`, despite
    /// the shared "base url" name those two carry.
    loopback_url: String,
    token: String,
    pool: sqlx::SqlitePool,
    /// The address of whichever local server the resolved engine is configured against: Ollama's
    /// own `runner::OLLAMA_BASE_URL` on an install that named no engine, and the `local_base_url`
    /// its `~/.nucleos/nucleos-models.yaml` names on one that did. `main.rs` passes
    /// `config::ResolvedLocalEngine::base_url`, never the constant directly, and
    /// `config::ModelsConfig::local_engine` has already refused any address that is not this
    /// machine's — so what is held here is loopback, and `Brain::Local`'s promise that a local
    /// turn never leaves the machine is kept at config load rather than re-checked on every read.
    ///
    /// BOTH local readers use it, and that they use the same one is the property: `local_chat`
    /// GENERATES against it and `declared_one` DISCOVERS against it, so the menu cannot probe one
    /// server while the turn it approves goes to another. Which dialect either speaks is
    /// `local_engine` below and not this field.
    ///
    /// A constructor parameter and not a constant, so a test can point discovery at a loopback
    /// stub server.
    local_base_url: String,
    /// WHICH local server `local_base_url` above names - Ollama's own dialect (`POST /api/chat`
    /// to generate, `POST /api/show` to discover) or an OpenAI-compatible one (`POST
    /// /chat/completions`, `GET /models`) as served by llama.cpp, LM Studio or vLLM. Read by
    /// `assistant_for`'s and `declared_one`'s `Brain::Local` arms, the only two places in this
    /// crate that speak to that address.
    ///
    /// Defaults to `Ollama` and is set through `with_local_engine` below rather than through an
    /// eighth constructor parameter, which would force an edit to every seven-argument call site
    /// (`main.rs` and this module's tests).
    ///
    /// Defaulting is the compatibility rule: an install with no `local_engine` line resolves to
    /// `Ollama` (`config::ModelsConfig::local_engine`) and must keep reaching Ollama.
    local_engine: crate::config::LocalEngine,
    /// The window `config::ModelsConfig::local_context_tokens` declared for that server, or `None`
    /// when nobody declared one - never a guess, never a zero. Its one reader is `declared_one`'s
    /// OpenAI arm, as `capabilities::discover_openai_compatible`'s `declared` argument: an OpenAI-compatible
    /// `GET /models` need not state a `context_length` for the model it serves, and this is the
    /// file's answer for when it does not.
    ///
    /// Set alongside the engine by `with_local_engine` because both arrive together from one
    /// `config::ResolvedLocalEngine`.
    local_declared_context_tokens: Option<usize>,
    /// Where `can_serve`/`declared_for` discover a HOSTED model's capabilities
    /// (`capabilities::discover_openai_compatible`, against `{base}/models`) — NOT a constructor
    /// parameter like `local_base_url` above: adding one would grow `new`'s argument list and force
    /// an edit to every call site. Defaults to `openai_compatible::OPENROUTER_BASE_URL` — the same constant
    /// `assistant_for` already builds an `OpenAiCompatibleChat` against — and `with_hosted_base_url`
    /// below is the test-only seam for pointing it at a stub instead.
    hosted_base_url: String,
    /// The Google key, or `None` when none is stored. Read ONLY by `gemini-api/` picks and sent
    /// ONLY to `gemini_base_url`; the OpenRouter key (`hosted_key`) is never used for them.
    gemini_key: Option<String>,
    /// Where `gemini-api/` picks are sent; `openai_compatible::GEMINI_BASE_URL` unless a test
    /// points it at a stub through `with_gemini_base_url`.
    gemini_base_url: String,
    /// One probe per (route, model) pair, not per `can_serve`/`declared_for` call — the reason
    /// `capabilities::DiscoveryCache` exists at all (see its own doc). Owned by the factory rather
    /// than built per call: a `Mutex` created fresh on every call would cache nothing across the
    /// two calls `the_capability_question_runs_once_per_model_and_not_once_per_question`
    /// makes. Entries are keyed `"{brain.as_str()}:{model}"`, not by model name alone: a local
    /// model and a hosted model can share a name, and the two routes ask different services, so
    /// sharing a key would let one route's probe answer the other's question.
    discovery_cache: crate::capabilities::DiscoveryCache,
    /// A short timeout for `can_serve`/`declared_for`'s discovery calls, separate from
    /// `local_client`/`hosted_client` above: those are sized for GENERATION
    /// (`OLLAMA_EXCHANGE_TIMEOUT`/`OPENROUTER_EXCHANGE_TIMEOUT`, ~120s, wide enough for a cold
    /// model to load from disk mid-answer), while `can_serve`/`declared_for` sit on the
    /// menu-open and door paths — the same reason `http.rs`'s own `/api/tags` probe carries a
    /// 2-second `OLLAMA_TAGS_TIMEOUT` rather than reusing a generation client: a wedged Ollama (or
    /// a slow OpenRouter catalogue read) must cost the menu a brief pause, never a two-minute hang.
    introspection_client: reqwest::Client,
    claude_cli: Option<std::sync::Arc<dyn crate::execution::runner::CommandRunner>>,
    codex_model: Option<String>,
}

impl ConfiguredAssistants {
    /// Builds the one client per route HERE, in the constructor, and never again per turn — see
    /// the module doc.
    pub fn new(
        local_model: Option<String>,
        hosted_model: Option<String>,
        hosted_key: Option<String>,
        loopback_url: String,
        token: String,
        pool: sqlx::SqlitePool,
        local_base_url: String,
    ) -> Self {
        Self {
            // A client timeout, not a default client. `reqwest::Client::new()` waits for ever, and
            // for ever here means the chat slot is never released and every later message in that
            // chat is refused with 409 until the daemon restarts.
            // `expect` rather than `unwrap_or_default`, which reads like a fallback and is not one:
            // `Client::default()` is `Client::new()`, which panics on the same failure. The causes
            // are TLS backend and proxy environment problems, i.e. startup misconfiguration.
            local_client: reqwest::Client::builder()
                .timeout(crate::execution::runner::OLLAMA_EXCHANGE_TIMEOUT)
                .build()
                .expect("HTTP client for the local model (check TLS and proxy environment)"),
            hosted_client: reqwest::Client::builder()
                .timeout(crate::models::openai_compatible::OPENROUTER_EXCHANGE_TIMEOUT)
                .build()
                .expect("HTTP client for the hosted model (check TLS and proxy environment)"),
            local_model,
            hosted_model,
            hosted_key,
            loopback_url,
            token,
            pool,
            local_base_url,
            // Ollama until `with_local_engine` says otherwise - see that field's own doc.
            local_engine: crate::config::LocalEngine::Ollama,
            local_declared_context_tokens: None,
            hosted_base_url: crate::models::openai_compatible::OPENROUTER_BASE_URL.to_string(),
            gemini_key: None,
            gemini_base_url: crate::models::openai_compatible::GEMINI_BASE_URL.to_string(),
            discovery_cache: crate::capabilities::DiscoveryCache::new(),
            introspection_client: reqwest::Client::builder()
                .timeout(CAPABILITY_PROBE_TIMEOUT)
                .build()
                .expect("HTTP client for capability discovery (check TLS and proxy environment)"),
            claude_cli: None,
            codex_model: None,
        }
    }

    /// Adds the agent CLI runners configured at daemon startup.
    pub fn with_agent_clis(
        mut self,
        claude: std::sync::Arc<dyn crate::execution::runner::CommandRunner>,
        codex_model: String,
    ) -> Self {
        self.claude_cli = Some(claude);
        self.codex_model = Some(codex_model);
        self
    }

    /// Points the local route at the engine `config::ModelsConfig::local_engine()` resolved, with
    /// whatever context window the same file declared for it.
    ///
    /// A builder and not a constructor parameter, for the reason `local_engine`'s own field doc
    /// gives. The ADDRESS still travels as `new`'s seventh argument - the
    /// engine and its address arrive together in one `config::ResolvedLocalEngine`, so `main.rs`
    /// passes `resolved.base_url` there and `resolved.engine` here, out of the same value.
    ///
    /// Not `#[cfg(test)]` like `with_hosted_base_url` above: this is production wiring that tests
    /// also use, not a seam that exists only for them.
    pub fn with_local_engine(
        mut self,
        engine: crate::config::LocalEngine,
        declared_context_tokens: Option<usize>,
    ) -> Self {
        self.local_engine = engine;
        self.local_declared_context_tokens = declared_context_tokens;
        self
    }

    /// Test-only seam for `hosted_base_url`: points discovery at a loopback stub instead of the
    /// real catalogue; see `hosted_base_url`'s own field doc for why it is not a constructor
    /// parameter.
    #[cfg(any(test, feature = "testkit"))]
    pub fn with_hosted_base_url(mut self, hosted_base_url: String) -> Self {
        self.hosted_base_url = hosted_base_url;
        self
    }

    /// Production wiring: the Google key `main.rs` read from the credential store, if any.
    /// A builder for the reason `with_local_engine` is one: `new` keeps its seven parameters.
    pub fn with_gemini_key(mut self, gemini_key: Option<String>) -> Self {
        self.gemini_key = gemini_key;
        self
    }

    /// Test-only seam for `gemini_base_url`, so a stub can stand in for Google.
    #[cfg(any(test, feature = "testkit"))]
    pub fn with_gemini_base_url(mut self, gemini_base_url: String) -> Self {
        self.gemini_base_url = gemini_base_url;
        self
    }
}

/// `can_serve`/`declared_for`'s own timeout — see `introspection_client`'s field doc for why it is
/// not `runner::OLLAMA_EXCHANGE_TIMEOUT`/`openai_compatible::OPENROUTER_EXCHANGE_TIMEOUT`. Matches
/// `http.rs`'s own `OLLAMA_TAGS_TIMEOUT` value for the same reasoning, kept as its own constant:
/// every timeout in this crate is declared beside the client that uses it.
const CAPABILITY_PROBE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(2);

#[async_trait::async_trait]
impl Assistants for ConfiguredAssistants {
    fn cli_runner(
        &self,
        cli: &str,
        pinned: Option<&str>,
    ) -> Option<std::sync::Arc<dyn crate::execution::runner::CommandRunner>> {
        // Only CLI rows of the engine table are runners here; `local` and unknown names get none.
        let row = crate::engines::cli_row_in(crate::engines::TABLE, cli)?;
        match row.id {
            crate::engines::CODEX => self.codex_model.as_ref().map(|configured| {
                std::sync::Arc::new(crate::execution::runner::CodexCliRunner::for_chat(
                    pinned.unwrap_or(configured).to_string(),
                )) as std::sync::Arc<dyn crate::execution::runner::CommandRunner>
            }),
            crate::engines::CLAUDE => self.claude_cli.clone(),
            // Not wired through `with_agent_clis`: agy needs no daemon-held state, only its opt-in.
            crate::engines::AGY => crate::engines::agy::runner_for(pinned),
            _ => None,
        }
    }

    /// WHICH client a local model gets, for both of the callers that need one: `assistant_for`'s
    /// `Brain::Local` arm below, which wraps it in a `LocalAssistant` with the chat route's
    /// toolbox, and `council::run_local_seat`, which pairs it with the council's own box. The
    /// choice lives here because the two agreeing is the property: a seat that built its own
    /// client against `runner::OLLAMA_BASE_URL` would quietly answer as a different model, or
    /// fail because no Ollama is running.
    ///
    /// `serves` first, which is the ROUTE's switch and not the model's: `local_assistant_model` is
    /// what turns the local route on, and a caller naming a model of its own does not get to turn
    /// it on. Harmless to repeat when `assistant_for` has just asked the same question.
    fn local_chat(
        &self,
        model: &str,
    ) -> Result<Box<dyn crate::models::local_agent::LocalChat>, Refusal> {
        self.serves(crate::chats::Brain::Local)?;
        // `self.local_base_url` on BOTH engines, never the constant `runner::OLLAMA_BASE_URL`:
        // discovery and generation must reach the same server. For an install that named no engine
        // the resolved address IS that constant.
        let chat: Box<dyn crate::models::local_agent::LocalChat> = match self.local_engine {
            crate::config::LocalEngine::Ollama => {
                Box::new(crate::execution::runner::OllamaChat::with_client(
                    self.local_client.clone(),
                    self.local_base_url.clone(),
                    model.to_string(),
                ))
            }
            crate::config::LocalEngine::OpenAiCompatible => {
                Box::new(
                    crate::models::openai_compatible::OpenAiCompatibleChat::with_client(
                        self.local_client.clone(),
                        self.local_base_url.clone(),
                        model.to_string(),
                        // `None`, always, on this route (`with_client`'s `Some(key)` case is the
                        // hosted arm of `assistant_for`). `config::ModelsConfig::local_engine` has already refused any
                        // address that is not this machine's, so what is dialled here is a loopback
                        // server, and a loopback server is sent no `Authorization` header at all rather
                        // than an empty or invented one.
                        None,
                    ),
                )
            }
        };
        Ok(chat)
    }

    fn assistant_for(
        &self,
        brain: crate::chats::Brain,
        model: Option<&str>,
    ) -> Result<std::sync::Arc<crate::models::local_agent::LocalAssistant>, Refusal> {
        // `serves` carries the availability rule — calling it first means a refusal here and a
        // refusal from `serves` are the same check. Harmless to repeat below: `resolve_model`'s
        // and the key's own checks only fail for the reason `serves` just ruled out.
        //
        // A `gemini-api/` pick on the hosted brain is decided BEFORE `serves`: that check demands
        // the OpenRouter key, which a Google-key-only install does not have, and the Google key is
        // this pick's only key. No key means a refusal naming Gemini, never a fall back to
        // OpenRouter's key or base. The pick is read from the RESOLVED model: the pin, or else the
        // route's configured default, so a `gemini-api/` default with no pin is a Gemini pick too.
        let resolved_pick = model.or(self.hosted_model.as_deref());
        if brain == crate::chats::Brain::OpenRouter && is_gemini_pick(resolved_pick) {
            let key = self.gemini_key.clone().ok_or(Refusal::GeminiKeyMissing)?;
            let chat = crate::models::openai_compatible::OpenAiCompatibleChat::gemini_with_client(
                self.hosted_client.clone(),
                self.gemini_base_url.clone(),
                // `gemini_with_client` strips the `gemini-api/` and `models/` prefixes.
                resolved_pick.unwrap_or_default().to_string(),
                key,
            );
            let toolbox = toolbox_for(
                brain,
                self.loopback_url.clone(),
                self.token.clone(),
                self.pool.clone(),
            );
            return Ok(std::sync::Arc::new(
                crate::models::local_agent::LocalAssistant::new(Box::new(chat), toolbox),
            ));
        }
        self.serves(brain)?;
        match brain {
            crate::chats::Brain::Cloud => Err(Refusal::NotServedByThisFactory),
            crate::chats::Brain::Local => {
                let resolved = resolve_model(model, self.local_model.as_deref())?;
                // THROUGH `local_chat`: ONE place decides which client a local model gets, so a
                // chat turn here and a council seat (`council::run_local_seat`) cannot drift onto
                // different engines. The pin is resolved first and the resolved name is what
                // travels: choosing between a pin and the route's default is this method's
                // question, not `local_chat`'s.
                let chat = self.local_chat(&resolved)?;
                let toolbox = toolbox_for(
                    brain,
                    self.loopback_url.clone(),
                    self.token.clone(),
                    self.pool.clone(),
                );
                Ok(std::sync::Arc::new(
                    // Already boxed by `local_chat`, where the engine chose which `LocalChat`
                    // implementation this is.
                    crate::models::local_agent::LocalAssistant::new(chat, toolbox),
                ))
            }
            crate::chats::Brain::OpenRouter => {
                // The model is resolved BEFORE the key is read — the order two tests pin. Reading
                // the key first would answer "you configured nothing" with the same refusal as
                // "you configured half of it", which is the wrong sentence for an operator who has
                // named a hosted model but not yet stored a key.
                let resolved = resolve_model(model, self.hosted_model.as_deref())?;
                let key = self
                    .hosted_key
                    .clone()
                    .ok_or(Refusal::HostedModelNamedButNoKey)?;
                let chat = crate::models::openai_compatible::OpenAiCompatibleChat::with_client(
                    self.hosted_client.clone(),
                    // The FIELD, not `openai_compatible::OPENROUTER_BASE_URL` directly: in production
                    // it is that same constant, but it lets a test point this route at a stub and
                    // read which model actually went on the wire (the one path that bills).
                    self.hosted_base_url.clone(),
                    resolved,
                    // `Some`, always, on this route: the refusal for a missing key is
                    // `Refusal::HostedModelNamedButNoKey` above, so what reaches here is a key.
                    Some(key),
                );
                let toolbox = toolbox_for(
                    brain,
                    self.loopback_url.clone(),
                    self.token.clone(),
                    self.pool.clone(),
                );
                Ok(std::sync::Arc::new(
                    crate::models::local_agent::LocalAssistant::new(Box::new(chat), toolbox),
                ))
            }
        }
    }

    fn answers_through_gemini(&self, brain: crate::chats::Brain, pin: Option<&str>) -> bool {
        brain == crate::chats::Brain::OpenRouter
            && is_gemini_pick(pin.or(self.hosted_model.as_deref()))
    }

    /// The availability rule itself: the same configuration `assistant_for` consults, checked in
    /// the same order — the route's configured model first, the key second for the hosted route —
    /// so the two tests pinning that order cover this too. `assistant_for` calls this first.
    fn serves(&self, brain: crate::chats::Brain) -> Result<(), Refusal> {
        match brain {
            crate::chats::Brain::Cloud => Err(Refusal::NotServedByThisFactory),
            crate::chats::Brain::Local => {
                resolve_model(None, self.local_model.as_deref())?;
                Ok(())
            }
            crate::chats::Brain::OpenRouter => {
                resolve_model(None, self.hosted_model.as_deref())?;
                self.hosted_key
                    .as_ref()
                    .ok_or(Refusal::HostedModelNamedButNoKey)?;
                Ok(())
            }
        }
    }

    /// `Brain::Cloud` refuses `NotServedByThisFactory` without touching the network — the agent
    /// CLI is a binary, not a served model, per this trait's own doc. `Brain::OpenRouter` with no
    /// stored key refuses `HostedModelNamedButNoKey` — "we could not ask" — before touching the
    /// network either, the same order `assistant_for` already checks in (model resolved, then the
    /// key). Every other case discovers `model` through `declared_one` below and refuses
    /// `Refusal::CannotServe(capabilities::picker_refusal(&missing))` on any gap against the
    /// role's own requirement.
    async fn can_serve(&self, brain: crate::chats::Brain, model: &str) -> Result<(), Refusal> {
        // The agent CLI is a binary, not a served model this factory could probe — wrong door, not
        // misconfiguration (`Refusal::NotServedByThisFactory`'s own doc). Checked first and
        // returned before anything below touches the network, which is what
        // `the_cloud_route_is_not_probed_to_see_if_it_serves` pins.
        if brain == crate::chats::Brain::Cloud {
            return Err(Refusal::NotServedByThisFactory);
        }
        // A hosted model named with no key stored is "we could not ask", never a guess — the same
        // fact `assistant_for`'s own `Brain::OpenRouter` arm answers with this refusal for a turn.
        // Checked before `declared_one` so a keyless hosted pick never reaches the network at all.
        if brain == crate::chats::Brain::OpenRouter && is_gemini_pick(Some(model)) {
            // The Google key decides, and only it. No discovery: Google's catalogue needs the key
            // as a bearer and `discover_openai_compatible` sends none, so asking would either fail
            // or probe the wrong service. The route offers HOSTED_TOOLS only, which needs no
            // declared capability to be safe.
            return match self.gemini_key {
                Some(_) => Ok(()),
                None => Err(Refusal::GeminiKeyMissing),
            };
        }
        if brain == crate::chats::Brain::OpenRouter && self.hosted_key.is_none() {
            return Err(Refusal::HostedModelNamedButNoKey);
        }

        // Both remaining routes answer through the same `LocalAssistant` `assistant_for` builds
        // for them (the name is about running inside this daemon's own process, not about which
        // network route serves it), so they share its one declared requirement — there is no
        // route-specific REQUIREMENT to choose between. What differs between them is where to ask,
        // which `declared_one` below is the one place that decides.
        let requirement = crate::models::local_agent::CAPABILITY_REQUIREMENT;
        let declared = self.declared_one(brain, model).await;

        let missing = crate::capabilities::missing_capabilities(&requirement, &declared);
        match crate::capabilities::picker_refusal(&missing) {
            Some(reason) => Err(Refusal::CannotServe(reason)),
            None => Ok(()),
        }
    }

    async fn declared_for(
        &self,
        brain: crate::chats::Brain,
        models: &[String],
    ) -> std::collections::HashMap<String, crate::capabilities::Declared> {
        // The same "we could not ask" rule `can_serve` applies — see its own comment — extended
        // to a batch: every model in this group shares one `brain`, so a missing key rules out the
        // whole group at once rather than one model at a time. `marked_with` renders an id absent
        // from this map as `None`, never `Some(false)`, which is the honest answer for "nobody
        // asked" as opposed to "asked and declared nothing".
        if brain == crate::chats::Brain::OpenRouter && self.hosted_key.is_none() {
            return std::collections::HashMap::new();
        }

        // A `gemini-api/` id is never probed against OpenRouter's catalogue (it would ask the wrong
        // service); it stays absent from the map, i.e. unmarked, as `can_serve` explains.
        let probes = models
            .iter()
            .filter(|model| {
                !(brain == crate::chats::Brain::OpenRouter && is_gemini_pick(Some(model.as_str())))
            })
            .map(|model| {
                let key = model.clone();
                async move {
                    let declared = self.declared_one(brain, &key).await;
                    (key, declared)
                }
            });

        crate::join::all(probes).await.into_iter().collect()
    }
}

impl ConfiguredAssistants {
    /// One model's declaration for `brain`, routed to the discovery method that route actually
    /// understands (asking the LOCAL Ollama about a hosted model would fail closed and refuse a
    /// model that may serve fine).
    /// `Brain::Local` -> `capabilities::discover_ollama_as` or `capabilities::discover_openai_compatible`
    /// against `self.local_base_url`, by `self.local_engine` - the same fact `assistant_for`'s own
    /// `Brain::Local` arm decides for a turn, so the menu cannot probe one server while the turn
    /// it approves goes to another;
    /// `Brain::OpenRouter` -> `capabilities::discover_openai_compatible` against `self.hosted_base_url`;
    /// `Brain::Cloud` -> the CLI's own constant declaration, no network call, per
    /// `capabilities::declared_for_cli`'s own doc. Both network routes go over
    /// `self.introspection_client` — see its own field doc for why that is not
    /// `local_client`/`hosted_client` — and are cached together by `format!("{}:{model}",
    /// brain.as_str())`, never by `model` alone; see `discovery_cache`'s own field doc for why the
    /// route has to be part of the key.
    ///
    /// Callers decide whether `Brain::OpenRouter` may be asked at all: this method does not check
    /// `self.hosted_key`, so a caller that skips that check would genuinely probe the public
    /// OpenRouter catalogue (no key is needed to read it) — `can_serve` and `declared_for` both
    /// choose not to, on purpose, per their own comments.
    async fn declared_one(
        &self,
        brain: crate::chats::Brain,
        model: &str,
    ) -> crate::capabilities::Declared {
        let required_tokens = crate::models::local_agent::CAPABILITY_REQUIREMENT.context_tokens;
        let key = format!("{}:{model}", brain.as_str());

        match brain {
            crate::chats::Brain::Cloud => crate::capabilities::declared_for_cli(),
            crate::chats::Brain::Local => {
                let client = self.introspection_client.clone();
                let base_url = self.local_base_url.clone();
                let owned_model = model.to_string();
                // ONE cache key (`key`, built above from the brain and the model) and ONE client
                // across both engines: which dialect that address answers is a property of the
                // server, not a second route, so this stays one question per (route, model) pair
                // as `discovery_cache`'s field doc requires. The engine is read once, at startup.
                match self.local_engine {
                    crate::config::LocalEngine::Ollama => {
                        self.discovery_cache
                            .get_or_discover(&key, move || async move {
                                crate::capabilities::discover_ollama_as(
                                    &client,
                                    &base_url,
                                    &owned_model,
                                    required_tokens,
                                    "model picker",
                                )
                                .await
                            })
                            .await
                    }
                    crate::config::LocalEngine::OpenAiCompatible => {
                        // The declared window from the config file, and the one place it is read.
                        // Unlike the hosted arm below - where OpenRouter's catalogue always states
                        // its own `context_length`, so a fallback would never be reached - a
                        // llama.cpp or LM Studio `GET /models` often states no window at all, and
                        // `local_context_tokens` is how the operator answers for it. `None` when
                        // they did not, which `discover_openai_compatible` reports as undeclared rather than
                        // filling in with a guess.
                        let declared = self.local_declared_context_tokens;
                        self.discovery_cache
                            .get_or_discover(&key, move || async move {
                                crate::capabilities::discover_openai_compatible(
                                    &client,
                                    &base_url,
                                    &owned_model,
                                    required_tokens,
                                    declared,
                                )
                                .await
                            })
                            .await
                    }
                }
            }
            crate::chats::Brain::OpenRouter => {
                let client = self.introspection_client.clone();
                let base_url = self.hosted_base_url.clone();
                let owned_model = model.to_string();
                self.discovery_cache
                    .get_or_discover(&key, move || async move {
                        crate::capabilities::discover_openai_compatible(
                            &client,
                            &base_url,
                            &owned_model,
                            required_tokens,
                            // `None`: the hosted route declares nothing locally. OpenRouter's
                            // catalogue always states its own `context_length`, so a declared
                            // fallback would never be read.
                            None,
                        )
                        .await
                    })
                    .await
            }
        }
    }
}

/// Hands back one fixed `LocalAssistant` for every request, whatever the route or model asked for.
///
/// For `assistant.rs` tests that set one fake assistant and assert on what it answered; which
/// route or model the turn asked for is `RecordingAssistants`'s job below.
#[cfg(any(test, feature = "testkit"))]
pub struct FixedAssistants(pub std::sync::Arc<crate::models::local_agent::LocalAssistant>);

#[cfg(any(test, feature = "testkit"))]
#[async_trait::async_trait]
impl Assistants for FixedAssistants {
    fn assistant_for(
        &self,
        _brain: crate::chats::Brain,
        _model: Option<&str>,
    ) -> Result<std::sync::Arc<crate::models::local_agent::LocalAssistant>, Refusal> {
        Ok(self.0.clone())
    }

    fn serves(&self, _brain: crate::chats::Brain) -> Result<(), Refusal> {
        Ok(())
    }

    // As trivial as `serves` above: this double answers for every route, so it can serve every
    // model too.
    async fn can_serve(&self, _brain: crate::chats::Brain, _model: &str) -> Result<(), Refusal> {
        Ok(())
    }

    // Trivial for the same reason `can_serve` above is: nothing that reaches for this double asks
    // what a model declares, so an empty map (nothing known about anybody) is honest.
    async fn declared_for(
        &self,
        _brain: crate::chats::Brain,
        _models: &[String],
    ) -> std::collections::HashMap<String, crate::capabilities::Declared> {
        std::collections::HashMap::new()
    }
}

/// Records every `(Brain, Option<String>)` it is asked for, in call order, then hands back one
/// fixed assistant, so a test can observe WHICH model a turn asked the factory for.
///
/// Interior mutability because `assistant_for` takes `&self` (the `Mutex` idiom
/// `capabilities::DiscoveryCache` uses).
#[cfg(any(test, feature = "testkit"))]
pub struct RecordingAssistants {
    assistant: std::sync::Arc<crate::models::local_agent::LocalAssistant>,
    pub calls: std::sync::Mutex<Vec<(crate::chats::Brain, Option<String>)>>,
}

#[cfg(any(test, feature = "testkit"))]
impl RecordingAssistants {
    pub fn new(assistant: std::sync::Arc<crate::models::local_agent::LocalAssistant>) -> Self {
        Self {
            assistant,
            calls: std::sync::Mutex::new(Vec::new()),
        }
    }
}

#[cfg(any(test, feature = "testkit"))]
#[async_trait::async_trait]
impl Assistants for RecordingAssistants {
    fn assistant_for(
        &self,
        brain: crate::chats::Brain,
        model: Option<&str>,
    ) -> Result<std::sync::Arc<crate::models::local_agent::LocalAssistant>, Refusal> {
        self.calls
            .lock()
            .expect("recording assistants mutex poisoned")
            .push((brain, model.map(|m| m.to_string())));
        Ok(self.assistant.clone())
    }

    fn serves(&self, _brain: crate::chats::Brain) -> Result<(), Refusal> {
        Ok(())
    }

    // As trivial as `serves` above: this double answers for every route, so it can serve every
    // model too. `calls` above already exists to record WHICH model a turn asked `assistant_for`
    // for; recording `can_serve` too is not this double's job.
    async fn can_serve(&self, _brain: crate::chats::Brain, _model: &str) -> Result<(), Refusal> {
        Ok(())
    }

    // Trivial for the same reason `can_serve` above is: `calls` already exists to record what
    // matters to this double, and no test reaches for `declared_for` through it.
    async fn declared_for(
        &self,
        _brain: crate::chats::Brain,
        _models: &[String],
    ) -> std::collections::HashMap<String, crate::capabilities::Declared> {
        std::collections::HashMap::new()
    }
}

/// Refuses everything with `Refusal::RouteNotConfigured` — the ship-dark default the `AppState`
/// literals that do not exercise an assistant need: an untouched install serves no route.
#[cfg(any(test, feature = "testkit"))]
pub struct NoAssistants;

#[cfg(any(test, feature = "testkit"))]
#[async_trait::async_trait]
impl Assistants for NoAssistants {
    fn assistant_for(
        &self,
        _brain: crate::chats::Brain,
        _model: Option<&str>,
    ) -> Result<std::sync::Arc<crate::models::local_agent::LocalAssistant>, Refusal> {
        Err(Refusal::RouteNotConfigured)
    }

    fn serves(&self, _brain: crate::chats::Brain) -> Result<(), Refusal> {
        Err(Refusal::RouteNotConfigured)
    }

    // As trivial as `serves` above: an untouched install serves no route, so it can serve no model
    // either.
    async fn can_serve(&self, _brain: crate::chats::Brain, _model: &str) -> Result<(), Refusal> {
        Err(Refusal::RouteNotConfigured)
    }

    // Trivial for the same reason `can_serve` above is: an untouched install knows nothing about
    // any model, so an empty map is the honest answer.
    async fn declared_for(
        &self,
        _brain: crate::chats::Brain,
        _models: &[String],
    ) -> std::collections::HashMap<String, crate::capabilities::Declared> {
        std::collections::HashMap::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::chats::Brain;

    /// An in-memory database with this crate's schema on it — copied from `assistant.rs`'s own
    /// `test_pool`, which every `mcp_tools::LocalToolBox` constructor used below also needs.
    async fn test_pool() -> sqlx::SqlitePool {
        crate::testdb::fresh_pool().await
    }

    #[tokio::test]
    async fn configured_assistants_hand_each_cli_its_own_runner() {
        let claude_fake =
            std::sync::Arc::new(crate::execution::runner::FakeCommandRunner::default());
        let expected: std::sync::Arc<dyn crate::execution::runner::CommandRunner> =
            claude_fake.clone();
        let configured = ConfiguredAssistants::new(
            None,
            None,
            None,
            "http://127.0.0.1:8791".to_string(),
            "token".to_string(),
            test_pool().await,
            crate::execution::runner::OLLAMA_BASE_URL.to_string(),
        )
        .with_agent_clis(claude_fake, "gpt-5.6-terra".to_string());

        let claude = configured.cli_runner("claude", None);
        assert!(claude.is_some());
        assert!(std::sync::Arc::ptr_eq(claude.as_ref().unwrap(), &expected));
        assert!(configured.cli_runner("codex", Some("gpt-5.5")).is_some());
        assert!(configured.cli_runner("codex", None).is_some());
        assert!(configured.cli_runner("mystery", None).is_none());

        let unconfigured = ConfiguredAssistants::new(
            None,
            None,
            None,
            "http://127.0.0.1:8791".to_string(),
            "token".to_string(),
            test_pool().await,
            crate::execution::runner::OLLAMA_BASE_URL.to_string(),
        );
        assert!(unconfigured.cli_runner("claude", None).is_none());
        assert!(unconfigured.cli_runner("codex", None).is_none());
    }

    // --- A. Model resolution — PURE, no pool, no client, no runtime -----------------------------

    #[test]
    fn a_model_pinned_on_the_conversation_beats_the_configured_one() {
        let resolved = resolve_model(Some("qwen3:8b"), Some("qwen3.5:4b"));
        assert_eq!(resolved, Ok("qwen3:8b".to_string()));
    }

    #[test]
    fn with_no_pinned_model_the_route_uses_its_own_configured_one() {
        let resolved = resolve_model(None, Some("qwen3.5:4b"));
        assert_eq!(resolved, Ok("qwen3.5:4b".to_string()));
    }

    #[test]
    fn a_route_with_no_configured_model_refuses_as_a_disabled_route() {
        let resolved = resolve_model(None, None);
        assert_eq!(resolved, Err(Refusal::RouteNotConfigured));
    }

    #[test]
    fn a_model_pinned_on_a_disabled_route_does_not_switch_it_on() {
        let resolved = resolve_model(Some("qwen3:8b"), None);
        assert_eq!(
            resolved,
            Err(Refusal::RouteNotConfigured),
            "a pinned model must not switch on a route the operator never configured — the config \
             key is the switch, the pin only chooses which model runs once it is on"
        );
    }

    #[test]
    fn the_refusal_for_a_disabled_route_and_the_refusal_for_a_missing_key_are_distinct() {
        let route_off = Refusal::RouteNotConfigured;
        let no_key = Refusal::HostedModelNamedButNoKey;

        assert_ne!(route_off, no_key);
        assert_ne!(
            route_off.message(Brain::OpenRouter),
            no_key.message(Brain::OpenRouter),
            "a route switched off and a route half-configured with no key are different problems \
             and must not read as the same sentence"
        );
    }

    // --- B. The refusal wording — the `http.rs` contract -----------------------------------------

    #[test]
    fn the_disabled_local_route_refuses_with_the_phrase_http_already_compares() {
        assert_eq!(
            Refusal::RouteNotConfigured.message(Brain::Local),
            crate::assistant_types::NO_LOCAL_MODEL
        );
    }

    #[test]
    fn the_disabled_hosted_route_refuses_with_the_phrase_http_already_compares() {
        assert_eq!(
            Refusal::RouteNotConfigured.message(Brain::OpenRouter),
            crate::assistant_types::NO_HOSTED_MODEL
        );
    }

    // --- C. The toolbox is chosen by the route -----------------------------------------------------

    #[tokio::test]
    async fn the_hosted_route_carries_exactly_the_six_allowlisted_tools() {
        let toolbox = toolbox_for(
            Brain::OpenRouter,
            "http://127.0.0.1:1".to_string(),
            "unused".to_string(),
            test_pool().await,
        );

        let mut offered: Vec<String> = toolbox
            .schemas()
            .into_iter()
            .map(|schema| {
                schema["function"]["name"]
                    .as_str()
                    .expect("every schema this router produces names its own tool")
                    .to_string()
            })
            .collect();
        offered.sort();

        let mut expected: Vec<String> = crate::mcp_tools::HOSTED_TOOLS
            .iter()
            .map(|name| name.to_string())
            .collect();
        expected.sort();

        assert_eq!(offered, expected);
    }

    #[tokio::test]
    async fn the_local_route_carries_the_unrestricted_box() {
        let toolbox = toolbox_for(
            Brain::Local,
            "http://127.0.0.1:1".to_string(),
            "unused".to_string(),
            test_pool().await,
        );

        let mut offered: Vec<String> = toolbox
            .schemas()
            .into_iter()
            .map(|schema| {
                schema["function"]["name"]
                    .as_str()
                    .expect("every schema this router produces names its own tool")
                    .to_string()
            })
            .collect();
        offered.sort();

        let mut expected: Vec<String> = crate::mcp_tools::LOCAL_TOOLS
            .iter()
            .map(|name| name.to_string())
            .collect();
        expected.sort();

        assert_eq!(offered, expected);

        let hosted: std::collections::HashSet<&str> =
            crate::mcp_tools::HOSTED_TOOLS.iter().copied().collect();
        let local: std::collections::HashSet<&str> =
            crate::mcp_tools::LOCAL_TOOLS.iter().copied().collect();
        assert!(
            local.is_superset(&hosted) && local != hosted,
            "the local box must carry at least one tool the hosted allowlist does not — otherwise \
             the two boxes have been quietly tidied into one"
        );
    }

    // --- D. The factory -----------------------------------------------------------------------

    #[tokio::test]
    async fn the_factory_builds_an_assistant_for_a_configured_route() {
        let factory = ConfiguredAssistants::new(
            Some("qwen3:8b".to_string()),
            None,
            None,
            "http://127.0.0.1:8791".to_string(),
            "token".to_string(),
            test_pool().await,
            crate::execution::runner::OLLAMA_BASE_URL.to_string(),
        );

        assert!(factory.assistant_for(Brain::Local, None).is_ok());
    }

    #[tokio::test]
    async fn the_cloud_route_is_not_served_by_this_factory() {
        let factory = ConfiguredAssistants::new(
            Some("qwen3:8b".to_string()),
            Some("gpt-oss".to_string()),
            Some("key".to_string()),
            "http://127.0.0.1:8791".to_string(),
            "token".to_string(),
            test_pool().await,
            crate::execution::runner::OLLAMA_BASE_URL.to_string(),
        );

        assert!(
            matches!(
                factory.assistant_for(Brain::Cloud, None),
                Err(Refusal::NotServedByThisFactory)
            ),
            "Cloud answers through the agent CLI, a different mechanism this factory never touches \
             — refusing it must read as wrong door, not as a misconfigured route"
        );
    }

    #[tokio::test]
    async fn a_hosted_route_with_a_model_and_no_key_refuses_for_a_missing_key() {
        let factory = ConfiguredAssistants::new(
            None,
            Some("gpt-oss".to_string()),
            None,
            "http://127.0.0.1:8791".to_string(),
            "token".to_string(),
            test_pool().await,
            crate::execution::runner::OLLAMA_BASE_URL.to_string(),
        );

        let result = factory.assistant_for(Brain::OpenRouter, None);
        assert!(
            matches!(result, Err(Refusal::HostedModelNamedButNoKey)),
            "a hosted model named with no key stored is an operator half-way through setup, not a \
             route that was never turned on — RouteNotConfigured would say the opposite of what is \
             actually missing"
        );
    }

    #[tokio::test]
    async fn with_no_configuration_at_all_the_factory_serves_no_route() {
        let factory = ConfiguredAssistants::new(
            None,
            None,
            None,
            "http://127.0.0.1:8791".to_string(),
            "token".to_string(),
            test_pool().await,
            crate::execution::runner::OLLAMA_BASE_URL.to_string(),
        );

        assert!(
            matches!(
                factory.assistant_for(Brain::Local, None),
                Err(Refusal::RouteNotConfigured)
            ),
            "an untouched install must refuse the local route as switched off, not for any other \
             reason"
        );
        assert!(
            matches!(
                factory.assistant_for(Brain::OpenRouter, None),
                Err(Refusal::RouteNotConfigured)
            ),
            "an untouched install must refuse the hosted route as switched off, not for any other \
             reason"
        );
    }

    // --- E. `can_serve` — the picker's own question, asked before a choice is stored -------------

    /// A loopback Ollama `/api/show`, answering the same canned body every time. Delegates to
    /// `stub_show_counting` below and drops the hit counter.
    async fn stub_show(body: serde_json::Value) -> String {
        let (base_url, _hits) = stub_show_counting(body).await;
        base_url
    }

    /// The same route as `stub_show`, with a hit counter the caller keeps — what
    /// `the_cloud_route_is_not_probed_to_see_if_it_serves` and
    /// `the_capability_question_runs_once_per_model_and_not_once_per_question` need to prove
    /// a call count, not just a value.
    async fn stub_show_counting(
        body: serde_json::Value,
    ) -> (String, std::sync::Arc<std::sync::atomic::AtomicUsize>) {
        let hits = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counted = hits.clone();
        let app = axum::Router::new().route(
            "/api/show",
            axum::routing::post(move || {
                let body = body.clone();
                let counted = counted.clone();
                async move {
                    counted.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    axum::Json(body)
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        (format!("http://{address}"), hits)
    }

    /// A window far below `local_agent::CAPABILITY_REQUIREMENT.context_tokens` (16384).
    fn small_window_body() -> serde_json::Value {
        serde_json::json!({
            "model_info": {
                "general.architecture": "qwen2",
                "qwen2.context_length": 2048
            },
            "capabilities": ["completion"]
        })
    }

    /// A window comfortably above `local_agent::CAPABILITY_REQUIREMENT.context_tokens` (16384).
    fn large_window_body() -> serde_json::Value {
        serde_json::json!({
            "model_info": {
                "general.architecture": "qwen2",
                "qwen2.context_length": 32768
            },
            "capabilities": ["completion"]
        })
    }

    #[tokio::test]
    async fn the_factory_refuses_a_model_whose_window_is_too_small() {
        let base_url = stub_show(small_window_body()).await;
        let factory = ConfiguredAssistants::new(
            Some("qwen3:8b".to_string()),
            None,
            None,
            "http://127.0.0.1:8791".to_string(),
            "token".to_string(),
            test_pool().await,
            base_url,
        );

        let result = factory.can_serve(Brain::Local, "qwen3:8b").await;

        match result {
            Err(Refusal::CannotServe(reason)) => {
                assert!(
                    reason.contains("2048"),
                    "must name what the model has: {reason}"
                );
                assert!(
                    reason.contains(
                        &crate::models::local_agent::CAPABILITY_REQUIREMENT
                            .context_tokens
                            .to_string()
                    ),
                    "must name what the role needs: {reason}"
                );
            }
            other => panic!(
                "a window far below the local turn's requirement must refuse with the picker's \
                 own sentence, got {other:?}"
            ),
        }
    }

    #[tokio::test]
    async fn the_factory_accepts_a_model_the_machine_serves() {
        let base_url = stub_show(large_window_body()).await;
        let factory = ConfiguredAssistants::new(
            Some("qwen3:8b".to_string()),
            None,
            None,
            "http://127.0.0.1:8791".to_string(),
            "token".to_string(),
            test_pool().await,
            base_url,
        );

        let result = factory.can_serve(Brain::Local, "qwen3:8b").await;

        assert!(
            result.is_ok(),
            "a window well above the local turn's requirement must serve: {result:?}"
        );
    }

    #[tokio::test]
    async fn the_cloud_route_is_not_probed_to_see_if_it_serves() {
        let (base_url, hits) = stub_show_counting(large_window_body()).await;
        let factory = ConfiguredAssistants::new(
            Some("qwen3:8b".to_string()),
            Some("gpt-oss".to_string()),
            Some("key".to_string()),
            "http://127.0.0.1:8791".to_string(),
            "token".to_string(),
            test_pool().await,
            base_url,
        );

        let result = factory.can_serve(Brain::Cloud, "whatever-cli-model").await;

        assert!(
            matches!(result, Err(Refusal::NotServedByThisFactory)),
            "the agent CLI is not a served model and must refuse wrong-door, not probe: {result:?}"
        );
        assert_eq!(
            hits.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "Brain::Cloud must never touch the network to answer can_serve"
        );
    }

    #[tokio::test]
    async fn the_capability_question_runs_once_per_model_and_not_once_per_question() {
        let (base_url, hits) = stub_show_counting(large_window_body()).await;
        let factory = ConfiguredAssistants::new(
            Some("qwen3:8b".to_string()),
            None,
            None,
            "http://127.0.0.1:8791".to_string(),
            "token".to_string(),
            test_pool().await,
            base_url,
        );

        let _ = factory.can_serve(Brain::Local, "qwen3:8b").await;
        let _ = factory.can_serve(Brain::Local, "qwen3:8b").await;

        assert_eq!(
            hits.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "two asks for the same model must probe the network once, not twice — \
             DiscoveryCache's own job"
        );
    }

    /// A loopback OpenRouter catalogue, answering the same canned body every time over `GET
    /// /models` — the route `capabilities::discover_openai_compatible` reads, the same idiom
    /// `stub_show_counting` above uses for Ollama's own `POST /api/show`.
    async fn stub_models_counting(
        body: serde_json::Value,
    ) -> (String, std::sync::Arc<std::sync::atomic::AtomicUsize>) {
        let hits = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counted = hits.clone();
        let app = axum::Router::new().route(
            "/models",
            axum::routing::get(move || {
                let body = body.clone();
                let counted = counted.clone();
                async move {
                    counted.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    axum::Json(body)
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        (format!("http://{address}"), hits)
    }

    /// `can_serve` must not route a hosted brain through `discover_ollama_as` against the LOCAL
    /// Ollama. A local `/api/show` stub with its own hit counter is asked about a HOSTED brain —
    /// the counter must stay at zero. The positive half (a hosted probe lands on the hosted stub)
    /// is asserted alongside via `with_hosted_base_url`, so this proves the ROUTE was followed
    /// rather than the local one skipped for an unrelated reason (a hosted key IS stored here).
    #[tokio::test]
    async fn a_hosted_model_is_not_probed_against_local_ollama() {
        let (local_base_url, local_hits) = stub_show_counting(large_window_body()).await;
        let (hosted_base_url, hosted_hits) =
            stub_models_counting(serde_json::json!({ "data": [] })).await;
        let factory = ConfiguredAssistants::new(
            Some("qwen3:8b".to_string()),
            Some("anthropic/claude-sonnet-4.5".to_string()),
            Some("key".to_string()),
            "http://127.0.0.1:8791".to_string(),
            "token".to_string(),
            test_pool().await,
            local_base_url,
        )
        .with_hosted_base_url(hosted_base_url);

        let _ = factory
            .can_serve(Brain::OpenRouter, "anthropic/claude-sonnet-4.5")
            .await;

        assert_eq!(
            local_hits.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "a hosted pick must never probe the local Ollama — can_serve(OpenRouter, _) asked \
             the wrong service before this fix, and this counter is what would have caught it"
        );
        assert_eq!(
            hosted_hits.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "a hosted pick must reach the hosted catalogue exactly once"
        );
    }

    // --- F. which model actually goes on the wire ------------------------------------------------

    /// A loopback `/chat/completions` that KEEPS the request bodies it was sent, answering the one
    /// shape `openai_compatible::assistant_message` reads. The hosted sibling of `stub_show_counting`
    /// above: that one counts calls because the fact under test is how many, this one records them
    /// because the fact under test is what was asked.
    async fn stub_completions_recording() -> (
        String,
        std::sync::Arc<std::sync::Mutex<Vec<serde_json::Value>>>,
    ) {
        let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let recorded = seen.clone();
        let app = axum::Router::new().route(
            "/chat/completions",
            axum::routing::post(move |axum::Json(body): axum::Json<serde_json::Value>| {
                let recorded = recorded.clone();
                async move {
                    recorded
                        .lock()
                        .expect("the stub's recorder is never held across an await")
                        .push(body);
                    axum::Json(serde_json::json!({
                        "choices": [{ "message": { "content": "ok" } }]
                    }))
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        (format!("http://{address}"), seen)
    }

    /// The safety proof for the menu carrying hosted rows the config file wrote itself.
    ///
    /// A hand-written hosted menu entry could name a model the daemon never built a client for, so
    /// a person picks one model and a different one answers, silently. This asserts it at the
    /// seam: `resolve_model` returns `pinned.unwrap_or(configured)` and `assistant_for` builds the
    /// `OpenAiCompatibleChat` out of that, so the model on the wire is the one that was picked.
    ///
    /// End-to-end through `verdict` — one exchange, no tools — rather than an assertion about
    /// `resolve_model` alone (covered by `a_model_pinned_on_the_conversation_beats_the_configured_one`):
    /// the fact worth pinning is what reaches the endpoint.
    #[tokio::test]
    async fn a_pinned_hosted_model_beats_the_configured_one_on_the_hosted_route() {
        let (hosted_base_url, seen) = stub_completions_recording().await;
        let factory = ConfiguredAssistants::new(
            None,
            Some("anthropic/claude-sonnet-4.5".to_string()),
            Some("key".to_string()),
            "http://127.0.0.1:8791".to_string(),
            "token".to_string(),
            test_pool().await,
            crate::execution::runner::OLLAMA_BASE_URL.to_string(),
        )
        .with_hosted_base_url(hosted_base_url);

        let assistant = factory
            .assistant_for(Brain::OpenRouter, Some("openai/gpt-5.6"))
            .expect("a hosted route with a model and a key configured serves");
        assistant
            .verdict("hello")
            .await
            .expect("the stub answers the shape the reader consumes");

        let bodies = seen
            .lock()
            .expect("the stub's recorder is never held across an await");
        assert_eq!(bodies.len(), 1, "expected exactly one exchange: {bodies:?}");
        assert_eq!(
            bodies[0].pointer("/model").and_then(|value| value.as_str()),
            Some("openai/gpt-5.6"),
            "the PINNED model must be the one on the wire; the configured default answering here \
             is the silent swap that kept hosted rows out of the config file"
        );
    }

    // --- F2. Hosted providers: Gemini API beside OpenRouter -----------------------------------

    /// What a provider stub saw: the `Authorization` header (if any) and the JSON body.
    type SeenRequests = std::sync::Arc<std::sync::Mutex<Vec<(Option<String>, serde_json::Value)>>>;

    /// A loopback `/chat/completions` that keeps the bearer header AND the body of every request.
    /// `stub_completions_recording` keeps bodies only; the provider-isolation tests need to know
    /// which KEY reached which base, so the header is the fact under test here.
    async fn stub_completions_with_auth() -> (String, SeenRequests) {
        let seen: SeenRequests = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let recorded = seen.clone();
        let app = axum::Router::new().route(
            "/chat/completions",
            axum::routing::post(
                move |headers: axum::http::HeaderMap,
                      axum::Json(body): axum::Json<serde_json::Value>| {
                    let recorded = recorded.clone();
                    async move {
                        let auth = headers
                            .get("authorization")
                            .and_then(|value| value.to_str().ok())
                            .map(str::to_string);
                        recorded
                            .lock()
                            .expect("the stub's recorder is never held across an await")
                            .push((auth, body));
                        axum::Json(serde_json::json!({
                            "choices": [{ "message": { "content": "ok" } }]
                        }))
                    }
                },
            ),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        (format!("http://{address}"), seen)
    }

    /// A factory with the hosted route switched on (a configured hosted model) and each provider's
    /// base pointed at its own stub. `openrouter_key`/`google_key` are what is "stored".
    /// The base seam is `testkit`-gated like `with_hosted_base_url`.
    async fn provider_factory(
        openrouter_key: Option<&str>,
        google_key: Option<&str>,
        openrouter_base: &str,
        gemini_base: &str,
    ) -> ConfiguredAssistants {
        ConfiguredAssistants::new(
            None,
            Some("anthropic/claude-sonnet-4.5".to_string()),
            openrouter_key.map(str::to_string),
            "http://127.0.0.1:8791".to_string(),
            "token".to_string(),
            test_pool().await,
            crate::execution::runner::OLLAMA_BASE_URL.to_string(),
        )
        .with_gemini_key(google_key.map(str::to_string))
        .with_hosted_base_url(openrouter_base.to_string())
        .with_gemini_base_url(gemini_base.to_string())
    }

    /// Runs one tool-offering turn on `assistant` so the stub sees the full request.
    async fn run_one_turn(assistant: &crate::models::local_agent::LocalAssistant) {
        let taint = std::sync::atomic::AtomicBool::new(false);
        assistant
            .answer(&[], "hello", &taint)
            .await
            .expect("the stub answers the shape the reader consumes");
    }

    fn refusal_text(
        result: Result<std::sync::Arc<crate::models::local_agent::LocalAssistant>, Refusal>,
    ) -> String {
        result
            .err()
            .expect("this pick must be refused")
            .message(Brain::OpenRouter)
    }

    /// A `gemini-api/` pick builds the Gemini client against the Gemini base with the
    /// Google key, offers exactly `HOSTED_TOOLS`, and puts the bare model id on the wire. With no
    /// Google key stored it refuses by name, even when an OpenRouter key is stored.
    #[tokio::test]
    async fn gemini_api_pick_resolves_gemini_client_with_hosted_tools_and_refuses_without_key() {
        let (openrouter_base, openrouter_seen) = stub_completions_with_auth().await;
        let (gemini_base, gemini_seen) = stub_completions_with_auth().await;

        let factory =
            provider_factory(None, Some("google-key"), &openrouter_base, &gemini_base).await;
        let assistant = factory
            .assistant_for(Brain::OpenRouter, Some("gemini-api/gemini-2.5-flash"))
            .unwrap_or_else(|refusal| {
                panic!("a Google key alone serves a gemini-api pick: {refusal:?}")
            });
        run_one_turn(&assistant).await;

        {
            let seen = gemini_seen.lock().unwrap();
            assert_eq!(
                seen.len(),
                1,
                "exactly one exchange on the Gemini base: {seen:?}"
            );
            let (auth, body) = &seen[0];
            assert_eq!(auth.as_deref(), Some("Bearer google-key"));
            assert_eq!(
                body.pointer("/model").and_then(|value| value.as_str()),
                Some("gemini-2.5-flash"),
                "the provider prefix is NucleOS's and must not reach Google"
            );
            let mut offered: Vec<String> = body["tools"]
                .as_array()
                .expect("a hosted turn offers its tools")
                .iter()
                .map(|schema| schema["function"]["name"].as_str().unwrap().to_string())
                .collect();
            offered.sort();
            let mut expected: Vec<String> = crate::mcp_tools::HOSTED_TOOLS
                .iter()
                .map(|name| name.to_string())
                .collect();
            expected.sort();
            assert_eq!(
                offered, expected,
                "the Gemini route gets HOSTED_TOOLS and nothing more"
            );
        }
        assert!(
            openrouter_seen.lock().unwrap().is_empty(),
            "a gemini-api pick must never reach OpenRouter"
        );

        // No Google key: refuses, naming Gemini, and touches no network.
        let keyless =
            provider_factory(Some("openrouter-key"), None, &openrouter_base, &gemini_base).await;
        let text = refusal_text(
            keyless.assistant_for(Brain::OpenRouter, Some("gemini-api/gemini-2.5-flash")),
        );
        assert!(
            text.to_lowercase().contains("gemini"),
            "the refusal must name Gemini, got: {text}"
        );
        assert_ne!(
            text, HOSTED_KEY_MISSING,
            "the OpenRouter sentence would send the operator to the wrong key"
        );
        assert_eq!(
            gemini_seen.lock().unwrap().len(),
            1,
            "no new Gemini request"
        );
        assert!(openrouter_seen.lock().unwrap().is_empty());
    }

    /// The provider is decided on the RESOLVED model. A configured default of `gemini-api/x`
    /// with no pin is a Gemini pick: it refuses by name without a Google key, even with an
    /// OpenRouter key, and with a Google key it builds the Gemini client. Never OpenRouter.
    #[tokio::test]
    async fn a_gemini_default_model_with_no_pin_never_reaches_openrouter() {
        let (openrouter_base, openrouter_seen) = stub_completions_with_auth().await;
        let (gemini_base, gemini_seen) = stub_completions_with_auth().await;
        let factory = |openrouter_key: Option<&str>, google_key: Option<&str>| {
            let (openrouter_base, gemini_base) = (openrouter_base.clone(), gemini_base.clone());
            let (openrouter_key, google_key) = (
                openrouter_key.map(str::to_string),
                google_key.map(str::to_string),
            );
            async move {
                ConfiguredAssistants::new(
                    None,
                    Some("gemini-api/x".to_string()),
                    openrouter_key,
                    "http://127.0.0.1:8791".to_string(),
                    "token".to_string(),
                    test_pool().await,
                    crate::execution::runner::OLLAMA_BASE_URL.to_string(),
                )
                .with_gemini_key(google_key)
                .with_hosted_base_url(openrouter_base)
                .with_gemini_base_url(gemini_base)
            }
        };

        // No Google key: refuses by name, even with an OpenRouter key stored.
        let keyless = factory(Some("openrouter-key"), None).await;
        let text = refusal_text(keyless.assistant_for(Brain::OpenRouter, None));
        assert!(
            text.to_lowercase().contains("gemini"),
            "the refusal must name Gemini, got: {text}"
        );
        assert_ne!(text, HOSTED_KEY_MISSING);

        // A Google key: the Gemini client, on the Gemini base, with the bare model id.
        let keyed = factory(Some("openrouter-key"), Some("google-key")).await;
        let assistant = keyed
            .assistant_for(Brain::OpenRouter, None)
            .unwrap_or_else(|refusal| {
                panic!("a Google key serves a gemini-api default: {refusal:?}")
            });
        run_one_turn(&assistant).await;

        let seen = gemini_seen.lock().unwrap();
        assert_eq!(seen.len(), 1, "exactly one exchange on Google: {seen:?}");
        assert_eq!(seen[0].0.as_deref(), Some("Bearer google-key"));
        assert_eq!(
            seen[0].1.pointer("/model").and_then(|value| value.as_str()),
            Some("x")
        );
        assert!(
            openrouter_seen.lock().unwrap().is_empty(),
            "a gemini-api default must never reach OpenRouter"
        );
    }

    /// Provider isolation: each key goes only to its own base, neither provider borrows the
    /// other's key, and a hosted chat with no pin uses OpenRouter.
    #[tokio::test]
    async fn hosted_providers_never_share_a_key() {
        let (openrouter_base, openrouter_seen) = stub_completions_with_auth().await;
        let (gemini_base, gemini_seen) = stub_completions_with_auth().await;

        // Only the Google key: a gemini-api pick works, an OpenRouter pick refuses by name.
        let google_only =
            provider_factory(None, Some("google-key"), &openrouter_base, &gemini_base).await;
        let assistant = google_only
            .assistant_for(Brain::OpenRouter, Some("gemini-api/gemini-2.5-pro"))
            .unwrap_or_else(|refusal| panic!("Google key alone serves gemini-api: {refusal:?}"));
        run_one_turn(&assistant).await;
        let text =
            refusal_text(google_only.assistant_for(Brain::OpenRouter, Some("openai/gpt-5.6")));
        assert!(
            text.to_lowercase().contains("openrouter"),
            "an OpenRouter pick without the OpenRouter key must name OpenRouter, got: {text}"
        );

        // Only the OpenRouter key: an OpenRouter pick works, a gemini-api pick refuses by name.
        let openrouter_only =
            provider_factory(Some("openrouter-key"), None, &openrouter_base, &gemini_base).await;
        let assistant = openrouter_only
            .assistant_for(Brain::OpenRouter, Some("openai/gpt-5.6"))
            .unwrap_or_else(|refusal| {
                panic!("OpenRouter key alone serves openrouter: {refusal:?}")
            });
        run_one_turn(&assistant).await;
        let text = refusal_text(
            openrouter_only.assistant_for(Brain::OpenRouter, Some("gemini-api/gemini-2.5-pro")),
        );
        assert!(
            text.to_lowercase().contains("gemini"),
            "a gemini-api pick without the Google key must name Gemini, got: {text}"
        );

        // Both keys, no pin: the configured model on OpenRouter.
        let both = provider_factory(
            Some("openrouter-key"),
            Some("google-key"),
            &openrouter_base,
            &gemini_base,
        )
        .await;
        let assistant = both
            .assistant_for(Brain::OpenRouter, None)
            .expect("an unpinned hosted chat serves on OpenRouter");
        run_one_turn(&assistant).await;

        let gemini = gemini_seen.lock().unwrap();
        assert_eq!(
            gemini.len(),
            1,
            "only the one gemini-api turn reached Google: {gemini:?}"
        );
        assert_eq!(gemini[0].0.as_deref(), Some("Bearer google-key"));

        let openrouter = openrouter_seen.lock().unwrap();
        assert_eq!(
            openrouter.len(),
            2,
            "the openrouter pick and the unpinned turn: {openrouter:?}"
        );
        for (auth, _) in openrouter.iter() {
            assert_eq!(
                auth.as_deref(),
                Some("Bearer openrouter-key"),
                "the Google key must never be sent to OpenRouter"
            );
        }
        assert_eq!(
            openrouter[1]
                .1
                .pointer("/model")
                .and_then(|value| value.as_str()),
            Some("anthropic/claude-sonnet-4.5"),
            "no pin keeps the configured OpenRouter model"
        );
    }

    // --- G. Which local engine answers the local route -------------------------------------------

    /// A loopback stand-in for whatever local server the operator actually runs, answering BOTH
    /// dialects on ONE address: Ollama's `POST /api/chat`, with a hit counter, and the
    /// OpenAI-compatible `POST /chat/completions`, recording the bodies it was sent.
    ///
    /// Both dialects share one address because `local_base_url` is a SINGLE value: a counter on a
    /// second address could never be incremented, so co-hosting is what lets the zero mean
    /// something — a local turn that dialled Ollama as well as the OpenAI server is counted.
    async fn stub_both_local_dialects() -> (
        String,
        std::sync::Arc<std::sync::atomic::AtomicUsize>,
        std::sync::Arc<std::sync::Mutex<Vec<serde_json::Value>>>,
    ) {
        let ollama_hits = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counted = ollama_hits.clone();
        let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let recorded = seen.clone();
        let app = axum::Router::new()
            .route(
                "/api/chat",
                axum::routing::post(move || {
                    let counted = counted.clone();
                    async move {
                        counted.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                        axum::Json(serde_json::json!({
                            "message": { "role": "assistant", "content": "ok" }
                        }))
                    }
                }),
            )
            .route(
                "/chat/completions",
                axum::routing::post(move |axum::Json(body): axum::Json<serde_json::Value>| {
                    let recorded = recorded.clone();
                    async move {
                        recorded
                            .lock()
                            .expect("the stub's recorder is never held across an await")
                            .push(body);
                        axum::Json(serde_json::json!({
                            "choices": [{ "message": { "content": "ok" } }]
                        }))
                    }
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        (format!("http://{address}"), ollama_hits, seen)
    }

    /// The discovery half of `stub_both_local_dialects` above: one address answering BOTH
    /// capability routes — Ollama's `POST /api/show` and the OpenAI-compatible `GET /models`,
    /// which is what `capabilities::discover_openai_compatible` actually requests — each with its own
    /// counter, and co-hosted for the same reason that stub co-hosts its two.
    async fn stub_both_local_catalogues(
        catalogue: serde_json::Value,
    ) -> (
        String,
        std::sync::Arc<std::sync::atomic::AtomicUsize>,
        std::sync::Arc<std::sync::atomic::AtomicUsize>,
    ) {
        let show_hits = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counted_show = show_hits.clone();
        let models_hits = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counted_models = models_hits.clone();
        let app = axum::Router::new()
            .route(
                "/api/show",
                axum::routing::post(move || {
                    let counted_show = counted_show.clone();
                    async move {
                        counted_show.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                        axum::Json(large_window_body())
                    }
                }),
            )
            .route(
                "/models",
                axum::routing::get(move || {
                    let catalogue = catalogue.clone();
                    let counted_models = counted_models.clone();
                    async move {
                        counted_models.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                        axum::Json(catalogue)
                    }
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        (format!("http://{address}"), show_hits, models_hits)
    }

    /// `local_engine: openai_compatible` must change where the turn goes: `assistant_for`'s
    /// `Brain::Local` arm must not build an `OllamaChat` against the CONSTANT
    /// `runner::OLLAMA_BASE_URL` whatever the operator wrote.
    ///
    /// The zero on the Ollama counter carries the proof. A route that dialled BOTH servers would
    /// answer correctly and still be wrong: the second request is a whole turn sent to a service
    /// this install may have deliberately stopped running.
    #[tokio::test]
    async fn a_local_turn_reaches_the_configured_openai_compatible_server_and_never_the_ollama_wire()
     {
        let (base_url, ollama_hits, seen) = stub_both_local_dialects().await;
        let factory = ConfiguredAssistants::new(
            Some("qwen3-coder-30b".to_string()),
            None,
            None,
            "http://127.0.0.1:8791".to_string(),
            "token".to_string(),
            test_pool().await,
            base_url,
        )
        .with_local_engine(crate::config::LocalEngine::OpenAiCompatible, None);

        let assistant = factory
            .assistant_for(Brain::Local, None)
            .expect("a local route with a model configured serves");
        assistant
            .verdict("hello")
            .await
            .expect("the stub answers the shape the reader consumes");

        let bodies = seen
            .lock()
            .expect("the stub's recorder is never held across an await");
        assert_eq!(bodies.len(), 1, "expected exactly one exchange: {bodies:?}");
        assert_eq!(
            bodies[0].pointer("/model").and_then(|value| value.as_str()),
            Some("qwen3-coder-30b"),
            "the configured local model must be the one on the OpenAI-compatible wire"
        );
        assert_eq!(
            ollama_hits.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "an OpenAI-engined local route must never touch Ollama's own /api/chat — dialling \
             both is a second turn nobody asked for, not a harmless extra request"
        );
    }

    /// The "an existing install keeps working" guard: an install with no `local_engine` line must
    /// keep going to Ollama at `local_base_url`, not default to OpenAI or require an engine to be
    /// declared before the route serves.
    #[tokio::test]
    async fn the_local_route_is_still_ollama_when_no_engine_is_configured() {
        let (base_url, ollama_hits, seen) = stub_both_local_dialects().await;
        // No `.with_local_engine(..)` call at all: this is the untouched install.
        let factory = ConfiguredAssistants::new(
            Some("qwen3:8b".to_string()),
            None,
            None,
            "http://127.0.0.1:8791".to_string(),
            "token".to_string(),
            test_pool().await,
            base_url,
        );

        let assistant = factory
            .assistant_for(Brain::Local, None)
            .expect("a local route with a model configured serves");
        assistant
            .verdict("hello")
            .await
            .expect("the stub answers the shape the reader consumes");

        assert_eq!(
            ollama_hits.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "an install that never named an engine must still reach Ollama's /api/chat exactly \
             once"
        );
        assert!(
            seen.lock()
                .expect("the stub's recorder is never held across an await")
                .is_empty(),
            "and must not also speak the OpenAI dialect on the side"
        );
    }

    /// The menu's half of the same fact, one layer below the turn: `declared_one` asks Ollama's
    /// `POST /api/show` for every `Brain::Local` model, so an OpenAI-engined install would have
    /// every local model probed against a service it does not run; that probe fails closed and the
    /// picker would refuse models the configured server serves.
    ///
    /// Asserted as a pair, not as a single positive: the `/api/show` counter sits on the SAME
    /// address as the catalogue, so a route that probed both would be caught here rather than
    /// passing on the strength of its second attempt.
    #[tokio::test]
    async fn a_local_model_is_discovered_against_the_openai_compatible_models_route() {
        let (base_url, show_hits, models_hits) = stub_both_local_catalogues(serde_json::json!({
            "data": [{
                "id": "qwen3-coder-30b",
                "context_length": 32768,
                "supported_parameters": ["tools"],
                "architecture": { "input_modalities": ["text"] }
            }]
        }))
        .await;
        let factory = ConfiguredAssistants::new(
            Some("qwen3-coder-30b".to_string()),
            None,
            None,
            "http://127.0.0.1:8791".to_string(),
            "token".to_string(),
            test_pool().await,
            base_url,
        )
        .with_local_engine(crate::config::LocalEngine::OpenAiCompatible, Some(32_768));

        let _ = factory.can_serve(Brain::Local, "qwen3-coder-30b").await;

        assert_eq!(
            models_hits.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "an OpenAI-engined local route must read the server's own catalogue at {{base}}/models \
             exactly once"
        );
        assert_eq!(
            show_hits.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "and must never ask Ollama's /api/show about a model that server has never heard of — \
             that probe fails closed and takes the local rows out of the menu"
        );
    }

    /// A refused engine must leave the local route OFF, not half on. `ModelsConfig::local_engine()`
    /// refuses three ways — an engine name nobody serves, `openai_compatible` with no address, an address off
    /// this machine — and `main.rs` answers each by building the factory with `local_model: None`,
    /// which is the route-off state this crate already has a vocabulary for.
    ///
    /// There must be no fallback that quietly serves the route through Ollama anyway: the operator
    /// asked for a specific server, and their turns would go somewhere else. A disabled route says
    /// so, in the sentence `http.rs` compares against.
    #[tokio::test]
    async fn a_refused_local_engine_leaves_the_local_route_refusing_rather_than_served() {
        // Exactly what `main.rs` passes when `ModelsConfig::local_engine()` returned `Err`: no
        // local model. The hosted route is configured beside it, so what is asserted below is this
        // route being off and not a factory that was handed nothing at all.
        let factory = ConfiguredAssistants::new(
            None,
            Some("anthropic/claude-sonnet-4.5".to_string()),
            Some("key".to_string()),
            "http://127.0.0.1:8791".to_string(),
            "token".to_string(),
            test_pool().await,
            crate::execution::runner::OLLAMA_BASE_URL.to_string(),
        );

        assert_eq!(
            factory.serves(Brain::Local),
            Err(Refusal::RouteNotConfigured),
            "a local engine this daemon refused must leave the route disabled — serving it from \
             the default engine would answer a turn from a server the operator did not name"
        );
    }
}

/// `cli_runner` and the agy row.
#[cfg(test)]
mod agy_runner_tests {
    use super::*;
    use crate::engines::agy_test_support::agy_gate;

    const AGY_MODEL: &str = "agy/gemini-3.8-flash-high";

    /// No Claude or Codex wired in: the agy runner must not depend on `with_agent_clis`.
    async fn assistants() -> ConfiguredAssistants {
        ConfiguredAssistants::new(
            None,
            None,
            None,
            "http://127.0.0.1:8791".to_string(),
            "token".to_string(),
            crate::testdb::fresh_pool().await,
            crate::execution::runner::OLLAMA_BASE_URL.to_string(),
        )
    }

    #[tokio::test]
    async fn cli_runner_returns_agy_runner_for_agy_row_when_on() {
        let _gate = agy_gate(true);
        let assistants = assistants().await;

        for pinned in [Some(AGY_MODEL), None] {
            let runner = assistants
                .cli_runner("agy", pinned)
                .unwrap_or_else(|| panic!("an enabled agy row has a runner (pinned {pinned:?})"));
            // Neither the Claude CLI's marker nor Codex's.
            assert!(!runner.honours_max_budget());
            assert!(runner.codex_pins().is_none());
        }
        // The other rows are unchanged: no Claude or Codex was wired in, so none is handed out.
        assert!(assistants.cli_runner("claude", None).is_none());
        assert!(assistants.cli_runner("codex", None).is_none());
    }

    #[tokio::test]
    async fn cli_runner_none_for_agy_row_when_off() {
        let _gate = agy_gate(false);
        let assistants = assistants().await;

        assert!(assistants.cli_runner("agy", Some(AGY_MODEL)).is_none());
        assert!(assistants.cli_runner("agy", None).is_none());
    }
}
