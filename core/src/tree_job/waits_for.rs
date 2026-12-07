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
//!   the normal path.
//!
//! The park record is `{prev_state, waits_for}` with no `decision_id`: `park_heal` leaves such a park
//! alone and no answer can resume it.

use chrono::{DateTime, Utc};
use serde_json::{Value, json};

use super::autonomy_rules::WAITS_FOR_PREFIX;
use super::driver::persist;
use super::engine::apply_transition;
use super::http::job_lock;
use super::model::{Branch, JOB_TERMINAL_STATE, Manifest};
use super::pending_start::pending_record;
use super::relaunch::{budget_refusal, relaunch_node, run_is_live};
use super::rescue;
use super::store;
use crate::state::AppState;

const PARKED: &str = "parked";
/// The key in the park record naming the sibling.
pub(super) const PARK_KEY: &str = "waits_for";
/// The key in the park record holding when the wait began (RFC 3339).
const SINCE_KEY: &str = "since";
/// A wait older than this is counted as the owner's by the stale rollup.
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

/// Whether the wait of `branch` can no longer end by itself: its sibling is parked (with a decision,
/// waiting itself or by hand), or the wait is older than [`STALE_WAIT_SECS`]. Such a wait is the
/// owner's to hear about.
pub(super) fn wait_is_stuck(manifest: &Manifest, branch: &Branch, now: DateTime<Utc>) -> bool {
    let Some(park) = branch.park.as_ref() else {
        return false;
    };
    let since = park
        .get(SINCE_KEY)
        .and_then(Value::as_str)
        .and_then(|at| DateTime::parse_from_rfc3339(at).ok());
    if since.is_some_and(|at| {
        now - at.with_timezone(&Utc) >= chrono::Duration::seconds(STALE_WAIT_SECS)
    }) {
        return true;
    }
    waits_on(branch)
        .and_then(|target| holding_branch(manifest, target))
        .is_some_and(|target| target.state == PARKED)
}

/// Puts `name` in a wait on `target`. `false` (nothing changed) when the branch is not at work,
/// the sibling (a branch, or by name a pending start) is unknown or dropped, or the branch already
/// waited [`MAX_WAITS`] times.
pub(super) fn begin(manifest: &mut Manifest, name: &str, target: &str) -> bool {
    let sibling_name = match sibling(manifest, name, target) {
        Some(sibling) if sibling.state != "dropped" => sibling.name.clone(),
        None if target != name && pending_record(manifest, target).is_some() => target.to_owned(),
        _ => return false,
    };
    if chain_is_stuck(manifest, name, &sibling_name) {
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
            Some(sibling) if landed(sibling) => true,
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
    format!(
        "\n\nThe sibling branch `{sibling}` you waited for has landed. {merge}Then continue the \
         node from where you stopped; do not close `blocked` on that prerequisite again."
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
    if !begin(&mut job.manifest, name, &target) {
        return Ok(false);
    }
    persist(&state.pool, job).await?;
    let line = format!(
        "{}: branch {name} waits for sibling {target} to land; it starts again when it has",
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
        for item in resumed.iter_mut().filter(|item| item.landed) {
            let refused = match &item.node {
                Some(node) => budget_refusal(pool, node).await.is_some(),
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
        if let Err(error) =
            start_node_again(state, &node, &item.sibling, feature_branch.as_deref()).await
        {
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
            if !sibling(&job.manifest, &me, &target).is_some_and(landed) {
                continue;
            }
            if budget_refusal(pool, &node_id).await.is_some() {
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
        if let Err(error) =
            start_node_again(state, &node_id, &target, feature_branch.as_deref()).await
        {
            tracing::warn!(job = job_id, node = %node_id, %error, "could not start a node again after its waits-for decision closed");
        }
        crate::conductor::sweep::wake();
    }
    Ok(())
}

async fn start_node_again(
    state: &AppState,
    node: &str,
    sibling: &str,
    feature_branch: Option<&str>,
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
    let key = format!("{KEY_PREFIX}{sibling}-{dead_run}");
    relaunch_node(
        state,
        node,
        &dead_run,
        &key,
        Some(&relaunch_suffix(sibling, feature_branch)),
    )
    .await
    .map(|_| ())
}

#[cfg(test)]
mod tests {
    use super::super::driver::tests::{FakeGate, Fixture, code_branch};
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
}
