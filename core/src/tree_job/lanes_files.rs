//! The files the daemon and the lane broker (`scripts/heavy.py`) exchange, in heavy.py's state
//! directory: `lanes.json` and `lane_trees.json` are read, `lanes_active.json` is written, and a
//! stale `lanes.json` is refreshed with a one-shot `heavy.py --lanes-probe`. Everything fails open:
//! an unreadable, missing or old file falls back to the fixed lane count, and nothing blocks on one.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde_json::Value;

use crate::execution::capacity_auto::{STALE_SECS, probe_script};
use crate::execution::lanes::{LANE_WEIGHT_DEFAULT, lane_count};

/// Lanes admitted when the broker's `lanes.json` says nothing usable.
pub(super) const LANE_COUNT_FALLBACK: i64 = 2;
/// Seconds a tree keeps its lane without asking the broker for anything.
pub(super) const LANE_IDLE_SECS: f64 = 1800.0;
/// Age past which `lanes.json` is refreshed with a probe.
const PROBE_AFTER_SECS: f64 = 10.0;
const PROBE_TIMEOUT: Duration = Duration::from_secs(20);

#[cfg(test)]
thread_local! {
    static TEST_DIR: std::cell::RefCell<Option<PathBuf>> = const { std::cell::RefCell::new(None) };
}

/// Points this test thread's lane files at `dir`; without it a test is not lane-gated.
#[cfg(test)]
pub(super) fn set_test_dir(dir: Option<PathBuf>) {
    TEST_DIR.with(|slot| *slot.borrow_mut() = dir);
}

/// The broker's state directory. Never the real one in tests.
pub(super) fn state_dir() -> Option<PathBuf> {
    #[cfg(test)]
    {
        TEST_DIR.with(|slot| slot.borrow().clone())
    }
    #[cfg(not(test))]
    {
        crate::execution::capacity_auto::heavy_state_dir()
    }
}

pub(super) fn epoch_now() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0.0, |elapsed| elapsed.as_secs_f64())
}

/// How many lanes there are now, and what the broker said.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Config {
    pub lanes: i64,
    pub broker: Option<i64>,
}

/// The lane configuration, or `None` where lanes do not apply (a test that set no directory).
pub(super) fn current() -> Option<Config> {
    let dir = state_dir();
    if cfg!(test) && dir.is_none() {
        return None;
    }
    Some(config_at(dir.as_deref(), epoch_now()))
}

/// The JSON object in `dir/name` when it was written within [`STALE_SECS`] of `now`.
fn fresh(dir: Option<&Path>, name: &str, now: f64) -> Option<Value> {
    let text = std::fs::read_to_string(dir?.join(name)).ok()?;
    let value: Value = serde_json::from_str(&text).ok()?;
    let age = now - value["ts"].as_f64()?;
    (-1.0..=STALE_SECS).contains(&age).then_some(value)
}

fn config_at(dir: Option<&Path>, now: f64) -> Config {
    let fallback = Config {
        lanes: LANE_COUNT_FALLBACK,
        broker: None,
    };
    let Some(file) = fresh(dir, "lanes.json", now) else {
        return fallback;
    };
    let broker = file["lane_count"].as_i64();
    let Some(capacity) = file["capacity"].as_i64() else {
        return Config { broker, ..fallback };
    };
    let weight = file["lane_weight"].as_i64().unwrap_or(LANE_WEIGHT_DEFAULT);
    let vip = file["vip_weight"].as_i64().unwrap_or(0);
    let mode = file["mode"].as_str().unwrap_or_default();
    Config {
        lanes: lane_count(capacity, Some(weight), vip, mode, None).0,
        broker,
    }
}

/// What the broker knows about one tree.
#[derive(Debug, Clone, Copy, Default)]
pub(super) struct TreeUse {
    pub last_request: Option<f64>,
    /// The tree holds or has queued a request.
    pub busy: bool,
}

/// `lane_trees.json`. `fresh` is false when it is stale or missing: no lane is then released for
/// idleness.
#[derive(Debug, Default)]
pub(super) struct Trees {
    pub fresh: bool,
    pub idle_secs: f64,
    pub trees: HashMap<String, TreeUse>,
}

pub(super) fn trees(now: f64) -> Trees {
    trees_at(state_dir().as_deref(), now)
}

fn trees_at(dir: Option<&Path>, now: f64) -> Trees {
    let Some(file) = fresh(dir, "lane_trees.json", now) else {
        return Trees::default();
    };
    let trees = file["trees"]
        .as_object()
        .into_iter()
        .flatten()
        .map(|(id, tree)| {
            let usage = TreeUse {
                last_request: tree["last_request"].as_f64(),
                busy: tree["busy"].as_bool() == Some(true),
            };
            (id.clone(), usage)
        })
        .collect();
    Trees {
        fresh: true,
        idle_secs: file["lane_idle_s"].as_f64().unwrap_or(LANE_IDLE_SECS),
        trees,
    }
}

/// Writes `lanes_active.json` whole (tmp, then rename). Best effort, logged.
pub(super) fn write_active(trees: Vec<Value>, waiting: usize) {
    let Some(dir) = state_dir() else { return };
    let body = serde_json::json!({
        "v": 1,
        "ts": epoch_now(),
        "trees": trees,
        "waiting": waiting,
    });
    let tmp = dir.join("lanes_active.json.tmp");
    // The directory is the broker's to create: until it does, there is no reader either.
    let written = std::fs::write(&tmp, body.to_string())
        .and_then(|()| std::fs::rename(&tmp, dir.join("lanes_active.json")));
    if let Err(error) = written {
        tracing::warn!(%error, "could not write lanes_active.json");
    }
}

/// Runs `heavy.py --lanes-probe` in the background when `lanes.json` is older than
/// [`PROBE_AFTER_SECS`]; one at a time. Never in tests.
pub(super) fn probe_if_stale() {
    static RUNNING: AtomicBool = AtomicBool::new(false);
    if cfg!(test) {
        return;
    }
    let age = state_dir()
        .and_then(|dir| std::fs::read_to_string(dir.join("lanes.json")).ok())
        .and_then(|text| serde_json::from_str::<Value>(&text).ok())
        .and_then(|value| value["ts"].as_f64())
        .map(|ts| epoch_now() - ts);
    if age.is_some_and(|age| age <= PROBE_AFTER_SECS) {
        return;
    }
    let Some(script) = probe_script() else { return };
    if RUNNING.swap(true, Ordering::SeqCst) {
        return;
    }
    tokio::spawn(async move {
        let mut command = tokio::process::Command::new("python");
        command
            .arg(script)
            .arg("--lanes-probe")
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .kill_on_drop(true);
        #[cfg(windows)]
        command.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
        if !matches!(
            tokio::time::timeout(PROBE_TIMEOUT, command.status()).await,
            Ok(Ok(status)) if status.success()
        ) {
            tracing::debug!("lanes probe did not succeed; keeping the fixed lane count");
        }
        RUNNING.store(false, Ordering::SeqCst);
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fallback() -> Config {
        Config {
            lanes: LANE_COUNT_FALLBACK,
            broker: None,
        }
    }

    #[test]
    fn stale_missing_or_broken_files_fail_open() {
        let dir = tempfile::tempdir().unwrap();
        let at = |now| config_at(Some(dir.path()), now);
        assert_eq!(config_at(None, 100.0), fallback());
        assert_eq!(at(100.0), fallback(), "missing");
        assert!(!trees_at(Some(dir.path()), 100.0).fresh);

        std::fs::write(dir.path().join("lanes.json"), "not json").unwrap();
        assert_eq!(at(100.0), fallback(), "unreadable");

        let body = r#"{"v":1,"ts":100.0,"capacity":20,"lane_weight":2,"vip_weight":0,"mode":"","lane_count":7}"#;
        std::fs::write(dir.path().join("lanes.json"), body).unwrap();
        assert_eq!(at(131.0), fallback(), "stale");
        assert_eq!(at(101.0).broker, Some(7));
        assert_eq!(at(101.0).lanes, lane_count(20, Some(2), 0, "", None).0);
    }
}
