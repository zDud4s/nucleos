//! The stall rule and silence ceiling of a running verify unit, and its gate log.
//!
//! A unit is **stalled** when, for a whole window, its process tree used next to no CPU and wrote no
//! output. The ceiling is the longest a unit may go without writing a line of output, whatever its
//! CPU does: it catches a busy hang that prints nothing, and never ends a unit that keeps producing
//! output however long it runs. Time spent queued is not counted, neither for the window nor for
//! the ceiling: the heavy
//! broker and `gates.sh`'s build slot say they are waiting, and each such line excuses the time
//! until the next one is due. The broker's one-off `heavy: queued` line excuses until the next
//! line of any kind (`heavy: admitted ...` ends it), but for at most `QUEUE_EXCUSE_MAX`, so a
//! wedged broker cannot hold a unit forever. A compile may run outside the tree (an sccache
//! server), so a unit whose last line is cargo's build progress gets a longer window and a longer ceiling.
//!
//! The same watch also stops a step that is busy but doomed, by the pace and failure ratio of its
//! test lines (`gate_anomaly.rs`); that verdict reads `gate stopped: ...`.

use std::io::Write;
use std::path::Path;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use super::gate_anomaly::Tracker;
use crate::gate::Watch;
use crate::resources::kinds::{Creator, Owner, OwnerKind, SiteKind, SiteSpec};
use crate::resources::sites::ensure_dir;
use crate::verify::broker_wait;

/// Bounds of the window derived from history; the floor is also the window with no history.
const WINDOW_FLOOR: Duration = Duration::from_secs(15 * 60);
const WINDOW_CAP: Duration = Duration::from_secs(60 * 60);
/// The ceiling is at least this many times the p95 of earlier runs.
const CEILING_P95_FACTOR: u32 = 3;
/// How much longer the window is while the last line is build progress.
const BUILD_STRETCH: u32 = 3;
/// How long one waiting line excuses: `heavy.py` prints every 30 s, `gates.sh` every 60 s.
const WAIT_CREDIT: Duration = Duration::from_secs(90);
/// Printed once, then nothing until the other run's result: excused until the next line.
const FOLLOWING: &str = "heavy: waiting for the result of queued run";
/// Printed once on entering the queue, then silent until `heavy: admitted`: excused like FOLLOWING.
const QUEUED: &str = "heavy: queued";
/// Heavy's queue waits indefinitely without `--wait-max`; this bounds the excuse for a wedged broker.
const QUEUE_EXCUSE_MAX: Duration = Duration::from_secs(4 * 60 * 60);
const WAITING: [&str; 2] = ["heavy: waiting", "build-slot: waiting"];
const BUILDING: [&str; 4] = ["Compiling", "Building", "Checking", "Blocking waiting"];
/// A tree using less than 1/200 of one core over the window is idle.
const IDLE_CPU_DIVISOR: u32 = 200;
const IDLE_CPU_MIN: Duration = Duration::from_millis(50);
const LINE_CAP: usize = 4096;
const LOG_CAP: usize = 64 * 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Limits {
    pub window: Duration,
    pub ceiling: Duration,
}

/// `configured` is `verify.stall_window_seconds` (0 = from history), `timeout` the unit's own
/// timeout without any broker wait, `history_ms` the durations of earlier passed runs.
pub(super) fn limits(configured: u64, timeout: Duration, mut history_ms: Vec<i64>) -> Limits {
    history_ms.sort_unstable();
    let at = |index: usize| {
        history_ms
            .get(index)
            .map(|ms| Duration::from_millis(u64::try_from(*ms).unwrap_or(0)))
    };
    let median = at(history_ms.len() / 2);
    let p95 = at((history_ms.len() * 95).div_ceil(100).saturating_sub(1));
    let window = if configured > 0 {
        Duration::from_secs(configured)
    } else {
        median
            .unwrap_or(WINDOW_FLOOR)
            .clamp(WINDOW_FLOOR, WINDOW_CAP)
    };
    let ceiling = p95.map_or(timeout, |p95| {
        timeout.max(p95.saturating_mul(CEILING_P95_FACTOR))
    });
    Limits { window, ceiling }
}

struct State {
    /// The last byte of output, apart from `mark`, which CPU use also moves.
    last_output: Instant,
    /// The last sign of life, and the tree's CPU total at that moment.
    mark: Instant,
    mark_cpu: Duration,
    cpu: Duration,
    waiting_until: Option<Instant>,
    following: bool,
    /// When the current `heavy: queued` line was read; any other line clears it.
    queued_since: Option<Instant>,
    line: Vec<u8>,
    building: bool,
    verdict: Option<String>,
    log: Option<std::fs::File>,
    logged: usize,
    /// The doomed-step rule (`gate_anomaly.rs`): it reads the same lines.
    anomaly: Tracker,
    /// Told every line too: whether the current command waits in the broker.
    command: Option<Arc<broker_wait::Command>>,
}

impl State {
    fn alive(&mut self, now: Instant) {
        self.mark = now;
        self.mark_cpu = self.cpu;
    }

    fn read_line(&mut self, now: Instant) {
        let text = String::from_utf8_lossy(&self.line);
        let text = text.trim();
        if !text.is_empty() {
            self.following = text.starts_with(FOLLOWING);
            self.queued_since = text.starts_with(QUEUED).then_some(now);
            self.waiting_until = WAITING
                .iter()
                .any(|prefix| text.starts_with(prefix))
                .then(|| now + WAIT_CREDIT);
            self.building = BUILDING.iter().any(|prefix| text.starts_with(prefix));
            self.anomaly.line(text, now);
            if let Some(command) = &self.command {
                command.line(text);
            }
        }
        self.line.clear();
    }

    fn log_bytes(&mut self, bytes: &[u8]) {
        let room = LOG_CAP.saturating_sub(self.logged);
        if let Some(log) = self.log.as_mut()
            && room > 0
        {
            let bytes = &bytes[..bytes.len().min(room)];
            // Best effort: the log is for a person; the row keeps the tail regardless.
            let _ = log.write_all(bytes);
            self.logged += bytes.len();
        }
    }
}

/// Watches one unit. Given to the runner, then asked for its verdict.
pub(super) struct StallWatch {
    limits: Limits,
    state: Mutex<State>,
}

impl StallWatch {
    pub(super) fn new(limits: Limits, log: Option<std::fs::File>, now: Instant) -> Self {
        Self {
            limits,
            state: Mutex::new(State {
                last_output: now,
                mark: now,
                mark_cpu: Duration::ZERO,
                cpu: Duration::ZERO,
                waiting_until: None,
                following: false,
                queued_since: None,
                line: Vec::new(),
                building: false,
                verdict: None,
                log,
                logged: 0,
                anomaly: Tracker::new(),
                command: None,
            }),
        }
    }

    /// Where `gates.sh` keeps the finished step logs, the baseline of the doomed-step rule.
    pub(super) fn set_gate_logs(&self, dir: std::path::PathBuf) {
        self.lock().anomaly.set_logs(dir);
    }

    /// Where the broker wait of this run is kept; it lives as long as the watch.
    pub(super) fn set_command(&self, command: Arc<broker_wait::Command>) {
        self.lock().command = Some(command);
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Why the watch had the unit killed, when it did.
    pub(super) fn verdict(&self) -> Option<String> {
        self.lock().verdict.clone()
    }

    /// The last line of the log.
    pub(super) fn finish_log(&self, outcome: &str) {
        self.lock()
            .log_bytes(format!("\n== {outcome} ==\n").as_bytes());
    }

    fn output_at(&self, bytes: &[u8], now: Instant) {
        let mut state = self.lock();
        state.log_bytes(bytes);
        state.alive(now);
        state.last_output = now;
        for &byte in bytes {
            if byte == b'\n' || byte == b'\r' {
                state.read_line(now);
            } else if state.line.len() < LINE_CAP {
                state.line.push(byte);
            }
        }
    }

    fn kill_at(&self, cpu: Option<Duration>, now: Instant) -> bool {
        let mut state = self.lock();
        if let Some(cpu) = cpu {
            state.cpu = cpu;
        }
        // A step that prints and burns CPU but fails or crawls is never idle, so it is judged first.
        if let Some(reason) = state.anomaly.check(now) {
            state.verdict = Some(reason);
            return true;
        }
        let queued_line = state
            .queued_since
            .is_some_and(|since| now.saturating_duration_since(since) < QUEUE_EXCUSE_MAX);
        if state.following || queued_line || state.waiting_until.is_some_and(|until| now < until) {
            // Waiting is not the unit's silence: the clock restarts when the excuse ends.
            state.alive(now);
            state.last_output = now;
            return false;
        }
        let stretch = if state.building { BUILD_STRETCH } else { 1 };
        let ceiling = self.limits.ceiling.saturating_mul(stretch);
        if now.saturating_duration_since(state.last_output) >= ceiling {
            state.verdict = Some(format!(
                "stalled: no output for {} min",
                ceiling.as_secs().div_ceil(60)
            ));
            return true;
        }
        // With no CPU reading, a silent unit cannot be told from a busy one: the ceiling is left.
        let Some(cpu) = cpu else {
            return false;
        };
        let idle_cpu = (self.limits.window / IDLE_CPU_DIVISOR).max(IDLE_CPU_MIN);
        if cpu.abs_diff(state.mark_cpu) >= idle_cpu {
            state.alive(now);
            return false;
        }
        let window = self.limits.window.saturating_mul(stretch);
        if now.saturating_duration_since(state.mark) < window {
            return false;
        }
        state.verdict = Some(format!(
            "stalled: no CPU/output for {} min",
            window.as_secs().div_ceil(60)
        ));
        true
    }
}

impl Watch for StallWatch {
    fn output(&self, bytes: &[u8]) {
        self.output_at(bytes, Instant::now());
    }

    fn interval(&self) -> Duration {
        (self.limits.window / 10).clamp(Duration::from_millis(100), Duration::from_secs(5))
    }

    fn kill(&self, cpu: Option<Duration>) -> bool {
        self.kill_at(cpu, Instant::now())
    }
}

/// Opens `<root>/verify-logs/verify-<id>.log` and writes its header. A requeued unit appends.
pub(super) fn open_log(
    root: &Path,
    id: i64,
    argv: &[String],
    worktree: &str,
) -> Option<std::fs::File> {
    let dir = root.join("verify-logs");
    let site = SiteSpec {
        kind: SiteKind::Log,
        path: dir.clone(),
        project_id: None,
        owner: Owner {
            kind: OwnerKind::System,
            id: None,
        },
        created_by: Creator::Nucleos,
        cap_bytes: SiteKind::Log.default_cap_bytes(),
        retention: SiteKind::Log.default_retention(),
    };
    let opened = ensure_dir(site).and_then(|_| {
        let mut file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(dir.join(format!("verify-{id}.log")))?;
        writeln!(
            file,
            "== verify unit {id} started {} in {worktree}: {argv:?} ==",
            chrono::Utc::now().to_rfc3339()
        )?;
        Ok(file)
    });
    opened
        .inspect_err(
            |error| tracing::warn!(%error, id, "verify executor: cannot open the gate log"),
        )
        .ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    const SECOND: Duration = Duration::from_secs(1);

    fn watch(window: u64, ceiling: u64, start: Instant) -> StallWatch {
        let limits = Limits {
            window: Duration::from_secs(window),
            ceiling: Duration::from_secs(ceiling),
        };
        StallWatch::new(limits, None, start)
    }

    /// Ticks every 10 s over `from..=to` with a tree that uses no CPU; the second it was killed.
    fn idle_until_killed(watch: &StallWatch, start: Instant, from: u64, to: u64) -> Option<u64> {
        (from..=to)
            .step_by(10)
            .find(|second| watch.kill_at(Some(Duration::ZERO), start + SECOND * *second as u32))
    }

    #[test]
    fn limits_follow_history_between_a_floor_and_a_cap() {
        let timeout = Duration::from_secs(7200);
        let none = limits(0, timeout, Vec::new());
        assert_eq!(none.window, WINDOW_FLOOR);
        assert_eq!(none.ceiling, timeout);
        let long = limits(0, timeout, vec![3_000_000; 20]);
        assert_eq!(long.window, Duration::from_secs(3000));
        assert_eq!(long.ceiling, Duration::from_secs(9000));
        assert_eq!(limits(0, timeout, vec![90_000_000]).window, WINDOW_CAP);
        assert_eq!(limits(7, timeout, vec![3_000_000]).window, SECOND * 7);
    }

    #[test]
    fn a_silent_idle_tree_is_stalled_after_the_window() {
        let start = Instant::now();
        let watch = watch(60, 3600, start);
        assert_eq!(idle_until_killed(&watch, start, 10, 600), Some(60));
        assert!(
            watch
                .verdict()
                .unwrap()
                .starts_with("stalled: no CPU/output")
        );
    }

    #[test]
    fn cpu_use_and_output_each_keep_a_unit_alive() {
        let start = Instant::now();
        let busy = watch(60, 3600, start);
        for second in (10..=600).step_by(10) {
            assert!(!busy.kill_at(Some(SECOND * second), start + SECOND * second));
        }
        let talking = watch(60, 3600, start);
        for second in (10..=600).step_by(10) {
            talking.output_at(b"test ok\n", start + SECOND * second);
            assert!(!talking.kill_at(Some(Duration::ZERO), start + SECOND * second));
        }
    }

    #[test]
    fn queued_time_counts_for_neither_the_window_nor_the_ceiling() {
        let start = Instant::now();
        let queued = watch(60, 300, start);
        for second in (10..=900).step_by(10) {
            if second % 30 == 0 {
                queued.output_at(
                    b"heavy: waiting 30s, position 2 in the queue\n",
                    start + SECOND * second,
                );
            }
            assert!(!queued.kill_at(Some(Duration::ZERO), start + SECOND * second));
        }
        // The lines stop: the credit runs out and the window runs from there.
        assert!(idle_until_killed(&queued, start, 910, 1200).is_some_and(|second| second < 1100));
    }

    #[test]
    fn following_another_run_is_excused_until_the_next_line() {
        let start = Instant::now();
        let watch = watch(60, 300, start);
        watch.output_at(
            b"heavy: waiting for the result of queued run 7 (same command)\n",
            start,
        );
        assert_eq!(idle_until_killed(&watch, start, 10, 3000), None);
    }

    #[test]
    fn a_queued_line_excuses_the_ceiling_until_admitted() {
        let start = Instant::now();
        let watch = watch(60, 300, start);
        watch.output_at(b"heavy: queued, position 3 in the queue\n", start);
        // Far past the ceiling and the window, with no further line: never killed.
        assert_eq!(idle_until_killed(&watch, start, 10, 3000), None);
        watch.output_at(
            b"heavy: admitted after 3000s in the queue\n",
            start + SECOND * 3000,
        );
        // Admitted: the window applies again.
        let killed = idle_until_killed(&watch, start, 3010, 3200);
        assert!(killed.is_some_and(|second| second <= 3000 + 60 + 10));
    }

    #[test]
    fn a_queued_line_excuse_ends_at_the_cap() {
        let start = Instant::now();
        let watch = watch(60, 300, start);
        watch.output_at(b"heavy: queued, position 3 in the queue\n", start);
        let cap = QUEUE_EXCUSE_MAX.as_secs();
        assert_eq!(idle_until_killed(&watch, start, 10, cap - 10), None);
        let killed = idle_until_killed(&watch, start, cap, cap + 300);
        assert!(killed.is_some_and(|second| (cap..=cap + 60 + 10).contains(&second)));
    }

    #[test]
    fn a_new_queued_line_after_admission_excuses_again() {
        let start = Instant::now();
        let watch = watch(60, 300, start);
        watch.output_at(b"heavy: queued, position 1 in the queue\n", start);
        watch.output_at(
            b"heavy: admitted after 5s in the queue\n",
            start + SECOND * 5,
        );
        watch.output_at(
            b"heavy: queued, waiting for a build slot\n",
            start + SECOND * 10,
        );
        assert_eq!(idle_until_killed(&watch, start, 20, 3000), None);
    }

    #[test]
    fn build_progress_stretches_the_window_and_a_silent_busy_unit_still_ends_at_the_ceiling() {
        let start = Instant::now();
        let building = watch(60, 3600, start);
        building.output_at(b"   Compiling nucleos-core v0.1.0\n", start);
        assert_eq!(idle_until_killed(&building, start, 10, 600), Some(180));
        let endless = watch(60, 100, start);
        for second in (10..100).step_by(10) {
            assert!(!endless.kill_at(Some(SECOND * second), start + SECOND * second));
        }
        assert!(endless.kill_at(Some(SECOND * 100), start + SECOND * 100));
        assert!(
            endless
                .verdict()
                .unwrap()
                .starts_with("stalled: no output for")
        );
    }

    #[test]
    fn a_unit_that_keeps_printing_past_the_ceiling_is_not_killed() {
        let start = Instant::now();
        let talking = watch(60, 100, start);
        for second in (10..=1000).step_by(10) {
            talking.output_at(b"test ok\n", start + SECOND * second);
            assert!(!talking.kill_at(Some(Duration::ZERO), start + SECOND * second));
        }
    }

    #[test]
    fn a_busy_unit_that_goes_silent_is_killed_a_ceiling_after_its_last_line() {
        let start = Instant::now();
        let busy = watch(60, 100, start);
        busy.output_at(b"test ok\n", start + SECOND * 500);
        for second in (510..600).step_by(10) {
            assert!(!busy.kill_at(Some(SECOND * second), start + SECOND * second));
        }
        assert!(busy.kill_at(Some(SECOND * 600), start + SECOND * 600));
        assert_eq!(
            busy.verdict().as_deref(),
            Some("stalled: no output for 2 min")
        );
    }
}
