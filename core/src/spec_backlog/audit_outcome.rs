//! What an audit report says about the next step of a finish: whether it measured nothing, why it
//! goes to the owner, and whether doubt alone keeps the spec from done.

use super::audit::AuditReport;
use super::model::CriterionStatus;
use super::verdict::{NotDoneReason, Verdict, VerifyState};

/// An inconclusive audit whose verify measured nothing: a retry, not an owner matter.
pub(super) fn unmeasured_inconclusive(report: &AuditReport) -> bool {
    report.verify == VerifyState::Unknown && matches!(report.verdict, Verdict::Inconclusive(_))
}

/// The `needs_owner` reason of a spec whose audit is inconclusive.
pub(super) fn inconclusive_reason(report: &AuditReport) -> String {
    format!(
        "the audit is inconclusive ({:?}): every unsettled criterion is in doubt, so no tree is \
         opened; the owner decides whether the spec is done",
        report.verdict
    )
}

/// How many criteria are in doubt when doubt is all that keeps the spec from done.
///
/// Another tree cannot settle a doubt, so a round is only worth paying for when a criterion is
/// unmet (or still unreviewed) or verify is red. `None` means another round is warranted.
pub(super) fn only_doubts_left(report: &AuditReport) -> Option<usize> {
    if report.verify == VerifyState::Red {
        return None;
    }
    let Verdict::NotDone(reasons) = &report.verdict else {
        return None;
    };
    let mut doubts = 0;
    for reason in reasons {
        match reason {
            NotDoneReason::VerifyNotGreen => {}
            NotDoneReason::Unresolved {
                status: CriterionStatus::Doubt,
                ..
            } => doubts += 1,
            _ => return None,
        }
    }
    (doubts > 0).then_some(doubts)
}
