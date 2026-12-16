//! A tree that waits on somebody (an open decision, a land at its cap) may be waiting for nothing:
//! master can already satisfy its spec. Before `finish` waits on such a tree it audits the spec
//! once more, and a clean audit closes the tree as superseded.

use sqlx::SqlitePool;

use super::finish::{SpecPreparer, TreeLauncher, lineage_for};
use super::model::{Spec, SpecStatus};
use super::verdict::Verdict;

const SUPERSEDED_REASON: &str = "master already meets the criteria of the spec";

/// What the re-audit decided about the tree `finish` was about to wait on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Reaudit {
    /// The tree was closed as superseded: the spec is done, there is nothing to wait for.
    Superseded,
    /// Wait on the tree as before: it is not stuck, or the audit did not clear the spec.
    Continue,
}

/// Audits `spec` again, on the integration branch, when its tree `tree_id` is stuck. Unlike the
/// audit before a first tree it has no "same content as last time" shortcut: the tree is stuck
/// because master moved. Anything but a clean `Done` (an audit that errs, a failed supersede)
/// leaves the tree to be waited on.
pub(super) async fn reaudit_if_stuck(
    pool: &SqlitePool,
    launcher: &dyn TreeLauncher,
    preparer: &dyn SpecPreparer,
    spec: &Spec,
    tree_id: &str,
) -> Reaudit {
    if !launcher.tree_stuck(tree_id).await {
        return Reaudit::Continue;
    }
    let Ok(lineage) = lineage_for(pool, &spec.id, &[]).await else {
        return Reaudit::Continue;
    };
    let audited = preparer.audit_before_tree(&spec.id, &lineage).await;
    if audited.is_ok() {
        super::gate::audited(pool, &spec.id).await;
    }
    match audited {
        Ok(report) if report.status == SpecStatus::Done && report.verdict == Verdict::Done => {}
        Ok(_) => return Reaudit::Continue,
        Err(reason) => {
            tracing::warn!(spec = %spec.id, %tree_id, %reason, "re-audit of a stuck tree failed");
            return Reaudit::Continue;
        }
    }
    if let Err(reason) = launcher.supersede_tree(tree_id, SUPERSEDED_REASON).await {
        tracing::warn!(spec = %spec.id, %tree_id, %reason, "a stuck tree could not be superseded");
        return Reaudit::Continue;
    }
    let summary = format!(
        "tree {tree_id} was stuck and master already meets spec {}: closed as superseded",
        spec.path
    );
    let _ = crate::feed::append(pool, None, "spec_tree_superseded", &summary, None, None).await;
    Reaudit::Superseded
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::super::audit::{AuditReport, SpecLineage};
    use super::super::finish::TreeOutcome;
    use super::super::store;
    use super::super::verdict::{NotDoneReason, VerifyState};
    use super::*;

    struct Launcher {
        stuck: bool,
        superseded: Mutex<Vec<String>>,
    }

    impl Launcher {
        fn new(stuck: bool) -> Self {
            Self {
                stuck,
                superseded: Mutex::new(Vec::new()),
            }
        }
    }

    #[async_trait::async_trait]
    impl TreeLauncher for Launcher {
        async fn run_tree(
            &self,
            _request: &super::super::finish::TreeRequest,
        ) -> Result<TreeOutcome, String> {
            Err("not used".to_owned())
        }

        async fn tree_stuck(&self, _tree_id: &str) -> bool {
            self.stuck
        }

        async fn supersede_tree(&self, tree_id: &str, _reason: &str) -> Result<(), String> {
            self.superseded.lock().unwrap().push(tree_id.to_owned());
            Ok(())
        }
    }

    struct Preparer {
        answer: Mutex<Option<Result<AuditReport, String>>>,
        audits: AtomicUsize,
    }

    impl Preparer {
        fn answering(answer: Result<AuditReport, String>) -> Self {
            Self {
                answer: Mutex::new(Some(answer)),
                audits: AtomicUsize::new(0),
            }
        }
    }

    #[async_trait::async_trait]
    impl SpecPreparer for Preparer {
        async fn extract(&self, _spec_id: &str) -> Result<(), String> {
            Ok(())
        }

        async fn audit(&self, _id: &str, _lineage: &SpecLineage) -> Result<AuditReport, String> {
            Err("the stuck audit goes through audit_before_tree".to_owned())
        }

        async fn audit_before_tree(
            &self,
            _id: &str,
            _lineage: &SpecLineage,
        ) -> Result<AuditReport, String> {
            self.audits.fetch_add(1, Ordering::SeqCst);
            self.answer
                .lock()
                .unwrap()
                .take()
                .unwrap_or_else(|| Err("answered once".to_owned()))
        }
    }

    fn done() -> Result<AuditReport, String> {
        Ok(AuditReport {
            reviewer_run_id: "reviewer-1".to_owned(),
            verify: VerifyState::Green,
            verdict: Verdict::Done,
            status: SpecStatus::Done,
        })
    }

    fn not_done() -> Result<AuditReport, String> {
        Ok(AuditReport {
            reviewer_run_id: "reviewer-1".to_owned(),
            verify: VerifyState::Red,
            verdict: Verdict::NotDone(vec![NotDoneReason::VerifyNotGreen]),
            status: SpecStatus::Audited,
        })
    }

    async fn seeded() -> (SqlitePool, Spec) {
        let pool = crate::testdb::fresh_pool().await;
        let spec = store::upsert_by_path(&pool, None, "docs/specs/a.md", "A", "sha-1")
            .await
            .unwrap();
        (pool, spec)
    }

    #[tokio::test]
    async fn a_stuck_tree_whose_spec_is_done_on_master_is_superseded() {
        let (pool, spec) = seeded().await;
        let launcher = Launcher::new(true);
        let preparer = Preparer::answering(done());

        let outcome = reaudit_if_stuck(&pool, &launcher, &preparer, &spec, "tree-1").await;

        assert_eq!(outcome, Reaudit::Superseded);
        assert_eq!(*launcher.superseded.lock().unwrap(), vec!["tree-1"]);
    }

    #[tokio::test]
    async fn a_stuck_tree_with_an_unmet_spec_is_waited_on() {
        let (pool, spec) = seeded().await;
        let launcher = Launcher::new(true);
        let preparer = Preparer::answering(not_done());

        let outcome = reaudit_if_stuck(&pool, &launcher, &preparer, &spec, "tree-1").await;

        assert_eq!(outcome, Reaudit::Continue);
        assert!(launcher.superseded.lock().unwrap().is_empty());
        assert_eq!(preparer.audits.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn an_audit_error_changes_nothing() {
        let (pool, spec) = seeded().await;
        let launcher = Launcher::new(true);
        let preparer = Preparer::answering(Err("no reviewer".to_owned()));

        let outcome = reaudit_if_stuck(&pool, &launcher, &preparer, &spec, "tree-1").await;

        assert_eq!(outcome, Reaudit::Continue);
        assert!(launcher.superseded.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_tree_that_is_not_stuck_is_not_audited() {
        let (pool, spec) = seeded().await;
        let launcher = Launcher::new(false);
        let preparer = Preparer::answering(done());

        let outcome = reaudit_if_stuck(&pool, &launcher, &preparer, &spec, "tree-1").await;

        assert_eq!(outcome, Reaudit::Continue);
        assert_eq!(preparer.audits.load(Ordering::SeqCst), 0);
        assert!(launcher.superseded.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn the_audit_runs_even_when_the_sha_is_unchanged() {
        let (pool, spec) = seeded().await;
        // The spec was already audited at its current content: the first-tree shortcut would skip.
        store::set_audit_result(&pool, &spec.id, SpecStatus::Audited, None, "sha-1")
            .await
            .unwrap();
        let spec = store::get_spec(&pool, &spec.id).await.unwrap().unwrap();
        assert_eq!(spec.last_audited_sha.as_deref(), Some("sha-1"));
        let launcher = Launcher::new(true);
        let preparer = Preparer::answering(done());

        let outcome = reaudit_if_stuck(&pool, &launcher, &preparer, &spec, "tree-1").await;

        assert_eq!(outcome, Reaudit::Superseded);
        assert_eq!(preparer.audits.load(Ordering::SeqCst), 1);
    }

    /// A preparer wired as the daemon's: its audit goes through the `(content_sha, branch_sha)` memo.
    struct MemoPreparer {
        pool: SqlitePool,
        reviews: AtomicUsize,
    }

    #[async_trait::async_trait]
    impl super::super::audit::ReviewerRunner for MemoPreparer {
        async fn review(
            &self,
            _spec: &Spec,
            _criteria: &[super::super::model::Criterion],
        ) -> Result<super::super::audit::ReviewerAnswer, String> {
            let call = self.reviews.fetch_add(1, Ordering::SeqCst) + 1;
            Ok(super::super::audit::ReviewerAnswer {
                run: super::super::verdict::ReviewerRun {
                    run_id: format!("review-{call}"),
                    lineage_root_id: None,
                },
                reviews: Vec::new(),
            })
        }
    }

    #[async_trait::async_trait]
    impl super::super::audit::VerifyRunner for MemoPreparer {
        async fn verify(
            &self,
            _spec: &Spec,
            _criteria: &[super::super::model::Criterion],
        ) -> VerifyState {
            VerifyState::Red
        }
    }

    #[async_trait::async_trait]
    impl SpecPreparer for MemoPreparer {
        async fn extract(&self, _spec_id: &str) -> Result<(), String> {
            Ok(())
        }

        async fn audit(&self, _id: &str, _lineage: &SpecLineage) -> Result<AuditReport, String> {
            Err("not used".to_owned())
        }

        async fn audit_before_tree(
            &self,
            id: &str,
            lineage: &SpecLineage,
        ) -> Result<AuditReport, String> {
            let spec = store::get_spec(&self.pool, id)
                .await
                .map_err(|e| e.to_string())?
                .ok_or("no spec")?;
            let key = super::super::audit_memo::AuditKey {
                spec: &spec,
                branch_sha: Some("head-1"),
            };
            let mode = super::super::audit::AuditMode {
                raise_questions: false,
                declared_implemented: false,
            };
            let worktree = tempfile::tempdir().map_err(|e| e.to_string())?;
            super::super::audit_memo::audit_once(
                &self.pool,
                key,
                worktree.path(),
                lineage,
                self,
                self,
                mode,
            )
            .await
            .map_err(|e| format!("{e:?}"))
        }
    }

    #[tokio::test]
    async fn a_repeated_spec_and_branch_pair_opens_no_second_reviewer() {
        let (pool, spec) = seeded().await;
        let item = super::super::model::NewCriterion {
            text: "the widget renders".to_owned(),
            kind: super::super::model::CriterionKind::Behavior,
            verify_hint: None,
            status: super::super::model::CriterionStatus::Open,
        };
        store::replace_criteria(&pool, &spec.id, &spec.content_sha, &[item])
            .await
            .unwrap();
        let launcher = Launcher::new(true);
        let preparer = MemoPreparer {
            pool: pool.clone(),
            reviews: AtomicUsize::new(0),
        };

        let first = reaudit_if_stuck(&pool, &launcher, &preparer, &spec, "tree-1").await;
        let second = reaudit_if_stuck(&pool, &launcher, &preparer, &spec, "tree-1").await;

        assert_eq!((first, second), (Reaudit::Continue, Reaudit::Continue));
        assert_eq!(preparer.reviews.load(Ordering::SeqCst), 1);
    }
}
