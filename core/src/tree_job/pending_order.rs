//! The project-wide order of pending starts: when a start competes for a slot of a project-wide
//! cap, the oldest tree goes first, and every pending start of an earlier-launched tree is served
//! before those of a later one, whenever each was queued. An earlier record counts
//! only while it could take the slot itself, and a start yields to older ones for a bounded time, so
//! one that never starts does not hold the others back. Writes on each held record why it waits, and
//! tells the owner, once per record, of a start that has waited for days.

use serde_json::{Map, Value, json};
use sqlx::SqlitePool;

use super::http::{DOCS_LAYER, global_cap, job_lock, project_live_branches};
use super::pending_start::{
    BASE_CONFLICT, BASE_CONFLICT_TOLD, ParentGate, base_is_gone, base_still_unmerged,
    conflict_stands, fifo_order, is_due, parent_gate, parent_is_closed, tree_admission,
};
use super::store::{self, TreeJob};
use crate::work_nodes;

/// The age past which a pending start is surfaced to the owner.
const STALE_AFTER_HOURS: i64 = 48;
/// The feed kind of a pending start that has waited too long.
const STALE_FEED_KIND: &str = "work_tree_pending_stale";
/// The record key saying the owner was already told.
const STALE_MARKER: &str = "stale_noted";
/// How long a start leaves a free slot to older starts that do not take it before it goes anyway.
/// An older start that can run takes it within a driver sweep or two.
const YIELD_LIMIT_SECS: i64 = 5 * 60;
/// The record key saying since when the start has been yielding to older ones.
const YIELDING_SINCE: &str = "yielding_since";
/// The reason of a start that yields to older ones.
const ORDER_REASON: &str = "cross-tree order: pending starts of trees ahead in the queue (VIP lane first, then owner rank, then older) go first";
/// Starts the reason of a start there is no room for.
const CAPACITY_PREFIX: &str = "capacity:";
/// The most characters kept of what refused a start.
const MAX_DETAIL_CHARS: usize = 400;

/// The place of a record in the project-wide queue, see [`queue_key`].
pub(super) type QueueKey<'a> = (bool, i64, &'a str, &'a str, u64, &'a str, &'a str);

/// PURE: the place of a record in the project-wide queue: VIP trees first (`!vip` sorts them
/// ahead), then the owner rank of the tree (`rank`, lower first; an unranked tree sorts after every
/// ordinary rank, and a rank only reorders inside a lane), then the tree's launch time
/// (`created_at`, so an older tree is served whole before a younger one), then `queued_at` (absent
/// is oldest), `queue_seq`, tree id and branch name.
pub(super) fn queue_key<'a>(
    vip: bool,
    rank: i64,
    launched_at: &'a str,
    tree: &'a str,
    name: &'a str,
    record: &'a Value,
) -> QueueKey<'a> {
    (
        !vip,
        rank,
        launched_at,
        record["queued_at"].as_str().unwrap_or(""),
        record["queue_seq"].as_u64().unwrap_or(0),
        tree,
        name,
    )
}

/// Whether the start of `name` must yield: older starts of other trees of the same project that are
/// eligible right now are at least as many as the free slots of the project-wide caps. A docs start
/// takes no such slot and never yields, and neither does one that has yielded for
/// [`YIELD_LIMIT_SECS`]: whatever looks eligible, it is not taking the slot. The caller holds the
/// replay lock.
pub(super) async fn older_takes_the_slot(
    pool: &SqlitePool,
    job: &TreeJob,
    name: &str,
    record: &Value,
) -> bool {
    if record["layer"].as_str() == Some(DOCS_LAYER) || yield_expired(record) {
        return false;
    }
    // A branch an earlier replay already opened holds whatever slot it takes.
    if job
        .manifest
        .branches
        .get(name)
        .is_some_and(|branch| branch.state != "queued")
    {
        return false;
    }
    // A storage error counts as nobody older: the order is a courtesy, it must not stop the queue.
    let Ok(jobs) = store::list_non_terminal(pool).await else {
        return false;
    };
    let root = &job.manifest.project_root;
    let normalized = super::slots::normalize_root(root);
    let vip = super::slots::is_vip(&job.manifest);
    let rank = super::queue_order::sort_rank(&job.manifest);
    let mine = queue_key(vip, rank, &job.created_at, &job.id, name, record);
    let mut older = 0;
    for other in &jobs {
        if other.id != job.id
            && super::slots::normalize_root(&other.manifest.project_root) == normalized
        {
            older += eligible_older(pool, other, mine).await;
        }
    }
    if older == 0 {
        return false;
    }
    // A VIP start competes only for the VIP cap, so only VIP leaves count against it. The leaf limit
    // counts the same capacity-consuming leaves as the global cap, so one count serves both.
    let free = if vip {
        let live = super::slots::project_live_vip_branches(pool, root).await;
        super::slots::vip_cap(root).saturating_sub(live)
    } else {
        let live = project_live_branches(pool, root).await;
        global_cap(root)
            .saturating_sub(live)
            .min(super::budget::max_live_leaves(root).saturating_sub(live))
    };
    older >= free
}

/// How many records of `job` that come before `mine` would take a project-wide slot if its driver
/// swept now. It walks them as `retry_pending_starts` does: a record that waits (backoff, parent,
/// base) or settles without a start is passed over, and the first one the tree's own admission
/// refuses ends the walk, as it ends the sweep. A branch already `queued` in the manifest is
/// admitted like any other, since opening it asks the same.
async fn eligible_older(pool: &SqlitePool, job: &TreeJob, mine: QueueKey<'_>) -> usize {
    let vip = super::slots::is_vip(&job.manifest);
    let rank = super::queue_order::sort_rank(&job.manifest);
    let manifest = &job.manifest;
    let Some(pending) = manifest
        .extra
        .get("pending_starts")
        .and_then(Value::as_object)
    else {
        return 0;
    };
    // A tree the limit on active trees holds back takes no slot, so nothing yields to it.
    if super::active_limit::refusal(pool, job).await.is_some() {
        return 0;
    }
    let mut count = 0;
    for (name, record) in fifo_order(pending) {
        if queue_key(vip, rank, &job.created_at, &job.id, name, record) >= mine {
            break;
        }
        if !is_due(record) {
            continue;
        }
        let caller = record["caller"].as_str().unwrap_or_default();
        let Ok(caller_node) = work_nodes::get(pool, caller).await else {
            continue;
        };
        let branch = manifest.branches.get(name);
        let unbound = branch.is_none_or(|branch| branch.node_id.is_none());
        if let Some(parent) = record["parent"].as_str().filter(|_| unbound) {
            let waited_alive = super::waits_for::waited_node_alive(pool, manifest, parent).await;
            if parent_gate(manifest, parent, name, waited_alive) != ParentGate::Open {
                continue;
            }
        }
        if let Some(base) = record["waits_for_base"].as_str()
            && (base_is_gone(manifest, base) || base_still_unmerged(manifest, base))
        {
            continue;
        }
        if conflict_stands(&manifest.project_root, record).await {
            continue;
        }
        if let Some(branch) = branch {
            let waits = branch
                .base
                .as_deref()
                .is_some_and(|base| base_still_unmerged(manifest, base));
            if branch.state != "queued" || waits {
                continue;
            }
        } else if parent_is_closed(&caller_node.status, caller == job.root_node_id) {
            continue;
        }
        let layer = record["layer"].as_str().unwrap_or("code");
        match tree_admission(manifest, layer).await {
            Ok(admission) if !admission.admit => break,
            Ok(_) if layer != DOCS_LAYER => count += 1,
            _ => {}
        }
    }
    count
}

/// PURE: whether `record` has been yielding for [`YIELD_LIMIT_SECS`].
fn yield_expired(record: &Value) -> bool {
    record[YIELDING_SINCE]
        .as_str()
        .and_then(|at| chrono::DateTime::parse_from_rfc3339(at).ok())
        .is_some_and(|at| at <= chrono::Utc::now() - chrono::Duration::seconds(YIELD_LIMIT_SECS))
}

/// Why a sweep held a pending start back.
pub(super) enum Hold<'a> {
    /// Older starts of other trees take the free slots.
    Order,
    /// No room: what refused it, a text or a list of texts.
    Capacity(&'a Value),
    /// The feature branch does not merge with the integration branch: the commits and the reason
    /// (`open::BaseConflict` as JSON). About this start alone, and replaced by no other hold.
    BaseConflict(&'a Value),
}

/// PURE: writes `hold` on one record; false when it already said so. The detail of a capacity
/// refusal carries counts that move between sweeps, so only a change of kind rewrites the reason.
/// Waiting for room keeps the yield clock running: it counts from the first yield, so slots that
/// flap between free and full cannot restart it for ever.
fn mark_hold(record: &mut Map<String, Value>, hold: &Hold<'_>) -> bool {
    if !matches!(hold, Hold::BaseConflict(_)) && record.contains_key(BASE_CONFLICT) {
        return false;
    }
    let current = record.get("reason").and_then(Value::as_str);
    match hold {
        Hold::Order => {
            let mut changed = current != Some(ORDER_REASON);
            if changed {
                record.insert("reason".to_owned(), json!(ORDER_REASON));
            }
            if !record.contains_key(YIELDING_SINCE) {
                record.insert(YIELDING_SINCE.to_owned(), json!(super::driver::now()));
                changed = true;
            }
            changed
        }
        Hold::Capacity(refusal) => {
            let said = current.is_some_and(|reason| reason.starts_with(CAPACITY_PREFIX));
            if !said {
                let detail = match refusal {
                    Value::String(text) => text.clone(),
                    Value::Array(list) => list
                        .iter()
                        .filter_map(Value::as_str)
                        .collect::<Vec<_>>()
                        .join("; "),
                    other => other.to_string(),
                };
                let detail: String = detail.chars().take(MAX_DETAIL_CHARS).collect();
                record.insert(
                    "reason".to_owned(),
                    json!(format!("{CAPACITY_PREFIX} {detail}")),
                );
            }
            // The yield clock is kept: while slots flap between free and full, a reset at every full
            // moment let an older start that never runs hold the younger ones back for hours.
            !said
        }
        Hold::BaseConflict(conflict) => {
            let changed = record.get(BASE_CONFLICT) != Some(*conflict);
            record.insert(BASE_CONFLICT.to_owned(), (*conflict).clone());
            record.insert(BASE_CONFLICT_TOLD.to_owned(), json!(true));
            record.insert("reason".to_owned(), conflict["reason"].clone());
            changed
        }
    }
}

/// Records why the sweep stopped at `name`, on it and on every record queued behind it (a base
/// conflict on it alone). Writes only
/// when something changes and leaves the job's `updated_at`: waiting is not progress. A failed
/// write is logged and the sweep goes on.
pub(super) async fn note_hold(pool: &SqlitePool, job_id: &str, name: &str, hold: Hold<'_>) {
    if let Err(error) = write_hold(pool, job_id, name, &hold).await {
        tracing::warn!(job = job_id, branch = name, %error, "could not record why a start waits");
    }
}

async fn write_hold(
    pool: &SqlitePool,
    job_id: &str,
    name: &str,
    hold: &Hold<'_>,
) -> Result<(), String> {
    let lock = job_lock(job_id);
    let _guard = lock.lock().await;
    let Some(mut job) = store::load(pool, job_id).await.map_err(|e| e.to_string())? else {
        return Ok(());
    };
    let Some(pending) = job
        .manifest
        .extra
        .get_mut("pending_starts")
        .and_then(Value::as_object_mut)
    else {
        return Ok(());
    };
    let held: Vec<String> = fifo_order(pending)
        .into_iter()
        .map(|(held, _)| held.clone())
        .skip_while(|held| held != name)
        .take(match hold {
            Hold::BaseConflict(_) => 1,
            _ => usize::MAX,
        })
        .collect();
    let mut changed = false;
    for held in held {
        if let Some(record) = pending.get_mut(&held).and_then(Value::as_object_mut) {
            changed |= mark_hold(record, hold);
        }
    }
    if !changed {
        return Ok(());
    }
    store::update(pool, &job).await.map_err(|e| e.to_string())
}

/// PURE: whether `record` has waited past [`STALE_AFTER_HOURS`] and nobody was told. A record with
/// no readable `queued_at` has no age and is left as it is.
fn is_unnoted_stale(record: &Value) -> bool {
    record[STALE_MARKER] != json!(true)
        && record["queued_at"]
            .as_str()
            .and_then(|at| chrono::DateTime::parse_from_rfc3339(at).ok())
            .is_some_and(|at| at < chrono::Utc::now() - chrono::Duration::hours(STALE_AFTER_HOURS))
}

/// Writes one feed line for each pending start of the tree that has waited for days, naming the tree
/// and the branch so the owner can drop the tree. Marked on the record, under the job's lock, so a
/// later sweep says nothing. Nothing is dropped.
pub(super) async fn note_stale(pool: &SqlitePool, job_id: &str) -> Result<(), String> {
    let lock = job_lock(job_id);
    let _guard = lock.lock().await;
    let Some(mut job) = store::load(pool, job_id).await.map_err(|e| e.to_string())? else {
        return Ok(());
    };
    if job.state == super::model::JOB_TERMINAL_STATE {
        return Ok(());
    }
    let Some(pending) = job
        .manifest
        .extra
        .get_mut("pending_starts")
        .and_then(Value::as_object_mut)
    else {
        return Ok(());
    };
    let mut stale = Vec::new();
    for (name, record) in pending.iter_mut() {
        if !is_unnoted_stale(record) {
            continue;
        }
        let since = record["queued_at"].as_str().unwrap_or_default().to_owned();
        if let Some(fields) = record.as_object_mut() {
            fields.insert(STALE_MARKER.to_owned(), json!(true));
            stale.push((name.clone(), since));
        }
    }
    if stale.is_empty() {
        return Ok(());
    }
    super::driver::persist(pool, &mut job).await?;
    for (name, since) in stale {
        let line = format!(
            "{} (tree {}): branch {name} has waited to start since {since}; drop the tree if it is \
             no longer wanted",
            job.goal, job.id
        );
        if let Err(error) = crate::storage::retry_write(|| {
            crate::feed::append(
                pool,
                job.project_id.as_deref(),
                STALE_FEED_KIND,
                &line,
                None,
                None,
            )
        })
        .await
        {
            tracing::warn!(job = %job.id, %error, "could not announce a stale pending start");
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use axum::body::Body;
    use axum::http::Request;
    use tower::ServiceExt;

    use super::*;
    use crate::execution::git_exec::testkit::{initialize_repo, space_free_tempdir};
    use crate::state::AppState;
    use crate::tree_job::model::Branch;
    use crate::tree_job::pending_start::retry_pending_starts;

    const OLD_TREE: &str = "order-old-tree";
    const YOUNG_TREE: &str = "order-young-tree";

    /// Two tree jobs over one temp repository whose project-wide branch cap is 1; answers the state,
    /// the repo's container (kept alive) and the two root node ids, old tree first.
    async fn two_trees() -> (AppState, tempfile::TempDir, String, String) {
        let (state, runner) = crate::execution::runs::testkit::test_state_with_runner(
            Some(Duration::from_secs(5)),
            Duration::from_secs(600),
        )
        .await;
        runner.canned.lock().unwrap().as_mut().unwrap().session_id = None;
        let container = space_free_tempdir("pending-order-");
        let path = container.path().join("repo");
        initialize_repo(&path);
        let dir = path.join(".nucleos/workflow");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("speed.yaml"),
            "tree:\n  floor_gb: 0\n  max_live_branches_global: 1\n",
        )
        .unwrap();
        crate::governance::autopilot::wire_classifier_hook(&path).unwrap();
        let mut roots = Vec::new();
        for id in [OLD_TREE, YOUNG_TREE] {
            let body = json!({
                "id": id,
                "goal": "Ship it",
                "title": "Ship it",
                "purpose": "Gets the feature shipped so people can use it.",
                "feature_branch": format!("feat/{id}"),
                "project_root": path.to_string_lossy().replace('\\', "/"),
                "project_id": "project-0",
            });
            let request = Request::builder()
                .method("POST")
                .uri("/trees")
                .header("Authorization", "Bearer test-token")
                .header("Content-Type", "application/json")
                .body(Body::from(body.to_string()))
                .unwrap();
            let response = super::super::http::routes()
                .with_state(state.clone())
                .oneshot(request)
                .await
                .unwrap();
            let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .unwrap();
            let created: Value = serde_json::from_slice(&bytes).unwrap();
            roots.push(created["root_node_id"].as_str().unwrap().to_owned());
        }
        let young = roots.pop().unwrap();
        let old = roots.pop().unwrap();
        (state, container, old, young)
    }

    async fn queue(state: &AppState, tree: &str, name: &str, caller: &str, queued_at: &str) {
        let mut job = store::load(&state.pool, tree).await.unwrap().unwrap();
        job.manifest.extra.insert(
            "pending_starts".to_owned(),
            json!({ name: {
                "generation": 1,
                "queued_at": queued_at,
                "queue_seq": 1,
                "congestion": true,
                "caller": caller,
                "goal": format!("Build {name}"),
                "prompt": "Do not run.",
                "paths": [format!("{name}/**")],
                "layer": "core",
                "base": null,
                "waits_for_base": null,
                "kind": "leaf",
            }}),
        );
        store::update(&state.pool, &job).await.unwrap();
    }

    async fn started(state: &AppState, tree: &str, name: &str) -> bool {
        let job = store::load(&state.pool, tree).await.unwrap().unwrap();
        job.manifest.branches.contains_key(name)
    }

    async fn stale_lines(state: &AppState) -> i64 {
        sqlx::query_scalar("SELECT COUNT(*) FROM feed WHERE kind = ?")
            .bind(STALE_FEED_KIND)
            .fetch_one(&state.pool)
            .await
            .unwrap()
    }

    #[test]
    fn queue_key_sorts_a_vip_record_before_an_older_non_vip_one() {
        let old = json!({"queued_at": "2026-01-01T10:00:00+00:00", "queue_seq": 1});
        let young = json!({"queued_at": "2026-01-02T10:00:00+00:00", "queue_seq": 9});

        let plain_old = queue_key(false, 0, "2026-01-01", "tree-a", "first", &old);
        let vip_young = queue_key(true, 0, "2026-01-02", "tree-b", "second", &young);
        let vip_older = queue_key(true, 0, "2026-01-01", "tree-c", "third", &old);

        assert!(vip_young < plain_old);
        assert!(vip_older < vip_young);
    }

    #[tokio::test]
    async fn an_older_tree_queued_later_goes_ahead_of_a_younger_tree_queued_earlier() {
        let (state, _repo, old, young) = two_trees().await;
        // The younger tree's start was queued first, the older tree's a minute later.
        queue(&state, OLD_TREE, "first", &old, "2026-01-01T10:01:00+00:00").await;
        queue(
            &state,
            YOUNG_TREE,
            "second",
            &young,
            "2026-01-01T10:00:00+00:00",
        )
        .await;

        retry_pending_starts(&state, YOUNG_TREE).await.unwrap();
        assert!(!started(&state, YOUNG_TREE, "second").await);

        retry_pending_starts(&state, OLD_TREE).await.unwrap();
        assert!(started(&state, OLD_TREE, "first").await);
    }

    #[tokio::test]
    async fn the_younger_tree_ticking_first_leaves_the_slot_to_the_older_start() {
        let (state, _repo, old, young) = two_trees().await;
        queue(&state, OLD_TREE, "first", &old, "2026-01-01T10:00:00+00:00").await;
        queue(
            &state,
            YOUNG_TREE,
            "second",
            &young,
            "2026-01-01T10:00:01+00:00",
        )
        .await;

        retry_pending_starts(&state, YOUNG_TREE).await.unwrap();

        assert!(!started(&state, YOUNG_TREE, "second").await);
        let job = store::load(&state.pool, YOUNG_TREE).await.unwrap().unwrap();
        assert!(job.manifest.extra["pending_starts"]["second"].is_object());

        retry_pending_starts(&state, OLD_TREE).await.unwrap();

        assert!(started(&state, OLD_TREE, "first").await);
        let job = store::load(&state.pool, OLD_TREE).await.unwrap().unwrap();
        assert!(!job.manifest.extra.contains_key("pending_starts"));
    }

    #[tokio::test]
    async fn an_older_start_in_backoff_does_not_hold_a_younger_one_back() {
        let (state, _repo, old, young) = two_trees().await;
        queue(&state, OLD_TREE, "first", &old, "2026-01-01T10:00:00+00:00").await;
        queue(
            &state,
            YOUNG_TREE,
            "second",
            &young,
            "2026-01-01T10:00:01+00:00",
        )
        .await;
        let mut job = store::load(&state.pool, OLD_TREE).await.unwrap().unwrap();
        job.manifest.extra.get_mut("pending_starts").unwrap()["first"]["next_attempt_at"] =
            json!("2999-01-01T00:00:00+00:00");
        store::update(&state.pool, &job).await.unwrap();

        retry_pending_starts(&state, YOUNG_TREE).await.unwrap();

        assert!(started(&state, YOUNG_TREE, "second").await);
    }

    /// Queues "first" in the old tree ahead of "second" in the young one, with "first" already a
    /// `queued` branch of its manifest, then lets `block` make the old tree unable to start it.
    async fn two_queued_behind(block: impl FnOnce(&mut TreeJob)) -> (AppState, tempfile::TempDir) {
        let (state, repo, old, young) = two_trees().await;
        queue(&state, OLD_TREE, "first", &old, "2026-01-01T10:00:00+00:00").await;
        queue(
            &state,
            YOUNG_TREE,
            "second",
            &young,
            "2026-01-01T10:00:01+00:00",
        )
        .await;
        let mut job = store::load(&state.pool, OLD_TREE).await.unwrap().unwrap();
        let branch = Branch::new("first", &["first/**".to_owned()], "core", None);
        job.manifest.branches.insert("first".to_owned(), branch);
        block(&mut job);
        store::update(&state.pool, &job).await.unwrap();
        (state, repo)
    }

    #[tokio::test]
    async fn an_older_start_behind_a_parked_parent_does_not_hold_a_younger_one_back() {
        let (state, _repo) = two_queued_behind(|job| {
            let mut parent = Branch::new("mid", &["mid/**".to_owned()], "core", None);
            parent.state = "parked".to_owned();
            job.manifest.branches.insert("mid".to_owned(), parent);
            job.manifest.extra.get_mut("pending_starts").unwrap()["first"]["parent"] = json!("mid");
        })
        .await;

        retry_pending_starts(&state, YOUNG_TREE).await.unwrap();

        assert!(started(&state, YOUNG_TREE, "second").await);
    }

    #[tokio::test]
    async fn an_older_queued_branch_its_tree_cannot_admit_does_not_hold_a_younger_one_back() {
        let (state, _repo) = two_queued_behind(|job| {
            job.manifest
                .costs_gb
                .insert("core".to_owned(), json!(1.0e9));
        })
        .await;

        retry_pending_starts(&state, YOUNG_TREE).await.unwrap();

        assert!(started(&state, YOUNG_TREE, "second").await);
    }

    async fn record_of(state: &AppState, tree: &str, name: &str) -> Value {
        let job = store::load(&state.pool, tree).await.unwrap().unwrap();
        job.manifest.extra["pending_starts"][name].clone()
    }

    #[tokio::test]
    async fn a_yielding_start_says_why_and_the_next_sweep_writes_nothing() {
        let (state, _repo, old, young) = two_trees().await;
        queue(&state, OLD_TREE, "first", &old, "2026-01-01T10:00:00+00:00").await;
        queue(
            &state,
            YOUNG_TREE,
            "second",
            &young,
            "2026-01-01T10:00:01+00:00",
        )
        .await;
        // Surfaced here, so the sweeps below write only what they hold back.
        note_stale(&state.pool, YOUNG_TREE).await.unwrap();
        let before = store::load(&state.pool, YOUNG_TREE).await.unwrap().unwrap();

        retry_pending_starts(&state, YOUNG_TREE).await.unwrap();
        let held = record_of(&state, YOUNG_TREE, "second").await;
        retry_pending_starts(&state, YOUNG_TREE).await.unwrap();

        assert_eq!(held["reason"], json!(ORDER_REASON));
        assert!(held[YIELDING_SINCE].is_string());
        assert_eq!(record_of(&state, YOUNG_TREE, "second").await, held);
        let after = store::load(&state.pool, YOUNG_TREE).await.unwrap().unwrap();
        assert_eq!(after.updated_at, before.updated_at);
    }

    #[tokio::test]
    async fn an_older_start_that_never_runs_is_yielded_to_only_for_a_while() {
        let (state, _repo, old, young) = two_trees().await;
        // The old tree is never swept, yet its record keeps looking eligible.
        queue(&state, OLD_TREE, "first", &old, "2026-01-01T10:00:00+00:00").await;
        queue(
            &state,
            YOUNG_TREE,
            "second",
            &young,
            "2026-01-01T10:00:01+00:00",
        )
        .await;
        retry_pending_starts(&state, YOUNG_TREE).await.unwrap();
        assert!(!started(&state, YOUNG_TREE, "second").await);
        let mut job = store::load(&state.pool, YOUNG_TREE).await.unwrap().unwrap();
        job.manifest.extra.get_mut("pending_starts").unwrap()["second"][YIELDING_SINCE] =
            json!("2026-01-01T10:00:02+00:00");
        store::update(&state.pool, &job).await.unwrap();

        retry_pending_starts(&state, YOUNG_TREE).await.unwrap();

        assert!(started(&state, YOUNG_TREE, "second").await);
    }

    #[tokio::test]
    async fn a_start_with_no_room_says_so() {
        let (state, _repo, old, _young) = two_trees().await;
        queue(&state, OLD_TREE, "first", &old, "2026-01-01T10:00:00+00:00").await;
        let mut job = store::load(&state.pool, OLD_TREE).await.unwrap().unwrap();
        job.manifest
            .costs_gb
            .insert("core".to_owned(), json!(1.0e9));
        store::update(&state.pool, &job).await.unwrap();

        retry_pending_starts(&state, OLD_TREE).await.unwrap();

        let held = record_of(&state, OLD_TREE, "first").await;
        let reason = held["reason"].as_str().unwrap();
        assert!(reason.starts_with(CAPACITY_PREFIX), "{reason}");
    }

    #[test]
    fn waiting_for_room_keeps_the_yield_clock_running() {
        let mut record = Map::new();
        let refusal = json!(["no slot", "disk"]);

        assert!(mark_hold(&mut record, &Hold::Order));
        assert!(!mark_hold(&mut record, &Hold::Order));
        assert!(mark_hold(&mut record, &Hold::Capacity(&refusal)));

        assert_eq!(record["reason"], json!("capacity: no slot; disk"));
        assert!(record[YIELDING_SINCE].is_string());
        assert!(!mark_hold(&mut record, &Hold::Capacity(&json!("other"))));
        // Yielding again after the capacity wait does not start a new clock.
        let since = record[YIELDING_SINCE].clone();
        mark_hold(&mut record, &Hold::Order);
        assert_eq!(record[YIELDING_SINCE], since);
    }

    #[tokio::test]
    async fn a_start_waiting_for_days_is_surfaced_once_and_kept() {
        let (state, _repo, old, _young) = two_trees().await;
        queue(&state, OLD_TREE, "first", &old, "2026-01-01T10:00:00+00:00").await;

        note_stale(&state.pool, OLD_TREE).await.unwrap();
        note_stale(&state.pool, OLD_TREE).await.unwrap();

        assert_eq!(stale_lines(&state).await, 1);
        let job = store::load(&state.pool, OLD_TREE).await.unwrap().unwrap();
        assert!(job.manifest.extra["pending_starts"]["first"].is_object());
    }
}
