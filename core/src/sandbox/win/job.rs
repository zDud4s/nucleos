//! Job object wrapper: the only way the sandbox kills a process tree or enumerates it.

use std::io;
use std::mem::{offset_of, size_of, zeroed};
use std::os::windows::io::AsRawHandle;
use std::ptr::{null, null_mut};

use windows_sys::Win32::Foundation::{CloseHandle, ERROR_MORE_DATA, HANDLE};
use windows_sys::Win32::System::JobObjects::{
    AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
    JOB_OBJECT_UILIMIT_DESKTOP, JOB_OBJECT_UILIMIT_DISPLAYSETTINGS, JOB_OBJECT_UILIMIT_EXITWINDOWS,
    JOB_OBJECT_UILIMIT_GLOBALATOMS, JOB_OBJECT_UILIMIT_HANDLES, JOB_OBJECT_UILIMIT_READCLIPBOARD,
    JOB_OBJECT_UILIMIT_SYSTEMPARAMETERS, JOB_OBJECT_UILIMIT_WRITECLIPBOARD,
    JOBOBJECT_BASIC_PROCESS_ID_LIST, JOBOBJECT_BASIC_UI_RESTRICTIONS,
    JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectBasicProcessIdList,
    JobObjectBasicUIRestrictions, JobObjectExtendedLimitInformation, QueryInformationJobObject,
    SetInformationJobObject, TerminateJobObject,
};

/// Every UI restriction the sandbox imposes on the processes of the job.
const UI_LIMITS: u32 = JOB_OBJECT_UILIMIT_HANDLES
    | JOB_OBJECT_UILIMIT_READCLIPBOARD
    | JOB_OBJECT_UILIMIT_WRITECLIPBOARD
    | JOB_OBJECT_UILIMIT_GLOBALATOMS
    | JOB_OBJECT_UILIMIT_SYSTEMPARAMETERS
    | JOB_OBJECT_UILIMIT_DISPLAYSETTINGS
    | JOB_OBJECT_UILIMIT_EXITWINDOWS
    | JOB_OBJECT_UILIMIT_DESKTOP;

/// An owned job object handle; closing it kills every process still in the job.
#[derive(Debug)]
pub struct Job {
    handle: HANDLE,
}

// SAFETY: a job object handle is a kernel handle usable from any thread.
unsafe impl Send for Job {}
unsafe impl Sync for Job {}

impl Job {
    /// Creates an unnamed job with `KILL_ON_JOB_CLOSE` and the sandbox UI restrictions.
    pub fn new_kill_on_close() -> io::Result<Job> {
        // SAFETY: null attributes and null name are valid; the result is checked.
        let handle = unsafe { CreateJobObjectW(null(), null()) };
        if handle.is_null() {
            return Err(io::Error::last_os_error());
        }
        // From here the wrapper owns the handle, so every error path closes it.
        let job = Job { handle };

        // SAFETY: zeroed is a valid bit pattern for these plain C structs; sizes match the classes.
        unsafe {
            let mut limits: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = zeroed();
            limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
            if SetInformationJobObject(
                job.handle,
                JobObjectExtendedLimitInformation,
                &limits as *const _ as *const _,
                size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
            ) == 0
            {
                return Err(io::Error::last_os_error());
            }

            let ui = JOBOBJECT_BASIC_UI_RESTRICTIONS {
                UIRestrictionsClass: UI_LIMITS,
            };
            if SetInformationJobObject(
                job.handle,
                JobObjectBasicUIRestrictions,
                &ui as *const _ as *const _,
                size_of::<JOBOBJECT_BASIC_UI_RESTRICTIONS>() as u32,
            ) == 0
            {
                return Err(io::Error::last_os_error());
            }
        }
        Ok(job)
    }

    /// The raw handle, for APIs that take one; it stays owned by `self`.
    pub fn as_raw(&self) -> HANDLE {
        self.handle
    }

    /// Puts a process into the job.
    pub fn assign_process<P: AsRawHandle>(&self, process: &P) -> io::Result<()> {
        // SAFETY: both handles are live for the duration of the call.
        let ok =
            unsafe { AssignProcessToJobObject(self.handle, process.as_raw_handle() as HANDLE) };
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    /// Process ids currently in the job, descendants included. Grows its buffer until the list fits.
    pub fn process_ids(&self) -> io::Result<Vec<u32>> {
        let list_offset = offset_of!(JOBOBJECT_BASIC_PROCESS_ID_LIST, ProcessIdList);
        let mut capacity = 32usize;
        loop {
            let bytes = list_offset + capacity * size_of::<usize>();
            // u64 words keep the buffer aligned for the header and the usize list.
            let mut buf = vec![0u64; bytes.div_ceil(8)];
            // SAFETY: `buf` is at least `bytes` long and 8-aligned.
            let ok = unsafe {
                QueryInformationJobObject(
                    self.handle,
                    JobObjectBasicProcessIdList,
                    buf.as_mut_ptr() as *mut _,
                    (buf.len() * 8) as u32,
                    null_mut(),
                )
            };
            if ok == 0 {
                let err = io::Error::last_os_error();
                if err.raw_os_error() == Some(ERROR_MORE_DATA as i32) {
                    capacity *= 2;
                    continue;
                }
                return Err(err);
            }
            let base = buf.as_ptr() as *const u8;
            // SAFETY: the kernel filled the header, then `listed` usize entries at `list_offset`.
            let (assigned, listed) = unsafe {
                let header = &*(base as *const JOBOBJECT_BASIC_PROCESS_ID_LIST);
                (
                    header.NumberOfAssignedProcesses as usize,
                    header.NumberOfProcessIdsInList as usize,
                )
            };
            if listed < assigned {
                capacity = assigned + 16;
                continue;
            }
            let ids = (0..listed)
                .map(|i| {
                    // SAFETY: entry `i` lies within the `listed` entries the kernel wrote.
                    unsafe {
                        (base.add(list_offset) as *const usize)
                            .add(i)
                            .read_unaligned() as u32
                    }
                })
                .collect();
            return Ok(ids);
        }
    }

    /// True when no process is left in the job.
    pub fn is_empty(&self) -> io::Result<bool> {
        Ok(self.process_ids()?.is_empty())
    }

    /// Kills every process in the job with `exit_code`.
    pub fn terminate(&self, exit_code: u32) -> io::Result<()> {
        // SAFETY: the handle is live.
        if unsafe { TerminateJobObject(self.handle, exit_code) } == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }
}

impl Drop for Job {
    fn drop(&mut self) {
        // SAFETY: the handle is owned and closed once; KILL_ON_JOB_CLOSE reaps the members.
        unsafe { CloseHandle(self.handle) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::{Child, Command, Stdio};
    use std::time::{Duration, Instant};

    fn sleeper() -> Child {
        Command::new("ping")
            .args(["-n", "120", "127.0.0.1"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn ping")
    }

    fn wait_exit(child: &mut Child) -> bool {
        let deadline = Instant::now() + Duration::from_secs(10);
        while Instant::now() < deadline {
            if child.try_wait().expect("try_wait").is_some() {
                return true;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        false
    }

    #[test]
    fn job_lists_assigned_child_and_terminate_empties_it() {
        let job = Job::new_kill_on_close().expect("job");
        assert!(job.is_empty().unwrap());
        let mut child = sleeper();
        job.assign_process(&child).expect("assign");
        assert!(job.process_ids().unwrap().contains(&child.id()));
        assert!(!job.is_empty().unwrap());
        job.terminate(1).expect("terminate");
        let exited = wait_exit(&mut child);
        if !exited {
            let _ = child.kill();
        }
        assert!(exited, "child survived TerminateJobObject");
        let deadline = Instant::now() + Duration::from_secs(5);
        while !job.is_empty().unwrap() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(job.is_empty().unwrap());
    }

    #[test]
    fn dropping_the_job_kills_its_processes() {
        let job = Job::new_kill_on_close().expect("job");
        let mut child = sleeper();
        job.assign_process(&child).expect("assign");
        drop(job);
        let exited = wait_exit(&mut child);
        if !exited {
            let _ = child.kill();
        }
        assert!(exited, "child survived closing the job");
    }
}
