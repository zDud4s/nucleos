//! Whether a post-merge gate unit was killed by the stall watch, read from its stored tail.

use crate::verify::runs::STATUS_FAILED;

/// Whether a unit's stored tail says the stall watch killed it. The verify executor writes
/// `stalled: <reason>` at both ends of the tail and the row keeps the last characters, so the last
/// non-empty line is the one to read. A gate-anomaly stop for pace alone (`gate stopped: N% of
/// normal speed (...)`, no test failed) counts too: under a saturated broker every gate crawls, so
/// a slow run measured the machine, not the code. A stop for failures (`... tests failed`, or a
/// `first failure`) is a real red.
pub(super) fn was_stalled(tail: Option<&str>) -> bool {
    tail.and_then(|t| t.lines().rev().find(|l| !l.trim().is_empty()))
        .is_some_and(|line| line.starts_with("stalled: ") || pace_only_stop(line))
}

fn pace_only_stop(line: &str) -> bool {
    line.starts_with("gate stopped: ")
        && line.contains("% of normal speed")
        && !line.contains("tests failed")
        && !line.contains("first failure")
}

/// At least one tail, and every one says the stall watch killed its unit: the gate measured
/// nothing about the code.
pub(super) fn all_stalled<'a>(tails: impl IntoIterator<Item = Option<&'a str>>) -> bool {
    let mut any = false;
    tails.into_iter().all(|t| {
        any = true;
        was_stalled(t)
    }) && any
}

/// The status a recheck or bisect probe records for a finished ticket: its verdict, except that a
/// `failed` where every failed unit was killed by the stall watch becomes `""` (no verdict). Such a
/// failure measured nothing about the code, so it must not confirm a red or blame a commit.
pub(super) fn judged_status<'a>(
    verdict: Option<&'a str>,
    units: &'a [crate::verify::plan::UnitReport],
) -> &'a str {
    let status = verdict.unwrap_or("");
    if status == STATUS_FAILED
        && all_stalled(
            units
                .iter()
                .filter(|u| u.status == STATUS_FAILED)
                .map(|u| u.output_tail.as_deref()),
        )
    {
        return "";
    }
    status
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::verify::plan::UnitReport;

    fn unit(status: &str, tail: Option<&str>) -> UnitReport {
        UnitReport {
            group: None,
            argv: Vec::new(),
            why: String::new(),
            status: status.to_owned(),
            duration_ms: None,
            exit_code: None,
            output_tail: tail.map(str::to_owned),
            skipped_reason: None,
            run_id: None,
            cached_from: None,
            already_failing: None,
            failed_tests: None,
            failed_files: Vec::new(),
            inherited: None,
            pending: None,
            not_inherited: None,
        }
    }

    #[test]
    fn a_stall_only_failure_is_judged_as_no_verdict() {
        let stalled = "stalled: no output for 10 min";
        let only = [unit("failed", Some(stalled)), unit("passed", None)];
        assert_eq!(judged_status(Some("failed"), &only), "");
        // A real failure beside a stalled one stays failed.
        let mixed = [
            unit("failed", Some(stalled)),
            unit("failed", Some("FAIL x")),
        ];
        assert_eq!(judged_status(Some("failed"), &mixed), "failed");
        // No failed unit to read: keep the verdict.
        assert_eq!(judged_status(Some("failed"), &[]), "failed");
        assert_eq!(judged_status(Some("passed"), &only), "passed");
        assert_eq!(judged_status(None, &only), "");
    }

    #[test]
    fn a_stalled_recheck_or_probe_is_inconclusive_not_red() {
        use crate::verify::bisect::Probe;
        use crate::verify::flaky::{Rerun, rerun_verdict};
        use crate::verify::runs::STATUS_PASSED;
        let units = [unit("failed", Some("stalled: ran past the hard ceiling"))];
        let status = judged_status(Some("failed"), &units);
        assert_eq!(rerun_verdict(status), Rerun::Inconclusive);
        let probe = match status {
            STATUS_PASSED => Probe::Green,
            STATUS_FAILED => Probe::Red,
            _ => Probe::Inconclusive,
        };
        assert_eq!(probe, Probe::Inconclusive);
    }

    #[test]
    fn was_stalled_reads_the_last_line_only() {
        let stalled = "stalled: ran past the hard ceiling of 60 min\nx\n\
                       stalled: ran past the hard ceiling of 60 min\n";
        assert!(was_stalled(Some(stalled)));
        assert!(!was_stalled(None));
        assert!(!all_stalled(std::iter::empty()));
        assert!(all_stalled([Some(stalled), Some(stalled)]));
        assert!(!all_stalled([Some(stalled), Some("timeout")]));
        assert!(!was_stalled(Some("")));
        assert!(!was_stalled(Some("timeout")));
        assert!(!was_stalled(Some("gate stopped: ratio")));
        let pace = "gate stopped: 33% of normal speed (239 against 734 tests/min, 589 tests done)";
        assert!(was_stalled(Some(&format!("{pace}\nPASS a\n{pace}"))));
        assert!(!was_stalled(Some(
            "gate stopped: 40% of 600 tests failed, 30% of normal speed"
        )));
        assert!(!was_stalled(Some(
            "gate stopped: 30% of normal speed (1 against 3 tests/min, 600 tests done); \
             first failure: a::b"
        )));
        assert!(!was_stalled(Some(
            "stalled: no output\nFAIL some::test\nerror: test run failed"
        )));
    }
}
