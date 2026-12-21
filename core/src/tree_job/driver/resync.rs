//! A branch held on a red inherited from its base takes the base again once the base is green.
//!
//! The base is the branch's merge target: its parent's git branch for a child, the feature branch
//! otherwise (which first follows the integration branch, once per integration sha). "Green" is read
//! from the two records that can start a hold: no live master-red ticket, and no unresolved red in
//! the post-land gate. A child also needs its parent not held and the parent's last gate not red.
//!
//! The merge goes through the VCS queue as the daemon, at most once per base sha. A success, or a
//! base the branch already contains, drops the hold so the branch is gated again; a failure goes to
//! `merge_recovery::resolve_in_tree`.

use std::path::Path;
use std::time::Duration;

use chrono::Utc;
use serde_json::{Value, json};

use super::catchup::{follow_integration, git_ref, set_extra};
use super::{Park, git, persist};
use crate::execution::git_exec::{OPERATION_TIMEOUT, is_landed};
use crate::execution::vcs::{self, Op, Origin};
use crate::state::AppState;
use crate::task_claims::{Status, TaskKey, store as claims};
use crate::tree_job::engine::apply_transition;
use crate::tree_job::inherited_wait;
use crate::tree_job::landing::{
    RequestEnd, live_request_for, request_is_live, settle_request, stored_request_id,
};
use crate::tree_job::merge_recovery;
use crate::tree_job::store::TreeJob;

pub(in crate::tree_job) const REQUEST_KEY: &str = "resync_request_id";
/// The base sha already resynced from: the same base is never taken twice.
const BASE_SHA_KEY: &str = "resync_base_sha";

/// What taking the base did.
#[derive(Debug, PartialEq, Eq)]
pub(in crate::tree_job) enum Resync {
    /// The merge of the base into the branch is queued or running under this request.
    Queued(i64),
    /// The branch already had the base tip: the hold is dropped and it is gated again.
    Contained,
    /// The branch is not held on an inherited red and already contains its base: nothing to do.
    NotHeld,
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
    // A branch that is not held is still merged when it is behind its base (a stale base, whatever
    // the red). That merge leaves no record on the branch: the driver settles held branches only.
    let held = inherited_wait::is_held(branch);
    if held && let Some(id) = stored_request_id(branch, REQUEST_KEY) {
        return Ok(Resync::Queued(id));
    }
    let Some(git_branch) = branch.git_branch.clone() else {
        return if held {
            Err(format!("branch {name} has no git branch"))
        } else {
            Ok(Resync::NotHeld)
        };
    };
    // A branch with no git ref yet has nothing to be behind: a non-held one is left alone.
    if !held && tip(job, &git_branch).await.is_err() {
        return Ok(Resync::NotHeld);
    }
    let worktree = branch.worktree.clone();
    let base = crate::tree_job::nesting::merge_target(&job.manifest, name)?;
    let sha = tip(job, &base).await?;
    let root = job.manifest.project_root.clone();
    let deadline = std::time::Instant::now() + OPERATION_TIMEOUT;
    let contained = is_landed(
        Path::new(&root),
        &git_ref(&base),
        &git_ref(&git_branch),
        deadline,
    )
    .await;
    // Not behind (or not checkable): nothing to merge, and nothing is recorded.
    if !held && contained.as_ref().map_or(true, |contained| *contained) {
        return Ok(Resync::NotHeld);
    }
    let contained = contained.map_err(|e| e.to_string())?;
    if held {
        set_extra(job, name, BASE_SHA_KEY, Some(json!(sha)));
    }
    if contained {
        set_extra(job, name, inherited_wait::MARKER, None);
        persist(pool, job).await?;
        return Ok(Resync::Contained);
    }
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
    if held {
        set_extra(job, name, REQUEST_KEY, Some(json!(id)));
        persist(pool, job).await?;
    }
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
            // The branch stays `gating`: without the hold the next tick gates the merged head.
            set_extra(job, name, REQUEST_KEY, None);
            set_extra(job, name, inherited_wait::MARKER, None);
            persist(pool, job).await
        }
        RequestEnd::Failed { reason, .. } => {
            set_extra(job, name, REQUEST_KEY, None);
            set_extra(job, name, "conflict_request_id", Some(json!(id)));
            let reason = format!("merging the base into the held branch failed: {reason}");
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
            // `gating` cannot step to `fixing`: the resolver's run starts from `red`. When no run
            // starts, the branch goes back to the held `gating` it was in, hold included.
            let held_before = job.manifest.branches.get(name).cloned();
            if let Some(held) = job.manifest.branches.get_mut(name) {
                apply_transition(held, "red").map_err(|e| e.to_string())?;
            }
            let resolving =
                match merge_recovery::resolve_in_tree(state, job, name, &node, &reason).await {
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
    }
}
