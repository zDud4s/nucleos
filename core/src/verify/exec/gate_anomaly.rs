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
//! * the tests per minute are below 40% of the median of the last green runs of the same step.
//!
//! The normal pace is the daemon's own: when a step ends with an all-passed nextest summary of
//! enough tests, [`Tracker`] appends its rate to `gate-rates.json` (beside the `gate-logs/`
//! directory, the last `BASELINE_RUNS` per step). `gates.sh` prunes `gate-logs/` across all steps,
//! so a scan of those logs is only the fallback.
//!
//! Neither rule speaks before a warm-up (500 tests done or five minutes, and never under 30 tests),
//! and with no green run to compare with only the failure ratio applies. Only nextest status lines
//! (`PASS [ 1.2s] (12/16728) crate path::test`) are understood, so any other runner, and a step with
//! no such line, is never judged. `NUCLEOS_GATE_ANOMALY=0` turns the whole rule off.

use std::collections::{BTreeMap, HashSet};
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// Failing share of the tests done above which a step is doomed.
const FAIL_RATIO: f64 = 0.20;
/// Share of the normal tests per minute below which a step is doomed.
const SPEED_RATIO: f64 = 0.40;
/// Tests done after which the rules speak.
const WARM_TESTS: u64 = 500;
/// Minutes (as seconds) after which the rules speak, once `MIN_TESTS` are done.
const WARM_SECS: u64 = 5 * 60;
/// No verdict on fewer tests than this, however long they took: a handful of slow ones says nothing.
const MIN_TESTS: u64 = 30;
/// How many earlier green runs make the baseline.
const BASELINE_RUNS: usize = 10;
/// A green log of fewer tests is a narrowed re-run, not a measure of the suite.
const BASELINE_MIN_TESTS: u64 = 500;
/// How many finished logs of the step are looked at, newest first, to find `BASELINE_RUNS` usable.
const BASELINE_SCAN: usize = 40;
/// How much of a finished log's end is read: nextest's `Summary` line is the last thing it prints.
const SUMMARY_TAIL: u64 = 32 * 1024;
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
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            fail_ratio: FAIL_RATIO,
            speed_ratio: SPEED_RATIO,
            warm_tests: WARM_TESTS,
            warm_secs: WARM_SECS,
            min_tests: MIN_TESTS,
        }
    }
}

impl Limits {
    /// The defaults, with `NUCLEOS_GATE_ANOMALY_{FAIL_PCT,SPEED_PCT,WARM_TESTS,WARM_SECS,MIN_TESTS}`
    /// applied when set to a positive number.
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
}

/// Why a step is doomed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Anomaly {
    pub reason: String,
}

fn percent(ratio: f64) -> u64 {
    (ratio * 100.0).round().max(0.0) as u64
}

/// `Some` when the step should be stopped. `baseline` is the normal tests per minute, if known.
pub(super) fn verdict(sample: &Sample, baseline: Option<f64>, limits: &Limits) -> Option<Anomaly> {
    if !limits.warm(sample) {
        return None;
    }
    let done = sample.done as f64;
    let minutes = sample.elapsed.as_secs_f64() / 60.0;
    let rate = (minutes > 0.0).then(|| done / minutes);
    let speed = match (rate, baseline) {
        (Some(rate), Some(normal)) if normal > 0.0 => Some((rate, normal)),
        _ => None,
    };
    let too_many_failures = sample.failed as f64 / done > limits.fail_ratio;
    let too_slow = speed.is_some_and(|(rate, normal)| rate < normal * limits.speed_ratio);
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
    if let Some((rate, normal)) = speed {
        let share = percent(rate / normal);
        if too_slow && !too_many_failures {
            parts.push(format!(
                "{share}% of normal speed ({rate:.0} against {normal:.0} tests/min, {} tests done)",
                sample.done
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
}

/// `PASS [ 1.234s] (123/16728) crate path::test`, optionally led by `TRY 2 `. Anything else (`SLOW`,
/// `START`, the output of a test, another runner's line) is not a status.
fn parse_status(line: &str) -> Option<Status> {
    let mut rest = line.trim();
    if let Some(after) = rest.strip_prefix("TRY ") {
        rest = after
            .trim_start()
            .trim_start_matches(|c: char| c.is_ascii_digit())
            .trim_start();
    }
    let (word, after) = rest.split_once(char::is_whitespace)?;
    let failed = match word {
        "PASS" => false,
        "FAIL" | "TIMEOUT" | "EXECFAIL" | "SIGABRT" | "SIGSEGV" | "SIGKILL" | "SIGTERM" => true,
        _ => return None,
    };
    let after = after.trim_start().strip_prefix('[')?;
    let (_, after) = after.split_once(']')?;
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
    })
}

/// Reads a step's lines one at a time.
#[derive(Default)]
pub(super) struct Parser {
    done: u64,
    failed: HashSet<String>,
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
        if status.failed && self.failed.insert(status.name.clone()) && self.first_failure.is_none()
        {
            self.first_failure = Some(status.name);
            self.scan_left = LOCATION_SCAN;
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

/// Tests per minute of a finished run, from nextest's `Summary [ 3480.512s] 16728 tests run: ...`.
fn summary_rate(text: &str) -> Option<f64> {
    let line = text.lines().rev().find(|line| line.contains("Summary ["))?;
    let (_, after) = line.split_once("Summary [")?;
    let (secs, after) = after.split_once(']')?;
    let secs: f64 = secs.trim().trim_end_matches('s').trim().parse().ok()?;
    let mut words = after.split_whitespace();
    let tests: u64 = words.next()?.parse().ok()?;
    if !matches!(words.next()?, "test" | "tests") || tests < BASELINE_MIN_TESTS || secs <= 0.0 {
        return None;
    }
    Some(tests as f64 / secs * 60.0)
}

fn median(mut rates: Vec<f64>) -> Option<f64> {
    if rates.is_empty() {
        return None;
    }
    rates.sort_by(f64::total_cmp);
    let middle = rates.len() / 2;
    Some(if rates.len() % 2 == 1 {
        rates[middle]
    } else {
        (rates[middle - 1] + rates[middle]) / 2.0
    })
}

fn tail_of(path: &Path) -> Option<String> {
    let mut file = std::fs::File::open(path).ok()?;
    let len = file.metadata().ok()?.len();
    file.seek(SeekFrom::Start(len.saturating_sub(SUMMARY_TAIL)))
        .ok()?;
    let mut bytes = Vec::new();
    file.take(SUMMARY_TAIL).read_to_end(&mut bytes).ok()?;
    Some(String::from_utf8_lossy(&bytes).into_owned())
}

/// The daemon's own record of recent green rates, beside `gate-logs/`.
fn rates_path(dir: &Path) -> Option<PathBuf> {
    Some(dir.parent()?.join("gate-rates.json"))
}

/// Every step's recorded rates; empty on a missing or corrupted file.
fn read_rates(path: &Path) -> Option<BTreeMap<String, Vec<f64>>> {
    let text = std::fs::read_to_string(path).ok()?;
    serde_json::from_str(&text).ok()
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

/// Appends the rate of a finished green step to `gate-rates.json`, keeping the last
/// `BASELINE_RUNS` per step. Fail-open: any IO or parse problem records nothing.
pub(super) fn record_summary(dir: &Path, label: &str, summary: &str) {
    if !summary_all_passed(summary) {
        return;
    }
    let Some(rate) = summary_rate(summary) else {
        return;
    };
    let Some(path) = rates_path(dir) else {
        return;
    };
    // A corrupted file starts over; a missing one is the first run.
    let mut all: BTreeMap<String, Vec<f64>> = std::fs::read_to_string(&path)
        .ok()
        .and_then(|text| serde_json::from_str(&text).ok())
        .unwrap_or_default();
    let rates = all.entry(label.to_owned()).or_default();
    rates.push(rate);
    if rates.len() > BASELINE_RUNS {
        let extra = rates.len() - BASELINE_RUNS;
        rates.drain(..extra);
    }
    let Ok(json) = serde_json::to_string(&all) else {
        return;
    };
    let temp = path.with_extension("json.tmp");
    if std::fs::write(&temp, json).is_ok() && std::fs::rename(&temp, &path).is_err() {
        let _ = std::fs::remove_file(&temp);
    }
}

/// The normal tests per minute of step `label` (already sanitized): the median of the daemon's
/// recorded rates (`gate-rates.json`), else of the newest green logs in `dir` (`gate-logs/`, not
/// its `failed/` or `running/` subdirectories). `None` when neither is usable.
pub(super) fn baseline_rate(dir: &Path, label: &str) -> Option<f64> {
    let recorded = rates_path(dir)
        .and_then(|path| read_rates(&path))
        .and_then(|mut all| all.remove(label))
        .map(|rates| {
            rates
                .into_iter()
                .filter(|rate| rate.is_finite() && *rate > 0.0)
                .collect::<Vec<f64>>()
        })
        .and_then(median);
    recorded.or_else(|| baseline_from_logs(dir, label))
}

fn baseline_from_logs(dir: &Path, label: &str) -> Option<f64> {
    let suffix = format!("-{label}.log");
    let mut names: Vec<String> = std::fs::read_dir(dir)
        .ok()?
        .filter_map(Result::ok)
        .filter_map(|entry| entry.file_name().into_string().ok())
        .filter(|name| name.ends_with(&suffix))
        .collect();
    // The UTC stamp leads the name, so newest first is reverse name order.
    names.sort_unstable_by(|a, b| b.cmp(a));
    let rates: Vec<f64> = names
        .iter()
        .take(BASELINE_SCAN)
        .filter_map(|name| summary_rate(&tail_of(&dir.join(name))?))
        .take(BASELINE_RUNS)
        .collect();
    median(rates)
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
    /// Read once per step, at the first moment a verdict is possible.
    baseline: Option<Option<f64>>,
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
            baseline: None,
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
                && let (Some(dir), Some(label)) = (&self.logs, &self.label)
            {
                record_summary(dir, &sanitize_label(label), text);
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
        let sample = self.parser.sample(now.saturating_duration_since(first));
        if !self.limits.warm(&sample) {
            return None;
        }
        if self.baseline.is_none() {
            self.baseline = Some(match (&self.logs, &self.label) {
                (Some(dir), Some(label)) => baseline_rate(dir, &sanitize_label(label)),
                _ => None,
            });
        }
        verdict(&sample, self.baseline.flatten(), &self.limits).map(|anomaly| anomaly.reason)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MINUTE: Duration = Duration::from_secs(60);

    fn status(word: &str, n: u64, total: u64, name: &str) -> String {
        format!("        {word} [   0.010s] ({n:>5}/{total}) nucleos-core {name}")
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
        }
    }

    #[test]
    fn a_normal_run_is_never_stopped() {
        let normal = sample(1500, 0, 5);
        assert_eq!(verdict(&normal, Some(290.0), &Limits::default()), None);
        // A few flaky retries are not a doomed gate.
        assert_eq!(
            verdict(&sample(1500, 12, 5), Some(290.0), &Limits::default()),
            None
        );
    }

    #[test]
    fn an_incident_like_run_is_stopped_for_its_failure_ratio_and_names_the_first_failure() {
        let mut parser = Parser::default();
        // 74 of every 100 tests fail, so tests numbered 0..=73 mod 100 do.
        feed_run(&mut parser, 2100, 74);
        let seen = parser.sample(MINUTE * 25);
        assert_eq!(seen.done, 2100);
        assert_eq!(seen.failed, 1554);
        let reason = verdict(&seen, Some(290.0), &Limits::default())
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
    fn a_slow_green_run_is_stopped_for_its_throughput() {
        let reason = verdict(&sample(1000, 0, 20), Some(290.0), &Limits::default())
            .expect("a slow run")
            .reason;
        assert!(
            reason.starts_with("gate stopped: 17% of normal speed"),
            "{reason}"
        );
        assert!(!reason.contains("failed"), "{reason}");
        // Just above the line (40% of 290 = 116 per minute) is fine.
        assert_eq!(
            verdict(&sample(2400, 0, 20), Some(290.0), &Limits::default()),
            None
        );
    }

    #[test]
    fn nothing_is_said_before_the_warm_up() {
        let limits = Limits::default();
        // Everything fails, but only 100 tests in 2 minutes.
        assert_eq!(verdict(&sample(100, 100, 2), Some(290.0), &limits), None);
        // Ten minutes in, but under the 30-test floor.
        assert_eq!(verdict(&sample(20, 20, 10), Some(290.0), &limits), None);
        // 500 tests count as warm whatever the clock says.
        assert!(verdict(&sample(500, 400, 1), None, &limits).is_some());
        // Five minutes with 100 tests is warm.
        assert!(verdict(&sample(100, 90, 5), None, &limits).is_some());
    }

    #[test]
    fn with_no_baseline_only_the_failure_ratio_applies() {
        let limits = Limits::default();
        assert_eq!(verdict(&sample(1000, 0, 60), None, &limits), None);
        assert_eq!(verdict(&sample(1000, 0, 60), Some(0.0), &limits), None);
        let reason = verdict(&sample(1000, 300, 60), None, &limits)
            .expect("30% failed")
            .reason;
        assert_eq!(reason, "gate stopped: 30% of 1000 tests failed");
        assert_eq!(verdict(&sample(1000, 200, 60), None, &limits), None);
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

    /// A `gate-logs/` directory inside its own root, so `gate-rates.json` lands in the root.
    fn logs_dir() -> (tempfile::TempDir, PathBuf) {
        let root = tempfile::tempdir().unwrap();
        let logs = root.path().join("gate-logs");
        std::fs::create_dir_all(&logs).unwrap();
        (root, logs)
    }

    struct Dir(PathBuf);

    impl Dir {
        fn path(&self) -> &Path {
            &self.0
        }
    }

    const GREEN: &str = "     Summary [  60.000s] 600 tests run: 600 passed, 3 skipped";

    #[test]
    fn a_green_summary_is_recorded_and_read_back_as_the_median() {
        let (root, logs) = logs_dir();
        record_summary(&logs, "core__test", GREEN);
        record_summary(
            &logs,
            "core__test",
            "Summary [ 180.000s] 600 tests run: 600 passed (1 flaky)",
        );
        record_summary(
            &logs,
            "core__test",
            "Summary [ 120.000s] 600 tests run: 600 passed",
        );
        assert!(root.path().join("gate-rates.json").is_file());
        // 600, 300 and 200 tests/min.
        assert_eq!(baseline_rate(&logs, "core__test"), Some(300.0));
        assert_eq!(baseline_rate(&logs, "shell__test"), None);
        assert!(!root.path().join("gate-rates.json.tmp").exists());
    }

    #[test]
    fn only_the_last_baseline_runs_are_kept() {
        let (root, logs) = logs_dir();
        for _ in 0..BASELINE_RUNS {
            record_summary(
                &logs,
                "core__test",
                "Summary [ 600.000s] 600 tests run: 600 passed",
            );
        }
        // Newer, faster runs push the slow ones out.
        for _ in 0..BASELINE_RUNS {
            record_summary(&logs, "core__test", GREEN);
        }
        let all = read_rates(&root.path().join("gate-rates.json")).unwrap();
        assert_eq!(all["core__test"].len(), BASELINE_RUNS);
        assert_eq!(baseline_rate(&logs, "core__test"), Some(600.0));
    }

    #[test]
    fn a_failed_or_narrow_summary_is_not_recorded() {
        let (root, logs) = logs_dir();
        record_summary(
            &logs,
            "core__test",
            "Summary [ 60.000s] 600 tests run: 590 passed, 10 failed, 3 skipped",
        );
        record_summary(
            &logs,
            "core__test",
            "Summary [ 60.000s] 600 tests run: 599 passed, 1 timed out",
        );
        record_summary(
            &logs,
            "core__test",
            "Summary [ 1.000s] 40 tests run: 40 passed",
        );
        record_summary(
            &logs,
            "core__test",
            "Summary [ 60.000s] 600 tests run: 0 passed",
        );
        assert!(!root.path().join("gate-rates.json").exists());
    }

    #[test]
    fn a_corrupted_rates_file_is_no_baseline_and_is_replaced_on_the_next_record() {
        let (root, logs) = logs_dir();
        let file = root.path().join("gate-rates.json");
        std::fs::write(&file, "{ not json").unwrap();
        assert_eq!(baseline_rate(&logs, "core__test"), None);
        record_summary(&logs, "core__test", GREEN);
        assert_eq!(baseline_rate(&logs, "core__test"), Some(600.0));
    }

    #[test]
    fn the_tracker_records_a_green_step_when_nextest_prints_its_summary() {
        let (root, logs) = logs_dir();
        let start = Instant::now();
        let mut tracker = Tracker::with(Limits::default(), true);
        tracker.set_logs(logs.clone());
        tracker.line("=== core: test ===", start);
        tracker.line(&status("PASS", 1, 600, "a"), start);
        tracker.line(GREEN, start);
        assert!(root.path().join("gate-rates.json").is_file());
        assert_eq!(baseline_rate(&logs, "core__test"), Some(600.0));
    }

    #[test]
    fn the_baseline_is_the_median_of_the_green_logs_of_the_same_step() {
        let (_root, dir_path) = logs_dir();
        let dir = Dir(dir_path);
        let log = |stamp: &str, label: &str, summary: &str| {
            std::fs::write(
                dir.path().join(format!("{stamp}-111-{label}.log")),
                format!("noise\n{summary}\n"),
            )
            .unwrap();
        };
        // 600 tests/min, 300/min, 100/min: the median is 300.
        log(
            "20260101T000000Z",
            "core__test",
            "     Summary [  60.000s] 600 tests run: 600 passed",
        );
        log(
            "20260102T000000Z",
            "core__test",
            "     Summary [ 120.000s] 600 tests run: 600 passed",
        );
        log(
            "20260103T000000Z",
            "core__test",
            "     Summary [ 360.000s] 600 tests run: 600 passed",
        );
        // Not this step, a narrowed run, and a log with no summary.
        log(
            "20260104T000000Z",
            "shell__test",
            "     Summary [  10.000s] 9000 tests run: 9000 passed",
        );
        log(
            "20260105T000000Z",
            "core__test",
            "     Summary [   1.000s] 40 tests run: 40 passed",
        );
        log("20260106T000000Z", "core__test", "killed");
        assert_eq!(baseline_rate(dir.path(), "core__test"), Some(300.0));
        assert_eq!(baseline_rate(dir.path(), "site__test"), None);
        assert_eq!(
            baseline_rate(&dir.path().join("missing"), "core__test"),
            None
        );
        assert_eq!(sanitize_label("core: test"), "core__test");
    }

    #[test]
    fn the_tracker_stops_a_doomed_step_and_forgets_it_at_the_next_one() {
        let (_root, logs) = logs_dir();
        let logs = Dir(logs);
        std::fs::write(
            logs.path().join("20260101T000000Z-1-core__test.log"),
            "     Summary [ 3480.000s] 16728 tests run: 16728 passed\n",
        )
        .unwrap();
        let start = Instant::now();
        let mut tracker = Tracker::with(Limits::default(), true);
        tracker.set_logs(logs.path().to_path_buf());
        tracker.line("\n", start);
        tracker.line("=== core: test ===", start);
        for n in 1..=200u64 {
            tracker.line(&status("PASS", n, 16728, &format!("t{n}")), start);
        }
        // 200 tests in 10 minutes against ~288 per minute: far too slow.
        let late = start + MINUTE * 10;
        let reason = tracker.check(late).expect("a slow step");
        assert!(reason.contains("% of normal speed"), "{reason}");
        // The next step starts clean, and a finished step is never judged.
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
