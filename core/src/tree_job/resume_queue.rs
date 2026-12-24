//! An answered park takes a slot the way a start does. A parked branch holds none, so putting it
//! back to work needs one: with a cap full the branch stays `parked`, its answer kept in the park
//! record (`queued_resume`), and the sweep admits it once a slot frees. Its worktree is untouched.

use std::collections::BTreeMap;

use serde_json::{Value, json};
use sqlx::SqlitePool;
use tokio::sync::MutexGuard;

use super::decisions::Decision;
use super::http::{admission_book, apply_project_cap, job_lock};
use super::model::{Branch, JOB_TERMINAL_STATE, Manifest};
use super::root::ROOT_BRANCH;
use super::slots::{
    ADMISSION, RESUME_RESERVED_KEY, branch_admission, tree_limits, waiting_parents,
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
    if !needs_slot(pool, &stored.manifest, parked).await {
        return Ok(free(resumed));
    }
    let mut manifest: Manifest = serde_json::from_str(&resumed)?;
    let Some(branch) = manifest.branches.get_mut(&parked.name) else {
        return Ok(free(resumed));
    };
    let admission = ADMISSION.lock().await;
    let held = cap_full(pool, &stored.manifest, parked).await;
    if held {
        let mut record = parked.park.clone().unwrap_or_else(|| json!({}));
        record[QUEUED] = json!({
            "text": text,
            "origin": origin,
            "queued_at": super::open::now(),
        });
        branch.state = PARKED.to_owned();
        branch.park = Some(record);
    } else {
        reserve(branch);
    }
    Ok(Settled {
        manifest: serde_json::to_string(&manifest)?,
        held,
        admission: Some(admission),
    })
}

/// Admits, oldest first, every queued resume of `job_id` for which a slot is free now, and starts
/// its node with the kept answer. The caller holds no lock.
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
        .map(|branch| {
            let at = branch
                .park
                .as_ref()
                .and_then(|p| p[QUEUED]["queued_at"].as_str());
            (at.unwrap_or_default().to_owned(), branch.name.clone())
        })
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
        if needs_slot(pool, &job.manifest, parked).await
            && cap_full(pool, &job.manifest, parked).await
        {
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
    let (_, max_live) = tree_limits(&manifest.project_root);
    let layer = parked.layer.as_str();
    let admission = branch_admission(
        &admission_book(),
        manifest,
        layer,
        f64::MAX,
        0.0,
        max_live,
        &BTreeMap::new(),
    );
    let admission = apply_project_cap(pool, manifest, admission, layer).await;
    let admission =
        super::budget::global_leaf_gate(pool, manifest, &parked.name, layer, admission).await;
    !admission.admit && admission.reasons.iter().any(|r| r.starts_with("max_live"))
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::super::relaunch::{StoredLaunch, answer_and_relaunch, save_launch};
    use super::super::slots::{consuming_leaves, slot_holding_branches};
    use super::super::store::TreeJob;
    use super::*;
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
}
