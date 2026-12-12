//! `nucleos-core --supervise`: the loop the Windows logon task runs.
//!
//! The decisions (which exit is a failure, how long to pause, when to give up) are
//! `nucleos_core::supervise`'s and are tested there. This file is only the effects around them:
//! spawn the same executable without the flag, wait, ask the policy, sleep, repeat. It is
//! deliberately thin and has no test of its own; what only a real Windows session proves is listed
//! in the handoff of the change that added it.

use nucleos_core::process_tree::KillOnCloseJob;
use nucleos_core::relaunch::{self, SUPERVISED_VAR, SwapOutcome};
use nucleos_core::supervise::{
    Decision, EXIT_PORT_BUSY, EXIT_RESTART_REQUESTED, Policy, SUPERVISE_FLAG, StopReason, Tracker,
};
use nucleos_core::{daemon_client, data_dir, settings_cli};
use std::io::Write;
use std::path::PathBuf;
use std::time::Instant;

/// Where the supervisor writes. A file of its own beside the daemon's logs, because the daemon's
/// rolling appender belongs to the child process and two writers on one rotation would race on the
/// cleanup; stderr too, for a supervisor started from a terminal.
struct Journal {
    file: Option<PathBuf>,
}

impl Journal {
    fn open() -> Self {
        let file = data_dir::default_data_dir().ok().map(|default_dir| {
            let dir = data_dir::data_dir_from(
                std::env::var(daemon_client::DATA_DIR_VAR).ok().as_deref(),
                &default_dir,
            )
            .join("logs");
            let _ = std::fs::create_dir_all(&dir);
            dir.join("nucleos-supervisor.log")
        });
        Self { file }
    }

    fn say(&self, line: &str) {
        let stamped = format!(
            "{} nucleos-supervisor: {line}",
            chrono::Local::now().to_rfc3339()
        );
        if let Some(path) = &self.file
            && let Ok(mut file) = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(path)
        {
            let _ = writeln!(file, "{stamped}");
        }
        // Never `eprintln!`: it panics when the console is gone, and the file line is already written.
        let _ = writeln!(std::io::stderr(), "{stamped}");
    }
}

/// The signal that ended the child, where the platform has them.
#[cfg(unix)]
fn exit_signal(status: &std::process::ExitStatus) -> Option<i32> {
    std::os::unix::process::ExitStatusExt::signal(status)
}

#[cfg(not(unix))]
fn exit_signal(_status: &std::process::ExitStatus) -> Option<i32> {
    None
}

/// PURE: why the daemon child ended, in words. A Windows code above 0x7FFF_FFFF is an NTSTATUS
/// (a crash such as 0xC0000005), so it is shown in hex too.
fn exit_reason(code: Option<i32>, signal: Option<i32>) -> String {
    match (code, signal) {
        (_, Some(signal)) => format!("killed by signal {signal}"),
        (Some(code), None) if (code as u32) >= 0xC000_0000 => {
            format!("exit code {code} (0x{:08X}, a crash status)", code as u32)
        }
        (Some(code), None) => format!("exit code {code}"),
        (None, None) => "no exit code".to_string(),
    }
}

/// PURE: the journal line written on every daemon exit (the timestamp is added by the journal).
fn exit_line(pid: Option<u32>, code: Option<i32>, signal: Option<i32>) -> String {
    let pid = pid.map_or("unknown".to_string(), |pid| pid.to_string());
    format!(
        "daemon child (pid {pid}) exited: {}",
        exit_reason(code, signal)
    )
}

/// PURE: whether the supervisor owns its console and may free it. The logon task runs the exe
/// directly, so Windows gives it a console of its own and only this process is attached (`1`). A
/// supervisor started from a terminal shares the console with the shell (`> 1`) and must leave it
/// alone. `0` (no console, or the query failed) has nothing to free.
fn console_is_ours_to_free(attached_processes: u32) -> bool {
    attached_processes == 1
}

/// `CREATE_NO_WINDOW`: the daemon gets a console without a window, which sidecars, git and agent
/// runs inherit, so none of them ever opens a visible one.
#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

#[cfg(windows)]
mod console {
    #[link(name = "kernel32")]
    unsafe extern "system" {
        pub fn GetConsoleProcessList(process_list: *mut u32, process_count: u32) -> u32;
        pub fn FreeConsole() -> i32;
    }
}

/// Drops the console the logon task gave this process, so the (windowless-by-then) supervisor does
/// not keep a console window open. Only when no other process shares it. Windows only.
#[cfg(windows)]
fn free_own_console() {
    let mut pids = [0u32; 4];
    // SAFETY: the buffer is valid for `pids.len()` entries; the call only writes into it.
    let attached = unsafe { console::GetConsoleProcessList(pids.as_mut_ptr(), pids.len() as u32) };
    if console_is_ours_to_free(attached) {
        // SAFETY: no pointers; failure just leaves the console where it was.
        unsafe { console::FreeConsole() };
    }
}

/// Runs until the daemon is stopped on purpose, another daemon owns the port, or the restart budget
/// is spent. The return value is this process's exit code.
pub(super) async fn run() -> i32 {
    // Before the journal opens: it writes to stderr, which is harmless once the console is gone.
    #[cfg(windows)]
    free_own_console();
    let journal = Journal::open();
    let exe = match std::env::current_exe() {
        Ok(exe) => exe,
        Err(e) => {
            journal.say(&format!("cannot resolve the executable to launch: {e}"));
            return 1;
        }
    };
    // The same command line without the flag; the working directory and environment are inherited.
    let child_args: Vec<std::ffi::OsString> = std::env::args_os()
        .skip(1)
        .filter(|arg| arg != SUPERVISE_FLAG)
        .collect();
    let port = daemon_client::port();
    let policy = Policy::default();
    let mut tracker = Tracker::new(policy);
    let origin = Instant::now();
    loop {
        if settings_cli::daemon_answers_on(port, settings_cli::PROBE_WAIT).await {
            journal.say(&format!(
                "something already answers on 127.0.0.1:{port}; not launching another daemon"
            ));
            return 0;
        }

        // One job per launch, holding the daemon's whole process tree (agents, cargo, gates). The OS
        // closes the handle when this process dies in any way, so a killed supervisor never leaves a
        // daemon nobody watches. It is also dropped below, once the daemon has exited and before
        // the pause: the orphans of a failed daemon must be dead before the restart reconciles.
        let job = KillOnCloseJob::new();
        if job.is_none() {
            journal
                .say("no job object: killing this supervisor alone will leave the daemon running");
        }
        let started = origin.elapsed();
        journal.say(&format!("launching {}", exe.display()));
        let mut command = tokio::process::Command::new(&exe);
        command
            .args(&child_args)
            // The standard handles of a supervisor without a console are dead, and the daemon would
            // hand them to everything it starts.
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            // Tells the daemon that this process relaunches it, so a restart is an exit and not a
            // relauncher of its own (which this job would kill).
            .env(SUPERVISED_VAR, "1")
            .kill_on_drop(true);
        #[cfg(windows)]
        command.creation_flags(CREATE_NO_WINDOW);
        let code = match command.spawn() {
            Ok(mut child) => {
                let pid = child.id();
                if let (Some(job), Some(pid)) = (&job, pid)
                    && !job.adopt(pid)
                {
                    journal.say("could not put the daemon in the job object");
                }
                match child.wait().await {
                    Ok(status) => {
                        // Every exit leaves a line, stamped by `say`, so a silent gap has a trace.
                        // The child's stderr is null, so a panic message is not capturable here.
                        journal.say(&exit_line(pid, status.code(), exit_signal(&status)));
                        status.code()
                    }
                    Err(e) => {
                        journal.say(&format!("waiting for the daemon failed: {e}"));
                        None
                    }
                }
            }
            Err(e) => {
                journal.say(&format!("could not launch the daemon: {e}"));
                None
            }
        };
        drop(job);
        let ended = origin.elapsed();
        let ran = ended.saturating_sub(started);
        let shown = code.map_or("none".to_string(), |code| code.to_string());

        match tracker.on_exit(code, started, ended) {
            Decision::Stop(StopReason::Stopped) => {
                journal.say(&format!(
                    "the daemon exited with code {shown} after {}s: a stop, not restarting",
                    ran.as_secs()
                ));
                return 0;
            }
            Decision::Stop(StopReason::PortBusy) => {
                journal.say(&format!(
                    "the daemon exited with code {shown}: another daemon owns 127.0.0.1:{port} or the data directory, not restarting"
                ));
                return EXIT_PORT_BUSY;
            }
            Decision::Restart { after } if code == Some(EXIT_RESTART_REQUESTED) => {
                journal.say(&format!(
                    "restart requested after {}s; relaunching",
                    ran.as_secs()
                ));
                // The staged build, if there is one, goes in before the next launch.
                match relaunch::swap_staged(&exe) {
                    SwapOutcome::NothingStaged => {}
                    SwapOutcome::Swapped => journal.say("swapped in the staged executable"),
                    SwapOutcome::Failed(reason) => journal.say(&format!(
                        "could not swap in the staged executable, relaunching the current one: {reason}"
                    )),
                }
                tokio::time::sleep(after).await;
            }
            Decision::Restart { after } => {
                journal.say(&format!(
                    "the daemon failed with code {shown} after {}s; restart {} of {} in {}s",
                    ran.as_secs(),
                    tracker.restarts_counted(),
                    policy.max_restarts,
                    after.as_secs()
                ));
                tokio::time::sleep(after).await;
            }
            Decision::GiveUp => {
                journal.say(&format!(
                    "the daemon failed with code {shown} after {}s and the budget of {} restarts in {}s is spent; giving up",
                    ran.as_secs(),
                    policy.max_restarts,
                    policy.window.as_secs()
                ));
                return 1;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{console_is_ours_to_free, exit_line, exit_reason};

    #[test]
    fn exit_reason_names_code_signal_or_crash_status() {
        assert_eq!(exit_reason(Some(0), None), "exit code 0");
        assert_eq!(exit_reason(Some(75), None), "exit code 75");
        assert_eq!(exit_reason(None, Some(9)), "killed by signal 9");
        assert_eq!(exit_reason(None, None), "no exit code");
        let crash = exit_reason(Some(0xC000_0005_u32 as i32), None);
        assert!(crash.contains("0xC0000005"), "{crash}");
    }

    #[test]
    fn exit_line_carries_pid_and_reason() {
        assert_eq!(
            exit_line(Some(42), Some(1), None),
            "daemon child (pid 42) exited: exit code 1"
        );
        assert!(exit_line(None, None, None).contains("pid unknown"));
    }

    #[test]
    fn only_a_console_with_one_attached_process_is_freed() {
        assert!(console_is_ours_to_free(1));
        assert!(!console_is_ours_to_free(0), "no console: nothing to free");
        assert!(!console_is_ours_to_free(2), "shared with a terminal");
    }
}
