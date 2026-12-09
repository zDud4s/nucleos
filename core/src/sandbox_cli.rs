//! `nucleos-core --install-sandbox [--pool-size N]`, `--uninstall-sandbox` and `--sandbox-gc`: the elevated
//! owner commands of the Windows sandbox (plan 2026-11-11, phase 3a-install).
//!
//! - `--install-sandbox` creates the group, the pool `nucleos-sbx-1..N` and the out-of-pool accounts through
//!   `sandbox::win::install` (every change is on the install list before it is made), then adds the file
//!   access entries through `sandbox::win::grants`. With `--rescan` it only adds the missing entries. With
//!   `--dry-run` (either form) it prints every planned entry and changes nothing.
//! - `--uninstall-sandbox` reverts that list and drops the unit bindings, whose accounts are gone.
//! - `--sandbox-gc` releases the account of every unit that no longer exists and reports the quarantined ones
//!   (a quarantined account is never released here: the owner clears it).
//!
//! All but a dry run need an elevated process, and install, rescan, uninstall and gc refuse, exit 3, while a
//! daemon answers on this environment's port - the same rule and probe as `--settings-reset` (`settings_cli`).
//! The two that edit `nucleos.db` (uninstall, gc) also refuse while another process holds the data directory's
//! instance lock. Off Windows every call answers "unsupported". Flag parsing is pure ([`invocation`]).
//! `--sandbox-probe` (phase 3a-probe, `sandbox::probe`) needs no elevation and runs beside a live daemon.
//! No command changes the effective `SandboxStatus`: it stays `NoBackend`.
#![cfg_attr(not(windows), allow(dead_code))]

use crate::daemon_client;
use crate::data_dir;
use crate::db::sandbox_units::{self, UnitBinding};
#[cfg(windows)]
use crate::instance_lock::InstanceLock;
#[cfg(windows)]
use crate::settings_cli::EXIT_FAILED;
#[cfg(windows)]
use crate::settings_cli::{EXIT_DAEMON_LIVE, PROBE_WAIT, daemon_answers_on, lock_exit_code};
use crate::settings_cli::{EXIT_NO_DATABASE, EXIT_OK, EXIT_USAGE};
use std::collections::HashSet;
use std::path::{Path, PathBuf};

pub const INSTALL_FLAG: &str = "--install-sandbox";
pub const UNINSTALL_FLAG: &str = "--uninstall-sandbox";
pub const GC_FLAG: &str = "--sandbox-gc";
pub const POOL_SIZE_FLAG: &str = "--pool-size";
pub const RESCAN_FLAG: &str = "--rescan";
pub const DRY_RUN_FLAG: &str = "--dry-run";
pub const PROBE_FLAG: &str = "--sandbox-probe";

/// `--sandbox-probe` found no install to probe.
pub const EXIT_NOT_INSTALLED: i32 = 7;

/// The process is not elevated.
pub const EXIT_NOT_ELEVATED: i32 = 5;
/// This platform has no sandbox accounts.
pub const EXIT_UNSUPPORTED: i32 = 6;

/// Largest pool `--pool-size` accepts.
pub const MAX_POOL_SIZE: usize = 64;

pub const USAGE: &str = "\
usage: nucleos-core --install-sandbox [--pool-size N]
       nucleos-core --install-sandbox --rescan
       nucleos-core --install-sandbox [--rescan] --dry-run
       nucleos-core --uninstall-sandbox
       nucleos-core --sandbox-gc
       nucleos-core --sandbox-probe

  --install-sandbox    create the 'NucleOS Sandbox' group, the pool nucleos-sbx-1..N (N: 1-64, default 16)
                       and the probe/queue/triage accounts; passwords go to the credential manager;
                       then add the file access entries
  --rescan             scan again and add the entries for new targets, printing each path that would
                       disarm the sandbox and how many objects were skipped
  --dry-run            print every access entry the install or rescan would plan, and change nothing
                       (no elevation needed). More than 64 planned entries is refused either way
  --uninstall-sandbox  revert everything the install list records and drop the unit bindings
  --sandbox-gc         release the account of every removed unit and report the quarantined ones
  --sandbox-probe      try, as the probe account, what a sandbox must not be able to do, and run the
                       daemon-side checks; one logon attempt, no elevation, a live daemon is expected

Windows only. Every command but a dry run and the probe needs an elevated shell, and refuses
while a daemon answers on this environment's port (NUCLEOS_PORT, else 8791); --uninstall-sandbox and
--sandbox-gc also while another process holds the database's instance lock (nucleos.lock).

exit codes: 0 done | 1 failed | 2 bad arguments | 3 a daemon is running | 4 no database | 5 not elevated | 6 unsupported platform | 7 sandbox not installed
--sandbox-probe: 0 every check ran and passed | 1 a check failed or did not run, or the probe could not run";

/// What the command line asked for.
#[derive(Debug, PartialEq, Eq)]
pub enum Invocation {
    /// None of the command flags is present: `main` goes on to its other flags.
    NotSandbox,
    /// A flag is present and the rest does not parse. `run` turns it into exit 2.
    Usage(String),
    Install {
        /// `None`: the default size.
        pool_size: Option<usize>,
    },
    /// `--install-sandbox --rescan`: only the file access entries, for new targets.
    Rescan,
    /// `--install-sandbox [--rescan] --dry-run`: print the planned entries, change nothing.
    DryRun {
        rescan: bool,
    },
    Uninstall,
    Gc,
    /// `--sandbox-probe`.
    Probe,
    /// `--sandbox-probe --child`: the half that runs as the probe account.
    ProbeChild,
}

/// One predicate for the guard in `cli.rs` and the parser, so they cannot be two lists.
pub fn is_sandbox_flag(arg: &str) -> bool {
    arg == INSTALL_FLAG || arg == UNINSTALL_FLAG || arg == GC_FLAG || arg == PROBE_FLAG
}

/// PURE: parse `std::env::args().collect()` (program name first). Strict like `settings_cli::invocation`: the
/// command flag comes first, a second command flag or a stray operand is a usage error.
pub fn invocation(args: &[String]) -> Invocation {
    let operands = args.get(1..).unwrap_or(&[]);
    let commands: Vec<usize> = operands
        .iter()
        .enumerate()
        .filter(|(_, arg)| is_sandbox_flag(arg))
        .map(|(at, _)| at)
        .collect();
    let Some(&at) = commands.first() else {
        return Invocation::NotSandbox;
    };
    if commands.len() > 1 {
        return Invocation::Usage(
            "give one of --install-sandbox, --uninstall-sandbox, --sandbox-gc and --sandbox-probe"
                .into(),
        );
    }
    if at > 0 {
        return Invocation::Usage(format!(
            "`{}` may not come before {}",
            operands[0], operands[at]
        ));
    }
    let rest = &operands[1..];
    match operands[0].as_str() {
        INSTALL_FLAG => match rest {
            [] => Invocation::Install { pool_size: None },
            [flag] if flag == RESCAN_FLAG => Invocation::Rescan,
            [flag] if flag == DRY_RUN_FLAG => Invocation::DryRun { rescan: false },
            [first, second] if first == RESCAN_FLAG && second == DRY_RUN_FLAG => {
                Invocation::DryRun { rescan: true }
            }
            [flag, size] if flag == POOL_SIZE_FLAG => parse_pool_size(size),
            [joined] if joined.starts_with("--pool-size=") => {
                parse_pool_size(&joined["--pool-size=".len()..])
            }
            _ => Invocation::Usage(
                "--install-sandbox takes only [--pool-size N], or [--rescan] [--dry-run]".into(),
            ),
        },
        UNINSTALL_FLAG if rest.is_empty() => Invocation::Uninstall,
        UNINSTALL_FLAG => Invocation::Usage("--uninstall-sandbox takes no argument".into()),
        PROBE_FLAG => match rest {
            [] => Invocation::Probe,
            [flag] if flag == crate::sandbox::probe::CHILD_FLAG => Invocation::ProbeChild,
            _ => Invocation::Usage("--sandbox-probe takes no argument".into()),
        },
        _ if rest.is_empty() => Invocation::Gc,
        _ => Invocation::Usage("--sandbox-gc takes no argument".into()),
    }
}

fn parse_pool_size(text: &str) -> Invocation {
    match text.parse::<usize>() {
        Ok(size) if (1..=MAX_POOL_SIZE).contains(&size) => Invocation::Install {
            pool_size: Some(size),
        },
        _ => Invocation::Usage(format!(
            "`{text}` is not a pool size; give a whole number from 1 to {MAX_POOL_SIZE}"
        )),
    }
}

/// What a call produced, for `dispatch` to print and exit with.
#[derive(Debug, PartialEq, Eq)]
pub struct Outcome {
    pub code: i32,
    pub stdout: String,
    pub stderr: String,
}

impl Outcome {
    fn done(stdout: String) -> Self {
        Self {
            code: EXIT_OK,
            stdout,
            stderr: String::new(),
        }
    }

    fn refused(code: i32, stderr: String) -> Self {
        Self {
            code,
            stdout: String::new(),
            stderr,
        }
    }
}

// ---- gc: pure planning, then the database edit ---------------------------------------------------------------

/// What `--sandbox-gc` will do with the bindings.
#[derive(Debug, PartialEq, Eq, Default)]
pub struct GcPlan {
    /// Bound accounts of units that no longer exist: released.
    pub release: Vec<UnitBinding>,
    /// Quarantined accounts (any unit): reported, never released.
    pub quarantined: Vec<UnitBinding>,
}

/// PURE: split `bindings` by `live` (the ids of units that still exist).
pub fn plan_gc(bindings: Vec<UnitBinding>, live: &HashSet<String>) -> GcPlan {
    let mut plan = GcPlan::default();
    for row in bindings {
        if row.state == sandbox_units::STATE_QUARANTINED {
            plan.quarantined.push(row);
        } else if !live.contains(&row.unit_id) {
            plan.release.push(row);
        }
    }
    plan
}

/// Where a unit lives: one directory per unit id under `<data dir>/sandbox/units`.
pub fn units_dir(data_dir: &Path) -> PathBuf {
    data_dir.join("sandbox").join("units")
}

/// The ids of the units that still exist, or `None` when [`units_dir`] is missing or unreadable: with no unit
/// list to compare against, gc releases nothing rather than every account.
pub fn live_units(data_dir: &Path) -> Option<HashSet<String>> {
    let entries = std::fs::read_dir(units_dir(data_dir)).ok()?;
    Some(
        entries
            .filter_map(Result::ok)
            .filter(|entry| entry.path().is_dir())
            .filter_map(|entry| entry.file_name().into_string().ok())
            .collect(),
    )
}

/// Applies the plan to the database and renders the report. `live` is `None` when the unit list is unknown.
async fn gc(
    pool: &sqlx::SqlitePool,
    live: Option<&HashSet<String>>,
) -> Result<String, sqlx::Error> {
    let bindings = sandbox_units::list(pool).await?;
    let mut out = String::new();
    let plan = match live {
        Some(live) => plan_gc(bindings, live),
        None => {
            out.push_str(
                "sandbox-gc: no unit folder found; nothing is released (the unit list is unknown)\n",
            );
            let mut plan = plan_gc(bindings, &HashSet::new());
            plan.release.clear();
            plan
        }
    };
    for row in &plan.release {
        sandbox_units::release(pool, &row.unit_id).await?;
        out.push_str(&format!(
            "sandbox-gc: released {} (unit {} is gone)\n",
            row.account, row.unit_id
        ));
    }
    for row in &plan.quarantined {
        out.push_str(&format!(
            "sandbox-gc: quarantined, not released: {} (unit {})\n",
            row.account, row.unit_id
        ));
    }
    out.push_str(&format!(
        "sandbox-gc: {} released, {} quarantined\n",
        plan.release.len(),
        plan.quarantined.len()
    ));
    Ok(out)
}

/// Drops every binding (the accounts they name were just removed). Returns how many.
async fn drop_bindings(pool: &sqlx::SqlitePool) -> Result<usize, sqlx::Error> {
    let mut dropped = 0;
    for row in sandbox_units::list(pool).await? {
        if sandbox_units::release(pool, &row.unit_id).await? {
            dropped += 1;
        }
    }
    Ok(dropped)
}

// ---- running a call ------------------------------------------------------------------------------------------

/// A fresh account password: random, and always holding an upper case letter, a lower case letter, a digit and a
/// symbol so the machine's complexity policy accepts it.
#[cfg(windows)]
fn new_password() -> String {
    use rand::RngExt;
    let body: String = rand::rng()
        .sample_iter(&rand::distr::Alphanumeric)
        .take(32)
        .map(char::from)
        .collect();
    format!("Nx{body}!9")
}

/// Whether this process holds an elevated token.
#[cfg(windows)]
fn is_elevated() -> bool {
    use windows_sys::Win32::Foundation::{CloseHandle, HANDLE};
    use windows_sys::Win32::Security::{
        GetTokenInformation, TOKEN_ELEVATION, TOKEN_QUERY, TokenElevation,
    };
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};
    unsafe {
        let mut token: HANDLE = std::ptr::null_mut();
        if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) == 0 {
            return false;
        }
        let mut elevation = TOKEN_ELEVATION { TokenIsElevated: 0 };
        let mut len = 0u32;
        let ok = GetTokenInformation(
            token,
            TokenElevation,
            &mut elevation as *mut _ as *mut _,
            size_of::<TOKEN_ELEVATION>() as u32,
            &mut len,
        );
        CloseHandle(token);
        ok != 0 && elevation.TokenIsElevated != 0
    }
}

#[cfg(not(windows))]
async fn run_platform(_: &Path, _: u16, _: Invocation) -> Outcome {
    Outcome::refused(
        EXIT_UNSUPPORTED,
        "sandbox: the OS sandbox accounts exist on Windows only; nothing to do on this platform\n"
            .into(),
    )
}

#[cfg(windows)]
async fn run_platform(data_dir: &Path, port: u16, call: Invocation) -> Outcome {
    if let Invocation::DryRun { rescan } = call {
        return dry_run(data_dir, rescan).await;
    }
    if call == Invocation::Probe {
        return probe(data_dir, port).await;
    }
    if !is_elevated() {
        return Outcome::refused(
            EXIT_NOT_ELEVATED,
            "sandbox: this command needs an elevated shell (run as administrator) and this one is not\n"
                .into(),
        );
    }
    // A running daemon adds entries of its own, from the scope it loaded.
    if matches!(call, Invocation::Install { .. } | Invocation::Rescan)
        && let Some(refusal) = refuse_live_daemon(port).await
    {
        return refusal;
    }
    match call {
        Invocation::Install { pool_size } => install(data_dir, pool_size).await,
        Invocation::Rescan => rescan(data_dir).await,
        Invocation::Uninstall => {
            with_database(data_dir, port, |pool| uninstall(data_dir, pool)).await
        }
        Invocation::Gc => {
            let live = live_units(data_dir);
            with_database(data_dir, port, |pool| async move {
                match gc(&pool, live.as_ref()).await {
                    Ok(report) => Outcome::done(report),
                    Err(error) => {
                        Outcome::refused(EXIT_FAILED, format!("sandbox-gc: database: {error}\n"))
                    }
                }
            })
            .await
        }
        Invocation::DryRun { .. } | Invocation::Probe => unreachable!("handled above"),
        Invocation::ProbeChild => unreachable!("handled by `dispatch`"),
        Invocation::Usage(_) | Invocation::NotSandbox => unreachable!("handled by `run`"),
    }
}

/// Runs the probe and the daemon-side checks. Changes nothing but the canaries it removes again.
#[cfg(windows)]
async fn probe(data_dir: &Path, port: u16) -> Outcome {
    use crate::sandbox::probe::{Outcome as Probed, run_installed};
    let dir = data_dir.to_path_buf();
    let done = tokio::task::spawn_blocking(move || run_installed(&dir, port))
        .await
        .unwrap_or_else(|error| Err(format!("task: {error}")));
    let (probe, daemon) = match done {
        Ok(Probed::Ran { probe, daemon }) => (probe, daemon),
        Ok(Probed::NotInstalled) => {
            return Outcome {
                code: EXIT_NOT_INSTALLED,
                stdout: "sandbox: not installed (run --install-sandbox first)\n".into(),
                stderr: String::new(),
            };
        }
        Err(error) => {
            return Outcome::refused(
                EXIT_FAILED,
                format!("sandbox: probe could not run: {error}\n"),
            );
        }
    };
    let mut stdout: String = probe.lines.iter().map(|line| format!("{line}\n")).collect();
    for finding in probe.findings.iter().chain(&daemon) {
        stdout.push_str(&format!("FAIL {}: {}\n", finding.place, finding.why));
    }
    let status = crate::sandbox::judge(&probe.findings, &daemon);
    match status.banner() {
        None => {
            stdout.push_str("sandbox: probe passed\n");
            Outcome::done(stdout)
        }
        Some(banner) => {
            stdout.push_str(&format!("{banner}\n"));
            Outcome {
                code: EXIT_FAILED,
                stdout,
                stderr: String::new(),
            }
        }
    }
}

/// The refusal (3) while a daemon answers on `port`.
#[cfg(windows)]
async fn refuse_live_daemon(port: u16) -> Option<Outcome> {
    daemon_answers_on(port, PROBE_WAIT).await.then(|| {
        Outcome::refused(
            EXIT_DAEMON_LIVE,
            format!(
                "sandbox: a daemon answers on 127.0.0.1:{port}; it would not see this change. \
                 Stop it first (Ctrl+C its terminal, or `Stop-Process -Id <pid>`) and run this again.\n"
            ),
        )
    })
}

/// The daemon-stopped rule, then the database: refuse (3) while a daemon answers, (4) without a database.
#[cfg(windows)]
async fn with_database<F, Fut>(data_dir: &Path, port: u16, work: F) -> Outcome
where
    F: FnOnce(sqlx::SqlitePool) -> Fut,
    Fut: std::future::Future<Output = Outcome>,
{
    if let Some(refusal) = refuse_live_daemon(port).await {
        return refusal;
    }
    let db_path = data_dir::db_path(data_dir);
    if !db_path.is_file() {
        return Outcome::refused(
            EXIT_NO_DATABASE,
            format!(
                "sandbox: no database at {} (NUCLEOS_DATA_DIR points elsewhere than the daemon you mean?)\n",
                db_path.display()
            ),
        );
    }
    // Held until the pool is closed. After the check above, so a mistyped path creates nothing.
    let _lock = match InstanceLock::try_acquire(data_dir) {
        Ok(lock) => lock,
        Err(error) => {
            return Outcome::refused(lock_exit_code(&error), format!("sandbox: {error}\n"));
        }
    };
    match crate::storage::open(&db_path).await {
        Ok(pool) => {
            let outcome = work(pool.clone()).await;
            pool.close().await;
            outcome
        }
        Err(error) => Outcome::refused(
            EXIT_FAILED,
            format!("sandbox: cannot open {}: {error}\n", db_path.display()),
        ),
    }
}

/// The roots of the registered projects; none when there is no database yet. Read-only, so it is
/// safe beside a running daemon.
#[cfg(windows)]
async fn project_roots(data_dir: &Path) -> Result<Vec<PathBuf>, sqlx::Error> {
    use sqlx::Connection;
    let db_path = data_dir::db_path(data_dir);
    if !db_path.is_file() {
        return Ok(Vec::new());
    }
    let options = sqlx::sqlite::SqliteConnectOptions::new()
        .filename(&db_path)
        .read_only(true);
    let mut db = sqlx::SqliteConnection::connect_with(&options).await?;
    let roots: Vec<String> = sqlx::query_scalar(
        "SELECT project_root FROM autopilot_state WHERE project_root IS NOT NULL",
    )
    .fetch_all(&mut db)
    .await?;
    db.close().await?;
    Ok(roots.into_iter().map(PathBuf::from).collect())
}

/// The entries wanted for the group with `sid`: write denials under `%ProgramData%` (never on the
/// data or units folder, or above them), secrets there and in the registered projects, and the
/// toolchain and project grants. Reads only. Blocking.
#[cfg(windows)]
fn build_plan(
    data_dir: &Path,
    sid: &str,
    roots: &[PathBuf],
) -> Result<crate::sandbox::win::grants::Plan, String> {
    use crate::sandbox::win::grants;
    let program_data = grants::program_data().map_err(|error| format!("scan: {error}"))?;
    let protected = [data_dir.to_path_buf(), units_dir(data_dir)];
    let targets = grants::discover(sid, &[program_data], roots, &protected)
        .map_err(|error| format!("scan: {error}"))?;
    Ok(grants::Plan {
        toolchain: grants::toolchain_paths(),
        projects: roots.iter().map(|r| grants::project_objects(r)).collect(),
        targets,
    })
}

/// The plan as it stands before anything is made: the group's SID when the group exists, else a
/// stand-in. Returns the plan and a note for the output.
#[cfg(windows)]
async fn preview(data_dir: &Path) -> Result<(crate::sandbox::win::grants::Plan, String), String> {
    use crate::sandbox::win::{
        grants,
        install::{self, SandboxOs},
    };
    let mut note = String::new();
    let roots = project_roots(data_dir).await.unwrap_or_else(|error| {
        note.push_str(&format!("sandbox: registered projects not read: {error}\n"));
        Vec::new()
    });
    let dir = data_dir.to_path_buf();
    tokio::task::spawn_blocking(move || {
        let sid = install::WindowsOs
            .group_sid(install::GROUP)
            .unwrap_or_else(|_| {
                note.push_str("sandbox: the group SID was not read (not installed yet?)\n");
                grants::UNINSTALLED_SID.to_owned()
            });
        build_plan(&dir, &sid, &roots).map(|plan| (plan, note))
    })
    .await
    .map_err(|error| format!("task: {error}"))?
}

/// Prints every planned entry and changes nothing. Fails above the ceiling, after the list.
#[cfg(windows)]
async fn dry_run(data_dir: &Path, rescan: bool) -> Outcome {
    use crate::sandbox::win::grants;
    let (plan, mut text) = match preview(data_dir).await {
        Ok(preview) => preview,
        Err(error) => {
            return Outcome::refused(EXIT_FAILED, format!("sandbox: dry run: {error}\n"));
        }
    };
    let lines = grants::planned(&plan);
    for line in &lines {
        text.push_str(line);
        text.push('\n');
    }
    let command = if rescan { "rescan" } else { "install" };
    text.push_str(&format!(
        "sandbox: {command} dry run: {} entries planned, skipped {}; nothing was changed\n",
        lines.len(),
        plan.targets.skipped
    ));
    match grants::check_ceiling(lines.len()) {
        Ok(()) => Outcome::done(text),
        Err(error) => Outcome {
            code: EXIT_FAILED,
            stdout: text,
            stderr: format!("{error}\n"),
        },
    }
}

/// Scans and adds the file access entries that are missing. `Ok` is the text to print:
/// each newly protected target (the paths that would disarm), what failed and the skipped count.
#[cfg(windows)]
async fn protect(data_dir: &Path) -> Result<String, String> {
    use crate::sandbox::win::{
        grants,
        install::{self, SandboxOs},
    };
    let mut text = String::new();
    let roots = project_roots(data_dir).await.unwrap_or_else(|error| {
        text.push_str(&format!(
            "sandbox: registered projects not read, none granted: {error}\n"
        ));
        Vec::new()
    });
    let dir = data_dir.to_path_buf();
    let done = tokio::task::spawn_blocking(move || -> Result<String, String> {
        let sid = install::WindowsOs
            .group_sid(install::GROUP)
            .map_err(|error| format!("read the group SID: {error:?}"))?;
        let plan = build_plan(&dir, &sid, &roots)?;
        let targets = &plan.targets;
        let skipped = targets.skipped;
        let found: HashSet<&PathBuf> = targets
            .secret_files
            .iter()
            .chain(&targets.secret_dirs)
            .chain(&targets.write_open)
            .collect();
        let report = grants::add_aces(&install::WindowsOs, &dir, &plan)
            .map_err(|error| error.to_string())?;
        let mut text = String::new();
        for path in report.added.iter().filter(|p| found.contains(p)) {
            text.push_str(&format!("would disarm, now denied: {}\n", path.display()));
        }
        for (path, error) in &report.failed {
            text.push_str(&format!("no entry on {}: {error}\n", path.display()));
        }
        text.push_str(&format!(
            "sandbox: {} entries added, {} failed, skipped {skipped}\n",
            report.added.len(),
            report.failed.len()
        ));
        Ok(text)
    })
    .await
    .map_err(|error| format!("task: {error}"))??;
    text.push_str(&done);
    Ok(text)
}

#[cfg(windows)]
async fn rescan(data_dir: &Path) -> Outcome {
    match protect(data_dir).await {
        Ok(text) => Outcome::done(text),
        Err(error) => Outcome::refused(EXIT_FAILED, format!("sandbox: rescan: {error}\n")),
    }
}

#[cfg(windows)]
async fn install(data_dir: &Path, pool_size: Option<usize>) -> Outcome {
    use crate::sandbox::win::{accounts::DEFAULT_POOL_SIZE, install};
    let size = pool_size.unwrap_or(DEFAULT_POOL_SIZE);
    // The ceiling is checked before any account is made.
    let checked = preview(data_dir).await.and_then(|(plan, _)| {
        use crate::sandbox::win::grants;
        grants::check_ceiling(grants::planned(&plan).len())
    });
    if let Err(error) = checked {
        return Outcome::refused(
            EXIT_FAILED,
            format!("sandbox: install not started: {error}\n"),
        );
    }
    let dir = data_dir.to_path_buf();
    let done = tokio::task::spawn_blocking(move || {
        install::install(
            &install::WindowsOs,
            &crate::secrets::OsCredentialStore,
            &dir,
            size,
            &mut new_password,
        )
    })
    .await;
    match done {
        Ok(Ok(())) => match protect(data_dir).await {
            Ok(text) => Outcome::done(format!(
                "sandbox: installed the group, {size} pool accounts and the probe/queue/triage accounts\n{text}"
            )),
            Err(error) => Outcome::refused(
                EXIT_FAILED,
                format!(
                    "sandbox: accounts installed, file access entries not added: {error}\n\
                     Run `--install-sandbox --rescan`, or `--uninstall-sandbox` to revert.\n"
                ),
            ),
        },
        Ok(Err(error)) => Outcome::refused(
            EXIT_FAILED,
            format!(
                "sandbox: install stopped: {error}\n\
                 What was made is on the install list; `--uninstall-sandbox` reverts it.\n"
            ),
        ),
        Err(error) => Outcome::refused(EXIT_FAILED, format!("sandbox: install task: {error}\n")),
    }
}

#[cfg(windows)]
async fn uninstall(data_dir: &Path, pool: sqlx::SqlitePool) -> Outcome {
    use crate::sandbox::win::install;
    let dir = data_dir.to_path_buf();
    let reverted = tokio::task::spawn_blocking(move || {
        install::uninstall(
            &install::WindowsOs,
            &crate::secrets::OsCredentialStore,
            &dir,
        )
    })
    .await;
    let failed = match reverted {
        Ok(Ok(failed)) => failed,
        Ok(Err(error)) => {
            return Outcome::refused(EXIT_FAILED, format!("sandbox: uninstall: {error}\n"));
        }
        Err(error) => {
            return Outcome::refused(EXIT_FAILED, format!("sandbox: uninstall task: {error}\n"));
        }
    };
    if !failed.is_empty() {
        let lines: String = failed.iter().map(|e| format!("  {e}\n")).collect();
        return Outcome::refused(
            EXIT_FAILED,
            format!(
                "sandbox: uninstall left {} step(s) on the install list; run it again after fixing:\n{lines}",
                failed.len()
            ),
        );
    }
    match drop_bindings(&pool).await {
        Ok(dropped) => Outcome::done(format!(
            "sandbox: uninstalled; {dropped} unit binding(s) dropped\n"
        )),
        Err(error) => Outcome::refused(
            EXIT_FAILED,
            format!("sandbox: uninstalled, but the unit bindings could not be dropped: {error}\n"),
        ),
    }
}

/// Run a parsed call against the data directory `data_dir`, refusing (3) when a daemon answers on `port`.
pub async fn run(data_dir: &Path, port: u16, call: Invocation) -> Outcome {
    match call {
        Invocation::Usage(reason) => {
            Outcome::refused(EXIT_USAGE, format!("sandbox: {reason}\n\n{USAGE}\n"))
        }
        Invocation::NotSandbox => {
            Outcome::refused(EXIT_USAGE, format!("sandbox: nothing to do\n\n{USAGE}\n"))
        }
        call => run_platform(data_dir, port, call).await,
    }
}

/// The `cli.rs` side. `None`: none of the flags is on the command line. `Some(code)`: the command ran (or was
/// refused), its output is printed and flushed, and the caller must exit with `code` - it never starts a daemon.
pub async fn dispatch(args: &[String]) -> Option<i32> {
    use std::io::Write;
    let call = match invocation(args) {
        Invocation::NotSandbox => return None,
        call => call,
    };
    // Before the data directory: the child runs as the probe account, which has none.
    #[cfg(windows)]
    if call == Invocation::ProbeChild {
        return Some(crate::sandbox::probe::child_main());
    }
    let outcome = match data_dir::data_dir() {
        Ok(dir) => run(&dir, daemon_client::port(), call).await,
        Err(reason) => Outcome::refused(EXIT_NO_DATABASE, format!("sandbox: {reason}\n")),
    };
    print!("{}", outcome.stdout);
    eprint!("{}", outcome.stderr);
    let _ = std::io::stdout().flush();
    let _ = std::io::stderr().flush();
    Some(outcome.code)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn argv(parts: &[&str]) -> Vec<String> {
        std::iter::once("nucleos-core")
            .chain(parts.iter().copied())
            .map(str::to_owned)
            .collect()
    }

    fn usage(parts: &[&str]) -> bool {
        matches!(invocation(&argv(parts)), Invocation::Usage(_))
    }

    fn row(unit: &str, account: &str, state: &str) -> UnitBinding {
        UnitBinding {
            unit_id: unit.into(),
            account: account.into(),
            state: state.into(),
            bound_at: "t".into(),
            updated_at: "t".into(),
        }
    }

    #[test]
    fn the_three_commands_parse() {
        assert_eq!(
            invocation(&argv(&["--install-sandbox"])),
            Invocation::Install { pool_size: None }
        );
        assert_eq!(
            invocation(&argv(&["--install-sandbox", "--pool-size", "4"])),
            Invocation::Install { pool_size: Some(4) }
        );
        assert_eq!(
            invocation(&argv(&["--install-sandbox", "--pool-size=64"])),
            Invocation::Install {
                pool_size: Some(64)
            }
        );
        assert_eq!(
            invocation(&argv(&["--install-sandbox", "--rescan"])),
            Invocation::Rescan
        );
        assert!(usage(&["--install-sandbox", "--rescan", "now"]));
        assert_eq!(
            invocation(&argv(&["--install-sandbox", "--dry-run"])),
            Invocation::DryRun { rescan: false }
        );
        assert_eq!(
            invocation(&argv(&["--install-sandbox", "--rescan", "--dry-run"])),
            Invocation::DryRun { rescan: true }
        );
        assert_eq!(
            invocation(&argv(&["--uninstall-sandbox"])),
            Invocation::Uninstall
        );
        assert_eq!(invocation(&argv(&["--sandbox-gc"])), Invocation::Gc);
        assert_eq!(invocation(&argv(&["--sandbox-probe"])), Invocation::Probe);
        assert_eq!(
            invocation(&argv(&["--sandbox-probe", "--child"])),
            Invocation::ProbeChild
        );
        assert!(usage(&["--sandbox-probe", "now"]));
    }

    #[test]
    fn other_command_lines_are_not_ours() {
        assert_eq!(invocation(&argv(&[])), Invocation::NotSandbox);
        assert_eq!(
            invocation(&argv(&["--print-token"])),
            Invocation::NotSandbox
        );
        assert_eq!(
            invocation(&argv(&["--settings-reset", "machine/verify"])),
            Invocation::NotSandbox
        );
    }

    #[test]
    fn bad_command_lines_are_usage_errors() {
        assert!(usage(&["--install-sandbox", "--pool-size"]), "no size");
        assert!(usage(&["--install-sandbox", "--pool-size", "0"]), "zero");
        assert!(
            usage(&["--install-sandbox", "--pool-size", "65"]),
            "too big"
        );
        assert!(usage(&["--install-sandbox", "--pool-size", "x"]), "text");
        assert!(usage(&["--install-sandbox", "--pool-size=-1"]), "negative");
        assert!(usage(&["--install-sandbox", "extra"]), "stray operand");
        assert!(
            usage(&["--install-sandbox", "--dry-run", "--rescan"]),
            "order"
        );
        assert!(usage(&["--uninstall-sandbox", "--dry-run"]));
        assert!(usage(&["--uninstall-sandbox", "--pool-size", "2"]));
        assert!(usage(&["--sandbox-gc", "now"]));
        assert!(
            usage(&["--install-sandbox", "--sandbox-gc"]),
            "two commands"
        );
        assert!(
            usage(&["--pool-size", "2", "--install-sandbox"]),
            "flag first"
        );
    }

    #[test]
    fn gc_releases_removed_bound_units_and_only_reports_quarantined_ones() {
        let live: HashSet<String> = ["u-live".to_owned()].into();
        let plan = plan_gc(
            vec![
                row("u-live", "nucleos-sbx-1", "bound"),
                row("u-gone", "nucleos-sbx-2", "bound"),
                row("u-gone-q", "nucleos-sbx-3", "quarantined"),
                row("u-live-q", "nucleos-sbx-4", "quarantined"),
            ],
            &live,
        );
        let ids = |rows: &[UnitBinding]| rows.iter().map(|r| r.unit_id.clone()).collect::<Vec<_>>();
        assert_eq!(ids(&plan.release), ["u-gone"]);
        assert_eq!(ids(&plan.quarantined), ["u-gone-q", "u-live-q"]);
    }

    #[tokio::test]
    async fn gc_edits_the_database_and_an_unknown_unit_list_releases_nothing() {
        let dir = tempfile::tempdir().expect("tempdir");
        let pool = crate::storage::open_for_test(&data_dir::db_path(dir.path()))
            .await
            .expect("open");
        sandbox_units::bind(&pool, "u-live", "nucleos-sbx-1")
            .await
            .unwrap();
        sandbox_units::bind(&pool, "u-gone", "nucleos-sbx-2")
            .await
            .unwrap();
        sandbox_units::bind(&pool, "u-q", "nucleos-sbx-3")
            .await
            .unwrap();
        sandbox_units::mark_quarantined(&pool, "u-q").await.unwrap();

        // No unit folder: nothing is released, the quarantined one is still reported.
        assert_eq!(live_units(dir.path()), None);
        let report = gc(&pool, None).await.unwrap();
        assert!(report.contains("nothing is released"), "{report}");
        assert!(report.contains("nucleos-sbx-3"), "{report}");
        assert_eq!(sandbox_units::list(&pool).await.unwrap().len(), 3);

        std::fs::create_dir_all(units_dir(dir.path()).join("u-live")).unwrap();
        let live = live_units(dir.path()).expect("units folder");
        let report = gc(&pool, Some(&live)).await.unwrap();
        assert!(report.contains("released nucleos-sbx-2"), "{report}");
        assert!(report.contains("1 released, 1 quarantined"), "{report}");
        let mut left: Vec<String> = sandbox_units::list(&pool)
            .await
            .unwrap()
            .into_iter()
            .map(|r| r.unit_id)
            .collect();
        left.sort();
        assert_eq!(left, ["u-live", "u-q"]);
        assert_eq!(drop_bindings(&pool).await.unwrap(), 2);
        pool.close().await;
    }

    #[tokio::test]
    async fn a_bad_command_line_exits_with_usage_and_never_reaches_the_machine() {
        let dir = tempfile::tempdir().expect("tempdir");
        let out = run(dir.path(), 1, Invocation::Usage("nope".into())).await;
        assert_eq!(out.code, EXIT_USAGE);
        assert!(out.stderr.contains("usage: nucleos-core --install-sandbox"));
    }

    #[cfg(not(windows))]
    #[tokio::test]
    async fn off_windows_every_command_says_unsupported() {
        let dir = tempfile::tempdir().expect("tempdir");
        for call in [
            Invocation::Install { pool_size: None },
            Invocation::Rescan,
            Invocation::DryRun { rescan: false },
            Invocation::Uninstall,
            Invocation::Gc,
            Invocation::Probe,
            Invocation::ProbeChild,
        ] {
            let out = run(dir.path(), 1, call).await;
            assert_eq!(out.code, EXIT_UNSUPPORTED);
            assert!(out.stderr.contains("Windows only"), "{}", out.stderr);
        }
    }
}
