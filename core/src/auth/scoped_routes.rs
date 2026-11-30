//! The route tables of the two scopes whose keys exist for a single kind of subprocess: a council
//! seat (`Scope::Service(Service::Council)`) and a team run (`Scope::TeamRun`).

use axum::http::Method;

/// Every route a council seat's tools reach, and nothing else.
///
/// The only reason a seat cannot act that holds without anybody's cooperation: `ToolPolicy::McpOnly`
/// is the CLI refusing itself, and `hooks.rs` refusing names outside `mcp_tools::COUNCIL_TOOLS` is
/// cooperative (the `PreToolUse` hook fires only if the run's working directory registers it, and
/// a seat has none). With this key, `POST /runs` is 403 whatever the model decided.
///
/// A seat gets its own key, not the control token: an orchestrator turn approves proposals as its
/// job, a council only answers (reads only, never acts).
///
/// Every entry is a GET of the owner's own state, the content `mcp_tools::COUNCIL_TOOLS`
/// advertises. `GET /vcs/requests/{id}/wait` is absent for the reason `READ_ONLY_ROUTES` gives.
pub(super) const COUNCIL_ROUTES: &[(Method, &str)] = &[
    (Method::GET, "/projects"),
    (Method::GET, "/runs/{id}"),
    (Method::GET, "/proposals"),
    // Administrative for an API key but reachable here: this key is minted at startup and never
    // leaves the daemon's own subprocesses. A council is convened to answer about its own cost and
    // whether autonomy is off, so it reads these two.
    (Method::GET, "/autopilot/budget"),
    (Method::GET, "/autopilot/kill"),
    // The public model catalogue, for `latest_models`: no owner data in it.
    (Method::GET, "/models/latest"),
    (Method::GET, "/email/queue"),
    (Method::GET, "/email/{id}"),
    (Method::GET, "/files"),
];

/// Every route a team agent's tools reach, and nothing else.
///
/// `team.rs` launches with `cwd: None`, so no `.claude/settings.json` resolves and the `PreToolUse`
/// hook may never fire; this table is the answer: with this key `POST /runs` is 403 whatever the
/// model decided.
///
/// Pairs, not paths, and that is load-bearing: `/files` is registered with both GET and DELETE, so
/// a list of paths alone would hand a department the deleting of the owner's folder.
///
/// Differences from the council's list: `POST /web/search` and `POST /web/read` are here (what
/// they pull in arrives quarantined, `web.rs` forces `Requester::Autonomous` for this scope);
/// `GET /autopilot/budget`, `GET /autopilot/kill`, `GET /projects`, `GET /runs/{id}` and
/// `GET /proposals` are absent, as they describe the machine's state, not a department's domain.
///
/// `POST /hooks/pretooluse-decision` is absent from both: `hooks::pretooluse_decision` checks the
/// body's `run_id` against the token only for `Scope::Run`, so a new scope there could name
/// somebody else's run.
///
/// The list is NOT derived from `ToolEffect`: that grades what a call does to the turn, `permits`
/// what a key reaches, and deriving one from the other would add the kill switch, the budget and
/// the blocking `wait`.
pub(super) const TEAM_ROUTES: &[(Method, &str)] = &[
    // The run's own folder; which folder is decided by the token, never by an argument.
    (Method::POST, "/team-files/read"),
    // Records what the department asked for; the core acts later if a human agrees
    // (`team::propose_action`). A route is added here only when it lets a department SAY something
    // (ask for an action or a colleague, tell a colleague), never when it lets one DO something.
    // Its GET twin, which lists the queue, is absent: a department may not read other departments' asks.
    (Method::POST, "/team-actions"),
    // Records a request rather than performing one. The handler refuses a specialist node
    // (`team_runs.director_run_id`), because `permits` answers about keys and a key belongs to the
    // run, not to a node.
    (Method::POST, "/team-recruits"),
    // Words for a colleague in the same department: the effect stays inside the run, so the tool is
    // graded `WritesOwn` (`mcp_tools::TOOL_EFFECTS`). A per-run count the handler reads bounds it,
    // since a scope cannot count.
    (Method::POST, "/team-notes"),
    // Words for the OWNER, in the one conversation this run was pointed at. Still a saying, not a
    // doing: the daemon chooses the destination from a column the department cannot read or set.
    (Method::POST, "/team-reports"),
    // The public model catalogue (`latest_models`): carries nothing of the owner's.
    (Method::GET, "/models/latest"),
    (Method::GET, "/email/queue"),
    (Method::GET, "/email/{id}"),
    (Method::GET, "/files"),
    (Method::POST, "/web/search"),
    (Method::POST, "/web/read"),
];
