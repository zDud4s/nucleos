//! One open tree per spec: a spec whose feature branch still has an unfinished tree job adopts it
//! instead of launching a second one beside it, which would repeat its work and be held up by the
//! paths it owns.

use sqlx::SqlitePool;

use super::finish::FinishError;
use super::model::{Spec, SpecStatus};
use super::store::{self, StoreError};
use crate::tree_job::store::{StoreError as TreeStoreError, TreeJob};

/// Records the open tree on `feature_branch`, if there is one, as the spec's accepted tree and
/// answers its id. A finished or superseded tree is terminal and is never adopted.
///
/// A read that fails is an error rather than "no open tree": guessing would launch the duplicate.
pub(super) async fn adopt(
    pool: &SqlitePool,
    spec: &mut Spec,
    feature_branch: &str,
    project_root: &str,
) -> Result<Option<String>, FinishError> {
    let open: Vec<TreeJob> = crate::tree_job::store::list_non_terminal(pool)
        .await
        .map_err(unreadable)?
        .into_iter()
        .filter(|job| job.feature_branch.as_deref() == Some(feature_branch))
        .filter(|job| match &spec.project_id {
            Some(_) => job.project_id == spec.project_id,
            None => job.manifest.project_root == project_root.replace('\\', "/"),
        })
        .collect();
    // The tree the spec last named, else the oldest: the later ones are the ones held up by it.
    let Some(job) = open
        .iter()
        .find(|job| Some(&job.id) == spec.tree_id.as_ref())
        .or_else(|| open.first())
    else {
        return Ok(None);
    };
    tracing::info!(spec = %spec.id, tree_id = %job.id, "the spec's branch has an open tree; it is adopted");
    store::set_status(pool, &spec.id, SpecStatus::InProgress, None).await?;
    store::set_tree_id(pool, &spec.id, &job.id).await?;
    store::set_tree_launched(pool, &spec.id).await?;
    spec.status = SpecStatus::InProgress;
    spec.tree_id = Some(job.id.clone());
    spec.tree_launched = true;
    Ok(Some(job.id.clone()))
}

fn unreadable(error: TreeStoreError) -> FinishError {
    FinishError::Store(match error {
        TreeStoreError::Db(error) => StoreError::Db(error),
        other => StoreError::Invalid(other.to_string()),
    })
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::sync::Mutex;

    use sqlx::SqlitePool;

    use super::super::audit::{AuditReport, SpecLineage};
    use super::super::finish::{
        FinishConfig, FinishDeps, FinishScope, SpecPreparer, TreeLauncher, TreeOutcome,
        TreeRequest, finish_with,
    };
    use super::super::model::{SpecKind, SpecStatus};
    use super::super::store;
    use super::super::verdict::{NotDoneReason, Verdict, VerifyState};
    use crate::tree_job::model::{JOB_TERMINAL_STATE, Manifest};
    use crate::tree_job::store::TreeJob;

    const OLD_TREE: &str = "spec-old";
    const BRANCH: &str = "spec/2026-01-01-brain";

    #[derive(Default)]
    struct Launcher {
        launched: Mutex<Vec<String>>,
        waited: Mutex<Vec<String>>,
    }

    #[async_trait::async_trait]
    impl TreeLauncher for Launcher {
        async fn run_tree(&self, request: &TreeRequest) -> Result<TreeOutcome, String> {
            self.launched.lock().unwrap().push(request.id.clone());
            Ok(TreeOutcome::default())
        }

        async fn wait_tree(&self, tree_id: &str) -> Result<TreeOutcome, String> {
            self.waited.lock().unwrap().push(tree_id.to_owned());
            Ok(TreeOutcome::default())
        }
    }

    /// Not done before any tree, done once one has ended.
    struct Preparer {
        pool: SqlitePool,
    }

    #[async_trait::async_trait]
    impl SpecPreparer for Preparer {
        async fn extract(&self, _spec_id: &str) -> Result<(), String> {
            Err("these specs start extracted".to_owned())
        }

        async fn audit_before_tree(
            &self,
            _spec_id: &str,
            _lineage: &SpecLineage,
        ) -> Result<AuditReport, String> {
            Ok(AuditReport {
                reviewer_run_id: "before".to_owned(),
                verify: VerifyState::Red,
                verdict: Verdict::NotDone(vec![NotDoneReason::VerifyNotGreen]),
                status: SpecStatus::Audited,
            })
        }

        async fn audit(
            &self,
            spec_id: &str,
            _lineage: &SpecLineage,
        ) -> Result<AuditReport, String> {
            store::set_audit_result(&self.pool, spec_id, SpecStatus::Done, None, "sha-1")
                .await
                .map_err(|error| error.to_string())?;
            Ok(AuditReport {
                reviewer_run_id: "after".to_owned(),
                verify: VerifyState::Green,
                verdict: Verdict::Done,
                status: SpecStatus::Done,
            })
        }
    }

    /// An extracted spec, never launched, beside a tree job on its branch left in `tree_state`.
    async fn finish_beside_tree(tree_state: &str) -> (Launcher, Option<String>) {
        let pool = crate::testdb::fresh_pool().await;
        let path = "<state_dir>/specs/2026-01-01-brain.md";
        let spec = store::upsert_by_path(&pool, None, path, "brain", "sha-1")
            .await
            .unwrap();
        store::set_extraction_result(&pool, &spec.id, SpecKind::Spec, SpecStatus::Extracted, None)
            .await
            .unwrap();
        let mut manifest = Manifest::new(OLD_TREE, BRANCH, "Ship it", "/repo", &[]);
        manifest.state = tree_state.to_owned();
        let job = TreeJob {
            id: OLD_TREE.to_owned(),
            root_node_id: "root-1".to_owned(),
            project_id: Some("project-1".to_owned()),
            feature_branch: Some(BRANCH.to_owned()),
            goal: "Ship it".to_owned(),
            state: tree_state.to_owned(),
            manifest,
            contract: None,
            created_at: "2026-01-01T00:00:00+00:00".to_owned(),
            updated_at: "2026-01-01T00:00:00+00:00".to_owned(),
        };
        crate::tree_job::store::save(&pool, &job).await.unwrap();

        let launcher = Launcher::default();
        let preparer = Preparer { pool: pool.clone() };
        let config = FinishConfig {
            max_parallel: 1,
            max_rounds: 2,
            integration_branch: "master".to_owned(),
            project_root: "/repo".to_owned(),
            state_dir: None,
            owned_paths: BTreeMap::from([(spec.id.clone(), vec!["core/src/brain/".to_owned()])]),
            min_free_disk_bytes: 0,
            worktree: std::env::temp_dir(),
        };
        let deps = FinishDeps {
            launcher: &launcher,
            preparer: &preparer,
        };
        finish_with(&pool, &deps, &config, FinishScope::All { project_id: None })
            .await
            .unwrap();
        let stored = store::get_spec(&pool, &spec.id).await.unwrap().unwrap();
        (launcher, stored.tree_id)
    }

    #[tokio::test]
    async fn a_relaunch_with_an_open_tree_opens_nothing() {
        let (launcher, tree_id) = finish_beside_tree("running").await;

        assert!(launcher.launched.lock().unwrap().is_empty());
        assert_eq!(*launcher.waited.lock().unwrap(), [OLD_TREE]);
        assert_eq!(tree_id.as_deref(), Some(OLD_TREE));
    }

    #[tokio::test]
    async fn a_relaunch_after_the_old_tree_finished_opens_one() {
        let (launcher, tree_id) = finish_beside_tree(JOB_TERMINAL_STATE).await;

        let launched = launcher.launched.lock().unwrap().clone();
        assert_eq!(launched.len(), 1);
        assert!(launcher.waited.lock().unwrap().is_empty());
        assert_eq!(tree_id.as_ref(), launched.first());
    }
}
