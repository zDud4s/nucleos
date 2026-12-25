//! Classification of a red gate's failures as infrastructure or the branch's own (spec 4.1).
//!
//! A failure line carries an infra signature when the machine, not the code, ended it: a pool
//! timeout, a locked database, a sharing or access violation, a nextest timeout, a broker exit.
//! A red whose failures all carry one is an `infra_red`: no fix is spent, the failed tests are
//! re-run in series. A mix keeps the normal red, but the fix prompt lists the two kinds apart.

/// Substrings that mark a failure as infrastructure (`gates.infra_signatures` default).
pub(super) const DEFAULT_SIGNATURES: [&str; 9] = [
    "PoolTimedOut",
    "pool timed out",
    "database is locked",
    "os error 32",
    "os error 5",
    "TIMEOUT",
    "SLOW",
    "(exit 75)",
    "(exit 76)",
];

/// Infra re-runs of the failed tests before the owner is asked (`gates.infra_retries` default).
pub(super) const INFRA_RETRIES: i64 = 2;
/// The `Branch.extra` key counting the infra re-runs spent on the current red.
pub(super) const INFRA_RED_RETRIES: &str = "gate_infra_red_retries";
/// The `Branch.extra` key asking the next gate to re-run only the failed tests, one at a time
/// (`--test-threads=1`, nextest `-j1`).
pub(super) const SERIAL_RERUN: &str = "gate_serial_rerun";

/// The failures of a red gate, split by who caused them.
#[derive(Debug, Default, PartialEq, Eq)]
pub(super) struct Split {
    pub(super) infra: Vec<String>,
    pub(super) real: Vec<String>,
}

impl Split {
    /// True when at least one failure is infrastructure and none is the branch's own.
    pub(super) fn is_all_infra(&self) -> bool {
        !self.infra.is_empty() && self.real.is_empty()
    }

    /// True when both kinds are present.
    pub(super) fn is_mixed(&self) -> bool {
        !self.infra.is_empty() && !self.real.is_empty()
    }
}

/// Whether a log line names a failure: a `FAIL`/`TIMEOUT`/`SIGKILL` step, a compiler error, a
/// panic or a failed test.
fn is_failure_line(line: &str) -> bool {
    line.starts_with("FAIL")
        || line.starts_with("TIMEOUT")
        || line.starts_with("SIGKILL")
        || line.starts_with("error")
        || line.starts_with("thread '")
        || (line.starts_with("test ") && line.ends_with("FAILED"))
        || line.contains("panicked at")
}

fn has_signature(text: &str, signatures: &[&str]) -> bool {
    signatures.iter().any(|sig| text.contains(sig))
}

/// Splits the failure lines of `findings`. A panic message sits on the line after its
/// `panicked at`, so a failure line is judged together with the line that follows it. A compiler
/// error (`error[..]`) is always the branch's own.
pub(super) fn split_with(findings: &str, signatures: &[&str]) -> Split {
    let lines: Vec<&str> = findings.lines().map(str::trim).collect();
    let mut split = Split::default();
    for (at, line) in lines.iter().enumerate() {
        if !is_failure_line(line) {
            continue;
        }
        let compiler_error = line.starts_with("error[");
        // A `test x ... FAILED` line stands alone: the line after it is the next thing in the log,
        // not its message, so an infra line beside it must not absolve a real failing test.
        let failed_test = line.starts_with("test ") && line.ends_with("FAILED");
        let window = match lines.get(at + 1) {
            Some(next) if !failed_test && !is_failure_line(next) => format!("{line}\n{next}"),
            _ => (*line).to_owned(),
        };
        let bucket = if !compiler_error && has_signature(&window, signatures) {
            &mut split.infra
        } else {
            &mut split.real
        };
        if !bucket.iter().any(|seen| seen == line) {
            bucket.push((*line).to_owned());
        }
    }
    split
}

/// [`split_with`] on the default signatures.
pub(super) fn split(findings: &str) -> Split {
    split_with(findings, &DEFAULT_SIGNATURES)
}

/// The text appended to a fix prompt for a mixed red: the two lists apart, with the order to leave
/// the infra ones alone. Empty when the red is not mixed.
pub(super) fn report_section(findings: &str) -> String {
    let split = split(findings);
    if !split.is_mixed() {
        return String::new();
    }
    let list = |lines: &[String]| {
        lines
            .iter()
            .map(|line| format!("- {line}"))
            .collect::<Vec<_>>()
            .join("\n")
    };
    format!(
        "\n\nThese failures are yours to fix:\n{}\n\nThese failures are infrastructure (the machine, \
         not your code): ignore them, the daemon re-runs them:\n{}",
        list(&split.real),
        list(&split.infra)
    )
}
