//! Keeps the daemon and everything it spawns out of Windows' execution-speed throttling (EcoQoS).
//!
//! Started by Task Scheduler, the daemon's processes are all throttled by Windows and run only on
//! the efficiency cores. Opting a process out is not inherited by the processes it starts, so the
//! daemon puts itself in a job object with a completion port and opts out each process the port
//! announces. The job limits nothing: its only flag is `BREAKAWAY_OK`, so that the relauncher's
//! `CREATE_BREAKAWAY_FROM_JOB` (`relaunch::spawn_detached`) keeps working.
//!
//! A process created in a job nested under this one (an agent run's job, the one `scripts/heavy.py`
//! creates) is announced too: Windows posts a job's messages to the completion port of every job up
//! its chain.
//!
//! The daemon calls this for itself, not `--supervise`: the supervisor only launches the daemon, and
//! the daemon is what spawns the work. Nothing happens off Windows.

/// Opts this process out and starts opting out every process it spawns from now on. Call once,
/// before the first spawn. A failure is logged and the daemon runs throttled as before.
pub fn start() {
    #[cfg(windows)]
    windows_impl::start();
}

#[cfg(windows)]
mod windows_impl {
    use std::io;
    use std::mem::{size_of, zeroed};
    use std::ptr::{null, null_mut};
    use std::sync::atomic::{AtomicU64, Ordering};

    use windows_sys::Win32::Foundation::{CloseHandle, HANDLE, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::System::IO::{
        CreateIoCompletionPort, GetQueuedCompletionStatus, OVERLAPPED,
    };
    use windows_sys::Win32::System::JobObjects::{
        AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_BREAKAWAY_OK,
        JOBOBJECT_ASSOCIATE_COMPLETION_PORT, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
        JobObjectAssociateCompletionPortInformation, JobObjectExtendedLimitInformation,
        SetInformationJobObject,
    };
    use windows_sys::Win32::System::SystemServices::JOB_OBJECT_MSG_NEW_PROCESS;
    use windows_sys::Win32::System::Threading::{
        GetCurrentProcess, OpenProcess, PROCESS_POWER_THROTTLING_CURRENT_VERSION,
        PROCESS_POWER_THROTTLING_EXECUTION_SPEED, PROCESS_POWER_THROTTLING_STATE,
        PROCESS_SET_INFORMATION, ProcessPowerThrottling, SetProcessInformation,
    };

    static OPTED_OUT: AtomicU64 = AtomicU64::new(0);
    static FAILED: AtomicU64 = AtomicU64::new(0);

    pub(super) fn start() {
        // SAFETY: the pseudo handle of the current process is always valid.
        if let Err(error) = unsafe { opt_out(GetCurrentProcess()) } {
            tracing::warn!(%error, "could not opt the daemon out of power throttling");
        }
        match watch_spawns() {
            Ok(_) => tracing::info!("daemon and its child processes opt out of power throttling"),
            Err(error) => tracing::warn!(
                %error,
                "could not watch for child processes; they may run power-throttled"
            ),
        }
    }

    /// PURE: "execution-speed throttling is mine to decide, and it is off".
    fn throttling_off() -> PROCESS_POWER_THROTTLING_STATE {
        PROCESS_POWER_THROTTLING_STATE {
            Version: PROCESS_POWER_THROTTLING_CURRENT_VERSION,
            ControlMask: PROCESS_POWER_THROTTLING_EXECUTION_SPEED,
            StateMask: 0,
        }
    }

    /// PURE: the process a job message asks to opt out. For job messages the port's "overlapped"
    /// value is the process id. `own` has already opted itself out.
    fn new_process(message: u32, value: usize, own: u32) -> Option<u32> {
        if message != JOB_OBJECT_MSG_NEW_PROCESS {
            return None;
        }
        u32::try_from(value)
            .ok()
            .filter(|&pid| pid != 0 && pid != own)
    }

    /// # Safety
    /// `process` must be a live process handle with `PROCESS_SET_INFORMATION`.
    unsafe fn opt_out(process: HANDLE) -> io::Result<()> {
        let state = throttling_off();
        // SAFETY: `state` matches the information class and its size is passed with it.
        let ok = unsafe {
            SetProcessInformation(
                process,
                ProcessPowerThrottling,
                &state as *const _ as *const _,
                size_of::<PROCESS_POWER_THROTTLING_STATE>() as u32,
            )
        };
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    fn opt_out_pid(pid: u32) -> io::Result<()> {
        // SAFETY: no pointers; the handle is checked and closed below.
        let process = unsafe { OpenProcess(PROCESS_SET_INFORMATION, 0, pid) };
        if process.is_null() {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: the handle is live and was opened with the access the call needs.
        let result = unsafe { opt_out(process) };
        // SAFETY: the handle is ours and not used again.
        unsafe { CloseHandle(process) };
        result
    }

    /// Creates the job and its port, joins the job and starts the thread that drains the port.
    /// Returns the job handle, which stays open for the life of the process.
    fn watch_spawns() -> io::Result<HANDLE> {
        // SAFETY: `INVALID_HANDLE_VALUE` with no existing port creates a new, unbound port.
        let port = unsafe { CreateIoCompletionPort(INVALID_HANDLE_VALUE, null_mut(), 0, 1) };
        if port.is_null() {
            return Err(io::Error::last_os_error());
        }
        let job = match join_job(port) {
            Ok(job) => job,
            Err(error) => {
                // SAFETY: the port is ours and nothing else holds it.
                unsafe { CloseHandle(port) };
                return Err(error);
            }
        };
        // A raw handle is not `Send`; its value is.
        let port = port as usize;
        std::thread::Builder::new()
            .name("power-throttle".into())
            .spawn(move || drain(port as HANDLE))?;
        Ok(job)
    }

    fn join_job(port: HANDLE) -> io::Result<HANDLE> {
        // SAFETY: null attributes and null name are valid; the result is checked.
        let job = unsafe { CreateJobObjectW(null(), null()) };
        if job.is_null() {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: zeroed is valid for these plain C structs, the sizes match their classes, and
        // both handles are live.
        let joined = unsafe {
            let mut limits: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = zeroed();
            limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_BREAKAWAY_OK;
            let association = JOBOBJECT_ASSOCIATE_COMPLETION_PORT {
                CompletionKey: null_mut(),
                CompletionPort: port,
            };
            // The port goes on before the process does, so no spawn can fall between the two.
            SetInformationJobObject(
                job,
                JobObjectExtendedLimitInformation,
                &limits as *const _ as *const _,
                size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
            ) != 0
                && SetInformationJobObject(
                    job,
                    JobObjectAssociateCompletionPortInformation,
                    &association as *const _ as *const _,
                    size_of::<JOBOBJECT_ASSOCIATE_COMPLETION_PORT>() as u32,
                ) != 0
                && AssignProcessToJobObject(job, GetCurrentProcess()) != 0
        };
        if !joined {
            let error = io::Error::last_os_error();
            // SAFETY: the job is ours and has no process in it.
            unsafe { CloseHandle(job) };
            return Err(error);
        }
        Ok(job)
    }

    /// Blocks on the port for the life of the process.
    fn drain(port: HANDLE) {
        let own = std::process::id();
        loop {
            let mut message = 0u32;
            let mut key = 0usize;
            let mut value: *mut OVERLAPPED = null_mut();
            // SAFETY: the three out pointers are live for the call; the port is never closed.
            let ok = unsafe {
                GetQueuedCompletionStatus(port, &mut message, &mut key, &mut value, u32::MAX)
            };
            if ok == 0 {
                // An infinite wait only fails when the port itself is broken: retrying would spin.
                let error = io::Error::last_os_error();
                tracing::warn!(%error, "stopped opting child processes out of power throttling");
                return;
            }
            let Some(pid) = new_process(message, value as usize, own) else {
                continue;
            };
            // A failure is usually a process that already exited.
            let counter = match opt_out_pid(pid) {
                Ok(()) => &OPTED_OUT,
                Err(_) => &FAILED,
            };
            counter.fetch_add(1, Ordering::Relaxed);
            let opted_out = OPTED_OUT.load(Ordering::Relaxed);
            let failed = FAILED.load(Ordering::Relaxed);
            // At 1, 2, 4, 8, ... processes: enough to see it working without a line per spawn.
            if (opted_out + failed).is_power_of_two() {
                tracing::info!(
                    opted_out,
                    failed,
                    "power throttling opt-out of child processes"
                );
            }
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use std::io::{BufRead, BufReader, Read, Write};
        use std::os::windows::process::CommandExt;
        use std::process::{Child, Command, Stdio};
        use std::time::{Duration, Instant};
        use windows_sys::Win32::System::JobObjects::IsProcessInJob;
        use windows_sys::Win32::System::Threading::{
            GetProcessInformation, PROCESS_QUERY_LIMITED_INFORMATION,
        };

        const ROLE_VAR: &str = "NUCLEOS_POWER_THROTTLE_TEST_ROLE";
        const CREATE_BREAKAWAY_FROM_JOB: u32 = 0x0100_0000;

        #[test]
        fn the_state_controls_execution_speed_and_turns_it_off() {
            let state = throttling_off();
            assert_eq!(
                (state.Version, state.ControlMask, state.StateMask),
                (1, 1, 0)
            );
        }

        #[test]
        fn only_another_process_starting_is_opted_out() {
            let new = JOB_OBJECT_MSG_NEW_PROCESS;
            assert_eq!(new_process(new, 42, 7), Some(42));
            assert_eq!(new_process(new, 7, 7), None);
            assert_eq!(new_process(new, 0, 7), None);
            // 7 is JOB_OBJECT_MSG_EXIT_PROCESS.
            assert_eq!(new_process(7, 42, 7), None);
        }

        /// `(ControlMask, StateMask)` of a running process.
        fn throttling_of(pid: u32) -> (u32, u32) {
            // SAFETY: the handle is checked and closed; `state` matches the class and size.
            unsafe {
                let process = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
                assert!(!process.is_null(), "{}", io::Error::last_os_error());
                let mut state = throttling_off();
                state.ControlMask = 0;
                let ok = GetProcessInformation(
                    process,
                    ProcessPowerThrottling,
                    &mut state as *mut _ as *mut _,
                    size_of::<PROCESS_POWER_THROTTLING_STATE>() as u32,
                );
                let error = io::Error::last_os_error();
                CloseHandle(process);
                assert!(ok != 0, "{error}");
                (state.ControlMask, state.StateMask)
            }
        }

        /// The opt-out arrives from the port's thread, shortly after the spawn.
        fn assert_opted_out(pid: u32) {
            let deadline = Instant::now() + Duration::from_secs(10);
            while throttling_of(pid) != (1, 0) {
                assert!(Instant::now() < deadline, "{pid}: {:?}", throttling_of(pid));
                std::thread::sleep(Duration::from_millis(10));
            }
        }

        fn sleeper(flags: u32) -> Child {
            Command::new("ping")
                .args(["-n", "30", "127.0.0.1"])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .creation_flags(flags)
                .spawn()
                .expect("ping should start")
        }

        /// This test binary again, running only the job test in the given role.
        fn this_test_as(role: &str) -> Command {
            let module = module_path!();
            let module = module.split_once("::").map_or(module, |(_, rest)| rest);
            let mut command = Command::new(std::env::current_exe().expect("test binary"));
            command
                .arg(format!(
                    "{module}::children_and_grandchildren_are_opted_out"
                ))
                .args(["--exact", "--nocapture", "--test-threads=1"])
                .env(ROLE_VAR, role);
            command
        }

        /// Joining the job cannot be undone and would reach every other test of this binary, so
        /// it happens in a process of its own.
        #[test]
        fn children_and_grandchildren_are_opted_out() {
            match std::env::var(ROLE_VAR).as_deref() {
                Ok("daemon") => daemon_role(),
                Ok("middle") => middle_role(),
                _ => {
                    let output = this_test_as("daemon").output().expect("test binary");
                    assert!(
                        output.status.success(),
                        "{}\n{}",
                        String::from_utf8_lossy(&output.stdout),
                        String::from_utf8_lossy(&output.stderr)
                    );
                }
            }
        }

        fn daemon_role() {
            // SAFETY: the pseudo handle of the current process is always valid.
            unsafe { opt_out(GetCurrentProcess()) }.expect("self opt-out");
            let job = watch_spawns().expect("job");
            assert_eq!(throttling_of(std::process::id()), (1, 0));

            let mut child = sleeper(0);
            assert_opted_out(child.id());
            let _ = child.kill();
            let _ = child.wait();

            let mut away = sleeper(CREATE_BREAKAWAY_FROM_JOB);
            let mut inside = 0;
            // SAFETY: both handles are live and `inside` is a valid out pointer.
            let ok = unsafe {
                use std::os::windows::io::AsRawHandle;
                IsProcessInJob(away.as_raw_handle() as HANDLE, job, &mut inside)
            };
            let _ = away.kill();
            let _ = away.wait();
            assert!(ok != 0 && inside == 0, "breakaway stayed in the job");

            // A grandchild born in a job nested under ours.
            let mut middle = this_test_as("middle")
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .spawn()
                .expect("test binary");
            let nested = crate::process_tree::KillOnCloseJob::new().expect("nested job");
            assert!(nested.adopt(middle.id()), "could not nest a job");
            let mut to_middle = middle.stdin.take().expect("piped");
            writeln!(to_middle, "go").expect("middle is reading");
            let mut from_middle = BufReader::new(middle.stdout.take().expect("piped"));
            let pid = loop {
                let mut line = String::new();
                let read = from_middle.read_line(&mut line).expect("middle output");
                assert!(read != 0, "middle ended without naming its child");
                if let Some((_, pid)) = line.split_once("PID=") {
                    break pid.trim().parse().expect("a pid");
                }
            };
            assert_opted_out(pid);
            drop(to_middle);
            let _ = from_middle.read_to_end(&mut Vec::new());
            assert!(middle.wait().expect("middle").success());
        }

        /// Waits to be put in the nested job, starts a child, and keeps it until stdin closes.
        fn middle_role() {
            let mut line = String::new();
            std::io::stdin().read_line(&mut line).expect("go");
            let mut child = sleeper(0);
            println!("PID={}", child.id());
            std::io::stdin()
                .read_to_end(&mut Vec::new())
                .expect("stdin closes");
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}
