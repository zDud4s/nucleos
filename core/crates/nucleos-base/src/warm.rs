//! Per-worktree warm state for verification units.
//!
//! Layout: `<root>/warm/<project>/<wt-id>/<dir>` per worktree and
//! `<root>/warm/<project>/shared/<dir>` for state a project shares. Every function takes `root`
//! ([`home`]: the resolved `~/.nucleos`, unless `NUCLEOS_WARM_HOME` moves it) so tests can point it
//! at a temp dir. Nothing here ever touches a path outside `<root>/warm/`.

use std::collections::{BTreeMap, HashMap};
use std::ffi::OsString;
use std::io;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use sha2::{Digest, Sha256};

use crate::tests_map::{Seed, Warm};

/// Present in a worktree's warm dir while a verification unit holds it; its content is the
/// holding daemon's PID in decimal. The Python evictor reads it (and checks the PID is alive).
pub const MARKER_HELD: &str = ".held";
/// Infix of the name the evictor renames a dir to before deleting it (`<wt-id>.evicting-<pid>`).
const EVICTING: &str = ".evicting-";

pub const MARKER_WORKTREE: &str = ".worktree";
pub const MARKER_USED: &str = ".last_used";
const SHARED: &str = "shared";
const SHARED_PREFIX: &str = "shared:";

/// Moves warm state out of the machine root: `warm/` is created under this directory instead of
/// `~/.nucleos`. Warm dirs hold build output (`CARGO_TARGET_DIR`), and a profile path with a space
/// in it (`C:\Users\PC Multimedia`) breaks the `windows-gnu` linker, which splits its arguments on
/// the space (every `core: clippy` unit failed with `rust-lld: could not open
/// 'C:\Users\PC\'`. `scripts/run-daemon.ps1` sets it to the dev home.
pub const HOME_ENV: &str = "NUCLEOS_WARM_HOME";

/// The variable a Rust project's warm target dir is exported as. Deliberately not `CARGO_TARGET_DIR`:
/// cargo forwards its environment to rustc and sccache hashes every `CARGO_*` variable into its
/// key, so a per-worktree path there gives ~0% hits across worktrees. `scripts/gates.sh` reads this
/// one and passes it to cargo as `--target-dir`.
pub const TARGET_DIR_ENV: &str = "NUCLEOS_TARGET_DIR";

/// The directory warm state lives under: [`HOME_ENV`] when it names an absolute path, the
/// machine root otherwise.
pub fn home(machine_root: &Path) -> PathBuf {
    home_from(machine_root, std::env::var_os(HOME_ENV))
}

fn home_from(machine_root: &Path, value: Option<OsString>) -> PathBuf {
    value
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .unwrap_or_else(|| machine_root.to_path_buf())
}

/// A worktree path in lexical form: no `\\?\` prefix, '/'-separated, no trailing '/'.
/// No filesystem access, so it is the same before and after the tree is deleted.
fn lexical(worktree: &Path) -> String {
    let text = worktree.to_string_lossy().replace('\\', "/");
    let text = text.strip_prefix("//?/").unwrap_or(&text);
    text.trim_end_matches('/').to_string()
}

/// Stable id of a worktree path: first 16 hex of sha256 of its lexical, lowercase form.
pub fn worktree_id(worktree: &Path) -> String {
    let digest = Sha256::digest(lexical(worktree).to_lowercase().as_bytes());
    let mut hex = String::with_capacity(16);
    for byte in digest.iter().take(8) {
        hex.push_str(&format!("{byte:02x}"));
    }
    hex
}

fn invalid(msg: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, msg.to_string())
}

/// A project id is one plain path segment: `[A-Za-z0-9._-]+`, never `.` or `..`.
fn check_project_id(project_id: &str) -> io::Result<()> {
    let plain = project_id
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'));
    if project_id.is_empty() || !plain || project_id == "." || project_id == ".." {
        return Err(invalid("invalid project id"));
    }
    Ok(())
}

/// A relative path made only of normal components.
fn check_relative(dir: &str) -> io::Result<()> {
    if dir.is_empty() {
        return Err(invalid("empty warm dir"));
    }
    for c in Path::new(dir).components() {
        if !matches!(c, Component::Normal(_)) {
            return Err(invalid("warm dir must be a plain relative path"));
        }
    }
    Ok(())
}

fn project_dir(root: &Path, project_id: &str) -> io::Result<PathBuf> {
    check_project_id(project_id)?;
    Ok(root.join("warm").join(project_id))
}

/// The per-worktree directory (the unit the LRU and cleanup delete).
pub fn worktree_dir(root: &Path, project_id: &str, worktree: &Path) -> io::Result<PathBuf> {
    Ok(project_dir(root, project_id)?.join(worktree_id(worktree)))
}

fn now_ms() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0)
}

/// Creates (if needed) the directories `warm:` declares and returns the env to hand the child.
/// Touches `.last_used`, writes `.worktree`. `seed: copy` is treated as `none` with a warning.
pub fn prepare(
    root: &Path,
    project_id: &str,
    worktree: &Path,
    warm: &BTreeMap<String, Warm>,
) -> io::Result<Vec<(String, PathBuf)>> {
    let pdir = project_dir(root, project_id)?;
    let wt_dir = pdir.join(worktree_id(worktree));
    let mut env = Vec::with_capacity(warm.len());
    for (var, w) in warm {
        let path = match w.dir.strip_prefix(SHARED_PREFIX) {
            Some(rest) => {
                check_relative(rest)?;
                pdir.join(SHARED).join(rest)
            }
            None => {
                check_relative(&w.dir)?;
                wt_dir.join(&w.dir)
            }
        };
        if w.seed == Seed::Copy {
            tracing::warn!(var = %var, dir = %w.dir, "warm seed: copy is not implemented yet, treated as none");
        }
        std::fs::create_dir_all(&path)?;
        env.push((var.clone(), path));
    }
    std::fs::create_dir_all(&wt_dir)?;
    // Case is kept: the sweep checks this path exists, and Linux paths are case-sensitive.
    std::fs::write(wt_dir.join(MARKER_WORKTREE), lexical(worktree))?;
    std::fs::write(wt_dir.join(MARKER_USED), now_ms().to_string())?;
    std::fs::write(wt_dir.join(MARKER_HELD), std::process::id().to_string())?;
    Ok(env)
}

/// The last holder lets go of `dir`: drops `.held` and restarts the idle clock (`.last_used`).
/// A dir that is gone (evicted, forgotten) stays gone: nothing is recreated.
pub fn release(dir: &Path) {
    if !dir.is_dir() {
        return;
    }
    if let Err(e) = std::fs::remove_file(dir.join(MARKER_HELD))
        && e.kind() != io::ErrorKind::NotFound
    {
        tracing::warn!(dir = %dir.display(), error = %e, "warm: cannot remove .held");
    }
    if let Err(e) = std::fs::write(dir.join(MARKER_USED), now_ms().to_string()) {
        tracing::warn!(dir = %dir.display(), error = %e, "warm: cannot refresh .last_used");
    }
}

/// Deletes one worktree's state. Missing is fine.
pub fn forget_worktree(root: &Path, project_id: &str, worktree: &Path) -> io::Result<()> {
    match std::fs::remove_dir_all(worktree_dir(root, project_id, worktree)?) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
        _ => Ok(()),
    }
}

/// Exported to a brokered unit: the base path of its start marker. `scripts/heavy.py` writes
/// `<base>.seen` when it queues a command and `<base>.started` when it admits it, before it
/// spawns the command.
pub const START_MARKER_ENV: &str = "NUCLEOS_START_MARKER";

/// Exported with [`START_MARKER_ENV`]: the removal guard of the unit's worktree dir. While that
/// file exists the sweep is deciding about or removing the dir, and `heavy.py` waits for it to go
/// before it starts the command.
pub const START_GUARD_ENV: &str = "NUCLEOS_START_GUARD";

/// Beside `warm/`, never inside it: the sweep walks `warm/` and would take these for worktree dirs.
const START_DIR: &str = "warm-start";
const SEEN_SUFFIX: &str = ".seen";
const STARTED_SUFFIX: &str = ".started";
const GUARD_SUFFIX: &str = ".removing";

fn with_suffix(base: &Path, suffix: &str) -> PathBuf {
    let mut name = base.as_os_str().to_os_string();
    name.push(suffix);
    PathBuf::from(name)
}

/// The removal guard of a worktree dir (`<root>/warm/<project>/<wt-id>`): `<root>/warm-start/
/// <project>/<wt-id>.removing`. `None` for a path that is not laid out like that.
pub fn removal_guard(dir: &Path) -> Option<PathBuf> {
    let id = dir.file_name()?;
    let project_dir = dir.parent()?;
    let project = project_dir.file_name()?;
    let warm_dir = project_dir.parent()?;
    if warm_dir.file_name()? != "warm" {
        return None;
    }
    let mut name = id.to_os_string();
    name.push(GUARD_SUFFIX);
    Some(warm_dir.parent()?.join(START_DIR).join(project).join(name))
}

/// Raises the removal guard of `dir`; the file names the sweeping process, so a guard a dead
/// daemon left behind is told from a live one. Create-then-check against the start marker is what
/// serializes a sweep with an admission: whichever of the two files is created second sees the other.
pub fn raise_guard(dir: &Path) -> io::Result<()> {
    let guard = removal_guard(dir).ok_or_else(|| invalid("not a warm worktree dir"))?;
    if let Some(parent) = guard.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(guard, guard_content(std::process::id(), own_start_token()))
}

/// `<pid> <start token>`, or just `<pid>` where the token cannot be read. The token is what
/// `scripts/heavy.py` compares with a process's creation time (`proc_identity`): the creation
/// FILETIME on Windows, `starttime` of `/proc/<pid>/stat` on Linux.
fn guard_content(pid: u32, token: Option<u64>) -> String {
    match token {
        Some(token) => format!("{pid} {token}"),
        None => pid.to_string(),
    }
}

#[cfg(windows)]
fn own_start_token() -> Option<u64> {
    use windows_sys::Win32::Foundation::FILETIME;
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, GetProcessTimes};
    let (mut created, mut exited, mut kernel, mut user) = (
        FILETIME::default(),
        FILETIME::default(),
        FILETIME::default(),
        FILETIME::default(),
    );
    // SAFETY: the pseudo-handle of the current process needs no closing; the out-pointers are
    // valid locals.
    let timed = unsafe {
        GetProcessTimes(
            GetCurrentProcess(),
            &mut created,
            &mut exited,
            &mut kernel,
            &mut user,
        )
    } != 0;
    timed.then(|| (u64::from(created.dwHighDateTime) << 32) | u64::from(created.dwLowDateTime))
}

#[cfg(target_os = "linux")]
fn own_start_token() -> Option<u64> {
    let raw = std::fs::read_to_string("/proc/self/stat").ok()?;
    // Field 22, counted after the parenthesised command name.
    let rest = raw.get(raw.rfind(')')? + 2..)?;
    rest.split_whitespace().nth(19)?.parse().ok()
}

#[cfg(not(any(windows, target_os = "linux")))]
fn own_start_token() -> Option<u64> {
    None
}

/// Lowers the removal guard of `dir`; no guard is fine. Retries for about half a second: on
/// Windows a delete fails while `heavy.py` has the file open to read it, and a guard left up names
/// this live process, so the command behind it would wait out its whole deadline.
pub fn lower_guard(dir: &Path) {
    let Some(guard) = removal_guard(dir) else {
        return;
    };
    for _ in 0..25 {
        match std::fs::remove_file(&guard) {
            Ok(()) => return,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return,
            Err(_) => std::thread::sleep(Duration::from_millis(20)),
        }
    }
    if let Err(error) = std::fs::remove_file(&guard)
        && error.kind() != io::ErrorKind::NotFound
    {
        tracing::warn!(guard = %guard.display(), %error, "the removal guard could not be lowered");
    }
}

/// What one brokered unit tells the executor about its job: `<base>.seen` once `heavy.py` has
/// queued it, `<base>.started` once `heavy.py` admits it. A unit that never writes `.seen` (an
/// older broker, no broker at all) is never taken for queued, so its dir stays pinned.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StartMarker {
    base: PathBuf,
}

impl StartMarker {
    /// Every marker is unique (`unit-<id>-<claim>`): a reservation that outlives its unit's
    /// requeue never touches the entry or files of the claim that follows. A crash leaves its
    /// files behind (empty, tiny); a restarted counter reuses a name only after [`Self::reset`]
    /// cleared it.
    pub fn new(root: &Path, project_id: &str, unit: i64) -> io::Result<Self> {
        static CLAIMS: AtomicU64 = AtomicU64::new(0);
        check_project_id(project_id)?;
        let claim = CLAIMS.fetch_add(1, Ordering::Relaxed);
        Ok(Self {
            base: root
                .join(START_DIR)
                .join(project_id)
                .join(format!("unit-{unit}-{claim}")),
        })
    }

    /// The path exported as [`START_MARKER_ENV`].
    pub fn base(&self) -> &Path {
        &self.base
    }

    /// Creates the marker's directory and drops what an earlier attempt of the unit left.
    pub fn reset(&self) -> io::Result<()> {
        if let Some(parent) = self.base.parent() {
            std::fs::create_dir_all(parent)?;
        }
        self.clear();
        Ok(())
    }

    pub fn clear(&self) {
        let _ = std::fs::remove_file(with_suffix(&self.base, SEEN_SUFFIX));
        let _ = std::fs::remove_file(with_suffix(&self.base, STARTED_SUFFIX));
    }

    /// The broker has the command queued and has not admitted it.
    pub fn is_queued(&self) -> bool {
        with_suffix(&self.base, SEEN_SUFFIX).exists() && !self.has_started()
    }

    /// The broker admitted the command: its process may use the dir from here on.
    pub fn has_started(&self) -> bool {
        with_suffix(&self.base, STARTED_SUFFIX).exists()
    }
}

pub struct Caps {
    pub machine_bytes: u64,
    pub project_bytes: HashMap<String, u64>,
    pub default_project_bytes: u64,
}

fn is_link(md: &std::fs::Metadata) -> bool {
    if md.file_type().is_symlink() {
        return true;
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        // FILE_ATTRIBUTE_REPARSE_POINT: junctions and other reparse points.
        if md.file_attributes() & 0x400 != 0 {
            return true;
        }
    }
    false
}

/// Recursive sum of file sizes; links are skipped, never followed.
fn dir_size(path: &Path) -> u64 {
    let Ok(rd) = std::fs::read_dir(path) else {
        return 0;
    };
    let mut total = 0u64;
    for entry in rd.flatten() {
        let Ok(md) = std::fs::symlink_metadata(entry.path()) else {
            continue;
        };
        if is_link(&md) {
            continue;
        }
        if md.is_dir() {
            total = total.saturating_add(dir_size(&entry.path()));
        } else {
            total = total.saturating_add(md.len());
        }
    }
    total
}

fn is_real_dir(path: &Path) -> bool {
    std::fs::symlink_metadata(path)
        .map(|m| !is_link(&m) && m.is_dir())
        .unwrap_or(false)
}

fn last_used(dir: &Path) -> u128 {
    std::fs::read_to_string(dir.join(MARKER_USED))
        .ok()
        .and_then(|s| s.trim().parse::<u128>().ok())
        .unwrap_or(0)
}

struct Entry {
    path: PathBuf,
    size: u64,
    used: u128,
}

fn remove(path: &Path) -> bool {
    match std::fs::remove_dir_all(path) {
        Ok(()) => true,
        Err(e) if e.kind() == io::ErrorKind::NotFound => true,
        Err(e) => {
            tracing::warn!(path = %path.display(), error = %e, "warm sweep could not remove a directory");
            false
        }
    }
}

/// The dirs a sweep wanted to remove but could not, each counted once however many passes asked.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Skipped {
    /// A unit held the dir (`try_reserve` refused it).
    pub in_use: usize,
    /// The dir was stamped at or after the sweep's start.
    pub fresh: usize,
}

#[derive(Default)]
struct SkipLog {
    in_use: std::cell::RefCell<std::collections::HashSet<PathBuf>>,
    fresh: std::cell::RefCell<std::collections::HashSet<PathBuf>>,
}

/// Removes `path` only if `try_reserve` grants it and it was not used since the sweep started;
/// the reservation is dropped when this returns or unwinds, whether the removal happened or not.
fn try_remove<G>(
    path: &Path,
    started_ms: u128,
    try_reserve: &dyn Fn(&Path) -> Option<G>,
    skips: &SkipLog,
) -> bool {
    let Some(_reservation) = try_reserve(path) else {
        skips.in_use.borrow_mut().insert(path.to_path_buf());
        return false;
    };
    // Read under the reservation, so a unit that touched it meanwhile is seen.
    let stale = last_used(path) < started_ms;
    if !stale {
        skips.fresh.borrow_mut().insert(path.to_path_buf());
    }
    stale && remove(path)
}

/// Removes worktree dirs whose `.worktree` path no longer exists, then enforces the caps,
/// least recently used first. `shared/` counts, never deleted. Returns the dirs removed.
///
/// The walk can take minutes, so nothing is decided from a snapshot of what is in use: right
/// before each removal `try_reserve(dir)` must return a reservation (the caller then keeps the dir
/// from being taken until that value is dropped, which a panic does too), and a dir whose
/// `.last_used` is not older than the sweep's start is skipped.
pub fn sweep<G>(
    root: &Path,
    caps: &Caps,
    try_reserve: &dyn Fn(&Path) -> Option<G>,
) -> Vec<PathBuf> {
    sweep_counted(root, caps, try_reserve).0
}

/// [`sweep`], also counting the dirs it could not remove because a unit held them or they were
/// freshly stamped. A dir later removed by another pass of the same sweep still counts as skipped.
pub fn sweep_counted<G>(
    root: &Path,
    caps: &Caps,
    try_reserve: &dyn Fn(&Path) -> Option<G>,
) -> (Vec<PathBuf>, Skipped) {
    let started_ms = now_ms();
    let log = SkipLog::default();
    let gone = |path: &Path| try_remove(path, started_ms, try_reserve, &log);
    let mut removed = Vec::new();
    let warm_root = root.join("warm");
    let Ok(projects) = std::fs::read_dir(&warm_root) else {
        return (removed, Skipped::default());
    };
    // (project id, shared bytes, live worktree entries)
    let mut kept: Vec<(String, u64, Vec<Entry>)> = Vec::new();
    for p in projects.flatten() {
        let ppath = p.path();
        if !is_real_dir(&ppath) {
            continue;
        }
        let pid = p.file_name().to_string_lossy().to_string();
        let Ok(children) = std::fs::read_dir(&ppath) else {
            continue;
        };
        let mut shared = 0u64;
        let mut entries = Vec::new();
        for c in children.flatten() {
            let cpath = c.path();
            if !is_real_dir(&cpath) {
                continue;
            }
            if c.file_name() == SHARED {
                shared = dir_size(&cpath);
                continue;
            }
            if c.file_name().to_string_lossy().contains(EVICTING) {
                continue;
            }
            let orphan = std::fs::read_to_string(cpath.join(MARKER_WORKTREE))
                .map(|s| !Path::new(s.trim()).exists())
                .unwrap_or(false);
            if orphan && gone(&cpath) {
                removed.push(cpath);
                continue;
            }
            entries.push(Entry {
                size: dir_size(&cpath),
                used: last_used(&cpath),
                path: cpath,
            });
        }
        kept.push((pid, shared, entries));
    }

    // Per-project caps, least recently used first.
    for (pid, shared, entries) in kept.iter_mut() {
        let cap = caps
            .project_bytes
            .get(pid)
            .copied()
            .unwrap_or(caps.default_project_bytes);
        let mut total = entries
            .iter()
            .fold(*shared, |acc, e| acc.saturating_add(e.size));
        entries.sort_by_key(|e| e.used);
        let mut i = 0;
        while total > cap && i < entries.len() {
            if !gone(&entries[i].path) {
                i += 1;
                continue;
            }
            total = total.saturating_sub(entries[i].size);
            removed.push(entries.remove(i).path);
        }
    }

    // Machine cap over what is left.
    let mut total = kept.iter().fold(0u64, |acc, (_, shared, entries)| {
        entries
            .iter()
            .fold(acc.saturating_add(*shared), |a, e| a.saturating_add(e.size))
    });
    if total > caps.machine_bytes {
        let mut all: Vec<&Entry> = kept.iter().flat_map(|(_, _, es)| es.iter()).collect();
        all.sort_by_key(|e| e.used);
        for e in all {
            if total <= caps.machine_bytes {
                break;
            }
            if !gone(&e.path) {
                continue;
            }
            total = total.saturating_sub(e.size);
            removed.push(e.path.clone());
        }
    }
    let skipped = Skipped {
        in_use: log.in_use.borrow().len(),
        fresh: log.fresh.borrow().len(),
    };
    (removed, skipped)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn home_is_the_machine_root_unless_an_absolute_override_names_another() {
        let machine = std::env::temp_dir().join("machine");
        let other = std::env::temp_dir().join("warm-home");
        assert_eq!(home_from(&machine, None), machine);
        assert_eq!(home_from(&machine, Some(OsString::new())), machine);
        assert_eq!(home_from(&machine, Some("relative/dir".into())), machine);
        assert_eq!(
            home_from(&machine, Some(other.clone().into_os_string())),
            other
        );
    }

    fn warm(dir: &str) -> Warm {
        Warm {
            dir: dir.to_string(),
            seed: Seed::None,
        }
    }

    /// Hand-made worktree state: marker pointing at `wt`, a last-used stamp and `bytes` of data.
    fn mk(
        root: &Path,
        proj: &str,
        id: &str,
        wt: &Path,
        used: Option<&str>,
        bytes: usize,
    ) -> PathBuf {
        let d = root.join("warm").join(proj).join(id);
        std::fs::create_dir_all(&d).unwrap();
        std::fs::write(d.join(MARKER_WORKTREE), wt.to_string_lossy().as_bytes()).unwrap();
        if let Some(u) = used {
            std::fs::write(d.join(MARKER_USED), u).unwrap();
        }
        std::fs::write(d.join("data"), vec![0u8; bytes]).unwrap();
        d
    }

    /// A sweep where nothing is in use.
    fn sweep_all(root: &Path, caps: &Caps) -> Vec<PathBuf> {
        sweep(root, caps, &|_| Some(()))
    }

    fn caps(machine: u64, default_project: u64) -> Caps {
        Caps {
            machine_bytes: machine,
            project_bytes: HashMap::new(),
            default_project_bytes: default_project,
        }
    }

    #[test]
    fn the_same_worktree_gets_the_same_id() {
        let t = tempfile::tempdir().unwrap();
        let a = worktree_id(t.path());
        assert_eq!(a, worktree_id(t.path()));
        assert_eq!(a.len(), 16);
        assert!(a.chars().all(|c| c.is_ascii_hexdigit()));
    }

    #[test]
    fn two_worktrees_get_different_ids() {
        let a = tempfile::tempdir().unwrap();
        let b = tempfile::tempdir().unwrap();
        assert_ne!(worktree_id(a.path()), worktree_id(b.path()));
    }

    #[test]
    fn the_id_does_not_depend_on_slashes_or_case() {
        let id = worktree_id(Path::new("C:/Projects/Repo"));
        for same in [
            r"C:\Projects\Repo",
            "c:/projects/repo/",
            r"\\?\C:\Projects\Repo",
            "//?/C:/Projects/Repo",
        ] {
            assert_eq!(worktree_id(Path::new(same)), id, "{same:?}");
        }
        // Lexical only: a path that does not exist still gets an id, the same every time.
        let gone = Path::new("Z:/no/such/tree");
        assert_eq!(worktree_id(gone), worktree_id(gone));
        assert_ne!(worktree_id(gone), id);
    }

    #[test]
    fn prepare_creates_the_declared_dirs_and_returns_their_env() {
        let root = tempfile::tempdir().unwrap();
        let wt = tempfile::tempdir().unwrap();
        let mut w = BTreeMap::new();
        w.insert("CARGO_TARGET_DIR".to_string(), warm("target"));
        w.insert("npm_config_cache".to_string(), warm("shared:npm"));
        let env = prepare(root.path(), "proj", wt.path(), &w).unwrap();
        let get = |k: &str| env.iter().find(|(n, _)| n == k).unwrap().1.clone();
        let wt_dir = worktree_dir(root.path(), "proj", wt.path()).unwrap();
        assert_eq!(get("CARGO_TARGET_DIR"), wt_dir.join("target"));
        assert_eq!(
            get("npm_config_cache"),
            root.path().join("warm/proj/shared/npm")
        );
        assert!(get("CARGO_TARGET_DIR").is_dir());
        assert!(get("npm_config_cache").is_dir());
    }

    #[test]
    fn the_target_dir_is_exported_outside_the_cargo_namespace() {
        let root = tempfile::tempdir().unwrap();
        let wt = tempfile::tempdir().unwrap();
        let mut w = BTreeMap::new();
        w.insert(TARGET_DIR_ENV.to_string(), warm("target"));
        let env = prepare(root.path(), "proj", wt.path(), &w).unwrap();
        let wt_dir = worktree_dir(root.path(), "proj", wt.path()).unwrap();
        // The path reaches the child through the non-CARGO_ variable...
        let (_, dir) = env.iter().find(|(n, _)| n == TARGET_DIR_ENV).unwrap();
        assert_eq!(dir, &wt_dir.join("target"));
        // ...and no CARGO_* variable holds a path inside the worktree's warm dir.
        for (name, value) in &env {
            assert!(
                !(name.starts_with("CARGO_") && value.starts_with(&wt_dir)),
                "{name} would leak the per-worktree path into rustc's env"
            );
        }
    }

    #[test]
    fn prepare_marks_the_worktree_and_its_use() {
        let root = tempfile::tempdir().unwrap();
        let wt = tempfile::tempdir().unwrap();
        let mut w = BTreeMap::new();
        w.insert("X".to_string(), warm("target"));
        prepare(root.path(), "proj", wt.path(), &w).unwrap();
        let d = worktree_dir(root.path(), "proj", wt.path()).unwrap();
        let marked = std::fs::read_to_string(d.join(MARKER_WORKTREE)).unwrap();
        assert!(Path::new(&marked).exists());
        let used: u128 = std::fs::read_to_string(d.join(MARKER_USED))
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        assert!(used > 0);
    }

    #[test]
    fn prepare_writes_held_with_the_daemon_pid_and_recreates_a_gone_dir() {
        let root = tempfile::tempdir().unwrap();
        let wt = tempfile::tempdir().unwrap();
        let mut w = BTreeMap::new();
        w.insert("X".to_string(), warm("target"));
        prepare(root.path(), "proj", wt.path(), &w).unwrap();
        let d = worktree_dir(root.path(), "proj", wt.path()).unwrap();
        let pid = std::fs::read_to_string(d.join(MARKER_HELD)).unwrap();
        assert_eq!(pid, std::process::id().to_string());
        // The evictor removed the dir meanwhile: prepare brings it back, marker included.
        std::fs::remove_dir_all(&d).unwrap();
        prepare(root.path(), "proj", wt.path(), &w).unwrap();
        assert!(d.join(MARKER_HELD).is_file() && d.join("target").is_dir());
    }

    #[test]
    fn release_drops_held_and_refreshes_last_used() {
        let root = tempfile::tempdir().unwrap();
        let wt = tempfile::tempdir().unwrap();
        let d = mk(root.path(), "p", "d1", wt.path(), Some("10"), 1);
        std::fs::write(d.join(MARKER_HELD), "1").unwrap();
        release(&d);
        assert!(!d.join(MARKER_HELD).exists());
        assert!(last_used(&d) > 10);
        release(&d); // no .held any more: fine
        let gone = root.path().join("warm/p/nope");
        release(&gone);
        assert!(!gone.exists());
    }

    #[test]
    fn a_sweep_ignores_a_dir_being_evicted() {
        let root = tempfile::tempdir().unwrap();
        let gone = root.path().join("no-such-worktree");
        let d = mk(root.path(), "p", "d1.evicting-42", &gone, Some("5"), 1000);
        assert!(sweep_all(root.path(), &caps(0, 0)).is_empty());
        assert!(d.exists());
    }

    #[test]
    fn forget_removes_only_that_worktree() {
        let root = tempfile::tempdir().unwrap();
        let a = tempfile::tempdir().unwrap();
        let b = tempfile::tempdir().unwrap();
        let mut w = BTreeMap::new();
        w.insert("X".to_string(), warm("target"));
        w.insert("Y".to_string(), warm("shared:npm"));
        prepare(root.path(), "proj", a.path(), &w).unwrap();
        prepare(root.path(), "proj", b.path(), &w).unwrap();
        forget_worktree(root.path(), "proj", a.path()).unwrap();
        assert!(
            !worktree_dir(root.path(), "proj", a.path())
                .unwrap()
                .exists()
        );
        assert!(
            worktree_dir(root.path(), "proj", b.path())
                .unwrap()
                .exists()
        );
        assert!(root.path().join("warm/proj/shared/npm").exists());
        // Missing is fine.
        forget_worktree(root.path(), "proj", a.path()).unwrap();
    }

    #[test]
    fn a_sweep_removes_state_whose_worktree_is_gone() {
        let root = tempfile::tempdir().unwrap();
        let live = tempfile::tempdir().unwrap();
        let gone = root.path().join("no-such-worktree");
        let d_live = mk(root.path(), "p", "aaaa", live.path(), Some("5"), 10);
        let d_gone = mk(root.path(), "p", "bbbb", &gone, Some("5"), 10);
        let removed = sweep_all(root.path(), &caps(u64::MAX, u64::MAX));
        assert_eq!(removed, vec![d_gone.clone()]);
        assert!(d_live.exists());
        assert!(!d_gone.exists());
    }

    #[test]
    fn a_sweep_enforces_the_project_cap_least_recent_first() {
        let root = tempfile::tempdir().unwrap();
        let wt = tempfile::tempdir().unwrap();
        let old = mk(root.path(), "p", "d1", wt.path(), Some("10"), 1000);
        let mid = mk(root.path(), "p", "d2", wt.path(), Some("20"), 1000);
        let new = mk(root.path(), "p", "d3", wt.path(), Some("30"), 1000);
        let removed = sweep_all(root.path(), &caps(u64::MAX, 2500));
        assert_eq!(removed, vec![old.clone()]);
        assert!(mid.exists() && new.exists());

        // A missing or unreadable stamp counts as 0: the oldest.
        let root = tempfile::tempdir().unwrap();
        let none = mk(root.path(), "p", "d1", wt.path(), None, 1000);
        let a = mk(root.path(), "p", "d2", wt.path(), Some("20"), 1000);
        let junk = mk(root.path(), "p", "d3", wt.path(), Some("garbage"), 1000);
        let removed = sweep_all(root.path(), &caps(u64::MAX, 1500));
        assert_eq!(removed.len(), 2);
        assert!(removed.contains(&none) && removed.contains(&junk));
        assert!(a.exists());
    }

    #[test]
    fn a_sweep_never_removes_a_dir_in_use() {
        let root = tempfile::tempdir().unwrap();
        let wt = tempfile::tempdir().unwrap();
        let old = mk(root.path(), "p", "d1", wt.path(), Some("10"), 1000);
        let new = mk(root.path(), "p", "d2", wt.path(), Some("30"), 1000);
        struct Held<'a>(&'a std::cell::RefCell<Vec<PathBuf>>, PathBuf);
        impl Drop for Held<'_> {
            fn drop(&mut self) {
                self.0.borrow_mut().push(self.1.clone());
            }
        }
        let released = std::cell::RefCell::new(Vec::new());
        let removed = sweep(root.path(), &caps(u64::MAX, 1500), &|dir| {
            (dir != old.as_path()).then(|| Held(&released, dir.to_path_buf()))
        });
        assert_eq!(removed, vec![new.clone()]);
        assert_eq!(released.into_inner(), vec![new.clone()]);
        assert!(old.exists());
        assert!(!new.exists());
    }

    #[test]
    fn a_sweep_skips_a_dir_used_since_it_started() {
        let root = tempfile::tempdir().unwrap();
        let gone = root.path().join("no-such-worktree");
        let later = (now_ms() + 3_600_000).to_string();
        let fresh = mk(root.path(), "p", "d1", &gone, Some(&later), 1000);
        let removed = sweep_all(root.path(), &caps(0, 0));
        assert!(removed.is_empty());
        assert!(fresh.exists());
    }

    #[test]
    fn a_sweep_enforces_the_machine_cap_across_projects() {
        let root = tempfile::tempdir().unwrap();
        let wt = tempfile::tempdir().unwrap();
        let a_old = mk(root.path(), "a", "d1", wt.path(), Some("10"), 1000);
        let a_new = mk(root.path(), "a", "d2", wt.path(), Some("40"), 1000);
        let b_mid = mk(root.path(), "b", "d1", wt.path(), Some("20"), 1000);
        let b_new = mk(root.path(), "b", "d2", wt.path(), Some("30"), 1000);
        let removed = sweep_all(root.path(), &caps(3500, u64::MAX));
        assert_eq!(removed, vec![a_old.clone()]);
        assert!(a_new.exists() && b_mid.exists() && b_new.exists());
    }

    #[test]
    fn a_sweep_counts_the_dirs_it_skipped_once_each() {
        let root = tempfile::tempdir().unwrap();
        let wt = tempfile::tempdir().unwrap();
        let held = mk(root.path(), "a", "d1", wt.path(), Some("10"), 1000);
        let fresh = mk(
            root.path(),
            "a",
            "d2",
            wt.path(),
            Some("9999999999999999"),
            1000,
        );
        let old = mk(root.path(), "a", "d3", wt.path(), Some("20"), 1000);
        let (removed, skipped) = sweep_counted(root.path(), &caps(1, 1), &|dir| {
            (dir != held.as_path()).then_some(())
        });
        assert_eq!(removed, vec![old.clone()]);
        assert_eq!(
            skipped,
            Skipped {
                in_use: 1,
                fresh: 1
            }
        );
        assert!(held.exists() && fresh.exists() && !old.exists());
    }

    #[test]
    fn shared_state_is_never_swept() {
        let root = tempfile::tempdir().unwrap();
        let wt = tempfile::tempdir().unwrap();
        let shared = root.path().join("warm/p/shared/npm");
        std::fs::create_dir_all(&shared).unwrap();
        std::fs::write(shared.join("blob"), vec![0u8; 5000]).unwrap();
        let d = mk(root.path(), "p", "d1", wt.path(), Some("10"), 1000);
        let removed = sweep_all(root.path(), &caps(100, 100));
        assert_eq!(removed, vec![d]);
        assert!(shared.join("blob").exists());
    }

    #[test]
    fn a_project_id_that_escapes_is_refused() {
        let root = tempfile::tempdir().unwrap();
        let wt = tempfile::tempdir().unwrap();
        let mut w = BTreeMap::new();
        w.insert("X".to_string(), warm("target"));
        for bad in ["", ".", "..", "a/b", "a\\b", "../x", "C:", "a b"] {
            let e = prepare(root.path(), bad, wt.path(), &w).unwrap_err();
            assert_eq!(e.kind(), io::ErrorKind::InvalidInput, "{bad:?}");
            let e = forget_worktree(root.path(), bad, wt.path()).unwrap_err();
            assert_eq!(e.kind(), io::ErrorKind::InvalidInput, "{bad:?}");
            let e = worktree_dir(root.path(), bad, wt.path()).unwrap_err();
            assert_eq!(e.kind(), io::ErrorKind::InvalidInput, "{bad:?}");
        }
        for good in ["proj", "my-proj_1.2", "a..b"] {
            assert!(
                worktree_dir(root.path(), good, wt.path()).is_ok(),
                "{good:?}"
            );
        }
        // A dir that escapes is refused too.
        let mut w = BTreeMap::new();
        w.insert("X".to_string(), warm("../out"));
        let e = prepare(root.path(), "p", wt.path(), &w).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::InvalidInput);
    }

    #[test]
    fn the_removal_guard_lives_beside_warm_not_inside_it() {
        let root = tempfile::tempdir().unwrap();
        let wt = tempfile::tempdir().unwrap();
        let dir = worktree_dir(root.path(), "proj", wt.path()).unwrap();
        let guard = removal_guard(&dir).unwrap();
        assert_eq!(
            guard,
            root.path()
                .join("warm-start/proj")
                .join(format!("{}.removing", worktree_id(wt.path())))
        );
        assert!(!guard.starts_with(root.path().join("warm")));
        assert_eq!(removal_guard(&root.path().join("elsewhere/proj/abc")), None);
        assert_eq!(removal_guard(Path::new("abc")), None);
    }

    #[test]
    fn a_guard_is_raised_and_lowered() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("warm/proj/abc");
        let guard = removal_guard(&dir).unwrap();
        raise_guard(&dir).unwrap();
        let content = std::fs::read_to_string(&guard).unwrap();
        assert_eq!(
            content,
            guard_content(std::process::id(), own_start_token())
        );
        assert!(content.starts_with(&std::process::id().to_string()));
        lower_guard(&dir);
        assert!(!guard.exists());
        lower_guard(&dir);
        assert!(raise_guard(&root.path().join("not/a/warm/dir")).is_err());
    }

    #[cfg(windows)]
    #[test]
    fn a_guard_being_read_is_still_lowered() {
        use std::os::windows::fs::OpenOptionsExt;
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("warm/proj/abc");
        let guard = removal_guard(&dir).unwrap();
        raise_guard(&dir).unwrap();
        // FILE_SHARE_READ | FILE_SHARE_WRITE, without delete: how python opens a file.
        let reader = std::fs::OpenOptions::new()
            .read(true)
            .share_mode(3)
            .open(&guard)
            .unwrap();
        assert!(std::fs::remove_file(&guard).is_err());
        let closing = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(60));
            drop(reader);
        });
        lower_guard(&dir);
        assert!(!guard.exists());
        closing.join().unwrap();
    }

    #[test]
    fn a_guard_carries_the_start_token_when_there_is_one() {
        assert_eq!(guard_content(7, Some(99)), "7 99");
        assert_eq!(guard_content(7, None), "7");
        #[cfg(any(windows, target_os = "linux"))]
        assert!(own_start_token().is_some());
    }

    #[test]
    fn two_markers_of_one_unit_never_share_files() {
        let root = tempfile::tempdir().unwrap();
        let first = StartMarker::new(root.path(), "proj", 7).unwrap();
        let second = StartMarker::new(root.path(), "proj", 7).unwrap();
        assert_ne!(first, second);
        first.reset().unwrap();
        second.reset().unwrap();
        std::fs::write(with_suffix(second.base(), SEEN_SUFFIX), "").unwrap();
        first.clear();
        assert!(second.is_queued(), "clearing one claim leaves the next");
    }

    #[test]
    fn a_start_marker_is_queued_only_between_seen_and_started() {
        let root = tempfile::tempdir().unwrap();
        let marker = StartMarker::new(root.path(), "proj", 7).unwrap();
        marker.reset().unwrap();
        assert!(
            !marker.is_queued(),
            "a broker that wrote nothing is not queued"
        );
        assert!(!marker.has_started());
        std::fs::write(with_suffix(marker.base(), SEEN_SUFFIX), "").unwrap();
        assert!(marker.is_queued());
        std::fs::write(with_suffix(marker.base(), STARTED_SUFFIX), "").unwrap();
        assert!(marker.has_started());
        assert!(!marker.is_queued());
        // A retry of the unit starts clean.
        marker.reset().unwrap();
        assert!(!marker.is_queued() && !marker.has_started());
        assert!(StartMarker::new(root.path(), "a/b", 1).is_err());
    }
}
