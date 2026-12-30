//! Free and total RAM (`GlobalMemoryStatusEx`) and commit charge and limit
//! (`GetPerformanceInfo`). Unsupported off Windows.

use super::{Probe, ProbeClass, Sample, SeriesId, series};

#[cfg(any(windows, test))]
const MIB: f64 = 1024.0 * 1024.0;

#[cfg(any(windows, test))]
fn bytes_mb(bytes: u64) -> f64 {
    bytes as f64 / MIB
}

#[cfg(any(windows, test))]
fn pages_mb(pages: usize, page_size: usize) -> f64 {
    bytes_mb((pages as u64).saturating_mul(page_size as u64))
}

/// `(free, total)` physical memory in MiB.
#[cfg(windows)]
fn read_ram() -> Result<(f64, f64), String> {
    use windows_sys::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};

    // SAFETY: `MEMORYSTATUSEX` is plain integers, for which all zeroes is a valid value.
    let mut status: MEMORYSTATUSEX = unsafe { std::mem::zeroed() };
    status.dwLength = std::mem::size_of::<MEMORYSTATUSEX>() as u32;
    // SAFETY: `status` is live and writable and carries its own length; the call keeps nothing.
    if unsafe { GlobalMemoryStatusEx(&mut status) } == 0 {
        return Err(std::io::Error::last_os_error().to_string());
    }
    Ok((bytes_mb(status.ullAvailPhys), bytes_mb(status.ullTotalPhys)))
}

/// `(used, limit)` commit in MiB.
#[cfg(windows)]
fn read_commit() -> Result<(f64, f64), String> {
    use windows_sys::Win32::System::ProcessStatus::{GetPerformanceInfo, PERFORMANCE_INFORMATION};

    let size = std::mem::size_of::<PERFORMANCE_INFORMATION>() as u32;
    // SAFETY: `PERFORMANCE_INFORMATION` is plain integers, so all zeroes is a valid value.
    let mut info: PERFORMANCE_INFORMATION = unsafe { std::mem::zeroed() };
    info.cb = size;
    // SAFETY: `info` is live and writable and `size` is its size; the call keeps nothing.
    if unsafe { GetPerformanceInfo(&mut info, size) } == 0 {
        return Err(std::io::Error::last_os_error().to_string());
    }
    Ok((
        pages_mb(info.CommitTotal, info.PageSize),
        pages_mb(info.CommitLimit, info.PageSize),
    ))
}

#[derive(Default)]
pub struct MemProbe;

impl MemProbe {
    pub fn new() -> Self {
        Self
    }
}

impl Probe for MemProbe {
    fn name(&self) -> &'static str {
        "mem"
    }

    fn class(&self) -> ProbeClass {
        ProbeClass::Fast
    }

    #[cfg(windows)]
    fn sample(&mut self, at: i64) -> Vec<Sample> {
        let ram = read_ram();
        let commit = read_commit();
        [
            (
                series::RAM_FREE_MB,
                "GlobalMemoryStatusEx",
                ram.clone().map(|r| r.0),
            ),
            (
                series::RAM_TOTAL_MB,
                "GlobalMemoryStatusEx",
                ram.map(|r| r.1),
            ),
            (
                series::COMMIT_USED_MB,
                "GetPerformanceInfo",
                commit.clone().map(|c| c.0),
            ),
            (
                series::COMMIT_LIMIT_MB,
                "GetPerformanceInfo",
                commit.map(|c| c.1),
            ),
        ]
        .into_iter()
        .map(|(name, source, value)| super::reading(SeriesId::global(name), at, source, value))
        .collect()
    }

    #[cfg(not(windows))]
    fn sample(&mut self, at: i64) -> Vec<Sample> {
        [
            series::RAM_FREE_MB,
            series::RAM_TOTAL_MB,
            series::COMMIT_USED_MB,
            series::COMMIT_LIMIT_MB,
        ]
        .into_iter()
        .map(|name| Sample::unsupported(SeriesId::global(name), at))
        .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bytes_and_pages_become_mib() {
        assert_eq!(bytes_mb(3 * 1024 * 1024), 3.0);
        assert_eq!(pages_mb(512, 4096), 2.0);
    }

    #[cfg(windows)]
    #[test]
    fn reads_the_memory_of_this_machine() {
        let samples = MemProbe::new().sample(1);
        let value = |name: &str| {
            samples
                .iter()
                .find(|s| s.series.name == name)
                .and_then(|s| s.value)
                .unwrap_or_else(|| panic!("no value for {name}: {samples:?}"))
        };
        let free = value(series::RAM_FREE_MB);
        assert!(free > 0.0 && free <= value(series::RAM_TOTAL_MB));
        let used = value(series::COMMIT_USED_MB);
        assert!(used > 0.0 && used <= value(series::COMMIT_LIMIT_MB));
    }
}
