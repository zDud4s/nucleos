//! Killing a spawned process's whole TREE, and the two platform contracts that make that possible.
//!
//! `kill_on_drop` reaches the direct child and stops there. Every program this daemon spawns is a
//! supervisor of something (`claude`/`codex` run bash, cargo, git, node; `git push` runs ssh and a
//! credential helper). Terminating only the parent orphans them, and an orphaned `cargo build`
//! keeps file locks inside the worktree, so `git worktree remove` fails through its whole backoff.
//!
//! **This module owns the spawn as well as the kill**, and that pairing is why it exists:
//!
//! - Off Windows, `kill -KILL -<pid>` names a process *group* led by `<pid>`, which nothing created,
//!   so every child inherited the daemon's group and the kill hit nothing or somebody else's group.
//! - On Windows, `taskkill /T` walks parent/child links in a process snapshot.
//!   **Measured: those links do not survive MSYS's `fork` emulation.** `sh -c 'sleep 30 & sleep
//!   30'` leaves a `sleep` whose recorded Windows parent is an already-exited forked stub, so `/T`
//!   finds no such child and the grandchild outlives the kill (the `bash` -> `cargo` shape).
//!
//! So each platform gets the primitive that actually holds a set of processes together, established
//! at the moment that platform requires:
//!
//! | | Unix | Windows |
//! |---|---|---|
//! | Primitive | process group | job object |
//! | Established | `spawn_in_own_group`, BEFORE the spawn | `TreeKiller::new`, just AFTER it |
//! | Reaches a descendant spawned later | yes (inherits the group) | yes (inherits the job) |
//!
//! When a job cannot be created or assigned the refusal is logged, and the Windows half falls back
//! to walking the tree itself (parent links plus MSYS's own process table), so a refusal degrades
//! rather than doing nothing.

/// Prepares `command` so a `TreeKiller` on its pid can name every process it goes on to spawn.
///
/// Unix only, because that is the platform whose primitive has to exist before the child does: the
/// child becomes its own process-group leader, so `killpg` on its pid reaches it and everything it
/// spawned — and nothing else. It also detaches the child from the daemon's terminal group, which is
/// wanted anyway: a Ctrl-C in the daemon's console should not reach a gate command mid-measurement.
///
/// On Windows this does nothing and the work is `TreeKiller::new`'s, because a job object is assigned
/// to a process that already exists. **Calling this is still mandatory at every call site**:
/// skipping it on one platform reintroduces the defect this module exists to end.
pub fn spawn_in_own_group(command: &mut tokio::process::Command) -> &mut tokio::process::Command {
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        // Through `as_std_mut` rather than tokio's same-named wrapper, to stay independent of the
        // tokio version.
        command.as_std_mut().process_group(0);
    }
    command
}

/// Kills a spawned process's whole tree when it is dropped, unless disarmed first.
///
/// **Sound only while the `Child` is still alive**, because the open process handle is what stops
/// Windows reusing the pid. So every call site owes two things: `disarm()` the moment the child is
/// reaped, and declare the killer AFTER the child so it drops FIRST.
///
/// On Windows `new` opens the process and puts it in a fresh job object, and between `spawn()` and
/// this call a descendant would escape that job. The window is the startup latency of a program
/// that has not run any of its own code yet, the price of not spawning suspended.
pub struct TreeKiller {
    pid: u32,
    armed: bool,
    /// The Windows job object holding the child and everything it spawns, when one could be made.
    #[cfg(windows)]
    job: Option<windows::Job>,
}

impl TreeKiller {
    pub fn new(pid: u32) -> Self {
        Self {
            pid,
            armed: true,
            #[cfg(windows)]
            job: windows::Job::capture(pid),
        }
    }

    /// The direct child has exited and its output is drained: terminates whatever is still in its
    /// tree (Windows: `TerminateJobObject` on the job; Unix: SIGTERM then SIGKILL to the process
    /// group) and disarms the killer. This is what a call site wants by default after reaping.
    ///
    /// The Windows job is made WITHOUT `KILL_ON_JOB_CLOSE`, so dropping a disarmed killer leaves a
    /// background child (a gate step's `&` job) alive for ever. Call it only AFTER the child's pipes
    /// were drained, or output in flight is lost. A no-op when already disarmed or killed.
    pub fn reap(&mut self) {
        self.kill_now();
    }

    /// Disarms WITHOUT killing: whatever is left in the tree is deliberately allowed to outlive the
    /// child (a daemon the command was meant to start, say). The opt-out from [`Self::reap`]; a
    /// call site that has no such intent should call `reap` instead.
    pub fn release(&mut self) {
        self.armed = false;
    }

    /// Old name of [`Self::release`]; new code should use `reap` or `release`.
    pub fn disarm(&mut self) {
        self.release();
    }

    /// Kills now rather than at drop, for the call sites that must take the tree down *before* they
    /// let go of the child — a timeout that still has to reap the process, or a drain that cannot
    /// finish while a leftover grandchild holds the pipe.
    pub fn kill_now(&mut self) {
        if self.armed {
            self.terminate();
            self.armed = false;
        }
    }

    /// The CPU time (user + kernel) the whole tree has used so far, or `None` when it cannot be
    /// read. Windows: the job's accounting, which keeps what exited members used.
    #[cfg(windows)]
    pub fn cpu_time(&self) -> Option<std::time::Duration> {
        self.job.as_ref()?.cpu_time()
    }

    /// Linux and macOS: the sum over the process group's members, each with the children it reaped.
    #[cfg(not(windows))]
    pub fn cpu_time(&self) -> Option<std::time::Duration> {
        group_cpu_time(self.pid)
    }

    #[cfg(windows)]
    fn terminate(&self) {
        // The job when there is one, and only then the snapshot walk: the fallback is strictly
        // weaker, for when the OS refused us a job.
        match &self.job {
            Some(job) => job.terminate(),
            None => windows::kill_unheld_tree(self.pid),
        }
    }

    #[cfg(not(windows))]
    fn terminate(&self) {
        kill_process_group(self.pid);
    }
}

impl Drop for TreeKiller {
    fn drop(&mut self) {
        if self.armed {
            self.terminate();
        }
    }
}

/// A set of processes that dies when THIS process dies, however this process dies.
///
/// [`TreeKiller`] does not cover this. It kills on `Drop`, and `TerminateProcess` (what
/// `Stop-Process`, Task Manager and a crash do) runs no destructor and leaves every child alive.
/// `kill_on_drop(true)` on the sidecar supervisor was inert against that: orphaned sidecars kept
/// the loopback port, so every freshly spawned sidecar died at `bind` and was "restarted" forever
/// while the daemon reported `running` about the wrong process.
///
/// The Windows primitive is a job object with `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`. The kernel
/// holds the set, so the promise is kept by the OS even when our code never gets to run.
///
/// Same primitive as [`TreeKiller`]'s and the OPPOSITE flag, deliberately: there, closing the
/// handle must not kill, because `disarm()` says "these are yours now". Here, closing the handle is
/// the only signal that will still be delivered.
///
/// Off Windows this adopts nothing: there is no job object. What takes the sidecars down with a
/// hard-killed daemon there is the stdin lifeline `sidecar::supervise` gives each of them
/// (`sidecar::LIFELINE_VAR`): the kernel closes this process's end of the pipe however it dies,
/// and each sidecar shuts down on EOF. On Windows both hold, the job object and the lifeline.
pub struct Litter {
    #[cfg(windows)]
    job: Option<windows::Job>,
}

impl Litter {
    pub fn new() -> Self {
        Self {
            #[cfg(windows)]
            job: windows::Job::create(true),
        }
    }

    /// Puts a process, and everything it goes on to spawn, into the set.
    ///
    /// Best effort: refusing to start a child it could not adopt would trade a leak for an outage,
    /// so a refusal is REPORTED (`false`), never an error. Same lifetime rule as [`TreeKiller`]: the
    /// pid must belong to a child the caller still holds, or Windows may have reused it.
    ///
    /// ORDER MATTERS on Windows: adopt BEFORE a [`TreeKiller`] is made for the same child. The
    /// killer's fresh job nests under this one, but a shared job that has members refuses a process
    /// already in a job of its own. A process already held here answers `true`. Off Windows there
    /// is no job, so nothing is adopted and the answer is `false`.
    pub fn adopt(&self, pid: u32) -> bool {
        #[cfg(windows)]
        if let Some(job) = &self.job {
            return job.contains(pid) || job.adopt(pid);
        }
        let _ = pid;
        false
    }
}

impl Default for Litter {
    fn default() -> Self {
        Self::new()
    }
}

/// Whether a process with this pid is running right now. Reports and touches nothing.
///
/// For a caller holding a pid it recorded while the `Child` was alive, before declaring its owner
/// dead. A pid can be reissued, so `true` means "something holds this pid", the safe direction: it
/// can only keep a run alive, never end one.
#[cfg(windows)]
pub fn pid_alive(pid: u32) -> bool {
    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::System::Threading::{
        GetExitCodeProcess, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
    };
    // `STILL_ACTIVE`, the exit code a running process reports.
    const STILL_ACTIVE: u32 = 259;
    if pid == 0 {
        return false;
    }
    // SAFETY: the handle is checked before use and closed on every path out.
    unsafe {
        let process = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if process.is_null() {
            return false;
        }
        let mut code: u32 = 0;
        let queried = GetExitCodeProcess(process, &mut code);
        CloseHandle(process);
        queried != 0 && code == STILL_ACTIVE
    }
}

/// See the Windows twin above. `kill(pid, 0)` delivers nothing; EPERM means it exists but is not ours.
#[cfg(unix)]
pub fn pid_alive(pid: u32) -> bool {
    let Some(pid) = libc::pid_t::try_from(pid).ok().filter(|pid| *pid > 0) else {
        return false;
    };
    // SAFETY: `kill` with signal 0 reads two integers and touches no memory of this process.
    if unsafe { libc::kill(pid, 0) } == 0 {
        return true;
    }
    std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
}

/// macOS has no `/proc`: libproc lists the group and reads each member.
#[cfg(target_os = "macos")]
#[allow(deprecated)] // libc points its Mach clock names at another crate; one call does not need it.
fn group_cpu_time(group: u32) -> Option<std::time::Duration> {
    let group = libc::pid_t::try_from(group)
        .ok()
        .filter(|group| *group > 1)?;
    let mut pids: Vec<libc::pid_t> = vec![0; 1024];
    let listed = loop {
        let bytes = libc::c_int::try_from(std::mem::size_of_val(pids.as_slice())).ok()?;
        // SAFETY: the buffer is live and `bytes` is its size.
        let count = unsafe { libc::proc_listpgrppids(group, pids.as_mut_ptr().cast(), bytes) };
        let count = usize::try_from(count).ok()?;
        if count < pids.len() {
            break count;
        }
        // A full buffer may have left members out.
        pids.resize(pids.len() * 2, 0);
    };
    let mut ticks = 0_u64;
    let mut found = false;
    for &pid in pids.iter().take(listed).filter(|pid| **pid > 0) {
        // SAFETY: the struct is plain integers, so all zeroes is a valid value of it.
        let mut usage: libc::rusage_info_v2 = unsafe { std::mem::zeroed() };
        // SAFETY: the out-pointer is a live struct of the flavor asked for.
        let read =
            unsafe { libc::proc_pid_rusage(pid, libc::RUSAGE_INFO_V2, (&raw mut usage).cast()) };
        // It exited since it was listed.
        if read != 0 {
            continue;
        }
        found = true;
        ticks = ticks
            .saturating_add(usage.ri_user_time)
            .saturating_add(usage.ri_system_time)
            .saturating_add(usage.ri_child_user_time)
            .saturating_add(usage.ri_child_system_time);
    }
    if !found {
        return None;
    }
    // The times are in Mach ticks, which are nanoseconds on Intel only.
    let mut base = libc::mach_timebase_info { numer: 0, denom: 0 };
    // SAFETY: the out-pointer is a live struct.
    let read = unsafe { libc::mach_timebase_info(&raw mut base) };
    if read != 0 || base.denom == 0 {
        return None;
    }
    let nanos = u128::from(ticks) * u128::from(base.numer) / u128::from(base.denom);
    Some(std::time::Duration::from_nanos(
        u64::try_from(nanos).unwrap_or(u64::MAX),
    ))
}

#[cfg(all(not(windows), not(target_os = "macos")))]
fn group_cpu_time(group: u32) -> Option<std::time::Duration> {
    // SAFETY: `sysconf` reads one integer and touches no memory of this process.
    let per_second = u64::try_from(unsafe { libc::sysconf(libc::_SC_CLK_TCK) })
        .ok()
        .filter(|ticks| *ticks > 0)?;
    let mut ticks = 0_u64;
    let mut found = false;
    for entry in std::fs::read_dir("/proc").ok()?.flatten() {
        let Ok(stat) = std::fs::read_to_string(entry.path().join("stat")) else {
            continue;
        };
        // Fields after the command name, which may itself hold spaces and parentheses:
        // state ppid pgrp ... utime(11) stime cutime cstime(14).
        let Some((_, rest)) = stat.rsplit_once(')') else {
            continue;
        };
        let fields: Vec<&str> = rest.split_whitespace().collect();
        if fields.get(2).and_then(|pgrp| pgrp.parse().ok()) != Some(group) {
            continue;
        }
        found = true;
        ticks += fields
            .iter()
            .skip(11)
            .take(4)
            .filter_map(|field| field.parse::<u64>().ok())
            .sum::<u64>();
    }
    found.then(|| std::time::Duration::from_millis(ticks.saturating_mul(1000) / per_second))
}

/// Sends `signal` to the process group `pid` leads, and to nothing else.
///
/// `killpg(2)` and not the `kill` program, by measurement: Ubuntu 24.04's `/usr/bin/kill`
/// (procps-ng 4.0.4) misreads `kill -KILL -<pid>` (`kill -0 -99999`, a nonexistent group, exits 0)
/// and the signal reached every process of the user, the WSL session included. A kill only as safe
/// as whichever `kill` is first on PATH is not one to run from a destructor; the syscall takes the
/// group id as a positive number, with no sign left to misparse.
///
/// Refuses 0 and 1 before the call: `killpg(0, _)` is the CALLER's own group, which would take the
/// daemon down with the tree, and group 1 is init's. A pid that does not fit a `pid_t` names no group.
#[cfg(unix)]
fn signal_group(pid: u32, signal: libc::c_int) -> std::io::Result<()> {
    let group = libc::pid_t::try_from(pid)
        .ok()
        .filter(|group| *group > 1)
        .ok_or_else(|| std::io::Error::from(std::io::ErrorKind::InvalidInput))?;
    // SAFETY: `killpg` reads two integers and touches no memory of this process.
    if unsafe { libc::killpg(group, signal) } == 0 {
        Ok(())
    } else {
        Err(std::io::Error::last_os_error())
    }
}

/// How long a group is given to act on the ask before the signal it cannot refuse arrives.
///
/// Read by the tests as well as by [`kill_process_group`]: a test with its own copy would still
/// pass if the grace here grew to an hour.
#[cfg(not(windows))]
const GRACE: std::time::Duration = std::time::Duration::from_secs(2);

/// How often the group is asked whether it is still there. Short beside [`GRACE`], so the common
/// case — a tree that stops when told — costs a tenth of a second rather than the whole grace.
#[cfg(not(windows))]
const POLL: std::time::Duration = std::time::Duration::from_millis(100);

/// Asks the process group `pid` leads to stop, and kills it once [`GRACE`] has passed without it.
///
/// `pid` names a process GROUP here, which is why `spawn_in_own_group` is not optional. A child
/// spawned without it inherits the daemon's group, and then no group with this id exists: `killpg`
/// fails with ESRCH and kills nothing, rather than reaching processes nobody asked us to touch.
///
/// **SIGTERM first, and that ordering is the point.** SIGKILL cannot be trapped, so a tree only
/// ever sent one is destroyed where it stands, never *asked* to stop: half-written files stay
/// half-written and locks are freed by the kernel rather than the program. But a process may
/// ignore SIGTERM, and a cancel that only asked would wait forever. So: ask, wait out the grace,
/// then SIGKILL whatever is still standing.
///
/// The grace is waited on a plain `std::thread`, NOT a tokio task, because `terminate` is called
/// from `Drop`: a destructor cannot await, and a task would hold a tokio worker idle for two
/// seconds. The thread is detached on purpose, so it is only as durable as this process: a daemon
/// that exits inside the grace never sends the SIGKILL: best effort.
///
/// Residual race, which cannot be closed from here: once the leader is reaped its pid can be
/// reissued, and a process that became a group leader under that id inside the grace window would
/// receive a SIGKILL meant for the dead group. The poll returns the moment the group is empty, which
/// keeps the window minimal; there is no pidfd for a process group.
#[cfg(not(windows))]
fn kill_process_group(pid: u32) {
    // Best effort: this runs from `Drop` and has nobody to report to.
    let _ = signal_group(pid, libc::SIGTERM);
    std::thread::spawn(move || {
        let deadline = std::time::Instant::now() + GRACE;
        while std::time::Instant::now() < deadline {
            std::thread::sleep(POLL);
            // Signal 0 delivers nothing and only reports. An error is ESRCH: the group is empty, so
            // everything in it stopped on the ask and there is nothing left to kill.
            if signal_group(pid, 0).is_err() {
                return;
            }
        }
        let _ = signal_group(pid, libc::SIGKILL);
    });
}

/// Windows only: a job object that kills every process in it when its last handle closes, so that a
/// supervisor ended by `Stop-Process` or `taskkill /F` takes the child it launched with it.
///
/// Unlike `TreeKiller`'s job, this one HAS `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`: dropping it (or the
/// OS closing the handle when the owner dies) is meant to kill.
#[cfg(windows)]
pub struct KillOnCloseJob(windows::Job);

#[cfg(windows)]
impl KillOnCloseJob {
    /// `None` when the OS refuses to make the job or to set its limit.
    pub fn new() -> Option<Self> {
        windows::Job::create(true).map(Self)
    }

    /// Puts a live process, and from now on everything it spawns, into the job.
    pub fn adopt(&self, pid: u32) -> bool {
        self.0.adopt(pid)
    }
}

#[cfg(windows)]
mod windows {
    use std::collections::{HashMap, HashSet};
    use std::path::{Path, PathBuf};
    use windows_sys::Win32::Foundation::{CloseHandle, FILETIME, HANDLE, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::System::JobObjects::{
        AssignProcessToJobObject, CreateJobObjectW, IsProcessInJob,
        JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE, JOBOBJECT_BASIC_ACCOUNTING_INFORMATION,
        JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectBasicAccountingInformation,
        JobObjectExtendedLimitInformation, QueryInformationJobObject, SetInformationJobObject,
        TerminateJobObject,
    };
    use windows_sys::Win32::System::Threading::{
        GetProcessTimes, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SET_QUOTA,
        PROCESS_TERMINATE, QueryFullProcessImageNameW, TerminateProcess,
    };

    /// A job object holding one process and, from the moment of assignment, everything it spawns.
    ///
    /// The Windows answer to a process group: membership is inherited by descendants and recorded
    /// by the kernel, so it survives the parent-link severing that `taskkill /T` cannot see through.
    ///
    /// **Deliberately WITHOUT `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`.** That flag would make closing
    /// this handle kill everything in the job, which is what `disarm()` exists to prevent. One
    /// explicit `TerminateJobObject` keeps `Drop` meaning "release the handle".
    pub struct Job(HANDLE);

    // A kernel handle is a value, not a pointer into this process's memory, and nothing about a job
    // object is thread-affine. Needed because a `TreeKiller` is held across awaits inside a tokio
    // task, and the raw `HANDLE` is a `*mut c_void`.
    unsafe impl Send for Job {}
    unsafe impl Sync for Job {}

    impl Job {
        /// An empty job. `kill_on_close` decides what the kernel does when the last handle goes,
        /// the only thing that still happens to a terminated process. [`super::Litter`] and
        /// [`super::TreeKiller`] want opposite answers.
        pub fn create(kill_on_close: bool) -> Option<Self> {
            // SAFETY: the handle is checked before use and released on every path out.
            unsafe {
                let job = CreateJobObjectW(std::ptr::null(), std::ptr::null());
                if job.is_null() {
                    return None;
                }
                if kill_on_close {
                    let mut limits: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = std::mem::zeroed();
                    limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
                    let set = SetInformationJobObject(
                        job,
                        JobObjectExtendedLimitInformation,
                        (&raw const limits).cast(),
                        std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
                    );
                    if set == 0 {
                        // Refused: a job whose members outlive it is not the thing being asked for,
                        // and handing one back would be a guarantee that is not held.
                        CloseHandle(job);
                        return None;
                    }
                }
                Some(Self(job))
            }
        }

        /// Puts one process, and from this moment everything it spawns, into the job.
        pub fn adopt(&self, pid: u32) -> bool {
            self.try_adopt(pid).is_ok()
        }

        /// [`Self::adopt`], keeping the OS error of a refusal.
        fn try_adopt(&self, pid: u32) -> std::io::Result<()> {
            // SAFETY: `self.0` is a job handle this type created and has not closed. The pid is one
            // whose `Child` the caller still holds, which is what stops Windows reusing it between
            // the spawn and this `OpenProcess`.
            unsafe {
                // The two rights this needs and no more: assigning costs a quota change, and
                // terminating the job terminates its members.
                let process = OpenProcess(PROCESS_SET_QUOTA | PROCESS_TERMINATE, 0, pid);
                if process.is_null() {
                    return Err(std::io::Error::last_os_error());
                }
                let assigned = match AssignProcessToJobObject(self.0, process) {
                    0 => Err(std::io::Error::last_os_error()),
                    _ => Ok(()),
                };
                // The process handle has done its work the moment the assignment is recorded; the
                // JOB handle is the one worth keeping. Closing this does not remove the process
                // from the job.
                CloseHandle(process);
                assigned
            }
        }

        /// Whether the process is already a member of this very job.
        pub fn contains(&self, pid: u32) -> bool {
            // SAFETY: as in `adopt`; the process handle is closed on every path.
            unsafe {
                let process = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
                if process.is_null() {
                    return false;
                }
                let mut inside = 0;
                let asked = IsProcessInJob(process, self.0, &mut inside);
                CloseHandle(process);
                asked != 0 && inside != 0
            }
        }

        /// `None` whenever the OS declines, which the caller treats as "fall back to
        /// [`kill_unheld_tree`]" rather than as "nothing to kill". Never silent.
        pub fn capture(pid: u32) -> Option<Self> {
            let Some(job) = Self::create(false) else {
                // Read at once: `create` makes no other call after the one that failed.
                let error = std::io::Error::last_os_error();
                tracing::error!(pid, %error, "no job object for this process tree");
                return None;
            };
            if let Err(error) = job.try_adopt(pid) {
                tracing::error!(pid, %error, "process not assigned to its tree's job object");
                return None;
            }
            Some(job)
        }

        pub fn cpu_time(&self) -> Option<std::time::Duration> {
            // SAFETY: `self.0` is a live job handle and the buffer is the size the class asks for.
            unsafe {
                let mut usage: JOBOBJECT_BASIC_ACCOUNTING_INFORMATION = std::mem::zeroed();
                let asked = QueryInformationJobObject(
                    self.0,
                    JobObjectBasicAccountingInformation,
                    (&raw mut usage).cast(),
                    std::mem::size_of::<JOBOBJECT_BASIC_ACCOUNTING_INFORMATION>() as u32,
                    std::ptr::null_mut(),
                );
                // Both totals count 100 ns intervals.
                let ticks = usage.TotalUserTime.saturating_add(usage.TotalKernelTime);
                (asked != 0).then(|| {
                    std::time::Duration::from_micros(u64::try_from(ticks).unwrap_or(0) / 10)
                })
            }
        }

        pub fn terminate(&self) {
            // SAFETY: `self.0` is a job handle this type created and has not closed.
            unsafe {
                TerminateJobObject(self.0, 1);
            }
        }
    }

    impl Drop for Job {
        fn drop(&mut self) {
            // SAFETY: as above, and this is the only place the handle is released.
            unsafe {
                CloseHandle(self.0);
            }
        }
    }

    // The job-less kill. Two records say who belongs to a tree: Windows parent links (right for
    // native children, severed by MSYS `fork`) and each MSYS installation's own process table, read
    // with the `ps` beside its runtime (parent and process group). Members are held open until the
    // kill is over, so no pid acted on can have been reused.

    /// `PROCESSENTRY32W`. The ToolHelp calls are declared here rather than enabling one more
    /// `windows-sys` feature in the manifest.
    #[repr(C)]
    #[allow(dead_code)] // The layout is the API's; only two fields are read.
    struct ProcessEntry {
        size: u32,
        usage: u32,
        pid: u32,
        heap: usize,
        module: u32,
        threads: u32,
        parent: u32,
        priority: i32,
        flags: u32,
        exe: [u16; 260],
    }

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn CreateToolhelp32Snapshot(flags: u32, pid: u32) -> HANDLE;
        fn Process32FirstW(snapshot: HANDLE, entry: *mut ProcessEntry) -> i32;
        fn Process32NextW(snapshot: HANDLE, entry: *mut ProcessEntry) -> i32;
    }

    /// A process of the tree, pinned: while this handle is open its pid names nothing else.
    struct Member {
        handle: HANDLE,
        born: u64,
    }

    impl Member {
        fn open(pid: u32) -> Option<Self> {
            // SAFETY: the handle is checked, then owned by `Member`; the out-pointers are locals.
            unsafe {
                let handle = OpenProcess(
                    PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_TERMINATE,
                    0,
                    pid,
                );
                if handle.is_null() {
                    return None;
                }
                let mut member = Self { handle, born: 0 };
                let mut times: [FILETIME; 4] = std::mem::zeroed();
                let [born, exited, kernel, user] = &mut times;
                if GetProcessTimes(handle, born, exited, kernel, user) == 0 {
                    return None;
                }
                member.born = u64::from(born.dwHighDateTime) << 32 | u64::from(born.dwLowDateTime);
                Some(member)
            }
        }

        /// The `ps` of the MSYS installation this process runs from, if it is an MSYS program.
        fn msys_ps(&self) -> Option<PathBuf> {
            let mut name = [0_u16; 1024];
            let mut length = name.len() as u32;
            // SAFETY: the handle is open and `length` is the capacity of `name`.
            let asked = unsafe {
                QueryFullProcessImageNameW(self.handle, 0, name.as_mut_ptr(), &mut length)
            };
            if asked == 0 {
                return None;
            }
            let image = PathBuf::from(String::from_utf16_lossy(&name[..length as usize]));
            let directory = image.parent()?;
            let ps = directory.join("ps.exe");
            (directory.join("msys-2.0.dll").is_file() && ps.is_file()).then_some(ps)
        }
    }

    impl Drop for Member {
        fn drop(&mut self) {
            // SAFETY: opened by `Member::open` and released only here.
            unsafe {
                CloseHandle(self.handle);
            }
        }
    }

    /// `(pid, parent pid)` of every process, as Windows records it.
    fn windows_links() -> Vec<(u32, u32)> {
        /// `TH32CS_SNAPPROCESS`.
        const PROCESSES: u32 = 2;
        let mut links = Vec::new();
        // SAFETY: the snapshot is checked and closed; `entry` carries its own size.
        unsafe {
            let snapshot = CreateToolhelp32Snapshot(PROCESSES, 0);
            if snapshot == INVALID_HANDLE_VALUE {
                let error = std::io::Error::last_os_error();
                tracing::error!(%error, "no process snapshot, descendants cannot be found");
                return links;
            }
            let mut entry: ProcessEntry = std::mem::zeroed();
            entry.size = std::mem::size_of::<ProcessEntry>() as u32;
            let mut more = Process32FirstW(snapshot, &mut entry);
            while more != 0 {
                links.push((entry.pid, entry.parent));
                more = Process32NextW(snapshot, &mut entry);
            }
            CloseHandle(snapshot);
        }
        links
    }

    /// The Windows pids that `ps` ties to a member: by parent, or by a process group a member leads.
    fn msys_relatives(ps: &Path, members: &HashMap<u32, Member>) -> Vec<u32> {
        let output = match std::process::Command::new(ps).arg("-a").output() {
            Ok(output) if output.status.success() => output,
            other => {
                tracing::error!(ps = %ps.display(), result = ?other, "MSYS ps failed");
                return Vec::new();
            }
        };
        // PID PPID PGID WINPID, after an optional one-letter state. The header yields nothing.
        let rows: Vec<[u32; 4]> = String::from_utf8_lossy(&output.stdout)
            .lines()
            .filter_map(|line| {
                let mut fields = line
                    .split_whitespace()
                    .skip_while(|field| field.parse::<u32>().is_err())
                    .map_while(|field| field.parse::<u32>().ok());
                Some([
                    fields.next()?,
                    fields.next()?,
                    fields.next()?,
                    fields.next()?,
                ])
            })
            .collect();
        let mut ours: HashSet<u32> = rows
            .iter()
            .filter(|[.., winpid]| members.contains_key(winpid))
            .map(|[pid, ..]| *pid)
            .collect();
        loop {
            let before = ours.len();
            for [pid, parent, group, _] in &rows {
                if ours.contains(parent) || ours.contains(group) {
                    ours.insert(*pid);
                }
            }
            if ours.len() == before {
                break;
            }
        }
        rows.iter()
            .filter(|[pid, ..]| ours.contains(pid))
            .map(|[.., winpid]| *winpid)
            .collect()
    }

    /// Processes that belong to the tree and are not yet members, each with the earliest creation
    /// time that is consistent with belonging (a child is never older than its parent).
    fn newcomers(root: u32, members: &HashMap<u32, Member>) -> HashMap<u32, u64> {
        let mut found = HashMap::new();
        for (pid, parent) in windows_links() {
            if let Some(parent) = members.get(&parent) {
                found.insert(pid, parent.born);
            }
        }
        if let Some(root) = members.get(&root) {
            let tables: HashSet<PathBuf> = members.values().filter_map(Member::msys_ps).collect();
            for ps in tables {
                for pid in msys_relatives(&ps, members) {
                    found.entry(pid).or_insert(root.born);
                }
            }
        }
        found.retain(|pid, _| !members.contains_key(pid) && *pid != std::process::id());
        found
    }

    /// Ends the tree of `root` when no job holds it. Best effort, from `Drop` too: it logs what it
    /// cannot do. Like `TreeKiller` itself, it relies on the caller holding the `Child`.
    ///
    /// **Not reachable:** MSYS descendants of a root that has already exited. MSYS has dropped the
    /// root from its table by then, and nothing left ties them to it without guessing.
    pub fn kill_unheld_tree(root: u32) {
        let Some(member) = Member::open(root) else {
            let error = std::io::Error::last_os_error();
            tracing::warn!(pid = root, %error, "no job and the root cannot be opened");
            return;
        };
        if !super::pid_alive(root) {
            tracing::warn!(
                pid = root,
                "no job and the root has exited: MSYS processes it left behind cannot be identified"
            );
        }
        let mut members = HashMap::from([(root, member)]);
        let mut killed = 0;
        loop {
            // Find everything before killing anything: a death reparents its MSYS children.
            loop {
                let opened: Vec<(u32, Member)> = newcomers(root, &members)
                    .into_iter()
                    .filter_map(|(pid, earliest)| {
                        let member = Member::open(pid)?;
                        (member.born >= earliest).then_some((pid, member))
                    })
                    .collect();
                if opened.is_empty() {
                    break;
                }
                // Asked again now that they are pinned: a pid reused before the open drops out.
                let still = newcomers(root, &members);
                let before = members.len();
                members.extend(
                    opened
                        .into_iter()
                        .filter(|(pid, _)| still.contains_key(pid)),
                );
                if members.len() == before {
                    break;
                }
            }
            if members.len() == killed {
                return;
            }
            for member in members.values() {
                // SAFETY: a handle opened with `PROCESS_TERMINATE`; on a dead process it only fails.
                unsafe {
                    TerminateProcess(member.handle, 1);
                }
            }
            killed = members.len();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Stdio;
    use std::time::Duration;
    use tokio::io::AsyncReadExt;

    /// `sleep` as a *program*, which on Windows means Git's `usr/bin` must be on PATH, as for `echo`
    /// in `gate::` and `transcribe::` tests. Long enough that exiting on its own never explains a
    /// dead process in a test below.
    fn long_sleep() -> tokio::process::Command {
        let mut command = tokio::process::Command::new("sleep");
        command
            .arg("30")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true);
        spawn_in_own_group(&mut command);
        command
    }

    /// A reading that is missing or stuck at zero would leave a stalled command running, or end a
    /// busy one.
    #[cfg(unix)]
    #[tokio::test]
    async fn the_cpu_of_a_group_is_read_while_it_works() {
        let mut command = tokio::process::Command::new("sh");
        command
            .args(["-c", "while :; do :; done"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .kill_on_drop(true);
        spawn_in_own_group(&mut command);
        let child = command.spawn().unwrap();
        let killer = TreeKiller::new(child.id().unwrap());
        let started = std::time::Instant::now();
        let used = loop {
            let used = killer.cpu_time().expect("the group is alive");
            if used >= Duration::from_millis(200) {
                break used;
            }
            assert!(started.elapsed() < Duration::from_secs(30), "only {used:?}");
            tokio::time::sleep(Duration::from_millis(50)).await;
        };
        // One busy loop cannot use more than the time that went by.
        assert!(
            used <= started.elapsed() + Duration::from_secs(1),
            "{used:?}"
        );
    }

    #[cfg(unix)]
    type Lines = tokio::io::Lines<tokio::io::BufReader<tokio::process::ChildStdout>>;

    /// A shell in a group of its own that prints `ready`, then `got` if and only if SIGURG reaches it.
    ///
    /// SIGURG because its default action is to be IGNORED: should `signal_group` regress into a
    /// broadcast (as procps-ng's misparse did), processes without this trap, the runner included,
    /// do not notice.
    #[cfg(unix)]
    fn urg_listener() -> (tokio::process::Child, Lines) {
        use tokio::io::AsyncBufReadExt;
        let mut command = tokio::process::Command::new("sh");
        command
            .arg("-c")
            .arg("trap 'echo got; exit 0' URG; echo ready; while :; do sleep 1; done")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true);
        spawn_in_own_group(&mut command);
        let mut child = command.spawn().expect("`sh` must be on PATH");
        let stdout = child.stdout.take().expect("stdout was piped");
        (child, tokio::io::BufReader::new(stdout).lines())
    }

    /// The assertion the procps-ng misparse failed: a signal to one group reaches that group and no
    /// other process. The sentinel sits in a group of its own, outside the target's.
    #[cfg(unix)]
    #[tokio::test]
    async fn signalling_a_group_reaches_only_that_group() {
        let (mut target, mut target_says) = urg_listener();
        let (mut sentinel, mut sentinel_says) = urg_listener();
        for says in [&mut target_says, &mut sentinel_says] {
            let line = tokio::time::timeout(Duration::from_secs(10), says.next_line())
                .await
                .expect("the shell never said it was ready")
                .expect("reading the pipe must succeed");
            assert_eq!(line.as_deref(), Some("ready"));
        }

        signal_group(target.id().expect("a live child has a pid"), libc::SIGURG)
            .expect("the target's group exists");

        let heard = tokio::time::timeout(Duration::from_secs(10), target_says.next_line())
            .await
            .expect("the signal never reached the group it named")
            .expect("reading the pipe must succeed");
        assert_eq!(heard.as_deref(), Some("got"));
        // Past the one-second `sleep` a trap waits behind, so silence here is not latency.
        assert!(
            tokio::time::timeout(Duration::from_secs(3), sentinel_says.next_line())
                .await
                .is_err(),
            "a process outside the group heard a signal sent to the group"
        );

        // `Child::kill`, never a group kill: it names exactly one pid, so this cleanup cannot become
        // the broadcast the test exists to rule out.
        let _ = target.kill().await;
        let _ = sentinel.kill().await;
    }

    /// The probe that caught procps-ng: `kill -0 -99999` exited 0 for a group that does not exist.
    /// `i32::MAX` is above every pid Linux (`pid_max` at most 2^22) or macOS (99999) can issue, and
    /// signal 0 delivers nothing either way.
    #[cfg(unix)]
    #[test]
    fn a_group_that_does_not_exist_is_an_error() {
        let error = signal_group(i32::MAX as u32, 0).expect_err("no such group can exist");
        assert_eq!(error.raw_os_error(), Some(libc::ESRCH), "got: {error}");
    }

    /// The test process is alive and pid 0 never is; a reaped child's pid stops answering.
    #[tokio::test]
    async fn pid_alive_tracks_a_process_until_it_is_reaped() {
        assert!(pid_alive(std::process::id()));
        assert!(!pid_alive(0));
        let mut child = long_sleep().spawn().expect("`sleep` must be on PATH");
        let pid = child.id().expect("a running child has a pid");
        assert!(pid_alive(pid));
        child.kill().await.expect("kill the sleeper");
        child.wait().await.expect("reap the sleeper");
        assert!(!pid_alive(pid));
    }

    /// Refused before the syscall: `killpg(0, _)` is the caller's own group (the test runner here, the
    /// daemon in production) and group 1 is init's. Signal 0, so a regression reports, never delivers.
    #[cfg(unix)]
    #[test]
    fn the_callers_own_group_and_init_are_never_signalled() {
        for pid in [0, 1, u32::MAX] {
            let error = signal_group(pid, 0).expect_err("this pid names no group of ours");
            assert_eq!(
                error.kind(),
                std::io::ErrorKind::InvalidInput,
                "pid {pid}: {error}"
            );
        }
    }

    /// The case `kill_on_drop` and `TreeKiller` both miss: they kill from a destructor, and
    /// `TerminateProcess` (Stop-Process, Task Manager, a crash) runs none. Dropping the `Litter`
    /// closes the last handle to the job, a signal still delivered when nothing of ours is.
    #[cfg(windows)]
    #[tokio::test]
    async fn a_process_in_a_litter_does_not_outlive_it() {
        let mut child = long_sleep().spawn().expect("`sleep` must be on PATH");
        let litter = Litter::new();
        litter.adopt(child.id().expect("a live child has a pid"));

        drop(litter);

        tokio::time::timeout(Duration::from_secs(10), child.wait())
            .await
            .expect("the child outlived the job that was holding it")
            .expect("waiting on the child must succeed");
    }

    /// The ordering the CLI runners depend on: two children alive at once, each adopted into one
    /// shared litter BEFORE its killer exists. Both adoptions must be accepted (the killer's job then
    /// nests under the litter), and the litter must still take both down.
    #[cfg(windows)]
    #[tokio::test]
    async fn two_live_children_adopted_before_their_killers_are_both_held() {
        let litter = Litter::new();
        let mut first = long_sleep().spawn().expect("`sleep` must be on PATH");
        let first_pid = first.id().expect("a live child has a pid");
        assert!(litter.adopt(first_pid), "the first adopt was refused");
        let _first_killer = TreeKiller::new(first_pid);

        let mut second = long_sleep().spawn().expect("`sleep` must be on PATH");
        let second_pid = second.id().expect("a live child has a pid");
        assert!(litter.adopt(second_pid), "the second adopt was refused");
        let _second_killer = TreeKiller::new(second_pid);
        assert!(litter.adopt(first_pid), "adopting a member again must hold");

        drop(litter);
        for child in [&mut first, &mut second] {
            tokio::time::timeout(Duration::from_secs(10), child.wait())
                .await
                .expect("a child outlived the litter holding it")
                .expect("waiting on the child must succeed");
        }
    }

    /// The control: without it the test above passes just as well against a `sleep` that was never
    /// going to last.
    #[cfg(windows)]
    #[tokio::test]
    async fn a_process_outside_a_litter_is_left_alone() {
        let mut child = long_sleep().spawn().expect("`sleep` must be on PATH");
        let litter = Litter::new();

        drop(litter);

        assert!(
            tokio::time::timeout(Duration::from_secs(3), child.wait())
                .await
                .is_err(),
            "the child ended on its own, so the other test measures nothing"
        );
    }

    #[tokio::test]
    async fn killing_a_tree_kills_the_process_it_names() {
        let mut child = long_sleep().spawn().expect("`sleep` must be on PATH");
        let mut killer = TreeKiller::new(child.id().expect("a live child has a pid"));

        killer.kill_now();

        tokio::time::timeout(Duration::from_secs(10), child.wait())
            .await
            .expect("a killed process must not outlive its killer")
            .expect("waiting on the child must succeed");
    }

    /// The other direction: disarming has to actually withhold the kill.
    #[tokio::test]
    async fn a_disarmed_killer_leaves_the_process_alone() {
        let mut child = long_sleep().spawn().expect("`sleep` must be on PATH");
        let mut killer = TreeKiller::new(child.id().expect("a live child has a pid"));

        killer.disarm();
        drop(killer);

        assert!(
            child.try_wait().expect("try_wait must succeed").is_none(),
            "a disarmed killer must not have killed anything"
        );
        let _ = child.kill().await;
    }

    /// `sh` that leaves a background `sleep` holding the pipe and exits 0 at once.
    async fn exited_child_with_a_stray() -> (
        tokio::process::Child,
        tokio::process::ChildStdout,
        TreeKiller,
    ) {
        let mut command = tokio::process::Command::new("sh");
        command
            .arg("-c")
            .arg("sleep 30 & echo started")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true);
        spawn_in_own_group(&mut command);
        let mut child = command.spawn().expect("`sh` must be on PATH");
        let stdout = child.stdout.take().expect("stdout was piped");
        let killer = TreeKiller::new(child.id().expect("a live child has a pid"));
        // The direct child exits cleanly; the stray outlives it.
        let status = child.wait().await.expect("wait for the shell");
        assert!(status.success());
        (child, stdout, killer)
    }

    /// Reaping after the direct child exited 0 takes the leftover grandchild down. Observed through
    /// the pipe, as the tree test below is: EOF means every holder of the write end is gone.
    #[tokio::test]
    async fn reaping_an_exited_child_terminates_what_it_left_behind() {
        let (_child, mut stdout, mut killer) = exited_child_with_a_stray().await;

        killer.reap();

        let mut sink = Vec::new();
        tokio::time::timeout(Duration::from_secs(10), stdout.read_to_end(&mut sink))
            .await
            .expect("the grandchild survived the reap")
            .expect("reading the pipe to EOF must succeed");
    }

    /// The opt-out: `release` must leave the stray alone, or the test above proves nothing.
    #[tokio::test]
    async fn releasing_an_exited_child_leaves_what_it_left_behind() {
        let (_child, mut stdout, mut killer) = exited_child_with_a_stray().await;

        killer.release();
        drop(killer);

        let mut sink = Vec::new();
        assert!(
            tokio::time::timeout(Duration::from_secs(3), stdout.read_to_end(&mut sink))
                .await
                .is_err(),
            "release must not kill the stray"
        );
        // Cleanup is the `sleep`'s own 30 s; nothing here may kill a group.
    }

    /// Runs `script` under a killer whose job was taken away (the OS refusing one), kills, and waits
    /// for the pipe every process of the tree inherited to close.
    #[cfg(windows)]
    async fn kill_without_a_job(script: &str) {
        let mut command = tokio::process::Command::new("sh");
        command
            .arg("-c")
            .arg(script)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true);
        spawn_in_own_group(&mut command);
        let mut child = command.spawn().expect("`sh` must be on PATH");
        let mut stdout = child.stdout.take().expect("stdout was piped");
        let mut killer = TreeKiller::new(child.id().expect("a live child has a pid"));
        // The job has no `KILL_ON_JOB_CLOSE`, so dropping it kills nothing.
        killer.job = None;

        // As below: the grandchild has to exist before the kill.
        tokio::time::sleep(Duration::from_secs(2)).await;
        killer.kill_now();

        let mut sink = Vec::new();
        tokio::time::timeout(Duration::from_secs(10), stdout.read_to_end(&mut sink))
            .await
            .expect("the grandchild still holds the pipe, so the fallback missed it")
            .expect("reading the pipe to EOF must succeed");
    }

    /// The fallback must reach what `taskkill /T` cannot: a forked grandchild whose Windows parent
    /// link is broken.
    #[cfg(windows)]
    #[tokio::test]
    async fn without_a_job_a_forked_grandchild_is_still_killed() {
        kill_without_a_job("sleep 30 & sleep 30").await;
    }

    /// Orphaned in MSYS's own table too (the subshell that started it is gone), so only the process
    /// group still ties it to the root.
    #[cfg(windows)]
    #[tokio::test]
    async fn without_a_job_an_orphaned_grandchild_is_still_killed() {
        kill_without_a_job("(sleep 30 &); sleep 30").await;
    }

    /// **The assertion that distinguishes killing a TREE from killing a child**, and the one that
    /// failed on the `taskkill /T` implementation.
    ///
    /// The subject is deliberately an MSYS shell: its background job is created through a `fork`
    /// emulation that leaves the surviving `sleep` naming an already-exited stub as its Windows
    /// parent, so a snapshot walk finds no descendant. A job object records membership in the
    /// kernel regardless of how the process came to exist.
    ///
    /// Observed through the pipe rather than by pid: EOF on stdout arrives only when EVERY holder of
    /// the write end has closed it, and the background `sleep` inherited it. A finished read means
    /// the grandchild is gone, a hung one means it is not. Tracking pids would not work anyway: MSYS
    /// `sh` reports its own pid namespace in `$!`, not the Windows one.
    #[tokio::test]
    async fn killing_a_tree_kills_a_grandchild_the_direct_child_left_behind() {
        let mut command = tokio::process::Command::new("sh");
        command
            .arg("-c")
            // The background `sleep` outlives `sh` if only `sh` is killed, and holds the inherited
            // write end of the pipe for as long as it lives.
            .arg("sleep 30 & sleep 30")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true);
        spawn_in_own_group(&mut command);
        let mut child = command.spawn().expect("`sh` must be on PATH");
        let mut stdout = child.stdout.take().expect("stdout was piped");
        let mut killer = TreeKiller::new(child.id().expect("a live child has a pid"));

        // Give `sh` time to actually spawn the grandchild; killing before it exists would make this
        // test pass without ever exercising the mechanism.
        tokio::time::sleep(Duration::from_secs(2)).await;
        killer.kill_now();

        let mut sink = Vec::new();
        tokio::time::timeout(Duration::from_secs(10), stdout.read_to_end(&mut sink))
            .await
            .expect("the grandchild still holds the pipe, so the tree was not killed")
            .expect("reading the pipe to EOF must succeed");
    }

    /// **SIGKILL cannot be trapped**, so an implementation that only ever sends it never *asks* the
    /// tree to stop and nothing it holds is released in order. This test proves the ask ARRIVES; its
    /// sibling below proves the ask is not the end of it.
    ///
    /// Read through the pipe, as in the grandchild test: `read_to_string` returns only once every
    /// holder of the write end has closed it, so one reading carries both what the tree said and
    /// the fact that it is gone.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_cancelled_tree_is_asked_to_stop_before_it_is_killed() {
        let mut command = tokio::process::Command::new("sh");
        command
            .arg("-c")
            .arg(r#"trap 'echo asked; exit 0' TERM; sleep 30 & wait"#)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true);
        spawn_in_own_group(&mut command);
        let mut child = command.spawn().expect("`sh` must be on PATH");
        let mut stdout = child.stdout.take().expect("stdout was piped");
        let mut killer = TreeKiller::new(child.id().expect("a live child has a pid"));

        // Give `sh` time to install the trap: a signal that lands before it exists would be ignored
        // for reasons that have nothing to do with what this test measures.
        tokio::time::sleep(Duration::from_secs(1)).await;
        killer.kill_now();

        let mut said = String::new();
        tokio::time::timeout(Duration::from_secs(10), stdout.read_to_string(&mut said))
            .await
            .expect("the tree outlived the cancel")
            .expect("reading the pipe to EOF must succeed");
        assert!(
            said.contains("asked"),
            "SIGTERM never reached the tree: {said:?}"
        );
    }

    /// The other half: a process may ignore SIGTERM, and a tree only ever asked would be cancelled
    /// in name only. So the grace expires and SIGKILL, which nothing can trap, ends it.
    ///
    /// `trap '' TERM` is inherited across `exec`, so the `sleep` this shell becomes ignores TERM
    /// too. `GRACE` is read from the production code on purpose, as above.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_tree_that_ignores_the_request_is_killed_after_the_grace() {
        let mut command = tokio::process::Command::new("sh");
        command
            .arg("-c")
            .arg("trap '' TERM; sleep 30")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true);
        spawn_in_own_group(&mut command);
        let mut child = command.spawn().expect("`sh` must be on PATH");
        let mut stdout = child.stdout.take().expect("stdout was piped");
        let mut killer = TreeKiller::new(child.id().expect("a live child has a pid"));

        // Long enough for `sh` to have reached its `sleep`, short beside the grace that follows.
        tokio::time::sleep(Duration::from_millis(500)).await;
        killer.kill_now();

        let mut sink = Vec::new();
        tokio::time::timeout(
            GRACE + Duration::from_secs(10),
            stdout.read_to_end(&mut sink),
        )
        .await
        .expect("still alive after the grace")
        .expect("reading the pipe to EOF must succeed");
    }
}
