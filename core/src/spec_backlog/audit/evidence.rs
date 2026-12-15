//! The audit by evidence: each criterion is judged by what the tree's reports cite for it, not by
//! a review of the whole checkout.
//!
//! A criterion that names a test is proved (or refuted) by the gate, never doubted. The reviewer is
//! asked only about the criteria that remain and have a citation that exists in the worktree. A
//! criterion with no citation, or refuted, goes back to the tree as `unmet` while evidence rounds
//! remain, and becomes a doubt for the owner once they are spent. A `decision` criterion is the
//! owner's from the start.

use std::path::Path;

use sqlx::SqlitePool;

use super::{AuditError, SpecLineage, check_fresh, evidence_exists, judge};
use crate::spec_backlog::audit::ReviewerRunner;
use crate::spec_backlog::model::{Criterion, CriterionKind, CriterionStatus, Question, Spec};
use crate::spec_backlog::review::gather_cited;
use crate::spec_backlog::store;
use crate::spec_backlog::test_proof::{GateResult, TestProof, prove};
use crate::spec_backlog::verdict::{ReviewerRun, VerifyState};
use crate::tree_job::landing::FinalGate;
use crate::tree_job::report::{CriterionEvidence, Report};

/// `reviewed_by` of a criterion the gate proved.
pub(super) const GATE_RUN: &str = "gate";
/// `reviewed_by` of a criterion the audit settled without any reviewer.
pub(super) const AUDIT_RUN: &str = "audit";
/// Starts the `evidence` of an `unmet` criterion the tree gave no citation for.
pub const GAP_PREFIX: &str = "evidence-gap: ";
/// Starts the `evidence` of an `unmet` criterion the gate refuted.
pub const REFUTED_PREFIX: &str = "refuted: ";
/// Starts the stored reason of an audit that fell back to the dump review.
pub(super) const LEGACY_PREFIX: &str = "legacy review: ";

/// Whether a stored audit reason (`specs.status_reason`) marks a verdict from the dump review.
pub fn is_legacy_reason(reason: &str) -> bool {
    reason.starts_with(LEGACY_PREFIX)
}

/// What the evidence audit knows besides the spec.
#[derive(Debug, Clone, Copy)]
pub struct EvidenceInput<'a> {
    /// `audit.evidence_rounds`: how often one criterion may go back to the tree.
    pub rounds: u32,
    /// The reports of the spec's tree.
    pub reports: &'a [Report],
    /// The tree's final gate entry with the tests it kept; `None` when it has none.
    pub gate: Option<&'a FinalGate>,
}

/// No report declares an `## Evidence` section: a tree from before the contract.
pub(super) fn is_legacy(input: &EvidenceInput<'_>) -> bool {
    !input.reports.iter().any(|report| report.evidence_declared)
}

/// What the audit settled for one criterion.
pub(super) struct Decision {
    pub ordinal: i64,
    pub status: CriterionStatus,
    pub evidence: Option<String>,
    pub run_id: String,
    /// The criterion goes back to the tree: count one evidence round once the write lands.
    pub spend_round: bool,
}

pub(super) struct Decided {
    pub decisions: Vec<Decision>,
    /// The runs the verdict may take as reviewers.
    pub runs: Vec<ReviewerRun>,
    pub reviewer_run_id: String,
}

fn decision(
    ordinal: i64,
    status: CriterionStatus,
    evidence: Option<String>,
    run: &str,
) -> Decision {
    Decision {
        ordinal,
        status,
        evidence,
        run_id: run.to_owned(),
        spend_round: false,
    }
}

/// A criterion that cannot be accepted: back to the tree while rounds remain, else a doubt.
async fn failing(
    pool: &SqlitePool,
    spec_id: &str,
    ordinal: i64,
    marker: String,
    rounds: u32,
) -> Result<Decision, AuditError> {
    let spent = store::evidence_rounds(pool, spec_id, ordinal).await?;
    if spent < rounds {
        let mut unmet = decision(ordinal, CriterionStatus::Unmet, Some(marker), AUDIT_RUN);
        unmet.spend_round = true;
        return Ok(unmet);
    }
    Ok(decision(ordinal, CriterionStatus::Doubt, None, AUDIT_RUN))
}

fn cited_tests(citations: &[CriterionEvidence], ordinal: i64) -> Vec<String> {
    citations
        .iter()
        .filter(|citation| citation.ordinal == ordinal)
        .flat_map(|citation| citation.tests.iter().cloned())
        .collect()
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn decide(
    pool: &SqlitePool,
    spec: &Spec,
    criteria: &[Criterion],
    worktree: &Path,
    lineage: &SpecLineage,
    reviewer: &dyn ReviewerRunner,
    answers: &[Question],
    verify: VerifyState,
    input: &EvidenceInput<'_>,
) -> Result<Decided, AuditError> {
    let citations: Vec<CriterionEvidence> = input
        .reports
        .iter()
        .flat_map(|report| report.evidence.iter().cloned())
        .collect();
    let gate = if verify == VerifyState::Green {
        GateResult::Green
    } else {
        // Red verify: the tree's final gate entry may still show the named test passing.
        GateResult::Red {
            failed: input
                .gate
                .map(|gate| gate.failed.clone())
                .unwrap_or_default(),
            passed: input
                .gate
                .map(|gate| gate.passed.clone())
                .unwrap_or_default(),
        }
    };
    let mut decisions = Vec::new();
    let mut runs = Vec::new();
    let mut remaining = Vec::new();
    let mut proved = false;
    for criterion in criteria {
        if criterion.kind == CriterionKind::Decision {
            decisions.push(decision(
                criterion.ordinal,
                CriterionStatus::Doubt,
                None,
                AUDIT_RUN,
            ));
            continue;
        }
        let tests = cited_tests(&citations, criterion.ordinal);
        match prove(worktree, criterion, &tests, &gate) {
            Some(TestProof::Proven { evidence }) if evidence_exists(worktree, &evidence) => {
                proved = true;
                decisions.push(decision(
                    criterion.ordinal,
                    CriterionStatus::Met,
                    Some(evidence),
                    GATE_RUN,
                ));
            }
            Some(TestProof::Refuted { reason }) => {
                let marker = format!("{REFUTED_PREFIX}{reason}");
                decisions
                    .push(failing(pool, &spec.id, criterion.ordinal, marker, input.rounds).await?);
            }
            _ => remaining.push(criterion.clone()),
        }
    }
    let uncited = gather_cited(worktree, &remaining, &citations)
        .await
        .uncited();
    let mut reviewable = Vec::new();
    for criterion in remaining {
        if uncited.contains(&criterion.ordinal) {
            let marker = format!("{GAP_PREFIX}no evidence cited for this criterion");
            decisions.push(failing(pool, &spec.id, criterion.ordinal, marker, input.rounds).await?);
        } else {
            reviewable.push(criterion);
        }
    }
    let mut reviewer_run_id = String::new();
    if !reviewable.is_empty() {
        let answer = reviewer
            .review_with_answers(spec, &reviewable, answers)
            .await
            .map_err(AuditError::Reviewer)?;
        check_fresh(lineage, criteria, &answer.run)?;
        for criterion in &reviewable {
            let review = answer
                .reviews
                .iter()
                .find(|review| review.ordinal == criterion.ordinal);
            let (status, evidence) = judge(worktree, review);
            if status == CriterionStatus::Unmet && input.rounds > 0 {
                // A refutation by the reviewer goes back to the tree like the gate's, and spends a round.
                let cited = evidence.as_deref().unwrap_or("no citation");
                let marker = format!("{REFUTED_PREFIX}the reviewer refuted it ({cited})");
                decisions
                    .push(failing(pool, &spec.id, criterion.ordinal, marker, input.rounds).await?);
                continue;
            }
            decisions.push(decision(
                criterion.ordinal,
                status,
                evidence,
                &answer.run.run_id,
            ));
        }
        reviewer_run_id.clone_from(&answer.run.run_id);
        runs.push(answer.run);
    }
    if proved {
        runs.push(ReviewerRun {
            run_id: GATE_RUN.to_owned(),
            lineage_root_id: None,
        });
        if reviewer_run_id.is_empty() {
            GATE_RUN.clone_into(&mut reviewer_run_id);
        }
    }
    decisions.sort_by_key(|decision| decision.ordinal);
    Ok(Decided {
        decisions,
        runs,
        reviewer_run_id,
    })
}

/// The reports of the tree that worked on `spec`, oldest node first. A tree, node or report that
/// cannot be read contributes nothing, so the audit then falls back to the dump review.
pub async fn tree_reports(pool: &SqlitePool, spec: &Spec) -> Vec<Report> {
    let Some(tree_id) = spec.tree_id.as_deref() else {
        return Vec::new();
    };
    let Ok(Some(job)) = crate::tree_job::store::load(pool, tree_id).await else {
        return Vec::new();
    };
    let view = crate::work_nodes::View::Brief;
    let Ok(tree) = crate::work_nodes::tree(pool, &job.root_node_id, view).await else {
        return Vec::new();
    };
    let mut reports = Vec::new();
    for node in &tree.nodes {
        let Ok(node) = crate::work_nodes::get(pool, &node.id).await else {
            continue;
        };
        let Some(path) = node.handoff_path.as_deref() else {
            continue;
        };
        if let Ok(text) = tokio::fs::read_to_string(path).await {
            reports.push(crate::tree_job::report::parse_report(&text));
        }
    }
    reports
}

/// The lines a next tree round's goal carries about criteria the evidence audit sent back.
pub(crate) fn goal_lines(criteria: &[Criterion]) -> Vec<String> {
    let mut lines = Vec::new();
    for criterion in criteria {
        if criterion.status != CriterionStatus::Unmet {
            continue;
        }
        let Some(marker) = criterion.evidence.as_deref() else {
            continue;
        };
        if marker.starts_with(GAP_PREFIX) {
            lines.push(format!(
                "- falta evidência para o critério {}: cite `file:line` e o teste em `## Evidence`",
                criterion.ordinal
            ));
        } else if let Some(reason) = marker.strip_prefix(REFUTED_PREFIX) {
            lines.push(format!(
                "- o critério {} foi refutado: {reason}",
                criterion.ordinal
            ));
        }
    }
    lines
}
