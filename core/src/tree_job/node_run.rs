//! Keyed, replay-safe node transitions, reconciliation of false `running` nodes, and agent launch.

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::path::Path;

use sqlx::SqlitePool;

use crate::engines::choice::{RoleMap, resolve_choice};
use crate::execution::concurrency::LIVE_RUN_STATUSES;
use crate::execution::runs::CreateRunError;
use crate::state::AppState;
use crate::tree_job::engine::branch_node_may_close;
use crate::tree_job::model::JOB_TERMINAL_STATE;
use crate::tree_job::prompt_builder::{
    Body, BuiltPrompt, LaunchKind, PromptCtx, Role, build_node_prompt,
};
use crate::tree_job::store::{self, StoreError, TreeJob};

/// The transition name `launch` records its key under.
pub(super) const LAUNCH: &str = "launch";

/// The sentence of `TICKET_RULES` that sends a node to `tree_branch_start`.
pub(super) const CLAIM_TICKET: &str = "When a ticket is offered to you and it is independent of your work, claim it and start a branch (a leaf) for it with tree_branch_start, then carry on. The daemon launches a new tree for a ticket nobody claims; it never starts a leaf for one you hold.";

/// What a leaf is told instead: a leaf opens no branch, so a ticket it holds is worked in place.
pub(super) const CLAIM_TICKET_LEAF: &str = "When a ticket is offered to you and it is independent of your work, leave it: a leaf opens no branches, and the daemon launches a new tree for a ticket nobody claims.";

/// What a leaf is told when its work is too large: it opens no branch.
pub(super) const LEAF_TOO_LARGE: &str = "You are a leaf and a leaf does not open branches. If the work is too large for this node, make the best leaf you can and say in your report summary that your context ran out and list the work left.";

/// The opening line of every tree prompt, owned by the builder; the tests here and in the sibling
/// modules read it through this path.
#[cfg(test)]
pub(super) use super::prompt_builder::HEADLESS_PREAMBLE;

/// The "done" criterion every node is told, and the shape of a summary its parent reads.
pub(super) const DONE_RULES: &str = "Done = every deliverable of the goal is in your files and you re-read the diff against the goal. When node_close answers `recorded: true`, stop. Start your report Summary with `Decisions affecting siblings:` (or `Decisions affecting siblings: none`) within its first 500 characters.";

/// What a leaf reads before adding a module, and what it does not need to read.
pub(super) const LEAF_READING_RULES: &str = "For a map of core/ read only core/MODULE_MAP_SUMMARY.md (when the repo has it). Grep core/MODULE_MAP.md only for a specific row you must find or add, and never read it whole (it is large). Never open core/AGENTS.md, .nucleos/workflow/workflow.md or dispatch.md. Read a file over 400 lines only by range (offset and limit), after a Grep finds the lines you need; the gate refuses an unbounded Read of it. Never edit nucleos.tests.yaml: declare each new test group of your new files under `## Shared rows` in your handoff, one fenced yaml block per group exactly as it sits under `tests.groups` (the daemon adds it before the gate).";

/// What an orchestrator, root included, reads.
pub(super) const ORCHESTRATOR_READING_RULES: &str = "Before adding a module, Grep core/MODULE_MAP.md for the module or file you need and never read it whole (it is large); never open core/AGENTS.md. Of dispatch.md read only the \"One controller per node\" section; you do not need the rest of it.";

/// What a leaf is told when it writes tests the gate must see red.
pub(super) const RED_EXPECTED_RULE: &str = "If you write tests that the gate must see red (the RED half of RED/GREEN), close with `red_expected: [<test names>]` in your report: the gate of that commit must be red on exactly those tests, which counts as success and spends no fix. You never run the tests yourself.";

/// What every node, root included, is told about problems outside its owned paths. Appended once
/// by the prompt builder, to node and root prompts alike.
pub(super) const TICKET_RULES: &str = "Problems outside your owned paths are not yours to fix. Report them with mcp__nucleos__task_report (key, title, paths), do the part of your work that does not depend on the fix, and do not wait in-run (a headless run has nobody to wake it). A prerequisite on an unlanded sibling uses the `waits-for:` first line of `## Blocked reason` (see Autonomy); otherwise, if you cannot continue without the fix, close the node `blocked` and name the ticket key on a later line of `## Blocked reason`. If you truly need a path you do not own, ask your parent with node_update widen_paths; if a sibling owns it you are refused: report a ticket and it goes to that sibling. Shared files (core/AGENTS.md, ask_daemon.py, core/migrations/) you may edit. A repeated migration number or an unresolved conflict at land is a ticket, not yours to renumber or resolve twice. When a ticket is offered to you and it is independent of your work, claim it and start a branch (a leaf) for it with tree_branch_start, then carry on. The daemon launches a new tree for a ticket nobody claims; it never starts a leaf for one you hold.";

/// What every node is told about cargo and formatting: the one leaf cargo rule, verbatim.
pub(crate) const FORMAT_RULES: &str = "A leaf runs only `cargo fmt -p <crate>` and `python scripts/check_invariants.py` before closing, via `python scripts/heavy.py --agent leaf-<node id> ...`. It fails open only when the check cannot run (broker/spawn/timeout/infra error); when `check_invariants.py` runs and reports a MODULE_MAP.md row missing or misplaced, or a file past its size ceiling, fix it before `node_close` (missing rows: `python scripts/fix_module_map.py`; size overrun: split the file, never raise the baseline silently) and re-run until clean. Never `cargo check`, `test`, `build`, `clippy` or `--workspace`. The rest is the gate's. With `autonomy.leaf_self_check: true` it may add one `cargo check -p <crate> --tests`. When you touched Go files, run `gofmt -l <dir>` and fix what it lists with Edit (the gate runs gofmt on sidecars; `gofmt -w` is refused by the classifier).";

/// Built-in tools a leaf never calls, so its CLI starts without their schemas. Its prompt and
/// `wf-leaf` allow only Bash, Read, Edit, Write, Glob, Grep and the node tools.
const LEAF_SCHEMA_DIET: [&str; 4] = ["PowerShell", "Workflow", "ScheduleWakeup", "Agent"];

/// The schema diet of this node's run (`RunRequest::schema_diet`, a hint and not a denial, so an
/// engine that cannot apply it still starts): the leaf list for a leaf, nothing for an
/// orchestrator or a root (which dispatch subagents and keep every schema).
pub(super) fn node_schema_diet(kind: &str) -> Vec<String> {
    if kind == crate::work_nodes::KIND_LEAF {
        LEAF_SCHEMA_DIET.iter().map(|t| (*t).to_owned()).collect()
    } else {
        Vec::new()
    }
}

/// `node_prompt_with_spec` for a tree with no spec path, as the tests build it.
#[cfg(test)]
pub(super) fn node_prompt(
    node_id: &str,
    root_id: &str,
    tree_job_id: &str,
    kind: &str,
    task: &str,
    report_file: Option<&Path>,
) -> String {
    node_prompt_with_spec(node_id, root_id, tree_job_id, kind, task, report_file, None)
}

/// The node prompt as the tests build it: [`build_node_prompt`] on [`Body::Node`].
#[cfg(test)]
pub(super) fn node_prompt_with_spec(
    node_id: &str,
    root_id: &str,
    tree_job_id: &str,
    kind: &str,
    task: &str,
    report_file: Option<&Path>,
    spec_path: Option<&str>,
) -> String {
    build_node_prompt(PromptCtx::new(
        Role::from_kind(kind),
        LaunchKind::Initial,
        Body::Node {
            node_id,
            root_id,
            tree_job_id,
            task,
            report_file,
            spec_path,
        },
    ))
    .text
}

/// The short resumed-session message as the tests build it.
#[cfg(test)]
pub(super) fn with_headless_preamble(message: &str) -> String {
    build_node_prompt(PromptCtx::new(
        Role::Unknown,
        LaunchKind::Relaunch,
        Body::Headless { message },
    ))
    .text
}

/// The report a node writes (to `report_file`, else `.nucleos-report.md` in its worktree): the shape `report::parse_report` reads and
/// `report::report_problems` checks, with this node's id and its tree's root id filled in.
pub(super) fn report_format(node_id: &str, root_id: &str, report_file: Option<&Path>) -> String {
    let location = match report_file {
        Some(path) => format!("`{}`", path.display()),
        None => "`.nucleos-report.md` in your worktree".to_owned(),
    };
    format!(
        "Write your report to {location}, in this shape. The daemon checks \
it, and `node_close` refuses a report that breaks a rule below:\n\n\
# Node Handoff\n\n\
Node ID: {node_id}\n\
Root ID: {root_id}\n\
Status: <done, blocked, failed or handoff, as the Outcome requires>\n\
Role: <leaf, orchestrator or review>\n\
Outcome: <done, split, contract_request, blocked, failed or handoff>\n\
Contract used: <ids such as A3, E2 from contract.md, separated by commas, or none>\n\n\
## Summary\n\
<what you did, in at most 1500 characters>\n\n\
## What was done\n\
- <one bullet per change, or none>\n\n\
## Decisions\n\
- <or none>\n\n\
## Files touched\n\
- <one bullet per file you changed, or none>\n\n\
## Commands for the root\n\
- <or none>\n\n\
## Open items / next step\n\
<or none>\n\n\
Status follows Outcome: `done` or `split` takes Status `done`, `contract_request` or `blocked` takes \
`blocked`, and `failed` and `handoff` take their own names. Only an orchestrator may use `split`. An \
orchestrator or review node edits no file, so its Files touched is `none`. Add `## Contract request` with \
the contract you need when Outcome is `contract_request`, and `## Blocked reason` with the cause when \
Outcome is `blocked` or `failed`. Leave each of these two sections out otherwise."
    )
}

#[derive(Debug)]
pub enum NodeRunError {
    Db(sqlx::Error),
    Store(StoreError),
    Create(CreateRunError),
    /// No `work_nodes` row has this id.
    NodeNotFound(String),
    /// The key is reserved but holds no run id: another call is creating the run, or an earlier
    /// call died after reserving it. `store::launch_recovering` and `store::resume_all` clear it.
    Unresolved {
        node_id: String,
        key: String,
    },
    /// The node's worktree is gone and could not be made again.
    Worktree(String),
    /// The node's engine could not be decided: an unreadable project setting, an invalid choice, or
    /// a pin that changed on a resume. Never answered by falling back to another engine.
    Engine(String),
}

impl fmt::Display for NodeRunError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            NodeRunError::Db(error) => write!(f, "database error: {error}"),
            NodeRunError::Store(error) => write!(f, "{error}"),
            NodeRunError::Create(error) => write!(f, "could not create the run: {error}"),
            NodeRunError::NodeNotFound(id) => write!(f, "work node {id} not found"),
            NodeRunError::Worktree(reason) | NodeRunError::Engine(reason) => write!(f, "{reason}"),
            NodeRunError::Unresolved { node_id, key } => write!(
                f,
                "launch key {key} of node {node_id} is reserved but holds no run"
            ),
        }
    }
}

impl std::error::Error for NodeRunError {}

impl From<sqlx::Error> for NodeRunError {
    fn from(error: sqlx::Error) -> Self {
        NodeRunError::Db(error)
    }
}

impl From<StoreError> for NodeRunError {
    fn from(error: StoreError) -> Self {
        NodeRunError::Store(error)
    }
}

impl From<CreateRunError> for NodeRunError {
    fn from(error: CreateRunError) -> Self {
        NodeRunError::Create(error)
    }
}

/// The outcome of a keyed transition: the stored result, and whether it was already stored.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Applied {
    pub result: String,
    pub replayed: bool,
}

/// Records `(node_id, transition, key)` with `result`, or returns the result already stored for it.
/// One atomic insert decides the winner, so concurrent calls cannot both be the first.
async fn claim(
    pool: &SqlitePool,
    node_id: &str,
    transition: &str,
    key: &str,
    result: &str,
) -> Result<Applied, sqlx::Error> {
    let inserted = sqlx::query(
        "INSERT INTO tree_transitions (node_id, transition, key, result, created_at)
         VALUES (?, ?, ?, ?, ?)
         ON CONFLICT (node_id, transition, key) DO NOTHING",
    )
    .bind(node_id)
    .bind(transition)
    .bind(key)
    .bind(result)
    .bind(chrono::Utc::now().to_rfc3339())
    .execute(pool)
    .await?
    .rows_affected();
    if inserted == 1 {
        return Ok(Applied {
            result: result.to_owned(),
            replayed: false,
        });
    }
    let stored: Option<String> = sqlx::query_scalar(
        "SELECT result FROM tree_transitions WHERE node_id = ? AND transition = ? AND key = ?",
    )
    .bind(node_id)
    .bind(transition)
    .bind(key)
    .fetch_one(pool)
    .await?;
    Ok(Applied {
        result: stored.unwrap_or_default(),
        replayed: true,
    })
}

/// Applies a keyed transition once: the first call for a (node, transition, key) stores `result`
/// and returns it with `replayed: false`; any later call returns the stored result with
/// `replayed: true`, whatever `result` it was given.
pub async fn apply(
    pool: &SqlitePool,
    node_id: &str,
    transition: &str,
    key: &str,
    result: &str,
) -> Result<Applied, NodeRunError> {
    Ok(claim(pool, node_id, transition, key, result).await?)
}

/// Marks `failed` every `running` node of a tree job whose run is no longer live (its status is not
/// in `LIVE_RUN_STATUSES`, or its row is gone), naming the run in the summary. Returns the ids.
///
/// Spared: nodes with no `run_id`, nodes outside a tree job, and the top branch node of a branch
/// that may not close yet (see `branch_node_may_close`) and the root of the job, both while the job
/// is not finished (they stay `running` after reporting, until the driver closes them), and every
/// node of a job whose manifest cannot be read (named in the feed, once per job).
pub async fn reconcile_running(pool: &SqlitePool) -> Result<Vec<String>, NodeRunError> {
    // Every pass, run-end wake or sweep tick, also journals the runs that ended since the last one.
    crate::tree_journal::facts_runs::sync_closed_runs(pool).await;
    let candidates: Vec<(String, String, String)> = sqlx::query_as(
        "SELECT id, tree_job_id, run_id FROM work_nodes
         WHERE status = 'running' AND tree_job_id IS NOT NULL AND run_id IS NOT NULL",
    )
    .fetch_all(pool)
    .await?;

    let mut jobs: HashMap<String, Option<TreeJob>> = HashMap::new();
    let mut corrupt: HashSet<String> = HashSet::new();
    let mut marked = Vec::new();
    for (id, job_id, run_id) in candidates {
        let Ok(run_number) = run_id.parse::<i64>() else {
            continue;
        };
        let status: Option<String> = sqlx::query_scalar("SELECT status FROM runs WHERE id = ?")
            .bind(run_number)
            .fetch_optional(pool)
            .await?;
        if status
            .as_deref()
            .is_some_and(|status| LIVE_RUN_STATUSES.contains(&status))
        {
            continue;
        }
        if corrupt.contains(&job_id) {
            continue;
        }
        if !jobs.contains_key(&job_id) {
            match store::load(pool, &job_id).await {
                Ok(loaded) => {
                    jobs.insert(job_id.clone(), loaded);
                }
                Err(error @ StoreError::Manifest(_)) => {
                    // Whether the node may be failed depends on a manifest nobody can read, so it
                    // is left as it is, and the owner is told once per job.
                    store::note_corrupt(pool, &job_id, &error).await;
                    corrupt.insert(job_id);
                    continue;
                }
                Err(error) => return Err(error.into()),
            }
        }
        if let Some(Some(job)) = jobs.get(&job_id)
            && job.state != JOB_TERMINAL_STATE
            && (job.root_node_id == id
                || job.manifest.branches.values().any(|branch| {
                    branch.node_id.as_deref() == Some(id.as_str()) && !branch_node_may_close(branch)
                }))
        {
            continue;
        }
        // A leaf whose run the daemon's restart cut is resumed once by the watchdog, which fails
        // the node itself when that is not possible: it is not failed here first.
        if status.as_deref() == Some("interrupted")
            && jobs.get(&job_id).is_some_and(|job| {
                job.as_ref().is_some_and(|job| {
                    job.state != JOB_TERMINAL_STATE
                        && !job
                            .manifest
                            .branches
                            .values()
                            .any(|branch| branch.node_id.as_deref() == Some(id.as_str()))
                })
            })
        {
            continue;
        }
        let now = chrono::Utc::now().to_rfc3339();
        let summary = format!("run {run_id} is no longer live; the node cannot still be running");
        let changed = sqlx::query(
            "UPDATE work_nodes SET status = 'failed', summary = ?, closed_at = ?, updated_at = ?
             WHERE id = ? AND status = 'running'",
        )
        .bind(&summary)
        .bind(&now)
        .bind(&now)
        .bind(&id)
        .execute(pool)
        .await?
        .rows_affected();
        if changed == 1 {
            crate::work_nodes::journal_daemon_close(pool, &id).await;
            marked.push(id);
        }
    }
    Ok(marked)
}

/// The router half of a node's launch from its engine choice: the launch's own map first, then the
/// project's, for the node's `kind`. A pin carries the runner both as `pin` (the router is bypassed)
/// and as the only runner allowed, so nothing widens it; `Auto` leaves the router free (it may fall
/// back). A choice that cannot be resolved fails the launch, it never degrades to `Auto`.
pub(super) fn launch_route(
    launch_override: Option<&RoleMap>,
    project: &RoleMap,
    kind: &str,
) -> Result<crate::execution::runs::NodeLaunchRoute, NodeRunError> {
    let choice = resolve_choice(launch_override, project, kind)
        .map_err(|error| NodeRunError::Engine(error.to_string()))?;
    let mut route = crate::execution::runs::NodeLaunchRoute::from_choice(choice);
    // A node writes its handoff and its files, so a pin must say `workspace-write`: left at `None`,
    // an engine whose sandbox is the barrier runs read-only and the leaf cannot edit anything.
    if let Some(pin) = route.pin.as_mut()
        && pin.sandbox.is_none()
    {
        pin.sandbox = Some("workspace-write");
    }
    if kind == "root" {
        make_root_writable(&mut route);
    }
    Ok(route)
}

/// A tree root must write `.nucleos-root-report.md` in its worktree before `node_close`, so an
/// unpinned root the router moves to Codex resolves to `workspace-write` too. A pinned root already
/// got its sandbox from `launch_route`; only the unpinned case needs the profile.
fn make_root_writable(route: &mut crate::execution::runs::NodeLaunchRoute) {
    if route.pin.is_none() {
        route.codex_profile = Some(crate::models::route_advice::CodexProfile {
            sandbox: "workspace-write",
            web_search: None,
        });
    }
}

/// The runner of the node's latest run that recorded one (`runs.runner`); a run refused before it
/// started has none, and a node with no run yet has nothing to compare.
async fn previous_runner(pool: &SqlitePool, node_id: &str) -> Result<Option<String>, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT r.runner FROM work_node_runs h JOIN runs r ON r.id = h.run_id
         WHERE h.node_id = ? AND r.runner IS NOT NULL ORDER BY h.run_id DESC LIMIT 1",
    )
    .bind(node_id)
    .fetch_optional(pool)
    .await
}

/// A resumed node keeps its engine: the session belongs to the engine that ran it, so a pin
/// that now names another runner than the previous run's is refused. `Auto` never refuses.
pub(super) fn refuse_engine_change(
    previous_runner: Option<&str>,
    launch: &crate::execution::runs::NodeLaunchRoute,
) -> Result<(), NodeRunError> {
    match (previous_runner, launch.pin.as_ref()) {
        (Some(previous), Some(pin)) if previous != pin.runner.as_str() => {
            Err(NodeRunError::Engine(format!(
                "the node's previous run used the engine {previous} and its engine is now {}: \
                 a resumed node keeps its engine",
                pin.runner.as_str()
            )))
        }
        _ => Ok(()),
    }
}

/// Holds a resumed node to the engine of its previous run: an `Auto` route could otherwise land the
/// continuation on an engine that cannot read the stored session id. A pin is left alone (it was
/// already checked by [`refuse_engine_change`]); an unknown or unrecorded runner restricts nothing.
pub(super) fn keep_engine(
    previous_runner: Option<&str>,
    launch: &mut crate::execution::runs::NodeLaunchRoute,
) {
    if launch.pin.is_some() {
        return;
    }
    if let Some(kind) = previous_runner.and_then(crate::models::route_advice::RunnerKind::parse) {
        launch.restrict_runners = Some(vec![kind]);
    }
}

/// What `create_tree_node_run` needs for a node that belongs to a tree job: the project id, the
/// project root (from the job's manifest) and the worktree the node was handed. `None` for a node
/// with no tree job, which keeps the plain launch. Holds no connection after it returns.
async fn tree_launch_context(
    pool: &SqlitePool,
    node_id: &str,
    kind: &str,
    project_id: &str,
    worktree: &str,
) -> Result<Option<(String, String, crate::execution::runs::TreeWorktree)>, NodeRunError> {
    let tree_job_id: Option<String> =
        sqlx::query_scalar("SELECT tree_job_id FROM work_nodes WHERE id = ?")
            .bind(node_id)
            .fetch_optional(pool)
            .await?
            .flatten();
    let Some(tree_job_id) = tree_job_id else {
        return Ok(None);
    };
    let Some(job) = store::load(pool, &tree_job_id).await? else {
        return Ok(None);
    };
    // The branch only feeds text (the feed line and the info record), so any non-empty name will do
    // when the node is not bound to a branch yet.
    let branch = job
        .manifest
        .branches
        .values()
        .find(|branch| branch.node_id.as_deref() == Some(node_id))
        .map(|branch| {
            branch
                .git_branch
                .clone()
                .unwrap_or_else(|| branch.name.clone())
        })
        .unwrap_or_else(|| node_id.to_owned());
    // A worktree removed since the node was handed it is made again; a spawn in a missing
    // directory only fails with os error 267 and costs an attempt.
    let git_branch = job
        .manifest
        .branches
        .values()
        .find(|branch| branch.node_id.as_deref() == Some(node_id))
        .and_then(|branch| branch.git_branch.as_deref());
    super::worktree_heal::ensure(
        &job.manifest.project_root,
        worktree,
        git_branch,
        &job.manifest.feature_branch,
    )
    .await
    .map_err(NodeRunError::Worktree)?;
    // The tree launch's own map (stored in the manifest, so a relaunch resolves the same pins),
    // then the project's. An unreadable stored map or setting fails the launch, never defaults.
    let launch_override = match job.manifest.extra.get(super::http::ENGINE_KEY) {
        Some(value) => Some(
            serde_json::from_value::<RoleMap>(value.clone()).map_err(|error| {
                NodeRunError::Engine(format!(
                    "the engine stored with tree job {tree_job_id} cannot be read: {error}"
                ))
            })?,
        ),
        None => None,
    };
    let project = crate::project::rules::engine_choice(project_id)
        .map_err(|error| NodeRunError::Engine(error.to_string()))?;
    let launch = launch_route(launch_override.as_ref(), &project, kind)?;
    Ok(Some((
        project_id.to_owned(),
        job.manifest.project_root,
        crate::execution::runs::TreeWorktree {
            worktree_path: worktree.to_owned(),
            branch,
            launch,
        },
    )))
}

/// Starts the agent run behind a node exactly once per `(node_id, key)` and returns its run id.
///
/// Order: the node must exist; the key is reserved with an empty result in `tree_transitions` (no
/// connection held); the run is created; the run id becomes the stored result and the node's
/// `run_id` and `session_id` are linked. A replay returns the stored id and touches nothing.
///
/// Not recovered here: a key left reserved with an empty result (a crash before the run id is
/// stored, or `create_run_inner` failing) answers `NodeRunError::Unresolved`.
/// `store::launch_recovering` and `store::resume_all` clear it.
pub async fn launch(
    state: &AppState,
    node_id: &str,
    key: &str,
    prompt: String,
    project_id: Option<String>,
    cwd: Option<String>,
    mode: &str,
) -> Result<i64, NodeRunError> {
    launch_resuming(state, node_id, key, prompt, project_id, cwd, mode, None).await
}

/// A session to continue instead of starting a cold one: the CLI session id, and the short prompt
/// the continued session is given (it already holds the node packet).
pub type ResumeFrom = (String, String);

/// [`launch`], continuing `resume` headless (`-p --resume`) when the node runs as a tree run. A
/// launch that is not one (no tree row, no worktree) has no session to continue in and starts cold
/// from the full `prompt`, so a resume is never given only the short continuation.
#[allow(clippy::too_many_arguments)]
pub async fn launch_resuming(
    state: &AppState,
    node_id: &str,
    key: &str,
    prompt: String,
    project_id: Option<String>,
    cwd: Option<String>,
    mode: &str,
    resume: Option<ResumeFrom>,
) -> Result<i64, NodeRunError> {
    let pool = &state.pool;
    let exists: Option<String> = sqlx::query_scalar("SELECT id FROM work_nodes WHERE id = ?")
        .bind(node_id)
        .fetch_optional(pool)
        .await?;
    if exists.is_none() {
        return Err(NodeRunError::NodeNotFound(node_id.to_owned()));
    }

    let reservation = claim(pool, node_id, LAUNCH, key, "").await?;
    if reservation.replayed {
        return reservation
            .result
            .parse::<i64>()
            .map_err(|_| NodeRunError::Unresolved {
                node_id: node_id.to_owned(),
                key: key.to_owned(),
            });
    }

    // Without a worktree there is neither a box nor a handoff location for the node protocol.
    let mut node_kind = String::new();
    // A stored prompt that already opens with the builder's marker is a relaunch of it.
    let launch_kind = if super::prompt_builder::is_built(&prompt) {
        LaunchKind::Relaunch
    } else {
        LaunchKind::Initial
    };
    let built = match cwd.as_ref() {
        Some(_) => {
            // A missing row yields empty ids.
            let (tree_job_id, root_id, kind): (Option<String>, Option<String>, String) =
                sqlx::query_as("SELECT tree_job_id, root_id, kind FROM work_nodes WHERE id = ?")
                    .bind(node_id)
                    .fetch_optional(pool)
                    .await?
                    .unwrap_or((None, None, String::new()));
            node_kind.clone_from(&kind);
            // The report goes to the node's own file in the project's state dir (the same lookup
            // as the PreToolUse hook), outside the worktree; without a state dir the worktree
            // fallback stays.
            let root_id = root_id.as_deref().unwrap_or("");
            let report_file = state
                .machine_config_root
                .as_deref()
                .zip(project_id.as_deref())
                .and_then(|(root, project)| crate::project::state::dir(root, project))
                .map(|dir| crate::conductor::context::handoff_path(&dir, root_id, node_id));
            let spec_path = match tree_job_id.as_deref() {
                Some(id) if !id.is_empty() => store::load(pool, id)
                    .await
                    .ok()
                    .flatten()
                    .and_then(|job| super::autonomy_rules::spec_path_from_goal(&job.goal)),
                _ => None,
            };
            build_node_prompt(PromptCtx::new(
                Role::from_kind(&kind),
                launch_kind,
                Body::Node {
                    node_id,
                    root_id,
                    tree_job_id: tree_job_id.as_deref().unwrap_or(""),
                    task: &prompt,
                    report_file: report_file.as_deref(),
                    spec_path: spec_path.as_deref(),
                },
            ))
        }
        // No worktree: no node protocol to add, but still a headless tree run, so the one thing
        // every tree prompt shares (idempotently) is its opening line.
        None => build_node_prompt(PromptCtx::new(
            Role::Unknown,
            launch_kind,
            Body::Headless { message: &prompt },
        )),
    };
    // A "worktree" launch with a cwd is a tree run: the cwd is the tree's own worktree, so it is
    // created as such (no second checkout, no gate, the project's classifier hook inherited from
    // the project root). Any other launch keeps the plain path, including "worktree" with no cwd,
    // which `create_run_with_policy` refuses as `Invalid`.
    let mut tree_run = match (mode, project_id.as_ref(), cwd.as_ref()) {
        ("worktree", Some(project_id), Some(worktree)) => {
            tree_launch_context(pool, node_id, &node_kind, project_id, worktree).await?
        }
        _ => None,
    };
    if let (Some(_), Some((_, _, tree))) = (&resume, &mut tree_run) {
        let previous = previous_runner(pool, node_id).await?;
        refuse_engine_change(previous.as_deref(), &tree.launch)?;
        keep_engine(previous.as_deref(), &mut tree.launch);
    }
    let created = match tree_run {
        Some((project_id, project_root, tree)) => {
            let (built, session) = match resume {
                Some((session, continuation)) => (
                    build_node_prompt(PromptCtx::new(
                        Role::from_kind(&node_kind),
                        LaunchKind::Relaunch,
                        Body::Headless {
                            message: &continuation,
                        },
                    )),
                    Some(session),
                ),
                None => (built, None),
            };
            trace_built(node_id, &built);
            let harness = harness_record(&built);
            // Handed to the run itself: the node's `run_id` is written below, after the run has
            // already been spawned, so the spawn cannot look the node up by run id.
            let root_id: Option<String> =
                sqlx::query_scalar("SELECT root_id FROM work_nodes WHERE id = ?")
                    .bind(node_id)
                    .fetch_optional(pool)
                    .await?
                    .flatten();
            crate::execution::runs::create_tree_node_run_resuming(
                state,
                built.text,
                project_id,
                project_root,
                tree,
                session,
                node_schema_diet(&node_kind),
                root_id,
                node_kind == crate::work_nodes::KIND_LEAF,
                harness,
            )
            .await
        }
        None => {
            trace_built(node_id, &built);
            let harness = harness_record(&built);
            crate::execution::runs::create_run_with_worktree_box(
                state, built.text, project_id, cwd, mode, false, harness,
            )
            .await
        }
    };
    // A launch the account limits refused is a brake that touched this node's branch.
    if let Err(crate::execution::runs::CreateRunError::AccountLimit(message)) = &created {
        crate::tree_journal::facts_runs::brake(pool, node_id, message).await;
    }
    let run_id = created?;

    sqlx::query(
        "UPDATE tree_transitions SET result = ? WHERE node_id = ? AND transition = ? AND key = ?",
    )
    .bind(run_id.to_string())
    .bind(node_id)
    .bind(LAUNCH)
    .bind(key)
    .execute(pool)
    .await?;
    sqlx::query(
        "UPDATE work_nodes
         SET run_id = ?, session_id = (SELECT session_id FROM runs WHERE id = ?), updated_at = ?
         WHERE id = ?",
    )
    .bind(run_id.to_string())
    .bind(run_id)
    .bind(chrono::Utc::now().to_rfc3339())
    .bind(node_id)
    .execute(pool)
    .await?;
    // The UPDATE above keeps only the current run; the history keeps every run the tree paid for.
    sqlx::query("INSERT OR IGNORE INTO work_node_runs (node_id, run_id) VALUES (?, ?)")
        .bind(node_id)
        .bind(run_id)
        .execute(pool)
        .await?;
    crate::tree_journal::facts_runs::run_opened(pool, node_id, run_id).await;
    Ok(run_id)
}

/// The commit a run was launched from. A run with a checkout of its own keeps it in
/// `worktrees.base_sha`; a tree node run works in its branch's worktree, which has no such row, so
/// its base is the one the manifest recorded when the branch was opened.
pub async fn launch_base_sha(
    pool: &SqlitePool,
    run_id: i64,
) -> Result<Option<String>, sqlx::Error> {
    let found: Option<Option<String>> = sqlx::query_scalar(
        "SELECT COALESCE(
             (SELECT base_sha FROM worktrees WHERE owner_kind = 'run' AND owner_id = ?1),
             (SELECT json_extract(branch.value, '$.' || ?2)
                FROM work_node_runs history
                JOIN work_nodes node ON node.id = history.node_id
                JOIN tree_jobs job ON job.id = node.tree_job_id
                JOIN json_each(job.manifest, '$.branches') branch
                  ON json_extract(branch.value, '$.node_id') = node.id
               WHERE history.run_id = ?1
               LIMIT 1))",
    )
    .bind(run_id)
    .bind(crate::tree_job::model::BASE_SHA_KEY)
    .fetch_optional(pool)
    .await?;
    Ok(found.flatten())
}

/// The built prompt's profile as the run row records it, in the run's one INSERT: that covers every
/// launch, whether or not the router later writes a route onto the row.
fn harness_record(built: &BuiltPrompt) -> crate::execution::runs::HarnessRecord {
    crate::execution::runs::HarnessRecord {
        profile: serde_json::json!({
            "version": built.harness_version,
            "blocks": built.blocks,
        })
        .to_string(),
        version: i64::from(built.harness_version),
    }
}

/// Which profile a node's run is about to be launched with.
fn trace_built(node_id: &str, built: &BuiltPrompt) {
    tracing::debug!(
        node = node_id,
        blocks = ?built.blocks,
        harness = built.harness_version,
        "tree node prompt built"
    );
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use sqlx::SqlitePool;

    use super::*;
    use crate::state::AppState;
    use crate::tree_job::model::{BRANCH_STATES, Branch, Manifest};
    use crate::tree_job::store::{TreeJob, save};

    const CREATED: &str = "2026-10-30T10:00:00+00:00";
    const JOB: &str = "job-1";
    /// High enough that a summary containing it cannot be a coincidence of small numbers.
    const DEAD_RUN: i64 = 4711;

    /// status, summary, run_id, session_id, updated_at, closed_at.
    type NodeRow = (
        String,
        Option<String>,
        Option<String>,
        Option<String>,
        String,
        Option<String>,
    );

    async fn seed_node(
        pool: &SqlitePool,
        id: &str,
        status: &str,
        tree_job_id: Option<&str>,
        run_id: Option<i64>,
    ) {
        sqlx::query(
            "INSERT INTO work_nodes (id, root_id, depth, kind, title, goal, status, run_id,
                                     tree_job_id, created_at, updated_at)
             VALUES (?, ?, 0, 'leaf', 'title', 'goal', ?, ?, ?, ?, ?)",
        )
        .bind(id)
        .bind(id)
        .bind(status)
        .bind(run_id.map(|run_id| run_id.to_string()))
        .bind(tree_job_id)
        .bind(CREATED)
        .bind(CREATED)
        .execute(pool)
        .await
        .unwrap();
    }

    async fn seed_run(pool: &SqlitePool, id: i64, status: &str) {
        sqlx::query("INSERT INTO runs (id, prompt, status, created_at) VALUES (?, 'node', ?, ?)")
            .bind(id)
            .bind(status)
            .bind(CREATED)
            .execute(pool)
            .await
            .unwrap();
    }

    /// Stores job `id` with the given branches, each as (name, state, node id).
    async fn seed_job(pool: &SqlitePool, id: &str, state: &str, branches: &[(&str, &str, &str)]) {
        let mut manifest = Manifest::new(id, "feat/tree", "Ship it", "C:/Projects/nucleos", &[]);
        manifest.state = state.to_owned();
        for (name, branch_state, node_id) in branches {
            let mut branch = Branch::new(name, &[], "code", None);
            branch.state = (*branch_state).to_owned();
            branch.node_id = Some((*node_id).to_owned());
            manifest.branches.insert((*name).to_owned(), branch);
        }
        let job = TreeJob {
            id: id.to_owned(),
            root_node_id: format!("{id}-root"),
            project_id: None,
            feature_branch: Some("feat/tree".to_owned()),
            goal: "Ship it".to_owned(),
            state: state.to_owned(),
            manifest,
            contract: None,
            created_at: CREATED.to_owned(),
            updated_at: CREATED.to_owned(),
        };
        save(pool, &job).await.unwrap();
    }

    async fn pool_with_job() -> SqlitePool {
        let pool = crate::testdb::fresh_pool().await;
        seed_job(&pool, JOB, "open", &[]).await;
        pool
    }

    async fn node_row(pool: &SqlitePool, id: &str) -> NodeRow {
        sqlx::query_as(
            "SELECT status, summary, run_id, session_id, updated_at, closed_at
             FROM work_nodes WHERE id = ?",
        )
        .bind(id)
        .fetch_one(pool)
        .await
        .unwrap()
    }

    async fn transition_rows(pool: &SqlitePool) -> i64 {
        sqlx::query_scalar("SELECT COUNT(*) FROM tree_transitions")
            .fetch_one(pool)
            .await
            .unwrap()
    }

    async fn run_rows(pool: &SqlitePool) -> i64 {
        sqlx::query_scalar("SELECT COUNT(*) FROM runs")
            .fetch_one(pool)
            .await
            .unwrap()
    }

    async fn reconciled(pool: &SqlitePool) -> Vec<String> {
        let mut marked = reconcile_running(pool).await.unwrap();
        marked.sort();
        marked
    }

    async fn assert_failed_naming_run(pool: &SqlitePool, id: &str, run_id: i64) {
        let (status, summary, ..) = node_row(pool, id).await;
        assert_eq!(status, "failed", "node {id}");
        let summary = summary.unwrap_or_else(|| panic!("node {id} has no summary"));
        assert!(
            summary.contains(&run_id.to_string()),
            "node {id}: summary {summary:?} does not name run {run_id}"
        );
    }

    /// A state whose fake agent stays alive for the test's length. The canned session id is cleared
    /// so that the run keeps the one its row was created with: the fake would otherwise overwrite it
    /// with a fixed `fake-session-id`, which no real session resembles.
    async fn launch_state() -> AppState {
        let (state, runner) = crate::execution::runs::testkit::test_state_with_runner(
            Some(Duration::from_secs(5)),
            Duration::from_secs(600),
        )
        .await;
        runner.canned.lock().unwrap().as_mut().unwrap().session_id = None;
        state
    }

    async fn launch_shadow(state: &AppState, node_id: &str, key: &str) -> i64 {
        launch(
            state,
            node_id,
            key,
            "do it".to_owned(),
            None,
            None,
            "shadow",
        )
        .await
        .unwrap()
    }

    // ----- launch profile -----

    #[tokio::test]
    async fn the_harness_migration_adds_both_columns() {
        let pool = crate::testdb::fresh_pool().await;
        let columns: Vec<(String, String)> = sqlx::query_as(
            "SELECT name, type FROM pragma_table_info('runs') WHERE name LIKE 'harness_%'
             ORDER BY name",
        )
        .fetch_all(&pool)
        .await
        .unwrap();
        assert_eq!(
            columns,
            [
                ("harness_profile".to_owned(), "TEXT".to_owned()),
                ("harness_version".to_owned(), "INTEGER".to_owned()),
            ]
        );
    }

    #[tokio::test]
    async fn a_launch_records_the_built_blocks_in_one_write() {
        let state = launch_state().await;
        seed_node(&state.pool, "node-1", "running", Some(JOB), None).await;
        for statement in [
            "CREATE TABLE harness_writes (op TEXT, profile TEXT, version INTEGER)",
            "CREATE TRIGGER harness_insert AFTER INSERT ON runs BEGIN
                 INSERT INTO harness_writes
                 VALUES ('insert', NEW.harness_profile, NEW.harness_version);
             END",
            "CREATE TRIGGER harness_update
             AFTER UPDATE OF harness_profile, harness_version ON runs BEGIN
                 INSERT INTO harness_writes
                 VALUES ('update', NEW.harness_profile, NEW.harness_version);
             END",
        ] {
            sqlx::query(statement).execute(&state.pool).await.unwrap();
        }

        launch_shadow(&state, "node-1", "key-1").await;

        let writes: Vec<(String, Option<String>, Option<i64>)> =
            sqlx::query_as("SELECT op, profile, version FROM harness_writes")
                .fetch_all(&state.pool)
                .await
                .unwrap();
        let built = build_node_prompt(PromptCtx::new(
            Role::Unknown,
            LaunchKind::Initial,
            Body::Headless { message: "do it" },
        ));
        let [(op, Some(profile), Some(version))] = writes.as_slice() else {
            panic!("expected one write carrying the harness, got {writes:?}");
        };
        assert_eq!(op, "insert");
        assert_eq!(*version, i64::from(built.harness_version));
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(profile).unwrap(),
            serde_json::json!({"version": built.harness_version, "blocks": built.blocks})
        );
    }

    #[tokio::test]
    async fn a_tree_node_run_resolves_its_launch_base_through_the_manifest() {
        let pool = crate::testdb::fresh_pool().await;
        seed_job(&pool, JOB, "open", &[("api", "open", "node-1")]).await;
        sqlx::query(
            "UPDATE tree_jobs SET manifest = json_set(manifest, '$.branches.api.base_sha', 'abc123')",
        )
        .execute(&pool)
        .await
        .unwrap();
        seed_node(&pool, "node-1", "running", Some(JOB), Some(DEAD_RUN)).await;
        sqlx::query("INSERT INTO work_node_runs (node_id, run_id) VALUES ('node-1', ?)")
            .bind(DEAD_RUN)
            .execute(&pool)
            .await
            .unwrap();

        let base = launch_base_sha(&pool, DEAD_RUN).await.unwrap();
        assert_eq!(base.as_deref(), Some("abc123"));
        assert_eq!(launch_base_sha(&pool, DEAD_RUN + 1).await.unwrap(), None);
    }

    // ----- apply -----

    fn leaf_map(runner: &str) -> RoleMap {
        RoleMap {
            leaf: Some(crate::engines::choice::EngineSpec::Short(runner.to_owned())),
            ..RoleMap::default()
        }
    }

    #[test]
    fn a_leaf_pin_reaches_the_route_query() {
        use crate::models::route_advice::RunnerKind;
        let launch = launch_route(Some(&leaf_map("codex")), &RoleMap::default(), "leaf").unwrap();
        let pin = launch.pin.expect("the leaf is pinned");
        assert_eq!(pin.runner, RunnerKind::Codex);
        assert_eq!(pin.sandbox, Some("workspace-write"));
        // Another role of the same launch is not touched by a leaf pin.
        let root = launch_route(Some(&leaf_map("codex")), &RoleMap::default(), "root").unwrap();
        assert!(root.pin.is_none());
        // The project's map pins when the launch names nothing.
        let project = launch_route(None, &leaf_map("codex"), "leaf").unwrap();
        assert_eq!(project.pin.map(|pin| pin.runner), Some(RunnerKind::Codex));
    }

    #[test]
    fn a_root_on_codex_resolves_to_workspace_write() {
        let all = RoleMap {
            all: Some(crate::engines::choice::EngineSpec::Short(
                "codex".to_owned(),
            )),
            ..RoleMap::default()
        };
        let root = launch_route(Some(&all), &RoleMap::default(), "root").unwrap();
        assert_eq!(
            root.pin.and_then(|pin| pin.sandbox),
            Some("workspace-write")
        );
        let auto = launch_route(None, &RoleMap::default(), "root").unwrap();
        assert_eq!(
            auto.codex_profile.map(|profile| profile.sandbox),
            Some("workspace-write")
        );
        // A pinned leaf is writable too.
        let leaf = launch_route(Some(&all), &RoleMap::default(), "leaf").unwrap();
        assert_eq!(
            leaf.pin.and_then(|pin| pin.sandbox),
            Some("workspace-write")
        );
    }

    #[test]
    fn auto_may_fall_back_but_a_pin_never_does() {
        use crate::models::route_advice::RunnerKind;
        let auto = launch_route(None, &RoleMap::default(), "leaf").unwrap();
        assert!(auto.pin.is_none() && auto.restrict_runners.is_none());
        let pinned = launch_route(Some(&leaf_map("codex")), &RoleMap::default(), "leaf").unwrap();
        assert!(pinned.pin.is_some());
        assert_eq!(pinned.restrict_runners, Some(vec![RunnerKind::Codex]));
    }

    #[tokio::test]
    async fn a_pin_to_an_ineligible_engine_fails_the_node_with_the_reason() {
        // The refusal itself (`route_advice::resolve`, covered there) ends the run `failed` with the
        // reason in `runs.stderr` and no output; this is the part the tree adds: the owner's
        // question about the node carries that reason.
        let pool = pool_with_job().await;
        seed_node(&pool, "node-1", "running", Some(JOB), Some(31)).await;
        seed_run(&pool, 31, "failed").await;
        sqlx::query("UPDATE runs SET stderr = 'codex exec cannot honour ToolPolicy::ReadOnly' WHERE id = 31")
            .execute(&pool)
            .await
            .unwrap();
        let suffix = crate::tree_job::gate_summary::reason_suffix(&pool, "node-1").await;
        assert!(suffix.contains("cannot honour ToolPolicy"), "{suffix}");
        assert!(suffix.contains("never started"), "{suffix}");
    }

    #[tokio::test]
    async fn an_engine_change_on_resume_is_refused() {
        let pool = pool_with_job().await;
        seed_node(&pool, "node-1", "running", Some(JOB), Some(41)).await;
        seed_run(&pool, 41, "completed").await;
        sqlx::query("UPDATE runs SET runner = 'claude' WHERE id = 41")
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query("INSERT INTO work_node_runs (node_id, run_id) VALUES ('node-1', 41)")
            .execute(&pool)
            .await
            .unwrap();
        let previous = previous_runner(&pool, "node-1").await.unwrap();
        assert_eq!(previous.as_deref(), Some("claude"));

        let to_codex = launch_route(Some(&leaf_map("codex")), &RoleMap::default(), "leaf").unwrap();
        let error = refuse_engine_change(previous.as_deref(), &to_codex).unwrap_err();
        let text = error.to_string();
        assert!(text.contains("claude") && text.contains("codex"), "{text}");
        // The same engine, an Auto choice and a node with no earlier run never refuse.
        let same = launch_route(Some(&leaf_map("claude")), &RoleMap::default(), "leaf").unwrap();
        assert!(refuse_engine_change(previous.as_deref(), &same).is_ok());
        let auto = launch_route(None, &RoleMap::default(), "leaf").unwrap();
        assert!(refuse_engine_change(previous.as_deref(), &auto).is_ok());
        assert!(refuse_engine_change(None, &to_codex).is_ok());
    }

    #[test]
    fn a_resumed_codex_node_is_held_to_codex() {
        use crate::models::route_advice::RunnerKind;
        let mut auto = launch_route(None, &RoleMap::default(), "leaf").unwrap();
        keep_engine(Some("codex"), &mut auto);
        assert_eq!(auto.restrict_runners, Some(vec![RunnerKind::Codex]));
        assert!(auto.pin.is_none());

        // A node with no earlier runner, or an unknown one, restricts nothing.
        let mut fresh = launch_route(None, &RoleMap::default(), "leaf").unwrap();
        keep_engine(None, &mut fresh);
        keep_engine(Some("nonexistent"), &mut fresh);
        assert_eq!(fresh.restrict_runners, None);

        // A pin is left exactly as it was.
        let mut pinned =
            launch_route(Some(&leaf_map("claude")), &RoleMap::default(), "leaf").unwrap();
        let before = pinned.restrict_runners.clone();
        keep_engine(Some("claude"), &mut pinned);
        assert_eq!(pinned.restrict_runners, before);
    }

    #[tokio::test]
    async fn apply_first_call_is_not_a_replay_and_writes_one_row() {
        let pool = pool_with_job().await;
        seed_node(&pool, "node-1", "running", Some(JOB), None).await;

        let applied: Result<Applied, NodeRunError> =
            apply(&pool, "node-1", "close", "key-1", "the result").await;

        assert_eq!(
            applied.unwrap(),
            Applied {
                result: "the result".to_owned(),
                replayed: false,
            }
        );
        assert_eq!(transition_rows(&pool).await, 1);
        let stored: Option<String> = sqlx::query_scalar(
            "SELECT result FROM tree_transitions
             WHERE node_id = 'node-1' AND transition = 'close' AND key = 'key-1'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(stored.as_deref(), Some("the result"));
    }

    #[tokio::test]
    async fn apply_replay_returns_the_stored_result_even_when_given_another() {
        let pool = pool_with_job().await;
        seed_node(&pool, "node-1", "running", Some(JOB), None).await;
        apply(&pool, "node-1", "close", "key-1", "the first result")
            .await
            .unwrap();

        let replay = apply(&pool, "node-1", "close", "key-1", "a different result")
            .await
            .unwrap();

        assert_eq!(
            replay,
            Applied {
                result: "the first result".to_owned(),
                replayed: true,
            }
        );
        assert_eq!(transition_rows(&pool).await, 1);
    }

    #[tokio::test]
    async fn apply_with_another_key_transition_or_node_is_a_new_row() {
        let pool = pool_with_job().await;
        seed_node(&pool, "node-1", "running", Some(JOB), None).await;
        seed_node(&pool, "node-2", "running", Some(JOB), None).await;
        apply(&pool, "node-1", "close", "key-1", "base")
            .await
            .unwrap();

        for (node, transition, key, result) in [
            ("node-1", "close", "key-2", "other key"),
            ("node-1", "launch", "key-1", "other transition"),
            ("node-2", "close", "key-1", "other node"),
        ] {
            let applied = apply(&pool, node, transition, key, result).await.unwrap();
            assert_eq!(
                applied,
                Applied {
                    result: result.to_owned(),
                    replayed: false,
                },
                "{result}"
            );
        }

        assert_eq!(transition_rows(&pool).await, 4);
    }

    /// On a pool with several connections, so that a read-then-insert really can lose the race.
    /// Several rounds, because one round may happen not to overlap.
    #[tokio::test]
    async fn apply_called_concurrently_has_one_winner_and_one_row() {
        let pool = crate::testdb::fresh_shared_pool().await;
        seed_node(&pool, "node-1", "running", None, None).await;

        for round in 0..10 {
            let key = format!("key-{round}");
            let (left, right) = tokio::join!(
                apply(&pool, "node-1", "close", &key, "left"),
                apply(&pool, "node-1", "close", &key, "right"),
            );
            let (left, right) = (left.unwrap(), right.unwrap());

            assert_eq!(left.result, right.result, "round {round}");
            assert!(
                left.replayed != right.replayed,
                "round {round}: exactly one call must be the first, got {left:?} and {right:?}"
            );
            let rows: i64 =
                sqlx::query_scalar("SELECT COUNT(*) FROM tree_transitions WHERE key = ?")
                    .bind(&key)
                    .fetch_one(&pool)
                    .await
                    .unwrap();
            assert_eq!(rows, 1, "round {round}");
        }
    }

    // ----- reconcile_running -----

    #[tokio::test]
    async fn reconcile_fails_a_running_node_whose_run_failed() {
        let pool = pool_with_job().await;
        seed_run(&pool, DEAD_RUN, "failed").await;
        seed_node(&pool, "node-1", "running", Some(JOB), Some(DEAD_RUN)).await;

        assert_eq!(reconciled(&pool).await, ["node-1"]);

        assert_failed_naming_run(&pool, "node-1", DEAD_RUN).await;
    }

    /// A leaf cut by a restart is the watchdog's to resume once, so boot does not fail it; once its
    /// job is finished nothing will resume it and it fails like any other dead node.
    #[tokio::test]
    async fn reconcile_spares_a_leaf_whose_run_a_restart_interrupted_while_its_job_is_unfinished() {
        let pool = crate::testdb::fresh_pool().await;
        seed_run(&pool, DEAD_RUN, "interrupted").await;
        seed_job(&pool, JOB, "open", &[]).await;
        seed_job(&pool, "job-2", JOB_TERMINAL_STATE, &[]).await;
        seed_node(&pool, "leaf", "running", Some(JOB), Some(DEAD_RUN)).await;
        seed_node(&pool, "leaf-2", "running", Some("job-2"), Some(DEAD_RUN)).await;
        let before = node_row(&pool, "leaf").await;

        assert_eq!(reconciled(&pool).await, ["leaf-2"]);

        assert_eq!(node_row(&pool, "leaf").await, before);
        assert_failed_naming_run(&pool, "leaf-2", DEAD_RUN).await;
    }

    #[tokio::test]
    async fn a_node_whose_run_died_gets_the_daemon_close_entry() {
        let pool = pool_with_job().await;
        seed_run(&pool, DEAD_RUN, "failed").await;
        seed_node(&pool, "node-1", "running", Some(JOB), Some(DEAD_RUN)).await;

        assert_eq!(reconciled(&pool).await, ["node-1"]);

        let entries = crate::tree_journal::list_tree(&pool, JOB).await.unwrap();
        let close: Vec<_> = entries
            .iter()
            .filter(|entry| entry.kind == crate::tree_journal::Kind::Close)
            .collect();
        assert_eq!(close.len(), 1);
        assert_eq!(close[0].author, "daemon");
        assert_eq!(close[0].node_id.as_deref(), Some("node-1"));
        assert_eq!(close[0].text, "node ended without closing");
    }

    #[tokio::test]
    async fn a_finished_run_is_journaled_once_with_its_tokens_and_cost() {
        let pool = pool_with_job().await;
        seed_run(&pool, DEAD_RUN, "completed").await;
        sqlx::query(
            "UPDATE runs SET cost_usd = 1.5, input_tokens = 10, output_tokens = 20, \
             cache_read_tokens = 30, cache_creation_tokens = 40 WHERE id = ?",
        )
        .bind(DEAD_RUN)
        .execute(&pool)
        .await
        .unwrap();
        seed_node(&pool, "node-1", "running", Some(JOB), Some(DEAD_RUN)).await;
        crate::tree_journal::facts_runs::run_opened(&pool, "node-1", DEAD_RUN).await;

        reconciled(&pool).await;
        reconciled(&pool).await;

        let entries = crate::tree_journal::list_tree(&pool, JOB).await.unwrap();
        let closed: Vec<_> = entries
            .iter()
            .filter(|entry| entry.kind == crate::tree_journal::Kind::RunClosed)
            .collect();
        assert_eq!(closed.len(), 1, "a run closes once in the journal");
        let payload = closed[0].payload.as_ref().unwrap();
        assert_eq!(payload["tokens"], 100);
        assert_eq!(payload["cost_usd"], 1.5);
        assert_eq!(payload["status"], "completed");
        assert!(
            entries
                .iter()
                .any(|entry| entry.kind == crate::tree_journal::Kind::RunOpened)
        );
    }

    #[tokio::test]
    async fn reconcile_fails_a_running_node_whose_run_has_finished() {
        let pool = pool_with_job().await;
        let mut expected = Vec::new();
        for (offset, status) in [
            "completed",
            "failed",
            "cancelled",
            "timed_out",
            "superseded",
        ]
        .into_iter()
        .enumerate()
        {
            let run_id = DEAD_RUN + offset as i64;
            let node = format!("node-{status}");
            seed_run(&pool, run_id, status).await;
            seed_node(&pool, &node, "running", Some(JOB), Some(run_id)).await;
            expected.push((node, run_id));
        }

        let marked = reconciled(&pool).await;

        let mut ids: Vec<String> = expected.iter().map(|(node, _)| node.clone()).collect();
        ids.sort();
        assert_eq!(marked, ids);
        for (node, run_id) in &expected {
            assert_failed_naming_run(&pool, node, *run_id).await;
        }
    }

    #[tokio::test]
    async fn reconcile_fails_a_running_node_whose_run_row_does_not_exist() {
        let pool = pool_with_job().await;
        seed_node(&pool, "node-1", "running", Some(JOB), Some(DEAD_RUN)).await;

        assert_eq!(reconciled(&pool).await, ["node-1"]);

        assert_failed_naming_run(&pool, "node-1", DEAD_RUN).await;
    }

    /// The pair is `execution::concurrency::LIVE_RUN_STATUSES`.
    #[tokio::test]
    async fn reconcile_leaves_a_node_whose_run_is_live() {
        let pool = pool_with_job().await;
        seed_run(&pool, DEAD_RUN, "running").await;
        seed_node(&pool, "node-running", "running", Some(JOB), Some(DEAD_RUN)).await;
        seed_run(&pool, DEAD_RUN + 1, "awaiting_approval").await;
        seed_node(
            &pool,
            "node-awaiting",
            "running",
            Some(JOB),
            Some(DEAD_RUN + 1),
        )
        .await;
        let before = (
            node_row(&pool, "node-running").await,
            node_row(&pool, "node-awaiting").await,
        );

        assert!(reconciled(&pool).await.is_empty());

        let after = (
            node_row(&pool, "node-running").await,
            node_row(&pool, "node-awaiting").await,
        );
        assert_eq!(after, before);
    }

    #[tokio::test]
    async fn reconcile_leaves_a_node_outside_any_tree_job_even_with_a_dead_run() {
        let pool = pool_with_job().await;
        seed_run(&pool, DEAD_RUN, "interrupted").await;
        seed_node(&pool, "node-1", "running", None, Some(DEAD_RUN)).await;
        let before = node_row(&pool, "node-1").await;

        assert!(reconciled(&pool).await.is_empty());

        assert_eq!(node_row(&pool, "node-1").await, before);
    }

    #[tokio::test]
    async fn reconcile_leaves_a_node_with_no_run() {
        let pool = pool_with_job().await;
        seed_node(&pool, "node-1", "running", Some(JOB), None).await;
        let before = node_row(&pool, "node-1").await;

        assert!(reconciled(&pool).await.is_empty());

        assert_eq!(node_row(&pool, "node-1").await, before);
    }

    /// The top branch node of a live job
    /// closes only when its branch is `merged` or `dropped`, so a dead run behind it is no reason to
    /// fail it. `parked` is among the states kept, although `model::TERMINAL_STATES` lists it. The
    /// leaf proves the exemption belongs to the branch node and not to the whole job.
    #[tokio::test]
    async fn reconcile_leaves_the_top_branch_node_of_a_live_job_with_a_dead_run() {
        let pool = crate::testdb::fresh_pool().await;
        seed_run(&pool, DEAD_RUN, "interrupted").await;
        let open: Vec<&str> = BRANCH_STATES
            .into_iter()
            .filter(|state| !matches!(*state, "merged" | "dropped"))
            .collect();
        let names: Vec<(String, String)> = open
            .iter()
            .map(|state| (format!("branch-{state}"), format!("node-{state}")))
            .collect();
        let branches: Vec<(&str, &str, &str)> = names
            .iter()
            .zip(&open)
            .map(|((name, node), state)| (name.as_str(), *state, node.as_str()))
            .collect();
        seed_job(&pool, JOB, "open", &branches).await;
        for (_, node) in &names {
            seed_node(&pool, node, "running", Some(JOB), Some(DEAD_RUN)).await;
        }
        seed_run(&pool, 9002, "failed").await;
        seed_node(&pool, "leaf", "running", Some(JOB), Some(9002)).await;

        assert_eq!(reconciled(&pool).await, ["leaf"]);

        for (_, node) in &names {
            let (status, summary, ..) = node_row(&pool, node).await;
            assert_eq!(status, "running", "node {node}");
            assert_eq!(summary, None, "node {node}");
        }
    }

    /// `model::JOB_TERMINAL_STATE` documents a parked job as
    /// still live, so its top branch node is held like an open job's.
    #[tokio::test]
    async fn reconcile_leaves_the_top_branch_node_of_a_parked_job_with_a_dead_run() {
        let pool = crate::testdb::fresh_pool().await;
        seed_run(&pool, DEAD_RUN, "interrupted").await;
        seed_job(&pool, JOB, "parked", &[("api", "building", "branch-node")]).await;
        seed_node(&pool, "branch-node", "running", Some(JOB), Some(DEAD_RUN)).await;
        let before = node_row(&pool, "branch-node").await;

        assert!(reconciled(&pool).await.is_empty());

        assert_eq!(node_row(&pool, "branch-node").await, before);
    }

    /// The root has no branch, yet it too may sit with a dead run while its job is unfinished: the
    /// driver relaunches it. `seed_job` names the root node `<job>-root`. Once the job is finished
    /// the exemption is over, and the leaf proves it belongs to the root alone.
    #[tokio::test]
    async fn reconcile_running_spares_the_root_of_an_unfinished_job() {
        let pool = crate::testdb::fresh_pool().await;
        seed_run(&pool, DEAD_RUN, "interrupted").await;
        seed_job(&pool, JOB, "open", &[]).await;
        seed_job(&pool, "job-2", JOB_TERMINAL_STATE, &[]).await;
        seed_node(&pool, "job-1-root", "running", Some(JOB), Some(DEAD_RUN)).await;
        seed_node(
            &pool,
            "job-2-root",
            "running",
            Some("job-2"),
            Some(DEAD_RUN),
        )
        .await;
        seed_run(&pool, 9002, "failed").await;
        seed_node(&pool, "leaf", "running", Some(JOB), Some(9002)).await;
        let before = node_row(&pool, "job-1-root").await;

        assert_eq!(reconciled(&pool).await, ["job-2-root", "leaf"]);

        assert_eq!(node_row(&pool, "job-1-root").await, before);
        assert_failed_naming_run(&pool, "job-2-root", DEAD_RUN).await;
        assert_failed_naming_run(&pool, "leaf", 9002).await;
    }

    /// Once the branch is `merged` or `dropped` the
    /// exemption is over, and a dead run fails the node as it would any other.
    #[tokio::test]
    async fn reconcile_fails_the_top_branch_node_once_its_branch_is_merged_or_dropped() {
        let pool = crate::testdb::fresh_pool().await;
        seed_run(&pool, DEAD_RUN, "interrupted").await;
        seed_job(
            &pool,
            JOB,
            "open",
            &[
                ("api", "merged", "node-merged"),
                ("web", "dropped", "node-dropped"),
            ],
        )
        .await;
        seed_node(&pool, "node-merged", "running", Some(JOB), Some(DEAD_RUN)).await;
        seed_node(&pool, "node-dropped", "running", Some(JOB), Some(DEAD_RUN)).await;

        assert_eq!(reconciled(&pool).await, ["node-dropped", "node-merged"]);

        assert_failed_naming_run(&pool, "node-merged", DEAD_RUN).await;
        assert_failed_naming_run(&pool, "node-dropped", DEAD_RUN).await;
    }

    #[tokio::test]
    async fn reconcile_leaves_nodes_that_are_not_running() {
        let pool = pool_with_job().await;
        seed_run(&pool, DEAD_RUN, "interrupted").await;
        let statuses = ["planned", "done", "blocked", "handoff", "failed"];
        let mut before = Vec::new();
        for status in statuses {
            seed_node(&pool, status, status, Some(JOB), Some(DEAD_RUN)).await;
            before.push(node_row(&pool, status).await);
        }

        assert!(reconciled(&pool).await.is_empty());

        let mut after = Vec::new();
        for status in statuses {
            after.push(node_row(&pool, status).await);
        }
        assert_eq!(after, before);
    }

    #[tokio::test]
    async fn reconcile_a_second_time_returns_nothing_and_changes_nothing() {
        let pool = pool_with_job().await;
        seed_run(&pool, DEAD_RUN, "failed").await;
        seed_node(&pool, "node-1", "running", Some(JOB), Some(DEAD_RUN)).await;
        assert_eq!(reconciled(&pool).await, ["node-1"]);
        let before = node_row(&pool, "node-1").await;

        assert!(reconciled(&pool).await.is_empty());

        assert_eq!(node_row(&pool, "node-1").await, before);
    }

    // ----- launch -----

    #[tokio::test]
    async fn launch_creates_a_run_and_links_run_and_session_on_the_node() {
        let state = launch_state().await;
        seed_node(&state.pool, "node-1", "running", None, None).await;

        let run_id = launch_shadow(&state, "node-1", "key-1").await;

        let (prompt, mode, session): (String, String, Option<String>) =
            sqlx::query_as("SELECT prompt, mode, session_id FROM runs WHERE id = ?")
                .bind(run_id)
                .fetch_one(&state.pool)
                .await
                .unwrap();
        // A launch with no worktree still opens with the headless preamble, once.
        assert!(prompt.starts_with(HEADLESS_PREAMBLE), "{prompt}");
        assert!(prompt.ends_with("do it"), "{prompt}");
        assert_eq!(prompt.matches(HEADLESS_PREAMBLE).count(), 1, "{prompt}");
        assert_eq!(mode, "shadow");
        let session = session.expect("create_run_with gives every run a session id");
        let (_, _, node_run_id, node_session, ..) = node_row(&state.pool, "node-1").await;
        assert_eq!(node_run_id, Some(run_id.to_string()));
        assert_eq!(node_session, Some(session));
    }

    #[tokio::test]
    async fn launch_records_its_key_under_the_launch_transition() {
        let state = launch_state().await;
        seed_node(&state.pool, "node-1", "running", None, None).await;

        launch_shadow(&state, "node-1", "key-1").await;

        let rows: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM tree_transitions
             WHERE node_id = 'node-1' AND transition = 'launch' AND key = 'key-1'",
        )
        .fetch_one(&state.pool)
        .await
        .unwrap();
        assert_eq!(rows, 1);
    }

    #[tokio::test]
    async fn launch_replay_returns_the_same_run_with_no_second_row() {
        let state = launch_state().await;
        seed_node(&state.pool, "node-1", "running", None, None).await;
        let first = launch_shadow(&state, "node-1", "key-1").await;
        let linked = node_row(&state.pool, "node-1").await;

        let replay = launch_shadow(&state, "node-1", "key-1").await;

        assert_eq!(replay, first);
        assert_eq!(run_rows(&state.pool).await, 1);
        assert_eq!(node_row(&state.pool, "node-1").await.2, linked.2);
        assert_eq!(node_row(&state.pool, "node-1").await.3, linked.3);
    }

    /// Each node is a run of its own, with a session of its own.
    #[tokio::test]
    async fn launch_of_another_node_with_another_key_gives_a_distinct_run_and_session() {
        let state = launch_state().await;
        seed_node(&state.pool, "node-1", "running", None, None).await;
        seed_node(&state.pool, "node-2", "running", None, None).await;

        let first = launch_shadow(&state, "node-1", "key-1").await;
        let second = launch_shadow(&state, "node-2", "key-2").await;

        assert_ne!(first, second);
        assert_eq!(run_rows(&state.pool).await, 2);
        let first_session = node_row(&state.pool, "node-1").await.3;
        let second_session = node_row(&state.pool, "node-2").await.3;
        assert!(first_session.is_some());
        assert!(second_session.is_some());
        assert_ne!(first_session, second_session);
    }

    /// Prices run `run_id`, so the tree-cost figures have something to add up.
    async fn price_run(pool: &SqlitePool, run_id: i64, cost: f64) {
        sqlx::query(
            "UPDATE runs SET cost_usd = ?, input_tokens = 100, output_tokens = 10 WHERE id = ?",
        )
        .bind(cost)
        .bind(run_id)
        .execute(pool)
        .await
        .unwrap();
    }

    /// A node relaunched twice through the real `launch` (a new key each time) overwrites
    /// `work_nodes.run_id` three times; the tree must still be charged for all three runs, not only
    /// the node's current one (`tree_run_costs`, `ledger::tree_cost`).
    #[tokio::test]
    async fn a_node_relaunched_twice_costs_the_tree_all_three_runs() {
        let state = launch_state().await;
        seed_node(&state.pool, "node-1", "running", None, None).await;
        let first = launch_shadow(&state, "node-1", "key-1").await;
        let second = launch_shadow(&state, "node-1", "key-2").await;
        let third = launch_shadow(&state, "node-1", "key-3").await;
        assert_eq!(
            node_row(&state.pool, "node-1").await.2,
            Some(third.to_string()),
            "the node points at the latest run"
        );
        for (run, cost) in [(first, 0.12), (second, 0.10), (third, 0.11)] {
            price_run(&state.pool, run, cost).await;
        }

        // `seed_node` makes every node its own root.
        let cost = crate::tree_cost::ledger::tree_cost(&state.pool, "node-1", chrono::Utc::now())
            .await
            .unwrap();

        assert_eq!(cost.runs, 3);
        assert_eq!(cost.unmeasured_runs, 0);
        assert!((cost.measured_usd - 0.33).abs() < 1e-9, "{cost:?}");
        assert!((cost.total_usd - 0.33).abs() < 1e-9, "{cost:?}");
        assert_eq!(cost.input_tokens, 300);
        assert_eq!(cost.output_tokens, 30);
    }

    /// A replayed launch (same key) makes no second run, so it adds no second charge; and a run
    /// counted in one tree is never counted in another, relaunches included.
    #[tokio::test]
    async fn relaunch_costs_stay_in_their_own_tree() {
        let state = launch_state().await;
        seed_node(&state.pool, "node-1", "running", None, None).await;
        seed_node(&state.pool, "node-2", "running", None, None).await;
        let one_a = launch_shadow(&state, "node-1", "key-1").await;
        let one_b = launch_shadow(&state, "node-1", "key-2").await;
        let one_replay = launch_shadow(&state, "node-1", "key-2").await;
        let two_a = launch_shadow(&state, "node-2", "key-1").await;
        assert_eq!(one_replay, one_b);
        for (run, cost) in [(one_a, 0.5), (one_b, 0.3), (two_a, 4.0)] {
            price_run(&state.pool, run, cost).await;
        }

        let now = chrono::Utc::now();
        let one = crate::tree_cost::ledger::tree_cost(&state.pool, "node-1", now)
            .await
            .unwrap();
        let two = crate::tree_cost::ledger::tree_cost(&state.pool, "node-2", now)
            .await
            .unwrap();

        assert_eq!(one.runs, 2);
        assert!((one.measured_usd - 0.8).abs() < 1e-9, "{one:?}");
        assert_eq!(two.runs, 1);
        assert!((two.measured_usd - 4.0).abs() < 1e-9, "{two:?}");
    }

    #[tokio::test]
    async fn launch_of_an_unknown_node_is_an_error_and_leaves_no_run() {
        let state = launch_state().await;

        let launched: Result<i64, NodeRunError> = launch(
            &state,
            "no-such-node",
            "key-1",
            "do it".to_owned(),
            None,
            None,
            "shadow",
        )
        .await;

        assert!(launched.is_err());
        assert_eq!(run_rows(&state.pool).await, 0);
    }

    // ----- the tools a node's run is launched with -----

    /// Like `launch_state`, but keeps the fake runner so the launch shape it saw can be read.
    async fn launch_state_with_runner() -> (
        AppState,
        std::sync::Arc<crate::execution::runner::FakeCommandRunner>,
    ) {
        let (state, runner) = crate::execution::runs::testkit::test_state_with_runner(
            Some(Duration::from_secs(5)),
            Duration::from_secs(600),
        )
        .await;
        runner.canned.lock().unwrap().as_mut().unwrap().session_id = None;
        (state, runner)
    }

    /// The MCP config path, job id and allowed tools the runner was handed, once it was handed any.
    async fn seen_launch(
        runner: &crate::execution::runner::FakeCommandRunner,
    ) -> (Option<std::path::PathBuf>, Option<i64>, Option<Vec<String>>) {
        // Hang guard only: wait for the launch, not for a short budget.
        let deadline = std::time::Instant::now() + Duration::from_secs(60);
        while std::time::Instant::now() < deadline {
            if let Some(seen) = runner.last_job_mcp.lock().unwrap().clone() {
                return seen;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("the runner never received a launch");
    }

    #[tokio::test]
    async fn a_node_run_gets_the_worktree_box_for_its_cwd() {
        let (state, runner) = launch_state_with_runner().await;
        seed_node(&state.pool, "node-1", "running", Some(JOB), None).await;
        let cwd = crate::execution::git_exec::testkit::space_free_tempdir("nucleos-node-box-");
        let cwd_text = cwd.path().to_string_lossy().into_owned();

        launch(
            &state,
            "node-1",
            "key-1",
            "do it".to_owned(),
            None,
            Some(cwd_text),
            "shadow",
        )
        .await
        .unwrap();

        let (config, ..) = seen_launch(&runner).await;
        let config = config.expect("a node run is launched with --mcp-config");
        let launched_cwd = runner
            .last_cwd
            .lock()
            .unwrap()
            .clone()
            .expect("the run has a cwd");
        let written: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&config).expect("the config file is on disk"))
                .unwrap();
        assert_eq!(
            written["mcpServers"]["nucleos"]["args"],
            serde_json::json!([
                "--mcp-tools",
                "--box",
                "worktree",
                "--worktree",
                launched_cwd.to_string_lossy()
            ]),
            "the box is the worktree box, bound to the run's own cwd"
        );
    }

    #[tokio::test]
    async fn a_node_runs_tool_policy_allows_the_node_tools() {
        let (state, runner) = launch_state_with_runner().await;
        seed_node(&state.pool, "node-1", "running", Some(JOB), None).await;
        let cwd = crate::execution::git_exec::testkit::space_free_tempdir("nucleos-node-tools-");

        launch(
            &state,
            "node-1",
            "key-1",
            "do it".to_owned(),
            None,
            Some(cwd.path().to_string_lossy().into_owned()),
            "shadow",
        )
        .await
        .unwrap();

        let (_, _, allowed) = seen_launch(&runner).await;
        let allowed = allowed.expect("a node run narrows --allowedTools to a list");
        for tool in [
            "node_open",
            "node_close",
            "node_update",
            "node_tree",
            "node_active",
        ] {
            assert!(
                allowed.iter().any(|name| name == tool),
                "{tool} is not allowed: {allowed:?}"
            );
        }
    }

    #[tokio::test]
    async fn a_plain_run_gets_no_worktree_box() {
        let (state, runner) = launch_state_with_runner().await;

        crate::execution::runs::create_run_inner(
            &state,
            "do it".to_owned(),
            None,
            None,
            "shadow",
            false,
        )
        .await
        .unwrap();

        assert_eq!(seen_launch(&runner).await, (None, None, None));
    }

    #[test]
    fn a_leaf_is_put_on_a_schema_diet_but_an_orchestrator_is_not() {
        let leaf = node_schema_diet(crate::work_nodes::KIND_LEAF);
        for tool in ["PowerShell", "Workflow", "ScheduleWakeup", "Agent"] {
            assert!(leaf.iter().any(|t| t == tool), "leaf diet must drop {tool}");
        }
        assert!(node_schema_diet(crate::work_nodes::KIND_ORCHESTRATOR).is_empty());
        assert!(node_schema_diet(crate::work_nodes::KIND_ROOT).is_empty());
    }

    #[test]
    fn a_node_prompt_names_its_node_id_and_tells_it_to_close() {
        let prompt = node_prompt(
            "node-abc-123",
            "root-9",
            "job-1",
            "orchestrator",
            "Implement the parser.",
            None,
        );

        assert!(prompt.contains("node-abc-123"), "{prompt}");
        assert!(prompt.contains("node_close"), "{prompt}");
        assert!(prompt.to_lowercase().contains("handoff"), "{prompt}");
        assert!(prompt.contains("Implement the parser."), "{prompt}");
    }

    /// `node_prompt(node_id, root_id, tree_job_id, kind, task, report_file)` takes the tree job's id:
    /// the branch routes key on the job id, not on the node uuid.
    #[test]
    fn a_node_prompt_names_its_tree_job_id() {
        let prompt = node_prompt(
            "node-abc-123",
            "root-9",
            "proof-slugify-3",
            "orchestrator",
            "Implement the parser.",
            None,
        );

        assert!(prompt.contains("proof-slugify-3"), "{prompt}");
        assert!(prompt.contains("tree_branch_start"), "{prompt}");
        assert!(prompt.contains("node-abc-123"), "{prompt}");
        assert!(prompt.contains("Implement the parser."), "{prompt}");
    }

    #[test]
    fn a_node_prompt_names_the_state_dir_report_and_drops_the_worktree_one() {
        let report = Path::new("C:/state/projects/p1/nodes/root-9/node-abc-123.md");
        let prompt = node_prompt(
            "node-abc-123",
            "root-9",
            "job-1",
            "leaf",
            "Task.",
            Some(report),
        );

        assert!(prompt.contains(&report.display().to_string()), "{prompt}");
        assert!(!prompt.contains(".nucleos-report.md"), "{prompt}");
    }

    #[test]
    fn a_node_prompt_without_a_state_dir_keeps_the_worktree_report() {
        let prompt = node_prompt("node-abc-123", "root-9", "job-1", "leaf", "Task.", None);

        assert!(prompt.contains(".nucleos-report.md"), "{prompt}");
    }

    /// `node_prompt` must name the root of the tree in the report it asks for, as
    /// `Root ID: <root_id>`, so the node does not have to look it up in `node_tree`.
    #[test]
    fn a_node_prompt_names_its_root_id() {
        let prompt = node_prompt(
            "node-abc-123",
            "root-9",
            "job-1",
            "orchestrator",
            "Task.",
            None,
        );

        assert!(prompt.contains("Root ID: root-9"), "{prompt}");
        assert!(!prompt.contains("node_tree shows"), "{prompt}");
        assert!(
            !prompt.contains("read it from your node record"),
            "{prompt}"
        );
    }

    /// `node_prompt` must spell out the report format the daemon validates on `node_close`: each
    /// literal below is a header or section the report validator reads.
    #[test]
    fn a_node_prompt_gives_the_report_format() {
        let prompt = node_prompt(
            "node-abc-123",
            "root-9",
            "job-1",
            "orchestrator",
            "Implement the parser.",
            None,
        );

        assert!(prompt.contains("node-abc-123"), "{prompt}");
        assert!(prompt.contains("Node ID:"), "{prompt}");
        assert!(prompt.contains("Root ID:"), "{prompt}");
        assert!(prompt.contains("Status:"), "{prompt}");
        assert!(prompt.contains("Role:"), "{prompt}");
        assert!(prompt.contains("Outcome:"), "{prompt}");
        assert!(prompt.contains("Contract used:"), "{prompt}");
        assert!(prompt.contains("## Summary"), "{prompt}");
    }

    #[test]
    fn a_node_prompt_carries_the_ticket_rules_once() {
        let first = node_prompt(
            "node-abc-123",
            "root-9",
            "job-1",
            "orchestrator",
            "Implement the parser.",
            None,
        );
        assert_eq!(first.matches(TICKET_RULES).count(), 1, "{first}");
        let report_at = first.find("## Summary").expect("report format");
        let rules_at = first.find(TICKET_RULES).expect("rules");
        let task_at = first.find("Implement the parser.").expect("task");
        assert!(report_at < rules_at && rules_at < task_at, "{first}");
        let relaunch = node_prompt(
            "node-abc-123",
            "root-9",
            "job-1",
            "orchestrator",
            &first,
            None,
        );
        assert_eq!(relaunch, first);
        assert_eq!(relaunch.matches(TICKET_RULES).count(), 1);
    }

    #[test]
    fn a_leaf_prompt_does_not_name_tree_branch_start_and_says_context_ran_out() {
        let prompt = node_prompt(
            "node-abc-123",
            "root-9",
            "job-1",
            "leaf",
            "Implement it.",
            None,
        );

        assert!(!prompt.contains("tree_branch_start"), "{prompt}");
        assert!(!prompt.contains("exceeded the leaf budget"), "{prompt}");
        assert!(prompt.contains("your context ran out"), "{prompt}");
        assert!(prompt.contains("node_close"), "{prompt}");
        assert!(prompt.contains("Implement it."), "{prompt}");
        let relaunch = node_prompt("node-abc-123", "root-9", "job-1", "leaf", &prompt, None);
        assert_eq!(relaunch, prompt);
    }

    #[test]
    fn every_node_prompt_carries_the_autonomy_block_and_the_spec_line() {
        for kind in ["leaf", "orchestrator"] {
            let with = node_prompt_with_spec(
                "node-abc-123",
                "root-9",
                "job-1",
                kind,
                "Task.",
                None,
                Some("specs/x.md"),
            );
            assert!(
                with.contains(super::super::autonomy_rules::AUTONOMY_RULES),
                "{with}"
            );
            assert!(with.contains("Spec: specs/x.md"), "{with}");
            assert!(with.contains("waits-for: <sibling-branch>"), "{with}");
            assert!(!with.contains("exceeded the leaf budget"), "{with}");
            let without = node_prompt("node-abc-123", "root-9", "job-1", kind, "Task.", None);
            assert!(without.contains("Spec: none"), "{without}");
            assert!(without.ends_with("Task."), "{without}");
        }
    }

    #[test]
    fn node_prompt_stays_idempotent_with_the_new_block() {
        let block = crate::phase_prompt::role_instructions("leaf").expect("leaf block");
        let once = node_prompt("node-abc-123", "root-9", "job-1", "leaf", "Task.", None);
        let twice = node_prompt("node-abc-123", "root-9", "job-1", "leaf", &once, None);
        assert_eq!(once, twice);
        assert_eq!(once.matches(&block).count(), 1, "{once}");
        assert!(once.starts_with(HEADLESS_PREAMBLE), "{once}");
        let block_at = once.find(&block).expect("block");
        assert!(block_at < once.rfind("Task.").expect("task"), "{once}");
    }

    #[test]
    fn every_node_prompt_opens_with_the_headless_preamble() {
        for kind in ["leaf", "orchestrator"] {
            let prompt = node_prompt("node-abc-123", "root-9", "job-1", kind, "Task.", None);
            assert!(prompt.starts_with(HEADLESS_PREAMBLE), "{kind}: {prompt}");
            assert!(prompt.contains("wait_advice"), "{kind}");
            assert_eq!(prompt.matches(HEADLESS_PREAMBLE).count(), 1, "{kind}");
        }
    }

    #[test]
    fn a_resume_continuation_opens_with_the_preamble_once() {
        let once = with_headless_preamble("Continue where you stopped.");
        assert!(once.starts_with(HEADLESS_PREAMBLE), "{once}");
        assert!(once.ends_with("Continue where you stopped."), "{once}");
        assert_eq!(with_headless_preamble(&once), once);
    }

    #[test]
    fn no_node_prompt_tells_anyone_to_read_the_big_files_or_wait_for_a_ticket() {
        for kind in ["leaf", "orchestrator"] {
            let prompt = node_prompt("node-abc-123", "root-9", "job-1", kind, "Task.", None);
            for bad in [
                "read core/AGENTS.md",
                "Read core/AGENTS.md",
                "read core/MODULE_MAP.md",
                "wait for the ticket",
            ] {
                assert!(!prompt.contains(bad), "{kind}: {bad}");
            }
            assert!(prompt.contains("never read it whole"), "{kind}");
            assert!(
                prompt.contains("never open core/AGENTS.md")
                    || prompt.contains("Never open core/AGENTS.md"),
                "{kind}"
            );
        }
        let leaf = node_prompt("node-abc-123", "root-9", "job-1", "leaf", "Task.", None);
        assert!(leaf.contains("MODULE_MAP_SUMMARY.md"), "{leaf}");
        assert!(leaf.contains("record it under `## Decisions`"), "{leaf}");
        let orchestrator = node_prompt("n", "r", "j", "orchestrator", "Task.", None);
        assert!(
            orchestrator.contains("One controller per node"),
            "{orchestrator}"
        );
    }

    #[test]
    fn agents_block_quotes_the_real_headless_preamble_opening() {
        let block = include_str!("../../assets/nucleos-dev/agents-block.md");
        let opening = HEADLESS_PREAMBLE
            .split(':')
            .next()
            .expect("preamble has an opening");
        assert!(opening.starts_with("You are a headless node of a tree"));
        assert!(
            block.contains(opening),
            "agents-block.md must quote {opening:?}"
        );
    }

    #[test]
    fn agents_block_scopes_the_resume_ban_to_the_interactive_resume() {
        let block = include_str!("../../assets/nucleos-dev/agents-block.md");
        assert!(block.contains("never run the interactive `claude --resume`"));
        assert!(block.contains("trust dialog"));
        assert!(block.contains("`-p --resume <session_id>`"));
        assert!(block.contains("50% of the leaf budget"));
    }

    #[test]
    fn the_ticket_rules_never_wait_and_close_blocked_naming_the_ticket() {
        assert!(
            TICKET_RULES.contains("do not wait in-run"),
            "{TICKET_RULES}"
        );
        assert!(TICKET_RULES.contains("`waits-for:`"), "{TICKET_RULES}");
        assert!(TICKET_RULES.contains("later line"), "{TICKET_RULES}");
        assert!(TICKET_RULES.contains("`blocked`"), "{TICKET_RULES}");
        assert!(TICKET_RULES.contains("ticket key"), "{TICKET_RULES}");
        assert!(!TICKET_RULES.contains("wait for the ticket-closed"));
    }

    #[test]
    fn a_leaf_prompt_carries_the_budget_rules_the_cargo_rule_and_red_expected() {
        let prompt = node_prompt("node-abc-123", "root-9", "job-1", "leaf", "Task.", None);
        assert!(
            prompt.contains("read only core/MODULE_MAP_SUMMARY.md"),
            "{prompt}"
        );
        assert!(prompt.contains("core/MODULE_MAP.md"), "{prompt}");
        assert!(
            prompt.contains(
                "Never open core/AGENTS.md, .nucleos/workflow/workflow.md or dispatch.md"
            ),
            "{prompt}"
        );
        assert!(prompt.contains(FORMAT_RULES), "{prompt}");
        assert!(
            prompt.contains("When you touched Go files, run `gofmt -l <dir>`"),
            "{prompt}"
        );
        assert!(prompt.contains("red_expected: [<test names>]"), "{prompt}");
        assert!(prompt.contains("Done = every deliverable"), "{prompt}");
        assert!(prompt.contains("`recorded: true`, stop"), "{prompt}");
        assert!(prompt.contains("Decisions affecting siblings:"), "{prompt}");
    }

    #[test]
    fn an_orchestrator_prompt_reads_only_one_section_of_dispatch() {
        let prompt = node_prompt(
            "node-abc-123",
            "root-9",
            "job-1",
            "orchestrator",
            "Task.",
            None,
        );
        assert!(
            prompt.contains("\"One controller per node\" section"),
            "{prompt}"
        );
        assert!(prompt.contains("core/MODULE_MAP.md"), "{prompt}");
        assert!(!prompt.contains("red_expected"), "{prompt}");
    }

    #[test]
    fn the_rules_name_only_tools_that_exist() {
        let mut seen = 0;
        for part in TICKET_RULES.split("mcp__nucleos__").skip(1) {
            let name: String = part
                .chars()
                .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
                .collect();
            assert!(
                crate::mcp_tools::TASK_TOOL_NAMES.contains(&name.as_str()),
                "unknown tool {name}"
            );
            seen += 1;
        }
        assert!(seen >= 1);
    }
}
