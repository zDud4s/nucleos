//! The daemon-side branch budget: the admission book's slots and the measured cost per layer.

use crate::execution::admission::AdmissionBook;
use crate::tree_job::model::Manifest;
use serde_json::Value;

/// What an unmeasured layer is assumed to cost, in GB (`seed_gb_per_layer` in the python).
pub const SEED_COST_GB: f64 = 8.0;

/// The layer that holds docs only: it builds nothing, so it costs nothing and is always admitted.
const DOCS_LAYER: &str = "docs";

/// The measured cost of `layer`, or the seed when none is recorded. A `docs` layer costs 0.
/// A JSON `null` counts as unmeasured.
pub fn layer_cost_gb(manifest: &Manifest, layer: &str) -> f64 {
    if layer == DOCS_LAYER {
        return 0.0;
    }
    manifest
        .costs_gb
        .get(layer)
        .and_then(Value::as_f64)
        .unwrap_or(SEED_COST_GB)
}

/// Records the first positive measure of `layer`; returns the recorded value, or `None` when
/// nothing was recorded (docs layer, a measure that rounds to 0 or below, or one already there).
/// The size is rounded to 2 decimals before the `> 0` check.
pub fn record_measured_cost(manifest: &mut Manifest, layer: &str, size_gb: f64) -> Option<f64> {
    if layer == DOCS_LAYER {
        return None;
    }
    let measured = manifest.costs_gb.get(layer).and_then(Value::as_f64);
    if measured.is_some() {
        return None;
    }
    let rounded = (size_gb * 100.0).round() / 100.0;
    if rounded.is_nan() || rounded <= 0.0 {
        return None;
    }
    manifest
        .costs_gb
        .insert(layer.to_owned(), Value::from(rounded));
    Some(rounded)
}

/// The verdict of [`check_admission`].
#[derive(Debug, PartialEq)]
pub struct Admission {
    pub admit: bool,
    pub cost_gb: f64,
    pub reasons: Vec<String>,
    /// True when the disk is the only reason of a refusal: the one a freed disk can undo.
    pub disk_only: bool,
    /// True when the refusal is transient: every reason is a missing slot and/or short disk, both
    /// of which free up on their own, so the start may wait in the queue instead of failing.
    pub waitable: bool,
}

/// Whether a new branch of `layer` may start: the book needs a free slot and the disk must keep
/// at least `floor_gb` after the layer's cost. Takes no slot. Docs are always admitted.
///
/// The caller subtracts the growth of live branches from `free_disk_gb` and applies
/// `max_live_branches`; book units are not live-branch slots.
pub fn check_admission(
    book: &AdmissionBook,
    manifest: &Manifest,
    layer: &str,
    free_disk_gb: f64,
    floor_gb: f64,
) -> Admission {
    let cost_gb = layer_cost_gb(manifest, layer);
    if layer == DOCS_LAYER {
        return Admission {
            admit: true,
            cost_gb,
            reasons: Vec::new(),
            disk_only: false,
            waitable: false,
        };
    }
    let mut reasons = Vec::new();
    let no_slot = book.free() == 0;
    if no_slot {
        reasons.push(format!(
            "no free slot: all {} admission units are held",
            book.capacity()
        ));
    }
    let short_disk = free_disk_gb - cost_gb < floor_gb;
    if short_disk {
        reasons.push(format!(
            "disk: {free_disk_gb:.1} GB free minus {cost_gb:.1} GB cost is below the {floor_gb:.1} GB floor"
        ));
    }
    Admission {
        admit: reasons.is_empty(),
        cost_gb,
        // Slot and disk are the only reasons raised here, so any refusal is waitable.
        waitable: !reasons.is_empty(),
        reasons,
        disk_only: short_disk && !no_slot,
    }
}

/// Starts every refusal of the global leaf limit.
pub const LEAF_LIMIT_REASON: &str = "max_live_leaves";

/// Live leaves allowed across all of a project's trees when `speed.yaml` sets no
/// `tree.max_live_leaves`. It equals the per-tree default, so one tree behaves as it always did.
pub const DEFAULT_MAX_LIVE_LEAVES: usize = 4;

/// `tree.max_live_leaves` of the project's `speed.yaml`, else [`DEFAULT_MAX_LIVE_LEAVES`]. A zero,
/// a wrong type or a missing file keep the default.
pub fn max_live_leaves(project_root: &str) -> usize {
    std::fs::read_to_string(std::path::Path::new(project_root).join(".nucleos/workflow/speed.yaml"))
        .ok()
        .and_then(|text| serde_yaml::from_str::<serde_yaml::Value>(&text).ok())
        .and_then(|doc| doc.get("tree")?.get("max_live_leaves")?.as_u64())
        .and_then(|cap| usize::try_from(cap).ok())
        .filter(|cap| *cap > 0)
        .unwrap_or(DEFAULT_MAX_LIVE_LEAVES)
}

fn same_root(a: &str, b: &str) -> bool {
    let norm = |root: &str| root.replace('\\', "/").trim_end_matches('/').to_lowercase();
    !a.is_empty() && norm(a) == norm(b)
}

/// The leaves of one tree that may hold a slot, read from the manifest alone. The project-wide
/// limits count only those of them that really consume capacity (`slots::consuming_leaves`).
pub fn live_leaves_in(manifest: &Manifest) -> usize {
    super::slots::slot_holding_branches(manifest)
}

/// Live leaves of every tree of `project_root` in `manifests`, except the tree `skip_tree`.
pub fn live_leaves_elsewhere<'a>(
    manifests: impl IntoIterator<Item = &'a Manifest>,
    project_root: &str,
    skip_tree: Option<&str>,
) -> usize {
    manifests
        .into_iter()
        .filter(|other| same_root(&other.project_root, project_root))
        .filter(|other| skip_tree != Some(other.tree_id.as_str()))
        .map(live_leaves_in)
        .sum()
}

/// Live leaves across the project's other trees, read from the store, counting only the leaves
/// that really consume capacity (`slots::consuming_leaves`, the count of `max_live_branches_global`):
/// a leaf whose run ended holds no slot. An unreadable store counts as the whole limit taken, so a
/// fault never lets leaves past it.
async fn stored_live_leaves(
    pool: &sqlx::SqlitePool,
    project_root: &str,
    skip_tree: Option<&str>,
    only_vip: bool,
) -> usize {
    let jobs = match super::store::list_non_terminal(pool).await {
        Ok(jobs) => jobs,
        Err(error) => {
            tracing::warn!(%error, "cannot count live leaves; the project counts as full");
            return if only_vip {
                super::slots::vip_cap(project_root)
            } else {
                max_live_leaves(project_root)
            };
        }
    };
    let mut live = 0;
    for manifest in jobs
        .iter()
        .map(|job| &job.manifest)
        .filter(|manifest| same_root(&manifest.project_root, project_root))
        .filter(|manifest| skip_tree != Some(manifest.tree_id.as_str()))
        .filter(|manifest| !only_vip || super::slots::is_vip(manifest))
    {
        live += super::slots::consuming_leaves(pool, manifest).await;
    }
    live
}

/// Whether the project already holds its limit of live leaves across all trees. The launchers of
/// automatic work ask this and wait their turn. A project without a root answers `false`.
pub async fn global_leaves_full(pool: &sqlx::SqlitePool, project_root: &str) -> bool {
    if project_root.is_empty() {
        return false;
    }
    let live = stored_live_leaves(pool, project_root, None, false).await;
    live >= max_live_leaves(project_root)
}

/// The pure half of [`global_leaf_gate`]: refuses a new code branch when `live` leaves already
/// fill `limit`. Docs, the root (the owner's `tree_launch` and the launchers open it) and an
/// already refused start pass unchanged. The reason is added in front of the others.
pub fn leaf_limit_verdict(
    admission: Admission,
    branch_name: &str,
    layer: &str,
    live: usize,
    limit: usize,
) -> Admission {
    limit_verdict(
        admission,
        branch_name,
        layer,
        live,
        limit,
        LEAF_LIMIT_REASON,
    )
}

/// Starts every refusal of the VIP leaf limit (`tree.max_live_vip`).
pub const VIP_LIMIT_REASON: &str = "max_live_vip";

/// [`leaf_limit_verdict`] for a VIP tree: `live` counts only VIP leaves and `limit` is
/// `tree.max_live_vip`.
pub fn vip_leaf_limit_verdict(
    admission: Admission,
    branch_name: &str,
    layer: &str,
    live: usize,
    limit: usize,
) -> Admission {
    limit_verdict(admission, branch_name, layer, live, limit, VIP_LIMIT_REASON)
}

fn limit_verdict(
    mut admission: Admission,
    branch_name: &str,
    layer: &str,
    live: usize,
    limit: usize,
    reason: &str,
) -> Admission {
    if layer == DOCS_LAYER || branch_name == super::root::ROOT_BRANCH || live < limit {
        return admission;
    }
    admission.reasons.insert(
        0,
        format!(
            "{reason}: {live} leaves are live across the project's trees, the limit is {limit}"
        ),
    );
    // A leaf that ends frees the limit, so it alone is a wait; a refusal that was already not
    // waitable stays so.
    admission.waitable = admission.admit || admission.waitable;
    admission.admit = false;
    admission.disk_only = false;
    admission
}

/// Applies the global leaf limit to the verdict of the per-tree admission, at the same points.
/// `manifest` is the tree asking, taken from memory so its own count is the freshest one.
pub async fn global_leaf_gate(
    pool: &sqlx::SqlitePool,
    manifest: &Manifest,
    branch_name: &str,
    layer: &str,
    admission: Admission,
) -> Admission {
    if layer == DOCS_LAYER || branch_name == super::root::ROOT_BRANCH {
        return admission;
    }
    let vip = super::slots::is_vip(manifest);
    let others =
        stored_live_leaves(pool, &manifest.project_root, Some(&manifest.tree_id), vip).await;
    let mine = super::slots::consuming_leaves(pool, manifest).await;
    let live = others.saturating_add(mine);
    if vip {
        let limit = super::slots::vip_cap(&manifest.project_root);
        return vip_leaf_limit_verdict(admission, branch_name, layer, live, limit);
    }
    let limit = max_live_leaves(&manifest.project_root);
    leaf_limit_verdict(admission, branch_name, layer, live, limit)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::execution::admission::AdmissionBook;
    use crate::tree_job::model::Manifest;
    use serde_json::json;
    use std::time::Duration;

    const LAYER: &str = "backend";
    const FLOOR_GB: f64 = 15.0;
    const PLENTY_GB: f64 = 100.0;

    fn manifest() -> Manifest {
        Manifest::new("tree-1", "feat/tree", "Ship it", "C:/Projects/nucleos", &[])
    }

    fn free_book(capacity: u32) -> AdmissionBook {
        AdmissionBook::new(
            capacity,
            Duration::from_secs(900),
            Duration::from_secs(7200),
        )
    }

    /// A book with `held` units granted, one per run.
    fn book_holding(capacity: u32, held: u32) -> AdmissionBook {
        let book = free_book(capacity);
        for run_id in 0..held {
            book.request(i64::from(run_id) + 1, "gate", 1);
        }
        assert_eq!(book.free(), capacity - held);
        book
    }

    fn full_book(capacity: u32) -> AdmissionBook {
        book_holding(capacity, capacity)
    }

    fn names_slots(admission: &Admission) -> bool {
        let names = |reason: &String| reason.to_lowercase().contains("slot");
        admission.reasons.iter().any(names)
    }

    /// `tree_resources.py` writes `disco:`; the daemon may say either.
    fn names_disk(admission: &Admission) -> bool {
        let names = |reason: &String| {
            let reason = reason.to_lowercase();
            reason.contains("disk") || reason.contains("disco")
        };
        admission.reasons.iter().any(names)
    }

    #[test]
    fn the_seed_is_eight_gb() {
        assert_eq!(SEED_COST_GB, 8.0);
    }

    #[test]
    fn a_docs_layer_costs_nothing_whatever_costs_gb_says() {
        let mut manifest = manifest();
        assert_eq!(layer_cost_gb(&manifest, "docs"), 0.0);

        manifest.costs_gb.insert("docs".to_owned(), json!(5));
        assert_eq!(layer_cost_gb(&manifest, "docs"), 0.0);
    }

    #[test]
    fn an_unmeasured_layer_costs_the_seed() {
        let mut manifest = manifest();
        manifest.costs_gb.insert("frontend".to_owned(), json!(2.5));

        assert_eq!(layer_cost_gb(&manifest, LAYER), SEED_COST_GB);
    }

    #[test]
    fn a_layer_measured_in_a_whole_number_costs_the_measure() {
        let mut manifest = manifest();
        // 3 tells the measure from the seed; 8 is the form `tree.py` may write.
        manifest.costs_gb.insert("small".to_owned(), json!(3));
        manifest.costs_gb.insert("large".to_owned(), json!(8));

        assert_eq!(layer_cost_gb(&manifest, "small"), 3.0);
        assert_eq!(layer_cost_gb(&manifest, "large"), 8.0);
    }

    #[test]
    fn a_layer_measured_in_a_fraction_costs_the_measure() {
        let mut manifest = manifest();
        manifest.costs_gb.insert(LAYER.to_owned(), json!(2.5));

        assert_eq!(layer_cost_gb(&manifest, LAYER), 2.5);
    }

    #[test]
    fn the_first_positive_measure_is_recorded_and_returned() {
        let mut manifest = manifest();

        assert_eq!(record_measured_cost(&mut manifest, LAYER, 3.25), Some(3.25));

        assert_eq!(manifest.costs_gb[LAYER].as_f64(), Some(3.25));
        assert_eq!(layer_cost_gb(&manifest, LAYER), 3.25);
    }

    #[test]
    fn a_second_measure_does_not_overwrite_the_first() {
        let mut manifest = manifest();
        record_measured_cost(&mut manifest, LAYER, 3.25);

        assert_eq!(record_measured_cost(&mut manifest, LAYER, 6.5), None);

        assert_eq!(layer_cost_gb(&manifest, LAYER), 3.25);
    }

    #[test]
    fn a_measure_of_zero_records_nothing_and_leaves_the_first_measure_open() {
        let mut manifest = manifest();

        assert_eq!(record_measured_cost(&mut manifest, LAYER, 0.0), None);

        assert!(manifest.costs_gb.is_empty());
        assert_eq!(layer_cost_gb(&manifest, LAYER), SEED_COST_GB);
        assert_eq!(record_measured_cost(&mut manifest, LAYER, 1.5), Some(1.5));
    }

    #[test]
    fn a_docs_measure_records_nothing() {
        let mut manifest = manifest();

        assert_eq!(record_measured_cost(&mut manifest, "docs", 3.25), None);

        assert!(manifest.costs_gb.is_empty());
    }

    #[test]
    fn a_free_book_and_enough_disk_admits_at_the_layer_cost() {
        let book = free_book(2);

        let admission = check_admission(&book, &manifest(), LAYER, PLENTY_GB, FLOOR_GB);

        let expected = Admission {
            admit: true,
            cost_gb: SEED_COST_GB,
            reasons: Vec::new(),
            disk_only: false,
            waitable: false,
        };
        assert_eq!(admission, expected);
    }

    #[test]
    fn a_full_book_refuses_with_a_reason_naming_slots() {
        let book = full_book(2);

        let admission = check_admission(&book, &manifest(), LAYER, PLENTY_GB, FLOOR_GB);

        assert!(!admission.admit);
        assert_eq!(admission.cost_gb, SEED_COST_GB);
        assert!(names_slots(&admission));
        assert!(!names_disk(&admission));
    }

    #[test]
    fn disk_that_leaves_exactly_the_floor_after_the_cost_admits() {
        let book = free_book(2);

        // 23 - 8 = 15: the python `int(remaining // cost) < 1` refuses only below the cost.
        let admission = check_admission(&book, &manifest(), LAYER, 23.0, FLOOR_GB);

        assert!(admission.admit);
        assert!(admission.reasons.is_empty());
    }

    #[test]
    fn disk_that_would_leave_less_than_the_floor_after_the_cost_refuses() {
        let book = free_book(2);

        // Above the floor itself, but 22.5 - 8 = 14.5 is below it.
        let admission = check_admission(&book, &manifest(), LAYER, 22.5, FLOOR_GB);

        assert!(!admission.admit);
        assert_eq!(admission.cost_gb, SEED_COST_GB);
        assert!(names_disk(&admission));
        assert!(!names_slots(&admission));
    }

    #[test]
    fn a_smaller_measure_admits_what_the_seed_refuses() {
        let book = free_book(2);
        let mut manifest = manifest();

        let at_the_seed = check_admission(&book, &manifest, LAYER, 20.0, FLOOR_GB);
        assert!(!at_the_seed.admit);
        assert_eq!(at_the_seed.cost_gb, SEED_COST_GB);

        record_measured_cost(&mut manifest, LAYER, 2.5);

        let at_the_measure = check_admission(&book, &manifest, LAYER, 20.0, FLOOR_GB);
        assert!(at_the_measure.admit);
        assert_eq!(at_the_measure.cost_gb, 2.5);
    }

    #[test]
    fn docs_admit_with_a_full_book_and_disk_below_the_floor() {
        let book = full_book(2);

        let admission = check_admission(&book, &manifest(), "docs", 1.0, FLOOR_GB);

        let expected = Admission {
            admit: true,
            cost_gb: 0.0,
            reasons: Vec::new(),
            disk_only: false,
            waitable: false,
        };
        assert_eq!(admission, expected);
    }

    #[test]
    fn a_refusal_for_both_slots_and_disk_lists_both_reasons() {
        let book = full_book(2);

        let admission = check_admission(&book, &manifest(), LAYER, 10.0, FLOOR_GB);

        assert!(!admission.admit);
        assert!(names_slots(&admission));
        assert!(names_disk(&admission));
    }

    #[test]
    fn admission_marks_disk_only_refusals() {
        // Disk alone: the only refusal a freed disk can undo.
        let disk_alone = check_admission(&free_book(2), &manifest(), LAYER, 10.0, FLOOR_GB);
        assert!(!disk_alone.admit);
        assert!(disk_alone.disk_only);

        // Slots alone: not disk-only.
        let slots_alone = check_admission(&full_book(2), &manifest(), LAYER, PLENTY_GB, FLOOR_GB);
        assert!(!slots_alone.admit);
        assert!(!slots_alone.disk_only);

        // Slots and disk together: a freed disk would not be enough.
        let both = check_admission(&full_book(2), &manifest(), LAYER, 10.0, FLOOR_GB);
        assert!(!both.admit);
        assert!(!both.disk_only);

        // An admission is never disk-only, docs included.
        let admitted = check_admission(&free_book(2), &manifest(), LAYER, PLENTY_GB, FLOOR_GB);
        assert!(admitted.admit);
        assert!(!admitted.disk_only);
        let docs = check_admission(&full_book(2), &manifest(), "docs", 1.0, FLOOR_GB);
        assert!(!docs.disk_only);
    }

    #[test]
    fn admission_marks_slot_and_disk_refusals_waitable() {
        let slots = check_admission(&full_book(2), &manifest(), LAYER, PLENTY_GB, FLOOR_GB);
        assert!(slots.waitable);
        let disk = check_admission(&free_book(2), &manifest(), LAYER, 10.0, FLOOR_GB);
        assert!(disk.waitable);
        let both = check_admission(&full_book(2), &manifest(), LAYER, 10.0, FLOOR_GB);
        assert!(both.waitable);

        // An admission and docs are never waitable: nothing was refused.
        let admitted = check_admission(&free_book(2), &manifest(), LAYER, PLENTY_GB, FLOOR_GB);
        assert!(!admitted.waitable);
        let docs = check_admission(&full_book(2), &manifest(), "docs", 1.0, FLOOR_GB);
        assert!(!docs.waitable);
    }

    // ----- global leaf limit -----

    const PROJECT: &str = "C:/Projects/nucleos";

    /// A tree of `project` with `live` building code branches and one merged one.
    fn tree_with_leaves(tree_id: &str, project: &str, live: usize) -> Manifest {
        let mut tree = Manifest::new(tree_id, "feat/tree", "Ship it", project, &[]);
        for index in 0..live {
            let name = format!("leaf-{index}");
            let mut branch = crate::tree_job::model::Branch::new(&name, &[], LAYER, None);
            branch.state = "building".to_owned();
            tree.branches.insert(name, branch);
        }
        let mut done = crate::tree_job::model::Branch::new("done", &[], LAYER, None);
        done.state = "merged".to_owned();
        tree.branches.insert("done".to_owned(), done);
        tree
    }

    fn admitted() -> Admission {
        check_admission(&free_book(2), &manifest(), LAYER, PLENTY_GB, FLOOR_GB)
    }

    #[test]
    fn the_global_leaf_limit_defaults_to_four() {
        assert_eq!(DEFAULT_MAX_LIVE_LEAVES, 4);
        assert_eq!(max_live_leaves("C:/no/such/project/root"), 4);
    }

    #[test]
    fn the_global_leaf_limit_is_read_from_speed_yaml() {
        let dir = std::env::temp_dir().join(format!("leaf-limit-{}", std::process::id()));
        let workflow = dir.join(".nucleos/workflow");
        std::fs::create_dir_all(&workflow).unwrap();
        std::fs::write(
            workflow.join("speed.yaml"),
            "tree:\n  max_live_branches: 4\n  max_live_leaves: 6\n",
        )
        .unwrap();

        let limit = max_live_leaves(dir.to_str().unwrap());
        std::fs::remove_dir_all(&dir).ok();

        assert_eq!(limit, 6);
    }

    #[test]
    fn leaves_are_counted_across_trees_of_the_same_project() {
        let first = tree_with_leaves("t1", PROJECT, 2);
        let second = tree_with_leaves("t2", PROJECT, 2);
        let other_project = tree_with_leaves("t3", "C:/Projects/other", 3);

        // Seen from the second tree, the first one's two leaves are the others'.
        let elsewhere = live_leaves_elsewhere(
            [&first, &second, &other_project],
            "C:\\Projects\\Nucleos\\",
            Some("t2"),
        );

        assert_eq!(elsewhere, 2);
        assert_eq!(live_leaves_in(&second), 2);
    }

    #[test]
    fn nodes_that_only_wait_on_children_hold_no_leaf() {
        let mut tree = tree_with_leaves("t1", PROJECT, 1);
        let root = crate::tree_job::root::ROOT_BRANCH;
        for (name, parent) in [
            (root, None),
            ("splitter", None),
            ("child", Some("splitter")),
            ("queuer", None),
        ] {
            let mut branch = crate::tree_job::model::Branch::new(name, &[], LAYER, None);
            branch.state = "building".to_owned();
            branch.parent = parent.map(str::to_owned);
            tree.branches.insert(name.to_owned(), branch);
        }
        tree.extra.insert(
            "pending_starts".to_owned(),
            serde_json::json!({ "later": { "parent": "queuer" } }),
        );

        // `leaf-0` and `child` work; the root, `splitter` and `queuer` only wait.
        assert_eq!(live_leaves_in(&tree), 2);
    }

    #[test]
    fn only_working_states_hold_a_leaf() {
        let mut tree = tree_with_leaves("t1", PROJECT, 0);
        for state in [
            "open",
            "green",
            "red",
            "reviewing",
            "queued",
            "parked",
            "building",
            "gating",
            "fixing",
        ] {
            let mut branch = crate::tree_job::model::Branch::new(state, &[], LAYER, None);
            branch.state = state.to_owned();
            tree.branches.insert(state.to_owned(), branch);
        }

        assert_eq!(live_leaves_in(&tree), 3);
    }

    #[tokio::test]
    async fn an_unreadable_store_counts_the_project_as_full() {
        let pool = crate::testdb::fresh_pool().await;
        pool.close().await;
        let root = "C:/Projects/unreadable-store";

        assert!(global_leaves_full(&pool, root).await);
        let live = crate::tree_job::slots::project_live_branches(&pool, root).await;
        assert!(live >= crate::tree_job::slots::global_cap(root));
    }

    #[test]
    fn a_leaf_in_one_tree_waits_when_other_trees_fill_the_global_limit() {
        // Each tree is under the per-tree cap of 4; together they hold 4.
        let live = live_leaves_in(&tree_with_leaves("t2", PROJECT, 2))
            + live_leaves_elsewhere([&tree_with_leaves("t1", PROJECT, 2)], PROJECT, Some("t2"));

        let verdict = leaf_limit_verdict(admitted(), "next", LAYER, live, 4);

        assert!(!verdict.admit);
        assert!(verdict.waitable, "a leaf that ends frees the limit");
        assert!(verdict.reasons[0].starts_with(LEAF_LIMIT_REASON));
    }

    #[test]
    fn the_global_limit_does_not_make_a_non_waitable_refusal_waitable() {
        let mut refused = admitted();
        refused.admit = false;
        refused.waitable = false;

        let verdict = leaf_limit_verdict(refused, "next", LAYER, 4, 4);

        assert!(!verdict.waitable);
    }

    #[test]
    fn a_vip_leaf_is_refused_only_at_the_vip_limit_with_its_own_reason() {
        let admitted_below = vip_leaf_limit_verdict(admitted(), "next", LAYER, 3, 4);
        let refused = vip_leaf_limit_verdict(admitted(), "next", LAYER, 4, 4);

        assert_eq!(admitted_below, admitted());
        assert!(!refused.admit);
        assert!(refused.waitable);
        assert!(refused.reasons[0].starts_with(VIP_LIMIT_REASON));
        assert!(!refused.reasons[0].starts_with(LEAF_LIMIT_REASON));
    }

    #[test]
    fn the_vip_limit_leaves_the_root_and_docs_alone() {
        let root =
            vip_leaf_limit_verdict(admitted(), crate::tree_job::root::ROOT_BRANCH, LAYER, 9, 4);
        let docs = vip_leaf_limit_verdict(admitted(), "notes", "docs", 9, 4);

        assert!(root.admit && docs.admit);
    }

    #[test]
    fn a_leaf_is_admitted_while_the_global_limit_has_room() {
        let verdict = leaf_limit_verdict(admitted(), "next", LAYER, 3, 4);

        assert_eq!(verdict, admitted());
    }

    #[test]
    fn the_root_and_docs_are_never_refused_by_the_global_limit() {
        // The root is what `tree_launch` and the launchers open: it is never refused.
        let root = leaf_limit_verdict(admitted(), crate::tree_job::root::ROOT_BRANCH, LAYER, 9, 4);
        let docs = leaf_limit_verdict(admitted(), "notes", "docs", 9, 4);

        assert!(root.admit);
        assert!(docs.admit);
        assert!(root.reasons.is_empty() && docs.reasons.is_empty());
    }

    #[test]
    fn the_global_limit_keeps_the_other_reasons_of_a_refusal() {
        let full = check_admission(&full_book(2), &manifest(), LAYER, PLENTY_GB, FLOOR_GB);

        let verdict = leaf_limit_verdict(full, "next", LAYER, 4, 4);

        assert!(verdict.reasons.len() >= 2);
        assert!(verdict.reasons[0].starts_with(LEAF_LIMIT_REASON));
        assert!(names_slots(&verdict));
        assert!(verdict.waitable);
    }

    #[tokio::test]
    async fn auto_launch_defers_when_the_global_limit_is_full() {
        let pool = crate::testdb::fresh_pool().await;
        let root = format!("C:/Projects/leaf-limit-{}", std::process::id());
        for (id, leaves) in [("t1", 2), ("t2", 2)] {
            let job = crate::tree_job::store::TreeJob {
                id: id.to_owned(),
                root_node_id: format!("{id}-root"),
                project_id: None,
                feature_branch: Some("feat/tree".to_owned()),
                goal: "Ship it".to_owned(),
                state: "open".to_owned(),
                manifest: tree_with_leaves(id, &root, leaves),
                contract: None,
                created_at: "2026-11-29T10:00:00+00:00".to_owned(),
                updated_at: "2026-11-29T10:00:00+00:00".to_owned(),
            };
            crate::tree_job::store::save(&pool, &job).await.unwrap();
        }

        assert!(global_leaves_full(&pool, &root).await);
        assert!(!global_leaves_full(&pool, "C:/Projects/another").await);
        assert!(!global_leaves_full(&pool, "").await);
    }

    /// Stores tree `id` of `root` whose one `building` leaf is behind a node whose current run has
    /// `status`; answers the manifest.
    async fn tree_with_one_leaf_run(
        pool: &sqlx::SqlitePool,
        id: &str,
        root: &str,
        status: &str,
    ) -> Manifest {
        const AT: &str = "2026-11-29T10:00:00+00:00";
        let root_node = format!("{id}-root");
        let node = format!("{id}-leaf");
        for (node_id, kind) in [(&root_node, "root"), (&node, "leaf")] {
            sqlx::query(
                "INSERT INTO work_nodes (id, root_id, depth, kind, title, goal, status, tree_job_id,
                                         created_at, updated_at)
                 VALUES (?, ?, 0, ?, 'title', 'goal', 'running', ?, ?, ?)",
            )
            .bind(node_id)
            .bind(&root_node)
            .bind(kind)
            .bind(id)
            .bind(AT)
            .bind(AT)
            .execute(pool)
            .await
            .unwrap();
        }
        let run = sqlx::query("INSERT INTO runs (prompt, status, created_at) VALUES ('p', ?, ?)")
            .bind(status)
            .bind(AT)
            .execute(pool)
            .await
            .unwrap()
            .last_insert_rowid();
        sqlx::query("UPDATE work_nodes SET run_id = ? WHERE id = ?")
            .bind(run.to_string())
            .bind(&node)
            .execute(pool)
            .await
            .unwrap();
        let mut manifest = Manifest::new(id, "feat/tree", "Ship it", root, &[]);
        let mut leaf = crate::tree_job::model::Branch::new("leaf", &[], LAYER, None);
        leaf.state = "building".to_owned();
        leaf.node_id = Some(node);
        manifest.branches.insert("leaf".to_owned(), leaf);
        let job = crate::tree_job::store::TreeJob {
            id: id.to_owned(),
            root_node_id: root_node,
            project_id: None,
            feature_branch: Some("feat/tree".to_owned()),
            goal: "Ship it".to_owned(),
            state: "open".to_owned(),
            manifest: manifest.clone(),
            contract: None,
            created_at: AT.to_owned(),
            updated_at: AT.to_owned(),
        };
        crate::tree_job::store::save(pool, &job).await.unwrap();
        manifest
    }

    #[tokio::test]
    async fn an_active_leaf_whose_run_ended_does_not_count_toward_max_live_leaves() {
        let pool = crate::testdb::fresh_pool().await;
        let root = format!("C:/Projects/dead-leaf-{}", std::process::id());
        // Default limit 4: four trees whose leaf's run failed, so its branch stays `building`.
        let mut asking = None;
        for index in 0..4 {
            let id = format!("dead-{index}");
            asking = Some(tree_with_one_leaf_run(&pool, &id, &root, "failed").await);
        }
        let asking = asking.unwrap();

        assert!(!global_leaves_full(&pool, &root).await);
        let verdict = global_leaf_gate(&pool, &asking, "next", LAYER, admitted()).await;
        assert!(
            verdict.admit,
            "dead leaves hold no slot: {:?}",
            verdict.reasons
        );
    }

    #[tokio::test]
    async fn an_active_leaf_with_a_running_run_counts_toward_max_live_leaves() {
        let pool = crate::testdb::fresh_pool().await;
        let root = format!("C:/Projects/live-leaf-{}", std::process::id());
        let mut asking = None;
        for index in 0..4 {
            let id = format!("live-{index}");
            asking = Some(tree_with_one_leaf_run(&pool, &id, &root, "running").await);
        }
        let asking = asking.unwrap();

        assert!(global_leaves_full(&pool, &root).await);
        let verdict = global_leaf_gate(&pool, &asking, "next", LAYER, admitted()).await;
        assert!(!verdict.admit);
        assert!(verdict.reasons[0].starts_with(LEAF_LIMIT_REASON));
    }

    #[test]
    fn checking_admission_takes_no_slot() {
        let book = book_holding(3, 1);

        let admission = check_admission(&book, &manifest(), LAYER, PLENTY_GB, FLOOR_GB);

        assert!(admission.admit);
        assert_eq!(book.free(), 2);
        assert_eq!(book.snapshot().used, 1);
    }
}
