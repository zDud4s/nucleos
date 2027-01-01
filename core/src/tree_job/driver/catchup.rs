//! A red branch catches up with the integration branch before it is fixed, and a red that keeps
//! repeating outside the fix's diff is not fixed again.
//!
//! A branch can gate red on a failure a sibling already fixed on the feature branch. So `red()`
//! first asks whether the branch already took the feature branch's head (by ancestry or by a
//! squash landing); if not, the feature branch is merged into the branch through the VCS queue, no fix is counted, and the branch is
//! re-gated. A conflicting catch-up goes to `merge_recovery::resolve_in_tree`.
//!
//! The feature branch itself goes stale while the tree runs: a fix landed on the integration branch
//! after the tree opened never reaches it, and a leaf has no merge route of its own. So before the
//! feature branch is merged into a leaf, the integration branch is merged into the feature branch
//! through the same queue. That merge failing (a conflict) leaves the feature branch untouched and
//! the catch-up carries on without it; nothing is forced.
//!
//! A red whose build broke (a compile error or a clippy lint, and no failed test) is the branch's
//! code to fix, not drift to merge away: it takes no catch-up and goes to the fix ladder.
//!
//! Each red also records the sorted ids of its failed tests. The same ids twice in a row, with the
//! fix's diff touching none of those tests' files or modules, mean the fixes are not reaching the
//! failure, so the owner is asked instead of spending another fix.

use std::path::Path;
use std::time::Duration;

use serde_json::{Value, json};

use super::{Park, git, persist, red_hold};
use crate::execution::git_exec::{OPERATION_TIMEOUT, is_landed};
use crate::execution::vcs::{self, Op, Origin};
use crate::state::AppState;
use crate::tree_job::engine::apply_transition;
use crate::tree_job::landing::{
    RequestEnd, live_request_for, request_is_live, settle_request, stored_request_id,
};
use crate::tree_job::merge_recovery;
use crate::tree_job::model::Branch;
use crate::tree_job::store::TreeJob;

const REQUEST_KEY: &str = "catchup_request_id";
const ATTEMPTS_KEY: &str = "catchup_attempts";
/// The queued merge of the integration branch into the feature branch, and the tries spent on it.
pub(super) const BASE_REQUEST_KEY: &str = "catchup_base_request_id";
const BASE_ATTEMPTS_KEY: &str = "catchup_base_attempts";
/// The integration sha [`follow_integration`] last acted on.
const FOLLOWED_KEY: &str = "resync_integration_sha";
const SIGNATURE_KEY: &str = "red_signature";
const SIGNATURE_HEAD_KEY: &str = "red_signature_head";
/// The gate's record of the last red's failed tests, `{group: [ids]}` (see `gate.rs`).
const FAILED_KEY: &str = "gate_red_tests";
/// Catch-up merges tried per branch before the fix path takes over regardless.
const MAX_CATCHUPS: i64 = 3;

/// What `red()` does next.
pub(super) enum Outcome {
    /// Nothing for this module to do: carry on with the fix ladder.
    Proceed,
    /// The tick is spent (a catch-up is queued, settled or parked); `red()` returns.
    Handled,
}

pub(super) fn git_ref(name: &str) -> String {
    format!("refs/heads/{name}")
}

/// True when the branch lacks commits the feature branch has. Fails open: a missing ref, a branch
/// with no git name or a git error say "not behind", so the fix path is never blocked by this check.
pub(super) async fn behind_feature(job: &TreeJob, branch: &Branch) -> bool {
    let Some(git_branch) = branch.git_branch.as_deref() else {
        return false;
    };
    let feature = &job.manifest.feature_branch;
    if feature.is_empty() {
        return false;
    }
    // A missing ref must be answered "not behind" here, or a merge from a nonexistent source is
    // queued.
    let feature_ref = git_ref(feature);
    let verify = ["rev-parse", "--verify", "--quiet", feature_ref.as_str()];
    if git(&job.manifest.project_root, &verify).await.is_err() {
        return false;
    }
    let root = Path::new(&job.manifest.project_root);
    let deadline = std::time::Instant::now() + OPERATION_TIMEOUT;
    matches!(
        is_landed(root, &git_ref(feature), &git_ref(git_branch), deadline).await,
        Ok(false)
    )
}

/// The integration branch's name when it exists, differs from the feature branch and has commits the
/// feature branch lacks. Fails open (`None`) on a missing ref or a git error.
pub(super) async fn base_ahead_of_feature(job: &TreeJob) -> Option<String> {
    let feature = job.manifest.feature_branch.as_str();
    if feature.is_empty() {
        return None;
    }
    let root = job.manifest.project_root.as_str();
    let (base, _) = crate::tree_job::open::project_tree_config(root).await;
    if base == feature {
        return None;
    }
    for name in [base.as_str(), feature] {
        let reference = git_ref(name);
        if git(
            root,
            &["rev-parse", "--verify", "--quiet", reference.as_str()],
        )
        .await
        .is_err()
        {
            return None;
        }
    }
    let deadline = std::time::Instant::now() + OPERATION_TIMEOUT;
    match is_landed(
        Path::new(root),
        &git_ref(&base),
        &git_ref(feature),
        deadline,
    )
    .await
    {
        Ok(false) => Some(base),
        _ => None,
    }
}

/// Brings the integration branch into the feature branch through the queue. `Ok(true)` = a merge is
/// queued or still running and the tick is spent; `Ok(false)` = nothing (more) to do, carry on.
async fn catch_up_feature(state: &AppState, job: &mut TreeJob, name: &str) -> Result<bool, String> {
    let pool = &state.pool;
    let Some(branch) = job.manifest.branches.get(name) else {
        return Ok(false);
    };
    if let Some(id) = stored_request_id(branch, BASE_REQUEST_KEY) {
        let end = settle_request(pool, id, Duration::ZERO, true)
            .await
            .map_err(|e| e.to_string())?;
        if matches!(end, RequestEnd::Pending)
            && request_is_live(pool, id).await.map_err(|e| e.to_string())?
        {
            return Ok(true);
        }
        // A conflict is never carried over: `resync::pending_step` hands it to the resolver, and
        // the branch is not gated on the stale feature branch meanwhile.
        let failed = matches!(end, RequestEnd::Failed { .. });
        if let RequestEnd::Failed { reason, .. } = &end {
            tracing::warn!(job = %job.id, %reason, "merging the integration branch into the feature branch failed");
            let conflict = json!([id, reason]);
            set_extra(
                job,
                name,
                super::resync::INTEGRATION_CONFLICT_KEY,
                Some(conflict),
            );
        }
        set_extra(job, name, BASE_REQUEST_KEY, None);
        persist(pool, job).await?;
        return Ok(failed);
    }
    let attempts = branch
        .extra
        .get(BASE_ATTEMPTS_KEY)
        .and_then(Value::as_i64)
        .unwrap_or(0);
    if attempts >= MAX_CATCHUPS {
        return Ok(false);
    }
    let Some(base) = base_ahead_of_feature(job).await else {
        return Ok(false);
    };
    let repo = super::repo_of(pool, job).await?;
    let op = Op::Merge {
        source: vcs::Branch::new(&base).map_err(|e| e.to_string())?,
        target: vcs::Branch::new(&job.manifest.feature_branch).map_err(|e| e.to_string())?,
    };
    let id = match live_request_for(pool, repo.project_id(), &op)
        .await
        .map_err(|e| e.to_string())?
    {
        Some(id) => id,
        None => vcs::submit(pool, &repo, &op, Origin::Daemon)
            .await
            .map_err(|e| e.to_string())?,
    };
    set_extra(job, name, BASE_REQUEST_KEY, Some(json!(id)));
    set_extra(job, name, BASE_ATTEMPTS_KEY, Some(json!(attempts + 1)));
    persist(pool, job).await?;
    Ok(true)
}

pub(super) fn set_extra(job: &mut TreeJob, name: &str, key: &str, value: Option<Value>) {
    if let Some(held) = job.manifest.branches.get_mut(name) {
        match value {
            Some(value) => held.extra.insert(key.to_owned(), value),
            None => held.extra.remove(key),
        };
    }
}

/// [`catch_up_feature`] for a held branch: one merge per integration sha, however many catch-ups the
/// branch has already spent. `Ok(true)` = the tick is spent.
pub(super) async fn follow_integration(
    state: &AppState,
    job: &mut TreeJob,
    name: &str,
) -> Result<bool, String> {
    let Some(branch) = job.manifest.branches.get(name) else {
        return Ok(false);
    };
    if stored_request_id(branch, BASE_REQUEST_KEY).is_none() {
        let seen = branch.extra.get(FOLLOWED_KEY).cloned();
        let root = job.manifest.project_root.clone();
        let (base, _) = crate::tree_job::open::project_tree_config(&root).await;
        let Ok(tip) = git(&root, &["rev-parse", "--verify", &git_ref(&base)]).await else {
            return Ok(false);
        };
        let tip = json!(tip.trim());
        if seen.as_ref() == Some(&tip) {
            return Ok(false);
        }
        set_extra(job, name, FOLLOWED_KEY, Some(tip));
        set_extra(job, name, BASE_ATTEMPTS_KEY, None);
        persist(&state.pool, job).await?;
    }
    catch_up_feature(state, job, name).await
}

/// The integration sha a blocked leaf was last caught up against (one catch-up per node per sha).
const BLOCKED_SHA_KEY: &str = "blocked_catchup_sha";
/// Set while a catch-up for a blocked leaf runs: when it ends the node is started again.
const BLOCKED_RELAUNCH_KEY: &str = "blocked_catchup_relaunch";
/// The launch key prefix of the relaunch after a catch-up.
const BLOCKED_KEY_PREFIX: &str = "base-catchup-";
const BLOCKED_SUFFIX: &str = "\n\nThe daemon merged the integration branch into your branch: the base is current now. Carry on with your task.";

/// A node whose run ended `blocked` on a stale base: decided from git state, never from the handoff.
/// The integration branch ahead of the feature branch, or the leaf behind it, is caught up through
/// the queue, and the node starts again with no rescue spent and no decision opened. At most one
/// catch-up per integration sha. `Ok(true)` = the tick is spent; `Ok(false)` = take the normal path.
pub(super) async fn on_blocked(
    state: &AppState,
    job: &mut TreeJob,
    name: &str,
    node: &str,
    run: &str,
    parks: &mut Vec<Park>,
) -> Result<bool, String> {
    // The root tops the branch and has no leaf branch of its own to catch up.
    if node == job.root_node_id {
        return Ok(false);
    }
    let Some(branch) = job.manifest.branches.get(name) else {
        return Ok(false);
    };
    let pending = stored_request_id(branch, REQUEST_KEY).is_some()
        || stored_request_id(branch, BASE_REQUEST_KEY).is_some();
    let relaunch_due = branch.extra.contains_key(BLOCKED_RELAUNCH_KEY);
    if !pending && relaunch_due {
        return relaunch_after(state, job, name, node, run).await;
    }
    if !pending {
        let root = job.manifest.project_root.clone();
        let (base, _) = crate::tree_job::open::project_tree_config(&root).await;
        let Ok(tip) = git(&root, &["rev-parse", "--verify", &git_ref(&base)]).await else {
            return Ok(false);
        };
        let tip = json!(tip.trim());
        if branch.extra.get(BLOCKED_SHA_KEY) == Some(&tip) {
            return Ok(false);
        }
        if base_ahead_of_feature(job).await.is_none() && !behind_feature(job, branch).await {
            return Ok(false);
        }
        set_extra(job, name, BLOCKED_SHA_KEY, Some(tip));
        // A fresh sha is a fresh allowance for the merges `catch_up` counts.
        set_extra(job, name, ATTEMPTS_KEY, None);
        set_extra(job, name, BASE_ATTEMPTS_KEY, None);
    }
    let conflict_before = job.manifest.branches[name]
        .extra
        .get("conflict_request_id")
        .cloned();
    let parked_before = parks.len();
    let outcome = catch_up(state, job, name, node, parks).await?;
    let conflicted =
        job.manifest.branches[name].extra.get("conflict_request_id") != conflict_before.as_ref();
    match outcome {
        // A conflict is the resolver's (or the owner's): the node is not started over it.
        Outcome::Handled if conflicted || parks.len() > parked_before => {
            set_extra(job, name, BLOCKED_RELAUNCH_KEY, None);
            persist(&state.pool, job).await?;
            Ok(true)
        }
        Outcome::Handled => {
            set_extra(job, name, BLOCKED_RELAUNCH_KEY, Some(json!(true)));
            persist(&state.pool, job).await?;
            Ok(true)
        }
        // Nothing (more) to merge: a catch-up that ran to its end starts the node again.
        Outcome::Proceed if relaunch_due || pending => {
            relaunch_after(state, job, name, node, run).await
        }
        Outcome::Proceed => Ok(false),
    }
}

async fn relaunch_after(
    state: &AppState,
    job: &mut TreeJob,
    name: &str,
    node: &str,
    run: &str,
) -> Result<bool, String> {
    let key = format!("{BLOCKED_KEY_PREFIX}{run}");
    let suffix = crate::tree_job::prompt_builder::suffix(
        crate::tree_job::prompt_builder::LaunchKind::Relaunch,
        BLOCKED_SUFFIX.to_owned(),
    );
    match crate::tree_job::open::relaunch_node(state, node, run, &key, Some(&suffix)).await {
        Ok(_) => {}
        // The exec cap refused: nothing started, so the relaunch stays due for a later sweep.
        Err(error) if crate::tree_job::rescue::is_exec_refusal(&error) => return Ok(true),
        Err(error) => {
            tracing::warn!(job = %job.id, node, %error, "could not start the node after its catch-up: the normal path takes over");
            set_extra(job, name, BLOCKED_RELAUNCH_KEY, None);
            persist(&state.pool, job).await?;
            return Ok(false);
        }
    }
    set_extra(job, name, BLOCKED_RELAUNCH_KEY, None);
    persist(&state.pool, job).await?;
    Ok(true)
}

/// The reason a red, unchanged branch skips its catch-up: it holds for the feature branch's delta and
/// for the integration branch's, when that is another branch.
async fn unchanged_red(job: &TreeJob, name: &str) -> Option<String> {
    let feature = job.manifest.feature_branch.as_str();
    if feature.is_empty() {
        return None;
    }
    let reason = red_hold::skip_reason(job, name, feature).await?;
    let (base, _) = crate::tree_job::open::project_tree_config(&job.manifest.project_root).await;
    if base != feature {
        // The integration branch's delta is the meaningful one: report its reason.
        return red_hold::skip_reason(job, name, &base).await;
    }
    Some(reason)
}

/// Settles a queued catch-up, or queues one when the branch is behind. See the module doc.
pub(super) async fn catch_up(
    state: &AppState,
    job: &mut TreeJob,
    name: &str,
    node: &str,
    parks: &mut Vec<Park>,
) -> Result<Outcome, String> {
    let pool = &state.pool;
    let Some(branch) = job.manifest.branches.get(name) else {
        return Ok(Outcome::Proceed);
    };
    if let Some(id) = stored_request_id(branch, REQUEST_KEY) {
        return settle(state, job, name, node, id, parks).await;
    }
    // `behind_feature` fails open on a missing ref, and a merge of a missing ref would conflict.
    if let Err(reason) = crate::tree_job::feature_ref::ensure(job).await {
        parks.push((node.to_owned(), reason));
        return Ok(Outcome::Handled);
    }
    // A red branch with no commit of its own since its red gate is not re-gated because the base
    // moved, unless the move touches the failure's signature (`red_hold`).
    if let Some(reason) = unchanged_red(job, name).await {
        tracing::info!(job = %job.id, branch = %name, %reason, "catch-up skipped");
        if job
            .manifest
            .branches
            .get(name)
            .and_then(|b| b.extra.get(red_hold::SKIPPED_KEY))
            != Some(&json!(reason))
        {
            set_extra(job, name, red_hold::SKIPPED_KEY, Some(json!(reason)));
            persist(pool, job).await?;
        }
        return Ok(Outcome::Proceed);
    }
    if job
        .manifest
        .branches
        .get(name)
        .is_some_and(|b| b.extra.contains_key(red_hold::SKIPPED_KEY))
    {
        set_extra(job, name, red_hold::SKIPPED_KEY, None);
        persist(pool, job).await?;
    }
    // A merge already queued is still settled; only a new one is refused.
    if job.manifest.branches.get(name).is_some_and(|b| {
        b.state == "red" && build_red(b) && stored_request_id(b, BASE_REQUEST_KEY).is_none()
    }) {
        return Ok(Outcome::Proceed);
    }
    if catch_up_feature(state, job, name).await? {
        return Ok(Outcome::Handled);
    }
    let Some(branch) = job.manifest.branches.get(name) else {
        return Ok(Outcome::Proceed);
    };
    if !behind_feature(job, branch).await {
        return Ok(Outcome::Proceed);
    }
    if queue_feature_merge(state, job, name, REQUEST_KEY).await? {
        Ok(Outcome::Handled)
    } else {
        Ok(Outcome::Proceed)
    }
}

/// Queues the merge of the feature branch into the branch, as the daemon, and stores its request id
/// under `request_key`. The branch's worktree is checkpointed first, and the merge spends one of the
/// branch's `MAX_CATCHUPS`. `Ok(false)` = nothing queued: the allowance is spent or the branch has no
/// git name.
pub(super) async fn queue_feature_merge(
    state: &AppState,
    job: &mut TreeJob,
    name: &str,
    request_key: &str,
) -> Result<bool, String> {
    let pool = &state.pool;
    let Some(branch) = job.manifest.branches.get(name) else {
        return Ok(false);
    };
    let attempts = branch
        .extra
        .get(ATTEMPTS_KEY)
        .and_then(Value::as_i64)
        .unwrap_or(0);
    if attempts >= MAX_CATCHUPS {
        return Ok(false);
    }
    let Some(git_branch) = branch.git_branch.clone() else {
        return Ok(false);
    };
    let worktree = branch.worktree.clone();
    let repo = super::repo_of(pool, job).await?;
    let op = Op::Merge {
        source: vcs::Branch::new(&job.manifest.feature_branch).map_err(|e| e.to_string())?,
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
    set_extra(job, name, request_key, Some(json!(id)));
    set_extra(job, name, ATTEMPTS_KEY, Some(json!(attempts + 1)));
    persist(pool, job).await?;
    Ok(true)
}

async fn settle(
    state: &AppState,
    job: &mut TreeJob,
    name: &str,
    node: &str,
    id: i64,
    parks: &mut Vec<Park>,
) -> Result<Outcome, String> {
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
            Ok(Outcome::Handled)
        }
        RequestEnd::Succeeded(_) => {
            // No launch row is written, so the fix counter does not move: `at_work` re-gates the
            // merged head on the next tick.
            set_extra(job, name, REQUEST_KEY, None);
            set_extra(job, name, SIGNATURE_KEY, None);
            set_extra(job, name, SIGNATURE_HEAD_KEY, None);
            let held = job
                .manifest
                .branches
                .get_mut(name)
                .ok_or("branch vanished")?;
            // A blocked leaf (`on_blocked`) is caught up in its working state, which stays.
            if held.state == "red" {
                apply_transition(held, "fixing").map_err(|e| e.to_string())?;
            }
            persist(pool, job).await?;
            Ok(Outcome::Handled)
        }
        RequestEnd::Failed { reason, .. } => {
            set_extra(job, name, REQUEST_KEY, None);
            set_extra(job, name, "conflict_request_id", Some(json!(id)));
            let reason = format!(
                "merging {} into the branch to catch it up failed: {reason}",
                job.manifest.feature_branch
            );
            // A resolve-conflict run cannot merge a ref that is gone: park naming it instead.
            if let Err(missing) = crate::tree_job::feature_ref::ensure(job).await {
                persist(pool, job).await?;
                parks.push((node.to_owned(), missing));
                return Ok(Outcome::Handled);
            }
            if merge_recovery::resolve_in_tree(state, job, name, node, &reason).await? {
                persist(pool, job).await?;
            } else {
                persist(pool, job).await?;
                parks.push((node.to_owned(), reason));
            }
            Ok(Outcome::Handled)
        }
    }
}

/// True when the last red gate broke in the build: its output carries a rustc error or cargo's
/// "could not compile" (which a denied clippy lint ends with too) and it names no failed test. Read
/// from the gate entry itself: `FAILED_KEY` outlives a red of the build step.
pub(super) fn build_red(branch: &Branch) -> bool {
    let Some(entry) = branch.gates.last() else {
        return false;
    };
    if entry.get("verdict").and_then(Value::as_str) != Some("red") {
        return false;
    }
    let no_failed_test = entry
        .get("failed_tests")
        .and_then(Value::as_array)
        .is_none_or(Vec::is_empty);
    no_failed_test
        && ["failures", "log_tail"]
            .iter()
            .filter_map(|key| entry.get(*key).and_then(Value::as_str))
            .flat_map(str::lines)
            .any(|line| {
                line.contains("could not compile") || line.trim_start().starts_with("error[E")
            })
}

/// The sorted failed test ids of the last red gate, empty when none were recorded.
pub(super) fn signature_of(branch: &Branch) -> Vec<String> {
    let mut ids: Vec<String> = branch
        .extra
        .get(FAILED_KEY)
        .and_then(Value::as_object)
        .into_iter()
        .flat_map(|groups| groups.values())
        .filter_map(Value::as_array)
        .flatten()
        .filter_map(|id| id.as_str().map(str::to_owned))
        .collect();
    ids.sort();
    ids.dedup();
    ids
}

/// Words of a test id or a file path that can name a module: `a::b::c`, `dir/file.rs`, `a b`.
fn words(text: &str) -> Vec<String> {
    text.split(|c: char| !(c.is_alphanumeric() || c == '_' || c == '-'))
        .filter(|word| !word.is_empty())
        .map(str::to_lowercase)
        .collect()
}

/// True when a changed file is one of the failing tests' files or modules: the file's stem is a
/// segment of a failed id, or the id names the file's path. `mod`, `lib`, `main` and the like name
/// no module, so they never match on their own.
pub(super) fn diff_touches(changed: &[String], ids: &[String]) -> bool {
    const GENERIC: [&str; 7] = ["mod", "lib", "main", "index", "src", "tests", "test"];
    changed.iter().any(|file| {
        let path = file.replace('\\', "/").to_lowercase();
        let stem = Path::new(&path)
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("")
            .to_owned();
        ids.iter().any(|id| {
            let id = id.replace('\\', "/").to_lowercase();
            id.contains(&path)
                || (!stem.is_empty()
                    && !GENERIC.contains(&stem.as_str())
                    && words(&id).contains(&stem))
        })
    })
}

/// Records this red's signature and, when it repeats outside the diff of the fix that ran since,
/// parks the branch instead of spending another fix. `Ok(true)` = parked.
pub(super) async fn repeated_red(
    state: &AppState,
    job: &mut TreeJob,
    name: &str,
    node: &str,
    parks: &mut Vec<Park>,
) -> Result<bool, String> {
    let Some(branch) = job.manifest.branches.get(name) else {
        return Ok(false);
    };
    let ids = signature_of(branch);
    // A build red ran no test: the ids on record are an earlier red's.
    if ids.is_empty() || build_red(branch) {
        return Ok(false);
    }
    let Some(git_branch) = branch.git_branch.clone() else {
        return Ok(false);
    };
    let signature = ids.join("\n");
    let previous = branch
        .extra
        .get(SIGNATURE_KEY)
        .and_then(Value::as_str)
        .map(str::to_owned);
    let previous_head = branch
        .extra
        .get(SIGNATURE_HEAD_KEY)
        .and_then(Value::as_str)
        .map(str::to_owned);
    let root = job.manifest.project_root.clone();
    let head = git(&root, &["rev-parse", &git_ref(&git_branch)]).await.ok();

    let repeated_outside = match (&previous, &previous_head, &head) {
        (Some(prev), Some(prev_head), Some(head)) if *prev == signature => {
            let range = format!("{prev_head}..{head}");
            match git(&root, &["diff", "--name-only", &range]).await {
                Ok(listing) => {
                    let changed: Vec<String> = listing.lines().map(str::to_owned).collect();
                    !diff_touches(&changed, &ids)
                }
                Err(_) => false,
            }
        }
        _ => false,
    };

    set_extra(job, name, SIGNATURE_KEY, Some(json!(signature)));
    set_extra(job, name, SIGNATURE_HEAD_KEY, head.map(Value::from));
    persist(&state.pool, job).await?;
    if repeated_outside {
        parks.push((
            node.to_owned(),
            format!(
                "the same tests failed again and they are outside your diff: {}",
                ids.join(", ")
            ),
        ));
    }
    Ok(repeated_outside)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn v(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| (*s).to_owned()).collect()
    }

    #[test]
    fn a_diff_in_the_failing_module_counts_as_touching_it() {
        let ids = v(&["tree_job::gate::tests::red_is_recorded"]);
        assert!(diff_touches(&v(&["core/src/tree_job/gate.rs"]), &ids));
        assert!(!diff_touches(&v(&["core/src/tree_job/landing.rs"]), &ids));
        assert!(!diff_touches(&v(&["core/src/tree_job/mod.rs"]), &ids));
    }
}
