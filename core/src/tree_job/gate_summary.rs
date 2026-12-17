//! What the owner's inbox shows about a stopped branch: the failing lines of a gate log (taken from
//! the whole log, not its tail) and the reason a node gave for stopping (taken from its report).

use sqlx::SqlitePool;

use super::failed_list;
use super::report::parse_report;
use crate::waiting::gate_red::{FirstFailure, GateFailure};

/// The longest digest of failing lines kept on a gate entry.
pub(super) const FAILURES_MAX: usize = 1200;
/// The longest blocked reason appended to a question.
const REASON_MAX: usize = 1200;

/// Whether a log line names a failure: a `FAIL` step, a failed test, a compiler error or a panic.
fn is_failure_line(line: &str) -> bool {
    let line = line.trim();
    line.starts_with("FAIL")
        || line.starts_with("error")
        || line.starts_with("thread '")
        || (line.starts_with("test ") && line.ends_with("FAILED"))
        || line.contains("panicked at")
}

/// The failed tests of the whole `output` grouped by file (`failed_list`, which has its own cap),
/// then its other failing lines, in order, without repeats, while the digest stays within
/// `FAILURES_MAX` bytes. Empty when the log names no failure.
pub(super) fn failure_digest(output: &str) -> String {
    let mut seen: Vec<&str> = Vec::new();
    let mut digest = failed_list::of_output(output);
    let listed = !digest.is_empty();
    for line in output.lines().map(str::trim).filter(|l| is_failure_line(l)) {
        // A line naming one test says nothing the list does not.
        if seen.contains(&line) || (listed && !failed_list::parsed_names(line).is_empty()) {
            continue;
        }
        seen.push(line);
        if digest.len() + line.len() + 1 > FAILURES_MAX {
            break;
        }
        if !digest.is_empty() {
            digest.push('\n');
        }
        digest.push_str(line);
    }
    digest
}

/// The key of the parsed [`GateFailure`] on a red gate entry.
pub(super) const GATE_FAILURE_KEY: &str = "gate_failure";
/// The start of the question the driver parks a branch with once its automatic fixes are spent.
pub(super) const GATE_RED_QUESTION: &str = "The gate of branch ";

/// The payload JSON for the park of `node` on a red gate, from the failure stored on the branch's
/// last red gate entry. `None` unless `question` is the red-gate question, the node tops a red
/// branch and that entry holds a parsed failure: every other park stays free text.
pub(super) async fn gate_red_payload(
    pool: &SqlitePool,
    job_id: &str,
    node: &str,
    question: &str,
) -> Option<String> {
    // The infrastructure parks open with the same words; only the fixes-spent question says "failed after".
    if !question.starts_with(GATE_RED_QUESTION) || !question.contains(" failed after ") {
        return None;
    }
    let job = super::store::load(pool, job_id).await.ok()??;
    let branch = job
        .manifest
        .branches
        .values()
        .find(|b| b.node_id.as_deref() == Some(node))?;
    if branch.state != "red" {
        return None;
    }
    let entry = branch
        .gates
        .iter()
        .rev()
        .find(|e| e.get("verdict").and_then(serde_json::Value::as_str) == Some("red"))?;
    let failure: GateFailure = serde_json::from_value(entry.get(GATE_FAILURE_KEY)?.clone()).ok()?;
    let run: Option<Option<i64>> =
        sqlx::query_scalar("SELECT CAST(run_id AS INTEGER) FROM work_nodes WHERE id = ?")
            .bind(node)
            .fetch_optional(pool)
            .await
            .unwrap_or(None);
    let run = run.flatten().and_then(|id| u64::try_from(id).ok());
    Some(crate::waiting::gate_red::payload(&failure, run).to_string())
}

/// The number written just before `word` in `text` ("409 passed" -> 409).
fn count_before(text: &str, word: &str) -> Option<u64> {
    let at = text.find(word)?;
    text[..at]
        .trim_end()
        .rsplit(|c: char| !c.is_ascii_digit())
        .next()?
        .parse()
        .ok()
}

/// A cargo summary line: `test result: FAILED. 409 passed; 3 failed; 0 ignored; ...`. Gives
/// `(passed, failed)`.
fn cargo_summary(line: &str) -> Option<(u64, u64)> {
    let rest = line.trim().strip_prefix("test result:")?;
    Some((
        count_before(rest, " passed")?,
        count_before(rest, " failed")?,
    ))
}

/// A vitest summary line: `Tests  3 failed | 409 passed (412)`. Gives `(total, failed)`.
fn vitest_summary(line: &str) -> Option<(u64, u64)> {
    let rest = line.trim().strip_prefix("Tests")?;
    if !rest.starts_with(char::is_whitespace) {
        return None;
    }
    let total = rest
        .rsplit_once('(')?
        .1
        .split(')')
        .next()?
        .trim()
        .parse()
        .ok()?;
    let failed = count_before(rest, " failed").unwrap_or(0);
    Some((total, failed))
}

/// `path:line` or `path:line:col...` at the start of `text`: the file and the line.
fn location_of(text: &str) -> Option<(String, u32)> {
    let mut parts = text.trim().splitn(3, ':');
    let file = parts.next()?.trim();
    let line = parts.next()?.trim().parse::<u32>().ok()?;
    (!file.is_empty() && !file.contains(' ')).then(|| (file.to_owned(), line))
}

/// The first rust panic of `output`: `thread 'name' panicked at file:line:col:` then the message on
/// the next line, or the older `panicked at 'message', file:line:col`.
fn first_panic(output: &str) -> Option<FirstFailure> {
    let mut lines = output.lines();
    while let Some(line) = lines.next() {
        let line = line.trim();
        let Some((head, at)) = line.split_once("panicked at ") else {
            continue;
        };
        let test = head
            .trim()
            .strip_prefix("thread '")
            .and_then(|rest| rest.split_once('\''))
            .map(|(name, _)| name.to_owned());
        let mut first = FirstFailure {
            test,
            ..FirstFailure::default()
        };
        if let Some(quoted) = at.strip_prefix('\'')
            && let Some((message, tail)) = quoted.rsplit_once("', ")
        {
            first.message = Some(message.to_owned());
            if let Some((file, line)) = location_of(tail) {
                first.file = Some(file);
                first.line = Some(line);
            }
            return Some(first);
        }
        if let Some((file, line)) = location_of(at) {
            first.file = Some(file);
            first.line = Some(line);
        }
        first.message = lines
            .next()
            .map(str::trim)
            .filter(|m| !m.is_empty() && !m.starts_with("note:"))
            .map(str::to_owned);
        return Some(first);
    }
    None
}

/// The first Go test failure: `--- FAIL: TestX` then an indented `file_test.go:12: message`.
fn first_go_failure(output: &str) -> Option<FirstFailure> {
    let mut lines = output.lines();
    while let Some(line) = lines.next() {
        let Some(name) = line.trim().strip_prefix("--- FAIL: ") else {
            continue;
        };
        let test = name.split_whitespace().next()?.to_owned();
        let mut first = FirstFailure {
            test: Some(test),
            ..FirstFailure::default()
        };
        if let Some(next) = lines.next()
            && let Some((file, line)) = location_of(next)
        {
            first.file = Some(file);
            first.line = Some(line);
            first.message = next
                .trim()
                .splitn(3, ':')
                .nth(2)
                .map(|m| m.trim().to_owned())
                .filter(|m| !m.is_empty());
        }
        return Some(first);
    }
    None
}

/// What a red gate's `output` says about its failing tests: the cargo `test result:` lines summed
/// per test binary (or the vitest summary), the failed test names, and the first failure with its
/// message and `file:line`. Cargo, vitest and `go test` output are read; a figure the output does
/// not state stays `None`. Truncated output gives what it holds.
pub(super) fn parse_gate_failure(output: &str) -> GateFailure {
    let mut failure = GateFailure::default();
    let (mut passed, mut failed, mut binaries) = (0u64, 0u64, 0u32);
    let mut vitest: Option<(u64, u64)> = None;
    for line in output.lines() {
        let line = line.trim();
        if let Some((p, f)) = cargo_summary(line) {
            passed += p;
            failed += f;
            binaries += 1;
        } else if let Some(summary) = vitest_summary(line) {
            vitest = Some(summary);
        }
        let name = line
            .strip_prefix("test ")
            .and_then(|rest| rest.strip_suffix(" ... FAILED"))
            .or_else(|| {
                line.strip_prefix("--- FAIL: ")
                    .and_then(|rest| rest.split_whitespace().next())
            })
            .or_else(|| {
                line.strip_prefix("FAIL ")
                    .filter(|rest| rest.contains(" > "))
                    .map(str::trim)
            });
        if let Some(name) = name
            && !name.is_empty()
            && !failure.tests.iter().any(|t| t == name)
        {
            failure.tests.push(name.to_owned());
        }
    }
    if binaries > 0 {
        failure.total = Some(passed + failed);
        failure.failed = Some(failed);
    } else if let Some((total, failed)) = vitest {
        failure.total = Some(total);
        failure.failed = Some(failed);
    }
    failure.first = first_panic(output).or_else(|| first_go_failure(output));
    failure
}

/// The most test names kept on a gate entry, per list.
pub(super) const TESTS_MAX: usize = 400;

/// The tests of a `cargo test` style log that ended in `status` (`ok` or `FAILED`), as the full
/// path the log prints (`module::name`), in order, once each, at most `TESTS_MAX`.
fn tests_ending(output: &str, status: &str) -> Vec<String> {
    let mut names: Vec<String> = Vec::new();
    for line in output.lines().map(str::trim) {
        let Some(rest) = line.strip_prefix("test ") else {
            continue;
        };
        let Some((name, result)) = rest.rsplit_once(" ... ") else {
            continue;
        };
        if result.trim() != status || name.contains(char::is_whitespace) {
            continue;
        }
        if names.len() >= TESTS_MAX {
            break;
        }
        if !names.iter().any(|seen| seen == name) {
            names.push(name.to_owned());
        }
    }
    names
}

/// The names of the tests that passed in the whole `output`. A test that also failed in the same
/// log (a retry that ended red) is not listed.
pub(super) fn passed_tests(output: &str) -> Vec<String> {
    let failed = failed_tests(output);
    let mut passed = tests_ending(output, "ok");
    passed.retain(|name| !failed.contains(name));
    passed
}

/// The names of the tests that failed in the whole `output` (libtest and nextest lines), at most
/// `TESTS_MAX`.
pub(super) fn failed_tests(output: &str) -> Vec<String> {
    let mut names = failed_list::parsed_names(output);
    names.truncate(TESTS_MAX);
    names
}

/// The test names a gate entry kept under `key` (`"passed"` or `"failed_tests"`).
pub(super) fn kept_tests(entry: &serde_json::Value, key: &str) -> Vec<String> {
    entry
        .get(key)
        .and_then(serde_json::Value::as_array)
        .map(|names| {
            names
                .iter()
                .filter_map(|name| name.as_str().map(str::to_owned))
                .collect()
        })
        .unwrap_or_default()
}

/// What the tree's last gate entry says about tests: whether it was green and the test names it
/// kept. A green entry keeps no names (only the verdict is stored).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FinalGate {
    pub green: bool,
    pub passed: Vec<String>,
    pub failed: Vec<String>,
}

/// The tree's final gate entry: the latest decided (`green` or `red`) entry over all branches, by
/// its `at` stamp. `None` when no branch was ever gated to a verdict.
pub fn final_gate(manifest: &super::model::Manifest) -> Option<FinalGate> {
    let entry = manifest
        .branches
        .values()
        .flat_map(|branch| branch.gates.iter())
        .filter(|entry| matches!(entry["verdict"].as_str(), Some("green" | "red")))
        .max_by(|a, b| a["at"].as_str().cmp(&b["at"].as_str()))?;
    Some(FinalGate {
        green: entry["verdict"].as_str() == Some("green"),
        passed: kept_tests(entry, "passed"),
        failed: kept_tests(entry, "failed_tests"),
    })
}

/// The findings a fix relaunch or an inbox question shows: the failing lines first, then as much of
/// the log tail as `max` leaves room for. A list of failed tests is never cut, even past `max` (it
/// has its own cap), and the tail does not repeat it.
pub(super) fn findings(failures: &str, log_tail: &str, max: usize) -> String {
    let listed = failed_list::has_list(failures);
    let shown = log_tail.contains(failures) && (!listed || log_tail.len() <= max);
    if failures.is_empty() || shown {
        return keep_end(log_tail, max);
    }
    let head = format!("Failing:\n{failures}\n\nLog tail:\n");
    if head.len() >= max {
        return if listed { head } else { keep_end(&head, max) };
    }
    let rest = if listed {
        failed_list::without_lists(log_tail)
    } else {
        log_tail.to_owned()
    };
    format!("{head}{}", keep_end(&rest, max - head.len()))
}

fn keep_end(text: &str, max: usize) -> String {
    if text.len() <= max {
        return text.to_owned();
    }
    let mut start = text.len() - max;
    while !text.is_char_boundary(start) {
        start += 1;
    }
    text[start..].to_owned()
}

/// The reason a node gave for stopping, from its rendered report: the blocked reason, else the
/// summary, plus the open items. Empty when the report says nothing.
pub(super) fn blocked_reason_of(report_text: &str) -> String {
    let report = parse_report(report_text);
    let mut parts: Vec<String> = Vec::new();
    for (label, text) in [
        ("Blocked reason", &report.blocked_reason),
        ("Summary", &report.summary),
        ("Open items", &report.open_items),
    ] {
        if !text.trim().is_empty() {
            parts.push(format!("{label}: {}", text.trim()));
        }
    }
    let joined = parts.join("\n");
    if joined.chars().count() <= REASON_MAX {
        return joined;
    }
    let cut: String = joined.chars().take(REASON_MAX).collect();
    format!("{cut}…")
}

/// The question suffix (`"\n\n..."`) for a node's rendered report, or for `None` when the report
/// cannot be read. It never ends on a bare label: a report with nothing to show says so.
fn suffix_of(report_text: Option<&str>) -> String {
    let reason = report_text.map(blocked_reason_of).unwrap_or_default();
    if !reason.is_empty() {
        return format!("\n\nThe node's own report:\n{reason}");
    }
    match report_text {
        Some(_) => "\n\nThe node's own report:\nThe node gave no reason.".to_owned(),
        None => "\n\nThe node's own report could not be read.".to_owned(),
    }
}

/// The node's own reason for stopping, as a question suffix (`"\n\n..."`); a note that there is no
/// reason, or no readable report, when the node gave none.
pub(super) async fn reason_suffix(pool: &SqlitePool, node_id: &str) -> String {
    let path: Option<Option<String>> =
        sqlx::query_scalar("SELECT handoff_path FROM work_nodes WHERE id = ?")
            .bind(node_id)
            .fetch_optional(pool)
            .await
            .unwrap_or(None);
    let text = match path.flatten() {
        Some(path) => tokio::fs::read_to_string(&path).await.ok(),
        None => None,
    };
    // A node with no report whose run ended before any CLI output was refused at launch (a pinned
    // engine that cannot take the run): the sentence the launch wrote is the reason.
    if text.is_none()
        && let Some(refusal) = unstarted_run_reason(pool, node_id).await
    {
        return format!("\n\nThe node's run never started:\n{refusal}");
    }
    suffix_of(text.as_deref())
}

/// The `stderr` of the node's current run when that run failed with no output at all, which is how a
/// launch the router plumbing refuses ends (`runs::spawn`): the reason a pin could not be honoured.
async fn unstarted_run_reason(pool: &SqlitePool, node_id: &str) -> Option<String> {
    let run_id: Option<i64> = sqlx::query_scalar(
        "SELECT id FROM runs
         WHERE id = (SELECT CAST(run_id AS INTEGER) FROM work_nodes WHERE id = ?)
           AND status = 'failed'",
    )
    .bind(node_id)
    .fetch_optional(pool)
    .await
    .ok()?;
    let output = crate::execution::runs::run_output::get(pool, run_id?)
        .await
        .ok()??;
    if !output.stdout.as_deref().unwrap_or("").is_empty() {
        return None;
    }
    let stderr = output.stderr?;
    let stderr = stderr.trim();
    if stderr.is_empty() {
        return None;
    }
    Some(stderr.chars().take(REASON_MAX).collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_digest_names_failures_that_the_tail_no_longer_holds() {
        let mut log =
            String::from("running tests\ntest tree_job::a::b ... FAILED\nFAIL core: test\n");
        log.push_str(&"filler line\n".repeat(2000));
        log.push_str("FAIL core: test\n");
        let digest = failure_digest(&log);
        assert_eq!(
            digest,
            "failed tests: 1\nin tree_job::a: b\nFAIL core: test"
        );
    }

    #[test]
    fn a_long_list_of_failed_tests_reaches_the_findings_whole() {
        let log: String = (0..40)
            .map(|n| format!("        FAIL [ 0.010s] nucleos-core m::tests::{n:0>60}\n"))
            .collect();
        let digest = failure_digest(&log);
        assert!(digest.len() > FAILURES_MAX, "{}", digest.len());
        assert!(digest.starts_with("failed tests: 40\nin m: "), "{digest}");
        assert!(digest.ends_with("... and 10 more failed tests not named"));
        let out = findings(&digest, &log, 500);
        assert!(out.contains(&digest), "{out}");
        assert_eq!(failed_tests(&log).len(), 40);
    }

    #[test]
    fn passed_test_names_are_kept_apart_from_failed_ones() {
        let log = "running 4 tests\n\
                   test a::tests::it_works ... ok\n\
                   test a::tests::it_works ... ok\n\
                   test a::tests::it_breaks ... FAILED\n\
                   test b::tests::flaky ... ok\n\
                   test b::tests::flaky ... FAILED\n\
                   test b::tests::skipped ... ignored\n\
                   test result: FAILED. 1 passed; 2 failed\n";
        assert_eq!(passed_tests(log), vec!["a::tests::it_works".to_owned()]);
        assert_eq!(
            failed_tests(log),
            vec![
                "a::tests::it_breaks".to_owned(),
                "b::tests::flaky".to_owned()
            ]
        );
        assert!(passed_tests("all green\n").is_empty());
    }

    #[test]
    fn kept_tests_read_back_what_an_entry_stored() {
        let entry = serde_json::json!({"passed": ["a::b", "c"], "failures": ""});
        assert_eq!(kept_tests(&entry, "passed"), vec!["a::b", "c"]);
        assert!(kept_tests(&entry, "failed_tests").is_empty());
    }

    fn manifest_with(gates: &[(&str, serde_json::Value)]) -> super::super::model::Manifest {
        let mut manifest = super::super::model::Manifest::new("t", "feature", "goal", "C:/p", &[]);
        for (name, entry) in gates {
            let mut branch = super::super::model::Branch::new(name, &[], "leaf", None);
            branch.gates.push(entry.clone());
            manifest.branches.insert((*name).to_owned(), branch);
        }
        manifest
    }

    #[test]
    fn the_final_gate_is_the_latest_decided_entry_with_its_tests() {
        let manifest = manifest_with(&[
            (
                "a",
                serde_json::json!({"at": "2026-01-01T00:00:00Z", "verdict": "red",
                    "passed": ["x::old"], "failed_tests": ["x::bad"]}),
            ),
            (
                "b",
                serde_json::json!({"at": "2026-01-02T00:00:00Z", "verdict": "red",
                    "passed": ["x::good"], "failed_tests": ["x::other"]}),
            ),
            (
                "c",
                serde_json::json!({"at": "2026-01-03T00:00:00Z", "verdict": "undecided"}),
            ),
        ]);
        let gate = final_gate(&manifest).expect("a decided entry");
        assert!(!gate.green);
        assert_eq!(gate.passed, vec!["x::good"]);
        assert_eq!(gate.failed, vec!["x::other"]);
    }

    #[test]
    fn a_green_final_gate_keeps_no_names_and_an_ungated_tree_has_none() {
        let green = manifest_with(&[(
            "a",
            serde_json::json!({"at": "2026-01-01T00:00:00Z", "verdict": "green"}),
        )]);
        let gate = final_gate(&green).expect("green entry");
        assert!(gate.green && gate.passed.is_empty() && gate.failed.is_empty());
        assert_eq!(final_gate(&manifest_with(&[])), None);
    }

    #[test]
    fn a_log_without_failures_has_an_empty_digest() {
        assert_eq!(failure_digest("all green\nok\n"), "");
    }

    #[test]
    fn compiler_errors_and_panics_count() {
        let log = "error[E0425]: cannot find value `x`\nthread 'main' panicked at src/a.rs:1\n";
        assert_eq!(failure_digest(log).lines().count(), 2);
    }

    #[test]
    fn findings_put_the_failures_before_the_tail_within_the_cap() {
        let out = findings("FAIL core: test", &"x".repeat(500), 200);
        assert!(out.starts_with("Failing:\nFAIL core: test"));
        assert!(out.len() <= 200);
        assert!(out.ends_with('x'));
    }

    #[test]
    fn findings_do_not_repeat_failures_the_tail_already_shows() {
        assert_eq!(findings("FAIL a", "log\nFAIL a\n", 100), "log\nFAIL a\n");
        assert_eq!(findings("", "tail", 100), "tail");
    }

    #[test]
    fn the_blocked_reason_comes_from_the_report() {
        let text = "# Node Handoff\n\nNode ID: n\nRoot ID: r\nStatus: blocked\nRole: leaf\nOutcome: blocked\nContract used: none\n\n## Summary\nCould not reach the disk.\n\n## Open items / next step\nFree space, then retry.\n\n## Blocked reason\nDisk is full.\n";
        let reason = blocked_reason_of(text);
        assert!(reason.contains("Blocked reason: Disk is full."));
        assert!(reason.contains("Summary: Could not reach the disk."));
        assert!(reason.contains("Open items: Free space, then retry."));
    }

    #[test]
    fn a_report_without_a_reason_says_so_instead_of_ending_on_a_label() {
        let suffix = suffix_of(Some("# Node Handoff\n\n## Blocked reason\nnone\n"));
        assert_eq!(
            suffix,
            "\n\nThe node's own report:\nThe node gave no reason."
        );
        let suffix = suffix_of(None);
        assert_eq!(suffix, "\n\nThe node's own report could not be read.");
    }

    #[test]
    fn a_report_with_a_reason_fills_the_suffix() {
        let suffix = suffix_of(Some("## Blocked reason\nDisk is full.\n"));
        assert_eq!(
            suffix,
            "\n\nThe node's own report:\nBlocked reason: Disk is full."
        );
    }

    #[test]
    fn counts_are_summed_over_every_cargo_test_binary() {
        let log = "running 5 tests\ntest a::ok ... ok\ntest a::one ... FAILED\ntest a::two ... FAILED\n\nfailures:\n    a::one\n    a::two\n\ntest result: FAILED. 3 passed; 2 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.1s\n\nrunning 410 tests\ntest b::three ... FAILED\ntest result: FAILED. 409 passed; 1 failed; 0 ignored; 0 measured; 0 filtered out; finished in 2s\n\ntest result: ok. 0 passed; 0 failed; 0 ignored\n";
        let f = parse_gate_failure(log);
        assert_eq!((f.total, f.failed), (Some(415), Some(3)));
        assert_eq!(f.tests, ["a::one", "a::two", "b::three"]);
    }

    #[test]
    fn the_first_panic_gives_test_message_file_and_line() {
        let log = "thread 'split_wait::parks' panicked at core/src/split_wait.rs:214:9:\nexpected Running, got Parked\nnote: run with `RUST_BACKTRACE=1`\nthread 'x' panicked at other.rs:1:1:\nlater\n";
        let first = parse_gate_failure(log).first.unwrap();
        assert_eq!(first.test.as_deref(), Some("split_wait::parks"));
        assert_eq!(
            first.message.as_deref(),
            Some("expected Running, got Parked")
        );
        assert_eq!(first.file.as_deref(), Some("core/src/split_wait.rs"));
        assert_eq!(first.line, Some(214));
    }

    #[test]
    fn the_older_panic_format_is_read_too() {
        let log = "thread 'main' panicked at 'boom', src/a.rs:7:5\n";
        let first = parse_gate_failure(log).first.unwrap();
        assert_eq!(first.message.as_deref(), Some("boom"));
        assert_eq!(
            (first.file.as_deref(), first.line),
            (Some("src/a.rs"), Some(7))
        );
    }

    #[test]
    fn output_without_a_summary_has_no_counts_and_truncated_output_keeps_what_it_holds() {
        let log = "test a::one ... FAILED\nthread 'a::one' panicked at src/a.rs:3:1:\nmess";
        let f = parse_gate_failure(log);
        assert_eq!((f.total, f.failed), (None, None));
        assert_eq!(f.tests, ["a::one"]);
        assert_eq!(f.first.unwrap().message.as_deref(), Some("mess"));
        assert!(parse_gate_failure("all green\n").is_empty());
        assert!(parse_gate_failure("").is_empty());
    }

    #[test]
    fn vitest_and_go_output_are_tolerated() {
        let v = parse_gate_failure(
            " FAIL  src/a.test.ts > suite > case\n Tests  3 failed | 409 passed (412)\n",
        );
        assert_eq!((v.total, v.failed), (Some(412), Some(3)));
        assert_eq!(v.tests, ["src/a.test.ts > suite > case"]);
        let g = parse_gate_failure(
            "--- FAIL: TestX (0.00s)\n    x_test.go:12: got 1 want 2\nFAIL\nFAIL\tpkg\t0.1s\n",
        );
        assert_eq!((g.total, g.failed), (None, None));
        assert_eq!(g.tests, ["TestX"]);
        let first = g.first.unwrap();
        assert_eq!(
            (first.file.as_deref(), first.line),
            (Some("x_test.go"), Some(12))
        );
        assert_eq!(first.message.as_deref(), Some("got 1 want 2"));
    }

    #[test]
    fn an_empty_report_gives_no_reason() {
        assert_eq!(blocked_reason_of(""), "");
    }
}
