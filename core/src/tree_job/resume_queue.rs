//! An answered park takes a slot the way a start does. A parked branch holds none, so putting it
//! back to work needs one: with a cap full the branch stays `parked`, its answer kept in the park
//! record (`queued_resume`), and the sweep admits it once a slot frees. Its worktree is untouched.
//! The queue is one per project and lane (VIP or not), oldest first, and new starts wait behind it.

use std::collections::BTreeMap;

use serde_json::{Value, json};
use sqlx::SqlitePool;
use tokio::sync::MutexGuard;

use super::budget::Admission;
use super::decisions::Decision;
use super::http::{DOCS_LAYER, admission_book, apply_project_cap, job_lock};
use super::model::{Branch, JOB_TERMINAL_STATE, Manifest};
use super::root::ROOT_BRANCH;
use super::slots::{
    ADMISSION, RESUME_RESERVED_KEY, branch_admission, global_cap, is_vip, normalize_root,
    project_live_branches, project_live_vip_branches, tree_limits, vip_cap, waiting_parents,
};
use super::store::{self, StoreError};
use crate::state::AppState;

const PARKED: &str = "parked";
/// Key of a park record whose decision is answered and whose branch waits for a slot.
const QUEUED: &str = "queued_resume";

/// Whether `branch` is answered and only waits for a slot.
pub(super) fn is_queued(branch: &Branch) -> bool {
    branch.state == PARKED
        && branch
            .park
            .as_ref()
            .is_some_and(|record| record.get(QUEUED).is_some())
}

/// The name of the branch of `node` that is still parked with `decision`'s answer queued, if any.
pub(super) async fn queued_branch(
    pool: &SqlitePool,
    decision: &Decision,
    node: &str,
) -> Option<String> {
    let job_id = decision.tree_id.as_deref()?;
    let job = store::load(pool, job_id).await.ok().flatten()?;
    job.manifest
        .branches
        .values()
        .find(|branch| {
            branch.node_id.as_deref() == Some(node)
                && is_queued(branch)
                && branch
                    .park
                    .as_ref()
                    .is_some_and(|p| p["decision_id"] == decision.id.as_str())
        })
        .map(|branch| branch.name.clone())
}

/// What [`settle`] decided for an answer about to be written.
pub(super) struct Settled {
    /// The manifest to write.
    pub manifest: String,
    /// The branch stays parked: no slot was free.
    pub held: bool,
    /// `ADMISSION`, to hold until the manifest is committed.
    pub admission: Option<MutexGuard<'static, ()>>,
}

/// `resumed` is the manifest with the answered branch of `node_id` already back at work, not yet
/// written; the stored one still has it parked. The caller holds the job lock.
pub(super) async fn settle(
    pool: &SqlitePool,
    tree_id: &str,
    node_id: &str,
    resumed: String,
    text: &str,
    origin: &str,
) -> Result<Settled, StoreError> {
    let free = |manifest| Settled {
        manifest,
        held: false,
        admission: None,
    };
    let Some(stored) = store::load(pool, tree_id).await? else {
        return Ok(free(resumed));
    };
    let Some(parked) = stored
        .manifest
        .branches
        .values()
        .find(|branch| branch.state == PARKED && branch.node_id.as_deref() == Some(node_id))
    else {
        return Ok(free(resumed));
    };
    let slot = needs_slot(pool, &stored.manifest, parked).await;
    let mut manifest: Manifest = serde_json::from_str(&resumed)?;
    let admission = ADMISSION.lock().await;
    // A tree that released its lane takes one back before any branch of it resumes.
    let lane = super::lanes_admit::resume(pool, &stored, &mut manifest).await;
    let Some(branch) = manifest.branches.get_mut(&parked.name) else {
        return Ok(free(resumed));
    };
    // A later answer replaces what the branch is told, never its place in the queue.
    let since = match queued_at(parked) {
        "" => super::open::now(),
        kept => kept.to_owned(),
    };
    let place = Some((since.as_str(), tree_id, parked.name.as_str()));
    let held = !lane
        || (slot
            && (cap_full(pool, &stored.manifest, parked).await
                || queue_takes_the_slot(pool, &stored.manifest, &parked.layer, place).await));
    if held {
        let mut record = parked.park.clone().unwrap_or_else(|| json!({}));
        record[QUEUED] = json!({
            "text": text,
            "origin": origin,
            "queued_at": since,
        });
        branch.state = PARKED.to_owned();
        branch.park = Some(record);
    } else if slot {
        reserve(branch);
    }
    Ok(Settled {
        manifest: serde_json::to_string(&manifest)?,
        held,
        admission: Some(admission),
    })
}

/// Admits, oldest first, every queued resume of `job_id` for which a slot is free now and not owed
/// to an older resume of another tree, and starts its node with the kept answer. The caller holds no
/// lock.
pub(super) async fn admit_queued(state: &AppState, job_id: &str) -> Result<(), String> {
    let pool = &state.pool;
    let Some(job) = store::load(pool, job_id).await.map_err(|e| e.to_string())? else {
        return Ok(());
    };
    let mut queued: Vec<(String, String)> = job
        .manifest
        .branches
        .values()
        .filter(|branch| is_queued(branch))
        .map(|branch| (queued_at(branch).to_owned(), branch.name.clone()))
        .collect();
    queued.sort();
    for (_, name) in queued {
        admit_one(state, job_id, &name).await?;
    }
    Ok(())
}

async fn admit_one(state: &AppState, job_id: &str, name: &str) -> Result<(), String> {
    let pool = &state.pool;
    let (node, decision_id, text, origin) = {
        let lock = job_lock(job_id);
        let _guard = lock.lock().await;
        let Some(mut job) = store::load(pool, job_id).await.map_err(|e| e.to_string())? else {
            return Ok(());
        };
        if job.state == JOB_TERMINAL_STATE {
            return Ok(());
        }
        let Some(parked) = job.manifest.branches.get(name).filter(|b| is_queued(b)) else {
            return Ok(());
        };
        let Some(node) = parked.node_id.clone() else {
            return Ok(());
        };
        let record = parked.park.clone().unwrap_or_default();
        let field = |value: &Value| value.as_str().unwrap_or_default().to_owned();
        let _admission = ADMISSION.lock().await;
        let place = Some((queued_at(parked), job_id, name));
        if needs_slot(pool, &job.manifest, parked).await
            && (cap_full(pool, &job.manifest, parked).await
                || queue_takes_the_slot(pool, &job.manifest, &parked.layer, place).await)
        {
            return Ok(());
        }
        let stored = job.clone();
        if !super::lanes_admit::resume(pool, &stored, &mut job.manifest).await {
            return Ok(());
        }
        let Some(branch) = job.manifest.branches.get_mut(name) else {
            return Ok(());
        };
        super::engine::apply_transition(branch, &field(&record["prev_state"]))
            .map_err(|error| error.to_string())?;
        branch.park = None;
        reserve(branch);
        store::update(pool, &job).await.map_err(|e| e.to_string())?;
        (
            node,
            field(&record["decision_id"]),
            field(&record[QUEUED]["text"]),
            field(&record[QUEUED]["origin"]),
        )
    };
    super::journal_facts::unpark(pool, &node, &decision_id, &origin, &text).await;
    match super::decisions::get(pool, &decision_id).await {
        Ok(Some(decision)) => {
            super::relaunch::relaunch_after_answer(state, &decision, &node, &text).await;
        }
        other => tracing::warn!(
            job = job_id,
            decision_id,
            found = other.is_ok(),
            "resumed a queued branch without its decision: nothing relaunched"
        ),
    }
    release(pool, job_id, &node).await;
    Ok(())
}

/// Drops the reservation of the branch of `node_id`, once its relaunch was tried: from here its
/// live run is what counts.
pub(super) async fn release(pool: &SqlitePool, job_id: &str, node_id: &str) {
    let lock = job_lock(job_id);
    let _guard = lock.lock().await;
    let Ok(Some(mut job)) = store::load(pool, job_id).await else {
        return;
    };
    let mut released = false;
    for branch in job.manifest.branches.values_mut() {
        if branch.node_id.as_deref() == Some(node_id) {
            released |= branch.extra.remove(RESUME_RESERVED_KEY).is_some();
        }
    }
    if released && let Err(error) = store::update(pool, &job).await {
        tracing::warn!(job = job_id, %error, "could not release a resumed branch's slot");
    }
}

fn reserve(branch: &mut Branch) {
    branch.extra.insert(
        RESUME_RESERVED_KEY.to_owned(),
        Value::from(super::open::now()),
    );
}

/// Whether resuming `parked` starts an agent that takes a slot of its own: not the root, which only
/// plans, nor an orchestrator waiting on its children (they would wait on it for ever), nor a node
/// whose run is still live or that has no launch to start again.
async fn needs_slot(pool: &SqlitePool, manifest: &Manifest, parked: &Branch) -> bool {
    let Some(node) = parked.node_id.as_deref() else {
        return false;
    };
    parked.name != ROOT_BRANCH
        && !waiting_parents(manifest).contains(parked.name.as_str())
        && super::relaunch::needs_agent(pool, node).await
}

/// Whether a slot cap (per tree or project-wide) refuses `parked` now; `manifest` still has it
/// parked, so it is not counted against itself. The disk floor does not hold a resume: the branch
/// already has its worktree and build output.
async fn cap_full(pool: &SqlitePool, manifest: &Manifest, parked: &Branch) -> bool {
    let layer = parked.layer.as_str();
    let admission = tree_slots(manifest, layer);
    let admission = apply_project_cap(pool, manifest, admission, layer).await;
    let admission =
        super::budget::global_leaf_gate(pool, manifest, &parked.name, layer, admission).await;
    refused_by_cap(&admission)
}

/// The admission the tree's own slot cap gives a branch of `layer`, with no disk floor.
fn tree_slots(manifest: &Manifest, layer: &str) -> Admission {
    let (_, max_live) = tree_limits(&manifest.project_root);
    branch_admission(
        &admission_book(),
        manifest,
        layer,
        f64::MAX,
        0.0,
        max_live,
        &BTreeMap::new(),
    )
}

fn refused_by_cap(admission: &Admission) -> bool {
    !admission.admit && admission.reasons.iter().any(|r| r.starts_with("max_live"))
}

/// When `branch` was queued; empty when it is not queued.
fn queued_at(branch: &Branch) -> &str {
    branch
        .park
        .as_ref()
        .and_then(|record| record[QUEUED]["queued_at"].as_str())
        .unwrap_or_default()
}

/// A resume's place in the project's queue: when it was queued, then its tree and branch.
type Place<'a> = (&'a str, &'a str, &'a str);

/// Refuses, as a wait, a new start of `name` whose slot is owed to a queued resume: an answered
/// branch was ordered first. An admission already refused, a docs branch and the root are untouched.
// The caller holds `ADMISSION` from the count to the write, except to ask before a replay.
pub(super) async fn yield_to_queued(
    pool: &SqlitePool,
    manifest: &Manifest,
    name: &str,
    layer: &str,
    mut admission: Admission,
) -> Admission {
    if admission.admit
        && name != ROOT_BRANCH
        && queue_takes_the_slot(pool, manifest, layer, None).await
    {
        admission.admit = false;
        admission.waitable = true;
        admission.disk_only = false;
        admission.reasons.push(
            "queued resumes: the project's free slots go to answered branches waiting for one"
                .to_owned(),
        );
    }
    admission
}

/// Whether every free slot of the project-wide caps in the lane of `manifest` is owed to a queued
/// resume ahead of `before` (to any queued resume when `None`). A docs branch takes no slot.
async fn queue_takes_the_slot(
    pool: &SqlitePool,
    manifest: &Manifest,
    layer: &str,
    before: Option<Place<'_>>,
) -> bool {
    if layer == DOCS_LAYER {
        return false;
    }
    let ahead = queued_ahead(pool, manifest, before).await;
    ahead > 0 && ahead >= free_slots(pool, manifest).await
}

/// Free slots of the project-wide caps in the lane of `manifest`.
async fn free_slots(pool: &SqlitePool, manifest: &Manifest) -> usize {
    let root = &manifest.project_root;
    if is_vip(manifest) {
        return vip_cap(root).saturating_sub(project_live_vip_branches(pool, root).await);
    }
    let live = project_live_branches(pool, root).await;
    global_cap(root)
        .min(super::budget::max_live_leaves(root))
        .saturating_sub(live)
}

/// How many queued resumes of the project and lane of `manifest`, ahead of `before`, would take a
/// free slot now. One held for a reason of its own (no slot needed, its own tree's cap, a finished
/// or paused tree) is not counted, so it never wedges the queue. A storage error counts as none.
async fn queued_ahead(pool: &SqlitePool, manifest: &Manifest, before: Option<Place<'_>>) -> usize {
    let Ok(jobs) = store::list_non_terminal(pool).await else {
        return 0;
    };
    let root = normalize_root(&manifest.project_root);
    let vip = is_vip(manifest);
    let mut ahead = 0;
    for mut job in super::pause::unpaused(pool, jobs).await {
        if normalize_root(&job.manifest.project_root) != root || is_vip(&job.manifest) != vip {
            continue;
        }
        let mut queued: Vec<(String, String)> = job
            .manifest
            .branches
            .values()
            .filter(|branch| is_queued(branch) && branch.layer != DOCS_LAYER)
            .map(|branch| (queued_at(branch).to_owned(), branch.name.clone()))
            .filter(|(at, name)| {
                before.is_none_or(|place| (at.as_str(), job.id.as_str(), name.as_str()) < place)
            })
            .collect();
        queued.sort();
        for (_, name) in queued {
            let Some(parked) = job.manifest.branches.get(&name) else {
                continue;
            };
            if !needs_slot(pool, &job.manifest, parked).await
                || refused_by_cap(&tree_slots(&job.manifest, &parked.layer))
            {
                continue;
            }
            ahead += 1;
            // Counted as running from here, so the tree's cap bounds how many of its own count.
            if let Some(branch) = job.manifest.branches.get_mut(&name) {
                branch.state = "building".to_owned();
            }
        }
    }
    ahead
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::super::relaunch::{StoredLaunch, answer_and_relaunch, save_launch};
    use super::super::slots::{consuming_leaves, slot_holding_branches};
    use super::super::store::TreeJob;
    use super::*;
    use crate::execution::git_exec::testkit::{initialize_repo, space_free_tempdir};
    use crate::execution::runs::testkit::test_state_with_runner;

    const TREE: &str = "tree-park";
    const NODE: &str = "node-parked";
    const WORKTREE: &str = "/kept/worktree";

    async fn test_state() -> AppState {
        let (state, runner) =
            test_state_with_runner(Some(Duration::from_secs(60)), Duration::from_secs(600)).await;
        runner.canned.lock().unwrap().as_mut().unwrap().session_id = None;
        state
    }

    /// A tree with a one-branch cap whose only working branch is about to be parked.
    async fn seed(state: &AppState) -> (tempfile::TempDir, Decision) {
        let pool = &state.pool;
        let root = tempfile::tempdir().unwrap();
        let workflow = root.path().join(".nucleos/workflow");
        std::fs::create_dir_all(&workflow).unwrap();
        std::fs::write(
            workflow.join("speed.yaml"),
            "tree:\n  floor_gb: 0\n  max_live_branches: 1\n",
        )
        .unwrap();
        let project_root = root.path().to_string_lossy().replace('\\', "/");
        let mut manifest = Manifest::new(TREE, "feat/park", "goal", &project_root, &[]);
        let mut branch = Branch::new("asks", &["a/**".to_owned()], "backend", None);
        branch.state = "building".to_owned();
        branch.node_id = Some(NODE.to_owned());
        branch.worktree = Some(WORKTREE.to_owned());
        manifest.branches.insert(branch.name.clone(), branch);
        let at = super::super::open::now();
        let job = TreeJob {
            id: TREE.to_owned(),
            root_node_id: "node-root".to_owned(),
            project_id: None,
            feature_branch: Some("feat/park".to_owned()),
            goal: "goal".to_owned(),
            state: "open".to_owned(),
            manifest,
            contract: None,
            created_at: at.clone(),
            updated_at: at.clone(),
        };
        store::save(pool, &job).await.unwrap();
        sqlx::query(
            "INSERT INTO work_nodes (id, root_id, depth, kind, title, goal, status, run_id, \
             tree_job_id, created_at, updated_at) \
             VALUES (?, 'node-root', 1, 'orchestrator', 'title', 'goal', 'running', NULL, ?, ?, ?)",
        )
        .bind(NODE)
        .bind(TREE)
        .bind(&at)
        .bind(&at)
        .execute(pool)
        .await
        .unwrap();
        save_launch(
            pool,
            &StoredLaunch {
                node_id: NODE.to_owned(),
                key: "asks".to_owned(),
                prompt: "do the work".to_owned(),
                project_id: None,
                cwd: None,
                mode: "shadow".to_owned(),
            },
        )
        .await
        .unwrap();
        let parked = super::super::decisions::park(pool, TREE, NODE, "question?")
            .await
            .unwrap();
        (root, parked)
    }

    async fn stored(pool: &SqlitePool) -> TreeJob {
        store::load(pool, TREE).await.unwrap().unwrap()
    }

    async fn run_of_node(pool: &SqlitePool) -> Option<String> {
        sqlx::query_scalar("SELECT CAST(run_id AS TEXT) FROM work_nodes WHERE id = ?")
            .bind(NODE)
            .fetch_one(pool)
            .await
            .unwrap()
    }

    /// Takes the only slot with a second branch, or gives it back.
    async fn set_other(pool: &SqlitePool, state: &str) {
        let mut job = stored(pool).await;
        let mut other = Branch::new("busy", &["b/**".to_owned()], "backend", None);
        other.state = state.to_owned();
        job.manifest.branches.insert(other.name.clone(), other);
        store::update(pool, &job).await.unwrap();
    }

    #[tokio::test]
    async fn a_parked_branch_holds_no_slot() {
        let state = test_state().await;
        let (_root, _parked) = seed(&state).await;

        let job = stored(&state.pool).await;

        assert_eq!(job.manifest.branches["asks"].state, PARKED);
        assert_eq!(slot_holding_branches(&job.manifest), 0);
        assert_eq!(consuming_leaves(&state.pool, &job.manifest).await, 0);
    }

    #[tokio::test]
    async fn a_resume_with_the_cap_full_queues_and_is_admitted_once_a_slot_frees() {
        let state = test_state().await;
        let pool = &state.pool;
        let (_root, parked) = seed(&state).await;
        set_other(pool, "building").await;

        let answered = answer_and_relaunch(&state, &parked.id, "Pick A", "telegram")
            .await
            .unwrap();

        assert!(answered.relaunched.is_none());
        assert_eq!(answered.queued_branches, vec!["asks".to_owned()]);
        assert!(answered.resumed_branches.is_empty());
        admit_queued(&state, TREE).await.unwrap();
        let job = stored(pool).await;
        let branch = &job.manifest.branches["asks"];
        assert!(is_queued(branch), "{branch:?}");
        assert_eq!(branch.park.as_ref().unwrap()[QUEUED]["text"], "Pick A");
        assert_eq!(run_of_node(pool).await, None);

        set_other(pool, "merged").await;
        admit_queued(&state, TREE).await.unwrap();

        let job = stored(pool).await;
        let branch = &job.manifest.branches["asks"];
        assert_eq!(branch.state, "building");
        assert!(branch.park.is_none());
        assert_eq!(branch.worktree.as_deref(), Some(WORKTREE));
        assert!(!branch.extra.contains_key(RESUME_RESERVED_KEY));
        let run = run_of_node(pool).await.expect("the node was started again");
        let prompt: String = sqlx::query_scalar("SELECT prompt FROM runs WHERE id = ?")
            .bind(run)
            .fetch_one(pool)
            .await
            .unwrap();
        assert!(prompt.contains("Pick A"), "{prompt:?}");
    }

    #[tokio::test]
    async fn a_later_answer_keeps_the_resume_its_place_in_the_queue() {
        let state = test_state().await;
        let pool = &state.pool;
        let (_root, parked) = seed(&state).await;
        set_other(pool, "building").await;
        answer_and_relaunch(&state, &parked.id, "Pick A", "telegram")
            .await
            .unwrap();
        let since = "2026-01-01T00:00:00+00:00";
        let mut job = stored(pool).await;
        let branch = job.manifest.branches.get_mut("asks").unwrap();
        branch.park.as_mut().unwrap()[QUEUED]["queued_at"] = json!(since);
        store::update(pool, &job).await.unwrap();

        let again =
            super::super::stall_resume::resume_parked_branches(&state, &parked, "Pick B", "shell")
                .await;

        assert_eq!(again.queued, vec!["asks".to_owned()]);
        let job = stored(pool).await;
        let record = &job.manifest.branches["asks"].park.as_ref().unwrap()[QUEUED];
        assert_eq!(record["queued_at"], since);
        assert_eq!(record["text"], "Pick B");
        assert_eq!(record["origin"], "shell");
    }

    fn speed(root: &std::path::Path, global: usize) {
        let workflow = root.join(".nucleos/workflow");
        std::fs::create_dir_all(&workflow).unwrap();
        std::fs::write(
            workflow.join("speed.yaml"),
            format!(
                "tree:\n  floor_gb: 0\n  max_live_branches: 1\n  \
                 max_live_branches_global: {global}\n"
            ),
        )
        .unwrap();
    }

    /// Adds to the tree `tree` a branch `name`, answered at `at` and waiting for a slot.
    async fn add_queued(pool: &SqlitePool, tree: &str, name: &str, at: &str) {
        let node = format!("node-{tree}-{name}");
        sqlx::query(
            "INSERT INTO work_nodes (id, root_id, depth, kind, title, goal, status, run_id, \
             tree_job_id, created_at, updated_at) \
             VALUES (?, 'node-root', 1, 'orchestrator', 'title', 'goal', 'running', NULL, ?, ?, ?)",
        )
        .bind(&node)
        .bind(tree)
        .bind(at)
        .bind(at)
        .execute(pool)
        .await
        .unwrap();
        save_launch(
            pool,
            &StoredLaunch {
                node_id: node.clone(),
                key: name.to_owned(),
                prompt: "do the work".to_owned(),
                project_id: None,
                cwd: None,
                mode: "shadow".to_owned(),
            },
        )
        .await
        .unwrap();
        let mut job = store::load(pool, tree).await.unwrap().unwrap();
        let mut branch = Branch::new(name, &[format!("{name}/**")], "backend", None);
        branch.state = PARKED.to_owned();
        branch.node_id = Some(node);
        branch.park = Some(json!({
            "prev_state": "building",
            "decision_id": "decision-gone",
            "queued_resume": {"text": "Pick A", "origin": "shell", "queued_at": at},
        }));
        job.manifest.branches.insert(name.to_owned(), branch);
        store::update(pool, &job).await.unwrap();
    }

    /// Two tree jobs of one project: the older resume waits in "tree-old", the younger in
    /// "tree-new".
    async fn two_queued(state: &AppState, global: usize) -> tempfile::TempDir {
        let pool = &state.pool;
        let root = tempfile::tempdir().unwrap();
        speed(root.path(), global);
        let project_root = root.path().to_string_lossy().replace('\\', "/");
        for (id, at) in [
            ("tree-old", "2026-01-01T10:00:00+00:00"),
            ("tree-new", "2026-01-01T10:01:00+00:00"),
        ] {
            let job = TreeJob {
                id: id.to_owned(),
                root_node_id: format!("root-{id}"),
                project_id: None,
                feature_branch: Some(format!("feat/{id}")),
                goal: "goal".to_owned(),
                state: "open".to_owned(),
                manifest: Manifest::new(id, "feat/park", "goal", &project_root, &[]),
                contract: None,
                created_at: at.to_owned(),
                updated_at: at.to_owned(),
            };
            store::save(pool, &job).await.unwrap();
            add_queued(pool, id, "asks", at).await;
        }
        root
    }

    async fn still_queued(state: &AppState, tree: &str) -> bool {
        let job = store::load(&state.pool, tree).await.unwrap().unwrap();
        is_queued(&job.manifest.branches["asks"])
    }

    #[tokio::test]
    async fn a_free_slot_goes_to_the_oldest_queued_resume_of_the_project() {
        let state = test_state().await;
        let _root = two_queued(&state, 1).await;

        admit_queued(&state, "tree-new").await.unwrap();
        assert!(still_queued(&state, "tree-new").await);

        admit_queued(&state, "tree-old").await.unwrap();
        assert!(!still_queued(&state, "tree-old").await);
    }

    #[tokio::test]
    async fn an_older_resume_held_by_its_own_tree_cap_does_not_hold_another_tree_back() {
        let state = test_state().await;
        let _root = two_queued(&state, 2).await;
        let mut job = store::load(&state.pool, "tree-old").await.unwrap().unwrap();
        let mut busy = Branch::new("busy", &["b/**".to_owned()], "backend", None);
        busy.state = "building".to_owned();
        job.manifest.branches.insert(busy.name.clone(), busy);
        store::update(&state.pool, &job).await.unwrap();

        admit_queued(&state, "tree-new").await.unwrap();

        assert!(!still_queued(&state, "tree-new").await);
        assert!(still_queued(&state, "tree-old").await);
    }

    async fn post(state: &AppState, uri: &str, body: Value) -> Value {
        let request = axum::http::Request::builder()
            .method("POST")
            .uri(uri)
            .header("Authorization", "Bearer test-token")
            .header("Content-Type", "application/json")
            .body(axum::body::Body::from(body.to_string()))
            .unwrap();
        let app = super::super::http::routes().with_state(state.clone());
        let response = tower::ServiceExt::oneshot(app, request).await.unwrap();
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let answer: Value = serde_json::from_slice(&bytes).unwrap();
        assert!(status.is_success(), "{status}: {answer:?}");
        answer
    }

    #[tokio::test]
    async fn a_new_start_waits_behind_a_queued_resume_but_not_behind_a_finished_tree() {
        let state = test_state().await;
        let pool = &state.pool;
        let container = space_free_tempdir("resume-queue-");
        let repo = container.path().join("repo");
        initialize_repo(&repo);
        speed(&repo, 1);
        crate::governance::autopilot::wire_classifier_hook(&repo).unwrap();
        let mut callers = Vec::new();
        for id in ["tree-old", "tree-new"] {
            let created = post(
                &state,
                "/trees",
                json!({
                    "id": id,
                    "goal": "Ship it",
                    "title": "Ship it",
                    "purpose": "Gets the feature shipped so people can use it.",
                    "feature_branch": format!("feat/{id}"),
                    "project_root": repo.to_string_lossy().replace('\\', "/"),
                    "project_id": "project-0",
                }),
            )
            .await;
            callers.push(created["root_node_id"].as_str().unwrap().to_owned());
        }
        add_queued(pool, "tree-old", "asks", "2026-01-01T10:00:00+00:00").await;
        let start = |name: &str| {
            json!({
                "name": name,
                "goal": format!("Build {name}"),
                "owned_paths": [format!("{name}/**")],
                "prompt": "Do not run.",
                "layer": "core",
                "node_id": callers[1],
            })
        };

        // The one slot is free, and owed to the answered branch.
        let early = post(&state, "/trees/tree-new/branch_start", start("early")).await;

        assert_eq!(early["queued"], true, "{early:?}");
        let job = store::load(pool, "tree-new").await.unwrap().unwrap();
        assert!(job.manifest.extra["pending_starts"]["early"].is_object());
        super::super::pending_start::retry_pending_starts(&state, "tree-new")
            .await
            .unwrap();
        let job = store::load(pool, "tree-new").await.unwrap().unwrap();
        assert!(!job.manifest.branches.contains_key("early"));

        // A resume left behind in a finished tree holds nothing back.
        let mut old = store::load(pool, "tree-old").await.unwrap().unwrap();
        old.state = JOB_TERMINAL_STATE.to_owned();
        store::update(pool, &old).await.unwrap();

        let later = post(&state, "/trees/tree-new/branch_start", start("later")).await;

        assert_ne!(later["queued"], json!(true), "{later:?}");
    }
}
