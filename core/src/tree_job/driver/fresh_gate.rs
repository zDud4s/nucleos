//! A branch is brought up to the last green integration branch before its gate starts, once per
//! integration sha.
//!
//! Without this a branch only catches up after a red gate, so it spends a whole gate failing on what
//! the integration branch already fixed. With `fresh_before_gate` on, `before_gate` runs where the
//! driver would spawn the gate: when the integration tip is green (no master-red ticket, no red in the
//! post-land gate, and the tip is the post-land gate's `last_green_sha` or `covered_sha`) and the
//! branch is behind, the integration branch is merged into the feature branch (`follow_integration`)
//! and the feature branch into the branch (`queue_feature_merge`), both through the VCS queue. That
//! second merge spends one of the branch's catch-ups.
//!
//! Each hop is first simulated with `git merge-tree --write-tree`. A predicted conflict, a dirty
//! worktree or a spent allowance records why under `pregate_skipped`, and the gate runs as it would
//! have without this module: nothing here escalates. `pregate_sha` records the integration sha the
//! branch was last brought up to (or skipped at), so each sha is tried once.

use std::time::Duration;

use serde_json::{Value, json};

use super::catchup::{
    BASE_REQUEST_KEY, base_ahead_of_feature, behind_feature, follow_integration, git_ref,
    queue_feature_merge, set_extra,
};
use super::resync::base_green;
use super::{Park, git, persist};
use crate::state::AppState;
use crate::tree_job::landing::{RequestEnd, request_is_live, settle_request, stored_request_id};
use crate::tree_job::store::TreeJob;

/// The integration sha the branch was last brought up to, or skipped at.
const SHA_KEY: &str = "pregate_sha";
/// Why the last attempt left the branch as it was (one line); absent when it did not.
const SKIPPED_KEY: &str = "pregate_skipped";
/// The queued merge of the feature branch into the branch.
const REQUEST_KEY: &str = "pregate_request_id";

/// Brings the branch up to the integration branch before its gate. `Ok(true)` = a merge is queued or
/// still running and the tick is spent; `Ok(false)` = nothing (more) to do, start the gate.
pub(super) async fn before_gate(
    state: &AppState,
    job: &mut TreeJob,
    name: &str,
    _parks: &mut Vec<Park>,
) -> Result<bool, String> {
    let root = job.manifest.project_root.clone();
    let queued = job
        .manifest
        .branches
        .get(name)
        .is_some_and(|branch| stored_request_id(branch, REQUEST_KEY).is_some());
    // A merge already queued is settled even if the key was switched off meanwhile: the gate
    // must not start on a branch that merge is still rewriting.
    if !queued && !crate::tree_job::open::project_fresh_before_gate(&root).await {
        return Ok(false);
    }
    let (base, _) = crate::tree_job::open::project_tree_config(&root).await;
    let Ok(tip) = git(&root, &["rev-parse", "--verify", &git_ref(&base)]).await else {
        return Ok(false);
    };
    let Some(branch) = job.manifest.branches.get(name) else {
        return Ok(false);
    };
    if let Some(id) = stored_request_id(branch, REQUEST_KEY) {
        return settle(state, job, name, id, &tip).await;
    }
    if branch.extra.get(SHA_KEY).and_then(Value::as_str) == Some(tip.as_str()) {
        return Ok(false);
    }
    let Some(git_branch) = branch.git_branch.clone() else {
        return Ok(false);
    };
    let worktree = branch.worktree.clone();
    let base_pending = stored_request_id(branch, BASE_REQUEST_KEY).is_some();
    // Not recorded: a red or not yet judged tip is looked at again.
    if !tip_is_green(state, job, name, &tip).await {
        return Ok(false);
    }
    if crate::tree_job::feature_ref::ensure(job).await.is_err() {
        return Ok(false);
    }
    // A merge of the integration branch into the feature branch is settled before anything else.
    if base_pending && follow_integration(state, job, name).await? {
        return Ok(true);
    }
    let base_ahead = base_ahead_of_feature(job).await.is_some();
    if !base_ahead && !behind(job, name).await {
        return record(state, job, name, &tip, None).await;
    }
    if let Some(path) = worktree.as_deref() {
        // Unreadable counts as dirty: the branch is left alone.
        if !matches!(git(path, &["status", "--porcelain"]).await, Ok(status) if status.is_empty()) {
            let reason = "the worktree has uncommitted changes".to_owned();
            return record(state, job, name, &tip, Some(reason)).await;
        }
    }
    let feature = job.manifest.feature_branch.clone();
    if let Some(reason) = predicted_conflict(&root, &base, &feature, &git_branch, base_ahead).await
    {
        return record(state, job, name, &tip, Some(reason)).await;
    }
    if follow_integration(state, job, name).await? {
        return Ok(true);
    }
    if !behind(job, name).await {
        return record(state, job, name, &tip, None).await;
    }
    if queue_feature_merge(state, job, name, REQUEST_KEY).await? {
        return Ok(true);
    }
    let reason = "no catch-up is left for this branch".to_owned();
    record(state, job, name, &tip, Some(reason)).await
}

async fn behind(job: &TreeJob, name: &str) -> bool {
    match job.manifest.branches.get(name) {
        Some(branch) => behind_feature(job, branch).await,
        None => false,
    }
}

/// Whether `tip` is a sha the post-land gate judged green and nothing recorded says it is red.
/// Fails safe: unreadable state reads as "not green".
async fn tip_is_green(state: &AppState, job: &TreeJob, name: &str, tip: &str) -> bool {
    if !base_green(state, job, name).await.unwrap_or(false) {
        return false;
    }
    let Some(project) = job.project_id.as_deref() else {
        return false;
    };
    match crate::verify::postgate::load(&state.pool, project).await {
        Ok(Some(gate)) => [gate.last_green_sha, gate.covered_sha]
            .into_iter()
            .flatten()
            .any(|green| green == tip),
        _ => false,
    }
}

/// The reason a hop would conflict, from `git merge-tree --write-tree` (it writes no ref and no
/// working file). The merges that will happen are the integration branch into the feature branch and
/// the feature branch into the branch; the branch is also tried against the integration branch
/// directly, which is what its head holds once both are done. A git that cannot simulate counts as a
/// conflict.
async fn predicted_conflict(
    root: &str,
    base: &str,
    feature: &str,
    branch: &str,
    base_ahead: bool,
) -> Option<String> {
    let mut hops = vec![(branch, feature)];
    if base_ahead {
        hops.push((feature, base));
        hops.push((branch, base));
    }
    for (ours, theirs) in hops {
        let (ours_ref, theirs_ref) = (git_ref(ours), git_ref(theirs));
        let args = [
            "merge-tree",
            "--write-tree",
            ours_ref.as_str(),
            theirs_ref.as_str(),
        ];
        if git(root, &args).await.is_err() {
            return Some(format!("merging {theirs} into {ours} would conflict"));
        }
    }
    None
}

/// Ends the attempt for `tip`: records the sha and why the branch was left as it was, if it was.
/// Always `Ok(false)`: the gate starts.
async fn record(
    state: &AppState,
    job: &mut TreeJob,
    name: &str,
    tip: &str,
    skipped: Option<String>,
) -> Result<bool, String> {
    set_extra(job, name, SHA_KEY, Some(json!(tip)));
    set_extra(job, name, SKIPPED_KEY, skipped.map(Value::from));
    persist(&state.pool, job).await?;
    Ok(false)
}

/// Settles the queued merge of the feature branch into the branch. `Ok(true)` while it is live.
async fn settle(
    state: &AppState,
    job: &mut TreeJob,
    name: &str,
    id: i64,
    tip: &str,
) -> Result<bool, String> {
    let pool = &state.pool;
    let end = settle_request(pool, id, Duration::ZERO, true)
        .await
        .map_err(|e| e.to_string())?;
    let skipped = match end {
        RequestEnd::Pending => {
            if request_is_live(pool, id).await.map_err(|e| e.to_string())? {
                return Ok(true);
            }
            Some("the merge request left the queue without an answer".to_owned())
        }
        RequestEnd::Succeeded(_) => None,
        RequestEnd::Failed { reason, .. } => {
            let first = reason.lines().next().unwrap_or_default();
            tracing::warn!(job = %job.id, branch = name, %first, "the pre-gate merge failed: the gate runs without it");
            Some(format!("the merge failed: {first}"))
        }
    };
    set_extra(job, name, REQUEST_KEY, None);
    record(state, job, name, tip, skipped).await
}
