//! A gate step that is running but doomed: too many failing tests, or far too slow.
//!
//! The stall rule (`stall.rs`) only sees a tree that went quiet. A suite that keeps printing while
//! 74% of its tests fail, each retried by nextest, uses CPU and writes output for hours and is never
//! stalled. What a person sees by eye is the pace and the failure ratio against a normal run, and
//! this module is that eye. [`Tracker`] reads the unit's live output line by line (the daemon already
//! holds that stream, so the rule does not depend on the branch's `gates.sh`), and [`verdict`] says
//! whether the step should be stopped:
//!
//! * more than a fifth of the tests done so far failed, or
//! * the finished tests that have a history took more than 2.5 times as long as that history says
//!   (40% of normal speed), see `pace.rs`.
//!
//! The normal pace is the daemon's own: when a step ends with an all-passed nextest summary,
//! [`Tracker`] folds the duration of each test into `gate-durations.json` (beside the `gate-logs/`
//! directory). A per-test comparison does not care that the long tests start first or that a run
//! was narrowed.
//!
//! Neither rule speaks before a warm-up (500 tests done or five minutes, and never under 30 tests),
//! the pace rule also wants enough tests with a history (`MIN_KNOWN`, `MIN_EXPECTED_SECS`), and with
//! no green run to compare with only the failure ratio applies. Only nextest status lines
//! (`PASS [ 1.2s] (12/16728) crate path::test`) are understood, so any other runner, and a step with
//! no such line, is never judged. `NUCLEOS_GATE_ANOMALY=0` turns the whole rule off.

use std::collections::HashSet;
use std::path::PathBuf;
use std::time::{Duration, Instant};

mod pace;

use pace::{Figures, Pace};

/// Failing share of the tests done above which a step is doomed.
const FAIL_RATIO: f64 = 0.20;
/// Share of the normal speed (expected over actual test time) below which a step is doomed.
const SPEED_RATIO: f64 = 0.40;
/// Tests done after which the rules speak.
const WARM_TESTS: u64 = 500;
/// Minutes (as seconds) after which the rules speak, once `MIN_TESTS` are done.
const WARM_SECS: u64 = 5 * 60;
/// No verdict on fewer tests than this, however long they took: a handful of slow ones says nothing.
const MIN_TESTS: u64 = 30;
/// Tests with a history that must have finished before the pace rule speaks.
const MIN_KNOWN: u64 = 100;
/// Seconds of expected time those tests must add up to: a pile of tiny tests proves nothing.
const MIN_EXPECTED_SECS: f64 = 20.0;
/// Non-status lines read after the first failure while looking for its `panicked at` location.
const LOCATION_SCAN: u32 = 400;

/// Thresholds. `Default` is the built-in rule; [`Limits::from_env`] lets the owner tune it.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) struct Limits {
    pub fail_ratio: f64,
    pub speed_ratio: f64,
    pub warm_tests: u64,
    pub warm_secs: u64,
    pub min_tests: u64,
    pub min_known: u64,
    pub min_expected_secs: f64,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            fail_ratio: FAIL_RATIO,
            speed_ratio: SPEED_RATIO,
            warm_tests: WARM_TESTS,
            warm_secs: WARM_SECS,
            min_tests: MIN_TESTS,
            min_known: MIN_KNOWN,
            min_expected_secs: MIN_EXPECTED_SECS,
        }
    }
}

impl Limits {
    /// The defaults, with `NUCLEOS_GATE_ANOMALY_{FAIL_PCT,SPEED_PCT,WARM_TESTS,WARM_SECS,MIN_TESTS,
    /// MIN_KNOWN,MIN_EXPECTED_SECS}` applied when set to a positive number. `SPEED_PCT` is the
    /// expected share of the actual test time: 40 stops a step whose tests take 2.5 times as long.
    pub(super) fn from_env() -> Self {
        let number = |name: &str| {
            std::env::var(name)
                .ok()
                .and_then(|value| value.trim().parse::<f64>().ok())
                .filter(|value| value.is_finite() && *value > 0.0)
        };
        let mut limits = Self::default();
        if let Some(pct) = number("NUCLEOS_GATE_ANOMALY_FAIL_PCT") {
            limits.fail_ratio = pct / 100.0;
        }
        if let Some(pct) = number("NUCLEOS_GATE_ANOMALY_SPEED_PCT") {
            limits.speed_ratio = pct / 100.0;
        }
        if let Some(tests) = number("NUCLEOS_GATE_ANOMALY_WARM_TESTS") {
            limits.warm_tests = tests as u64;
        }
        if let Some(secs) = number("NUCLEOS_GATE_ANOMALY_WARM_SECS") {
            limits.warm_secs = secs as u64;
        }
        if let Some(tests) = number("NUCLEOS_GATE_ANOMALY_MIN_TESTS") {
            limits.min_tests = tests as u64;
        }
        if let Some(tests) = number("NUCLEOS_GATE_ANOMALY_MIN_KNOWN") {
            limits.min_known = tests as u64;
        }
        if let Some(secs) = number("NUCLEOS_GATE_ANOMALY_MIN_EXPECTED_SECS") {
            limits.min_expected_secs = secs;
        }
        limits
    }

    fn warm(&self, sample: &Sample) -> bool {
        sample.done >= self.min_tests
            && (sample.done >= self.warm_tests || sample.elapsed.as_secs() >= self.warm_secs)
    }
}

/// Whether the rule is on: everything but `NUCLEOS_GATE_ANOMALY=0`.
pub(super) fn enabled() -> bool {
    !matches!(std::env::var("NUCLEOS_GATE_ANOMALY"), Ok(value) if value.trim() == "0")
}

/// What a running step has shown so far.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct Sample {
    /// Tests finished, from nextest's own `(done/total)` counter.
    pub done: u64,
    /// Distinct tests that failed at least once (a retry of the same test counts once).
    pub failed: u64,
    /// The first test that failed, with the `file:line` of its panic when one was printed.
    pub first_failure: Option<(String, Option<String>)>,
    /// Time since the first test finished (so compiling and queueing do not count).
    pub elapsed: Duration,
    /// The finished tests with a history against that history.
    pace: Figures,
}

/// Why a step is doomed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Anomaly {
    pub reason: String,
}

fn percent(ratio: f64) -> u64 {
    (ratio * 100.0).round().max(0.0) as u64
}

/// `Some` when the step should be stopped.
pub(super) fn verdict(sample: &Sample, limits: &Limits) -> Option<Anomaly> {
    if !limits.warm(sample) {
        return None;
    }
    let done = sample.done as f64;
    let pace = &sample.pace;
    // Normal speed is the expected test time over the actual one: 100% is as usual, 40% is 2.5x slower.
    let speed = (pace.known >= limits.min_known
        && pace.expected >= limits.min_expected_secs
        && pace.actual > 0.0)
        .then(|| pace.expected / pace.actual);
    let too_many_failures = sample.failed as f64 / done > limits.fail_ratio;
    let too_slow = speed.is_some_and(|speed| speed < limits.speed_ratio);
    if !too_many_failures && !too_slow {
        return None;
    }
    let mut parts = Vec::new();
    if too_many_failures {
        parts.push(format!(
            "{}% of {} tests failed",
            percent(sample.failed as f64 / done),
            sample.done
        ));
    }
    if let Some(speed) = speed {
        let share = percent(speed);
        if too_slow && !too_many_failures {
            parts.push(format!(
                "{share}% of normal speed ({:.0}s against {:.0}s expected, {} tests compared)",
                pace.actual, pace.expected, pace.known
            ));
        } else {
            parts.push(format!("{share}% of normal speed"));
        }
    }
    let mut reason = format!("gate stopped: {}", parts.join(", "));
    if let Some((test, location)) = &sample.first_failure {
        reason.push_str(&format!("; first failure: {test}"));
        if let Some(location) = location {
            reason.push_str(&format!(" at {location}"));
        }
    }
    Some(Anomaly { reason })
}

/// One nextest status line.
struct Status {
    failed: bool,
    n: u64,
    name: String,
    /// The test's own duration, from the bracket.
    secs: Option<f64>,
    /// A final-attempt `PASS` line: the only kind whose duration says how long the test takes.
    plain_pass: bool,
}

/// `PASS [ 1.234s] (123/16728) crate path::test`, optionally led by `TRY 2 ` (an attempt of a
/// retried test: `TRY 1 FAIL`, then `TRY 2 PASS`) or `FLAKY 2/2` (the pass of a retried test).
/// Anything else (`SLOW`, `START`, the output of a test, another runner's line) is not a status.
fn parse_status(line: &str) -> Option<Status> {
    let mut rest = line.trim();
    let mut retry = false;
    if let Some(after) = rest.strip_prefix("TRY ") {
        retry = true;
        rest = after
            .trim_start()
            .trim_start_matches(|c: char| c.is_ascii_digit())
            .trim_start();
    }
    let (word, mut after) = rest.split_once(char::is_whitespace)?;
    if word == "FLAKY" {
        // `FLAKY 2/2 [ 0.5s] ...`: the attempt counter sits before the bracket.
        after = after.trim_start().split_once(char::is_whitespace)?.1;
    }
    let failed = match word {
        "PASS" | "FLAKY" => false,
        "FAIL" | "TIMEOUT" | "EXECFAIL" | "SIGABRT" | "SIGSEGV" | "SIGKILL" | "SIGTERM" => true,
        _ => return None,
    };
    let after = after.trim_start().strip_prefix('[')?;
    let (stamp, after) = after.split_once(']')?;
    let secs = stamp
        .trim()
        .trim_start_matches('>')
        .trim()
        .strip_suffix('s')
        .and_then(|secs| secs.trim().parse::<f64>().ok());
    let after = after.trim_start().strip_prefix('(')?;
    let (counts, name) = after.split_once(')')?;
    let (n, total) = counts.split_once('/')?;
    let n: u64 = n.trim().parse().ok()?;
    total.trim().parse::<u64>().ok()?;
    let name = name.trim();
    (!name.is_empty()).then(|| Status {
        failed,
        n,
        name: name.to_owned(),
        secs,
        plain_pass: word == "PASS" && !retry,
    })
}

/// Reads a step's lines one at a time.
#[derive(Default)]
pub(super) struct Parser {
    done: u64,
    failed: HashSet<String>,
    /// The names in `failed`, in the order they first failed.
    order: Vec<String>,
    /// `(test, seconds)` of each test that passed at the first attempt, as printed.
    observed: Vec<(String, f64)>,
    first_failure: Option<String>,
    location: Option<String>,
    scan_left: u32,
}

impl Parser {
    /// Feeds one line; `true` when it was a test status.
    pub(super) fn feed(&mut self, line: &str) -> bool {
        let Some(status) = parse_status(line) else {
            self.look_for_location(line);
            return false;
        };
        self.done = self.done.max(status.n).max(1);
        if status.failed {
            if self.failed.insert(status.name.clone()) {
                self.order.push(status.name.clone());
                if self.first_failure.is_none() {
                    self.first_failure = Some(status.name);
                    self.scan_left = LOCATION_SCAN;
                }
            }
            return true;
        }
        // Only a test's final status counts: a `TRY 1 FAIL` that a retry then passed is no failure.
        if self.failed.remove(&status.name) {
            self.order.retain(|name| *name != status.name);
            if self.first_failure.as_deref() == Some(status.name.as_str()) {
                self.first_failure = self.order.first().cloned();
                self.location = None;
                self.scan_left = 0;
            }
        }
        if status.plain_pass
            && let Some(secs) = status.secs.filter(|secs| secs.is_finite() && *secs >= 0.0)
        {
            self.observed.push((status.name, secs));
        }
        true
    }

    /// The failing test prints its panic text right after its status line: take `file:line` from
    /// the first `panicked at`.
    fn look_for_location(&mut self, line: &str) {
        if self.first_failure.is_none() || self.location.is_some() || self.scan_left == 0 {
            return;
        }
        self.scan_left -= 1;
        let Some((_, after)) = line.split_once("panicked at ") else {
            return;
        };
        let token = after.split_whitespace().next().unwrap_or("");
        let token = token.trim_end_matches(':');
        let place = match token.rsplit_once(':') {
            Some((place, column))
                if !column.is_empty()
                    && column.chars().all(|c| c.is_ascii_digit())
                    && place.contains(':') =>
            {
                place
            }
            _ => token,
        };
        if !place.is_empty() {
            self.location = Some(place.to_owned());
        }
    }

    pub(super) fn sample(&self, elapsed: Duration) -> Sample {
        Sample {
            done: self.done,
            failed: self.failed.len() as u64,
            first_failure: self
                .first_failure
                .clone()
                .map(|test| (test, self.location.clone())),
            elapsed,
            pace: Figures::default(),
        }
    }
}

/// How `gates.sh` names a step's log files: every character outside `A-Za-z0-9._-` becomes `_`.
pub(super) fn sanitize_label(label: &str) -> String {
    label
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-') {
                c
            } else {
                '_'
            }
        })
        .collect()
}

/// Whether nextest's summary line reports every test run as passed (no failures, no timeouts).
fn summary_all_passed(text: &str) -> bool {
    let Some((_, after)) = text.split_once(']') else {
        return false;
    };
    let mut words = after.split_whitespace();
    let Some(Ok(tests)) = words.next().map(str::parse::<u64>) else {
        return false;
    };
    // `16728 tests run: 16728 passed (2 flaky), 3 skipped`: the passed count must be the run count.
    let rest: Vec<&str> = words.collect();
    let passed = rest
        .iter()
        .position(|word| *word == "passed" || *word == "passed,")
        .and_then(|at| at.checked_sub(1))
        .and_then(|at| rest[at].parse::<u64>().ok());
    passed == Some(tests) && !after.contains("failed") && !after.contains("timed out")
}

/// Follows one unit's live output. Fail-open: a line or a directory it cannot make sense of means
/// no verdict.
pub(super) struct Tracker {
    limits: Limits,
    enabled: bool,
    /// `<dev home>/scratch/gate-logs`, where `gates.sh` keeps the finished logs.
    logs: Option<PathBuf>,
    label: Option<String>,
    parser: Parser,
    first_test: Option<Instant>,
    /// nextest printed its summary: the step is over, however long the rest of the unit takes.
    finished: bool,
    /// Loaded once per step, at the first moment a verdict is possible.
    pace: Option<Option<Pace>>,
}

impl Tracker {
    pub(super) fn new() -> Self {
        Self::with(Limits::from_env(), enabled())
    }

    fn with(limits: Limits, enabled: bool) -> Self {
        Self {
            limits,
            enabled,
            logs: None,
            label: None,
            parser: Parser::default(),
            first_test: None,
            finished: false,
            pace: None,
        }
    }

    pub(super) fn set_logs(&mut self, dir: PathBuf) {
        self.logs = Some(dir);
    }

    /// One line of the unit's output.
    pub(super) fn line(&mut self, text: &str, now: Instant) {
        if !self.enabled {
            return;
        }
        let text = crate::knowledge::strip_ansi(text);
        let text = text.trim();
        // `gates.sh` opens each step with `=== core: test ===`.
        if let Some(label) = text
            .strip_prefix("=== ")
            .and_then(|rest| rest.strip_suffix(" ==="))
        {
            let (logs, limits) = (self.logs.take(), self.limits);
            *self = Self::with(limits, true);
            self.logs = logs;
            self.label = Some(label.trim().to_owned());
            return;
        }
        if text.starts_with("Summary [") {
            if !self.finished
                && summary_all_passed(text)
                && let (Some(dir), Some(label)) = (&self.logs, &self.label)
            {
                pace::record(dir, &sanitize_label(label), &self.parser.observed);
            }
            self.finished = true;
            return;
        }
        if self.parser.feed(text) && self.first_test.is_none() {
            self.first_test = Some(now);
        }
    }

    /// The reason to stop the unit now, when its step is doomed.
    pub(super) fn check(&mut self, now: Instant) -> Option<String> {
        if !self.enabled || self.finished {
            return None;
        }
        let first = self.first_test?;
        let mut sample = self.parser.sample(now.saturating_duration_since(first));
        if !self.limits.warm(&sample) {
            return None;
        }
        if self.pace.is_none() {
            self.pace = Some(match (&self.logs, &self.label) {
                (Some(dir), Some(label)) => {
                    pace::expected(dir, &sanitize_label(label)).map(Pace::new)
                }
                _ => None,
            });
        }
        if let Some(Some(pace)) = self.pace.as_mut() {
            sample.pace = pace.advance(&self.parser.observed);
        }
        verdict(&sample, &self.limits).map(|anomaly| anomaly.reason)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    const MINUTE: Duration = Duration::from_secs(60);

    fn status(word: &str, n: u64, total: u64, name: &str) -> String {
        timed(word, n, total, name, 0.010)
    }

    fn timed(word: &str, n: u64, total: u64, name: &str, secs: f64) -> String {
        format!("        {word} [{secs:>8.3}s] ({n:>5}/{total}) nucleos-core {name}")
    }

    /// `done` tests, of which `failing` percent fail (each with a retry line first, and the first
    /// failure followed by its panic text).
    fn feed_run(parser: &mut Parser, done: u64, failing: u64) {
        let mut panicked = false;
        for n in 1..=done {
            let name = format!("mod::t{n}");
            if n % 100 < failing {
                parser.feed(&status("TRY 1 FAIL", n, 16728, &name));
                parser.feed(&format!(
                    "  TRY 2 FAIL [   0.011s] ({n:>5}/16728) nucleos-core {name}"
                ));
                if !panicked {
                    panicked = true;
                    parser.feed("thread 'mod::t1' panicked at core/src/foo.rs:12:5:");
                }
                parser.feed(&status("FAIL", n, 16728, &name));
            } else {
                parser.feed(&status("PASS", n, 16728, &name));
            }
        }
    }

    fn sample(done: u64, failed: u64, minutes: u64) -> Sample {
        Sample {
            done,
            failed,
            first_failure: None,
            elapsed: MINUTE * minutes as u32,
            pace: Figures::default(),
        }
    }

    fn paced(done: u64, actual: f64, expected: f64) -> Sample {
        Sample {
            pace: Figures {
                known: done,
                actual,
                expected,
            },
            ..sample(done, 0, 20)
        }
    }

    #[test]
    fn a_normal_run_is_never_stopped() {
        assert_eq!(
            verdict(&paced(1500, 100.0, 100.0), &Limits::default()),
            None
        );
        // A few flaky retries are not a doomed gate.
        let flaky = Sample {
            failed: 12,
            ..paced(1500, 100.0, 100.0)
        };
        assert_eq!(verdict(&flaky, &Limits::default()), None);
    }

    #[test]
    fn an_incident_like_run_is_stopped_for_its_failure_ratio_and_names_the_first_failure() {
        let mut parser = Parser::default();
        // 74 of every 100 tests fail, so tests numbered 0..=73 mod 100 do.
        feed_run(&mut parser, 2100, 74);
        let mut seen = parser.sample(MINUTE * 25);
        assert_eq!(seen.done, 2100);
        assert_eq!(seen.failed, 1554);
        seen.pace = Figures {
            known: 500,
            actual: 100.0,
            expected: 100.0,
        };
        let reason = verdict(&seen, &Limits::default())
            .expect("a doomed run")
            .reason;
        assert!(
            reason.starts_with("gate stopped: 74% of 2100 tests failed"),
            "{reason}"
        );
        assert!(reason.contains("% of normal speed"), "{reason}");
        assert!(
            reason.ends_with("first failure: nucleos-core mod::t1 at core/src/foo.rs:12"),
            "{reason}"
        );
    }

    #[test]
    fn a_slow_green_run_is_stopped_for_its_pace() {
        let reason = verdict(&paced(1000, 300.0, 100.0), &Limits::default())
            .expect("a slow run")
            .reason;
        assert!(
            reason.starts_with("gate stopped: 33% of normal speed ("),
            "{reason}"
        );
        assert!(!reason.contains("failed"), "{reason}");
        // Just above the line (40% of normal speed = 2.5x as long) is fine.
        assert_eq!(
            verdict(&paced(1000, 240.0, 100.0), &Limits::default()),
            None
        );
    }

    #[test]
    fn the_pace_rule_needs_enough_tests_with_a_history() {
        let limits = Limits::default();
        // Slow, but only 50 known tests, or only 5 expected seconds: not enough to say.
        assert_eq!(verdict(&paced(50, 300.0, 100.0), &limits), None);
        let mut few = paced(1000, 30.0, 10.0);
        assert_eq!(verdict(&few, &limits), None);
        few.pace.expected = 20.0;
        few.pace.actual = 60.0;
        assert!(verdict(&few, &limits).is_some());
    }

    #[test]
    fn nothing_is_said_before_the_warm_up() {
        let limits = Limits::default();
        // Everything fails, but only 100 tests in 2 minutes.
        assert_eq!(verdict(&sample(100, 100, 2), &limits), None);
        // Ten minutes in, but under the 30-test floor.
        assert_eq!(verdict(&sample(20, 20, 10), &limits), None);
        // 500 tests count as warm whatever the clock says.
        assert!(verdict(&sample(500, 400, 1), &limits).is_some());
        // Five minutes with 100 tests is warm.
        assert!(verdict(&sample(100, 90, 5), &limits).is_some());
    }

    #[test]
    fn with_no_history_only_the_failure_ratio_applies() {
        let limits = Limits::default();
        assert_eq!(verdict(&sample(1000, 0, 60), &limits), None);
        let reason = verdict(&sample(1000, 300, 60), &limits)
            .expect("30% failed")
            .reason;
        assert_eq!(reason, "gate stopped: 30% of 1000 tests failed");
        assert_eq!(verdict(&sample(1000, 200, 60), &limits), None);
    }

    #[test]
    fn a_retry_counts_its_test_once_and_other_runners_say_nothing() {
        let mut parser = Parser::default();
        assert!(parser.feed(&status("TRY 1 FAIL", 1, 10, "a::b")));
        assert!(parser.feed(&status("TRY 2 FAIL", 1, 10, "a::b")));
        assert!(parser.feed(&status("FAIL", 1, 10, "a::b")));
        assert!(parser.feed(&status("PASS", 2, 10, "a::c")));
        assert!(!parser.feed("        SLOW [>  60.000s] (  3/10) nucleos-core a::d"));
        assert!(!parser.feed("      START nucleos-core a::d"));
        assert!(!parser.feed(" RUN  v4.0.1 C:/repo/shell"));
        assert!(!parser.feed(" ✓ src/app.test.tsx (12 tests) 340ms"));
        let seen = parser.sample(MINUTE);
        assert_eq!((seen.done, seen.failed), (2, 1));
        assert_eq!(
            seen.first_failure,
            Some(("nucleos-core a::b".to_owned(), None))
        );
    }

    #[test]
    fn a_test_that_fails_then_passes_on_retry_is_no_failure() {
        // Fails on the old parser: `TRY 1 FAIL` stayed in `failed` and set `first_failure`.
        let mut parser = Parser::default();
        parser.feed(&status("TRY 1 FAIL", 1, 10, "a::b"));
        parser.feed("thread 'a::b' panicked at core/src/foo.rs:1:1:");
        parser.feed(&status("TRY 2 PASS", 1, 10, "a::b"));
        let seen = parser.sample(MINUTE);
        assert_eq!((seen.done, seen.failed, seen.first_failure), (1, 0, None));
        // The same through nextest's `FLAKY` line, and the first failure passes on to the next one.
        parser.feed(&status("TRY 1 FAIL", 2, 10, "a::c"));
        parser.feed(&status("TRY 1 FAIL", 3, 10, "a::d"));
        parser.feed(&format!(
            "       FLAKY 2/2 [   0.5s] (    2/10) nucleos-core {}",
            "a::c"
        ));
        let seen = parser.sample(MINUTE);
        assert_eq!(seen.failed, 1);
        assert_eq!(
            seen.first_failure,
            Some(("nucleos-core a::d".to_owned(), None))
        );
        // A retried pass is no sample of how long the test takes; a plain pass is.
        let mut parser = Parser::default();
        parser.feed(&timed("PASS", 1, 10, "a", 1.5));
        parser.feed(&timed("TRY 2 PASS", 2, 10, "b", 9.0));
        parser.feed("        SLOW [>  60.000s] (  3/10) nucleos-core c");
        assert_eq!(parser.observed, vec![("nucleos-core a".to_owned(), 1.5)]);
    }

    /// A `gate-logs/` directory inside its own root, so the durations file lands in the root.
    fn logs_dir() -> (tempfile::TempDir, PathBuf) {
        let root = tempfile::tempdir().unwrap();
        let logs = root.path().join("gate-logs");
        std::fs::create_dir_all(&logs).unwrap();
        (root, logs)
    }

    const GREEN: &str = "     Summary [  60.000s] 600 tests run: 600 passed, 3 skipped";

    /// 50 long tests (60 s each) and 950 short ones (0.2 s each): the profile of a whole suite.
    fn record_profile(logs: &Path) {
        let mut profile = Vec::new();
        for n in 0..1000u64 {
            let (name, secs) = if n < 50 {
                (format!("nucleos-core long{n}"), 60.0)
            } else {
                (format!("nucleos-core short{n}"), 0.2)
            };
            profile.push((name, secs));
        }
        pace::record(logs, "core__test", &profile);
    }

    /// Feeds the first 500 tests of a run (the 50 long ones first, as nextest starts them), each
    /// `factor` times as slow as its profile.
    fn feed_first_500(tracker: &mut Tracker, factor: f64, at: Instant) {
        for n in 0..500u64 {
            let (name, secs) = if n < 50 {
                (format!("long{n}"), 60.0)
            } else {
                (format!("short{n}"), 0.2)
            };
            tracker.line(&timed("PASS", n + 1, 16728, &name, secs * factor), at);
        }
    }

    #[test]
    fn long_tests_first_do_not_look_like_a_slow_run() {
        // Fails on the old rule: 500 tests in 10 minutes is ~50 per minute, far under 40% of the
        // ~800 per minute of a whole-suite run, though every test took exactly its usual time.
        let (_root, logs) = logs_dir();
        record_profile(&logs);
        let start = Instant::now();
        let mut tracker = Tracker::with(Limits::default(), true);
        tracker.set_logs(logs);
        tracker.line("=== core: test ===", start);
        feed_first_500(&mut tracker, 1.0, start);
        assert_eq!(tracker.check(start + MINUTE * 10), None);
        // Even after the clock runs far on: only the tests' own durations are compared.
        assert_eq!(tracker.check(start + MINUTE * 90), None);
    }

    #[test]
    fn a_uniformly_slow_run_is_stopped_whatever_the_order_and_names_no_failure() {
        let (_root, logs) = logs_dir();
        record_profile(&logs);
        let start = Instant::now();
        let mut tracker = Tracker::with(Limits::default(), true);
        tracker.set_logs(logs);
        tracker.line("=== core: test ===", start);
        // A flaky test must not turn the pace stop into a red.
        tracker.line(&timed("TRY 1 FAIL", 1, 16728, "long0", 5.0), start);
        tracker.line(&timed("TRY 2 PASS", 1, 16728, "long0", 5.0), start);
        feed_first_500(&mut tracker, 3.0, start);
        let reason = tracker.check(start + MINUTE * 10).expect("3x slower");
        assert!(
            reason.starts_with("gate stopped: 33% of normal speed ("),
            "{reason}"
        );
        assert!(!reason.contains("failed"), "{reason}");
        assert!(!reason.contains("first failure"), "{reason}");
    }

    #[test]
    fn the_tracker_records_a_green_step_when_nextest_prints_its_summary() {
        let (root, logs) = logs_dir();
        let start = Instant::now();
        let mut tracker = Tracker::with(Limits::default(), true);
        tracker.set_logs(logs.clone());
        tracker.line("=== core: test ===", start);
        tracker.line(&timed("PASS", 1, 600, "a", 2.0), start);
        tracker.line(GREEN, start);
        assert!(root.path().join("gate-durations.json").is_file());
        let map = pace::expected(&logs, "core__test").unwrap();
        assert_eq!(map.get("nucleos-core a"), Some(&2.0));
        // A red summary records nothing more.
        tracker.line("=== core: test ===", start);
        tracker.line(&timed("PASS", 1, 600, "b", 2.0), start);
        tracker.line(
            "     Summary [ 60.000s] 600 tests run: 599 passed, 1 failed",
            start,
        );
        assert!(
            !pace::expected(&logs, "core__test")
                .unwrap()
                .contains_key("nucleos-core b")
        );
    }

    #[test]
    fn the_tracker_forgets_a_step_at_the_next_one_and_never_judges_a_finished_one() {
        let (_root, logs) = logs_dir();
        record_profile(&logs);
        let start = Instant::now();
        let mut tracker = Tracker::with(Limits::default(), true);
        tracker.set_logs(logs);
        tracker.line("\n", start);
        tracker.line("=== core: test ===", start);
        feed_first_500(&mut tracker, 3.0, start);
        let late = start + MINUTE * 10;
        assert!(tracker.check(late).is_some());
        tracker.line("=== shell: test ===", late);
        assert_eq!(tracker.check(late + MINUTE * 30), None);
        tracker.line("=== core: test ===", late);
        tracker.line(&status("PASS", 1, 10, "a"), late);
        tracker.line("     Summary [ 600.000s] 10 tests run: 10 passed", late);
        assert_eq!(tracker.check(late + MINUTE * 90), None);
    }

    #[test]
    fn a_disabled_tracker_says_nothing() {
        let start = Instant::now();
        let mut tracker = Tracker::with(Limits::default(), false);
        for n in 1..=600u64 {
            tracker.line(&status("FAIL", n, 600, &format!("t{n}")), start);
        }
        assert_eq!(tracker.check(start + MINUTE * 30), None);
    }
}
