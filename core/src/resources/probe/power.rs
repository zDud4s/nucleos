//! Battery state, from `GetSystemPowerStatus`. Unsupported off Windows.

use super::{Probe, ProbeClass, Sample, SeriesId, series};

/// The fields of `SYSTEM_POWER_STATUS` this probe reads, with their documented sentinels.
#[cfg(any(windows, test))]
#[derive(Clone, Copy)]
struct Status {
    /// 0 offline, 1 online, anything else unknown.
    ac_line: u8,
    /// Bit 128: no system battery. 255: unknown.
    battery_flag: u8,
    /// 0 to 100; 255 unknown.
    life_percent: u8,
    /// Seconds; `u32::MAX` unknown.
    life_time_s: u32,
}

/// `[percentage, on external power, minutes remaining]`.
#[cfg(any(windows, test))]
fn battery_values(status: Status) -> [Result<f64, String>; 3] {
    const NO_BATTERY: u8 = 128;
    if status.battery_flag != u8::MAX && status.battery_flag & NO_BATTERY != 0 {
        return std::array::from_fn(|_| Err("no battery".to_string()));
    }
    let percent = match status.life_percent {
        p @ 0..=100 => Ok(f64::from(p)),
        _ => Err("battery charge unknown".to_string()),
    };
    let on_ac = match status.ac_line {
        a @ 0..=1 => Ok(f64::from(a)),
        _ => Err("power line status unknown".to_string()),
    };
    let remaining = match status.life_time_s {
        u32::MAX => Err("remaining time unknown (on external power or not yet estimated)".into()),
        seconds => Ok(f64::from(seconds) / 60.0),
    };
    [percent, on_ac, remaining]
}

#[cfg(windows)]
fn read_status() -> Result<Status, String> {
    use windows_sys::Win32::System::Power::{GetSystemPowerStatus, SYSTEM_POWER_STATUS};

    // SAFETY: `SYSTEM_POWER_STATUS` is plain integers, so all zeroes is a valid value.
    let mut status: SYSTEM_POWER_STATUS = unsafe { std::mem::zeroed() };
    // SAFETY: `status` is live and writable; the call keeps nothing.
    if unsafe { GetSystemPowerStatus(&mut status) } == 0 {
        return Err(std::io::Error::last_os_error().to_string());
    }
    Ok(Status {
        ac_line: status.ACLineStatus,
        battery_flag: status.BatteryFlag,
        life_percent: status.BatteryLifePercent,
        life_time_s: status.BatteryLifeTime,
    })
}

const SERIES: [&str; 3] = [
    series::BATTERY_PCT,
    series::BATTERY_ON_AC,
    series::BATTERY_REMAINING_MIN,
];

#[derive(Default)]
pub struct PowerProbe;

impl PowerProbe {
    pub fn new() -> Self {
        Self
    }
}

impl Probe for PowerProbe {
    fn name(&self) -> &'static str {
        "power"
    }

    fn class(&self) -> ProbeClass {
        ProbeClass::Slow
    }

    #[cfg(windows)]
    fn sample(&mut self, at: i64) -> Vec<Sample> {
        let values = match read_status() {
            Ok(status) => battery_values(status),
            Err(error) => std::array::from_fn(|_| Err(error.clone())),
        };
        SERIES
            .into_iter()
            .zip(values)
            .map(|(name, value)| {
                super::reading(SeriesId::global(name), at, "GetSystemPowerStatus", value)
            })
            .collect()
    }

    #[cfg(not(windows))]
    fn sample(&mut self, at: i64) -> Vec<Sample> {
        SERIES
            .into_iter()
            .map(|name| Sample::unsupported(SeriesId::global(name), at))
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ON_BATTERY: Status = Status {
        ac_line: 0,
        battery_flag: 1,
        life_percent: 80,
        life_time_s: 5400,
    };

    #[test]
    fn a_discharging_battery_reports_every_value() {
        assert_eq!(battery_values(ON_BATTERY), [Ok(80.0), Ok(0.0), Ok(90.0)]);
    }

    #[test]
    fn no_battery_and_unknown_sentinels_are_none_with_a_reason() {
        let none = battery_values(Status {
            battery_flag: 128,
            ac_line: 1,
            ..ON_BATTERY
        });
        assert!(none.iter().all(Result::is_err), "{none:?}");

        let unknown = battery_values(Status {
            ac_line: 255,
            battery_flag: 255,
            life_percent: 255,
            life_time_s: u32::MAX,
        });
        assert!(unknown.iter().all(Result::is_err), "{unknown:?}");
    }

    #[cfg(windows)]
    #[test]
    fn reads_the_power_status_of_this_machine() {
        let samples = PowerProbe::new().sample(1);
        assert_eq!(samples.len(), SERIES.len());
        for sample in samples {
            // A desktop has no battery: unknown is a fine answer, but never without a reason.
            assert_eq!(sample.value.is_none(), sample.reason.is_some());
            assert_eq!(sample.source, "GetSystemPowerStatus");
        }
    }
}
