//! Spawning git under a deadline: the operation budget, the spawn and in-flight counters, stale `index.lock` removal, `run_git` and what a command printed.

use super::*;

/// The budget for one whole queued operation — every git command it runs, added together.
///
/// Per operation, not per command: a merge runs about a dozen git invocations, and a per-command
/// ceiling this size would let one operation hold the repository's only slot for most of an hour.
pub const OPERATION_TIMEOUT: Duration = Duration::from_secs(300);

/// How much of a command's output is kept for the row.
pub(super) const OUTPUT_TAIL_BYTES: usize = 8 * 1024;

/// How many git processes this crate has spawned against each repository.
///
/// A test seam: a cost (spawn count) is not observable in an answer. Keyed by the repository path as
/// passed, not canonicalised, and never one global counter, since the suite runs in parallel.
#[cfg(any(test, feature = "testkit"))]
pub mod spawns {
    use std::collections::HashMap;
    use std::path::{Path, PathBuf};
    use std::sync::{LazyLock, Mutex};

    static COUNTS: LazyLock<Mutex<HashMap<PathBuf, usize>>> =
        LazyLock::new(|| Mutex::new(HashMap::new()));

    pub(super) fn record(repo: &Path) {
        *COUNTS
            .lock()
            .expect("the spawn counter is only ever held for one insert")
            .entry(repo.to_path_buf())
            .or_default() += 1;
    }

    /// How many git processes this crate has tried to start against `repo` since the daemon began.
    ///
    /// Counts attempts, not successes; read before and after rather than against zero.
    pub fn against(repo: &Path) -> usize {
        COUNTS
            .lock()
            .expect("the spawn counter is only ever held for one read")
            .get(repo)
            .copied()
            .unwrap_or(0)
    }
}

/// How many [`run_git`] processes are alive against each repository path, so a timeout can tell
/// whether the `index.lock` it finds was left by the process it just killed or is held by a sibling
/// that is still working.
pub(super) mod in_flight {
    use std::collections::HashMap;
    use std::path::{Path, PathBuf};
    use std::sync::{LazyLock, Mutex};

    static LIVE: LazyLock<Mutex<HashMap<PathBuf, usize>>> =
        LazyLock::new(|| Mutex::new(HashMap::new()));

    /// Counts one process against `repo` for as long as it is held.
    pub(in crate::execution::git_exec) struct Guard(PathBuf);

    impl Guard {
        pub(in crate::execution::git_exec) fn enter(repo: &Path) -> Self {
            *LIVE
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .entry(repo.to_path_buf())
                .or_default() += 1;
            Guard(repo.to_path_buf())
        }
    }

    impl Drop for Guard {
        fn drop(&mut self) {
            let mut live = LIVE.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            if let Some(count) = live.get_mut(&self.0) {
                *count = count.saturating_sub(1);
                if *count == 0 {
                    live.remove(&self.0);
                }
            }
        }
    }

    pub(in crate::execution::git_exec) fn any(repo: &Path) -> bool {
        LIVE.lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .get(repo)
            .is_some_and(|count| *count > 0)
    }
}

/// Whether a git command with this argv can have been holding `index.lock` when it was killed.
///
/// `fetch`, `push`, `ls-remote` and `clone` never take it, so a lock found after one of them
/// belongs to somebody else and must not be deleted. Only the subcommand is looked at, after the
/// global options (`-c key=value`, `-C dir`).
pub(super) fn may_have_held_index_lock(args: &[&OsStr]) -> bool {
    let mut iter = args.iter().map(|argument| argument.to_string_lossy());
    while let Some(argument) = iter.next() {
        match argument.as_ref() {
            "-c" | "-C" => {
                iter.next();
            }
            option if option.starts_with('-') => {}
            subcommand => {
                return !matches!(subcommand, "fetch" | "push" | "ls-remote" | "clone");
            }
        }
    }
    true
}

/// Whether a git command with this argv can have been holding `config.lock` when it was killed.
///
/// Only a subcommand that writes config does: `config` without a read-only flag, and `branch` with
/// `--set-upstream-to` / `-u` / `--unset-upstream`. Looked at after the global options
/// (`-c key=value`, `-C dir`).
pub(super) fn may_have_held_config_lock(args: &[&OsStr]) -> bool {
    let mut iter = args.iter().map(|argument| argument.to_string_lossy());
    while let Some(argument) = iter.next() {
        match argument.as_ref() {
            "-c" | "-C" => {
                iter.next();
            }
            option if option.starts_with('-') => {}
            "config" => {
                return !iter.any(|rest| {
                    matches!(
                        rest.as_ref(),
                        "--get"
                            | "--get-all"
                            | "--get-regexp"
                            | "--get-urlmatch"
                            | "--get-color"
                            | "--get-colorbool"
                            | "--list"
                            | "-l"
                    )
                });
            }
            "branch" => {
                return iter.any(|rest| {
                    rest.starts_with("--set-upstream-to")
                        || rest == "--unset-upstream"
                        || rest == "-u"
                });
            }
            _ => return false,
        }
    }
    false
}

/// Removes the `index.lock` a timed-out git was killed holding, when nothing of ours still runs there.
///
/// A killed git never deletes its lock, which would wedge every later index-touching command in
/// that checkout. Removed only when no other `run_git` is alive against the path; best effort.
pub(super) async fn remove_stale_index_lock(repo: &Path) {
    remove_stale_lock(repo, "index.lock").await;
}

/// Removes the `config.lock` a timed-out config-writing git was killed holding; same guard as
/// [`remove_stale_index_lock`]. `--git-path` resolves it in the common dir, shared by worktrees.
pub(super) async fn remove_stale_config_lock(repo: &Path) {
    remove_stale_lock(repo, "config.lock").await;
}

async fn remove_stale_lock(repo: &Path, name: &str) {
    if in_flight::any(repo) {
        return;
    }
    let mut command = crate::execution::worktree::git();
    command
        .arg("-C")
        .arg(repo)
        .args(["rev-parse", "--git-path", name])
        .stdin(std::process::Stdio::null())
        .kill_on_drop(true);
    let Ok(Ok(output)) = tokio::time::timeout(Duration::from_secs(10), command.output()).await
    else {
        return;
    };
    if !output.status.success() {
        return;
    }
    let reported = String::from_utf8_lossy(&output.stdout).trim().to_owned();
    if reported.is_empty() {
        return;
    }
    // `--git-path` answers relative to the directory git was pointed at unless it is absolute.
    let lock = Path::new(&reported);
    let lock = if lock.is_absolute() {
        lock.to_path_buf()
    } else {
        repo.join(lock)
    };
    if in_flight::any(repo) {
        return;
    }
    match tokio::fs::remove_file(&lock).await {
        Ok(()) => tracing::warn!(
            path = %lock.display(),
            "removed the {name} a timed-out git left behind"
        ),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => tracing::warn!(
            path = %lock.display(),
            %error,
            "could not remove the {name} a timed-out git left behind"
        ),
    }
}

/// How long a *finished* git command is given to finish emptying its pipes.
///
/// Its own budget: EOF needs every holder of the write end to close it, and `push` hands it to ssh
/// and a credential helper. Whatever still holds the pipe after this is killed with the tree.
pub(super) const DRAIN_GRACE: Duration = Duration::from_secs(5);

/// `Debug` because the deadline test's `expect_err` needs the `Ok` side printable, and every
/// caller of `run_git` is a `Result` whose failure a test will want to read.
#[derive(Debug)]
pub struct CommandResult {
    pub exit_code: Option<i32>,
    /// Standard output only, untruncated — callers parse object ids and porcelain out of this.
    pub stdout: String,
    /// stdout then stderr, kept to the last `OUTPUT_TAIL_BYTES` and marked when that clipped it.
    /// What the row records — see `tail` for why the diagnostic goes last.
    pub output_tail: String,
}

impl CommandResult {
    pub fn succeeded(&self) -> bool {
        self.exit_code == Some(0)
    }
}

/// The environment variable that says "the queue is doing this", read by `.githooks/`.
///
/// A convention between the daemon and the hooks, not a security boundary: anything that can run git
/// can set it. The gate that governs an agent is `hooks::session_git_decision`.
pub const QUEUE_MARKER: &str = "NUCLEOS_QUEUE_EXEC";

/// Runs one git command in `repo` and returns how it ended.
///
/// `Err` means "we could not find out" (git would not start, or the deadline passed); a non-zero
/// exit is `Ok`, since a conflicted merge arrives that way. A deadline kills the whole process tree,
/// not just git, and the pipes get their own `DRAIN_GRACE` afterwards. `GIT_TERMINAL_PROMPT=0` and a
/// closed stdin make a credential prompt fail at once; an ssh passphrase prompt still blocks until
/// the deadline. Production callers go through `git` and its siblings, which refuse an already-spent
/// budget before a child is spawned.
pub async fn run_git(
    repo: &Path,
    args: &[&OsStr],
    timeout: Duration,
) -> Result<CommandResult, String> {
    let mut command = crate::execution::worktree::git();
    command
        .arg("-C")
        .arg(repo)
        .args(args)
        .env("GIT_TERMINAL_PROMPT", "0")
        // Marks every git process the queue itself runs, so `.githooks/` can tell the queue's own
        // merge from one made by hand. Set at the single place every git process in this crate goes
        // through, so no caller can forget it.
        .env(QUEUE_MARKER, "1")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true);
    crate::process_tree::spawn_in_own_group(&mut command);

    // Counted at the one place every git process in this crate goes through, rather than in the
    // module whose cost is being asserted, so a refactor moving a call cannot take the count with it.
    #[cfg(any(test, feature = "testkit"))]
    spawns::record(repo);

    let live = in_flight::Guard::enter(repo);
    let mut child = command
        .spawn()
        .map_err(|error| format!("could not run git: {error}"))?;

    // Declared AFTER the child so it drops FIRST, while tokio's handle still pins the pid — the
    // invariant `TreeKiller` documents, and the only thing that keeps the pid it names ours.
    let mut killer = child.id().map(crate::process_tree::TreeKiller::new);

    let stdout_bytes = Arc::new(Mutex::new(Vec::new()));
    let stderr_bytes = Arc::new(Mutex::new(Vec::new()));
    let stdout_task = tokio::spawn(drain_pipe(
        child.stdout.take().expect("stdout was piped"),
        Arc::clone(&stdout_bytes),
    ));
    let stderr_task = tokio::spawn(drain_pipe(
        child.stderr.take().expect("stderr was piped"),
        Arc::clone(&stderr_bytes),
    ));

    let status = match tokio::time::timeout(timeout, child.wait()).await {
        // Deliberately NOT disarming here, for the reason `gate.rs` gives at the same point: the
        // direct child exiting says nothing about whether its pipes are closed.
        Ok(Ok(status)) => status,
        Ok(Err(error)) => {
            if let Some(killer) = killer.as_mut() {
                killer.kill_now();
            }
            return Err(format!("could not run git: {error}"));
        }
        Err(_) => {
            // The tree goes down HERE rather than at drop, because `child` is still alive at this
            // point and its handle is what stops the pid being reused under the killer.
            if let Some(killer) = killer.as_mut() {
                killer.kill_now();
            }
            let _ = child.kill().await;
            let _ = child.wait().await;
            stdout_task.abort();
            stderr_task.abort();
            // The process is gone, so this one no longer counts — and a kill mid-write leaves its
            // `index.lock` behind, which would wedge every later command in this checkout.
            drop(live);
            if may_have_held_index_lock(args) {
                remove_stale_index_lock(repo).await;
            }
            if may_have_held_config_lock(args) {
                remove_stale_config_lock(repo).await;
            }
            return Err(format!(
                "git {} timed out after {timeout:?}",
                rendered(args)
            ));
        }
    };

    let drained = async {
        for task in [stdout_task, stderr_task] {
            match task.await {
                Ok(Ok(())) => {}
                Ok(Err(error)) => return Err(format!("could not read git's output: {error}")),
                Err(error) => return Err(format!("git's output task failed: {error}")),
            }
        }
        Ok(())
    };
    match tokio::time::timeout(DRAIN_GRACE, drained).await {
        Ok(Ok(())) => {
            if let Some(killer) = killer.as_mut() {
                // Both pipes are drained, so nothing in flight is lost: take down anything git left
                // in the tree (a background helper) instead of letting it outlive the command.
                killer.reap();
            }
        }
        Ok(Err(reason)) => return Err(reason),
        // The exit code survives a stuck drain: git ran and said how it ended, and only the tail is
        // short. `gate.rs` makes the same call about the same situation. The killer stays ARMED, so
        // dropping it takes the leftover holder of the pipe down on the way out.
        Err(_) => tracing::warn!(
            command = %rendered(args),
            "git's output did not finish draining; reporting the result with a truncated tail"
        ),
    }

    let stdout = std::mem::take(&mut *stdout_bytes.lock().expect("output buffer is not poisoned"));
    let stderr = std::mem::take(&mut *stderr_bytes.lock().expect("output buffer is not poisoned"));
    Ok(CommandResult {
        exit_code: status.code(),
        stdout: String::from_utf8_lossy(&stdout).into_owned(),
        output_tail: tail(&stdout, &stderr),
    })
}

/// Reads one pipe to EOF into a buffer the caller keeps, so a drain that has to be abandoned still
/// leaves behind what it managed to read. Uses a `std::sync::Mutex` taken per chunk and never held
/// across an `await`.
pub(super) async fn drain_pipe<R: tokio::io::AsyncRead + Unpin>(
    mut reader: R,
    into: Arc<Mutex<Vec<u8>>>,
) -> std::io::Result<()> {
    use tokio::io::AsyncReadExt;
    let mut chunk = [0_u8; 8192];
    loop {
        let read = reader.read(&mut chunk).await?;
        if read == 0 {
            return Ok(());
        }
        into.lock()
            .expect("output buffer is not poisoned")
            .extend_from_slice(&chunk[..read]);
    }
}

/// The argv as a human reads it, for a message about a command that produced no output because it
/// never finished.
pub(super) fn rendered(args: &[&OsStr]) -> String {
    args.iter()
        .map(|argument| argument.to_string_lossy().into_owned())
        .collect::<Vec<_>>()
        .join(" ")
}

/// stderr **last**, because this keeps a tail and a tail drops what comes first.
///
/// git's `fatal:`/`CONFLICT` line is the row's only diagnostic; when stderr alone overruns the
/// ceiling, its END is kept.
pub(super) fn tail(stdout: &[u8], stderr: &[u8]) -> String {
    let mut combined = String::from_utf8_lossy(stdout).into_owned();
    if !combined.is_empty() && !stderr.is_empty() {
        combined.push('\n');
    }
    combined.push_str(&String::from_utf8_lossy(stderr));
    if combined.len() <= OUTPUT_TAIL_BYTES {
        return combined;
    }
    // Slicing a `String` off a byte offset panics mid-character, and lossy conversion guarantees
    // valid UTF-8 but says nothing about where the boundaries fall.
    let wanted = combined.len() - OUTPUT_TAIL_BYTES;
    let start = (wanted..combined.len())
        .find(|index| combined.is_char_boundary(*index))
        .unwrap_or(combined.len());
    // The same marker `gate.rs`'s `TailBuffer::render` prepends, spelled identically on purpose: a
    // bare 8 KiB cannot be told apart from the tail of a 2 MB one, and two spellings of the same
    // notice would make the row harder to read than one.
    format!("…[output truncated; showing tail]\n{}", &combined[start..])
}

#[cfg(test)]
mod config_lock_tests {
    use super::*;
    use std::ffi::OsString;

    fn held(parts: &[&str]) -> bool {
        let owned: Vec<OsString> = parts.iter().map(OsString::from).collect();
        let refs: Vec<&OsStr> = owned.iter().map(|a| a.as_os_str()).collect();
        may_have_held_config_lock(&refs)
    }

    #[test]
    fn a_config_write_may_hold_the_config_lock_and_a_read_does_not() {
        assert!(held(&["config", "user.name", "x"]));
        assert!(held(&["-c", "a.b=1", "config", "--unset", "a.b"]));
        assert!(!held(&["config", "--get", "user.name"]));
        assert!(!held(&["config", "--get-all", "remote.origin.fetch"]));
        assert!(!held(&["config", "--list"]));
        assert!(!held(&["config", "-l"]));
        assert!(!held(&["config", "--get-regexp", "^remote"]));
        assert!(!held(&["config", "--get-urlmatch", "http", "https://x"]));
    }

    #[test]
    fn only_the_upstream_forms_of_branch_write_config() {
        assert!(held(&["branch", "--set-upstream-to=origin/main"]));
        assert!(held(&["branch", "--set-upstream-to", "origin/main"]));
        assert!(held(&["branch", "-u", "origin/main"]));
        assert!(held(&["-C", "dir", "branch", "--unset-upstream"]));
        assert!(!held(&["branch"]));
        assert!(!held(&["branch", "--list"]));
    }

    #[test]
    fn other_subcommands_never_hold_the_config_lock() {
        assert!(!held(&["fetch", "origin"]));
        assert!(!held(&["reset", "--hard"]));
        assert!(!held(&["merge", "config"]));
        assert!(!held(&[]));
    }

    #[tokio::test]
    async fn a_running_sibling_keeps_the_config_lock_in_place() {
        let dir = std::env::temp_dir().join(format!("nucleos-cfglock-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("create dir");
        let lock = dir.join("config.lock");
        std::fs::write(&lock, "").expect("plant lock");
        let _sibling = in_flight::Guard::enter(&dir);
        remove_stale_config_lock(&dir).await;
        assert!(lock.exists(), "a live sibling's config.lock was removed");
        drop(_sibling);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
