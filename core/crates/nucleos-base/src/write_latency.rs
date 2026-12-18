//! A rolling tracker of how long writes take, and the adaptive wait derived from it.
//!
//! The dedicated write pool is one connection, so a slow disk turns into one long queue: every
//! writer waits behind every writer ahead of it. A fixed acquire timeout then fails user-facing
//! requests exactly when the machine is slowest. Here the timeout follows the observed latency
//! (a percentile of recent write holds and queue waits), clamped by config-driven bounds, and
//! periodic writers ask [`congested`] to skip a tick instead of joining the queue.
//!
//! Nothing here is machine-specific: every number is a default of [`WriteWaitConfig`], overridable
//! by environment variables ([`WriteWaitConfig::from_env`]).

use std::collections::VecDeque;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

/// How many samples the window keeps at most.
pub const MAX_SAMPLES: usize = 256;

/// Environment variables of [`WriteWaitConfig::from_env`] (milliseconds, except the multiplier).
pub const MIN_ENV: &str = "NUCLEOS_DB_WRITE_WAIT_MIN_MS";
pub const MAX_ENV: &str = "NUCLEOS_DB_WRITE_WAIT_MAX_MS";
pub const MULTIPLIER_ENV: &str = "NUCLEOS_DB_WRITE_WAIT_MULTIPLIER";
pub const CONGESTED_ENV: &str = "NUCLEOS_DB_WRITE_CONGESTED_MS";
pub const WINDOW_ENV: &str = "NUCLEOS_DB_WRITE_WINDOW_MS";

/// The knobs of the adaptive wait.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct WriteWaitConfig {
    /// The shortest wait for the write queue, whatever the latency says.
    pub min_wait: Duration,
    /// The longest wait for the write queue: the ceiling that also sizes the pool's own timeout.
    pub max_wait: Duration,
    /// The percentile (0..=1) of the window the wait is derived from.
    pub percentile: f64,
    /// The wait is the percentile times this: roughly "how many writers deep a queue may be".
    pub multiplier: f64,
    /// A percentile at or past this means the write path is congested.
    pub congested_after: Duration,
    /// Samples older than this are ignored, so a past stall decays.
    pub window: Duration,
}

impl Default for WriteWaitConfig {
    fn default() -> Self {
        Self {
            min_wait: Duration::from_secs(10),
            max_wait: Duration::from_secs(60),
            percentile: 0.95,
            multiplier: 8.0,
            congested_after: Duration::from_millis(1500),
            window: Duration::from_secs(120),
        }
    }
}

impl WriteWaitConfig {
    /// The defaults, with each [`MIN_ENV`]-style variable that parses applied.
    pub fn from_env() -> Self {
        let get = |name: &str| std::env::var(name).ok();
        Self::from_lookup(&get)
    }

    pub(crate) fn from_lookup(get: &dyn Fn(&str) -> Option<String>) -> Self {
        let mut cfg = Self::default();
        let millis = |name: &str| -> Option<Duration> {
            let ms: u64 = get(name)?.trim().parse().ok()?;
            (ms > 0).then(|| Duration::from_millis(ms))
        };
        if let Some(v) = millis(MIN_ENV) {
            cfg.min_wait = v;
        }
        if let Some(v) = millis(MAX_ENV) {
            cfg.max_wait = v;
        }
        if let Some(v) = millis(CONGESTED_ENV) {
            cfg.congested_after = v;
        }
        if let Some(v) = millis(WINDOW_ENV) {
            cfg.window = v;
        }
        if let Some(m) = get(MULTIPLIER_ENV)
            .and_then(|v| v.trim().parse::<f64>().ok())
            .filter(|m| m.is_finite() && *m >= 1.0)
        {
            cfg.multiplier = m;
        }
        // A max below the min would make `clamp` panic; the min wins.
        cfg.max_wait = cfg.max_wait.max(cfg.min_wait);
        cfg
    }
}

/// The rolling window of recent write latencies.
pub struct WriteLatency {
    config: WriteWaitConfig,
    samples: Mutex<VecDeque<(Instant, Duration)>>,
}

impl WriteLatency {
    pub fn new(config: WriteWaitConfig) -> Self {
        Self {
            config,
            samples: Mutex::new(VecDeque::with_capacity(MAX_SAMPLES)),
        }
    }

    pub fn config(&self) -> &WriteWaitConfig {
        &self.config
    }

    /// Records one write (a hold of the write lock, or a wait in the queue).
    pub fn record(&self, latency: Duration) {
        self.record_at(Instant::now(), latency);
    }

    pub fn record_at(&self, now: Instant, latency: Duration) {
        let mut samples = self.lock();
        if samples.len() == MAX_SAMPLES {
            samples.pop_front();
        }
        samples.push_back((now, latency));
    }

    /// The configured percentile of the samples still inside the window, `None` when there are none.
    pub fn percentile_at(&self, now: Instant) -> Option<Duration> {
        let mut live: Vec<Duration> = self
            .lock()
            .iter()
            .filter(|(at, _)| now.saturating_duration_since(*at) <= self.config.window)
            .map(|(_, d)| *d)
            .collect();
        if live.is_empty() {
            return None;
        }
        live.sort_unstable();
        let rank = (self.config.percentile.clamp(0.0, 1.0) * live.len() as f64).ceil() as usize;
        Some(live[rank.saturating_sub(1).min(live.len() - 1)])
    }

    /// How long a caller should wait for the write queue now: the percentile times the multiplier,
    /// within `[min_wait, max_wait]`.
    pub fn acquire_timeout_at(&self, now: Instant) -> Duration {
        let wanted = self
            .percentile_at(now)
            .map_or(self.config.min_wait, |p| p.mul_f64(self.config.multiplier));
        wanted.clamp(self.config.min_wait, self.config.max_wait)
    }

    /// Whether the write path is congested: the percentile reached `congested_after`.
    pub fn congested_at(&self, now: Instant) -> bool {
        self.percentile_at(now)
            .is_some_and(|p| p >= self.config.congested_after)
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, VecDeque<(Instant, Duration)>> {
        self.samples
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

/// The process-wide tracker (one daemon database), configured from the environment on first use.
pub fn global() -> &'static WriteLatency {
    static GLOBAL: OnceLock<WriteLatency> = OnceLock::new();
    GLOBAL.get_or_init(|| WriteLatency::new(WriteWaitConfig::from_env()))
}

/// Records one write latency in the process-wide tracker.
pub fn record(latency: Duration) {
    global().record(latency);
}

/// The adaptive wait for the write queue right now.
pub fn acquire_timeout() -> Duration {
    global().acquire_timeout_at(Instant::now())
}

/// Whether the write path is congested right now. Periodic writers call this at the top of a tick
/// and skip (or lengthen) it when true: the work is housekeeping and will be there next tick.
pub fn congested() -> bool {
    global().congested_at(Instant::now())
}

/// The pause a periodic writer should use instead of `base` while the path is congested: `base`
/// when it is not, else `base` times 4 (so a stalled disk sees a quarter of the polling load).
pub fn backoff(base: Duration) -> Duration {
    if congested() { base * 4 } else { base }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tracker() -> WriteLatency {
        WriteLatency::new(WriteWaitConfig {
            min_wait: Duration::from_millis(100),
            max_wait: Duration::from_millis(1000),
            percentile: 0.95,
            multiplier: 4.0,
            congested_after: Duration::from_millis(50),
            window: Duration::from_secs(10),
        })
    }

    #[test]
    fn no_samples_means_the_floor_and_no_congestion() {
        let t = tracker();
        let now = Instant::now();
        assert_eq!(t.acquire_timeout_at(now), Duration::from_millis(100));
        assert!(!t.congested_at(now));
    }

    #[test]
    fn the_timeout_follows_a_slow_writer_within_the_bounds() {
        let t = tracker();
        let now = Instant::now();
        for _ in 0..50 {
            t.record_at(now, Duration::from_millis(10));
        }
        // 10 ms * 4 is under the floor.
        assert_eq!(t.acquire_timeout_at(now), Duration::from_millis(100));
        assert!(!t.congested_at(now));
        // A slow writer: the p95 becomes 120 ms, the wait 480 ms.
        for _ in 0..50 {
            t.record_at(now, Duration::from_millis(120));
        }
        assert_eq!(t.acquire_timeout_at(now), Duration::from_millis(480));
        assert!(t.congested_at(now));
        // A stall: capped by the ceiling.
        for _ in 0..200 {
            t.record_at(now, Duration::from_secs(5));
        }
        assert_eq!(t.acquire_timeout_at(now), Duration::from_millis(1000));
    }

    #[test]
    fn old_samples_decay_out_of_the_window() {
        let t = tracker();
        let then = Instant::now();
        for _ in 0..20 {
            t.record_at(then, Duration::from_secs(5));
        }
        assert!(t.congested_at(then));
        let later = then + Duration::from_secs(11);
        assert!(!t.congested_at(later));
        assert_eq!(t.acquire_timeout_at(later), Duration::from_millis(100));
    }

    #[test]
    fn the_window_keeps_only_the_newest_samples() {
        let t = tracker();
        let now = Instant::now();
        for _ in 0..MAX_SAMPLES {
            t.record_at(now, Duration::from_secs(5));
        }
        for _ in 0..MAX_SAMPLES {
            t.record_at(now, Duration::from_millis(1));
        }
        assert_eq!(t.percentile_at(now), Some(Duration::from_millis(1)));
    }

    #[test]
    fn config_reads_the_environment_and_never_inverts_the_bounds() {
        let env = |name: &str| match name {
            MIN_ENV => Some("5000".to_string()),
            MAX_ENV => Some("1000".to_string()),
            MULTIPLIER_ENV => Some("0.1".to_string()),
            CONGESTED_ENV => Some("nonsense".to_string()),
            _ => None,
        };
        let cfg = WriteWaitConfig::from_lookup(&env);
        assert_eq!(cfg.min_wait, Duration::from_secs(5));
        assert_eq!(cfg.max_wait, Duration::from_secs(5));
        assert_eq!(cfg.multiplier, WriteWaitConfig::default().multiplier);
        assert_eq!(
            cfg.congested_after,
            WriteWaitConfig::default().congested_after
        );
    }
}
