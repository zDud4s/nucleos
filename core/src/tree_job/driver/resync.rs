//! A branch held on a red inherited from its base takes the base again once the base is green.
//!
//! The base is the branch's merge target: its parent's git branch for a child, the feature branch
//! otherwise (which first follows the integration branch, once per integration sha). "Green" is read
//! from the two records that can start a hold: no live master-red ticket, and no unresolved red in
//! the post-land gate. A child also needs its parent not held and the parent's last gate not red.
//!
//! `tree_merge_base` and a stale-base red (every failing test outside the diff, on a branch whose
//! base lacks the integration tip) ask for the same merge on any live branch, held or not.
//!
//! The merge goes through the VCS queue as the daemon, at most once per base sha. A success, or a
//! base the branch already contains, drops the hold, resumes a parked branch and gates it again; a
//! conflict, also one between the integration and the feature branch, goes to the resolver.

use std::path::Path;
use std::time::Duration;

use chrono::Utc;
use serde_json::{Value, json};

use super::catchup::{
    BASE_REQUEST_KEY, build_red, diff_touches, follow_integration, git_ref, set_extra, signature_of,
};
use super::{Park, git, persist};
use crate::execution::git_exec::{OPERATION_TIMEOUT, is_landed};
use crate::execution::vcs::{self, Op, Origin};
use crate::state::AppState;
use crate::task_claims::{Status, TaskKey, store as claims};
use crate::tree_job::engine::{apply_transition, can_transition};
use crate::tree_job::inherited_wait;
use crate::tree_job::landing::{
    RequestEnd, live_request_for, request_is_live, settle_request, stored_request_id,
};
use crate::tree_job::merge_recovery;
use crate::tree_job::model::Branch;
use crate::tree_job::store::TreeJob;

pub(in crate::tree_job) const REQUEST_KEY: &str = "resync_request_id";
/// The base sha already resynced from: the same base is never taken twice.
const BASE_SHA_KEY: &str = "resync_base_sha";

/// What taking the base did.
#[derive(Debug, PartialEq, Eq)]
pub(in crate::tree_job) enum Resync {
    /// The merge of the base into the branch is queued or running under this request.
    Queued(i64),
    /// The branch already had the base tip. `released`: it was held or parked, so it is gated again.
    Contained { released: bool },
}

/// `Branch.extra`: a base merge was asked for and waits for the integration branch to arrive.
const WANTED_KEY: &str = "resync_wanted";
/// `Branch.extra`: the integration branch conflicted with the feature branch (`[request, reason]`).
pub(super) const INTEGRATION_CONFLICT_KEY: &str = "resync_integration_conflict";
/// `Branch.extra`: the integration sha a stale-base red already asked for.
const STALE_KEY: &str = "resync_stale_sha";

/// The queue request a base merge of `branch` is waiting on.
pub(in crate::tree_job) fn queued_request(branch: &Branch) -> Option<i64> {
    stored_request_id(branch, REQUEST_KEY).or_else(|| stored_request_id(branch, BASE_REQUEST_KEY))
}

/// Settles what a base merge left on a branch, in whatever state it is. `Ok(true)` = the tick is
/// spent, so the branch is neither gated nor merged meanwhile.
pub(super) async fn pending_step(
    state: &AppState,
    job: &mut TreeJob,
    name: &str,
    parks: &mut Vec<Park>,
) -> Result<bool, String> {
    let Some(branch) = job.manifest.branches.get(name) else {
        return Ok(false);
    };
    if matches!(branch.state.as_str(), "merged" | "dropped" | "done") {
        return Ok(false);
    }
    if let Some(conflict) = branch.extra.get(INTEGRATION_CONFLICT_KEY) {
        let id = conflict.get(0).and_then(Value::as_i64).unwrap_or_default();
        let reason = conflict.get(1).and_then(Value::as_str).unwrap_or_default();
        let reason =
            format!("merging the integration branch into the feature branch failed: {reason}");
        let root = job.manifest.project_root.clone();
        let (integration, _) = crate::tree_job::open::project_tree_config(&root).await;
        set_extra(job, name, INTEGRATION_CONFLICT_KEY, None);
        set_extra(job, name, WANTED_KEY, None);
        resolve(state, job, name, id, &integration, reason, parks).await?;
        return Ok(true);
    }
    if let Some(id) = stored_request_id(branch, REQUEST_KEY) {
        settle(state, job, name, id, parks).await?;
        return Ok(true);
    }
    if branch.extra.contains_key(WANTED_KEY) {
        merge_base(state, job, name).await?;
        return Ok(true);
    }
    Ok(false)
}

/// A red whose failing tests are all outside the branch diff, on a branch whose *base* does not
/// contain the integration tip: the base is merged before any fix, once per integration sha.
/// `Ok(true)` = asked.
///
/// It is the base being stale that makes the red someone else's: a branch merely behind its own
/// base is the catch-up's business (`catchup::red`), which counts no fix either.
pub(super) async fn stale_red(
    state: &AppState,
    job: &mut TreeJob,
    name: &str,
) -> Result<bool, String> {
    let Some(branch) = job.manifest.branches.get(name) else {
        return Ok(false);
    };
    let ids = signature_of(branch);
    // No test named (or a build red, which ran none): the red is the branch's own.
    if ids.is_empty() || build_red(branch) {
        return Ok(false);
    }
    let Some(git_branch) = branch.git_branch.clone() else {
        return Ok(false);
    };
    let root = job.manifest.project_root.clone();
    let (integration, _) = crate::tree_job::open::project_tree_config(&root).await;
    let Ok(sha) = tip(job, &integration).await else {
        return Ok(false);
    };
    if branch.extra.get(STALE_KEY).and_then(Value::as_str) == Some(sha.as_str()) {
        return Ok(false);
    }
    let base = crate::tree_job::nesting::merge_target(&job.manifest, name)?;
    // The base, not the branch: a branch behind its own base takes the catch-up path. Fails open
    // (a git error reads as "the base has it"), so no fix is ever held up by this check.
    let deadline = std::time::Instant::now() + OPERATION_TIMEOUT;
    let base_has_it = is_landed(
        Path::new(&root),
        &git_ref(&integration),
        &git_ref(&base),
        deadline,
    )
    .await;
    if base_has_it.unwrap_or(true) {
        return Ok(false);
    }
    let range = format!("{}...{}", git_ref(&base), git_ref(&git_branch));
    let Ok(diff) = git(&root, &["diff", "--name-only", range.as_str()]).await else {
        return Ok(false);
    };
    let changed: Vec<String> = diff.lines().map(str::to_owned).collect();
    if diff_touches(&changed, &ids) {
        return Ok(false);
    }
    set_extra(job, name, STALE_KEY, Some(json!(sha)));
    set_extra(job, name, WANTED_KEY, Some(json!(true)));
    merge_base(state, job, name).await?;
    Ok(true)
}

/// Drops any hold, resumes a parked branch and sends a measured one back to the gate. A branch
/// still building or fixing is gated when its run ends.
fn release(job: &mut TreeJob, name: &str) -> Result<bool, String> {
    let Some(held) = job.manifest.branches.get_mut(name) else {
        return Ok(false);
    };
    let mut released = held.extra.remove(inherited_wait::MARKER).is_some();
    let parked = held.state == "parked";
    if parked {
        resume(held)?;
        released = true;
    }
    if matches!(held.state.as_str(), "red" | "green" | "reviewing")
        || (parked && matches!(held.state.as_str(), "building" | "fixing"))
    {
        apply_transition(held, "gating").map_err(|e| e.to_string())?;
    }
    Ok(released)
}

fn resume(held: &mut Branch) -> Result<(), String> {
    let previous = held
        .park
        .as_ref()
        .and_then(|park| park.get("prev_state"))
        .and_then(Value::as_str)
        .unwrap_or("gating")
        .to_owned();
    apply_transition(held, &previous).map_err(|e| e.to_string())?;
    held.park = None;
    Ok(())
}

/// Merges the current base into a held branch now, whatever the base's colour. The driver's later
/// ticks settle the request.
pub(in crate::tree_job) async fn resync(
    state: &AppState,
    job_id: &str,
    name: &str,
) -> Result<Resync, String> {
    let lock = crate::tree_job::http::job_lock(job_id);
    let _guard = lock.lock().await;
    let mut job = crate::tree_job::store::load(&state.pool, job_id)
        .await
        .map_err(|e| e.to_string())?
        .ok_or_else(|| format!("tree job {job_id} not found"))?;
    merge_base(state, &mut job, name).await
}

/// The driver's step for a held branch: settles a queued resync, or queues one when the base has
/// turned green.
pub(super) async fn held_step(
    state: &AppState,
    job: &mut TreeJob,
    name: &str,
    parks: &mut Vec<Park>,
) -> Result<(), String> {
    let Some(branch) = job.manifest.branches.get(name) else {
        return Ok(());
    };
    if let Some(id) = stored_request_id(branch, REQUEST_KEY) {
        return settle(state, job, name, id, parks).await;
    }
    if !base_green(state, job, name).await? {
        return Ok(());
    }
    let target = crate::tree_job::nesting::merge_target(&job.manifest, name)?;
    if target == job.manifest.feature_branch {
        crate::tree_job::feature_ref::ensure(job).await?;
        if follow_integration(state, job, name).await? {
            return Ok(());
        }
    }
    let seen = job
        .manifest
        .branches
        .get(name)
        .and_then(|held| held.extra.get(BASE_SHA_KEY))
        .and_then(Value::as_str);
    if seen == Some(tip(job, &target).await?.as_str()) {
        return Ok(());
    }
    merge_base(state, job, name).await?;
    Ok(())
}

async fn tip(job: &TreeJob, branch: &str) -> Result<String, String> {
    let reference = git_ref(branch);
    git(
        &job.manifest.project_root,
        &["rev-parse", "--verify", reference.as_str()],
    )
    .await
    .map(|sha| sha.trim().to_owned())
    .map_err(|e| e.to_string())
}

/// Whether nothing recorded says the branch's base is red.
pub(super) async fn base_green(
    state: &AppState,
    job: &TreeJob,
    name: &str,
) -> Result<bool, String> {
    let pool = &state.pool;
    if let Some(project) = job.project_id.as_deref() {
        let ticket = claims::live_by_key(pool, project, &TaskKey::master_red(), Utc::now())
            .await
            .map_err(|e| e.to_string())?;
        if ticket.is_some_and(|row| matches!(row.status, Status::Open | Status::Claimed)) {
            return Ok(false);
        }
        let gate = crate::verify::postgate::load(pool, project)
            .await
            .map_err(|e| e.to_string())?;
        if gate.is_some_and(|gate| gate.red_since_sha.is_some() || gate.red_sha.is_some()) {
            return Ok(false);
        }
    }
    let parent = job
        .manifest
        .branches
        .get(name)
        .and_then(|held| held.parent.as_deref())
        .and_then(|parent| job.manifest.branches.get(parent));
    let Some(parent) = parent else {
        return Ok(true);
    };
    let last = parent
        .gates
        .iter()
        .rev()
        .filter_map(|entry| entry.get("verdict").and_then(Value::as_str))
        .find(|verdict| matches!(*verdict, "green" | "red" | "inherited"));
    Ok(!inherited_wait::is_held(parent) && !matches!(last, Some("red" | "inherited")))
}

async fn merge_base(state: &AppState, job: &mut TreeJob, name: &str) -> Result<Resync, String> {
    let pool = &state.pool;
    let Some(branch) = job.manifest.branches.get(name) else {
        return Err(format!("branch {name} is not in this tree"));
    };
    if matches!(branch.state.as_str(), "merged" | "dropped" | "done") {
        return Err(format!(
            "branch {name} is {}: nothing to merge into it",
            branch.state
        ));
    }
    if let Some(id) = stored_request_id(branch, REQUEST_KEY) {
        return Ok(Resync::Queued(id));
    }
    let waiting = inherited_wait::is_held(branch) || branch.state == "parked";
    let git_branch = branch.git_branch.clone();
    let worktree = branch.worktree.clone();
    let git_branch = match git_branch {
        // A branch with no git ref yet has nothing to be behind.
        Some(git_branch) if tip(job, &git_branch).await.is_ok() => git_branch,
        _ if waiting => return Err(format!("branch {name} has no git branch")),
        _ => return Ok(Resync::Contained { released: false }),
    };
    let base = crate::tree_job::nesting::merge_target(&job.manifest, name)?;
    if base == job.manifest.feature_branch {
        // So that the integration branch actually arrives with the feature branch.
        crate::tree_job::feature_ref::ensure(job).await?;
        if follow_integration(state, job, name).await? {
            set_extra(job, name, WANTED_KEY, Some(json!(true)));
            persist(pool, job).await?;
            let id = job.manifest.branches.get(name).and_then(|held| {
                stored_request_id(held, BASE_REQUEST_KEY).or_else(|| {
                    held.extra
                        .get(INTEGRATION_CONFLICT_KEY)
                        .and_then(|conflict| conflict.get(0))
                        .and_then(Value::as_i64)
                })
            });
            return Ok(Resync::Queued(id.unwrap_or_default()));
        }
    }
    let sha = tip(job, &base).await?;
    let root = job.manifest.project_root.clone();
    let deadline = std::time::Instant::now() + OPERATION_TIMEOUT;
    let contained = is_landed(
        Path::new(&root),
        &git_ref(&base),
        &git_ref(&git_branch),
        deadline,
    )
    .await
    .map_err(|e| e.to_string())?;
    let wanted = job
        .manifest
        .branches
        .get(name)
        .is_some_and(|held| held.extra.contains_key(WANTED_KEY));
    set_extra(job, name, WANTED_KEY, None);
    if contained {
        let released = release(job, name)?;
        if released {
            set_extra(job, name, BASE_SHA_KEY, Some(json!(sha)));
        }
        if released || wanted {
            persist(pool, job).await?;
        }
        return Ok(Resync::Contained { released });
    }
    set_extra(job, name, BASE_SHA_KEY, Some(json!(sha)));
    let repo = super::repo_of(pool, job).await?;
    let op = Op::Merge {
        source: vcs::Branch::new(&base).map_err(|e| e.to_string())?,
        target: vcs::Branch::new(&git_branch).map_err(|e| e.to_string())?,
    };
    let id = match live_request_for(pool, repo.project_id(), &op)
        .await
        .map_err(|e| e.to_string())?
    {
        Some(id) => id,
        None => {
            if let Some(worktree) = worktree {
                let ctx = crate::tree_job::checkpoint_ctx::for_branch(job, name, false);
                crate::execution::worktree::checkpoint_for(Path::new(&worktree), &ctx)
                    .await
                    .map_err(|e| e.to_string())?;
            }
            vcs::submit(pool, &repo, &op, Origin::Daemon)
                .await
                .map_err(|e| e.to_string())?
        }
    };
    set_extra(job, name, REQUEST_KEY, Some(json!(id)));
    persist(pool, job).await?;
    Ok(Resync::Queued(id))
}

fn restore(job: &mut TreeJob, name: &str, branch: Option<crate::tree_job::model::Branch>) {
    if let Some(branch) = branch {
        job.manifest.branches.insert(name.to_owned(), branch);
    }
}

async fn settle(
    state: &AppState,
    job: &mut TreeJob,
    name: &str,
    id: i64,
    parks: &mut Vec<Park>,
) -> Result<(), String> {
    let pool = &state.pool;
    match settle_request(pool, id, Duration::ZERO, true)
        .await
        .map_err(|e| e.to_string())?
    {
        RequestEnd::Pending => {
            // A request that left the queue without an answer is not waited on for ever.
            if !request_is_live(pool, id).await.map_err(|e| e.to_string())? {
                set_extra(job, name, REQUEST_KEY, None);
                persist(pool, job).await?;
            }
            Ok(())
        }
        RequestEnd::Succeeded(_) => {
            set_extra(job, name, REQUEST_KEY, None);
            release(job, name)?;
            persist(pool, job).await
        }
        RequestEnd::Failed { reason, .. } => {
            set_extra(job, name, REQUEST_KEY, None);
            let reason = format!("merging the base into the branch failed: {reason}");
            let base = job.manifest.feature_branch.clone();
            resolve(state, job, name, id, &base, reason, parks).await
        }
    }
}

/// Hands a conflicting merge of `source` to the resolver, and parks the branch when none starts.
async fn resolve(
    state: &AppState,
    job: &mut TreeJob,
    name: &str,
    id: i64,
    source: &str,
    reason: String,
    parks: &mut Vec<Park>,
) -> Result<(), String> {
    let pool = &state.pool;
    set_extra(job, name, "conflict_request_id", Some(json!(id)));
    let Some(node) = job
        .manifest
        .branches
        .get(name)
        .and_then(|held| held.node_id.clone())
    else {
        tracing::warn!(job = %job.id, branch = %name, %reason, "no node to resolve it");
        return persist(pool, job).await;
    };
    // A resolve-conflict run cannot merge a ref that is gone: park naming it instead.
    if let Err(missing) = crate::tree_job::feature_ref::ensure(job).await {
        persist(pool, job).await?;
        parks.push((node, missing));
        return Ok(());
    }
    // The resolver's run starts from `red`. When no run starts, the branch goes back to what it
    // was, hold included.
    let held_before = job.manifest.branches.get(name).cloned();
    if let Some(held) = job.manifest.branches.get_mut(name) {
        if held.state == "parked" {
            resume(held)?;
        }
        if held.state != "red" && can_transition(&held.layer, &held.state, "red") {
            apply_transition(held, "red").map_err(|e| e.to_string())?;
        }
    }
    let resolved = merge_recovery::resolve_from(state, job, name, &node, source, &reason).await;
    let resolving = match resolved {
        Ok(resolving) => resolving,
        Err(error) => {
            restore(job, name, held_before);
            return Err(error);
        }
    };
    if !resolving {
        restore(job, name, held_before);
    }
    persist(pool, job).await?;
    if !resolving {
        parks.push((node, reason));
    }
    Ok(())
}
