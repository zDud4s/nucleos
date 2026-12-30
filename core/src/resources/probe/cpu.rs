//! Machine-wide CPU load, from the deltas of `GetSystemTimes`. Unsupported off Windows.

use super::{Probe, ProbeClass, Sample, SeriesId, series};

/// Cumulative CPU time of all processors, in any one unit. `kernel` includes `idle`.
#[cfg(any(windows, test))]
#[derive(Clone, Copy, PartialEq, Debug)]
struct Times {
    idle: u64,
    kernel: u64,
    user: u64,
}

/// Busy percentage between two readings.
#[cfg(any(windows, test))]
fn load_pct(previous: Option<Times>, current: Times) -> Result<f64, String> {
    let previous = previous.ok_or("first reading: no delta yet")?;
    let delta = |now: u64, then: u64| now.checked_sub(then).ok_or("counters went backwards");
    let idle = delta(current.idle, previous.idle)?;
    let total =
        delta(current.kernel, previous.kernel)?.saturating_add(delta(current.user, previous.user)?);
    if total == 0 {
        return Err("no processor time elapsed".to_string());
    }
    Ok(100.0 * total.saturating_sub(idle) as f64 / total as f64)
}

#[cfg(windows)]
fn read_times() -> Result<Times, String> {
    use windows_sys::Win32::Foundation::FILETIME;
    use windows_sys::Win32::System::Threading::GetSystemTimes;

    let zero = FILETIME {
        dwLowDateTime: 0,
        dwHighDateTime: 0,
    };
    let (mut idle, mut kernel, mut user) = (zero, zero, zero);
    // SAFETY: the three pointers are to live, writable `FILETIME`s; the call keeps none of them.
    if unsafe { GetSystemTimes(&mut idle, &mut kernel, &mut user) } == 0 {
        return Err(std::io::Error::last_os_error().to_string());
    }
    let ticks = |t: FILETIME| (u64::from(t.dwHighDateTime) << 32) | u64::from(t.dwLowDateTime);
    Ok(Times {
        idle: ticks(idle),
        kernel: ticks(kernel),
        user: ticks(user),
    })
}

#[derive(Default)]
pub struct CpuProbe {
    #[cfg(windows)]
    previous: Option<Times>,
}

impl CpuProbe {
    pub fn new() -> Self {
        Self::default()
    }
}

impl Probe for CpuProbe {
    fn name(&self) -> &'static str {
        "cpu"
    }

    fn class(&self) -> ProbeClass {
        ProbeClass::Fast
    }

    #[cfg(windows)]
    fn sample(&mut self, at: i64) -> Vec<Sample> {
        let load = read_times().and_then(|now| load_pct(self.previous.replace(now), now));
        vec![super::reading(
            SeriesId::global(series::CPU_PCT),
            at,
            "GetSystemTimes",
            load,
        )]
    }

    #[cfg(not(windows))]
    fn sample(&mut self, at: i64) -> Vec<Sample> {
        vec![Sample::unsupported(SeriesId::global(series::CPU_PCT), at)]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn times(idle: u64, kernel: u64, user: u64) -> Times {
        Times { idle, kernel, user }
    }

    #[test]
    fn load_is_the_non_idle_share_of_the_delta() {
        // 100 ticks of kernel (60 of them idle) and 100 of user: 140 busy out of 200.
        let load = load_pct(Some(times(10, 20, 30)), times(70, 120, 130));
        assert_eq!(load, Ok(70.0));
    }

    #[test]
    fn a_missing_or_unusable_delta_is_unknown_with_a_reason() {
        let now = times(10, 20, 30);
        assert!(load_pct(None, now).is_err());
        assert!(load_pct(Some(now), now).is_err());
        assert!(load_pct(Some(times(11, 20, 30)), now).is_err());
    }

    #[cfg(windows)]
    #[test]
    fn reads_the_load_of_this_machine() {
        let mut probe = CpuProbe::new();
        let first = probe.sample(1).remove(0);
        assert_eq!(first.value, None);
        assert!(first.reason.is_some());

        std::thread::sleep(std::time::Duration::from_millis(100));
        let second = probe.sample(2).remove(0);
        let load = second.value.expect("a load after two readings");
        assert!((0.0..=100.0).contains(&load), "{load}");
    }
}
