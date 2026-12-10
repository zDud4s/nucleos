//! The project-wide order of pending starts: when a start competes for a slot of a project-wide
//! cap, the oldest one across every unfinished tree of the project goes first. An older record counts
//! only while it could take the slot itself, so a stuck one never holds the others back. Also tells
//! the owner, once per record, of a start that has waited for days.

use serde_json::{Value, json};
use sqlx::SqlitePool;

use super::http::{DOCS_LAYER, global_cap, job_lock, project_live_branches};
use super::pending_start::{
    ParentGate, base_is_gone, base_still_unmerged, fifo_order, is_due, parent_gate,
    parent_is_closed, tree_admission,
};
use super::store::{self, TreeJob};
use crate::work_nodes;

/// The age past which a pending start is surfaced to the owner.
const STALE_AFTER_HOURS: i64 = 48;
/// The feed kind of a pending start that has waited too long.
const STALE_FEED_KIND: &str = "work_tree_pending_stale";
/// The record key saying the owner was already told.
const STALE_MARKER: &str = "stale_noted";

/// The place of a record in the project-wide queue, see [`queue_key`].
type QueueKey<'a> = (bool, &'a str, u64, &'a str, &'a str);

/// PURE: the place of a record in the project-wide queue: VIP trees first (`!vip` sorts them
/// ahead), then `queued_at` (absent is oldest), `queue_seq`, tree id and branch name.
fn queue_key<'a>(vip: bool, tree: &'a str, name: &'a str, record: &'a Value) -> QueueKey<'a> {
    (
        !vip,
        record["queued_at"].as_str().unwrap_or(""),
        record["queue_seq"].as_u64().unwrap_or(0),
        tree,
        name,
    )
}

/// Whether the start of `name` must yield: older starts of other trees of the same project that are
/// eligible right now are at least as many as the free slots of the project-wide caps. A docs start
/// takes no such slot and never yields. The caller holds the replay lock.
pub(super) async fn older_takes_the_slot(
    pool: &SqlitePool,
    job: &TreeJob,
    name: &str,
    record: &Value,
) -> bool {
    if record["layer"].as_str() == Some(DOCS_LAYER) {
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
    let mine = queue_key(vip, &job.id, name, record);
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
    let manifest = &job.manifest;
    let Some(pending) = manifest
        .extra
        .get("pending_starts")
        .and_then(Value::as_object)
    else {
        return 0;
    };
    let mut count = 0;
    for (name, record) in fifo_order(pending) {
        if queue_key(vip, &job.id, name, record) >= mine {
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
        if let Err(error) = crate::feed::append(
            pool,
            job.project_id.as_deref(),
            STALE_FEED_KIND,
            &line,
            None,
            None,
        )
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

        let plain_old = queue_key(false, "tree-a", "first", &old);
        let vip_young = queue_key(true, "tree-b", "second", &young);
        let vip_older = queue_key(true, "tree-c", "third", &old);

        assert!(vip_young < plain_old);
        assert!(vip_older < vip_young);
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
