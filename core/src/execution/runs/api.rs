//! The `/runs` request and response shapes, search, and the create/get/tail handlers.

use super::*;

#[derive(Deserialize, Serialize, schemars::JsonSchema)]
pub struct CreateRunRequest {
    pub prompt: String,
    #[serde(default)]
    pub project_id: Option<String>,
    #[serde(default)]
    pub cwd: Option<String>,
    #[serde(default = "default_run_mode")]
    pub mode: String,
    /// Whether this run may be spoken to again after it starts. `#[serde(default)]` is load-bearing:
    /// callers that predate the field send no value, and opting in is always explicit.
    #[serde(default)]
    pub steerable: bool,
    /// What this run may do without stopping to ask, when there is nobody to ask. Absent means what
    /// it has always meant: the column stays NULL, `pretooluse_decision` reads NULL as `Auto`, and
    /// a call the classifier will not decide parks the run for a person. `dont_ask` only turns that
    /// PARK into a REFUSAL: it is a tightening, never a widening, so it is safe on a route that
    /// starts unattended work. An unknown spelling fails the request rather than falling back to
    /// `auto`, since a typo must not quietly widen what an unattended run may do.
    #[serde(default)]
    // `PermissionMode` lives outside this module and does not derive `JsonSchema`; on the wire it
    // is its snake_case spelling.
    #[schemars(with = "Option<String>")]
    pub permission_mode: Option<crate::chats::PermissionMode>,
    /// Which account pool entry this run may use: `auto`, `provider:<p>` or `account:<id>`. Absent
    /// leaves the column NULL, which reads as the settings default.
    #[serde(default)]
    pub account_choice: Option<String>,
    /// The phase this run plays (`engines::choice::PHASES`). Resolves the engine through the
    /// project's `engine_choice` and, for a read-only phase, pins a Codex run read-only.
    #[serde(default)]
    pub phase: Option<String>,
    /// The engine to run on: `"<runner>"`, `"<runner>/<model>"` or `{runner, model, effort}`. A
    /// hard pin: only that runner may run it, and it wins over the project's choice.
    #[serde(default)]
    pub engine: Option<crate::engines::choice::EngineSpec>,
    /// The run that asked for this one. Absent, the calling run named by `RUN_ID_HEADER` (if any).
    #[serde(default)]
    pub parent_run_id: Option<i64>,
}

/// The phases that must not change the project: `plan` and `review`. `rescue` is not one: it writes
/// its own handoff (and may edit), and a read-only Codex sandbox left it unable to do either.
const READ_ONLY_PHASES: [&str; 2] = ["plan", "review"];

/// The launch route a `POST /runs` with a `phase` and/or an `engine` asks for; `None` when it asks
/// for neither (the run routes as before). The request's `engine` is the launch override (`all`),
/// so it beats the project's choice; the project's own pick for `phase` applies otherwise. A pin is
/// hard, and a read-only phase pinned to Codex also pins its sandbox `read-only` (no other runner
/// has a read-only `ToolPolicy`).
pub(super) fn phase_launch(
    phase: Option<&str>,
    engine: Option<&crate::engines::choice::EngineSpec>,
    project: &crate::engines::choice::RoleMap,
) -> Result<Option<NodeLaunchRoute>, (StatusCode, String)> {
    if let Some(phase) = phase
        && !crate::engines::choice::PHASES.contains(&phase)
    {
        return Err((
            StatusCode::BAD_REQUEST,
            format!(
                "`{phase}` is not a known phase; the known phases are: {}",
                crate::engines::choice::PHASES.join(", ")
            ),
        ));
    }
    if phase.is_none() && engine.is_none() {
        return Ok(None);
    }
    let launch_override = engine.map(|spec| crate::engines::choice::RoleMap {
        all: Some(spec.clone()),
        ..Default::default()
    });
    let choice = crate::engines::choice::resolve_choice(
        launch_override.as_ref(),
        project,
        phase.unwrap_or_default(),
    )
    .map_err(|error| (StatusCode::BAD_REQUEST, error.to_string()))?;
    let mut route = NodeLaunchRoute::from_choice(choice);
    if phase.is_some_and(|phase| READ_ONLY_PHASES.contains(&phase))
        && let Some(pin) = route.pin.as_mut()
        && let Some(sandbox) =
            crate::engines::adapters::engine_facts::read_only_sandbox(pin.runner.as_str())
    {
        pin.sandbox = Some(sandbox);
    }
    Ok(Some(route))
}

pub(super) fn default_run_mode() -> String {
    "real".to_owned()
}

#[derive(Serialize, Deserialize, schemars::JsonSchema)]
pub struct CreateRunResponse {
    pub id: i64,
    /// The run has not started: it waits, under this id, until there is room.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub queued: bool,
    /// Why it waits; present only on a queued run.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// Things the caller should know about the run it just made; absent when there are none.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
}

/// Warnings for a run asked for with `prompt` in `mode`: the prompt names the NucleOS verify tool
/// but a run of this mode is launched without an MCP box, so the call would fail.
pub(super) fn create_run_warnings(prompt: &str, mode: &str) -> Vec<String> {
    let names_the_tool = prompt.contains("mcp__nucleos__")
        || prompt.contains("`verify`")
        || prompt.contains("verify_status");
    if names_the_tool && !mode_has_verify_tool(mode) {
        vec![format!(
            "the prompt mentions the NucleOS verify tool, but a `{mode}` run has no MCP tools: \
             the daemon runs the project gate after the run exits, and the run may run the \
             project's own check commands directly"
        )]
    } else {
        Vec::new()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, sqlx::FromRow)]
pub struct AwaitingRun {
    pub id: i64,
    pub project_id: Option<String>,
    pub prompt: String,
    pub cwd: Option<String>,
    pub created_at: String,
}

/// A lean run index entry. It intentionally excludes the full prompt and captured command output.
/// A row `group_by_chat` folded stands for a whole conversation: `cost_usd` is the sum over its
/// matching turns and every other column is its latest matching turn's. `Deserialize` is for the
/// route tests only.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, sqlx::FromRow)]
pub struct RunSearchResult {
    pub id: i64,
    pub project_id: Option<String>,
    pub status: String,
    pub mode: String,
    pub created_at: String,
    pub completed_at: Option<String>,
    pub cost_usd: Option<f64>,
    pub prompt_excerpt: String,
    // The same nine route columns `RunStatusResponse` answers for one run, under the same names and
    // with the same meaning: NULL is "not recorded", and each is always serialised so the list
    // reads an explicit `null` rather than a gap.
    pub model: Option<String>,
    pub effort: Option<String>,
    pub runner: Option<String>,
    pub route_mode: Option<String>,
    pub route_decision_id: Option<String>,
    pub advised_runner: Option<String>,
    pub advised_model: Option<String>,
    pub advised_effort: Option<String>,
    /// A JSON array of `model[@effort]`, as TEXT: handed over as the column holds it, not parsed.
    pub route_failed: Option<String>,
    /// The account the run actually ran under, as `GET /runs/{id}` answers it; NULL when none was
    /// recorded.
    pub account_id: Option<String>,
    /// The conversation this run is a turn of; `None` for every non-chat run.
    pub chat_id: Option<String>,
    /// The conversation whose turn asked for this run through `POST /runs` (0195); `None` for a run
    /// nobody started from a chat. Distinct from `chat_id`: this run is not a turn of it.
    pub launched_by_chat_id: Option<String>,
    /// That conversation's title, read at listing time so a rename shows at once.
    pub launched_by_chat_title: Option<String>,
    /// The job this run belongs to (`runs.job_id`); `None` for a run outside any job.
    pub job_id: Option<i64>,
    /// The tree job whose work node launched this run, through `work_node_runs`; `None` otherwise.
    pub tree_job_id: Option<String>,
    /// The conversation's title. Only on a row `group_by_chat` folded; null elsewhere.
    pub chat_title: Option<String>,
    /// How many matching turns the folded conversation has. Only on a folded row; null elsewhere.
    pub turns: Option<i64>,
    /// How many of those turns are still running. Only on a folded row; null elsewhere.
    pub running_turns: Option<i64>,
}

#[derive(Debug, Clone)]
pub struct SearchFilter {
    pub project_id: Option<String>,
    pub status: Option<String>,
    pub mode: Option<String>,
    pub q: Option<String>,
    pub since: Option<chrono::DateTime<chrono::Utc>>,
    pub until: Option<chrono::DateTime<chrono::Utc>>,
    pub limit: i64,
    /// Only what still holds a slot. A boolean because `status` takes exactly one value and "in
    /// flight" has two.
    pub live: bool,
    /// One conversation's turns only.
    pub chat_id: Option<String>,
    /// Fold every chat turn into one row per conversation (`GET /runs?group=chat`).
    pub group_by_chat: bool,
    /// Leave chat turns out entirely (`GET /runs?chat_turns=hide`). The runs a
    /// chat LAUNCHED stay: they are not turns.
    pub hide_chat_turns: bool,
    /// Keyset cursor (`GET /runs?before=<id>`): only the rows that sort strictly after run `id` in
    /// this listing's own `created_at DESC, id DESC` order, which is how the index loads an older
    /// page. Keyset rather than an offset: the list polls and new runs land at its head, so an
    /// offset would shift and repeat rows.
    pub before: Option<i64>,
}

/// Keep search results useful without turning the index into a prompt or output retrieval endpoint.
pub(super) const PROMPT_EXCERPT_CHARS: i64 = 500;

pub async fn list_awaiting_approval(pool: &sqlx::SqlitePool) -> sqlx::Result<Vec<AwaitingRun>> {
    sqlx::query_as::<_, AwaitingRun>(
        "SELECT id, project_id, prompt, cwd, created_at
         FROM runs WHERE status = 'awaiting_approval' ORDER BY id",
    )
    .fetch_all(pool)
    .await
}

/// The grouped shape's middle: folds every chat turn of the filtered set into one row per
/// conversation, and passes every other run through as it is. It works on the light columns only,
/// so the wide ones are read after the page is cut.
const GROUPED_BY_CHAT: &str = "), g AS (SELECT chat_id AS g_chat_id, COUNT(*) AS g_turns,      SUM(status = 'running') AS g_running, SUM(cost_usd) AS g_cost, MAX(id) AS g_last      FROM f WHERE mode = 'assistant' AND chat_id IS NOT NULL GROUP BY chat_id),      p AS (SELECT * FROM (      SELECT f.id AS id, f.created_at AS created_at, f.cost_usd AS cost_usd,      NULL AS chat_title, NULL AS turns, NULL AS running_turns FROM f      WHERE NOT (f.mode = 'assistant' AND f.chat_id IS NOT NULL)      UNION ALL      SELECT f.id, f.created_at, g.g_cost,      (SELECT title FROM chats WHERE chats.chat_id = g.g_chat_id), g.g_turns, g.g_running      FROM g JOIN f ON f.id = g.g_last)";

/// Searches run metadata newest-first. The result is an index, so it never returns stdout or
/// stderr. With `group_by_chat`, every chat turn folds into one row per conversation. Two steps:
/// the page of ids is picked from the light columns (held by the covering index
/// `runs_search_cover`), then the wide ones are read for at most `limit` rows, because they sit
/// behind the multi-megabyte `prompt`/`stderr`/`stdout` and reading them per visited row walks
/// overflow pages.
pub async fn search(
    pool: &sqlx::SqlitePool,
    filter: &SearchFilter,
) -> sqlx::Result<Vec<RunSearchResult>> {
    // The columns of one run, qualified: the grouped shape joins `runs` to the picked ids, and
    // `cost` is the run's own cost or the folded conversation's.
    let columns = |cost: &str| {
        format!(
            "runs.id AS id, runs.project_id AS project_id, runs.status AS status, runs.mode AS mode,              runs.created_at AS created_at, runs.completed_at AS completed_at, {cost} AS cost_usd,              substr(runs.prompt, 1, {PROMPT_EXCERPT_CHARS}) AS prompt_excerpt,              runs.model AS model, runs.effort AS effort, runs.runner AS runner,              runs.route_mode AS route_mode, runs.route_decision_id AS route_decision_id,              runs.advised_runner AS advised_runner, runs.advised_model AS advised_model,              runs.advised_effort AS advised_effort, runs.route_failed AS route_failed,              runs.account_id AS account_id, runs.chat_id AS chat_id,              runs.launched_by_chat_id AS launched_by_chat_id,              (SELECT title FROM chats WHERE chats.chat_id = runs.launched_by_chat_id)              AS launched_by_chat_title,              runs.job_id AS job_id,              (SELECT n.tree_job_id FROM work_node_runs r JOIN work_nodes n ON n.id = r.node_id               WHERE r.run_id = runs.id AND n.tree_job_id IS NOT NULL LIMIT 1) AS tree_job_id"
        )
    };
    let mut query = if filter.group_by_chat {
        sqlx::QueryBuilder::<sqlx::Sqlite>::new(
            "WITH f AS (SELECT id, mode, status, created_at, cost_usd, chat_id FROM runs WHERE 1 = 1",
        )
    } else {
        // The inner `runs` shadows the outer one: the filters, the cursor and the order all name
        // the inner table's columns, and only the picked ids reach the outer.
        sqlx::QueryBuilder::<sqlx::Sqlite>::new(format!(
            "SELECT {}, NULL AS chat_title, NULL AS turns, NULL AS running_turns              FROM runs WHERE runs.id IN (SELECT id FROM runs WHERE 1 = 1",
            columns("runs.cost_usd")
        ))
    };
    push_search_filters(&mut query, filter);
    if filter.group_by_chat {
        query.push(GROUPED_BY_CHAT);
        // The cursor goes on the folded rows, outside the CTE: inside it would cut a conversation's
        // older turns away from its row and change the counts the row reports.
        push_before_cursor(&mut query, filter.before, " WHERE ");
    } else {
        push_before_cursor(&mut query, filter.before, " AND ");
    }
    query
        .push(" ORDER BY created_at DESC, id DESC LIMIT ")
        .push_bind(filter.limit)
        .push(")");
    if filter.group_by_chat {
        query.push(format!(
            " SELECT {}, p.chat_title AS chat_title, p.turns AS turns,              p.running_turns AS running_turns              FROM p JOIN runs ON runs.id = p.id ORDER BY p.created_at DESC, p.id DESC",
            columns("p.cost_usd")
        ));
    } else {
        query.push(" ORDER BY runs.created_at DESC, runs.id DESC");
    }

    query
        .build_query_as::<RunSearchResult>()
        .fetch_all(pool)
        .await
}

/// Appends the keyset cursor: rows strictly older than run `before` in `created_at DESC, id DESC`
/// order, the tie on `created_at` broken by `id`. A `before` naming no run compares against NULL
/// and matches nothing — an empty page, not a restart from the newest one.
fn push_before_cursor(
    query: &mut sqlx::QueryBuilder<sqlx::Sqlite>,
    before: Option<i64>,
    joiner: &str,
) {
    let Some(before) = before else {
        return;
    };
    query
        .push(joiner)
        .push("(created_at < (SELECT anchor.created_at FROM runs AS anchor WHERE anchor.id = ")
        .push_bind(before)
        .push(") OR (created_at = (SELECT anchor.created_at FROM runs AS anchor WHERE anchor.id = ")
        .push_bind(before)
        .push(") AND id < ")
        .push_bind(before)
        .push("))");
}

/// Every filter `search` honours, appended to a query that ends in `WHERE 1 = 1`. In the grouped
/// shape they land inside the CTE, so they choose TURNS and the grouping counts what they chose.
pub(super) fn push_search_filters(
    query: &mut sqlx::QueryBuilder<sqlx::Sqlite>,
    filter: &SearchFilter,
) {
    if let Some(project_id) = &filter.project_id {
        query.push(" AND project_id = ").push_bind(project_id);
    }
    if let Some(status) = &filter.status {
        query.push(" AND status = ").push_bind(status);
    }
    if let Some(mode) = &filter.mode {
        query.push(" AND mode = ").push_bind(mode);
    }
    // `live` and `status` compose with AND rather than one overriding the other, so a terminal
    // `status` with `live=true` returns nothing.
    if filter.live {
        query.push(" AND status IN (");
        let mut statuses = query.separated(", ");
        for status in crate::execution::concurrency::LIVE_RUN_STATUSES {
            statuses.push_bind(status);
        }
        query.push(")");
    }
    if let Some(q) = &filter.q {
        let fts = fts_query(q);
        query
            .push(" AND (prompt LIKE ")
            .push_bind(format!("%{}%", escape_like(q)))
            .push(" ESCAPE '\\'");
        if fts.is_empty() {
            query.push(" OR 0");
        } else {
            query
                .push(" OR id IN (SELECT run_id FROM run_events WHERE id IN (SELECT rowid FROM run_events_fts WHERE run_events_fts MATCH ")
                .push_bind(fts)
                .push("))");
        }
        query.push(")");
    }
    if let Some(since) = &filter.since {
        query
            .push(" AND created_at >= ")
            .push_bind(since.to_rfc3339());
    }
    if let Some(until) = &filter.until {
        query
            .push(" AND created_at <= ")
            .push_bind(until.to_rfc3339());
    }
    if let Some(chat_id) = &filter.chat_id {
        query.push(" AND chat_id = ").push_bind(chat_id);
    }
    // Every `assistant` row is a conversation turn, Telegram's and the pre-0045 ones with no
    // `chat_id` included, so the mode alone is the test.
    if filter.hide_chat_turns {
        query.push(" AND mode <> 'assistant'");
    }
}

#[derive(Debug)]
pub enum CreateRunError {
    Invalid(&'static str),
    /// The project's slot, or the house's, is taken: another run holds what this one needed.
    Busy,
    /// The volume the checkout would live on is below the free-space floor. The sentence says how
    /// much room there was and against which floor, and is the one `worktree_provision_failed` also
    /// carries. Its own variant, not `Busy`: a caller told "no free slot" goes looking for a run
    /// that is not there, and the two refusals ask for different hands.
    NoRoomOnDisk(String),
    /// The account's plan limit is hit (or the hourly claude-run cap is reached): a claude run
    /// would only be refused by the provider. Like `NoRoomOnDisk` it is a condition that passes, so
    /// no caller counts it as an attempt or a failure.
    AccountLimit(String),
    /// The owner paused the project. Like `AccountLimit` a condition that passes: nothing was
    /// claimed or written, and no caller counts it as an attempt or a failure.
    Paused,
    Worktree(std::io::Error),
    Db(sqlx::Error),
}

impl From<sqlx::Error> for CreateRunError {
    fn from(error: sqlx::Error) -> Self {
        Self::Db(error)
    }
}

#[derive(Debug)]
pub enum ResumeError {
    ProposalNotFound,
    ProposalNotPending,
    NotResumable(&'static str),
    /// A plan-limit pause or the failure breaker stands: the gate's own "try later: " text.
    /// The proposal stays pending, so the same decision can be repeated.
    Braked(String),
    /// Inside a job every ending already has an owner — the job's policy — and a decline would go
    /// over it.
    BelongsToAJob,
    Db(sqlx::Error),
}

impl From<sqlx::Error> for ResumeError {
    fn from(error: sqlx::Error) -> Self {
        Self::Db(error)
    }
}

pub fn create_run_status(error: &CreateRunError) -> StatusCode {
    match error {
        CreateRunError::Invalid(_) => StatusCode::BAD_REQUEST,
        // The same 409 as a held slot: both are conditions that pass, and a caller that retries on
        // one should retry on the other. What tells them apart is the sentence below.
        CreateRunError::Busy
        | CreateRunError::NoRoomOnDisk(_)
        | CreateRunError::AccountLimit(_)
        | CreateRunError::Paused => StatusCode::CONFLICT,
        CreateRunError::Worktree(_) | CreateRunError::Db(_) => StatusCode::INTERNAL_SERVER_ERROR,
    }
}

/// What the caller is told, beside the status `create_run_status` gives. Written here rather than
/// in the route for the reason the function above it is: two places deciding what one refusal is
/// CALLED would drift, and a status and a sentence that disagree is worse than either alone.
/// `Invalid`'s and `NoRoomOnDisk`'s own words travel; the internal errors' do not — a `sqlx::Error`
/// or `io::Error` goes to the log and the caller gets the fact.
pub fn create_run_reason(error: &CreateRunError) -> String {
    match error {
        CreateRunError::Invalid(reason) => (*reason).to_owned(),
        CreateRunError::Busy => {
            "this project has no free slot right now, so nothing was started".to_owned()
        }
        // Its words travel, like `Invalid`'s, because they are about the machine rather than the
        // daemon's internals — how much room there is and how much a checkout asks for — and a
        // caller told "no free slot" instead goes looking for a run that is not there.
        CreateRunError::NoRoomOnDisk(refusal) => {
            format!("the disk is too full for another checkout, so nothing was started: {refusal}")
        }
        CreateRunError::AccountLimit(message) => {
            format!(
                "the account's usage limit holds new claude runs, so nothing was started: {message}"
            )
        }
        CreateRunError::Paused => {
            "project_paused: this project is paused, so nothing was started".to_owned()
        }
        CreateRunError::Worktree(_) => {
            "the run's checkout could not be provisioned; the daemon logged why".to_owned()
        }
        CreateRunError::Db(_) => "the run could not be recorded; the daemon logged why".to_owned(),
    }
}

impl std::fmt::Display for CreateRunError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Invalid(message) => formatter.write_str(message),
            Self::Busy => formatter.write_str("run creation is busy"),
            Self::NoRoomOnDisk(refusal) => formatter.write_str(refusal),
            Self::AccountLimit(message) => formatter.write_str(message),
            Self::Paused => formatter.write_str("project_paused"),
            Self::Worktree(error) => write!(formatter, "worktree provisioning failed: {error}"),
            Self::Db(error) => write!(formatter, "database error: {error}"),
        }
    }
}

impl std::error::Error for CreateRunError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Worktree(error) => Some(error),
            Self::Db(error) => Some(error),
            Self::Invalid(_)
            | Self::Busy
            | Self::NoRoomOnDisk(_)
            | Self::AccountLimit(_)
            | Self::Paused => None,
        }
    }
}

// `FromRow` rather than a positional tuple: sqlx only implements `FromRow` for tuples up to 16
// elements, and this row outgrew that.
#[derive(Serialize, Deserialize, sqlx::FromRow)]
pub struct RunStatusResponse {
    pub id: i64,
    pub project_id: Option<String>,
    pub status: String,
    /// Answered because the stdio MCP server holds no pool: `effect_of_call_via_daemon` reads this
    /// to tell a triage run, whose stdout carries a stranger's words, from any other.
    pub mode: String,
    pub gate_status: Option<String>,
    pub gate_exit_code: Option<i32>,
    pub gate_output: Option<String>,
    pub exit_code: Option<i32>,
    // Not selected by `get_run`: filled from the run-output reader after the fetch.
    #[sqlx(default)]
    pub stdout: Option<String>,
    #[sqlx(default)]
    pub stderr: Option<String>,
    pub session_id: Option<String>,
    pub cost_usd: Option<f64>,
    pub input_tokens: Option<i64>,
    pub output_tokens: Option<i64>,
    pub cache_read_tokens: Option<i64>,
    pub num_turns: Option<i64>,
    pub context_fill: Option<i64>,
    /// Input-side tokens of the run's first assistant turn (what it started from).
    pub initial_context: Option<i64>,
    /// JSON list of the tools the run was launched with, from the stream's `init` event.
    pub tools_given: Option<String>,
    /// Whether this run accepts `POST /runs/{id}/message`; lets a refused caller tell a run that
    /// never opted in from one that has ended.
    pub steerable: bool,
    /// The run that continued this one after a context handoff, when there was one.
    pub successor_run_id: Option<i64>,
    /// The conversation this run is a turn of, so a client can link back to it.
    pub chat_id: Option<String>,
    /// How much of this run's prompt this daemon wrote itself, as an estimated token count. The MCP
    /// tool schemas, `--append-system-prompt`, the `--agents` JSON and the prompt — the four things
    /// `runner::authored_prompt` prices off the argument vector. `null` for a run whose prompt this
    /// daemon did not author and for runs older than the column, never defaulted to zero.
    #[sqlx(default)]
    pub authored_prompt_estimate: Option<i64>,
    /// Everything else in the prompt, as an estimate: the CLI's own. The whole reported prompt
    /// minus the part above. One residual, never a breakdown: the CLI's system prompt, built-in
    /// tools, CLAUDE.md and the conversation are all in here, undivided. `null` whenever either side
    /// is unknown; zero means the estimate above met or exceeded the whole reported prompt.
    #[sqlx(default)]
    pub cli_own_estimate: Option<i64>,
    /// The stored character count, read only so the estimate above can be derived from it. Not
    /// serialised: the wire contract is estimates, and offering characters beside them would invite
    /// a second reader to divide by four somewhere else.
    #[serde(skip)]
    #[sqlx(default)]
    pub authored_prompt_chars: Option<i64>,
    /// Read only to complete the reported prompt total, which is input + cache reads + cache
    /// creation and not the first of the three — `token_efficiency::Measures::total_prompt_tokens`
    /// makes the same argument: "any ratio taken from `input_tokens` alone is wrong by omission".
    #[serde(skip)]
    #[sqlx(default)]
    pub cache_creation_tokens: Option<i64>,
    // What the run was launched on and what the local llm-router advised for it, exactly as
    // `route_advice::resolve` wrote them (migration 0151). Flat and nullable: NULL is "not
    // recorded", never "none", and each is always serialised.
    pub model: Option<String>,
    pub effort: Option<String>,
    pub runner: Option<String>,
    pub route_mode: Option<String>,
    pub route_decision_id: Option<String>,
    pub advised_runner: Option<String>,
    pub advised_model: Option<String>,
    pub advised_effort: Option<String>,
    /// A JSON array of `model[@effort]`, as TEXT: handed over as the column holds it, not parsed.
    pub route_failed: Option<String>,
    /// The pool account this run launched under; `null` before the launch picks one, and for any
    /// run that ran as today (no accounts).
    pub account_id: Option<String>,
    /// The chain of runs this one belongs to, root to newest, itself included.
    #[sqlx(skip)]
    #[serde(default)]
    pub lineage: Vec<super::lineage::LineageLeg>,
    /// True when a cycle or the cap cut the chain short.
    #[sqlx(skip)]
    #[serde(default)]
    pub lineage_truncated: bool,
    /// The tree node or job item the chain belongs to; `null` for a loose run.
    #[sqlx(skip)]
    #[serde(default)]
    pub part_of: Option<super::lineage::PartOf>,
}

impl RunStatusResponse {
    /// The whole prompt this run reported, or `None` if any of its three parts is missing.
    /// Deliberately the same shape as `token_efficiency::Measures::total_prompt_tokens`, which is
    /// private to that module and belongs to a different feature. Any part unknown makes the total
    /// unknown rather than smaller, or the residual would be too small by the missing part.
    pub(super) fn reported_prompt_tokens(&self) -> Option<i64> {
        let input = self.input_tokens?;
        let read = self.cache_read_tokens?;
        let created = self.cache_creation_tokens?;
        input.checked_add(read)?.checked_add(created)
    }

    /// Fills the two derived fields from the columns just read. Derived on the way out, not stored:
    /// a stored residual would be wrong for the whole life of a running run.
    pub(super) fn with_prompt_budget(mut self) -> Self {
        self.authored_prompt_estimate = self
            .authored_prompt_chars
            .map(crate::prompt_budget::estimate_from_chars);
        self.cli_own_estimate = crate::prompt_budget::residual_estimate(
            self.reported_prompt_tokens(),
            self.authored_prompt_estimate,
        );
        self
    }
}

/// `POST /runs` as the router mounts it: `create_run`, then the tag naming the chat that asked.
pub async fn create_run_route(
    State(state): State<AppState>,
    headers: axum::http::HeaderMap,
    Json(req): Json<CreateRunRequest>,
) -> Result<Json<CreateRunResponse>, (StatusCode, Json<serde_json::Value>)> {
    let pool = state.pool.clone();
    let parent_run_id = req.parent_run_id;
    let created = create_run(State(state), Json(req))
        .await
        .map_err(|(status, message)| refusal(status, message))?;
    tag_parent(&pool, created.0.id, parent_run_id, &headers).await;
    tag_launching_chat(&pool, created.0.id, &headers).await;
    tag_launching_session(&pool, created.0.id, &headers).await;
    tag_origin(&pool, created.0.id, &headers).await;
    Ok(created)
}

/// A refused `POST /runs` as `{error, code}`, and in the log: a refusal nobody recorded cannot be
/// told apart from a request that never arrived.
fn refusal(status: StatusCode, message: String) -> (StatusCode, Json<serde_json::Value>) {
    let code = match status {
        StatusCode::BAD_REQUEST => "invalid_request",
        StatusCode::CONFLICT => "conflict",
        StatusCode::UNPROCESSABLE_ENTITY => "unprocessable",
        StatusCode::SERVICE_UNAVAILABLE => "unavailable",
        _ => "internal",
    };
    tracing::warn!(status = status.as_u16(), code, error = %message, "POST /runs refused");
    (
        status,
        Json(serde_json::json!({"error": message, "code": code})),
    )
}

/// What an admitted order is launched with, derived from the request the same way whether it starts
/// at once or from the queue.
pub(super) struct Order {
    prompt: String,
    account_choice: Option<crate::accounts::AccountChoice>,
    launch: Option<NodeLaunchRoute>,
}

impl Order {
    pub(super) fn into_new_run<'a>(self, req: &'a CreateRunRequest) -> NewRun<'a> {
        NewRun {
            prompt: self.prompt,
            project_id: req.project_id.clone(),
            cwd: req.cwd.clone(),
            mode: &req.mode,
            steerable: req.steerable,
            provisioning: None,
            permission_mode: req.permission_mode,
            account_choice: self.account_choice,
            resume_session_id: None,
            schema_diet: Vec::new(),
            tree_root_id: None,
            tree_leaf: false,
            launch: self.launch,
            phase: req.phase.clone(),
            briefing: true,
            builtin_tools: Vec::new(),
            harness: None,
        }
    }
}

/// The door of `POST /runs`, asked again by the queue's starter before it launches a waiting order.
pub(super) async fn admit(
    state: &AppState,
    req: &CreateRunRequest,
) -> Result<Order, (StatusCode, String)> {
    // Checked here and not only in the tick loops, because the loops are not the only way a run
    // starts. Only the GLOBAL switch: it is the emergency stop and has no exemptions, while the
    // scoped kills, budget and WIP limit pace proactive autonomy, which a person asking is not.
    // Fails closed: a switch that cannot be read stops runs rather than starting them.
    match crate::governance::autopilot::kill_switch_engaged(&state.pool).await {
        Ok(false) => {}
        Ok(true) => {
            return Err((
                StatusCode::CONFLICT,
                "the emergency stop is engaged, so nothing was started".to_owned(),
            ));
        }
        Err(error) => {
            tracing::warn!(%error, "create_run: could not read the kill switch — refusing");
            return Err((
                StatusCode::SERVICE_UNAVAILABLE,
                "the emergency stop could not be read, so nothing was started".to_owned(),
            ));
        }
    }

    // Another machine holds the project: this one is read-only for it (`central/readonly.rs`). A
    // database that cannot answer must not stop local work on a guess.
    if let Some(project) = req.project_id.as_deref()
        && let Ok(Some(reason)) = crate::central::readonly::refusal(&state.pool, project).await
    {
        return Err((StatusCode::CONFLICT, reason));
    }

    // A spelling outside `auto` | `provider:<p>` | `account:<id>` fails the request, like
    // `permission_mode`: a typo must not quietly become "the default account".
    let parsed = req
        .account_choice
        .as_deref()
        .map(str::parse::<crate::accounts::AccountChoice>);
    let account_choice = match parsed {
        None => None,
        Some(Ok(choice)) => Some(choice),
        Some(Err(_)) => {
            return Err((
                StatusCode::UNPROCESSABLE_ENTITY,
                "account_choice must be `auto`, `provider:<name>` or `account:<id>`".to_owned(),
            ));
        }
    };
    // The project's autopilot mode, asked at the door as `POST /jobs` does so both give the same
    // answer. Only an unattended mode (`runs_unattended`) is governed — a `real` run is a person
    // watching their own checkout — and only `off` refuses. An unknown project reads as `off`.
    if runs_unattended(&req.mode)
        && let Some(project) = req.project_id.as_deref()
    {
        match crate::governance::autopilot::project_mode(&state.pool, project).await {
            Ok(crate::governance::autopilot::Mode::Off) => {
                return Err((
                    StatusCode::UNPROCESSABLE_ENTITY,
                    format!(
                        "`{project}` is off, and a `{}` run is one nobody is watching — put the \
                         project in shadow or active first. A project this daemon does not know \
                         reads as off too.",
                        req.mode
                    ),
                ));
            }
            Ok(_) => {}
            // Fails closed, like the kill switch above it and for the same reason: a mode that
            // could not be read is not permission to work unwatched.
            Err(error) => {
                tracing::warn!(
                    %error,
                    project,
                    "create_run: could not read the project's autopilot mode — refusing"
                );
                return Err((
                    StatusCode::SERVICE_UNAVAILABLE,
                    format!(
                        "`{project}`'s autopilot mode could not be read, so nothing was started"
                    ),
                ));
            }
        }
    }

    // A phase or an engine asked for: resolved once here into a hard pin, and refused before the
    // row exists when it names something unknown.
    let launch = if req.phase.is_some() || req.engine.is_some() {
        let project_map = match req.project_id.as_deref() {
            Some(project) => crate::project::rules::engine_choice(project)
                .map_err(|error| (StatusCode::INTERNAL_SERVER_ERROR, error.to_string()))?,
            None => crate::engines::choice::RoleMap::default(),
        };
        phase_launch(req.phase.as_deref(), req.engine.as_ref(), &project_map)?
    } else {
        None
    };

    // A phase run carries the phase's role block ahead of the task, identical for every engine
    // (`phase_prompt` is a no-op on a prompt that already starts with it).
    let prompt = match req.phase.as_deref() {
        Some(phase) => crate::phase_prompt::phase_prompt(phase, &req.prompt)
            .unwrap_or_else(|| req.prompt.clone()),
        None => req.prompt.clone(),
    };

    Ok(Order {
        prompt,
        account_choice,
        launch,
    })
}

/// Starts the run a person (or a chat, through MCP) asked for. An order that cannot run now is never
/// refused: it is held `queued` (`queued.rs`) and answered with its id and why it waits.
pub async fn create_run(
    State(state): State<AppState>,
    Json(req): Json<CreateRunRequest>,
) -> Result<Json<CreateRunResponse>, (StatusCode, String)> {
    let order = admit(&state, &req).await?;
    let warnings = create_run_warnings(&req.prompt, &req.mode);
    let prompt = order.prompt.clone();
    let account_choice = order.account_choice.clone();

    // Uncancellable: the run row is INSERTed `running` before the worktree is provisioned, so `git
    // worktree add` holds that window open for as long as git takes, and a request dropped inside
    // it would strand a `running` row with no task and no abort handle.
    crate::door::uncancellable(async move {
        // `create_run_with` rather than `create_run_inner`, which is the same funnel with this one
        // argument fixed at `None`.
        let error = match create_run_with(&state, order.into_new_run(&req)).await {
            Ok(id) => {
                return Ok(CreateRunResponse {
                    id,
                    queued: false,
                    reason: None,
                    warnings,
                });
            }
            Err(error) => error,
        };
        if !super::queued::waits_for_room(&error) {
            return Err((
                crate::execution::runs::create_run_status(&error),
                crate::execution::runs::create_run_reason(&error),
            ));
        }
        let reason = super::queued::waiting_reason(&state, req.project_id.as_deref(), &error).await;
        let id = super::queued::enqueue(&state.pool, &req, &prompt, account_choice, &reason)
            .await
            .map_err(|error| {
                tracing::warn!(%error, "could not queue a run that has to wait");
                let error = CreateRunError::Db(error);
                (
                    crate::execution::runs::create_run_status(&error),
                    crate::execution::runs::create_run_reason(&error),
                )
            })?;
        tracing::info!(run_id = id, %reason, "run queued until there is room");
        Ok(CreateRunResponse {
            id,
            queued: true,
            reason: Some(reason),
            warnings,
        })
    })
    .await
    .map_err(|status| {
        (
            status,
            "the run could not be created; the daemon logged why".to_owned(),
        )
    })?
    .map(Json)
}

/// Tags run `id` with the conversation that asked for it, when the request came from a chat turn.
/// The speaking run is `RUN_ID_HEADER`; a header naming a run that is not a turn tags nothing.
/// Best effort after the INSERT: a label for the Runs list that decides nothing.
pub(super) async fn tag_launching_chat(
    pool: &sqlx::SqlitePool,
    id: i64,
    headers: &axum::http::HeaderMap,
) {
    let Some(speaking) = headers
        .get(crate::daemon_client::RUN_ID_HEADER)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.parse::<i64>().ok())
    else {
        return;
    };
    let tagged = sqlx::query(
        "UPDATE runs SET launched_by_chat_id =
                (SELECT chat_id FROM runs WHERE id = ? AND mode = 'assistant')
          WHERE id = ?",
    )
    .bind(speaking)
    .bind(id)
    .execute(pool)
    .await;
    if let Err(error) = tagged {
        tracing::warn!(%error, id, speaking, "the run was created but not tagged with the chat that asked for it");
    }
}

/// Records on run `id` its parent run. The phase is NOT written here: it is born with the row
/// (`NewRun::phase`), because the hook gate's phase wall reads it on the run's first tool call and
/// a later UPDATE would leave a window. The parent is the request's `parent_run_id`, else the run
/// `RUN_ID_HEADER` names; one that is not an existing run tags no parent (warned if explicit). Best
/// effort after the INSERT.
pub(super) async fn tag_parent(
    pool: &sqlx::SqlitePool,
    id: i64,
    parent_run_id: Option<i64>,
    headers: &axum::http::HeaderMap,
) {
    let explicit = parent_run_id.is_some();
    let parent = parent_run_id.or_else(|| {
        headers
            .get(crate::daemon_client::RUN_ID_HEADER)
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.parse::<i64>().ok())
    });
    if parent.is_none() {
        return;
    }
    // `id != ?` keeps a run from being its own parent; a missing row yields NULL.
    let tagged = sqlx::query(
        "UPDATE runs SET parent_run_id = (SELECT id FROM runs WHERE id = ? AND id != ?)
          WHERE id = ?",
    )
    .bind(parent)
    .bind(id)
    .bind(id)
    .execute(pool)
    .await;
    if let Err(error) = tagged {
        tracing::warn!(%error, id, "the run was created but not tagged with its parent");
        return;
    }
    if explicit {
        let linked =
            sqlx::query_scalar::<_, Option<i64>>("SELECT parent_run_id FROM runs WHERE id = ?")
                .bind(id)
                .fetch_optional(pool)
                .await;
        if matches!(linked, Ok(Some(None))) {
            tracing::warn!(
                id,
                parent_run_id,
                "the run's parent_run_id names no other run; none recorded"
            );
        }
    }
}

/// Records on run `id` the Claude Code session that launched it, from `LAUNCH_SESSION_HEADER`. The
/// header is sent by the MCP server from the `session_id` the session's hook stamped into the
/// `create_run` call. A value that is not a plain session id tags nothing, and a run that already
/// has one keeps it. Best effort after the INSERT.
pub(super) async fn tag_launching_session(
    pool: &sqlx::SqlitePool,
    id: i64,
    headers: &axum::http::HeaderMap,
) {
    let Some(session) = headers
        .get(crate::daemon_client::LAUNCH_SESSION_HEADER)
        .and_then(|value| value.to_str().ok())
        .filter(|value| crate::daemon_client::valid_session_id(value))
    else {
        return;
    };
    let tagged = sqlx::query(
        "UPDATE runs SET launching_session_id = ? WHERE id = ? AND launching_session_id IS NULL",
    )
    .bind(session)
    .bind(id)
    .execute(pool)
    .await;
    if let Err(error) = tagged {
        tracing::warn!(%error, id, "the run was created but not tagged with the session that launched it");
    }
}

/// Where a tail read should resume from. Absent is the start.
#[derive(serde::Deserialize)]
pub struct TailQuery {
    pub since: Option<usize>,
}

/// What a run has written since `since`, while it is still writing.
#[derive(serde::Serialize)]
pub struct TailResponse {
    pub text: String,
    /// The offset to send back next time, in bytes (`since + text.len()`): a client counting
    /// characters would drift on the first non-ASCII byte.
    pub next: usize,
    /// Always `true` on a 200 — there is no live tail without a live run.
    pub live: bool,
}

/// Serves the live tail, and answers 204 when there is not one. 204, never 404: the usual reason is
/// a finished run whose output is in `runs.stdout` and `run_events`, and a client told the id is
/// wrong stops asking. No database work on this path, so a screen can poll it cheaply.
pub async fn get_run_tail(
    State(state): State<AppState>,
    Path(id): Path<i64>,
    Query(query): Query<TailQuery>,
) -> Result<Json<TailResponse>, StatusCode> {
    let since = query.since.unwrap_or(0);
    let text = read_tail(&state.run_tails, id, since).ok_or(StatusCode::NO_CONTENT)?;
    Ok(Json(TailResponse {
        next: since + text.len(),
        text,
        live: true,
    }))
}

pub async fn get_run(
    State(state): State<AppState>,
    Path(id): Path<i64>,
) -> Result<Json<RunStatusResponse>, StatusCode> {
    let mut run = sqlx::query_as::<_, RunStatusResponse>(
        // `cache_creation_tokens` and `authored_prompt_chars` are read and not answered: they are
        // the two inputs `with_prompt_budget` needs to derive the pair of estimates this response
        // does answer.
        "SELECT id, project_id, status, mode, gate_status, gate_exit_code, gate_output, exit_code,
                session_id, cost_usd, input_tokens, output_tokens, cache_read_tokens,
                num_turns, context_fill, initial_context, tools_given, steerable, successor_run_id, chat_id, cache_creation_tokens,
                authored_prompt_chars, model, effort, runner, route_mode, route_decision_id,
                advised_runner, advised_model, advised_effort, route_failed, account_id
         FROM runs WHERE id = ?",
    )
    .bind(id)
    .fetch_optional(&state.pool)
    .await
    .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?
    .ok_or(StatusCode::NOT_FOUND)?;
    let output = super::run_output::get(&state.pool, id)
        .await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?
        .unwrap_or_default();
    run.stdout = output.stdout;
    run.stderr = output.stderr;

    let (lineage, truncated) = super::lineage::load(&state.pool, id)
        .await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    let chain_ids: Vec<i64> = lineage.iter().map(|leg| leg.id).collect();
    run.part_of = super::lineage::part_of(&state.pool, id, &chain_ids)
        .await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    run.lineage = lineage;
    run.lineage_truncated = truncated;

    Ok(Json(run.with_prompt_budget()))
}

/// The header a caller sets to label the run it creates with where it came from. Only `voice` is
/// honoured; see `tag_origin`.
pub const ORIGIN_HEADER: &str = "x-nucleos-origin";

/// Stamps run `id` with `Origin::Voice` when `ORIGIN_HEADER` says `voice`. Only `voice` is
/// honoured: any other or absent value leaves the column NULL, because an origin is never invented.
/// A label already carried is kept; best effort after the INSERT.
pub(crate) async fn tag_origin(pool: &sqlx::SqlitePool, id: i64, headers: &axum::http::HeaderMap) {
    let voice = crate::assistant_types::Origin::Voice.as_wire();
    let Some(value) = headers
        .get(ORIGIN_HEADER)
        .and_then(|value| value.to_str().ok())
        .filter(|value| *value == voice)
    else {
        return;
    };
    let tagged = sqlx::query("UPDATE runs SET origin = ? WHERE id = ? AND origin IS NULL")
        .bind(value)
        .bind(id)
        .execute(pool)
        .await;
    if let Err(error) = tagged {
        tracing::warn!(%error, id, "the run was created but not labelled with its origin");
    }
}

#[cfg(test)]
mod origin_tests;

#[cfg(test)]
mod agnostic_matrix_tests;

#[cfg(test)]
mod phase_tests;

#[cfg(test)]
mod pause_tests;

#[cfg(test)]
mod account_search_tests {
    use super::*;

    fn filter(group_by_chat: bool) -> SearchFilter {
        SearchFilter {
            project_id: None,
            status: None,
            mode: None,
            q: None,
            since: None,
            until: None,
            limit: 50,
            live: false,
            chat_id: None,
            group_by_chat,
            hide_chat_turns: false,
            before: None,
        }
    }

    /// The run list answers `account_id` as `GET /runs/{id}` does, flat and grouped: the account a
    /// run ran under, and an explicit `null` for a run without one. The folded chat row is the
    /// positional UNION arm, so it is checked too.
    #[tokio::test]
    async fn the_run_list_carries_the_account_id_flat_and_grouped() {
        let pool = crate::testdb::fresh_pool().await;
        let insert = |prompt: &'static str, mode: &'static str, chat: Option<&'static str>| {
            let pool = pool.clone();
            async move {
                sqlx::query(
                    "INSERT INTO runs (prompt, status, mode, chat_id, created_at)
                     VALUES (?, 'completed', ?, ?, '2026-11-01T00:00:00Z')",
                )
                .bind(prompt)
                .bind(mode)
                .bind(chat)
                .execute(&pool)
                .await
                .unwrap()
                .last_insert_rowid()
            }
        };
        let with_account = insert("with account", "worktree", None).await;
        let without_account = insert("without account", "worktree", None).await;
        let turn = insert("chat turn", "assistant", Some("c-1")).await;
        for id in [with_account, turn] {
            sqlx::query("UPDATE runs SET account_id = 'claude:1a2b3c4d' WHERE id = ?")
                .bind(id)
                .execute(&pool)
                .await
                .unwrap();
        }

        for grouped in [false, true] {
            let rows = search(&pool, &filter(grouped)).await.unwrap();
            let account = |id: i64| {
                let row = rows.iter().find(|row| row.id == id).expect("listed");
                serde_json::to_value(row).unwrap()["account_id"].clone()
            };
            assert_eq!(
                account(with_account),
                "claude:1a2b3c4d",
                "grouped={grouped}"
            );
            assert_eq!(
                account(without_account),
                serde_json::Value::Null,
                "grouped={grouped}"
            );
            assert_eq!(account(turn), "claude:1a2b3c4d", "grouped={grouped}");
        }
        let folded = search(&pool, &filter(true)).await.unwrap();
        let folded_turn = folded.iter().find(|row| row.id == turn).expect("folded");
        assert_eq!(folded_turn.turns, Some(1));
    }
}

/// The page-of-ids step of `search` must read an index, never scan the table.
#[cfg(test)]
mod search_plan_tests {
    use super::*;

    fn filter(project_id: Option<&str>, status: Option<&str>) -> SearchFilter {
        SearchFilter {
            project_id: project_id.map(str::to_owned),
            status: status.map(str::to_owned),
            mode: None,
            q: None,
            since: None,
            until: None,
            limit: 50,
            live: false,
            chat_id: None,
            group_by_chat: false,
            hide_chat_turns: false,
            before: None,
        }
    }

    #[tokio::test]
    async fn the_id_page_of_a_search_never_scans_runs() {
        let pool = crate::testdb::fresh_pool().await;
        for filter in [
            filter(None, None),
            filter(Some("p1"), None),
            filter(Some("p1"), Some("completed")),
        ] {
            let mut query = sqlx::QueryBuilder::<sqlx::Sqlite>::new(
                "EXPLAIN QUERY PLAN SELECT id FROM runs WHERE 1 = 1",
            );
            push_search_filters(&mut query, &filter);
            push_before_cursor(&mut query, filter.before, " AND ");
            query
                .push(" ORDER BY created_at DESC, id DESC LIMIT ")
                .push_bind(filter.limit);
            let plan: Vec<(i64, i64, i64, String)> =
                query.build_query_as().fetch_all(&pool).await.unwrap();
            assert!(
                !plan.iter().any(|step| step.3.trim() == "SCAN runs"),
                "{filter:?}: {plan:?}"
            );
        }
    }
}
