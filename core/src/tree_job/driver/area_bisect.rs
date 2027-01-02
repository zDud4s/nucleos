//! A red area gate is bisected over the area's leaf merges and only the culprit leaf is reopened.
//!
//! One probe is in the verify queue at a time, in a detached worktree beside the area's. The
//! probes' answers and the ticket in flight are kept in the area's `Branch.extra`, so a restarted
//! daemon replays them through the pure stepper and goes on. A leaf is named only when its merge
//! was seen red and the commit before it green. Anything less leaves the red to today's fix on the
//! area node.

use std::collections::BTreeMap;
use std::path::Path;

use serde::{Deserialize, Serialize};

use super::super::gate::{FAILED_KEY, failed_tests_of, failures_from_extra};
use super::super::gate_role::{GateRole, gate_role};
use super::super::open::{FIX_PREFIX, relaunch_node};
use super::super::relaunch::{BudgetGate, budget_gate};
use super::super::{landing, worktree_heal};
use super::{git, node_report, persist, persist_wait};
use crate::state::AppState;
use crate::tree_job::engine::{apply_transition, reopen_merged};
use crate::tree_job::fix_prompt::{fix_suffix, last_findings};
use crate::tree_job::store::TreeJob;
use crate::verify::bisect::{Bisection, Candidate, Next, Probe, Verdict};
use crate::verify::plan::{Kind, ScopeArg};
use crate::verify::{Caller, GateTerms, VerifyArgs};

/// `Branch.extra` of the area: the bisection of the red at one head.
const STATE_KEY: &str = "area_bisect";
/// `Branch.extra` of a leaf: a bisection reopened it once, and does not do so again.
const REOPENED_KEY: &str = "area_bisect_reopened";

/// One leaf's merge into the area.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct Merge {
    sha: String,
    parent: String,
    leaf: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
enum Seen {
    Green,
    Red,
    Unknown,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Saved {
    /// The area head whose gate was red.
    head: String,
    /// `(group, test ids)` that were red there.
    failed: Vec<(String, Vec<String>)>,
    /// Oldest first.
    merges: Vec<Merge>,
    seen: BTreeMap<String, Seen>,
    /// The commit being probed and its ticket.
    ticket: Option<(String, i64)>,
    /// Given up: this head is not bisected again.
    over: bool,
}

#[derive(Debug, PartialEq, Eq)]
enum Move {
    Probe(String),
    Culprit(String),
    GiveUp,
}

/// The next step, from the recorded answers alone.
fn next_move(saved: &Saved) -> Move {
    let mut bisection = Bisection::new(
        saved
            .merges
            .iter()
            .map(|merge| Candidate {
                sha: merge.sha.clone(),
                changes_map: false,
            })
            .collect(),
    );
    loop {
        match bisection.next() {
            Next::Probe(sha) => {
                let probe = match saved.seen.get(&sha) {
                    None => return Move::Probe(sha),
                    Some(Seen::Green) => Probe::Green,
                    Some(Seen::Red) => Probe::Red,
                    Some(Seen::Unknown) => Probe::Inconclusive,
                };
                if bisection.record(&sha, probe).is_err() {
                    return Move::GiveUp;
                }
            }
            // The stepper assumes the ends; both sides of the culprit are measured here. A red
            // that predates every leaf, or comes from the area's own commits, names no leaf.
            Next::Done(Verdict::Culprit { sha, .. }) => {
                let Some(merge) = saved.merges.iter().find(|merge| merge.sha == sha) else {
                    return Move::GiveUp;
                };
                for (commit, wanted) in [(&merge.sha, Seen::Red), (&merge.parent, Seen::Green)] {
                    match saved.seen.get(commit) {
                        None => return Move::Probe(commit.clone()),
                        Some(seen) if *seen == wanted => {}
                        Some(_) => return Move::GiveUp,
                    }
                }
                return Move::Culprit(merge.leaf.clone());
            }
            Next::Done(_) => return Move::GiveUp,
        }
    }
}

/// What a finished probe ticket says. Green needs every wanted group to have run and passed: a
/// recheck skips a group it cannot select tests in, and that measured nothing.
fn read_probe(
    verdict: &str,
    passed: &[&str],
    red: &[(String, Vec<String>)],
    wanted: &[(String, Vec<String>)],
) -> Seen {
    match verdict {
        "passed" if wanted.iter().all(|(g, _)| passed.contains(&g.as_str())) => Seen::Green,
        "failed"
            if red.iter().any(|(group, ids)| {
                wanted
                    .iter()
                    .any(|(g, w)| g == group && ids.iter().any(|id| w.contains(id)))
            }) =>
        {
            Seen::Red
        }
        _ => Seen::Unknown,
    }
}

fn saved_of(job: &TreeJob, area: &str) -> Option<Saved> {
    let value = job.manifest.branches.get(area)?.extra.get(STATE_KEY)?;
    serde_json::from_value(value.clone()).ok()
}

async fn keep(
    state: &AppState,
    job: &mut TreeJob,
    area: &str,
    saved: &Saved,
) -> Result<(), String> {
    let value = serde_json::to_value(saved).map_err(|e| e.to_string())?;
    if let Some(branch) = job.manifest.branches.get_mut(area) {
        branch.extra.insert(STATE_KEY.to_owned(), value);
    }
    persist_wait(&state.pool, job).await
}

/// Goes on with a bisection already under way. `true`: the red is being handled here.
pub(super) async fn resume(
    state: &AppState,
    job: &mut TreeJob,
    area: &str,
) -> Result<bool, String> {
    match saved_of(job, area) {
        Some(saved) if !saved.over => step(state, job, area).await,
        _ => Ok(false),
    }
}

/// Starts or advances the bisection of a red area, never waiting for a ticket. `false` leaves the
/// red to the caller's fix of the area node.
pub(super) async fn step(state: &AppState, job: &mut TreeJob, area: &str) -> Result<bool, String> {
    if gate_role(&job.manifest, area) != GateRole::AreaFull {
        return Ok(false);
    }
    let Some(executor) = crate::verify::installed() else {
        return Ok(false);
    };
    let root = job.manifest.project_root.clone();
    let Some(branch) = job.manifest.branches.get(area) else {
        return Ok(false);
    };
    let (Some(git_branch), Some(worktree)) = (branch.git_branch.clone(), branch.worktree.clone())
    else {
        return Ok(false);
    };
    let Ok(head) = git(&root, &["rev-parse", "--verify", &git_branch]).await else {
        return Ok(false);
    };
    let head = head.trim().to_owned();
    let mut saved = match saved_of(job, area).filter(|saved| saved.head == head) {
        Some(saved) if saved.over => return Ok(false),
        Some(saved) => saved,
        None => {
            let failed = branch
                .extra
                .get(FAILED_KEY)
                .map(failures_from_extra)
                .unwrap_or_default();
            if failed.is_empty() {
                return Ok(false);
            }
            let merges = leaf_merges(job, area, &git_branch).await;
            if merges.is_empty() {
                return Ok(false);
            }
            Saved {
                head,
                failed,
                merges,
                seen: BTreeMap::new(),
                ticket: None,
                over: false,
            }
        }
    };

    if let Some((sha, id)) = saved.ticket.clone() {
        let read = crate::verify::read_ticket_with(&state.pool, None, id, false)
            .await
            .map_err(|e| e.to_string())?;
        let seen = match read {
            None => Seen::Unknown,
            Some((ticket, _)) if !ticket.done => {
                keep(state, job, area, &saved).await?;
                return Ok(true);
            }
            Some((ticket, _)) => {
                let passed: Vec<&str> = ticket
                    .units
                    .iter()
                    .filter(|unit| unit.status == "passed")
                    .filter_map(|unit| unit.group.as_deref())
                    .collect();
                read_probe(
                    ticket.verdict.as_deref().unwrap_or_default(),
                    &passed,
                    &failed_tests_of(&ticket),
                    &saved.failed,
                )
            }
        };
        saved.seen.insert(sha, seen);
        saved.ticket = None;
    }

    match next_move(&saved) {
        Move::Probe(sha) => {
            let probe_tree = format!("{worktree}-bisect");
            let checked_out = checkout(&root, &probe_tree, &sha).await;
            let submitted = if let Err(error) = checked_out {
                Err(error)
            } else {
                let args = VerifyArgs {
                    kind: Kind::Test,
                    scope: ScopeArg::Scope,
                    worktree: Some(probe_tree.clone()),
                    files: None,
                    base: saved.merges.first().map(|merge| merge.parent.clone()),
                    wait: false,
                    cover: false,
                    task_id: None,
                    groups: None,
                    force: false,
                };
                let terms = GateTerms {
                    fix: true,
                    unit_timeout_secs: 0,
                    recheck: Some(saved.failed.clone()),
                    queued_since_ms: None,
                };
                let caller = Caller::Job(landing::scope_caller_id(&job.id));
                crate::verify::submit_narrowed_with(&executor, caller, &args, terms)
                    .await
                    .map_err(|e| e.message().to_owned())
            };
            match submitted {
                Ok(id) => {
                    saved.ticket = Some((sha, id));
                    keep(state, job, area, &saved).await?;
                    return Ok(true);
                }
                Err(error) => {
                    tracing::warn!(job = %job.id, area, %error, "area bisect: no probe");
                }
            }
        }
        Move::Culprit(leaf) => match reopen(state, job, area, &leaf, &saved).await {
            Ok(()) => return Ok(true),
            Err(error) => {
                tracing::warn!(job = %job.id, area, leaf, %error, "area bisect: leaf not reopened");
            }
        },
        Move::GiveUp => {}
    }
    saved.over = true;
    keep(state, job, area, &saved).await?;
    Ok(false)
}

/// The merged leaves of `area`, in the order they landed on its branch.
async fn leaf_merges(job: &TreeJob, area: &str, git_branch: &str) -> Vec<Merge> {
    let root = &job.manifest.project_root;
    let leaves: BTreeMap<&str, &str> = job
        .manifest
        .branches
        .iter()
        .filter(|(_, b)| b.parent.as_deref() == Some(area) && b.state == "merged")
        .filter_map(|(name, b)| Some((b.extra.get("merge_sha")?.as_str()?, name.as_str())))
        .collect();
    let args = ["rev-list", "--first-parent", "-n", "2000", git_branch];
    let Ok(history) = git(root, &args).await else {
        return Vec::new();
    };
    let mut merges = Vec::new();
    for sha in history.lines().rev().map(str::trim) {
        let Some(leaf) = leaves.get(sha) else {
            continue;
        };
        let Ok(parent) = git(root, &["rev-parse", "--verify", &format!("{sha}^")]).await else {
            return Vec::new();
        };
        merges.push(Merge {
            sha: sha.to_owned(),
            parent: parent.trim().to_owned(),
            leaf: (*leaf).to_owned(),
        });
    }
    merges
}

/// Puts the probe worktree on `sha`, detached. It is kept for the next probe.
async fn checkout(root: &str, probe_tree: &str, sha: &str) -> Result<(), String> {
    if Path::new(probe_tree).join(".git").exists() {
        git(probe_tree, &["checkout", "--detach", "--force", sha]).await?;
    } else {
        let _ = git(root, &["worktree", "prune"]).await;
        let add = ["worktree", "add", "--detach", "--force", probe_tree, sha];
        git(root, &add).await?;
    }
    worktree_heal::restore_links(root, Path::new(probe_tree)).await;
    Ok(())
}

/// Starts the culprit leaf's node again on top of the area branch, and leaves the area `fixing` so
/// that it waits for the leaf and then gates once more.
async fn reopen(
    state: &AppState,
    job: &mut TreeJob,
    area: &str,
    leaf: &str,
    saved: &Saved,
) -> Result<(), String> {
    let branches = &job.manifest.branches;
    let (Some(area_branch), Some(held)) = (branches.get(area), branches.get(leaf)) else {
        return Err("branch vanished".to_owned());
    };
    if held.extra.contains_key(REOPENED_KEY) {
        return Err("a bisection already reopened this leaf".to_owned());
    }
    let (Some(node), Some(git_branch), Some(worktree), Some(onto)) = (
        held.node_id.clone(),
        held.git_branch.clone(),
        held.worktree.clone(),
        area_branch.git_branch.clone(),
    ) else {
        return Err("the leaf has no node, branch or worktree".to_owned());
    };
    let findings = last_findings(area_branch);
    let report = node_report(&state.pool, &node).await?;
    // A live run is the fix already started by a daemon that went down before it wrote so.
    if !report.live {
        let run = report.run_id.ok_or("the leaf never ran")?;
        if !matches!(budget_gate(&state.pool, &node).await, BudgetGate::Open) {
            return Err("the tree's budget does not open for a fix".to_owned());
        }
        let root = &job.manifest.project_root;
        worktree_heal::ensure(root, &worktree, Some(&git_branch), &onto).await?;
        // The leaf's work is in the area branch (squashed); `--keep` refuses to lose local edits.
        git(&worktree, &["reset", "--keep", &onto]).await?;
        // Read first, so the write is a CAS on the state it saw and the transition log beside it
        // names the move: a bisection's reopen is a state change of the node like any other.
        let was: String = sqlx::query_scalar("SELECT status FROM work_nodes WHERE id = ?")
            .bind(&node)
            .fetch_optional(&state.pool)
            .await
            .map_err(|e| e.to_string())?
            .ok_or("the leaf's node row is gone")?;
        let written = sqlx::query(
            "UPDATE work_nodes SET status = 'running', closed_at = NULL, summary = NULL \
             WHERE id = ? AND status = ?",
        )
        .bind(&node)
        .bind(&was)
        .execute(&state.pool)
        .await
        .map_err(|e| e.to_string())?;
        crate::transition::record_on(
            &state.pool,
            &written,
            "work_node",
            &node,
            &was,
            "running",
            "area_bisect_fix",
            None,
        )
        .await
        .map_err(|e| e.to_string())?;
        let tests: Vec<&str> = saved
            .failed
            .iter()
            .flat_map(|(_, ids)| ids.iter().map(String::as_str))
            .collect();
        let suffix = format!(
            "Your merged work turned the gate of area branch {area} red (found by bisection). \
             Failing tests: {}. Your branch now starts at the area's head.\n{}",
            tests.join(", "),
            fix_suffix(&findings)
        );
        let key = format!("{FIX_PREFIX}{run}");
        relaunch_node(state, &node, &run, &key, Some(&suffix)).await?;
    }
    let held = job
        .manifest
        .branches
        .get_mut(leaf)
        .ok_or("branch vanished")?;
    reopen_merged(held).map_err(|e| e.to_string())?;
    held.extra.insert(REOPENED_KEY.to_owned(), true.into());
    let area_branch = job
        .manifest
        .branches
        .get_mut(area)
        .ok_or("branch vanished")?;
    area_branch.extra.remove(STATE_KEY);
    apply_transition(area_branch, "fixing").map_err(|e| e.to_string())?;
    persist(&state.pool, job).await
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Four leaf merges `m1..m4`, each on the one before, over `base`.
    fn four() -> Saved {
        Saved {
            head: "m4".to_owned(),
            failed: vec![("core".to_owned(), vec!["a::b".to_owned()])],
            merges: (1..=4)
                .map(|i| Merge {
                    sha: format!("m{i}"),
                    parent: if i == 1 {
                        "base".to_owned()
                    } else {
                        format!("m{}", i - 1)
                    },
                    leaf: format!("leaf{i}"),
                })
                .collect(),
            seen: BTreeMap::new(),
            ticket: None,
            over: false,
        }
    }

    /// Answers every probe with `answer`, reloading the state from JSON each time, as a restarted
    /// daemon would.
    fn run(answer: impl Fn(&str) -> Seen) -> Move {
        let mut saved = four();
        for _ in 0..8 {
            saved = serde_json::from_value(serde_json::to_value(&saved).unwrap()).unwrap();
            match next_move(&saved) {
                Move::Probe(sha) => {
                    let seen = answer(&sha);
                    assert!(saved.seen.insert(sha, seen).is_none(), "probed twice");
                }
                done => return done,
            }
        }
        panic!("no verdict");
    }

    fn red_from(first: usize) -> impl Fn(&str) -> Seen {
        move |sha| match sha.strip_prefix('m').and_then(|i| i.parse::<usize>().ok()) {
            Some(i) if i >= first => Seen::Red,
            _ => Seen::Green,
        }
    }

    #[test]
    fn the_leaf_that_turned_the_area_red_is_named() {
        for first in 1..=4 {
            assert_eq!(run(red_from(first)), Move::Culprit(format!("leaf{first}")));
        }
    }

    #[test]
    fn a_red_that_no_leaf_made_names_nobody() {
        assert_eq!(run(|_| Seen::Red), Move::GiveUp);
        // Only the area's own commits after the last leaf are red.
        assert_eq!(run(|_| Seen::Green), Move::GiveUp);
        assert_eq!(run(|_| Seen::Unknown), Move::GiveUp);
    }

    #[test]
    fn a_probe_is_green_only_when_the_failed_group_ran() {
        let wanted = four().failed;
        assert_eq!(read_probe("passed", &["core"], &[], &wanted), Seen::Green);
        assert_eq!(read_probe("passed", &[], &[], &wanted), Seen::Unknown);
        assert_eq!(read_probe("failed", &[], &wanted, &wanted), Seen::Red);
        assert_eq!(read_probe("failed", &[], &[], &wanted), Seen::Unknown);
        assert_eq!(
            read_probe("errored", &["core"], &[], &wanted),
            Seen::Unknown
        );
    }
}
