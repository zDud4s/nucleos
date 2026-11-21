//! The route tables of the two scopes whose keys exist for a single kind of subprocess: a council
//! seat (`Scope::Service(Service::Council)`) and a team run (`Scope::TeamRun`).

use axum::http::Method;

/// Every route a council seat's tools reach, and nothing else.
///
/// This is the third of three independent reasons a seat cannot act, and the only one that holds
/// without anybody's cooperation. `ToolPolicy::McpOnly` is the CLI refusing itself every tool but
/// this server's; `hooks.rs` is the daemon refusing every name outside `mcp_tools::COUNCIL_TOOLS`
/// — and that second one is COOPERATIVE, because the `PreToolUse` hook fires only if the
/// `.claude/settings.json` resolved from the run's working directory registers it. A seat runs with
/// no working directory of its own. So the question "what if the hook never fires" has to have an
/// answer, and this table is it: with this key, `POST /runs` is 403 whatever the model decided.
///
/// It is why a seat gets a key of its own rather than the control token an orchestrator turn
/// carries. That turn holds the controls because approving a proposal on the owner's word is its
/// JOB; a council answers a question, and the design's third decision — reads only, never acts — is
/// a promise this list is what actually keeps.
///
/// Every entry is a GET of the owner's own state, which is the same content
/// `mcp_tools::COUNCIL_TOOLS` advertises. `GET /vcs/requests/{id}/wait` is absent for the reason
/// `READ_ONLY_ROUTES` gives for excluding it, and so is `vcs_ticket` from the tool list: it is the
/// read-back half of `vcs_request`, and a seat that cannot queue an operation has nothing to read
/// back.
pub(super) const COUNCIL_ROUTES: &[(Method, &str)] = &[
    (Method::GET, "/projects"),
    (Method::GET, "/runs/{id}"),
    (Method::GET, "/proposals"),
    // Both are administrative for an API key and reachable here, and the difference is who is
    // asking: an API key is a credential somebody pasted into a script, while this one is minted at
    // startup, never leaves the daemon's own subprocesses, and reads back to the owner's own
    // question. What a council costs and whether autonomy is switched off are two of the things a
    // person convenes one to ask about.
    (Method::GET, "/autopilot/budget"),
    (Method::GET, "/autopilot/kill"),
    // The public model catalogue, for `latest_models`: no owner data in it, and a seat asked which
    // model to use should not answer from its training data.
    (Method::GET, "/models/latest"),
    (Method::GET, "/email/queue"),
    (Method::GET, "/email/{id}"),
    (Method::GET, "/files"),
];

/// Every route a team agent's tools reach, and nothing else.
///
/// The argument is `COUNCIL_ROUTES`', repeated because the position is the same: `team.rs` launches
/// with `cwd: None`, so no `.claude/settings.json` of the owner's resolves and the `PreToolUse`
/// hook may never fire. This table is the answer to "what if the hook never fires" — with this key,
/// `POST /runs` is 403 whatever the model decided. Complete by construction, not by inspection.
///
/// It is pairs and not paths, and that is load-bearing: `http.rs` registers
/// `.route("/files", get(get_files).delete(delete_file))`, so a list of paths alone would hand a
/// department the deleting of the owner's folder along with the listing of it.
///
/// **Three deliberate differences from the council's list.**
///
/// `POST /web/search` and `POST /web/read` are here and are not there. A council answers from the
/// state of the machine; a department investigates the world, and one that cannot open a page
/// answers from what it half-remembers. The warning above `RUN_CREATING_ROUTES` — that a read
/// "pulls a stranger's prose into this machine's store and index, where later callers will meet it"
/// — is accepted rather than waved away, and it is what `web.rs` forcing `Requester::Autonomous`
/// for this scope pays for: what a department plants arrives quarantined.
///
/// `GET /autopilot/budget` and `GET /autopilot/kill` are there and are not here. The council's
/// reason — "what a council costs and whether autonomy is switched off are two of the things a
/// person convenes one to ask about" — does not transfer: a department is not convened to answer
/// about the machine, it is put to work in a domain.
///
/// `GET /projects`, `GET /runs/{id}` and `GET /proposals` are absent for that same reason. They are
/// the state of the house, which is a council's subject and not a marketing department's.
///
/// And one thing that is absent from BOTH, deliberately: `POST /hooks/pretooluse-decision`.
/// Including it would be worse than useless — `hooks::pretooluse_decision` checks the body's
/// `run_id` against the token only for `Scope::Run`, so a new scope on that route could name
/// somebody else's run, and every branch below reads that id's `mode`.
///
/// The list is NOT derived from `ToolEffect`. `ReadsOwn`/`ReadsUntrusted` answer "what does this do
/// to the turn that called it"; `permits` answers "what does this key reach". Deriving one from the
/// other would hand a department more reach than `ApiTokenLevel::ReadOnly` has — the kill switch,
/// the budget and the blocking `wait` would all arrive.
///
/// `ASSISTANT_ROUTES` (below) is the sibling for an orchestrator turn: what the daemon's MCP tools
/// reach with a key that is NOT the control token. Sandbox spec D5.
pub(super) const TEAM_ROUTES: &[(Method, &str)] = &[
    // The run's own folder, and the only route of the teams design that this scope opens. Which
    // folder is decided by the token, never by an argument — see `team.rs`.
    (Method::POST, "/team-files/read"),
    // The first of the three routes in this table that are not reads. It does not perform anything:
    // it records what the department asked for, and the core acts later if a human agrees
    // (`team::propose_action`). That is what keeps this table from growing one entry per action a
    // department might want — a `POST /email/send` here would have been the first of six, and by the
    // sixth this scope would no longer be describable in a sentence.
    //
    // Its GET twin, which lists the queue, is deliberately absent: a department may ask, and may not
    // read what every other department has asked for.
    //
    // **This comment used to end "and the only one there will ever be", and the line below it used
    // to open "The second and last".** Both were written as promises and neither survived the next
    // feature. What they were reaching for is worth keeping and is said here once instead: a route
    // is added to this table only when it lets a department SAY something — ask for an action, ask
    // for a colleague, tell a colleague — never when it lets one DO something. That rule has held
    // three times; the counting has not.
    (Method::POST, "/team-actions"),
    // Like the one above it, it records a request rather than performing one: nobody joins the
    // catalogue until a person says so. Unlike it, the daemon answers differently depending on WHICH
    // NODE of the run is calling — a specialist is refused — and that is decided inside the handler
    // against `team_runs.director_run_id`, because `permits` answers about keys and a key belongs to
    // the run rather than to a node.
    (Method::POST, "/team-recruits"),
    // Words for a colleague in the same department. The one route here whose effect is entirely
    // INSIDE the run that calls it: nothing leaves the machine, nobody is asked to approve, and what
    // it writes is read by another node holding this very same key.
    //
    // That containment is why the tool behind it is graded `WritesOwn` while the two above are
    // `Acts` — see `mcp_tools::TOOL_EFFECTS`. It is also why this route needs no ceiling in
    // `permits`: what bounds it is a per-run count the handler reads, and a scope cannot count.
    (Method::POST, "/team-notes"),
    // Words for the OWNER, in the one conversation this run was pointed at. It reaches outside the
    // department, which every other entry in this table does not — and it is still a SAYING and not
    // a DOING, which is the rule this table keeps: nothing runs, nothing is spent, and the daemon
    // chooses the destination from a column the department cannot read or set.
    (Method::POST, "/team-reports"),
    // The public model catalogue (`latest_models`), so a director naming a model for a teammate
    // does not guess from training data. Read-only and carries nothing of the owner's.
    (Method::GET, "/models/latest"),
    (Method::GET, "/email/queue"),
    (Method::GET, "/email/{id}"),
    (Method::GET, "/files"),
    (Method::POST, "/web/search"),
    (Method::POST, "/web/read"),
];
