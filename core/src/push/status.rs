//! The `push_status` surface: one-line progress events and the final verdict of the last push,
//! kept under `<data dir>/push/` so `nucleos-core --push-status` (and anything else that can read a
//! file) can follow a push run from another shell. A new run starts a fresh pair of files.

use super::engine::{Outcome, Report};
use std::io::Write;
use std::path::{Path, PathBuf};

const EVENTS: &str = "events.log";
const VERDICT: &str = "verdict.json";

/// Where the last push's status lives.
pub fn dir_in(data_dir: &Path) -> PathBuf {
    data_dir.join("push")
}

pub fn outcome_word(outcome: Outcome) -> &'static str {
    match outcome {
        Outcome::Pushed => "pushed",
        Outcome::Stopped => "stopped",
        Outcome::Escalated => "escalated",
    }
}

#[derive(Clone)]
pub struct Sink {
    dir: PathBuf,
}

impl Sink {
    /// Starts a new run: clears the previous run's events and verdict.
    pub fn start(dir: PathBuf) -> Self {
        let _ = std::fs::create_dir_all(&dir);
        let _ = std::fs::remove_file(dir.join(VERDICT));
        let _ = std::fs::write(dir.join(EVENTS), "");
        Self { dir }
    }

    /// One progress line, to the file and to stderr. Best effort: status must never fail a push.
    pub fn event(&self, line: &str) {
        eprintln!("push: {line}");
        if let Ok(mut file) = std::fs::OpenOptions::new()
            .append(true)
            .create(true)
            .open(self.dir.join(EVENTS))
        {
            let _ = writeln!(file, "{line}");
        }
    }

    pub fn finish(&self, report: &Report) {
        let body = serde_json::json!({
            "verdict": outcome_word(report.outcome),
            "frozen": report.frozen,
            "tip": report.tip,
            "fix_rounds": report.fix_rounds,
            "detail": report.detail,
        });
        let _ = std::fs::write(self.dir.join(VERDICT), body.to_string());
    }
}

/// What `--push-status` prints: the events so far, then the verdict, or `running` without one.
pub fn read(dir: &Path) -> Option<String> {
    let events = std::fs::read_to_string(dir.join(EVENTS)).ok()?;
    let mut out = events;
    match std::fs::read_to_string(dir.join(VERDICT)) {
        Ok(verdict) => {
            out.push_str(&format!("verdict: {verdict}\n"));
        }
        Err(_) => out.push_str("verdict: running (none yet)\n"),
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn events_then_verdict_round_trip_and_a_new_run_starts_clean() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = dir_in(tmp.path());
        let sink = Sink::start(dir.clone());
        sink.event("freeze master -> abc");
        assert!(read(&dir).unwrap().contains("running"));
        sink.finish(&Report {
            outcome: Outcome::Pushed,
            frozen: "abc".into(),
            tip: "abc".into(),
            fix_rounds: 0,
            detail: "ok".into(),
        });
        let text = read(&dir).unwrap();
        assert!(text.contains("freeze master") && text.contains("\"verdict\":\"pushed\""));
        let _again = Sink::start(dir.clone());
        assert!(!read(&dir).unwrap().contains("freeze"));
    }

    #[test]
    fn no_run_yet_reads_as_none() {
        let tmp = tempfile::tempdir().unwrap();
        assert!(read(&dir_in(tmp.path())).is_none());
    }
}
