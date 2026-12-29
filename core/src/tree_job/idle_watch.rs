//! Idle-branch watchdog: once per sweep, a `fixing`, `running` or `parked` branch that nothing has
//! touched for `tree.stale_minutes` (speed.yaml) is resumed, or escalated once.
//!
//! It starts nothing by a path of its own: answered decisions go through
//! `relaunch_after_answer` (or the resume queue), a dead fix through the driver's ladder (fix run,
//! rescue, park) and a waiting start through `retry_pending_starts`. Every action writes an
//! `idle_*` row in `tree_transitions`, which also makes the pause note and the escalation once-only.

use std::collections::BTreeSet;

use chrono::{DateTime, Utc};
use serde_json::{Value, json};
use sqlx::SqlitePool;

use super::decisions::{self, Decision, STATUS_ANSWERED, STATUS_OPEN};
use super::driver::{git, has_standing_done_report, persist};
use super::engine::apply_transition;
use super::fix_prompt::{fix_suffix, last_findings};
use super::http::job_lock;
use super::ladder::{AutonomyLimits, Kind, Spent, Step};
use super::model::{Branch, JOB_TERMINAL_STATE, Manifest};
use super::relaunch::{
    BudgetGate, DECISION_PREFIX, FIX_PREFIX, budget_gate, refusal_question, relaunch_after_answer,
    relaunch_node, run_is_live,
};
use super::rescue;
use super::resume_queue;
use super::slots::{global_cap, is_vip, tree_limits, vip_cap};
use super::store::{self, TreeJob};
use crate::state::AppState;

const DEFAULT_STALE_MINUTES: i64 = 30;
/// Branch states the watch looks at (`building` is how a running branch is stored).
const WATCHED: [&str; 4] = ["fixing", "building", "running", "parked"];
const RESUMED: &str = "idle_resume";
const ESCALATED: &str = "idle_escalate";
const PAUSED: &str = "idle_paused";

pub(super) async fn sweep(state: &AppState) {
    sweep_at(state, Utc::now()).await;
}

async fn sweep_at(state: &AppState, now: DateTime<Utc>) {
    let jobs = match store::list_non_terminal(&state.pool).await {
        Ok(jobs) => jobs,
        Err(error) => {
            tracing::warn!(%error, "idle watch could not list the tree jobs");
            return;
        }
    };
    for job in super::pause::unpaused(&state.pool, jobs).await {
        if job.state == JOB_TERMINAL_STATE {
            continue;
        }
        if let Err(error) = sweep_job(state, &job, now).await {
            tracing::warn!(job = %job.id, %error, "idle watch could not sweep a tree job");
        }
    }
}

async fn sweep_job(state: &AppState, job: &TreeJob, now: DateTime<Utc>) -> Result<(), String> {
    let root = &job.manifest.project_root;
    let global = if is_vip(&job.manifest) {
        vip_cap(root)
    } else {
        global_cap(root)
    };
    if tree_limits(root).1 == 0 || global == 0 {
        signal(
            &state.pool,
            &job.root_node_id,
            PAUSED,
            &job.id,
            "paused by cap: the live-branch cap is 0, so no idle branch is resumed",
        )
        .await?;
        return Ok(());
    }
    let stale = stale_minutes(root) * 60;
    let names: Vec<String> = job.manifest.branches.keys().cloned().collect();
    for name in names {
        if let Err(error) = sweep_branch(state, &job.id, &name, stale, now).await {
            tracing::warn!(job = %job.id, branch = %name, %error, "idle watch skipped a branch");
        }
    }
    start_waiting(state, job, stale, now).await
}

/// `tree.stale_minutes` of the project's speed.yaml, else 30.
fn stale_minutes(project_root: &str) -> i64 {
    std::fs::read_to_string(std::path::Path::new(project_root).join(".nucleos/workflow/speed.yaml"))
        .ok()
        .and_then(|text| serde_yaml::from_str::<serde_yaml::Value>(&text).ok())
        .and_then(|doc| doc.get("tree")?.get("stale_minutes")?.as_i64())
        .unwrap_or(DEFAULT_STALE_MINUTES)
}

async fn sweep_branch(
    state: &AppState,
    job_id: &str,
    name: &str,
    stale: i64,
    now: DateTime<Utc>,
) -> Result<(), String> {
    let pool = &state.pool;
    let Some(job) = load(pool, job_id).await? else {
        return Ok(());
    };
    let Some(branch) = job.manifest.branches.get(name) else {
        return Ok(());
    };
    if !WATCHED.contains(&branch.state.as_str()) {
        return Ok(());
    }
    let Some(node) = branch.node_id.clone() else {
        return Ok(());
    };
    if node_is_live(pool, &node).await? || has_open_decision(pool, &node).await? {
        return Ok(());
    }
    if super::watchdog::backing_off(pool, &node).await {
        return Ok(());
    }
    let answered = latest_answer(pool, job_id, &node).await?;
    let last = last_activity(pool, &job, branch, &node, answered.as_ref()).await?;
    let idle = (now - last).num_seconds();
    if idle <= stale {
        return Ok(());
    }
    let minutes = idle / 60;

    if let Some((decision, at)) = &answered
        && !started_since(pool, &node, *at).await?
        && resume_answered(state, &job, name, &node, decision, minutes).await?
    {
        return Ok(());
    }
    match branch.state.as_str() {
        "fixing" => restart_fix(state, job_id, name, minutes).await,
        "parked" => escalate_wait(pool, &job, branch, &node, minutes).await,
        _ => Ok(()),
    }
}

async fn load(pool: &SqlitePool, job_id: &str) -> Result<Option<TreeJob>, String> {
    store::load(pool, job_id).await.map_err(|e| e.to_string())
}

async fn node_run_id(pool: &SqlitePool, node: &str) -> Result<Option<String>, String> {
    let run: Option<Option<String>> =
        sqlx::query_scalar("SELECT run_id FROM work_nodes WHERE id = ?")
            .bind(node)
            .fetch_optional(pool)
            .await
            .map_err(|e| e.to_string())?;
    Ok(run.flatten())
}

async fn node_is_live(pool: &SqlitePool, node: &str) -> Result<bool, String> {
    match node_run_id(pool, node).await? {
        Some(run) => run_is_live(pool, &run).await.map_err(|e| e.to_string()),
        None => Ok(false),
    }
}

async fn has_open_decision(pool: &SqlitePool, node: &str) -> Result<bool, String> {
    let open: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM decisions WHERE node_id = ? AND status = ?")
            .bind(node)
            .bind(STATUS_OPEN)
            .fetch_one(pool)
            .await
            .map_err(|e| e.to_string())?;
    Ok(open > 0)
}

async fn latest_answer(
    pool: &SqlitePool,
    job_id: &str,
    node: &str,
) -> Result<Option<(Decision, DateTime<Utc>)>, String> {
    let found: Option<(String, Option<String>)> = sqlx::query_as(
        "SELECT id, answered_at FROM decisions WHERE node_id = ? AND status = ? \
         ORDER BY answered_at DESC LIMIT 1",
    )
    .bind(node)
    .bind(STATUS_ANSWERED)
    .fetch_optional(pool)
    .await
    .map_err(|e| e.to_string())?;
    let Some((id, Some(at))) = found else {
        return Ok(None);
    };
    let Some(at) = parse(&at) else {
        return Ok(None);
    };
    let all = decisions::for_tree(pool, job_id)
        .await
        .map_err(|e| e.to_string())?;
    Ok(all.into_iter().find(|d| d.id == id).map(|d| (d, at)))
}

fn parse(text: &str) -> Option<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(text.trim())
        .ok()
        .map(|at| at.with_timezone(&Utc))
}

/// The newest of: the job's creation, the last gate, the last commit on the branch, the last run
/// start or finish and the last answered decision.
async fn last_activity(
    pool: &SqlitePool,
    job: &TreeJob,
    branch: &Branch,
    node: &str,
    answered: Option<&(Decision, DateTime<Utc>)>,
) -> Result<DateTime<Utc>, String> {
    let mut seen: Vec<String> = vec![job.created_at.clone()];
    seen.extend(
        branch
            .gates
            .iter()
            .filter_map(|gate| gate.get("at").and_then(Value::as_str))
            .map(str::to_owned),
    );
    if let Some(git_branch) = &branch.git_branch
        && let Ok(at) = git(
            &job.manifest.project_root,
            &["log", "-1", "--format=%cI", git_branch, "--"],
        )
        .await
    {
        seen.push(at);
    }
    if let Some(run) = node_run_id(pool, node).await?
        && let Ok(number) = run.parse::<i64>()
    {
        let times: Option<(Option<String>, Option<String>)> =
            sqlx::query_as("SELECT created_at, completed_at FROM runs WHERE id = ?")
                .bind(number)
                .fetch_optional(pool)
                .await
                .map_err(|e| e.to_string())?;
        if let Some((created, completed)) = times {
            seen.extend(created);
            seen.extend(completed);
        }
    }
    let launched: Option<String> = sqlx::query_scalar(
        "SELECT MAX(created_at) FROM tree_transitions WHERE node_id = ? AND transition = ?",
    )
    .bind(node)
    .bind(super::node_run::LAUNCH)
    .fetch_one(pool)
    .await
    .map_err(|e| e.to_string())?;
    seen.extend(launched);
    let newest = seen.iter().filter_map(|at| parse(at)).max();
    Ok(newest
        .into_iter()
        .chain(answered.map(|(_, at)| *at))
        .max()
        .unwrap_or_else(Utc::now))
}

/// Whether a run of `node` was started after `at`.
async fn started_since(pool: &SqlitePool, node: &str, at: DateTime<Utc>) -> Result<bool, String> {
    let mut starts: Vec<String> = sqlx::query_scalar(
        "SELECT created_at FROM tree_transitions WHERE node_id = ? AND transition = ?",
    )
    .bind(node)
    .bind(super::node_run::LAUNCH)
    .fetch_all(pool)
    .await
    .map_err(|e| e.to_string())?;
    if let Some(run) = node_run_id(pool, node).await?
        && let Ok(number) = run.parse::<i64>()
    {
        let created: Option<Option<String>> =
            sqlx::query_scalar("SELECT created_at FROM runs WHERE id = ?")
                .bind(number)
                .fetch_optional(pool)
                .await
                .map_err(|e| e.to_string())?;
        starts.extend(created.flatten());
    }
    Ok(starts.iter().filter_map(|s| parse(s)).any(|s| s >= at))
}

/// Rule 2: does what answering `decision` should have done. `true` when something was done.
async fn resume_answered(
    state: &AppState,
    job: &TreeJob,
    name: &str,
    node: &str,
    decision: &Decision,
    minutes: i64,
) -> Result<bool, String> {
    let pool = &state.pool;
    let Some(answer) = decision.answer.clone() else {
        return Ok(false);
    };
    let reason = format!(
        "branch {name}: decision {} was answered and no run started; idle {minutes} min",
        decision.id
    );
    let Some(branch) = job.manifest.branches.get(name) else {
        return Ok(false);
    };
    if branch.state == "parked" {
        if resume_queue::is_queued(branch) {
            {
                let whole = super::advance_queue::advance_lock(&job.id);
                let _whole = whole.lock().await;
                resume_queue::admit_queued(state, &job.id).await?;
            }
            let still = load(pool, &job.id).await?.is_some_and(|job| {
                job.manifest
                    .branches
                    .get(name)
                    .is_some_and(resume_queue::is_queued)
            });
            if !still {
                signal(pool, node, RESUMED, &decision.id, &reason).await?;
            }
            return Ok(true);
        }
        let parked_on_it = branch
            .park
            .as_ref()
            .is_some_and(|park| park["decision_id"] == decision.id.as_str());
        if !parked_on_it || !unpark(pool, job, name, node, decision, &answer).await? {
            return Ok(parked_on_it);
        }
        let run = relaunch_after_answer(state, decision, node, &answer).await;
        resume_queue::release(pool, &job.id, node).await;
        if run.is_some() {
            signal(pool, node, RESUMED, &decision.id, &reason).await?;
        }
        return Ok(true);
    }
    // Already unparked: only the run is missing. Its key replays, so a launch made once is skipped.
    let key = format!("{DECISION_PREFIX}{}", decision.id);
    let launched: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM tree_transitions WHERE node_id = ? AND transition = ? AND key = ?",
    )
    .bind(node)
    .bind(super::node_run::LAUNCH)
    .bind(&key)
    .fetch_one(pool)
    .await
    .map_err(|e| e.to_string())?;
    if launched > 0
        || relaunch_after_answer(state, decision, node, &answer)
            .await
            .is_none()
    {
        return Ok(false);
    }
    signal(pool, node, RESUMED, &decision.id, &reason).await?;
    Ok(true)
}

/// Puts a branch parked on an answered decision back to work, or queues it when no slot is free.
/// `true` when it is back at work and the caller starts its run.
async fn unpark(
    pool: &SqlitePool,
    seen: &TreeJob,
    name: &str,
    node: &str,
    decision: &Decision,
    answer: &str,
) -> Result<bool, String> {
    let lock = job_lock(&seen.id);
    let _guard = lock.lock().await;
    let Some(job) = load(pool, &seen.id).await? else {
        return Ok(false);
    };
    let mut resumed = job.manifest.clone();
    let Some(branch) = resumed.branches.get_mut(name) else {
        return Ok(false);
    };
    let Some(park) = branch.park.clone() else {
        return Ok(false);
    };
    if branch.state != "parked" || park["decision_id"] != decision.id.as_str() {
        return Ok(false);
    }
    let previous = park["prev_state"].as_str().unwrap_or("fixing");
    apply_transition(branch, previous).map_err(|e| e.to_string())?;
    branch.park = None;
    let origin = decision
        .origin
        .as_deref()
        .unwrap_or(decisions::ORIGIN_AGENT);
    let json = serde_json::to_string(&resumed).map_err(|e| e.to_string())?;
    let settled = resume_queue::settle(pool, &job.id, node, json, answer, origin)
        .await
        .map_err(|e| e.to_string())?;
    let mut job = job;
    job.manifest = serde_json::from_str(&settled.manifest).map_err(|e| e.to_string())?;
    persist(pool, &mut job).await?;
    Ok(!settled.held)
}

/// Rule 3: the driver's ladder for a fix whose run is gone: the next fix run, else a rescue run,
/// else the owner is asked.
async fn restart_fix(
    state: &AppState,
    job_id: &str,
    name: &str,
    minutes: i64,
) -> Result<(), String> {
    let pool = &state.pool;
    let lock = job_lock(job_id);
    let guard = lock.lock().await;
    let Some(mut job) = load(pool, job_id).await? else {
        return Ok(());
    };
    let Some(branch) = job.manifest.branches.get(name) else {
        return Ok(());
    };
    let Some(node) = branch.node_id.clone() else {
        return Ok(());
    };
    // A parent waiting for its children, and a finished run the driver has yet to gate, are not idle.
    let children_out = job.manifest.branches.values().any(|child| {
        child.parent.as_deref() == Some(name)
            && !matches!(child.state.as_str(), "merged" | "done" | "dropped")
    });
    if branch.state != "fixing"
        || children_out
        || node_is_live(pool, &node).await?
        || has_standing_done_report(pool, &node).await?
    {
        return Ok(());
    }
    let findings = last_findings(branch);
    let Some(run) = node_run_id(pool, &node).await? else {
        return Ok(());
    };
    // A weekly-quota death waits for its reset: the wrap-up relaunches it then.
    if super::wrap::quota_resume_at(pool, &run)
        .await?
        .is_some_and(|resume| Utc::now() < resume)
    {
        return Ok(());
    }
    let mut key = format!("{FIX_PREFIX}{run}");
    let used: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM tree_launches WHERE node_id = ? AND key = ?")
            .bind(&node)
            .bind(&key)
            .fetch_one(pool)
            .await
            .map_err(|e| e.to_string())?;
    if used > 0 {
        key = format!("{FIX_PREFIX}idle-{run}");
    }
    let prior = decisions::links_since_owner_answer(pool, &node, FIX_PREFIX, &key).await?;
    let limits = AutonomyLimits::load(&job.manifest.project_root);
    let step = limits.next_step(
        Kind::Fix,
        Spent {
            retries: prior,
            ..Spent::default()
        },
    );
    let question = if !matches!(step, Step::Retry { .. }) {
        let suffix = rescue::red_suffix(&fix_suffix(&findings));
        if rescue::attempt(state, &node, &run, &suffix).await? {
            super::ladder::stamp_rescue(&mut job, &node, &run);
            persist(pool, &mut job).await?;
            let reason = format!("branch {name}: fix cap spent, rescue run; idle {minutes} min");
            return signal(pool, &node, RESUMED, &run, &reason).await;
        }
        format!(
            "Branch {name} was idle {minutes} min while fixing, after {prior} automatic fixes and a rescue run; last findings:\n{findings}"
        )
    } else {
        match budget_gate(pool, &node).await {
            BudgetGate::Open => {
                relaunch_node(state, &node, &run, &key, Some(&fix_suffix(&findings))).await?;
                super::ladder::stamp_fix(&mut job, name, prior + 1, limits.fix_cap);
                persist(pool, &mut job).await?;
                let reason = format!("branch {name}: fixing with no live run; idle {minutes} min");
                return signal(pool, &node, RESUMED, &run, &reason).await;
            }
            BudgetGate::Refused(reason) => refusal_question(&node, &reason),
            BudgetGate::Unreadable => return Ok(()),
        }
    };
    // `park_or_ask` takes the job's lock itself.
    drop(guard);
    if decisions::park_or_ask(pool, job_id, &node, &question)
        .await
        .map_err(|e| e.to_string())?
        .is_some()
    {
        signal(pool, &node, ESCALATED, &run, &question).await?;
    }
    Ok(())
}

fn find<'a>(manifest: &'a Manifest, target: &str) -> Option<&'a Branch> {
    manifest
        .branches
        .values()
        .find(|branch| branch.name == target || branch.git_branch.as_deref() == Some(target))
}

fn wait_target(branch: &Branch) -> Option<&str> {
    if branch.state != "parked" {
        return None;
    }
    branch
        .park
        .as_ref()?
        .get(super::waits_for::PARK_KEY)?
        .as_str()
}

/// The sentence naming a wait that cannot end by itself: it reaches a parked branch or goes round.
/// `None` when the chain ends on a branch that is still moving or has landed.
async fn dead_chain(
    pool: &SqlitePool,
    manifest: &Manifest,
    waiter: &Branch,
) -> Result<Option<String>, String> {
    let mut seen = BTreeSet::from([waiter.name.clone()]);
    let mut text = waiter.name.clone();
    let mut current = waiter;
    let mut verb = " waits on ";
    while let Some(target) = wait_target(current) {
        let Some(next) = find(manifest, target) else {
            break;
        };
        text = format!("{text}{verb}{}", next.name);
        verb = ", which waits on ";
        if !seen.insert(next.name.clone()) {
            return Ok(Some(format!("{text} (a cycle)")));
        }
        current = next;
    }
    if current.name == waiter.name {
        return Ok(None);
    }
    let stuck = match current.state.as_str() {
        "parked" => true,
        "fixing" => match &current.node_id {
            Some(node) => !node_is_live(pool, node).await?,
            None => true,
        },
        _ => false,
    };
    Ok(stuck.then(|| format!("{text}, which is {}", current.state)))
}

/// Rule 4: asks the conductor once about a wait that cannot end.
async fn escalate_wait(
    pool: &SqlitePool,
    job: &TreeJob,
    branch: &Branch,
    node: &str,
    minutes: i64,
) -> Result<(), String> {
    let Some(chain) = dead_chain(pool, &job.manifest, branch).await? else {
        return Ok(());
    };
    let target = wait_target(branch).unwrap_or_default();
    let key = format!("idle-chain-{}-{}-{target}", job.id, branch.name);
    if signalled(pool, node, ESCALATED, &key).await? {
        return Ok(());
    }
    let question =
        format!("{chain}. Idle {minutes} min with nothing that will end the wait: say what to do.");
    decisions::ask_pending_with_id(pool, &job.id, node, &question, &key)
        .await
        .map_err(|e| e.to_string())?;
    signal(pool, node, ESCALATED, &key, &question).await
}

/// Rule 5: a start kept waiting although its base has landed is retried by the pending-start path,
/// which keeps the slots, the order and the backoff.
async fn start_waiting(
    state: &AppState,
    job: &TreeJob,
    stale: i64,
    now: DateTime<Utc>,
) -> Result<(), String> {
    let pool = &state.pool;
    let Some(job) = load(pool, &job.id).await? else {
        return Ok(());
    };
    let due: Vec<String> = pending(&job.manifest)
        .into_iter()
        .filter(|(_, record)| {
            let landed = record["base"].as_str().is_none_or(|base| {
                find(&job.manifest, base)
                    .is_none_or(|b| matches!(b.state.as_str(), "merged" | "done"))
            });
            // Every stored start is stamped; a record without a readable stamp has no age.
            let since = record["queued_at"].as_str().and_then(parse);
            landed && since.is_some_and(|since| (now - since).num_seconds() > stale)
        })
        .map(|(name, _)| name)
        .collect();
    if due.is_empty() {
        return Ok(());
    }
    {
        let whole = super::advance_queue::advance_lock(&job.id);
        let _whole = whole.lock().await;
        super::pending_start::retry_pending_starts(state, &job.id).await?;
    }
    let Some(after) = load(pool, &job.id).await? else {
        return Ok(());
    };
    for name in due {
        if after.manifest.branches.contains_key(&name) {
            let reason = format!("branch {name}: base landed and it had not started");
            signal(pool, &job.root_node_id, RESUMED, &name, &reason).await?;
        }
    }
    Ok(())
}

fn pending(manifest: &Manifest) -> Vec<(String, Value)> {
    manifest
        .extra
        .get("pending_starts")
        .cloned()
        .unwrap_or_else(|| json!({}))
        .as_object()
        .map(|held| held.iter().map(|(k, v)| (k.clone(), v.clone())).collect())
        .unwrap_or_default()
}

async fn signalled(
    pool: &SqlitePool,
    node: &str,
    transition: &str,
    key: &str,
) -> Result<bool, String> {
    let found: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM tree_transitions WHERE node_id = ? AND transition = ? AND key = ?",
    )
    .bind(node)
    .bind(transition)
    .bind(key)
    .fetch_one(pool)
    .await
    .map_err(|e| e.to_string())?;
    Ok(found > 0)
}

/// The signal of one action, at most once per `key`.
async fn signal(
    pool: &SqlitePool,
    node: &str,
    transition: &str,
    key: &str,
    reason: &str,
) -> Result<(), String> {
    let written = sqlx::query(
        "INSERT OR IGNORE INTO tree_transitions (node_id, transition, key, result, created_at) \
         VALUES (?, ?, ?, ?, ?)",
    )
    .bind(node)
    .bind(transition)
    .bind(key)
    .bind(reason)
    .bind(Utc::now().to_rfc3339())
    .execute(pool)
    .await
    .map_err(|e| e.to_string())?;
    if written.rows_affected() > 0 {
        tracing::info!(node, transition, reason, "idle watch");
    }
    Ok(())
}

#[cfg(test)]
#[path = "idle_watch_tests.rs"]
mod tests;
