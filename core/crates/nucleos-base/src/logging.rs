use std::fs::{File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use tracing_appender::non_blocking::WorkerGuard;
use tracing_subscriber::EnvFilter;
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::util::SubscriberInitExt;

/// Size bound of one log file, and how many are kept (the live one plus the rotated ones).
/// The directory therefore never holds more than `LOG_MAX_FILES * LOG_MAX_BYTES` (50 MB).
const LOG_MAX_BYTES: u64 = 10 * 1024 * 1024;
const LOG_MAX_FILES: usize = 5;
/// After a failed open, wait this long before trying again, so an unwritable directory costs one
/// syscall per interval and not one per log line.
const REOPEN_BACKOFF: Duration = Duration::from_secs(30);

/// A `Write` that appends to `<dir>/<name>` and, when the next write would push it past `max_bytes`,
/// shifts `name` -> `name.1` -> ... -> `name.{max_files-1}` (the oldest is deleted). It never
/// returns an error and never panics: every failure is swallowed and the line is dropped.
pub struct SizeRotatingWriter {
    dir: PathBuf,
    name: String,
    max_bytes: u64,
    max_files: usize,
    file: Option<File>,
    size: u64,
    retry_at: Option<Instant>,
}

impl SizeRotatingWriter {
    pub fn new(dir: &Path, name: &str, max_bytes: u64, max_files: usize) -> Self {
        Self {
            dir: dir.to_path_buf(),
            name: name.to_string(),
            max_bytes: max_bytes.max(1),
            max_files: max_files.max(1),
            file: None,
            size: 0,
            retry_at: None,
        }
    }

    fn path(&self, index: usize) -> PathBuf {
        if index == 0 {
            self.dir.join(&self.name)
        } else {
            self.dir.join(format!("{}.{index}", self.name))
        }
    }

    fn open(&mut self) {
        if self.file.is_some() || self.retry_at.is_some_and(|at| Instant::now() < at) {
            return;
        }
        let _ = std::fs::create_dir_all(&self.dir);
        match OpenOptions::new()
            .create(true)
            .append(true)
            .open(self.path(0))
        {
            Ok(file) => {
                self.size = file.metadata().map(|m| m.len()).unwrap_or(0);
                self.file = Some(file);
                self.retry_at = None;
            }
            Err(_) => self.retry_at = Some(Instant::now() + REOPEN_BACKOFF),
        }
    }

    fn rotate(&mut self) {
        self.file = None; // close before renaming: Windows refuses to rename an open file
        let last = self.max_files - 1;
        if last == 0 {
            let _ = std::fs::remove_file(self.path(0));
        } else {
            let _ = std::fs::remove_file(self.path(last));
            for i in (0..last).rev() {
                let _ = std::fs::rename(self.path(i), self.path(i + 1));
            }
        }
        self.size = 0;
    }
}

impl Write for SizeRotatingWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.open();
        if self.file.is_some() && self.size > 0 && self.size + buf.len() as u64 > self.max_bytes {
            self.rotate();
            self.open();
        }
        if let Some(file) = self.file.as_mut() {
            match file.write_all(buf) {
                Ok(()) => self.size += buf.len() as u64,
                Err(_) => {
                    self.file = None;
                    self.retry_at = Some(Instant::now() + REOPEN_BACKOFF);
                }
            }
        }
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        if let Some(file) = self.file.as_mut() {
            let _ = file.flush();
        }
        Ok(())
    }
}

/// Initializes a `tracing` subscriber that writes to both stdout and a size-rotating log file inside
/// `log_dir` (`nucleos-core.log`, then `.log.1` .. `.log.4`), filtered by `RUST_LOG` or
/// `info,sqlx=warn` by default. Returns a `WorkerGuard` that MUST be kept alive for the lifetime of
/// `main()` — the non-blocking file writer flushes on drop.
///
/// Fails open: a directory that cannot be created or written leaves the file log silent and the
/// stdout log working. A log must never be the reason the daemon does not start.
pub fn init(log_dir: &Path) -> WorkerGuard {
    let _ = std::fs::create_dir_all(log_dir);
    let stranded = remove_pre_rotation_logs(log_dir);
    if stranded > 0 {
        // Before the subscriber exists, so this cannot be logged. Printed instead of dropped
        // silently: deleting a person's files is not something to do without saying so.
        println!("nucleos-core: removed {stranded} log file(s) from before daily rotation");
    }
    let writer = SizeRotatingWriter::new(log_dir, "nucleos-core.log", LOG_MAX_BYTES, LOG_MAX_FILES);
    let (non_blocking, guard) = tracing_appender::non_blocking(writer);
    let filter =
        EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info,sqlx=warn"));

    let file_layer = tracing_subscriber::fmt::layer()
        .with_writer(non_blocking)
        .with_ansi(false);
    let stdout_layer = tracing_subscriber::fmt::layer().with_writer(std::io::stdout);

    // `try_init`: a second global subscriber is not worth a panic either.
    let _ = tracing_subscriber::registry()
        .with(filter)
        .with(file_layer)
        .with(stdout_layer)
        .try_init();

    guard
}

/// PURE: whether a file name is one this appender wrote before it took its current shape.
///
/// The old name put the date last (`nucleos-core.log.2026-07-22`); the current one puts it in the
/// middle (`nucleos-core.2026-07-22.log`). That matters because `max_log_files` only ever deletes
/// files it RECOGNISES, and it recognises the current pattern — so everything written under the old
/// one sits outside retention permanently. 52 MB of it on the machine where this was found, the
/// largest single file 35 MB.
///
/// Deliberately strict: the prefix, then a date and nothing else. A loose match here deletes
/// somebody's notes out of a directory they did not expect to be swept.
fn is_pre_rotation_log(name: &str) -> bool {
    let Some(date) = name.strip_prefix("nucleos-core.log.") else {
        return false;
    };
    date.len() == 10
        && date.split('-').count() == 3
        && date.chars().all(|c| c.is_ascii_digit() || c == '-')
}

/// Removes them, once, at startup. Returns how many went.
///
/// Renaming them into the current pattern would be worse than deleting: it would put pre-rotation
/// days back inside the retention window, and `max_log_files` would then delete RECENT logs to keep
/// the count — losing the days somebody is actually likely to want.
fn remove_pre_rotation_logs(log_dir: &Path) -> usize {
    let Ok(entries) = std::fs::read_dir(log_dir) else {
        return 0;
    };
    entries
        .flatten()
        .filter(|entry| {
            entry.file_name().to_str().is_some_and(is_pre_rotation_log)
                && std::fs::remove_file(entry.path()).is_ok()
        })
        .count()
}

#[cfg(test)]
mod tests {
    use super::{SizeRotatingWriter, is_pre_rotation_log, remove_pre_rotation_logs};
    use std::io::Write;

    /// The bound that matters: however much is written, at most `max_files` files exist and none is
    /// larger than `max_bytes` (lines are smaller than the bound, as log lines are).
    #[test]
    fn rotation_keeps_file_count_and_size_bounded() {
        let dir = tempfile::tempdir().unwrap();
        let (max_bytes, max_files) = (1000u64, 3usize);
        let mut w = SizeRotatingWriter::new(dir.path(), "t.log", max_bytes, max_files);
        let line = [b'x'; 99];
        for _ in 0..200 {
            w.write_all(&line).unwrap();
        }
        w.flush().unwrap();
        let sizes: Vec<u64> = std::fs::read_dir(dir.path())
            .unwrap()
            .flatten()
            .map(|e| e.metadata().unwrap().len())
            .collect();
        assert!(sizes.len() <= max_files, "files: {}", sizes.len());
        assert!(sizes.len() > 1, "rotation never happened");
        assert!(sizes.iter().all(|&s| s <= max_bytes), "sizes: {sizes:?}");
    }

    /// Fail open: an unwritable location swallows the lines and reports success.
    #[test]
    fn an_unwritable_directory_does_not_fail_or_panic() {
        let dir = tempfile::tempdir().unwrap();
        let blocker = dir.path().join("file");
        std::fs::write(&blocker, b"x").unwrap();
        // A directory "inside" a regular file can be neither created nor opened.
        let mut w = SizeRotatingWriter::new(&blocker.join("logs"), "t.log", 100, 2);
        assert_eq!(w.write(b"hello").unwrap(), 5);
        w.flush().unwrap();
    }

    /// The sweep has to recognise exactly the shape it was written to recognise, and nothing near
    /// it. A loose match deletes files out of a directory somebody did not expect to be swept.
    #[test]
    fn only_the_pre_rotation_name_is_recognised() {
        assert!(is_pre_rotation_log("nucleos-core.log.2026-07-22"));
        for kept in [
            // The current pattern — retention already owns these.
            "nucleos-core.2026-07-22.log",
            // The live file, and the daemon's other log.
            "nucleos-core.log",
            "nucleos-daemon.log",
            // Right prefix, and then anything at all that is not a date.
            "nucleos-core.log.backup",
            "nucleos-core.log.2026-07-22.zip",
            "nucleos-core.log.",
            // Somebody else's file that merely starts alike.
            "nucleos-core-notes.log.2026-07-22",
            "notes.txt",
        ] {
            assert!(!is_pre_rotation_log(kept), "must not be swept: {kept}");
        }
    }

    #[test]
    fn the_sweep_takes_the_stranded_files_and_leaves_the_rest() {
        let dir = tempfile::tempdir().unwrap();
        for name in [
            "nucleos-core.log.2026-07-22",
            "nucleos-core.log.2026-07-26",
            "nucleos-core.2026-08-08.log",
            "nucleos-daemon.log",
        ] {
            std::fs::write(dir.path().join(name), b"x").unwrap();
        }

        assert_eq!(remove_pre_rotation_logs(dir.path()), 2);

        let left: Vec<String> = std::fs::read_dir(dir.path())
            .unwrap()
            .flatten()
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(left.len(), 2, "what is left: {left:?}");
        assert!(left.contains(&"nucleos-core.2026-08-08.log".to_string()));
        assert!(left.contains(&"nucleos-daemon.log".to_string()));
    }

    /// A directory that is not there is not an error worth taking startup down for.
    #[test]
    fn a_missing_log_directory_sweeps_nothing() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(remove_pre_rotation_logs(&dir.path().join("nowhere")), 0);
    }

    // Deliberately does NOT call `init()` (which installs a *global* subscriber and would panic if a
    // second test set one too). `with_default` scopes a subscriber to this closure instead.
    #[test]
    fn writing_a_log_line_creates_the_daily_log_file() {
        let dir = tempfile::tempdir().unwrap();
        let file_appender = tracing_appender::rolling::daily(dir.path(), "nucleos-core.log");
        let (non_blocking, guard) = tracing_appender::non_blocking(file_appender);
        let subscriber = tracing_subscriber::fmt().with_writer(non_blocking).finish();

        tracing::subscriber::with_default(subscriber, || {
            tracing::info!("test log line");
        });
        drop(guard); // flush the non-blocking writer before reading the directory back

        let entries: Vec<_> = std::fs::read_dir(dir.path()).unwrap().collect();
        assert!(!entries.is_empty(), "expected a rotated log file to exist");
    }
}
