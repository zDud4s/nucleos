//! Whether a recheck or bisect probe re-ran what the gate that went red had failed. A pass that
//! skipped a failed target says nothing about it, so it must not clear the red.

use crate::verify::plan::UnitReport;
use crate::verify::postgate::RedPhase;
use crate::verify::runs::{STATUS_FAILED, STATUS_PASSED, STATUS_SKIPPED_CACHED};

/// The status to settle a check or probe with. `status` stands unless it is a pass that left a
/// `recorded` failed command uncovered: a recheck then keeps the red (`failed`), and a probe could
/// not tell (empty).
pub(super) fn judge<'a>(
    phase: RedPhase,
    status: &'a str,
    recorded: &[Vec<String>],
    units: &[UnitReport],
) -> &'a str {
    if status != STATUS_PASSED || covered(phase, recorded, units) {
        return status;
    }
    match phase {
        RedPhase::FlakeCheck => STATUS_FAILED,
        RedPhase::Bisect => "",
    }
}

/// Every recorded failed command was run again, and passed, by some unit. Nothing recorded (a red
/// older than the record) counts as covered.
pub(super) fn covered(phase: RedPhase, recorded: &[Vec<String>], units: &[UnitReport]) -> bool {
    // A cached pass is not a re-run, so it cannot call a red a flake; to a probe it is a result
    // for the same inputs.
    let ran = |unit: &&UnitReport| {
        unit.status == STATUS_PASSED
            || (matches!(phase, RedPhase::Bisect) && unit.status == STATUS_SKIPPED_CACHED)
    };
    recorded.iter().all(|failed| {
        units
            .iter()
            .filter(ran)
            .any(|unit| covers(failed, &unit.argv))
    })
}

/// `ran` is the `failed` command, or the same one gating a superset of its `--only` targets (or
/// all of them, with no `--only`).
fn covers(failed: &[String], ran: &[String]) -> bool {
    let (failed_rest, failed_only) = split_only(failed);
    let (ran_rest, ran_only) = split_only(ran);
    failed_rest == ran_rest
        && match (failed_only, ran_only) {
            (_, None) => true,
            (Some(failed), Some(ran)) => failed.iter().all(|target| ran.contains(target)),
            (None, Some(_)) => false,
        }
}

/// The command without its `--only` flag, and the targets the flag named.
fn split_only(argv: &[String]) -> (Vec<&str>, Option<Vec<&str>>) {
    let mut rest = Vec::new();
    let mut only = None;
    let mut args = argv.iter().map(String::as_str);
    while let Some(arg) = args.next() {
        let list = match arg.strip_prefix("--only=") {
            Some(list) => Some(list),
            None if arg == "--only" => Some(args.next().unwrap_or("")),
            None => None,
        };
        match list {
            Some(list) => only = Some(list.split(',').filter(|t| !t.is_empty()).collect()),
            None => rest.push(arg),
        }
    }
    (rest, only)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::verify::flaky::{self as verify_flaky, Rerun};

    const BROKER_RED: &str = "bash scripts/gate-diff.sh --provision --only core,sidecars,shell,hooks,broker scripts/gates.sh";

    fn argv(command: &str) -> Vec<String> {
        command.split(' ').map(str::to_owned).collect()
    }

    fn unit(command: &str, status: &str) -> UnitReport {
        UnitReport {
            group: None,
            argv: argv(command),
            why: "gate_command".into(),
            status: status.into(),
            duration_ms: None,
            exit_code: None,
            output_tail: None,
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
    fn a_recheck_that_skips_the_failed_target_is_not_a_flake() {
        for command in [
            "bash scripts/gate-diff.sh --only core scripts/gates.sh",
            "bash scripts/gate-diff.sh --provision --only core scripts/gates.sh",
        ] {
            let units = [unit(command, STATUS_PASSED)];
            let status = judge(
                RedPhase::FlakeCheck,
                STATUS_PASSED,
                &[argv(BROKER_RED)],
                &units,
            );
            assert_eq!(verify_flaky::rerun_verdict(status), Rerun::Red, "{command}");
        }
    }

    #[test]
    fn a_recheck_that_reruns_the_failed_target_and_passes_is_a_flake() {
        for command in [
            BROKER_RED,
            "bash scripts/gate-diff.sh --provision --only=core,sidecars,shell,tauri,hooks,broker scripts/gates.sh",
            "bash scripts/gate-diff.sh --provision scripts/gates.sh",
        ] {
            let units = [unit(command, STATUS_PASSED)];
            let status = judge(
                RedPhase::FlakeCheck,
                STATUS_PASSED,
                &[argv(BROKER_RED)],
                &units,
            );
            assert_eq!(
                verify_flaky::rerun_verdict(status),
                Rerun::Flaky,
                "{command}"
            );
        }
    }

    #[test]
    fn a_probe_that_skips_the_failed_target_could_not_tell() {
        let units = [unit(
            "bash scripts/gate-diff.sh --provision --only core scripts/gates.sh",
            STATUS_PASSED,
        )];
        let recorded = [argv(BROKER_RED)];
        assert_eq!(
            judge(RedPhase::Bisect, STATUS_PASSED, &recorded, &units),
            ""
        );
        // A failure needs no coverage to count.
        assert_eq!(
            judge(RedPhase::Bisect, STATUS_FAILED, &recorded, &units),
            STATUS_FAILED
        );
    }

    #[test]
    fn every_failed_command_has_to_be_covered() {
        let recorded = [argv("make a"), argv("make b")];
        let one = [unit("make a", STATUS_PASSED)];
        let both = [unit("make a", STATUS_PASSED), unit("make b", STATUS_PASSED)];
        assert!(!covered(RedPhase::FlakeCheck, &recorded, &one));
        assert!(covered(RedPhase::FlakeCheck, &recorded, &both));
    }

    #[test]
    fn a_cached_pass_counts_for_a_probe_but_not_for_a_recheck() {
        let units = [unit("make a", STATUS_SKIPPED_CACHED)];
        let recorded = [argv("make a")];
        assert!(!covered(RedPhase::FlakeCheck, &recorded, &units));
        assert!(covered(RedPhase::Bisect, &recorded, &units));
    }

    #[test]
    fn a_red_with_no_recorded_command_is_judged_by_its_status() {
        assert_eq!(
            judge(RedPhase::FlakeCheck, STATUS_PASSED, &[], &[]),
            STATUS_PASSED
        );
    }
}
