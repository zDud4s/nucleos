//! Which tools each box serves, the admission rule, and the worktree, ticket and client a box's calls are held to.

use super::*;

/// The tools a turn answered by a model on this machine may be offered.
///
/// Every `ReadsOwn` tool, the two mail reads, plus `create_run` and `create_job`.
///
/// The mail reads put a stranger's words in the turn's context, which is why `local_agent.rs`
/// carries a taint barrier rather than a fixed list: once a turn reads mail, `run_turn` refuses
/// every `Acts` tool for the rest of it (`ToolEffect::ReadsUntrusted`, enforced by `hooks.rs` for
/// a cloud run). Without it, "read this mail" plus "start a job" would let a sender write the job.
///
/// `list_files` is `ReadsUntrusted` too and is deliberately NOT here: every untrusted tool added
/// widens the surface for no gain.
///
/// `approve_proposal`, `reject_proposal`, `cancel_run` and `set_kill` are absent: they are the
/// controls reached for when something goes wrong and stay where the person can see what they
/// agree to. `vcs_request` is absent for the reason stated below it in `TOOL_EFFECTS`: its effect
/// outlives the daemon and cannot be taken back from here.
///
/// `list_teams` is here only because `create_job` is: `create_job` takes a `team_id`, and a turn
/// that cannot learn which teams exist can only guess one, which the daemon refuses.
pub const LOCAL_TOOLS: &[&str] = &[
    "create_job",
    "create_run",
    // Here and on no other list: a chat is one turn the owner is watching. A team or a council
    // declaring is a wider decision (several agents launched by one sentence, each able to queue a
    // change to every later run's brief) and must be taken deliberately, here, in writing.
    "declare_refinement",
    "get_budget",
    "get_email",
    "get_email_queue",
    "get_job",
    "get_kill",
    "get_run",
    "latest_models",
    "list_jobs",
    "list_projects",
    "list_proposals",
    "list_runs",
    "list_teams",
    // A chat that can teach the layer can also ask what people approved into it.
    "recall",
    "vcs_ticket",
];

/// The tools a council seat may be offered, whichever machine answers it.
///
/// Named rather than computed: "everything that is not `Acts`" would hand a council every tool
/// added to this server later, decided by whoever added it. A seat answers with up to eight
/// siblings beside it, so its surface is decided here, once.
///
/// It is what this machine already knows and NOTHING that acts: no work started, no approval
/// lifted, no switch touched. `create_run` and `create_job` are on `LOCAL_TOOLS` and absent here
/// because a council is up to eight agents launched by one sentence.
///
/// `list_files` IS here (unlike `LOCAL_TOOLS`): it answers "what has arrived about X" when the seat
/// can then read the mail it came from.
///
/// **`web_search` and `web_read` are absent on purpose.** Both are `ReadsUntrusted` rather than
/// `Acts`, so no taint rule excludes them and this list is the only thing that does. A council
/// fans one question into up to eight agents, multiplying egress by eight; and an all-local roster
/// is how a question stays on this machine, which a `kind: local` seat holding `web_search` would
/// break.
///
/// The taint rule (`ReadsUntrusted` then no `Acts`) still applies and is redundant here by
/// construction, since there is no `Acts` on this list. `every_council_tool_only_reads` holds this
/// list to `TOOL_EFFECTS`, so reclassifying a tool as `Acts` without removing it from here fails
/// the gate.
///
/// `vcs_ticket` is absent: it reads back `vcs_request`, which a seat cannot queue.
pub const COUNCIL_TOOLS: &[&str] = &[
    "get_budget",
    "get_email",
    "get_email_queue",
    "get_kill",
    "get_run",
    "latest_models",
    "list_files",
    "list_projects",
    "list_proposals",
];

/// The tools a team agent may be offered — a director or a specialist, cloud or local.
///
/// **This list is economy; `auth::TEAM_ROUTES` is the boundary.** Narrowing `--allowedTools` to it
/// stops the model from seeing a tool it would only be refused: `runner.rs` otherwise grants
/// `mcp__nucleos__*` wholesale and a specialist calling `create_run` takes a 403 and burns turns.
///
/// **The two lists must not diverge; `every_team_tool_has_a_route` holds them together.** A tool
/// offered to the model and refused by the token is a rain of untraceable 403s; one refused to the
/// model and permitted by the token is a boundary nobody tests.
///
/// Written out, not computed, for the reason `COUNCIL_TOOLS` gives.
///
/// Versus the council list: `web_search` and `web_read` are the deliberate divergence (a
/// department investigates the world); `read_team_file` is new; `get_budget`, `get_kill`,
/// `list_projects` and `list_proposals` are dropped as a council's subject, not a department's.
///
/// `propose_action` and `propose_teammate` are the only `Acts` a department will ever hold.
/// `propose_action` performs nothing itself (it records an intention the core carries out if a
/// human agrees), so one name covers every action a department may be granted. It is graded `Acts`
/// on purpose: a specialist that has read a web page or a colleague's file loses it for the rest of
/// the turn.
///
/// `send_team_note` is neither a read nor an ask: it writes a row that another node of the SAME run
/// is handed, so it is `WritesOwn` and not `Acts`. That grading is load-bearing: six of the other
/// names are `ReadsUntrusted`, so as an action it would be shut by the caller's first `web_read`.
/// Reading a note taints the receiving node, so the stranger's words travel WITH the message and
/// the blast radius stays inside this list.
pub const TEAM_TOOLS: &[&str] = &[
    "get_email",
    "get_email_queue",
    "latest_models",
    "list_files",
    "propose_action",
    // Offered to every team agent and answered only for the director. The handler narrows it
    // against `team_runs.director_run_id`, because a team's key names the RUN and both nodes present
    // the identical one. A specialist that calls it is told so in an actionable sentence.
    "propose_teammate",
    "read_team_file",
    "report_to_owner",
    "send_team_note",
    // Director-only like `propose_teammate`, and narrowed the same way, in the handler.
    "suggest_model",
    "web_read",
    "web_search",
];

/// The tools only a job node can answer, kept out of the chats' door.
///
/// A finding belongs to one running job node. Offering it through `LOCAL_TOOLS` would give a chat
/// that authority.
///
/// `verify` and `verify_status` are listed too, so a job node can verify its own worktree (they are
/// in `--allowedTools` through this list) — but, unlike `note_finding`, they are also offered to
/// every other box: see `EVERY_BOX_TOOLS`. `record` rides with them: a job node files its workflow
/// ledger records against the same worktree it verifies.
pub const JOB_NODE_TOOLS: &[&str] = &[
    "note_finding",
    "record",
    "verify",
    "verify_status",
    "task_list",
    "task_claim",
    "task_release",
    "task_done",
    "task_report",
    "task_decline",
];

/// The members of `JOB_NODE_TOOLS` that `McpBox::All` serves as well. A chat or a plain run has a
/// worktree of its own to verify and the daemon is the only thing that may run verification, so
/// these are not a job node's privilege the way a finding is. `record` is served wherever `verify`
/// is, because the workflow that verifies is the one that keeps the ledger, in whichever box it
/// runs.
pub const EVERY_BOX_TOOLS: &[&str] = &[
    "record",
    "verify",
    "verify_status",
    "task_list",
    "task_claim",
    "task_release",
    "task_done",
    "task_report",
    "task_decline",
];

/// The task-claim tools. A claim is a row in the daemon's own table, so they ride with `verify`
/// into every box that has a worktree or a run behind it.
pub const TASK_TOOL_NAMES: [&str; 6] = [
    "task_list",
    "task_claim",
    "task_release",
    "task_done",
    "task_report",
    "task_decline",
];

/// What an interactive (IDE/terminal) session's worktree box serves: `EVERY_BOX_TOOLS` plus the five
/// work-node tools, so the `orchestrate` skill can run a node tree there, and the five launch tools
/// (`create_job`, `create_run`, `get_job`, `get_run`, `list_jobs`, `list_runs`), so that session can start work
/// and follow it. Sorted.
///
/// Not `EVERY_BOX_TOOLS`: that list is also served by `McpBox::All` and `McpBox::JobNode`, and a job
/// node holds a `Scope::Run` token the `/nodes` routes refuse, so offering it `node_*` would be a
/// rain of 403s (the failure `TEAM_TOOLS` names). `McpBox::All` already serves them.
///
/// No new authority: this box's client already holds the owner's control token (the stored-token
/// fallback of `client_for_box`), `/nodes` admits exactly that token and an Admin key, and the
/// session's SessionStart hook forwarder calls them already. The box only decides what the MODEL is
/// offered. `node_open/update/close` are `WritesOwn`, `node_tree/active` are `ReadsOwn`; the daemon
/// enforces depth, sibling and `owned_paths` limits itself. Accepted residual: node ids are not
/// fenced to the worktree; they are the owner's own bookkeeping rows and run nothing.
///
/// The only `Acts` tools here are `create_job`, `create_run` and `tree_branch_start`, asked for by
/// the person at this session. `tree_branch_start` starts a branch run of a tree job the caller's
/// node belongs to; the daemon refuses a node outside that tree. No tool here is `ReadsUntrusted`
/// in `TOOL_EFFECTS`, but one call can be by content: `get_run` on a triage run returns a model's
/// answer over a stranger's mail (see `effect_of_call`). Nothing marks an interactive session for
/// that read, so the taint rule could not bar a later `create_run`; `call_tool` refuses that call
/// instead, through `effect_of_call_via_daemon`. The launch tools take no worktree: they are not
/// fenced to this one.
pub const WORKTREE_BOX_TOOLS: &[&str] = &[
    "context_list",
    "create_job",
    "create_run",
    "decision_answer",
    "decision_append",
    "decision_list",
    "get_job",
    "get_run",
    "list_jobs",
    "list_runs",
    "memory_append",
    "node_active",
    "node_close",
    "node_open",
    "node_tree",
    "node_update",
    "record",
    "spec_backlog",
    "spec_finish",
    "spec_finish_cancel",
    "task_claim",
    "task_decline",
    "task_done",
    "task_list",
    "task_release",
    "task_report",
    "tree_abandon",
    "tree_branch_start",
    "tree_launch",
    "tree_merge_base",
    "tree_pending_rebase",
    "tree_queue",
    "tree_queue_move",
    "tree_status",
    "tree_update",
    "verify",
    "verify_status",
    "wait_advice",
];

/// What a team agent's box serves by default: today's `TEAM_TOOLS` plus the door that asks for more
/// and `read_context`, the door onto the context files the agent was given.
pub const TEAM_BASE: &[&str] = &[
    "get_email",
    "get_email_queue",
    "latest_models",
    "list_files",
    "propose_action",
    "propose_teammate",
    "read_context",
    "read_team_file",
    "report_to_owner",
    "request_tool",
    "send_team_note",
    "suggest_model",
    "web_read",
    "web_search",
];

/// What a team agent's box may be granted on top of `TEAM_BASE`. Empty, tool by tool:
/// - every `Acts` tool is out (the team surface stays read-only);
/// - project reads, shadow reads, job tools, `get_council`/`list_*`, budget and kill are out and
///   pinned by tests;
/// - `github_read` rides the owner's Control door;
/// - `browser_*` need a `project_id` a team lacks;
/// - `verify`/`verify_status`/`record` need a worktree;
/// - `vcs_ticket` needs a `vcs_request`;
/// - `recall` is the first candidate once knowledge scoping is agent/team-aware.
pub const TEAM_EXTRAS: &[&str] = &[];

/// What a job node's box serves by default: today's `JOB_NODE_TOOLS` plus the request door and
/// `read_context`.
pub const JOB_NODE_BASE: &[&str] = &[
    "note_finding",
    "read_context",
    "record",
    "request_tool",
    "task_claim",
    "task_decline",
    "task_done",
    "task_list",
    "task_release",
    "task_report",
    "verify",
    "verify_status",
];

/// What a job node's box may be granted on top of `JOB_NODE_BASE`. `web_read` is `ReadsUntrusted`
/// and needs no human-approval path.
pub const JOB_NODE_EXTRAS: &[&str] = &["web_read"];

/// Names only the narrowed boxes serve; the unboxed server never announces them.
pub const BOX_ONLY_TOOLS: &[&str] = &["read_context", "request_tool"];

/// Where a tool stands against one box's loadout.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Admission {
    Base,
    Extra,
    Outside,
}

/// Sorts one tool into the base, the extras, or outside the loadout. Pure.
pub fn box_admission(base: &[&str], extras: &[&str], tool: &str) -> Admission {
    if base.contains(&tool) {
        Admission::Base
    } else if extras.contains(&tool) {
        Admission::Extra
    } else {
        Admission::Outside
    }
}

/// The base and extras of a box that has a loadout; `None` for the boxes that have none.
pub fn box_lists(served: &McpBox) -> Option<(&'static [&'static str], &'static [&'static str])> {
    match served {
        McpBox::Team(_) => Some((TEAM_BASE, TEAM_EXTRAS)),
        McpBox::JobNode(_) => Some((JOB_NODE_BASE, JOB_NODE_EXTRAS)),
        McpBox::All | McpBox::Worktree(_) => None,
    }
}

/// Whether a name is one of NucleOS's own tools (as opposed to a CLI builtin or a foreign one).
pub fn is_nucleos_tool(name: &str) -> bool {
    TOOL_EFFECTS.iter().any(|(tool, _)| *tool == name)
}

/// Whether a box announces and dispatches one name. `McpBox::All` is the whole server except the
/// named job-node tools that `EVERY_BOX_TOOLS` does not give back, and the box-only tools.
///
/// Shared with `advertised_schema_chars`, which prices what a box WOULD announce from a launch site
/// that never builds a server. Keep one copy: two would let the price and the surface disagree
/// silently.
pub(super) fn served_in_box(served: &McpBox, tool: &str) -> bool {
    match served {
        McpBox::All => {
            (!JOB_NODE_TOOLS.contains(&tool) || EVERY_BOX_TOOLS.contains(&tool))
                && !BOX_ONLY_TOOLS.contains(&tool)
        }
        // Every job-node spawn writes its `run_loadout` row; the hook and the routes decide the
        // extras from that row, so the box announces the base and the extras alike.
        McpBox::JobNode(_) => JOB_NODE_BASE.contains(&tool) || JOB_NODE_EXTRAS.contains(&tool),
        McpBox::Team(_) => TEAM_BASE.contains(&tool) || TEAM_EXTRAS.contains(&tool),
        McpBox::Worktree(_) => WORKTREE_BOX_TOOLS.contains(&tool),
    }
}

/// A path compared as the `worktree` fence compares it: a backslash read as `/`, trailing `/`
/// dropped, and case folded on Windows only (a Unix filesystem tells `A` from `a`).
pub(super) fn fence_key(path: &str) -> String {
    let unified = path.replace('\\', "/");
    let trimmed = unified.trim_end_matches('/');
    if cfg!(windows) {
        trimmed.to_lowercase()
    } else {
        trimmed.to_owned()
    }
}

/// The `worktree` argument a `verify` call goes out with, given the box and what the model asked.
///
/// The worktree box fills in its own path when none was asked and refuses any other before the
/// call reaches the daemon (the daemon validates again as the owner, so this is the first fence
/// and not the only one). The other boxes hand the argument through untouched.
pub fn worktree_for_call(served: &McpBox, asked: Option<&str>) -> Result<Option<String>, String> {
    let McpBox::Worktree(own) = served else {
        return Ok(asked.map(str::to_owned));
    };
    match asked {
        None => Ok(Some(own.clone())),
        Some(asked) if !asked.trim().is_empty() && fence_key(asked) == fence_key(own) => {
            Ok(Some(own.clone()))
        }
        Some(asked) => Err(format!(
            "this session may only verify its own worktree, {own}, not {asked:?}"
        )),
    }
}

/// The branch prefix the tree driver gives every branch of a tree job (`tree/<job>/<name>`).
const TREE_BRANCH_PREFIX: &str = "refs/heads/tree/";

/// A worktree's git directory: `.git` itself, or where a linked worktree's `.git` file points.
fn git_dir(worktree: &str) -> Option<std::path::PathBuf> {
    let root = std::path::Path::new(worktree);
    let dot_git = root.join(".git");
    if dot_git.is_dir() {
        return Some(dot_git);
    }
    let pointer = std::fs::read_to_string(&dot_git).ok()?;
    let target = pointer.trim().strip_prefix("gitdir:")?.trim();
    let target = std::path::Path::new(target);
    Some(if target.is_absolute() {
        target.to_path_buf()
    } else {
        root.join(target)
    })
}

/// The git common directory of a worktree, read from `.git` and `commondir` without running git:
/// what a main checkout and all its linked worktrees share. `None` when it cannot be resolved.
fn git_common_dir(worktree: &str) -> Option<std::path::PathBuf> {
    let gitdir = git_dir(worktree)?;
    let common = match std::fs::read_to_string(gitdir.join("commondir")) {
        Ok(target) => gitdir.join(target.trim()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => gitdir,
        Err(_) => return None,
    };
    std::fs::canonicalize(common).ok()
}

fn same_repository(a: &str, b: &str) -> bool {
    match (git_common_dir(a), git_common_dir(b)) {
        (Some(a), Some(b)) => fence_key(&a.to_string_lossy()) == fence_key(&b.to_string_lossy()),
        _ => false,
    }
}

/// The branch checked out in a worktree, read from `.git` and its HEAD without running git.
/// `None` when it cannot be read or HEAD is detached.
fn checked_out_branch(worktree: &str) -> Option<String> {
    let gitdir = git_dir(worktree)?;
    let head = std::fs::read_to_string(gitdir.join("HEAD")).ok()?;
    head.trim()
        .strip_prefix("ref:")
        .map(|r| r.trim().to_owned())
}

/// Why `verify` is refused here, when it is.
///
/// In a daemon-driven tree only the controller gates: a leaf that calls `verify` and ends its turn
/// to wait for the ticket is counted by the driver as "ended without finishing" and its branch is
/// parked after two such ends. The tree run's box is the worktree box (it cannot be told apart by
/// its launch arguments), so the worktree it is bound to is what says it is a tree node: the
/// driver puts every tree branch on a `tree/…` branch. Pure but for the file reads.
pub fn tree_leaf_verify_refusal(served: &McpBox) -> Option<String> {
    let McpBox::Worktree(own) = served else {
        return None;
    };
    let branch = checked_out_branch(own)?;
    branch.starts_with(TREE_BRANCH_PREFIX).then(|| {
        "verify is not available to a node of a tree: the tree's controller gates the branch \
         after you finish. Do not run tests or checks either. Write your handoff and close the \
         node with node_close in this same turn; do not end your turn waiting for a ticket."
            .to_owned()
    })
}

/// Why `decision_answer` is refused here, when it is.
///
/// Answering a tree decision is an owner-level act: a run of a tree job (leaf, orchestrator, rescue
/// or decision run) must never answer its own or another node's question. The daemon already
/// refuses it (a run's key reaches only a short list of routes, and the decision routes are not on
/// it); this is the second fence, read from the same sign `tree_leaf_verify_refusal` uses: the
/// worktree is on a `tree/…` branch.
pub fn tree_run_decision_refusal(served: &McpBox) -> Option<String> {
    let McpBox::Worktree(own) = served else {
        return None;
    };
    let branch = checked_out_branch(own)?;
    branch.starts_with(TREE_BRANCH_PREFIX).then(|| {
        "decision_answer and decision_list are not available to a run of a tree job: answering a decision is the \
         owner's act, so a node cannot answer its own or another node's question. Record the \
         question in your handoff and let the conductor answer it."
            .to_owned()
    })
}

/// Why `tree_pending_rebase` is refused here, when it is.
///
/// Re-pointing what a pending start waits for is the owner's act, like answering a decision: a node
/// that could do it would lift its own, or a sibling's, wait. The route is in no run key's table;
/// this is the second fence, on the same sign `tree_run_decision_refusal` reads.
pub fn tree_run_rebase_refusal(served: &McpBox) -> Option<String> {
    let McpBox::Worktree(own) = served else {
        return None;
    };
    let branch = checked_out_branch(own)?;
    branch.starts_with(TREE_BRANCH_PREFIX).then(|| {
        "tree_pending_rebase is not available to a run of a tree job: changing what a start waits \
         for is the owner's act. Say what should change in your handoff and let the conductor do it."
            .to_owned()
    })
}

/// Why `tree_queue_move` is refused here, when it is: reordering the pending queue is the owner's
/// act, so a tree run (a `tree/…` worktree) cannot move itself or a sibling tree ahead.
pub fn tree_run_queue_refusal(served: &McpBox) -> Option<String> {
    let McpBox::Worktree(own) = served else {
        return None;
    };
    let branch = checked_out_branch(own)?;
    branch.starts_with(TREE_BRANCH_PREFIX).then(|| {
        "tree_queue_move is not available to a run of a tree job: reordering the pending queue \
         is the owner's act. Say what should move in your handoff and let the conductor do it."
            .to_owned()
    })
}

/// What a `verify_status` answer becomes in this box. The worktree box reads tickets of its own
/// worktree, and the tree gate tickets (`tree_gate`, said by the daemon) of its own repository,
/// which are measured in the branch's worktree. Any other ticket, or one that names no worktree, is
/// refused with the same words as a ticket that does not exist, so the refusal does not reveal that
/// it does. The other boxes hand the answer through untouched.
pub fn ticket_for_box(
    served: &McpBox,
    ticket: i64,
    answer: serde_json::Value,
) -> Result<serde_json::Value, String> {
    let McpBox::Worktree(own) = served else {
        return Ok(answer);
    };
    let readable = answer["worktree"].as_str().is_some_and(|theirs| {
        !theirs.is_empty()
            && (fence_key(theirs) == fence_key(own)
                || (answer["tree_gate"] == true && same_repository(own, theirs)))
    });
    if readable {
        Ok(answer)
    } else {
        Err(format!("no ticket {ticket}"))
    }
}

/// How a session of this box waits for a ticket that is not done, the text of the `wait_with` field
/// (`ticket` is the ticket's id).
///
/// The worktree box is an IDE or terminal session: the daemon cannot resume it, so it waits with
/// `<daemon> --verify-ticket <id>` in the background and is woken when that exits. A job node is
/// never resumed with a verdict: the job's item gate verifies its files once it ends. Every other
/// box (`McpBox::All` also serves chats, councils and runs outside a worktree) is NOT woken: only a
/// daemon worktree run is resumed with the verdict, so the text says what each case does.
pub fn wait_with_text(served: &McpBox, ticket: i64) -> String {
    match served {
        McpBox::Worktree(_) => format!(
            "{} --verify-ticket {ticket}: run it with Monitor or Bash \
             run_in_background; you will be woken when it exits (exit 0 passed, 1 failed, \
             3 no verdict yet, 4 not verified); do not poll verify_status",
            verify_client_program()
        ),
        McpBox::JobNode(_) => "carry on or finish; the job's item gate verifies your files after \
                                you end; do not poll verify_status"
            .to_string(),
        _ => "a daemon worktree run: end your turn and the daemon resumes you with the verdict; \
              any other session: read it once with verify_status (wait true) when you need it; \
              never loop on verify_status"
            .to_string(),
    }
}

/// How the IDE box names the daemon's own binary: its full path, which is on nobody's PATH, quoted
/// when it holds a space; the bare name only when the daemon cannot tell where it runs from. The
/// classifier allows this exact program word (`is_verify_client_call`).
pub fn verify_client_program() -> String {
    match std::env::current_exe() {
        Ok(path) => {
            let path = path.to_string_lossy();
            if path.contains(char::is_whitespace) {
                format!("\"{path}\"")
            } else {
                path.into_owned()
            }
        }
        Err(_) => "nucleos-core".to_owned(),
    }
}

/// An unfinished ticket's answer with the additive `wait_with` field naming how this box waits for
/// it. A finished ticket, or an answer that is not a ticket, goes through untouched.
pub fn with_wait_hint(served: &McpBox, mut answer: serde_json::Value) -> serde_json::Value {
    if answer["done"].as_bool() == Some(false)
        && let Some(ticket) = answer["ticket"].as_i64()
    {
        answer["wait_with"] = serde_json::Value::String(wait_with_text(served, ticket));
    }
    answer
}

/// The daemon client a box starts with. The environment's token wins; only the worktree box, which
/// an IDE session starts by hand with no `NUCLEOS_DAEMON_TOKEN`, may fall back to the stored one.
/// The stored token is held in memory and never written into a launch file. Nothing stored, an
/// empty value or a read error leaves the original error standing.
pub fn client_for_box(
    served: &McpBox,
    from_env: Result<crate::daemon_client::DaemonClient, String>,
    stored: impl FnOnce() -> Result<Option<String>, String>,
) -> Result<crate::daemon_client::DaemonClient, String> {
    let error = match from_env {
        Ok(client) => return Ok(client),
        Err(error) => error,
    };
    if !matches!(served, McpBox::Worktree(_)) {
        return Err(error);
    }
    match stored() {
        Ok(Some(token)) if !token.is_empty() => Ok(crate::daemon_client::DaemonClient::new(
            crate::daemon_client::daemon_url(),
            token,
        )),
        _ => Err(error),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_worktree_box_serves_tree_branch_start() {
        assert!(WORKTREE_BOX_TOOLS.contains(&"tree_branch_start"));
    }

    /// `verify_queue` and `verify_cancel` are owner-only at the daemon (a run key gets 403), so an
    /// autonomous agent in a worktree box must not be shown tools it cannot use.
    #[test]
    fn the_worktree_box_does_not_serve_the_owner_only_verify_tools() {
        for tool in ["verify_queue", "verify_cancel"] {
            assert!(
                !WORKTREE_BOX_TOOLS.contains(&tool),
                "{tool} is owner-only and must stay out of the worktree box"
            );
            assert!(
                !JOB_NODE_TOOLS.contains(&tool),
                "{tool} is not a job-node tool"
            );
            assert!(
                !EVERY_BOX_TOOLS.contains(&tool),
                "{tool} is not an every-box tool"
            );
        }
    }

    /// A worktree whose `.git` file points at a gitdir with the given HEAD.
    fn linked_worktree(head: &str) -> tempfile::TempDir {
        let dir = tempfile::tempdir().expect("tempdir");
        let gitdir = dir.path().join("admin");
        std::fs::create_dir_all(&gitdir).unwrap();
        std::fs::write(gitdir.join("HEAD"), head).unwrap();
        let tree = dir.path().join("tree");
        std::fs::create_dir_all(&tree).unwrap();
        std::fs::write(
            tree.join(".git"),
            format!("gitdir: {}\n", gitdir.to_string_lossy()),
        )
        .unwrap();
        dir
    }

    /// A main checkout with one linked worktree, laid out as git lays them out.
    fn repository() -> (tempfile::TempDir, String, String) {
        let dir = tempfile::tempdir().expect("tempdir");
        let main = dir.path().join("main");
        let admin = main.join(".git").join("worktrees").join("branch");
        std::fs::create_dir_all(&admin).unwrap();
        std::fs::write(admin.join("commondir"), "../..\n").unwrap();
        let branch = dir.path().join("branch");
        std::fs::create_dir_all(&branch).unwrap();
        std::fs::write(
            branch.join(".git"),
            format!("gitdir: {}\n", admin.to_string_lossy()),
        )
        .unwrap();
        let path = |p: &std::path::Path| p.to_string_lossy().into_owned();
        let (main, branch) = (path(&main), path(&branch));
        (dir, main, branch)
    }

    fn answer(worktree: &str, tree_gate: bool) -> serde_json::Value {
        let mut answer = serde_json::json!({ "ticket": 9, "worktree": worktree });
        if tree_gate {
            answer["tree_gate"] = serde_json::Value::Bool(true);
        }
        answer
    }

    /// The tree gate is measured in the branch's worktree, and the session that asks about it sits
    /// in the main checkout (ticket #541).
    #[test]
    fn the_worktree_box_reads_the_tree_gate_ticket_of_its_own_repository() {
        let (_dir, main, branch) = repository();
        for (own, theirs) in [(&main, &branch), (&branch, &main)] {
            let gate = answer(theirs, true);
            assert_eq!(
                ticket_for_box(&McpBox::Worktree(own.clone()), 9, gate.clone()),
                Ok(gate)
            );
        }
    }

    #[test]
    fn the_worktree_box_refuses_other_tickets_of_other_worktrees() {
        let (_dir, main, branch) = repository();
        let (_other_dir, _other_main, other_branch) = repository();
        let served = McpBox::Worktree(main);
        for refused in [
            // Not a gate, though of the same repository.
            answer(&branch, false),
            // A gate of another repository.
            answer(&other_branch, true),
            // A gate whose worktree cannot be placed in any repository.
            answer("/no/such/dir", true),
            answer("", true),
        ] {
            assert_eq!(
                ticket_for_box(&served, 9, refused),
                Err("no ticket 9".to_owned())
            );
        }
    }

    /// A tree branch's leaf never verifies: only the controller gates. The worktree box of a node
    /// run on a `tree/…` branch refuses `verify` with a sentence that tells it to close instead.
    #[test]
    fn verify_is_refused_in_the_worktree_of_a_tree_branch() {
        let dir = linked_worktree("ref: refs/heads/tree/job-1/api\n");
        let own = dir.path().join("tree").to_string_lossy().into_owned();
        let refusal = tree_leaf_verify_refusal(&McpBox::Worktree(own))
            .expect("a tree branch worktree refuses verify");
        assert!(refusal.contains("node_close"), "{refusal}");
        assert!(refusal.contains("controller"), "{refusal}");
    }

    /// A node of a tree job never answers a decision: the worktree of a `tree/…` branch is refused.
    #[test]
    fn decision_answer_is_refused_to_a_tree_run() {
        let dir = linked_worktree("ref: refs/heads/tree/job-1/api\n");
        let own = dir.path().join("tree").to_string_lossy().into_owned();
        let refusal = tree_run_decision_refusal(&McpBox::Worktree(own))
            .expect("a tree branch worktree refuses decision_answer");
        assert!(refusal.contains("owner"), "{refusal}");
    }

    #[test]
    fn decision_answer_is_allowed_to_the_conductor() {
        let dir = linked_worktree("ref: refs/heads/feat/thing\n");
        let own = dir.path().join("tree").to_string_lossy().into_owned();
        assert_eq!(tree_run_decision_refusal(&McpBox::Worktree(own)), None);
        assert_eq!(
            tree_run_decision_refusal(&McpBox::Worktree("/no/such/dir".to_owned())),
            None
        );
        assert_eq!(tree_run_decision_refusal(&McpBox::All), None);
        assert_eq!(tree_run_decision_refusal(&McpBox::JobNode(1)), None);
    }

    #[test]
    fn tree_pending_rebase_is_refused_to_a_tree_run_only() {
        let dir = linked_worktree("ref: refs/heads/tree/job-1/api\n");
        let own = dir.path().join("tree").to_string_lossy().into_owned();
        let refusal = tree_run_rebase_refusal(&McpBox::Worktree(own))
            .expect("a tree branch worktree refuses tree_pending_rebase");
        assert!(refusal.contains("owner"), "{refusal}");
        let conductor = linked_worktree("ref: refs/heads/feat/thing\n");
        let own = conductor.path().join("tree").to_string_lossy().into_owned();
        assert_eq!(tree_run_rebase_refusal(&McpBox::Worktree(own)), None);
        assert_eq!(tree_run_rebase_refusal(&McpBox::All), None);
    }

    #[test]
    fn tree_queue_move_is_refused_to_a_tree_run_only() {
        let dir = linked_worktree("ref: refs/heads/tree/job-1/api\n");
        let own = dir.path().join("tree").to_string_lossy().into_owned();
        let refusal = tree_run_queue_refusal(&McpBox::Worktree(own))
            .expect("a tree branch worktree refuses tree_queue_move");
        assert!(refusal.contains("owner"), "{refusal}");
        let conductor = linked_worktree("ref: refs/heads/feat/thing\n");
        let own = conductor.path().join("tree").to_string_lossy().into_owned();
        assert_eq!(tree_run_queue_refusal(&McpBox::Worktree(own)), None);
        assert_eq!(tree_run_queue_refusal(&McpBox::All), None);
    }

    #[test]
    fn verify_is_allowed_in_an_ordinary_worktree_and_in_the_other_boxes() {
        let dir = linked_worktree("ref: refs/heads/feat/thing\n");
        let own = dir.path().join("tree").to_string_lossy().into_owned();
        assert_eq!(tree_leaf_verify_refusal(&McpBox::Worktree(own)), None);
        let detached = linked_worktree("0123456789abcdef0123456789abcdef01234567\n");
        let own = detached.path().join("tree").to_string_lossy().into_owned();
        assert_eq!(tree_leaf_verify_refusal(&McpBox::Worktree(own)), None);
        assert_eq!(
            tree_leaf_verify_refusal(&McpBox::Worktree("/no/such/dir".to_owned())),
            None
        );
        assert_eq!(tree_leaf_verify_refusal(&McpBox::All), None);
        assert_eq!(tree_leaf_verify_refusal(&McpBox::JobNode(1)), None);
    }

    /// A plain checkout (`.git` is a directory) is read through its own HEAD.
    #[test]
    fn a_plain_checkout_on_a_tree_branch_is_recognised_too() {
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::create_dir_all(dir.path().join(".git")).unwrap();
        std::fs::write(
            dir.path().join(".git").join("HEAD"),
            "ref: refs/heads/tree/x/root\n",
        )
        .unwrap();
        let own = dir.path().to_string_lossy().into_owned();
        assert!(tree_leaf_verify_refusal(&McpBox::Worktree(own)).is_some());
    }

    /// Corpus of the unboxed server's tools that call a daemon route: with the assistant key (what
    /// an orchestrator turn and its MCP child carry) each must reach its route, except the
    /// owner-only ones, which must be refused. A new tool that calls a route is added here, or the
    /// sandboxed assistant silently loses it.
    #[test]
    fn every_assistant_tool_is_callable_with_the_assistant_scope() {
        use crate::auth::{Scope, permits_route};
        use axum::http::Method;
        // (tool, method, route template, reachable with the assistant scope)
        let corpus: &[(&str, Method, &str, bool)] = &[
            ("list_projects", Method::GET, "/projects", true),
            ("list_teams", Method::GET, "/teams", true),
            ("create_run", Method::POST, "/runs", true),
            ("get_run", Method::GET, "/runs/{id}", true),
            ("list_runs", Method::GET, "/runs", true),
            ("cancel_run", Method::POST, "/runs/{id}/cancel", true),
            ("create_job", Method::POST, "/jobs", true),
            ("get_job", Method::GET, "/jobs/{id}", true),
            ("list_jobs", Method::GET, "/jobs", true),
            ("cancel_job", Method::POST, "/jobs/{id}/cancel", true),
            ("list_files", Method::GET, "/files", true),
            ("brain_ls", Method::POST, "/brain/tree/ls", true),
            ("brain_read", Method::POST, "/brain/tree/read", true),
            ("brain_search", Method::POST, "/brain/tree/search", true),
            ("brain_write", Method::POST, "/brain/tree/write", true),
            ("brain_move", Method::POST, "/brain/tree/move", true),
            ("project_ls", Method::GET, "/projects/{id}/ls", true),
            ("project_cat", Method::GET, "/projects/{id}/cat", true),
            ("project_grep", Method::GET, "/projects/{id}/grep", true),
            ("project_diff", Method::GET, "/projects/{id}/diff", true),
            ("shadow_queue", Method::GET, "/shadow-decisions", true),
            ("list_proposals", Method::GET, "/proposals", true),
            ("latest_models", Method::GET, "/models/latest", true),
            ("triage_email", Method::POST, "/email/triage", true),
            ("get_email_queue", Method::GET, "/email/queue", true),
            ("get_email", Method::GET, "/email/{id}", true),
            ("ask_council", Method::POST, "/council", true),
            ("get_council", Method::GET, "/council/{id}", true),
            (
                "send_to_chat",
                Method::POST,
                "/assistant/chats/{chat_id}/relay",
                true,
            ),
            (
                "browser_agent",
                Method::POST,
                "/assistant/browser-agents",
                true,
            ),
            ("tree_launch", Method::POST, "/trees", true),
            (
                "tree_merge_base",
                Method::POST,
                "/trees/{id}/merge-base",
                true,
            ),
            ("tree_status", Method::GET, "/trees/{id}", true),
            ("tree_update", Method::PATCH, "/trees/{id}", true),
            ("tree_abandon", Method::POST, "/trees/{id}/abandon", true),
            (
                "tree_pending_rebase",
                Method::POST,
                "/trees/{id}/pending-rebase",
                true,
            ),
            ("spec_backlog", Method::GET, "/backlog", true),
            (
                "spec_finish_cancel",
                Method::POST,
                "/backlog/finish/cancel",
                true,
            ),
            ("wait_advice", Method::GET, "/cost/wait-advice", true),
            // Owner-only: the owner's decision, never the assistant's.
            (
                "approve_proposal",
                Method::POST,
                "/proposals/{id}/approve",
                false,
            ),
            (
                "reject_proposal",
                Method::POST,
                "/proposals/{id}/reject",
                false,
            ),
            ("set_kill", Method::POST, "/autopilot/kill", false),
            ("vcs_request", Method::POST, "/vcs/requests", false),
            ("vcs_discard", Method::POST, "/vcs/requests", false),
            ("vcs_ticket", Method::GET, "/vcs/requests/{id}", false),
            ("github_read", Method::POST, "/github/requests", false),
            // Owner-level: answering (and reading) a tree decision is the conductor's act.
            (
                "decision_answer",
                Method::POST,
                "/tree-decisions/{id}/answer",
                false,
            ),
            ("decision_list", Method::GET, "/tree-decisions", false),
        ];
        for (tool, method, route, reachable) in corpus {
            assert!(
                served_in_box(&McpBox::All, tool),
                "{tool} is not served by the unboxed server, so it does not belong in the corpus"
            );
            assert_eq!(
                permits_route(&Scope::Assistant, method, route),
                *reachable,
                "{tool} ({method} {route}) has the wrong reach with the assistant scope"
            );
        }
    }
}
