//! What a run is asked to do and what it hands back: exit codes, the turn ceiling, tool policy, permissions, `RunRequest` and `RunOutcome`.

use super::*;

/// Ollama stays on loopback so local triage cannot accidentally send message bodies off-machine,
/// matching the daemon's own localhost-only transport boundary.
pub const OLLAMA_BASE_URL: &str = "http://127.0.0.1:11434";

/// Internal outcome code for a process terminated after its event stream stopped making progress.
///
/// OS exit codes cannot produce this value, so it is not mistaken for a retryable launch error.
pub const PROGRESS_TIMEOUT_EXIT_CODE: i32 = i32::MIN;

/// Internal outcome code for a process terminated for taking more turns than it was allowed.
///
/// A different diagnosis from the deadline above: this run was producing the whole time and getting
/// nowhere, which neither a wall clock nor a money check catches.
pub const TURN_CEILING_EXIT_CODE: i32 = i32::MIN + 1;

/// How many model responses one run may take before the daemon stops it.
///
/// Generous on purpose: twice the largest legitimate run measured (94 turns), so only a run that is
/// not converging reaches it. A project may move it with `max_turns` in its autopilot rules, never
/// remove it.
pub const DEFAULT_MAX_TURNS: i64 = 200;

/// PURE fold: how many model responses this stream has carried, one line at a time.
///
/// One counter for both CLIs: `codex exec` says `turn.completed` once per turn, while Claude says
/// `assistant` once per content BLOCK, so a Claude event counts once per `message.id` (a set, so
/// block order does not matter; an event with no id counts on its own). Counted from the transcript
/// because the CLI has no `--max-turns` flag.
#[derive(Debug, Default)]
pub struct TurnCounter {
    pub(super) count: i64,
    pub(super) seen: std::collections::HashSet<String>,
}

impl TurnCounter {
    /// Folds one line in, and answers whether it began a response this counter had not seen yet.
    pub fn line(&mut self, line: &str) -> bool {
        // Read through the engine's own parser: what counts as a response is a fact about its events
        // (`fold::began_a_response`), so an engine with a parser is under the ceiling with no edit here.
        let (engine, events) = super::fold::events_of(line);
        let began = super::fold::began_a_response(engine, &events, line, &mut self.seen);
        if began {
            self.count = self.count.saturating_add(1);
        }
        began
    }

    /// The responses counted so far.
    pub fn count(&self) -> i64 {
        self.count
    }
}

/// PURE: whether a run has used up the turns it was given.
///
/// `None`, zero or a negative ceiling is no ceiling: a misconfiguration must not silently stop
/// every run before its first answer.
pub fn over_turn_ceiling(turns: i64, ceiling: Option<i64>) -> bool {
    matches!(ceiling, Some(ceiling) if ceiling > 0 && turns >= ceiling)
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RunUsage {
    pub input_tokens: Option<i64>,
    pub output_tokens: Option<i64>,
    pub cache_read_tokens: Option<i64>,
    /// Tokens billed to WRITE the cache, at 1.25x or 2x base input depending on the TTL asked for.
    ///
    /// Separate from `cache_read_tokens`: reads mean the prefix was found, writes that it was paid for.
    pub cache_creation_tokens: Option<i64>,
    pub num_turns: Option<i64>,
}

// `cost_usd` is an `f64`, which is not `Eq`, so `RunOutcome` can only derive `PartialEq`.
#[derive(Debug, Clone, PartialEq)]
pub struct RunOutcome {
    pub exit_code: i32,
    pub stdout: String,
    pub stderr: String,
    /// Captured from the CLI's initial `stream-json` `init` message — known as soon as the
    /// run starts, so it survives a run terminated mid-flight (cancel / timeout / awaiting_approval).
    pub session_id: Option<String>,
    /// Captured from the CLI's final `result` message — only known when the run ends.
    pub cost_usd: Option<f64>,
    pub input_tokens: Option<i64>,
    pub output_tokens: Option<i64>,
    pub cache_read_tokens: Option<i64>,
    pub cache_creation_tokens: Option<i64>,
    pub num_turns: Option<i64>,
    /// Whether the CLI summarised its own context at some point during this run.
    ///
    /// Carried because it cannot be derived from the numbers: a compacted turn's fill is just lower.
    pub compacted: bool,
    /// Whether the run reached the point a model request may be in flight (the CLI's `init`).
    ///
    /// The terminal write repairs `runs.model_requested_at` from it. `false` from a runner that
    /// cannot tell is harmless: an unarmed run is priced by the estimate.
    pub model_requested: bool,
}

/// Barrier 1 of the two-barrier tool model: a restriction the CLI enforces on itself, so it holds
/// where the `PreToolUse` hook cannot. The hook is COOPERATIVE — it only runs if the
/// `.claude/settings.json` resolved from the run's working directory registers it — so it is not a
/// tool boundary on its own.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToolPolicy {
    /// Every tool the CLI offers, governed at runtime by the hook + classifier.
    Unrestricted,
    /// Only the NucleOS MCP server: every built-in denied, every ambient MCP server dropped.
    McpOnly,
    /// No tools at all. The run reads its prompt and answers; it cannot reach the filesystem, the
    /// shell, or the network. This is what lets a run process untrusted third-party content at all,
    /// and it is the CLI's own refusal rather than a hook's cooperation.
    None,
}

/// Which `--permission-mode` the CLI is launched with, and NOTHING else.
///
/// One value where two booleans used to race. `plan_only` and `classifier_governs_tools` could both
/// be true, so `cli_args` had an `else if` deciding which of them got to write the flag — and the
/// test that pinned that order (`plan_only_outranks_the_classifier_permission_surface`) said in its
/// own words that "order is not where a safety property belongs". It is not there any more: a run
/// that must not act cannot be handed `bypassPermissions` because there is one field and it holds
/// one value, chosen once, at the call that starts the run.
///
/// Deliberately NOT `chats::PermissionMode`, which has six values and is the CONVERSATION's
/// policy. `Manual`, `Auto` and `DontAsk` all three project onto `Default` here, because what
/// separates them lives in the `PreToolUse` hook and not on a command line. Keeping the two types
/// apart is what stops somebody answering one question with the other.
///
/// Called `Default` and not `Auto` so nobody has to wonder why an autopilot run carries a
/// conversation's policy: it is the rung with no elevation, which is what every run that is not a
/// chat turn wants.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Permission {
    /// No elevation: the CLI decides nothing on its own and the hook decides everything.
    Default,
    /// Edits in scope go through without asking; everything else still asks.
    AcceptEdits,
    /// The run answers with a plan. It is how a run is made unable to act — a catch-up run,
    /// recovering a schedule the machine slept through, is forced into it precisely because nobody
    /// chose for it to run NOW.
    Plan,
    /// The CLI's permission barrier stands down, on the strength of the classifier taking over.
    ///
    /// Only built where that classifier is verified present (`autopilot::classifier_hook_is_wired`);
    /// otherwise nothing governs the run.
    Bypass,
}

impl Permission {
    /// The spelling the CLI accepts, MEASURED rather than chosen.
    ///
    /// ```text
    /// $ claude --version   -> 2.1.260 (Claude Code)
    /// $ claude --help      -> --permission-mode <mode>  (choices: "acceptEdits", "auto",
    ///                           "bypassPermissions", "manual", "dontAsk", "plan")
    /// ```
    ///
    /// **`default` is not on that list**, which is why `Default` writes `manual`: the documentation
    /// calls this rung `default` and the command line does not accept the word. Writing it would
    /// have failed the start of every run this daemon launches.
    ///
    /// **And no mode of this house ever writes `auto`.** That one is the CLI's OWN classifier
    /// model, a second opinion nobody here reconciled with the classifier this daemon runs; asking
    /// for both would be paying twice for two judgements. `manual` is exactly "decide nothing, the
    /// hook decides" — which is the posture we want FROM THE CLI whatever rung the conversation is
    /// on.
    ///
    /// **`dontAsk` on that list is not our `dont_ask` either**, and the collision of names is the
    /// reason this paragraph exists. `chats::PermissionMode::DontAsk` is a rung of THIS house,
    /// enforced entirely by the hook, and it launches `manual` like the two rungs beside it. The
    /// CLI's `dontAsk` is the CLI's own idea of not asking, decided by a surface we do not control
    /// and cannot see the reasons of. Selecting it would move the decision off the classifier and
    /// onto that surface, which is the one thing every value in this enum is arranged to avoid.
    pub fn cli_value(self) -> &'static str {
        match self {
            Self::Default => "manual",
            Self::AcceptEdits => "acceptEdits",
            Self::Plan => "plan",
            Self::Bypass => "bypassPermissions",
        }
    }

    /// Which rung a conversation's policy launches the CLI on.
    ///
    /// Lossy on purpose: `Manual`, `Auto` and `DontAsk` are one command line and differ only in
    /// what the hook lets through or refuses.
    pub fn for_chat(mode: crate::chats::PermissionMode) -> Self {
        match mode {
            crate::chats::PermissionMode::Manual
            | crate::chats::PermissionMode::Auto
            | crate::chats::PermissionMode::DontAsk => Self::Default,
            crate::chats::PermissionMode::AcceptEdits => Self::AcceptEdits,
            crate::chats::PermissionMode::Plan => Self::Plan,
            crate::chats::PermissionMode::Bypass => Self::Bypass,
        }
    }
}

/// Every caller-chosen input to one runner invocation.
///
/// Deliberately no `Default`: every construction site must name every field, so a new CLI flag
/// cannot silently inherit a value nobody chose.
#[derive(Debug)]
pub struct RunRequest {
    pub prompt: String,
    pub env: Vec<(String, String)>,
    pub cwd: Option<PathBuf>,
    /// Which `--permission-mode` this run is launched with, chosen once by the caller that knows
    /// what kind of run this is.
    pub permission: Permission,
    pub resume_session_id: Option<String>,
    pub mcp_config: Option<PathBuf>,
    /// The job the server named by `mcp_config` is boxed to. `None` names the unboxed server; only
    /// `Some` together with `mcp_config`.
    pub mcp_job: Option<i64>,
    /// The team agent's node run id the server named by `mcp_config` is boxed to (`--box team
    /// --run <id>`). `None` for every run that is not a team node; only `Some` together with
    /// `mcp_config`, and never together with `mcp_job`. Read only by [`authored_prompt`], to price
    /// the Team box instead of the unboxed server.
    pub mcp_team_run: Option<i64>,
    pub tool_policy: ToolPolicy,
    pub progress_timeout: Option<Duration>,
    /// How many model responses this run may take before the daemon stops it. `None` is no ceiling.
    ///
    /// Counts the transcript in both runner bodies; the CLI has no flag for it. It catches a fast
    /// loop that reaches neither the wall clock nor the job's between-node money check.
    pub max_turns: Option<i64>,
    pub session_id: Option<String>,
    pub fork_session: bool,
    pub include_partial_messages: bool,
    /// Pictures travelling with this run's opening turn. Empty for every run that carries none.
    ///
    /// Only read on the stdin path; a run given images and not `steerable` would silently drop them.
    pub images: Vec<Attachment>,
    /// Whether this run's turns arrive on stdin instead of in its argument vector.
    ///
    /// Fixed at launch: `--input-format stream-json` is what makes stdin a channel, and a process
    /// spawned without it has nothing listening. Paths that do not ask keep `-p <prompt>`.
    pub steerable: bool,
    /// Whether the classifier — not the CLI's own allow-list — decides what this run may do.
    ///
    /// The tool policy decides what tools exist and the `PreToolUse` classifier which calls go
    /// through. The CLI's `permissions.allow` is a third barrier written for interactive work: an
    /// unattended run has nobody to approve, so every call outside it burns turns while exiting 0.
    /// Only `true` where the classifier is verified present (`autopilot::classifier_hook_is_wired`).
    pub classifier_governs_tools: bool,
    /// Where a steerable run's LATER turns arrive from; the first one is always `prompt`.
    ///
    /// `None` beside `steerable: true` is a real state: the prompt travels stdin, then stdin closes,
    /// which is the one-turn run.
    pub messages: Option<tokio::sync::mpsc::UnboundedReceiver<LaterTurn>>,
    /// Fired once, at the first point a model request may be in flight; `None` watches nothing.
    ///
    /// "May have been sent", never "answered". Only a runner whose `reports_model_request` is `true`
    /// fires it; a stream that ends first drops it unsent.
    pub request_tx: Option<tokio::sync::oneshot::Sender<()>>,
    /// Names of the NucleOS registry servers `mcp_config` carries beside `nucleos`, sorted.
    /// Read only to compare spawn shapes; empty everywhere but a chat turn.
    pub mcp_servers: Vec<String>,
    /// Per-run override of the runner's configured model. `None` keeps it.
    pub model: Option<String>,
    /// How hard this run asks the model to think, or `None` for the CLI's own default.
    ///
    /// `low | medium | high | xhigh | max`, validated where it is chosen (`config::EFFORT_LEVELS`);
    /// the CLI refuses anything else at spawn. Only the agent CLI honours it; `OllamaRunner` drops it.
    pub effort: Option<String>,
    /// Who answers when the chosen model is overloaded or unavailable, tried in the order given.
    /// Empty is no fallback, kept apart from `model` so "no fallback" and "no model" differ.
    pub fallback_model: Vec<String>,
    /// Directories this run's tools may reach beyond its `cwd`, which stays the one working directory.
    /// Empty is the established behaviour.
    pub add_dirs: Vec<PathBuf>,
    /// The most one invocation of the CLI may spend, or `None` for no ceiling.
    ///
    /// Per RUN, which here is per turn, never a conversation total. The CLI enforces it itself.
    pub max_budget_usd: Option<f64>,
    /// The helpers this run may hand work to, beyond the ones the CLI finds in `.claude/agents/`.
    ///
    /// Additive: the CLI merges them with the discovered ones. Empty writes no flag at all, because
    /// the CLI answers unparseable `--agents` JSON with an EMPTY agent list. Agent CLI only.
    pub agents: Vec<Subagent>,
    /// Standing instructions for this run, appended to the CLI's own system prompt.
    ///
    /// APPENDED and never substituted. `--system-prompt` exists too and is deliberately not
    /// reachable from here: it replaces the CLI's own, which carries the tool descriptions and the
    /// safety framing, and a run that lost those reads as a run whose model got worse.
    ///
    /// Per invocation, which in this daemon is per turn — so a conversation's instructions travel
    /// on every one of its turns. Sending them only on the first would make them apply to the
    /// opening message and quietly stop mattering, which is the hardest kind of wrong to notice
    /// because the first answer is right.
    pub append_system_prompt: Option<String>,
    /// Built-in tools this run may not reach for, on top of whatever `tool_policy` already denies.
    ///
    /// Only ever takes something away. The allow-listing flag beside it does not restrict anything
    /// — it GRANTS permission on top of what is already allowed, which `BUILTIN_TOOLS` measured —
    /// so there is no widening version of this field to get wrong.
    ///
    /// Merged with the policy's own denials into ONE flag by `cli_args`. `--disallowedTools` is
    /// variadic, so a second occurrence REPLACES the first: two flags would be a per-run preference
    /// silently undoing a safety property.
    pub denied_tools: Vec<String>,
    /// Built-in tool schemas the daemon would like this run's CLI to start without, to save the
    /// first request's tokens. A HINT, not a permission: unlike `denied_tools` it takes nothing
    /// from what the run may do, only from what it is shown.
    ///
    /// Claude folds it into the same `--disallowedTools` flag as `denied_tools`. A runner that
    /// cannot drop schemas skips it and records so on the run; it never refuses over it.
    pub schema_diet: Vec<String>,
    /// What to call this run's session where the CLI shows sessions, or `None` for nameless.
    /// Cosmetic: no decision depends on it.
    pub session_name: Option<String>,
    /// The context window this run is given, or `None` for the daemon's default
    /// (`autopilot::AUTO_COMPACT_WINDOW_DEFAULT`, set by `launch_env`).
    ///
    /// An ENV VAR, not a flag (`CLAUDE_CODE_AUTO_COMPACT_WINDOW`, clamped to 100k-1M and capped at
    /// the model's real window); below it the CLI compacts and carries on in the same session. Its
    /// `compacting` status line is read back so a compaction shows in the transcript. `None` on
    /// every run that is not a conversation.
    pub context_window: Option<i64>,
    /// Which of this server's tools this run is offered, when it is offered any at all.
    ///
    /// `None` keeps the wildcard `--allowedTools mcp__nucleos__*`; `Some(names)` narrows it, prefixed
    /// here. Economy, not a boundary: reach is decided by the scope of the key (`auth::permits`).
    /// Only read when `mcp_config` is `Some`.
    pub allowed_mcp_tools: Option<Vec<String>>,
    /// Keep background tasks even though nothing can wake this run once its turn ends.
    ///
    /// Chat turns only: a person is watching, and the run is not failed for leaving a task behind
    /// (see [`background_env`] and [`orphaned_background_tasks`]).
    pub background_tasks: bool,
}

/// The minimal [`crate::sandbox::RunScope`] of a CLI run, built from its request.
pub(super) fn sandbox_scope(request: &RunRequest) -> crate::sandbox::RunScope {
    crate::sandbox::RunScope {
        mode: crate::sandbox::RunMode::Worktree,
        unit_dir: request.cwd.clone().unwrap_or_default(),
        main_checkout: None,
        main_repo_objects: None,
        tree_caches: Vec::new(),
        toolchain: Vec::new(),
        api_domains: Vec::new(),
        registry_domains: Vec::new(),
        run_env: request.env.iter().cloned().collect(),
        inherit: Default::default(),
        proxy: None,
    }
}

#[cfg(test)]
thread_local! {
    /// CLI launches made through [`start_cli`] on this thread.
    static CLI_LAUNCHES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// How many CLI runs this thread has started through the door. Test seam: a runner test drives a
/// current-thread runtime, so the launch happens on the test's own thread.
#[cfg(test)]
pub(super) fn cli_launches_on_this_thread() -> usize {
    CLI_LAUNCHES.with(std::cell::Cell::get)
}

/// Starts a CLI runner's configured command through the sandbox door and returns the child and the
/// killer of its tree. The one launch of `claude`, `codex` and `agy`.
pub(crate) fn start_cli(
    command: Command,
    request: &RunRequest,
) -> std::io::Result<crate::sandbox::Contained> {
    #[cfg(test)]
    CLI_LAUNCHES.with(|count| count.set(count.get() + 1));
    let profile = crate::sandbox::profile_for(&sandbox_scope(request));
    // Every CLI is enrolled in `KEPT_ALIVE` here, before the `TreeKiller` takes its own job:
    // adopting afterwards can be refused by Windows (nested jobs) with nobody told.
    crate::sandbox::spawn_prepared_into(
        command,
        &profile,
        &crate::execution::runner::stream::KEPT_ALIVE,
    )
}

/// A request with every control at its neutral value, for the runners' launch tests.
#[cfg(test)]
pub(crate) fn neutral_request(prompt: &str) -> RunRequest {
    RunRequest {
        prompt: prompt.to_string(),
        env: Vec::new(),
        cwd: None,
        permission: Permission::Default,
        resume_session_id: None,
        mcp_config: None,
        mcp_job: None,
        mcp_team_run: None,
        tool_policy: ToolPolicy::Unrestricted,
        progress_timeout: None,
        max_turns: None,
        session_id: None,
        fork_session: false,
        include_partial_messages: false,
        images: Vec::new(),
        steerable: false,
        classifier_governs_tools: false,
        mcp_servers: Vec::new(),
        model: None,
        effort: None,
        fallback_model: Vec::new(),
        add_dirs: Vec::new(),
        max_budget_usd: None,
        agents: Vec::new(),
        append_system_prompt: None,
        denied_tools: Vec::new(),
        schema_diet: Vec::new(),
        session_name: None,
        context_window: None,
        messages: None,
        request_tx: None,
        allowed_mcp_tools: None,
        background_tasks: false,
    }
}

/// Drives `run` on a current-thread runtime, so the launch happens on the calling thread, and
/// returns how many CLI launches it made through the door. The run itself is expected to fail
/// (no such binary): only the launch is observed.
#[cfg(test)]
pub(super) fn launches_during<F: std::future::Future>(run: F) -> usize {
    let before = cli_launches_on_this_thread();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(run);
    cli_launches_on_this_thread() - before
}

/// How many CLI launches `run` makes through the door while `bin_var` names a program that does
/// not exist: the launch is attempted (and counted) and fails, so no real CLI ever starts. Holds
/// the process-wide environment lock for the duration.
#[cfg(test)]
pub(crate) fn launches_with_missing_bin<F: std::future::Future>(bin_var: &str, run: F) -> usize {
    let _lock = crate::execution::worktree::test_env_lock();
    let previous = std::env::var_os(bin_var);
    let missing = std::env::temp_dir().join("nucleos-no-such-cli-binary");
    unsafe { std::env::set_var(bin_var, &missing) };
    let launches = launches_during(run);
    unsafe {
        match previous {
            Some(value) => std::env::set_var(bin_var, value),
            None => std::env::remove_var(bin_var),
        }
    }
    launches
}

/// A picture travelling with a turn, as the API carries one.
///
/// Base64, as it arrives and leaves. `media_type` is the sender's claim, passed on unsniffed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Attachment {
    pub media_type: String,
    pub data: String,
}

/// A turn arriving after the one a run was launched with.
///
/// Text AND pictures, since a kept process receives every turn after the first this way.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct LaterTurn {
    pub text: String,
    /// Empty for almost every turn, and the reason this is a struct rather than a `String`.
    pub images: Vec<Attachment>,
    /// True writes a `control_request` interrupt instead of a user turn; text and images are ignored.
    pub interrupt: bool,
    /// Some writes a `control_request` that stops that one task (a subagent or a background shell)
    /// and nothing else; text and images are ignored, and the turn goes on.
    pub stop_task: Option<String>,
}
