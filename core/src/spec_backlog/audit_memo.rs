//! What the audit after a tree last judged, per spec, so the independent reviewer runs once per
//! (spec content sha, branch HEAD sha) and not once per tree round.
//!
//! In memory only: the store has no column for a head sha, and a daemon restart costs one repeated
//! audit, nothing else. Criteria, statuses and questions the first audit wrote stay in the store;
//! this only lets the next call return the same report instead of running the reviewer again.

use std::collections::HashMap;
use std::sync::{LazyLock, Mutex};

use super::audit::AuditReport;
use super::verdict::VerifyState;

#[derive(Debug)]
struct Entry {
    content_sha: String,
    head: String,
    report: AuditReport,
}

#[derive(Debug, Default)]
pub(super) struct AuditMemo {
    by_spec: HashMap<String, Entry>,
}

impl AuditMemo {
    /// The report of the last audit of `spec_id` if it judged this very spec content on this very
    /// branch head.
    pub(super) fn recall(
        &self,
        spec_id: &str,
        content_sha: &str,
        head: &str,
    ) -> Option<AuditReport> {
        self.by_spec
            .get(spec_id)
            .filter(|entry| entry.content_sha == content_sha && entry.head == head)
            .map(|entry| entry.report.clone())
    }

    /// Keeps `report` for the next call with the same shas. A report whose verify measured nothing
    /// is not kept: it is no verdict, and the audit has to run again once verify can measure.
    pub(super) fn remember(
        &mut self,
        spec_id: &str,
        content_sha: &str,
        head: &str,
        report: &AuditReport,
    ) {
        if report.verify == VerifyState::Unknown {
            self.by_spec.remove(spec_id);
            return;
        }
        self.by_spec.insert(
            spec_id.to_owned(),
            Entry {
                content_sha: content_sha.to_owned(),
                head: head.to_owned(),
                report: report.clone(),
            },
        );
    }
}

static MEMO: LazyLock<Mutex<AuditMemo>> = LazyLock::new(Mutex::default);

pub(super) fn recall(spec_id: &str, content_sha: &str, head: &str) -> Option<AuditReport> {
    MEMO.lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .recall(spec_id, content_sha, head)
}

pub(super) fn remember(spec_id: &str, content_sha: &str, head: &str, report: &AuditReport) {
    MEMO.lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .remember(spec_id, content_sha, head, report);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::spec_backlog::model::SpecStatus;
    use crate::spec_backlog::verdict::{NotDoneReason, Verdict};

    fn report(verify: VerifyState) -> AuditReport {
        AuditReport {
            reviewer_run_id: "review-1".to_owned(),
            verify,
            verdict: Verdict::NotDone(vec![NotDoneReason::VerifyNotGreen]),
            status: SpecStatus::Audited,
        }
    }

    #[test]
    fn recalls_only_for_the_same_content_and_head() {
        let mut memo = AuditMemo::default();
        memo.remember("s-1", "content-1", "head-1", &report(VerifyState::Red));

        assert_eq!(
            memo.recall("s-1", "content-1", "head-1"),
            Some(report(VerifyState::Red))
        );
        assert_eq!(memo.recall("s-1", "content-1", "head-2"), None, "new head");
        assert_eq!(memo.recall("s-1", "content-2", "head-1"), None, "new spec");
        assert_eq!(
            memo.recall("s-2", "content-1", "head-1"),
            None,
            "other spec"
        );
    }

    #[test]
    fn a_new_audit_replaces_the_remembered_one() {
        let mut memo = AuditMemo::default();
        memo.remember("s-1", "content-1", "head-1", &report(VerifyState::Red));
        memo.remember("s-1", "content-1", "head-2", &report(VerifyState::Green));

        assert_eq!(memo.recall("s-1", "content-1", "head-1"), None);
        assert_eq!(
            memo.recall("s-1", "content-1", "head-2"),
            Some(report(VerifyState::Green))
        );
    }

    #[test]
    fn a_report_that_measured_nothing_is_not_remembered() {
        let mut memo = AuditMemo::default();
        memo.remember("s-1", "content-1", "head-1", &report(VerifyState::Red));
        memo.remember("s-1", "content-1", "head-1", &report(VerifyState::Unknown));

        assert_eq!(memo.recall("s-1", "content-1", "head-1"), None);
    }
}
