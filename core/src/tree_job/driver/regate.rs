//! A `red` branch whose head moved since its gate measured it is gated again on the new head.
//!
//! The gate task notes the head it is about to measure; the `red` step compares it with the
//! branch's head. The note is rewritten before the branch leaves `red`, so one head is never
//! gated twice by this path.

use std::path::Path;

use serde_json::{Value, json};

use super::catchup::{BASE_REQUEST_KEY, git_ref, set_extra};
use super::{git, node_report, persist};
use crate::state::AppState;
use crate::tree_job::engine::apply_transition;
use crate::tree_job::landing::{request_is_live, stored_request_id};
use crate::tree_job::model::Branch;
use crate::tree_job::store::{self, TreeJob};

/// The branch head the latest gate task measured (or this path sent to the gate).
const HEAD_KEY: &str = "regate_gated_head";

/// Catch-up requests are settled by the `red` step itself, which removes them.
const SETTLED_BY_RED: [&str; 2] = ["catchup_request_id", BASE_REQUEST_KEY];

/// Requests that outlive their end in the store: only a queued or running one holds the branch.
const LIVE_HOLDS: [&str; 4] = [
    "merge_request_id",
    "resync_request_id",
    "pregate_request_id",
    "conflict_request_id",
];

async fn head(job: &TreeJob, branch: &Branch) -> Option<String> {
    let name = branch.git_branch.as_deref()?;
    git(
        &job.manifest.project_root,
        &["rev-parse", "--verify", &git_ref(name)],
    )
    .await
    .ok()
    .map(|sha| sha.trim().to_owned())
}

/// The head a gate starting now measures: the worktree is checkpointed first, as the gate does.
pub(super) async fn head_to_measure(state: &AppState, job_id: &str, name: &str) -> Option<String> {
    let job = store::load(&state.pool, job_id).await.ok().flatten()?;
    let branch = job.manifest.branches.get(name)?;
    if let Some(worktree) = &branch.worktree {
        let ctx = crate::tree_job::checkpoint_ctx::for_branch(&job, name, true);
        crate::execution::worktree::checkpoint_for(Path::new(worktree), &ctx)
            .await
            .ok()?;
    }
    head(&job, branch).await
}

/// Notes the head a gate measured. The caller holds the job's lock. An unknown head drops the
/// note, so an older one never counts as a change.
pub(super) async fn remember(state: &AppState, job_id: &str, name: &str, measured: Option<String>) {
    if let Err(error) = save_head(state, job_id, name, measured).await {
        tracing::warn!(job = job_id, branch = name, %error, "could not note the gated head");
    }
}

async fn save_head(
    state: &AppState,
    job_id: &str,
    name: &str,
    measured: Option<String>,
) -> Result<(), String> {
    let Some(mut job) = store::load(&state.pool, job_id)
        .await
        .map_err(|e| e.to_string())?
    else {
        return Ok(());
    };
    set_extra(&mut job, name, HEAD_KEY, measured.map(Value::String));
    persist(&state.pool, &mut job).await
}

/// Sends a `red` branch with a new head back to `gating`. `Ok(true)` = the tick is spent. Nothing
/// happens while the node's run is live or a merge is queued for the branch.
pub(super) async fn on_new_head(
    state: &AppState,
    job: &mut TreeJob,
    name: &str,
) -> Result<bool, String> {
    let pool = &state.pool;
    let Some(branch) = job.manifest.branches.get(name) else {
        return Ok(false);
    };
    let Some(gated) = branch.extra.get(HEAD_KEY).and_then(Value::as_str) else {
        return Ok(false);
    };
    let Some(current) = head(job, branch).await else {
        return Ok(false);
    };
    if current == gated
        || SETTLED_BY_RED
            .iter()
            .any(|key| stored_request_id(branch, key).is_some())
    {
        return Ok(false);
    }
    for key in LIVE_HOLDS {
        if let Some(id) = stored_request_id(branch, key)
            && request_is_live(pool, id).await.map_err(|e| e.to_string())?
        {
            return Ok(false);
        }
    }
    if let Some(node) = &branch.node_id
        && node_report(pool, node).await?.live
    {
        return Ok(false);
    }
    tracing::info!(job = %job.id, branch = name, head = %current, "a new head on a red branch: gating it again");
    let held = job
        .manifest
        .branches
        .get_mut(name)
        .ok_or("branch vanished")?;
    apply_transition(held, "gating").map_err(|e| e.to_string())?;
    held.extra.insert(HEAD_KEY.to_owned(), json!(current));
    persist(pool, job).await?;
    Ok(true)
}
