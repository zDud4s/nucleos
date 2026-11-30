//! Windows launch (D9): `CreateProcessWithLogonW` suspended, into the kill-on-close job, then resumed.
//!
//! One launch is: a private desktop granted to the sandbox account, three named pipes with an explicit
//! DACL (owner + account only), `CreateProcessWithLogonW` with `CREATE_SUSPENDED` and `dwLogonFlags = 0`
//! (no profile), `AssignProcessToJobObject` while the process still cannot run, and only then
//! `ResumeThread`. That order closes the race of `process_tree.rs`: no child ever runs outside the job.
//!
//! A failed logon is surfaced once and never retried (1385/1326 quarantine the account, 1909 means
//! wait): retrying is what locks the machine's accounts out.
//!
//! Kill and tree enumeration go through the job and nothing else (§3.1 k): the owner cannot open the
//! child's process, so `WinChild` has no `TerminateProcess` path once the child is in the job.
//!
//! The `WRITE_RESTRICTED` token chain (§3.1 a) is the executor's half: the account's own process calls
//! [`restricted_write_token`] on its token and starts the real command with it. This side only wraps
//! the command line for that executor ([`Executor`]).

use std::collections::BTreeMap;
use std::ffi::c_void;
use std::fmt;
use std::io;
use std::mem::{size_of, zeroed};
use std::os::windows::io::{AsRawHandle, FromRawHandle, IntoRawHandle, OwnedHandle};
use std::path::PathBuf;
use std::ptr::{null, null_mut};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};

use tokio::net::windows::named_pipe::NamedPipeServer;
use windows_sys::Win32::Foundation::{
    GENERIC_READ, GENERIC_WRITE, HANDLE, INVALID_HANDLE_VALUE, LocalFree, WAIT_OBJECT_0,
};
use windows_sys::Win32::Security::Authorization::{
    ConvertStringSecurityDescriptorToSecurityDescriptorW, ConvertStringSidToSidW,
};
use windows_sys::Win32::Security::{
    CreateRestrictedToken, GetTokenInformation, PSECURITY_DESCRIPTOR, PSID, SECURITY_ATTRIBUTES,
    SID_AND_ATTRIBUTES, TOKEN_ASSIGN_PRIMARY, TOKEN_DUPLICATE, TOKEN_GROUPS, TOKEN_QUERY,
    TOKEN_USER, TokenLogonSid, TokenUser,
};
use windows_sys::Win32::Storage::FileSystem::{
    CreateFileW, FILE_ATTRIBUTE_NORMAL, FILE_FLAG_FIRST_PIPE_INSTANCE, FILE_FLAG_OVERLAPPED,
    OPEN_EXISTING, PIPE_ACCESS_INBOUND, PIPE_ACCESS_OUTBOUND,
};
use windows_sys::Win32::System::Pipes::{
    CreateNamedPipeW, PIPE_READMODE_BYTE, PIPE_REJECT_REMOTE_CLIENTS, PIPE_TYPE_BYTE, PIPE_WAIT,
};
use windows_sys::Win32::System::Threading::{
    CREATE_SUSPENDED, CREATE_UNICODE_ENVIRONMENT, CreateProcessWithLogonW, GetCurrentProcess,
    GetExitCodeProcess, INFINITE, OpenProcessToken, PROCESS_INFORMATION, ResumeThread,
    STARTF_USESHOWWINDOW, STARTF_USESTDHANDLES, STARTUPINFOW, TerminateProcess,
    WaitForSingleObject,
};

use super::desktop::Desktop;
use super::job::Job;
use crate::sandbox::Profile;

/// `GetExitCodeProcess` answer for a process that has not exited.
const STILL_ACTIVE: u32 = 259;
/// `CreateRestrictedToken` flags (winnt.h): drop privileges, LUA token, check writes twice.
const DISABLE_MAX_PRIVILEGE: u32 = 0x1;
const LUA_TOKEN: u32 = 0x4;
const WRITE_RESTRICTED: u32 = 0x8;
/// Everyone, one of the restricting SIDs of the chain (§3.1 a, b).
const EVERYONE_SID: &str = "S-1-1-0";
const PIPE_BUFFER: u32 = 64 * 1024;
const SW_HIDE: u16 = 0;

static PIPE_COUNTER: AtomicU32 = AtomicU32::new(0);
/// Inheritable pipe ends exist only while a launch is in flight; two launches at once would leak each
/// other's ends into the wrong child and stop that child's pipes from ever reaching EOF.
static LAUNCH_LOCK: Mutex<()> = Mutex::new(());

// ---------------------------------------------------------------------------------------------
// Pure helpers
// ---------------------------------------------------------------------------------------------

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

/// Quotes one argument so `CommandLineToArgvW` (and the MSVC runtime) read back exactly `arg`.
pub fn quote_arg(arg: &str) -> String {
    let plain = !arg.is_empty() && !arg.contains([' ', '\t', '\n', '\u{b}', '"']);
    if plain {
        return arg.to_string();
    }
    let mut out = String::with_capacity(arg.len() + 2);
    out.push('"');
    let mut backslashes = 0usize;
    for c in arg.chars() {
        match c {
            '\\' => backslashes += 1,
            '"' => {
                // Backslashes before a quote are doubled, and the quote itself is escaped.
                out.extend(std::iter::repeat_n('\\', backslashes * 2 + 1));
                out.push('"');
                backslashes = 0;
            }
            _ => {
                out.extend(std::iter::repeat_n('\\', backslashes));
                out.push(c);
                backslashes = 0;
            }
        }
    }
    // Trailing backslashes precede the closing quote, so they are doubled too.
    out.extend(std::iter::repeat_n('\\', backslashes * 2));
    out.push('"');
    out
}

/// The command line for `CreateProcessWithLogonW`: program and arguments, quoted, NUL-terminated
/// UTF-16 (the API may write into the buffer, so it is owned and mutable).
pub fn build_command_line(program: &str, args: &[String]) -> Vec<u16> {
    let mut line = quote_arg(program);
    for arg in args {
        line.push(' ');
        line.push_str(&quote_arg(arg));
    }
    wide(&line)
}

/// A UTF-16 environment block: `KEY=VALUE\0` entries sorted case-insensitively, then one more NUL.
/// An empty environment is two NULs. Names with `=` or NUL, and values with NUL, are refused.
pub fn environment_block(env: &BTreeMap<String, String>) -> io::Result<Vec<u16>> {
    let mut entries: Vec<(String, &str, &str)> = Vec::with_capacity(env.len());
    for (key, value) in env {
        if key.is_empty() || key.contains(['=', '\0']) || value.contains('\0') {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("invalid environment entry {key:?}"),
            ));
        }
        entries.push((key.to_uppercase(), key, value));
    }
    entries.sort_by(|a, b| {
        a.0.encode_utf16()
            .cmp(b.0.encode_utf16())
            .then_with(|| a.1.cmp(b.1))
    });
    // Two spellings of one name collapse to the first, as the system would see only one.
    entries.dedup_by(|later, first| later.0 == first.0);
    let mut block = Vec::new();
    for (_, key, value) in entries {
        block.extend(key.encode_utf16());
        block.push(b'=' as u16);
        block.extend(value.encode_utf16());
        block.push(0);
    }
    if block.is_empty() {
        block.push(0);
    }
    block.push(0);
    Ok(block)
}

/// The environment block of a unit: exactly the profile's clean environment (D5), nothing inherited.
pub fn environment_block_for(profile: &Profile) -> io::Result<Vec<u16>> {
    environment_block(&profile.env)
}

// ---------------------------------------------------------------------------------------------
// Public types
// ---------------------------------------------------------------------------------------------

/// The sandbox account a unit runs as. The password is never printed.
#[derive(Clone)]
pub struct Logon {
    pub user: String,
    /// `None` is the local machine (`.`).
    pub domain: Option<String>,
    pub password: String,
    /// The account's SID in string form (`S-1-5-21-...`).
    pub sid: String,
}

impl fmt::Debug for Logon {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Logon")
            .field("user", &self.user)
            .field("domain", &self.domain)
            .field("password", &"<redacted>")
            .field("sid", &self.sid)
            .finish()
    }
}

/// The in-account executor that builds the `WRITE_RESTRICTED` token and starts the real command with
/// it. The command line becomes `<path> --write-restricted <unit_sid> -- <program> <args...>`.
#[derive(Debug, Clone)]
pub struct Executor {
    pub path: PathBuf,
    /// The unit's SID: the only SID writes are granted to, never the group (§3.1 h).
    pub unit_sid: String,
}

/// Everything one launch needs.
#[derive(Debug, Clone)]
pub struct LaunchSpec {
    pub logon: Logon,
    pub program: String,
    pub args: Vec<String>,
    pub cwd: Option<PathBuf>,
    /// The environment of the child, exactly (see [`environment_block_for`]).
    pub env: BTreeMap<String, String>,
    pub executor: Option<Executor>,
}

impl LaunchSpec {
    /// The (application name, argv) pair that is really started, with the executor wrapped around it.
    fn effective(&self) -> (String, Vec<String>) {
        match &self.executor {
            None => (self.program.clone(), self.args.clone()),
            Some(exec) => {
                let mut args = vec![
                    "--write-restricted".to_string(),
                    exec.unit_sid.clone(),
                    "--".to_string(),
                    self.program.clone(),
                ];
                args.extend(self.args.iter().cloned());
                (exec.path.to_string_lossy().into_owned(), args)
            }
        }
    }
}

/// What a failed logon means for the account. None of them is retried.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LogonClass {
    /// 1385 / 1326: bad password or logon right missing. The account goes to quarantine.
    Quarantine,
    /// 1909: the account is locked out. Wait.
    LockedOut,
    Other,
}

impl LogonClass {
    pub fn from_code(code: u32) -> LogonClass {
        match code {
            1385 | 1326 => LogonClass::Quarantine,
            1909 => LogonClass::LockedOut,
            _ => LogonClass::Other,
        }
    }
}

#[derive(Debug)]
pub enum LaunchError {
    /// `CreateProcessWithLogonW` itself failed. Surfaced once, never retried.
    Logon { code: u32, class: LogonClass },
    /// Anything before the logon, or after it (the process is killed first).
    Setup(io::Error),
}

impl fmt::Display for LaunchError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            LaunchError::Logon { code, class } => {
                write!(f, "sandbox logon failed (os error {code}, {class:?})")
            }
            LaunchError::Setup(e) => write!(f, "sandbox launch setup failed: {e}"),
        }
    }
}

impl std::error::Error for LaunchError {}

impl From<io::Error> for LaunchError {
    fn from(e: io::Error) -> Self {
        LaunchError::Setup(e)
    }
}

/// The sandboxed child. Its job is the only handle that kills it or lists its tree.
pub struct WinChild {
    job: Job,
    process: OwnedHandle,
    pid: u32,
    stdin: Option<OwnedHandle>,
    stdout: Option<OwnedHandle>,
    stderr: Option<OwnedHandle>,
    exit: Option<u32>,
    // Last, so the desktop outlives the processes that run on it.
    desktop: Desktop,
}

impl fmt::Debug for WinChild {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WinChild").field("pid", &self.pid).finish()
    }
}

fn into_pipe(handle: Option<OwnedHandle>) -> io::Result<Option<NamedPipeServer>> {
    match handle {
        None => Ok(None),
        // SAFETY: the handle is an overlapped named-pipe server end, and ownership moves into tokio.
        Some(h) => unsafe { NamedPipeServer::from_raw_handle(h.into_raw_handle()) }.map(Some),
    }
}

impl WinChild {
    pub fn id(&self) -> u32 {
        self.pid
    }

    /// The job that holds the child and every descendant.
    pub fn job(&self) -> &Job {
        &self.job
    }

    /// The bare name of the private desktop the child runs on.
    pub fn desktop_name(&self) -> &str {
        self.desktop.name()
    }

    /// Process ids in the job, descendants included (the only way to enumerate the tree).
    pub fn process_ids(&self) -> io::Result<Vec<u32>> {
        self.job.process_ids()
    }

    /// The child's stdin as an async writer. Must be called inside a tokio runtime; once.
    pub fn take_stdin(&mut self) -> io::Result<Option<NamedPipeServer>> {
        into_pipe(self.stdin.take())
    }

    /// The child's stdout as an async reader. Must be called inside a tokio runtime; once.
    pub fn take_stdout(&mut self) -> io::Result<Option<NamedPipeServer>> {
        into_pipe(self.stdout.take())
    }

    /// The child's stderr as an async reader. Must be called inside a tokio runtime; once.
    pub fn take_stderr(&mut self) -> io::Result<Option<NamedPipeServer>> {
        into_pipe(self.stderr.take())
    }

    /// The exit code if the child has exited, without blocking.
    pub fn try_wait(&mut self) -> io::Result<Option<u32>> {
        if let Some(code) = self.exit {
            return Ok(Some(code));
        }
        let mut code = 0u32;
        // SAFETY: the process handle is live and owned.
        if unsafe { GetExitCodeProcess(self.process.as_raw_handle() as HANDLE, &mut code) } == 0 {
            return Err(io::Error::last_os_error());
        }
        if code == STILL_ACTIVE {
            return Ok(None);
        }
        self.exit = Some(code);
        Ok(Some(code))
    }

    /// Blocks until the child itself exits (descendants may live on; the job reaps them).
    pub fn wait(&mut self) -> io::Result<u32> {
        if let Some(code) = self.exit {
            return Ok(code);
        }
        // SAFETY: the process handle is live and owned.
        let rc = unsafe { WaitForSingleObject(self.process.as_raw_handle() as HANDLE, INFINITE) };
        if rc != WAIT_OBJECT_0 {
            return Err(io::Error::last_os_error());
        }
        self.try_wait()?
            .ok_or_else(|| io::Error::other("child still active after wait"))
    }

    /// Waits for the child without blocking a runtime thread.
    pub async fn wait_async(&mut self) -> io::Result<u32> {
        loop {
            if let Some(code) = self.try_wait()? {
                return Ok(code);
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    }

    /// Kills the child and every descendant, through the job.
    pub fn kill(&self) -> io::Result<()> {
        self.job.terminate(1)
    }
}

/// A child that exists, is in the job, and has not run a single instruction yet.
pub struct SuspendedChild {
    child: WinChild,
    thread: OwnedHandle,
}

impl SuspendedChild {
    pub fn child(&self) -> &WinChild {
        &self.child
    }

    pub fn child_mut(&mut self) -> &mut WinChild {
        &mut self.child
    }

    /// Lets the child run. If this fails the child is killed through the job when `self` drops.
    pub fn resume(self) -> io::Result<WinChild> {
        // SAFETY: the thread handle is live and owned.
        let previous = unsafe { ResumeThread(self.thread.as_raw_handle() as HANDLE) };
        if previous == u32::MAX {
            return Err(io::Error::last_os_error());
        }
        Ok(self.child)
    }
}

/// Launches the child and resumes it: suspended, in the job, then running.
pub fn launch(spec: &LaunchSpec) -> Result<WinChild, LaunchError> {
    Ok(launch_suspended(spec)?.resume()?)
}

/// Launches the child suspended and already assigned to its job.
pub fn launch_suspended(spec: &LaunchSpec) -> Result<SuspendedChild, LaunchError> {
    // Everything pure and fallible first, so a bad spec never reaches the logon.
    let (application, args) = spec.effective();
    let mut command_line = build_command_line(&application, &args);
    let env_block = environment_block(&spec.env)?;
    let application_w = wide(&application);
    let cwd_w = spec.cwd.as_ref().map(|p| wide(&p.to_string_lossy()));

    let job = Job::new_kill_on_close()?;
    let desktop = Desktop::create()?;
    {
        let sid = OwnedSid::parse(&spec.logon.sid)?;
        // SAFETY: `sid` is a valid SID for the call.
        unsafe { desktop.grant_access(sid.0) }?;
    }
    let mut desktop_w = wide(&desktop.startup_name());

    let user_w = wide(&spec.logon.user);
    let domain_w = wide(spec.logon.domain.as_deref().unwrap_or("."));
    let mut password_w = wide(&spec.logon.password);

    let guard = LAUNCH_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let pipes = StdioPipes::create(&spec.logon.sid)?;

    // SAFETY: zeroed is a valid bit pattern for these plain C structs.
    let mut startup: STARTUPINFOW = unsafe { zeroed() };
    startup.cb = size_of::<STARTUPINFOW>() as u32;
    startup.lpDesktop = desktop_w.as_mut_ptr();
    startup.dwFlags = STARTF_USESTDHANDLES | STARTF_USESHOWWINDOW;
    startup.wShowWindow = SW_HIDE;
    startup.hStdInput = pipes.stdin.client.as_raw_handle() as HANDLE;
    startup.hStdOutput = pipes.stdout.client.as_raw_handle() as HANDLE;
    startup.hStdError = pipes.stderr.client.as_raw_handle() as HANDLE;
    // SAFETY: zeroed is a valid bit pattern for PROCESS_INFORMATION.
    let mut info: PROCESS_INFORMATION = unsafe { zeroed() };

    // One call, no retry, whatever it answers: a failed logon counts against the account.
    // SAFETY: every pointer is to a NUL-terminated buffer that outlives the call; `env_block` is a
    // UTF-16 block (CREATE_UNICODE_ENVIRONMENT); the handles in `startup` are live and inheritable.
    let ok = unsafe {
        CreateProcessWithLogonW(
            user_w.as_ptr(),
            domain_w.as_ptr(),
            password_w.as_ptr(),
            0, // dwLogonFlags = 0: no profile is loaded
            application_w.as_ptr(),
            command_line.as_mut_ptr(),
            CREATE_SUSPENDED | CREATE_UNICODE_ENVIRONMENT,
            env_block.as_ptr() as *const c_void,
            cwd_w.as_ref().map_or(null(), |c| c.as_ptr()),
            &startup,
            &mut info,
        )
    };
    let logon_error = if ok == 0 {
        io::Error::last_os_error().raw_os_error()
    } else {
        None
    };
    password_w.fill(0);
    if ok == 0 {
        let code = logon_error.unwrap_or(0) as u32;
        return Err(LaunchError::Logon {
            code,
            class: LogonClass::from_code(code),
        });
    }
    // SAFETY: the call succeeded, so both handles are ours and owned from here.
    let (process, thread) = unsafe {
        (
            OwnedHandle::from_raw_handle(info.hProcess as _),
            OwnedHandle::from_raw_handle(info.hThread as _),
        )
    };
    let StdioPipes {
        stdin,
        stdout,
        stderr,
    } = pipes;
    // The child holds its own copies; ours must go or the server ends never see EOF.
    drop((stdin.client, stdout.client, stderr.client));
    drop(guard);

    // The process cannot run yet. If the job refuses it, nothing else can contain it: kill it directly.
    if let Err(e) = job.assign_process(&process) {
        // SAFETY: the process handle is live; this is the one path where no job holds the process.
        unsafe { TerminateProcess(process.as_raw_handle() as HANDLE, 1) };
        return Err(LaunchError::Setup(e));
    }

    Ok(SuspendedChild {
        child: WinChild {
            job,
            process,
            pid: info.dwProcessId,
            stdin: Some(stdin.server),
            stdout: Some(stdout.server),
            stderr: Some(stderr.server),
            exit: None,
            desktop,
        },
        thread,
    })
}

// ---------------------------------------------------------------------------------------------
// Pipes and security descriptors
// ---------------------------------------------------------------------------------------------

struct OwnedSid(PSID);

impl OwnedSid {
    fn parse(text: &str) -> io::Result<OwnedSid> {
        let w = wide(text);
        let mut sid: PSID = null_mut();
        // SAFETY: `w` is NUL-terminated; the result is checked and freed with LocalFree.
        if unsafe { ConvertStringSidToSidW(w.as_ptr(), &mut sid) } == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(OwnedSid(sid))
    }
}

impl Drop for OwnedSid {
    fn drop(&mut self) {
        // SAFETY: allocated by ConvertStringSidToSidW, freed once.
        unsafe { LocalFree(self.0 as _) };
    }
}

struct SecurityDescriptor(PSECURITY_DESCRIPTOR);

impl SecurityDescriptor {
    /// A protected DACL granting full access to the object's owner and to `account_sid`, and to nobody
    /// else: the pipes of one unit are for the daemon and that unit's account only.
    fn owner_and_account(account_sid: &str) -> io::Result<SecurityDescriptor> {
        let sddl = wide(&format!("D:P(A;;GA;;;OW)(A;;GA;;;{account_sid})"));
        let mut sd: PSECURITY_DESCRIPTOR = null_mut();
        // SAFETY: `sddl` is NUL-terminated; revision 1 is SDDL_REVISION_1; the result is freed on drop.
        let ok = unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                sddl.as_ptr(),
                1,
                &mut sd,
                null_mut(),
            )
        };
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(SecurityDescriptor(sd))
    }

    fn attributes(&self, inherit: bool) -> SECURITY_ATTRIBUTES {
        SECURITY_ATTRIBUTES {
            nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: self.0,
            bInheritHandle: inherit as i32,
        }
    }
}

impl Drop for SecurityDescriptor {
    fn drop(&mut self) {
        // SAFETY: allocated by the SDDL conversion, freed once.
        unsafe { LocalFree(self.0 as _) };
    }
}

/// One stream: the daemon's overlapped server end and the child's inheritable client end.
struct PipePair {
    server: OwnedHandle,
    client: OwnedHandle,
}

struct StdioPipes {
    stdin: PipePair,
    stdout: PipePair,
    stderr: PipePair,
}

impl StdioPipes {
    fn create(account_sid: &str) -> io::Result<StdioPipes> {
        let sd = SecurityDescriptor::owner_and_account(account_sid)?;
        Ok(StdioPipes {
            // The daemon writes the child's stdin; it reads stdout and stderr.
            stdin: create_pipe(&sd, "in", true)?,
            stdout: create_pipe(&sd, "out", false)?,
            stderr: create_pipe(&sd, "err", false)?,
        })
    }
}

fn create_pipe(sd: &SecurityDescriptor, stream: &str, daemon_writes: bool) -> io::Result<PipePair> {
    let name = wide(&format!(
        "\\\\.\\pipe\\nucleos-sbx-{}-{}-{}",
        std::process::id(),
        PIPE_COUNTER.fetch_add(1, Ordering::Relaxed),
        stream
    ));
    let server_sa = sd.attributes(false);
    let client_sa = sd.attributes(true);
    let direction = if daemon_writes {
        PIPE_ACCESS_OUTBOUND
    } else {
        PIPE_ACCESS_INBOUND
    };
    // SAFETY: `name` is NUL-terminated and `server_sa` is valid for the call.
    let server = unsafe {
        CreateNamedPipeW(
            name.as_ptr(),
            direction | FILE_FLAG_OVERLAPPED | FILE_FLAG_FIRST_PIPE_INSTANCE,
            PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS,
            1,
            PIPE_BUFFER,
            PIPE_BUFFER,
            0,
            &server_sa,
        )
    };
    if server == INVALID_HANDLE_VALUE {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: a valid handle we own.
    let server = unsafe { OwnedHandle::from_raw_handle(server as _) };
    let access = if daemon_writes {
        GENERIC_READ
    } else {
        GENERIC_WRITE
    };
    // SAFETY: `name` is NUL-terminated and `client_sa` is valid for the call.
    let client = unsafe {
        CreateFileW(
            name.as_ptr(),
            access,
            0,
            &client_sa,
            OPEN_EXISTING,
            FILE_ATTRIBUTE_NORMAL,
            null_mut(),
        )
    };
    if client == INVALID_HANDLE_VALUE {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: a valid handle we own.
    let client = unsafe { OwnedHandle::from_raw_handle(client as _) };
    Ok(PipePair { server, client })
}

// ---------------------------------------------------------------------------------------------
// The WRITE_RESTRICTED token (the executor's half of §3.1 a)
// ---------------------------------------------------------------------------------------------

fn token_information(token: HANDLE, class: i32) -> io::Result<Vec<u64>> {
    let mut needed = 0u32;
    // SAFETY: a size query with a null buffer; the expected failure is ERROR_INSUFFICIENT_BUFFER.
    unsafe { GetTokenInformation(token, class, null_mut(), 0, &mut needed) };
    if needed == 0 {
        return Err(io::Error::last_os_error());
    }
    // u64 words keep the buffer aligned for the SID_AND_ATTRIBUTES structs.
    let mut buf = vec![0u64; (needed as usize).div_ceil(8)];
    // SAFETY: `buf` holds at least `needed` bytes.
    if unsafe {
        GetTokenInformation(
            token,
            class,
            buf.as_mut_ptr() as *mut _,
            needed,
            &mut needed,
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    Ok(buf)
}

/// Builds the write-restricted token from the calling process's own token: privileges dropped, LUA,
/// and restricting SIDs = the unit SID, the account, the logon SID and Everyone. Run by the executor
/// inside the sandbox account, which needs no privilege for it. The command it starts with this token
/// can write only where the unit SID itself was granted write.
pub fn restricted_write_token(unit_sid: &str) -> io::Result<OwnedHandle> {
    let mut raw: HANDLE = null_mut();
    // SAFETY: the pseudo handle is always valid; the result is checked.
    if unsafe {
        OpenProcessToken(
            GetCurrentProcess(),
            TOKEN_DUPLICATE | TOKEN_QUERY | TOKEN_ASSIGN_PRIMARY,
            &mut raw,
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: a valid handle we own.
    let current = unsafe { OwnedHandle::from_raw_handle(raw as _) };
    let current_raw = current.as_raw_handle() as HANDLE;

    let unit = OwnedSid::parse(unit_sid)?;
    let everyone = OwnedSid::parse(EVERYONE_SID)?;
    let user_buf = token_information(current_raw, TokenUser)?;
    let logon_buf = token_information(current_raw, TokenLogonSid).ok();

    let sa = |sid: PSID| SID_AND_ATTRIBUTES {
        Sid: sid,
        Attributes: 0,
    };
    // SAFETY: the buffers were filled by GetTokenInformation for these classes and outlive the call.
    let mut restricting = unsafe {
        vec![
            sa(unit.0),
            sa((*(user_buf.as_ptr() as *const TOKEN_USER)).User.Sid),
            sa(everyone.0),
        ]
    };
    if let Some(buf) = &logon_buf {
        // SAFETY: as above; the logon-SID class returns a TOKEN_GROUPS.
        let groups = unsafe { &*(buf.as_ptr() as *const TOKEN_GROUPS) };
        if groups.GroupCount > 0 {
            restricting.push(sa(groups.Groups[0].Sid));
        }
    }

    let mut restricted: HANDLE = null_mut();
    // SAFETY: the SID array and its SIDs stay alive across the call.
    let ok = unsafe {
        CreateRestrictedToken(
            current_raw,
            DISABLE_MAX_PRIVILEGE | LUA_TOKEN | WRITE_RESTRICTED,
            0,
            null(),
            0,
            null(),
            restricting.len() as u32,
            restricting.as_ptr(),
            &mut restricted,
        )
    };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: a valid handle we own.
    Ok(unsafe { OwnedHandle::from_raw_handle(restricted as _) })
}

/// Poll helper shared by callers that must not block a runtime thread on the job.
pub fn wait_until_job_empty(job: &Job, timeout: Duration) -> io::Result<bool> {
    let deadline = Instant::now() + timeout;
    loop {
        if job.is_empty()? {
            return Ok(true);
        }
        if Instant::now() >= deadline {
            return Ok(false);
        }
        std::thread::sleep(Duration::from_millis(25));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use windows_sys::Win32::Foundation::GetLastError;
    use windows_sys::Win32::System::DataExchange::{GlobalAddAtomW, OpenClipboard};
    use windows_sys::Win32::System::StationsAndDesktops::{
        GetThreadDesktop, GetUserObjectInformationW,
    };
    use windows_sys::Win32::System::Threading::{
        GetCurrentThreadId, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_TERMINATE,
    };

    // ---- pure tests (normal gate) ----

    /// A reference `CommandLineToArgvW`: the first token has no escapes, the rest follow the
    /// 2n / 2n+1 backslash rules.
    fn parse_command_line(line: &str) -> Vec<String> {
        let c: Vec<char> = line.chars().collect();
        let (mut i, mut out) = (0usize, Vec::new());
        while i < c.len() && c[i].is_whitespace() {
            i += 1;
        }
        let mut program = String::new();
        if i < c.len() && c[i] == '"' {
            i += 1;
            while i < c.len() && c[i] != '"' {
                program.push(c[i]);
                i += 1;
            }
            i += 1;
        } else {
            while i < c.len() && !c[i].is_whitespace() {
                program.push(c[i]);
                i += 1;
            }
        }
        out.push(program);
        loop {
            while i < c.len() && c[i].is_whitespace() {
                i += 1;
            }
            if i >= c.len() {
                break;
            }
            let (mut arg, mut quoted) = (String::new(), false);
            loop {
                let mut slashes = 0;
                while i < c.len() && c[i] == '\\' {
                    slashes += 1;
                    i += 1;
                }
                if i < c.len() && c[i] == '"' {
                    arg.extend(std::iter::repeat_n('\\', slashes / 2));
                    if slashes % 2 == 1 {
                        arg.push('"');
                    } else {
                        quoted = !quoted;
                    }
                    i += 1;
                } else {
                    arg.extend(std::iter::repeat_n('\\', slashes));
                    if i >= c.len() || (!quoted && c[i].is_whitespace()) {
                        break;
                    }
                    arg.push(c[i]);
                    i += 1;
                }
            }
            out.push(arg);
        }
        out
    }

    #[test]
    fn command_line_quoting_roundtrips() {
        let args: Vec<String> = [
            "plain",
            "",
            "two words",
            "tab\there",
            "quo\"te",
            "\"leading",
            "trailing\\",
            "trailing space \\",
            "back\\slash\\\\in\\middle",
            "ends with quote\\\"",
            "C:\\Program Files\\x\\",
            "--flag=a b",
            "ünïcode ✓ path",
            "\\\\server\\share name\\",
        ]
        .iter()
        .map(|s| s.to_string())
        .collect();
        let line = build_command_line("C:\\Windows\\System32\\cmd.exe", &args);
        assert_eq!(line.last(), Some(&0), "the command line is NUL-terminated");
        let text = String::from_utf16(&line[..line.len() - 1]).unwrap();
        let parsed = parse_command_line(&text);
        assert_eq!(parsed[0], "C:\\Windows\\System32\\cmd.exe");
        assert_eq!(&parsed[1..], &args[..], "line was {text:?}");
    }

    #[test]
    fn the_environment_block_is_built_from_the_profile() {
        let profile = Profile {
            writable: vec![],
            readable: vec![],
            egress: crate::sandbox::Egress::Closed,
            env: [
                ("Path", "C:\\bin"),
                ("HOME", "C:\\unit"),
                ("alpha", "1"),
                ("ünï", "x"),
            ]
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect(),
            env_applied: true,
        };
        let block = environment_block_for(&profile).unwrap();
        assert_eq!(&block[block.len() - 2..], &[0, 0], "double NUL at the end");
        // Drop both terminating NULs so the split does not yield a trailing empty entry.
        let entries: Vec<String> = block[..block.len() - 2]
            .split(|u| *u == 0)
            .map(|e| String::from_utf16(e).unwrap())
            .collect();
        // Sorted case-insensitively: alpha, HOME, Path, then the non-ASCII one.
        assert_eq!(
            entries,
            ["alpha=1", "HOME=C:\\unit", "Path=C:\\bin", "ünï=x"]
        );

        assert_eq!(environment_block(&BTreeMap::new()).unwrap(), vec![0, 0]);
        let bad: BTreeMap<String, String> = [("A=B".to_string(), "x".to_string())].into();
        assert!(environment_block(&bad).is_err());
        let collide: BTreeMap<String, String> = [("Path", "1"), ("PATH", "2")]
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        let block = environment_block(&collide).unwrap();
        assert_eq!(
            block.iter().filter(|u| **u == b'=' as u16).count(),
            1,
            "one spelling survives"
        );
    }

    #[test]
    fn the_first_failed_logon_aborts_every_later_attempt() {
        let latch = LogonLatch::new();
        let mut attempts = 0;
        let setup: Result<(), LaunchError> = latch.guard(|| {
            attempts += 1;
            Err(LaunchError::Setup(io::Error::other("not a logon")))
        });
        assert!(setup.is_err());
        assert_eq!(
            latch.tripped(),
            None,
            "a setup failure is not a logon failure"
        );
        let first: Result<(), LaunchError> = latch.guard(|| {
            attempts += 1;
            Err(LaunchError::Logon {
                code: 1326,
                class: LogonClass::Quarantine,
            })
        });
        assert!(matches!(first, Err(LaunchError::Logon { code: 1326, .. })));
        assert_eq!(latch.tripped(), Some(1326));
        let later: Result<(), LaunchError> = latch.guard(|| {
            attempts += 1;
            Ok(())
        });
        assert!(
            matches!(
                later,
                Err(LaunchError::Logon {
                    code: 1326,
                    class: LogonClass::Quarantine
                })
            ),
            "the refusal carries the first failure's class"
        );
        assert_eq!(attempts, 2, "the third attempt never ran");
    }

    #[test]
    fn a_logon_failure_keeps_its_class_through_the_io_error() {
        let e = io::Error::other(LaunchError::Logon {
            code: 1909,
            class: LogonClass::LockedOut,
        });
        assert_eq!(
            crate::sandbox::logon_class_of(&e),
            Some(LogonClass::LockedOut)
        );
        assert_eq!(
            crate::sandbox::logon_class_of(&io::Error::other("plain")),
            None
        );
    }

    // ---- account-dependent tests (gate group `sandbox`) ----
    //
    // They need the installed sandbox account, handed over by the environment, so they are `#[ignore]`
    // in the default gate and run (ignored-only) by `scripts/gates.sh sandbox`. Once run without
    // the account they FAIL with "not installed": never a silent skip and never a pass.

    fn sandbox_account() -> Logon {
        let var = |name: &str| std::env::var(name).ok().filter(|v| !v.is_empty());
        match (
            var("NUCLEOS_SANDBOX_TEST_USER"),
            var("NUCLEOS_SANDBOX_TEST_PASSWORD"),
            var("NUCLEOS_SANDBOX_TEST_SID"),
        ) {
            (Some(user), Some(password), Some(sid)) => Logon {
                user,
                domain: var("NUCLEOS_SANDBOX_TEST_DOMAIN"),
                password,
                sid,
            },
            _ => panic!(
                "sandbox account not installed: set NUCLEOS_SANDBOX_TEST_USER, \
                 NUCLEOS_SANDBOX_TEST_PASSWORD and NUCLEOS_SANDBOX_TEST_SID \
                 (run --install-sandbox first)"
            ),
        }
    }

    /// Process-wide latch: every account test shares one credential and each would attempt a logon,
    /// so the first failed logon trips it and every later attempt in this process is refused before
    /// it reaches `CreateProcessWithLogonW` (a failed logon counts against the account's lockout).
    /// Under nextest each test is its own process, so the gate also runs them serially with
    /// fail-fast and no retries (scripts/gates.sh `sandbox`).
    struct LogonLatch(std::sync::atomic::AtomicU64);

    impl LogonLatch {
        const fn new() -> Self {
            LogonLatch(std::sync::atomic::AtomicU64::new(0))
        }

        /// The code of the logon failure that tripped the latch, if any.
        fn tripped(&self) -> Option<u32> {
            match self.0.load(std::sync::atomic::Ordering::SeqCst) {
                0 => None,
                v => Some((v - 1) as u32),
            }
        }

        /// Notes the outcome of an attempt; only a failed logon trips it (the first code is kept).
        fn note<T>(&self, outcome: &Result<T, LaunchError>) {
            if let Err(LaunchError::Logon { code, .. }) = outcome {
                let _ = self.0.compare_exchange(
                    0,
                    u64::from(*code) + 1,
                    std::sync::atomic::Ordering::SeqCst,
                    std::sync::atomic::Ordering::SeqCst,
                );
            }
        }

        /// Runs `attempt` unless the latch is tripped; a refused attempt never logs on.
        fn guard<T>(
            &self,
            attempt: impl FnOnce() -> Result<T, LaunchError>,
        ) -> Result<T, LaunchError> {
            if let Some(code) = self.tripped() {
                return Err(LaunchError::Logon {
                    code,
                    class: LogonClass::from_code(code),
                });
            }
            let outcome = attempt();
            self.note(&outcome);
            outcome
        }
    }

    static LOGON_LATCH: LogonLatch = LogonLatch::new();

    // Shadow the real entry points: every account test goes through the latch.
    fn launch(spec: &LaunchSpec) -> Result<WinChild, LaunchError> {
        LOGON_LATCH.guard(|| super::launch(spec))
    }

    fn launch_suspended(spec: &LaunchSpec) -> Result<SuspendedChild, LaunchError> {
        LOGON_LATCH.guard(|| super::launch_suspended(spec))
    }

    fn system32(exe: &str) -> String {
        let root = std::env::var("SystemRoot").unwrap_or_else(|_| "C:\\Windows".into());
        format!("{root}\\System32\\{exe}")
    }

    fn spec(program: String, args: &[&str]) -> LaunchSpec {
        let root = std::env::var("SystemRoot").unwrap_or_else(|_| "C:\\Windows".into());
        LaunchSpec {
            logon: sandbox_account(),
            program,
            args: args.iter().map(|a| a.to_string()).collect(),
            cwd: Some(PathBuf::from(format!("{root}\\System32"))),
            env: [
                ("SystemRoot".to_string(), root.clone()),
                ("PATH".to_string(), format!("{root}\\System32")),
            ]
            .into(),
            executor: None,
        }
    }

    fn cmd(args: &[&str]) -> LaunchSpec {
        spec(system32("cmd.exe"), args)
    }

    fn pid_is_listed(pid: u32) -> bool {
        let out = Command::new("tasklist")
            .args(["/FI", &format!("PID eq {pid}"), "/NH"])
            .output()
            .expect("tasklist");
        String::from_utf8_lossy(&out.stdout)
            .split_whitespace()
            .any(|t| t == pid.to_string())
    }

    async fn read_to_end(mut pipe: NamedPipeServer) -> String {
        let mut text = Vec::new();
        let read = tokio::time::timeout(Duration::from_secs(60), pipe.read_to_end(&mut text)).await;
        // A broken pipe at the child's exit is the end of the stream, like EOF.
        let _ = read.expect("timed out reading the child's output");
        String::from_utf8_lossy(&text).into_owned()
    }

    /// Entry the account tests re-run inside the sandbox (this same binary, as the account). In a
    /// normal run no probe is requested and it does nothing: it is a helper, not a check.
    #[test]
    fn launch_probe_child() {
        let Ok(kind) = std::env::var("NUCLEOS_LAUNCH_PROBE") else {
            return;
        };
        match kind.as_str() {
            "desktop" => {
                let mut buf = [0u16; 256];
                let mut needed = 0u32;
                // SAFETY: the thread's own desktop handle and a buffer of the stated size.
                let ok = unsafe {
                    GetUserObjectInformationW(
                        GetThreadDesktop(GetCurrentThreadId()) as HANDLE,
                        2, // UOI_NAME
                        buf.as_mut_ptr() as *mut c_void,
                        (buf.len() * 2) as u32,
                        &mut needed,
                    )
                };
                assert_ne!(ok, 0);
                let len = buf.iter().position(|u| *u == 0).unwrap_or(buf.len());
                println!("PROBE:desktop={}", String::from_utf16_lossy(&buf[..len]));
            }
            "ui" => {
                let name = wide("nucleos-launch-probe");
                // SAFETY: plain calls; both are expected to be refused by the job's UI limits.
                let (clipboard, atom) =
                    unsafe { (OpenClipboard(null_mut()), GlobalAddAtomW(name.as_ptr())) };
                println!("PROBE:clipboard={}", clipboard != 0);
                println!("PROBE:atom={}", atom != 0);
            }
            other => panic!("unknown probe {other}"),
        }
    }

    /// Runs the probe in the sandbox and returns the value of `PROBE:<key>=`.
    async fn probe(kind: &str, key: &str) -> (String, WinChild) {
        let me = std::env::current_exe().expect("current_exe");
        let test_name = {
            let path = module_path!();
            let rest = path.split_once("::").map_or(path, |(_, r)| r);
            format!("{rest}::launch_probe_child")
        };
        let mut s = spec(
            me.to_string_lossy().into_owned(),
            &["--exact", &test_name, "--nocapture"],
        );
        s.env.insert("NUCLEOS_LAUNCH_PROBE".into(), kind.into());
        let mut child = launch(&s).expect("launch the probe");
        let out = read_to_end(child.take_stdout().unwrap().unwrap()).await;
        let prefix = format!("PROBE:{key}=");
        let value = out
            .lines()
            .find_map(|l| l.strip_prefix(&prefix))
            .unwrap_or_else(|| panic!("probe printed no {prefix}; output was {out:?}"))
            .trim()
            .to_string();
        (value, child)
    }

    #[tokio::test]
    #[ignore = "needs the installed sandbox account (gate group sandbox)"]
    async fn a_child_is_suspended_assigned_to_the_job_then_resumed() {
        let mut suspended =
            launch_suspended(&cmd(&["/c", "echo", "resumed"])).expect("launch suspended");
        let pid = suspended.child().id();
        assert!(
            suspended.child().process_ids().unwrap().contains(&pid),
            "the child must be in the job before it runs"
        );
        let mut stdout = suspended.child_mut().take_stdout().unwrap().unwrap();
        let mut first = [0u8; 64];
        let early = tokio::time::timeout(Duration::from_millis(600), stdout.read(&mut first)).await;
        assert!(early.is_err(), "a suspended child produced output");
        assert_eq!(suspended.child_mut().try_wait().unwrap(), None);

        let mut child = suspended.resume().expect("resume");
        let text = read_to_end(stdout).await;
        assert!(text.contains("resumed"), "got {text:?}");
        assert_eq!(child.wait_async().await.unwrap(), 0);
    }

    #[tokio::test]
    #[ignore = "needs the installed sandbox account (gate group sandbox)"]
    async fn closing_the_job_kills_the_grandchild() {
        let child =
            launch(&cmd(&["/c", "ping", "-n", "120", "127.0.0.1", ">", "nul"])).expect("launch");
        let deadline = Instant::now() + Duration::from_secs(15);
        let ids = loop {
            let ids = child.process_ids().unwrap();
            if ids.len() >= 2 || Instant::now() > deadline {
                break ids;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        };
        assert!(ids.len() >= 2, "no grandchild appeared in the job: {ids:?}");
        assert!(ids.iter().all(|pid| pid_is_listed(*pid)));
        drop(child);
        let deadline = Instant::now() + Duration::from_secs(15);
        while ids.iter().any(|pid| pid_is_listed(*pid)) && Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        let alive: Vec<_> = ids.iter().filter(|pid| pid_is_listed(**pid)).collect();
        assert!(alive.is_empty(), "closing the job left {alive:?} running");
    }

    #[tokio::test]
    #[ignore = "needs the installed sandbox account (gate group sandbox)"]
    async fn the_child_runs_on_a_private_desktop_not_the_owners() {
        let (name, child) = probe("desktop", "desktop").await;
        assert_eq!(
            name,
            child.desktop_name(),
            "the child is not on the launch's private desktop"
        );
        assert!(name.starts_with("nucleos-sbx-"));
        assert!(!name.eq_ignore_ascii_case("default"));
    }

    #[tokio::test]
    #[ignore = "needs the installed sandbox account (gate group sandbox)"]
    async fn the_job_denies_clipboard_and_global_atoms() {
        let (clipboard, _child) = probe("ui", "clipboard").await;
        assert_eq!(
            clipboard, "false",
            "the sandbox opened the owner's clipboard"
        );
        let (atom, _child) = probe("ui", "atom").await;
        assert_eq!(atom, "false", "the sandbox added a global atom");
    }

    #[tokio::test]
    #[ignore = "needs the installed sandbox account (gate group sandbox)"]
    async fn pipes_deliver_stdout_in_real_time() {
        let mut child = launch(&cmd(&[
            "/c",
            "echo",
            "first",
            "&&",
            "ping",
            "-n",
            "5",
            "127.0.0.1",
            ">",
            "nul",
            "&&",
            "echo",
            "last",
        ]))
        .expect("launch");
        let mut stdout = child.take_stdout().unwrap().unwrap();
        let started = Instant::now();
        let mut buf = [0u8; 256];
        let n = tokio::time::timeout(Duration::from_secs(10), stdout.read(&mut buf))
            .await
            .expect("no output")
            .expect("read");
        assert!(String::from_utf8_lossy(&buf[..n]).contains("first"));
        assert_eq!(
            child.try_wait().unwrap(),
            None,
            "the output only arrived at exit, not live"
        );
        assert!(started.elapsed() < Duration::from_secs(3));
        let rest = read_to_end(stdout).await;
        assert!(rest.contains("last"), "got {rest:?}");

        // stdin reaches the child too.
        let mut echo = launch(&spec(system32("findstr.exe"), &["x*"])).expect("launch findstr");
        let mut stdin = echo.take_stdin().unwrap().unwrap();
        stdin.write_all(b"xyz\r\n").await.unwrap();
        drop(stdin);
        assert!(
            read_to_end(echo.take_stdout().unwrap().unwrap())
                .await
                .contains("xyz")
        );
    }

    #[tokio::test]
    #[ignore = "needs the installed sandbox account (gate group sandbox)"]
    async fn the_owner_cannot_open_the_child_process_only_the_job_controls_it() {
        let child =
            launch(&cmd(&["/c", "ping", "-n", "120", "127.0.0.1", ">", "nul"])).expect("launch");
        let pid = child.id();
        for (label, access) in [
            ("query", PROCESS_QUERY_LIMITED_INFORMATION),
            ("terminate", PROCESS_TERMINATE),
            (
                "both",
                PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_TERMINATE,
            ),
        ] {
            // SAFETY: a plain open by pid; a returned handle is closed below.
            let handle = unsafe { OpenProcess(access, 0, pid) };
            if !handle.is_null() {
                // SAFETY: the handle was just returned to us.
                unsafe { windows_sys::Win32::Foundation::CloseHandle(handle) };
                panic!("the owner opened the child with {label} access");
            }
            // SAFETY: reads the thread's last error.
            assert_eq!(
                unsafe { GetLastError() },
                5,
                "{label}: expected access denied"
            );
        }
        assert!(child.process_ids().unwrap().contains(&pid));
        child.kill().expect("kill through the job");
        assert!(wait_until_job_empty(child.job(), Duration::from_secs(15)).unwrap());
    }
}
