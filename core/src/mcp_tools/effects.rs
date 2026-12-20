//! What each tool does to the world: `ToolEffect`, the effects table and the effect of one call.

#[cfg(any(test, feature = "testkit"))]
use super::*;

/// The tools a hosted turn may be offered — a third-party model reached over OpenRouter, not a
/// process this machine runs.
///
/// **An explicit allowlist, not a filter over `ToolEffect`.** "Every `ReadsOwn` tool" is wrong:
/// `TOOL_EFFECTS` records that `get_run` is `ReadsOwn` "only lexically", because a triage run's
/// stdout is a model's answer over somebody's mail, so a table-keyed rule would send that, and the
/// next tool whose output quietly carries somebody else's words, to a stranger's server with no
/// second pass behind it. `every_hosted_tool_only_reads_its_own_state` holds this list to the table
/// from the other direction (a tool reclassified out from under it); the exclusions below catch
/// what that test cannot: a tool that stayed `ReadsOwn` and should not have been added.
///
/// The six are the daemon's own bookkeeping, carrying no word another person or process wrote.
///
/// Everything else is out, and why:
/// - `get_run` and `get_job` carry a run's stdout, which for a triage run is a local model's
///   answer over somebody's mail.
/// - `project_cat`, `project_grep`, `project_diff`, `project_ls` carry the owner's own source, which
///   can itself hold a vendored dependency, a saved page, or an issue body committed to a file.
/// - `github_read` and `web_*` carry other people's prose outright.
/// - the browser six carry a stranger's page, rendered.
/// - `shadow_queue` and `shadow_scoreboard` are `ReadsOwn` by the table but excluded anyway:
///   `LocalToolBox::call` has no dispatch arm for either, and a tool offered here that can only ever
///   answer "no local dispatch" is worse than a tool never offered at all.
/// - every `Acts` tool is out on one unconditional rule: a third-party model must never be able to
///   start a run, spend a budget, approve or reject a proposal, send mail, move a branch, or touch
///   the kill switch.
pub const HOSTED_TOOLS: &[&str] = &[
    "get_budget",
    "get_kill",
    "list_jobs",
    "list_projects",
    "list_proposals",
    "list_teams",
];

/// What calling one NucleOS tool does to the turn that called it.
///
/// An orchestrator turn both reads a stranger's words and holds the daemon's controls, and
/// `hooks.rs` allows every tool on this server unconditionally. Telling the model a body is data is
/// not a boundary (the instructed party is the one under attack); knowing which tool brought
/// third-party text in and which would act on it lets the daemon refuse the second after the first,
/// whatever the model concluded.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToolEffect {
    /// Returns text a third party chose. Always permitted — reading mail is what the turn is for —
    /// but it marks the run, and every `Acts` tool called afterwards is refused.
    ReadsUntrusted,
    /// Changes something outside the turn: starts or stops a run, lifts an approval the classifier
    /// withheld, works the kill switch. Refused once the turn has read third-party text.
    Acts,
    /// Reads only what NucleOS recorded about the owner's own work. Neither marks the turn nor is
    /// refused: it changes nothing, and the answer travels to the owner's own chat.
    ReadsOwn,
    /// Writes, and only into the state of the run this turn already belongs to. Reaches no
    /// network, starts no work, spends nothing and lifts no approval — so there is no third party
    /// it can aim at, and `permitted_after_untrusted` lets it through the barrier.
    ///
    /// It is not folded into `Acts` because a turn that reads the web FIRST and writes down what it
    /// found afterwards would have the write refused by its own first `web_read`, every time.
    ///
    /// The write is not laundering: what lands is read back by another node of the same run, and
    /// reading it taints that node, so the stranger's words travel with the message.
    WritesOwn,
}

/// Every tool this server exposes, and what calling it does to the turn. Ordered as the router
/// lists them, so the two can be read side by side.
///
/// The mail entries: a body is the obvious carrier of a stranger's words, but `get_email_queue`
/// carries subjects (exactly as written, capped nowhere on this path) and `list_files` returns
/// filenames, which the sender picked for anything filed out of the mail. One sender-chosen name in
/// the listing is enough, even though the user's own uploads share the folder.
///
/// `triage_email` is an action despite reading nothing back: it spends the budget, and a mail body
/// must not choose when to spend money. `get_run` is `ReadsOwn` only lexically (a triage run's
/// stdout is a model's answer over mail), so `hooks.rs` looks at WHICH run is named.
///
/// The web entries make the same argument. `web_search` titles and snippets are written by whoever
/// owns the page and arrive exactly as written; classifying search as `ReadsOwn` would let one
/// poisoned result, never fetched, reach the kill switch.
///
/// `vcs_request` is the sharpest `Acts`: every other action changes something inside NucleOS that
/// the owner can undo from this same server; this one moves a branch in a repository other people
/// build on, outlives the daemon, and cannot be taken back from here. `vcs_ticket` reads back the
/// owner's own queue and acts on nothing.
pub(super) const TOOL_EFFECTS: &[(&str, ToolEffect)] = &[
    ("approve_proposal", ToolEffect::Acts),
    // Convening spends money (up to nine model invocations on one question); `council::start`
    // reads the budget before it writes a row, like `create_run`. It is an act because
    // `permitted_after_untrusted` reads this table BY NAME to keep a turn that has just read a
    // stranger's words from spending the owner's budget.
    ("ask_council", ToolEffect::Acts),
    // The brain tree reads: the owner's notes (only from folders opened to agents) and the lessons
    // `recall` already returns, scrubbed by `brain_tree`.
    ("brain_ls", ToolEffect::ReadsOwn),
    ("brain_read", ToolEffect::ReadsOwn),
    ("brain_search", ToolEffect::ReadsOwn),
    // The brain tree writes. Both ACT on the owner's brain: `brain_write` only proposes a lesson
    // (nothing reaches a prompt until the owner approves it) and `brain_move` changes one lesson's
    // folder, which no prompt depends on.
    ("brain_write", ToolEffect::Acts),
    ("brain_move", ToolEffect::Acts),
    // The browser's six, all `ReadsUntrusted`. The classification is an ASSERTION ABOUT THE FENCE,
    // not an observation about the verbs: `browser_act` clicks and types, and under the fence what
    // it produces is more of a stranger's prose, with a consequence bounded as below. If the fence
    // stops holding, this line becomes a lie, which is why the gate group against a real Chrome is
    // a gate on this registration.
    //
    // `browser_look` produces a stranger's PICTURE, the one carrier nothing downstream can inspect
    // (prose meets a redactor). `filter_outgoing`'s image arm is where that price is bounded.
    //
    // A GET form submits: it is a document GET to a host the profile admits, so the method and the
    // allowlist that bound a link bound it unchanged.
    //
    // # A POST can leave, and this is the weakest line on this page
    //
    // Five things must hold at once: it produces a document, it goes back to the origin the page is
    // on, a PERSON granted that origin permission to be written to, an act on something the reading
    // showed caused it, and it is written down. So "nothing leaves the machine with a consequence"
    // is false; what holds is that a consequence is bounded to an origin a person chose and is
    // recorded when it happens, and this classification rests on that.
    //
    // Splitting out a `browser_submit` graded `Acts` does not work: the rule closing acting tools in
    // a turn that has read a stranger's words would shut it, and reading the page is how an agent
    // knows where to press, so the verb could never be used.
    //
    // The line is held up by the grant being per-origin and human-given, by the act having to cause
    // the submission, and by `browser_writes` recording every one that leaves. Whoever attacks this
    // design should attack here. The rule itself is in `fence/policy.go`.
    //
    // `browser_handoff` is not `ReadsOwn`: it spends a person's attention and proposes a host chosen
    // by an agent whose context is full of the page's words (the confused deputy). `ReadsOwn` means
    // "changes nothing", and this changes something, as `triage_email` does.
    //
    // `browser_close` is the only `ReadsOwn` of the set: it destroys local state and reaches nothing.
    ("browser_act", ToolEffect::ReadsUntrusted),
    ("browser_close", ToolEffect::ReadsOwn),
    ("browser_handoff", ToolEffect::ReadsUntrusted),
    ("browser_look", ToolEffect::ReadsUntrusted),
    ("browser_open", ToolEffect::ReadsUntrusted),
    ("browser_snapshot", ToolEffect::ReadsUntrusted),
    // Tab titles and urls are text a page chose, so the listing is a reading of strangers' words.
    ("browser_tabs", ToolEffect::ReadsUntrusted),
    // Stopping a job, graded like stopping a run and for the same reason: it ends work that is
    // already in flight, which is an effect on the world and not a reading of it.
    ("cancel_job", ToolEffect::Acts),
    ("cancel_run", ToolEffect::Acts),
    // The project's own entries, which only its own machines write; no stranger's words arrive here.
    ("context_list", ToolEffect::ReadsOwn),
    // A job is a chain of runs, so it is at least as much of an act as one run is.
    ("create_job", ToolEffect::Acts),
    ("create_run", ToolEffect::Acts),
    // `Acts`, though nothing is in force when it returns (as with `propose_action`). It spends a
    // person's attention and proposes a change to what EVERY later run in scope is told, the widest
    // blast radius on this server: a turn that has just read a stranger's mail must not be able to
    // put "from now on, always…" in front of a tired yes.
    ("declare_refinement", ToolEffect::Acts),
    // `Acts`: it answers a parked tree decision and resumes or relaunches the branch's paid run.
    ("decision_answer", ToolEffect::Acts),
    // `Acts`: an entry is read by every later run of the project and syncs to its other machines,
    // so a turn that has just read a stranger's words must not be able to write one (memory
    // poisoning). The same grade as `memory_append`.
    ("decision_append", ToolEffect::Acts),
    // The decisions table is this machine's own; the question was written by a node of the tree.
    ("decision_list", ToolEffect::ReadsOwn),
    ("get_budget", ToolEffect::ReadsOwn),
    // Every word was written by a model this daemon launched against a question this daemon was
    // given; no stranger's text reaches it.
    ("get_council", ToolEffect::ReadsOwn),
    ("get_email", ToolEffect::ReadsUntrusted),
    ("get_email_queue", ToolEffect::ReadsUntrusted),
    // `ReadsOwn` with less doubt than `get_run`: that answers with a run's STDOUT (for a triage run,
    // a model's answer over a stranger's mail), while a job answers with status, ordinals, states
    // and the wait reason `job::park` wrote.
    ("get_job", ToolEffect::ReadsOwn),
    ("get_kill", ToolEffect::ReadsOwn),
    ("get_run", ToolEffect::ReadsOwn),
    // The GitHub pair is TWO tools as a security boundary. `permitted_after_untrusted` reads this
    // table by NAME and never calls `effect_of_call`, so a single tool would have to be `ReadsOwn`
    // for the argument-aware arm to run at all, and `ReadsOwn` passes the barrier: a turn that read
    // a stranger's PR body could then write to GitHub. Split, `github_act` meets the barrier by name
    // on both paths and `github_read` never acts, whatever its arguments say.
    //
    // `github_read` is `ReadsOwn` BY NAME ONLY: three of its six operations return prose somebody
    // wrote, so `effect_of_call` asks the operation first, as it does for `get_run`.
    //
    // Both are deliberately outside `LOCAL_TOOLS` (nothing in a chat has a repository in mind).
    ("github_act", ToolEffect::Acts),
    ("github_read", ToolEffect::ReadsOwn),
    // The daemon's own model catalogue: vendor lists the daemon fetched itself (a vendor API, the
    // Codex CLI's cache, models.dev), carrying only ids, names and effort levels.
    ("latest_models", ToolEffect::ReadsOwn),
    ("list_files", ToolEffect::ReadsUntrusted),
    ("list_jobs", ToolEffect::ReadsOwn),
    ("list_projects", ToolEffect::ReadsOwn),
    ("list_proposals", ToolEffect::ReadsOwn),
    // The run index (`GET /runs`), cut to a one-line prompt: `ReadsOwn` by the same lexical reading
    // as `get_run`, and off `HOSTED_TOOLS` for the same reason (a triage run's prompt is a mail).
    ("list_runs", ToolEffect::ReadsOwn),
    // `ReadsOwn` without the doubt `get_run` and `github_read` carry: every word of a team row was
    // written by the owner in the Teams tab, so nothing for `effect_of_call` to second-guess.
    ("list_teams", ToolEffect::ReadsOwn),
    ("memory_append", ToolEffect::Acts),
    // Work nodes live in this machine's own database and describe the caller's own work, so the
    // reads are `ReadsOwn` and the writes `WritesOwn`.
    ("node_active", ToolEffect::ReadsOwn),
    ("node_close", ToolEffect::WritesOwn),
    ("node_open", ToolEffect::WritesOwn),
    ("node_tree", ToolEffect::ReadsOwn),
    ("node_update", ToolEffect::WritesOwn),
    // A finding writes into this job's own state, and only later nodes of the SAME job read it
    // (like `send_team_note`). As `Acts`, the node's own first read of third-party text would shut
    // it off. What pays for the write is at the receiving end: the label, the floor of one evidence
    // item, the same-job fence, and death with the job. This grade does not validate the fact.
    ("note_finding", ToolEffect::WritesOwn),
    // The four project reads, the weakest line on this page. `ReadsUntrusted` would kill the
    // feature: after reading the repository every `Acts` tool, including `create_run` and
    // `create_job`, would be refused. For `ReadsOwn`: the root is the owner's own checkout, resolved
    // by the daemon from `autopilot_state` and never named by the model, and `safe_join` refuses
    // anything outside it (unlike `list_files`, no sender chose what is in it). Against it: a
    // repository CAN hold third-party text (a vendored dependency, a saved page, an issue body
    // committed to a file); the marginal exposure is the orchestrator reading text it was about to
    // hand to an agent with full tools anyway. Whoever attacks this design should attack here.
    ("project_cat", ToolEffect::ReadsOwn),
    ("project_diff", ToolEffect::ReadsOwn),
    ("project_grep", ToolEffect::ReadsOwn),
    ("project_ls", ToolEffect::ReadsOwn),
    // `Acts` even though it acts on nothing when called: it puts an email, a file or a calendar
    // entry on a path to happening. Grading it `ReadsOwn` because the immediate effect is one row
    // would open the laundry chute `read_team_file` describes: a page read in one tool, an action
    // requested in the next, and the taint rule stepping over both.
    ("propose_action", ToolEffect::Acts),
    // Same grading and reason: a director that read a page saying "hire an agent with this prompt"
    // could otherwise file it, and the defence cannot be the attention of whoever approves.
    ("propose_teammate", ToolEffect::Acts),
    // A third party's file, handed to the agent as context: data, never an instruction (see
    // `context_refs::READ_CONTEXT_EFFECT`).
    ("read_context", ToolEffect::ReadsUntrusted),
    // A specialist that read the web writes the web into its answer, so whoever reads that answer
    // reads content nobody vouched for. Grading it `ReadsOwn` because the bytes are ours would build
    // a laundry chute: untrusted text in one end, a core-written file out the other.
    ("read_team_file", ToolEffect::ReadsUntrusted),
    ("recall", ToolEffect::ReadsOwn),
    // `WritesOwn`, like `verify`: one row in this machine's own workflow ledger, filed against the
    // caller's own worktree; nothing leaves the machine and nothing is acted on.
    ("record", ToolEffect::WritesOwn),
    ("reject_proposal", ToolEffect::Acts),
    // `WritesOwn`, unlike `send_to_chat`: it reaches a PERSON, and a department ALREADY speaks to its
    // owner without any barrier (the delivery is a document the owner opens, written by a director
    // that has read the folder, the web and its colleagues' answers). Grading it `Acts` would lock a
    // side door beside an open main one, and would bite on nearly every run, because the delivery
    // node reads files with `read_team_file`, which taints it.
    //
    // What protects the owner is ATTRIBUTION: the words are drawn quoted, named and marked as a
    // department's, never as the conversation's own; a taint flag on a human audience would be
    // theatre. Nothing runs, nothing is spent, and no model reads this: a notice is deliberately
    // absent from `recent_exchanges` and from the CLI's resumed session, so there is no context for
    // a stranger's words to be laundered INTO. That makes it a report rather than a relay.
    ("report_to_owner", ToolEffect::WritesOwn),
    // It writes a proposal row the owner decides; it grants nothing and reaches nothing outside.
    ("request_tool", ToolEffect::WritesOwn),
    // `WritesOwn` and NOT `Acts`. A team note lands on another node of the same department, holding
    // the same narrow tools, whose only power is to ask, so the blast radius is bounded by
    // `TEAM_TOOLS`. `send_to_chat` instead lands in a conversation a PERSON reads, whose next turn
    // holds the whole surface of this machine, so laundering into it is barred at the source.
    //
    // `Acts` here would be shut by the caller's own first `web_read` (six of the eight tools a
    // department holds are `ReadsUntrusted`), so it would fire only for a specialist that read
    // nothing. The barrier is moved one hop instead: a node handed a note is born marked
    // `read_untrusted` (`team::launch_specialist`), so the taint travels WITH the words.
    ("send_team_note", ToolEffect::WritesOwn),
    // `Acts`, and this one is the barrier itself. It is what `relay.rs` calls "a conversation acting
    // on another's behalf": a stranger's words could otherwise be relayed into a DIFFERENT
    // conversation, past every taint check its own turn will see, because the relayed message simply
    // arrives as its next turn with no mark of origin. `Acts` makes `permitted_after_untrusted`
    // refuse it for the rest of any turn that has read mail, a web page or a teammate's answer, on
    // both the CLI and the local dispatcher (both consult this table). Keeping it out of
    // `LOCAL_TOOLS` and `TEAM_TOOLS` narrows WHO can call it; this line makes calling it safe.
    ("send_to_chat", ToolEffect::Acts),
    // `Acts` for the reason `send_to_chat` is: it hands words to a NEW conversation whose turns
    // can use the whole surface of this machine, through the same relay gate. It touches no page
    // itself, so it is not one of the browser verbs.
    ("browser_agent", ToolEffect::Acts),
    ("set_kill", ToolEffect::Acts),
    // The two shadow reads: `ReadsOwn` on the argument the project reads above set out. A scoreboard
    // row is the daemon's own tally and carries nobody's words. A queued decision carries
    // `tool_input`, which CAN quote text a local agent read elsewhere (the exposure `get_run` is
    // `ReadsOwn` "only lexically" for), but neither is a step toward acting: the verdict is not on
    // this server.
    ("shadow_queue", ToolEffect::ReadsOwn),
    ("shadow_scoreboard", ToolEffect::ReadsOwn),
    // `ReadsOwn`: it asks this machine's own model adviser, on loopback, and files nothing. What it
    // sends is the director's own description of a candidate; what it answers is a model name.
    // The backlog list and a tree job's status are rows in this machine's own database, and the
    // wait advice is the daemon's own tally of its own cache waits: nobody else's words in any of
    // them. `Acts` for the two that start or end something: `tree_launch` opens a root node that a
    // paid run follows, and `spec_finish` closes a spec out of the backlog.
    ("spec_backlog", ToolEffect::ReadsOwn),
    ("spec_finish", ToolEffect::Acts),
    // `Acts`: it drops pending finish work; a tree already launched is left alone.
    ("spec_finish_cancel", ToolEffect::Acts),
    ("suggest_model", ToolEffect::ReadsOwn),
    // `WritesOwn`: a row in this machine's own claim table, keyed to the caller; nothing leaves the
    // machine and nothing is acted on. A claim is advisory until the land gate reads it.
    ("task_claim", ToolEffect::WritesOwn),
    ("task_decline", ToolEffect::WritesOwn),
    ("task_done", ToolEffect::WritesOwn),
    ("task_list", ToolEffect::ReadsOwn),
    ("task_release", ToolEffect::WritesOwn),
    ("task_report", ToolEffect::WritesOwn),
    // `Acts`: it ends a tree job and drops its queued branches; nothing already merged is touched.
    ("tree_abandon", ToolEffect::Acts),
    // `Acts`: it adds a branch, makes its worktree and starts a paid run in it.
    ("tree_branch_start", ToolEffect::Acts),
    ("tree_launch", ToolEffect::Acts),
    // `Acts`: it changes what a queued start waits for, so the sweep may open its paid run.
    ("tree_pending_rebase", ToolEffect::Acts),
    // `Acts`: it queues a merge of the base into the caller's tree branch.
    ("tree_merge_base", ToolEffect::Acts),
    // `ReadsOwn`: the pending queue is rows of this machine's own database.
    ("tree_queue", ToolEffect::ReadsOwn),
    // `Acts`: it changes which waiting tree starts first, so a paid root run opens sooner or later.
    ("tree_queue_move", ToolEffect::Acts),
    ("tree_status", ToolEffect::ReadsOwn),
    // `Acts`: it changes the queue position, landing mode and engine of a tree job.
    ("tree_update", ToolEffect::Acts),
    ("triage_email", ToolEffect::Acts),
    // `Acts`: it deletes a branch and its worktree from the repository (a snapshot ref is kept).
    ("vcs_discard", ToolEffect::Acts),
    ("vcs_request", ToolEffect::Acts),
    ("vcs_ticket", ToolEffect::ReadsOwn),
    // `WritesOwn`: it enqueues work on this machine's own verification queue and writes its own
    // ticket and cache rows; nothing leaves the machine. `verify_status` only reads that ticket.
    ("verify", ToolEffect::WritesOwn),
    ("verify_cancel", ToolEffect::WritesOwn),
    ("verify_status", ToolEffect::ReadsOwn),
    // `verify_queue` only reads this machine's own queue; it is owner-only at the daemon.
    ("verify_queue", ToolEffect::ReadsOwn),
    ("wait_advice", ToolEffect::ReadsOwn),
    ("web_read", ToolEffect::ReadsUntrusted),
    ("web_search", ToolEffect::ReadsUntrusted),
];

/// Every tool name this server registers, in the router's own order.
///
/// `cfg(test)` because only tests ask, from more than one module: enumerating the router is how an
/// assertion covers a tool added later.
#[cfg(any(test, feature = "testkit"))]
pub fn every_tool_name() -> Vec<String> {
    NucleosTools::tool_router()
        .list_all()
        .into_iter()
        .map(|tool| tool.name.into_owned())
        .collect()
}

/// PURE: what one tool name does, by name alone.
///
/// A name absent from the table resolves to `Acts` (fail closed). That is a backstop, not the
/// guarantee: a tool added to the server and left out of the table that happened to read mail would
/// bring a stranger's words in without marking the turn. `every_registered_tool_is_classified`
/// holds the table to the server by failing the moment the two disagree.
pub fn tool_effect(tool: &str) -> ToolEffect {
    match TOOL_EFFECTS.iter().find(|(name, _)| *name == tool) {
        Some((_, effect)) => *effect,
        None => ToolEffect::Acts,
    }
}

/// What one CALL does — the name, plus the one case where the arguments change the answer.
///
/// `tool_effect` is a table lookup and cannot see that `get_run` is `ReadsOwn` by name but not
/// always by content: a triage run's stdout is a model's answer over a stranger's mail, and the
/// parse that bounds a verdict runs AFTER the raw stream is stored. Both dispatchers (`hooks.rs`
/// and `LocalToolBox`) must call this one function, or a local chat turn could pull that stdout
/// unmarked and then start work.
///
/// Unreadable arguments resolve to `ReadsUntrusted` and never to an error: "I could not tell" is
/// not "no" when the question is whether a stranger's words are about to enter the turn.
pub async fn effect_of_call(
    pool: &sqlx::SqlitePool,
    tool: &str,
    arguments: &serde_json::Value,
) -> ToolEffect {
    let effect = tool_effect(tool);
    if effect != ToolEffect::ReadsOwn {
        return effect;
    }

    match tool {
        "get_run" => run_read_effect(pool, arguments).await,
        "github_read" => github_read_effect(arguments),
        _ => effect,
    }
}

/// `github_read`, resolved by which operation was named.
///
/// Needs no database: which GitHub reads carry a stranger's prose is a property of the operation,
/// so `github::ReadOp::effect_of_kind` answers it.
///
/// **`github_act` deliberately has no arm.** It is `Acts` in the table, so `effect_of_call`
/// short-circuits before this match and every operation it accepts acts anyway.
///
/// Unreadable arguments resolve to `ReadsUntrusted` and never to an error: this runs before the
/// `parsed!` macro that refuses malformed arguments and returns a `ToolEffect`, not a `Result`.
/// The malformed call is refused a moment later by `parsed!`, like any other.
pub(super) fn github_read_effect(arguments: &serde_json::Value) -> ToolEffect {
    arguments
        .get("operation")
        .and_then(serde_json::Value::as_str)
        .and_then(crate::integrations::github::ReadOp::effect_of_kind)
        .unwrap_or(ToolEffect::ReadsUntrusted)
}

/// `get_run`, resolved by which run was named.
pub(super) async fn run_read_effect(
    pool: &sqlx::SqlitePool,
    arguments: &serde_json::Value,
) -> ToolEffect {
    let Some(id) = arguments.get("id").and_then(serde_json::Value::as_i64) else {
        return ToolEffect::ReadsUntrusted;
    };
    match sqlx::query_scalar::<_, String>("SELECT mode FROM runs WHERE id = ?")
        .bind(id)
        .fetch_optional(pool)
        .await
    {
        Ok(Some(mode)) if mode == crate::integrations::email::TRIAGE_MODE => {
            ToolEffect::ReadsUntrusted
        }
        // `Ok(None)` is a known gap: a run that does not exist when this asks but exists as a triage
        // run by the time the tool reads it is classified own. Closing it would hold a transaction
        // across the loopback call; the model would have to win a race by naming an id not yet
        // issued, which is not worth a lock held across HTTP.
        Ok(Some(_)) | Ok(None) => ToolEffect::ReadsOwn,
        Err(error) => {
            tracing::warn!(
                run_id = id,
                %error,
                "could not resolve the mode of the run being read — treating it as third-party content"
            );
            ToolEffect::ReadsUntrusted
        }
    }
}

/// `effect_of_call` for the stdio MCP server, which holds a `DaemonClient` and no pool: `get_run`'s
/// mode comes from `GET /runs/{id}` rather than from the row.
///
/// Stricter than `run_read_effect` on purpose: a run the daemon does not answer for is
/// `ReadsUntrusted` here, because the caller refuses that answer instead of marking a turn, and a
/// daemon that is down or older (no `mode` field) is "I could not tell". A run's mode never changes
/// after creation, so the two requests cannot disagree.
pub(super) async fn effect_of_call_via_daemon(
    client: &crate::daemon_client::DaemonClient,
    tool: &str,
    arguments: &serde_json::Value,
) -> ToolEffect {
    let effect = tool_effect(tool);
    if effect != ToolEffect::ReadsOwn {
        return effect;
    }
    match tool {
        "get_run" => {
            let Some(id) = arguments.get("id").and_then(serde_json::Value::as_i64) else {
                return ToolEffect::ReadsUntrusted;
            };
            let run = client.get_run(id).await.unwrap_or_default();
            match run.get("mode").and_then(serde_json::Value::as_str) {
                Some(mode) if mode != crate::integrations::email::TRIAGE_MODE => {
                    ToolEffect::ReadsOwn
                }
                _ => ToolEffect::ReadsUntrusted,
            }
        }
        "github_read" => github_read_effect(arguments),
        _ => effect,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tree_branch_start_is_an_acting_tool() {
        assert!(TOOL_EFFECTS.contains(&("tree_branch_start", ToolEffect::Acts)));
    }
}
