//! Overlapping finish passes (#587), each on a real database.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use sqlx::SqlitePool;
use tokio::sync::Semaphore;

use super::super::audit::{AuditReport, SpecLineage};
use super::super::finish::{
    CancelTarget, FinishConfig, FinishDeps, FinishReport, FinishScope, SpecPreparer, TreeLauncher,
    TreeOutcome, TreeRequest, cancel_finish, claim_project, finish_with,
};
use super::super::model::{SpecKind, SpecStatus};
use super::super::store;
use super::super::verdict::{Verdict, VerifyState};
use super::*;

const SHA: &str = "sha-1";

/// Registers an extracted spec and returns its id.
async fn add_spec(pool: &SqlitePool, name: &str) -> String {
    let path = format!("<state_dir>/specs/2026-01-01-{name}.md");
    let spec = store::upsert_by_path(pool, None, &path, name, SHA)
        .await
        .unwrap();
    store::set_extraction_result(pool, &spec.id, SpecKind::Spec, SpecStatus::Extracted, None)
        .await
        .unwrap();
    spec.id
}

/// A spec a restart finds under way: it has a launched tree to adopt.
async fn add_resumable(pool: &SqlitePool, name: &str) -> String {
    let id = add_spec(pool, name).await;
    store::set_status(pool, &id, SpecStatus::InProgress, None)
        .await
        .unwrap();
    store::set_tree_id(pool, &id, "tree-1").await.unwrap();
    store::set_tree_launched(pool, &id).await.unwrap();
    id
}

async fn status_of(pool: &SqlitePool, id: &str) -> SpecStatus {
    store::get_spec(pool, id).await.unwrap().unwrap().status
}

fn cfg() -> FinishConfig {
    FinishConfig {
        max_parallel: 1,
        max_rounds: 1,
        integration_branch: "master".to_owned(),
        project_root: "/repo".to_owned(),
        state_dir: None,
        owned_paths: BTreeMap::new(),
        min_free_disk_bytes: 0,
        worktree: std::env::temp_dir(),
    }
}

/// The tree of `held` stays live until `release` gets a permit.
struct Launcher {
    held: String,
    release: Semaphore,
    launched: Mutex<Vec<String>>,
    wait_error: Option<String>,
}

impl Launcher {
    fn holding_tree_of(held: &str) -> Self {
        Self {
            held: held.to_owned(),
            release: Semaphore::new(0),
            launched: Mutex::new(Vec::new()),
            wait_error: None,
        }
    }

    fn launched(&self) -> Vec<String> {
        self.launched.lock().unwrap().clone()
    }

    async fn started(&self) {
        while self.launched().is_empty() {
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    }
}

#[async_trait::async_trait]
impl TreeLauncher for Launcher {
    async fn run_tree(&self, request: &TreeRequest) -> Result<TreeOutcome, String> {
        self.launched.lock().unwrap().push(request.spec_id.clone());
        if request.spec_id == self.held {
            self.release.acquire().await.unwrap().forget();
        }
        Ok(TreeOutcome::default())
    }

    async fn wait_tree(&self, _tree_id: &str) -> Result<TreeOutcome, String> {
        match &self.wait_error {
            Some(error) => Err(error.clone()),
            None => Ok(TreeOutcome::default()),
        }
    }
}

/// Every audit ends Done.
struct Preparer {
    pool: SqlitePool,
    audits: Mutex<Vec<String>>,
}

impl Preparer {
    fn new(pool: &SqlitePool) -> Self {
        Self {
            pool: pool.clone(),
            audits: Mutex::new(Vec::new()),
        }
    }
}

#[async_trait::async_trait]
impl SpecPreparer for Preparer {
    async fn extract(&self, _spec_id: &str) -> Result<(), String> {
        Ok(())
    }

    async fn audit(&self, spec_id: &str, _lineage: &SpecLineage) -> Result<AuditReport, String> {
        self.audits.lock().unwrap().push(spec_id.to_owned());
        store::set_audit_result(&self.pool, spec_id, SpecStatus::Done, None, SHA)
            .await
            .map_err(|error| error.to_string())?;
        Ok(AuditReport {
            reviewer_run_id: "reviewer-1".to_owned(),
            verify: VerifyState::Green,
            verdict: Verdict::Done,
            status: SpecStatus::Done,
        })
    }
}

async fn claim_when_free(project: &str) -> FinishClaim {
    loop {
        if let Some(claim) = claim_project(project) {
            return claim;
        }
        tokio::time::sleep(Duration::from_millis(2)).await;
    }
}

fn all() -> FinishScope {
    FinishScope::All { project_id: None }
}

fn one(spec_id: &str) -> FinishScope {
    FinishScope::One {
        spec_id: spec_id.to_owned(),
    }
}

#[tokio::test]
async fn a_single_spec_runs_while_a_whole_project_pass_waits() {
    const PROJECT: &str = "gate-test-waiting";
    let pool = crate::testdb::fresh_shared_pool().await;
    let slow = add_spec(&pool, "slow").await;
    let launcher = Launcher::holding_tree_of(&slow);
    let preparer = Preparer::new(&pool);
    let deps = FinishDeps {
        launcher: &launcher,
        preparer: &preparer,
    };
    let config = cfg();

    let claim = claim_project(PROJECT).unwrap();
    let whole = holding(claim, finish_with(&pool, &deps, &config, all()));
    let single = async {
        launcher.started().await;
        let quick = add_spec(&pool, "quick").await;
        let claim = claim_when_free(PROJECT).await;
        let report = holding(claim, finish_with(&pool, &deps, &config, one(&quick)))
            .await
            .unwrap();
        assert_eq!(report.done, vec![quick.clone()]);
        assert_eq!(status_of(&pool, &slow).await, SpecStatus::InProgress);
        launcher.release.add_permits(1);
    };
    let (whole, ()) = tokio::time::timeout(Duration::from_secs(60), async {
        tokio::join!(whole, single)
    })
    .await
    .unwrap();

    assert_eq!(whole.unwrap().done, vec![slow]);
}

#[tokio::test]
async fn concurrent_passes_never_give_one_spec_a_second_tree_or_audit() {
    const PROJECT: &str = "gate-test-duplicate";
    let pool = crate::testdb::fresh_shared_pool().await;
    let spec = add_spec(&pool, "only").await;
    let launcher = Launcher::holding_tree_of(&spec);
    let preparer = Preparer::new(&pool);
    let deps = FinishDeps {
        launcher: &launcher,
        preparer: &preparer,
    };
    let config = cfg();

    let claim = claim_project(PROJECT).unwrap();
    let first = holding(claim, finish_with(&pool, &deps, &config, all()));
    let second = async {
        launcher.started().await;
        let claim = claim_when_free(PROJECT).await;
        holding(claim, finish_with(&pool, &deps, &config, one(&spec))).await
    };
    let release = async {
        launcher.started().await;
        tokio::time::sleep(Duration::from_millis(200)).await;
        launcher.release.add_permits(2);
    };
    let (first, second, ()) = tokio::time::timeout(Duration::from_secs(60), async {
        tokio::join!(first, second, release)
    })
    .await
    .unwrap();

    first.unwrap();
    second.unwrap();
    assert_eq!(launcher.launched(), vec![spec.clone()]);
    assert_eq!(*preparer.audits.lock().unwrap(), vec![spec]);
}

#[tokio::test]
async fn a_request_that_cannot_run_now_is_kept_and_run_later() {
    const PROJECT: &str = "gate-test-queued";
    let state = crate::channels::testkit::state().await;
    let spec = add_spec(&state.pool, "queued").await;
    queue_spec(
        &state.pool,
        &spec,
        PROJECT,
        &chrono::Utc::now().to_rfc3339(),
    )
    .await
    .unwrap();
    let runs: Arc<Mutex<Vec<String>>> = Arc::default();
    let seen = runs.clone();
    let pass = move |_state: AppState, spec_id: String| {
        let seen = seen.clone();
        async move {
            seen.lock().unwrap().push(spec_id);
            Ok::<_, FinishError>(FinishReport::default())
        }
    };

    let busy = claim_project(PROJECT).unwrap();
    sweep_queued(&state, pass.clone()).await;
    assert!(runs.lock().unwrap().is_empty());
    assert_eq!(queued_specs(&state.pool).await.unwrap().len(), 1);

    drop(busy);
    sweep_queued(&state, pass).await;
    assert_eq!(*runs.lock().unwrap(), vec![spec]);
    assert!(queued_specs(&state.pool).await.unwrap().is_empty());
}

#[tokio::test]
async fn a_cancel_drops_the_queued_request() {
    let pool = crate::testdb::fresh_pool().await;
    let spec = add_spec(&pool, "cancelled").await;
    queue_spec(&pool, &spec, "gate-test-cancel", "2026-01-01T00:00:00Z")
        .await
        .unwrap();

    let target = CancelTarget {
        project_id: None,
        spec_ids: vec![spec],
    };
    cancel_finish(&pool, &target).await.unwrap();

    assert!(queued_specs(&pool).await.unwrap().is_empty());
}

#[tokio::test]
async fn a_transient_resume_error_is_retried_and_a_persistent_one_asks_the_owner() {
    let pool = crate::testdb::fresh_pool().await;
    let spec = add_resumable(&pool, "resumed").await;
    let launcher = Launcher {
        wait_error: Some("pool timed out while waiting for an open connection".to_owned()),
        ..Launcher::holding_tree_of("")
    };
    let preparer = Preparer::new(&pool);
    let deps = FinishDeps {
        launcher: &launcher,
        preparer: &preparer,
    };
    let config = cfg();

    let report = finish_with(&pool, &deps, &config, one(&spec))
        .await
        .unwrap();
    assert_eq!(report.retry, vec![spec.clone()]);
    assert_eq!(status_of(&pool, &spec).await, SpecStatus::InProgress);

    // Every earlier window has passed and only the last attempt is left.
    let past = chrono::Utc::now() - chrono::Duration::minutes(1);
    backoff_store::record_failure(&pool, KIND_SPEC_RESUME, &spec, RESUME_ATTEMPTS - 1, past)
        .await
        .unwrap();
    let report = finish_with(&pool, &deps, &config, one(&spec))
        .await
        .unwrap();

    assert_eq!(report.needs_owner, vec![spec.clone()]);
    assert_eq!(status_of(&pool, &spec).await, SpecStatus::NeedsOwner);
    assert!(launcher.launched().is_empty());
}
