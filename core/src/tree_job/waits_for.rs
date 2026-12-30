//! A leaf that waits on a sibling branch that has not landed is not stuck, and is not the owner's.
//!
//! The node prompt (`autonomy_rules`) tells a leaf whose prerequisite lives on an unlanded sibling to
//! close `blocked` with the FIRST line of `## Blocked reason` exactly `waits-for: <sibling-branch>`.
//! This module is the receiving side:
//!
//! - [`try_wait`] (called by the driver where a blocked report would be rescued and then asked about)
//!   parks the branch with a `waits_for` record and opens NO decision. A sibling that is unknown,
//!   already dropped, or a wait that was already taken twice falls through to the normal path (the
//!   rescue, then the decision run).
//! - [`release`] (called once per driver pass, outside the job lock) puts a waiting branch back to
//!   the state it was parked from as soon as its sibling is `merged` (or a done docs branch), and
//!   starts its node again from its stored launch with a sentence saying the sibling landed. A
//!   sibling that is dropped or gone resumes the branch without a relaunch, so the next pass takes
//!   the normal path. A merged sibling has landed only once every branch under it in the manifest is
//!   merged, done or dropped too ([`outstanding`]): until then the work it delegated is still out.
//!
//! A `waits-for:` that names no sibling but git branches that exist and are not in the landing
//! branch yet parks the same way, with `waits_for_git: [..]` in the record ([`begin_git`]). Nothing
//! rescues it and no decision opens; [`release_git`] looks again only when the landing branch tip
//! moved, and resumes the node once every named branch is landed or deleted. A branch with no
//! commits of its own ([`has_own_commits`]) is an ancestor of the landing branch without having
//! landed anything, so it stays pending; once the wait is older than [`STALE_WAIT_SECS`] the node
//! starts again and is told so.
//!
//! The park record is `{prev_state, waits_for}` with no `decision_id`: `park_heal` leaves such a park
//! alone and no answer can resume it.

use chrono::{DateTime, Utc};
use serde_json::{Value, json};

use super::autonomy_rules::WAITS_FOR_PREFIX;
use super::driver::{git, persist};
use super::engine::apply_transition;
use super::http::job_lock;
use super::model::{Branch, JOB_TERMINAL_STATE, Manifest};
use super::pending_start::pending_record;
use super::relaunch::{BudgetGate, budget_gate, relaunch_node, run_is_live};
use super::rescue;
use super::store;
use crate::state::AppState;

const PARKED: &str = "parked";
/// The key in the park record naming the sibling.
pub(super) const PARK_KEY: &str = "waits_for";
/// The key in the park record naming git branches (not manifest siblings) the branch waits for.
pub(super) const GIT_KEY: &str = "waits_for_git";
/// The landing branch tip the last look at a git wait saw: no look again until it moves.
const SEEN_KEY: &str = "master_seen";
/// The key in the park record holding when the wait began (RFC 3339).
const SINCE_KEY: &str = "since";
/// A wait older than this is counted as the owner's by the stale rollup, and a git wait stops
/// holding for a branch with no commits of its own.
const STALE_WAIT_SECS: i64 = 24 * 60 * 60;
/// How many times a branch was put in a wait (a branch extra key).
const COUNT_KEY: &str = "waits_for_count";
/// A branch waits at most this many times; after that its blocked report takes the normal path.
const MAX_WAITS: u64 = 2;
/// The launch key prefix of the relaunch after a wait.
const KEY_PREFIX: &str = "waits-for-";
/// States in which a node's blocked report is read (`at_work`).
const AT_WORK: [&str; 3] = ["building", "fixing", "reviewing"];

/// The sibling a blocked handoff names: the first non-empty line of its `## Blocked reason` must
/// read `waits-for: <branch>`.
pub(super) fn target_of(handoff: &str) -> Option<String> {
    let reason = super::report::parse_report(handoff).blocked_reason;
    let first = reason
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())?;
    let rest = first.strip_prefix(WAITS_FOR_PREFIX.trim_end())?;
    let name = rest
        .split_whitespace()
        .next()?
        .trim_matches(|c: char| matches!(c, '`' | '"' | '\''));
    (!name.is_empty()).then(|| name.to_owned())
}

/// Whether the node of the branch `parent`'s park record waits for is still alive, for
/// [`super::engine::parent_takes_child`]. Dead: its node row is gone, closed (not `planned` or
/// `running`), or `running` with a run that ended (a leaked node). A waited branch with no node
/// bound yet (its start is in flight), no wait at all, or an unreadable row reads as alive: only a
/// death the store shows lets a replacement in.
pub(super) async fn waited_node_alive(
    pool: &sqlx::SqlitePool,
    manifest: &Manifest,
    parent: &str,
) -> bool {
    let Some(node) =
        super::engine::parked_wait_branch(manifest, parent).and_then(|b| b.node_id.as_deref())
    else {
        return true;
    };
    let row: Result<Option<(String, Option<String>)>, _> =
        sqlx::query_as("SELECT status, run_id FROM work_nodes WHERE id = ?")
            .bind(node)
            .fetch_optional(pool)
            .await;
    match row {
        Err(_) => true,
        Ok(None) => false,
        Ok(Some((status, run))) => match (status.as_str(), run) {
            ("running", Some(run)) => run_is_live(pool, &run).await.unwrap_or(true),
            (status, _) => matches!(status, "planned" | "running"),
        },
    }
}

/// The sibling of `me` that `target` names, by manifest name or by git branch.
fn sibling<'a>(manifest: &'a Manifest, me: &str, target: &str) -> Option<&'a Branch> {
    manifest
        .branches
        .values()
        .filter(|branch| branch.name != me)
        .find(|branch| branch.name == target || branch.git_branch.as_deref() == Some(target))
}

fn landed(branch: &Branch) -> bool {
    matches!(branch.state.as_str(), "merged" | "done")
}

/// Whether `branch` sits under `ancestor` through the manifest's `parent` links.
fn descends_from(manifest: &Manifest, branch: &Branch, ancestor: &str) -> bool {
    let mut parent = branch.parent.as_deref();
    for _ in 0..manifest.branches.len() {
        match parent {
            Some(name) if name == ancestor => return true,
            Some(name) => {
                parent = manifest
                    .branches
                    .get(name)
                    .and_then(|found| found.parent.as_deref());
            }
            None => return false,
        }
    }
    false
}

/// Whether the chain of waits of `branch` reaches `me` or `target`: it cannot finish before they do.
fn waits_back(manifest: &Manifest, branch: &Branch, me: &str, target: &str) -> bool {
    let mut next = waits_on(branch);
    for _ in 0..manifest.branches.len() {
        match next {
            Some(name) if name == me || name == target => return true,
            Some(name) => next = manifest.branches.get(name).and_then(waits_on),
            None => return false,
        }
    }
    false
}

/// The branches under `target` whose work `me` still waits for: not merged, done or dropped. `me`,
/// the branches under it and those waiting on `me` or `target` do not count, as waiting for them
/// would never end.
fn outstanding<'a>(
    manifest: &'a Manifest,
    me: &'a str,
    target: &'a str,
) -> impl Iterator<Item = &'a Branch> {
    manifest.branches.values().filter(move |branch| {
        branch.name != me
            && !landed(branch)
            && branch.state != "dropped"
            && descends_from(manifest, branch, target)
            && !descends_from(manifest, branch, me)
            && !waits_back(manifest, branch, me, target)
    })
}

fn parked_with_decision(branch: &Branch) -> bool {
    branch.state == PARKED
        && branch
            .park
            .as_ref()
            .is_some_and(|park| park.get("decision_id").is_some())
}

fn waits_on(branch: &Branch) -> Option<&str> {
    if branch.state != PARKED {
        return None;
    }
    branch.park.as_ref()?.get(PARK_KEY)?.as_str()
}

/// The base the pending start `name` is held behind.
fn pending_base<'a>(manifest: &'a Manifest, name: &str) -> Option<&'a str> {
    pending_record(manifest, name)?["base"].as_str()
}

/// The branch that holds `target` back: `target` itself, or the first branch down the bases of a
/// pending start. `None` when there is none.
fn holding_branch<'a>(manifest: &'a Manifest, target: &str) -> Option<&'a Branch> {
    let mut current = target.to_owned();
    let mut seen = std::collections::BTreeSet::new();
    while seen.insert(current.clone()) {
        if let Some(branch) = manifest.branches.get(&current) {
            return Some(branch);
        }
        current = pending_base(manifest, &current)?.to_owned();
    }
    None
}

/// Follows the `waits_for` chain from `target`. `true` when it loops back to `me` or ends in a
/// branch that is itself stuck (parked with a decision, or parked by hand): waiting there would
/// never be released.
fn chain_is_stuck(manifest: &Manifest, me: &str, target: &str) -> bool {
    let mut current = target.to_owned();
    let pending = manifest
        .extra
        .get("pending_starts")
        .and_then(Value::as_object)
        .map_or(0, serde_json::Map::len);
    for _ in 0..=manifest.branches.len() + pending {
        if current == me {
            return true;
        }
        let Some(branch) = manifest.branches.get(&current) else {
            let Some(base) = pending_base(manifest, &current) else {
                return false;
            };
            // A merged base holds nothing back.
            if manifest.branches.get(base).is_some_and(landed) {
                return false;
            }
            current = base.to_owned();
            continue;
        };
        if let Some(next) = waits_on(branch) {
            current = next.to_owned();
            continue;
        }
        return branch.state == PARKED;
    }
    // Longer than the number of branches and pending starts: a loop that does not pass through `me`.
    true
}

/// Whether the park record's wait began at least [`STALE_WAIT_SECS`] before `now`.
fn is_stale(park: &Value, now: DateTime<Utc>) -> bool {
    park.get(SINCE_KEY)
        .and_then(Value::as_str)
        .and_then(|at| DateTime::parse_from_rfc3339(at).ok())
        .is_some_and(|at| {
            now - at.with_timezone(&Utc) >= chrono::Duration::seconds(STALE_WAIT_SECS)
        })
}

/// Whether the wait of `branch` can no longer end by itself: its sibling, or an outstanding branch
/// under a merged sibling, is parked (with a decision, waiting itself or by hand), or the wait is
/// older than [`STALE_WAIT_SECS`]. Such a wait is the owner's to hear about.
pub(super) fn wait_is_stuck(manifest: &Manifest, branch: &Branch, now: DateTime<Utc>) -> bool {
    let Some(park) = branch.park.as_ref() else {
        return false;
    };
    if is_stale(park, now) {
        return true;
    }
    waits_on(branch)
        .and_then(|target| holding_branch(manifest, target))
        .is_some_and(|target| {
            target.state == PARKED
                || (landed(target)
                    && outstanding(manifest, &branch.name, &target.name)
                        .any(|under| under.state == PARKED))
        })
}

/// Puts `name` in a wait on `target`. `false` (nothing changed) when the branch is not at work,
/// the sibling (a branch, or by name a pending start) is unknown or dropped, a branch under a
/// merged sibling is parked on a decision, or the branch already waited [`MAX_WAITS`] times.
pub(super) fn begin(manifest: &mut Manifest, name: &str, target: &str) -> bool {
    let sibling_name = match sibling(manifest, name, target) {
        Some(sibling) if sibling.state != "dropped" => sibling.name.clone(),
        None if target != name && pending_record(manifest, target).is_some() => target.to_owned(),
        _ => return false,
    };
    if chain_is_stuck(manifest, name, &sibling_name)
        || (manifest.branches.get(&sibling_name).is_some_and(landed)
            && outstanding(manifest, name, &sibling_name).any(parked_with_decision))
    {
        return false;
    }
    let Some(branch) = manifest.branches.get_mut(name) else {
        return false;
    };
    let waits = branch
        .extra
        .get(COUNT_KEY)
        .and_then(Value::as_u64)
        .unwrap_or(0);
    if !AT_WORK.contains(&branch.state.as_str()) || waits >= MAX_WAITS {
        return false;
    }
    let prev_state = branch.state.clone();
    if apply_transition(branch, PARKED).is_err() {
        return false;
    }
    branch.park = Some(json!({
        "prev_state": prev_state,
        (PARK_KEY): sibling_name,
        (SINCE_KEY): Utc::now().to_rfc3339(),
    }));
    branch.extra.insert(COUNT_KEY.to_owned(), json!(waits + 1));
    true
}

/// A branch [`plan_release`] put back to work.
#[derive(Debug, PartialEq, Eq)]
pub(super) struct Resumed {
    pub(super) branch: String,
    pub(super) node: Option<String>,
    pub(super) sibling: String,
    /// The sibling landed: the node is started again. `false`: it is gone or was dropped.
    pub(super) landed: bool,
}

/// Resumes every waiting branch whose sibling landed, was dropped or is gone, in `manifest`.
pub(super) fn plan_release(manifest: &mut Manifest) -> Vec<Resumed> {
    let waiting: Vec<(String, String)> = manifest
        .branches
        .values()
        .filter(|branch| branch.state == PARKED)
        .filter_map(|branch| {
            let target = branch.park.as_ref()?.get(PARK_KEY)?.as_str()?;
            Some((branch.name.clone(), target.to_owned()))
        })
        .collect();
    let mut resumed = Vec::new();
    for (name, target) in waiting {
        let landed_now = match manifest.branches.get(&target) {
            Some(sibling) if landed(sibling) => {
                let mut under = outstanding(manifest, &name, &sibling.name).peekable();
                if under.peek().is_none() {
                    true
                } else if under.any(parked_with_decision) {
                    false
                } else {
                    continue;
                }
            }
            // A sibling that is itself stuck on a decision is not worth waiting for: the blocked
            // report takes the normal path (the decision run).
            Some(sibling) if parked_with_decision(sibling) => false,
            Some(sibling) if sibling.state != "dropped" => continue,
            // Still pending: keep waiting, unless what holds it back is stuck on a decision.
            None if pending_record(manifest, &target).is_some()
                && !holding_branch(manifest, &target).is_some_and(parked_with_decision) =>
            {
                continue;
            }
            _ => false,
        };
        let Some(branch) = manifest.branches.get_mut(&name) else {
            continue;
        };
        let prev_state = branch
            .park
            .as_ref()
            .and_then(|park| park.get("prev_state"))
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        if apply_transition(branch, &prev_state).is_err() {
            continue;
        }
        branch.park = None;
        resumed.push(Resumed {
            branch: name,
            node: branch.node_id.clone(),
            sibling: target,
            landed: landed_now,
        });
    }
    resumed
}

/// The prompt sentence of the relaunch.
fn relaunch_suffix(sibling: &str, feature_branch: Option<&str>) -> String {
    let merge = match feature_branch {
        Some(feature) => {
            format!("Merge `{feature}` into your branch first, so it carries that work. ")
        }
        None => String::new(),
    };
    super::prompt_builder::suffix(
        super::prompt_builder::LaunchKind::Relaunch,
        format!(
            "\n\nThe sibling branch `{sibling}` you waited for has landed. {merge}Then continue the \
             node from where you stopped; do not close `blocked` on that prerequisite again."
        ),
    )
}

/// Called where a node's blocked report would be rescued and then asked about: when the report says
/// `waits-for: <sibling>` and the sibling is live, parks the branch on it (no decision) and returns
/// `true`. The caller returns without a rescue or a question.
pub(super) async fn try_wait(
    state: &AppState,
    job: &mut store::TreeJob,
    name: &str,
    handoff: Option<&str>,
) -> Result<bool, String> {
    let Some(target) = handoff.and_then(target_of) else {
        return Ok(false);
    };
    let waited = if begin(&mut job.manifest, name, &target) {
        Some(format!("sibling {target}"))
    } else {
        let landing = landing_branch(state, job).await;
        begin_git(
            job,
            name,
            &handoff.map(targets_of).unwrap_or_default(),
            &landing,
        )
        .await
        .map(|pending| format!("git branch {}", pending.join(", ")))
    };
    let Some(waited) = waited else {
        return Ok(false);
    };
    persist(&state.pool, job).await?;
    let line = format!(
        "{}: branch {name} waits for {waited} to land; it starts again when it has",
        job.goal
    );
    if let Err(error) = crate::feed::append(
        &state.pool,
        job.project_id.as_deref(),
        "work_tree_parked",
        &line,
        None,
        None,
    )
    .await
    {
        tracing::warn!(job = %job.id, %error, "could not announce a branch waiting for a sibling");
    }
    Ok(true)
}

/// One step for one job: releases the branches whose sibling landed and starts their nodes again.
/// Takes the job lock itself: the caller must not hold it.
pub(super) async fn release(state: &AppState, job_id: &str) -> Result<(), String> {
    if let Err(error) = close_decided(state, job_id).await {
        tracing::warn!(job = job_id, %error, "could not close the waits-for decisions");
    }
    if let Err(error) = release_git(state, job_id).await {
        tracing::warn!(job = job_id, %error, "could not release the git waits-for branches");
    }
    let pool = &state.pool;
    let (resumed, feature_branch) = {
        let lock = job_lock(job_id);
        let _held = lock.lock().await;
        let Some(mut job) = store::load(pool, job_id).await.map_err(|e| e.to_string())? else {
            return Ok(());
        };
        if job.state == JOB_TERMINAL_STATE || super::after::is_waiting(&job) {
            return Ok(());
        }
        let mut resumed = plan_release(&mut job.manifest);
        if resumed.is_empty() {
            return Ok(());
        }
        // A tree whose budget refuses a paid run does not start the node: its branch is resumed and
        // its blocked report takes the normal path (a wait is not taken again).
        // A budget that could not be read neither starts the node nor spends its waits: nothing of
        // this release is persisted, so the branches stay parked and the next tick plans again.
        for item in resumed.iter_mut().filter(|item| item.landed) {
            let refused = match &item.node {
                Some(node) => match budget_gate(pool, node).await {
                    BudgetGate::Open => false,
                    BudgetGate::Refused(_) => true,
                    BudgetGate::Unreadable => return Ok(()),
                },
                None => true,
            };
            if refused {
                item.landed = false;
                if let Some(branch) = job.manifest.branches.get_mut(&item.branch) {
                    branch.extra.insert(COUNT_KEY.to_owned(), json!(MAX_WAITS));
                }
            }
        }
        persist(pool, &mut job).await?;
        (resumed, job.feature_branch.clone())
    };
    for item in resumed.into_iter().filter(|item| item.landed) {
        let Some(node) = item.node else { continue };
        let suffix = relaunch_suffix(&item.sibling, feature_branch.as_deref());
        if let Err(error) = start_node_again(state, &node, &item.sibling, &suffix).await {
            tracing::warn!(job = job_id, %node, %error, "could not start a node again after its sibling landed");
        }
    }
    Ok(())
}

/// Puts the branch parked on `decision_id` back to the state it parked from, as the owner's answer
/// does. `None` when no branch is parked on that decision.
pub(super) fn unpark_on_decision(manifest: &mut Manifest, decision_id: &str) -> Option<Resumed> {
    let branch = manifest.branches.values_mut().find(|branch| {
        branch.state == PARKED
            && branch
                .park
                .as_ref()
                .and_then(|park| park.get("decision_id"))
                .and_then(Value::as_str)
                == Some(decision_id)
    })?;
    let prev_state = branch
        .park
        .as_ref()
        .and_then(|park| park.get("prev_state"))
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    apply_transition(branch, &prev_state).ok()?;
    branch.park = None;
    Some(Resumed {
        branch: branch.name.clone(),
        node: branch.node_id.clone(),
        sibling: String::new(),
        landed: true,
    })
}

/// D1b: closes the open decisions of `job_id` whose structured cause is `waits-for: <sibling>` once
/// that sibling landed. The side effects are the owner's answer's: the branch leaves its park, the
/// manifest is saved, the node starts again with the same sentence as [`release`], and the
/// conductor sweep wakes. The close records `rule:waits_for_sibling`, so `reopen` reverts the row
/// only. A sibling that is live, dropped or gone, or a budget that refuses a paid run, leaves the
/// decision open for the owner. Takes the job lock itself: the caller must not hold it.
pub(super) async fn close_decided(state: &AppState, job_id: &str) -> Result<(), String> {
    use crate::spec_backlog::triage_rules::{Cause, Reason, close_decision_by_rule, set_cause};
    let pool = &state.pool;
    let rows: Vec<(String, Option<String>, Option<String>)> = sqlx::query_as(
        "SELECT id, node_id, cause FROM decisions WHERE tree_id = ? AND status = 'open' \
         AND reopened_at IS NULL AND (cause IS NULL OR cause = '' OR cause LIKE '%waits_for%') \
         ORDER BY at, id",
    )
    .bind(job_id)
    .fetch_all(pool)
    .await
    .map_err(|e| e.to_string())?;
    let run_id = format!("waits-for-{job_id}");
    for (id, node_id, cause) in rows {
        let Some(node_id) = node_id else { continue };
        let known = cause
            .as_deref()
            .and_then(|json| serde_json::from_str::<Cause>(json).ok());
        let target = match known {
            Some(Cause::WaitsFor { sibling }) => sibling,
            Some(_) => continue,
            None => {
                // A decision opened from a blocked report that only named a sibling: the node's own
                // handoff says so (never the question's text), and its branch is parked on this
                // very decision. The structured cause is recorded the first time it is seen.
                let Some(target) = rescue::handoff_text(pool, &node_id)
                    .await
                    .as_deref()
                    .and_then(target_of)
                else {
                    continue;
                };
                let parked_here = store::load(pool, job_id)
                    .await
                    .map_err(|e| e.to_string())?
                    .is_some_and(|job| {
                        job.manifest.branches.values().any(|branch| {
                            branch
                                .park
                                .as_ref()
                                .and_then(|park| park.get("decision_id"))
                                .and_then(Value::as_str)
                                == Some(id.as_str())
                        })
                    });
                if !parked_here {
                    continue;
                }
                let cause = Cause::WaitsFor {
                    sibling: target.clone(),
                };
                if let Err(error) = set_cause(pool, &id, &cause).await {
                    tracing::warn!(job = job_id, %error, "could not record the waits-for cause");
                    continue;
                }
                target
            }
        };
        let feature_branch = {
            let lock = job_lock(job_id);
            let _held = lock.lock().await;
            let Some(mut job) = store::load(pool, job_id).await.map_err(|e| e.to_string())? else {
                continue;
            };
            if job.state == JOB_TERMINAL_STATE || super::after::is_waiting(&job) {
                continue;
            }
            let Some(me) = job
                .manifest
                .branches
                .values()
                .find(|branch| branch.node_id.as_deref() == Some(node_id.as_str()))
                .map(|branch| branch.name.clone())
            else {
                continue;
            };
            if !sibling(&job.manifest, &me, &target).is_some_and(|found| {
                landed(found)
                    && outstanding(&job.manifest, &me, &found.name)
                        .next()
                        .is_none()
            }) {
                continue;
            }
            // Refused or unreadable: no paid start, and the decision stays as it is.
            if budget_gate(pool, &node_id).await != BudgetGate::Open {
                continue;
            }
            if unpark_on_decision(&mut job.manifest, &id).is_none() {
                continue;
            }
            persist(pool, &mut job).await?;
            if !close_decision_by_rule(pool, &run_id, &id, Reason::WaitsForSibling)
                .await
                .map_err(|e| e.to_string())?
            {
                continue;
            }
            job.feature_branch.clone()
        };
        let suffix = relaunch_suffix(&target, feature_branch.as_deref());
        if let Err(error) = start_node_again(state, &node_id, &target, &suffix).await {
            tracing::warn!(job = job_id, node = %node_id, %error, "could not start a node again after its waits-for decision closed");
        }
        crate::conductor::sweep::wake();
    }
    Ok(())
}

/// Every branch a blocked handoff names after `waits-for:` (the first line of its `## Blocked
/// reason`), split on whitespace and commas.
pub(super) fn targets_of(handoff: &str) -> Vec<String> {
    let reason = super::report::parse_report(handoff).blocked_reason;
    let Some(first) = reason.lines().map(str::trim).find(|line| !line.is_empty()) else {
        return Vec::new();
    };
    let Some(rest) = first.strip_prefix(WAITS_FOR_PREFIX.trim_end()) else {
        return Vec::new();
    };
    rest.split(|c: char| c.is_whitespace() || c == ',')
        .map(|name| name.trim_matches(|c: char| matches!(c, '`' | '"' | '\'')))
        .filter(|name| !name.is_empty() && !matches!(*name, "and" | "&"))
        .map(str::to_owned)
        .collect()
}

/// The branch the work lands in: the project's integration branch, `master` when it is unknown.
async fn landing_branch(state: &AppState, job: &store::TreeJob) -> String {
    let Some(project) = job.project_id.as_deref() else {
        return "master".to_owned();
    };
    crate::execution::land::integration_branch(
        &state.pool,
        project,
        std::path::Path::new(&job.manifest.project_root),
        std::time::Instant::now() + crate::execution::git_exec::OPERATION_TIMEOUT,
    )
    .await
    .map(|branch| branch.as_str().to_owned())
    .unwrap_or_else(|_| "master".to_owned())
}

async fn branch_exists(root: &str, branch: &str) -> bool {
    let reference = format!("refs/heads/{branch}");
    git(root, &["show-ref", "--verify", "--quiet", &reference])
        .await
        .is_ok()
}

/// Whether `branch` ever moved by something other than being created, reset or fast-forwarded, as
/// its reflog tells it. A branch with no reflog to read counts as having commits.
async fn has_own_commits(root: &str, branch: &str) -> bool {
    let reference = format!("refs/heads/{branch}");
    let Ok(log) = git(root, &["reflog", "show", "--format=%gs", &reference]).await else {
        return true;
    };
    let mut entries = log
        .lines()
        .filter(|line| !line.trim().is_empty())
        .peekable();
    entries.peek().is_none()
        || entries.any(|entry| {
            !(entry.starts_with("branch: Created from")
                || entry.starts_with("branch: Reset to")
                || entry.ends_with(": Fast-forward"))
        })
}

/// Whether the work of `branch` is in `target`: it has commits of its own and `target` holds them.
async fn is_landed(root: &str, branch: &str, target: &str) -> bool {
    let deadline = std::time::Instant::now() + crate::execution::git_exec::OPERATION_TIMEOUT;
    crate::execution::git_exec::is_landed(
        std::path::Path::new(root),
        &format!("refs/heads/{branch}"),
        &format!("refs/heads/{target}"),
        deadline,
    )
    .await
        == Ok(true)
        && has_own_commits(root, branch).await
}

async fn is_ancestor(root: &str, branch: &str, target: &str) -> bool {
    git(
        root,
        &[
            "merge-base",
            "--is-ancestor",
            &format!("refs/heads/{branch}"),
            &format!("refs/heads/{target}"),
        ],
    )
    .await
    .is_ok()
}

/// Parks `name` on git branches that exist but are not in the landing branch yet and are not
/// siblings of the manifest. Returns the branches waited for; `None` (nothing changed) when the
/// branch is not at work or nothing is left to wait for, so the blocked report takes the normal path.
async fn begin_git(
    job: &mut store::TreeJob,
    name: &str,
    targets: &[String],
    landing: &str,
) -> Option<Vec<String>> {
    // Not here: a name the manifest knows is the sibling wait's.
    if targets.is_empty()
        || targets
            .iter()
            .any(|target| sibling(&job.manifest, name, target).is_some())
    {
        return None;
    }
    let root = job.manifest.project_root.clone();
    let mut pending = Vec::new();
    for target in targets {
        if branch_exists(&root, target).await && !is_landed(&root, target, landing).await {
            pending.push(target.clone());
        }
    }
    if pending.is_empty() {
        return None;
    }
    let branch = job.manifest.branches.get_mut(name)?;
    if !AT_WORK.contains(&branch.state.as_str()) {
        return None;
    }
    let prev_state = branch.state.clone();
    apply_transition(branch, PARKED).ok()?;
    branch.park = Some(json!({
        "prev_state": prev_state,
        (GIT_KEY): pending,
        (SINCE_KEY): Utc::now().to_rfc3339(),
    }));
    Some(pending)
}

/// One step for one job: a branch parked on git branches (`waits-for: <branch>` naming no sibling)
/// is looked at only when the landing branch moved since the last look, a named branch was deleted
/// or the wait is stale. When every named branch is landed or deleted (or, once stale, still has no
/// commits of its own), the branch goes back to work and its node starts again with that fact.
/// Takes the job lock itself: the caller must not hold it.
pub(super) async fn release_git(state: &AppState, job_id: &str) -> Result<(), String> {
    let pool = &state.pool;
    let resumed: Vec<(String, String, String)> = {
        let lock = job_lock(job_id);
        let _held = lock.lock().await;
        let Some(mut job) = store::load(pool, job_id).await.map_err(|e| e.to_string())? else {
            return Ok(());
        };
        if job.state == JOB_TERMINAL_STATE || super::after::is_waiting(&job) {
            return Ok(());
        }
        let now = Utc::now();
        let waiting: Vec<(String, Vec<String>, Option<String>, bool)> = job
            .manifest
            .branches
            .values()
            .filter(|branch| branch.state == PARKED)
            .filter_map(|branch| {
                let park = branch.park.as_ref()?;
                let targets = park
                    .get(GIT_KEY)?
                    .as_array()?
                    .iter()
                    .filter_map(|t| t.as_str().map(str::to_owned))
                    .collect();
                let seen = park
                    .get(SEEN_KEY)
                    .and_then(Value::as_str)
                    .map(str::to_owned);
                Some((branch.name.clone(), targets, seen, is_stale(park, now)))
            })
            .collect();
        if waiting.is_empty() {
            return Ok(());
        }
        let root = job.manifest.project_root.clone();
        let landing = landing_branch(state, &job).await;
        let Ok(tip) = git(&root, &["rev-parse", &format!("refs/heads/{landing}")]).await else {
            return Ok(());
        };
        let mut changed = false;
        let mut resumed = Vec::new();
        for (name, targets, seen, stale) in waiting {
            // Neither a deletion nor time passing moves the landing branch, so an unchanged tip
            // skips the full look only while the wait is young and every named branch exists.
            let unmoved = seen.as_deref() == Some(tip.as_str());
            if unmoved && !stale {
                let mut all_exist = true;
                for target in &targets {
                    if !branch_exists(&root, target).await {
                        all_exist = false;
                        break;
                    }
                }
                if all_exist {
                    continue;
                }
            }
            let mut facts = Vec::new();
            let mut pending = false;
            for target in &targets {
                if !branch_exists(&root, target).await {
                    facts.push(format!(
                        "`{target}` was deleted without landing in `{landing}`; if your open items \
                         depended on it, close as moot"
                    ));
                } else if is_landed(&root, target, &landing).await {
                    let sha = git(
                        &root,
                        &["rev-parse", "--short", &format!("refs/heads/{target}")],
                    )
                    .await
                    .unwrap_or_else(|_| tip.clone());
                    facts.push(format!("`{target}` landed at {sha}"));
                } else if stale && is_ancestor(&root, target, &landing).await {
                    // An ancestor that is not landed has no commits of its own.
                    facts.push(format!(
                        "`{target}` still has no commits of its own after a day of waiting; check \
                         whether its work is in `{landing}` under another branch"
                    ));
                } else {
                    pending = true;
                }
            }
            let Some(branch) = job.manifest.branches.get_mut(&name) else {
                continue;
            };
            if pending {
                if !unmoved && let Some(park) = branch.park.as_mut().and_then(Value::as_object_mut)
                {
                    park.insert(SEEN_KEY.to_owned(), json!(tip));
                    changed = true;
                }
                continue;
            }
            let Some(node) = branch.node_id.clone() else {
                continue;
            };
            // Refused or unreadable: no paid start, and the branch stays parked.
            if budget_gate(pool, &node).await != BudgetGate::Open {
                continue;
            }
            let prev_state = branch
                .park
                .as_ref()
                .and_then(|park| park.get("prev_state"))
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned();
            if apply_transition(branch, &prev_state).is_err() {
                continue;
            }
            branch.park = None;
            changed = true;
            let suffix = super::prompt_builder::suffix(
                super::prompt_builder::LaunchKind::Relaunch,
                format!(
                    "\n\n{}; continue with your open items. Do not close `blocked` on that \
                     prerequisite again.",
                    facts.join("; ")
                ),
            );
            resumed.push((node, tip.chars().take(12).collect(), suffix));
        }
        if changed {
            persist(pool, &mut job).await?;
        }
        resumed
    };
    for (node, tip, suffix) in resumed {
        if let Err(error) = start_node_again(state, &node, &format!("git-{tip}"), &suffix).await {
            tracing::warn!(job = job_id, %node, %error, "could not start a node again after its git waits-for landed");
        }
    }
    Ok(())
}

async fn start_node_again(
    state: &AppState,
    node: &str,
    label: &str,
    suffix: &str,
) -> Result<(), String> {
    let pool = &state.pool;
    let run: Option<Option<String>> =
        sqlx::query_scalar("SELECT run_id FROM work_nodes WHERE id = ?")
            .bind(node)
            .fetch_optional(pool)
            .await
            .map_err(|e| e.to_string())?;
    let Some(dead_run) = run.flatten() else {
        return Ok(());
    };
    if run_is_live(pool, &dead_run)
        .await
        .map_err(|e| e.to_string())?
    {
        return Ok(());
    }
    let key = format!("{KEY_PREFIX}{label}-{dead_run}");
    relaunch_node(state, node, &dead_run, &key, Some(suffix))
        .await
        .map(|_| ())
}

#[cfg(test)]
mod tests {
    use super::super::driver::tests::{FakeGate, Fixture, code_branch, commit_file, git_in};
    use super::*;

    const HANDOFF: &str = "# Handoff\n\nStatus: blocked\n\n## Blocked reason\nwaits-for: db\n";

    fn manifest(branches: Vec<Branch>) -> Manifest {
        let mut manifest = Manifest::new("job-1", "feat/tree", "Ship it", "C:/p", &[]);
        for branch in branches {
            manifest.branches.insert(branch.name.clone(), branch);
        }
        manifest
    }

    #[test]
    fn the_marker_must_be_the_first_line_of_the_blocked_reason() {
        assert_eq!(target_of(HANDOFF).as_deref(), Some("db"));
        let quoted = "# H\n\n## Blocked reason\n\n`waits-for: tree/db` and more\n";
        assert_eq!(target_of(quoted), None, "the backtick opens the line");
        let later = "# H\n\n## Blocked reason\nsomething else\nwaits-for: db\n";
        assert_eq!(target_of(later), None);
        assert_eq!(target_of("# H\n\n## Blocked reason\nwaits-for:\n"), None);
        assert_eq!(target_of("# H\n\n## Summary\nwaits-for: db\n"), None);
    }

    #[test]
    fn a_live_sibling_is_waited_for_and_a_dropped_or_unknown_one_is_not() {
        let mut m = manifest(vec![
            code_branch("api", "building", Some("api-node")),
            code_branch("db", "building", Some("db-node")),
            code_branch("old", "dropped", None),
        ]);
        assert!(!begin(&mut m, "api", "ghost"));
        assert!(!begin(&mut m, "api", "old"));
        assert!(
            !begin(&mut m, "api", "api"),
            "a branch never waits for itself"
        );
        assert_eq!(m.branches["api"].state, "building");
        assert!(
            begin(&mut m, "api", "tree/db"),
            "the git branch names it too"
        );
        let park = m.branches["api"].park.clone().unwrap();
        assert_eq!(park["prev_state"], "building");
        assert_eq!(park[PARK_KEY], "db");
        assert!(park.get("decision_id").is_none());
    }

    #[test]
    fn a_pending_sibling_is_waited_for_until_it_lands_or_goes() {
        let mut m = manifest(vec![code_branch("api", "building", Some("api-node"))]);
        m.extra
            .insert("pending_starts".to_owned(), json!({ "db": {} }));
        assert!(begin(&mut m, "api", "db"));
        assert!(plan_release(&mut m).is_empty());
        assert!(!wait_is_stuck(&m, &m.branches["api"], Utc::now()));

        m.branches.insert(
            "db".to_owned(),
            code_branch("db", "merged", Some("db-node")),
        );
        assert!(plan_release(&mut m)[0].landed);

        m.branches.remove("db");
        assert!(begin(&mut m, "api", "db"));
        m.extra.remove("pending_starts");
        assert!(!plan_release(&mut m)[0].landed);
    }

    #[test]
    fn a_pending_sibling_held_behind_the_waiter_or_a_parked_base_is_stuck() {
        let mut m = manifest(vec![
            code_branch("api", "building", Some("api-node")),
            code_branch("db", "building", Some("db-node")),
        ]);
        m.extra.insert(
            "pending_starts".to_owned(),
            json!({ "ui": { "base": "api" }, "cli": { "base": "db" } }),
        );
        assert!(!begin(&mut m, "api", "ui"), "ui waits for api to merge");
        assert!(begin(&mut m, "api", "cli"));
        m.branches.get_mut("db").unwrap().state = "parked".to_owned();
        assert!(wait_is_stuck(&m, &m.branches["api"], Utc::now()));
    }

    #[test]
    fn a_mutual_wait_is_refused() {
        let mut m = manifest(vec![
            code_branch("a", "building", Some("a-node")),
            code_branch("b", "building", Some("b-node")),
        ]);
        assert!(begin(&mut m, "a", "b"));
        assert!(
            !begin(&mut m, "b", "a"),
            "b would wait on a, which waits on b"
        );
        assert_eq!(m.branches["b"].state, "building");
    }

    #[test]
    fn a_wait_on_a_branch_parked_with_a_decision_is_refused_and_released() {
        let mut m = manifest(vec![
            code_branch("a", "building", Some("a-node")),
            code_branch("b", "building", Some("b-node")),
            code_branch("c", "building", Some("c-node")),
        ]);
        m.branches.get_mut("b").unwrap().state = "parked".to_owned();
        m.branches.get_mut("b").unwrap().park =
            Some(json!({ "prev_state": "building", "decision_id": "d-1" }));
        assert!(!begin(&mut m, "a", "b"));
        assert!(
            begin(&mut m, "a", "c"),
            "a live sibling is still waited for"
        );

        // A wait that began before the sibling got stuck is released, without a relaunch.
        let mut m = manifest(vec![
            code_branch("a", "building", Some("a-node")),
            code_branch("b", "building", Some("b-node")),
        ]);
        assert!(begin(&mut m, "a", "b"));
        m.branches.get_mut("b").unwrap().state = "parked".to_owned();
        m.branches.get_mut("b").unwrap().park =
            Some(json!({ "prev_state": "building", "decision_id": "d-1" }));
        let resumed = plan_release(&mut m);
        assert_eq!(resumed.len(), 1);
        assert!(!resumed[0].landed);
        assert_eq!(m.branches["a"].state, "building");
    }

    #[test]
    fn only_the_branch_parked_on_that_decision_is_unparked() {
        let mut m = manifest(vec![
            code_branch("api", "building", Some("api-node")),
            code_branch("db", "building", Some("db-node")),
        ]);
        let api = m.branches.get_mut("api").unwrap();
        apply_transition(api, PARKED).unwrap();
        api.park = Some(json!({ "prev_state": "building", "decision_id": "d-1" }));
        assert!(unpark_on_decision(&mut m, "d-2").is_none());
        assert_eq!(m.branches["api"].state, "parked");
        let resumed = unpark_on_decision(&mut m, "d-1").unwrap();
        assert_eq!(resumed.branch, "api");
        assert_eq!(resumed.node.as_deref(), Some("api-node"));
        assert_eq!(m.branches["api"].state, "building");
        assert!(m.branches["api"].park.is_none());
        assert!(unpark_on_decision(&mut m, "d-1").is_none());
    }

    #[test]
    fn an_old_or_stuck_wait_is_reported_as_stuck() {
        let mut m = manifest(vec![
            code_branch("a", "building", Some("a-node")),
            code_branch("b", "building", Some("b-node")),
        ]);
        assert!(begin(&mut m, "a", "b"));
        let now = Utc::now();
        assert!(!wait_is_stuck(&m, &m.branches["a"], now));
        let later = now + chrono::Duration::seconds(STALE_WAIT_SECS + 60);
        assert!(wait_is_stuck(&m, &m.branches["a"], later));
        m.branches.get_mut("b").unwrap().state = "parked".to_owned();
        assert!(wait_is_stuck(&m, &m.branches["a"], now));
    }

    #[test]
    fn a_branch_waits_at_most_twice() {
        let mut m = manifest(vec![
            code_branch("api", "building", Some("api-node")),
            code_branch("db", "building", Some("db-node")),
        ]);
        for _ in 0..2 {
            assert!(begin(&mut m, "api", "db"));
            m.branches.get_mut("db").unwrap().state = "merged".to_owned();
            assert_eq!(plan_release(&mut m).len(), 1);
            m.branches.get_mut("db").unwrap().state = "building".to_owned();
        }
        assert!(
            !begin(&mut m, "api", "db"),
            "the third wait is the owner's path"
        );
    }

    #[test]
    fn a_wait_is_released_when_the_sibling_lands_or_goes_and_not_before() {
        let mut m = manifest(vec![
            code_branch("api", "building", Some("api-node")),
            code_branch("db", "building", Some("db-node")),
        ]);
        assert!(begin(&mut m, "api", "db"));
        assert!(plan_release(&mut m).is_empty());
        assert_eq!(m.branches["api"].state, "parked");

        m.branches.get_mut("db").unwrap().state = "merged".to_owned();
        let resumed = plan_release(&mut m);
        assert_eq!(
            resumed,
            vec![Resumed {
                branch: "api".to_owned(),
                node: Some("api-node".to_owned()),
                sibling: "db".to_owned(),
                landed: true,
            }]
        );
        assert_eq!(m.branches["api"].state, "building");
        assert!(m.branches["api"].park.is_none());

        // A dropped sibling resumes the branch without a relaunch.
        assert!(begin(&mut m, "api", "db"));
        m.branches.get_mut("db").unwrap().state = "dropped".to_owned();
        let resumed = plan_release(&mut m);
        assert_eq!(resumed.len(), 1);
        assert!(!resumed[0].landed);
    }

    fn under(parent: &str, name: &str, state: &str) -> Branch {
        let mut branch = code_branch(name, state, None);
        branch.parent = Some(parent.to_owned());
        branch
    }

    #[test]
    fn a_merged_sibling_is_waited_for_until_the_branches_under_it_land() {
        let mut m = manifest(vec![
            code_branch("api", "building", Some("api-node")),
            code_branch("db", "building", Some("db-node")),
            under("db", "db-schema", "merged"),
            under("db-schema", "db-module", "building"),
        ]);
        assert!(begin(&mut m, "api", "db"));
        m.branches.get_mut("db").unwrap().state = "merged".to_owned();
        assert!(plan_release(&mut m).is_empty(), "db-module is still out");
        assert_eq!(m.branches["api"].state, "parked");

        m.branches.get_mut("db-module").unwrap().state = "merged".to_owned();
        let resumed = plan_release(&mut m);
        assert_eq!(resumed.len(), 1);
        assert!(resumed[0].landed);
    }

    #[test]
    fn a_branch_stuck_under_a_merged_sibling_ends_the_wait_without_a_relaunch() {
        let mut m = manifest(vec![
            code_branch("api", "building", Some("api-node")),
            code_branch("db", "building", Some("db-node")),
            under("db", "db-module", "building"),
        ]);
        assert!(begin(&mut m, "api", "db"));
        m.branches.get_mut("db").unwrap().state = "merged".to_owned();
        assert!(!wait_is_stuck(&m, &m.branches["api"], Utc::now()));
        let module = m.branches.get_mut("db-module").unwrap();
        module.state = "parked".to_owned();
        module.park = Some(json!({ "prev_state": "building", "decision_id": "d-1" }));
        assert!(wait_is_stuck(&m, &m.branches["api"], Utc::now()));
        let resumed = plan_release(&mut m);
        assert_eq!(resumed.len(), 1);
        assert!(!resumed[0].landed);
        assert!(!begin(&mut m, "api", "db"));
    }

    #[test]
    fn a_branch_under_the_merged_sibling_does_not_wait_for_itself_or_its_waiters() {
        let mut m = manifest(vec![
            code_branch("db", "merged", Some("db-node")),
            under("db", "api", "building"),
            under("db", "web", "building"),
        ]);
        assert!(begin(&mut m, "web", "api"));
        assert!(begin(&mut m, "api", "db"));
        let resumed = plan_release(&mut m);
        assert_eq!(resumed.len(), 1);
        assert_eq!(resumed[0].branch, "api");
        assert!(resumed[0].landed);
    }

    #[test]
    fn the_relaunch_sentence_names_the_sibling_and_the_feature_branch() {
        let text = relaunch_suffix("db", Some("feat/tree"));
        assert!(
            text.contains("`db`") && text.contains("`feat/tree`"),
            "{text}"
        );
    }

    async fn blocked_on(fx: &Fixture, job: &str, sibling: Branch) {
        fx.seed_job(
            job,
            vec![code_branch("api", "building", Some("api-node")), sibling],
            None,
        )
        .await;
        fx.add_node(job, "api-node", "orchestrator").await;
        fx.add_node(job, "db-node", "orchestrator").await;
        fx.save_launch("api-node").await;
        // The one rescue is spent, so a report that is not a wait is asked about at once.
        fx.save_launch_keyed("api-node", "rescue-0").await;
        fx.run_live("db-node").await;
        fx.run_ended("api-node", Some("blocked")).await;
        let path = fx
            .node("api-node")
            .await
            .handoff_path
            .expect("a handoff file");
        std::fs::write(path, HANDOFF).expect("write the handoff");
    }

    #[tokio::test]
    async fn a_waits_for_report_opens_no_decision_and_relaunches_when_the_sibling_lands() {
        const JOB: &str = "wf-land";
        let fx = Fixture::new().await;
        blocked_on(&fx, JOB, code_branch("db", "building", Some("db-node"))).await;
        let gate = FakeGate::answering(vec![]);

        for _ in 0..2 {
            fx.tick(JOB, &gate).await;
        }
        let rows: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM decisions")
            .fetch_one(&fx.state.pool)
            .await
            .unwrap();
        assert_eq!(rows, 0, "a wait asks nobody");
        let api = fx.branch(JOB, "api").await;
        assert_eq!(api.state, "parked");
        assert_eq!(api.park.as_ref().unwrap()[PARK_KEY], "db");
        assert_eq!(fx.launches("api-node", "waits-for-").await, 0);

        fx.set_branch_state(JOB, "db", "merged").await;
        fx.tick(JOB, &gate).await;

        assert_eq!(fx.branch(JOB, "api").await.state, "building");
        assert_eq!(fx.launches("api-node", "waits-for-").await, 1);
        let prompt = fx.prompt_of(fx.current_run("api-node").await).await;
        assert!(prompt.contains("has landed"), "{prompt:?}");
    }

    // One fixture per test: a fixture holds the rules gate until its thread ends, so a second
    // fixture on the same thread trips the lock-order guard in `test_env_lock`.
    async fn takes_the_normal_path(job: &str, sibling: Branch) {
        let fx = Fixture::new().await;
        blocked_on(&fx, job, sibling).await;
        let gate = FakeGate::answering(vec![]);

        fx.tick(job, &gate).await;

        assert_eq!(fx.open_questions(job, "api-node").await.len(), 1, "{job}");
        assert_eq!(fx.branch(job, "api").await.state, "parked", "{job}");
    }

    #[tokio::test]
    async fn a_waits_for_report_naming_a_dropped_sibling_takes_the_normal_path() {
        takes_the_normal_path("wf-dropped", code_branch("db", "dropped", Some("db-node"))).await;
    }

    #[tokio::test]
    async fn a_waits_for_report_naming_an_unknown_sibling_takes_the_normal_path() {
        takes_the_normal_path("wf-gone", code_branch("other", "building", Some("db-node"))).await;
    }

    const GIT_HANDOFF: &str = "# Handoff

Status: blocked

## Blocked reason
waits-for: tree/web
";

    /// A node of `api` blocked on `tree/web`, a git branch the manifest does not know. Its one
    /// rescue is NOT spent, so a rescue would show as a `rescue-` launch.
    async fn blocked_on_git(fx: &Fixture, job: &str) {
        fx.seed_job(
            job,
            vec![code_branch("api", "building", Some("api-node"))],
            None,
        )
        .await;
        fx.add_node(job, "api-node", "orchestrator").await;
        fx.save_launch("api-node").await;
        fx.run_ended("api-node", Some("blocked")).await;
        let path = fx
            .node("api-node")
            .await
            .handoff_path
            .expect("a handoff file");
        std::fs::write(path, GIT_HANDOFF).expect("write the handoff");
    }

    async fn decisions_count(fx: &Fixture) -> i64 {
        sqlx::query_scalar("SELECT COUNT(*) FROM decisions")
            .fetch_one(&fx.state.pool)
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn a_git_waits_for_node_is_not_rescued_while_the_branch_is_unlanded() {
        const JOB: &str = "wf-git-quiet";
        let fx = Fixture::new().await;
        blocked_on_git(&fx, JOB).await;
        let gate = FakeGate::answering(vec![]);

        for _ in 0..4 {
            fx.tick(JOB, &gate).await;
        }

        assert_eq!(fx.launches("api-node", "rescue-").await, 0, "no rescue run");
        assert_eq!(decisions_count(&fx).await, 0, "no decision");
        let api = fx.branch(JOB, "api").await;
        assert_eq!(api.state, "parked");
        assert_eq!(api.park.as_ref().unwrap()[GIT_KEY][0], "tree/web");
        assert_eq!(fx.launches("api-node", "waits-for-").await, 0);
    }

    #[tokio::test]
    async fn a_git_waits_for_node_resumes_once_the_branch_is_an_ancestor_of_master() {
        const JOB: &str = "wf-git-land";
        let fx = Fixture::new().await;
        blocked_on_git(&fx, JOB).await;
        let gate = FakeGate::answering(vec![]);
        fx.tick(JOB, &gate).await;
        fx.tick(JOB, &gate).await;
        assert_eq!(fx.branch(JOB, "api").await.state, "parked");

        assert!(git_in(&fx.repo, &["checkout", "-q", "master"]));
        assert!(git_in(
            &fx.repo,
            &["merge", "-q", "--no-ff", "-m", "land web", "tree/web"]
        ));
        assert!(git_in(&fx.repo, &["checkout", "-q", "feat/tree"]));
        fx.tick(JOB, &gate).await;

        assert_eq!(fx.branch(JOB, "api").await.state, "building");
        assert_eq!(fx.launches("api-node", "waits-for-").await, 1);
        let prompt = fx.prompt_of(fx.current_run("api-node").await).await;
        assert!(prompt.contains("`tree/web` landed at"), "{prompt:?}");
        assert!(
            prompt.contains("continue with your open items"),
            "{prompt:?}"
        );
        assert_eq!(decisions_count(&fx).await, 0);
    }

    #[tokio::test]
    async fn a_git_waits_for_node_resumes_once_the_branch_is_squash_landed_on_master() {
        const JOB: &str = "wf-git-squash";
        let fx = Fixture::new().await;
        blocked_on_git(&fx, JOB).await;
        let gate = FakeGate::answering(vec![]);
        fx.tick(JOB, &gate).await;
        assert_eq!(fx.branch(JOB, "api").await.state, "parked");

        let tip = git(&fx.repo.to_string_lossy(), &["rev-parse", "tree/web"])
            .await
            .unwrap();
        assert!(git_in(&fx.repo, &["checkout", "-q", "master"]));
        assert!(git_in(&fx.repo, &["merge", "-q", "--squash", "tree/web"]));
        let message =
            crate::execution::git_exec::landing_message("land web", &[], "tree/web", tip.trim());
        assert!(git_in(&fx.repo, &["commit", "-q", "-m", &message]));
        assert!(git_in(&fx.repo, &["checkout", "-q", "feat/tree"]));
        fx.tick(JOB, &gate).await;

        assert_eq!(fx.branch(JOB, "api").await.state, "building");
        let prompt = fx.prompt_of(fx.current_run("api-node").await).await;
        assert!(prompt.contains("`tree/web` landed at"), "{prompt:?}");
    }

    #[tokio::test]
    async fn a_git_waits_for_node_resumes_with_the_fact_when_the_branch_is_deleted() {
        const JOB: &str = "wf-git-gone";
        let fx = Fixture::new().await;
        blocked_on_git(&fx, JOB).await;
        let gate = FakeGate::answering(vec![]);
        fx.tick(JOB, &gate).await;
        assert_eq!(fx.branch(JOB, "api").await.state, "parked");

        assert!(git_in(&fx.repo, &["branch", "-D", "tree/web"]));
        fx.tick(JOB, &gate).await;

        assert_eq!(fx.branch(JOB, "api").await.state, "building");
        let prompt = fx.prompt_of(fx.current_run("api-node").await).await;
        assert!(prompt.contains("was deleted"), "{prompt:?}");
    }

    /// `blocked_on_git`, with `tree/web` re-created at `master` with no commit of its own: an
    /// ancestor of the landing branch that carries nothing.
    async fn blocked_on_empty(fx: &Fixture, job: &str) {
        assert!(git_in(&fx.repo, &["branch", "-D", "tree/web"]));
        assert!(git_in(&fx.repo, &["branch", "tree/web", "master"]));
        blocked_on_git(fx, job).await;
    }

    #[tokio::test]
    async fn a_git_wait_on_a_branch_with_no_commits_holds_until_its_work_lands() {
        const JOB: &str = "wf-git-empty";
        let fx = Fixture::new().await;
        blocked_on_empty(&fx, JOB).await;
        let gate = FakeGate::answering(vec![]);
        for _ in 0..3 {
            fx.tick(JOB, &gate).await;
        }
        assert_eq!(fx.branch(JOB, "api").await.state, "parked");
        assert_eq!(fx.launches("api-node", "waits-for-").await, 0);

        assert!(git_in(&fx.repo, &["checkout", "-q", "tree/web"]));
        commit_file(&fx.repo, "late.txt", "the work\n", "late");
        assert!(git_in(&fx.repo, &["checkout", "-q", "master"]));
        assert!(git_in(
            &fx.repo,
            &["merge", "-q", "--no-ff", "-m", "land web", "tree/web"]
        ));
        assert!(git_in(&fx.repo, &["checkout", "-q", "feat/tree"]));
        fx.tick(JOB, &gate).await;

        assert_eq!(fx.branch(JOB, "api").await.state, "building");
        let prompt = fx.prompt_of(fx.current_run("api-node").await).await;
        assert!(prompt.contains("`tree/web` landed at"), "{prompt:?}");
    }

    #[tokio::test]
    async fn a_stale_git_wait_on_a_branch_with_no_commits_is_released_with_that_fact() {
        const JOB: &str = "wf-git-empty-stale";
        let fx = Fixture::new().await;
        blocked_on_empty(&fx, JOB).await;
        let gate = FakeGate::answering(vec![]);
        fx.tick(JOB, &gate).await;
        fx.tick(JOB, &gate).await;

        let mut job = store::load(&fx.state.pool, JOB).await.unwrap().unwrap();
        let api = job.manifest.branches.get_mut("api").unwrap();
        let long_ago = Utc::now() - chrono::Duration::seconds(STALE_WAIT_SECS + 60);
        api.park.as_mut().unwrap()[SINCE_KEY] = json!(long_ago.to_rfc3339());
        persist(&fx.state.pool, &mut job).await.unwrap();
        fx.tick(JOB, &gate).await;

        assert_eq!(fx.branch(JOB, "api").await.state, "building");
        let prompt = fx.prompt_of(fx.current_run("api-node").await).await;
        assert!(prompt.contains("no commits of its own"), "{prompt:?}");
    }

    #[test]
    fn every_named_branch_is_a_target() {
        let handoff = "# H

## Blocked reason
waits-for: `a/b`, c/d and e
";
        assert_eq!(targets_of(handoff), vec!["a/b", "c/d", "e"]);
    }
}
