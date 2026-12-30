//! Free space per volume, and busy %, queue length and write throughput of the physical disks.
//! Unsupported off Windows.
//!
//! The busy % and queue follow `_win_disk_sample` in `scripts/heavy_cost.py` (the broker's disk
//! signal): the same `PhysicalDisk` counters, the disks holding the drive letters of the given
//! paths (every disk when none matches), `100 - idle` and the queue length of the worst one. The
//! difference is the window: the broker blocks for one, this probe keeps its PDH query open and
//! reads what happened since the previous tick.
//!
//! There is no `IOCTL_DISK_PERFORMANCE` fallback: without PDH the I/O series are unknown.

use std::path::PathBuf;

use super::{Probe, ProbeClass, Sample, SeriesId, series};

/// One value per PDH instance (`0 C:`, `1 D: E:`, `_Total`).
#[cfg(any(windows, test))]
type Instances = Vec<(String, f64)>;

#[cfg(any(windows, test))]
#[derive(PartialEq, Debug)]
struct Io {
    busy_pct: Result<f64, String>,
    queue: Result<f64, String>,
    write_mbps: Result<f64, String>,
}

#[cfg(any(windows, test))]
impl Io {
    fn unknown(reason: &str) -> Self {
        Self {
            busy_pct: Err(reason.to_string()),
            queue: Err(reason.to_string()),
            write_mbps: Err(reason.to_string()),
        }
    }
}

/// Folds the raw counters of every instance into the three machine-wide readings. `drives` are
/// upper-case drive letters with their colon (`C:`).
#[cfg(any(windows, test))]
fn summarize(
    drives: &[String],
    idle: &[(String, f64)],
    queue: &[(String, f64)],
    write_bytes_per_s: &[(String, f64)],
) -> Io {
    let names: Vec<&str> = idle
        .iter()
        .map(|(name, _)| name.as_str())
        .filter(|name| !name.eq_ignore_ascii_case("_Total"))
        .collect();
    let matched: Vec<&str> = names
        .iter()
        .copied()
        .filter(|name| {
            name.to_uppercase()
                .split_whitespace()
                .any(|part| drives.iter().any(|drive| drive == part))
        })
        .collect();
    let picked = if matched.is_empty() { names } else { matched };
    if picked.is_empty() {
        return Io::unknown("no physical disk instance");
    }
    let of = |instances: &[(String, f64)]| -> Vec<f64> {
        picked
            .iter()
            .filter_map(|name| instances.iter().find(|(n, _)| n == name))
            .map(|(_, value)| *value)
            .collect()
    };
    let round = |value: f64, factor: f64| (value * factor).round() / factor;
    let busy = of(idle)
        .into_iter()
        .map(|idle| (100.0 - idle).clamp(0.0, 100.0))
        .fold(0.0, f64::max);
    let queue = of(queue)
        .into_iter()
        .reduce(f64::max)
        .map(|q| round(q, 100.0))
        .ok_or_else(|| "queue length counter unavailable".to_string());
    let writes = of(write_bytes_per_s);
    let write_mbps = if writes.is_empty() {
        Err("write throughput counter unavailable".to_string())
    } else {
        Ok(writes.iter().sum::<f64>() / (1024.0 * 1024.0))
    };
    Io {
        busy_pct: Ok(round(busy, 10.0)),
        queue,
        write_mbps,
    }
}

/// The upper-case drive (`C:`) of a path, as the broker takes it from the absolute path.
#[cfg(any(windows, test))]
fn drive_of(path: &str) -> Option<String> {
    let path = path.strip_prefix(r"\\?\").unwrap_or(path);
    let mut chars = path.chars();
    match (chars.next(), chars.next()) {
        (Some(letter), Some(':')) if letter.is_ascii_alphabetic() => {
            Some(format!("{}:", letter.to_ascii_uppercase()))
        }
        _ => None,
    }
}

#[cfg(windows)]
mod win {
    use std::os::windows::ffi::OsStrExt;
    use std::path::Path;

    use windows_sys::Win32::Storage::FileSystem::GetVolumePathNameW;

    use super::{Instances, Io, summarize};

    // The part of `pdh.h` used here, declared by hand.
    type Handle = *mut std::ffi::c_void;
    const PDH_FMT_DOUBLE: u32 = 0x200;
    const PDH_MORE_DATA: u32 = 0x8000_07D2;

    /// `PDH_FMT_COUNTERVALUE_ITEM_W` asked for doubles: `value` stands for the 8-byte union,
    /// which starts at the same offset.
    #[repr(C)]
    struct CounterItem {
        name: *const u16,
        status: u32,
        value: f64,
    }

    // Linked as `windows-sys` links everything, so no import library has to be installed.
    #[link(name = "pdh.dll", kind = "raw-dylib", modifiers = "+verbatim")]
    unsafe extern "system" {
        fn PdhOpenQueryW(source: *const u16, user_data: usize, query: *mut Handle) -> u32;
        fn PdhAddEnglishCounterW(
            query: Handle,
            path: *const u16,
            user_data: usize,
            counter: *mut Handle,
        ) -> u32;
        fn PdhCollectQueryData(query: Handle) -> u32;
        fn PdhGetFormattedCounterArrayW(
            counter: Handle,
            format: u32,
            buffer_size: *mut u32,
            item_count: *mut u32,
            items: *mut CounterItem,
        ) -> u32;
        fn PdhCloseQuery(query: Handle) -> u32;
    }

    /// The mount point of the volume holding `path` (or its nearest existing ancestor), upper-case
    /// so that two spellings are one series.
    pub(super) fn volume_of(path: &Path) -> Result<String, String> {
        let absolute = std::path::absolute(path).map_err(|e| e.to_string())?;
        let existing = absolute
            .ancestors()
            .find(|candidate| candidate.exists())
            .ok_or("no existing ancestor")?;
        let wide: Vec<u16> = existing.as_os_str().encode_wide().chain(Some(0)).collect();
        // The mount point is never longer than the path it was taken from, plus a separator.
        let mut root = vec![0u16; wide.len() + 2];
        // SAFETY: `wide` is NUL-terminated and `root` is writable for the length passed with it;
        // the call keeps neither pointer.
        let ok = unsafe { GetVolumePathNameW(wide.as_ptr(), root.as_mut_ptr(), root.len() as u32) };
        if ok == 0 {
            return Err(std::io::Error::last_os_error().to_string());
        }
        let length = root.iter().position(|c| *c == 0).unwrap_or(root.len());
        Ok(String::from_utf16_lossy(&root[..length]).to_uppercase())
    }

    /// An open PDH query over the physical disks, kept across ticks.
    pub(super) struct DiskCounters {
        query: Handle,
        idle: Handle,
        queue: Option<Handle>,
        write: Option<Handle>,
        primed: bool,
    }

    // SAFETY: PDH handles have no thread affinity, and `DiskCounters` owns them exclusively:
    // every use goes through `&mut self` or `Drop`, so two threads never touch them at once.
    unsafe impl Send for DiskCounters {}

    impl Drop for DiskCounters {
        fn drop(&mut self) {
            // SAFETY: `query` was opened by `open` and is closed only here, which also frees its
            // counters.
            unsafe { PdhCloseQuery(self.query) };
        }
    }

    fn add(query: Handle, path: &str) -> Result<Handle, String> {
        let wide: Vec<u16> = path.encode_utf16().chain(Some(0)).collect();
        let mut counter: Handle = std::ptr::null_mut();
        // SAFETY: `query` is open, `wide` is NUL-terminated and `counter` is a writable slot.
        let status = unsafe { PdhAddEnglishCounterW(query, wide.as_ptr(), 0, &mut counter) };
        if status != 0 {
            return Err(format!("PdhAddEnglishCounterW {path}: {status:#x}"));
        }
        Ok(counter)
    }

    fn read(counter: Handle) -> Result<Instances, String> {
        let (mut size, mut count) = (0u32, 0u32);
        // SAFETY: a null buffer of size 0 asks for the size; `size` and `count` are writable.
        let status = unsafe {
            PdhGetFormattedCounterArrayW(
                counter,
                PDH_FMT_DOUBLE,
                &mut size,
                &mut count,
                std::ptr::null_mut(),
            )
        };
        if status != PDH_MORE_DATA {
            return Err(format!("PdhGetFormattedCounterArrayW sizing: {status:#x}"));
        }
        // `u64` elements give the alignment the items need.
        let mut buffer = vec![0u64; (size as usize).div_ceil(8)];
        let items = buffer.as_mut_ptr().cast::<CounterItem>();
        // SAFETY: `items` is writable for at least `size` bytes and suitably aligned.
        let status = unsafe {
            PdhGetFormattedCounterArrayW(counter, PDH_FMT_DOUBLE, &mut size, &mut count, items)
        };
        if status != 0 {
            return Err(format!("PdhGetFormattedCounterArrayW: {status:#x}"));
        }
        // SAFETY: the call succeeded, so the buffer starts with `count` initialised items.
        let items = unsafe { std::slice::from_raw_parts(items, count as usize) };
        let mut out = Instances::new();
        for item in items {
            // 0 = valid data, 1 = new data; anything else carries no usable number.
            if item.status > 1 || item.name.is_null() {
                continue;
            }
            // SAFETY: `name` points at a NUL-terminated string inside `buffer`, which is alive.
            let name = unsafe {
                let mut length = 0;
                while *item.name.add(length) != 0 {
                    length += 1;
                }
                String::from_utf16_lossy(std::slice::from_raw_parts(item.name, length))
            };
            if !name.is_empty() {
                out.push((name, item.value));
            }
        }
        Ok(out)
    }

    impl DiskCounters {
        pub(super) fn open() -> Result<Self, String> {
            let mut query: Handle = std::ptr::null_mut();
            // SAFETY: a null source is the live data of this machine; `query` is a writable slot.
            let status = unsafe { PdhOpenQueryW(std::ptr::null(), 0, &mut query) };
            if status != 0 {
                return Err(format!("PdhOpenQueryW: {status:#x}"));
            }
            // Built before the counters are added so that a failure still closes the query.
            let mut counters = Self {
                query,
                idle: std::ptr::null_mut(),
                queue: None,
                write: None,
                primed: false,
            };
            counters.idle = add(query, r"\PhysicalDisk(*)\% Idle Time")?;
            counters.queue = add(query, r"\PhysicalDisk(*)\Avg. Disk Queue Length").ok();
            counters.write = add(query, r"\PhysicalDisk(*)\Disk Write Bytes/sec").ok();
            Ok(counters)
        }

        pub(super) fn sample(&mut self, drives: &[String]) -> Io {
            // SAFETY: `query` is open for as long as `self` lives.
            let status = unsafe { PdhCollectQueryData(self.query) };
            if status != 0 {
                self.primed = false;
                return Io::unknown(&format!("PdhCollectQueryData: {status:#x}"));
            }
            if !std::mem::replace(&mut self.primed, true) {
                return Io::unknown("first reading: no delta yet");
            }
            match read(self.idle) {
                Ok(idle) => {
                    let optional =
                        |c: Option<Handle>| c.and_then(|c| read(c).ok()).unwrap_or_default();
                    summarize(drives, &idle, &optional(self.queue), &optional(self.write))
                }
                Err(error) => Io::unknown(&error),
            }
        }
    }
}

pub struct DiskProbe {
    paths: Vec<PathBuf>,
    #[cfg(windows)]
    counters: Option<win::DiskCounters>,
}

impl DiskProbe {
    /// `paths` name the volumes to report free space for; several paths may share one volume.
    pub fn new(paths: Vec<PathBuf>) -> Self {
        Self {
            paths,
            #[cfg(windows)]
            counters: None,
        }
    }

    /// One sample per distinct volume, scoped by its mount point (`C:\`). A path whose volume
    /// cannot be told keeps its own sample, scoped by the path and unknown.
    #[cfg(windows)]
    fn free_space(&self, at: i64) -> Vec<Sample> {
        const SOURCE: &str = "GetDiskFreeSpaceExW";
        let mut samples: Vec<Sample> = Vec::new();
        for path in &self.paths {
            let (scope, volume) = match win::volume_of(path) {
                Ok(volume) => (volume.clone(), Ok(volume)),
                Err(error) => (path.to_string_lossy().into_owned(), Err(error)),
            };
            if samples.iter().any(|s| s.series.scope == scope) {
                continue;
            }
            let free = volume.and_then(|volume| {
                crate::health::available_space(std::path::Path::new(&volume))
                    .map(|bytes| bytes as f64 / (1024.0 * 1024.0 * 1024.0))
                    .map_err(|e| e.to_string())
            });
            let series = SeriesId::scoped(series::DISK_FREE_GB, scope);
            samples.push(super::reading(series, at, SOURCE, free));
        }
        samples
    }

    #[cfg(windows)]
    fn io(&mut self, at: i64) -> Vec<Sample> {
        let drives: Vec<String> = self
            .paths
            .iter()
            .filter_map(|path| std::path::absolute(path).ok())
            .filter_map(|path| drive_of(&path.to_string_lossy()))
            .collect();
        // A query that could not be opened is tried again on the next tick.
        let opened = match self.counters.take() {
            Some(counters) => Ok(counters),
            None => win::DiskCounters::open(),
        };
        let io = match opened {
            Ok(counters) => self.counters.insert(counters).sample(&drives),
            Err(error) => Io::unknown(&error),
        };
        [
            (series::DISK_BUSY_PCT, io.busy_pct),
            (series::DISK_QUEUE, io.queue),
            (series::DISK_WRITE_MBPS, io.write_mbps),
        ]
        .into_iter()
        .map(|(name, value)| super::reading(SeriesId::global(name), at, "PDH", value))
        .collect()
    }
}

impl Probe for DiskProbe {
    fn name(&self) -> &'static str {
        "disk"
    }

    fn class(&self) -> ProbeClass {
        ProbeClass::Medium
    }

    #[cfg(windows)]
    fn sample(&mut self, at: i64) -> Vec<Sample> {
        let mut samples = self.free_space(at);
        samples.extend(self.io(at));
        samples
    }

    #[cfg(not(windows))]
    fn sample(&mut self, at: i64) -> Vec<Sample> {
        let free = self.paths.iter().map(|path| {
            SeriesId::scoped(series::DISK_FREE_GB, path.to_string_lossy().into_owned())
        });
        let io = [
            series::DISK_BUSY_PCT,
            series::DISK_QUEUE,
            series::DISK_WRITE_MBPS,
        ]
        .into_iter()
        .map(SeriesId::global);
        free.chain(io)
            .map(|id| Sample::unsupported(id, at))
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn instances(values: &[(&str, f64)]) -> Instances {
        values.iter().map(|(n, v)| (n.to_string(), *v)).collect()
    }

    fn drives(letters: &[&str]) -> Vec<String> {
        letters.iter().map(|l| l.to_string()).collect()
    }

    /// Parity with the fold at the end of `_win_disk_sample` (`scripts/heavy_cost.py`): from
    /// these counters it gives `busy_pct` 62.7 and `queue` 3.46 for drive `D:`.
    #[test]
    fn busy_and_queue_match_the_broker_for_the_same_counters() {
        let idle = instances(&[("0 C:", 10.0), ("1 D: E:", 37.26), ("_Total", 1.0)]);
        let queue = instances(&[("0 C:", 9.0), ("1 D: E:", 3.456), ("_Total", 12.0)]);
        let write = instances(&[("0 C:", 1048576.0), ("1 D: E:", 3145728.0)]);

        let one = summarize(&drives(&["D:"]), &idle, &queue, &write);
        assert_eq!((one.busy_pct, one.queue), (Ok(62.7), Ok(3.46)));
        assert_eq!(one.write_mbps, Ok(3.0));

        // No instance holds the drive: every disk but `_Total`, the worst one winning.
        let all = summarize(&drives(&["Z:"]), &idle, &queue, &write);
        assert_eq!((all.busy_pct, all.queue), (Ok(90.0), Ok(9.0)));
        assert_eq!(all.write_mbps, Ok(4.0));
    }

    #[test]
    fn missing_counters_are_unknown_with_a_reason() {
        let none = summarize(&[], &instances(&[("_Total", 1.0)]), &[], &[]);
        assert!(none.busy_pct.is_err() && none.queue.is_err() && none.write_mbps.is_err());

        // `100 - idle` is clamped, and the other counters fail on their own.
        let idle_only = summarize(&[], &instances(&[("0 C:", 130.0)]), &[], &[]);
        assert_eq!(idle_only.busy_pct, Ok(0.0));
        assert!(idle_only.queue.is_err() && idle_only.write_mbps.is_err());
    }

    #[test]
    fn the_drive_is_the_letter_of_the_path() {
        assert_eq!(drive_of(r"c:\a\b").as_deref(), Some("C:"));
        assert_eq!(drive_of(r"\\?\D:\a").as_deref(), Some("D:"));
        assert_eq!(drive_of(r"\\server\share\a"), None);
    }

    #[cfg(windows)]
    #[test]
    fn reads_the_disks_of_this_machine() {
        let temp = std::env::temp_dir();
        let mut probe = DiskProbe::new(vec![temp.clone(), temp.join("not-created-yet")]);

        let first = probe.sample(1);
        let free: Vec<_> = first
            .iter()
            .filter(|s| s.series.name == series::DISK_FREE_GB)
            .collect();
        assert_eq!(free.len(), 1, "one volume, one sample: {first:?}");
        assert!(free[0].value.is_some_and(|gb| gb > 0.0), "{first:?}");

        std::thread::sleep(std::time::Duration::from_millis(100));
        let second = probe.sample(2);
        let busy = second
            .iter()
            .find(|s| s.series.name == series::DISK_BUSY_PCT)
            .expect("a busy sample");
        let pct = busy.value.unwrap_or_else(|| panic!("{second:?}"));
        assert!((0.0..=100.0).contains(&pct), "{pct}");
    }
}
