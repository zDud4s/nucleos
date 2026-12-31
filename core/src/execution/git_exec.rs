//! §spec fila-vcs
//!
//! Running git for the queue: argv, a deadline, and what it printed.
//!
//! Separate from `vcs.rs` because this is process transport and that is a queue —
//! `gate.rs` and `transcribe.rs` are each their own module for the same reason. Nothing here knows
//! what a request is or when it may run; it takes a repository, an argv and a deadline.

// `Outcome` comes from `vcs.rs`, and that is the right direction of dependency: `git_exec` produces
// outcomes for the queue to record, and knows nothing about rows, claims or ordering.
use crate::execution::vcs::Outcome;
use std::ffi::OsStr;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

mod changed;
mod clean_move;
mod compute;
mod discard;
mod executor;
#[cfg(any(test, feature = "testkit"))]
mod fixture;
mod green;
mod key_gate;
mod landed;
mod map_claims;
mod map_conflict;
mod marker_scan;
mod ops;
pub mod proven;
mod publish;
mod repo;
mod resolution;
mod squash;
mod squash_subject;
mod stale_locks;
mod steps;
mod transport;
mod worktrees;

pub use self::changed::*;
use self::clean_move::*;
pub use self::compute::*;
pub use self::executor::*;
use self::green::*;
pub(crate) use self::key_gate::refusal_against as key_refusal;
use self::key_gate::refuse_merge;
pub use self::landed::*;
use self::map_claims::*;
pub use self::map_conflict::*;
pub(crate) use self::marker_scan::conflict_block_files;
use self::marker_scan::*;
use self::ops::*;
pub use self::publish::*;
pub use self::repo::*;
pub use self::resolution::*;
use self::squash::*;
pub use self::steps::*;
pub use self::transport::*;
pub use self::worktrees::*;

// `pub` on the TEST module only, so nothing about this module's production surface widens.
// `vcs.rs`'s end-to-end test needs a real repository with a branch to merge, and sharing these
// helpers keeps one definition of what a test repository looks like.
/// Fixtures the test module below uses and the binary's tests (`http.rs`) reach for too —
/// lifted out of `mod tests` by the lib/bin split so the `testkit` feature can expose them.
#[cfg(any(test, feature = "testkit"))]
#[allow(unused_imports)]
pub mod testkit {
    use super::*;
    use std::ffi::{OsStr, OsString};
    use std::path::{Path, PathBuf};
    use std::process::Command;

    pub use super::fixture::{RepoSpec, committed_repo, spawn_count};

    pub fn git_ok(dir: &Path, args: &[&OsStr]) -> bool {
        Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(args)
            .status()
            .expect("git should start")
            .success()
    }

    /// Cargo cannot link under a path containing a space, and the daemon refuses such a worktree
    /// root for the same reason (`worktree.rs:107-111`) — so a tempdir under the checkout, not the
    /// system temp directory, which on Windows is routinely under `C:\Users\Some Name\`.
    pub fn space_free_tempdir(prefix: &str) -> tempfile::TempDir {
        let base = space_free_tempdir_base();
        assert!(
            !base.to_string_lossy().contains(' '),
            "test checkout must have a space-free path"
        );
        tempfile::Builder::new()
            .prefix(prefix)
            .tempdir_in(base)
            .expect("create space-free tempdir")
    }

    pub fn space_free_tempdir_base() -> PathBuf {
        let current = || std::env::current_dir().expect("resolve current directory");
        if !cfg!(windows) {
            return current();
        }
        let scratch = crate::tree_job::open::dev_home()
            .join("scratch")
            .join("test-tmp");
        if !scratch.to_string_lossy().contains(' ') && std::fs::create_dir_all(&scratch).is_ok() {
            scratch
        } else {
            current()
        }
    }

    /// `pub` for `runs.rs`, which needs a real repository to test the approval path against —
    /// the same reason `space_free_tempdir` above is.
    pub fn initialize_repo(repo: &Path) {
        // `autocrlf_false` is not optional here: tests assert a checked-out file's bytes, and
        // `core.autocrlf` is `true` from the system config on a default Windows install, so a byte
        // comparison would fail. The branch stays the machine's `init.defaultBranch`, as before.
        committed_repo(
            repo,
            &RepoSpec {
                branch: None,
                autocrlf_false: true,
            },
        );
    }

    pub fn init_contained_repo(prefix: &str) -> (tempfile::TempDir, PathBuf) {
        let container = space_free_tempdir(prefix);
        let repo = container.path().join("repo");
        initialize_repo(&repo);
        (container, repo)
    }

    /// `master` with a `feat/x` that touched one file, and back on `master`. Every test in this task
    /// starts here.
    pub fn repo_with_a_branch_to_merge(prefix: &str) -> (tempfile::TempDir, PathBuf) {
        let container = space_free_tempdir(prefix);
        let repo = container.path().join("repo");
        committed_repo(
            &repo,
            &RepoSpec {
                branch: Some("master"),
                autocrlf_false: true,
            },
        );
        assert!(git_ok(
            &repo,
            &[
                OsStr::new("checkout"),
                OsStr::new("-b"),
                OsStr::new("feat/x")
            ]
        ));
        std::fs::write(repo.join("feature.txt"), "from the branch\n").expect("write");
        assert!(git_ok(&repo, &[OsStr::new("add"), OsStr::new("-A")]));
        assert!(git_ok(
            &repo,
            &[
                OsStr::new("commit"),
                OsStr::new("-m"),
                OsStr::new("feature")
            ]
        ));
        assert!(git_ok(
            &repo,
            &[OsStr::new("checkout"), OsStr::new("master")]
        ));
        (container, repo)
    }
}

#[cfg(test)]
pub mod tests {
    // A process-wide guard held across awaits on purpose: it serialises mutation of the shared
    // NUCLEOS_WORKTREE_ROOT override, and there is no multi-thread runtime here to starve.
    #![allow(clippy::await_holding_lock)]

    mod land_rule;

    pub use super::testkit::*;
    use super::*;
    use std::ffi::{OsStr, OsString};
    // `Path` explicitly, not via `use super::*`: at Step 1 this file contains nothing BUT this
    // module, so the glob imports nothing and the helpers below would not resolve it.
    use std::path::{Path, PathBuf};
    use std::process::Command;

    /// The merge for a test that asks nothing about the test map's audit.
    async fn compute_merge(
        project_root: &Path,
        source: &str,
        target: &str,
        deadline: std::time::Instant,
    ) -> Result<Computed, Outcome> {
        super::compute::compute_merge(project_root, source, target, deadline, &mut None).await
    }

    pub struct WorktreeRootEnv {
        previous: Option<OsString>,
    }

    impl WorktreeRootEnv {
        // `pub` on the associated function as well as the struct: the struct alone gives
        // `error[E0624]: associated function 'set' is private` at `vcs.rs`'s call site.
        pub fn set(path: &Path) -> Self {
            let previous = std::env::var_os("NUCLEOS_WORKTREE_ROOT");
            unsafe {
                std::env::set_var("NUCLEOS_WORKTREE_ROOT", path);
            }
            Self { previous }
        }
    }

    impl Drop for WorktreeRootEnv {
        fn drop(&mut self) {
            unsafe {
                match &self.previous {
                    Some(value) => std::env::set_var("NUCLEOS_WORKTREE_ROOT", value),
                    None => std::env::remove_var("NUCLEOS_WORKTREE_ROOT"),
                }
            }
        }
    }

    pub fn sha_of(repo: &Path, revision: &str) -> String {
        let output = Command::new("git")
            .arg("-C")
            .arg(repo)
            .args(["rev-parse", revision])
            .output()
            .expect("git should start");
        assert!(output.status.success(), "rev-parse {revision} failed");
        String::from_utf8(output.stdout)
            .expect("utf-8")
            .trim()
            .to_owned()
    }

    /// Asserts that `commit` is one single-parent squash landing of `tip`: it carries the
    /// `Landed-Tip` trailer and its tree is the tree of `tip` (the landed tip is not an ancestor).
    pub fn assert_squash_landing(repo: &Path, commit: &str, tip: &str) {
        let parents = Command::new("git")
            .arg("-C")
            .arg(repo)
            .args(["rev-list", "--parents", "-n", "1", commit])
            .output()
            .expect("git should start");
        let parents = String::from_utf8_lossy(&parents.stdout).into_owned();
        assert_eq!(
            parents.split_whitespace().count(),
            2,
            "a squash landing has exactly one parent: {parents}"
        );
        let trailer = Command::new("git")
            .arg("-C")
            .arg(repo)
            .args([
                "log",
                "-1",
                "--format=%(trailers:key=Landed-Tip,valueonly)",
                commit,
            ])
            .output()
            .expect("git should start");
        assert_eq!(String::from_utf8_lossy(&trailer.stdout).trim(), tip);
        assert_eq!(
            sha_of(repo, &format!("{commit}^{{tree}}")),
            sha_of(repo, &format!("{tip}^{{tree}}")),
            "the landing's tree is the branch result"
        );
    }

    /// A fresh operation budget. The functions under test take a deadline rather than a duration —
    /// the budget is for the whole operation, not for each git command inside it.
    fn deadline() -> std::time::Instant {
        std::time::Instant::now() + LOADED_MACHINE_BUDGET
    }

    /// The whole-operation budget the hook tests give the executor: a hang guard, not a speed check.
    /// `OPERATION_TIMEOUT` (300s) is the production default, and a gate run that stalls the machine
    /// has used it up before the final `merge --ff-only` ("timed out after 14s", test ran 321s).
    const LOADED_MACHINE_BUDGET: Duration = Duration::from_secs(1800);

    #[tokio::test]
    async fn a_git_command_reports_what_it_printed_and_how_it_exited() {
        let (_container, repo) = init_contained_repo("nucleos-gitexec-ok-");

        let result = run_git(
            &repo,
            &[OsStr::new("rev-parse"), OsStr::new("HEAD")],
            OPERATION_TIMEOUT,
        )
        .await
        .expect("git should run");

        assert!(result.succeeded());
        assert_eq!(result.stdout.trim().len(), 40, "a full object id");
    }

    /// A git command that exits non-zero is an answer, not an error of this call — the same
    /// distinction `VcsExecutor::execute` is documented around. An `Err` here would make a
    /// conflicted merge indistinguishable from git failing to start.
    #[tokio::test]
    async fn a_failing_git_command_is_a_result_rather_than_an_error() {
        let (_container, repo) = init_contained_repo("nucleos-gitexec-fail-");

        let result = run_git(
            &repo,
            &[OsStr::new("rev-parse"), OsStr::new("no-such-ref")],
            OPERATION_TIMEOUT,
        )
        .await
        .expect("git ran; it merely refused");

        assert!(!result.succeeded());
        assert!(
            !result.output_tail.is_empty(),
            "what git said is the only diagnostic the row will carry"
        );
        // Pins the WIRING, not just `tail`'s own contract: the streams have to reach it in the
        // order that keeps the diagnostic when a noisier command overruns the ceiling.
        let printed = result
            .output_tail
            .find("no-such-ref")
            .expect("what git printed belongs in the tail");
        let diagnostic = result
            .output_tail
            .find("fatal:")
            .expect("git's diagnostic belongs in the tail");
        assert!(
            printed < diagnostic,
            "stderr goes last, so a truncation drops stdout first; got: {}",
            result.output_tail
        );
    }

    /// A git killed at its deadline never deletes its `index.lock`, and the next `reset --hard` in
    /// that checkout then fails for ever. The lock planted here stands in for the one the killed
    /// process left; with nothing else of ours running there, the timeout takes it away.
    #[tokio::test]
    async fn a_timed_out_git_does_not_leave_its_index_lock_behind() {
        let (_container, repo) = init_contained_repo("nucleos-gitexec-lock-");
        let lock = repo.join(".git").join("index.lock");
        std::fs::write(&lock, "").expect("plant the stale lock");

        let error = run_git(
            &repo,
            &[
                OsStr::new("-c"),
                OsStr::new("alias.nap=!sleep 30"),
                OsStr::new("nap"),
            ],
            std::time::Duration::ZERO,
        )
        .await
        .expect_err("the deadline has already passed");

        assert!(error.contains("timed out"), "got: {error}");
        assert!(
            !lock.exists(),
            "the timed-out git's index.lock was left behind"
        );
    }

    /// On Windows the gate (`scripts/gates.sh`) points TEMP/TMP/TMPDIR at `<dev home>\scratch\test-tmp`
    /// (Defender-excluded), the same directory `space_free_tempdir` uses. Only checked when the run
    /// came through the gate (it exports `NUCLEOS_TEST_TMP_SET=1`); a bare `cargo test` keeps %TEMP%.
    #[cfg(windows)]
    #[test]
    fn windows_test_temp_dir_is_under_dev_home_scratch() {
        if std::env::var_os("NUCLEOS_TEST_TMP_SET").is_none() {
            return;
        }
        let expected = crate::tree_job::open::dev_home()
            .join("scratch")
            .join("test-tmp");
        let norm = |p: &Path| {
            p.to_string_lossy()
                .trim_end_matches(['\\', '/'])
                .replace('/', "\\")
                .to_lowercase()
        };
        assert_eq!(norm(&std::env::temp_dir()), norm(&expected));
        assert_eq!(norm(&space_free_tempdir_base()), norm(&expected));
    }

    /// `NUCLEOS_WORKTREE_ROOT` makes every project share one parent, so two projects whose leaf
    /// directory is `app` must still get different integration directories.
    #[test]
    fn two_projects_with_the_same_leaf_name_get_distinct_integration_worktrees() {
        let first = integration_worktree(Path::new("/work/one/app"));
        let second = integration_worktree(Path::new("/work/two/app"));
        assert_ne!(first.file_name(), second.file_name());
        assert_eq!(first, integration_worktree(Path::new("/work/one/app")));
    }

    /// A fetch or push never takes the index lock, so a lock present after its timeout is somebody
    /// else's and stays; an index-touching command's timeout still clears it.
    #[test]
    fn a_network_timeout_is_not_taken_for_a_killed_index_writer() {
        let argv = |parts: &[&str]| parts.iter().map(OsString::from).collect::<Vec<_>>();
        let held = |parts: &[&str]| {
            let owned = argv(parts);
            let refs: Vec<&OsStr> = owned.iter().map(|a| a.as_os_str()).collect();
            super::transport::may_have_held_index_lock(&refs)
        };
        assert!(!held(&["fetch", "origin"]));
        assert!(!held(&["-c", "http.x=1", "push", "origin", "main"]));
        assert!(!held(&["ls-remote", "origin"]));
        assert!(held(&["reset", "--hard"]));
        assert!(held(&["-c", "alias.nap=!sleep 30", "nap"]));
        assert!(held(&["merge", "fetch"]));
    }

    /// The control: a lock is only stale when nothing of ours is still running in that checkout.
    #[tokio::test]
    async fn a_timeout_leaves_the_index_lock_of_a_git_still_running_there() {
        let (_container, repo) = init_contained_repo("nucleos-gitexec-lock-live-");
        let lock = repo.join(".git").join("index.lock");
        std::fs::write(&lock, "").expect("plant the live lock");
        let _sibling = super::in_flight::Guard::enter(&repo);

        let error = run_git(
            &repo,
            &[
                OsStr::new("-c"),
                OsStr::new("alias.nap=!sleep 30"),
                OsStr::new("nap"),
            ],
            std::time::Duration::ZERO,
        )
        .await
        .expect_err("the deadline has already passed");

        assert!(error.contains("timed out"), "got: {error}");
        assert!(lock.exists(), "a running sibling's index.lock was removed");
    }

    /// A git command still running when its deadline passes is killed and reported, never awaited.
    /// The command is a shell alias that sleeps, so git cannot finish first on any platform.
    #[tokio::test]
    async fn a_git_command_that_outlives_its_deadline_is_reported_rather_than_awaited() {
        let (_container, repo) = init_contained_repo("nucleos-gitexec-deadline-");

        let error = run_git(
            &repo,
            &[
                OsStr::new("-c"),
                OsStr::new("alias.nap=!sleep 30"),
                OsStr::new("nap"),
            ],
            std::time::Duration::ZERO,
        )
        .await
        .expect_err("a deadline that has already passed must not be waited through");

        assert!(error.contains("timed out"), "got: {error}");
    }

    /// `git` and `add_worktree` take a *deadline* and give each command only what is left of it,
    /// never a fresh `OPERATION_TIMEOUT` (a stalled merge would hold the slot 300s per command).
    /// Five seconds rather than a tight bound: any ceiling below `OPERATION_TIMEOUT` tells them apart.
    #[test]
    fn a_command_is_given_what_is_left_of_the_operation_s_budget_and_never_a_fresh_one() {
        let deadline = std::time::Instant::now() + Duration::from_secs(5);

        let budget = remaining(deadline, "merge feat/x").expect("a live deadline still has budget");

        assert!(
            budget <= Duration::from_secs(5),
            "the budget is what is left of the operation, not a fresh {OPERATION_TIMEOUT:?} for each command; got {budget:?}"
        );
    }

    /// The other half of the same property, and the one `git`'s doc comment is about: a spent budget
    /// is refused *before* a child is spawned, because `Command::output()` spawns eagerly and a
    /// `merge` or an `update-ref` killed mid-flight is a worse thing to do to a repository than
    /// declining to start.
    #[test]
    fn a_spent_operation_budget_refuses_the_next_command_rather_than_starting_it() {
        let spent = std::time::Instant::now();

        let outcome = remaining(spent, "merge --no-ff feat/x")
            .expect_err("a budget that is gone must not start another command");

        match outcome {
            Outcome::Failed {
                reason,
                exit_code,
                output_tail,
            } => {
                assert!(reason.contains("ran out of time before"), "got: {reason}");
                assert!(
                    reason.contains("merge --no-ff feat/x"),
                    "the reason names the command that never started: {reason}"
                );
                assert_eq!(exit_code, None, "nothing ran, so nothing exited");
                assert!(
                    output_tail.is_empty(),
                    "no command printed anything: {output_tail}"
                );
            }
            other => panic!("a spent budget reports a Failed, got {other:?}"),
        }
    }

    /// The same property through a caller: a call site that bypasses `remaining` (such as
    /// `add_worktree`) is invisible to the unit tests above. An operation whose budget is already
    /// gone stops before its FIRST command; the repository is real and mergeable on purpose.
    #[tokio::test]
    async fn an_operation_whose_budget_is_gone_computes_nothing() {
        let _lock = crate::execution::worktree::test_env_lock();
        let (_container, repo) = repo_with_a_branch_to_merge("nucleos-gitexec-spent-");
        let roots = space_free_tempdir("nucleos-gitexec-wt-");
        let _env = WorktreeRootEnv::set(roots.path());

        let outcome = compute_merge(&repo, "feat/x", "master", std::time::Instant::now())
            .await
            .expect_err("an operation out of time must not start a merge");

        match outcome {
            Outcome::Failed { reason, .. } => {
                assert!(reason.contains("ran out of time before"), "got: {reason}")
            }
            other => panic!("a spent budget reports a Failed, got {other:?}"),
        }
        assert!(
            !integration_worktree(&repo).exists(),
            "the first command never ran, so no worktree was added"
        );
    }

    /// The case the ordering exists for, and the one a hand-measurement caught rather than a test:
    /// a diagnostic one line long behind an stdout large enough to force the truncation. `clean -fd`
    /// prints a line per file and a large merge a diffstat, so the size is reachable from argv this
    /// can plan, in repositories the daemon does not control.
    #[test]
    fn a_diagnostic_survives_an_stdout_large_enough_to_truncate_it() {
        let noisy = "Removing some/long/path/to/a/file.txt\n".repeat(1024);
        assert!(noisy.len() > OUTPUT_TAIL_BYTES, "must force a truncation");

        let kept = tail(
            noisy.as_bytes(),
            b"CONFLICT (content): Merge conflict in seed.txt\n",
        );

        assert!(
            kept.contains("CONFLICT"),
            "the only diagnostic the row carries must not be the first thing dropped"
        );
        assert!(
            kept.starts_with("…[output truncated; showing tail]\n"),
            "a bare tail cannot be told apart from a complete output; got: {kept:.80}"
        );
    }

    /// Nothing is marked when nothing was dropped — the marker has to mean something.
    #[test]
    fn output_that_fits_is_returned_whole_and_unmarked() {
        let kept = tail(b"stdout line\n", b"stderr line\n");

        assert_eq!(kept, "stdout line\n\nstderr line\n");
    }

    #[tokio::test]
    async fn a_merge_is_computed_where_the_user_is_not_standing() {
        let _lock = crate::execution::worktree::test_env_lock();
        let (_container, repo) = repo_with_a_branch_to_merge("nucleos-gitexec-compute-");
        let roots = space_free_tempdir("nucleos-gitexec-wt-");
        let _env = WorktreeRootEnv::set(roots.path());

        let before = sha_of(&repo, "master");
        let computed = compute_merge(&repo, "feat/x", "master", deadline())
            .await
            .expect("the merge should compute");

        assert_eq!(computed.old, before);
        assert_ne!(computed.new, before, "a merge commit was created");

        // The two halves of the promise: the object exists, and the branch has not moved.
        assert_eq!(sha_of(&repo, "master"), before, "compute must not publish");
        assert_eq!(
            sha_of(&repo, &format!("{}^1", computed.new)),
            before,
            "the merge commit's first parent is the old target — this is what makes publishing a fast-forward"
        );
        assert!(
            !repo.join("feature.txt").exists(),
            "the user's working copy never saw the merge"
        );
    }

    /// The owner's merge words open with the neutral filter config, and every git of the owner
    /// carries `core.fsmonitor=` (from `worktree::git()`), so a hostile config runs nothing.
    #[test]
    fn the_queue_merge_passes_neutral_filter_and_fsmonitor_config() {
        let words = compute::merge_args("feat/x", "master", "feat/x");
        let has = |pair: &str| words.windows(2).any(|w| w[0] == "-c" && w[1] == pair);
        for pair in [
            "filter.lfs.smudge=",
            "filter.lfs.clean=",
            "filter.lfs.process=",
            "filter.lfs.required=false",
            "core.hooksPath=",
        ] {
            assert!(has(pair), "missing `-c {pair}` in {words:?}");
        }
        let merge_at = words.iter().position(|w| w == "merge").expect("a merge");
        assert!(
            words[..merge_at].iter().step_by(2).all(|w| w == "-c"),
            "the config comes before the subcommand: {words:?}"
        );
        assert!(words.contains(&"--no-ff".to_owned()));

        let command = crate::execution::worktree::git();
        let args: Vec<String> = command
            .as_std()
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        assert!(
            args.windows(2)
                .any(|w| w[0] == "-c" && w[1] == "core.fsmonitor="),
            "worktree::git() must neutralize fsmonitor: {args:?}"
        );
    }

    /// An imported commit may carry `.gitattributes` naming `filter=lfs`, with a driver configured
    /// in the repository. The queue merge must run no driver for it.
    #[tokio::test]
    async fn a_gitattributes_lfs_filter_in_an_imported_commit_runs_no_driver() {
        let _lock = crate::execution::worktree::test_env_lock();
        let (_container, repo) = repo_with_a_branch_to_merge("nucleos-gitexec-lfs-");
        let roots = space_free_tempdir("nucleos-gitexec-wt-");
        let _env = WorktreeRootEnv::set(roots.path());
        let run = |args: &[&str]| {
            let words: Vec<&OsStr> = args.iter().map(OsStr::new).collect();
            assert!(git_ok(&repo, &words), "git {args:?}");
        };

        // The imported commit: attributes naming the lfs filter on the feature file. Not `*`: a
        // machine with git-lfs installed globally would run the real clean filter on
        // `.gitattributes` itself and commit a pointer instead of the attributes.
        run(&["checkout", "feat/x"]);
        std::fs::write(repo.join(".gitattributes"), "feature.txt filter=lfs\n")
            .expect("write attributes");
        run(&["add", "-A"]);
        run(&["commit", "-m", "attributes"]);
        run(&["checkout", "master"]);

        // The driver is configured only afterwards, so the commit itself ran none. It leaves a canary.
        let canary_dir = space_free_tempdir("nucleos-gitexec-canary-");
        let canary = canary_dir
            .path()
            .join("driver-ran")
            .to_string_lossy()
            .replace('\\', "/");
        let driver = format!("sh -c 'touch {canary}; cat'");
        run(&["config", "filter.lfs.smudge", &driver]);
        run(&["config", "filter.lfs.clean", &driver]);
        run(&["config", "filter.lfs.required", "true"]);

        compute_merge(&repo, "feat/x", "master", deadline())
            .await
            .expect("the merge should compute without the driver");
        assert!(
            !Path::new(&canary).exists(),
            "the queue merge ran the lfs driver"
        );

        // Control: the same driver does run when the config is not neutralized.
        // On `master` there is no `.gitattributes` in the working copy, so a path checkout would
        // apply no filter; switch to the branch that carries the attributes, then stage a change so
        // the clean filter has to run.
        run(&["checkout", "feat/x"]);
        std::fs::write(repo.join("feature.txt"), "changed\n").expect("write feature");
        // A machine with git-lfs installed carries `filter.lfs.process` in its system/global
        // config, and git prefers `process` over `clean`; stage with those configs isolated so the
        // local canary driver is the one that runs.
        let staged = std::process::Command::new("git")
            .arg("-C")
            .arg(&repo)
            .args(["add", "feature.txt"])
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env(
                "GIT_CONFIG_GLOBAL",
                if cfg!(windows) { "NUL" } else { "/dev/null" },
            )
            .status()
            .expect("git should start");
        assert!(staged.success(), "the control `git add` failed");
        if !Path::new(&canary).exists() {
            let origins = std::process::Command::new("git")
                .arg("-C")
                .arg(&repo)
                .args(["config", "--show-origin", "--get-regexp", r"filter\.lfs"])
                .output()
                .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
                .unwrap_or_default();
            eprintln!("canary missing; filter.lfs config:\n{origins}");
        }
        assert!(
            Path::new(&canary).exists(),
            "the canary must be reachable, or the test proves nothing"
        );
    }

    /// Two branches that changed the same line, and a `feat/x` that will be asked to land as a
    /// resolution. What each test does to `feat/x` before asking is what it is testing.
    fn repo_with_a_conflict(prefix: &str) -> (tempfile::TempDir, PathBuf) {
        let (container, repo) = init_contained_repo(prefix);
        assert!(git_ok(
            &repo,
            &[OsStr::new("branch"), OsStr::new("-M"), OsStr::new("master")]
        ));
        assert!(git_ok(
            &repo,
            &[
                OsStr::new("checkout"),
                OsStr::new("-b"),
                OsStr::new("feat/x")
            ]
        ));
        std::fs::write(repo.join("seed.txt"), "theirs\n").expect("write");
        assert!(git_ok(
            &repo,
            &[
                OsStr::new("commit"),
                OsStr::new("-am"),
                OsStr::new("theirs")
            ]
        ));
        assert!(git_ok(
            &repo,
            &[OsStr::new("checkout"), OsStr::new("master")]
        ));
        std::fs::write(repo.join("seed.txt"), "ours\n").expect("write");
        assert!(git_ok(
            &repo,
            &[OsStr::new("commit"), OsStr::new("-am"), OsStr::new("ours")]
        ));
        (container, repo)
    }

    async fn land_as_resolution(repo: &Path) -> Outcome {
        use crate::execution::vcs::VcsExecutor;
        GitExecutor::default()
            .execute(&crate::execution::vcs::ClaimedRequest {
                id: 1,
                op: crate::execution::vcs::Op::Merge {
                    source: "feat/x".into(),
                    target: "master".into(),
                },
                project_id: "alpha".to_owned(),
                project_root: repo.to_string_lossy().into_owned(),
                from_resolution: true,
                run_id: None,
                approved_map_blob: None,
                integration_branch: None,
            })
            .await
    }

    /// A resolver that keeps one side and throws the other away is indistinguishable from a good one
    /// by content. What it cannot fake is the shape: the daemon left a merge half-finished, so a real
    /// resolution commits on top of it and carries two parents for free. One parent means the merge
    /// was discarded, and that is refused without reading the content.
    #[tokio::test]
    async fn a_resolution_that_flattened_the_merge_is_refused_without_reading_it() {
        let _lock = crate::execution::worktree::test_env_lock();
        let (_container, repo) = repo_with_a_conflict("nucleos-gitexec-flat-");
        let roots = space_free_tempdir("nucleos-gitexec-wt-");
        let _env = WorktreeRootEnv::set(roots.path());

        // A single-parent commit on `feat/x` holding content that looks perfectly resolved.
        assert!(git_ok(
            &repo,
            &[OsStr::new("checkout"), OsStr::new("feat/x")]
        ));
        std::fs::write(repo.join("seed.txt"), "ours\ntheirs\n").expect("write");
        assert!(git_ok(
            &repo,
            &[
                OsStr::new("commit"),
                OsStr::new("-am"),
                OsStr::new("looks resolved, is not a merge")
            ]
        ));
        assert!(git_ok(
            &repo,
            &[OsStr::new("checkout"), OsStr::new("master")]
        ));
        let before = sha_of(&repo, "master");

        match land_as_resolution(&repo).await {
            Outcome::Escalated { reason, .. } => assert!(
                reason.contains("fewer than two parents"),
                "the reason has to say what was wrong with the SHAPE: {reason}"
            ),
            other => panic!("a flattened resolution must not merge, got {other:?}"),
        }
        assert_eq!(
            sha_of(&repo, "master"),
            before,
            "nothing may be published when the resolution is refused"
        );
    }

    /// An agent that stopped halfway commits the markers without noticing. The file then holds both
    /// sides, the suite may well pass — markers landing inside a comment or a string break nothing —
    /// and the merge would publish something no human wrote.
    #[tokio::test]
    async fn a_resolution_that_committed_its_conflict_markers_is_refused() {
        let _lock = crate::execution::worktree::test_env_lock();
        let (_container, repo) = repo_with_a_conflict("nucleos-gitexec-markers-");
        let roots = space_free_tempdir("nucleos-gitexec-wt-");
        let _env = WorktreeRootEnv::set(roots.path());

        // A real merge, left conflicted, then committed as-is: two parents AND markers.
        assert!(git_ok(
            &repo,
            &[OsStr::new("checkout"), OsStr::new("feat/x")]
        ));
        assert!(!git_ok(&repo, &[OsStr::new("merge"), OsStr::new("master")],));
        assert!(git_ok(&repo, &[OsStr::new("add"), OsStr::new("-A")]));
        assert!(git_ok(
            &repo,
            &[OsStr::new("commit"), OsStr::new("--no-edit")]
        ));
        assert!(git_ok(
            &repo,
            &[OsStr::new("checkout"), OsStr::new("master")]
        ));
        let before = sha_of(&repo, "master");

        match land_as_resolution(&repo).await {
            Outcome::Escalated { reason, .. } => assert!(
                reason.contains("conflict markers"),
                "the reason has to name what is still in the tree: {reason}"
            ),
            other => panic!("committed markers must not merge, got {other:?}"),
        }
        assert_eq!(sha_of(&repo, "master"), before);
    }

    /// And the check applies to resolutions ONLY. An ordinary landing has one parent on its tip as a
    /// matter of course, so applying this to every branch anybody asked to land would refuse almost
    /// all of them — which is why `from_resolution` travels with the claim at all.
    #[tokio::test]
    async fn an_ordinary_landing_is_not_held_to_the_resolution_shape() {
        let _lock = crate::execution::worktree::test_env_lock();
        let (_container, repo) = repo_with_a_conflict("nucleos-gitexec-ordinary-");
        let roots = space_free_tempdir("nucleos-gitexec-wt-");
        let _env = WorktreeRootEnv::set(roots.path());

        // `feat/x` as any session leaves it: one parent, no merge in it. Its content conflicts with
        // master, so the expected answer is the ordinary escalation for a conflict — reached by
        // computing the merge, NOT by the shape check refusing it first.
        use crate::execution::vcs::VcsExecutor;
        let outcome = GitExecutor::default()
            .execute(&crate::execution::vcs::ClaimedRequest {
                id: 1,
                op: crate::execution::vcs::Op::Merge {
                    source: "feat/x".into(),
                    target: "master".into(),
                },
                project_id: "alpha".to_owned(),
                project_root: repo.to_string_lossy().into_owned(),
                from_resolution: false,
                run_id: None,
                approved_map_blob: None,
                integration_branch: None,
            })
            .await;

        match outcome {
            Outcome::Escalated { reason, .. } => assert!(
                !reason.contains("fewer than two parents"),
                "an ordinary landing must never be judged on the resolution shape: {reason}"
            ),
            other => panic!("a conflict is an Escalated, got {other:?}"),
        }
    }

    /// A merge the project's gate refuses is not published: `master` still stands where it stood,
    /// and nothing is reverted because the measurement ran on the computed merge before any publish.
    #[tokio::test]
    async fn a_merge_the_gate_refuses_is_not_published() {
        let _lock = crate::execution::worktree::test_env_lock();
        let (_container, repo) = repo_with_a_branch_to_merge("nucleos-gitexec-gate-red-");
        let roots = space_free_tempdir("nucleos-gitexec-wt-");
        let _env = WorktreeRootEnv::set(roots.path());
        write_autopilot_rules(
            "gate_before_publish: true\ngate_command: git rev-parse --verify nao-existe\n",
        );
        let before = sha_of(&repo, "master");

        match land_ordinarily(&repo).await {
            Outcome::Failed {
                reason,
                output_tail,
                ..
            } => {
                assert!(reason.contains("gate"), "{reason}");
                assert!(
                    !output_tail.is_empty(),
                    "the gate's own words are what make it fixable; without them the row says only \
                     that something was refused"
                );
            }
            other => panic!("a red gate must refuse the merge, got {other:?}"),
        }
        assert_eq!(
            sha_of(&repo, "master"),
            before,
            "master moved even though the gate refused it"
        );
    }

    /// The green half. Without it the test above passes just as well for a repository where merging
    /// never worked at all.
    #[tokio::test]
    async fn a_merge_the_gate_accepts_is_published() {
        let _lock = crate::execution::worktree::test_env_lock();
        let (_container, repo) = repo_with_a_branch_to_merge("nucleos-gitexec-gate-green-");
        let roots = space_free_tempdir("nucleos-gitexec-wt-");
        let _env = WorktreeRootEnv::set(roots.path());
        // `git --version` is the gate that always agrees, and it needs no shell to run.
        write_autopilot_rules("gate_before_publish: true\ngate_command: git --version\n");
        let before = sha_of(&repo, "master");

        let published = match land_ordinarily(&repo).await {
            Outcome::Succeeded { sha, .. } => sha.expect("a merge names the commit it published"),
            other => panic!("a green gate must let the merge through, got {other:?}"),
        };
        assert_ne!(sha_of(&repo, "master"), before, "nothing was published");
        assert_eq!(sha_of(&repo, "master"), published);
    }

    /// A gated merge leaves its measurement in `verify_runs`, under the request that asked for it.
    #[tokio::test]
    async fn a_merges_gate_is_recorded_in_verify_runs() {
        use crate::execution::vcs::VcsExecutor;

        let _lock = crate::execution::worktree::test_env_lock();
        let (_container, repo) = repo_with_a_branch_to_merge("nucleos-gitexec-gate-rec-");
        let roots = space_free_tempdir("nucleos-gitexec-wt-");
        let _env = WorktreeRootEnv::set(roots.path());
        write_autopilot_rules(
            "gate_before_publish: true
gate_command: git --version
",
        );
        let pool = crate::testdb::fresh_pool().await;
        let outcome = GitExecutor {
            pool: Some(pool.clone()),
            ..GitExecutor::default()
        }
        .execute(&crate::execution::vcs::ClaimedRequest {
            id: 41,
            op: crate::execution::vcs::Op::Merge {
                source: "feat/x".into(),
                target: "master".into(),
            },
            project_id: "alpha".to_owned(),
            project_root: repo.to_string_lossy().into_owned(),
            from_resolution: false,
            run_id: None,
            approved_map_blob: None,
            integration_branch: None,
        })
        .await;
        assert!(matches!(outcome, Outcome::Succeeded { .. }), "{outcome:?}");

        let (origin, origin_id, status, project_id, sha): (
            String,
            Option<i64>,
            String,
            Option<String>,
            Option<String>,
        ) = sqlx::query_as("SELECT origin, origin_id, status, project_id, sha FROM verify_runs")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(origin, crate::verify::runs::ORIGIN_MERGE);
        assert_eq!(origin_id, Some(41));
        assert_eq!(status, crate::verify::runs::STATUS_PASSED);
        assert_eq!(project_id.as_deref(), Some("alpha"));
        assert!(sha.is_some(), "the merge commit that was measured");
    }

    /// The key is off by default: a gate that would always refuse is never run, and the merge lands.
    #[tokio::test]
    async fn without_the_key_the_gate_does_not_even_run() {
        let _lock = crate::execution::worktree::test_env_lock();
        let (_container, repo) = repo_with_a_branch_to_merge("nucleos-gitexec-gate-off-");
        let roots = space_free_tempdir("nucleos-gitexec-wt-");
        let _env = WorktreeRootEnv::set(roots.path());
        write_autopilot_rules("gate_command: git rev-parse --verify nao-existe\n");
        let before = sha_of(&repo, "master");

        match land_ordinarily(&repo).await {
            Outcome::Succeeded { .. } => {}
            other => panic!("an ungated merge must land untouched, got {other:?}"),
        }
        assert_ne!(sha_of(&repo, "master"), before, "nothing was published");
    }

    /// Asking for a measurement and naming nothing to measure with is refused, not ignored.
    #[tokio::test]
    async fn asking_for_a_measurement_without_a_gate_command_is_refused() {
        let _lock = crate::execution::worktree::test_env_lock();
        let (_container, repo) = repo_with_a_branch_to_merge("nucleos-gitexec-gate-nocmd-");
        let roots = space_free_tempdir("nucleos-gitexec-wt-");
        let _env = WorktreeRootEnv::set(roots.path());
        write_autopilot_rules("gate_before_publish: true\n");
        let before = sha_of(&repo, "master");

        match land_ordinarily(&repo).await {
            Outcome::Failed { reason, .. } => assert!(
                reason.contains("gate_command"),
                "the refusal must name the key that is missing: {reason}"
            ),
            other => panic!("a gate asked for and not named must refuse, got {other:?}"),
        }
        assert_eq!(sha_of(&repo, "master"), before, "master moved");
    }

    /// Stored rules the queue cannot read are not "no rules": whether this repository wanted its merges
    /// measured is unknown, and publishing unmeasured is the failure the key exists to end. The merge is
    /// refused, with the reason in the row, and `master` does not move.
    #[tokio::test]
    async fn rules_that_cannot_be_read_refuse_the_merge_and_publish_nothing() {
        let _lock = crate::execution::worktree::test_env_lock();
        let (_container, repo) = repo_with_a_branch_to_merge("nucleos-gitexec-gate-unreadable-");
        let roots = space_free_tempdir("nucleos-gitexec-wt-");
        let _env = WorktreeRootEnv::set(roots.path());
        let _home = crate::project::rules::testing::Home::new();
        crate::project::rules::testing::publish_unreadable(
            "alpha",
            "autopilot",
            "gate_before_publish: invalid type: string \"yes\", expected a boolean",
        );
        let before = sha_of(&repo, "master");

        match land_ordinarily(&repo).await {
            Outcome::Failed { reason, .. } => {
                assert!(reason.contains("could not be read"), "{reason}");
                assert!(reason.contains("nothing was published"), "{reason}");
                assert!(
                    reason.contains("expected a boolean"),
                    "the reason is passed on: {reason}"
                );
            }
            other => panic!("unreadable rules must refuse the merge, got {other:?}"),
        }
        assert_eq!(sha_of(&repo, "master"), before, "master moved");
    }

    /// An `autopilot.yaml` with `gate_before_publish: true` and a syntax error is refused by the
    /// startup import. That must refuse the merge (as unreadable rules do), not skip the gate and publish.
    #[tokio::test]
    async fn a_rules_file_the_import_refused_refuses_the_merge_and_publishes_nothing() {
        let _lock = crate::execution::worktree::test_env_lock();
        let (_container, repo) = repo_with_a_branch_to_merge("nucleos-gitexec-gate-refused-");
        let roots = space_free_tempdir("nucleos-gitexec-wt-");
        let _env = WorktreeRootEnv::set(roots.path());
        let home = crate::project::rules::testing::Home::new();
        crate::project::state::write_for_test(
            home.path(),
            "alpha",
            "autopilot.yaml",
            "gate_before_publish: true\ngate_command: [oops\n",
        );
        let pool = crate::testdb::fresh_pool().await;
        let outcome = crate::settings::import::run(
            &pool,
            &crate::settings::global(),
            Some(home.path()),
            true,
        )
        .await;
        assert!(!outcome.refused.is_empty(), "premise: {outcome:?}");
        let before = sha_of(&repo, "master");

        match land_ordinarily(&repo).await {
            Outcome::Failed { reason, .. } => {
                assert!(reason.contains("could not be read"), "{reason}");
                assert!(reason.contains("nothing was published"), "{reason}");
            }
            other => panic!("a refused rules file must refuse the merge, got {other:?}"),
        }
        assert_eq!(sha_of(&repo, "master"), before, "master moved");
    }

    /// The gate is read from the stored rules at the moment of the merge, not from a file: a red gate
    /// that is only stored in the snapshot refuses the merge, and `master` does not move.
    #[tokio::test]
    async fn a_gate_stored_in_the_snapshot_refuses_a_red_merge() {
        let _lock = crate::execution::worktree::test_env_lock();
        let (_container, repo) = repo_with_a_branch_to_merge("nucleos-gitexec-gate-stored-");
        let roots = space_free_tempdir("nucleos-gitexec-wt-");
        let _env = WorktreeRootEnv::set(roots.path());
        let _home = crate::project::rules::testing::Home::new();
        crate::project::rules::testing::publish_rules(
            "alpha",
            "gate_before_publish: true
gate_command: git rev-parse --verify nao-existe
",
        );
        let before = sha_of(&repo, "master");

        let outcome = land_ordinarily(&repo).await;

        assert!(
            matches!(outcome, Outcome::Failed { .. }),
            "a stored red gate must refuse the merge, got {outcome:?}"
        );
        assert_eq!(sha_of(&repo, "master"), before, "master moved");
    }

    /// Stores project `alpha`'s rules where the queue now reads them: the settings snapshot. The test owns
    /// the snapshot from here on (`publish_rules` takes the exclusive hold), so no other test's rules leak in.
    fn write_autopilot_rules(contents: &str) {
        crate::project::rules::testing::publish_rules("alpha", contents);
    }

    /// An ordinary landing of `feat/x` into `master`, through the real executor.
    async fn land_ordinarily(repo: &Path) -> Outcome {
        use crate::execution::vcs::VcsExecutor;
        // Reads the project's rules from the settings snapshot: hold the shared side of the rules gate
        // (a no-op when the test already published and so holds the exclusive side).
        crate::project::rules::testing::hold_shared();
        GitExecutor {
            timeout: LOADED_MACHINE_BUDGET,
            ..GitExecutor::default()
        }
        .execute(&crate::execution::vcs::ClaimedRequest {
            id: 1,
            op: crate::execution::vcs::Op::Merge {
                source: "feat/x".into(),
                target: "master".into(),
            },
            project_id: "alpha".to_owned(),
            project_root: repo.to_string_lossy().into_owned(),
            from_resolution: false,
            run_id: None,
            approved_map_blob: None,
            integration_branch: None,
        })
        .await
    }

    // ---- Integration steps wired into the executor -------------------------------------------

    /// `feat/x` into `master` through the real executor, with the knobs the step tests turn: a
    /// database (for the feed), the integration branch the request names and the approved token.
    async fn land_with(
        repo: &Path,
        pool: Option<sqlx::SqlitePool>,
        integration_branch: Option<&str>,
        approved_map_blob: Option<&str>,
    ) -> Outcome {
        use crate::execution::vcs::VcsExecutor;
        crate::project::rules::testing::hold_shared();
        GitExecutor {
            pool,
            ..GitExecutor::default()
        }
        .execute(&crate::execution::vcs::ClaimedRequest {
            id: 1,
            op: crate::execution::vcs::Op::Merge {
                source: "feat/x".into(),
                target: "master".into(),
            },
            project_id: "alpha".to_owned(),
            project_root: repo.to_string_lossy().into_owned(),
            from_resolution: false,
            run_id: None,
            approved_map_blob: approved_map_blob.map(str::to_owned),
            integration_branch: integration_branch.map(Into::into),
        })
        .await
    }

    /// Rules with a gate that only a moved `feature.txt` satisfies, and one step that moves it.
    const MOVE_STEP_RULES: &str = "gate_command: git cat-file -e HEAD:moved.txt
integration_steps:
  - id: mv
    kind: program
    program: git
    args: [\"mv\", \"feature.txt\", \"moved.txt\"]
";

    fn git_stdout(repo: &Path, args: &[&str]) -> String {
        let out = Command::new("git")
            .arg("-C")
            .arg(repo)
            .args(args)
            .output()
            .expect("git should start");
        String::from_utf8_lossy(&out.stdout).trim().to_owned()
    }

    #[tokio::test]
    async fn a_project_with_steps_refuses_to_land_without_a_gate_command() {
        let _lock = crate::execution::worktree::test_env_lock();
        let (_container, repo) = repo_with_a_branch_to_merge("nucleos-gitexec-steps-nogate-");
        let roots = space_free_tempdir("nucleos-gitexec-wt-");
        let _env = WorktreeRootEnv::set(roots.path());
        // `gate_before_publish` is off: the step alone forces the gate.
        write_autopilot_rules(
            "integration_steps:
  - id: mv
    kind: program
    program: git
    args: [\"mv\", \"feature.txt\", \"moved.txt\"]
",
        );
        let before = sha_of(&repo, "master");

        match land_with(&repo, None, None, None).await {
            Outcome::Failed { reason, .. } => assert!(reason.contains("gate_command"), "{reason}"),
            other => panic!("a step with no gate must refuse, got {other:?}"),
        }
        assert_eq!(sha_of(&repo, "master"), before, "master moved");
    }

    #[tokio::test]
    async fn the_gate_measures_the_integrate_commit_and_that_commit_is_published() {
        let _lock = crate::execution::worktree::test_env_lock();
        let (_container, repo) = repo_with_a_branch_to_merge("nucleos-gitexec-steps-green-");
        let roots = space_free_tempdir("nucleos-gitexec-wt-");
        let _env = WorktreeRootEnv::set(roots.path());
        write_autopilot_rules(MOVE_STEP_RULES);
        let before = sha_of(&repo, "master");

        let published = match land_with(&repo, None, None, None).await {
            Outcome::Succeeded { sha, .. } => sha.expect("a merge names the commit it published"),
            other => panic!("the gate passes only on the integrate commit, got {other:?}"),
        };
        assert_ne!(sha_of(&repo, "master"), before, "nothing was published");
        assert_eq!(sha_of(&repo, "master"), published);
        assert_eq!(
            sha_of(&repo, "master^"),
            before,
            "the integrate commit is folded into the one landing commit"
        );
        assert!(
            git_stdout(&repo, &["log", "-1", "--format=%B", "master"])
                .contains("Landed-Branch: feat/x"),
            "the published tip is the landing commit"
        );
        assert_eq!(
            git_stdout(&repo, &["cat-file", "-t", "master:moved.txt"]),
            "blob"
        );
    }

    #[tokio::test]
    async fn a_red_gate_after_a_step_publishes_nothing() {
        let _lock = crate::execution::worktree::test_env_lock();
        let (_container, repo) = repo_with_a_branch_to_merge("nucleos-gitexec-steps-red-");
        let roots = space_free_tempdir("nucleos-gitexec-wt-");
        let _env = WorktreeRootEnv::set(roots.path());
        write_autopilot_rules(
            "gate_command: git cat-file -e HEAD:never-there.txt
integration_steps:
  - id: mv
    kind: program
    program: git
    args: [\"mv\", \"feature.txt\", \"moved.txt\"]
",
        );
        let before = sha_of(&repo, "master");

        let outcome = land_with(&repo, None, None, None).await;

        assert!(matches!(outcome, Outcome::Failed { .. }), "{outcome:?}");
        assert_eq!(sha_of(&repo, "master"), before, "master moved");
    }

    #[tokio::test]
    async fn a_failing_step_is_terminal_and_not_a_moved_target() {
        let _lock = crate::execution::worktree::test_env_lock();
        let (_container, repo) = repo_with_a_branch_to_merge("nucleos-gitexec-steps-fail-");
        let roots = space_free_tempdir("nucleos-gitexec-wt-");
        let _env = WorktreeRootEnv::set(roots.path());
        write_autopilot_rules(
            "gate_command: git --version
integration_steps:
  - id: broken
    kind: program
    program: git
    args: [\"no-such-subcommand-zz\"]
",
        );
        let before = sha_of(&repo, "master");

        match land_with(&repo, None, None, None).await {
            Outcome::Failed { reason, .. } => {
                assert!(reason.contains("broken"), "{reason}");
                assert!(
                    !reason.contains("moved while the merge was being computed"),
                    "a step failure must not be retried as a moved target: {reason}"
                );
            }
            other => panic!("a failing step must fail the land, got {other:?}"),
        }
        assert_eq!(sha_of(&repo, "master"), before, "master moved");
    }

    /// A step that reads `feature.txt` (its `config_file`), which `feat/x` adds.
    const WATCHING_STEP_RULES: &str = "gate_command: git --version
integration_steps:
  - id: watcher
    kind: program
    program: git
    args: [\"--version\"]
    config_file: feature.txt
";

    #[tokio::test]
    async fn a_branch_that_changes_a_step_waits_for_the_owner() {
        let _lock = crate::execution::worktree::test_env_lock();
        let (_container, repo) = repo_with_a_branch_to_merge("nucleos-gitexec-steps-wait-");
        let roots = space_free_tempdir("nucleos-gitexec-wt-");
        let _env = WorktreeRootEnv::set(roots.path());
        write_autopilot_rules(WATCHING_STEP_RULES);
        let before = sha_of(&repo, "master");

        match land_with(&repo, None, None, None).await {
            Outcome::AwaitingOwner { reason, map_blob } => {
                assert!(reason.contains("feature.txt"), "{reason}");
                assert!(reason.contains("integration step"), "{reason}");
                assert!(!map_blob.is_empty());
            }
            other => panic!("a changed step input must wait for the owner, got {other:?}"),
        }
        assert_eq!(sha_of(&repo, "master"), before, "master moved");
    }

    #[tokio::test]
    async fn an_approved_step_change_lands() {
        let _lock = crate::execution::worktree::test_env_lock();
        let (_container, repo) = repo_with_a_branch_to_merge("nucleos-gitexec-steps-approved-");
        let roots = space_free_tempdir("nucleos-gitexec-wt-");
        let _env = WorktreeRootEnv::set(roots.path());
        write_autopilot_rules(WATCHING_STEP_RULES);
        let before = sha_of(&repo, "master");
        let token = match land_with(&repo, None, None, None).await {
            Outcome::AwaitingOwner { map_blob, .. } => map_blob,
            other => panic!("premise: the first run waits, got {other:?}"),
        };

        let outcome = land_with(&repo, None, None, Some(&token)).await;

        assert!(matches!(outcome, Outcome::Succeeded { .. }), "{outcome:?}");
        assert_ne!(sha_of(&repo, "master"), before, "nothing was published");
    }

    #[tokio::test]
    async fn a_branch_changing_a_step_input_and_the_map_waits_once_for_one_combined_token() {
        let _lock = crate::execution::worktree::test_env_lock();
        let (_container, repo) = repo_with_a_branch_to_merge("nucleos-gitexec-steps-both-");
        let roots = space_free_tempdir("nucleos-gitexec-wt-");
        let _env = WorktreeRootEnv::set(roots.path());
        write_autopilot_rules(WATCHING_STEP_RULES);
        // `feat/x` already adds `feature.txt` (the step's config file); it changes the map too.
        git_stdout(&repo, &["checkout", "feat/x"]);
        std::fs::write(
            repo.join(crate::tests_map::MAP_FILE),
            "version: 1\ntests:\n  groups: {}\n  no_test: [seed.txt, feature.txt]\n",
        )
        .expect("write the map");
        git_stdout(&repo, &["add", "-A"]);
        git_stdout(&repo, &["commit", "--no-verify", "-m", "map"]);
        git_stdout(&repo, &["checkout", "master"]);
        let before = sha_of(&repo, "master");

        let token = match land_with(&repo, None, None, None).await {
            Outcome::AwaitingOwner { reason, map_blob } => {
                assert!(reason.contains("feature.txt"), "{reason}");
                assert!(reason.contains(crate::tests_map::MAP_FILE), "{reason}");
                assert!(
                    map_blob.starts_with("steps:") && map_blob.contains('+'),
                    "{map_blob}"
                );
                map_blob
            }
            other => panic!("a changed step input and map must wait, got {other:?}"),
        };
        assert_eq!(sha_of(&repo, "master"), before, "master moved");

        let outcome = land_with(&repo, None, None, Some(&token)).await;

        assert!(matches!(outcome, Outcome::Succeeded { .. }), "{outcome:?}");
        assert_ne!(sha_of(&repo, "master"), before, "nothing was published");
    }

    #[tokio::test]
    async fn a_merge_into_a_non_integration_branch_ignores_the_step_forced_gate() {
        let _lock = crate::execution::worktree::test_env_lock();
        let (_container, repo) = repo_with_a_branch_to_merge("nucleos-gitexec-steps-nogate-off-");
        let roots = space_free_tempdir("nucleos-gitexec-wt-");
        let _env = WorktreeRootEnv::set(roots.path());
        // Steps, `gate_before_publish` off and no gate_command: the steps do not apply to a merge
        // into `master` when the integration branch is `develop`, so nothing forces a gate.
        write_autopilot_rules(
            "integration_steps:
  - id: mv
    kind: program
    program: git
    args: [\"mv\", \"feature.txt\", \"moved.txt\"]
",
        );

        let outcome = land_with(&repo, None, Some("develop"), None).await;

        assert!(matches!(outcome, Outcome::Succeeded { .. }), "{outcome:?}");
    }

    #[tokio::test]
    async fn a_merge_into_another_branch_runs_no_steps() {
        let _lock = crate::execution::worktree::test_env_lock();
        let (_container, repo) = repo_with_a_branch_to_merge("nucleos-gitexec-steps-other-");
        let roots = space_free_tempdir("nucleos-gitexec-wt-");
        let _env = WorktreeRootEnv::set(roots.path());
        // The gate would be red if it ran on a tree without `moved.txt`; the integration branch
        // is another one, so no step runs and the gate is the project's own `git --version`.
        write_autopilot_rules(
            "gate_command: git --version
integration_steps:
  - id: mv
    kind: program
    program: git
    args: [\"mv\", \"feature.txt\", \"moved.txt\"]
",
        );

        let published = match land_with(&repo, None, Some("develop"), None).await {
            Outcome::Succeeded { sha, .. } => sha.expect("a merge names the commit it published"),
            other => panic!("a merge into another branch lands as before, got {other:?}"),
        };

        assert_eq!(sha_of(&repo, "master"), published);
        assert!(
            !git_stdout(&repo, &["log", "-1", "--format=%s", "master"]).starts_with("integrate:"),
            "no step ran, so there is no integrate commit"
        );
        assert_eq!(
            git_stdout(&repo, &["cat-file", "-t", "master:feature.txt"]),
            "blob",
            "feature.txt was not moved"
        );
    }

    #[tokio::test]
    async fn a_step_that_changed_files_leaves_one_feed_line_each() {
        let _lock = crate::execution::worktree::test_env_lock();
        let (_container, repo) = repo_with_a_branch_to_merge("nucleos-gitexec-steps-feed-");
        let roots = space_free_tempdir("nucleos-gitexec-wt-");
        let _env = WorktreeRootEnv::set(roots.path());
        write_autopilot_rules(
            "gate_command: git cat-file -e HEAD:moved2.txt
integration_steps:
  - id: first
    kind: program
    program: git
    args: [\"mv\", \"feature.txt\", \"moved.txt\"]
  - id: second
    kind: program
    program: git
    args: [\"mv\", \"moved.txt\", \"moved2.txt\"]
",
        );
        let pool = crate::testdb::fresh_pool().await;

        let outcome = land_with(&repo, Some(pool.clone()), None, None).await;

        assert!(matches!(outcome, Outcome::Succeeded { .. }), "{outcome:?}");
        let lines: Vec<String> = sqlx::query_scalar(
            "SELECT summary FROM feed WHERE kind = 'integration_step' ORDER BY id",
        )
        .fetch_all(&pool)
        .await
        .unwrap();
        assert_eq!(lines.len(), 2, "{lines:?}");
        assert!(lines[0].contains("`first`"), "{lines:?}");
        assert!(lines[0].contains("moved.txt"), "{lines:?}");
        assert!(lines[1].contains("`second`"), "{lines:?}");
        assert!(lines[1].contains("moved2.txt"), "{lines:?}");
    }

    #[tokio::test]
    async fn a_project_without_steps_lands_exactly_as_before() {
        let _lock = crate::execution::worktree::test_env_lock();
        let (_container, repo) = repo_with_a_branch_to_merge("nucleos-gitexec-steps-none-");
        let roots = space_free_tempdir("nucleos-gitexec-wt-");
        let _env = WorktreeRootEnv::set(roots.path());
        // No steps and the gate switch off: nothing is measured, and nothing is added to the merge.
        write_autopilot_rules("gate_command: git rev-parse --verify nao-existe\n");
        let pool = crate::testdb::fresh_pool().await;

        let published = match land_with(&repo, Some(pool.clone()), None, None).await {
            Outcome::Succeeded { sha, .. } => sha.expect("a merge names the commit it published"),
            other => panic!("an ungated project lands, got {other:?}"),
        };

        assert_eq!(sha_of(&repo, "master"), published);
        assert!(
            !git_stdout(&repo, &["log", "-1", "--format=%s", "master"]).starts_with("integrate:")
        );
        let rows: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM feed WHERE kind = 'integration_step'")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(rows, 0);
    }

    // ---- every tracked file of a landed tree is claimed by the test map -------------------------

    /// No gate runs, so a refusal can only be the map's claim check.
    const UNGATED: &str = "gate_command: git rev-parse --verify nao-existe\n";

    /// Commits a map on `master` that leaves `claimed` out of testing and claims nothing else.
    fn commit_claims_on_master(repo: &Path, claimed: &str) {
        std::fs::write(
            repo.join(crate::tests_map::MAP_FILE),
            format!("version: 1\ntests:\n  groups: {{}}\n  no_test: [{claimed}]\n"),
        )
        .expect("write the map");
        git_stdout(repo, &["add", "-A"]);
        git_stdout(repo, &["commit", "--no-verify", "-m", "add the map"]);
    }

    #[tokio::test]
    async fn a_merge_adding_a_file_the_map_does_not_claim_is_refused() {
        let _lock = crate::execution::worktree::test_env_lock();
        let (_container, repo) = repo_with_a_branch_to_merge("nucleos-gitexec-claims-refused-");
        let roots = space_free_tempdir("nucleos-gitexec-wt-");
        let _env = WorktreeRootEnv::set(roots.path());
        write_autopilot_rules(UNGATED);
        commit_claims_on_master(&repo, "seed.txt");
        let before = sha_of(&repo, "master");

        let outcome = land_with(&repo, None, None, None).await;

        match outcome {
            Outcome::Failed {
                reason, exit_code, ..
            } => {
                assert!(reason.contains("feature.txt"), "{reason}");
                assert!(!reason.contains("seed.txt"), "{reason}");
                assert!(reason.contains("no_test"), "{reason}");
                assert_eq!(exit_code, None);
            }
            other => panic!("an unclaimed file must refuse the merge, got {other:?}"),
        }
        assert_eq!(sha_of(&repo, "master"), before, "master moved");
    }

    #[tokio::test]
    async fn a_merge_adding_a_claimed_file_lands() {
        let _lock = crate::execution::worktree::test_env_lock();
        let (_container, repo) = repo_with_a_branch_to_merge("nucleos-gitexec-claims-claimed-");
        let roots = space_free_tempdir("nucleos-gitexec-wt-");
        let _env = WorktreeRootEnv::set(roots.path());
        write_autopilot_rules(UNGATED);
        commit_claims_on_master(&repo, "seed.txt, feature.txt");
        let before = sha_of(&repo, "master");

        let outcome = land_with(&repo, None, None, None).await;

        assert!(matches!(outcome, Outcome::Succeeded { .. }), "{outcome:?}");
        assert_ne!(sha_of(&repo, "master"), before, "nothing was published");
    }

    #[tokio::test]
    async fn a_merge_adding_no_file_ignores_an_unclaimed_file_already_there() {
        let _lock = crate::execution::worktree::test_env_lock();
        let container = space_free_tempdir("nucleos-gitexec-claims-nonew-");
        let repo = container.path().join("repo");
        committed_repo(
            &repo,
            &RepoSpec {
                branch: Some("master"),
                autocrlf_false: true,
            },
        );
        let roots = space_free_tempdir("nucleos-gitexec-wt-");
        let _env = WorktreeRootEnv::set(roots.path());
        write_autopilot_rules(UNGATED);
        std::fs::write(repo.join("stray.txt"), "nobody claims me\n").expect("write");
        commit_claims_on_master(&repo, "seed.txt");
        git_stdout(&repo, &["checkout", "-b", "feat/x"]);
        std::fs::write(repo.join("seed.txt"), "changed on the branch\n").expect("write");
        git_stdout(&repo, &["commit", "--no-verify", "-am", "change the seed"]);
        git_stdout(&repo, &["checkout", "master"]);
        let before = sha_of(&repo, "master");

        let outcome = land_with(&repo, None, None, None).await;

        assert!(matches!(outcome, Outcome::Succeeded { .. }), "{outcome:?}");
        assert_ne!(sha_of(&repo, "master"), before, "nothing was published");
    }

    // ---- `gate_before_publish` combined with `gate_after_land` ----------------------------------
    //
    // Every fixture pairs a RED `gate_command` with a GREEN map group (or the reverse), so the
    // verdict itself says which gate ran: the red `gate_command` only fails when the full gate ran,
    // and the map group only runs under `verify scope`.

    const RED_GATE: &str = "git rev-parse --verify nao-existe";
    const GREEN_GATE: &str = "git --version";
    const BOTH_SWITCHES: &str = "gate_before_publish: true\ngate_after_land: true\n";

    /// Commits a `nucleos.tests.yaml` on `master` whose single group watches `feature.txt`, the
    /// file `feat/x` adds, so `map_change` stays `None` and the scope covers the merge's diff.
    fn commit_map_on_master(repo: &Path, group_command: &str) {
        std::fs::write(
            repo.join(crate::tests_map::MAP_FILE),
            format!(
                "version: 1\ntests:\n  no_test: [seed.txt, probe.txt]\n  groups:\n    feature:\n      \
                 paths: [feature.txt]\n      check: {group_command}\n      command: {group_command}\n"
            ),
        )
        .expect("write the map");
        assert!(git_ok(repo, &[OsStr::new("add"), OsStr::new("-A")]));
        assert!(git_ok(
            repo,
            &[
                OsStr::new("commit"),
                OsStr::new("-m"),
                OsStr::new("add the map")
            ]
        ));
    }

    fn verify_executor(
        pool: &sqlx::SqlitePool,
        machine_root: &Path,
    ) -> std::sync::Arc<crate::verify::exec::Executor> {
        let executor = crate::verify::exec::Executor::new(
            pool.clone(),
            crate::config::VerifyConfig::default(),
            Some(machine_root.to_path_buf()),
        );
        tokio::spawn(crate::verify::exec::run_executor(executor.clone()));
        executor
    }

    async fn roster(pool: &sqlx::SqlitePool, repo: &Path) {
        sqlx::query(
            "INSERT INTO autopilot_state (project_id, mode, project_root) \
             VALUES ('alpha', 'active', ?)",
        )
        .bind(repo.to_string_lossy().into_owned())
        .execute(pool)
        .await
        .expect("roster alpha");
    }

    async fn land_gated(
        repo: &Path,
        pool: Option<sqlx::SqlitePool>,
        verify: Option<std::sync::Arc<crate::verify::exec::Executor>>,
        integration_branch: Option<&str>,
        id: i64,
    ) -> Outcome {
        use crate::execution::vcs::VcsExecutor;
        crate::project::rules::testing::hold_shared();
        GitExecutor {
            pool,
            verify,
            ..GitExecutor::default()
        }
        .execute(&crate::execution::vcs::ClaimedRequest {
            id,
            op: crate::execution::vcs::Op::Merge {
                source: "feat/x".into(),
                target: "master".into(),
            },
            project_id: "alpha".to_owned(),
            project_root: repo.to_string_lossy().into_owned(),
            from_resolution: false,
            run_id: None,
            approved_map_blob: None,
            integration_branch: integration_branch.map(crate::execution::vcs::Branch::from),
        })
        .await
    }

    async fn request_callers(pool: &sqlx::SqlitePool) -> Vec<String> {
        sqlx::query_scalar("SELECT caller FROM verify_requests ORDER BY id")
            .fetch_all(pool)
            .await
            .expect("read verify_requests")
    }

    async fn merge_gate_rows(pool: &sqlx::SqlitePool) -> i64 {
        sqlx::query_scalar("SELECT COUNT(*) FROM verify_runs WHERE origin = ?")
            .bind(crate::verify::runs::ORIGIN_MERGE)
            .fetch_one(pool)
            .await
            .expect("count verify_runs")
    }

    /// With `gate_after_land` off (the default) nothing about the merge gate changes, even with a
    /// valid map and an executor installed: the full gate runs and the verify queue is not asked.
    #[tokio::test]
    async fn with_gate_after_land_off_the_merge_takes_the_full_gate_even_with_a_map() {
        let _lock = crate::execution::worktree::test_env_lock();
        let (container, repo) = repo_with_a_branch_to_merge("nucleos-gitexec-combine-off-");
        let roots = space_free_tempdir("nucleos-gitexec-wt-");
        let _env = WorktreeRootEnv::set(roots.path());
        commit_map_on_master(&repo, GREEN_GATE);
        write_autopilot_rules(&format!(
            "gate_before_publish: true\ngate_command: {RED_GATE}\n"
        ));
        let pool = crate::testdb::fresh_pool().await;
        roster(&pool, &repo).await;
        let executor = verify_executor(&pool, container.path());
        let before = sha_of(&repo, "master");

        let outcome =
            land_gated(&repo, Some(pool.clone()), Some(executor), Some("master"), 7).await;

        assert!(matches!(outcome, Outcome::Failed { .. }), "{outcome:?}");
        assert!(request_callers(&pool).await.is_empty(), "no verify request");
        assert_eq!(sha_of(&repo, "master"), before);
        assert!(
            crate::verify::postgate::load(&pool, "alpha")
                .await
                .unwrap()
                .is_none()
        );
    }

    /// Both switches and a valid map at the merge: the gate is a `verify scope` named
    /// `merge:<id>`, and the (red) `gate_command` never runs.
    #[tokio::test]
    async fn with_both_switches_and_a_map_the_merge_is_gated_by_scope() {
        let _lock = crate::execution::worktree::test_env_lock();
        let (container, repo) = repo_with_a_branch_to_merge("nucleos-gitexec-combine-scope-");
        let roots = space_free_tempdir("nucleos-gitexec-wt-");
        let _env = WorktreeRootEnv::set(roots.path());
        commit_map_on_master(&repo, GREEN_GATE);
        write_autopilot_rules(&format!("{BOTH_SWITCHES}gate_command: {RED_GATE}\n"));
        let pool = crate::testdb::fresh_pool().await;
        roster(&pool, &repo).await;
        let executor = verify_executor(&pool, container.path());

        let outcome =
            land_gated(&repo, Some(pool.clone()), Some(executor), Some("master"), 7).await;

        assert!(matches!(outcome, Outcome::Succeeded { .. }), "{outcome:?}");
        assert_eq!(request_callers(&pool).await, vec!["merge:7".to_owned()]);
        assert_eq!(merge_gate_rows(&pool).await, 0, "the full gate did not run");
        assert!(
            crate::verify::postgate::load(&pool, "alpha")
                .await
                .unwrap()
                .is_none(),
            "a scope covers nothing for the post-merge gate"
        );
    }

    /// A red `scope` refuses the merge, and the target does not move.
    #[tokio::test]
    async fn a_red_scope_gate_refuses_the_merge() {
        let _lock = crate::execution::worktree::test_env_lock();
        let (container, repo) = repo_with_a_branch_to_merge("nucleos-gitexec-combine-red-scope-");
        let roots = space_free_tempdir("nucleos-gitexec-wt-");
        let _env = WorktreeRootEnv::set(roots.path());
        commit_map_on_master(&repo, RED_GATE);
        write_autopilot_rules(&format!("{BOTH_SWITCHES}gate_command: {GREEN_GATE}\n"));
        let pool = crate::testdb::fresh_pool().await;
        roster(&pool, &repo).await;
        let executor = verify_executor(&pool, container.path());
        let before = sha_of(&repo, "master");

        let outcome =
            land_gated(&repo, Some(pool.clone()), Some(executor), Some("master"), 7).await;

        assert!(matches!(outcome, Outcome::Failed { .. }), "{outcome:?}");
        assert_eq!(request_callers(&pool).await, vec!["merge:7".to_owned()]);
        assert_eq!(sha_of(&repo, "master"), before, "master moved");
    }

    /// Both switches, no map: the full gate runs once, and after the publish the published SHA is
    /// recorded as covered, against the right target.
    #[tokio::test]
    async fn with_both_switches_and_no_map_the_full_gate_covers_the_postgate() {
        let _lock = crate::execution::worktree::test_env_lock();
        let (container, repo) = repo_with_a_branch_to_merge("nucleos-gitexec-combine-nomap-");
        let roots = space_free_tempdir("nucleos-gitexec-wt-");
        let _env = WorktreeRootEnv::set(roots.path());
        write_autopilot_rules(&format!("{BOTH_SWITCHES}gate_command: {GREEN_GATE}\n"));
        let pool = crate::testdb::fresh_pool().await;
        roster(&pool, &repo).await;
        let executor = verify_executor(&pool, container.path());

        let outcome =
            land_gated(&repo, Some(pool.clone()), Some(executor), Some("master"), 7).await;

        let published = match outcome {
            Outcome::Succeeded { sha, .. } => sha.expect("a merge names the commit it published"),
            other => panic!("a green full gate must publish, got {other:?}"),
        };
        assert_eq!(merge_gate_rows(&pool).await, 1);
        let state = crate::verify::postgate::load(&pool, "alpha")
            .await
            .unwrap()
            .expect("the published merge is recorded as covered");
        assert_eq!(state.last_green_sha.as_deref(), Some(published.as_str()));
        assert_eq!(state.target, "master");
    }

    /// A red full gate refuses the merge and marks nothing covered.
    #[tokio::test]
    async fn a_red_full_gate_marks_nothing_covered() {
        let _lock = crate::execution::worktree::test_env_lock();
        let (container, repo) = repo_with_a_branch_to_merge("nucleos-gitexec-combine-redfull-");
        let roots = space_free_tempdir("nucleos-gitexec-wt-");
        let _env = WorktreeRootEnv::set(roots.path());
        write_autopilot_rules(&format!("{BOTH_SWITCHES}gate_command: {RED_GATE}\n"));
        let pool = crate::testdb::fresh_pool().await;
        roster(&pool, &repo).await;
        let executor = verify_executor(&pool, container.path());
        let before = sha_of(&repo, "master");

        let outcome =
            land_gated(&repo, Some(pool.clone()), Some(executor), Some("master"), 7).await;

        assert!(matches!(outcome, Outcome::Failed { .. }), "{outcome:?}");
        assert_eq!(sha_of(&repo, "master"), before);
        assert!(
            crate::verify::postgate::load(&pool, "alpha")
                .await
                .unwrap()
                .is_none(),
            "a refused merge covers nothing"
        );
    }

    /// A `scope` that cannot be submitted (here: the project is not rostered, so `submit` refuses)
    /// falls back to the full gate, and what ran is the full gate, so it is covered.
    #[tokio::test]
    async fn an_unsubmittable_scope_falls_back_to_the_full_gate_and_covers_it() {
        let _lock = crate::execution::worktree::test_env_lock();
        let (container, repo) = repo_with_a_branch_to_merge("nucleos-gitexec-combine-unavail-");
        let roots = space_free_tempdir("nucleos-gitexec-wt-");
        let _env = WorktreeRootEnv::set(roots.path());
        commit_map_on_master(&repo, GREEN_GATE);
        write_autopilot_rules(&format!("{BOTH_SWITCHES}gate_command: {GREEN_GATE}\n"));
        let pool = crate::testdb::fresh_pool().await;
        // No roster row on purpose.
        let executor = verify_executor(&pool, container.path());

        let outcome =
            land_gated(&repo, Some(pool.clone()), Some(executor), Some("master"), 7).await;

        let published = match outcome {
            Outcome::Succeeded { sha, .. } => sha.expect("a merge names the commit it published"),
            other => panic!("the fallback to the full gate must publish, got {other:?}"),
        };
        assert_eq!(merge_gate_rows(&pool).await, 1, "the full gate ran");
        let state = crate::verify::postgate::load(&pool, "alpha")
            .await
            .unwrap()
            .expect("the full gate covered the published merge");
        assert_eq!(state.last_green_sha.as_deref(), Some(published.as_str()));
    }

    /// a `scope` that is submitted but reaches no verdict in time (nothing drains the verify
    /// queue here, so its units stay `queued`) is not a reason to refuse the merge: the full gate
    /// runs instead, and what ran is the full gate, so it is covered.
    #[tokio::test]
    async fn a_scope_that_reaches_no_verdict_falls_back_to_the_full_gate_and_covers_it() {
        let _lock = crate::execution::worktree::test_env_lock();
        let (container, repo) = repo_with_a_branch_to_merge("nucleos-gitexec-combine-slow-");
        let roots = space_free_tempdir("nucleos-gitexec-wt-");
        let _env = WorktreeRootEnv::set(roots.path());
        commit_map_on_master(&repo, GREEN_GATE);
        write_autopilot_rules(&format!("{BOTH_SWITCHES}gate_command: {GREEN_GATE}\n"));
        let pool = crate::testdb::fresh_pool().await;
        roster(&pool, &repo).await;
        // No `run_executor`: the scope's units are accepted and never run.
        let executor = crate::verify::exec::Executor::new(
            pool.clone(),
            crate::config::VerifyConfig::default(),
            Some(container.path().to_path_buf()),
        );
        compute_merge(&repo, "feat/x", "master", deadline())
            .await
            .expect("compute the merge the gate measures");

        let gate = gate_the_merge(
            Some(&pool),
            7,
            "alpha",
            &repo,
            &integration_worktree(&repo),
            Duration::from_secs(120),
            Duration::from_millis(300),
            Some("master"),
            Some(&executor),
            true,
        )
        .await;

        assert!(matches!(gate, Ok(MergeGate::FullCovering)), "{gate:?}");
        assert_eq!(request_callers(&pool).await, vec!["merge:7".to_owned()]);
        assert_eq!(merge_gate_rows(&pool).await, 1, "the full gate ran");
    }

    /// when the scope reaches no verdict and the full gate measures the merge instead, the
    /// scope's units still `queued` are cancelled, so they never run beside the full gate.
    #[tokio::test]
    async fn a_scope_that_reaches_no_verdict_cancels_its_queued_units() {
        let _lock = crate::execution::worktree::test_env_lock();
        let (container, repo) = repo_with_a_branch_to_merge("nucleos-gitexec-combine-cancel-");
        let roots = space_free_tempdir("nucleos-gitexec-wt-");
        let _env = WorktreeRootEnv::set(roots.path());
        commit_map_on_master(&repo, GREEN_GATE);
        write_autopilot_rules(&format!("{BOTH_SWITCHES}gate_command: {GREEN_GATE}\n"));
        let pool = crate::testdb::fresh_pool().await;
        roster(&pool, &repo).await;
        // No `run_executor`: the scope's units are accepted and never run.
        let executor = crate::verify::exec::Executor::new(
            pool.clone(),
            crate::config::VerifyConfig::default(),
            Some(container.path().to_path_buf()),
        );
        compute_merge(&repo, "feat/x", "master", deadline())
            .await
            .expect("compute the merge the gate measures");

        let gate = gate_the_merge(
            Some(&pool),
            7,
            "alpha",
            &repo,
            &integration_worktree(&repo),
            Duration::from_secs(120),
            Duration::from_millis(300),
            Some("master"),
            Some(&executor),
            true,
        )
        .await;

        assert!(matches!(gate, Ok(MergeGate::FullCovering)), "{gate:?}");
        let still_queued: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM verify_runs WHERE origin = ? AND status = 'queued'",
        )
        .bind(crate::verify::runs::ORIGIN_VERIFY)
        .fetch_one(&pool)
        .await
        .expect("count queued verify units");
        assert_eq!(
            still_queued, 0,
            "no scope unit may stay queued beside the full gate"
        );
        let cancelled: Vec<(String, Option<String>)> =
            sqlx::query_as("SELECT status, output_tail FROM verify_runs WHERE origin = ?")
                .bind(crate::verify::runs::ORIGIN_VERIFY)
                .fetch_all(&pool)
                .await
                .expect("read the scope's units");
        assert!(!cancelled.is_empty(), "the scope queued at least one unit");
        for (status, tail) in cancelled {
            assert_eq!(status, "errored");
            assert!(
                tail.as_deref().is_some_and(|t| t.contains("full gate")),
                "the reason names the full gate: {tail:?}"
            );
        }
    }

    /// a map the merge rewrote (it differs from the project root's copy) is not trusted, so
    /// the merge takes the full gate and the verify queue is not asked.
    #[tokio::test]
    async fn a_merge_whose_map_differs_from_the_root_takes_the_full_gate() {
        let _lock = crate::execution::worktree::test_env_lock();
        let (container, repo) = repo_with_a_branch_to_merge("nucleos-gitexec-combine-mapdiff-");
        let roots = space_free_tempdir("nucleos-gitexec-wt-");
        let _env = WorktreeRootEnv::set(roots.path());
        commit_map_on_master(&repo, GREEN_GATE);
        write_autopilot_rules(&format!("{BOTH_SWITCHES}gate_command: {GREEN_GATE}\n"));
        let pool = crate::testdb::fresh_pool().await;
        roster(&pool, &repo).await;
        let executor = verify_executor(&pool, container.path());
        compute_merge(&repo, "feat/x", "master", deadline())
            .await
            .expect("compute the merge the gate measures");
        let integration = integration_worktree(&repo);
        let map = integration.join(crate::tests_map::MAP_FILE);
        let mut text = std::fs::read_to_string(&map).expect("the integration tree carries the map");
        text.push_str("# changed in the integration worktree\n");
        std::fs::write(&map, text).expect("rewrite the map");

        let gate = gate_the_merge(
            Some(&pool),
            7,
            "alpha",
            &repo,
            &integration,
            Duration::from_secs(120),
            Duration::from_secs(30),
            Some("master"),
            Some(&executor),
            true,
        )
        .await;

        assert!(matches!(gate, Ok(MergeGate::FullCovering)), "{gate:?}");
        assert!(
            request_callers(&pool).await.is_empty(),
            "an untrusted map must not reach the verify queue"
        );
        assert_eq!(merge_gate_rows(&pool).await, 1, "the full gate ran");
    }

    /// a script the map's groups run that the merge changed (it differs from the root's
    /// copy) is not trusted either: the merge takes the full gate.
    #[tokio::test]
    async fn a_merge_that_changes_a_script_the_map_runs_takes_the_full_gate() {
        let _lock = crate::execution::worktree::test_env_lock();
        let (container, repo) = repo_with_a_branch_to_merge("nucleos-gitexec-combine-script-");
        let roots = space_free_tempdir("nucleos-gitexec-wt-");
        let _env = WorktreeRootEnv::set(roots.path());
        std::fs::write(repo.join("probe.txt"), "original\n").expect("write the probe");
        commit_map_on_master(&repo, "git hash-object probe.txt");
        write_autopilot_rules(&format!("{BOTH_SWITCHES}gate_command: {GREEN_GATE}\n"));
        let pool = crate::testdb::fresh_pool().await;
        roster(&pool, &repo).await;
        let executor = verify_executor(&pool, container.path());
        compute_merge(&repo, "feat/x", "master", deadline())
            .await
            .expect("compute the merge the gate measures");
        let integration = integration_worktree(&repo);
        std::fs::write(integration.join("probe.txt"), "changed by the merge\n")
            .expect("rewrite the probe in the integration tree");

        let gate = gate_the_merge(
            Some(&pool),
            7,
            "alpha",
            &repo,
            &integration,
            Duration::from_secs(120),
            Duration::from_secs(30),
            Some("master"),
            Some(&executor),
            true,
        )
        .await;

        assert!(matches!(gate, Ok(MergeGate::FullCovering)), "{gate:?}");
        assert!(
            request_callers(&pool).await.is_empty(),
            "a changed script must not reach the verify queue"
        );
        assert_eq!(merge_gate_rows(&pool).await, 1, "the full gate ran");
    }

    // ---- which merges may be narrowed by the groups' filters ----------------------------------

    /// Gates the merge of `feat/x`, whose map has a filter over `feature.txt`, as a merge into
    /// `merge_target` (a land when `land_target` names it too), with a live tree job whose feature
    /// branch is `tree/x`. The `gate_command` is red, so only a scope can pass. Returns the gate
    /// result and the argv of each unit the scope ran.
    async fn gate_with_filters(
        rules: &str,
        land_target: Option<&str>,
        merge_target: &str,
    ) -> (Result<MergeGate, Outcome>, Vec<String>) {
        let (container, repo) = repo_with_a_branch_to_merge("nucleos-gitexec-filters-");
        let roots = space_free_tempdir("nucleos-gitexec-wt-");
        let _env = WorktreeRootEnv::set(roots.path());
        std::fs::write(
            repo.join(crate::tests_map::MAP_FILE),
            "version: 1
tests:
  no_test: [seed.txt]
  groups:
    feature:
      paths: [feature.txt]
      check: git --version
      command: git --version
      select: git --version {filter}
      filters:
        - paths: [feature.txt]
          expr: 'test(/^a::/)'
",
        )
        .expect("write the map");
        assert!(git_ok(&repo, &[OsStr::new("add"), OsStr::new("-A")]));
        assert!(git_ok(
            &repo,
            &[
                OsStr::new("commit"),
                OsStr::new("-m"),
                OsStr::new("add the map")
            ]
        ));
        write_autopilot_rules(&format!("{rules}gate_command: {RED_GATE}\n"));
        let pool = crate::testdb::fresh_pool().await;
        roster(&pool, &repo).await;
        sqlx::query("UPDATE autopilot_state SET integration_branch = 'master'")
            .execute(&pool)
            .await
            .expect("record the integration branch");
        sqlx::query(
            "INSERT INTO tree_jobs (id, root_node_id, project_id, feature_branch, goal, state, \
             manifest, created_at, updated_at) \
             VALUES ('t', 'n', 'alpha', 'tree/x', 'g', 'running', '{}', '', '')",
        )
        .execute(&pool)
        .await
        .expect("seed the tree job");
        let executor = verify_executor(&pool, container.path());
        compute_merge(&repo, "feat/x", "master", deadline())
            .await
            .expect("compute the merge the gate measures");

        let gate = gate_the_merge_into(
            Some(&pool),
            7,
            "alpha",
            &repo,
            &integration_worktree(&repo),
            Duration::from_secs(120),
            Duration::from_secs(60),
            land_target,
            Some(&executor),
            false,
            Some(merge_target),
            None,
            &MasterDelta::Unmoved,
        )
        .await;
        let argvs: Vec<String> =
            sqlx::query_scalar("SELECT argv FROM verify_runs WHERE origin = ? ORDER BY id")
                .bind(crate::verify::runs::ORIGIN_VERIFY)
                .fetch_all(&pool)
                .await
                .expect("read the scope's units");
        (gate, argvs)
    }

    #[tokio::test]
    async fn a_merge_into_a_trees_feature_branch_is_narrowed() {
        let _lock = crate::execution::worktree::test_env_lock();
        let (gate, argvs) = gate_with_filters("gate_before_publish: true\n", None, "tree/x").await;

        assert!(matches!(gate, Ok(MergeGate::Scope)), "{gate:?}");
        assert_eq!(argvs, [r#"["git","--version","test(/^a::/)"]"#]);
    }

    #[tokio::test]
    async fn a_land_on_the_integration_branch_is_not_narrowed() {
        let _lock = crate::execution::worktree::test_env_lock();
        let (gate, argvs) = gate_with_filters(BOTH_SWITCHES, Some("master"), "master").await;

        assert!(matches!(gate, Ok(MergeGate::Scope)), "{gate:?}");
        assert_eq!(argvs, [r#"["git","--version"]"#]);
    }

    /// A target no live tree job names is not provably intermediate: the full gate measures it.
    #[tokio::test]
    async fn a_merge_into_an_unknown_branch_stays_whole() {
        let _lock = crate::execution::worktree::test_env_lock();
        let (gate, argvs) =
            gate_with_filters("gate_before_publish: true\n", None, "feature/other").await;

        assert!(gate.is_err(), "{gate:?}");
        assert!(argvs.is_empty(), "{argvs:?}");
    }

    // ---- a clean merge onto a master that moved while the branch waited ------------------------

    /// A map with two groups, `feature` (the branch's file) and `other` (what master changes).
    fn commit_two_group_map(repo: &Path, command: &str) {
        let group = |name: &str, path: &str| {
            format!(
                "    {name}:\n      paths: [{path}]\n      check: {command}\n      command: {command}\n"
            )
        };
        std::fs::write(
            repo.join(crate::tests_map::MAP_FILE),
            format!(
                "version: 1\ntests:\n  groups:\n{}{}",
                group("feature", "feature.txt"),
                group("other", "other.txt")
            ),
        )
        .expect("write the map");
        assert!(git_ok(repo, &[OsStr::new("add"), OsStr::new("-A")]));
        assert!(git_ok(
            repo,
            &[
                OsStr::new("commit"),
                OsStr::new("-m"),
                OsStr::new("add the map")
            ]
        ));
    }

    /// Master moves on with a commit of its own: the clean-move case.
    fn master_moves(repo: &Path) {
        std::fs::write(repo.join("other.txt"), "from master\n").expect("write");
        assert!(git_ok(repo, &[OsStr::new("add"), OsStr::new("-A")]));
        assert!(git_ok(
            repo,
            &[
                OsStr::new("commit"),
                OsStr::new("-m"),
                OsStr::new("master moved")
            ]
        ));
    }

    /// Gates the clean merge of `feat/x` into the moved `master` with `moved` as the master delta.
    /// `drained` is whether the verify queue has a worker. Returns the gate result and the groups the
    /// scope ran, sorted.
    async fn gate_a_clean_move(
        gate_command: &str,
        moved: &MasterDelta,
        drained: bool,
    ) -> (Result<MergeGate, Outcome>, Vec<String>, sqlx::SqlitePool) {
        let (container, repo) = repo_with_a_branch_to_merge("nucleos-gitexec-clean-move-");
        let roots = space_free_tempdir("nucleos-gitexec-wt-");
        let _env = WorktreeRootEnv::set(roots.path());
        commit_two_group_map(&repo, GREEN_GATE);
        master_moves(&repo);
        write_autopilot_rules(&format!(
            "{BOTH_SWITCHES}gate_command: {gate_command}
"
        ));
        let pool = crate::testdb::fresh_pool().await;
        roster(&pool, &repo).await;
        let executor = if drained {
            verify_executor(&pool, container.path())
        } else {
            crate::verify::exec::Executor::new(
                pool.clone(),
                crate::config::VerifyConfig::default(),
                Some(container.path().to_path_buf()),
            )
        };
        compute_merge(&repo, "feat/x", "master", deadline())
            .await
            .expect("compute the merge the gate measures");

        let gate = gate_the_merge_into(
            Some(&pool),
            7,
            "alpha",
            &repo,
            &integration_worktree(&repo),
            Duration::from_secs(120),
            Duration::from_millis(if drained { 60_000 } else { 300 }),
            Some("master"),
            Some(&executor),
            true,
            Some("master"),
            None,
            moved,
        )
        .await;
        let groups: Vec<String> = sqlx::query_scalar(
            "SELECT group_name FROM verify_runs WHERE origin = ? AND group_name IS NOT NULL              ORDER BY group_name",
        )
        .bind(crate::verify::runs::ORIGIN_VERIFY)
        .fetch_all(&pool)
        .await
        .expect("read the scope's units");
        (gate, groups, pool)
    }

    fn files(paths: &[&str]) -> MasterDelta {
        MasterDelta::Files(paths.iter().map(|path| (*path).to_owned()).collect())
    }

    /// The scope measures the branch's own diff AND the files master changed, so `other` runs although
    /// the branch never touched it. The (red) `gate_command` never runs.
    #[tokio::test]
    async fn a_clean_move_gates_the_branch_plus_the_new_master_files() {
        let _lock = crate::execution::worktree::test_env_lock();
        let (gate, groups, _pool) = gate_a_clean_move(RED_GATE, &files(&["other.txt"]), true).await;

        assert!(matches!(gate, Ok(MergeGate::Scope)), "{gate:?}");
        assert_eq!(groups, ["feature", "other"]);
    }

    /// A master delta inside what the branch already touches adds no unit.
    #[tokio::test]
    async fn a_clean_move_touching_nothing_the_branch_does_runs_only_the_branch_units() {
        let _lock = crate::execution::worktree::test_env_lock();
        let (gate, groups, _pool) =
            gate_a_clean_move(RED_GATE, &files(&["feature.txt"]), true).await;

        assert!(matches!(gate, Ok(MergeGate::Scope)), "{gate:?}");
        assert_eq!(groups, ["feature"]);
    }

    /// A path no group claims cannot be attributed, so every group runs.
    #[tokio::test]
    async fn an_unclaimed_path_in_the_delta_widens_to_every_group() {
        let _lock = crate::execution::worktree::test_env_lock();
        let (gate, groups, _pool) =
            gate_a_clean_move(RED_GATE, &files(&["somewhere/else.md"]), true).await;

        assert!(matches!(gate, Ok(MergeGate::Scope)), "{gate:?}");
        assert_eq!(groups, ["feature", "other"]);
    }

    /// Over the cap the delta is `Wide`: no scope is asked, the full gate (red here) decides.
    #[tokio::test]
    async fn a_delta_over_the_cap_falls_back_to_the_full_gate() {
        let _lock = crate::execution::worktree::test_env_lock();
        let many: Vec<String> = (0..=clean_move::DELTA_CAP)
            .map(|n| format!("gen/f{n}.txt"))
            .collect();
        let moved = MasterDelta::from_files(many);
        assert_eq!(moved, MasterDelta::Wide);

        let (gate, groups, pool) = gate_a_clean_move(RED_GATE, &moved, true).await;

        assert!(matches!(gate, Err(Outcome::Failed { .. })), "{gate:?}");
        assert!(groups.is_empty());
        assert!(request_callers(&pool).await.is_empty(), "no verify request");
        assert_eq!(merge_gate_rows(&pool).await, 1, "the full gate ran");
    }

    /// A scope over branch + delta that is accepted and never finishes is no refusal either: the
    /// full gate measures the merge, exactly as without a moved master.
    #[tokio::test]
    async fn a_scope_that_reaches_no_verdict_still_falls_back_to_the_full_gate() {
        let _lock = crate::execution::worktree::test_env_lock();
        let (gate, _groups, pool) =
            gate_a_clean_move(GREEN_GATE, &files(&["other.txt"]), false).await;

        assert!(matches!(gate, Ok(MergeGate::FullCovering)), "{gate:?}");
        assert_eq!(request_callers(&pool).await, vec!["merge:7".to_owned()]);
        assert_eq!(merge_gate_rows(&pool).await, 1, "the full gate ran");
    }

    /// A merge that is not into the land target (`integration_branch` names another branch) keeps
    /// today's full gate, asks the verify queue nothing and marks nothing covered.
    #[tokio::test]
    async fn a_merge_off_the_land_target_keeps_the_full_gate() {
        let _lock = crate::execution::worktree::test_env_lock();
        let (container, repo) = repo_with_a_branch_to_merge("nucleos-gitexec-combine-offtarget-");
        let roots = space_free_tempdir("nucleos-gitexec-wt-");
        let _env = WorktreeRootEnv::set(roots.path());
        commit_map_on_master(&repo, GREEN_GATE);
        write_autopilot_rules(&format!("{BOTH_SWITCHES}gate_command: {RED_GATE}\n"));
        let pool = crate::testdb::fresh_pool().await;
        roster(&pool, &repo).await;
        let executor = verify_executor(&pool, container.path());

        let outcome = land_gated(&repo, Some(pool.clone()), Some(executor), Some("main"), 7).await;

        assert!(matches!(outcome, Outcome::Failed { .. }), "{outcome:?}");
        assert!(request_callers(&pool).await.is_empty(), "no verify request");
        assert!(
            crate::verify::postgate::load(&pool, "alpha")
                .await
                .unwrap()
                .is_none()
        );
    }

    /// A conflict is not a problem this module solves: the merge is computed on the side, so the
    /// user's copy is not where it happens. It is `Escalated`, not `Failed`, so the conflict does not
    /// stay with the agent that just finished its work.
    #[tokio::test]
    async fn a_conflicted_merge_escalates_without_touching_the_user_s_copy() {
        let _lock = crate::execution::worktree::test_env_lock();
        let (_container, repo) = init_contained_repo("nucleos-gitexec-conflict-");
        let roots = space_free_tempdir("nucleos-gitexec-wt-");
        let _env = WorktreeRootEnv::set(roots.path());

        // Two branches that change the same line of the same file, in different ways.
        assert!(git_ok(
            &repo,
            &[OsStr::new("branch"), OsStr::new("-M"), OsStr::new("master")]
        ));
        assert!(git_ok(
            &repo,
            &[
                OsStr::new("checkout"),
                OsStr::new("-b"),
                OsStr::new("feat/x")
            ]
        ));
        std::fs::write(repo.join("seed.txt"), "theirs\n").expect("write");
        assert!(git_ok(
            &repo,
            &[
                OsStr::new("commit"),
                OsStr::new("-am"),
                OsStr::new("theirs")
            ]
        ));
        assert!(git_ok(
            &repo,
            &[OsStr::new("checkout"), OsStr::new("master")]
        ));
        std::fs::write(repo.join("seed.txt"), "ours\n").expect("write");
        assert!(git_ok(
            &repo,
            &[OsStr::new("commit"), OsStr::new("-am"), OsStr::new("ours")]
        ));

        let before = sha_of(&repo, "master");
        let outcome = compute_merge(&repo, "feat/x", "master", deadline())
            .await
            .expect_err("a conflict must not produce a merge commit");

        match outcome {
            Outcome::Escalated {
                output_tail,
                reason,
                ..
            } => {
                assert!(
                    output_tail.contains("CONFLICT"),
                    "the row must carry what git said: {output_tail}"
                );
                // The asker's instinct on reading "merging failed" is to go and fix it, and that is
                // the one thing here that is not theirs: the merge ran in an integration worktree
                // they do not have and was aborted, so there is no conflicted state to resolve.
                assert!(
                    reason.contains("not yours to fix"),
                    "the reason must name the owner: {reason}"
                );
                assert!(
                    reason.contains("no copy was left conflicted"),
                    "the reason must say there is nothing to resolve: {reason}"
                );
                assert!(
                    reason.contains("a resolution starts as soon as the project has a free slot"),
                    "a refusal that does not say what happens next sends the asker looking: {reason}"
                );
                // Merging the other direction is unactionable: it is the same conflict, and a
                // session's `git merge` is computed here and aborted here just the same.
                assert!(
                    !reason.contains("in your own worktree"),
                    "the reason must not prescribe a merge the queue computes the same way: {reason}"
                );
            }
            other => panic!("a conflict is an Escalated, got {other:?}"),
        }

        assert_eq!(sha_of(&repo, "master"), before);
        assert_eq!(
            std::fs::read_to_string(repo.join("seed.txt")).expect("read"),
            "ours\n",
            "the user's file is byte-identical"
        );
    }

    /// A run's merge into the branch its own worktree stands on leaves the conflict STAGED there,
    /// and ends `Blocked` so no resolver is started beside the asker.
    #[tokio::test]
    async fn a_conflicted_merge_into_a_runs_own_branch_is_staged_in_its_worktree() {
        let _lock = crate::execution::worktree::test_env_lock();
        let (_container, repo) = init_contained_repo("nucleos-gitexec-ownconflict-");
        let roots = space_free_tempdir("nucleos-gitexec-wt-");
        let _env = WorktreeRootEnv::set(roots.path());

        assert!(git_ok(
            &repo,
            &[OsStr::new("branch"), OsStr::new("-M"), OsStr::new("master")]
        ));
        assert!(git_ok(
            &repo,
            &[
                OsStr::new("checkout"),
                OsStr::new("-b"),
                OsStr::new("feat/x")
            ]
        ));
        std::fs::write(repo.join("seed.txt"), "theirs\n").expect("write");
        assert!(git_ok(
            &repo,
            &[
                OsStr::new("commit"),
                OsStr::new("-am"),
                OsStr::new("theirs")
            ]
        ));
        assert!(git_ok(
            &repo,
            &[OsStr::new("checkout"), OsStr::new("master")]
        ));
        let own = roots.path().join("own");
        assert!(git_ok(
            &repo,
            &[
                OsStr::new("worktree"),
                OsStr::new("add"),
                OsStr::new("-b"),
                OsStr::new("node/a"),
                own.as_os_str()
            ]
        ));
        std::fs::write(own.join("seed.txt"), "ours\n").expect("write");
        assert!(git_ok(
            &own,
            &[OsStr::new("commit"), OsStr::new("-am"), OsStr::new("ours")]
        ));

        let escalated = compute_merge(&repo, "feat/x", "node/a", deadline())
            .await
            .expect_err("a conflict must not produce a merge commit");
        let outcome =
            stage_conflict_in_own_worktree(&repo, &own, "feat/x", "node/a", escalated, deadline())
                .await;

        assert!(
            matches!(outcome, Outcome::Blocked { .. }),
            "a staged conflict is the asker's to resolve: {outcome:?}"
        );
        let unmerged = std::process::Command::new("git")
            .arg("-C")
            .arg(&own)
            .args(["ls-files", "--unmerged"])
            .output()
            .expect("git");
        assert!(
            !unmerged.stdout.is_empty(),
            "the conflict must be staged in the worktree"
        );
        assert!(
            std::fs::read_to_string(own.join("seed.txt"))
                .expect("read")
                .contains("<<<<<<<")
        );
    }

    /// A merge git refused to start is not a conflict: escalating promises a resolution can be
    /// minted, and a branch name that does not exist has nothing staged to resolve. It is `Failed`.
    #[tokio::test]
    async fn a_merge_git_refused_to_start_is_a_failure_and_not_a_conflict() {
        let _lock = crate::execution::worktree::test_env_lock();
        let (_container, repo) = repo_with_a_branch_to_merge("nucleos-gitexec-nosuch-");
        let roots = space_free_tempdir("nucleos-gitexec-wt-");
        let _env = WorktreeRootEnv::set(roots.path());

        let outcome = compute_merge(&repo, "feat", "master", deadline())
            .await
            .expect_err("a name no branch has cannot produce a merge");

        match outcome {
            Outcome::Failed {
                reason,
                output_tail,
                ..
            } => {
                assert!(
                    output_tail.contains("not something we can merge"),
                    "the row must carry what git said: {output_tail}"
                );
                assert!(
                    reason.contains("did not happen at all"),
                    "the reason must not read as a conflict: {reason}"
                );
                assert!(
                    reason.contains("the request that is wrong"),
                    "the reason must send the asker at the request rather than at the branches: \
                     {reason}"
                );
            }
            // The specific wrong answer this test exists for. `Escalated` here mints an agent for a
            // worktree that will have nothing staged in it.
            other => panic!("a merge that never started must not escalate, got {other:?}"),
        }
    }

    /// A repository whose two sides of one file disagree about line endings, which is what makes a
    /// three-line change conflict from the first line to the last.
    fn repo_with_endings_that_disagree(prefix: &str, nul: bool) -> (tempfile::TempDir, PathBuf) {
        let (container, repo) = init_contained_repo(prefix);
        let byte = if nul { "\0" } else { "" };
        assert!(git_ok(
            &repo,
            &[OsStr::new("branch"), OsStr::new("-M"), OsStr::new("master")]
        ));
        std::fs::write(repo.join("f.ts"), format!("one\ntwo{byte}\nthree\nfour\n")).expect("write");
        assert!(git_ok(&repo, &[OsStr::new("add"), OsStr::new("-A")]));
        assert!(git_ok(
            &repo,
            &[OsStr::new("commit"), OsStr::new("-m"), OsStr::new("base")]
        ));
        assert!(git_ok(
            &repo,
            &[
                OsStr::new("checkout"),
                OsStr::new("-b"),
                OsStr::new("feat/x")
            ]
        ));
        // The branch changes one line and keeps the endings it was given.
        std::fs::write(
            repo.join("f.ts"),
            format!("one\ntwo{byte} CHANGED\nthree\nfour\n"),
        )
        .expect("write");
        assert!(git_ok(
            &repo,
            &[
                OsStr::new("commit"),
                OsStr::new("-am"),
                OsStr::new("branch")
            ]
        ));
        assert!(git_ok(
            &repo,
            &[OsStr::new("checkout"), OsStr::new("master")]
        ));
        // The target's copy was rewritten with CRLF at some point — a Windows editor, a tool, a
        // checkout that filtered what it should not have. Every line now differs from the base's,
        // so it overlaps whatever the branch did.
        std::fs::write(
            repo.join("f.ts"),
            format!("one\r\ntwo{byte}\r\nthree\r\nfour CHANGED\r\n"),
        )
        .expect("write");
        assert!(git_ok(
            &repo,
            &[OsStr::new("commit"), OsStr::new("-am"), OsStr::new("crlf")]
        ));
        (container, repo)
    }

    /// **The diagnostic that cost a day.** A conflict covering a whole file says nothing about why,
    /// and the reason is not in the markers: it is in the two blobs, which the queue is holding and
    /// nobody downstream is. So it says so where both readers look — the row, and the tail the
    /// resolution prompt quotes as git's own account.
    #[tokio::test]
    async fn a_conflict_whose_sides_disagree_about_line_endings_says_so() {
        let _lock = crate::execution::worktree::test_env_lock();
        let (_container, repo) = repo_with_endings_that_disagree("nucleos-gitexec-eol-", false);
        let roots = space_free_tempdir("nucleos-gitexec-wt-");
        let _env = WorktreeRootEnv::set(roots.path());

        let outcome = compute_merge(&repo, "feat/x", "master", deadline())
            .await
            .expect_err("sides that share no line ending cannot merge");

        match outcome {
            Outcome::Escalated { output_tail, .. } => {
                assert!(
                    output_tail.contains("f.ts: master has CRLF, feat/x has LF"),
                    "the note must name the file and which side has which: {output_tail}"
                );
                assert!(
                    output_tail.contains("Normalise one side"),
                    "a diagnosis without the one thing to do about it is half a note: {output_tail}"
                );
                assert!(
                    !output_tail.contains("NUL"),
                    "there is no NUL in this file, and a cause named where there is none sends the \
                     reader hunting for it: {output_tail}"
                );
                assert!(
                    output_tail.contains("CONFLICT"),
                    "the note is added to what git said, not instead of it: {output_tail}"
                );
            }
            other => panic!("a conflict is an Escalated, got {other:?}"),
        }
    }

    /// The byte behind the endings, named — because it is the cause, it is invisible, and it is the
    /// half nobody guesses.
    #[tokio::test]
    async fn the_nul_byte_behind_the_endings_is_named_when_there_is_one() {
        let _lock = crate::execution::worktree::test_env_lock();
        let (_container, repo) = repo_with_endings_that_disagree("nucleos-gitexec-eol-nul-", true);
        let roots = space_free_tempdir("nucleos-gitexec-wt-");
        let _env = WorktreeRootEnv::set(roots.path());

        let outcome = compute_merge(&repo, "feat/x", "master", deadline())
            .await
            .expect_err("sides that share no line ending cannot merge");

        match outcome {
            Outcome::Escalated { output_tail, .. } => {
                assert!(
                    output_tail.contains("f.ts: master has CRLF, feat/x has LF"),
                    "the endings are still the finding: {output_tail}"
                );
                assert!(
                    output_tail.contains("both sides contain a NUL byte"),
                    "the cause has to be named, or the reader normalises the file and never learns \
                     why it drifted: {output_tail}"
                );
            }
            other => panic!("a conflict is an Escalated, got {other:?}"),
        }
    }

    /// A file that is binary in earnest gets no note, and the guard is not decoration: newline
    /// counts inside a PNG are an accident of its bytes, and an escalation is the wrong place to
    /// print an accident. The escape for a text file with a NUL in it is that its two answers are
    /// PURE and opposite — all CRLF against all LF — which random bytes essentially never are.
    #[tokio::test]
    async fn a_conflict_in_a_file_that_is_binary_in_earnest_gets_no_endings_note() {
        let _lock = crate::execution::worktree::test_env_lock();
        let (_container, repo) = init_contained_repo("nucleos-gitexec-binary-");
        let roots = space_free_tempdir("nucleos-gitexec-wt-");
        let _env = WorktreeRootEnv::set(roots.path());

        assert!(git_ok(
            &repo,
            &[OsStr::new("branch"), OsStr::new("-M"), OsStr::new("master")]
        ));
        std::fs::write(repo.join("f.bin"), b"\0seed\n").expect("write");
        assert!(git_ok(&repo, &[OsStr::new("add"), OsStr::new("-A")]));
        assert!(git_ok(
            &repo,
            &[OsStr::new("commit"), OsStr::new("-m"), OsStr::new("base")]
        ));
        assert!(git_ok(
            &repo,
            &[
                OsStr::new("checkout"),
                OsStr::new("-b"),
                OsStr::new("feat/x")
            ]
        ));
        // Not a line ending in sight that means anything: one side happens to hold a CR before one
        // of its newlines, the other does not.
        std::fs::write(repo.join("f.bin"), b"\0a\nb\nc\n").expect("write");
        assert!(git_ok(
            &repo,
            &[
                OsStr::new("commit"),
                OsStr::new("-am"),
                OsStr::new("theirs")
            ]
        ));
        assert!(git_ok(
            &repo,
            &[OsStr::new("checkout"), OsStr::new("master")]
        ));
        std::fs::write(repo.join("f.bin"), b"\0a\r\nb\n").expect("write");
        assert!(git_ok(
            &repo,
            &[OsStr::new("commit"), OsStr::new("-am"), OsStr::new("ours")]
        ));

        let outcome = compute_merge(&repo, "feat/x", "master", deadline())
            .await
            .expect_err("two different binaries cannot be merged");

        match outcome {
            Outcome::Escalated { output_tail, .. } => assert!(
                !output_tail.contains("the queue's note"),
                "a note about the line endings of a binary file is noise inside an escalation: \
                 {output_tail}"
            ),
            other => panic!("a binary conflict is still a conflict, got {other:?}"),
        }
    }

    /// The classification, alone, because the interesting answers are the ones no fixture is
    /// convenient for.
    #[test]
    fn how_a_blob_ends_its_lines_is_read_out_of_the_blob() {
        assert_eq!(Endings::of("one\r\ntwo\r\n"), Endings::Crlf);
        assert_eq!(Endings::of("one\ntwo\n"), Endings::Lf);
        assert_eq!(Endings::of("one\r\ntwo\n"), Endings::Mixed);
        assert_eq!(
            Endings::of("one line and no ending"),
            Endings::Absent,
            "a file with nothing to disagree about must not be reported as disagreeing"
        );
        assert_eq!(Endings::of(""), Endings::Absent);
        // A lone CR is deliberately not counted. Nothing in this decade writes them, and treating
        // one as an ending would classify a file by a stray byte in the middle of a line.
        assert_eq!(Endings::of("one\rtwo\n"), Endings::Lf);
    }

    /// The listing is parsed on the TAB, not on whitespace, because a path with a space in it is
    /// exactly what a naive split loses — and it loses it silently, by reading the path's first word
    /// as the whole path.
    #[test]
    fn the_two_sides_of_a_conflict_are_read_out_of_the_index_listing() {
        let listing = "100644 aaa 1\tf.ts\n\
                       100644 bbb 2\tf.ts\n\
                       100644 ccc 3\tf.ts\n\
                       100644 ddd 1\tgone.txt\n\
                       100644 eee 2\tgone.txt\n\
                       100644 fff 2\tsrc/two words.ts\n\
                       100644 ggg 3\tsrc/two words.ts\n";

        assert_eq!(
            sides(listing),
            vec![
                (
                    "f.ts".to_owned(),
                    Some("bbb".to_owned()),
                    Some("ccc".to_owned())
                ),
                // A delete/modify conflict: one side and the base, so there is no second set of
                // endings to compare and the caller must skip it rather than compare with nothing.
                ("gone.txt".to_owned(), Some("eee".to_owned()), None),
                (
                    "src/two words.ts".to_owned(),
                    Some("fff".to_owned()),
                    Some("ggg".to_owned())
                ),
            ]
        );
    }

    /// `--no-ff` is what makes publishing uniform, and this is the case that proves it is doing
    /// something: without it git would fast-forward and there would be no merge commit to publish.
    #[tokio::test]
    async fn a_merge_that_could_fast_forward_still_produces_a_commit_to_publish() {
        let _lock = crate::execution::worktree::test_env_lock();
        let (_container, repo) = repo_with_a_branch_to_merge("nucleos-gitexec-noff-");
        let roots = space_free_tempdir("nucleos-gitexec-wt-");
        let _env = WorktreeRootEnv::set(roots.path());

        let computed = compute_merge(&repo, "feat/x", "master", deadline())
            .await
            .expect("the merge should compute");

        assert_eq!(
            sha_of(&repo, &format!("{}^2", computed.new)),
            sha_of(&repo, "feat/x"),
            "a real merge commit with two parents, not a fast-forwarded branch tip"
        );
    }

    /// Nothing to do is not a failure. The queue must not report an error for a merge somebody
    /// already landed by hand.
    #[tokio::test]
    async fn a_merge_with_nothing_left_to_do_succeeds_without_moving_anything() {
        let _lock = crate::execution::worktree::test_env_lock();
        let (_container, repo) = repo_with_a_branch_to_merge("nucleos-gitexec-uptodate-");
        let roots = space_free_tempdir("nucleos-gitexec-wt-");
        let _env = WorktreeRootEnv::set(roots.path());

        // master already contains feat/x.
        assert!(git_ok(
            &repo,
            &[
                OsStr::new("merge"),
                OsStr::new("--no-ff"),
                OsStr::new("-m"),
                OsStr::new("m"),
                OsStr::new("feat/x")
            ]
        ));
        let before = sha_of(&repo, "master");

        let computed = compute_merge(&repo, "feat/x", "master", deadline())
            .await
            .expect("already-merged is not an error");

        assert_eq!(computed.old, before);
        assert_eq!(
            computed.new, before,
            "nothing to merge means nothing to publish"
        );
    }

    /// Runs a plain git command in `repo` and requires it to succeed. Test setup only.
    fn git_must(repo: &Path, args: &[&str]) {
        let os_args: Vec<&OsStr> = args.iter().map(|a| OsStr::new(*a)).collect();
        assert!(git_ok(repo, &os_args), "git {args:?} failed in {repo:?}");
    }

    /// Queues a `Revert` of `merge_sha` on `master` through the real executor.
    async fn revert_through_the_queue(repo: &Path, merge_sha: &str) -> Outcome {
        revert_approved(repo, merge_sha, None).await
    }

    /// The same, carrying the map blob the owner approved (if any).
    async fn revert_approved(repo: &Path, merge_sha: &str, approved: Option<&str>) -> Outcome {
        use crate::execution::vcs::VcsExecutor;
        GitExecutor {
            timeout: LOADED_MACHINE_BUDGET,
            ..GitExecutor::default()
        }
        .execute(&crate::execution::vcs::ClaimedRequest {
            id: 1,
            op: crate::execution::vcs::Op::Revert {
                merge_sha: merge_sha.into(),
                target: "master".into(),
            },
            project_id: "alpha".to_owned(),
            project_root: repo.to_string_lossy().into_owned(),
            from_resolution: false,
            run_id: None,
            approved_map_blob: approved.map(str::to_owned),
            integration_branch: None,
        })
        .await
    }

    /// Lands `feat/x` plus a `nucleos.tests.yaml` committed on it into `master` with a real
    /// `--no-ff` merge, and returns the merge commit: reverting it deletes the map.
    fn land_a_merge_that_adds_the_map(repo: &Path) -> String {
        git_must(repo, &["checkout", "feat/x"]);
        std::fs::write(repo.join(crate::tests_map::MAP_FILE), "version: 1\n").expect("write map");
        git_must(repo, &["add", "-A"]);
        git_must(repo, &["commit", "-m", "add the map on the branch"]);
        git_must(repo, &["checkout", "master"]);
        git_must(repo, &["merge", "--no-ff", "-m", "land", "feat/x"]);
        sha_of(repo, "master")
    }

    /// a revert whose merge added the test map would delete it, and that is a map change
    /// like any other: it waits for the owner, and the target does not move.
    #[tokio::test]
    async fn a_revert_that_changes_the_test_map_waits_for_the_owner() {
        let _lock = crate::execution::worktree::test_env_lock();
        let (_container, repo) = repo_with_a_branch_to_merge("nucleos-gitexec-revert-map-");
        let roots = space_free_tempdir("nucleos-gitexec-wt-");
        let _env = WorktreeRootEnv::set(roots.path());
        let landed = land_a_merge_that_adds_the_map(&repo);

        match revert_through_the_queue(&repo, &landed).await {
            Outcome::AwaitingOwner { map_blob, .. } => assert_eq!(map_blob, DELETED_MAP),
            other => panic!("a revert that changes the map must wait for the owner, got {other:?}"),
        }

        assert_eq!(sha_of(&repo, "master"), landed, "master moved");
    }

    /// the same revert, with the owner's approval of exactly that content, publishes.
    #[tokio::test]
    async fn an_approved_revert_of_a_map_change_publishes() {
        let _lock = crate::execution::worktree::test_env_lock();
        let (_container, repo) = repo_with_a_branch_to_merge("nucleos-gitexec-revert-map-ok-");
        let roots = space_free_tempdir("nucleos-gitexec-wt-");
        let _env = WorktreeRootEnv::set(roots.path());
        let landed = land_a_merge_that_adds_the_map(&repo);

        match revert_approved(&repo, &landed, Some(DELETED_MAP)).await {
            Outcome::Succeeded { sha, .. } => {
                let reverted = sha.expect("a revert names what it published");
                assert_ne!(reverted, landed);
                assert_eq!(sha_of(&repo, "master"), reverted);
            }
            other => panic!("an approved revert must publish, got {other:?}"),
        }

        assert!(
            !repo.join(crate::tests_map::MAP_FILE).exists(),
            "the map is gone from the checkout"
        );
    }

    /// a revert is computed in the integration worktree and published by the same
    /// compare-and-swap as a merge. The new commit sits on the old tip, and it puts the tree back
    /// to what the merge's first parent had.
    #[tokio::test]
    async fn a_revert_publishes_a_revert_of_the_merge_by_compare_and_swap() {
        let _lock = crate::execution::worktree::test_env_lock();
        let (_container, repo) = repo_with_a_branch_to_merge("nucleos-gitexec-revert-");
        let roots = space_free_tempdir("nucleos-gitexec-wt-");
        let _env = WorktreeRootEnv::set(roots.path());

        let landed = match land_ordinarily(&repo).await {
            Outcome::Succeeded { sha, .. } => sha.expect("a merge names what it published"),
            other => panic!("the merge to revert must land first, got {other:?}"),
        };
        assert_eq!(sha_of(&repo, "master"), landed);
        assert!(repo.join("feature.txt").exists());

        let reverted = match revert_through_the_queue(&repo, &landed).await {
            Outcome::Succeeded { sha, .. } => sha.expect("a revert names what it published"),
            other => panic!("a revert of a merge on the target must publish, got {other:?}"),
        };

        assert_ne!(reverted, landed);
        assert_eq!(
            sha_of(&repo, "master"),
            reverted,
            "the target now points at the revert"
        );
        assert_eq!(
            sha_of(&repo, &format!("{reverted}^1")),
            landed,
            "the revert sits on the old tip, so the swap was against the tip it computed on"
        );
        assert_eq!(
            sha_of(&repo, &format!("{reverted}^{{tree}}")),
            sha_of(&repo, &format!("{landed}^1^{{tree}}")),
            "reverting the merge restores the tree its first parent had"
        );
        assert!(
            !repo.join("feature.txt").exists(),
            "the checkout that stands on the target moves with it"
        );
    }

    /// A commit that is not on the target is refused up front and nothing moves: a revert is only
    /// ever of something that landed.
    #[tokio::test]
    async fn a_revert_of_a_commit_not_on_the_target_is_refused_and_nothing_moves() {
        let _lock = crate::execution::worktree::test_env_lock();
        let (_container, repo) = repo_with_a_branch_to_merge("nucleos-gitexec-revert-off-");
        let roots = space_free_tempdir("nucleos-gitexec-wt-");
        let _env = WorktreeRootEnv::set(roots.path());
        let before = sha_of(&repo, "master");
        // `feat/x` was never merged, so its tip is not an ancestor of master.
        let stranger = sha_of(&repo, "feat/x");

        match revert_through_the_queue(&repo, &stranger).await {
            Outcome::Failed { reason, .. } => assert!(
                reason.contains("nothing was reverted"),
                "the refusal says nothing moved: {reason}"
            ),
            other => panic!("a commit off the target must be refused, got {other:?}"),
        }

        assert_eq!(sha_of(&repo, "master"), before, "master moved");
        assert!(
            !repo.join("feature.txt").exists(),
            "the working copy was touched"
        );
    }

    /// The correction branch is only ever CREATED: a second call adopts the branch it made itself,
    /// and a branch somebody else made under that name is refused and left exactly as it was.
    #[tokio::test]
    async fn the_fix_branch_is_created_once_and_never_overwritten() {
        let _lock = crate::execution::worktree::test_env_lock();
        let (_container, repo) = repo_with_a_branch_to_merge("nucleos-gitexec-fixbranch-");
        let roots = space_free_tempdir("nucleos-gitexec-wt-");
        let _env = WorktreeRootEnv::set(roots.path());

        // A merge, then its revert, both made by hand on master: the sha under test is the revert.
        let seed = sha_of(&repo, "master");
        git_must(&repo, &["merge", "--no-ff", "-m", "merge feat/x", "feat/x"]);
        let merge = sha_of(&repo, "master");
        git_must(&repo, &["revert", "-m", "1", "--no-edit", "HEAD"]);
        let revert = sha_of(&repo, "master");

        let branch = "fix/feat-x-1a2b3c4";
        let tip = prepare_fix_branch(&repo, &revert, branch, deadline())
            .await
            .expect("the first call creates the branch");

        assert_eq!(sha_of(&repo, &format!("refs/heads/{branch}")), tip);
        assert_eq!(
            sha_of(&repo, &format!("{tip}^1")),
            revert,
            "the branch's first commit is built on the revert"
        );
        assert_eq!(
            sha_of(&repo, &format!("{tip}^{{tree}}")),
            sha_of(&repo, &format!("{merge}^{{tree}}")),
            "the revert of the revert puts the merge's tree back"
        );
        assert_ne!(seed, tip);

        let again = prepare_fix_branch(&repo, &revert, branch, deadline())
            .await
            .expect("a second call adopts the branch it made");
        assert_eq!(again, tip, "adopted, not recreated");

        // A branch of somebody else's under the same name is never moved.
        let foreign = "fix/feat-x-aaaaaaa";
        git_must(&repo, &["branch", foreign, &seed]);
        let error = prepare_fix_branch(&repo, &revert, foreign, deadline())
            .await
            .expect_err("a branch that is not ours must be refused");
        assert!(!error.is_empty());
        assert_eq!(
            sha_of(&repo, &format!("refs/heads/{foreign}")),
            seed,
            "the foreign branch was moved"
        );
    }

    /// A dirty integration worktree is reset before the next operation.
    #[tokio::test]
    async fn a_dirty_integration_worktree_is_reset_before_the_next_operation() {
        let _lock = crate::execution::worktree::test_env_lock();
        let (_container, repo) = repo_with_a_branch_to_merge("nucleos-gitexec-reset-");
        let roots = space_free_tempdir("nucleos-gitexec-wt-");
        let _env = WorktreeRootEnv::set(roots.path());

        compute_merge(&repo, "feat/x", "master", deadline())
            .await
            .expect("the first compute creates the worktree");

        // Left exactly as a killed operation would leave it: HEAD on the merge commit, a tracked
        // file modified, and untracked litter. `feature.txt` is the one that bites — `master` does
        // not have it, so the next `checkout --detach master` has to delete it, and git refuses to
        // delete a file with local modifications. Without the reset, the second compute fails at its
        // first command.
        let integration = integration_worktree(&repo);
        std::fs::write(integration.join("feature.txt"), "half-applied\n").expect("write");
        std::fs::write(integration.join("litter.txt"), "left behind\n").expect("write");

        let computed = compute_merge(&repo, "feat/x", "master", deadline())
            .await
            .expect("a dirty integration worktree must not fail the next operation");

        assert_ne!(
            computed.new, computed.old,
            "the second merge still computed"
        );
        assert!(
            !integration.join("litter.txt").exists(),
            "untracked litter is cleaned too, or it accumulates for the life of the project"
        );
    }

    /// The post-merge gate's tree: created detached at the asked sha, and on reuse reset, cleaned
    /// and moved to the next sha. It never touches a branch ref, so it is not a vcs-queue operation.
    #[tokio::test]
    async fn the_postgate_worktree_is_created_and_reset_at_the_target_sha() {
        let _lock = crate::execution::worktree::test_env_lock();
        let (_container, repo) = repo_with_a_branch_to_merge("nucleos-gitexec-postgate-");
        let roots = space_free_tempdir("nucleos-gitexec-pgwt-");
        let _env = WorktreeRootEnv::set(roots.path());
        let master = sha_of(&repo, "master");
        let feature = sha_of(&repo, "feat/x");
        assert_ne!(master, feature);

        let path = prepare_postgate_worktree(&repo, &master, deadline())
            .await
            .expect("the first prepare creates the worktree");
        assert_eq!(
            path.file_name().and_then(|n| n.to_str()),
            Some("postgate-repo")
        );
        assert_eq!(sha_of(&path, "HEAD"), master);
        assert!(!path.join("feature.txt").exists());

        // Left as a killed gate would leave it: a tracked file modified and untracked litter.
        std::fs::write(path.join("seed.txt"), "half-applied\n").expect("write");
        std::fs::write(path.join("litter.txt"), "left behind\n").expect("write");

        let again = prepare_postgate_worktree(&repo, &feature, deadline())
            .await
            .expect("a dirty postgate worktree must not fail the next gate");
        assert_eq!(again, path, "the same directory is reused");
        assert_eq!(sha_of(&path, "HEAD"), feature, "moved to the new sha");
        assert!(!path.join("litter.txt").exists(), "litter is cleaned");
        assert_eq!(
            std::fs::read_to_string(path.join("seed.txt")).expect("seed"),
            "seed\n",
            "tracked edits are reset"
        );
        assert!(path.join("feature.txt").exists());
    }

    /// An empty directory where the postgate tree belongs is the leftover of an interrupted removal;
    /// it is replaced by a working worktree instead of blocking every gate.
    #[tokio::test]
    async fn an_empty_orphan_directory_is_replaced_by_the_postgate_worktree() {
        let _lock = crate::execution::worktree::test_env_lock();
        let (_container, repo) = repo_with_a_branch_to_merge("nucleos-gitexec-pgorphan-");
        let roots = space_free_tempdir("nucleos-gitexec-pgorphan-wt-");
        let _env = WorktreeRootEnv::set(roots.path());
        let master = sha_of(&repo, "master");

        let orphan = crate::verify::postgate::postgate_worktree(&repo);
        std::fs::create_dir_all(&orphan).expect("an empty orphan directory");

        let path = prepare_postgate_worktree(&repo, &master, deadline())
            .await
            .expect("an empty orphan directory must not block the postgate worktree");
        assert_eq!(path, orphan);
        assert!(path.join(".git").is_file(), "a linked worktree was created");
        assert_eq!(sha_of(&path, "HEAD"), master);
    }

    /// The data-loss guard stays: a non-empty directory that is not a worktree is refused untouched.
    #[tokio::test]
    async fn a_non_empty_plain_directory_is_still_refused_for_the_postgate_worktree() {
        let _lock = crate::execution::worktree::test_env_lock();
        let (_container, repo) = repo_with_a_branch_to_merge("nucleos-gitexec-pgplain-");
        let roots = space_free_tempdir("nucleos-gitexec-pgplain-wt-");
        let _env = WorktreeRootEnv::set(roots.path());
        let master = sha_of(&repo, "master");

        let plain = crate::verify::postgate::postgate_worktree(&repo);
        std::fs::create_dir_all(&plain).expect("a plain directory");
        std::fs::write(plain.join("keep.txt"), "not ours\n").expect("write");

        let error = prepare_postgate_worktree(&repo, &master, deadline())
            .await
            .expect_err("a non-empty directory that is not a worktree must be refused");
        assert!(error.contains("is not a git worktree"), "got: {error}");
        assert_eq!(
            std::fs::read_to_string(plain.join("keep.txt")).expect("read"),
            "not ours\n",
            "the refused directory is left untouched"
        );
    }

    /// The proof tree of `verify::probe` is its own directory, apart from the post-merge gate's.
    #[tokio::test]
    async fn the_probe_worktree_is_its_own_directory_and_moves_to_the_sha() {
        let _lock = crate::execution::worktree::test_env_lock();
        let (_container, repo) = repo_with_a_branch_to_merge("nucleos-gitexec-probe-");
        let roots = space_free_tempdir("nucleos-gitexec-pbwt-");
        let _env = WorktreeRootEnv::set(roots.path());
        let master = sha_of(&repo, "master");
        let feature = sha_of(&repo, "feat/x");

        let postgate = prepare_postgate_worktree(&repo, &feature, deadline())
            .await
            .expect("postgate tree");
        let probe = prepare_probe_worktree(&repo, &master, deadline())
            .await
            .expect("probe tree");

        assert_ne!(postgate, probe);
        assert_eq!(
            probe.file_name().and_then(|n| n.to_str()),
            Some("probe-repo")
        );
        assert_eq!(sha_of(&probe, "HEAD"), master);
        assert_eq!(
            sha_of(&postgate, "HEAD"),
            feature,
            "the postgate tree is untouched"
        );

        // Dirty, then re-prepared: the same directory, reset.
        std::fs::write(
            probe.join("litter.txt"),
            "left behind
",
        )
        .expect("write");
        let again = prepare_probe_worktree(&repo, &feature, deadline())
            .await
            .expect("re-prepare");
        assert_eq!(again, probe);
        assert_eq!(sha_of(&probe, "HEAD"), feature);
        assert!(!probe.join("litter.txt").exists());
    }

    /// The bisection's candidate list: the first-parent commits of `(base, tip]`, oldest first,
    /// with the commits of a merged side branch left out and a flag on whoever changes the map.
    #[tokio::test]
    async fn first_parent_commits_lists_the_range_oldest_first_and_flags_map_changes() {
        let (_container, repo) = repo_with_a_branch_to_merge("nucleos-gitexec-fpc-");
        let commit = |name: &str, content: &str, message: &str| {
            std::fs::write(repo.join(name), content).expect("write");
            assert!(git_ok(&repo, &[OsStr::new("add"), OsStr::new("-A")]));
            assert!(git_ok(
                &repo,
                &[OsStr::new("commit"), OsStr::new("-m"), OsStr::new(message)]
            ));
            sha_of(&repo, "HEAD")
        };
        let base = sha_of(&repo, "master");
        let c1 = commit("one.txt", "1\n", "c1");
        // A merge whose side branch carries a commit of its own: only the merge is first-parent.
        assert!(git_ok(
            &repo,
            &[
                OsStr::new("merge"),
                OsStr::new("--no-ff"),
                OsStr::new("-m"),
                OsStr::new("merge feat/x"),
                OsStr::new("feat/x")
            ]
        ));
        let merge = sha_of(&repo, "HEAD");
        let side = sha_of(&repo, "feat/x");
        let c3 = commit(
            crate::tests_map::MAP_FILE,
            "version: 1\n",
            "c3 adds the map",
        );

        let listed = first_parent_commits(&repo, &base, &c3, deadline())
            .await
            .expect("the range lists");
        assert_eq!(
            listed,
            vec![
                (c1.clone(), false),
                (merge.clone(), false),
                (c3.clone(), true)
            ],
            "oldest first, the side branch's own commit absent, only the map change flagged"
        );
        assert!(listed.iter().all(|(sha, _)| *sha != side));

        // An empty range lists nothing, and a base git cannot resolve is an error.
        assert!(
            first_parent_commits(&repo, &c3, &c3, deadline())
                .await
                .expect("an empty range")
                .is_empty()
        );
        assert!(
            first_parent_commits(&repo, "no-such-ref", &c3, deadline())
                .await
                .is_err()
        );
    }

    /// The `.git` guard, and the reason it must run before any git command is pointed at that
    /// directory. `git -C <dir>` walks UP until it finds a repository, so a directory that is not a
    /// worktree does not make `reset --hard` fail — it makes it succeed against whatever repository
    /// encloses it, reverting every uncommitted tracked change there and exiting 0.
    #[tokio::test]
    async fn a_directory_that_is_not_a_worktree_is_refused_before_git_is_pointed_at_it() {
        let _lock = crate::execution::worktree::test_env_lock();
        let (_container, repo) = repo_with_a_branch_to_merge("nucleos-gitexec-guard-");

        // The sacrificial repository, left in the three states the commands behind the guard would
        // each destroy: mid-conflict (what `merge --abort` clears), one tracked file modified (what
        // `reset --hard` reverts) and one untracked file (what a `clean` given a wider scope would
        // remove). `work.txt` is committed before the conflict exists, so it moves only if
        // `reset --hard` walked up.
        let (_enclosure, enclosing) = init_contained_repo("nucleos-gitexec-enclosing-");
        std::fs::write(enclosing.join("work.txt"), "committed\n").expect("write");
        assert!(git_ok(&enclosing, &[OsStr::new("add"), OsStr::new("-A")]));
        assert!(git_ok(
            &enclosing,
            &[OsStr::new("commit"), OsStr::new("-m"), OsStr::new("work")]
        ));
        assert!(git_ok(
            &enclosing,
            &[OsStr::new("branch"), OsStr::new("-M"), OsStr::new("master")]
        ));
        assert!(git_ok(
            &enclosing,
            &[
                OsStr::new("checkout"),
                OsStr::new("-b"),
                OsStr::new("feat/x")
            ]
        ));
        std::fs::write(enclosing.join("seed.txt"), "theirs\n").expect("write");
        assert!(git_ok(
            &enclosing,
            &[
                OsStr::new("commit"),
                OsStr::new("-am"),
                OsStr::new("theirs")
            ]
        ));
        assert!(git_ok(
            &enclosing,
            &[OsStr::new("checkout"), OsStr::new("master")]
        ));
        std::fs::write(enclosing.join("seed.txt"), "ours\n").expect("write");
        assert!(git_ok(
            &enclosing,
            &[OsStr::new("commit"), OsStr::new("-am"), OsStr::new("ours")]
        ));
        assert!(
            !git_ok(&enclosing, &[OsStr::new("merge"), OsStr::new("feat/x")]),
            "the setup needs the conflict, so that there is a merge left to abort"
        );
        let merge_head = enclosing.join(".git").join("MERGE_HEAD");
        assert!(merge_head.exists(), "the enclosing repository is mid-merge");
        std::fs::write(enclosing.join("work.txt"), "uncommitted work\n").expect("write");
        std::fs::write(enclosing.join("untracked.txt"), "not in the index\n").expect("write");

        // The worktree root, and so the integration directory, INSIDE that repository.
        let roots = enclosing.join("roots");
        let _env = WorktreeRootEnv::set(&roots);
        let integration = integration_worktree(&repo);
        std::fs::create_dir_all(&integration).expect("a directory that is not a worktree");
        // Not empty: an empty directory is an orphan and is replaced, not refused.
        std::fs::write(integration.join("keep.txt"), "not ours\n").expect("write");

        let outcome = compute_merge(&repo, "feat/x", "master", deadline())
            .await
            .expect_err("a directory that is not a worktree must be refused, not used");

        match outcome {
            // The row was executable and the environment was not, so an EMPTY tail (`failed` with
            // `output_tail IS NOT NULL`) rather than the NULL that means the row itself could
            // not be executed.
            Outcome::Failed {
                reason,
                exit_code,
                output_tail,
            } => {
                assert!(reason.contains("is not a git worktree"), "got: {reason}");
                assert_eq!(exit_code, None, "nothing ran, so nothing exited");
                assert!(
                    output_tail.is_empty(),
                    "no command printed anything: {output_tail}"
                );
            }
            other => panic!("the guard reports a Failed, got {other:?}"),
        }

        // The two that carry the property: each goes red if the guard is deleted, or moved below the
        // command it stands in front of.
        assert!(
            merge_head.exists(),
            "the guard runs BEFORE `merge --abort`, which would otherwise have cleared this"
        );
        assert_eq!(
            std::fs::read_to_string(enclosing.join("work.txt")).expect("read"),
            "uncommitted work\n",
            "`reset --hard` walked up and reverted the enclosing repository's uncommitted work"
        );
        // Weaker than those two, and kept for what it pins rather than what it catches today:
        // `clean -fd` is cwd-relative, so it could only ever reach this file if the argv gained a
        // path or the command were pointed somewhere wider.
        assert!(
            enclosing.join("untracked.txt").exists(),
            "`clean` reached beyond the directory it was pointed at"
        );
        assert!(
            integration.exists(),
            "the guard reports the directory and never removes it — a wrong removal is the thing it exists to avoid"
        );
    }

    /// The other half of that guard, and the half `is_file()` is the whole point of.
    #[tokio::test]
    async fn a_standalone_repository_where_the_integration_worktree_goes_is_refused_rather_than_reset()
     {
        let _lock = crate::execution::worktree::test_env_lock();
        let (_container, repo) = repo_with_a_branch_to_merge("nucleos-gitexec-standalone-");
        let roots = space_free_tempdir("nucleos-gitexec-wt-");
        let _env = WorktreeRootEnv::set(roots.path());

        // Somebody's own repository, exactly where the integration worktree belongs, holding the two
        // things `reset --hard` and `clean -fd` would each take.
        let integration = integration_worktree(&repo);
        initialize_repo(&integration);
        assert!(
            integration.join(".git").is_dir(),
            "a standalone repository has a `.git` DIRECTORY — a linked worktree has a `.git` file, and telling the two apart is what this guard does"
        );
        std::fs::write(integration.join("seed.txt"), "somebody's work\n").expect("write");
        std::fs::write(integration.join("untracked.txt"), "not in the index\n").expect("write");

        let outcome = compute_merge(&repo, "feat/x", "master", deadline())
            .await
            .expect_err("a repository that is not our worktree must be refused, not reset");

        match outcome {
            Outcome::Failed { reason, .. } => {
                assert!(reason.contains("is not a git worktree"), "got: {reason}")
            }
            other => panic!("the guard reports a Failed, got {other:?}"),
        }

        // The two that carry the property, and the two that survive the guard merely being MOVED
        // below the commands it stands in front of — where the reason above still reads correctly.
        assert_eq!(
            std::fs::read_to_string(integration.join("seed.txt")).expect("read"),
            "somebody's work\n",
            "`reset --hard` reverted uncommitted work in a repository the daemon does not own"
        );
        assert!(
            integration.join("untracked.txt").exists(),
            "`clean -fd` removed a file from a repository the daemon does not own"
        );
    }

    /// The target is a branch nobody has checked out — `release`, not `master`. That is the common
    /// case: an agent merging into a branch no human is standing on.
    #[tokio::test]
    async fn a_branch_nobody_has_open_is_moved_by_compare_and_swap() {
        let _lock = crate::execution::worktree::test_env_lock();
        let (_container, repo) = repo_with_a_branch_to_merge("nucleos-gitexec-cas-");
        let roots = space_free_tempdir("nucleos-gitexec-wt-");
        let _env = WorktreeRootEnv::set(roots.path());
        assert!(git_ok(
            &repo,
            &[OsStr::new("branch"), OsStr::new("release")]
        ));

        // Captured before the *compute*, not merely before the publish: `compute_merge` checks
        // `release` out in the integration worktree, and taking the reading here pins that it does
        // so without disturbing the branch the user is standing on either.
        let master_before = sha_of(&repo, "master");

        let computed = compute_merge(&repo, "feat/x", "release", deadline())
            .await
            .expect("compute");
        let new = computed.new.clone();

        let outcome = publish(&repo, "release", computed, deadline()).await;

        match outcome {
            Outcome::Succeeded { sha, .. } => assert_eq!(sha.as_deref(), Some(new.as_str())),
            other => panic!("expected a published merge, got {other:?}"),
        }
        assert_eq!(sha_of(&repo, "release"), new, "the branch moved");
        assert_eq!(
            sha_of(&repo, "master"),
            master_before,
            "publishing into `release` must not move the branch the user is standing on"
        );
    }

    /// The second lock doing its job. Between computing and publishing, something else moved the ref —
    /// another daemon, a human in a terminal. Overwriting would silently discard their commit.
    #[tokio::test]
    async fn a_target_that_moved_between_computing_and_publishing_is_refused() {
        let _lock = crate::execution::worktree::test_env_lock();
        let (_container, repo) = repo_with_a_branch_to_merge("nucleos-gitexec-raced-");
        let roots = space_free_tempdir("nucleos-gitexec-wt-");
        let _env = WorktreeRootEnv::set(roots.path());
        assert!(git_ok(
            &repo,
            &[OsStr::new("branch"), OsStr::new("release")]
        ));

        let computed = compute_merge(&repo, "feat/x", "release", deadline())
            .await
            .expect("compute");

        // Somebody else moves `release` while the merge was being computed.
        let elsewhere = sha_of(&repo, "feat/x");
        assert!(git_ok(
            &repo,
            &[
                OsStr::new("update-ref"),
                OsStr::new("refs/heads/release"),
                OsStr::new(&elsewhere)
            ]
        ));

        let outcome = publish(&repo, "release", computed, deadline()).await;

        match outcome {
            Outcome::Failed { reason, .. } => assert!(
                reason.contains("moved"),
                "the reason must say what to do about it: {reason}"
            ),
            other => panic!("a raced publish is a Failed, got {other:?}"),
        }
        assert_eq!(
            sha_of(&repo, "release"),
            elsewhere,
            "the other party's commit is still there — nothing was overwritten"
        );
    }

    /// The ordinary case: HEAD, the index and the files move together, so
    /// `git status` tells the truth immediately afterwards.
    #[tokio::test]
    async fn a_branch_somebody_has_open_is_fast_forwarded_in_place() {
        let _lock = crate::execution::worktree::test_env_lock();
        let (_container, repo) = repo_with_a_branch_to_merge("nucleos-gitexec-ff-");
        let roots = space_free_tempdir("nucleos-gitexec-wt-");
        let _env = WorktreeRootEnv::set(roots.path());

        let computed = compute_merge(&repo, "feat/x", "master", deadline())
            .await
            .expect("compute");
        let new = computed.new.clone();

        let outcome = publish(&repo, "master", computed, deadline()).await;

        assert!(
            matches!(outcome, Outcome::Succeeded { .. }),
            "got {outcome:?}"
        );
        assert_eq!(sha_of(&repo, "HEAD"), new, "HEAD moved");
        assert_eq!(sha_of(&repo, "master"), new, "and so did the branch");
        assert_eq!(
            std::fs::read_to_string(repo.join("feature.txt")).expect("read"),
            "from the branch\n",
            "and so did the files — this is what publishing separately buys"
        );
        let status = Command::new("git")
            .arg("-C")
            .arg(&repo)
            .args(["status", "--porcelain"])
            .output()
            .expect("git");
        assert!(
            status.stdout.is_empty(),
            "nothing shows as uncommitted: the repository is not lying about what happened"
        );
    }

    /// End to end: somebody is standing on the target branch in a worktree of their own, and the queue
    /// lands the merge underneath them, HEAD, index and files together. Runs through
    /// `GitExecutor::execute` so the whole composition is covered. `status --porcelain` is the
    /// assertion that carries it: moving only the ref would show every merged file as a staged deletion.
    #[tokio::test]
    async fn a_merge_into_a_branch_somebody_has_open_moves_their_whole_worktree() {
        use crate::execution::vcs::VcsExecutor;

        let _lock = crate::execution::worktree::test_env_lock();
        let (container, repo) = repo_with_a_branch_to_merge("nucleos-gitexec-holderff-");
        let roots = space_free_tempdir("nucleos-gitexec-wt-");
        let _env = WorktreeRootEnv::set(roots.path());

        // The holder: somebody's own linked worktree with `release` checked out and a clean working
        // copy. `release` rather than `master`, because `master` is held by the main checkout and a
        // LINKED worktree is precisely what the test above cannot reach. Placed beside the
        // repository rather than under `NUCLEOS_WORKTREE_ROOT`: this worktree belongs to the user,
        // and that root is where the daemon's own directories go.
        let holder = container.path().join("holder");
        assert!(git_ok(
            &repo,
            &[
                OsStr::new("worktree"),
                OsStr::new("add"),
                OsStr::new("-b"),
                OsStr::new("release"),
                holder.as_os_str()
            ]
        ));
        let before = sha_of(&repo, "release");

        let outcome = GitExecutor::default()
            .execute(&crate::execution::vcs::ClaimedRequest {
                id: 1,
                op: crate::execution::vcs::Op::Merge {
                    source: "feat/x".into(),
                    target: "release".into(),
                },
                project_id: "alpha".to_owned(),
                project_root: repo.to_string_lossy().into_owned(),
                from_resolution: false,
                run_id: None,
                approved_map_blob: None,
                integration_branch: None,
            })
            .await;

        let sha = match outcome {
            Outcome::Succeeded { sha, .. } => sha.expect("this operation names an object id"),
            other => panic!("expected a published merge, got {other:?}"),
        };
        // The sha the row reports IS the merge commit, established from its parents rather than by
        // taking the row's word for it: first parent the old target, second the source.
        assert_eq!(
            sha_of(&repo, &format!("{sha}^1")),
            before,
            "the reported sha is a merge whose first parent is where `release` was"
        );
        assert_eq!(
            sha_of(&repo, &format!("{sha}^2")),
            sha_of(&repo, "feat/x"),
            "and whose second parent is what was merged in"
        );

        assert_eq!(
            sha_of(&repo, "refs/heads/release"),
            sha,
            "the target branch ref moved"
        );
        // The holder's `HEAD` is a SYMREF to `refs/heads/release`, so it follows the ref and cannot go
        // red while the assertion above is green; it only catches a publish that left the holder
        // DETACHED. The `status` assertion below is the one that separates a moved ref from a moved
        // worktree.
        assert_eq!(
            sha_of(&holder, "HEAD"),
            sha,
            "and the holder's HEAD is at it"
        );

        // Separates "the ref moved" from "the user's worktree moved".
        let status = Command::new("git")
            .arg("-C")
            .arg(&holder)
            .args(["status", "--porcelain"])
            .output()
            .expect("git should start");
        assert!(
            status.stdout.is_empty(),
            "the holder's index and files agree with its HEAD — a ref moved out from under it would show the merge backwards here; got: {}",
            String::from_utf8_lossy(&status.stdout)
        );

        // And the merge is on disk where the human will look for it. Byte-exact rather than merely
        // present, which `initialize_repo`'s `core.autocrlf false` is what makes possible on Windows.
        assert_eq!(
            std::fs::read_to_string(holder.join("feature.txt"))
                .expect("the file the merged branch introduced is in the holder's working copy"),
            "from the branch\n",
            "with the bytes the branch had"
        );
    }

    /// The whole design in one assertion. The user was in the middle of editing a file the merge
    /// touches; the merge does not happen to them, and their bytes are exactly where they left them.
    #[tokio::test]
    async fn a_user_s_uncommitted_file_blocks_the_publish_and_survives_it_untouched() {
        let _lock = crate::execution::worktree::test_env_lock();
        let (_container, repo) = repo_with_a_branch_to_merge("nucleos-gitexec-blocked-");
        let roots = space_free_tempdir("nucleos-gitexec-wt-");
        let _env = WorktreeRootEnv::set(roots.path());

        // The user is mid-edit on the file `feat/x` also changed.
        std::fs::write(repo.join("feature.txt"), "half-finished thought\n").expect("write");

        let before = sha_of(&repo, "master");
        let computed = compute_merge(&repo, "feat/x", "master", deadline())
            .await
            .expect("compute");
        let new = computed.new.clone();
        let computed_tail = computed.output_tail.clone();

        let outcome = publish(&repo, "master", computed, deadline()).await;

        match outcome {
            Outcome::Blocked { output_tail, .. } => {
                assert!(
                    output_tail.contains("feature.txt"),
                    "git names the files itself; we pass them through: {output_tail}"
                );
                // Not enough on its own: the COMPUTE's own diffstat names `feature.txt` too, so the
                // assertion above stays green when the row is wired to `computed.output_tail`
                // instead of the refusal's.
                assert_ne!(
                    output_tail, computed_tail,
                    "the row carries git's refusal, not the merge's own diffstat"
                );
            }
            other => panic!("expected Blocked, got {other:?}"),
        }
        assert_eq!(
            std::fs::read_to_string(repo.join("feature.txt")).expect("read"),
            "half-finished thought\n",
            "byte-for-byte what the user left"
        );
        assert_eq!(sha_of(&repo, "master"), before, "the branch did not move");

        // Nothing was lost: a refused publish rolls nothing back, so the tree, the blobs and both
        // parents are still in this repository and a resubmission after committing or stashing costs
        // one merge and no network.
        assert!(git_ok(
            &repo,
            &[OsStr::new("cat-file"), OsStr::new("-e"), OsStr::new(&new)]
        ));
    }

    /// The invariant `worktree_holding`'s doc comment relies on: the daemon's own worktree is detached,
    /// so it never answers "I have the target open" and can never be fast-forwarded into.
    #[tokio::test]
    async fn an_integration_worktree_never_holds_the_branch_it_merges_into() {
        let _lock = crate::execution::worktree::test_env_lock();
        let (_container, repo) = repo_with_a_branch_to_merge("nucleos-gitexec-detached-");
        let roots = space_free_tempdir("nucleos-gitexec-wt-");
        let _env = WorktreeRootEnv::set(roots.path());

        compute_merge(&repo, "feat/x", "master", deadline())
            .await
            .expect("compute");

        let holder = worktree_holding(&repo, "master", deadline())
            .await
            .expect("list")
            .expect("some worktree has master open — the user's checkout");
        // Compared by what the directory *is* rather than by its path string: a temp path can arrive
        // symlinked or 8.3-shortened, and `Path` equality is case-sensitive for non-prefix components.
        assert_eq!(
            sha_of(&holder, "HEAD"),
            sha_of(&repo, "master"),
            "the user's checkout holds master; the integration worktree is detached and holds nothing"
        );
    }

    /// The re-read of the target ref before the fast-forward, and the one case where it does work
    /// git would not have done for us anyway.
    #[tokio::test]
    async fn a_target_rewound_while_the_merge_computed_is_not_fast_forwarded_back_over() {
        let _lock = crate::execution::worktree::test_env_lock();
        let (_container, repo) = repo_with_a_branch_to_merge("nucleos-gitexec-rewound-");
        let roots = space_free_tempdir("nucleos-gitexec-wt-");
        let _env = WorktreeRootEnv::set(roots.path());

        // A second commit on `master`, so that there is something to rewind past.
        std::fs::write(repo.join("work.txt"), "work\n").expect("write");
        assert!(git_ok(&repo, &[OsStr::new("add"), OsStr::new("-A")]));
        assert!(git_ok(
            &repo,
            &[OsStr::new("commit"), OsStr::new("-m"), OsStr::new("work")]
        ));

        let computed = compute_merge(&repo, "feat/x", "master", deadline())
            .await
            .expect("compute");

        // The user throws that commit away while the merge is being computed — in the very worktree
        // the publish is about to fast-forward.
        assert!(git_ok(
            &repo,
            &[
                OsStr::new("reset"),
                OsStr::new("--hard"),
                OsStr::new("HEAD~1")
            ]
        ));
        let rewound = sha_of(&repo, "master");

        let outcome = publish(&repo, "master", computed, deadline()).await;

        match outcome {
            Outcome::Failed { reason, .. } => assert!(
                reason.contains("moved"),
                "the reason must say what to do about it: {reason}"
            ),
            other => panic!("a raced publish is a Failed, got {other:?}"),
        }
        assert_eq!(
            sha_of(&repo, "master"),
            rewound,
            "the branch is where the user left it — the publish did not undo their reset"
        );
        assert!(
            !repo.join("work.txt").exists(),
            "and their working copy did not get the discarded file back either"
        );
    }

    /// The counterexample that keeps `Blocked` honest, and the reason the classification asks a second
    /// question instead of treating every refusal as the user's fault.
    #[tokio::test]
    async fn a_refusal_the_user_cannot_fix_by_committing_is_not_reported_as_blocked() {
        let _lock = crate::execution::worktree::test_env_lock();
        let (_container, repo) = repo_with_a_branch_to_merge("nucleos-gitexec-notblocked-");
        let roots = space_free_tempdir("nucleos-gitexec-wt-");
        let _env = WorktreeRootEnv::set(roots.path());

        // A second worktree holds `release`; then its directory goes away. Git keeps the registration
        // until something prunes it, so `worktree list` still names a path that is not there.
        let gone = roots.path().join("gone");
        assert!(git_ok(
            &repo,
            &[
                OsStr::new("worktree"),
                OsStr::new("add"),
                OsStr::new("-b"),
                OsStr::new("release"),
                gone.as_os_str()
            ]
        ));
        std::fs::remove_dir_all(&gone).expect("remove the worktree directory");

        let computed = compute_merge(&repo, "feat/x", "release", deadline())
            .await
            .expect("compute");
        let outcome = publish(&repo, "release", computed, deadline()).await;

        assert!(
            matches!(outcome, Outcome::Failed { .. }),
            "a worktree that is not there is not something a human fixes by stashing: {outcome:?}"
        );
    }

    /// The mirror of the test above: the holder's directory is still standing and only its `.git` is
    /// gone, so every `git -C` walks **up** and the *enclosing* repository answers in its place, exit
    /// 0 and all. `status --porcelain` would then report a stranger's uncommitted files and the row
    /// would come back `Blocked`, telling a human to commit work in a repository nobody named. The
    /// enclosure is built on purpose, since `space_free_tempdir` sits inside this repository.
    #[tokio::test]
    async fn a_holder_worktree_whose_git_file_is_gone_is_refused_rather_than_blamed_on_the_user() {
        let _lock = crate::execution::worktree::test_env_lock();
        let (_container, repo) = repo_with_a_branch_to_merge("nucleos-gitexec-holdergone-");

        // The sacrificial repository the walk-up will reach.
        let (_enclosure, enclosing) = init_contained_repo("nucleos-gitexec-holderencl-");
        let enclosing_before = sha_of(&enclosing, "HEAD");

        // The worktree root, and so the holder, INSIDE that repository.
        let roots = enclosing.join("roots");
        let _env = WorktreeRootEnv::set(&roots);
        let holder = roots.join("holder");
        assert!(git_ok(
            &repo,
            &[
                OsStr::new("worktree"),
                OsStr::new("add"),
                OsStr::new("-b"),
                OsStr::new("release"),
                holder.as_os_str()
            ]
        ));
        // The directory survives; only the file naming its admin directory goes. This is what an
        // interrupted move or a half-finished cleanup leaves behind.
        std::fs::remove_file(holder.join(".git")).expect("remove the worktree's .git file");
        assert!(holder.is_dir(), "the directory itself is still standing");

        // The enclosing repository's own uncommitted work — what `status` would report in its place.
        std::fs::write(enclosing.join("seed.txt"), "uncommitted work\n").expect("write");

        let computed = compute_merge(&repo, "feat/x", "release", deadline())
            .await
            .expect("compute");
        let outcome = publish(&repo, "release", computed, deadline()).await;

        match outcome {
            Outcome::Failed { reason, .. } => assert!(
                reason.contains("no longer a git worktree"),
                "the reason must name the directory and what to do: {reason}"
            ),
            other => panic!(
                "a stranger's dirty files are not this user's to commit — expected Failed, got {other:?}"
            ),
        }
        assert_eq!(
            std::fs::read_to_string(enclosing.join("seed.txt")).expect("read"),
            "uncommitted work\n",
            "the enclosing repository's work is untouched"
        );
        assert_eq!(
            sha_of(&enclosing, "HEAD"),
            enclosing_before,
            "and nothing was fast-forwarded into a repository nobody named"
        );
    }

    /// The third guard, on the directory the queue row supplies rather than one this module made.
    #[tokio::test]
    async fn a_project_root_that_is_not_a_repository_is_refused_before_git_is_pointed_at_it() {
        use crate::execution::vcs::VcsExecutor;

        let _lock = crate::execution::worktree::test_env_lock();
        // The sacrificial repository, mergeable exactly as the real project would be.
        let (_enclosure, enclosing) = repo_with_a_branch_to_merge("nucleos-gitexec-rootencl-");
        let enclosing_before = sha_of(&enclosing, "master");
        // Its own uncommitted work, in a file `feat/x` does not touch — so a publish that reached
        // it would have fast-forwarded straight past this rather than being blocked by it.
        std::fs::write(enclosing.join("seed.txt"), "uncommitted work\n").expect("write");

        // What the row names: a directory that exists, is not a repository, and sits INSIDE one.
        // Chunk 3 resolves this string from an agent's cwd, where a stale root or a cwd one level
        // off the project produces exactly this.
        let project_root = enclosing.join("project");
        std::fs::create_dir_all(&project_root).expect("a directory that is not a repository");
        let roots = enclosing.join("roots");
        let _env = WorktreeRootEnv::set(&roots);

        let outcome = GitExecutor::default()
            .execute(&crate::execution::vcs::ClaimedRequest {
                id: 1,
                op: crate::execution::vcs::Op::Merge {
                    source: "feat/x".into(),
                    target: "master".into(),
                },
                project_id: "alpha".to_owned(),
                project_root: project_root.to_string_lossy().into_owned(),
                from_resolution: false,
                run_id: None,
                approved_map_blob: None,
                integration_branch: None,
            })
            .await;

        match outcome {
            // The same shape the other two guards report, and for the same reason: the row was
            // executable and the environment was not, so an empty tail rather than the NULL that
            // means the row itself could not be executed.
            Outcome::Failed {
                reason,
                exit_code,
                output_tail,
            } => {
                assert!(reason.contains("is not a git repository"), "got: {reason}");
                assert!(
                    reason.contains(&project_root.display().to_string()),
                    "the reason names the directory, or nobody can tell which root was wrong: {reason}"
                );
                assert_eq!(exit_code, None, "nothing ran, so nothing exited");
                assert!(
                    output_tail.is_empty(),
                    "no command printed anything: {output_tail}"
                );
            }
            other => panic!("the guard reports a Failed, got {other:?}"),
        }

        // The one that carries the property: this is what moved when the guard was not there.
        assert_eq!(
            sha_of(&enclosing, "master"),
            enclosing_before,
            "the operation ran against the enclosing repository and published into it"
        );
        // The guard runs before ANY git command, not merely before the publish — `worktree add` is
        // the first thing the compute reaches, and it would have registered a worktree in the
        // enclosing repository and created this directory to hold it.
        assert!(
            !roots.exists(),
            "the guard runs BEFORE `worktree add`, which would otherwise have added a worktree to a repository nobody named"
        );
        // Weaker than those two and kept for what it states rather than what it catches: a
        // fast-forward leaves a dirty file it does not need alone, so this survives the unguarded
        // run as well. It pins the promise the pillar makes about the user's bytes.
        assert_eq!(
            std::fs::read_to_string(enclosing.join("seed.txt")).expect("read"),
            "uncommitted work\n",
            "the enclosing repository's uncommitted work is untouched"
        );
    }

    /// The key is a property of the REPOSITORY, and a linked worktree is the case that proves it: its
    /// own directory, its own `.git` (a file, not a directory), its own checked-out branch — and the
    /// same repository. A key that disagreed here would let a merge computed in one worktree run at the
    /// same moment as a merge publishing into another, which is the collision the pillar exists for.
    #[tokio::test]
    async fn a_linked_worktree_and_its_main_checkout_share_one_key() {
        let (container, repo) = init_contained_repo("nucleos-gitexec-key-");
        let linked = container.path().join("linked");
        assert!(git_ok(
            &repo,
            &[
                OsStr::new("worktree"),
                OsStr::new("add"),
                linked.as_os_str(),
                OsStr::new("-b"),
                OsStr::new("side"),
            ]
        ));

        assert_eq!(
            repo_key(&repo, deadline()).await.unwrap(),
            repo_key(&linked, deadline()).await.unwrap()
        );
    }

    /// Two repositories must not collapse into one key, or the fix would buy exclusivity by serializing
    /// the whole machine.
    #[tokio::test]
    async fn two_repositories_have_two_keys() {
        let (_first_container, first) = init_contained_repo("nucleos-gitexec-key-a-");
        let (_second_container, second) = init_contained_repo("nucleos-gitexec-key-b-");

        assert_ne!(
            repo_key(&first, deadline()).await.unwrap(),
            repo_key(&second, deadline()).await.unwrap()
        );
    }

    /// The `git -C` walk-up, for the third time in this file and in a new place.
    #[tokio::test]
    async fn a_directory_inside_a_repository_is_not_given_that_repositorys_key() {
        let (_container, repo) = init_contained_repo("nucleos-gitexec-key-inside-");
        let inside = repo.join("subdir");
        std::fs::create_dir(&inside).expect("create subdirectory");

        let error = repo_key(&inside, deadline()).await.unwrap_err();

        assert!(
            error.contains("not the root of a repository"),
            "unexpected error: {error}"
        );
    }

    /// A directory outside every repository is an error rather than a key — and this is the ONLY
    /// test that reaches the non-zero-exit branch, which is why it does not use
    /// `space_free_tempdir`.
    #[tokio::test]
    async fn a_directory_outside_every_repository_has_no_key() {
        let container = tempfile::tempdir().expect("create a temp directory outside the checkout");

        let error = repo_key(container.path(), deadline()).await.unwrap_err();

        assert!(
            error.contains("is not inside a git repository"),
            "unexpected error: {error}"
        );
    }

    /// The branch a worktree stands on, which is what an approved `git merge X` merges INTO.
    #[tokio::test]
    async fn the_branch_a_worktree_stands_on_is_readable() {
        let (_container, repo) = init_contained_repo("nucleos-gitexec-branch-");

        // `git init` picks `master` or `main` depending on the installed default, and which one it
        // chose is not this function's business — that HEAD's branch is what comes back is.
        let initial = current_branch(&repo, deadline()).await.unwrap();
        assert!(matches!(initial.as_str(), "master" | "main"), "{initial}");

        assert!(git_ok(
            &repo,
            &[
                OsStr::new("checkout"),
                OsStr::new("-b"),
                OsStr::new("feat/x")
            ]
        ));
        assert_eq!(current_branch(&repo, deadline()).await.unwrap(), "feat/x");
    }

    /// A detached HEAD is an answer, not a failure. The decision to refuse it as a merge target is
    /// `vcs::merge_from_command`'s, so that every reason a command is unqueueable lives in one place
    /// rather than half here and half there.
    #[tokio::test]
    async fn a_detached_head_is_reported_rather_than_refused() {
        let (_container, repo) = init_contained_repo("nucleos-gitexec-detached-");
        assert!(git_ok(
            &repo,
            &[OsStr::new("checkout"), OsStr::new("--detach")]
        ));

        assert_eq!(current_branch(&repo, deadline()).await.unwrap(), "HEAD");
    }

    /// The walk-up guard, and here it is worth more than it is for `repo_key`.
    #[tokio::test]
    async fn a_directory_inside_a_worktree_is_not_given_that_worktrees_branch() {
        let (_container, repo) = init_contained_repo("nucleos-gitexec-branch-inside-");
        let inside = repo.join("subdir");
        std::fs::create_dir(&inside).expect("create subdirectory");

        let error = current_branch(&inside, deadline()).await.unwrap_err();

        assert!(
            error.contains("not the root of a worktree"),
            "unexpected error: {error}"
        );
    }

    /// The other refusal. Like `a_directory_outside_every_repository_has_no_key` it does NOT use
    /// `space_free_tempdir`, which sits inside this repository: the test would then pass through the
    /// top-level guard instead, and the non-zero-exit branch could be deleted whole.
    #[tokio::test]
    async fn a_directory_outside_every_repository_has_no_branch() {
        let container = tempfile::tempdir().expect("create a temp directory outside the checkout");

        let error = current_branch(container.path(), deadline())
            .await
            .unwrap_err();

        assert!(
            error.contains("is not inside a git repository"),
            "unexpected error: {error}"
        );
    }

    /// The key the `reference-transaction` hook reads is written to the repository's LOCAL config,
    /// read back by git itself; a directory outside every repository is refused rather than written
    /// to a global file. The non-repo half uses `tempfile::tempdir()` and not `space_free_tempdir`
    /// for the reason `a_directory_outside_every_repository_has_no_branch` gives: the latter can sit
    /// inside this repository.
    #[tokio::test]
    async fn set_integration_config_writes_the_local_key_and_refuses_a_non_repo() {
        let (_container, repo) = init_contained_repo("nucleos-gitexec-integ-config-");

        set_integration_config(&repo, "master", deadline())
            .await
            .expect("a repository accepts the key");

        let output = Command::new("git")
            .arg("-C")
            .arg(&repo)
            .args(["config", "--local", "--get", "nucleos.integrationBranch"])
            .output()
            .expect("git should start");
        assert!(output.status.success(), "the key was not written");
        assert_eq!(String::from_utf8_lossy(&output.stdout).trim(), "master");

        let outside = tempfile::tempdir().expect("create a temp directory outside the checkout");
        let error = set_integration_config(outside.path(), "master", deadline())
            .await
            .unwrap_err();
        assert!(
            error.contains("could not record the integration branch"),
            "unexpected error: {error}"
        );
    }

    /// Sibling of the integration key: the release branch the hook also guards is written to the
    /// LOCAL config as `nucleos.releaseBranch`, and a non-repo is refused rather than written to a
    /// global file (see the integration test above for why the non-repo uses `tempfile::tempdir()`).
    #[tokio::test]
    async fn set_release_config_writes_the_key() {
        let (_container, repo) = init_contained_repo("nucleos-gitexec-release-config-");

        set_release_config(&repo, "master", deadline())
            .await
            .expect("a repository accepts the key");

        let output = Command::new("git")
            .arg("-C")
            .arg(&repo)
            .args(["config", "--local", "--get", "nucleos.releaseBranch"])
            .output()
            .expect("git should start");
        assert!(output.status.success(), "the key was not written");
        assert_eq!(String::from_utf8_lossy(&output.stdout).trim(), "master");

        let outside = tempfile::tempdir().expect("create a temp directory outside the checkout");
        let error = set_release_config(outside.path(), "master", deadline())
            .await
            .unwrap_err();
        assert!(
            error.contains("could not record the release branch"),
            "unexpected error: {error}"
        );
    }

    // ---- master is closed: the queue's own writers pass the real `reference-transaction` hook ----

    /// The `reference-transaction` hook exactly as `scripts/install-hooks.sh` writes it, taken from
    /// the installer's heredoc so these tests break if the shipped text stops letting the queue by.
    fn closed_master_hook_text() -> String {
        const INSTALLER: &str = include_str!("../../../scripts/install-hooks.sh");
        const START: &str = "cat > \"$target/reference-transaction\" <<'HOOK_EOF'\n";
        let installer = INSTALLER.replace("\r\n", "\n");
        let body = installer
            .split_once(START)
            .expect("the installer writes a reference-transaction hook")
            .1;
        let end = body
            .find("\nHOOK_EOF\n")
            .expect("the reference-transaction heredoc is terminated");
        format!("{}\n", &body[..end])
    }

    /// Installs the real hook for `repo` only (a hooks directory beside it, never this checkout's
    /// `.githooks`) and names `master` as the branch it keeps closed. git for Windows runs the hook
    /// with its own `sh`, so nothing here depends on a `bash` on PATH.
    fn close_master(repo: &Path) {
        let hooks = repo
            .parent()
            .expect("a contained repository has a parent")
            .join("closed-master-hooks");
        std::fs::create_dir_all(&hooks).expect("create hooks directory");
        let hook = hooks.join("reference-transaction");
        std::fs::write(&hook, closed_master_hook_text()).expect("write hook");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755))
                .expect("make hook executable");
        }
        git_must_os(
            repo,
            &[
                OsStr::new("config"),
                OsStr::new("core.hooksPath"),
                hooks.as_os_str(),
            ],
        );
        git_must(repo, &["config", "nucleos.integrationBranch", "master"]);
    }

    fn git_must_os(repo: &Path, args: &[&OsStr]) {
        assert!(git_ok(repo, args), "git {args:?} failed in {repo:?}");
    }

    /// git as a human would run it: neither the queue's marker nor the escape hatch, whatever the
    /// environment the test binary was started from carries.
    fn git_by_hand(repo: &Path, args: &[&str]) -> bool {
        Command::new("git")
            .arg("-C")
            .arg(repo)
            .args(args)
            .env_remove(QUEUE_MARKER)
            .env_remove("NUCLEOS_ALLOW_DIRECT_GIT")
            .output()
            .expect("git should start")
            .status
            .success()
    }

    /// The control every queue-writer test below ends on: the same hook still refuses a hand-made
    /// move of `master`, so a hook that never ran cannot turn those tests green. Also checks the
    /// queue's write was not logged as a bypass.
    fn assert_master_is_still_closed(repo: &Path) {
        let tip = sha_of(repo, "refs/heads/master");
        let parent = sha_of(repo, "refs/heads/master^1");
        assert!(
            !git_by_hand(repo, &["update-ref", "refs/heads/master", &parent]),
            "the hook let a hand-made update-ref of master through, so it is not installed"
        );
        assert_eq!(
            sha_of(repo, "refs/heads/master"),
            tip,
            "master moved by hand"
        );
        assert!(
            !repo.join(".git").join("nucleos-direct-writes.log").exists(),
            "a queue write carries the marker and is never logged as a bypass"
        );
    }

    /// Nobody has `master` open, so the publish is `update-ref` in the project root.
    #[tokio::test]
    async fn a_publish_by_update_ref_passes_the_closed_master_hook() {
        let _lock = crate::execution::worktree::test_env_lock();
        let (_container, repo) = repo_with_a_branch_to_merge("nucleos-gitexec-closed-cas-");
        let roots = space_free_tempdir("nucleos-gitexec-wt-");
        let _env = WorktreeRootEnv::set(roots.path());
        // The main checkout lets go of master, so `worktree_holding` finds no holder.
        git_must(&repo, &["checkout", "--detach", "master"]);
        close_master(&repo);

        let computed = compute_merge(&repo, "feat/x", "master", deadline())
            .await
            .expect("compute");
        let new = computed.new.clone();
        let outcome = publish(&repo, "master", computed, deadline()).await;

        match outcome {
            Outcome::Succeeded { sha, .. } => assert_eq!(sha.as_deref(), Some(new.as_str())),
            other => panic!("the queue's update-ref was refused by the hook: {other:?}"),
        }
        assert_eq!(sha_of(&repo, "refs/heads/master"), new, "master advanced");
        assert_master_is_still_closed(&repo);
    }

    /// `master` open in the main checkout — the common case — so the publish is `merge --ff-only`
    /// there, and the checkout's files move with the ref.
    #[tokio::test]
    async fn a_publish_by_fast_forward_passes_the_closed_master_hook() {
        let _lock = crate::execution::worktree::test_env_lock();
        let (_container, repo) = repo_with_a_branch_to_merge("nucleos-gitexec-closed-ff-");
        let roots = space_free_tempdir("nucleos-gitexec-wt-");
        let _env = WorktreeRootEnv::set(roots.path());
        close_master(&repo);
        assert!(!repo.join("feature.txt").exists());

        let computed = compute_merge(&repo, "feat/x", "master", deadline())
            .await
            .expect("compute");
        let new = computed.new.clone();
        let outcome = publish(&repo, "master", computed, deadline()).await;

        match outcome {
            Outcome::Succeeded { sha, .. } => assert_eq!(sha.as_deref(), Some(new.as_str())),
            other => panic!("the queue's fast-forward was refused by the hook: {other:?}"),
        }
        assert_eq!(sha_of(&repo, "refs/heads/master"), new, "master advanced");
        assert!(
            repo.join("feature.txt").exists(),
            "the checkout standing on master moved with it"
        );
        assert_master_is_still_closed(&repo);
    }

    /// `Op::Revert` through the real executor: a merge landed by the queue, then reverted by it,
    /// both under the closed-master hook.
    #[tokio::test]
    async fn a_revert_publish_passes_the_closed_master_hook() {
        let _lock = crate::execution::worktree::test_env_lock();
        let (_container, repo) = repo_with_a_branch_to_merge("nucleos-gitexec-closed-revert-");
        let roots = space_free_tempdir("nucleos-gitexec-wt-");
        let _env = WorktreeRootEnv::set(roots.path());
        close_master(&repo);

        let landed = match land_ordinarily(&repo).await {
            Outcome::Succeeded { sha, .. } => sha.expect("a merge names what it published"),
            other => panic!("the queue's merge was refused by the hook: {other:?}"),
        };
        let reverted = match revert_through_the_queue(&repo, &landed).await {
            Outcome::Succeeded { sha, .. } => sha.expect("a revert names what it published"),
            other => panic!("the queue's revert was refused by the hook: {other:?}"),
        };

        assert_ne!(reverted, landed);
        assert_eq!(
            sha_of(&repo, "refs/heads/master"),
            reverted,
            "master points at the revert"
        );
        assert!(
            !repo.join("feature.txt").exists(),
            "the checkout standing on master moved with the revert"
        );
        assert_master_is_still_closed(&repo);
    }

    /// The merge is computed on a detached HEAD in the integration worktree, so it never writes
    /// `refs/heads/master` and gives the hook nothing to judge before the publish.
    #[tokio::test]
    async fn compute_merge_leaves_the_target_ref_alone_and_the_hook_unseen() {
        let _lock = crate::execution::worktree::test_env_lock();
        let (_container, repo) = repo_with_a_branch_to_merge("nucleos-gitexec-closed-compute-");
        let roots = space_free_tempdir("nucleos-gitexec-wt-");
        let _env = WorktreeRootEnv::set(roots.path());
        close_master(&repo);
        let before = sha_of(&repo, "refs/heads/master");

        let computed = compute_merge(&repo, "feat/x", "master", deadline())
            .await
            .expect("the compute is not refused by the hook");

        assert_eq!(computed.old, before);
        assert_ne!(computed.new, before, "there was something to merge");
        assert_eq!(
            sha_of(&repo, "refs/heads/master"),
            before,
            "computing a merge must not move the target"
        );
        let integration = integration_worktree(&repo);
        assert_eq!(sha_of(&integration, "HEAD"), computed.new);
        assert!(
            !git_by_hand(&integration, &["symbolic-ref", "-q", "HEAD"]),
            "the integration worktree's HEAD is detached, not on a branch"
        );
    }

    /// The other half of the convention: `git commit` on master by hand, without the marker or the
    /// escape, is refused and the ref does not move.
    #[tokio::test]
    async fn a_hand_made_commit_on_the_target_is_refused_by_the_closed_master_hook() {
        let (_container, repo) = repo_with_a_branch_to_merge("nucleos-gitexec-closed-hand-");
        close_master(&repo);
        let before = sha_of(&repo, "refs/heads/master");

        assert!(
            !git_by_hand(&repo, &["commit", "--allow-empty", "-m", "by hand"]),
            "a hand-made commit on master must be refused"
        );
        assert_eq!(sha_of(&repo, "refs/heads/master"), before, "master moved");
    }

    /// A spent budget refuses before spawning, which is what puts this on `run_git`'s sanctioned
    /// list at all.
    #[tokio::test]
    async fn reading_a_branch_on_an_exhausted_budget_refuses_before_running_git() {
        let (_container, repo) = init_contained_repo("nucleos-gitexec-branch-budget-");

        let error = current_branch(&repo, std::time::Instant::now())
            .await
            .unwrap_err();

        assert!(
            error.contains("ran out of time"),
            "unexpected error: {error}"
        );
    }

    /// The comparison the guard makes is between two paths that git and the caller spell differently:
    /// git answers with forward slashes, the caller holds a Windows path. Canonicalising BOTH sides is
    /// what makes the comparison mean "same directory" rather than "same string" — and without it the
    /// guard would reject every valid root, so the two tests above are what hold it.
    #[tokio::test]
    async fn two_spellings_of_one_directory_canonicalise_together() {
        let container = space_free_tempdir("nucleos-gitexec-canon-");
        let nested = container.path().join("a").join("b");
        std::fs::create_dir_all(&nested).expect("create nested directories");

        assert_eq!(
            canonical(&nested).await.unwrap(),
            canonical(&nested.join("..").join("b")).await.unwrap()
        );
    }

    /// A root stored for git loses the verbatim prefix of a drive path and nothing else: `\\?\UNC\…`
    /// would name a different thing without it, and a path that never had one is left as it came.
    #[test]
    fn only_a_verbatim_drive_path_loses_its_prefix() {
        let strip = |text: &str| {
            without_verbatim_prefix(std::path::Path::new(text))
                .to_string_lossy()
                .into_owned()
        };
        assert_eq!(strip(r"\\?\C:\Projects\nucleos"), r"C:\Projects\nucleos");
        assert_eq!(strip(r"\\?\UNC\server\share"), r"\\?\UNC\server\share");
        assert_eq!(strip(r"C:\Projects\nucleos"), r"C:\Projects\nucleos");
        assert_eq!(strip("/home/me/nucleos"), "/home/me/nucleos");
    }

    /// The budget is for the whole operation, and a spent one must refuse before spawning git — the
    /// same guarantee `remaining` gives the merge path, for the same reason: `tokio`'s `Command::output`
    /// spawns the child eagerly, so a spent budget would launch git only to kill it.
    #[tokio::test]
    async fn an_exhausted_budget_refuses_before_running_git() {
        let (_container, repo) = init_contained_repo("nucleos-gitexec-key-budget-");

        let error = repo_key(&repo, std::time::Instant::now())
            .await
            .unwrap_err();

        assert!(
            error.contains("ran out of time"),
            "unexpected error: {error}"
        );
    }

    /// A bare repository beside `repo`, registered as `origin`.
    fn remote_beside(container: &Path, repo: &Path) -> PathBuf {
        let remote = container.join("remote.git");
        assert!(
            Command::new("git")
                .args(["init", "--bare"])
                .arg(&remote)
                .status()
                .expect("git should start")
                .success()
        );
        assert!(git_ok(
            repo,
            &[
                OsStr::new("remote"),
                OsStr::new("add"),
                OsStr::new("origin"),
                remote.as_os_str()
            ]
        ));
        remote
    }

    /// The push end to end, through `execute` the way the daemon runs it.
    #[tokio::test]
    async fn a_push_moves_the_remote_ref_to_the_sha_it_reports() {
        use crate::execution::vcs::VcsExecutor;

        let (container, repo) = repo_with_a_branch_to_merge("nucleos-gitexec-push-");
        let remote = remote_beside(container.path(), &repo);
        let local = sha_of(&repo, "refs/heads/master");

        let outcome = GitExecutor::default()
            .execute(&crate::execution::vcs::ClaimedRequest {
                id: 1,
                op: crate::execution::vcs::Op::Push {
                    remote: "origin".into(),
                    branch: "master".into(),
                },
                project_id: "alpha".to_owned(),
                project_root: repo.to_string_lossy().into_owned(),
                from_resolution: false,
                run_id: None,
                approved_map_blob: None,
                integration_branch: None,
            })
            .await;

        let sha = match outcome {
            Outcome::Succeeded { sha, .. } => sha.expect("this operation names an object id"),
            other => panic!("expected a published push, got {other:?}"),
        };
        assert_eq!(sha, local, "the row reports the sha it sent");
        assert_eq!(
            sha_of(&remote, "refs/heads/master"),
            local,
            "and the remote's branch is at it"
        );
        // The branch NAMED is the one pushed, and nothing else went with it. `feat/x` exists locally
        // and a refspec built from the wrong end, or a `--all`, would carry it too.
        assert!(
            !Command::new("git")
                .arg("-C")
                .arg(&remote)
                .args(["rev-parse", "--verify", "refs/heads/feat/x"])
                .output()
                .expect("git should start")
                .status
                .success(),
            "only the branch the operation named may be published"
        );
    }

    // ---- a push of the integration branch waits for the post-land gate, never for its caller ------

    const GATED_RULES: &str = "gate_command: x\ngate_after_land: true\n";
    /// A well-formed sha no commit of the fixture has: "the gate last judged some other tip green".
    const OTHER_SHA: &str = "0123456789abcdef0123456789abcdef01234567";

    /// A repository with a remote, a rostered project `alpha` whose rules are `rules`, and a pool.
    async fn gated_push_fixture(
        rules: &str,
    ) -> (tempfile::TempDir, PathBuf, PathBuf, sqlx::SqlitePool) {
        let (container, repo) = repo_with_a_branch_to_merge("nucleos-gitexec-gatedpush-");
        let remote = remote_beside(container.path(), &repo);
        write_autopilot_rules(rules);
        let pool = crate::testdb::fresh_pool().await;
        roster(&pool, &repo).await;
        (container, repo, remote, pool)
    }

    fn push_request(repo: &Path, branch: &str, id: i64) -> crate::execution::vcs::ClaimedRequest {
        crate::execution::vcs::ClaimedRequest {
            id,
            op: crate::execution::vcs::Op::Push {
                remote: "origin".into(),
                branch: branch.into(),
            },
            project_id: "alpha".to_owned(),
            project_root: repo.to_string_lossy().into_owned(),
            from_resolution: false,
            run_id: None,
            approved_map_blob: None,
            integration_branch: None,
        }
    }

    async fn execute_push(repo: &Path, pool: &sqlx::SqlitePool, branch: &str) -> Outcome {
        use crate::execution::vcs::VcsExecutor;
        GitExecutor {
            pool: Some(pool.clone()),
            ..GitExecutor::default()
        }
        .execute(&push_request(repo, branch, 1))
        .await
    }

    fn remote_has(remote: &Path, branch: &str) -> bool {
        Command::new("git")
            .arg("-C")
            .arg(remote)
            .args(["rev-parse", "--verify", &format!("refs/heads/{branch}")])
            .output()
            .expect("git should start")
            .status
            .success()
    }

    #[tokio::test]
    async fn a_push_of_a_green_integration_tip_goes_out_at_once() {
        let (_container, repo, remote, pool) = gated_push_fixture(GATED_RULES).await;
        let tip = sha_of(&repo, "refs/heads/master");
        crate::verify::postgate::mark_covered(&pool, "alpha", "master", &tip)
            .await
            .expect("the gate judged the tip green");

        let outcome = execute_push(&repo, &pool, "master").await;

        assert!(
            matches!(&outcome, Outcome::Succeeded { sha: Some(sha), .. } if *sha == tip),
            "expected the push to go out, got {outcome:?}"
        );
        assert_eq!(sha_of(&remote, "refs/heads/master"), tip);
    }

    #[tokio::test]
    async fn a_tip_covered_by_a_verification_counts_as_green() {
        let (_container, repo, remote, pool) = gated_push_fixture(GATED_RULES).await;
        let tip = sha_of(&repo, "refs/heads/master");
        crate::verify::postgate::mark_covered(&pool, "alpha", "master", OTHER_SHA)
            .await
            .expect("some other tip is green");
        sqlx::query("UPDATE postgate_state SET covered_sha = ? WHERE project_id = 'alpha'")
            .bind(&tip)
            .execute(&pool)
            .await
            .expect("cover the tip");

        let outcome = execute_push(&repo, &pool, "master").await;

        assert!(
            matches!(outcome, Outcome::Succeeded { .. }),
            "got {outcome:?}"
        );
        assert_eq!(sha_of(&remote, "refs/heads/master"), tip);
    }

    #[tokio::test]
    async fn a_push_of_a_pending_integration_tip_parks_and_the_remote_does_not_move() {
        let (_container, repo, remote, pool) = gated_push_fixture(GATED_RULES).await;
        let tip = sha_of(&repo, "refs/heads/master");
        crate::verify::postgate::mark_covered(&pool, "alpha", "master", OTHER_SHA)
            .await
            .expect("some other tip is green");

        let outcome = execute_push(&repo, &pool, "master").await;

        match outcome {
            Outcome::AwaitingGate { sha, reason } => {
                assert_eq!(sha, tip, "the park carries the sha it decided on");
                assert!(reason.contains(&tip), "the reason names the sha: {reason}");
                assert!(
                    reason.contains("post-land gate"),
                    "and what it waits for: {reason}"
                );
            }
            other => panic!("expected the push to park, got {other:?}"),
        }
        assert!(
            !remote_has(&remote, "master"),
            "nothing may reach the remote"
        );
    }

    #[tokio::test]
    async fn a_parked_push_goes_out_as_the_green_descendant_of_its_tip() {
        let (_container, repo, remote, pool) = gated_push_fixture(GATED_RULES).await;
        let tip = sha_of(&repo, "refs/heads/master");
        git_stdout(&repo, &["branch", "ahead", &tip]);
        commit_on(&repo, "ahead", &[("d.txt", "d\n")], "descendant");
        let descendant = sha_of(&repo, "refs/heads/ahead");
        crate::verify::postgate::mark_covered(&pool, "alpha", "master", &descendant)
            .await
            .expect("the gate judged the descendant green");

        let outcome = execute_push(&repo, &pool, "master").await;

        assert!(
            matches!(&outcome, Outcome::Succeeded { sha: Some(sha), .. } if *sha == descendant),
            "expected the green descendant to go out, got {outcome:?}"
        );
        assert_eq!(sha_of(&remote, "refs/heads/master"), descendant);
    }

    #[tokio::test]
    async fn a_green_on_an_unrelated_sha_does_not_free_a_parked_push() {
        let (_container, repo, remote, pool) = gated_push_fixture(GATED_RULES).await;
        commit_on(&repo, "master", &[("old.txt", "old\n")], "older");
        let older = sha_of(&repo, "refs/heads/master");
        git_stdout(&repo, &["branch", "side", &older]);
        commit_on(&repo, "side", &[("side.txt", "side\n")], "unrelated");
        let unrelated = sha_of(&repo, "refs/heads/side");
        commit_on(&repo, "master", &[("new.txt", "new\n")], "tip");
        crate::verify::postgate::mark_covered(&pool, "alpha", "master", &unrelated)
            .await
            .expect("a sha that does not contain the tip is green");

        let outcome = execute_push(&repo, &pool, "master").await;

        assert!(
            matches!(outcome, Outcome::AwaitingGate { .. }),
            "green {unrelated} must not free the push, got {outcome:?}"
        );
        assert!(
            !remote_has(&remote, "master"),
            "nothing may reach the remote"
        );
    }

    /// A green behind the tip goes out as a fast-forward while the request keeps waiting for the tip.
    #[tokio::test]
    async fn a_green_behind_the_tip_is_pushed_while_the_request_keeps_awaiting_the_tip() {
        let (_container, repo, remote, pool) = gated_push_fixture(GATED_RULES).await;
        commit_on(&repo, "master", &[("old.txt", "old\n")], "older");
        let older = sha_of(&repo, "refs/heads/master");
        commit_on(&repo, "master", &[("new.txt", "new\n")], "tip");
        let tip = sha_of(&repo, "refs/heads/master");
        crate::verify::postgate::mark_covered(&pool, "alpha", "master", &older)
            .await
            .expect("a sha behind the tip is green");

        let outcome = execute_push(&repo, &pool, "master").await;

        match outcome {
            Outcome::AwaitingGate { sha, reason } => {
                assert_eq!(sha, tip, "the request still waits for the tip");
                assert!(
                    reason.contains(&older),
                    "the reason names the green: {reason}"
                );
            }
            other => panic!("expected the push to keep waiting, got {other:?}"),
        }
        assert_eq!(
            sha_of(&remote, "refs/heads/master"),
            older,
            "the green behind the tip reached the remote"
        );

        // Driven again with nothing new green, it pushes nothing and still waits.
        let again = execute_push(&repo, &pool, "master").await;
        assert!(
            matches!(&again, Outcome::AwaitingGate { reason, .. } if !reason.contains("was pushed")),
            "got {again:?}"
        );
        assert_eq!(sha_of(&remote, "refs/heads/master"), older);
    }

    #[tokio::test]
    async fn a_push_with_no_gate_state_at_all_parks_too() {
        let (_container, repo, remote, pool) = gated_push_fixture(GATED_RULES).await;

        let outcome = execute_push(&repo, &pool, "master").await;

        assert!(
            matches!(outcome, Outcome::AwaitingGate { .. }),
            "got {outcome:?}"
        );
        assert!(!remote_has(&remote, "master"));
    }

    #[tokio::test]
    async fn a_push_of_another_branch_ignores_the_gate() {
        let (_container, repo, remote, pool) = gated_push_fixture(GATED_RULES).await;
        // The gate is not green for anything, and `feat/x` is not the integration branch.
        let outcome = execute_push(&repo, &pool, "feat/x").await;

        assert!(
            matches!(outcome, Outcome::Succeeded { .. }),
            "got {outcome:?}"
        );
        assert_eq!(
            sha_of(&remote, "refs/heads/feat/x"),
            sha_of(&repo, "refs/heads/feat/x")
        );
    }

    #[tokio::test]
    async fn a_push_without_gate_after_land_ignores_the_gate() {
        let (_container, repo, remote, pool) = gated_push_fixture("gate_command: x\n").await;

        let outcome = execute_push(&repo, &pool, "master").await;

        assert!(
            matches!(outcome, Outcome::Succeeded { .. }),
            "got {outcome:?}"
        );
        assert_eq!(
            sha_of(&remote, "refs/heads/master"),
            sha_of(&repo, "refs/heads/master")
        );
    }

    /// No `gate_command` means no gate will ever run, so parking would wait for ever: fail open.
    #[tokio::test]
    async fn gate_after_land_without_a_gate_command_pushes_at_once() {
        let (_container, repo, remote, pool) = gated_push_fixture(
            "gate_after_land: true
",
        )
        .await;

        let outcome = execute_push(&repo, &pool, "master").await;

        assert!(
            matches!(outcome, Outcome::Succeeded { .. }),
            "got {outcome:?}"
        );
        assert_eq!(
            sha_of(&remote, "refs/heads/master"),
            sha_of(&repo, "refs/heads/master")
        );
    }

    /// Unreadable stored rules must not read as "no post-land gate": the push is refused and the remote
    /// does not move.
    #[tokio::test]
    async fn a_push_with_unreadable_rules_is_refused_and_the_remote_does_not_move() {
        let (_container, repo, remote, pool) = gated_push_fixture(GATED_RULES).await;
        crate::project::rules::testing::publish_unreadable("alpha", "autopilot", "broken rules");

        let outcome = execute_push(&repo, &pool, "master").await;

        match outcome {
            Outcome::Failed { reason, .. } => {
                assert!(reason.contains("could not be read"), "{reason}");
                assert!(reason.contains("nothing was pushed"), "{reason}");
                assert!(reason.contains("broken rules"), "{reason}");
            }
            other => panic!("unreadable rules must refuse the push, got {other:?}"),
        }
        assert!(!remote_has(&remote, "master"));
    }

    #[tokio::test]
    async fn an_executor_without_a_database_pushes_as_before() {
        use crate::execution::vcs::VcsExecutor;
        let (_container, repo, remote, _pool) = gated_push_fixture(GATED_RULES).await;

        let outcome = GitExecutor::default()
            .execute(&push_request(&repo, "master", 1))
            .await;

        assert!(
            matches!(outcome, Outcome::Succeeded { .. }),
            "got {outcome:?}"
        );
        assert!(remote_has(&remote, "master"));
    }

    // ---- Red behaviour and the per-land gate with a `release_branch` ----------

    const RELEASE_RULES: &str = "gate_command: x\ngate_after_land: true\nrelease_branch: master\n";

    /// A red integration branch never reaches the release branch: `integ` has a green commit and a
    /// red one on top, and promoting moves `master` to the green one only.
    #[tokio::test]
    async fn a_red_integration_leaves_master_untouched_and_promotes_the_last_green() {
        use crate::execution::vcs::{Branch, Op};

        let (_container, repo, _remote, pool) = gated_push_fixture(RELEASE_RULES).await;
        let before = sha_of(&repo, "refs/heads/master");
        git_stdout(&repo, &["branch", "integ"]);
        commit_on(&repo, "integ", &[("green.txt", "green\n")], "green work");
        let green = sha_of(&repo, "refs/heads/integ");
        commit_on(&repo, "integ", &[("red.txt", "red\n")], "red work");
        let red = sha_of(&repo, "refs/heads/integ");
        assert_ne!(green, red);

        crate::verify::postgate::mark_covered(&pool, "alpha", "integ", &green)
            .await
            .expect("the gate judged the first commit green");
        assert!(
            crate::verify::postgate::start(&pool, "alpha", "integ", &red, None)
                .await
                .expect("start the gate on the red tip")
        );
        assert!(
            crate::verify::postgate::finish_red(&pool, "alpha", &red, &["core".to_owned()])
                .await
                .expect("the gate judged the tip red")
        );
        assert_eq!(
            sha_of(&repo, "refs/heads/master"),
            before,
            "nothing promoted yet"
        );

        let outcome = {
            use crate::execution::vcs::VcsExecutor;
            GitExecutor {
                pool: Some(pool.clone()),
                ..GitExecutor::default()
            }
            .execute(&crate::execution::vcs::ClaimedRequest {
                id: 1,
                op: Op::Promote {
                    from: Branch::new("integ").expect("a branch"),
                    to: Branch::new("master").expect("a branch"),
                },
                project_id: "alpha".to_owned(),
                project_root: repo.to_string_lossy().into_owned(),
                from_resolution: false,
                run_id: None,
                approved_map_blob: None,
                integration_branch: None,
            })
            .await
        };

        assert!(
            matches!(&outcome, Outcome::Succeeded { .. }),
            "the last green sha is promotable, got {outcome:?}"
        );
        assert_eq!(
            sha_of(&repo, "refs/heads/master"),
            green,
            "master took the last green sha"
        );
        assert_ne!(
            sha_of(&repo, "refs/heads/master"),
            red,
            "the red tip must never reach master"
        );
        assert_eq!(
            sha_of(&repo, "refs/heads/integ"),
            red,
            "the integration branch is left as it was"
        );
    }

    /// A red integration is reverted on the integration branch through the queue while `master`
    /// stays where it was; the green that follows the revert is what promotes.
    #[tokio::test]
    async fn a_revert_in_integration_leaves_master_intact_and_the_later_green_promotes() {
        use crate::execution::vcs::{Branch, Op, VcsExecutor};

        let _lock = crate::execution::worktree::test_env_lock();
        let roots = space_free_tempdir("nucleos-gitexec-wt-");
        let _env = WorktreeRootEnv::set(roots.path());
        let (_container, repo, _remote, pool) = gated_push_fixture(RELEASE_RULES).await;
        let before = sha_of(&repo, "refs/heads/master");
        git_stdout(&repo, &["branch", "integ"]);
        git_must(&repo, &["checkout", "integ"]);
        git_must(&repo, &["merge", "--no-ff", "-m", "red land", "feat/x"]);
        git_must(&repo, &["checkout", "master"]);
        let red = sha_of(&repo, "refs/heads/integ");
        assert_ne!(red, before);

        assert!(
            crate::verify::postgate::start(&pool, "alpha", "integ", &red, None)
                .await
                .expect("start the gate on the red tip")
        );
        assert!(
            crate::verify::postgate::finish_red(&pool, "alpha", &red, &["core".to_owned()])
                .await
                .expect("the gate judged the tip red")
        );

        let executor = GitExecutor {
            pool: Some(pool.clone()),
            timeout: LOADED_MACHINE_BUDGET,
            ..GitExecutor::default()
        };
        let request = |op: Op| crate::execution::vcs::ClaimedRequest {
            id: 1,
            op,
            project_id: "alpha".to_owned(),
            project_root: repo.to_string_lossy().into_owned(),
            from_resolution: false,
            run_id: None,
            approved_map_blob: None,
            integration_branch: None,
        };
        let reverted = match executor
            .execute(&request(Op::Revert {
                merge_sha: crate::execution::vcs::CommitSha::from(red.as_str()),
                target: "integ".into(),
            }))
            .await
        {
            Outcome::Succeeded { sha, .. } => sha.expect("a revert names what it published"),
            other => panic!("the revert of the red merge must publish, got {other:?}"),
        };
        assert_eq!(sha_of(&repo, "refs/heads/integ"), reverted);
        assert_eq!(
            sha_of(&repo, "refs/heads/master"),
            before,
            "the revert lives in the integration branch; master is intact"
        );

        crate::verify::postgate::mark_covered(&pool, "alpha", "integ", &reverted)
            .await
            .expect("the gate judged the revert green");
        let promoted = executor
            .execute(&request(Op::Promote {
                from: Branch::new("integ").expect("a branch"),
                to: Branch::new("master").expect("a branch"),
            }))
            .await;
        assert!(
            matches!(&promoted, Outcome::Succeeded { .. }),
            "the later green promotes, got {promoted:?}"
        );
        assert_eq!(sha_of(&repo, "refs/heads/master"), reverted);
    }

    /// The claim gate guards the paths of a claimed task on the integration branch exactly as it did
    /// on `master`: setting `release_branch` changes who is guarded by nothing.
    #[tokio::test]
    async fn claim_gate_is_unchanged_with_a_release_branch() {
        use crate::execution::land::claim_gate::{Landing, Verdict, check};
        use crate::execution::vcs::Branch;
        use crate::task_claims::{self, ClaimOutcome, Holder, HolderKind, NewTask, TaskKind, keys};

        let (_container, repo, _remote, pool) = gated_push_fixture(RELEASE_RULES).await;
        git_stdout(&repo, &["branch", "integ"]);
        let claimed = NewTask {
            key: keys::normalize("file:feature.txt", &repo).expect("a file key"),
            kind: TaskKind::Declared,
            title: "t".to_owned(),
            detail: serde_json::json!({}),
            guard_paths: vec!["feature.txt".to_owned()],
            hint_paths: vec![],
        };
        let holder = Holder {
            kind: HolderKind::Session,
            id: "s1".to_owned(),
            worktree: "C:/elsewhere/wt".to_owned(),
        };
        match task_claims::store::claim(&pool, "alpha", claimed, &holder, chrono::Utc::now())
            .await
            .expect("claim")
        {
            ClaimOutcome::Won { .. } => {}
            ClaimOutcome::Lost { .. } => panic!("the fixture claim lost"),
        }
        let source = Branch::new("feat/x").expect("a branch");
        let target = Branch::new("integ").expect("a branch");
        let landing = |exempt: bool| Landing {
            project_id: "alpha",
            project_root: &repo,
            source: &source,
            target: &target,
            exempt,
            run_id: None,
        };

        let verdict = check(
            &pool,
            &landing(false),
            false,
            deadline(),
            chrono::Utc::now(),
        )
        .await;
        assert!(
            matches!(&verdict, Verdict::Refused(message) if message.contains("file:feature.txt")),
            "a land into the integration branch crossing a guarded path is still refused"
        );
        let exempt = check(&pool, &landing(true), false, deadline(), chrono::Utc::now()).await;
        assert!(
            matches!(exempt, Verdict::Clear),
            "and the exemption (daemon and resolver landings) is the one it always was"
        );
    }

    /// With `release_branch` set, the gate an integration step used to force on every land does not
    /// run: the promotion is where a sha is measured. A red `gate_command` therefore cannot stop the
    /// land, and the step still ran.
    #[tokio::test]
    async fn a_land_with_steps_and_a_release_branch_does_not_run_the_per_land_gate() {
        let _lock = crate::execution::worktree::test_env_lock();
        let (_container, repo) = repo_with_a_branch_to_merge("nucleos-gitexec-steps-release-");
        let roots = space_free_tempdir("nucleos-gitexec-wt-");
        let _env = WorktreeRootEnv::set(roots.path());
        write_autopilot_rules(
            "release_branch: release
gate_command: git cat-file -e HEAD:never-there.txt
integration_steps:
  - id: mv
    kind: program
    program: git
    args: [\"mv\", \"feature.txt\", \"moved.txt\"]
",
        );
        let before = sha_of(&repo, "master");

        let published = match land_with(&repo, None, None, None).await {
            Outcome::Succeeded { sha, .. } => sha.expect("a merge names the commit it published"),
            other => panic!("the per-land gate must not run, got {other:?}"),
        };

        assert_ne!(sha_of(&repo, "master"), before, "nothing was published");
        assert_eq!(sha_of(&repo, "master"), published);
        assert_eq!(
            git_stdout(&repo, &["cat-file", "-t", "master:moved.txt"]),
            "blob",
            "the step still ran on the land"
        );
    }

    /// The mirror of the test above: a merge that publishes straight to the release branch has no
    /// later gate, so the step-forced per-land gate stays, and a red `gate_command` stops it.
    #[tokio::test]
    async fn a_land_with_steps_onto_the_release_branch_itself_still_runs_the_per_land_gate() {
        let _lock = crate::execution::worktree::test_env_lock();
        let (_container, repo) = repo_with_a_branch_to_merge("nucleos-gitexec-steps-onto-rel-");
        let roots = space_free_tempdir("nucleos-gitexec-wt-");
        let _env = WorktreeRootEnv::set(roots.path());
        write_autopilot_rules(
            "release_branch: master
gate_command: git cat-file -e HEAD:never-there.txt
integration_steps:
  - id: mv
    kind: program
    program: git
    args: [\"mv\", \"feature.txt\", \"moved.txt\"]
",
        );
        let before = sha_of(&repo, "master");

        let outcome = land_with(&repo, None, None, None).await;

        assert!(
            matches!(outcome, Outcome::Failed { .. }),
            "the per-land gate must run and fail, got {outcome:?}"
        );
        assert_eq!(sha_of(&repo, "master"), before, "nothing was published");
    }

    /// With the release branch set the integration branch is another one, so a push of `master` is
    /// an ordinary push: it must not park for the post-land gate. The integration branch still does.
    #[tokio::test]
    async fn a_push_of_master_is_not_parked_as_the_integration_branch() {
        let (_container, repo, remote, pool) = gated_push_fixture(RELEASE_RULES).await;
        git_stdout(&repo, &["branch", "integ"]);
        sqlx::query(
            "UPDATE autopilot_state SET integration_branch = 'integ' WHERE project_id = 'alpha'",
        )
        .execute(&pool)
        .await
        .expect("record the integration branch");

        let outcome = execute_push(&repo, &pool, "master").await;

        assert!(
            matches!(outcome, Outcome::Succeeded { .. }),
            "master is the release branch, not the integration branch, got {outcome:?}"
        );
        assert_eq!(
            sha_of(&remote, "refs/heads/master"),
            sha_of(&repo, "refs/heads/master")
        );

        let parked = execute_push(&repo, &pool, "integ").await;
        assert!(
            matches!(parked, Outcome::AwaitingGate { .. }),
            "the integration branch still waits for the gate, got {parked:?}"
        );
        assert!(!remote_has(&remote, "integ"));
    }

    /// The whole loop through the real queue: the push parks, a parked row is not claimed (so there
    /// is no hot loop), a green write requeues it, and the next claim pushes the tip.
    #[tokio::test]
    async fn a_green_write_releases_a_parked_push_and_it_then_goes_out() {
        use crate::execution::vcs::{Op, Origin, ResolvedRepo};

        let (_container, repo, remote, pool) = gated_push_fixture(GATED_RULES).await;
        let tip = sha_of(&repo, "refs/heads/master");
        let resolved = ResolvedRepo::synthetic("alpha", &repo.to_string_lossy(), "alpha");
        let op = Op::Push {
            remote: "origin".into(),
            branch: "master".into(),
        };
        let id = crate::execution::vcs::submit(&pool, &resolved, &op, Origin::Shell)
            .await
            .expect("admit the push");

        let claimed = crate::execution::vcs::claim_next(&pool, "alpha")
            .await
            .expect("claim")
            .expect("the push is queued");
        let outcome = execute_push_claimed(&pool, &claimed).await;
        assert!(
            matches!(outcome, Outcome::AwaitingGate { .. }),
            "got {outcome:?}"
        );
        crate::execution::vcs::finish(&pool, id, outcome)
            .await
            .expect("record the park");

        let status: String = sqlx::query_scalar("SELECT status FROM vcs_requests WHERE id = ?")
            .bind(id)
            .fetch_one(&pool)
            .await
            .expect("read the status");
        assert_eq!(status, "awaiting_gate");
        assert!(
            crate::execution::vcs::claim_next(&pool, "alpha")
                .await
                .expect("claim")
                .is_none(),
            "a parked push is not claimable"
        );
        assert!(!remote_has(&remote, "master"));

        // The gate turns the tip green; the write itself requeues the parked push.
        crate::verify::postgate::mark_covered(&pool, "alpha", "master", &tip)
            .await
            .expect("green");
        let claimed = crate::execution::vcs::claim_next(&pool, "alpha")
            .await
            .expect("claim")
            .expect("the green write requeued the push");
        assert_eq!(claimed.id, id);
        let outcome = execute_push_claimed(&pool, &claimed).await;
        assert!(
            matches!(outcome, Outcome::Succeeded { .. }),
            "got {outcome:?}"
        );
        assert_eq!(sha_of(&remote, "refs/heads/master"), tip);
    }

    async fn execute_push_claimed(
        pool: &sqlx::SqlitePool,
        claimed: &crate::execution::vcs::ClaimedRequest,
    ) -> Outcome {
        use crate::execution::vcs::VcsExecutor;
        GitExecutor {
            pool: Some(pool.clone()),
            ..GitExecutor::default()
        }
        .execute(claimed)
        .await
    }

    /// Released by every write that makes a sha green, not only `mark_covered`.
    #[tokio::test]
    async fn finish_green_requeues_a_parked_push_too() {
        let (_container, repo, _remote, pool) = gated_push_fixture(GATED_RULES).await;
        let id: i64 = sqlx::query_scalar(
            "INSERT INTO vcs_requests (op, args, project_id, project_root, origin, status, created_at, repo_key)
             VALUES ('push', '{\"op\":\"push\",\"remote\":\"origin\",\"branch\":\"master\"}', 'alpha', ?,
                     'shell', 'awaiting_gate', '2026-10-19T00:00:00+00:00', 'alpha')
             RETURNING id",
        )
        .bind(repo.to_string_lossy().into_owned())
        .fetch_one(&pool)
        .await
        .expect("park a push");
        let tip = sha_of(&repo, "refs/heads/master");
        assert!(
            crate::verify::postgate::start(&pool, "alpha", "master", &tip, None)
                .await
                .expect("start the gate")
        );

        assert!(
            crate::verify::postgate::finish_green(&pool, "alpha", &tip)
                .await
                .expect("finish green")
        );

        let status: String = sqlx::query_scalar("SELECT status FROM vcs_requests WHERE id = ?")
            .bind(id)
            .fetch_one(&pool)
            .await
            .expect("read the status");
        assert_eq!(status, "queued");
    }

    /// A rebase nobody has open is computed in isolation and published by compare-and-swap.
    #[tokio::test]
    async fn a_rebase_of_a_branch_nobody_holds_is_published_by_compare_and_swap() {
        use crate::execution::vcs::VcsExecutor;

        let _lock = crate::execution::worktree::test_env_lock();
        let (container, repo) = repo_with_a_branch_to_merge("nucleos-gitexec-rebase-");
        let _env = WorktreeRootEnv::set(&container.path().join("roots"));
        // `master` moves on, so `feat/x` genuinely has somewhere to be replayed onto.
        std::fs::write(repo.join("later.txt"), "later\n").expect("write");
        assert!(git_ok(&repo, &[OsStr::new("add"), OsStr::new("-A")]));
        assert!(git_ok(
            &repo,
            &[OsStr::new("commit"), OsStr::new("-m"), OsStr::new("later")]
        ));
        let master = sha_of(&repo, "refs/heads/master");
        let before = sha_of(&repo, "refs/heads/feat/x");

        let outcome = GitExecutor::default()
            .execute(&crate::execution::vcs::ClaimedRequest {
                id: 1,
                op: crate::execution::vcs::Op::Rebase {
                    branch: "feat/x".into(),
                    onto: "master".into(),
                    worktree: None,
                },
                project_id: "alpha".to_owned(),
                project_root: repo.to_string_lossy().into_owned(),
                from_resolution: false,
                run_id: None,
                approved_map_blob: None,
                integration_branch: None,
            })
            .await;

        let sha = match outcome {
            Outcome::Succeeded { sha, .. } => sha.expect("a rebase names its new tip"),
            other => panic!("expected a published rebase, got {other:?}"),
        };
        assert_ne!(
            sha, before,
            "the commits were replayed, so they are new objects"
        );
        assert_eq!(
            sha_of(&repo, "refs/heads/feat/x"),
            sha,
            "and the branch ref moved to them"
        );
        assert_eq!(
            sha_of(&repo, &format!("{sha}^1")),
            master,
            "replayed onto master, so its first parent is master — a merge would have two parents"
        );
        assert!(
            !Command::new("git")
                .arg("-C")
                .arg(&repo)
                .args(["rev-parse", "--verify", &format!("{sha}^2")])
                .output()
                .expect("git should start")
                .status
                .success(),
            "and no second parent, which is what tells a rebase from a merge"
        );
    }

    /// A branch checked out WHILE it is being rebased is not moved under that checkout. A
    /// `post-rewrite` hook — which git runs in the integration worktree as the rebase finishes —
    /// opens the branch in a worktree of its own, after the first holder check has already passed.
    #[tokio::test]
    async fn a_branch_checked_out_during_its_rebase_is_not_published() {
        use crate::execution::vcs::VcsExecutor;

        let _lock = crate::execution::worktree::test_env_lock();
        let (container, repo) = repo_with_a_branch_to_merge("nucleos-gitexec-rebase-race-");
        let _env = WorktreeRootEnv::set(&container.path().join("roots"));
        std::fs::write(repo.join("later.txt"), "later\n").expect("write");
        assert!(git_ok(&repo, &[OsStr::new("add"), OsStr::new("-A")]));
        assert!(git_ok(
            &repo,
            &[OsStr::new("commit"), OsStr::new("-m"), OsStr::new("later")]
        ));
        let before = sha_of(&repo, "refs/heads/feat/x");

        let holder = container.path().join("holder");
        let hooks = container.path().join("hooks");
        std::fs::create_dir_all(&hooks).expect("create hooks directory");
        let slashed = |path: &Path| path.to_string_lossy().replace('\\', "/");
        let hook = hooks.join("post-rewrite");
        std::fs::write(
            &hook,
            format!(
                "#!/bin/sh\nunset GIT_DIR GIT_WORK_TREE GIT_INDEX_FILE\n\
                 git -C \"{}\" worktree add \"{}\" feat/x >/dev/null 2>&1\n",
                slashed(&repo),
                slashed(&holder)
            ),
        )
        .expect("write hook");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755))
                .expect("make hook executable");
        }
        assert!(git_ok(
            &repo,
            &[
                OsStr::new("config"),
                OsStr::new("core.hooksPath"),
                hooks.as_os_str()
            ]
        ));

        let outcome = GitExecutor::default()
            .execute(&crate::execution::vcs::ClaimedRequest {
                id: 1,
                op: crate::execution::vcs::Op::Rebase {
                    branch: "feat/x".into(),
                    onto: "master".into(),
                    worktree: None,
                },
                project_id: "alpha".to_owned(),
                project_root: repo.to_string_lossy().into_owned(),
                from_resolution: false,
                run_id: None,
                approved_map_blob: None,
                integration_branch: None,
            })
            .await;

        assert!(
            holder.join(".git").exists(),
            "the hook did not open the branch, so this test proves nothing"
        );
        match &outcome {
            Outcome::Blocked { reason, .. } => assert!(
                reason.contains("while it was being rebased"),
                "the refusal must say why: {reason}"
            ),
            other => panic!("a branch opened mid-rebase must be blocked, got {other:?}"),
        }
        assert_eq!(
            sha_of(&repo, "refs/heads/feat/x"),
            before,
            "the branch moved under the worktree that holds it"
        );
    }

    /// A branch somebody has open is refused before anything is computed.
    #[tokio::test]
    async fn a_rebase_of_a_branch_somebody_holds_is_blocked_before_anything_is_computed() {
        use crate::execution::vcs::VcsExecutor;

        let _lock = crate::execution::worktree::test_env_lock();
        let (container, repo) = repo_with_a_branch_to_merge("nucleos-gitexec-rebase-held-");
        let roots = container.path().join("roots");
        let _env = WorktreeRootEnv::set(&roots);
        let holder = container.path().join("holder");
        assert!(git_ok(
            &repo,
            &[
                OsStr::new("worktree"),
                OsStr::new("add"),
                holder.as_os_str(),
                OsStr::new("feat/x")
            ]
        ));
        let before = sha_of(&repo, "refs/heads/feat/x");

        let outcome = GitExecutor::default()
            .execute(&crate::execution::vcs::ClaimedRequest {
                id: 1,
                op: crate::execution::vcs::Op::Rebase {
                    branch: "feat/x".into(),
                    onto: "master".into(),
                    worktree: None,
                },
                project_id: "alpha".to_owned(),
                project_root: repo.to_string_lossy().into_owned(),
                from_resolution: false,
                run_id: None,
                approved_map_blob: None,
                integration_branch: None,
            })
            .await;

        match &outcome {
            Outcome::Blocked { reason, .. } => assert!(
                reason.contains("will not reset a worktree it does not own"),
                "the refusal must say what it declined to do: {reason}"
            ),
            other => panic!("a held branch must be blocked, got {other:?}"),
        }
        assert_eq!(
            sha_of(&repo, "refs/heads/feat/x"),
            before,
            "and nothing was rewritten"
        );
        assert!(
            !integration_worktree(&repo).exists(),
            "the refusal came before any computation, so no integration worktree was even made"
        );
    }

    /// Writes `name` in `dir` and commits it.
    fn commit_file(dir: &Path, name: &str, content: &str) {
        std::fs::write(dir.join(name), content).expect("write");
        assert!(git_ok(dir, &[OsStr::new("add"), OsStr::new("-A")]));
        assert!(git_ok(
            dir,
            &[OsStr::new("commit"), OsStr::new("-m"), OsStr::new(name)]
        ));
    }

    /// `feat/x` checked out in a worktree of its own (the "requester's"), with `master` one commit
    /// ahead of where `feat/x` branched. Returns the worktree.
    fn own_worktree_behind_master(repo: &Path, container: &Path) -> PathBuf {
        let holder = container.join("holder");
        assert!(git_ok(
            repo,
            &[
                OsStr::new("worktree"),
                OsStr::new("add"),
                holder.as_os_str(),
                OsStr::new("feat/x")
            ]
        ));
        commit_file(repo, "later.txt", "later\n");
        holder
    }

    fn rebase_deadline() -> std::time::Instant {
        std::time::Instant::now() + std::time::Duration::from_secs(120)
    }

    /// ON, own worktree, clean: the rebase runs inside it and HEAD moves onto `master`.
    #[tokio::test]
    async fn a_rebase_in_the_requesters_own_clean_worktree_is_performed_there() {
        let _lock = crate::execution::worktree::test_env_lock();
        let (container, repo) = repo_with_a_branch_to_merge("nucleos-gitexec-rebase-own-");
        let holder = own_worktree_behind_master(&repo, container.path());
        let master = sha_of(&repo, "refs/heads/master");
        let before = sha_of(&holder, "HEAD");

        let outcome = rebase(&repo, "feat/x", "master", Some(&holder), rebase_deadline()).await;

        let sha = match outcome {
            Outcome::Succeeded { sha, .. } => sha.expect("a rebase names its new tip"),
            other => panic!("expected a rebase in place, got {other:?}"),
        };
        assert_ne!(sha, before);
        assert_eq!(sha_of(&holder, "HEAD"), sha, "the worktree moved");
        assert_eq!(
            sha_of(&repo, "refs/heads/feat/x"),
            sha,
            "and so did the ref"
        );
        assert_eq!(sha_of(&repo, &format!("{sha}^1")), master, "onto master");
        assert!(holder.join("feature.txt").exists());
        assert!(holder.join("later.txt").exists());
    }

    /// ON, own worktree, dirty: blocked before anything is written.
    #[tokio::test]
    async fn a_rebase_in_a_dirty_own_worktree_is_blocked_and_touches_nothing() {
        let _lock = crate::execution::worktree::test_env_lock();
        let (container, repo) = repo_with_a_branch_to_merge("nucleos-gitexec-rebase-dirty-");
        let holder = own_worktree_behind_master(&repo, container.path());
        let before = sha_of(&holder, "HEAD");
        std::fs::write(holder.join("feature.txt"), "edited, not committed\n").expect("write");

        let outcome = rebase(&repo, "feat/x", "master", Some(&holder), rebase_deadline()).await;

        match &outcome {
            Outcome::Blocked { reason, .. } => {
                assert!(reason.contains("uncommitted changes"), "{reason}")
            }
            other => panic!("a dirty worktree must block, got {other:?}"),
        }
        assert_eq!(sha_of(&holder, "HEAD"), before);
        assert_eq!(
            std::fs::read_to_string(holder.join("feature.txt")).expect("read"),
            "edited, not committed\n",
            "the edit is still there"
        );
    }

    /// ON, own worktree, conflicting: aborted, HEAD back at the original sha, nothing in progress,
    /// and the failure names the file.
    #[tokio::test]
    async fn a_conflicting_rebase_in_the_own_worktree_is_aborted_and_names_the_files() {
        let _lock = crate::execution::worktree::test_env_lock();
        let (container, repo) = repo_with_a_branch_to_merge("nucleos-gitexec-rebase-conflict-");
        let holder = container.path().join("holder");
        assert!(git_ok(
            &repo,
            &[
                OsStr::new("worktree"),
                OsStr::new("add"),
                holder.as_os_str(),
                OsStr::new("feat/x")
            ]
        ));
        // `master` adds the same file `feat/x` added, with other content.
        commit_file(&repo, "feature.txt", "from master\n");
        let before = sha_of(&holder, "HEAD");

        let outcome = rebase(&repo, "feat/x", "master", Some(&holder), rebase_deadline()).await;

        match &outcome {
            Outcome::Failed { reason, .. } => {
                assert!(reason.contains("feature.txt"), "names the file: {reason}");
                assert!(reason.contains("aborted"), "{reason}");
            }
            other => panic!("a conflict must fail, got {other:?}"),
        }
        assert_eq!(sha_of(&holder, "HEAD"), before, "HEAD is back");
        assert_eq!(sha_of(&repo, "refs/heads/feat/x"), before);
        let status = Command::new("git")
            .arg("-C")
            .arg(&holder)
            .args(["status", "--porcelain", "--untracked-files=no"])
            .output()
            .expect("git should start");
        assert!(
            String::from_utf8_lossy(&status.stdout).trim().is_empty(),
            "no conflicted or modified file is left"
        );
        let git_dir = Command::new("git")
            .arg("-C")
            .arg(&holder)
            .args(["rev-parse", "--absolute-git-dir"])
            .output()
            .expect("git should start");
        let git_dir = PathBuf::from(String::from_utf8_lossy(&git_dir.stdout).trim());
        assert!(
            !git_dir.join("rebase-merge").exists(),
            "no rebase in progress"
        );
        assert!(
            !git_dir.join("rebase-apply").exists(),
            "no rebase in progress"
        );
    }

    /// The path `rebase_in_own_worktree` takes when the `git rebase` call itself errors (deadline
    /// kill) with a rebase half done: the shared abort puts HEAD back and clears the rebase state.
    /// The half-done rebase is made by hand, since a killed call cannot be provoked portably.
    #[tokio::test]
    async fn the_abort_after_a_killed_rebase_restores_head_and_clears_the_state() {
        let _lock = crate::execution::worktree::test_env_lock();
        let (container, repo) = repo_with_a_branch_to_merge("nucleos-gitexec-rebase-killed-");
        let holder = container.path().join("holder");
        assert!(git_ok(
            &repo,
            &[
                OsStr::new("worktree"),
                OsStr::new("add"),
                holder.as_os_str(),
                OsStr::new("feat/x")
            ]
        ));
        commit_file(&repo, "feature.txt", "from master\n");
        let before = sha_of(&holder, "HEAD");
        // Stops on the conflict and leaves the rebase in progress, as a killed call would.
        assert!(!git_ok(
            &holder,
            &[OsStr::new("rebase"), OsStr::new("master")]
        ));
        let git_dir = Command::new("git")
            .arg("-C")
            .arg(&holder)
            .args(["rev-parse", "--absolute-git-dir"])
            .output()
            .expect("git should start");
        let git_dir = PathBuf::from(String::from_utf8_lossy(&git_dir.stdout).trim());
        assert!(
            git_dir.join("rebase-merge").exists() || git_dir.join("rebase-apply").exists(),
            "the fixture must leave a rebase in progress"
        );

        assert!(abort_restores(&holder, &git_dir, &before, rebase_deadline()).await);

        assert_eq!(sha_of(&holder, "HEAD"), before);
        assert!(!git_dir.join("rebase-merge").exists());
        assert!(!git_dir.join("rebase-apply").exists());
    }

    /// ON, but the worktree holding the branch is not the requester's: blocked as ever.
    #[tokio::test]
    async fn a_rebase_whose_holder_is_another_worktree_stays_blocked_with_the_grant_given() {
        let _lock = crate::execution::worktree::test_env_lock();
        let (container, repo) = repo_with_a_branch_to_merge("nucleos-gitexec-rebase-other-");
        let holder = own_worktree_behind_master(&repo, container.path());
        let requester = container.path().join("requester");
        std::fs::create_dir_all(&requester).expect("create");
        let before = sha_of(&holder, "HEAD");

        let outcome = rebase(
            &repo,
            "feat/x",
            "master",
            Some(&requester),
            rebase_deadline(),
        )
        .await;

        match &outcome {
            Outcome::Blocked { reason, .. } => {
                assert!(
                    reason.contains("will not reset a worktree it does not own"),
                    "{reason}"
                );
                assert!(
                    !reason.contains("rebase-own-worktree"),
                    "the grant would not help here: {reason}"
                );
            }
            other => panic!("another worktree's branch must be blocked, got {other:?}"),
        }
        assert_eq!(sha_of(&holder, "HEAD"), before);
    }

    /// A rebase request stamped with `worktree`, as the session hook stamps it.
    fn own_worktree_request(repo: &Path, holder: &Path) -> crate::execution::vcs::ClaimedRequest {
        crate::execution::vcs::ClaimedRequest {
            id: 1,
            op: crate::execution::vcs::Op::Rebase {
                branch: "feat/x".into(),
                onto: "master".into(),
                worktree: Some(holder.to_string_lossy().into_owned()),
            },
            project_id: "alpha".to_owned(),
            project_root: repo.to_string_lossy().into_owned(),
            from_resolution: false,
            run_id: None,
            approved_map_blob: None,
            integration_branch: None,
        }
    }

    /// Without the `rebase-own-worktree` declaration the requester's own worktree is still refused,
    /// and the message names the grant and the merge that does work.
    #[tokio::test]
    async fn without_the_grant_an_own_worktree_rebase_is_blocked_and_names_the_grant() {
        use crate::execution::vcs::VcsExecutor;

        let _lock = crate::execution::worktree::test_env_lock();
        let (container, repo) = repo_with_a_branch_to_merge("nucleos-gitexec-rebase-off-");
        let _env = WorktreeRootEnv::set(&container.path().join("roots"));
        let holder = own_worktree_behind_master(&repo, container.path());
        let before = sha_of(&holder, "HEAD");
        let pool = crate::testdb::fresh_pool().await;
        roster(&pool, &repo).await;

        let outcome = GitExecutor {
            pool: Some(pool),
            ..GitExecutor::default()
        }
        .execute(&own_worktree_request(&repo, &holder))
        .await;

        match &outcome {
            Outcome::Blocked { reason, .. } => {
                assert!(
                    reason.contains("will not reset a worktree it does not own"),
                    "{reason}"
                );
                assert!(reason.contains("rebase-own-worktree"), "{reason}");
                assert!(reason.contains("git merge --no-ff <onto>"), "{reason}");
            }
            other => panic!("the default must stay blocked, got {other:?}"),
        }
        assert_eq!(sha_of(&holder, "HEAD"), before, "nothing was touched");
    }

    /// Declared through the project's git permissions: the request goes through and a merge still
    /// lands exactly as before. Withdrawing the declaration (the row is deleted) blocks it again.
    #[tokio::test]
    async fn the_declared_grant_enables_the_own_worktree_rebase_until_it_is_withdrawn() {
        use crate::execution::vcs::VcsExecutor;

        let _lock = crate::execution::worktree::test_env_lock();
        let (container, repo) = repo_with_a_branch_to_merge("nucleos-gitexec-rebase-on-");
        let _env = WorktreeRootEnv::set(&container.path().join("roots"));
        let holder = own_worktree_behind_master(&repo, container.path());
        let before = sha_of(&holder, "HEAD");
        let pool = crate::testdb::fresh_pool().await;
        roster(&pool, &repo).await;
        let executor = GitExecutor {
            pool: Some(pool.clone()),
            ..GitExecutor::default()
        };

        crate::project::policy::declare_git_op(&pool, "alpha", "rebase-own-worktree")
            .await
            .expect("declare the grant");
        let outcome = executor
            .execute(&own_worktree_request(&repo, &holder))
            .await;
        match outcome {
            Outcome::Succeeded { sha: Some(sha), .. } => {
                assert_ne!(sha, before);
                assert_eq!(sha_of(&holder, "HEAD"), sha);
            }
            other => panic!("the grant is declared, so the rebase must run, got {other:?}"),
        }

        // A merge of the (now rebased) branch is untouched by the grant.
        let master_before = sha_of(&repo, "master");
        match land_ordinarily(&repo).await {
            Outcome::Succeeded { sha: Some(sha), .. } => {
                assert_ne!(sha, master_before);
                assert_eq!(sha_of(&repo, "master"), sha);
            }
            other => panic!("a merge must still land with the grant declared, got {other:?}"),
        }

        // Withdrawn: a second rebase, asked from the same worktree, is blocked again.
        assert!(
            crate::project::policy::forget_git_op(&pool, "alpha", "rebase-own-worktree")
                .await
                .expect("withdraw the grant")
        );
        let held = sha_of(&holder, "HEAD");
        let outcome = executor
            .execute(&own_worktree_request(&repo, &holder))
            .await;
        assert!(
            matches!(outcome, Outcome::Blocked { .. }),
            "withdrawn means blocked again, got {outcome:?}"
        );
        assert_eq!(sha_of(&holder, "HEAD"), held, "nothing was touched");
    }

    /// A fetch moves the tracking ref and reports NO object id.
    #[tokio::test]
    async fn a_fetch_moves_the_tracking_ref_and_names_no_object_id() {
        use crate::execution::vcs::VcsExecutor;

        let (container, repo) = repo_with_a_branch_to_merge("nucleos-gitexec-fetch-");
        let remote = remote_beside(container.path(), &repo);
        assert!(git_ok(
            &repo,
            &[
                OsStr::new("push"),
                OsStr::new("origin"),
                OsStr::new("master")
            ]
        ));
        // Move the remote on from a second clone, so there is genuinely something to fetch.
        let other = container.path().join("other");
        assert!(
            Command::new("git")
                .arg("clone")
                .arg(&remote)
                .arg(&other)
                .status()
                .expect("git should start")
                .success()
        );
        for (key, value) in [("user.email", "test@x"), ("user.name", "test")] {
            assert!(git_ok(
                &other,
                &[OsStr::new("config"), OsStr::new(key), OsStr::new(value)]
            ));
        }
        std::fs::write(other.join("theirs.txt"), "theirs\n").expect("write");
        assert!(git_ok(&other, &[OsStr::new("add"), OsStr::new("-A")]));
        assert!(git_ok(
            &other,
            &[OsStr::new("commit"), OsStr::new("-m"), OsStr::new("theirs")]
        ));
        assert!(git_ok(&other, &[OsStr::new("push")]));
        let theirs = sha_of(&remote, "refs/heads/master");
        assert_ne!(
            sha_of(&repo, "refs/remotes/origin/master"),
            theirs,
            "the tracking ref must be behind before the fetch, or this proves nothing"
        );

        let outcome = GitExecutor::default()
            .execute(&crate::execution::vcs::ClaimedRequest {
                id: 1,
                op: crate::execution::vcs::Op::Fetch {
                    remote: "origin".into(),
                },
                project_id: "alpha".to_owned(),
                project_root: repo.to_string_lossy().into_owned(),
                from_resolution: false,
                run_id: None,
                approved_map_blob: None,
                integration_branch: None,
            })
            .await;

        match outcome {
            Outcome::Succeeded { sha, .. } => assert_eq!(
                sha, None,
                "a fetch moves however many refs the remote had news about, so it names none"
            ),
            other => panic!("expected a completed fetch, got {other:?}"),
        }
        assert_eq!(
            sha_of(&repo, "refs/remotes/origin/master"),
            theirs,
            "the tracking ref caught up"
        );
    }

    /// Deleting a branch records the sha it pointed at, which is the row's whole value as an undo.
    #[tokio::test]
    async fn deleting_a_branch_records_the_sha_that_restores_it() {
        use crate::execution::vcs::VcsExecutor;

        let (_container, repo) = repo_with_a_branch_to_merge("nucleos-gitexec-branchdel-");
        // Merged into master, so `--delete` is willing: the unmerged case is the next test.
        assert!(git_ok(
            &repo,
            &[
                OsStr::new("merge"),
                OsStr::new("--no-ff"),
                OsStr::new("-m"),
                OsStr::new("bring it in"),
                OsStr::new("feat/x")
            ]
        ));
        let was = sha_of(&repo, "refs/heads/feat/x");

        let outcome = GitExecutor::default()
            .execute(&crate::execution::vcs::ClaimedRequest {
                id: 1,
                op: crate::execution::vcs::Op::BranchDelete {
                    branch: "feat/x".into(),
                },
                project_id: "alpha".to_owned(),
                project_root: repo.to_string_lossy().into_owned(),
                from_resolution: false,
                run_id: None,
                approved_map_blob: None,
                integration_branch: None,
            })
            .await;

        match outcome {
            Outcome::Succeeded { sha, .. } => assert_eq!(
                sha.as_deref(),
                Some(was.as_str()),
                "the row is the only place left holding what would restore this"
            ),
            other => panic!("expected a deleted branch, got {other:?}"),
        }
        assert!(
            !Command::new("git")
                .arg("-C")
                .arg(&repo)
                .args(["rev-parse", "--verify", "refs/heads/feat/x"])
                .output()
                .expect("git should start")
                .status
                .success(),
            "and the branch is gone"
        );
    }

    /// The refusal belongs to git (`--delete`, never `-D`); this proves the queue asks for it.
    #[tokio::test]
    async fn deleting_an_unmerged_branch_is_refused_by_git_rather_than_forced() {
        use crate::execution::vcs::VcsExecutor;

        let (_container, repo) = repo_with_a_branch_to_merge("nucleos-gitexec-branchdel-unmerged-");
        let was = sha_of(&repo, "refs/heads/feat/x");

        let outcome = GitExecutor::default()
            .execute(&crate::execution::vcs::ClaimedRequest {
                id: 1,
                op: crate::execution::vcs::Op::BranchDelete {
                    branch: "feat/x".into(),
                },
                project_id: "alpha".to_owned(),
                project_root: repo.to_string_lossy().into_owned(),
                from_resolution: false,
                run_id: None,
                approved_map_blob: None,
                integration_branch: None,
            })
            .await;

        match &outcome {
            Outcome::Failed { output_tail, .. } => assert!(
                !output_tail.is_empty(),
                "git's own refusal is the only diagnostic the row carries"
            ),
            other => panic!("an unmerged branch must not be deleted, got {other:?}"),
        }
        assert_eq!(
            sha_of(&repo, "refs/heads/feat/x"),
            was,
            "the branch is still there, with its commits — this queue never forces"
        );
    }

    /// A delete of `feat/x`, judged against `integration` when there is one.
    async fn delete_feat_x(repo: &Path, integration: Option<&str>) -> Outcome {
        use crate::execution::vcs::VcsExecutor;

        GitExecutor::default()
            .execute(&crate::execution::vcs::ClaimedRequest {
                id: 1,
                op: crate::execution::vcs::Op::BranchDelete {
                    branch: "feat/x".into(),
                },
                project_id: "alpha".to_owned(),
                project_root: repo.to_string_lossy().into_owned(),
                from_resolution: false,
                run_id: None,
                approved_map_blob: None,
                integration_branch: integration.map(Into::into),
            })
            .await
    }

    /// What `feat/x` tracks, as `for-each-ref` reports it: empty when nothing.
    fn upstream_of_feat_x(repo: &Path) -> String {
        let output = Command::new("git")
            .arg("-C")
            .arg(repo)
            .args(["for-each-ref", "--format=%(upstream)", "refs/heads/feat/x"])
            .output()
            .expect("git should start");
        String::from_utf8_lossy(&output.stdout).trim().to_owned()
    }

    /// `feat/x` merged into `master`, and the main checkout parked on `master~1`, which does not
    /// contain it: the state of the machine on 2026-09-12, reduced.
    fn a_landed_branch_under_a_parked_checkout(prefix: &str) -> (tempfile::TempDir, PathBuf) {
        let (container, repo) = repo_with_a_branch_to_merge(prefix);
        for args in [
            &["merge", "--no-ff", "-m", "land feat/x", "feat/x"][..],
            &["checkout", "-q", "-b", "chore/parked", "master~1"][..],
        ] {
            let args: Vec<&OsStr> = args.iter().map(OsStr::new).collect();
            assert!(git_ok(&repo, &args));
        }
        (container, repo)
    }

    /// **The defect, and why the executor needs the integration branch at all.** With nothing to be
    /// judged against, git asks the parked HEAD, which never saw the landing, and refuses a branch
    /// whose every commit is on `master`.
    #[tokio::test]
    async fn a_landed_branch_is_refused_when_judged_against_a_parked_head() {
        let (_container, repo) = a_landed_branch_under_a_parked_checkout("nucleos-gitexec-parked-");

        let outcome = delete_feat_x(&repo, None).await;

        assert!(matches!(outcome, Outcome::Failed { .. }), "{outcome:?}");
    }

    /// Judged against the integration branch, the same landed branch is deleted, and it leaves no
    /// borrowed upstream behind in the config.
    #[tokio::test]
    async fn a_landed_branch_is_deleted_wherever_the_main_checkout_stands() {
        let (_container, repo) = a_landed_branch_under_a_parked_checkout("nucleos-gitexec-landed-");
        let was = sha_of(&repo, "refs/heads/feat/x");

        let outcome = delete_feat_x(&repo, Some("master")).await;

        match outcome {
            Outcome::Succeeded { sha, .. } => assert_eq!(sha.as_deref(), Some(was.as_str())),
            other => panic!("a branch merged into master must be deletable, got {other:?}"),
        }
        let config = Command::new("git")
            .arg("-C")
            .arg(&repo)
            .args(["config", "--get-regexp", r"^branch\.feat/x\."])
            .output()
            .expect("git should start");
        assert!(
            String::from_utf8_lossy(&config.stdout).trim().is_empty(),
            "the delete takes the borrowed upstream with it"
        );
    }

    /// Still git's refusal, whatever it is compared with: an unmerged branch survives, and the
    /// upstream it borrowed for the attempt is given back.
    #[tokio::test]
    async fn an_unmerged_branch_is_still_refused_and_keeps_no_upstream() {
        let (_container, repo) = repo_with_a_branch_to_merge("nucleos-gitexec-unmerged-judged-");
        let was = sha_of(&repo, "refs/heads/feat/x");

        let outcome = delete_feat_x(&repo, Some("master")).await;

        assert!(matches!(outcome, Outcome::Failed { .. }), "{outcome:?}");
        assert_eq!(
            sha_of(&repo, "refs/heads/feat/x"),
            was,
            "this queue never forces"
        );
        assert_eq!(
            upstream_of_feat_x(&repo),
            "",
            "a refused delete leaves the branch as it found it"
        );
    }

    /// A branch that already tracks something keeps being judged by it: its owner chose that.
    #[tokio::test]
    async fn a_branch_that_tracks_something_is_judged_by_what_it_tracks() {
        let (_container, repo) = a_landed_branch_under_a_parked_checkout("nucleos-gitexec-tracks-");
        let tracks = ["branch", "--set-upstream-to=chore/parked", "feat/x"];
        let tracks: Vec<&OsStr> = tracks.iter().map(OsStr::new).collect();
        assert!(git_ok(&repo, &tracks));

        let outcome = delete_feat_x(&repo, Some("master")).await;

        assert!(matches!(outcome, Outcome::Failed { .. }), "{outcome:?}");
        assert_eq!(upstream_of_feat_x(&repo), "refs/heads/chore/parked");
    }

    /// A branch that is not there fails before anything reaches the network, naming the ref.
    #[tokio::test]
    async fn pushing_a_branch_that_does_not_exist_fails_before_the_network() {
        use crate::execution::vcs::VcsExecutor;

        let (container, repo) = repo_with_a_branch_to_merge("nucleos-gitexec-push-missing-");
        let _remote = remote_beside(container.path(), &repo);

        let outcome = GitExecutor::default()
            .execute(&crate::execution::vcs::ClaimedRequest {
                id: 1,
                op: crate::execution::vcs::Op::Push {
                    remote: "origin".into(),
                    branch: "no-such-branch".into(),
                },
                project_id: "alpha".to_owned(),
                project_root: repo.to_string_lossy().into_owned(),
                from_resolution: false,
                run_id: None,
                approved_map_blob: None,
                integration_branch: None,
            })
            .await;

        match outcome {
            Outcome::Failed { reason, .. } => assert!(
                reason.contains("no-such-branch"),
                "the message must name the ref that could not be resolved: {reason}"
            ),
            other => panic!("expected a failure, got {other:?}"),
        }
    }

    /// The tag end to end, through `execute` the way the daemon runs it.
    #[tokio::test]
    async fn a_tag_lands_on_the_branch_tip_it_names() {
        use crate::execution::vcs::VcsExecutor;

        let (_container, repo) = repo_with_a_branch_to_merge("nucleos-gitexec-tag-");
        let tip = sha_of(&repo, "refs/heads/feat/x");

        let outcome = GitExecutor::default()
            .execute(&crate::execution::vcs::ClaimedRequest {
                id: 1,
                op: crate::execution::vcs::Op::Tag {
                    name: "v1.0".into(),
                    // Deliberately NOT the checked-out branch: a tag is written to the ref store and
                    // never touches a worktree, so nothing about this needs `master`.
                    at: "feat/x".into(),
                },
                project_id: "alpha".to_owned(),
                project_root: repo.to_string_lossy().into_owned(),
                from_resolution: false,
                run_id: None,
                approved_map_blob: None,
                integration_branch: None,
            })
            .await;

        let sha = match outcome {
            Outcome::Succeeded { sha, .. } => sha.expect("this operation names an object id"),
            other => panic!("expected a written tag, got {other:?}"),
        };
        assert_eq!(sha, tip, "the row reports the object it tagged");
        assert_eq!(
            sha_of(&repo, "refs/tags/v1.0"),
            tip,
            "and the tag is on it, under the name that was asked for"
        );
    }

    /// A name already taken is git's refusal to report, not ours to overrule.
    #[tokio::test]
    async fn a_tag_that_already_exists_is_refused_rather_than_moved() {
        use crate::execution::vcs::VcsExecutor;

        let (_container, repo) = repo_with_a_branch_to_merge("nucleos-gitexec-tag-taken-");
        let original = sha_of(&repo, "refs/heads/master");
        assert!(git_ok(
            &repo,
            &[
                OsStr::new("tag"),
                OsStr::new("v1.0"),
                OsStr::new("refs/heads/master")
            ]
        ));

        let outcome = GitExecutor::default()
            .execute(&crate::execution::vcs::ClaimedRequest {
                id: 1,
                op: crate::execution::vcs::Op::Tag {
                    name: "v1.0".into(),
                    at: "feat/x".into(),
                },
                project_id: "alpha".to_owned(),
                project_root: repo.to_string_lossy().into_owned(),
                from_resolution: false,
                run_id: None,
                approved_map_blob: None,
                integration_branch: None,
            })
            .await;

        match &outcome {
            Outcome::Failed { output_tail, .. } => assert!(
                !output_tail.is_empty(),
                "git's own refusal is the only diagnostic the row carries"
            ),
            other => panic!("a taken tag name is a retryable failure, got {other:?}"),
        }
        assert_eq!(
            sha_of(&repo, "refs/tags/v1.0"),
            original,
            "the tag that was already there did not move — this queue never forces"
        );
    }

    /// `at` is a BRANCH, and the executor is where that stops being a claim about the type's name.
    #[tokio::test]
    async fn tagging_something_that_is_not_a_branch_is_refused_by_the_ref_it_resolves() {
        use crate::execution::vcs::VcsExecutor;

        let (_container, repo) = repo_with_a_branch_to_merge("nucleos-gitexec-tag-notbranch-");
        let sha = sha_of(&repo, "refs/heads/master");

        let outcome = GitExecutor::default()
            .execute(&crate::execution::vcs::ClaimedRequest {
                id: 1,
                op: crate::execution::vcs::Op::Tag {
                    name: "v1.0".into(),
                    at: sha.as_str().into(),
                },
                project_id: "alpha".to_owned(),
                project_root: repo.to_string_lossy().into_owned(),
                from_resolution: false,
                run_id: None,
                approved_map_blob: None,
                integration_branch: None,
            })
            .await;

        match outcome {
            Outcome::Failed { reason, .. } => assert!(
                reason.contains("refs/heads/") && reason.contains(&sha),
                "the message must name the ref it could not resolve: {reason}"
            ),
            other => panic!("expected a refusal, got {other:?}"),
        }
        assert!(
            !Command::new("git")
                .arg("-C")
                .arg(&repo)
                .args(["rev-parse", "--verify", "refs/tags/v1.0"])
                .output()
                .expect("git should start")
                .status
                .success(),
            "and nothing was tagged"
        );
    }

    /// A remote that moved refuses the push, and the row is `Failed` rather than `Blocked`.
    #[tokio::test]
    async fn a_remote_that_moved_refuses_the_push_and_the_row_stays_retryable() {
        use crate::execution::vcs::VcsExecutor;

        let (container, repo) = repo_with_a_branch_to_merge("nucleos-gitexec-push-behind-");
        let remote = remote_beside(container.path(), &repo);
        // Seed the remote from this repository, then move it on from somewhere else, so the local
        // `master` is genuinely behind rather than merely unrelated.
        assert!(git_ok(
            &repo,
            &[
                OsStr::new("push"),
                OsStr::new("origin"),
                OsStr::new("master")
            ]
        ));
        let other = container.path().join("other");
        assert!(
            Command::new("git")
                .arg("clone")
                .arg(&remote)
                .arg(&other)
                .status()
                .expect("git should start")
                .success()
        );
        assert!(git_ok(
            &other,
            &[
                OsStr::new("config"),
                OsStr::new("user.email"),
                OsStr::new("test@x")
            ]
        ));
        assert!(git_ok(
            &other,
            &[
                OsStr::new("config"),
                OsStr::new("user.name"),
                OsStr::new("test")
            ]
        ));
        std::fs::write(other.join("theirs.txt"), "theirs\n").expect("write");
        assert!(git_ok(&other, &[OsStr::new("add"), OsStr::new("-A")]));
        assert!(git_ok(
            &other,
            &[OsStr::new("commit"), OsStr::new("-m"), OsStr::new("theirs")]
        ));
        assert!(git_ok(&other, &[OsStr::new("push")]));
        let theirs = sha_of(&remote, "refs/heads/master");

        // Now put a commit on the local side too, so the two have genuinely diverged.
        std::fs::write(repo.join("ours.txt"), "ours\n").expect("write");
        assert!(git_ok(&repo, &[OsStr::new("add"), OsStr::new("-A")]));
        assert!(git_ok(
            &repo,
            &[OsStr::new("commit"), OsStr::new("-m"), OsStr::new("ours")]
        ));

        let outcome = GitExecutor::default()
            .execute(&crate::execution::vcs::ClaimedRequest {
                id: 1,
                op: crate::execution::vcs::Op::Push {
                    remote: "origin".into(),
                    branch: "master".into(),
                },
                project_id: "alpha".to_owned(),
                project_root: repo.to_string_lossy().into_owned(),
                from_resolution: false,
                run_id: None,
                approved_map_blob: None,
                integration_branch: None,
            })
            .await;

        match &outcome {
            Outcome::Failed { output_tail, .. } => assert!(
                !output_tail.is_empty(),
                "git's own refusal is the only diagnostic the row carries"
            ),
            other => panic!("a rejected push is a retryable failure, got {other:?}"),
        }
        assert_eq!(
            sha_of(&remote, "refs/heads/master"),
            theirs,
            "and nothing of theirs was overwritten — this queue never forces"
        );
    }

    /// Builds and publishes a resolution the way the daemon does — a branch off the target with the
    /// conflict merged into it and resolved to `resolved`, then merged into the target with `--no-ff`
    /// — and answers with the published merge commit.
    fn publish_a_resolution(repo: &Path, resolved: Option<&str>) -> String {
        assert!(git_ok(
            repo,
            &[
                OsStr::new("checkout"),
                OsStr::new("-b"),
                OsStr::new("resolve"),
                OsStr::new("master"),
            ]
        ));
        // Conflicts, deliberately: this is the half-finished merge the daemon leaves behind.
        assert!(!git_ok(repo, &[OsStr::new("merge"), OsStr::new("feat/x")]));
        match resolved {
            Some(content) => std::fs::write(repo.join("seed.txt"), content).expect("resolve"),
            // The other way of losing work: the file goes away entirely.
            None => std::fs::remove_file(repo.join("seed.txt")).expect("delete"),
        }
        assert!(git_ok(repo, &[OsStr::new("add"), OsStr::new("-A")]));
        assert!(git_ok(
            repo,
            &[OsStr::new("commit"), OsStr::new("--no-edit")]
        ));
        assert!(git_ok(
            repo,
            &[OsStr::new("checkout"), OsStr::new("master")]
        ));
        assert!(git_ok(
            repo,
            &[
                OsStr::new("merge"),
                OsStr::new("--no-ff"),
                OsStr::new("-m"),
                OsStr::new("publish the resolution"),
                OsStr::new("resolve"),
            ]
        ));
        sha_of(repo, "master")
    }

    /// A resolution
    /// that keeps one side and drops the other passes every structural check there is: two parents,
    /// no markers, a green tree. It is a correct-looking merge with half the work gone, and the only
    /// thing that catches it is counting what went missing.
    #[tokio::test]
    async fn a_resolution_that_kept_one_side_is_published_and_the_row_says_what_it_cost() {
        let (_container, repo) = repo_with_a_conflict("nucleos-gitexec-discard-");
        // `ours` only. `feat/x`'s line is simply not there.
        let published = publish_a_resolution(&repo, Some("ours\n"));

        let record = discarded_by_resolution(&repo, &published, deadline())
            .await
            .expect("the account should be computable");

        assert!(
            record.contains("1 line(s)"),
            "the count is the whole point of computing rather than asking: {record}"
        );
        // On the FIRST line, because the feed carries one line of this and a headline that makes
        // the reader query the database to find out where is a headline that gets skipped.
        let headline = record.lines().next().expect("a record has a first line");
        assert!(
            headline.contains("seed.txt (1)"),
            "the headline has to name where, not only how much: {headline}"
        );
        assert!(
            record.contains("theirs"),
            "and it quotes what went missing, or there is nothing to recognise: {record}"
        );
    }

    /// The control, and without it the test above proves only that this function returns text. A
    /// resolution that kept BOTH sides has to come back clean — otherwise every resolution is
    /// reported as lossy and the record means nothing.
    #[tokio::test]
    async fn a_resolution_that_kept_both_sides_costs_nothing_and_says_so() {
        let (_container, repo) = repo_with_a_conflict("nucleos-gitexec-keep-");
        let published = publish_a_resolution(&repo, Some("ours\ntheirs\n"));

        let record = discarded_by_resolution(&repo, &published, deadline())
            .await
            .expect("the account should be computable");

        assert_eq!(
            record, "nothing",
            "a resolution that lost nothing must read as nothing, not as an empty report"
        );
    }

    /// The other shape of the same loss, and the reason a file missing from the published tree is
    /// read rather than errored on: everything the incoming branch put in it is gone, which is the
    /// answer, not a failure to find one.
    #[tokio::test]
    async fn a_resolution_that_deleted_the_contested_file_is_accounted_for_the_same_way() {
        let (_container, repo) = repo_with_a_conflict("nucleos-gitexec-deleted-");
        let published = publish_a_resolution(&repo, None);

        let record = discarded_by_resolution(&repo, &published, deadline())
            .await
            .expect("a deleted file is an answer, not an error");

        assert!(
            record.contains("seed.txt") && record.contains("theirs"),
            "a file that went away loses everything the branch put in it: {record}"
        );
    }

    /// An ordinary merge is not a resolution, and asking what one discarded is a question about a
    /// commit that never brought a resolution in. It answers rather than inventing: `^2^2` does not
    /// exist, and saying so is what stops the accounting pass from writing a number nobody can trace.
    #[tokio::test]
    async fn an_ordinary_merge_has_no_resolution_to_account_for() {
        let _lock = crate::execution::worktree::test_env_lock();
        let (_container, repo) = repo_with_a_branch_to_merge("nucleos-gitexec-plain-");
        let roots = space_free_tempdir("nucleos-gitexec-wt-");
        let _env = WorktreeRootEnv::set(roots.path());
        assert!(git_ok(
            &repo,
            &[
                OsStr::new("merge"),
                OsStr::new("--no-ff"),
                OsStr::new("-m"),
                OsStr::new("plain merge"),
                OsStr::new("feat/x"),
            ]
        ));

        let refused = discarded_by_resolution(&repo, &sha_of(&repo, "master"), deadline())
            .await
            .expect_err("there is no resolution under an ordinary merge");
        assert!(
            refused.contains("not a merge commit"),
            "the refusal has to say which commit it could not walk: {refused}"
        );
    }

    // ---- `Op::Promote` through the executor ------------------------------

    const PROMOTE_RULES: &str = "gate_command: x\ngate_after_land: true\nrelease_branch: master\n";

    /// A rostered project `alpha` with `release_branch: master`, a pool, and an `integ` branch that
    /// starts on `master`'s tip.
    async fn promote_fixture() -> (tempfile::TempDir, PathBuf, sqlx::SqlitePool) {
        let (container, repo) = repo_with_a_branch_to_merge("nucleos-gitexec-promote-");
        write_autopilot_rules(PROMOTE_RULES);
        let pool = crate::testdb::fresh_pool().await;
        roster(&pool, &repo).await;
        git_stdout(&repo, &["branch", "integ"]);
        (container, repo, pool)
    }

    async fn execute_promote(
        repo: &Path,
        pool: &sqlx::SqlitePool,
        from: &str,
        to: &str,
    ) -> Outcome {
        use crate::execution::vcs::VcsExecutor;
        crate::project::rules::testing::hold_shared();
        GitExecutor {
            pool: Some(pool.clone()),
            ..GitExecutor::default()
        }
        .execute(&crate::execution::vcs::ClaimedRequest {
            id: 1,
            op: crate::execution::vcs::Op::Promote {
                from: from.into(),
                to: to.into(),
            },
            project_id: "alpha".to_owned(),
            project_root: repo.to_string_lossy().into_owned(),
            from_resolution: false,
            run_id: None,
            approved_map_blob: None,
            integration_branch: None,
        })
        .await
    }

    #[tokio::test]
    async fn promote_fast_forwards_master_to_the_green_sha() {
        let _lock = crate::execution::worktree::test_env_lock();
        let roots = space_free_tempdir("nucleos-gitexec-wt-");
        let _env = WorktreeRootEnv::set(roots.path());
        let (_container, repo, pool) = promote_fixture().await;
        commit_on(&repo, "integ", &[("green.txt", "green\n")], "green work");
        let green = sha_of(&repo, "refs/heads/integ");
        commit_on(&repo, "integ", &[("red.txt", "red\n")], "red work");
        let red = sha_of(&repo, "refs/heads/integ");
        crate::verify::postgate::mark_covered(&pool, "alpha", "integ", &green)
            .await
            .expect("the gate judged the first commit green");

        let outcome = execute_promote(&repo, &pool, "integ", "master").await;

        assert!(
            matches!(&outcome, Outcome::Succeeded { sha: Some(sha), .. } if *sha == green),
            "got {outcome:?}"
        );
        assert_eq!(sha_of(&repo, "refs/heads/master"), green);
        assert_ne!(sha_of(&repo, "refs/heads/master"), red);
        assert_eq!(sha_of(&repo, "refs/heads/integ"), red, "integ is untouched");
    }

    #[tokio::test]
    async fn promote_with_no_green_sha_parks_awaiting_gate() {
        let _lock = crate::execution::worktree::test_env_lock();
        let roots = space_free_tempdir("nucleos-gitexec-wt-");
        let _env = WorktreeRootEnv::set(roots.path());
        let (_container, repo, pool) = promote_fixture().await;
        commit_on(&repo, "integ", &[("work.txt", "work\n")], "work");
        let tip = sha_of(&repo, "refs/heads/integ");
        let before = sha_of(&repo, "refs/heads/master");

        let outcome = execute_promote(&repo, &pool, "integ", "master").await;

        match outcome {
            Outcome::AwaitingGate { sha, .. } => {
                assert_eq!(sha, tip, "the park carries the integration tip");
            }
            other => panic!("expected the promote to park, got {other:?}"),
        }
        assert_eq!(sha_of(&repo, "refs/heads/master"), before, "master moved");
    }

    #[tokio::test]
    async fn promote_when_master_already_equals_green_is_a_noop_success() {
        let _lock = crate::execution::worktree::test_env_lock();
        let roots = space_free_tempdir("nucleos-gitexec-wt-");
        let _env = WorktreeRootEnv::set(roots.path());
        let (_container, repo, pool) = promote_fixture().await;
        let tip = sha_of(&repo, "refs/heads/master");
        crate::verify::postgate::mark_covered(&pool, "alpha", "integ", &tip)
            .await
            .expect("the master tip is the green sha");

        let outcome = execute_promote(&repo, &pool, "integ", "master").await;

        assert!(
            matches!(outcome, Outcome::Succeeded { .. }),
            "idempotent, got {outcome:?}"
        );
        assert_eq!(sha_of(&repo, "refs/heads/master"), tip);
    }

    #[tokio::test]
    async fn promote_when_master_already_equals_green_still_dispatches_promoted_once() {
        let _lock = crate::execution::worktree::test_env_lock();
        let roots = space_free_tempdir("nucleos-gitexec-wt-");
        let _env = WorktreeRootEnv::set(roots.path());
        let (_container, repo, pool) = promote_fixture().await;
        crate::project::rules::testing::publish_automations("alpha", PUSH_RULE_ON);
        // The state a crash after the publish leaves: the release is at the green sha, no event sent.
        let tip = sha_of(&repo, "refs/heads/master");
        crate::verify::postgate::mark_covered(&pool, "alpha", "integ", &tip)
            .await
            .expect("the master tip is the green sha");

        for attempt in 1..=2 {
            let outcome = execute_promote(&repo, &pool, "integ", "master").await;
            assert!(
                matches!(outcome, Outcome::Succeeded { .. }),
                "attempt {attempt}: {outcome:?}"
            );
            let firings: i64 =
                sqlx::query_scalar("SELECT COUNT(*) FROM automation_firings WHERE event_key = ?")
                    .bind(format!("green:{tip}"))
                    .fetch_one(&pool)
                    .await
                    .unwrap();
            assert_eq!(
                firings, 1,
                "attempt {attempt}: one firing for the green sha"
            );
            let pushes: i64 = sqlx::query_scalar(
                "SELECT COUNT(*) FROM vcs_requests WHERE op IN ('push', 'push-sha')",
            )
            .fetch_one(&pool)
            .await
            .unwrap();
            assert_eq!(pushes, 1, "attempt {attempt}: one push queued, never two");
        }
    }

    #[tokio::test]
    async fn promote_refuses_when_master_diverged_and_leaves_master_untouched() {
        let _lock = crate::execution::worktree::test_env_lock();
        let roots = space_free_tempdir("nucleos-gitexec-wt-");
        let _env = WorktreeRootEnv::set(roots.path());
        let (_container, repo, pool) = promote_fixture().await;
        commit_on(&repo, "integ", &[("integ.txt", "integ\n")], "integ work");
        let green = sha_of(&repo, "refs/heads/integ");
        commit_on(
            &repo,
            "master",
            &[("direct.txt", "direct\n")],
            "a direct commit",
        );
        let master = sha_of(&repo, "refs/heads/master");
        crate::verify::postgate::mark_covered(&pool, "alpha", "integ", &green)
            .await
            .expect("integ is green");

        let outcome = execute_promote(&repo, &pool, "integ", "master").await;

        assert!(
            matches!(outcome, Outcome::Failed { .. }),
            "a diverged master is never overwritten, got {outcome:?}"
        );
        assert_eq!(sha_of(&repo, "refs/heads/master"), master, "master moved");
        let key = crate::task_claims::machine::release_diverged_key();
        let live = crate::task_claims::store::live_by_key(&pool, "alpha", &key, chrono::Utc::now())
            .await
            .expect("read the ticket");
        assert!(live.is_some(), "the release-diverged incident is open");
    }

    #[tokio::test]
    async fn promote_never_moves_master_backwards_to_an_older_green_sha() {
        let _lock = crate::execution::worktree::test_env_lock();
        let roots = space_free_tempdir("nucleos-gitexec-wt-");
        let _env = WorktreeRootEnv::set(roots.path());
        let (_container, repo, pool) = promote_fixture().await;
        // The green sha is the old tip both branches share; master has since moved ahead of it.
        let green = sha_of(&repo, "refs/heads/integ");
        crate::verify::postgate::mark_covered(&pool, "alpha", "integ", &green)
            .await
            .expect("integ is green");
        commit_on(&repo, "master", &[("ahead.txt", "ahead\n")], "master ahead");
        let master = sha_of(&repo, "refs/heads/master");
        assert_ne!(master, green);

        let outcome = execute_promote(&repo, &pool, "integ", "master").await;

        assert!(
            matches!(outcome, Outcome::Failed { .. }),
            "master is never reset to an older sha, got {outcome:?}"
        );
        assert_eq!(sha_of(&repo, "refs/heads/master"), master, "master moved");
    }

    #[tokio::test]
    async fn promote_to_a_branch_other_than_the_release_branch_fails() {
        let _lock = crate::execution::worktree::test_env_lock();
        let roots = space_free_tempdir("nucleos-gitexec-wt-");
        let _env = WorktreeRootEnv::set(roots.path());
        let (_container, repo, pool) = promote_fixture().await;
        git_stdout(&repo, &["branch", "other"]);
        commit_on(&repo, "integ", &[("green.txt", "green\n")], "green work");
        let green = sha_of(&repo, "refs/heads/integ");
        crate::verify::postgate::mark_covered(&pool, "alpha", "integ", &green)
            .await
            .expect("integ is green");
        let other_before = sha_of(&repo, "refs/heads/other");

        let outcome = execute_promote(&repo, &pool, "integ", "other").await;

        assert!(
            matches!(outcome, Outcome::Failed { .. }),
            "only the release branch is a promote target, got {outcome:?}"
        );
        assert_eq!(sha_of(&repo, "refs/heads/other"), other_before);
    }

    /// Promotes a green `integ` to `master` with `automations` (if any) published first.
    async fn promote_green_integ(
        automations: Option<&str>,
    ) -> (tempfile::TempDir, sqlx::SqlitePool, String) {
        let (container, repo, pool) = promote_fixture().await;
        if let Some(yaml) = automations {
            crate::project::rules::testing::publish_automations("alpha", yaml);
        }
        commit_on(
            &repo,
            "integ",
            &[(
                "green.txt",
                "green
",
            )],
            "green work",
        );
        let green = sha_of(&repo, "refs/heads/integ");
        crate::verify::postgate::mark_covered(&pool, "alpha", "integ", &green)
            .await
            .expect("integ is green");

        let outcome = execute_promote(&repo, &pool, "integ", "master").await;
        assert!(matches!(outcome, Outcome::Succeeded { .. }), "{outcome:?}");
        assert_eq!(
            sha_of(&repo, "refs/heads/master"),
            green,
            "the promote itself works"
        );
        (container, pool, green)
    }

    #[tokio::test]
    async fn promote_success_with_no_automation_rule_queues_no_push() {
        let _lock = crate::execution::worktree::test_env_lock();
        let roots = space_free_tempdir("nucleos-gitexec-wt-");
        let _env = WorktreeRootEnv::set(roots.path());
        let (_container, pool, _green) = promote_green_integ(None).await;

        let pushes: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM vcs_requests WHERE op IN ('push', 'push-sha')",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(pushes, 0, "nothing leaves the machine without a rule");
    }

    #[tokio::test]
    async fn promote_success_with_the_push_rule_on_queues_one_push_sha_of_the_release_branch() {
        let _lock = crate::execution::worktree::test_env_lock();
        let roots = space_free_tempdir("nucleos-gitexec-wt-");
        let _env = WorktreeRootEnv::set(roots.path());
        let (_container, pool, green) = promote_green_integ(Some(PUSH_RULE_ON)).await;

        let pushes: Vec<(String, String, String, Option<String>)> = sqlx::query_as(
            "SELECT op, args, origin, automation_rule FROM vcs_requests WHERE op IN ('push', 'push-sha')",
        )
        .fetch_all(&pool)
        .await
        .expect("read the queue");
        assert_eq!(pushes.len(), 1, "exactly one push is queued: {pushes:?}");
        assert_eq!(pushes[0].0, "push-sha");
        let args: serde_json::Value = serde_json::from_str(&pushes[0].1).unwrap();
        assert_eq!(args["branch"].as_str(), Some("master"));
        assert_eq!(args["sha"].as_str(), Some(green.as_str()));
        assert_eq!(pushes[0].2, "daemon", "the daemon queued it");
        assert_eq!(pushes[0].3.as_deref(), Some("push-when-green"));
        assert!(
            !pushes[0].1.contains("integ"),
            "the integration branch is never pushed"
        );
    }

    // ---- `Op::PushSha`: an automation's fast-forward push ------------------------------------

    /// `repo` (master + feat/x) with a bare `origin` beside it that already holds `master`.
    fn repo_with_an_origin(prefix: &str) -> (tempfile::TempDir, PathBuf, PathBuf) {
        let (container, repo) = repo_with_a_branch_to_merge(prefix);
        let remote = container.path().join("origin.git");
        let out = Command::new("git")
            .args(["init", "--bare", "-q"])
            .arg(&remote)
            .output()
            .expect("git should start");
        assert!(out.status.success(), "git init --bare failed");
        let remote_text = remote.to_string_lossy().into_owned();
        git_stdout(&repo, &["remote", "add", "origin", &remote_text]);
        let out = Command::new("git")
            .arg("-C")
            .arg(&repo)
            .args(["push", "-q", "origin", "master"])
            .output()
            .expect("git should start");
        assert!(out.status.success(), "the first push failed");
        (container, repo, remote)
    }

    /// Puts `sha` on `origin`'s `master` directly, as somebody else's push would.
    fn move_origin_master(repo: &Path, sha: &str) {
        let refspec = format!("{sha}:refs/heads/master");
        let out = Command::new("git")
            .arg("-C")
            .arg(repo)
            .args(["push", "-q", "--force", "origin", &refspec])
            .output()
            .expect("git should start");
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    fn push_deadline() -> std::time::Instant {
        std::time::Instant::now() + std::time::Duration::from_secs(60)
    }

    #[tokio::test]
    async fn push_sha_ff_pushes_the_given_sha_not_the_branch_tip() {
        let (_container, repo, remote) = repo_with_an_origin("nucleos-gitexec-pushsha-ff-");
        commit_on(&repo, "master", &[("a.txt", "a\n")], "green");
        let green = sha_of(&repo, "refs/heads/master");
        commit_on(&repo, "master", &[("b.txt", "b\n")], "not yet green");

        let (outcome, verdict) =
            push_sha_ff(&repo, "origin", "master", green.clone(), push_deadline()).await;

        assert!(
            matches!(outcome, Outcome::Succeeded { .. }),
            "got {outcome:?}"
        );
        assert_eq!(verdict, PushVerdict::Pushed);
        assert_eq!(sha_of(&remote, "refs/heads/master"), green);
    }

    #[tokio::test]
    async fn push_sha_ff_reports_rejected_when_the_remote_is_ahead_and_never_forces() {
        let (_container, repo, remote) = repo_with_an_origin("nucleos-gitexec-pushsha-ahead-");
        let old = sha_of(&repo, "refs/heads/master");
        commit_on(&repo, "master", &[("a.txt", "a\n")], "newer");
        let newer = sha_of(&repo, "refs/heads/master");
        move_origin_master(&repo, &newer);

        let (outcome, verdict) = push_sha_ff(&repo, "origin", "master", old, push_deadline()).await;

        assert!(matches!(outcome, Outcome::Failed { .. }), "got {outcome:?}");
        assert_eq!(verdict, PushVerdict::Rejected);
        assert_eq!(
            sha_of(&remote, "refs/heads/master"),
            newer,
            "the remote was forced"
        );
    }

    #[tokio::test]
    async fn push_sha_ff_reports_diverged_when_neither_side_contains_the_other() {
        let (_container, repo, remote) = repo_with_an_origin("nucleos-gitexec-pushsha-split-");
        git_stdout(&repo, &["branch", "elsewhere"]);
        commit_on(&repo, "elsewhere", &[("theirs.txt", "theirs\n")], "theirs");
        let theirs = sha_of(&repo, "refs/heads/elsewhere");
        move_origin_master(&repo, &theirs);
        commit_on(&repo, "master", &[("ours.txt", "ours\n")], "ours");
        let ours = sha_of(&repo, "refs/heads/master");

        let (outcome, verdict) =
            push_sha_ff(&repo, "origin", "master", ours, push_deadline()).await;

        assert!(matches!(outcome, Outcome::Failed { .. }), "got {outcome:?}");
        assert_eq!(
            verdict,
            PushVerdict::Diverged {
                remote_sha: theirs.clone()
            }
        );
        assert_eq!(sha_of(&remote, "refs/heads/master"), theirs);
    }

    #[tokio::test]
    async fn push_sha_ff_reports_other_when_the_remote_does_not_exist() {
        let (_container, repo, _remote) = repo_with_an_origin("nucleos-gitexec-pushsha-none-");
        let tip = sha_of(&repo, "refs/heads/master");

        let (outcome, verdict) =
            push_sha_ff(&repo, "nowhere", "master", tip, push_deadline()).await;

        assert!(matches!(outcome, Outcome::Failed { .. }), "got {outcome:?}");
        assert_eq!(verdict, PushVerdict::Other);
    }

    const PUSH_RULE_ON: &str = "rules:\n  - name: push-when-green\n    enabled: true\n    on: {event: published_green}\n    do: {action: push, remote: origin}\n";
    const PUSH_RULE_OFF: &str = "rules:\n  - name: push-when-green\n    enabled: false\n    on: {event: published_green}\n    do: {action: push, remote: origin}\n";

    /// Records the `queued` firing an automation writes, queues the `push-sha` row with `rule` (or
    /// the plain daemon origin, which stores none) and runs it through the executor.
    async fn execute_push_sha(
        repo: &Path,
        pool: &sqlx::SqlitePool,
        sha: &str,
        rule: Option<&str>,
    ) -> Outcome {
        use crate::automations::firings;
        use crate::execution::vcs::{Branch, CommitSha, Op, Origin, Remote, VcsExecutor};
        let event_key = format!("local_green:{sha}");
        firings::record(
            pool,
            &firings::NewFiring {
                project_id: "alpha",
                rule: "push-when-green",
                event_key: &event_key,
                branch: "master",
                sha,
                action: "push",
                outcome: firings::QUEUED,
                detail: "",
            },
        )
        .await
        .expect("record")
        .expect("a new firing");
        let op = Op::PushSha {
            remote: Remote::new("origin").unwrap(),
            branch: Branch::new("master").unwrap(),
            sha: CommitSha::new(sha).unwrap(),
        };
        let root = repo.to_string_lossy().into_owned();
        let resolved = crate::execution::vcs::ResolvedRepo::synthetic("alpha", &root, "alpha");
        let origin = match rule {
            Some(rule) => Origin::Automation {
                rule: rule.to_owned(),
            },
            None => Origin::Daemon,
        };
        let id = crate::execution::vcs::submit_declared(pool, &resolved, &op, origin)
            .await
            .expect("queued");
        crate::project::rules::testing::hold_shared();
        GitExecutor {
            pool: Some(pool.clone()),
            ..GitExecutor::default()
        }
        .execute(&crate::execution::vcs::ClaimedRequest {
            id,
            op,
            project_id: "alpha".to_owned(),
            project_root: root,
            from_resolution: false,
            run_id: None,
            approved_map_blob: None,
            integration_branch: None,
        })
        .await
    }

    async fn firing_outcome(pool: &sqlx::SqlitePool, sha: &str) -> String {
        sqlx::query_scalar("SELECT outcome FROM automation_firings WHERE sha = ?")
            .bind(sha)
            .fetch_one(pool)
            .await
            .expect("the firing")
    }

    async fn automation_feed_lines(pool: &sqlx::SqlitePool) -> i64 {
        sqlx::query_scalar("SELECT COUNT(*) FROM feed WHERE kind = 'automation_firing'")
            .fetch_one(pool)
            .await
            .expect("count")
    }

    async fn remote_diverged_live(pool: &sqlx::SqlitePool) -> bool {
        let key = crate::task_claims::machine::remote_diverged_key("master");
        crate::task_claims::store::live_by_key(pool, "alpha", &key, chrono::Utc::now())
            .await
            .expect("read")
            .is_some()
    }

    #[tokio::test]
    async fn push_sha_executes_and_settles_the_firing_as_pushed() {
        let _lock = crate::execution::worktree::test_env_lock();
        let (_container, repo, remote) = repo_with_an_origin("nucleos-gitexec-pushsha-run-");
        crate::project::rules::testing::publish_automations("alpha", PUSH_RULE_ON);
        let pool = crate::testdb::fresh_pool().await;
        commit_on(&repo, "master", &[("a.txt", "a\n")], "green");
        let green = sha_of(&repo, "refs/heads/master");

        let outcome = execute_push_sha(&repo, &pool, &green, Some("push-when-green")).await;

        assert!(
            matches!(outcome, Outcome::Succeeded { .. }),
            "got {outcome:?}"
        );
        assert_eq!(sha_of(&remote, "refs/heads/master"), green);
        assert_eq!(firing_outcome(&pool, &green).await, "pushed");
        assert_eq!(automation_feed_lines(&pool).await, 1);
    }

    /// Review Focus 1: switching a rule off stops the pushes it already queued.
    #[tokio::test]
    async fn push_sha_is_refused_when_the_rule_was_switched_off_after_queueing() {
        let _lock = crate::execution::worktree::test_env_lock();
        let (_container, repo, remote) = repo_with_an_origin("nucleos-gitexec-pushsha-off-");
        crate::project::rules::testing::publish_automations("alpha", PUSH_RULE_OFF);
        let pool = crate::testdb::fresh_pool().await;
        let before = sha_of(&remote, "refs/heads/master");
        commit_on(&repo, "master", &[("a.txt", "a\n")], "green");
        let green = sha_of(&repo, "refs/heads/master");

        let outcome = execute_push_sha(&repo, &pool, &green, Some("push-when-green")).await;

        assert!(matches!(outcome, Outcome::Failed { .. }), "got {outcome:?}");
        assert_eq!(
            sha_of(&remote, "refs/heads/master"),
            before,
            "the remote moved"
        );
        assert_eq!(firing_outcome(&pool, &green).await, "skipped");
    }

    #[tokio::test]
    async fn push_sha_without_an_automation_rule_on_its_row_is_refused() {
        let _lock = crate::execution::worktree::test_env_lock();
        let (_container, repo, remote) = repo_with_an_origin("nucleos-gitexec-pushsha-norule-");
        crate::project::rules::testing::publish_automations("alpha", PUSH_RULE_ON);
        let pool = crate::testdb::fresh_pool().await;
        let before = sha_of(&remote, "refs/heads/master");
        commit_on(&repo, "master", &[("a.txt", "a\n")], "green");
        let green = sha_of(&repo, "refs/heads/master");

        let outcome = execute_push_sha(&repo, &pool, &green, None).await;

        assert!(matches!(outcome, Outcome::Failed { .. }), "got {outcome:?}");
        assert_eq!(
            sha_of(&remote, "refs/heads/master"),
            before,
            "the remote moved"
        );
    }

    #[tokio::test]
    async fn a_diverged_push_opens_remote_diverged_and_settles_the_firing_diverged() {
        let _lock = crate::execution::worktree::test_env_lock();
        let (_container, repo, remote) = repo_with_an_origin("nucleos-gitexec-pushsha-div-");
        crate::project::rules::testing::publish_automations("alpha", PUSH_RULE_ON);
        let pool = crate::testdb::fresh_pool().await;
        git_stdout(&repo, &["branch", "elsewhere"]);
        commit_on(&repo, "elsewhere", &[("theirs.txt", "theirs\n")], "theirs");
        let theirs = sha_of(&repo, "refs/heads/elsewhere");
        move_origin_master(&repo, &theirs);
        commit_on(&repo, "master", &[("ours.txt", "ours\n")], "ours");
        let ours = sha_of(&repo, "refs/heads/master");

        let outcome = execute_push_sha(&repo, &pool, &ours, Some("push-when-green")).await;

        assert!(matches!(outcome, Outcome::Failed { .. }), "got {outcome:?}");
        assert_eq!(sha_of(&remote, "refs/heads/master"), theirs);
        assert_eq!(firing_outcome(&pool, &ours).await, "diverged");
        assert!(
            remote_diverged_live(&pool).await,
            "remote-diverged:master opened"
        );
    }

    #[tokio::test]
    async fn a_rejected_push_opens_no_incident_and_settles_the_firing_rejected() {
        let _lock = crate::execution::worktree::test_env_lock();
        let (_container, repo, remote) = repo_with_an_origin("nucleos-gitexec-pushsha-rej-");
        crate::project::rules::testing::publish_automations("alpha", PUSH_RULE_ON);
        let pool = crate::testdb::fresh_pool().await;
        let old = sha_of(&repo, "refs/heads/master");
        commit_on(&repo, "master", &[("a.txt", "a\n")], "newer");
        let newer = sha_of(&repo, "refs/heads/master");
        move_origin_master(&repo, &newer);

        let outcome = execute_push_sha(&repo, &pool, &old, Some("push-when-green")).await;

        assert!(matches!(outcome, Outcome::Failed { .. }), "got {outcome:?}");
        assert_eq!(sha_of(&remote, "refs/heads/master"), newer);
        assert_eq!(firing_outcome(&pool, &old).await, "rejected");
        assert!(
            !remote_diverged_live(&pool).await,
            "no incident for a remote that moved on"
        );
    }

    /// Writes `files` (path, contents) and commits them on `branch`, then goes back to `master`.
    fn commit_on(repo: &Path, branch: &str, files: &[(&str, &str)], message: &str) {
        let run = |args: &[&str]| {
            let out = Command::new("git")
                .arg("-C")
                .arg(repo)
                .args(args)
                .output()
                .expect("git should start");
            assert!(
                out.status.success(),
                "git {args:?}: {}",
                String::from_utf8_lossy(&out.stderr)
            );
        };
        run(&["checkout", branch]);
        for (path, contents) in files {
            let target = repo.join(path);
            std::fs::create_dir_all(target.parent().expect("a parent")).expect("mkdir");
            std::fs::write(&target, contents).expect("write");
        }
        run(&["add", "-A"]);
        run(&["commit", "--no-verify", "-m", message]);
        run(&["checkout", "master"]);
    }
}
