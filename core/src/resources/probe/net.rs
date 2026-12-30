//! Aggregate network throughput, from the interface byte counters of `GetIfTable2`, without
//! loopback and filter interfaces. Unsupported off Windows.

use super::{Probe, ProbeClass, Sample, SeriesId, series};

/// Cumulative bytes of one interface.
#[cfg(any(windows, test))]
#[derive(Clone, Copy)]
struct Counters {
    luid: u64,
    in_bytes: u64,
    out_bytes: u64,
}

/// Loopback never leaves the machine; a filter interface repeats the bytes of the one it sits on.
#[cfg(any(windows, test))]
fn counted(if_type: u32, flags: u8) -> bool {
    const LOOPBACK: u32 = 24;
    const FILTER_INTERFACE: u8 = 0b10;
    if_type != LOOPBACK && flags & FILTER_INTERFACE == 0
}

/// `(in, out)` in MiB/s. Deltas are taken per interface, so one that appears, disappears or
/// resets between two readings contributes nothing instead of a spike.
#[cfg(any(windows, test))]
fn rates(previous: &[Counters], current: &[Counters], seconds: f64) -> Result<(f64, f64), String> {
    if seconds <= 0.0 {
        return Err("no time elapsed".to_string());
    }
    let (mut received, mut sent, mut matched) = (0u64, 0u64, false);
    for now in current {
        let Some(then) = previous.iter().find(|p| p.luid == now.luid) else {
            continue;
        };
        let (Some(i), Some(o)) = (
            now.in_bytes.checked_sub(then.in_bytes),
            now.out_bytes.checked_sub(then.out_bytes),
        ) else {
            continue;
        };
        received = received.saturating_add(i);
        sent = sent.saturating_add(o);
        matched = true;
    }
    if !matched {
        return Err("no interface with two usable readings".to_string());
    }
    let mbps = |bytes: u64| bytes as f64 / (1024.0 * 1024.0) / seconds;
    Ok((mbps(received), mbps(sent)))
}

#[cfg(windows)]
fn read_counters() -> Result<Vec<Counters>, String> {
    use windows_sys::Win32::NetworkManagement::IpHelper::{
        FreeMibTable, GetIfTable2, MIB_IF_ROW2, MIB_IF_TABLE2,
    };

    let mut table: *mut MIB_IF_TABLE2 = std::ptr::null_mut();
    // SAFETY: `table` is a writable pointer slot; on success the callee stores an allocation
    // there that is released below with `FreeMibTable`.
    let status = unsafe { GetIfTable2(&mut table) };
    if status != 0 || table.is_null() {
        return Err(format!("GetIfTable2 failed with {status}"));
    }
    // SAFETY: the call succeeded, so `table` points at `NumEntries` contiguous rows starting at
    // `Table`, all valid until `FreeMibTable`.
    let rows = unsafe {
        std::slice::from_raw_parts(
            std::ptr::addr_of!((*table).Table).cast::<MIB_IF_ROW2>(),
            (*table).NumEntries as usize,
        )
    };
    let counters = rows
        .iter()
        .filter(|row| counted(row.Type, row.InterfaceAndOperStatusFlags._bitfield))
        .map(|row| Counters {
            // SAFETY: every bit pattern of the LUID union is a valid `u64`.
            luid: unsafe { row.InterfaceLuid.Value },
            in_bytes: row.InOctets,
            out_bytes: row.OutOctets,
        })
        .collect();
    // SAFETY: `table` came from `GetIfTable2`, is freed once, and `rows` is not used again.
    unsafe { FreeMibTable(table.cast()) };
    Ok(counters)
}

#[derive(Default)]
pub struct NetProbe {
    #[cfg(windows)]
    previous: Option<(std::time::Instant, Vec<Counters>)>,
}

impl NetProbe {
    pub fn new() -> Self {
        Self::default()
    }
}

impl Probe for NetProbe {
    fn name(&self) -> &'static str {
        "net"
    }

    fn class(&self) -> ProbeClass {
        ProbeClass::Medium
    }

    #[cfg(windows)]
    fn sample(&mut self, at: i64) -> Vec<Sample> {
        let both = read_counters().and_then(|current| {
            let now = std::time::Instant::now();
            let result = match &self.previous {
                Some((then, previous)) => {
                    rates(previous, &current, now.duration_since(*then).as_secs_f64())
                }
                None => Err("first reading: no delta yet".to_string()),
            };
            self.previous = Some((now, current));
            result
        });
        [
            (series::NET_IN_MBPS, both.clone().map(|r| r.0)),
            (series::NET_OUT_MBPS, both.map(|r| r.1)),
        ]
        .into_iter()
        .map(|(name, value)| super::reading(SeriesId::global(name), at, "GetIfTable2", value))
        .collect()
    }

    #[cfg(not(windows))]
    fn sample(&mut self, at: i64) -> Vec<Sample> {
        [series::NET_IN_MBPS, series::NET_OUT_MBPS]
            .into_iter()
            .map(|name| Sample::unsupported(SeriesId::global(name), at))
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MIB: u64 = 1024 * 1024;

    fn counters(luid: u64, in_bytes: u64, out_bytes: u64) -> Counters {
        Counters {
            luid,
            in_bytes,
            out_bytes,
        }
    }

    #[test]
    fn loopback_and_filter_interfaces_are_not_counted() {
        assert!(counted(6, 0b01));
        assert!(!counted(24, 0));
        assert!(!counted(6, 0b10));
    }

    #[test]
    fn rates_add_the_deltas_of_interfaces_seen_twice() {
        let previous = [
            counters(1, 0, 0),
            counters(2, MIB, MIB),
            counters(3, 50, 50),
        ];
        let current = [
            counters(1, 4 * MIB, 2 * MIB),
            counters(2, 3 * MIB, MIB),
            counters(3, 0, 0),         // reset
            counters(4, 900 * MIB, 0), // new
        ];
        assert_eq!(rates(&previous, &current, 2.0), Ok((3.0, 1.0)));
    }

    #[test]
    fn no_usable_delta_is_unknown_with_a_reason() {
        let one = [counters(1, 0, 0)];
        assert!(rates(&[], &one, 2.0).is_err());
        assert!(rates(&one, &one, 0.0).is_err());
    }

    #[cfg(windows)]
    #[test]
    fn reads_the_network_of_this_machine() {
        let mut probe = NetProbe::new();
        assert!(
            probe
                .sample(1)
                .iter()
                .all(|s| s.value.is_none() && s.reason.is_some())
        );

        std::thread::sleep(std::time::Duration::from_millis(100));
        for sample in probe.sample(2) {
            let rate = sample.value.expect("a rate after two readings");
            assert!(rate >= 0.0, "{sample:?}");
        }
    }
}
