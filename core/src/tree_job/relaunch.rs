//! Starting a node's agent again: what each `launch` was asked to start (`tree_launches`), and the
//! recovery that reads it back after a boot (`relaunch_resumed`) or an answered decision
//! (`answer_and_relaunch`).
//!
//! Every relaunch runs under a key, so a second call with the same key starts nothing new. The
//! public names are re-exported by `open`, which is where callers import them from.

use std::collections::{HashMap, HashSet};

use serde_json::Value;
use sqlx::SqlitePool;

use super::decisions::{self, DecisionError};
use super::engine::branch_node_may_close;
use super::open::now;
use super::prompt_builder::{Body, LaunchKind, PromptCtx, Role, build_node_prompt};
use super::store::{self, TreeJob};
use crate::execution::concurrency::LIVE_RUN_STATUSES;
use crate::state::AppState;
use crate::tree_cost::budget::{self, Permit};

const PARKED: &str = "parked";
/// The feed kind of a node that needed a relaunch and did not get one.
const RELAUNCH_SKIPPED_KIND: &str = "work_tree_relaunch_skipped";

// ----- stored launches -----

/// What a `launch` was asked to start, as `create_run_inner` was given it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredLaunch {
    pub node_id: String,
    pub key: String,
    pub prompt: String,
    pub project_id: Option<String>,
    pub cwd: Option<String>,
    pub mode: String,
}

type LaunchRow = (
    String,
    String,
    String,
    Option<String>,
    Option<String>,
    String,
);

fn launch_from(row: LaunchRow) -> StoredLaunch {
    let (node_id, key, prompt, project_id, cwd, mode) = row;
    StoredLaunch {
        node_id,
        key,
        prompt,
        project_id,
        cwd,
        mode,
    }
}

const LAUNCH_COLUMNS: &str =
    "SELECT node_id, key, prompt, project_id, cwd, mode FROM tree_launches";

/// Stores a launch. The first write per `(node, key)` stays, as the launch itself runs once per key.
pub async fn save_launch(pool: &SqlitePool, launch: &StoredLaunch) -> Result<(), sqlx::Error> {
    sqlx::query(
        "INSERT INTO tree_launches (node_id, key, prompt, project_id, cwd, mode, created_at)
         VALUES (?, ?, ?, ?, ?, ?, ?)
         ON CONFLICT (node_id, key) DO NOTHING",
    )
    .bind(&launch.node_id)
    .bind(&launch.key)
    .bind(&launch.prompt)
    .bind(&launch.project_id)
    .bind(&launch.cwd)
    .bind(&launch.mode)
    .bind(now())
    .execute(pool)
    .await?;
    Ok(())
}

pub async fn stored_launch(
    pool: &SqlitePool,
    node_id: &str,
    key: &str,
) -> Result<Option<StoredLaunch>, sqlx::Error> {
    let row: Option<LaunchRow> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "{LAUNCH_COLUMNS} WHERE node_id = ? AND key = ?"
    )))
    .bind(node_id)
    .bind(key)
    .fetch_optional(pool)
    .await?;
    Ok(row.map(launch_from))
}

/// The launch written last for `node_id`: `seq` orders the writes, not the key or a clock.
pub async fn latest_launch(
    pool: &SqlitePool,
    node_id: &str,
) -> Result<Option<StoredLaunch>, sqlx::Error> {
    let row: Option<LaunchRow> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "{LAUNCH_COLUMNS} WHERE node_id = ? ORDER BY seq DESC LIMIT 1"
    )))
    .bind(node_id)
    .fetch_optional(pool)
    .await?;
    Ok(row.map(launch_from))
}

/// Key prefixes of the relaunches that carry a one-off suffix (the wrap, died, fix and resume
/// relaunches of `wrap`, `driver` and `relaunch_resumed`), or replay the prompt of one (the
/// transient relaunch of `wrap`, after a run the API refused). Their stored prompts are never a
/// base for a new suffix, or each relaunch would repeat the sentences of the earlier ones.
pub(super) const WRAP_PREFIX: &str = "wrap-";
pub(super) const DIED_PREFIX: &str = "died-";
pub(super) const FIX_PREFIX: &str = "fix-";
pub(super) const RESCUE_PREFIX: &str = "rescue-";
/// The fix run of a red final verify, started on the root node (`final_verify`).
pub(super) const FINAL_FIX_PREFIX: &str = "finalfix-";
pub(super) const TRANSIENT_PREFIX: &str = "transient-";
/// The in-tree resolve-conflict run of a branch whose merge conflicts (`merge_recovery`).
pub(super) const RESOLVE_PREFIX: &str = "resolve-";
/// The relaunch of a run the watchdog ended for want of a sign of life (`wrap`'s `WATCHDOG` chain).
pub(super) const WATCHDOG_PREFIX: &str = "watchdog-";
/// The relaunch after the weekly quota reset (`wrap`); it replays the prompt like the
/// transient one and spends no allowance.
pub(super) const QUOTA_PREFIX: &str = "quota-";
pub(super) const RESUME_PREFIX: &str = "resume-";
/// What every decision about a run a daemon restart cut says, and what [`node_waiting_on`] keys on.
pub(super) const RESTART_MARK: &str = "interrupted by a daemon restart";
/// The relaunch of a node whose run ended with nothing closing it (the watchdog's `settle_dead_run`).
pub(super) const ORPHAN_DEAD_PREFIX: &str = "orphan-dead-";
/// The relaunch of a run an owner's project pause cut (`pause`): it continues the cut session.
pub(super) const PAUSE_PREFIX: &str = "pause-";
const SUFFIXED_KEY_PREFIXES: [&str; 11] = [
    PAUSE_PREFIX,
    QUOTA_PREFIX,
    WRAP_PREFIX,
    DIED_PREFIX,
    FIX_PREFIX,
    RESCUE_PREFIX,
    FINAL_FIX_PREFIX,
    TRANSIENT_PREFIX,
    RESOLVE_PREFIX,
    WATCHDOG_PREFIX,
    RESUME_PREFIX,
];
/// Key prefix of the relaunch an owner's answer starts (`relaunch_after_answer`).
pub(super) const DECISION_PREFIX: &str = "decision-";

/// The launch a suffix is appended to: the latest one that is not itself a suffixed relaunch, i.e.
/// the original prompt, or the last answer relaunch (whose prompt carries the owner's answers, which
/// must survive a later wrap or fix). Falls back to the latest launch when every one is suffixed.
pub(super) async fn base_launch(
    pool: &SqlitePool,
    node_id: &str,
) -> Result<Option<StoredLaunch>, sqlx::Error> {
    let rows: Vec<LaunchRow> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "{LAUNCH_COLUMNS} WHERE node_id = ? ORDER BY seq DESC"
    )))
    .bind(node_id)
    .fetch_all(pool)
    .await?;
    let mut launches: Vec<StoredLaunch> = rows.into_iter().map(launch_from).collect();
    let base = launches.iter().position(|launch| {
        !SUFFIXED_KEY_PREFIXES
            .iter()
            .any(|prefix| launch.key.starts_with(prefix))
    });
    Ok(match base {
        Some(index) => Some(launches.swap_remove(index)),
        None if launches.is_empty() => None,
        None => Some(launches.swap_remove(0)),
    })
}

// ----- relaunch -----

/// What one relaunch pass did.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Relaunched {
    /// `(node id, run id)` of every node whose agent was started (or found started) by the pass.
    pub started: Vec<(String, i64)>,
    /// `(node id, reason)` of every node that needed a relaunch and did not get one.
    pub skipped: Vec<(String, String)>,
}

async fn note_skipped(pool: &SqlitePool, relaunched: &mut Relaunched, node: &str, reason: String) {
    let summary = format!("node {node} was not started again: {reason}");
    tracing::warn!(node, %reason, "relaunch skipped");
    let _ = crate::feed::append(pool, None, RELAUNCH_SKIPPED_KIND, &summary, None, None).await;
    relaunched.skipped.push((node.to_owned(), reason));
}

/// The launch key of the run that succeeds `dead_run` on `node_id`. The first caller's `proposed` wins, atomically; every
/// later caller gets it back, so racing paths share one key and `launch` starts one run.
pub(super) async fn successor_key(
    pool: &SqlitePool,
    node_id: &str,
    dead_run: &str,
    proposed: &str,
) -> Result<String, sqlx::Error> {
    sqlx::query(
        "INSERT INTO tree_transitions (node_id, transition, key, result, created_at)
         VALUES (?, 'successor', ?, ?, ?)
         ON CONFLICT (node_id, transition, key) DO NOTHING",
    )
    .bind(node_id)
    .bind(dead_run)
    .bind(proposed)
    .bind(chrono::Utc::now().to_rfc3339())
    .execute(pool)
    .await?;
    sqlx::query_scalar(
        "SELECT result FROM tree_transitions WHERE node_id = ? AND transition = 'successor' AND key = ?",
    )
    .bind(node_id)
    .bind(dead_run)
    .fetch_one(pool)
    .await
}

pub(super) async fn run_is_live(pool: &SqlitePool, run_id: &str) -> Result<bool, sqlx::Error> {
    let Ok(run_number) = run_id.parse::<i64>() else {
        return Ok(false);
    };
    let status: Option<String> = sqlx::query_scalar("SELECT status FROM runs WHERE id = ?")
        .bind(run_number)
        .fetch_optional(pool)
        .await?;
    Ok(status.is_some_and(|status| LIVE_RUN_STATUSES.contains(&status.as_str())))
}

/// The status of the run row, `None` when the id is not a run or the row is gone.
pub(super) async fn run_status(
    pool: &SqlitePool,
    run_id: &str,
) -> Result<Option<String>, sqlx::Error> {
    let Ok(run_number) = run_id.parse::<i64>() else {
        return Ok(None);
    };
    sqlx::query_scalar("SELECT status FROM runs WHERE id = ?")
        .bind(run_number)
        .fetch_optional(pool)
        .await
}

/// True when the run's row says it ended in a terminal state other than `interrupted`.
async fn run_ended_for_good(pool: &SqlitePool, run_id: &str) -> Result<bool, sqlx::Error> {
    let Ok(run_number) = run_id.parse::<i64>() else {
        return Ok(false);
    };
    let status: Option<String> = sqlx::query_scalar("SELECT status FROM runs WHERE id = ?")
        .bind(run_number)
        .fetch_optional(pool)
        .await?;
    Ok(status.is_some_and(|status| status != "interrupted"))
}

async fn start_again(
    state: &AppState,
    launch: &StoredLaunch,
    key: &str,
    prompt: String,
) -> Result<i64, String> {
    start_again_resuming(state, launch, key, prompt, None).await
}

async fn start_again_resuming(
    state: &AppState,
    launch: &StoredLaunch,
    key: &str,
    prompt: String,
    resume: Option<super::node_run::ResumeFrom>,
) -> Result<i64, String> {
    store::launch_recovering_resuming(
        state,
        &launch.node_id,
        key,
        prompt,
        launch.project_id.clone(),
        launch.cwd.clone(),
        &launch.mode,
        resume,
    )
    .await
    .map_err(super::pause::launch_error)
}

/// What an interrupted node's session is given when it is continued rather than restarted: the
/// session already holds the node packet and everything done so far.
pub(super) const CONTINUE_PROMPT: &str = "The daemon restarted while you were working, which interrupted \
    your run. Your session is continued as it was: carry on from where you stopped, do not start \
    over, and check the worktree for what you already did.";

/// The relaunches that continue the previous run's session when it fits: fix, rescue and
/// wrap. Died, watchdog, transient and quota relaunches follow a failed run and start cold, except
/// a died relaunch of an interrupted run (see [`resumes_interrupted`]).
const CONTINUING_PREFIXES: [&str; 3] = [FIX_PREFIX, RESCUE_PREFIX, WRAP_PREFIX];

/// Whether a suffix-less relaunch under `key` continues an interrupted run: the boot's `resume-`
/// key, and `died-` too, because the sweep's first tick runs alongside the boot relaunch and the one
/// that wins names the key. [`resumable_session`] still starts a failed run cold.
fn resumes_interrupted(key: &str) -> bool {
    key.starts_with(RESUME_PREFIX)
        || key.starts_with(DIED_PREFIX)
        || key.starts_with(ORPHAN_DEAD_PREFIX)
        || key.starts_with(PAUSE_PREFIX)
}

/// What a continued fix, rescue or wrap session is told before the relaunch's own sentence.
pub(super) const SESSION_KEPT_PROMPT: &str = "Your session is continued as it was: the node packet and \
    everything you did are already in it, so do not start over.";

/// Whether a transcript of `fill` tokens is small enough to continue: strictly below half of the
/// leaf budget, so the continued session keeps room to finish. The rest restarts cold.
pub(crate) fn fits_for_resume(fill: i64, leaf_budget: i64) -> bool {
    fill > 0 && fill * 2 < leaf_budget
}

/// A relaunch prompt composed by the prompt builder: a stored prompt plus what is new to say.
fn composed(kind: LaunchKind, body: Body<'_>) -> String {
    build_node_prompt(PromptCtx::new(Role::Unknown, kind, body)).text
}

/// The session a relaunch under `key` continues, with what it is told; `None` starts it cold.
///
/// The relaunch of an interrupted node (`resume-` or `died-<dead run>`, no suffix) continues its
/// session, and so do the fix, rescue and wrap relaunches of a run that finished or was
/// interrupted: the session already holds the node packet, so it is given only the relaunch's own
/// sentence. Both need the transcript below half the leaf budget, so a run that died at its context
/// ceiling (or a failed one) starts cold.
async fn resume_for(
    state: &AppState,
    launch: &StoredLaunch,
    dead_run: &str,
    key: &str,
    prompt_suffix: Option<&str>,
) -> Option<super::node_run::ResumeFrom> {
    match prompt_suffix {
        None if resumes_interrupted(key) => {
            resumable_session(state, launch, dead_run, &["interrupted"])
                .await
                .map(|session| (session, CONTINUE_PROMPT.to_owned()))
        }
        Some(suffix) if CONTINUING_PREFIXES.iter().any(|p| key.starts_with(p)) => {
            resumable_session(state, launch, dead_run, &["interrupted", "completed"])
                .await
                .map(|session| {
                    let prompt = composed(LaunchKind::Relaunch, Body::SessionKept { suffix });
                    (session, prompt)
                })
        }
        _ => None,
    }
}

/// The session to continue for the node whose run `dead_run` was interrupted, or `None` when the
/// node restarts cold: the run did not end `interrupted` (a failed run's session may be the reason
/// it failed), it has no session or no measured fill, it handed over to a successor (a WRAPPED
/// node, whose context was already full), or its transcript is not below half the leaf budget.
async fn resumable_session(
    state: &AppState,
    launch: &StoredLaunch,
    dead_run: &str,
    statuses: &[&str],
) -> Option<String> {
    // Only a launch that `node_run` runs as a tree run has a session to continue.
    if launch.mode != "worktree" || launch.project_id.is_none() || launch.cwd.is_none() {
        return None;
    }
    let run_id = dead_run.parse::<i64>().ok()?;
    // status, session_id, fill, successor_run_id, runner
    type RunRow = (
        String,
        Option<String>,
        Option<i64>,
        Option<i64>,
        Option<String>,
    );
    let row: Option<RunRow> = sqlx::query_as(
        "SELECT status, session_id, COALESCE(context_fill, context_peak), successor_run_id, runner
             FROM runs WHERE id = ?",
    )
    .bind(run_id)
    .fetch_optional(&state.pool)
    .await
    .ok()
    .flatten();
    let (status, session, fill, successor, runner) = row?;
    let session = session.filter(|session| !session.is_empty())?;
    if !statuses.contains(&status.as_str()) || successor.is_some() {
        return None;
    }
    // `claude -p --resume` only understands a session the claude runner wrote: a codex or agy id
    // fails with no cold-start fallback. NULL means "not recorded" (a run that was never routed,
    // which the default claude runner served), so it still resumes. The account is not compared: the
    // relaunch re-picks it at launch, after this decision, and a session id is looked up in whichever
    // account's config dir the new run lands in.
    if !session_resumes_here(runner.as_deref()) {
        return None;
    }
    let limits = crate::node_scope::project_limits(&state.pool, launch.project_id.as_deref()).await;
    fits_for_resume(fill?, limits.leaf_budget).then_some(session)
}

/// Whether a session written by `runner` can be continued by the launch path that serves resumed
/// tree runs: the engine must declare `resume` and the launch path must be able to hold the run to
/// that engine (`node_run::keep_engine`), since an id only the engine that wrote it can read. A run
/// with no recorded runner ran on the default one.
pub(crate) fn session_resumes_here(runner: Option<&str>) -> bool {
    let engine = runner.unwrap_or(crate::engines::CLAUDE);
    crate::engines::adapters::engine_facts::node_resume_supported(engine)
        && crate::agents::capabilities::can_resume(engine)
}

async fn cached_job<'a>(
    pool: &SqlitePool,
    jobs: &'a mut HashMap<String, Option<TreeJob>>,
    id: &str,
) -> Option<&'a TreeJob> {
    if !jobs.contains_key(id) {
        let loaded = store::load(pool, id).await.ok().flatten();
        jobs.insert(id.to_owned(), loaded);
    }
    jobs.get(id).and_then(Option::as_ref)
}

/// Whether the branch behind `node_id` is parked: only an answer starts such a node again.
async fn branch_is_parked(
    pool: &SqlitePool,
    jobs: &mut HashMap<String, Option<TreeJob>>,
    node_id: &str,
) -> bool {
    let linked: Result<Option<Option<String>>, _> =
        sqlx::query_scalar("SELECT tree_job_id FROM work_nodes WHERE id = ?")
            .bind(node_id)
            .fetch_optional(pool)
            .await;
    let Ok(Some(Some(job_id))) = linked else {
        return false;
    };
    cached_job(pool, jobs, &job_id).await.is_some_and(|job| {
        job.manifest
            .branches
            .values()
            .any(|branch| branch.node_id.as_deref() == Some(node_id) && branch.state == PARKED)
    })
}

/// The error a paid start returns when the tree budget could not be read: nothing started and
/// nothing is parked, so the caller waits for a later tick. It reads as a "try later" refusal
/// (see `rescue::is_exec_refusal`).
pub(super) const BUDGET_UNREADABLE: &str =
    "try later: the tree budget could not be read, so no paid run was started";

/// What the tree budget says about an automatic relaunch of a node.
#[derive(Debug, PartialEq)]
pub(super) enum BudgetGate {
    /// Permitted, or the node has no tree row.
    Open,
    /// A real limit, with the reason it gave.
    Refused(String),
    /// The budget could not be read: no limit, so nothing to park on, but nothing to spend either.
    /// The caller leaves the node alone and the next tick asks again.
    Unreadable,
}

/// What the tree budget says about an automatic relaunch of `node_id`, keeping a database error
/// apart from "permitted". The owner's answer relaunch does not ask: the owner decided.
pub(super) async fn budget_gate(pool: &SqlitePool, node_id: &str) -> BudgetGate {
    let root: Result<Option<String>, _> =
        sqlx::query_scalar("SELECT root_id FROM work_nodes WHERE id = ?")
            .bind(node_id)
            .fetch_optional(pool)
            .await;
    let root = match root {
        Ok(Some(root)) => root,
        // No tree row: no budget to apply.
        Ok(None) => return BudgetGate::Open,
        // A read that failed is not "no row": the budget is unknown, not open.
        Err(_) => return BudgetGate::Unreadable,
    };
    match budget::permits_next_node(pool, &root).await {
        Permit::Yes => BudgetGate::Open,
        Permit::Retry { .. } => BudgetGate::Unreadable,
        Permit::No { reason } => BudgetGate::Refused(reason),
    }
}

/// The question asked when the budget stopped an automatic relaunch of `node_id`.
pub(super) fn refusal_question(node_id: &str, reason: &str) -> String {
    format!(
        "Node {node_id} was not started again: the tree budget does not permit it ({reason}). \
         Raise the budget, or say how the node should go on."
    )
}

/// The pause after each start of [`relaunch_resumed`], so a boot with many unfinished trees
/// trickles its agents out instead of creating every run at once.
const START_PAUSE: std::time::Duration = std::time::Duration::from_millis(500);

/// Starts again the agents that boot recovery left without a run, once per pass:
///
/// - every launch whose empty reservation `resume_all` cleared, from its stored prompt and under
///   its own key (a launch that was never stored, or whose branch is parked, is skipped);
/// - every running node of a branch of an unfinished job that `reconcile_running` spared and whose
///   run is no longer live, from its latest launch, under the key `resume-<dead run id>`.
///
/// A failure of one node goes in `skipped` and the feed and stops no other. Call it once per boot
/// where an `AppState` exists. A second pass over the same `Resumed` starts nothing new while the
/// runs of the first are live: the keys replay, and a spared node with a live run is left alone. A
/// run that died between two passes is a new dead run with a new key, and gets a second start.
pub async fn relaunch_resumed(state: &AppState, resumed: &store::Resumed) -> Relaunched {
    let pool = &state.pool;
    let mut relaunched = Relaunched::default();
    let mut jobs: HashMap<String, Option<TreeJob>> = HashMap::new();
    let mut handled: HashSet<String> = HashSet::new();

    for (node, key) in &resumed.cleared_launches {
        if branch_is_parked(pool, &mut jobs, node).await {
            relaunched.skipped.push((
                node.clone(),
                "its branch is parked; only an answer starts it".to_owned(),
            ));
            continue;
        }
        if let Some(reason) = super::boot_counter::gate(pool, node, key).await {
            note_skipped(pool, &mut relaunched, node, reason).await;
            continue;
        }
        match stored_launch(pool, node, key).await {
            Ok(Some(launch)) => {
                match start_again(state, &launch, key, launch.prompt.clone()).await {
                    Ok(run_id) => {
                        handled.insert(node.clone());
                        relaunched.started.push((node.clone(), run_id));
                        tokio::time::sleep(START_PAUSE).await;
                    }
                    Err(reason) => note_skipped(pool, &mut relaunched, node, reason).await,
                }
            }
            Ok(None) => {
                let reason = format!("no prompt was stored for launch {key}");
                note_skipped(pool, &mut relaunched, node, reason).await;
            }
            Err(error) => note_skipped(pool, &mut relaunched, node, error.to_string()).await,
        }
    }

    for job_id in &resumed.jobs {
        let nodes: Vec<String> = match cached_job(pool, &mut jobs, job_id).await {
            Some(job) => job
                .manifest
                .branches
                .values()
                .filter(|branch| branch.state != PARKED && !branch_node_may_close(branch))
                .filter_map(|branch| branch.node_id.clone())
                .collect(),
            None => continue,
        };
        for node in nodes {
            if handled.contains(&node) || resumed.failed_nodes.contains(&node) {
                continue;
            }
            let row: Result<Option<(String, Option<String>)>, _> =
                sqlx::query_as("SELECT status, run_id FROM work_nodes WHERE id = ?")
                    .bind(&node)
                    .fetch_optional(pool)
                    .await;
            let Ok(Some((status, Some(run_id)))) = row else {
                continue;
            };
            if status != "running" || run_is_live(pool, &run_id).await.unwrap_or(true) {
                continue;
            }
            // A run that ended on its own (completed, failed, cancelled) is not in flight: only
            // one the restart cut short (`interrupted`) is started again.
            if run_ended_for_good(pool, &run_id).await.unwrap_or(true) {
                continue;
            }
            match budget_gate(pool, &node).await {
                BudgetGate::Open => {}
                BudgetGate::Refused(reason) => {
                    // The boot does not spend past the tree's limit: the owner is asked once.
                    let question = refusal_question(&node, &reason);
                    if let Err(error) = decisions::park_or_ask(pool, job_id, &node, &question).await
                    {
                        tracing::warn!(%node, %error, "could not park a node over the tree budget");
                    }
                    note_skipped(pool, &mut relaunched, &node, reason).await;
                    continue;
                }
                // Unknown is not permitted: nothing is spent and nothing is parked; a later pass
                // (or the watchdog) asks again.
                BudgetGate::Unreadable => {
                    note_skipped(pool, &mut relaunched, &node, BUDGET_UNREADABLE.to_owned()).await;
                    continue;
                }
            }
            let proposed = format!("{RESUME_PREFIX}{run_id}");
            // The sweep may have claimed this dead run first: its key is then ours too.
            let key = match successor_key(pool, &node, &run_id, &proposed).await {
                Ok(key) => key,
                Err(error) => {
                    note_skipped(pool, &mut relaunched, &node, error.to_string()).await;
                    continue;
                }
            };
            if let Some(reason) = super::boot_counter::gate(pool, &node, &key).await {
                note_skipped(pool, &mut relaunched, &node, reason).await;
                continue;
            }
            match relaunch_node(state, &node, &run_id, &key, None).await {
                Ok(new_run) => {
                    handled.insert(node.clone());
                    relaunched.started.push((node, new_run));
                    tokio::time::sleep(START_PAUSE).await;
                }
                Err(reason) => note_skipped(pool, &mut relaunched, &node, reason).await,
            }
        }
    }
    relaunched
}

/// Starts `node_id` again under `key`, with the stored project, cwd and mode. Without a suffix the
/// prompt is the latest stored launch's, unchanged. With one it is the node's base launch (see
/// [`base_launch`]) plus `prompt_suffix`, so suffixes of earlier relaunches are not repeated.
/// `dead_run` only names the run that ended, for the error when no launch was ever stored. The key
/// replays, so a second call with the same key starts nothing new.
pub(super) async fn relaunch_node(
    state: &AppState,
    node_id: &str,
    dead_run: &str,
    key: &str,
    prompt_suffix: Option<&str>,
) -> Result<i64, String> {
    // A fix or rescue follows work that came back red, so the run it follows failed on its model
    // and this one escalates above it. Other keys (died, watchdog, quota) are not model failures.
    if (key.starts_with(FIX_PREFIX) || key.starts_with(RESCUE_PREFIX))
        && let Ok(run_id) = dead_run.parse::<i64>()
    {
        crate::models::route_advice::record_failure(&state.pool, run_id).await;
    }
    let found = match prompt_suffix {
        Some(_) => base_launch(&state.pool, node_id).await,
        None => latest_launch(&state.pool, node_id).await,
    };
    match found {
        Ok(Some(launch)) => {
            let prompt = match prompt_suffix {
                Some(suffix) => composed(
                    LaunchKind::Relaunch,
                    Body::Appended {
                        stored: &launch.prompt,
                        suffix,
                    },
                ),
                None => launch.prompt.clone(),
            };
            let resume = resume_for(state, &launch, dead_run, key, prompt_suffix).await;
            start_again_resuming(state, &launch, key, prompt, resume).await
        }
        Ok(None) => Err(format!("run {dead_run} is gone and no launch was stored")),
        Err(error) => Err(error.to_string()),
    }
}

// ----- revive an orphaned working branch -----

/// The branch states in which an agent is expected to be running, so a node with none is orphaned.
const REVIVABLE_STATES: [&str; 2] = ["fixing", "building"];

/// Why [`revive_orphan`] started nothing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum ReviveError {
    /// The node or its tree job does not exist, or the node tops no branch.
    NotFound(String),
    /// The branch is not in a state that may be revived, or its node still has a live run.
    Refused(String),
    /// Reading or starting failed.
    Failed(String),
}

impl std::fmt::Display for ReviveError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let (Self::NotFound(text) | Self::Refused(text) | Self::Failed(text)) = self;
        f.write_str(text)
    }
}

/// Starts again the agent of a branch that is working (`fixing` or `building`) but whose node has
/// no live run, by the path the driver uses: the node's base launch (the node packet, with its
/// worktree cwd, mode and project) plus the owner's optional `owner_prompt`, under `key`. A
/// dropped, parked, done or any other branch is refused and creates no run. The key replays: a
/// second call with the same key returns the first run, even once that run is live.
pub(super) async fn revive_orphan(
    state: &AppState,
    job_id: &str,
    node_id: &str,
    key: &str,
    owner_prompt: Option<&str>,
) -> Result<i64, ReviveError> {
    let pool = &state.pool;
    let failed = |error: sqlx::Error| ReviveError::Failed(error.to_string());
    let job = store::load(pool, job_id)
        .await
        .map_err(|error| ReviveError::Failed(error.to_string()))?
        .ok_or_else(|| ReviveError::NotFound(format!("tree job {job_id} not found")))?;
    let branch = job
        .manifest
        .branches
        .values()
        .find(|branch| branch.node_id.as_deref() == Some(node_id))
        .ok_or_else(|| {
            ReviveError::NotFound(format!(
                "node {node_id} tops no branch of tree job {job_id}"
            ))
        })?;
    if !REVIVABLE_STATES.contains(&branch.state.as_str()) {
        return Err(ReviveError::Refused(format!(
            "branch {} is {}; only a fixing or building branch is started again",
            branch.name, branch.state
        )));
    }

    let replayed: Option<Option<String>> = sqlx::query_scalar(
        "SELECT result FROM tree_transitions WHERE node_id = ? AND transition = ? AND key = ?",
    )
    .bind(node_id)
    .bind(super::node_run::LAUNCH)
    .bind(key)
    .fetch_optional(pool)
    .await
    .map_err(failed)?;
    let replay = replayed.flatten().is_some_and(|result| !result.is_empty());
    if !replay {
        let run: Option<Option<String>> =
            sqlx::query_scalar("SELECT run_id FROM work_nodes WHERE id = ?")
                .bind(node_id)
                .fetch_optional(pool)
                .await
                .map_err(failed)?;
        if let Some(run_id) = run.flatten()
            && run_is_live(pool, &run_id).await.map_err(failed)?
        {
            return Err(ReviveError::Refused(format!(
                "node {node_id} still has a live run ({run_id})"
            )));
        }
    }

    let launch = base_launch(pool, node_id)
        .await
        .map_err(failed)?
        .ok_or_else(|| ReviveError::Failed("no launch was stored to start it from".to_owned()))?;
    let prompt = match owner_prompt.map(str::trim).filter(|text| !text.is_empty()) {
        Some(text) => composed(
            LaunchKind::Relaunch,
            Body::OwnerSays {
                stored: &launch.prompt,
                text,
            },
        ),
        None => launch.prompt.clone(),
    };
    start_again(state, &launch, key, prompt)
        .await
        .map_err(ReviveError::Failed)
}

// ----- answer and relaunch -----

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Answered {
    pub decision: decisions::Decision,
    /// The run started for the node of the resumed branch, if one was.
    pub relaunched: Option<i64>,
    /// The paths the answer added to the branch's fence, when the decision was a fence refusal
    /// (`Some(vec![])` when it widened nothing); `None` for every other decision.
    pub widened: Option<Vec<String>>,
    /// The branches parked at the time that the answer to a stall question put back to work;
    /// empty for every other decision.
    pub resumed_branches: Vec<String>,
    /// The branches whose resume was kept but deferred because the live-branch cap is full: the
    /// answer is stored and the sweep (`admit_queued`) starts them once a slot frees.
    pub queued_branches: Vec<String>,
}

/// Whether this open decision is the one a path-fence refusal parked a branch on, read before
/// `answer` moves it (the refusal record is cleared once the branch resumes).
async fn is_fence_refusal(pool: &SqlitePool, decision_id: &str) -> bool {
    let Some(decision) = sqlx::query_as::<_, decisions::Decision>(sqlx::AssertSqlSafe(format!(
        "{DECISION_COLUMNS} WHERE id = ?"
    )))
    .bind(decision_id)
    .fetch_optional(pool)
    .await
    .ok()
    .flatten() else {
        return false;
    };
    let Some(tree_id) = decision.tree_id else {
        return false;
    };
    let Some(job) = store::load(pool, &tree_id).await.ok().flatten() else {
        return false;
    };
    job.manifest.branches.values().any(|branch| {
        branch.state == PARKED
            && branch.extra.contains_key(super::path_fence::REFUSAL)
            && branch
                .park
                .as_ref()
                .and_then(|record| record.get("decision_id"))
                .and_then(Value::as_str)
                == Some(decision_id)
    })
}

const DECISION_COLUMNS: &str =
    "SELECT id, tree_id, node_id, question, answer, origin, at, status FROM decisions";

/// The node of the branch that waits on this still-open decision, read before `answer` moves it:
/// `answer` returns only the decision, and afterwards the park record is gone.
async fn node_waiting_on(pool: &SqlitePool, decision_id: &str) -> Option<String> {
    let decision: decisions::Decision = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "{DECISION_COLUMNS} WHERE id = ?"
    )))
    .bind(decision_id)
    .fetch_optional(pool)
    .await
    .ok()
    .flatten()?;
    let (tree_id, node_id) = (decision.tree_id?, decision.node_id?);
    let job = store::load(pool, &tree_id).await.ok().flatten()?;
    // A root without a branch waits on the decision its `root_park` record names.
    // A root whose branch ended (dropped/merged/done) was asked only so the land cap could reset:
    // its answer must not start that root again.
    let root_ended = job.manifest.branches.values().any(|branch| {
        branch.node_id.as_deref() == Some(node_id.as_str())
            && matches!(branch.state.as_str(), "merged" | "dropped" | "done")
    });
    let root_waits = job.root_node_id == node_id
        && !root_ended
        && job
            .manifest
            .extra
            .get(decisions::ROOT_PARK_KEY)
            .and_then(|record| record.get("decision_id"))
            .and_then(Value::as_str)
            == Some(decision_id);
    if root_waits {
        return Some(node_id);
    }
    let waits = job.manifest.branches.values().any(|branch| {
        branch.node_id.as_deref() == Some(node_id.as_str())
            && branch.state == PARKED
            && branch
                .park
                .as_ref()
                .and_then(|record| record.get("decision_id"))
                .and_then(Value::as_str)
                == Some(decision_id)
    });
    if waits {
        return Some(node_id);
    }
    // A restart decision whose park is gone (healed, or the branch moved on) must not strand the
    // node: it is still `running` with a dead run, so the answer starts it again.
    restart_orphan_waits(pool, &job, &decision.question, &node_id)
        .await
        .then_some(node_id)
}

/// Whether `question` is a restart decision (see [`RESTART_MARK`]) about `node_id`, a still
/// `running` node of an unfinished job whose branch, if any, has not ended and is not parked on
/// another decision.
async fn restart_orphan_waits(
    pool: &SqlitePool,
    job: &store::TreeJob,
    question: &str,
    node_id: &str,
) -> bool {
    if !question.contains(RESTART_MARK) || job.state == super::model::JOB_TERMINAL_STATE {
        return false;
    }
    let branch_blocks = job.manifest.branches.values().any(|branch| {
        branch.node_id.as_deref() == Some(node_id)
            && (branch.state == PARKED
                || matches!(branch.state.as_str(), "merged" | "dropped" | "done"))
    });
    if branch_blocks {
        return false;
    }
    let status: Option<String> =
        sqlx::query_scalar("SELECT status FROM work_nodes WHERE id = ? AND tree_job_id = ?")
            .bind(node_id)
            .bind(&job.id)
            .fetch_optional(pool)
            .await
            .ok()
            .flatten();
    status.as_deref() == Some("running")
}

/// Answers a decision and, when that put a parked branch back to work and its node has no live
/// run, starts the node's agent again from its latest stored launch plus the answer, under the key
/// `decision-<id>`. The answer is kept whatever the relaunch does; a relaunch that cannot happen
/// is a feed line, not an error. Every entry point that answers a decision calls this.
pub async fn answer_and_relaunch(
    state: &AppState,
    decision_id: &str,
    text: &str,
    origin: &str,
) -> Result<Answered, DecisionError> {
    answer_and_relaunch_widening(state, decision_id, text, origin, None).await
}

/// [`answer_and_relaunch`] for an answer that may also widen the paths of a fence-parked branch
/// (`widen_paths` on the HTTP body, or a text starting with `widen`). A widening answer does not
/// relaunch the node: the branch goes back to `green` and the driver retries the merge.
///
/// A stall question (see `stalled`) is asked on the root but names parked branches: its answer also
/// resumes each of them (`resumed_branches`), and `relaunched` falls back to the first run started.
pub async fn answer_and_relaunch_widening(
    state: &AppState,
    decision_id: &str,
    text: &str,
    origin: &str,
    widen: Option<&[String]>,
) -> Result<Answered, DecisionError> {
    let mut answered = answer_and_relaunch_inner(state, decision_id, text, origin, widen).await?;
    if super::stalled::is_stall_question(&answered.decision.question) {
        let resumed =
            super::stall_resume::resume_parked_branches(state, &answered.decision, text, origin)
                .await;
        if answered.relaunched.is_none() {
            answered.relaunched = resumed.runs.first().copied();
        }
        answered.resumed_branches = resumed.names;
        answered.queued_branches = resumed.queued;
    }
    Ok(answered)
}

/// Answers one decision and starts the node that waited on it; see [`answer_and_relaunch_widening`].
pub(super) async fn answer_and_relaunch_inner(
    state: &AppState,
    decision_id: &str,
    text: &str,
    origin: &str,
    widen: Option<&[String]>,
) -> Result<Answered, DecisionError> {
    let pool = &state.pool;
    let waiting = node_waiting_on(pool, decision_id).await;
    let fenced = is_fence_refusal(pool, decision_id).await;
    let without_after = super::after::wants_launch_without(state, decision_id, text).await;
    let (decision, widened) =
        decisions::record_answer(pool, decision_id, text, origin, widen, true).await?;
    if widened.is_some() {
        return Ok(Answered {
            decision,
            relaunched: None,
            widened,
            resumed_branches: Vec::new(),
            queued_branches: Vec::new(),
        });
    }
    // A waiting root has no stored launch to start again: `after` starts it afresh.
    if let Some(job_id) = without_after {
        let relaunched = super::after::launch_without(state, &job_id).await;
        return Ok(Answered {
            decision,
            relaunched,
            widened: None,
            resumed_branches: Vec::new(),
            queued_branches: Vec::new(),
        });
    }
    // A decision about a final report nothing acted on: the node has reported, so the answer acts
    // on that report (its gate, its close) instead of starting the agent to report again.
    if super::final_report_answer::act_on_standing_report(state, &decision).await {
        return Ok(Answered {
            decision,
            relaunched: None,
            widened: None,
            resumed_branches: Vec::new(),
            queued_branches: Vec::new(),
        });
    }
    // A fence refusal answered without widening: say so, rather than leave the next refusal to
    // reopen the same decision.
    let widened = fenced.then(Vec::new);
    let Some(node) = waiting else {
        return Ok(Answered {
            decision,
            relaunched: None,
            widened,
            resumed_branches: Vec::new(),
            queued_branches: Vec::new(),
        });
    };
    // With no slot free the branch stays parked and the sweep starts it (`resume_queue`).
    let queued = super::resume_queue::queued_branch(pool, &decision, &node).await;
    let relaunched = if queued.is_some() {
        None
    } else {
        let run = relaunch_after_answer(state, &decision, &node, text).await;
        if let Some(job_id) = decision.tree_id.as_deref() {
            super::resume_queue::release(pool, job_id, &node).await;
        }
        run
    };
    Ok(Answered {
        decision,
        relaunched,
        widened,
        resumed_branches: Vec::new(),
        queued_branches: queued.into_iter().collect(),
    })
}

/// Whether starting `node` again would start an agent: it has a stored launch and no live run.
pub(super) async fn needs_agent(pool: &SqlitePool, node: &str) -> bool {
    let run: Result<Option<Option<String>>, _> =
        sqlx::query_scalar("SELECT run_id FROM work_nodes WHERE id = ?")
            .bind(node)
            .fetch_optional(pool)
            .await;
    if let Ok(Some(Some(run_id))) = run
        && matches!(run_is_live(pool, &run_id).await, Ok(true))
    {
        return false;
    }
    !matches!(base_launch(pool, node).await, Ok(None))
}

pub(super) async fn relaunch_after_answer(
    state: &AppState,
    decision: &decisions::Decision,
    node: &str,
    text: &str,
) -> Option<i64> {
    let pool = &state.pool;
    let mut skipped = Relaunched::default();
    let run: Result<Option<Option<String>>, _> =
        sqlx::query_scalar("SELECT run_id FROM work_nodes WHERE id = ?")
            .bind(node)
            .fetch_optional(pool)
            .await;
    match run {
        Ok(Some(Some(run_id))) => match run_is_live(pool, &run_id).await {
            Ok(false) => {}
            Ok(true) => return None,
            Err(error) => {
                note_skipped(pool, &mut skipped, node, error.to_string()).await;
                return None;
            }
        },
        Ok(_) => {}
        Err(error) => {
            note_skipped(pool, &mut skipped, node, error.to_string()).await;
            return None;
        }
    }
    // A node that already reported `done` is finished: resuming its branch hands it to the driver's
    // gate, not to a new run (the same refusal as `wrap`'s dead-run-without-report case).
    // The exception is a node the driver's ladder relaunched last (fix, final fix or rescue): its
    // `done` is the fix's, and an answered fix-cap park asks for a fresh allowance of runs.
    let ladder_launch: Result<Option<String>, _> = sqlx::query_scalar(
        "SELECT key FROM tree_launches WHERE node_id = ? ORDER BY seq DESC LIMIT 1",
    )
    .bind(node)
    .fetch_optional(pool)
    .await;
    let by_ladder = match ladder_launch {
        Ok(key) => key.is_some_and(|key| {
            [FIX_PREFIX, FINAL_FIX_PREFIX, RESCUE_PREFIX]
                .iter()
                .any(|prefix| key.starts_with(prefix))
        }),
        Err(error) => {
            note_skipped(pool, &mut skipped, node, error.to_string()).await;
            return None;
        }
    };
    if !by_ladder {
        match super::driver::has_standing_done_report(pool, node).await {
            Ok(false) => {}
            Ok(true) => return None,
            Err(error) => {
                note_skipped(pool, &mut skipped, node, error).await;
                return None;
            }
        }
    }
    // The base launch, not the latest: a wrap or fix suffix of an earlier relaunch is not carried
    // into the answer's prompt, while an earlier answer (a `decision-` launch) is.
    let launch = match base_launch(pool, node).await {
        Ok(Some(launch)) => launch,
        Ok(None) => {
            let reason = "no launch was stored to start it from".to_owned();
            note_skipped(pool, &mut skipped, node, reason).await;
            return None;
        }
        Err(error) => {
            note_skipped(pool, &mut skipped, node, error.to_string()).await;
            return None;
        }
    };
    let prompt = composed(
        LaunchKind::DecisionAnswer,
        Body::Answered {
            stored: &launch.prompt,
            question: &decision.question,
            answer: text,
        },
    );
    let key = format!("{DECISION_PREFIX}{}", decision.id);
    match start_again(state, &launch, &key, prompt).await {
        Ok(run_id) => {
            resume_red_as_fixing(pool, node).await;
            Some(run_id)
        }
        Err(reason) => {
            note_skipped(pool, &mut skipped, node, reason).await;
            None
        }
    }
}

/// A branch an answer returned to `red` is now being fixed by the relaunched node: moving it to
/// `fixing` makes the driver gate that node's `done` report instead of judging the old red gate
/// against the fix cap again. Best effort: on failure the branch stays `red`.
async fn resume_red_as_fixing(pool: &SqlitePool, node: &str) {
    let linked: Result<Option<Option<String>>, _> =
        sqlx::query_scalar("SELECT tree_job_id FROM work_nodes WHERE id = ?")
            .bind(node)
            .fetch_optional(pool)
            .await;
    let Ok(Some(Some(job_id))) = linked else {
        return;
    };
    let lock = super::http::job_lock(&job_id);
    let _guard = lock.lock().await;
    let Ok(Some(mut job)) = store::load(pool, &job_id).await else {
        return;
    };
    let Some(branch) = job
        .manifest
        .branches
        .values_mut()
        .find(|branch| branch.node_id.as_deref() == Some(node) && branch.state == "red")
    else {
        return;
    };
    if super::engine::apply_transition(branch, "fixing").is_err() {
        return;
    }
    job.updated_at = now();
    if let Err(error) = store::update(pool, &job).await {
        tracing::warn!(job = %job_id, node, %error, "could not move the answered branch to fixing");
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;
    use crate::tree_job::model::{Branch, Manifest};

    const JOB: &str = "relaunch-job";
    const NODE: &str = "relaunch-node";
    const ROOT: &str = "relaunch-root";
    const CREATED: &str = "2026-10-31T00:00:00+00:00";

    #[tokio::test]
    async fn a_failed_node_read_leaves_the_budget_unreadable_not_open() {
        let pool = crate::testdb::fresh_pool().await;
        assert_eq!(budget_gate(&pool, NODE).await, BudgetGate::Open);

        pool.close().await;

        assert_eq!(budget_gate(&pool, NODE).await, BudgetGate::Unreadable);
    }

    #[tokio::test]
    async fn successor_key_first_proposal_wins() {
        let pool = crate::testdb::fresh_pool().await;

        assert_eq!(
            successor_key(&pool, NODE, "55", "resume-55").await.unwrap(),
            "resume-55"
        );
        assert_eq!(
            successor_key(&pool, NODE, "55", "died-55").await.unwrap(),
            "resume-55"
        );
        assert_eq!(
            successor_key(&pool, NODE, "56", "died-56").await.unwrap(),
            "died-56"
        );
    }

    /// An owner's answer decides, so the tree budget does not stop it. This passes today (the answer
    /// relaunch has no budget check) and is here so that a budget check added to the automatic
    /// relaunches cannot reach `answer_and_relaunch`.
    #[tokio::test]
    async fn an_owners_answer_relaunches_even_past_the_budget() {
        let (state, runner) = crate::execution::runs::testkit::test_state_with_runner(
            Some(Duration::from_secs(60)),
            Duration::from_secs(600),
        )
        .await;
        runner.canned.lock().unwrap().as_mut().unwrap().session_id = None;
        let pool = &state.pool;

        let mut manifest = Manifest::new(JOB, "feat/relaunch", "Answer it", "C:/nowhere", &[]);
        let mut branch = Branch::new("branch", &["core/src/**".to_owned()], "core", None);
        branch.state = "building".to_owned();
        branch.node_id = Some(NODE.to_owned());
        manifest.branches.insert(branch.name.clone(), branch);
        store::save(
            pool,
            &TreeJob {
                id: JOB.to_owned(),
                root_node_id: ROOT.to_owned(),
                project_id: None,
                feature_branch: Some("feat/relaunch".to_owned()),
                goal: "Answer it".to_owned(),
                state: "open".to_owned(),
                manifest,
                contract: None,
                created_at: CREATED.to_owned(),
                updated_at: CREATED.to_owned(),
            },
        )
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO runs (id, prompt, status, created_at) VALUES (71, 'p', 'interrupted', ?)",
        )
        .bind(CREATED)
        .execute(pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO work_nodes (id, root_id, depth, kind, title, goal, status, run_id, \
                                     tree_job_id, created_at, updated_at) \
             VALUES (?, ?, 1, 'orchestrator', 'title', 'goal', 'running', '71', ?, ?, ?)",
        )
        .bind(NODE)
        .bind(ROOT)
        .bind(JOB)
        .bind(CREATED)
        .bind(CREATED)
        .execute(pool)
        .await
        .unwrap();
        save_launch(
            pool,
            &StoredLaunch {
                node_id: NODE.to_owned(),
                key: "initial".to_owned(),
                prompt: "original prompt".to_owned(),
                project_id: None,
                cwd: None,
                mode: "shadow".to_owned(),
            },
        )
        .await
        .unwrap();
        let asked = decisions::park(pool, JOB, NODE, "which way?")
            .await
            .unwrap();
        // The tree spent five dollars of a one dollar limit.
        sqlx::query(
            "INSERT INTO tree_budgets (tree_id, limit_usd, soft_pct, created_at, updated_at) \
             VALUES (?, 1.0, 80.0, ?, ?)",
        )
        .bind(ROOT)
        .bind(CREATED)
        .bind(CREATED)
        .execute(pool)
        .await
        .unwrap();
        sqlx::query("UPDATE runs SET cost_usd = 5.0 WHERE id = 71")
            .execute(pool)
            .await
            .unwrap();

        let answered = answer_and_relaunch(&state, &asked.id, "left", "shell")
            .await
            .unwrap();

        assert!(
            answered.relaunched.is_some(),
            "the owner decided: the node starts again"
        );
        let started: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM tree_transitions \
             WHERE node_id = ? AND transition = 'launch' AND key = ?",
        )
        .bind(NODE)
        .bind(format!("decision-{}", asked.id))
        .fetch_one(pool)
        .await
        .unwrap();
        assert_eq!(started, 1);
    }

    /// A node with a standing `done` report is finished: answering a resume for it launches no run.
    #[tokio::test]
    async fn an_answer_for_a_node_with_a_standing_done_report_launches_no_run() {
        let (state, runner) = crate::execution::runs::testkit::test_state_with_runner(
            Some(Duration::from_secs(60)),
            Duration::from_secs(600),
        )
        .await;
        runner.canned.lock().unwrap().as_mut().unwrap().session_id = None;
        let pool = &state.pool;

        let mut manifest = Manifest::new(JOB, "feat/relaunch", "Answer it", "C:/nowhere", &[]);
        let mut branch = Branch::new("branch", &["core/src/**".to_owned()], "core", None);
        branch.state = "building".to_owned();
        branch.node_id = Some(NODE.to_owned());
        manifest.branches.insert(branch.name.clone(), branch);
        store::save(
            pool,
            &TreeJob {
                id: JOB.to_owned(),
                root_node_id: ROOT.to_owned(),
                project_id: None,
                feature_branch: Some("feat/relaunch".to_owned()),
                goal: "Answer it".to_owned(),
                state: "open".to_owned(),
                manifest,
                contract: None,
                created_at: CREATED.to_owned(),
                updated_at: CREATED.to_owned(),
            },
        )
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO runs (id, prompt, status, created_at) VALUES (71, 'p', 'interrupted', ?)",
        )
        .bind(CREATED)
        .execute(pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO work_nodes (id, root_id, depth, kind, title, goal, status, run_id, \
                                     tree_job_id, created_at, updated_at) \
             VALUES (?, ?, 1, 'orchestrator', 'title', 'goal', 'running', '71', ?, ?, ?)",
        )
        .bind(NODE)
        .bind(ROOT)
        .bind(JOB)
        .bind(CREATED)
        .bind(CREATED)
        .execute(pool)
        .await
        .unwrap();
        save_launch(
            pool,
            &StoredLaunch {
                node_id: NODE.to_owned(),
                key: "initial".to_owned(),
                prompt: "original prompt".to_owned(),
                project_id: None,
                cwd: None,
                mode: "shadow".to_owned(),
            },
        )
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO tree_transitions (node_id, transition, key, result, created_at) \
             VALUES (?, 'report', '71', 'done', ?)",
        )
        .bind(NODE)
        .bind(CREATED)
        .execute(pool)
        .await
        .unwrap();
        let asked = decisions::park(pool, JOB, NODE, "which way?")
            .await
            .unwrap();

        let answered = answer_and_relaunch(&state, &asked.id, "left", "shell")
            .await
            .unwrap();

        assert_eq!(answered.relaunched, None, "a done node starts no run");
        let started: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM tree_transitions WHERE node_id = ? AND transition = 'launch' AND key = ?",
        )
        .bind(NODE)
        .bind(format!("decision-{}", asked.id))
        .fetch_one(pool)
        .await
        .unwrap();
        assert_eq!(started, 0);
    }

    /// A building branch whose `running` node lost its run (72, `interrupted`, $5 spent) to a
    /// restart, with a stored launch: what the boot relaunch starts again.
    async fn seed_interrupted_boot_node(pool: &SqlitePool) {
        let mut manifest = Manifest::new(JOB, "feat/relaunch", "Resume it", "C:/nowhere", &[]);
        let mut branch = Branch::new("branch", &["core/src/**".to_owned()], "core", None);
        branch.state = "building".to_owned();
        branch.node_id = Some(NODE.to_owned());
        manifest.branches.insert(branch.name.clone(), branch);
        store::save(
            pool,
            &TreeJob {
                id: JOB.to_owned(),
                root_node_id: ROOT.to_owned(),
                project_id: None,
                feature_branch: Some("feat/relaunch".to_owned()),
                goal: "Resume it".to_owned(),
                state: "open".to_owned(),
                manifest,
                contract: None,
                created_at: CREATED.to_owned(),
                updated_at: CREATED.to_owned(),
            },
        )
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO runs (id, prompt, status, cost_usd, created_at) \
             VALUES (72, 'p', 'interrupted', 5.0, ?)",
        )
        .bind(CREATED)
        .execute(pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO work_nodes (id, root_id, depth, kind, title, goal, status, run_id, \
                                     tree_job_id, created_at, updated_at) \
             VALUES (?, ?, 1, 'orchestrator', 'title', 'goal', 'running', '72', ?, ?, ?)",
        )
        .bind(NODE)
        .bind(ROOT)
        .bind(JOB)
        .bind(CREATED)
        .bind(CREATED)
        .execute(pool)
        .await
        .unwrap();
        save_launch(
            pool,
            &StoredLaunch {
                node_id: NODE.to_owned(),
                key: "initial".to_owned(),
                prompt: "original prompt".to_owned(),
                project_id: None,
                cwd: None,
                mode: "shadow".to_owned(),
            },
        )
        .await
        .unwrap();
    }

    /// The boot relaunch is automatic, so the tree budget stops it: the node keeps its dead run and
    /// the owner is asked, once.
    #[tokio::test]
    async fn a_resumed_node_at_boot_is_not_relaunched_past_the_budget() {
        let (state, _runner) = crate::execution::runs::testkit::test_state_with_runner(
            Some(Duration::from_secs(60)),
            Duration::from_secs(600),
        )
        .await;
        let pool = &state.pool;
        seed_interrupted_boot_node(pool).await;
        sqlx::query(
            "INSERT INTO tree_budgets (tree_id, limit_usd, soft_pct, created_at, updated_at) \
             VALUES (?, 1.0, 80.0, ?, ?)",
        )
        .bind(ROOT)
        .bind(CREATED)
        .bind(CREATED)
        .execute(pool)
        .await
        .unwrap();
        let resumed = store::Resumed {
            jobs: vec![JOB.to_owned()],
            ..Default::default()
        };

        let relaunched = relaunch_resumed(&state, &resumed).await;
        relaunch_resumed(&state, &resumed).await;

        assert!(relaunched.started.is_empty(), "{relaunched:?}");
        let run: String = sqlx::query_scalar("SELECT run_id FROM work_nodes WHERE id = ?")
            .bind(NODE)
            .fetch_one(pool)
            .await
            .unwrap();
        assert_eq!(run, "72", "no new run was started");
        let asked: Vec<String> =
            sqlx::query_scalar("SELECT question FROM decisions WHERE node_id = ? AND status = ?")
                .bind(NODE)
                .bind(decisions::STATUS_OPEN)
                .fetch_all(pool)
                .await
                .unwrap();
        assert_eq!(asked.len(), 1, "the owner is told once: {asked:?}");
        assert!(asked[0].to_lowercase().contains("budget"), "{:?}", asked[0]);
        let stored = store::load(pool, JOB).await.unwrap().unwrap();
        assert_eq!(stored.manifest.branches["branch"].state, "parked");
    }

    /// A budget that could not be read is no permission: the boot starts no paid run, and it is no
    /// refusal either, so nothing is parked or asked (AC23). A later pass asks again.
    #[tokio::test]
    async fn a_resumed_node_at_boot_is_left_alone_when_the_budget_is_unreadable() {
        let (state, _runner) = crate::execution::runs::testkit::test_state_with_runner(
            Some(Duration::from_secs(60)),
            Duration::from_secs(600),
        )
        .await;
        let pool = &state.pool;
        seed_interrupted_boot_node(pool).await;
        // The budget read fails: `permits_next_node` answers `Retry`.
        sqlx::query("DROP TABLE tree_budgets")
            .execute(pool)
            .await
            .unwrap();
        assert_eq!(budget_gate(pool, NODE).await, BudgetGate::Unreadable);
        let resumed = store::Resumed {
            jobs: vec![JOB.to_owned()],
            ..Default::default()
        };

        let relaunched = relaunch_resumed(&state, &resumed).await;

        assert!(relaunched.started.is_empty(), "{relaunched:?}");
        assert!(
            relaunched
                .skipped
                .iter()
                .any(|(node, reason)| node == NODE && reason == BUDGET_UNREADABLE),
            "{relaunched:?}"
        );
        let run: String = sqlx::query_scalar("SELECT run_id FROM work_nodes WHERE id = ?")
            .bind(NODE)
            .fetch_one(pool)
            .await
            .unwrap();
        assert_eq!(run, "72", "no new run was started");
        let asked: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM decisions WHERE node_id = ?")
            .bind(NODE)
            .fetch_one(pool)
            .await
            .unwrap();
        assert_eq!(asked, 0, "nothing is asked on an unreadable budget");
        let stored = store::load(pool, JOB).await.unwrap().unwrap();
        assert_eq!(stored.manifest.branches["branch"].state, "building");
    }

    #[test]
    fn only_resumable_engines_sessions_resume_here() {
        assert!(session_resumes_here(None));
        assert!(session_resumes_here(Some("claude")));
        assert!(session_resumes_here(Some("codex")));
        assert!(!session_resumes_here(Some("agy")));
    }

    #[test]
    fn a_transcript_below_half_the_leaf_budget_fits_a_resume() {
        assert!(fits_for_resume(59_999, 120_000));
        assert!(!fits_for_resume(60_000, 120_000));
        assert!(!fits_for_resume(0, 120_000));
        assert!(!fits_for_resume(-5, 120_000));
    }

    async fn seed_resume_run(pool: &SqlitePool, run: i64, status: &str, fill: Option<i64>) {
        sqlx::query(
            "INSERT INTO runs (id, prompt, status, session_id, context_fill, created_at) \
             VALUES (?, 'p', ?, 'sess-abc', ?, ?)",
        )
        .bind(run)
        .bind(status)
        .bind(fill)
        .bind(CREATED)
        .execute(pool)
        .await
        .unwrap();
    }

    fn worktree_launch() -> StoredLaunch {
        StoredLaunch {
            node_id: NODE.to_owned(),
            key: "initial".to_owned(),
            prompt: "original prompt".to_owned(),
            project_id: Some("proj".to_owned()),
            cwd: Some("C:/nowhere".to_owned()),
            mode: "worktree".to_owned(),
        }
    }

    #[tokio::test]
    async fn an_interrupted_run_with_a_small_transcript_resumes_its_session() {
        let (state, _runner) = crate::execution::runs::testkit::test_state_with_runner(
            Some(Duration::from_secs(60)),
            Duration::from_secs(600),
        )
        .await;
        seed_resume_run(&state.pool, 81, "interrupted", Some(40_000)).await;

        let session = resumable_session(&state, &worktree_launch(), "81", &["interrupted"]).await;

        assert_eq!(session.as_deref(), Some("sess-abc"));
    }

    #[tokio::test]
    async fn a_full_failed_unmeasured_or_wrapped_run_restarts_cold() {
        let (state, _runner) = crate::execution::runs::testkit::test_state_with_runner(
            Some(Duration::from_secs(60)),
            Duration::from_secs(600),
        )
        .await;
        seed_resume_run(&state.pool, 82, "interrupted", Some(90_000)).await;
        seed_resume_run(&state.pool, 83, "failed", Some(10_000)).await;
        seed_resume_run(&state.pool, 84, "interrupted", None).await;
        seed_resume_run(&state.pool, 85, "interrupted", Some(10_000)).await;
        sqlx::query("UPDATE runs SET successor_run_id = 82 WHERE id = 85")
            .execute(&state.pool)
            .await
            .unwrap();

        for run in ["82", "83", "84", "85"] {
            assert_eq!(
                resumable_session(&state, &worktree_launch(), run, &["interrupted"]).await,
                None,
                "run {run}"
            );
        }
    }

    /// A fix, rescue or wrap relaunch continues a finished run's session when it fits, and
    /// starts cold when the transcript is at the context ceiling, unmeasured, or the run failed.
    #[tokio::test]
    async fn a_completed_run_resumes_for_a_fix_only_while_it_fits() {
        let (state, _runner) = crate::execution::runs::testkit::test_state_with_runner(
            Some(Duration::from_secs(60)),
            Duration::from_secs(600),
        )
        .await;
        seed_resume_run(&state.pool, 91, "completed", Some(40_000)).await;
        seed_resume_run(&state.pool, 92, "completed", Some(110_000)).await;
        seed_resume_run(&state.pool, 93, "completed", None).await;
        seed_resume_run(&state.pool, 94, "failed", Some(40_000)).await;
        let statuses = ["interrupted", "completed"];

        let resumed = |run: &'static str| {
            let state = &state;
            async move { resumable_session(state, &worktree_launch(), run, &statuses).await }
        };

        assert_eq!(resumed("91").await.as_deref(), Some("sess-abc"));
        assert_eq!(resumed("92").await, None, "at the ceiling");
        assert_eq!(resumed("93").await, None, "no measured fill");
        assert_eq!(resumed("94").await, None, "a failed run");
        assert_eq!(
            resumable_session(&state, &worktree_launch(), "91", &["interrupted"]).await,
            None,
            "the boot relaunch resumes interrupted runs only"
        );
    }

    /// AC28 (F3): a fix of an interrupted node resumes its session, as a rescue and a wrap do,
    /// and is told only its own sentence; a transcript past half the leaf budget starts cold.
    #[tokio::test]
    async fn a_fix_rescue_or_wrap_of_an_interrupted_node_resumes_its_session() {
        let (state, _runner) = crate::execution::runs::testkit::test_state_with_runner(
            Some(Duration::from_secs(60)),
            Duration::from_secs(600),
        )
        .await;
        seed_resume_run(&state.pool, 95, "interrupted", Some(40_000)).await;
        seed_resume_run(&state.pool, 96, "interrupted", Some(90_000)).await;
        let launch = worktree_launch();

        for key in ["fix-95", "rescue-95", "wrap-95"] {
            let (session, told) = resume_for(&state, &launch, "95", key, Some("\n\nFix it."))
                .await
                .unwrap_or_else(|| panic!("{key} starts cold"));
            assert_eq!(session, "sess-abc", "{key}");
            assert_eq!(told, format!("{SESSION_KEPT_PROMPT}\n\nFix it."), "{key}");
        }
        assert_eq!(
            resume_for(&state, &launch, "96", "fix-96", Some("\n\nFix it.")).await,
            None,
            "too full to continue"
        );
    }

    #[test]
    fn only_fix_rescue_and_wrap_relaunches_continue_a_session() {
        for key in ["fix-1", "rescue-1", "wrap-1"] {
            assert!(
                CONTINUING_PREFIXES.iter().any(|p| key.starts_with(p)),
                "{key}"
            );
        }
        for key in [
            "died-1",
            "watchdog-1",
            "transient-1",
            "quota-1",
            "finalfix-1",
            "resume-1",
        ] {
            assert!(
                !CONTINUING_PREFIXES.iter().any(|p| key.starts_with(p)),
                "{key}"
            );
        }
    }

    /// The sweep may beat the boot to an interrupted node, so its key resumes too.
    #[test]
    fn a_died_relaunch_resumes_an_interrupted_run_like_the_boot_does() {
        assert!(resumes_interrupted("resume-1"));
        assert!(resumes_interrupted("died-1"));
        for key in [
            "watchdog-1",
            "transient-1",
            "quota-1",
            "finalfix-1",
            "initial",
        ] {
            assert!(!resumes_interrupted(key), "{key}");
        }
    }

    #[tokio::test]
    async fn an_interrupted_codex_run_resumes_and_an_agy_run_restarts_cold() {
        let (state, _runner) = crate::execution::runs::testkit::test_state_with_runner(
            Some(Duration::from_secs(60)),
            Duration::from_secs(600),
        )
        .await;
        for (run, runner) in [(87, "codex"), (88, "agy"), (89, "claude")] {
            seed_resume_run(&state.pool, run, "interrupted", Some(10_000)).await;
            sqlx::query("UPDATE runs SET runner = ? WHERE id = ?")
                .bind(runner)
                .bind(run)
                .execute(&state.pool)
                .await
                .unwrap();
        }

        assert_eq!(
            resumable_session(&state, &worktree_launch(), "87", &["interrupted"])
                .await
                .as_deref(),
            Some("sess-abc")
        );
        assert_eq!(
            resumable_session(&state, &worktree_launch(), "88", &["interrupted"]).await,
            None
        );
        assert_eq!(
            resumable_session(&state, &worktree_launch(), "89", &["interrupted"])
                .await
                .as_deref(),
            Some("sess-abc")
        );
    }

    #[tokio::test]
    async fn a_launch_that_is_not_a_tree_run_never_resumes() {
        let (state, _runner) = crate::execution::runs::testkit::test_state_with_runner(
            Some(Duration::from_secs(60)),
            Duration::from_secs(600),
        )
        .await;
        seed_resume_run(&state.pool, 86, "interrupted", Some(10_000)).await;
        let mut launch = worktree_launch();
        launch.mode = "shadow".to_owned();

        assert_eq!(
            resumable_session(&state, &launch, "86", &["interrupted"]).await,
            None
        );
    }
}
