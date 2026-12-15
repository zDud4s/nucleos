//! §spec 2026-11-28-limites-auto-capacidade-design (history-ok: the spec's name)
//!
//! Auto capacity limits, daemon side: a concurrency number in mode `auto` floats between its
//! configured value (the floor) and a hardware ceiling `H` (`admission::capacity_for_cores`),
//! following the live slack `f` the heavy broker measures and writes to `<heavy dir>/headroom.json`.
//!
//! The decision function (`step`) is shared BY CONTRACT with the broker's Python
//! (`scripts/heavy_cost.py` `auto_step`) through `core/tests/vectors/capacity_auto.json`, read by
//! both test suites. The state lives in memory, advanced by the scheduler loop (`tick`), and starts
//! at the fixed value after a restart. Every failure (no snapshot, stale, corrupt, divergent, probe
//! failed) answers the fixed value: never 1, never unbounded.

use crate::execution::admission::capacity_for_cores;
use serde::Serialize;
use sqlx::SqlitePool;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// A snapshot older than this is unreadable, as in the broker (`AUTO_STALE_S`).
pub const STALE_SECS: f64 = 30.0;
pub const TAU_S: f64 = 90.0;
pub const RISE_INTERVAL_S: f64 = 30.0;
pub const RISE_F: f64 = 0.5;
pub const FALL_F: f64 = 0.3;
const HEADROOM_NAME: &str = "headroom.json";
/// A live value nobody advanced for this long (the loop stalled) answers the fixed value.
const LIVE_TTL: Duration = Duration::from_secs(120);
/// How long one `heavy.py probe` may take before it counts as failed.
const PROBE_TIMEOUT: Duration = Duration::from_secs(20);

/// The global numbers, as keys of the live state. A per-project override is `slots:<project>`.
pub const SLOTS: &str = "slots";
pub const TOTAL: &str = "total";
pub const WAVE_WORKERS: &str = "wave_workers";

pub fn project_key(project_id: &str) -> String {
    format!("{SLOTS}:{project_id}")
}

/// One number's controller parameters.
#[derive(Debug, Clone, Copy, PartialEq, serde::Deserialize)]
pub struct Params {
    pub fixed: i64,
    #[serde(rename = "H")]
    pub h: i64,
    #[serde(default = "tau")]
    pub tau_s: f64,
    #[serde(default = "rise_interval")]
    pub rise_interval_s: f64,
    #[serde(default = "rise")]
    pub rise_f: f64,
    #[serde(default = "fall")]
    pub fall_f: f64,
}

fn tau() -> f64 {
    TAU_S
}
fn rise_interval() -> f64 {
    RISE_INTERVAL_S
}
fn rise() -> f64 {
    RISE_F
}
fn fall() -> f64 {
    FALL_F
}

impl Params {
    pub fn new(fixed: i64, h: i64) -> Self {
        Self {
            fixed,
            h,
            tau_s: TAU_S,
            rise_interval_s: RISE_INTERVAL_S,
            rise_f: RISE_F,
            fall_f: FALL_F,
        }
    }
}

/// One number's controller state. `t`, `calm_since` and `last_change` are epoch seconds.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct State {
    pub value: i64,
    pub ema: Option<f64>,
    pub t: Option<f64>,
    pub calm_since: Option<f64>,
    pub last_change: Option<f64>,
    pub reason: String,
}

impl State {
    pub fn new(fixed: i64) -> Self {
        Self {
            value: fixed,
            ema: None,
            t: None,
            calm_since: None,
            last_change: None,
            reason: "start".to_owned(),
        }
    }
}

/// `floor(x + 0.5)`: half rounds up, as the broker's `auto_rnd`.
pub fn rnd(x: f64) -> i64 {
    (x + 0.5).floor() as i64
}

/// `max(fixed, min(h, rnd(h * ema)))`.
pub fn target(fixed: i64, h: i64, ema: f64) -> i64 {
    fixed.max(h.min(rnd(h as f64 * ema)))
}

/// Advances one tick and returns the new state (the broker's `auto_step`). `f` None or not finite:
/// the fixed value and a reset state.
pub fn step(state: Option<&State>, p: &Params, t: f64, f: Option<f64>) -> State {
    let fixed = p.fixed;
    let top = fixed.max(p.h);
    let f = match f {
        Some(f) if f.is_finite() && t.is_finite() => f.clamp(0.0, 1.0),
        _ => {
            return State {
                reason: "fallback: unreadable".to_owned(),
                ..State::new(fixed)
            };
        }
    };
    let fresh = State::new(fixed);
    let st = state.unwrap_or(&fresh);
    let mut value = st.value.max(fixed).min(top);
    let ema = match (st.ema, st.t) {
        (Some(ema), Some(last)) if ema.is_finite() && last.is_finite() && t >= last => {
            ema + (1.0 - (-(t - last) / p.tau_s).exp()) * (f - ema)
        }
        _ => f,
    };
    let mut calm = st.calm_since;
    let mut reason = st.reason.clone();
    let mut last_change = st.last_change;
    if f < p.fall_f {
        calm = None;
        if value > fixed {
            value -= 1;
            reason = format!("down: f={f:.2}<{}", p.fall_f);
            last_change = Some(t);
        } else {
            reason = "hold: at floor".to_owned();
        }
    } else if f > p.rise_f {
        let since = *calm.get_or_insert(t);
        let goal = target(fixed, top, ema);
        if t - since >= p.rise_interval_s && value < goal {
            value += 1;
            calm = Some(t);
            reason = format!("up: f>{} for {:.0}s", p.rise_f, p.rise_interval_s);
            last_change = Some(t);
        } else if value >= goal {
            reason = "hold: at target".to_owned();
        }
    } else {
        calm = None;
        reason = "hold: band".to_owned();
    }
    State {
        value,
        ema: Some(ema),
        t: Some(t),
        calm_since: calm,
        last_change,
        reason,
    }
}

/// The heavy broker's state dir, resolved as `heavy.py`'s `state_dir()`: `NUCLEOS_HEAVY_DIR` when
/// set and non-empty, else `~/.nucleos/heavy`.
pub fn heavy_state_dir() -> Option<PathBuf> {
    if let Some(dir) = std::env::var_os("NUCLEOS_HEAVY_DIR").filter(|d| !d.is_empty()) {
        return Some(PathBuf::from(dir));
    }
    std::env::var_os("USERPROFILE")
        .or_else(|| std::env::var_os("HOME"))
        .filter(|home| !home.is_empty())
        .map(|home| PathBuf::from(home).join(".nucleos").join("heavy"))
}

/// Why the snapshot could not be used; every case answers the fixed value.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Fallback {
    Absent,
    Stale,
    Corrupt,
    /// Written for another machine shape (its `logical` is not this machine's): the daemon and the
    /// broker resolved different state dirs, or the file was copied.
    Divergent,
    ProbeFailed,
}

impl Fallback {
    fn reason(self) -> String {
        let word = match self {
            Self::Absent => "snapshot absent",
            Self::Stale => "snapshot stale",
            Self::Corrupt => "snapshot corrupt",
            Self::Divergent => "snapshot divergent",
            Self::ProbeFailed => "probe failed",
        };
        format!("fallback: {word}")
    }
}

/// What the daemon reads from `headroom.json`.
#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
pub struct Snapshot {
    pub ts: f64,
    pub f: f64,
}

/// Reads `<dir>/headroom.json`: fresh when `-1 <= now - ts <= STALE_SECS` (the broker's rule), its
/// `f` a number in [0, 1], and its `logical`, when present, equal to `logical`.
pub fn read_snapshot(dir: &Path, now: f64, logical: u64) -> Result<Snapshot, Fallback> {
    let bytes = match std::fs::read(dir.join(HEADROOM_NAME)) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Err(Fallback::Absent);
        }
        Err(_) => return Err(Fallback::Corrupt),
    };
    let doc: serde_json::Value = serde_json::from_slice(&bytes).map_err(|_| Fallback::Corrupt)?;
    let ts = doc.get("ts").and_then(serde_json::Value::as_f64);
    let f = doc.get("f").and_then(serde_json::Value::as_f64);
    let (Some(ts), Some(f)) = (ts, f) else {
        return Err(Fallback::Corrupt);
    };
    if !ts.is_finite() || !f.is_finite() || !(0.0..=1.0).contains(&f) {
        return Err(Fallback::Corrupt);
    }
    let age = now - ts;
    if !(-1.0..=STALE_SECS).contains(&age) {
        return Err(Fallback::Stale);
    }
    match doc.get("logical") {
        None | Some(serde_json::Value::Null) => {}
        Some(value) if value.as_u64() == Some(logical) => {}
        Some(_) => return Err(Fallback::Divergent),
    }
    Ok(Snapshot { ts, f })
}

/// One number as the read endpoint shows it.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct NumberReadout {
    pub key: String,
    pub mode: String,
    pub fixed: i64,
    #[serde(rename = "H")]
    pub h: i64,
    pub value: i64,
    pub last_change: Option<f64>,
    pub reason: String,
}

/// `GET /concurrency/capacity`.
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct Readout {
    pub heavy_dir: Option<String>,
    /// The last tick's epoch seconds; `None` before the first.
    pub at: Option<f64>,
    pub snapshot: Option<Snapshot>,
    pub fallback: Option<Fallback>,
    pub probed: bool,
    pub numbers: Vec<NumberReadout>,
}

struct Entry {
    fixed: i64,
    state: State,
    at: Instant,
}

#[derive(Default)]
pub struct Live {
    entries: BTreeMap<String, Entry>,
    readout: Readout,
}

impl Live {
    /// The value a number in mode `auto` has now: the controller's value when it was advanced
    /// lately for this same fixed value, else `fixed`. Never below `fixed`.
    pub fn effective(&self, key: &str, fixed: i64) -> i64 {
        match self.entries.get(key) {
            Some(entry) if entry.fixed == fixed && entry.at.elapsed() <= LIVE_TTL => {
                entry.state.value.max(fixed)
            }
            _ => fixed,
        }
    }

    pub fn readout(&self) -> &Readout {
        &self.readout
    }
}

fn live() -> &'static Mutex<Live> {
    static LIVE: OnceLock<Mutex<Live>> = OnceLock::new();
    LIVE.get_or_init(Mutex::default)
}

/// `Live::effective` on the daemon's live state; `fixed` when it cannot be read.
pub fn effective(key: &str, fixed: i64) -> i64 {
    live()
        .lock()
        .map(|live| live.effective(key, fixed))
        .unwrap_or(fixed)
}

/// The last tick's readout.
pub fn readout() -> Readout {
    live()
        .lock()
        .map(|live| live.readout.clone())
        .unwrap_or_default()
}

fn is_auto(mode: &str) -> bool {
    mode == "auto"
}

/// One `autopilot_global` row: each number and its mode (slots, total, wave workers).
type GlobalRow = (Option<i64>, String, Option<i64>, String, i64, String);

/// Every configured number: (key, mode, fixed). Unreadable settings give no numbers, so every
/// reader answers its own fixed fallback.
async fn configured(pool: &SqlitePool) -> Vec<(String, String, i64)> {
    let mut out = Vec::new();
    let global: Option<GlobalRow> = sqlx::query_as(
        "SELECT max_concurrent_slots, max_concurrent_slots_mode, max_concurrent_total,
                max_concurrent_total_mode, max_wave_workers, max_wave_workers_mode
         FROM autopilot_global LIMIT 1",
    )
    .fetch_optional(pool)
    .await
    .ok()
    .flatten();
    if let Some((slots, slots_mode, total, total_mode, workers, workers_mode)) = global {
        if let Some(slots) = slots {
            out.push((SLOTS.to_owned(), slots_mode, slots.max(1)));
        }
        if let Some(total) = total {
            out.push((TOTAL.to_owned(), total_mode, total.max(1)));
        }
        out.push((WAVE_WORKERS.to_owned(), workers_mode, workers.max(1)));
    }
    // Every override with a value, fixed ones too: the readout must list a fixed override so it
    // can be switched back to auto.
    let overrides: Vec<(String, i64, String)> = sqlx::query_as(
        "SELECT project_id, max_concurrent_slots, max_concurrent_slots_mode FROM autopilot_state
         WHERE max_concurrent_slots IS NOT NULL",
    )
    .fetch_all(pool)
    .await
    .unwrap_or_default();
    for (project, slots, mode) in overrides {
        out.push((project_key(&project), mode, slots.max(1)));
    }
    out
}

/// Why [`set_mode`] wrote nothing.
#[derive(Debug)]
pub enum SetModeError {
    /// The key is not a number this module keeps (`slots`, `total`, `wave_workers`, `slots:<project>`).
    UnknownKey,
    /// The mode is neither `fixed` nor `auto`.
    BadMode,
    /// A `slots:<project>` key whose project has no `autopilot_state` row; none is invented.
    NoSuchProject,
    Database(sqlx::Error),
}

/// Writes one number's mode (`fixed` or `auto`) and refreshes the readout, so the next
/// `GET /concurrency/capacity` shows it without waiting for the scheduler's next tick.
pub async fn set_mode(pool: &SqlitePool, key: &str, mode: &str) -> Result<(), SetModeError> {
    if mode != "fixed" && !is_auto(mode) {
        return Err(SetModeError::BadMode);
    }
    // Literal SQL per key: nothing from the caller is ever spliced into a statement.
    let global_sql = match key {
        SLOTS => Some("UPDATE autopilot_global SET max_concurrent_slots_mode = ?"),
        TOTAL => Some("UPDATE autopilot_global SET max_concurrent_total_mode = ?"),
        WAVE_WORKERS => Some("UPDATE autopilot_global SET max_wave_workers_mode = ?"),
        _ => None,
    };
    let result = if let Some(sql) = global_sql {
        sqlx::query(sql).bind(mode).execute(pool).await
    } else {
        let project = key
            .strip_prefix(SLOTS)
            .and_then(|rest| rest.strip_prefix(':'))
            .filter(|project| !project.is_empty())
            .ok_or(SetModeError::UnknownKey)?;
        sqlx::query("UPDATE autopilot_state SET max_concurrent_slots_mode = ? WHERE project_id = ?")
            .bind(mode)
            .bind(project)
            .execute(pool)
            .await
    }
    .map_err(SetModeError::Database)?;
    if result.rows_affected() == 0 {
        return Err(SetModeError::NoSuchProject);
    }
    tick(pool).await;
    Ok(())
}

fn epoch_now() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(f64::NAN)
}

/// `heavy.py` to probe with: `NUCLEOS_HEAVY_SCRIPT`, else `scripts/heavy.py` under the daemon's
/// working directory. None: no probe, a stale snapshot stays stale and the numbers stay fixed.
pub fn probe_script() -> Option<PathBuf> {
    if let Some(script) = std::env::var_os("NUCLEOS_HEAVY_SCRIPT").filter(|s| !s.is_empty()) {
        return Some(PathBuf::from(script));
    }
    let script = std::env::current_dir()
        .ok()?
        .join("scripts")
        .join("heavy.py");
    script.is_file().then_some(script)
}

/// Runs `python heavy.py probe` once; true when it exited 0 in time. Fail-open: false otherwise.
async fn run_probe(script: &Path) -> bool {
    let mut command = tokio::process::Command::new("python");
    #[cfg(windows)]
    command.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    command
        .arg(script)
        .arg("probe")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true);
    match tokio::time::timeout(PROBE_TIMEOUT, command.status()).await {
        Ok(Ok(status)) => status.success(),
        _ => false,
    }
}

/// The snapshot for this tick: read; when absent or stale, one `heavy.py probe` and a second read.
async fn snapshot_for_tick(dir: Option<&Path>, logical: u64) -> (Result<Snapshot, Fallback>, bool) {
    let Some(dir) = dir else {
        return (Err(Fallback::Absent), false);
    };
    let first = read_snapshot(dir, epoch_now(), logical);
    if !matches!(first, Err(Fallback::Absent | Fallback::Stale)) {
        return (first, false);
    }
    let Some(script) = probe_script() else {
        return (first, false);
    };
    if !run_probe(&script).await {
        return (Err(Fallback::ProbeFailed), true);
    }
    (read_snapshot(dir, epoch_now(), logical), true)
}

impl Live {
    /// One tick of the auto controllers with `snapshot` already read (or failed), at epoch `now`.
    /// Numbers in mode `fixed` show their fixed value; numbers in `auto` advance one `step`; a
    /// number absent from `numbers` is forgotten. Logs one line per value change.
    pub fn advance(
        &mut self,
        numbers: &[(String, String, i64)],
        snapshot: Result<Snapshot, Fallback>,
        h: i64,
        now: f64,
    ) {
        let numbers: Vec<Number> = numbers
            .iter()
            .map(|(key, mode, fixed)| (key.clone(), mode.clone(), *fixed, h))
            .collect();
        advance_live(self, &numbers, snapshot, now);
    }

    /// [`Live::advance`] with a hardware ceiling `H` of its own per number.
    pub fn advance_each(
        &mut self,
        numbers: &[Number],
        snapshot: Result<Snapshot, Fallback>,
        now: f64,
    ) {
        advance_live(self, numbers, snapshot, now);
    }
}

/// One configured number: (key, mode, fixed, hardware ceiling `H`).
pub type Number = (String, String, i64, i64);

fn advance_live(
    live: &mut Live,
    numbers: &[Number],
    snapshot: Result<Snapshot, Fallback>,
    now: f64,
) {
    let f = snapshot.ok().map(|s| s.f);
    let mut entries = BTreeMap::new();
    let mut readout = Vec::new();
    for (key, mode, fixed, h) in numbers {
        let (fixed, h) = (*fixed, *h);
        if !is_auto(mode) {
            readout.push(NumberReadout {
                key: key.clone(),
                mode: mode.clone(),
                fixed,
                h,
                value: fixed,
                last_change: None,
                reason: "fixed mode".to_owned(),
            });
            continue;
        }
        let previous = live.entries.get(key).filter(|e| e.fixed == fixed);
        let before = previous.map_or(fixed, |e| e.state.value);
        let mut state = step(previous.map(|e| &e.state), &Params::new(fixed, h), now, f);
        if let Err(fallback) = snapshot {
            state.reason = fallback.reason();
        }
        if state.value != before {
            tracing::info!(
                number = %key, from = before, to = state.value, fixed, h, f = ?f,
                reason = %state.reason, "auto capacity value changed"
            );
        }
        readout.push(NumberReadout {
            key: key.clone(),
            mode: mode.clone(),
            fixed,
            h,
            value: state.value,
            last_change: state.last_change,
            reason: state.reason.clone(),
        });
        entries.insert(
            key.clone(),
            Entry {
                fixed,
                state,
                at: Instant::now(),
            },
        );
    }
    live.entries = entries;
    live.readout.at = Some(now);
    live.readout.snapshot = snapshot.ok();
    live.readout.fallback = snapshot.err();
    live.readout.numbers = readout;
}

/// One tick: reads the settings, the snapshot (probing at most once when it is stale and some
/// number is `auto`) and advances every auto number. Called by the scheduler loop. Never fails.
pub async fn tick(pool: &SqlitePool) {
    let h = i64::from(capacity_for_cores(num_cpus::get_physical() as u32));
    let mut numbers: Vec<Number> = configured(pool)
        .await
        .into_iter()
        .map(|(key, mode, fixed)| (key, mode, fixed, h))
        .collect();
    numbers.extend(speed::configured(&speed::project_roots(pool).await, h));
    let dir = heavy_state_dir();
    let any_auto = numbers.iter().any(|(_, mode, _, _)| is_auto(mode));
    let (snapshot, probed) = if any_auto {
        snapshot_for_tick(dir.as_deref(), num_cpus::get() as u64).await
    } else {
        (Err(Fallback::Absent), false)
    };
    if let Ok(mut live) = live().lock() {
        live.advance_each(&numbers, snapshot, epoch_now());
        live.readout.heavy_dir = dir.map(|d| d.display().to_string());
        live.readout.probed = probed;
        if !any_auto {
            // Nothing asked for the snapshot, so it was not read: no fallback to report.
            live.readout.fallback = None;
        }
    }
}

pub mod speed;

#[cfg(test)]
mod tests;
