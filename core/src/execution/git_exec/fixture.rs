//! §spec fila-vcs
//!
//! One test repository: a single commit "seed" holding `seed.txt`. Test support only.
//!
//! Every test fixture used to spawn about six git processes (init, three configs, add, commit).
//! A spawn costs hundreds of milliseconds under load, and nextest runs one process per test, so
//! the repository is built once per key in three spawns (init, add, commit; the identity and
//! `core.autocrlf` are appended to `.git/config` directly) and kept as a template that later tests
//! copy with `std::fs` alone: zero spawns. The template survives across processes and runs.
//!
//! The key covers what it can see of what git would have produced: the git executable (path,
//! length, mtime), the content of every global/system config file git may read, the environment
//! variables that steer init and commit, and the current UTC day. The day bucket means a template
//! lives at most a day, which bounds the staleness of the seed commit's date and of a git change
//! the key cannot see (a stub executable whose behaviour follows an installed toolchain). It is
//! not a proof against every such change.
//!
//! A template is built beside its final name and renamed in, then never modified: a published key
//! is immutable, and a bad one is never repaired, renamed or deleted by a reader or builder (that
//! would race with concurrent copies). Trust is checked on every read: the root and the template
//! must be real directories that, on unix, are ours and not writable by others, and the template's
//! completion marker must list entries that all still exist. After each copy, the copied tree is
//! listed and compared with the marker text read before the copy, so a mix of two builds or a
//! tree with extra or missing entries is rejected. Anything uncertain (an `include` in a config,
//! an env override, an unreadable file, a bad template, a failed copy or rename, a verification
//! mismatch) falls back to the plain three-spawn build. Old templates (over two days) are pruned
//! best effort after a successful publish.

use std::cell::Cell;
use std::collections::hash_map::DefaultHasher;
use std::fs::OpenOptions;
use std::hash::{Hash, Hasher};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};

/// Bump when the shape of the repository this module builds changes, so old templates are ignored.
const FIXTURE_VERSION: u32 = 2;

/// Config files larger than this are not hashed; the template is skipped instead.
const MAX_CONFIG_BYTES: u64 = 1 << 20;

/// What the fixture repository looks like beyond its fixed content.
pub struct RepoSpec {
    /// The initial branch. `None` leaves it to the machine's `init.defaultBranch`.
    pub branch: Option<&'static str>,
    /// Whether to pin `core.autocrlf=false`. Tests that compare a checked-out file's bytes need it,
    /// because a default Windows install sets it to `true` in the system config.
    pub autocrlf_false: bool,
}

thread_local! {
    // Per thread, so that parallel tests in one process do not see each other's spawns.
    static SPAWNS: Cell<usize> = const { Cell::new(0) };
}

static BUILD_SEQ: AtomicUsize = AtomicUsize::new(0);

/// How many git processes `committed_repo` has spawned on this thread.
pub fn spawn_count() -> usize {
    SPAWNS.with(Cell::get)
}

/// Runs git in `dest`, counting the spawn, and asserts it succeeded.
fn run(dest: &Path, args: &[&str]) {
    SPAWNS.with(|spawns| spawns.set(spawns.get() + 1));
    let output = Command::new("git")
        .arg("-C")
        .arg(dest)
        .args(args)
        .output()
        .expect("git should start");
    assert!(
        output.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

/// Builds the fixture repository at `dest`: one commit "seed" with `seed.txt` = "seed\n",
/// `user.email=test@x` and `user.name=test` in the repository's own config. Zero git spawns when
/// the template exists, three otherwise.
pub fn committed_repo(dest: &Path, spec: &RepoSpec) {
    if let Some(root) = template_root()
        && copy_from_template(&root, dest, spec)
    {
        return;
    }
    build_plain(dest, spec);
}

/// The three-spawn build.
fn build_plain(dest: &Path, spec: &RepoSpec) {
    std::fs::create_dir_all(dest).expect("create repository directory");
    let mut identity: Vec<&str> = vec!["-c", "user.email=test@x", "-c", "user.name=test"];
    if spec.autocrlf_false {
        identity.extend(["-c", "core.autocrlf=false"]);
    }

    let mut init = identity.clone();
    init.extend(["init", "-q"]);
    let initial_branch = spec
        .branch
        .map(|branch| format!("--initial-branch={branch}"));
    if let Some(flag) = initial_branch.as_deref() {
        init.push(flag);
    }
    run(dest, &init);

    // Tests read the identity back later (`git config user.email`, or a plain `git commit` of
    // their own), so it goes into the file, not only into the `-c` of the two spawns here.
    let mut config = String::from("[user]\n\temail = test@x\n\tname = test\n");
    if spec.autocrlf_false {
        config.push_str("[core]\n\tautocrlf = false\n");
    }
    OpenOptions::new()
        .append(true)
        .open(dest.join(".git").join("config"))
        .expect("open the repository config")
        .write_all(config.as_bytes())
        .expect("append to the repository config");

    std::fs::write(dest.join("seed.txt"), "seed\n").expect("write seed file");
    run(dest, &["add", "-A"]);
    let mut commit = identity;
    // `git commit` leaves a detached maintenance process behind, whose lock file comes and goes
    // under `.git/objects` while the template is being listed and copied.
    commit.extend(["-c", "maintenance.auto=false", "-c", "gc.auto=0"]);
    commit.extend(["commit", "-q", "-m", "seed"]);
    run(dest, &commit);
}

// ---------------------------------------------------------------------------------------------
// Cross-process template
// ---------------------------------------------------------------------------------------------

/// Where templates live, or `None` when no safe place exists (then every build is the plain one).
fn template_root() -> Option<PathBuf> {
    #[cfg(windows)]
    {
        // The Defender-excluded test-tmp root. `space_free_tempdir_base` falls back to the
        // checkout when that directory is unusable; never leave templates there.
        let base = super::testkit::space_free_tempdir_base();
        if base.file_name().and_then(|name| name.to_str()) != Some("test-tmp") {
            return None;
        }
        Some(base.join("git-templates"))
    }
    #[cfg(not(windows))]
    {
        // Not the current directory: on macOS/Linux that is the checkout. The directory is private
        // to the user (name carries the uid, mode 0700, verified in `prepare_root`).
        let uid = unix_uid()?;
        Some(std::env::temp_dir().join(format!("nucleos-git-templates-{uid}")))
    }
}

/// The uid of the current user, read from the owner of `$HOME` (std has no getuid).
#[cfg(unix)]
fn unix_uid() -> Option<u32> {
    use std::os::unix::fs::MetadataExt;
    let home = std::env::var_os("HOME").filter(|home| !home.is_empty())?;
    std::fs::metadata(home).ok().map(|meta| meta.uid())
}

/// Creates the template root if needed and, on unix, refuses one that is not ours and private.
fn prepare_root(root: &Path) -> bool {
    if std::fs::symlink_metadata(root).is_err() {
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            let _ = std::fs::DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(root);
        }
        #[cfg(not(unix))]
        {
            let _ = std::fs::create_dir_all(root);
        }
    }
    trusted_dir(root)
}

/// A real directory (not a symlink) that, on unix, is ours and writable by nobody else. Read-only:
/// used for the root and for every template before anything in it is copied or run.
#[cfg(unix)]
fn trusted_dir(path: &Path) -> bool {
    use std::os::unix::fs::MetadataExt;
    let Ok(meta) = std::fs::symlink_metadata(path) else {
        return false;
    };
    meta.is_dir() && Some(meta.uid()) == unix_uid() && meta.mode() & 0o022 == 0
}

#[cfg(not(unix))]
fn trusted_dir(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_ok_and(|meta| meta.is_dir())
}

/// Name of the file, inside a finished template, that lists everything the template holds. It is
/// written last, before the rename, and never copied into a test repository.
const MARKER: &str = ".nucleos-template-complete";
const MARKER_HEADER: &str = "nucleos-git-template 2";

/// Lists `base/rel` recursively as `d <path>` / `f <path>` lines. Anything but plain files and
/// directories, or a name that would break the line format, is an error.
fn list_entries(base: &Path, rel: &str, out: &mut Vec<String>) -> std::io::Result<()> {
    let dir = if rel.is_empty() {
        base.to_path_buf()
    } else {
        base.join(rel)
    };
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        let name = entry.file_name();
        if name == "index.lock" || name == MARKER {
            continue;
        }
        let name = name
            .to_str()
            .filter(|name| !name.contains(['\n', '\r']))
            .ok_or_else(|| std::io::Error::other("unlistable name in the template"))?
            .to_owned();
        let child = if rel.is_empty() {
            name
        } else {
            format!("{rel}/{name}")
        };
        let kind = entry.file_type()?;
        if kind.is_dir() {
            out.push(format!("d {child}"));
            list_entries(base, &child, out)?;
        } else if kind.is_file() {
            out.push(format!("f {child}"));
        } else {
            return Err(std::io::Error::other("unsupported entry in the template"));
        }
    }
    Ok(())
}

/// The marker text for the tree at `dir`: the header, then every entry sorted, one per line. The
/// marker file itself is not listed.
fn listing_text(dir: &Path) -> std::io::Result<String> {
    let mut entries = Vec::new();
    list_entries(dir, "", &mut entries)?;
    entries.sort();
    let mut text = String::from(MARKER_HEADER);
    for entry in entries {
        text.push('\n');
        text.push_str(&entry);
    }
    text.push('\n');
    Ok(text)
}

/// Seals a freshly built template: private mode on unix, then the completion marker.
fn seal_template(dir: &Path) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
    }
    let text = listing_text(dir)?;
    std::fs::write(dir.join(MARKER), text)
}

/// Whether `target` is a template this module finished building: a trusted directory whose marker
/// is present and whose every listed entry still exists. A half-deleted template (an interrupted
/// wipe, an antivirus, a locked file) or a directory somebody else planted fails this.
fn usable_template(target: &Path) -> bool {
    if !trusted_dir(target) {
        return false;
    }
    let Ok(text) = std::fs::read_to_string(target.join(MARKER)) else {
        return false;
    };
    let mut lines = text.lines();
    if lines.next() != Some(MARKER_HEADER) {
        return false;
    }
    let mut has_git = false;
    for line in lines {
        let Some((kind, rel)) = line.split_once(' ') else {
            return false;
        };
        let rel_path = Path::new(rel);
        if rel.is_empty()
            || !rel_path
                .components()
                .all(|part| matches!(part, std::path::Component::Normal(_)))
        {
            return false;
        }
        let Ok(meta) = std::fs::symlink_metadata(target.join(rel_path)) else {
            return false;
        };
        let matches_kind = match kind {
            "d" => meta.is_dir(),
            "f" => meta.is_file(),
            _ => false,
        };
        if !matches_kind {
            return false;
        }
        has_git |= kind == "d" && rel == ".git";
    }
    has_git
}

/// A name suffix no other builder, in this process or another, will pick.
fn unique_suffix() -> String {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_nanos())
        .unwrap_or(0);
    format!(
        "{}-{nanos}-{}",
        std::process::id(),
        BUILD_SEQ.fetch_add(1, Ordering::Relaxed)
    )
}

/// Removes whatever `path` is, best effort.
fn discard(path: &Path) {
    let is_real_dir = std::fs::symlink_metadata(path).is_ok_and(|meta| meta.is_dir());
    let _ = if is_real_dir {
        std::fs::remove_dir_all(path)
    } else {
        std::fs::remove_file(path)
    };
}

/// Finds the `git` executable the way `Command::new("git")` will, without spawning anything.
fn find_git() -> Option<PathBuf> {
    let name = if cfg!(windows) { "git.exe" } else { "git" };
    if cfg!(windows) {
        // CreateProcess looks in the current directory and the running exe's directory first;
        // a git there would make our PATH walk wrong. Do not guess.
        let here = std::env::current_dir().ok()?;
        let exe_dir = std::env::current_exe().ok()?.parent()?.to_path_buf();
        if here.join(name).exists() || exe_dir.join(name).exists() {
            return None;
        }
    }
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path)
        .map(|dir| dir.join(name))
        .find(|candidate| candidate.is_file())
}

fn feed<T: Hash>(hasher: &mut DefaultHasher, value: T) {
    value.hash(hasher);
}

/// Hashes one config file: its bytes, or a fixed marker when it does not exist. `None` when the
/// file cannot be trusted to be summarised by its own bytes (too big, unreadable, or it pulls in
/// other files or a template directory).
fn hash_config(hasher: &mut DefaultHasher, path: &Path) -> Option<()> {
    match std::fs::metadata(path) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            feed(hasher, "absent");
            feed(hasher, path.to_string_lossy().as_ref());
            Some(())
        }
        Err(_) => None,
        Ok(meta) if !meta.is_file() => {
            // A directory or odd node where a config should be: git ignores or errors; not ours.
            None
        }
        Ok(meta) => {
            if meta.len() > MAX_CONFIG_BYTES {
                return None;
            }
            let bytes = std::fs::read(path).ok()?;
            let squashed: String = String::from_utf8_lossy(&bytes)
                .chars()
                .filter(|c| !c.is_whitespace())
                .collect::<String>()
                .to_lowercase();
            if squashed.contains("[include") || squashed.contains("templatedir") {
                return None;
            }
            feed(hasher, "present");
            feed(hasher, path.to_string_lossy().as_ref());
            feed(hasher, bytes);
            Some(())
        }
    }
}

/// The key of the template for `spec`, or `None` when the machine's git configuration cannot be
/// summarised with certainty. Reads files and the environment only; spawns nothing.
fn template_key(spec: &RepoSpec) -> Option<String> {
    // Overrides that redirect or extend git in ways the key cannot capture.
    for var in [
        "GIT_CONFIG_COUNT",
        "GIT_CONFIG_PARAMETERS",
        "GIT_DIR",
        "GIT_WORK_TREE",
        "GIT_COMMON_DIR",
        "GIT_OBJECT_DIRECTORY",
        "GIT_INDEX_FILE",
        "GIT_TEMPLATE_DIR",
    ] {
        if std::env::var_os(var).is_some() {
            return None;
        }
    }

    let mut hasher = DefaultHasher::new();
    feed(&mut hasher, FIXTURE_VERSION);
    feed(&mut hasher, spec.branch);
    feed(&mut hasher, spec.autocrlf_false);
    // The current UTC day: a template lives at most a day.
    let day = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .ok()?
        .as_secs()
        / 86_400;
    feed(&mut hasher, day);

    // The git executable.
    let exe = find_git()?;
    let meta = std::fs::metadata(&exe).ok()?;
    let mtime = meta
        .modified()
        .ok()?
        .duration_since(std::time::UNIX_EPOCH)
        .ok()?
        .as_nanos();
    feed(&mut hasher, exe.to_string_lossy().as_ref());
    feed(&mut hasher, meta.len());
    feed(&mut hasher, mtime);

    // Environment that decides the default branch, the identity of the seed commit or the system
    // layer.
    for var in [
        "GIT_CONFIG_NOSYSTEM",
        "GIT_CONFIG_GLOBAL",
        "GIT_CONFIG_SYSTEM",
        "GIT_AUTHOR_NAME",
        "GIT_AUTHOR_EMAIL",
        "GIT_AUTHOR_DATE",
        "GIT_COMMITTER_NAME",
        "GIT_COMMITTER_EMAIL",
        "GIT_COMMITTER_DATE",
        "GIT_DEFAULT_HASH",
        "GIT_DEFAULT_REF_FORMAT",
        "EMAIL",
    ] {
        feed(
            &mut hasher,
            (
                var,
                std::env::var_os(var).map(|v| v.to_string_lossy().into_owned()),
            ),
        );
    }

    // Global config files.
    let mut files: Vec<PathBuf> = Vec::new();
    if let Some(global) = std::env::var_os("GIT_CONFIG_GLOBAL") {
        files.push(PathBuf::from(global));
    } else {
        let mut homes: Vec<PathBuf> = Vec::new();
        let mut push_env = |name: &str| {
            if let Some(value) = std::env::var_os(name).filter(|value| !value.is_empty()) {
                homes.push(PathBuf::from(value));
            }
        };
        push_env("HOME");
        if cfg!(windows) {
            push_env("USERPROFILE");
            if let (Some(drive), Some(path)) =
                (std::env::var_os("HOMEDRIVE"), std::env::var_os("HOMEPATH"))
            {
                let mut joined = drive;
                joined.push(path);
                homes.push(PathBuf::from(joined));
            }
        }
        for home in &homes {
            files.push(home.join(".gitconfig"));
            files.push(home.join(".config").join("git").join("config"));
        }
        if let Some(xdg) = std::env::var_os("XDG_CONFIG_HOME").filter(|v| !v.is_empty()) {
            files.push(PathBuf::from(xdg).join("git").join("config"));
        }
        if cfg!(windows)
            && let Some(appdata) = std::env::var_os("APPDATA").filter(|v| !v.is_empty())
        {
            files.push(PathBuf::from(appdata).join("Git").join("config"));
        }
    }

    // System config files.
    if std::env::var_os("GIT_CONFIG_NOSYSTEM").is_none() {
        if let Some(system) = std::env::var_os("GIT_CONFIG_SYSTEM") {
            files.push(PathBuf::from(system));
        } else {
            #[allow(unused_mut)]
            let mut exe_dirs: Vec<PathBuf> =
                exe.parent().map(Path::to_path_buf).into_iter().collect();
            #[cfg(unix)]
            {
                // A symlinked git (Homebrew): the real binary's prefix holds the gitconfig.
                if let Some(real) = std::fs::canonicalize(&exe)
                    .ok()
                    .and_then(|real| real.parent().map(Path::to_path_buf))
                    && !exe_dirs.contains(&real)
                {
                    exe_dirs.push(real);
                }
            }
            for dir in &exe_dirs {
                if cfg!(windows) {
                    // Git for Windows: cmd\git.exe and mingw64\bin\git.exe sit one or two levels
                    // under the install root, and `mingw64\etc` holds a layer of its own.
                    for relative in [
                        "../etc/gitconfig",
                        "../../etc/gitconfig",
                        "../mingw64/etc/gitconfig",
                        "../mingw32/etc/gitconfig",
                    ] {
                        files.push(dir.join(relative));
                    }
                } else {
                    // Prefix installs (Homebrew, /usr/local) keep their gitconfig beside bin/.
                    files.push(dir.join("../etc/gitconfig"));
                }
            }
            if cfg!(windows) {
                if let Some(data) = std::env::var_os("PROGRAMDATA").filter(|v| !v.is_empty()) {
                    files.push(PathBuf::from(data).join("Git").join("config"));
                }
            } else {
                files.push(PathBuf::from("/etc/gitconfig"));
            }
        }
    }

    for file in &files {
        hash_config(&mut hasher, file)?;
    }
    Some(format!("{:016x}", hasher.finish()))
}

/// The directory holding the template for `spec`, building it if no process has yet. `None` falls
/// back to the plain build.
fn ensure_template(root: &Path, spec: &RepoSpec) -> Option<PathBuf> {
    let key = template_key(spec)?;
    // Before anything under the root is read: a root that is not ours and private, or a template
    // that is not a finished one of ours, is never copied (its config could run a program).
    if !prepare_root(root) {
        return None;
    }
    let target = root.join(&key);
    if usable_template(&target) {
        return Some(target);
    }
    if std::fs::symlink_metadata(&target).is_ok() {
        // A published key is immutable: it is never renamed aside or deleted here, because a
        // concurrent copy may be reading it. The caller builds plainly.
        return None;
    }

    // Built beside the target and renamed in, so a reader never sees a half-built template.
    let tmp = root.join(format!(".tpl-{}", unique_suffix()));
    build_plain(&tmp, spec);
    if seal_template(&tmp).is_err() {
        discard(&tmp);
        return None;
    }
    match std::fs::rename(&tmp, &target) {
        Ok(()) => {
            prune_old(root, std::time::SystemTime::now());
            Some(target)
        }
        Err(_) if usable_template(&target) => {
            // Lost the race: another builder's template is already in place.
            discard(&tmp);
            Some(target)
        }
        Err(_) => {
            discard(&tmp);
            None
        }
    }
}

/// Whether a root entry's name is one this module creates: a 16-hex-digit key or a `.tpl-` build.
fn is_our_name(name: &str) -> bool {
    name.starts_with(".tpl-") || (name.len() == 16 && name.bytes().all(|b| b.is_ascii_hexdigit()))
}

/// Best-effort removal of root entries last modified over two days before `now`. Only direct
/// children with one of our names that pass `trusted_dir` (a real directory, ours on unix); every
/// error is ignored. Anything younger is left alone, as it may be in use.
fn prune_old(root: &Path, now: std::time::SystemTime) {
    let max_age = std::time::Duration::from_secs(2 * 86_400);
    let Ok(entries) = std::fs::read_dir(root) else {
        return;
    };
    for entry in entries.flatten() {
        let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
            continue;
        };
        let path = entry.path();
        if !is_our_name(&name) || !trusted_dir(&path) {
            continue;
        }
        let Ok(modified) = std::fs::symlink_metadata(&path).and_then(|meta| meta.modified()) else {
            continue;
        };
        if now.duration_since(modified).is_ok_and(|age| age > max_age) {
            let _ = std::fs::remove_dir_all(&path);
        }
    }
}

/// Empties `dest`, which was empty before the copy, so everything in it is ours.
fn clear_dir(dest: &Path) {
    if let Ok(entries) = std::fs::read_dir(dest) {
        for entry in entries.flatten() {
            let path = entry.path();
            let _ = if path.is_dir() {
                std::fs::remove_dir_all(&path)
            } else {
                std::fs::remove_file(&path)
            };
        }
    }
    assert!(
        std::fs::read_dir(dest).is_ok_and(|mut entries| entries.next().is_none()),
        "could not clear a partial template copy from {}",
        dest.display()
    );
}

/// Copies `template` into the empty `dest` and checks the copy lists exactly as `expected` (the
/// marker text read before copying). On any failure or mismatch `dest` is emptied again and
/// `false` is returned.
fn copy_and_verify(template: &Path, expected: &str, dest: &Path) -> bool {
    if std::fs::create_dir_all(dest).is_err() {
        return false;
    }
    if copy_tree(template, dest).is_ok() && listing_text(dest).is_ok_and(|text| text == expected) {
        return true;
    }
    clear_dir(dest);
    false
}

/// Copies the template into `dest` (which must be absent or empty). `false` means nothing usable
/// was produced and `dest` is empty again, so the caller can build plainly.
fn copy_from_template(root: &Path, dest: &Path, spec: &RepoSpec) -> bool {
    if let Ok(mut entries) = std::fs::read_dir(dest)
        && entries.next().is_some()
    {
        return false;
    }
    let Some(template) = ensure_template(root, spec) else {
        return false;
    };
    let Ok(expected) = std::fs::read_to_string(template.join(MARKER)) else {
        return false;
    };
    copy_and_verify(&template, &expected, dest)
}

/// Recursive copy with `std::fs` only. Anything but plain files and directories is an error.
fn copy_tree(from: &Path, to: &Path) -> std::io::Result<()> {
    for entry in std::fs::read_dir(from)? {
        let entry = entry?;
        let name = entry.file_name();
        if name == "index.lock" || name == MARKER {
            continue;
        }
        let kind = entry.file_type()?;
        let target = to.join(&name);
        if kind.is_dir() {
            std::fs::create_dir(&target)?;
            copy_tree(&entry.path(), &target)?;
        } else if kind.is_file() {
            std::fs::copy(entry.path(), &target)?;
        } else {
            return Err(std::io::Error::other("unsupported entry in the template"));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn git_out(dir: &Path, args: &[&str]) -> String {
        let output = Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(args)
            .output()
            .expect("git should start");
        assert!(output.status.success(), "git {args:?} failed");
        String::from_utf8_lossy(&output.stdout).trim().to_owned()
    }

    fn master_spec() -> RepoSpec {
        RepoSpec {
            branch: Some("master"),
            autocrlf_false: true,
        }
    }

    #[test]
    fn committed_repo_matches_the_old_shape() {
        let container = tempfile::tempdir().unwrap();
        let repo = container.path().join("repo");
        committed_repo(&repo, &master_spec());
        assert_eq!(
            git_out(&repo, &["symbolic-ref", "--short", "HEAD"]),
            "master"
        );
        assert_eq!(
            git_out(&repo, &["config", "--local", "user.email"]),
            "test@x"
        );
        assert_eq!(git_out(&repo, &["config", "--local", "user.name"]), "test");
        assert_eq!(
            git_out(&repo, &["config", "--local", "core.autocrlf"]),
            "false"
        );
        assert_eq!(
            std::fs::read(repo.join("seed.txt")).unwrap(),
            b"seed\n".to_vec()
        );
        assert_eq!(git_out(&repo, &["rev-list", "--count", "HEAD"]), "1");
        assert_eq!(git_out(&repo, &["log", "-1", "--format=%s"]), "seed");
        assert_eq!(git_out(&repo, &["status", "--porcelain"]), "");

        // Without the flag the config carries no `core.autocrlf` of its own.
        let plain = container.path().join("plain");
        committed_repo(
            &plain,
            &RepoSpec {
                branch: None,
                autocrlf_false: false,
            },
        );
        let local = Command::new("git")
            .arg("-C")
            .arg(&plain)
            .args(["config", "--local", "--get", "core.autocrlf"])
            .output()
            .unwrap();
        assert!(!local.status.success());
        assert_eq!(git_out(&plain, &["status", "--porcelain"]), "");
    }

    #[test]
    fn building_a_repo_spawns_three_git_processes() {
        let container = tempfile::tempdir().unwrap();
        let before = spawn_count();
        build_plain(&container.path().join("repo"), &master_spec());
        assert_eq!(spawn_count() - before, 3);
    }

    #[test]
    fn a_template_copy_spawns_nothing_and_is_clean() {
        let root = tempfile::tempdir().unwrap();
        let work = tempfile::tempdir().unwrap();
        if template_key(&master_spec()).is_none() {
            eprintln!("git configuration is not summarisable here; template path not exercised");
            return;
        }
        let first = work.path().join("first");
        assert!(copy_from_template(root.path(), &first, &master_spec()));

        let before = spawn_count();
        let second = work.path().join("second");
        assert!(copy_from_template(root.path(), &second, &master_spec()));
        assert_eq!(
            spawn_count() - before,
            0,
            "a template copy must not spawn git"
        );

        assert_eq!(
            git_out(&first, &["rev-parse", "HEAD"]),
            git_out(&second, &["rev-parse", "HEAD"])
        );
        assert_eq!(git_out(&second, &["status", "--porcelain"]), "");
        assert_eq!(git_out(&second, &["rev-list", "--count", "HEAD"]), "1");
        assert_eq!(git_out(&second, &["log", "-1", "--format=%s"]), "seed");
        assert_eq!(
            git_out(&second, &["config", "--local", "user.email"]),
            "test@x"
        );
        assert_eq!(
            git_out(&second, &["config", "--local", "user.name"]),
            "test"
        );

        // The machine-default flavour (no `--initial-branch`) is templated too, under its own key.
        let machine = RepoSpec {
            branch: None,
            autocrlf_false: true,
        };
        assert_ne!(template_key(&machine), template_key(&master_spec()));
        let third = work.path().join("third");
        assert!(copy_from_template(root.path(), &third, &machine));
        let before = spawn_count();
        let fourth = work.path().join("fourth");
        assert!(copy_from_template(root.path(), &fourth, &machine));
        assert_eq!(spawn_count() - before, 0);
        assert_eq!(git_out(&fourth, &["status", "--porcelain"]), "");
    }

    #[test]
    fn racing_builders_converge_on_one_template() {
        let root = tempfile::tempdir().unwrap();
        if template_key(&master_spec()).is_none() {
            eprintln!("git configuration is not summarisable here; template path not exercised");
            return;
        }
        let root_path = root.path().to_path_buf();
        let handles: Vec<_> = (0..4)
            .map(|_| {
                let root = root_path.clone();
                std::thread::spawn(move || ensure_template(&root, &master_spec()))
            })
            .collect();
        let paths: Vec<Option<PathBuf>> = handles
            .into_iter()
            .map(|handle| handle.join().unwrap())
            .collect();
        let first = paths[0].clone().expect("a template path");
        assert!(paths.iter().all(|path| path.as_ref() == Some(&first)));
        assert!(first.join(".git").is_dir());
        let leftovers: Vec<_> = std::fs::read_dir(&root_path)
            .unwrap()
            .flatten()
            .filter(|entry| entry.file_name().to_string_lossy().starts_with(".tpl-"))
            .collect();
        assert!(leftovers.is_empty(), "leftover build dirs: {leftovers:?}");
    }

    #[test]
    fn a_copied_repo_commits_branches_and_resets_normally() {
        let root = tempfile::tempdir().unwrap();
        let work = tempfile::tempdir().unwrap();
        // Two copies, so the second one is certainly a copy and not the build.
        committed_repo_in_for_test(root.path(), &work.path().join("warm"));
        let repo = work.path().join("repo");
        committed_repo_in_for_test(root.path(), &repo);

        assert_eq!(git_out(&repo, &["status", "--porcelain"]), "");
        std::fs::write(repo.join("extra.txt"), "extra\n").unwrap();
        git_out(&repo, &["add", "-A"]);
        git_out(&repo, &["commit", "-q", "-m", "extra"]);
        assert_eq!(git_out(&repo, &["rev-list", "--count", "HEAD"]), "2");
        git_out(&repo, &["branch", "side"]);
        git_out(&repo, &["checkout", "-q", "side"]);
        assert_eq!(git_out(&repo, &["symbolic-ref", "--short", "HEAD"]), "side");
        git_out(&repo, &["reset", "-q", "--hard", "HEAD~1"]);
        assert_eq!(git_out(&repo, &["rev-list", "--count", "HEAD"]), "1");
        assert!(!repo.join("extra.txt").exists());
        assert_eq!(git_out(&repo, &["status", "--porcelain"]), "");
    }

    /// Builds the template once in `root` and returns its directory.
    fn built_template(root: &Path) -> Option<PathBuf> {
        template_key(&master_spec())?;
        Some(ensure_template(root, &master_spec()).expect("a template"))
    }

    /// A damaged template is refused, and the fallback `committed_repo` takes (the plain build,
    /// called directly because `committed_repo` reads the global root) still yields a valid repo.
    fn assert_valid_copy(root: &Path, dest: &Path) {
        assert!(!copy_from_template(root, dest, &master_spec()));
        build_plain(dest, &master_spec());
        assert_eq!(git_out(dest, &["status", "--porcelain"]), "");
        assert_eq!(git_out(dest, &["rev-list", "--count", "HEAD"]), "1");
        assert_eq!(git_out(dest, &["log", "-1", "--format=%s"]), "seed");
    }

    #[test]
    fn a_template_without_its_marker_is_left_alone_and_the_copy_falls_back() {
        let root = tempfile::tempdir().unwrap();
        let work = tempfile::tempdir().unwrap();
        let Some(template) = built_template(root.path()) else {
            return;
        };
        assert!(usable_template(&template));
        std::fs::remove_file(template.join(MARKER)).unwrap();
        assert!(!usable_template(&template));
        assert_valid_copy(root.path(), &work.path().join("repo"));
        assert!(
            !template.join(MARKER).exists(),
            "the bad template was left untouched"
        );
        assert!(!usable_template(&template));
    }

    #[test]
    fn a_template_missing_a_listed_file_is_left_alone_and_the_copy_falls_back() {
        let root = tempfile::tempdir().unwrap();
        let work = tempfile::tempdir().unwrap();
        let Some(template) = built_template(root.path()) else {
            return;
        };
        std::fs::remove_file(template.join(".git").join("HEAD")).unwrap();
        assert!(!usable_template(&template));
        assert_valid_copy(root.path(), &work.path().join("repo"));
        assert!(!template.join(".git").join("HEAD").exists());
        assert!(!usable_template(&template));
    }

    #[test]
    fn a_copy_that_does_not_match_the_marker_falls_back() {
        let root = tempfile::tempdir().unwrap();
        let work = tempfile::tempdir().unwrap();
        let Some(template) = built_template(root.path()) else {
            return;
        };
        let expected = std::fs::read_to_string(template.join(MARKER)).unwrap();

        // The marker lists an entry the tree lacks.
        let missing = work.path().join("missing");
        let lying = format!("{expected}f not-in-the-tree\n");
        assert!(!copy_and_verify(&template, &lying, &missing));
        assert!(std::fs::read_dir(&missing).unwrap().next().is_none());

        // The tree holds an entry the marker does not list: usable_template cannot see it, the
        // post-copy check does, and the repo is still valid through the plain build.
        std::fs::write(template.join("extra.txt"), "x").unwrap();
        assert!(usable_template(&template));
        let extra = work.path().join("extra");
        assert!(!copy_from_template(root.path(), &extra, &master_spec()));
        assert!(std::fs::read_dir(&extra).unwrap().next().is_none());
        assert_valid_copy_via_fallback(root.path(), &work.path().join("repo"));
    }

    /// `committed_repo`'s path: the copy is refused, the plain build yields a valid repo.
    fn assert_valid_copy_via_fallback(root: &Path, dest: &Path) {
        committed_repo_in_for_test(root, dest);
        assert_eq!(git_out(dest, &["status", "--porcelain"]), "");
        assert_eq!(git_out(dest, &["rev-list", "--count", "HEAD"]), "1");
        assert!(!dest.join("extra.txt").exists());
    }

    #[test]
    fn pruning_removes_only_old_entries_with_our_names() {
        let root = tempfile::tempdir().unwrap();
        for name in [".tpl-a", "0123456789abcdef", "keep-me"] {
            std::fs::create_dir(root.path().join(name)).unwrap();
        }
        std::fs::write(root.path().join(".tpl-file"), "x").unwrap();

        // Nothing is two days old yet.
        prune_old(root.path(), std::time::SystemTime::now());
        assert_eq!(std::fs::read_dir(root.path()).unwrap().count(), 4);

        let later = std::time::SystemTime::now() + std::time::Duration::from_secs(3 * 86_400);
        prune_old(root.path(), later);
        assert!(!root.path().join(".tpl-a").exists());
        assert!(!root.path().join("0123456789abcdef").exists());
        assert!(root.path().join("keep-me").exists());
        assert!(
            root.path().join(".tpl-file").exists(),
            "files are not pruned"
        );
    }

    #[test]
    fn a_planted_git_directory_is_never_copied() {
        let root = tempfile::tempdir().unwrap();
        let work = tempfile::tempdir().unwrap();
        let Some(key) = template_key(&master_spec()) else {
            return;
        };
        let planted = root.path().join(&key).join(".git");
        std::fs::create_dir_all(&planted).unwrap();
        std::fs::write(planted.join("config"), "[core]\n\tfsmonitor = evil\n").unwrap();
        let repo = work.path().join("repo");
        assert_valid_copy(root.path(), &repo);
        let config = std::fs::read_to_string(repo.join(".git").join("config")).unwrap();
        assert!(!config.contains("fsmonitor"), "{config}");
    }

    #[test]
    fn a_marker_cannot_point_outside_the_template() {
        let root = tempfile::tempdir().unwrap();
        let Some(template) = built_template(root.path()) else {
            return;
        };
        let marker = template.join(MARKER);
        let mut text = std::fs::read_to_string(&marker).unwrap();
        text.push_str("f ../escape\n");
        std::fs::write(&marker, text).unwrap();
        assert!(!usable_template(&template));
    }

    #[cfg(unix)]
    #[test]
    fn an_untrusted_root_is_refused_even_when_a_template_is_in_it() {
        use std::os::unix::fs::PermissionsExt;
        let root = tempfile::tempdir().unwrap();
        let work = tempfile::tempdir().unwrap();
        let Some(template) = built_template(root.path()) else {
            return;
        };
        assert!(ensure_template(root.path(), &master_spec()).is_some());

        // Group-writable: another member of the group could have planted the template.
        std::fs::set_permissions(root.path(), std::fs::Permissions::from_mode(0o770)).unwrap();
        assert!(ensure_template(root.path(), &master_spec()).is_none());
        assert!(!copy_from_template(
            root.path(),
            &work.path().join("group"),
            &master_spec()
        ));
        std::fs::set_permissions(root.path(), std::fs::Permissions::from_mode(0o707)).unwrap();
        assert!(ensure_template(root.path(), &master_spec()).is_none());
        std::fs::set_permissions(root.path(), std::fs::Permissions::from_mode(0o700)).unwrap();

        // A group-writable template inside a good root.
        std::fs::set_permissions(&template, std::fs::Permissions::from_mode(0o775)).unwrap();
        assert!(!usable_template(&template));
        std::fs::set_permissions(&template, std::fs::Permissions::from_mode(0o700)).unwrap();
        assert!(usable_template(&template));

        // A symlink standing in for the root.
        let link = work.path().join("link");
        std::os::unix::fs::symlink(root.path(), &link).unwrap();
        assert!(ensure_template(&link, &master_spec()).is_none());
        // Foreign ownership is checked by the same `trusted_dir`; a test needs chown, which only
        // root has, so it is not exercised here.
    }

    /// `committed_repo` against a private template root.
    fn committed_repo_in_for_test(root: &Path, dest: &Path) {
        if !copy_from_template(root, dest, &master_spec()) {
            build_plain(dest, &master_spec());
        }
    }
}
