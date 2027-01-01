//! Whether a new branch may start: the branches that hold a slot, the per-tree and project-wide caps
//! (`tree:` of `speed.yaml`), the disk the live branches still have to grow into and the overlap of
//! its paths with other branches.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path as FsPath;

use serde_json::Value;

use crate::execution::admission::AdmissionBook;
use crate::execution::capacity_reserve::reserved_slots;
use crate::execution::concurrency::LIVE_RUN_STATUSES;
use crate::tree_job::budget::{Admission, check_admission, layer_cost_gb};
use crate::tree_job::engine::overlapping_branch;
use crate::tree_job::http::DOCS_LAYER;
use crate::tree_job::model::{Branch, Manifest, TERMINAL_STATES};
use crate::tree_job::root::{ROOT_BRANCH, ROOT_START_KEY, start_exhausted};
use crate::tree_job::root_disk::is_admission_refusal;
use crate::tree_job::store;
use crate::work_nodes::sets_overlap;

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
/// How long an opened branch with no node bound yet holds a slot. The binding follows the open at
/// once; the limit keeps a start that died between the two from holding the slot for ever.
const RESERVATION_MINUTES: i64 = 10;
/// `Branch::extra` key of a branch an answer is putting back to work (`resume_queue`).
pub(super) const RESUME_RESERVED_KEY: &str = "resume_reserved_at";
/// `Branch::extra` key of the moment `open_branch` took a code branch's slot.
pub(super) const SLOT_RESERVED_KEY: &str = "slot_reserved_at";
/// Held, process-wide, over a project-cap check and the write that makes the winner count, so two
/// trees cannot take the same free slot. The innermost lock: taken after the job lock (and after the
/// pending-start replay lock), and nothing else is locked while it is held.
pub(super) static ADMISSION: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
/// The defaults of `tree:` in `speed.yaml`, used when a project has no config.
const DEFAULT_FLOOR_GB: f64 = 15.0;
const DEFAULT_MAX_LIVE_BRANCHES: usize = 4;
/// The heavy broker's target slots: the project-wide default for live leaves over all trees.
const DEFAULT_MAX_LIVE_BRANCHES_GLOBAL: usize = 4;
/// Live leaves allowed across the project's VIP trees (`tree.max_live_vip`).
pub(crate) const DEFAULT_MAX_LIVE_VIP: usize = 4;
/// What a refusal by each project cap starts with.
const GLOBAL_CAP_LABEL: &str = "max_live_branches_global";
const VIP_CAP_LABEL: &str = "max_live_vip";
/// The manifest key a VIP (priority) launch is stored under.
pub(crate) const PRIORITY_KEY: &str = "priority";

/// Whether the tree of `manifest` was launched with `priority: true`: it starts ahead of every other
/// tree and counts against its own cap (`tree.max_live_vip`), not the shared ones.
pub(crate) fn is_vip(manifest: &Manifest) -> bool {
    manifest
        .extra
        .get(PRIORITY_KEY)
        .and_then(Value::as_bool)
        .unwrap_or(false)
}

/// `tree.max_live_vip` of a `speed.yaml` text, else [`DEFAULT_MAX_LIVE_VIP`]. A zero keeps the default.
pub(crate) fn vip_cap_from_yaml(text: &str) -> usize {
    serde_yaml::from_str::<serde_yaml::Value>(text)
        .ok()
        .as_ref()
        .and_then(|doc| doc.get("tree"))
        .and_then(|tree| tree.get("max_live_vip"))
        .and_then(serde_yaml::Value::as_u64)
        .and_then(|cap| usize::try_from(cap).ok())
        .filter(|cap| *cap > 0)
        .unwrap_or(DEFAULT_MAX_LIVE_VIP)
}

/// The project-wide cap on live leaves of VIP trees (`tree.max_live_vip`).
pub(crate) fn vip_cap(project_root: &str) -> usize {
    std::fs::read_to_string(FsPath::new(project_root).join(".nucleos/workflow/speed.yaml"))
        .map(|text| vip_cap_from_yaml(&text))
        .unwrap_or(DEFAULT_MAX_LIVE_VIP)
}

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
        .filter(|branch| !super::inherited_wait::is_held(branch))
        .map(|branch| {
            let size = live_sizes_gb.get(&branch.name).copied().unwrap_or(0.0);
            (layer_cost_gb(manifest, &branch.layer) - size).max(0.0)
        })
        .sum();
    // A branch whose gate waits out a load backoff runs nothing, for hours at most: it still grows
    // on disk (counted above) but holds no slot, or a gate re-measuring under load starves every
    // other start.
    // An orchestrator that only waits on its children holds no slot either, or its own queued
    // child would wait on it for ever. The root's children name no parent, so it waits as soon
    // as the tree holds any unfinished branch or pending start besides it. An answered branch
    // queued for a slot is unfinished though `parked`, or the root would hold its slot for ever.
    let waiting = waiting_parents(manifest);
    let root_waits = manifest.branches.values().any(|branch| {
        branch.name != ROOT_BRANCH
            && (!TERMINAL_STATES.contains(&branch.state.as_str())
                || crate::tree_job::resume_queue::is_queued(branch))
    }) || pending_records(manifest).next().is_some();
    let live = live_code_branches(manifest)
        .filter(|branch| !super::retry::gate_waiting_on_load(&branch.extra))
        .filter(|branch| !waiting.contains(branch.name.as_str()))
        .filter(|branch| !(branch.name == ROOT_BRANCH && root_waits))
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
    let waitable = capped || checked.waitable; // a sibling that ends frees the cap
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

/// Holds a new code branch back while a conflict resolution or landing fix of the project waits for
/// a slot (`concurrency::finishers_waiting`), so the slot a finishing branch frees reaches it and
/// not another start. A wait, not a refusal for good. A docs branch takes no slot and is untouched,
/// as is a start with no project to look up.
pub fn with_finishers(
    mut admission: Admission,
    project_id: Option<&str>,
    layer: &str,
) -> Admission {
    let Some(project_id) = project_id else {
        return admission;
    };
    if layer == DOCS_LAYER || !crate::execution::concurrency::finishers_waiting(project_id) {
        return admission;
    }
    // A refusal that was already not waitable stays so.
    admission.waitable = admission.admit || admission.waitable;
    admission.admit = false;
    admission.disk_only = false;
    admission
        .reasons
        .push("a conflict resolution is waiting for a slot; new branches wait".to_owned());
    admission
}

/// The first branch, by name, outside the new branch's base chain that still holds paths
/// overlapping `paths`. The chain is the base, its base, and so on (through pending starts too), and
/// is cut where a name repeats or names neither. The `parent` and its ancestors are exempt the same
/// way: a child works inside its parent's paths. So is a branch still to start that waits, through
/// its own base chain, for the parent or one of its ancestors to land ([`waits_for_landing_of`]).
/// They are filtered out before the search, since `overlapping_branch` answers only the first
/// overlap by name and that one may be exempt.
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
        let base = match manifest.branches.get(name) {
            Some(branch) => branch.base.as_deref(),
            None => match super::pending_start::pending_record(manifest, name) {
                Some(record) => record["base"].as_str(),
                None => break,
            },
        };
        if !chain.insert(name) {
            break;
        }
        next = base;
    }
    let mut rest = manifest.clone();
    rest.branches.retain(|name, branch| {
        !chain.contains(name.as_str())
            && !exempt.contains(name.as_str())
            && !waits_for_landing_of(manifest, branch, &exempt)
    });
    overlapping_branch(&rest, paths)
}

/// PURE: whether `branch` has not started and cannot start before one of `holders` lands: its base
/// chain reaches one of them through unmerged links only. Its claim must not hold back work inside
/// such a holder, which would then never land.
fn waits_for_landing_of(manifest: &Manifest, branch: &Branch, holders: &BTreeSet<&str>) -> bool {
    if branch.state != "queued" || branch.worktree.is_some() {
        return false;
    }
    let mut seen = BTreeSet::new();
    let mut next = branch.base.as_deref();
    while let Some(name) = next {
        if !seen.insert(name) || !super::pending_start::base_still_unmerged(manifest, name) {
            break;
        }
        if holders.contains(name) {
            return true;
        }
        next = match manifest.branches.get(name) {
            Some(link) => link.base.as_deref(),
            None => super::pending_start::pending_record(manifest, name)
                .and_then(|record| record["base"].as_str()),
        };
    }
    false
}

/// The refusal for a new start `name` whose `paths` overlap those of another start still waiting
/// to run, naming the first such one by name. A record of a branch already in the tree is left to
/// [`overlap_outside_base_chain`] and its exemptions. A waiting start with no branch can be nobody's
/// base or parent, so it has none.
pub(super) fn pending_overlap(
    manifest: &Manifest,
    name: &str,
    paths: &[String],
    base: Option<&str>,
) -> Option<String> {
    let pending = manifest.extra.get("pending_starts")?.as_object()?;
    // A start built on a pending base works inside that base's paths: the base chain is exempt.
    let mut chain = BTreeSet::new();
    let mut next = base;
    while let Some(link) = next {
        if !chain.insert(link) {
            break;
        }
        next = match manifest.branches.get(link) {
            Some(branch) => branch.base.as_deref(),
            None => super::pending_start::pending_record(manifest, link)
                .and_then(|record| record["base"].as_str()),
        };
    }
    pending
        .iter()
        .filter(|(other, _)| {
            other.as_str() != name
                && !manifest.branches.contains_key(*other)
                && !chain.contains(other.as_str())
        })
        .find(|(_, record)| {
            let held: Vec<String> = record["paths"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|path| path.as_str().map(str::to_owned))
                .collect();
            sets_overlap(&held, paths).is_some()
        })
        .map(|(other, _)| {
            format!(
                "paths overlap pending start {other}: it is already queued and the daemon will \
                 start it by itself, so no new start is needed"
            )
        })
}

/// `tree.floor_gb` and `tree.max_live_branches` of the project's `speed.yaml`, else the defaults.
/// With `tree.max_live_branches_mode: auto` the configured cap is the floor of the auto value the
/// daemon keeps (`capacity_auto::speed`); `floor_gb` keeps blocking in either mode.
pub(super) fn tree_limits(project_root: &str) -> (f64, usize) {
    let text =
        std::fs::read_to_string(FsPath::new(project_root).join(".nucleos/workflow/speed.yaml"))
            .unwrap_or_default();
    let (floor, cap) = limits_from_yaml(&text);
    let cap =
        crate::execution::capacity_auto::speed::live_branches_in_mode(&text, project_root, cap);
    (floor, cap)
}

/// [`tree_limits`] of a `speed.yaml` text as configured (mode `fixed`): a missing or unreadable
/// value keeps its default.
pub(crate) fn limits_from_yaml(text: &str) -> (f64, usize) {
    let doc = serde_yaml::from_str::<serde_yaml::Value>(text).ok();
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

/// The records of the starts waiting in `manifest`.
fn pending_records(manifest: &Manifest) -> impl Iterator<Item = &Value> {
    manifest
        .extra
        .get("pending_starts")
        .and_then(Value::as_object)
        .into_iter()
        .flat_map(|pending| pending.values())
}

/// The parents of any non-terminal branch (queued children included) or of a pending start: they
/// are orchestrators waiting on children, whatever their own state.
pub(super) fn waiting_parents(manifest: &Manifest) -> BTreeSet<&str> {
    manifest
        .branches
        .values()
        .filter(|branch| !TERMINAL_STATES.contains(&branch.state.as_str()))
        .filter_map(|branch| branch.parent.as_deref())
        .chain(pending_records(manifest).filter_map(|record| record["parent"].as_str()))
        .collect()
}

/// Live leaves of `manifest` that hold a slot: the root only plans and delegates, so it is not a
/// leaf, an orchestrator that only waits for its live children builds nothing (counting it would
/// deadlock a nested tree), and a gate waiting out a load backoff runs nothing. A just-opened branch
/// still waiting for its node is [`reserved`] and holds its slot. Whether a candidate really
/// consumes anything is [`consumes_capacity`]. Both project caps count with this.
pub(crate) fn slot_candidates(manifest: &Manifest) -> Vec<&Branch> {
    let parents = waiting_parents(manifest);
    live_code_branches(manifest)
        .filter(|branch| {
            ACTIVE_STATES.contains(&branch.state.as_str()) || reserved(branch) || resuming(branch)
        })
        .filter(|branch| branch.name != ROOT_BRANCH)
        .filter(|branch| !parents.contains(branch.name.as_str()))
        .filter(|branch| !super::retry::gate_waiting_on_load(&branch.extra))
        .filter(|branch| !super::inherited_wait::is_held(branch))
        .collect()
}

/// [`slot_candidates`] counted, with no look at the database. The per-tree and sync counts use this.
pub(crate) fn slot_holding_branches(manifest: &Manifest) -> usize {
    slot_candidates(manifest).len()
}

/// The [`slot_candidates`] of `manifest` that really [consume capacity](consumes_capacity). Every
/// project-wide count (`max_live_branches_global`, `max_live_vip`, `max_live_leaves`) sums this.
///
/// The future is boxed and type-erased on purpose: it is awaited deep inside the background
/// task's future, and its nested type there overflowed rustc's query depth limit (#748).
pub(crate) fn consuming_leaves<'a>(
    pool: &'a sqlx::SqlitePool,
    manifest: &'a Manifest,
) -> std::pin::Pin<Box<dyn std::future::Future<Output = usize> + Send + 'a>> {
    Box::pin(async move {
        let mut live = 0;
        for branch in slot_candidates(manifest) {
            if consumes_capacity(pool, branch).await {
                live += 1;
            }
        }
        live
    })
}

/// Whether a candidate leaf really consumes build/test capacity: its node has a live run, or a gate
/// ticket of it is still in flight. A leaf in an active state with neither (its run ended and
/// nothing relaunched it yet, e.g. after the run-rate cap refused a relaunch) takes no global slot,
/// else a stuck tree would starve every other start. A leaf with no node yet is mid-open and
/// counts, unless its slot reservation is older than [`RESERVATION_MINUTES`] (a start that died
/// before binding its node); a storage error counts as nothing, as the cap is a throttle.
async fn consumes_capacity(pool: &sqlx::SqlitePool, branch: &Branch) -> bool {
    if resuming(branch) {
        return true;
    }
    let Some(node_id) = branch.node_id.as_deref() else {
        return !reservation_expired(branch);
    };
    node_has_live_run(pool, node_id).await || gate_in_flight(pool, branch).await
}

/// Whether `branch` carries a slot reservation older than [`RESERVATION_MINUTES`]. A branch with no
/// readable reservation has not expired (the manifest predates the key).
fn reservation_expired(branch: &Branch) -> bool {
    branch
        .extra
        .get(SLOT_RESERVED_KEY)
        .and_then(Value::as_str)
        .and_then(|at| chrono::DateTime::parse_from_rfc3339(at).ok())
        .is_some_and(|at| {
            chrono::Utc::now().signed_duration_since(at)
                >= chrono::Duration::minutes(RESERVATION_MINUTES)
        })
}

/// How long a `queued` run counts as live. Startup recovery leaves `queued` rows alone, so a run
/// whose spawn died with the daemon would otherwise hold its leaf's slot for ever.
const QUEUED_RUN_GRACE_MINUTES: i64 = 30;

/// Whether the current run of work node `node_id` is live: `running`, `awaiting_approval`, or
/// `queued` for less than [`QUEUED_RUN_GRACE_MINUTES`] (an unreadable creation time counts).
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
    let row: Option<(String, Option<String>)> =
        sqlx::query_as("SELECT status, created_at FROM runs WHERE id = ?")
            .bind(run_id)
            .fetch_optional(pool)
            .await
            .ok()
            .flatten();
    let Some((status, created_at)) = row else {
        return false;
    };
    if status == "queued" {
        return !created_at
            .as_deref()
            .and_then(|at| chrono::DateTime::parse_from_rfc3339(at).ok())
            .is_some_and(|at| {
                chrono::Utc::now().signed_duration_since(at)
                    >= chrono::Duration::minutes(QUEUED_RUN_GRACE_MINUTES)
            });
    }
    LIVE_RUN_STATUSES.contains(&status.as_str())
}

/// Whether any verify ticket the branch's gate holds exists, is not done yet and has a unit
/// really executing (`verify::broker_wait::holds_slot`): a ticket whose units only queue, in the
/// executor or in the broker, runs nothing, so it holds no slot (it may queue for hours and would
/// fill the cap while nothing starts), and neither does one with nothing queued or running (its
/// units vanished or were never planned), which no run would ever finish.
async fn gate_in_flight(pool: &sqlx::SqlitePool, branch: &Branch) -> bool {
    held_tickets(pool, branch)
        .await
        .into_iter()
        .any(|(done, running)| !done && running)
}

/// The gate tickets `branch` holds that the verify queue still knows, as `(done, running)`: whether
/// the ticket finished and whether any of its units runs now. Read-only (`classify: false`):
/// classifying would let a mere count inherit results.
pub(super) async fn held_tickets(pool: &sqlx::SqlitePool, branch: &Branch) -> Vec<(bool, bool)> {
    let mut out = Vec::new();
    for key in super::gate::TICKET_KEYS {
        let Some(id) = branch
            .extra
            .get(key)
            .and_then(|held| held.get("ticket"))
            .and_then(Value::as_i64)
        else {
            continue;
        };
        if let Ok(Some((ticket, _))) = crate::verify::read_ticket_with(pool, None, id, false).await
        {
            let executing =
                !ticket.done && crate::verify::broker_wait::holds_slot(pool, &ticket).await;
            out.push((ticket.done, executing));
        }
    }
    out
}

/// Whether `branch` was just opened and still waits for its node: its slot is already taken.
fn reserved(branch: &Branch) -> bool {
    branch.state == "open" && branch.node_id.is_none() && fresh(branch, SLOT_RESERVED_KEY)
}

/// Whether an answer just put `branch` back to work and its node is about to start: the slot is
/// already taken, in whatever live state the park left it.
fn resuming(branch: &Branch) -> bool {
    fresh(branch, RESUME_RESERVED_KEY)
}

/// Whether `branch` carries a reservation under `key` younger than [`RESERVATION_MINUTES`].
fn fresh(branch: &Branch, key: &str) -> bool {
    branch
        .extra
        .get(key)
        .and_then(Value::as_str)
        .and_then(|at| chrono::DateTime::parse_from_rfc3339(at).ok())
        .is_some_and(|at| {
            chrono::Utc::now().signed_duration_since(at)
                < chrono::Duration::minutes(RESERVATION_MINUTES)
        })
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

/// Slot-holding live branches over every unfinished tree of `project_root`. When the jobs cannot
/// be listed the project counts as full (the cap itself), so a store fault never lets leaves past
/// the limit.
pub(crate) async fn project_live_branches(pool: &sqlx::SqlitePool, project_root: &str) -> usize {
    project_live_scoped(pool, project_root, false).await
}

/// [`project_live_branches`] over the VIP trees only.
pub(crate) async fn project_live_vip_branches(
    pool: &sqlx::SqlitePool,
    project_root: &str,
) -> usize {
    project_live_scoped(pool, project_root, true).await
}

async fn project_live_scoped(pool: &sqlx::SqlitePool, project_root: &str, only_vip: bool) -> usize {
    // A manifest keeps its root with forward slashes (`Manifest::new`); a caller may hold a native
    // Windows path.
    let wanted = normalize_root(project_root);
    let jobs = match store::list_non_terminal(pool).await {
        Ok(jobs) => jobs,
        Err(error) => {
            tracing::warn!(%error, "cannot count live branches; the project counts as full");
            return if only_vip {
                vip_cap(project_root)
            } else {
                global_cap(project_root)
            };
        }
    };
    let mut live = 0;
    for job in jobs
        .iter()
        .filter(|job| normalize_root(&job.manifest.project_root) == wanted)
        .filter(|job| !only_vip || is_vip(&job.manifest))
    {
        live += consuming_leaves(pool, &job.manifest).await;
    }
    live
}

/// Whether the project already runs `cap` or more leaves.
pub(crate) fn global_cap_reached(project_live: usize, cap: usize) -> bool {
    project_live >= cap
}

/// Whether `worktree` is the checkout of a branch of a live VIP tree. Fails open (`false`) on a
/// storage error: a unit that is wrongly not VIP only waits its turn.
pub(crate) async fn worktree_is_vip(pool: &sqlx::SqlitePool, worktree: &str) -> bool {
    let wanted = normalize_root(worktree);
    let Ok(jobs) = store::list_non_terminal(pool).await else {
        return false;
    };
    jobs.iter().filter(|job| is_vip(&job.manifest)).any(|job| {
        job.manifest.branches.values().any(|branch| {
            branch
                .worktree
                .as_deref()
                .is_some_and(|path| normalize_root(path) == wanted)
        })
    })
}

/// Whether unit `unit_id` gates a merge of a branch of a live VIP tree. A merge gate runs in a
/// composition worktree, which [`worktree_is_vip`] cannot place, so the tree is found from the merge
/// request that asked for the unit. Fails open (`false`).
pub(crate) async fn merge_unit_is_vip(pool: &sqlx::SqlitePool, unit_id: i64) -> bool {
    let merge: Option<(String, String)> = sqlx::query_as(
        "SELECT json_extract(v.args, '$.source'), v.project_root FROM verify_runs u
         JOIN verify_requests r ON r.id = u.origin_id AND u.origin = ?
         JOIN vcs_requests v ON r.caller = 'merge:' || v.id
         WHERE u.id = ?",
    )
    .bind(crate::verify::runs::ORIGIN_VERIFY)
    .bind(unit_id)
    .fetch_optional(pool)
    .await
    .ok()
    .flatten();
    let Some((source, root)) = merge else {
        return false;
    };
    let Ok(jobs) = store::list_non_terminal(pool).await else {
        return false;
    };
    jobs.iter()
        .any(|job| is_vip_source(&job.manifest, &root, &source))
}

/// Whether `source` of a merge in `project_root` is a branch of the VIP tree of `manifest`.
fn is_vip_source(manifest: &Manifest, project_root: &str, source: &str) -> bool {
    is_vip(manifest)
        && normalize_root(&manifest.project_root) == normalize_root(project_root)
        && (manifest.feature_branch == source || manifest.branches.contains_key(source))
}

/// The env var that names the tree a run belongs to, so the broker keys its queue by tree.
pub(crate) const TREE_ID_ENV: &str = "NUCLEOS_TREE_ID";

/// The id of the unfinished tree job that has a branch, the root's included, checked out at
/// `worktree`. `None` for any other path and on a storage error.
pub(crate) async fn worktree_tree_id(pool: &sqlx::SqlitePool, worktree: &str) -> Option<String> {
    let wanted = normalize_root(worktree);
    let jobs = store::list_non_terminal(pool).await.ok()?;
    jobs.into_iter()
        .find(|job| {
            job.manifest.branches.values().any(|branch| {
                branch
                    .worktree
                    .as_deref()
                    .is_some_and(|path| normalize_root(path) == wanted)
            })
        })
        .map(|job| job.id)
}

/// Adds the project-wide cap to an admission: at the cap a code branch is refused with a reason
/// that starts with `max_live_branches_global`. It is a wait: a leaf of any tree that ends
/// frees it, unless something else already refused it for good. A docs branch takes
/// no slot and is untouched.
// A caller that acts on the verdict holds `ADMISSION` from the count to the write.
pub fn apply_global_cap(
    admission: Admission,
    layer: &str,
    project_live: usize,
    cap: usize,
) -> Admission {
    apply_cap(admission, layer, project_live, cap, GLOBAL_CAP_LABEL)
}

/// The VIP counterpart of [`apply_global_cap`]: `vip_live` counts only VIP leaves and `cap` is
/// `tree.max_live_vip`; the refusal starts with `max_live_vip`.
pub fn apply_vip_cap(admission: Admission, layer: &str, vip_live: usize, cap: usize) -> Admission {
    apply_cap(admission, layer, vip_live, cap, VIP_CAP_LABEL)
}

/// Applies the project-wide cap that fits `manifest`: the shared one, or for a VIP tree the VIP one.
/// In a project with reserved slots, the last free one is held while the root of another tree waits
/// for it ([`held_for_waiting_root`]).
pub(crate) async fn apply_project_cap(
    pool: &sqlx::SqlitePool,
    manifest: &Manifest,
    admission: Admission,
    layer: &str,
) -> Admission {
    let root = &manifest.project_root;
    let (live, cap, label) = if is_vip(manifest) {
        let live = project_live_vip_branches(pool, root).await;
        (live, vip_cap(root), VIP_CAP_LABEL)
    } else {
        let live = project_live_branches(pool, root).await;
        (live, global_cap(root), GLOBAL_CAP_LABEL)
    };
    // The waiting root counts as one more live leaf, which only matters at the last free slot.
    if layer != DOCS_LAYER && live + 1 == cap && held_for_waiting_root(pool, manifest, label).await
    {
        let reason = format!(
            "{label}: {live} leaves are live in the project, the limit is {cap}, and the free \
             slot is held for a waiting root"
        );
        return refuse_for_cap(admission, reason);
    }
    if is_vip(manifest) {
        apply_vip_cap(admission, layer, live, cap)
    } else {
        apply_global_cap(admission, layer, live, cap)
    }
}

/// Whether the root start record of `manifest` is a wait that the project cap `label` refused. A
/// short disk or a busy database is not one: a freed slot would not start that root.
fn root_waits_for_cap(manifest: &Manifest, label: &str) -> bool {
    manifest.extra.get(ROOT_START_KEY).is_some_and(|record| {
        let error = record["error"].as_str().unwrap_or_default();
        record["busy"].as_bool() != Some(true)
            && (record["wait"].as_bool() == Some(true) || is_admission_refusal(error))
            && error.contains(&format!("{label}: "))
            && !error.contains("disk: ")
    })
}

/// Whether the tree of `manifest` must leave a free slot to the waiting root of another tree: a
/// non-terminal, unpaused, not start-exhausted job of the same project and VIP class, in a project
/// with reserved slots. A tree whose own root waits is never held, so two waiting roots cannot
/// deadlock. A store fault holds nothing: the cap itself still applies.
async fn held_for_waiting_root(pool: &sqlx::SqlitePool, manifest: &Manifest, label: &str) -> bool {
    if root_waits_for_cap(manifest, label) {
        return false;
    }
    let Ok(jobs) = store::list_non_terminal(pool).await else {
        return false;
    };
    let wanted = normalize_root(&manifest.project_root);
    let waiting = jobs
        .into_iter()
        .filter(|job| job.manifest.tree_id != manifest.tree_id)
        .filter(|job| normalize_root(&job.manifest.project_root) == wanted)
        .filter(|job| is_vip(&job.manifest) == is_vip(manifest))
        .filter(|job| root_waits_for_cap(&job.manifest, label) && !start_exhausted(job))
        .collect();
    for job in super::pause::unpaused(pool, waiting).await {
        if let Some(project_id) = job.project_id.as_deref()
            && reserved_slots(pool, project_id).await > 0
        {
            return true;
        }
    }
    false
}

fn apply_cap(
    admission: Admission,
    layer: &str,
    project_live: usize,
    cap: usize,
    label: &str,
) -> Admission {
    if layer == DOCS_LAYER || !global_cap_reached(project_live, cap) {
        return admission;
    }
    let reason =
        format!("{label}: {project_live} leaves are live in the project, the limit is {cap}");
    refuse_for_cap(admission, reason)
}

/// Turns `admission` into a cap refusal, with `reason` first.
fn refuse_for_cap(mut admission: Admission, reason: String) -> Admission {
    // A refusal that was already not waitable stays so.
    admission.waitable = admission.admit || admission.waitable;
    admission.admit = false;
    admission.disk_only = false;
    admission.reasons.insert(0, reason);
    admission
}

#[cfg(test)]
mod waiting_root_tests {
    use serde_json::json;

    use super::*;
    use crate::tree_job::store::TreeJob;

    const PROJECT: &str = "waiting-root-project";
    const AT: &str = "2026-12-24T10:00:00+00:00";
    const CAP_REFUSAL: &str = "the branch is not admitted: max_live_branches_global: 2 leaves \
                               are live in the project, the limit is 2";

    #[test]
    fn a_merge_is_vip_only_for_a_branch_of_a_vip_tree() {
        let mut manifest = Manifest::new("t", "feat/x", "goal", "/repo", &[]);
        assert!(!is_vip_source(&manifest, "/repo", "feat/x"));
        manifest.extra.insert(PRIORITY_KEY.to_owned(), json!(true));
        assert!(is_vip_source(&manifest, "/repo/", "feat/x"));
        assert!(!is_vip_source(&manifest, "/repo", "feat/other"));
        assert!(!is_vip_source(&manifest, "/elsewhere", "feat/x"));
    }

    fn job(id: &str, root: &str) -> TreeJob {
        TreeJob {
            id: id.to_owned(),
            root_node_id: format!("{id}-root"),
            project_id: Some(PROJECT.to_owned()),
            feature_branch: None,
            goal: "goal".to_owned(),
            state: "open".to_owned(),
            manifest: Manifest::new(id, "feat/t", "goal", root, &[]),
            contract: None,
            created_at: AT.to_owned(),
            updated_at: AT.to_owned(),
        }
    }

    fn waiting(id: &str, root: &str, error: &str) -> TreeJob {
        let mut job = job(id, root);
        job.manifest.extra.insert(
            ROOT_START_KEY.to_owned(),
            json!({ "attempts": 0, "wait": true, "busy": false, "error": error, "at": AT }),
        );
        job
    }

    /// A project capped at two leaves with one live (in the tree `holder`) and `reserved` slots.
    async fn project(reserved: i64) -> (sqlx::SqlitePool, tempfile::TempDir, String) {
        let pool = crate::testdb::fresh_pool().await;
        let dir = tempfile::tempdir().unwrap();
        let workflow = dir.path().join(".nucleos/workflow");
        std::fs::create_dir_all(&workflow).unwrap();
        std::fs::write(
            workflow.join("speed.yaml"),
            "tree:\n  max_live_branches_global: 2\n",
        )
        .unwrap();
        let root = dir.path().to_string_lossy().into_owned();
        sqlx::query(
            "INSERT INTO autopilot_state (project_id, mode, reserved_slots) VALUES (?, 'off', ?)",
        )
        .bind(PROJECT)
        .bind(reserved)
        .execute(&pool)
        .await
        .unwrap();
        let mut holder = job("holder", &root);
        let mut leaf = Branch::new("leaf", &[], "core", None);
        leaf.state = "building".to_owned();
        holder.manifest.branches.insert("leaf".to_owned(), leaf);
        store::save(&pool, &holder).await.unwrap();
        (pool, dir, root)
    }

    async fn start_of(pool: &sqlx::SqlitePool, job: &TreeJob) -> Admission {
        let admitted = Admission {
            admit: true,
            cost_gb: 1.0,
            reasons: Vec::new(),
            disk_only: false,
            waitable: false,
        };
        apply_project_cap(pool, &job.manifest, admitted, "core").await
    }

    #[tokio::test]
    async fn a_freed_slot_is_held_for_the_waiting_root() {
        let (pool, _dir, root) = project(1).await;
        let other = job("other", &root);
        let waiter = waiting("waiter", &root, CAP_REFUSAL);
        store::save(&pool, &other).await.unwrap();
        store::save(&pool, &waiter).await.unwrap();

        let held = start_of(&pool, &other).await;

        assert!(!held.admit);
        assert!(held.waitable);
        assert!(!held.disk_only);
        assert_eq!(
            held.reasons,
            [
                "max_live_branches_global: 1 leaves are live in the project, the limit is 2, and \
              the free slot is held for a waiting root"
            ]
        );
        assert!(start_of(&pool, &waiter).await.admit);
    }

    #[tokio::test]
    async fn without_a_reserve_a_waiting_root_holds_nothing() {
        let (pool, _dir, root) = project(0).await;
        store::save(&pool, &waiting("waiter", &root, CAP_REFUSAL))
            .await
            .unwrap();

        assert!(start_of(&pool, &job("other", &root)).await.admit);
    }

    #[tokio::test]
    async fn two_waiting_roots_do_not_hold_each_other() {
        let (pool, _dir, root) = project(1).await;
        let first = waiting("first", &root, CAP_REFUSAL);
        let second = waiting("second", &root, CAP_REFUSAL);
        store::save(&pool, &first).await.unwrap();
        store::save(&pool, &second).await.unwrap();

        assert!(start_of(&pool, &first).await.admit);
        assert!(start_of(&pool, &second).await.admit);
    }

    #[tokio::test]
    async fn a_disk_refused_root_holds_nothing() {
        let (pool, _dir, root) = project(1).await;
        let refusal = format!(
            "{CAP_REFUSAL}; disk: 1.0 GB free minus 8.0 GB cost is below the 15.0 GB floor"
        );
        store::save(&pool, &waiting("waiter", &root, &refusal))
            .await
            .unwrap();

        assert!(start_of(&pool, &job("other", &root)).await.admit);
    }
}

#[cfg(test)]
mod finisher_tests {
    use super::*;

    fn admitted() -> Admission {
        Admission {
            admit: true,
            cost_gb: 1.0,
            reasons: Vec::new(),
            disk_only: false,
            waitable: false,
        }
    }

    /// A code branch waits while a resolution does; a docs branch and a project nobody waits in are
    /// untouched. Fails on the old code, where `with_finishers` does not exist and no start ever
    /// waits for a resolution.
    #[test]
    fn a_waiting_finisher_makes_a_code_branch_wait_and_leaves_docs_alone() {
        let project = "slots-finisher-project";
        assert_eq!(
            with_finishers(admitted(), Some(project), "core"),
            admitted(),
            "nobody waits yet"
        );

        crate::execution::concurrency::note_finisher_refused(project);

        let held = with_finishers(admitted(), Some(project), "core");
        assert!(!held.admit);
        assert!(held.waitable);
        assert!(!held.disk_only);
        assert_eq!(
            held.reasons,
            ["a conflict resolution is waiting for a slot; new branches wait"]
        );
        assert_eq!(
            with_finishers(admitted(), Some(project), DOCS_LAYER),
            admitted()
        );
        assert_eq!(
            with_finishers(admitted(), Some("slots-finisher-other"), "core"),
            admitted()
        );
        assert_eq!(with_finishers(admitted(), None, "core"), admitted());
    }
}
