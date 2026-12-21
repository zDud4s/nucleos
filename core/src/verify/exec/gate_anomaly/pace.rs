//! The per-test pace model of the doomed-step rule (`gate_anomaly.rs`).
//!
//! A whole-run tests-per-minute rate is order and scope dependent: `.config/nextest.toml` starts the
//! long tests first, so the first 500 tests of a healthy run are structurally slower than the suite
//! average. This model compares like with like instead. From every green run it keeps, per step and
//! per test, the last few durations nextest printed (`gate-durations.json`, beside `gate-logs/`).
//! While a step runs, [`Pace`] sums the actual durations of the finished tests that have a history
//! and the sums of their expected durations (the median of the stored samples). Their ratio is the
//! slowdown, whatever ran first, whatever was narrowed and however many tests ran in parallel. A
//! test with no history is ignored.

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};

/// How many recent durations of one test make its expectation.
const SAMPLES: usize = 5;
/// Tests kept per step, the longest first: the short ones add nothing to a sum and bloat the file.
const MAX_TESTS: usize = 3000;
/// A test shorter than this (seconds) is not recorded.
const MIN_RECORDED_SECS: f64 = 0.05;

/// Step label, then test name, then its last durations (seconds), oldest first.
type Store = BTreeMap<String, BTreeMap<String, Vec<f64>>>;

/// What a running step measured against its expectations.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub(super) struct Figures {
    /// Finished tests that have an expected duration.
    pub known: u64,
    /// The sum of their actual durations, in seconds.
    pub actual: f64,
    /// The sum of their expected durations, in seconds.
    pub expected: f64,
}

/// The expectations of one step, and how far into the finished tests they were applied.
pub(super) struct Pace {
    expected: HashMap<String, f64>,
    cursor: usize,
    figures: Figures,
}

impl Pace {
    pub(super) fn new(expected: HashMap<String, f64>) -> Self {
        Self {
            expected,
            cursor: 0,
            figures: Figures::default(),
        }
    }

    /// Takes in the tests finished since the last call (`observed` only ever grows).
    pub(super) fn advance(&mut self, observed: &[(String, f64)]) -> Figures {
        for (name, actual) in observed.get(self.cursor..).unwrap_or_default() {
            if let Some(expected) = self.expected.get(name) {
                self.figures.known += 1;
                self.figures.actual += actual;
                self.figures.expected += expected;
            }
        }
        self.cursor = self.cursor.max(observed.len());
        self.figures
    }
}

fn median(mut values: Vec<f64>) -> Option<f64> {
    if values.is_empty() {
        return None;
    }
    values.sort_by(f64::total_cmp);
    let middle = values.len() / 2;
    Some(if values.len() % 2 == 1 {
        values[middle]
    } else {
        (values[middle - 1] + values[middle]) / 2.0
    })
}

fn path_of(dir: &Path) -> Option<PathBuf> {
    Some(dir.parent()?.join("gate-durations.json"))
}

/// The whole file; empty on a missing, corrupted or foreign-format file (the retired
/// `gate-rates.json` is a different file and is never read).
fn read_store(path: &Path) -> Store {
    std::fs::read_to_string(path)
        .ok()
        .and_then(|text| serde_json::from_str(&text).ok())
        .unwrap_or_default()
}

/// The expected duration of every test of step `label` (already sanitized); `None` with no history.
pub(super) fn expected(dir: &Path, label: &str) -> Option<HashMap<String, f64>> {
    let mut store = read_store(&path_of(dir)?);
    let tests = store.remove(label)?;
    let map: HashMap<String, f64> = tests
        .into_iter()
        .filter_map(|(name, samples)| {
            let samples = samples
                .into_iter()
                .filter(|s| s.is_finite() && *s > 0.0)
                .collect();
            median(samples).map(|m| (name, m))
        })
        .collect();
    (!map.is_empty()).then_some(map)
}

/// Folds the durations of a finished green step into `gate-durations.json`. Fail-open: any IO
/// problem records nothing.
pub(super) fn record(dir: &Path, label: &str, observed: &[(String, f64)]) {
    let Some(path) = path_of(dir) else {
        return;
    };
    let mut store = read_store(&path);
    let tests = store.entry(label.to_owned()).or_default();
    for (name, secs) in observed {
        if !secs.is_finite() || *secs < MIN_RECORDED_SECS {
            continue;
        }
        let samples = tests.entry(name.clone()).or_default();
        samples.push((secs * 1000.0).round() / 1000.0);
        if samples.len() > SAMPLES {
            let extra = samples.len() - SAMPLES;
            samples.drain(..extra);
        }
    }
    if tests.len() > MAX_TESTS {
        let mut ranked: Vec<(String, f64)> = tests
            .iter()
            .map(|(name, samples)| (name.clone(), median(samples.clone()).unwrap_or(0.0)))
            .collect();
        ranked.sort_by(|a, b| b.1.total_cmp(&a.1));
        for (name, _) in ranked.into_iter().skip(MAX_TESTS) {
            tests.remove(&name);
        }
    }
    if tests.is_empty() {
        return;
    }
    let Ok(json) = serde_json::to_string(&store) else {
        return;
    };
    let temp = path.with_extension("json.tmp");
    if std::fs::write(&temp, json).is_ok() && std::fs::rename(&temp, &path).is_err() {
        let _ = std::fs::remove_file(&temp);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn logs_dir() -> (tempfile::TempDir, PathBuf) {
        let root = tempfile::tempdir().unwrap();
        let logs = root.path().join("gate-logs");
        std::fs::create_dir_all(&logs).unwrap();
        (root, logs)
    }

    fn run(names: &[(&str, f64)]) -> Vec<(String, f64)> {
        names.iter().map(|(n, s)| ((*n).to_owned(), *s)).collect()
    }

    #[test]
    fn expectations_are_the_median_of_the_last_samples_and_short_tests_are_skipped() {
        let (_root, logs) = logs_dir();
        for secs in [1.0, 3.0, 2.0] {
            record(&logs, "core__test", &run(&[("a", secs), ("tiny", 0.01)]));
        }
        let map = expected(&logs, "core__test").unwrap();
        assert_eq!(map.get("a"), Some(&2.0));
        assert!(!map.contains_key("tiny"));
        assert!(expected(&logs, "shell__test").is_none());
        // Older samples fall out: six more at 10s push the median to 10.
        for _ in 0..SAMPLES {
            record(&logs, "core__test", &run(&[("a", 10.0)]));
        }
        assert_eq!(expected(&logs, "core__test").unwrap().get("a"), Some(&10.0));
    }

    #[test]
    fn the_file_is_bounded_and_keeps_the_longest_tests() {
        let (_root, logs) = logs_dir();
        let mut all = Vec::new();
        for n in 0..MAX_TESTS + 50 {
            all.push((format!("t{n}"), 1.0 + n as f64));
        }
        record(&logs, "core__test", &all);
        let map = expected(&logs, "core__test").unwrap();
        assert_eq!(map.len(), MAX_TESTS);
        assert!(map.contains_key(&format!("t{}", MAX_TESTS + 49)));
        assert!(!map.contains_key("t0"));
    }

    #[test]
    fn a_foreign_or_corrupted_file_is_no_history_and_is_replaced_on_the_next_record() {
        let (root, logs) = logs_dir();
        let file = root.path().join("gate-durations.json");
        std::fs::write(&file, r#"{"core__test":[613.14,855.74]}"#).unwrap();
        assert!(expected(&logs, "core__test").is_none());
        std::fs::write(&file, "{ not json").unwrap();
        record(&logs, "core__test", &run(&[("a", 1.0)]));
        assert_eq!(expected(&logs, "core__test").unwrap().get("a"), Some(&1.0));
        assert!(!root.path().join("gate-durations.json.tmp").exists());
    }

    #[test]
    fn pace_ignores_tests_without_history_and_applies_each_finished_test_once() {
        let mut pace = Pace::new(HashMap::from([
            ("a".to_owned(), 2.0),
            ("b".to_owned(), 4.0),
        ]));
        let mut seen = run(&[("a", 6.0), ("new", 99.0)]);
        let figures = pace.advance(&seen);
        assert_eq!(
            (figures.known, figures.actual, figures.expected),
            (1, 6.0, 2.0)
        );
        seen.push(("b".to_owned(), 4.0));
        let figures = pace.advance(&seen);
        assert_eq!(
            (figures.known, figures.actual, figures.expected),
            (2, 10.0, 6.0)
        );
        assert_eq!(pace.advance(&seen), figures);
    }
}
