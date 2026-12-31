//! The detached job of a brokered verification unit. A keeper (`job_keeper.py`) that outlives the
//! daemon runs the command and writes `<base>.pid`, `.log` and `.exit`, holding a lock on
//! `<base>.lock` while it lives. `verify_runs.job` keeps `<base>`, so after a restart the daemon
//! reattaches to the job or adopts its result instead of running the unit again.

use std::fs;
use std::io::{self, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

use crate::gate::{ArgvOutcome, Watch};
use crate::resources::kinds::{Creator, Owner, OwnerKind, SiteKind, SiteSpec};
use crate::resources::sites::ensure_dir;

const KEEPER: &str = include_str!("job_keeper.py");
/// The tail kept of a job's output, the direct runner's own cap.
const OUTPUT_CAP: usize = 1 << 20;
/// How long the launcher has to report that the keeper owns the job.
const LAUNCH_WAIT: Duration = Duration::from_secs(60);
/// How often a followed job's files are read, at the most.
const READ_EVERY: Duration = Duration::from_millis(500);
const EXTENSIONS: [&str; 6] = ["py", "lock", "pid", "cpu", "log", "exit"];
#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// How a job's command ended.
pub(crate) struct Exit {
    code: Option<i32>,
    /// The command could not be started.
    error: Option<String>,
}

pub(crate) enum State {
    /// The keeper, with this pid, is alive.
    Running(u32),
    Finished(Exit),
    /// No keeper and no result: nothing to reattach to.
    Gone,
}

fn file(base: &Path, extension: &str) -> PathBuf {
    let mut name = base.as_os_str().to_owned();
    name.push(".");
    name.push(extension);
    PathBuf::from(name)
}

/// The base path of a new job of `unit`, under the machine root.
pub(super) fn new_base(root: &Path, unit: i64) -> io::Result<PathBuf> {
    let dir = root.join("verify-jobs");
    ensure_dir(SiteSpec {
        kind: SiteKind::HeavyState,
        path: dir.clone(),
        project_id: None,
        owner: Owner {
            kind: OwnerKind::System,
            id: None,
        },
        created_by: Creator::Nucleos,
        cap_bytes: SiteKind::HeavyState.default_cap_bytes(),
        // Never reclaimed by age: a running job's files live here.
        retention: SiteKind::HeavyState.default_retention(),
    })?;
    Ok(dir.join(format!("{unit}-{}", super::now_ms())))
}

fn read_exit(base: &Path) -> Option<Exit> {
    let text = fs::read_to_string(file(base, "exit")).ok()?;
    let error = text.strip_prefix("error ").map(str::to_owned);
    Some(Exit {
        code: text.trim().parse().ok(),
        error,
    })
}

fn is_held(base: &Path) -> bool {
    let lock = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(file(base, "lock"));
    lock.is_ok_and(|lock| matches!(lock.try_lock(), Err(fs::TryLockError::WouldBlock)))
}

pub(crate) fn state(base: &Path) -> State {
    if let Some(exit) = read_exit(base) {
        return State::Finished(exit);
    }
    let pid = fs::read_to_string(file(base, "pid"))
        .ok()
        .and_then(|text| text.trim().parse().ok());
    match pid {
        Some(pid) if is_held(base) => State::Running(pid),
        // It may have finished between the two reads.
        _ => read_exit(base).map_or(State::Gone, State::Finished),
    }
}

/// Starts `argv` as a job at `base`. Returns once the keeper owns it.
pub(super) async fn spawn(
    base: &Path,
    argv: &[String],
    cwd: &Path,
    env: &[(String, String)],
) -> io::Result<()> {
    let keeper = file(base, "py");
    tokio::fs::write(&keeper, KEEPER).await?;
    let python = if cfg!(windows) { "python" } else { "python3" };
    let mut command = tokio::process::Command::new(python);
    command
        .arg("-I")
        .arg(&keeper)
        .arg("launch")
        .arg(base)
        .args(argv)
        .envs(env.iter().map(|(name, value)| (name, value)))
        .current_dir(cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        // The launcher only: the keeper is no child of this handle.
        .kill_on_drop(true);
    #[cfg(windows)]
    command.creation_flags(CREATE_NO_WINDOW);
    let status = tokio::time::timeout(LAUNCH_WAIT, command.status())
        .await
        .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "the job keeper did not start"))??;
    if status.success() {
        Ok(())
    } else {
        Err(io::Error::other(format!(
            "the job keeper did not start: {status}"
        )))
    }
}

#[derive(Default)]
struct Tail {
    bytes: Vec<u8>,
    truncated: bool,
    offset: u64,
}

impl Tail {
    /// Reads what the job has written since the last call, showing it to `watch`.
    fn read(&mut self, base: &Path, watch: &dyn Watch) {
        let Ok(mut log) = fs::File::open(file(base, "log")) else {
            return;
        };
        if log.seek(SeekFrom::Start(self.offset)).is_err() {
            return;
        }
        let mut chunk = vec![0; 64 * 1024];
        while let Ok(count @ 1..) = log.read(&mut chunk) {
            self.offset += count as u64;
            watch.output(&chunk[..count]);
            self.bytes.extend_from_slice(&chunk[..count]);
            if self.bytes.len() > 2 * OUTPUT_CAP {
                self.bytes.drain(..self.bytes.len() - OUTPUT_CAP);
                self.truncated = true;
            }
        }
    }

    fn render(&self) -> String {
        let start = self.bytes.len().saturating_sub(OUTPUT_CAP);
        let text = String::from_utf8_lossy(&self.bytes[start..]);
        if self.truncated || start > 0 {
            format!("…[output truncated; showing tail]\n{text}")
        } else {
            text.into_owned()
        }
    }
}

fn modified(path: &Path) -> Option<SystemTime> {
    fs::metadata(path).and_then(|meta| meta.modified()).ok()
}

/// Follows the job at `base` to its end, as the direct runner does a child: output to `watch`,
/// killed when `watch` says so or `timeout` after the job (not this call) started. `None` when the
/// job is gone with no result. Dropping the future leaves the job running.
pub(super) async fn follow(
    base: &Path,
    timeout: Duration,
    watch: Arc<dyn Watch>,
) -> Option<ArgvOutcome> {
    let started = modified(&file(base, "pid")).unwrap_or_else(SystemTime::now);
    let mut tail = Tail::default();
    let mut ticks = tokio::time::interval(READ_EVERY.min(watch.interval()));
    let mut asked = Instant::now();
    loop {
        ticks.tick().await;
        // Read before the output, so a finished job's last lines are all in.
        let now = state(base);
        tail.read(base, watch.as_ref());
        let elapsed = started.elapsed().unwrap_or_default();
        match now {
            State::Finished(exit) => {
                let duration = modified(&file(base, "exit"))
                    .and_then(|end| end.duration_since(started).ok())
                    .unwrap_or(elapsed);
                return Some(ArgvOutcome {
                    exit_code: exit.code,
                    tail: tail.render(),
                    duration,
                    timed_out: false,
                    error: exit.error,
                });
            }
            State::Gone => return None,
            State::Running(pid) => {
                let mut stop = elapsed >= timeout;
                if !stop && asked.elapsed() >= watch.interval() {
                    asked = Instant::now();
                    stop = watch.kill(cpu_time(base));
                }
                if stop {
                    kill_tree(pid);
                    tail.read(base, watch.as_ref());
                    return Some(ArgvOutcome {
                        exit_code: None,
                        tail: tail.render(),
                        duration: elapsed,
                        timed_out: true,
                        error: None,
                    });
                }
            }
        }
    }
}

/// What the keeper last recorded of the CPU time its tree has used.
fn cpu_time(base: &Path) -> Option<Duration> {
    let text = fs::read_to_string(file(base, "cpu")).ok()?;
    text.trim().parse().ok().map(Duration::from_micros)
}

#[cfg(windows)]
fn kill_tree(pid: u32) {
    use std::os::windows::process::CommandExt;
    let _ = std::process::Command::new("taskkill")
        .args(["/T", "/F", "/PID", &pid.to_string()])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .creation_flags(CREATE_NO_WINDOW)
        .status();
}

/// The keeper leads its own session, so its pid names the whole group.
#[cfg(not(windows))]
fn kill_tree(pid: u32) {
    // Never 0 (the daemon's own group) nor 1 (init's).
    let Some(group) = libc::pid_t::try_from(pid).ok().filter(|group| *group > 1) else {
        return;
    };
    // SAFETY: `killpg` reads two integers and touches no memory of this process.
    let _ = unsafe { libc::killpg(group, libc::SIGKILL) };
}

/// Kills the job at `base`, when it still runs.
pub(super) fn kill(base: &Path) {
    if let State::Running(pid) = state(base) {
        kill_tree(pid);
    }
}

/// Removes the files of a job whose attempt is over.
pub(super) fn discard(base: &Path) {
    for extension in EXTENSIONS {
        // Best effort: a killed job may still hold one for a moment, and a leftover is inert.
        let _ = fs::remove_file(file(base, extension));
    }
}
