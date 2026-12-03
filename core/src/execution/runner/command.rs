//! The `CommandRunner` trait every model backend implements, and the prompt helpers they share.

use super::*;

#[async_trait]
pub trait CommandRunner: Send + Sync {
    /// Runs one `claude -p` invocation. `cwd`, when set, is the run's working directory.
    /// `session_tx` receives the `session_id` the instant the CLI's `init` message is parsed.
    ///
    /// `transcript` accumulates stdout as it arrives and is the ONLY way a caller sees any of it
    /// when the run does not end normally: `runs.rs` drops this future on its wall-clock timeout,
    /// destroying the returned `RunOutcome` with it.
    async fn run_prompt(
        &self,
        request: RunRequest,
        session_tx: UnboundedSender<String>,
        transcript: std::sync::Arc<std::sync::Mutex<String>>,
    ) -> std::io::Result<RunOutcome>;

    /// Runs a prompt while also mirroring the latest known context fill.
    ///
    /// The CLI runner overrides this so `runs.rs` keeps the number when its wall clock drops the future.
    async fn run_prompt_with_context_fill(
        &self,
        request: RunRequest,
        session_tx: UnboundedSender<String>,
        transcript: std::sync::Arc<std::sync::Mutex<String>>,
        _context_fill: std::sync::Arc<std::sync::Mutex<Option<i64>>>,
    ) -> std::io::Result<RunOutcome> {
        self.run_prompt(request, session_tx, transcript).await
    }

    /// Runs a prompt while also reporting where one turn ends and the next begins.
    ///
    /// Only `Some` for a process meant to serve more than one turn; the default never learns that
    /// turns exist. A channel, because a caller must act on a turn while its process still runs.
    async fn run_prompt_with_turns(
        &self,
        request: RunRequest,
        session_tx: UnboundedSender<String>,
        transcript: std::sync::Arc<std::sync::Mutex<String>>,
        context_fill: std::sync::Arc<std::sync::Mutex<Option<i64>>>,
        _turns: Option<UnboundedSender<TurnEvent>>,
    ) -> std::io::Result<RunOutcome> {
        self.run_prompt_with_context_fill(request, session_tx, transcript, context_fill)
            .await
    }

    /// The per-role model for a job node's stage, or `None` for the runner's own model.
    fn model_for_stage(&self, _stage: Option<&str>) -> Option<String> {
        None
    }

    /// The per-role reasoning effort, or `None` for the CLI's own default. Defaulted for the same
    /// reason as `model_for_stage`, and only the stage the CLI runner configures answers `Some`.
    fn effort_for_stage(&self, _stage: Option<&str>) -> Option<String> {
        None
    }

    /// The llm-router this runner consults before a run, or `None` when routing is off.
    fn router(&self) -> Option<std::sync::Arc<crate::models::route_advice::Router>> {
        None
    }

    /// The engines a node's pin may name, or `None` for a bare runner that holds only itself.
    fn engines(&self) -> Option<std::sync::Arc<crate::models::route_advice::Engines>> {
        None
    }

    /// The `(sandbox, web_search)` a Codex runner pins on every launch, or `None` for any other
    /// runner. Lets a caller (and a test) see which grant a resolved launch will run under without
    /// downcasting a trait object.
    fn codex_pins(&self) -> Option<(Option<&'static str>, Option<&'static str>)> {
        None
    }

    /// Whether this runner enforces `RunRequest::max_budget_usd` on the process it launches.
    ///
    /// Defaults to `false`; only the Anthropic CLI runner answers `true`. `CodexCliRunner` refuses
    /// any request carrying a ceiling, so a launcher asks this before capping a run on its own.
    fn honours_max_budget(&self) -> bool {
        false
    }

    /// Whether this runner fires `RunRequest::request_tx` when a model request may be in flight.
    ///
    /// Defaults to `false`. A caller arms a watcher only when this is `true`: on a runner that never
    /// fires, a run that did reach a model would read as never having asked and be priced at nothing.
    fn reports_model_request(&self) -> bool {
        false
    }

    /// What this runner would itself write into the model's prompt for `request`, or `None` for a
    /// runner whose prompt this daemon does not author.
    ///
    /// `None` is the default: the counted pieces are facts about the Anthropic CLI's argument vector,
    /// so answering for another runner would attribute argv it never received.
    fn authored_prompt(
        &self,
        _request: &RunRequest,
    ) -> Option<crate::prompt_budget::AuthoredPrompt> {
        None
    }
}

/// The part of one CLI run's prompt that this daemon wrote, measured off the same values
/// [`cli_args`] puts on the command line.
///
/// Each field names a flag written there under the same condition, so there is one source of truth.
/// The schema block is priced from `mcp_config` being present (no config is a real zero), and only
/// when the schemas are SENT, not merely announced ([`schemas_are_deferred`]):
/// `RunStatusResponse::with_prompt_budget` subtracts this estimate to derive "the CLI's own" share.
pub fn authored_prompt(request: &RunRequest) -> crate::prompt_budget::AuthoredPrompt {
    crate::prompt_budget::AuthoredPrompt {
        schema_chars: match request.mcp_config {
            None => 0,
            // Announced but never sent: charged nothing, because nothing was read. This zero is a
            // different fact from the one above it, and `AuthoredPrompt::schema_chars` is where the
            // two are told apart for whoever reads the stored number.
            Some(_) if schemas_are_deferred(request) => 0,
            // The box the server was launched in, as `--box` names it: a team node's, a job
            // node's, or the unboxed server's.
            Some(_) => crate::mcp_tools::NucleosTools::advertised_box_schema_chars(&match (
                request.mcp_team_run,
                request.mcp_job,
            ) {
                (Some(node), _) => crate::mcp_tools::McpBox::Team(node),
                (None, Some(job)) => crate::mcp_tools::McpBox::JobNode(job),
                (None, None) => crate::mcp_tools::McpBox::All,
            }),
        },
        // Only counted when the flag is actually written. `Some("")` is not a state any caller
        // builds, but counting an absent value as zero and a present one by its length is what keeps
        // this in step with the `if let` in `cli_args`.
        system_prompt_chars: request.append_system_prompt.as_ref().map_or(0, String::len),
        // Empty writes NO flag — not `{}` — so an empty helper set costs nothing, and calling
        // `agents_json` on it would charge two characters for a flag that was never written.
        agents_chars: if request.agents.is_empty() {
            0
        } else {
            agents_json(&request.agents).len()
        },
        // Charged whether it travels as a positional argument or on stdin. `steerable` decides which
        // of the two, and the model reads the same characters either way.
        prompt_chars: request.prompt.len(),
    }
}

/// Whether this run's MCP tool schemas are DEFERRED — announced by name, fetched only if the model
/// asks — rather than shipped whole inside the prompt.
///
/// Asked of `denied_tools` (the list `cli_args` writes onto `--disallowedTools`), never of the
/// policy variant: `ToolSearch` is the single variable, and a run denying it by name ships every
/// schema. `ToolPolicy::None` reads as deferred, which is right since it is advertised no tools.
pub(super) fn schemas_are_deferred(request: &RunRequest) -> bool {
    // Deferral is a CAPABILITY, so the question is whether the run still has it: `ToolSearch` on
    // the denied list is the CLI being unable to fetch a schema on demand, which is the shipped
    // regime. Reading the same list the flag is built from is the whole point of asking here.
    // `flag_denials` is private to the adapter, so read the flag it feeds from the public argv.
    let args = crate::engines::adapters::claude::args::cli_args(request, "");
    let denied = args
        .iter()
        .position(|arg| arg == "--disallowedTools")
        .and_then(|at| args.get(at + 1));
    !denied.is_some_and(|list| list.split(',').any(|name| name == "ToolSearch"))
}
