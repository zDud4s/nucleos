//! Whether a new branch may start: the branches that hold a slot, the per-tree and project-wide caps
//! (`tree:` of `speed.yaml`), the disk the live branches still have to grow into and the overlap of
//! its paths with other branches. The project-wide cap counts runs; leaves that only wait on a gate
//! have a bound of their own, equal to the same cap.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path as FsPath;

use serde_json::Value;

use crate::execution::admission::AdmissionBook;
use crate::execution::concurrency::LIVE_RUN_STATUSES;
use crate::tree_job::budget::{Admission, check_admission, layer_cost_gb};
use crate::tree_job::engine::overlapping_branch;
use crate::tree_job::http::DOCS_LAYER;
use crate::tree_job::model::{Branch, Manifest, TERMINAL_STATES};
use crate::tree_job::root::ROOT_BRANCH;
use crate::tree_job::store;

/// The states of a branch that hold a slot and grow on disk.
/// `queued` and `parked` are not among them.
pub(super) const LIVE_STATES: [&str; 7] = [
    "open",
    "building",
    "gating",
    "green",
    "red",
    "reviewing",
    "fixing",
];
/// The live states whose build output can still grow. `green` and `reviewing` have already built and
/// only wait on a reviewer, so they reserve no disk for growth.
const GROWING_STATES: [&str; 5] = ["open", "building", "gating", "red", "fixing"];
/// The states in which a leaf really consumes build/test capacity. `green`, `red`, `reviewing` and
/// `open` wait on a reviewer or an owner and hold no CPU, so they take no global slot.
const ACTIVE_STATES: [&str; 3] = ["building", "gating", "fixing"];
/// The defaults of `tree:` in `speed.yaml`, used when a project has no config.
const DEFAULT_FLOOR_GB: f64 = 15.0;
const DEFAULT_MAX_LIVE_BRANCHES: usize = 4;
/// The heavy broker's target slots: the project-wide default for live leaves over all trees.
const DEFAULT_MAX_LIVE_BRANCHES_GLOBAL: usize = 4;

pub(super) fn live_code_branches(manifest: &Manifest) -> impl Iterator<Item = &Branch> {
    manifest
        .branches
        .values()
        .filter(|branch| branch.layer != DOCS_LAYER && LIVE_STATES.contains(&branch.state.as_str()))
}

/// Decides whether a new branch of `layer` may start. Growth first: every live code branch that can
/// still grow (`GROWING_STATES`) will grow to its layer's cost, so what it has yet to take is subtracted from the free disk
/// (an absent size counts as 0). Then the cap on live branches, then [`check_admission`]. The root
/// branch only plans and delegates, so it is charged no growth, though it still takes a slot.
pub fn branch_admission(
    book: &AdmissionBook,
    manifest: &Manifest,
    layer: &str,
    free_disk_gb: f64,
    floor_gb: f64,
    max_live_branches: usize,
    live_sizes_gb: &BTreeMap<String, f64>,
) -> Admission {
    if layer == DOCS_LAYER {
        return check_admission(book, manifest, layer, free_disk_gb, floor_gb);
    }
    let growth_gb: f64 = live_code_branches(manifest)
        .filter(|branch| branch.name != ROOT_BRANCH)
        .filter(|branch| GROWING_STATES.contains(&branch.state.as_str()))
        .map(|branch| {
            let size = live_sizes_gb.get(&branch.name).copied().unwrap_or(0.0);
            (layer_cost_gb(manifest, &branch.layer) - size).max(0.0)
        })
        .sum();
    // A branch whose gate waits out a load backoff runs nothing, for hours at most: it still grows
    // on disk (counted above) but holds no slot, or a gate re-measuring under load starves every
    // other start.
    let live = live_code_branches(manifest)
        .filter(|branch| !super::retry::gate_waiting_on_load(&branch.extra))
        .count();
    let mut reasons = Vec::new();
    let capped = live >= max_live_branches;
    if capped {
        reasons.push(format!(
            "max_live_branches: {live} branches are live, the limit is {max_live_branches}"
        ));
    }
    let checked = check_admission(book, manifest, layer, free_disk_gb - growth_gb, floor_gb);
    let disk_only = checked.disk_only && !capped;
    let waitable = checked.waitable && !capped; // the cap lifts only when a branch ends
    reasons.extend(checked.reasons);
    if !reasons.is_empty() && growth_gb > 0.0 {
        reasons.push(format!(
            "{growth_gb:.1} GB is still to grow on the live branches and was counted against the disk"
        ));
    }
    Admission {
        admit: reasons.is_empty(),
        cost_gb: checked.cost_gb,
        reasons,
        disk_only,
        waitable,
    }
}

/// The first branch, by name, outside the new branch's base chain that still holds paths
/// overlapping `paths`. The chain is the base, its base, and so on, and is cut where a name repeats
/// or names no branch. The `parent` and its ancestors are exempt the same way: a child works inside
/// its parent's paths. It is filtered out before the search, since `overlapping_branch` answers
/// only the first overlap by name and that one may belong to the chain.
pub fn overlap_outside_base_chain(
    manifest: &Manifest,
    paths: &[String],
    base: Option<&str>,
    parent: Option<&str>,
) -> Option<String> {
    let mut chain = BTreeSet::new();
    let mut exempt = BTreeSet::new();
    if let Some(parent) = parent {
        exempt.insert(parent);
        for name in super::nesting::ancestors(manifest, parent) {
            if let Some((key, _)) = manifest.branches.get_key_value(&name) {
                exempt.insert(key.as_str());
            }
        }
    }
    let mut next = base;
    while let Some(name) = next {
        let Some(branch) = manifest.branches.get(name) else {
            break;
        };
        if !chain.insert(name) {
            break;
        }
        next = branch.base.as_deref();
    }
    let mut rest = manifest.clone();
    rest.branches
        .retain(|name, _| !chain.contains(name.as_str()) && !exempt.contains(name.as_str()));
    overlapping_branch(&rest, paths)
}

/// `tree.floor_gb` and `tree.max_live_branches` of the project's `speed.yaml`, else the defaults.
pub(super) fn tree_limits(project_root: &str) -> (f64, usize) {
    let doc =
        std::fs::read_to_string(FsPath::new(project_root).join(".nucleos/workflow/speed.yaml"))
            .ok()
            .and_then(|text| serde_yaml::from_str::<serde_yaml::Value>(&text).ok());
    let tree = doc.as_ref().and_then(|doc| doc.get("tree"));
    let floor = tree
        .and_then(|tree| tree.get("floor_gb"))
        .and_then(serde_yaml::Value::as_f64)
        .unwrap_or(DEFAULT_FLOOR_GB);
    let cap = tree
        .and_then(|tree| tree.get("max_live_branches"))
        .and_then(serde_yaml::Value::as_u64)
        .and_then(|cap| usize::try_from(cap).ok())
        .unwrap_or(DEFAULT_MAX_LIVE_BRANCHES);
    (floor, cap)
}

/// `tree.max_live_branches_global` of a `speed.yaml` text, else the default.
pub(super) fn global_cap_from_yaml(text: &str) -> usize {
    serde_yaml::from_str::<serde_yaml::Value>(text)
        .ok()
        .as_ref()
        .and_then(|doc| doc.get("tree"))
        .and_then(|tree| tree.get("max_live_branches_global"))
        .and_then(serde_yaml::Value::as_u64)
        .and_then(|cap| usize::try_from(cap).ok())
        .unwrap_or(DEFAULT_MAX_LIVE_BRANCHES_GLOBAL)
}

/// The project-wide cap on live leaves across all its trees (`tree.max_live_branches_global`).
pub(crate) fn global_cap(project_root: &str) -> usize {
    std::fs::read_to_string(FsPath::new(project_root).join(".nucleos/workflow/speed.yaml"))
        .map(|text| global_cap_from_yaml(&text))
        .unwrap_or(DEFAULT_MAX_LIVE_BRANCHES_GLOBAL)
}

/// Live leaves of `manifest` that may hold a slot: the root only plans and delegates, so it is not a
/// leaf, an orchestrator that only waits for its live children builds nothing (counting it would
/// deadlock a nested tree), and a gate waiting out a load backoff runs nothing. What such a leaf
/// weighs against the project cap is [`slot_use`].
pub(crate) fn slot_candidates(manifest: &Manifest) -> Vec<&Branch> {
    // A parent of any non-terminal branch (queued children included) or of a pending start is an
    // orchestrator, whatever its own state.
    let pending_parents = manifest
        .extra
        .get("pending_starts")
        .and_then(Value::as_object)
        .into_iter()
        .flat_map(|pending| pending.values())
        .filter_map(|record| record["parent"].as_str());
    let mut parents: BTreeSet<&str> = manifest
        .branches
        .values()
        .filter(|branch| !TERMINAL_STATES.contains(&branch.state.as_str()))
        .filter_map(|branch| branch.parent.as_deref())
        .collect();
    parents.extend(pending_parents);
    live_code_branches(manifest)
        .filter(|branch| ACTIVE_STATES.contains(&branch.state.as_str()))
        .filter(|branch| branch.name != ROOT_BRANCH)
        .filter(|branch| !parents.contains(branch.name.as_str()))
        .filter(|branch| !super::retry::gate_waiting_on_load(&branch.extra))
        .collect()
}

/// [`slot_candidates`] counted, with no look at the database.
#[cfg(test)]
pub(crate) fn slot_holding_branches(manifest: &Manifest) -> usize {
    slot_candidates(manifest).len()
}

/// What a candidate leaf weighs against the project-wide cap.
enum SlotUse {
    /// Its node has a live run, or it has no node yet (mid-open).
    Run,
    /// No live run, but a gate ticket of it is still in flight (queued or running).
    GateOnly,
    /// Neither: its run ended and nothing relaunched it yet (e.g. after the run-rate cap refused a
    /// relaunch). It counts as nothing, else a stuck tree would starve every other start.
    Nothing,
}

/// Classifies a candidate leaf. A storage error counts as nothing, as the cap is a throttle.
async fn slot_use(pool: &sqlx::SqlitePool, branch: &Branch) -> SlotUse {
    let Some(node_id) = branch.node_id.as_deref() else {
        return SlotUse::Run;
    };
    if node_has_live_run(pool, node_id).await {
        SlotUse::Run
    } else if gate_in_flight(pool, branch).await {
        SlotUse::GateOnly
    } else {
        SlotUse::Nothing
    }
}

/// Whether the current run of work node `node_id` is live (`running`, `awaiting_approval` or `queued`).
async fn node_has_live_run(pool: &sqlx::SqlitePool, node_id: &str) -> bool {
    let run_id: Option<String> =
        sqlx::query_scalar("SELECT run_id FROM work_nodes WHERE id = ? AND run_id IS NOT NULL")
            .bind(node_id)
            .fetch_optional(pool)
            .await
            .ok()
            .flatten();
    let Some(run_id) = run_id.and_then(|text| text.parse::<i64>().ok()) else {
        return false;
    };
    let status: Option<String> = sqlx::query_scalar("SELECT status FROM runs WHERE id = ?")
        .bind(run_id)
        .fetch_optional(pool)
        .await
        .ok()
        .flatten();
    status.is_some_and(|status| status == "queued" || LIVE_RUN_STATUSES.contains(&status.as_str()))
}

/// Whether any verify ticket the branch's gate holds exists and is not done yet.
async fn gate_in_flight(pool: &sqlx::SqlitePool, branch: &Branch) -> bool {
    for key in super::gate::TICKET_KEYS {
        let Some(id) = branch
            .extra
            .get(key)
            .and_then(|held| held.get("ticket"))
            .and_then(Value::as_i64)
        else {
            continue;
        };
        // Read-only: classifying would let a mere count inherit results.
        if let Ok(Some((ticket, _))) = crate::verify::read_ticket_with(pool, None, id, false).await
            && !ticket.done
        {
            return true;
        }
    }
    false
}

/// A project root for comparison: forward slashes, no trailing slash, ASCII-lowercase on Windows.
pub(crate) fn normalize_root(root: &str) -> String {
    let text = root.replace('\\', "/");
    let text = text.trim_end_matches('/');
    if cfg!(windows) {
        text.to_ascii_lowercase()
    } else {
        text.to_owned()
    }
}

/// Slots held over every unfinished tree of `project_root`: every leaf with a run, plus the
/// gate-only leaves beyond [`global_cap`]. Up to that many leaves of the whole project wait on a
/// gate for free, since a gate may queue for hours; past it they take slots again, so new starts
/// stop at twice the cap of both together and the gate backlog stays bounded. A job that cannot be
/// listed counts as 0: the global cap is a throttle, it must not turn a storage error into a
/// refusal.
pub(crate) async fn project_live_branches(pool: &sqlx::SqlitePool, project_root: &str) -> usize {
    // A manifest keeps its root with forward slashes (`Manifest::new`); a caller may hold a native
    // Windows path.
    let wanted = normalize_root(project_root);
    let Ok(jobs) = store::list_non_terminal(pool).await else {
        return 0;
    };
    let mut running = 0;
    let mut gate_only: usize = 0;
    for job in jobs
        .iter()
        .filter(|job| normalize_root(&job.manifest.project_root) == wanted)
    {
        for branch in slot_candidates(&job.manifest) {
            match slot_use(pool, branch).await {
                SlotUse::Run => running += 1,
                SlotUse::GateOnly => gate_only += 1,
                SlotUse::Nothing => {}
            }
        }
    }
    running + gate_only.saturating_sub(global_cap(project_root))
}

/// Whether the project already holds `cap` or more slots ([`project_live_branches`]).
pub(crate) fn global_cap_reached(project_live: usize, cap: usize) -> bool {
    project_live >= cap
}

/// Adds the project-wide cap to an admission: at the cap a code branch is refused with a reason
/// that starts with `max_live_branches_global`. Unlike the per-tree cap it is a wait: a run or gate of
/// any tree that ends frees it, unless something else already refused it for good. A docs branch takes
/// no slot and is untouched.
// Soft cap: two simultaneous interactive starts can both read the same count and overshoot by one.
pub fn apply_global_cap(
    mut admission: Admission,
    layer: &str,
    project_live: usize,
    cap: usize,
) -> Admission {
    if layer == DOCS_LAYER || !global_cap_reached(project_live, cap) {
        return admission;
    }
    // A refusal that was already not waitable (the per-tree cap) stays so.
    admission.waitable = admission.admit || admission.waitable;
    admission.admit = false;
    admission.disk_only = false;
    admission.reasons.insert(
        0,
        format!(
            "max_live_branches_global: {project_live} slots are held in the project (running leaves and gate backlog over the limit), the limit is {cap}"
        ),
    );
    admission
}
