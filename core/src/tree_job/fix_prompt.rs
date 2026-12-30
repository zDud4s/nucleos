//! The prompt of a gate-fix relaunch: the findings of the last red gate of a branch, and the suffix
//! that tells the node what to do about them.

use serde_json::Value;

use super::model::Branch;

/// Longest tail of the gate's findings that goes into a relaunch prompt.
const FINDINGS_MAX: usize = 3000;

/// The findings of the last red gate of the branch.
pub(super) fn last_findings(branch: &Branch) -> String {
    let entry = branch
        .gates
        .iter()
        .rev()
        .find(|entry| entry.get("verdict").and_then(Value::as_str) == Some("red"));
    let text = entry
        .and_then(|entry| entry.get("log_tail").and_then(Value::as_str))
        .unwrap_or("the gate failed without output");
    let failures = entry
        .and_then(|entry| entry.get("failures").and_then(Value::as_str))
        .unwrap_or("");
    super::gate_summary::findings(failures, text, FINDINGS_MAX)
}

/// True when the gate findings name a failed formatter step (`FAIL core: fmt`, `  core: fmt`).
pub(super) fn findings_show_fmt_failure(findings: &str) -> bool {
    findings.lines().any(|line| line.trim().ends_with(": fmt"))
}

/// The prompt suffix of a gate-fix relaunch; a formatter failure gets the command that fixes it,
/// because the node rules otherwise forbid every cargo command.
pub(super) fn fix_suffix(findings: &str) -> String {
    let mut suffix =
        format!("\n\nThe gate failed on your branch with these findings:\n{findings}\n\n");
    if findings_show_fmt_failure(findings) {
        suffix.push_str(
            "The formatter failed: run `cargo fmt -p nucleos-core` (or the crate of the files you changed) from the worktree root \u{2014} do not format by hand and do not run bare `rustfmt` \u{2014} then finish the node again.",
        );
    } else {
        suffix.push_str("Fix them, then finish the node again.");
    }
    suffix.push_str(&super::infra_red::report_section(findings));
    super::prompt_builder::suffix(super::prompt_builder::LaunchKind::Fix, suffix)
}
