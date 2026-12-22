//! An audit runs once per (spec content sha, branch sha): the store's audit record of that pair is
//! returned as it stands, with no verify and no reviewer. A held audit (verify `Unknown`) is no
//! verdict and is never recorded.

use std::path::Path;

use sqlx::SqlitePool;

use super::audit::{
    self, AuditError, AuditMode, AuditReport, ReviewerRunner, SpecLineage, VerifyRunner,
};
use super::model::{CriterionStatus, Spec, SpecStatus};
use super::store::{self, AuditRecord};
use super::verdict::{Verdict, VerifyState};

/// A copy of `audit.rs`'s private prefix of the same name. `same_spec_and_branch_sha_audits_once`
/// fails if the two differ: a replay would then ask each doubt a second time.
const DOUBT_QUESTION_PREFIX: &str = "Owner decision needed for criterion: ";

/// A copy of `audit/evidence.rs`'s `LEGACY_PREFIX`: the marker of an audit that fell back to the
/// legacy review. The record does not hold it, so a replay reads it off the spec's own reason.
const LEGACY_PREFIX: &str = "legacy review: ";

/// What an audit judges. `branch_sha` is `None` when there is nothing to key on (no implementation
/// to read, or git cannot say): the audit then always runs and records nothing.
pub(super) struct AuditKey<'a> {
    pub(super) spec: &'a Spec,
    pub(super) branch_sha: Option<&'a str>,
}

/// `audit::audit_with_mode`, unless the store already holds the verdict for `key`.
pub(super) async fn audit_once(
    pool: &SqlitePool,
    key: AuditKey<'_>,
    worktree: &Path,
    lineage: &SpecLineage,
    reviewer: &dyn ReviewerRunner,
    verify: &dyn VerifyRunner,
    mode: AuditMode,
) -> Result<AuditReport, AuditError> {
    let spec = key.spec;
    if let Some(branch_sha) = key.branch_sha
        && let Some(report) =
            store::load_audit_record(pool, &spec.id, &spec.content_sha, branch_sha)
                .await?
                .and_then(report_of)
    {
        tracing::info!(spec = %spec.id, %branch_sha, "the spec and its branch did not move since the last audit; not run again");
        replay(pool, spec, &report, mode.raise_questions).await?;
        return Ok(report);
    }
    let report =
        audit::audit_with_mode(pool, &spec.id, worktree, lineage, reviewer, verify, mode).await?;
    if let Some(branch_sha) = key.branch_sha
        && let Some(record) = record_of(spec, branch_sha, &report)
        && let Err(error) = store::save_audit_record(pool, &record).await
    {
        // The audit itself stands; losing the record only costs one repeated audit.
        tracing::warn!(spec = %spec.id, %error, "the audit could not be recorded");
    }
    Ok(report)
}

/// Puts the spec back where the recorded audit left it, and after a tree asks the doubts that a
/// before-tree audit did not raise.
async fn replay(
    pool: &SqlitePool,
    spec: &Spec,
    report: &AuditReport,
    raise_questions: bool,
) -> Result<(), AuditError> {
    if raise_questions {
        let doubts: Vec<String> = store::list_criteria(pool, &spec.id)
            .await?
            .iter()
            .filter(|criterion| criterion.status == CriterionStatus::Doubt)
            .map(|criterion| format!("{DOUBT_QUESTION_PREFIX}{}", criterion.text))
            .collect();
        store::settle_questions(pool, &spec.id, DOUBT_QUESTION_PREFIX, &doubts).await?;
    }
    // The audit being replayed left its reason on the spec; if that carried the legacy marker, keep it.
    let legacy = store::get_spec(pool, &spec.id)
        .await?
        .and_then(|current| current.status_reason)
        .is_some_and(|reason| reason.starts_with(LEGACY_PREFIX));
    let marker = if legacy { LEGACY_PREFIX } else { "" };
    let reason = (legacy || report.status != SpecStatus::Done)
        .then(|| format!("{marker}{:?}", report.verdict));
    store::set_audit_result(
        pool,
        &spec.id,
        report.status,
        reason.as_deref(),
        &spec.content_sha,
    )
    .await?;
    Ok(())
}

/// The record of `report`, or `None` for a held audit, which measured nothing.
fn record_of(spec: &Spec, branch_sha: &str, report: &AuditReport) -> Option<AuditRecord> {
    let verify = match report.verify {
        VerifyState::Green => "green",
        VerifyState::Red => "red",
        VerifyState::Unknown | VerifyState::Queued => return None,
    };
    Some(AuditRecord {
        spec_id: spec.id.clone(),
        content_sha: spec.content_sha.clone(),
        branch_sha: branch_sha.to_owned(),
        reviewer_run_id: report.reviewer_run_id.clone(),
        verify: verify.to_owned(),
        verdict: serde_json::to_string(&report.verdict).ok()?,
        status: report.status.as_str().to_owned(),
    })
}

/// The report a record holds; one that cannot be read counts as no record.
fn report_of(record: AuditRecord) -> Option<AuditReport> {
    let verify = match record.verify.as_str() {
        "green" => VerifyState::Green,
        "red" => VerifyState::Red,
        _ => return None,
    };
    Some(AuditReport {
        reviewer_run_id: record.reviewer_run_id,
        verify,
        verdict: serde_json::from_str::<Verdict>(&record.verdict).ok()?,
        status: SpecStatus::parse(&record.status)?,
    })
}
