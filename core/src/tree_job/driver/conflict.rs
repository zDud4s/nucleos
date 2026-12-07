//! Conflict bookkeeping of a branch merge: the attempts the resolver was given, the grace stamp of
//! an unclaimed conflict, and the park of one nobody picked up.

use std::time::Duration;

use chrono::Utc;
use serde_json::Value;

use super::{Park, RESOLVER_GRACE, now, persist};
use crate::state::AppState;
use crate::tree_job::landing::{MergeSettlement, settle_merge};
use crate::tree_job::merge_recovery;
use crate::tree_job::store::TreeJob;

/// How many merge requests of the branch the conflict resolver was given so far.
pub(super) fn conflict_attempts(job: &TreeJob, name: &str) -> i64 {
    job.manifest
        .branches
        .get(name)
        .and_then(|branch| branch.extra.get("conflict_attempts"))
        .and_then(Value::as_i64)
        .unwrap_or(0)
}

/// Stamps `conflict_since` (RFC 3339) on a branch whose conflict is left to the resolver, keeping it
/// across passes for the same merge request (`conflict_request_id`) and renewing it for a new one.
/// Returns `(stamped, overdue)`: whether a stamp was written, and whether the conflict has waited
/// past [`RESOLVER_GRACE`].
fn note_unclaimed_conflict(job: &mut TreeJob, name: &str) -> (bool, bool) {
    let Some(branch) = job.manifest.branches.get_mut(name) else {
        return (false, false);
    };
    let request = branch.extra.get("conflict_request_id").cloned();
    let since = branch
        .extra
        .get("conflict_since")
        .and_then(Value::as_str)
        .and_then(|text| chrono::DateTime::parse_from_rfc3339(text).ok());
    let same = branch.extra.get("conflict_since_request") == request.as_ref();
    if let Some(since) = since
        && same
    {
        let late = (Utc::now() - since.with_timezone(&Utc))
            .to_std()
            .is_ok_and(|waited| waited > RESOLVER_GRACE);
        return (false, late);
    }
    branch
        .extra
        .insert("conflict_since".to_owned(), Value::from(now()));
    match request {
        Some(request) => branch
            .extra
            .insert("conflict_since_request".to_owned(), request),
        None => branch.extra.remove("conflict_since_request"),
    };
    (true, false)
}

/// A conflict left to the resolver that no resolver run picked up within [`RESOLVER_GRACE`] (quota
/// pause, kill switch, resolver loop down) is claimed, so a late resolver never spends on it, and
/// resolved inside the tree by a resolve-conflict run of the branch's node (`merge_recovery`); the
/// owner is asked only when that cannot run. Inside the grace it only keeps the stamp.
pub(super) async fn park_if_unclaimed(
    state: &AppState,
    job: &mut TreeJob,
    name: &str,
    node: Option<&str>,
    reason: &str,
    parks: &mut Vec<Park>,
) -> Result<(), String> {
    let pool = &state.pool;
    let (stamped, overdue) = note_unclaimed_conflict(job, name);
    if !overdue {
        if stamped {
            persist(pool, job).await?;
        }
        return Ok(());
    }
    // One owner per conflict: the resolver loop still has a live run or attempts on the request.
    let requested = job
        .manifest
        .branches
        .get(name)
        .and_then(|branch| branch.extra.get("conflict_request_id"))
        .and_then(Value::as_i64);
    if let Some(requested) = requested
        && crate::tree_job::land_resolver::resolver_owns(pool, requested).await
    {
        return Ok(());
    }
    if let Some(branch) = job.manifest.branches.get_mut(name) {
        branch.extra.remove("conflict_since");
        branch.extra.remove("conflict_since_request");
    }
    let settled = settle_merge(pool, job, name, Duration::ZERO, true)
        .await
        .map_err(|e| e.to_string())?;
    if let MergeSettlement::NotMerged { reason: queue_said } = &settled
        && let Some(node) = node
    {
        // The tree resolves it itself with a resolve-conflict run; the owner is asked only
        // when that cannot start or its attempts are spent.
        if merge_recovery::resolve_in_tree(state, job, name, node, queue_said).await? {
            return Ok(());
        }
        let ran = match requested {
            Some(requested) => crate::tree_job::land_resolver::history(pool, requested).await,
            None => None,
        };
        let said = match ran {
            Some(ran) => format!("The merge of branch {name} conflicts and {ran}: {reason}"),
            None => format!(
                "The merge of branch {name} conflicts and no resolver started within {} minutes: {reason}",
                RESOLVER_GRACE.as_secs() / 60
            ),
        };
        parks.push((node.to_owned(), said));
    }
    Ok(())
}
