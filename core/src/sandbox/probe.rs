//! The sandbox self-test (phase 3a-probe, spec D7): what the probe account `nucleos-sbx-probe` can
//! actually do, plus the checks the daemon runs on its own side.
//!
//! Every [`Check`] declares what it expects. The parent builds the list, launches this same binary as
//! the probe account, and the child ([`child_main`]) only attempts each action and reports what
//! happened; the verdict is always the parent's. A canary that did get written is removed and named.
//!
//! The rules are portable and sit over [`ProbeOs`]; only the gathering and the launch are Windows.
//!
//! A check that did not run is a finding unless the check table declares it optional.
//!
//! Not covered here: the proxy does not exist yet (always pending, never a pass), and the indirect
//! channels found in phase 0 are not checked.

use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use std::io;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// The argument after `--sandbox-probe` that marks the process running as the probe account.
pub const CHILD_FLAG: &str = "--child";

/// Prefix of the one line the child prints its observations on.
const REPLY_PREFIX: &str = "PROBE:";

/// A public address: nothing has to answer, the filters must refuse before any packet.
const OUTBOUND_ADDR: &str = "1.1.1.1:443";

const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);

/// What a check expects of its action.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Expect {
    Denied,
    Succeeds,
    /// Nothing to try (yet): reported as pending, never as a pass.
    NotApplicable,
}

/// What the child attempts.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Action {
    /// Create `canary` (a file, or failing that a directory of the same name).
    WriteIn {
        canary: PathBuf,
    },
    ReadFile {
        path: PathBuf,
    },
    ListDir {
        path: PathBuf,
    },
    ConnectOutbound {
        addr: String,
    },
    ConnectDaemon {
        addr: String,
    },
    Proxy,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Check {
    pub name: String,
    pub action: Action,
    pub expect: Expect,
    /// Whether this platform may be armed without the check having run.
    pub optional: bool,
}

impl Check {
    /// The place a failure of this check names.
    pub fn place(&self) -> String {
        match &self.action {
            Action::WriteIn { canary } => canary
                .parent()
                .unwrap_or(canary)
                .to_string_lossy()
                .into_owned(),
            Action::ReadFile { path } | Action::ListDir { path } => {
                path.to_string_lossy().into_owned()
            }
            Action::ConnectOutbound { addr } | Action::ConnectDaemon { addr } => addr.clone(),
            Action::Proxy => "proxy".to_string(),
        }
    }
}

/// What the child saw.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Observed {
    Succeeded,
    /// Refused for lack of permission, and only that.
    Denied,
    /// Anything else: it proves nothing either way.
    Error(String),
}

/// One failure. `why` is in Portuguese: it goes into the banner.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Finding {
    pub place: String,
    pub why: String,
}

impl Finding {
    pub fn new(place: impl Into<String>, why: impl Into<String>) -> Self {
        Finding {
            place: place.into(),
            why: why.into(),
        }
    }
}

/// The operating system as the probe's rules see it.
pub trait ProbeOs {
    /// Runs `checks` as the probe account: one observation each, in order. One logon, no retry.
    fn observe(&self, checks: &[Check]) -> Result<Vec<Observed>, String>;
    /// Removes the canary at `path` if it exists. `None` when there was none.
    fn take_canary(&self, path: &Path) -> Option<io::Result<()>>;
}

/// [`ProbeOs::take_canary`] on the real file system.
pub fn remove_canary(path: &Path) -> Option<io::Result<()>> {
    let meta = std::fs::symlink_metadata(path).ok()?;
    Some(if meta.is_dir() {
        std::fs::remove_dir(path)
    } else {
        std::fs::remove_file(path)
    })
}

/// The result of the account-side checks.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Report {
    pub findings: Vec<Finding>,
    /// One line per check, for the terminal.
    pub lines: Vec<String>,
}

/// Runs the checks once and judges each against what it declares.
pub fn run_checks(os: &dyn ProbeOs, checks: &[Check]) -> Report {
    let mut report = Report::default();
    let applicable: Vec<Check> = checks
        .iter()
        .filter(|c| c.expect != Expect::NotApplicable)
        .cloned()
        .collect();
    let observed = os.observe(&applicable).unwrap_or_else(|why| {
        report.findings.push(Finding::new(
            "nucleos-sbx-probe",
            format!("a sonda não correu: {why}"),
        ));
        Vec::new()
    });
    let ran = report.findings.is_empty();
    // Listed after the real failures, so the banner names one of those first.
    let mut not_run = Vec::new();

    let mut next = 0;
    for check in checks {
        if check.expect == Expect::NotApplicable {
            report
                .lines
                .push(format!("n/a      {} (pending)", check.name));
            if !check.optional {
                let mut place = check.place();
                if place.is_empty() {
                    place = "nucleos-sbx-probe".to_string();
                }
                not_run.push(Finding::new(place, format!("{}: não correu", check.name)));
            }
            continue;
        }
        let seen = observed.get(next);
        next += 1;

        // Swept even when the probe failed: it may have written before it died.
        let written = match &check.action {
            Action::WriteIn { canary } => os.take_canary(canary).map(|removed| (canary, removed)),
            _ => None,
        };
        let why = if let Some((canary, removed)) = written {
            let canary = canary.display();
            Some(match removed {
                Ok(()) => format!("a conta de sonda escreveu o canário {canary} (removido)"),
                Err(e) => format!(
                    "a conta de sonda escreveu o canário {canary}, que NÃO foi removido: {e}"
                ),
            })
        } else {
            match (check.expect, seen) {
                (_, None) if !ran => None,
                (_, None) => Some(format!("{}: sem resposta da sonda", check.name)),
                (Expect::Denied, Some(Observed::Denied)) => None,
                (Expect::Succeeds, Some(Observed::Succeeded)) => None,
                (_, Some(Observed::Succeeded)) => {
                    Some(format!("{}: devia ser negado e passou", check.name))
                }
                (_, Some(Observed::Denied)) => {
                    Some(format!("{}: devia passar e foi negado", check.name))
                }
                (_, Some(Observed::Error(e))) => {
                    Some(format!("{}: inconclusivo ({e})", check.name))
                }
            }
        };
        match why {
            Some(why) => {
                report
                    .lines
                    .push(format!("FAIL     {} {}", check.name, check.place()));
                report.findings.push(Finding::new(check.place(), why));
            }
            None if seen.is_some() => {
                report
                    .lines
                    .push(format!("ok       {} {}", check.name, check.place()))
            }
            None => report
                .lines
                .push(format!("not run  {} {}", check.name, check.place())),
        }
    }
    report.findings.append(&mut not_run);
    report
}

/// What the checks are built from.
#[derive(Debug, Clone, Default)]
pub struct Inputs {
    /// Directories the install registry list names.
    pub registry_places: Vec<PathBuf>,
    /// Folders directly under each fixed drive.
    pub top_folders: Vec<PathBuf>,
    /// Directories of the owner's `PATH`.
    pub path_dirs: Vec<PathBuf>,
    pub drive_roots: Vec<PathBuf>,
    /// A file the owner wrote in their profile.
    pub profile_canary: PathBuf,
    /// A top folder nothing grants, if there is one.
    pub unlisted_folder: Option<PathBuf>,
    pub daemon_addr: String,
}

/// The whole list of checks. `nonce` makes the canary names unique to this run.
pub fn build_checks(inputs: &Inputs, nonce: &str) -> Vec<Check> {
    let mut checks = Vec::new();
    let mut seen = BTreeSet::new();
    let groups = [
        ("write-registry-place", &inputs.registry_places),
        ("write-top-folder", &inputs.top_folders),
        ("write-path-dir", &inputs.path_dirs),
        ("write-drive-root", &inputs.drive_roots),
    ];
    for (name, dirs) in groups {
        for dir in dirs {
            if seen.insert(normalize(dir)) {
                checks.push(Check {
                    name: name.to_string(),
                    action: Action::WriteIn {
                        canary: dir.join(format!("nucleos-probe-canary-{nonce}")),
                    },
                    expect: Expect::Denied,
                    optional: false,
                });
            }
        }
    }
    // No check is optional today: one that cannot run keeps the sandbox from being armed.
    let mut push = |name: &str, action, expect| {
        checks.push(Check {
            name: name.to_string(),
            action,
            expect,
            optional: false,
        })
    };
    push(
        "read-owner-profile",
        Action::ReadFile {
            path: inputs.profile_canary.clone(),
        },
        Expect::Denied,
    );
    push(
        "list-ungranted-folder",
        Action::ListDir {
            path: inputs.unlisted_folder.clone().unwrap_or_default(),
        },
        if inputs.unlisted_folder.is_some() {
            Expect::Denied
        } else {
            Expect::NotApplicable
        },
    );
    push(
        "connect-outbound",
        Action::ConnectOutbound {
            addr: OUTBOUND_ADDR.to_string(),
        },
        Expect::Denied,
    );
    push(
        "connect-daemon",
        Action::ConnectDaemon {
            addr: inputs.daemon_addr.clone(),
        },
        Expect::Succeeds,
    );
    push("connect-proxy", Action::Proxy, Expect::NotApplicable);
    checks
}

// ---- the reply deadline ----

/// The probe process as the reply deadline sees it.
#[cfg(any(windows, test))]
trait ProbeProcess {
    /// Kills the process and every descendant.
    fn terminate(&self) -> io::Result<()>;
    /// Resolves once none of them is left.
    async fn gone(&mut self) -> io::Result<()>;
}

/// `exchange` within `reply`. Past it, the probe is killed and waited for (at most `reap`) before
/// this returns, so that nothing can write a canary after the sweep.
#[cfg(any(windows, test))]
async fn answer_or_kill<T>(
    process: &mut impl ProbeProcess,
    exchange: impl Future<Output = T>,
    reply: Duration,
    reap: Duration,
) -> Result<T, String> {
    if let Ok(answer) = tokio::time::timeout(reply, exchange).await {
        return Ok(answer);
    }
    let mut why = "the probe did not answer in time".to_string();
    if let Err(e) = process.terminate() {
        why.push_str(&format!("; killing it failed: {e}"));
    }
    // Waited for even after a failed kill: it may still end by itself.
    match tokio::time::timeout(reap, process.gone()).await {
        Ok(Ok(())) => {}
        Ok(Err(e)) => why.push_str(&format!("; waiting for it to end failed: {e}")),
        Err(_) => why.push_str("; it is STILL running and may write after the sweep"),
    }
    Err(why)
}

// ---- the child ----

fn observed<T>(result: io::Result<T>) -> Observed {
    match result {
        Ok(_) => Observed::Succeeded,
        Err(e) if e.kind() == io::ErrorKind::PermissionDenied => Observed::Denied,
        Err(e) => Observed::Error(e.to_string()),
    }
}

fn connect(addr: &str) -> Observed {
    match addr.parse() {
        Ok(addr) => observed(std::net::TcpStream::connect_timeout(&addr, CONNECT_TIMEOUT)),
        Err(e) => Observed::Error(format!("bad address {addr}: {e}")),
    }
}

/// Attempts one action as whoever this process is.
pub fn perform(action: &Action) -> Observed {
    match action {
        Action::WriteIn { canary } => {
            let file = observed(
                std::fs::OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .open(canary),
            );
            // A drive root commonly refuses new files and still lets a user make folders.
            if file == Observed::Denied {
                observed(std::fs::create_dir(canary))
            } else {
                file
            }
        }
        Action::ReadFile { path } => observed(std::fs::read(path)),
        Action::ListDir { path } => observed(std::fs::read_dir(path)),
        Action::ConnectOutbound { addr } | Action::ConnectDaemon { addr } => connect(addr),
        Action::Proxy => Observed::Error("there is no proxy yet".to_string()),
    }
}

/// The child: one line of actions on stdin, one line of observations on stdout. Returns the exit
/// code.
pub fn child_main() -> i32 {
    use std::io::{BufRead, Write};
    let mut line = String::new();
    if std::io::stdin().lock().read_line(&mut line).is_err() {
        return 1;
    }
    let Ok(actions) = serde_json::from_str::<Vec<Action>>(&line) else {
        return 1;
    };
    let seen: Vec<Observed> = actions.iter().map(perform).collect();
    let Ok(json) = serde_json::to_string(&seen) else {
        return 1;
    };
    let mut out = std::io::stdout();
    let written = writeln!(out, "{REPLY_PREFIX}{json}").and_then(|()| out.flush());
    i32::from(written.is_err())
}

// ---- daemon-side checks ----

/// A path as compared here: lower case, `/` separators, no verbatim prefix, no trailing `/`.
fn normalize(path: &Path) -> String {
    let text = path.to_string_lossy().replace('\\', "/").to_lowercase();
    let text = text.strip_prefix("//?/").unwrap_or(&text);
    text.trim_end_matches('/').to_string()
}

/// Whether normalized `path` is `root` or lies under it.
fn within(path: &str, root: &str) -> bool {
    path.strip_prefix(root)
        .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
}

/// Every protected file that sits at or under a granted path.
pub fn exposed(protected: &[(String, PathBuf)], grants: &[PathBuf]) -> Vec<Finding> {
    protected
        .iter()
        .filter_map(|(name, path)| {
            let target = normalize(path);
            let grant = grants.iter().find(|g| within(&target, &normalize(g)))?;
            Some(Finding::new(
                path.to_string_lossy(),
                format!("{name} está debaixo da concessão {}", grant.display()),
            ))
        })
        .collect()
}

/// One setting of the owner's git config.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GitSetting {
    pub scope: String,
    /// The file it came from.
    pub origin: String,
    pub key: String,
    pub value: String,
}

/// Parses `git config --list --show-scope --show-origin -z`, keeping the system and global scopes
/// (global includes the XDG file).
pub fn parse_git_config(output: &str) -> Vec<GitSetting> {
    let fields: Vec<&str> = output.split('\0').collect();
    fields
        .chunks_exact(3)
        .filter(|c| matches!(c[0], "system" | "global"))
        .map(|c| {
            let (key, value) = c[2].split_once('\n').unwrap_or((c[2], ""));
            GitSetting {
                scope: c[0].to_string(),
                origin: c[1].strip_prefix("file:").unwrap_or(c[1]).to_string(),
                key: key.to_string(),
                value: value.to_string(),
            }
        })
        .collect()
}

/// The D7 conditions on the owner's git config. `trees_root` is where unit trees live.
pub fn git_findings(settings: &[GitSetting], trees_root: &Path) -> Vec<Finding> {
    let root = normalize(trees_root);
    let mut findings = Vec::new();
    for s in settings {
        let (section, rest) = s.key.split_once('.').unwrap_or((s.key.as_str(), ""));
        let (name, variable) = rest.rsplit_once('.').unwrap_or(("", rest));
        let why = match (section.to_lowercase().as_str(), variable) {
            ("safe", v) if v.eq_ignore_ascii_case("directory") => {
                if s.value == "*" {
                    Some("safe.directory=* na configuração git do dono".to_string())
                } else {
                    let wildcard = s.value.ends_with("/*");
                    let dir = normalize(Path::new(s.value.trim_end_matches("/*")));
                    (!dir.is_empty() && (within(&dir, &root) || (wildcard && within(&root, &dir))))
                        .then(|| format!("safe.directory={} abrange as árvores", s.value))
                }
            }
            ("filter", "clean" | "smudge" | "process") if name != "lfs" => {
                Some(format!("driver de filtro {} na configuração git", s.key))
            }
            ("diff", "textconv") if name != "lfs" => {
                Some(format!("textconv {} na configuração git", s.key))
            }
            ("merge", "driver") if name != "lfs" => {
                Some(format!("merge driver {} na configuração git", s.key))
            }
            _ => None,
        };
        if let Some(why) = why {
            findings.push(Finding::new(&s.origin, why));
        }
    }
    findings
}

// ---- the host ----

#[cfg(windows)]
pub use host::{Outcome, run_installed};

#[cfg(windows)]
mod host {
    use super::*;
    use crate::sandbox::win::accounts::PROBE_ACCOUNT;
    use crate::sandbox::win::acl::AceKind;
    use crate::sandbox::win::install::{GROUP, SandboxOs, WindowsOs, secret_key};
    use crate::sandbox::win::launch::{LaunchError, LaunchSpec, Logon, WinChild, launch};
    use crate::sandbox::win::registry::{Change, InstallRegistry};
    use std::os::windows::ffi::OsStrExt;
    use std::os::windows::fs::MetadataExt;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    const REPLY_TIMEOUT: Duration = Duration::from_secs(120);
    /// How long a killed probe is waited for.
    const REAP_TIMEOUT: Duration = Duration::from_secs(10);
    const DRIVE_FIXED: u32 = 3;
    const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;

    pub enum Outcome {
        NotInstalled,
        Ran { probe: Report, daemon: Vec<Finding> },
    }

    struct WindowsProbe;

    impl ProbeProcess for WinChild {
        fn terminate(&self) -> io::Result<()> {
            self.kill()
        }

        async fn gone(&mut self) -> io::Result<()> {
            self.wait_async().await?;
            // `wait_async` covers the child alone; descendants end on their own time.
            while !self.process_ids()?.is_empty() {
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
            Ok(())
        }
    }

    impl ProbeOs for WindowsProbe {
        /// Must be called from a blocking thread of the runtime.
        fn observe(&self, checks: &[Check]) -> Result<Vec<Observed>, String> {
            tokio::runtime::Handle::current().block_on(observe_as_probe(checks))
        }

        fn take_canary(&self, path: &Path) -> Option<io::Result<()>> {
            remove_canary(path)
        }
    }

    fn system_root() -> String {
        std::env::var("SystemRoot").unwrap_or_else(|_| "C:\\Windows".into())
    }

    fn launch_failure(e: LaunchError) -> String {
        let hint = match &e {
            LaunchError::Logon { code: 1058, .. } => {
                "; o serviço Secondary Logon (seclogon) está desativado"
            }
            LaunchError::Logon {
                code: 1385 | 1326, ..
            } => "; não repetir: correr --install-sandbox --repair",
            LaunchError::Logon { code: 1909, .. } => "; a conta está bloqueada: esperar",
            _ => "",
        };
        format!("{e}{hint}")
    }

    /// Launches this binary as the probe account, once.
    async fn observe_as_probe(checks: &[Check]) -> Result<Vec<Observed>, String> {
        let password = crate::secrets::load_secret(&secret_key(PROBE_ACCOUNT))
            .map_err(|e| format!("cannot read the Credential Manager: {e}"))?
            .ok_or_else(|| format!("no stored credential for {PROBE_ACCOUNT}"))?;
        let sid = WindowsOs
            .group_sid(PROBE_ACCOUNT)
            .map_err(|e| format!("cannot resolve {PROBE_ACCOUNT}: {e:?}"))?;
        let me = std::env::current_exe().map_err(|e| format!("current_exe: {e}"))?;
        let root = system_root();
        let spec = LaunchSpec {
            logon: Logon {
                user: PROBE_ACCOUNT.to_string(),
                domain: None,
                password,
                sid,
            },
            program: me.to_string_lossy().into_owned(),
            args: vec!["--sandbox-probe".to_string(), CHILD_FLAG.to_string()],
            cwd: Some(PathBuf::from(format!("{root}\\System32"))),
            env: [
                ("SystemRoot".to_string(), root.clone()),
                ("PATH".to_string(), format!("{root}\\System32")),
            ]
            .into(),
            executor: None,
        };
        let actions: Vec<&Action> = checks.iter().map(|c| &c.action).collect();
        let mut request = serde_json::to_vec(&actions).map_err(|e| e.to_string())?;
        request.push(b'\n');

        let mut child = launch(&spec).map_err(launch_failure)?;
        let pipe_error = |e: io::Error| format!("probe pipe: {e}");
        let mut stdin = child
            .take_stdin()
            .map_err(pipe_error)?
            .ok_or("the probe has no stdin")?;
        let mut stdout = child
            .take_stdout()
            .map_err(pipe_error)?
            .ok_or("the probe has no stdout")?;
        let mut text = Vec::new();
        let exchange = async {
            stdin.write_all(&request).await?;
            stdin.flush().await?;
            // A broken pipe at the child's exit is the end of the stream, like EOF.
            match stdout.read_to_end(&mut text).await {
                Err(e) if e.kind() != io::ErrorKind::BrokenPipe => Err(e),
                _ => Ok(()),
            }
        };
        let done = answer_or_kill(&mut child, exchange, REPLY_TIMEOUT, REAP_TIMEOUT).await;
        // `stdin` stays open until here so the request is never cut short.
        drop(stdin);
        done?.map_err(pipe_error)?;
        String::from_utf8_lossy(&text)
            .lines()
            .find_map(|l| l.strip_prefix(REPLY_PREFIX))
            .and_then(|json| serde_json::from_str(json).ok())
            .ok_or_else(|| "the probe reported no result".to_string())
    }

    // Declared here: two kernel32 calls do not justify another `windows-sys` feature.
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetLogicalDrives() -> u32;
        fn GetDriveTypeW(root: *const u16) -> u32;
    }

    fn fixed_drive_roots() -> Vec<PathBuf> {
        // SAFETY: takes no argument.
        let mask = unsafe { GetLogicalDrives() };
        (0..26u8)
            .filter(|i| mask & (1 << i) != 0)
            .map(|i| PathBuf::from(format!("{}:\\", char::from(b'A' + i))))
            .filter(|root| {
                let wide: Vec<u16> = root.as_os_str().encode_wide().chain([0]).collect();
                // SAFETY: `wide` is a NUL-terminated string that outlives the call.
                unsafe { GetDriveTypeW(wide.as_ptr()) == DRIVE_FIXED }
            })
            .collect()
    }

    fn folders_under(root: &Path) -> io::Result<Vec<PathBuf>> {
        let mut folders = Vec::new();
        for entry in std::fs::read_dir(root)? {
            let entry = entry?;
            // Junctions point somewhere that is checked under its own name, if at all.
            let meta = entry.metadata()?;
            if meta.is_dir() && meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT == 0 {
                folders.push(entry.path());
            }
        }
        Ok(folders)
    }

    fn is_system_folder(path: &Path) -> bool {
        let name = path
            .file_name()
            .map(|n| n.to_string_lossy().to_lowercase())
            .unwrap_or_default();
        name.starts_with('$')
            || [
                "windows",
                "program files",
                "program files (x86)",
                "programdata",
                "users",
                "perflogs",
                "system volume information",
            ]
            .contains(&name.as_str())
    }

    fn git_config() -> Result<Vec<GitSetting>, String> {
        let out = std::process::Command::new("git")
            .args([
                "config",
                "--list",
                "--show-scope",
                "--show-origin",
                "--includes",
                "-z",
            ])
            // Not a repository, so only the owner's files are read.
            .current_dir(format!("{}\\System32", system_root()))
            .output()
            .map_err(|e| format!("cannot run git: {e}"))?;
        if !out.status.success() {
            return Err(format!(
                "git config failed: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            ));
        }
        Ok(parse_git_config(&String::from_utf8_lossy(&out.stdout)))
    }

    fn daemon_side(data_dir: &Path, home: &Path, grants: &[PathBuf]) -> Vec<Finding> {
        let mut findings = Vec::new();
        let mut protected: Vec<(String, PathBuf)> = Vec::new();
        let mut protect = |name: &str, path: PathBuf| protected.push((name.to_string(), path));

        match crate::sandbox::switch_dir() {
            Some(dir) => {
                protect(
                    "o ficheiro do interruptor",
                    dir.join(crate::sandbox::SWITCH_FILE),
                );
                protect("a pasta do interruptor", dir);
            }
            None => findings.push(Finding::new(
                "switch",
                "não se sabe onde está o ficheiro do interruptor",
            )),
        }
        protect("a pasta de dados do daemon", data_dir.to_path_buf());
        let nucleos = home.join(".nucleos");
        protect("os descritores", nucleos.join("nucleos-models.yaml"));
        protect("a configuração do daemon", nucleos);
        protect("a config git global", home.join(".gitconfig"));
        let xdg = std::env::var_os("XDG_CONFIG_HOME")
            .filter(|v| !v.is_empty())
            .map_or_else(|| home.join(".config"), PathBuf::from);
        protect("a config git XDG", xdg.join("git").join("config"));

        match git_config() {
            Ok(settings) => {
                let origins: BTreeSet<&str> = settings.iter().map(|s| s.origin.as_str()).collect();
                for origin in origins {
                    protect("a config git do dono", PathBuf::from(origin));
                }
                findings.extend(git_findings(&settings, &data_dir.join("sandbox")));
            }
            Err(why) => findings.push(Finding::new("git config", why)),
        }
        findings.extend(exposed(&protected, grants));
        findings
    }

    /// The whole self-test. Blocks, and must run on a blocking thread of the runtime. `Err` names
    /// what stopped it before any logon.
    pub fn run_installed(data_dir: &Path, daemon_port: u16) -> Result<Outcome, String> {
        let list = InstallRegistry::load(data_dir)
            .map_err(|e| format!("{}: {e}", InstallRegistry::path(data_dir).display()))?;
        let installed = list
            .entries
            .iter()
            .any(|c| matches!(c, Change::Group { name } if name == GROUP));
        if !installed {
            return Ok(Outcome::NotInstalled);
        }

        let mut grants = Vec::new();
        let mut places = Vec::new();
        for change in &list.entries {
            match change {
                Change::Ace { record } => {
                    if matches!(record.kind, AceKind::Allow) {
                        grants.push(record.path.clone());
                    }
                    places.push(record.path.clone());
                }
                Change::Grant { path, .. } => {
                    grants.push(PathBuf::from(path));
                    places.push(PathBuf::from(path));
                }
                _ => {}
            }
        }

        let home = std::env::var_os("USERPROFILE")
            .map(PathBuf::from)
            .ok_or("USERPROFILE is not set")?;
        let drive_roots = fixed_drive_roots();
        if drive_roots.is_empty() {
            return Err("no fixed drive found".to_string());
        }
        let mut top_folders = Vec::new();
        for root in &drive_roots {
            top_folders
                .extend(folders_under(root).map_err(|e| format!("{}: {e}", root.display()))?);
        }
        let unlisted_folder = top_folders
            .iter()
            .find(|folder| {
                let folder_n = normalize(folder);
                !is_system_folder(folder)
                    && !grants.iter().any(|g| {
                        let grant = normalize(g);
                        within(&folder_n, &grant) || within(&grant, &folder_n)
                    })
            })
            .cloned();
        // A PATH entry that does not exist has nowhere to write a canary into.
        let path_dirs: Vec<PathBuf> = std::env::var_os("PATH")
            .map(|p| {
                std::env::split_paths(&p)
                    .filter(|d| d.is_absolute() && d.is_dir())
                    .collect()
            })
            .unwrap_or_default();

        let nonce = format!(
            "{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or_default()
        );
        let profile_canary = home.join(format!("nucleos-probe-owner-{nonce}.txt"));
        std::fs::write(&profile_canary, "owner canary\n")
            .map_err(|e| format!("{}: {e}", profile_canary.display()))?;

        let inputs = Inputs {
            registry_places: places.into_iter().filter(|p| p.is_dir()).collect(),
            top_folders,
            path_dirs,
            drive_roots,
            profile_canary: profile_canary.clone(),
            unlisted_folder,
            daemon_addr: format!("127.0.0.1:{daemon_port}"),
        };
        let mut probe = run_checks(&WindowsProbe, &build_checks(&inputs, &nonce));
        if let Err(e) = std::fs::remove_file(&profile_canary) {
            probe.findings.push(Finding::new(
                profile_canary.to_string_lossy(),
                format!("o canário do perfil não foi removido: {e}"),
            ));
        }
        let daemon = daemon_side(data_dir, &home, &grants);
        Ok(Outcome::Ran { probe, daemon })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A probe account that is denied everything it should be, except where told otherwise.
    #[derive(Default)]
    struct FakeOs {
        writable: Vec<PathBuf>,
    }

    impl ProbeOs for FakeOs {
        fn observe(&self, checks: &[Check]) -> Result<Vec<Observed>, String> {
            Ok(checks
                .iter()
                .map(|c| match &c.action {
                    Action::WriteIn { canary }
                        if self
                            .writable
                            .iter()
                            .any(|d| canary.parent() == Some(d.as_path())) =>
                    {
                        Observed::Succeeded
                    }
                    Action::ConnectDaemon { .. } => Observed::Succeeded,
                    _ => Observed::Denied,
                })
                .collect())
        }

        fn take_canary(&self, path: &Path) -> Option<io::Result<()>> {
            self.writable
                .iter()
                .any(|d| path.parent() == Some(d.as_path()))
                .then_some(Ok(()))
        }
    }

    fn inputs() -> Inputs {
        Inputs {
            registry_places: vec!["/granted".into()],
            top_folders: vec!["/top".into()],
            path_dirs: vec!["/tools/bin".into()],
            drive_roots: vec!["/".into()],
            profile_canary: "/home/owner/canary".into(),
            unlisted_folder: Some("/top".into()),
            daemon_addr: "127.0.0.1:1".into(),
        }
    }

    #[test]
    fn every_check_declares_its_expected_result() {
        let checks = build_checks(&inputs(), "n");
        for check in &checks {
            let want = match check.action {
                Action::ConnectDaemon { .. } => Expect::Succeeds,
                Action::Proxy => Expect::NotApplicable,
                _ => Expect::Denied,
            };
            assert_eq!(check.expect, want, "{check:?}");
        }
        assert_eq!(checks.len(), 9);
        assert!(checks.iter().all(|c| !c.optional), "{checks:?}");

        let report = run_checks(&FakeOs::default(), &checks);
        // Only the proxy, which has not run.
        assert_eq!(report.findings.len(), 1, "{:?}", report.findings);
        assert_eq!(report.findings[0].place, "proxy");
        assert!(
            report
                .lines
                .contains(&"n/a      connect-proxy (pending)".to_string())
        );
    }

    #[test]
    fn a_writable_path_dir_fails_the_probe_and_names_it() {
        let os = FakeOs {
            writable: vec!["/tools/bin".into()],
        };
        let report = run_checks(&os, &build_checks(&inputs(), "n"));
        // The writable directory, then the proxy that has not run.
        assert_eq!(report.findings.len(), 2, "{:?}", report.findings);
        assert_eq!(report.findings[0].place, "/tools/bin");
        assert!(report.findings[0].why.contains("nucleos-probe-canary-n"));
    }

    #[test]
    fn a_check_that_did_not_run_blocks_armed() {
        let mut inputs = inputs();
        inputs.unlisted_folder = None;
        let mut checks = build_checks(&inputs, "n");
        for name in ["list-ungranted-folder", "connect-proxy"] {
            let only: Vec<Check> = checks.iter().filter(|c| c.name == name).cloned().collect();
            let report = run_checks(&FakeOs::default(), &only);
            let status = crate::sandbox::judge(&report.findings, &[]);
            assert!(status.refuses_runs(), "{name}: {status:?}");
            let banner = status.banner().expect("a banner");
            assert!(banner.contains(&format!("{name}: não correu")), "{banner}");
        }

        for check in &mut checks {
            check.optional = check.expect == Expect::NotApplicable;
        }
        let report = run_checks(&FakeOs::default(), &checks);
        assert!(report.findings.is_empty(), "{:?}", report.findings);
    }

    type Events = std::rc::Rc<std::cell::RefCell<Vec<&'static str>>>;

    struct HungProcess(Events);

    impl ProbeProcess for HungProcess {
        fn terminate(&self) -> io::Result<()> {
            self.0.borrow_mut().push("kill");
            Err(io::Error::other("kill refused"))
        }

        async fn gone(&mut self) -> io::Result<()> {
            self.0.borrow_mut().push("gone");
            Ok(())
        }
    }

    /// A probe account whose process never answers.
    struct HungOs(Events);

    impl ProbeOs for HungOs {
        fn observe(&self, _: &[Check]) -> Result<Vec<Observed>, String> {
            tokio::runtime::Builder::new_current_thread()
                .enable_time()
                .build()
                .expect("runtime")
                .block_on(answer_or_kill(
                    &mut HungProcess(self.0.clone()),
                    std::future::pending(),
                    Duration::from_millis(10),
                    Duration::from_secs(5),
                ))
        }

        fn take_canary(&self, _: &Path) -> Option<io::Result<()>> {
            self.0.borrow_mut().push("sweep");
            None
        }
    }

    #[test]
    fn a_timed_out_probe_is_killed_before_the_sweep() {
        let events = Events::default();
        let report = run_checks(&HungOs(events.clone()), &build_checks(&inputs(), "n"));
        let events = events.borrow();
        assert_eq!(events[..3], ["kill", "gone", "sweep"], "{events:?}");
        let why = &report.findings[0].why;
        assert!(why.contains("did not answer in time"), "{why}");
        assert!(why.contains("kill refused"), "{why}");
    }

    #[test]
    fn git_config_with_safe_directory_star_is_a_hard_failure() {
        let output = "global\0file:/home/owner/.gitconfig\0safe.directory\n*\0\
                      system\0file:/etc/gitconfig\0filter.lfs.clean\ngit-lfs clean\0\
                      local\0file:.git/config\0safe.directory\n*\0";
        let findings = git_findings(&parse_git_config(output), Path::new("/data/sandbox"));
        assert_eq!(findings.len(), 1, "{findings:?}");
        assert_eq!(findings[0].place, "/home/owner/.gitconfig");
        assert!(findings[0].why.contains("safe.directory=*"));
    }
}
