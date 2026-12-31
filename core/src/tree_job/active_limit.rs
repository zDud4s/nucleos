//! The project-wide limit on ACTIVE trees (`tree.max_active_trees`). A tree is active from the start
//! of its first branch until it finishes; a parked tree, one blocked on an owner decision and one
//! `waiting_after` hold no slot. Like the proposals brake in [`crate::wip`], it blocks starts only:
//! it never stops running work, and it clears by itself when a tree closes. A free slot goes to the
//! waiting tree ahead in the queue (VIP lane, owner rank, older); VIP trees count too.

use std::path::Path;

use serde_json::{Value, json};
use sqlx::SqlitePool;

use super::budget::Admission;
use super::model::JOB_TERMINAL_STATE;
use super::store::{self, TreeJob};

/// The cap when `speed.yaml` sets none.
const DEFAULT_MAX_ACTIVE_TREES: usize = 5;
/// The setting's name, carried by every refusal it causes.
const SETTING: &str = "max_active_trees";
/// `manifest.extra` key: RFC 3339 time of the tree's first branch start.
pub(super) const ACTIVE_SINCE_KEY: &str = "active_since";
/// Branch states only an opened branch reaches.
const OPENED_STATES: [&str; 7] = [
    "open",
    "building",
    "gating",
    "green",
    "red",
    "reviewing",
    "fixing",
];

/// `tree.max_active_trees` of a `speed.yaml` text, else the default. A zero keeps the default.
fn cap_from_yaml(text: &str) -> usize {
    serde_yaml::from_str::<serde_yaml::Value>(text)
        .ok()
        .as_ref()
        .and_then(|doc| doc.get("tree"))
        .and_then(|tree| tree.get(SETTING))
        .and_then(serde_yaml::Value::as_u64)
        .and_then(|cap| usize::try_from(cap).ok())
        .filter(|cap| *cap > 0)
        .unwrap_or(DEFAULT_MAX_ACTIVE_TREES)
}

fn max_active_trees(project_root: &str) -> usize {
    std::fs::read_to_string(Path::new(project_root).join(".nucleos/workflow/speed.yaml"))
        .map(|text| cap_from_yaml(&text))
        .unwrap_or(DEFAULT_MAX_ACTIVE_TREES)
}

/// PURE: whether a first branch of the tree has started. Trees opened before the marker existed are
/// recognised by their branches.
pub(super) fn started(job: &TreeJob) -> bool {
    job.manifest.extra.contains_key(ACTIVE_SINCE_KEY)
        || job.manifest.branches.values().any(|branch| {
            branch.node_id.is_some()
                || branch.worktree.is_some()
                || branch.state == "merged"
                || OPENED_STATES.contains(&branch.state.as_str())
        })
}

/// PURE: an owner question is open and no branch below the root is being worked on.
fn blocked_on_owner(job: &TreeJob) -> bool {
    let asking = job
        .manifest
        .extra
        .contains_key(super::decisions::ROOT_PARK_KEY)
        || job
            .manifest
            .branches
            .values()
            .any(|branch| branch.state == "parked");
    asking
        && !job.manifest.branches.iter().any(|(name, branch)| {
            name != super::root::ROOT_BRANCH && OPENED_STATES.contains(&branch.state.as_str())
        })
}

/// PURE: whether the tree holds an active slot now.
pub(super) fn is_active(job: &TreeJob) -> bool {
    job.state != JOB_TERMINAL_STATE
        && job.state != "parked"
        && !super::after::is_waiting(job)
        && started(job)
        && !blocked_on_owner(job)
}

/// PURE: the place of a waiting tree among those competing for a slot, lowest first.
fn place(job: &TreeJob) -> (bool, i64, &str, &str) {
    (
        !super::slots::is_vip(&job.manifest),
        super::queue_order::sort_rank(&job.manifest),
        &job.created_at,
        &job.id,
    )
}

/// PURE: whether the tree's root start was last refused by this limit and is still retried. Only
/// such a tree is yielded to: one waiting for anything else never holds a slot back.
fn waits_for_slot(job: &TreeJob) -> bool {
    job.state != JOB_TERMINAL_STATE
        && job.state != "parked"
        && !super::after::is_waiting(job)
        && !started(job)
        && job
            .manifest
            .extra
            .get(super::root::ROOT_START_KEY)
            .is_some_and(|record| {
                record["wait"] == json!(true)
                    && record["error"]
                        .as_str()
                        .is_some_and(|error| error.contains(SETTING))
            })
}

/// PURE: why `job` may not start its first branch now, given the project's trees and the cap.
fn refusal_among(job: &TreeJob, others: &[TreeJob], cap: usize) -> Option<String> {
    if started(job) {
        return None;
    }
    let root = super::slots::normalize_root(&job.manifest.project_root);
    let same_project = others.iter().filter(|other| {
        other.id != job.id && super::slots::normalize_root(&other.manifest.project_root) == root
    });
    let (mut active, mut ahead) = (0, 0);
    for other in same_project {
        if is_active(other) {
            active += 1;
        } else if waits_for_slot(other) && place(other) < place(job) {
            ahead += 1;
        }
    }
    if active + ahead < cap {
        return None;
    }
    let queued = if ahead > 0 {
        format!(", {ahead} waiting ahead")
    } else {
        String::new()
    };
    Some(format!(
        "{SETTING}: {active} trees are active in the project{queued}, the limit is {cap}; \
         this tree starts when a slot frees"
    ))
}

/// Why `job` may not start its first branch now. `None` for a tree already started: running and
/// resuming work is never refused. An unreadable store refuses nothing.
pub(super) async fn refusal(pool: &SqlitePool, job: &TreeJob) -> Option<String> {
    if started(job) {
        return None;
    }
    let jobs = match store::list_non_terminal(pool).await {
        Ok(jobs) => jobs,
        Err(error) => {
            tracing::warn!(%error, "could not count the active trees");
            return None;
        }
    };
    let cap = max_active_trees(&job.manifest.project_root);
    refusal_among(job, &jobs, cap)
}

/// `admission`, refused when the limit holds the tree back. Clears by itself, so it is waitable.
pub(super) async fn apply(pool: &SqlitePool, job: &TreeJob, mut admission: Admission) -> Admission {
    let Some(reason) = refusal(pool, job).await else {
        return admission;
    };
    // A refusal that was already not waitable stays so.
    admission.waitable = admission.admit || admission.waitable;
    admission.admit = false;
    admission.disk_only = false;
    admission.reasons.insert(0, reason);
    admission
}

/// Marks the time of the first branch start. Call before the branch leaves `queued`.
pub(super) fn mark_started(job: &mut TreeJob) {
    if !started(job) {
        job.manifest.extra.insert(
            ACTIVE_SINCE_KEY.to_owned(),
            Value::String(super::driver::now()),
        );
    }
}

#[cfg(test)]
#[path = "active_limit_tests.rs"]
pub(super) mod tests;
