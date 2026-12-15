//! The evidence audit: what the gate proves, what goes back to the tree and what reaches the owner.

use std::sync::atomic::{AtomicUsize, Ordering};

use sqlx::SqlitePool;

use super::evidence::{EvidenceInput, GAP_PREFIX, goal_lines};
use super::{
    AuditReport, CriterionReview, ReviewerAnswer, ReviewerRunner, SpecLineage, VerifyRunner,
    audit_with_mode,
};
use crate::spec_backlog::model::{
    Criterion, CriterionKind, CriterionStatus, NewCriterion, Question, Spec,
};
use crate::spec_backlog::store;
use crate::spec_backlog::verdict::{ReviewerRun, VerifyState};
use crate::tree_job::report::{Report, parse_report};

const SPEC_PATH: &str = "<state_dir>/specs/2026-01-01-alpha.md";
const SHA: &str = "sha-1";
const LIB_RS: &str = "pub fn first() {}\n\n#[test]\nfn some_test() {}\n";

struct Reviewer {
    calls: AtomicUsize,
    rounds: u32,
    reports: Vec<Report>,
    /// `audit.by_evidence: false`: the runner offers no evidence input.
    off: bool,
    /// What the reviewer answers for every criterion.
    answer: CriterionStatus,
}

#[async_trait::async_trait]
impl ReviewerRunner for Reviewer {
    async fn review(&self, _spec: &Spec, criteria: &[Criterion]) -> Result<ReviewerAnswer, String> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        Ok(ReviewerAnswer {
            run: ReviewerRun {
                run_id: "rev-1".to_owned(),
                lineage_root_id: None,
            },
            reviews: criteria
                .iter()
                .map(|criterion| CriterionReview {
                    ordinal: criterion.ordinal,
                    status: self.answer,
                    evidence: Some("src/lib.rs:1".to_owned()),
                })
                .collect(),
        })
    }

    fn evidence(&self) -> Option<EvidenceInput<'_>> {
        if self.off {
            return None;
        }
        Some(EvidenceInput {
            rounds: self.rounds,
            reports: &self.reports,
            gate: None,
        })
    }
}

struct Green;

#[async_trait::async_trait]
impl VerifyRunner for Green {
    async fn verify(&self, _spec: &Spec, _criteria: &[Criterion]) -> VerifyState {
        VerifyState::Green
    }
}

fn report(evidence: Option<&str>) -> Report {
    let mut text = String::from(
        "# Node Handoff\n\nNode ID: n\nRoot ID: r\nStatus: done\nRole: leaf\nOutcome: done\n\n\
         ## Summary\nx\n",
    );
    if let Some(lines) = evidence {
        text.push_str("\n## Evidence\n");
        text.push_str(lines);
    }
    parse_report(&text)
}

fn reviewer(rounds: u32, evidence: Option<&str>) -> Reviewer {
    Reviewer {
        calls: AtomicUsize::new(0),
        rounds,
        reports: vec![report(evidence)],
        off: false,
        answer: CriterionStatus::Met,
    }
}

struct Fixture {
    pool: SqlitePool,
    worktree: tempfile::TempDir,
    id: String,
}

impl Fixture {
    async fn new(kind: CriterionKind, verify_hint: Option<&str>) -> Self {
        let pool = crate::testdb::fresh_pool().await;
        let spec = store::upsert_by_path(&pool, None, SPEC_PATH, "Title", SHA)
            .await
            .unwrap();
        let item = NewCriterion {
            text: "the widget renders".to_owned(),
            kind,
            verify_hint: verify_hint.map(str::to_owned),
            status: CriterionStatus::Open,
        };
        store::replace_criteria(&pool, &spec.id, SHA, &[item])
            .await
            .unwrap();
        sqlx::query("UPDATE specs SET kind = 'spec', status = 'extracted' WHERE id = ?")
            .bind(&spec.id)
            .execute(&pool)
            .await
            .unwrap();
        let worktree = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(worktree.path().join("src")).unwrap();
        std::fs::write(worktree.path().join("src/lib.rs"), LIB_RS).unwrap();
        Self {
            pool,
            worktree,
            id: spec.id,
        }
    }

    async fn run(&self, reviewer: &Reviewer) -> AuditReport {
        let mode = super::AuditMode {
            raise_questions: true,
            declared_implemented: false,
        };
        audit_with_mode(
            &self.pool,
            &self.id,
            self.worktree.path(),
            &SpecLineage::default(),
            reviewer,
            &Green,
            mode,
        )
        .await
        .unwrap()
    }

    async fn criterion(&self) -> Criterion {
        store::list_criteria(&self.pool, &self.id)
            .await
            .unwrap()
            .remove(0)
    }

    async fn questions(&self) -> Vec<Question> {
        store::list_questions(&self.pool, &self.id).await.unwrap()
    }
}

fn test_criterion() -> (CriterionKind, Option<&'static str>) {
    (CriterionKind::Test, Some("cargo test some_test"))
}

#[tokio::test]
async fn named_test_criterion_is_proved_without_the_reviewer() {
    let (kind, hint) = test_criterion();
    let fx = Fixture::new(kind, hint).await;
    let reviewer = reviewer(2, Some("- 1 -> src/lib.rs:1; test: some_test\n"));

    fx.run(&reviewer).await;

    let criterion = fx.criterion().await;
    assert_eq!(criterion.status, CriterionStatus::Met);
    assert_eq!(criterion.reviewer_run_id.as_deref(), Some("gate"));
    assert!(
        criterion
            .evidence
            .as_deref()
            .is_some_and(|evidence| evidence.starts_with("src/lib.rs:")),
        "{criterion:?}"
    );
    assert_eq!(reviewer.calls.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn missing_evidence_goes_back_to_the_tree() {
    let fx = Fixture::new(CriterionKind::Behavior, None).await;
    let reviewer = reviewer(2, Some("- 9 -> src/lib.rs:1\n"));

    fx.run(&reviewer).await;

    let criterion = fx.criterion().await;
    assert_eq!(criterion.status, CriterionStatus::Unmet);
    assert!(
        criterion
            .evidence
            .as_deref()
            .is_some_and(|evidence| evidence.starts_with(GAP_PREFIX)),
        "{criterion:?}"
    );
    assert!(fx.questions().await.is_empty());
    let rounds = store::evidence_rounds(&fx.pool, &fx.id, 1).await.unwrap();
    assert_eq!(rounds, 1);
    assert_eq!(reviewer.calls.load(Ordering::SeqCst), 0);
    let lines = goal_lines(&[criterion]);
    assert!(
        lines
            .iter()
            .any(|line| line.contains("falta evidência para o critério 1")),
        "{lines:?}"
    );
}

#[tokio::test]
async fn exhausted_rounds_reach_the_owner() {
    let fx = Fixture::new(CriterionKind::Behavior, None).await;
    store::increment_evidence_rounds(&fx.pool, &fx.id, 1)
        .await
        .unwrap();
    let reviewer = reviewer(1, Some("- 9 -> src/lib.rs:1\n"));

    fx.run(&reviewer).await;

    assert_eq!(fx.criterion().await.status, CriterionStatus::Doubt);
    assert!(!fx.questions().await.is_empty());
}

#[tokio::test]
async fn cited_evidence_must_exist_in_the_worktree() {
    for cited in ["- 1 -> src/missing.rs:1\n", "- 1 -> src/lib.rs:999\n"] {
        let fx = Fixture::new(CriterionKind::Behavior, None).await;
        let reviewer = reviewer(2, Some(cited));

        fx.run(&reviewer).await;

        let criterion = fx.criterion().await;
        assert_eq!(criterion.status, CriterionStatus::Unmet, "{cited}");
        assert!(
            criterion
                .evidence
                .as_deref()
                .is_some_and(|evidence| evidence.starts_with(GAP_PREFIX)),
            "{criterion:?}"
        );
        assert_eq!(reviewer.calls.load(Ordering::SeqCst), 0, "{cited}");
    }
}

#[tokio::test]
async fn report_without_evidence_uses_the_legacy_review() {
    let fx = Fixture::new(CriterionKind::Behavior, None).await;
    let reviewer = reviewer(2, None);
    // An old tree's report is not refused: only a new root leaf is held to the section.
    let old = report(None);
    assert!(!old.evidence_declared);
    let problems = crate::tree_job::report::report_problems(&old, 200, None, false);
    assert!(
        !problems
            .iter()
            .any(|p| p.to_lowercase().contains("evidence")),
        "an old report must not be refused for Evidence: {problems:?}"
    );

    let first = fx.run(&reviewer).await;

    assert_eq!(first.status, crate::spec_backlog::model::SpecStatus::Done);
    let criterion = fx.criterion().await;
    assert_eq!(reviewer.calls.load(Ordering::SeqCst), 1);
    assert_eq!(criterion.status, CriterionStatus::Met);
    assert_eq!(criterion.reviewer_run_id.as_deref(), Some("rev-1"));
    let spec = store::get_spec(&fx.pool, &fx.id).await.unwrap().unwrap();
    let reason = spec.status_reason.as_deref().unwrap_or_default();
    assert!(super::evidence::is_legacy_reason(reason), "{reason:?}");
}

#[tokio::test]
async fn legacy_mark_survives_a_done_verdict_and_a_reaudit() {
    let fx = Fixture::new(CriterionKind::Behavior, None).await;
    let reviewer = reviewer(2, None);

    let first = fx.run(&reviewer).await;

    // The audit ends `done` and the mark is still stored with the verdict.
    assert_eq!(first.status, crate::spec_backlog::model::SpecStatus::Done);
    let spec = store::get_spec(&fx.pool, &fx.id).await.unwrap().unwrap();
    let reason = spec.status_reason.as_deref().unwrap_or_default();
    assert!(super::evidence::is_legacy_reason(reason), "{reason:?}");
}

#[test]
fn legacy_is_decided_by_the_declaration_not_by_its_content() {
    let input = |reports: &[Report]| {
        super::evidence::is_legacy(&EvidenceInput {
            rounds: 2,
            reports,
            gate: None,
        })
    };
    // An old tree: no report has the section.
    assert!(input(&[report(None), report(None)]));
    // No reports at all is the same as an old tree.
    assert!(input(&[]));
    // `none` is a declaration, so the tree is from after the contract.
    assert!(!input(&[report(Some("none\n"))]));
    // One declaring report is enough, whichever node wrote it.
    assert!(!input(&[
        report(None),
        report(Some("- 1 -> src/lib.rs:1\n"))
    ]));
}

#[tokio::test]
async fn spec_without_criteria_is_not_audited_by_evidence_nor_marked() {
    let fx = Fixture::new(CriterionKind::Behavior, None).await;
    sqlx::query("DELETE FROM spec_criteria WHERE spec_id = ?")
        .bind(&fx.id)
        .execute(&fx.pool)
        .await
        .unwrap();
    let reviewer = reviewer(2, None);
    let mode = super::AuditMode {
        raise_questions: true,
        declared_implemented: false,
    };

    let result = audit_with_mode(
        &fx.pool,
        &fx.id,
        fx.worktree.path(),
        &SpecLineage::default(),
        &reviewer,
        &Green,
        mode,
    )
    .await;

    // Criterion 9 for a spec without criteria: it takes the legacy path, which is no audit at all
    // (`NoCriteria`: no verdict, so nothing to mark legacy and no reviewer spent), and it is never
    // refused: `report_problems` only demands `## Evidence` when the tree has criteria
    // (`close.rs` `evidence_required`).
    assert!(
        matches!(result, Err(super::AuditError::NoCriteria)),
        "{result:?}"
    );
    assert_eq!(reviewer.calls.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn report_with_evidence_is_not_marked_legacy() {
    let fx = Fixture::new(CriterionKind::Behavior, None).await;
    let reviewer = reviewer(2, Some("- 9 -> src/lib.rs:1\n"));

    fx.run(&reviewer).await;

    let spec = store::get_spec(&fx.pool, &fx.id).await.unwrap().unwrap();
    let reason = spec.status_reason.as_deref().unwrap_or_default();
    assert!(!super::evidence::is_legacy_reason(reason), "{reason:?}");
}

#[tokio::test]
async fn zero_rounds_keeps_the_old_doubt_path() {
    let fx = Fixture::new(CriterionKind::Behavior, None).await;
    let reviewer = reviewer(0, Some("- 9 -> src/lib.rs:1\n"));

    fx.run(&reviewer).await;

    assert_eq!(fx.criterion().await.status, CriterionStatus::Doubt);
    assert!(!fx.questions().await.is_empty());
    let rounds = store::evidence_rounds(&fx.pool, &fx.id, 1).await.unwrap();
    assert_eq!(rounds, 0);
}

#[tokio::test]
async fn reviewer_refutation_goes_back_to_the_tree_then_to_the_owner() {
    let fx = Fixture::new(CriterionKind::Behavior, None).await;
    let mut reviewer = reviewer(1, Some("- 1 -> src/lib.rs:1\n"));
    reviewer.answer = CriterionStatus::Unmet;

    fx.run(&reviewer).await;

    let criterion = fx.criterion().await;
    assert_eq!(criterion.status, CriterionStatus::Unmet);
    assert!(
        criterion
            .evidence
            .as_deref()
            .is_some_and(|evidence| evidence.starts_with(super::evidence::REFUTED_PREFIX)),
        "{criterion:?}"
    );
    assert!(fx.questions().await.is_empty());
    assert_eq!(
        store::evidence_rounds(&fx.pool, &fx.id, 1).await.unwrap(),
        1
    );

    // The one round is spent: the same refutation is now the owner's.
    let again = fx.run(&reviewer).await;
    assert_eq!(
        fx.criterion().await.status,
        CriterionStatus::Doubt,
        "{again:?}"
    );
    assert!(!fx.questions().await.is_empty());
}

#[tokio::test]
async fn decision_criterion_goes_straight_to_the_owner() {
    let fx = Fixture::new(CriterionKind::Decision, None).await;
    let reviewer = reviewer(2, Some("- 1 -> src/lib.rs:1\n"));

    fx.run(&reviewer).await;

    assert_eq!(fx.criterion().await.status, CriterionStatus::Doubt);
    assert!(!fx.questions().await.is_empty());
    assert_eq!(reviewer.calls.load(Ordering::SeqCst), 0);
    let rounds = store::evidence_rounds(&fx.pool, &fx.id, 1).await.unwrap();
    assert_eq!(rounds, 0);
}

#[tokio::test]
async fn by_evidence_off_restores_the_dump_review() {
    let fx = Fixture::new(CriterionKind::Behavior, None).await;
    let mut reviewer = reviewer(2, None);
    reviewer.off = true;

    fx.run(&reviewer).await;

    // The old path asks the reviewer about every criterion, cited or not, and does not mark it.
    assert_eq!(reviewer.calls.load(Ordering::SeqCst), 1);
    assert_eq!(fx.criterion().await.status, CriterionStatus::Met);
    let spec = store::get_spec(&fx.pool, &fx.id).await.unwrap().unwrap();
    let reason = spec.status_reason.as_deref().unwrap_or_default();
    assert!(!super::evidence::is_legacy_reason(reason), "{reason:?}");
}

#[tokio::test]
async fn a_citation_outside_the_worktree_counts_as_not_cited() {
    let fx = Fixture::new(CriterionKind::Behavior, None).await;
    let outside = fx
        .worktree
        .path()
        .parent()
        .unwrap()
        .join(format!("evidence-outside-{}.rs", fx.id));
    std::fs::write(&outside, LIB_RS).unwrap();
    let name = outside.file_name().unwrap().to_string_lossy().into_owned();
    let absolute = outside.to_string_lossy().replace('\\', "/");
    for cited in [
        format!("- 1 -> ../{name}:1\n"),
        format!("- 1 -> {absolute}:1\n"),
    ] {
        let reviewer = reviewer(2, Some(&cited));

        fx.run(&reviewer).await;

        let criterion = fx.criterion().await;
        assert_eq!(criterion.status, CriterionStatus::Unmet, "{cited}");
        assert!(
            criterion
                .evidence
                .as_deref()
                .is_some_and(|evidence| evidence.starts_with(GAP_PREFIX)),
            "{criterion:?}"
        );
        assert_eq!(reviewer.calls.load(Ordering::SeqCst), 0, "{cited}");
    }
    std::fs::remove_file(&outside).ok();
}

#[tokio::test]
async fn the_evidence_reviewer_must_still_be_outside_the_lineage() {
    let fx = Fixture::new(CriterionKind::Behavior, None).await;
    let reviewer = reviewer(2, Some("- 1 -> src/lib.rs:1\n"));
    let lineage = SpecLineage {
        run_ids: vec!["rev-1".to_owned()],
        lineage_roots: Vec::new(),
    };
    let mode = super::AuditMode {
        raise_questions: true,
        declared_implemented: false,
    };

    let result = audit_with_mode(
        &fx.pool,
        &fx.id,
        fx.worktree.path(),
        &lineage,
        &reviewer,
        &Green,
        mode,
    )
    .await;

    assert!(
        matches!(result, Err(super::AuditError::ReviewerNotNew { .. })),
        "{result:?}"
    );
    assert_eq!(fx.criterion().await.status, CriterionStatus::Open);
}
