//! System probes (spec F1): the [`Probe`] trait, the samples it yields and the series they name.
//!
//! A value of `None` means "unknown", never zero, and always comes with a reason. Readings that
//! a platform cannot give carry [`SOURCE_UNSUPPORTED`] as their source and reason.
//!
//! Units, for every probe: `_mb` is MiB, `_gb` is GiB, `_mbps` is MiB per second (bytes, not
//! bits), `_pct` is 0 to 100.

pub mod cpu;
pub mod disk;
#[cfg(any(test, feature = "testkit"))]
pub mod fake;
pub mod mem;
pub mod net;
pub mod power;

use std::borrow::Cow;
use std::path::PathBuf;
use std::time::Duration;

/// Series names (spec 13.1). The `resource_samples.series` column holds these strings.
pub mod series {
    pub const RAM_FREE_MB: &str = "ram_free_mb";
    pub const RAM_TOTAL_MB: &str = "ram_total_mb";
    pub const COMMIT_USED_MB: &str = "commit_used_mb";
    pub const COMMIT_LIMIT_MB: &str = "commit_limit_mb";
    pub const CPU_PCT: &str = "cpu_pct";
    /// Scoped by volume.
    pub const DISK_FREE_GB: &str = "disk_free_gb";
    pub const DISK_BUSY_PCT: &str = "disk_busy_pct";
    /// Average number of requests waiting on the worst disk.
    pub const DISK_QUEUE: &str = "disk_queue";
    pub const DISK_WRITE_MBPS: &str = "disk_write_mbps";
    pub const NET_IN_MBPS: &str = "net_in_mbps";
    pub const NET_OUT_MBPS: &str = "net_out_mbps";
    pub const BATTERY_PCT: &str = "battery_pct";
    /// 1 on external power, 0 on battery.
    pub const BATTERY_ON_AC: &str = "battery_on_ac";
    pub const BATTERY_REMAINING_MIN: &str = "battery_remaining_min";
}

/// The source, and the reason, of a reading the platform cannot give.
pub const SOURCE_UNSUPPORTED: &str = "unsupported";

/// One time series: a name from [`series`] and what it is measured over.
#[derive(Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Debug)]
pub struct SeriesId {
    /// Borrowed for the probes' constants; owned when read back from storage.
    pub name: Cow<'static, str>,
    /// Empty for a machine-wide series; the volume for [`series::DISK_FREE_GB`].
    pub scope: String,
}

impl SeriesId {
    pub fn global(name: impl Into<Cow<'static, str>>) -> Self {
        Self::scoped(name, String::new())
    }

    pub fn scoped(name: impl Into<Cow<'static, str>>, scope: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            scope: scope.into(),
        }
    }
}

/// One reading of one series.
#[derive(Clone, PartialEq, Debug)]
pub struct Sample {
    pub series: SeriesId,
    /// `None` is "unknown".
    pub value: Option<f64>,
    /// Unix time in seconds.
    pub at: i64,
    /// The API the reading came from, or [`SOURCE_UNSUPPORTED`].
    pub source: &'static str,
    /// Why `value` is `None`; `None` when there is a value.
    pub reason: Option<String>,
}

impl Sample {
    /// A reading. A value that is not finite is recorded as unknown.
    pub fn known(series: SeriesId, value: f64, at: i64, source: &'static str) -> Self {
        if !value.is_finite() {
            return Self::unknown(series, at, source, "not a finite number");
        }
        Self {
            series,
            value: Some(value),
            at,
            source,
            reason: None,
        }
    }

    pub fn unknown(
        series: SeriesId,
        at: i64,
        source: &'static str,
        reason: impl Into<String>,
    ) -> Self {
        Self {
            series,
            value: None,
            at,
            source,
            reason: Some(reason.into()),
        }
    }

    pub fn unsupported(series: SeriesId, at: i64) -> Self {
        Self::unknown(series, at, SOURCE_UNSUPPORTED, SOURCE_UNSUPPORTED)
    }
}

/// How often a probe is read (spec 5.3, normal cadences; the pressure ones arrive with F3).
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum ProbeClass {
    Fast,
    Medium,
    Slow,
}

impl ProbeClass {
    pub const fn interval(self) -> Duration {
        match self {
            Self::Fast => Duration::from_secs(2),
            Self::Medium => Duration::from_secs(5),
            Self::Slow => Duration::from_secs(30),
        }
    }
}

/// A source of readings. Object-safe and `Send`, so the sampler can own a `Vec<Box<dyn Probe>>`.
pub trait Probe: Send {
    /// Stable identifier of the probe, for status reports.
    fn name(&self) -> &'static str;

    fn class(&self) -> ProbeClass;

    /// Reads every series of this probe, stamping each sample with `at` (Unix seconds).
    ///
    /// A failed reading is a sample with no value, never a missing sample or a zero. `&mut self`
    /// lets rate probes keep the previous counters; until they have two, the value is unknown.
    fn sample(&mut self, at: i64) -> Vec<Sample>;
}

/// A sample from the outcome of a read: the value, or unknown with the error as the reason.
#[cfg(windows)]
fn reading(series: SeriesId, at: i64, source: &'static str, value: Result<f64, String>) -> Sample {
    match value {
        Ok(value) => Sample::known(series, value, at, source),
        Err(reason) => Sample::unknown(series, at, source, reason),
    }
}

/// The real probes of this machine, one of each kind (`mem`, `cpu`, `disk`, `net`, `power`). This
/// is the constructor the sampler calls.
///
/// `disk_paths` are the paths whose volumes get free space reported, one sample per distinct
/// volume; their drive letters also pick the physical disks the busy % and queue are read from.
///
/// Keep the returned probes for the life of the sampler: the rate probes (CPU, disk I/O, network)
/// compare with their previous reading, so their first sample is unknown. Each probe is
/// independent, and a failed read is an unknown sample of that probe only. Calls are synchronous.
pub fn system_probes(disk_paths: Vec<PathBuf>) -> Vec<Box<dyn Probe>> {
    vec![
        Box::new(mem::MemProbe::new()),
        Box::new(cpu::CpuProbe::new()),
        Box::new(disk::DiskProbe::new(disk_paths)),
        Box::new(net::NetProbe::new()),
        Box::new(power::PowerProbe::new()),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn class_intervals_are_the_normal_cadences() {
        assert_eq!(ProbeClass::Fast.interval(), Duration::from_secs(2));
        assert_eq!(ProbeClass::Medium.interval(), Duration::from_secs(5));
        assert_eq!(ProbeClass::Slow.interval(), Duration::from_secs(30));
    }

    #[test]
    fn an_unknown_reading_has_a_reason_and_no_value() {
        let series = SeriesId::global(series::CPU_PCT);
        let nan = Sample::known(series.clone(), f64::NAN, 7, "test");
        assert_eq!(nan.value, None);
        assert!(nan.reason.is_some());

        let unsupported = Sample::unsupported(series.clone(), 7);
        assert_eq!(unsupported.value, None);
        assert_eq!(unsupported.source, SOURCE_UNSUPPORTED);
        assert_eq!(unsupported.reason.as_deref(), Some(SOURCE_UNSUPPORTED));

        let zero = Sample::known(series, 0.0, 7, "test");
        assert_eq!(zero.value, Some(0.0));
        assert_eq!(zero.reason, None);
    }
}
