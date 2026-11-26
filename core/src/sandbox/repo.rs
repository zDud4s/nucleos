//! The per-unit repository (D11): a fresh `git init` whose object store borrows the owner's through
//! `objects/info/alternates`, checked out at one commit. Every git process goes through
//! [`super::spawn`], so once a backend exists it runs as the sandbox account and a hostile
//! `.gitattributes` or config in the owner's repo can touch nothing outside the unit folder.
//!
//! Until Phase 3b the status is `NoBackend`: the git here runs as the owner, and these repositories
//! must be recreated when the sandbox arms. Nothing from the owner's repo is copied but objects:
//! not its config, its refs, its hooks or its index.

use std::io;
use std::path::Path;
use std::time::Duration;

use super::{Contained, Profile, spawn};

/// Upper bound for one git step; a checkout of a large tree is the slow one.
const STEP_TIMEOUT: Duration = Duration::from_secs(600);

/// `path` as git wants it in a config value or an `alternates` line: forward slashes, no
/// `\\?\` verbatim prefix. `C:\a\b` and `C:/a/b` name the same folder to Windows, but only the
/// second survives git's own parsing of the line.
pub fn git_path(path: &Path) -> String {
    let text = path.to_string_lossy();
    let text = text.strip_prefix(r"\\?\").unwrap_or(&text);
    text.replace('\\', "/")
}

/// The `-c` flags every git step of a unit repo carries.
///
/// * `safe.directory` is honoured only from the command line or a global config (never from the
///   repo's own config), so it is passed per command for the unit folder and nothing wider.
/// * The LFS filter is emptied on the sandbox side: git skips an empty `smudge` / `clean` /
///   `process` command, so a `filter=lfs` attribute can neither run a program nor replace a file
///   with a pointer, whatever the account's global config says. `required=false` keeps git from
///   failing on the now-missing filter.
/// * `core.fsmonitor` and hooks are off: both are commands named by repository content.
pub fn git_flags(unit_dir: &Path) -> Vec<String> {
    let mut flags = Vec::new();
    for setting in [
        format!("safe.directory={}", git_path(unit_dir)),
        "filter.lfs.smudge=".to_owned(),
        "filter.lfs.clean=".to_owned(),
        "filter.lfs.process=".to_owned(),
        "filter.lfs.required=false".to_owned(),
        "core.fsmonitor=false".to_owned(),
        "core.hooksPath=".to_owned(),
        "core.autocrlf=false".to_owned(),
    ] {
        flags.push("-c".to_owned());
        flags.push(setting);
    }
    flags
}

/// Runs one git step in `cwd` through the sandbox door and answers with its stdout; a failure
/// carries git's own stderr.
pub(crate) async fn git_output(
    cwd: &Path,
    unit_dir: &Path,
    args: &[&str],
    profile: &Profile,
) -> io::Result<Vec<u8>> {
    let mut argv = vec!["git".to_owned()];
    argv.extend(git_flags(unit_dir));
    argv.extend(args.iter().map(|a| (*a).to_owned()));
    let Contained { killer, child } = spawn(&argv, cwd, profile)?;
    let output = tokio::time::timeout(STEP_TIMEOUT, child.wait_with_output())
        .await
        .map_err(|_| {
            io::Error::new(io::ErrorKind::TimedOut, format!("git {args:?} timed out"))
        })??;
    drop(killer);
    if output.status.success() {
        return Ok(output.stdout);
    }
    Err(io::Error::other(format!(
        "git {args:?} failed ({}): {}",
        output.status,
        String::from_utf8_lossy(&output.stderr).trim()
    )))
}

/// [`git_output`] for a step whose stdout nobody reads.
async fn git_step(cwd: &Path, unit_dir: &Path, args: &[&str], profile: &Profile) -> io::Result<()> {
    git_output(cwd, unit_dir, args, profile).await.map(drop)
}

/// Creates the repository of one unit in `unit_dir`: `git init`, an `alternates` line pointing at
/// `main_objects` (the owner's `.git/objects`), then a detached checkout of `base_sha`.
///
/// `unit_dir` must be an empty or missing absolute folder; `base_sha` must exist in `main_objects`.
/// The unit never reads the owner's config or refs: only the object store is shared, read-only in
/// intent, and the unit writes its own objects into its own `.git`.
pub async fn create_unit_repo(
    unit_dir: &Path,
    main_objects: &Path,
    base_sha: &str,
    profile: &Profile,
) -> io::Result<()> {
    let invalid = |msg: &str| io::Error::new(io::ErrorKind::InvalidInput, msg.to_owned());
    if !unit_dir.is_absolute() || !main_objects.is_absolute() {
        return Err(invalid("unit repo paths must be absolute"));
    }
    if base_sha.is_empty() || !base_sha.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(invalid("base must be a commit id"));
    }
    let objects = git_path(main_objects);
    if objects.contains('\n') || git_path(unit_dir).contains('\n') {
        return Err(invalid(
            "a newline in a path cannot be written into git config",
        ));
    }

    tokio::fs::create_dir_all(unit_dir).await?;
    git_step(unit_dir, unit_dir, &["init", "--quiet", "."], profile).await?;

    // The one thing taken from the owner: where its objects are. Written, not configured:
    // `alternates` is a file, not a config key.
    let info = unit_dir.join(".git").join("objects").join("info");
    tokio::fs::create_dir_all(&info).await?;
    tokio::fs::write(info.join("alternates"), format!("{objects}\n")).await?;

    // Persisted too, so a later git in this folder (inspect, checkpoint) starts neutralized even
    // without the flags; `git_flags` still rides on every sandbox-side command.
    for (key, value) in [
        ("filter.lfs.smudge", ""),
        ("filter.lfs.clean", ""),
        ("filter.lfs.process", ""),
        ("filter.lfs.required", "false"),
        ("core.fsmonitor", "false"),
    ] {
        git_step(
            unit_dir,
            unit_dir,
            &["config", "--local", key, value],
            profile,
        )
        .await?;
    }

    git_step(
        unit_dir,
        unit_dir,
        &["checkout", "--quiet", "--detach", base_sha],
        profile,
    )
    .await
}

/// The owner's uncommitted work as one binary patch against `HEAD`: tracked edits and untracked
/// files in, ignored files out. Built on a throwaway index (`GIT_INDEX_FILE`), so the owner's own
/// index and working tree are never touched.
async fn owner_diff_patch(owner_checkout: &Path, scratch_index: &Path) -> io::Result<Vec<u8>> {
    async fn step(owner: &Path, index: &Path, args: &[&str]) -> io::Result<std::process::Output> {
        let mut command = crate::execution::worktree::git();
        command.arg("-C").arg(owner);
        for setting in [
            "core.hooksPath=",
            "filter.lfs.smudge=",
            "filter.lfs.clean=",
            "filter.lfs.process=",
            "filter.lfs.required=false",
            "core.autocrlf=false",
        ] {
            command.arg("-c").arg(setting);
        }
        let output = command
            .env("GIT_INDEX_FILE", index)
            .args(args)
            .output()
            .await?;
        if output.status.success() {
            return Ok(output);
        }
        Err(io::Error::other(format!(
            "git {args:?} failed ({}): {}",
            output.status,
            String::from_utf8_lossy(&output.stderr).trim()
        )))
    }
    let _ = tokio::fs::remove_file(scratch_index).await;
    let result = async {
        step(owner_checkout, scratch_index, &["read-tree", "HEAD"]).await?;
        // `add -A` honours `.gitignore`: untracked files come in, ignored ones stay out.
        step(owner_checkout, scratch_index, &["add", "-A"]).await?;
        step(
            owner_checkout,
            scratch_index,
            &["diff", "--cached", "--binary", "--no-color", "HEAD"],
        )
        .await
        .map(|o| o.stdout)
    }
    .await;
    let _ = tokio::fs::remove_file(scratch_index).await;
    result
}

/// Creates the repository of a shadow unit: [`create_unit_repo`] at `base_sha`, then the owner's
/// uncommitted diff applied inside the sandbox (D11). The unit sees the owner's work in progress
/// as plain edits; nothing flows back to the owner's checkout.
///
/// The patch is generated on the owner side (it reads the owner's checkout), parked inside the
/// unit's `.git`, applied through the sandbox door and removed. An empty diff applies nothing.
pub async fn create_shadow_repo(
    unit_dir: &Path,
    owner_checkout: &Path,
    main_objects: &Path,
    base_sha: &str,
    profile: &Profile,
) -> io::Result<()> {
    create_unit_repo(unit_dir, main_objects, base_sha, profile).await?;
    let git_dir = unit_dir.join(".git");
    let patch = owner_diff_patch(owner_checkout, &git_dir.join("shadow.index")).await?;
    if patch.is_empty() {
        return Ok(());
    }
    let patch_file = git_dir.join("shadow.patch");
    tokio::fs::write(&patch_file, &patch).await?;
    let applied = git_step(
        unit_dir,
        unit_dir,
        &[
            "apply",
            "--binary",
            "--whitespace=nowarn",
            &git_path(&patch_file),
        ],
        profile,
    )
    .await;
    let _ = tokio::fs::remove_file(&patch_file).await;
    applied
}

/// The folder of the queue gate's repository under the trees root. One per daemon: the queue is
/// serial, and each merge replaces what the last one left.
pub fn queue_repo_dir(trees_root: &Path) -> std::path::PathBuf {
    trees_root.join("nucleos-sbx-queue")
}

/// The queue gate's repository (D11): a unit repo of its own, at the merge commit, so the gate
/// measures the merge in a folder the owner does not work in. The owner's integration worktree is
/// never granted to the gate (`RunMode::QueueGate` holds no checkout) and never opened by it.
///
/// A previous queue repository is replaced: it is the daemon's own scratch folder, rebuilt from
/// `merge_sha` every time, and holds nothing the owner needs. Returns the folder to run the gate in.
pub async fn create_queue_repo(
    trees_root: &Path,
    main_objects: &Path,
    merge_sha: &str,
    profile: &Profile,
) -> io::Result<std::path::PathBuf> {
    let dir = queue_repo_dir(trees_root);
    if tokio::fs::try_exists(&dir).await? {
        tokio::fs::remove_dir_all(&dir).await?;
    }
    create_unit_repo(&dir, main_objects, merge_sha, profile).await?;
    Ok(dir)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sandbox::Egress;
    use std::collections::BTreeMap;
    use std::process::Command;

    fn run(dir: &Path, args: &[&str]) -> String {
        let out = Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(["-c", "user.name=t", "-c", "user.email=t@t"])
            .args(["-c", "commit.gpgsign=false", "-c", "core.autocrlf=false"])
            // The host's own LFS clean filter must not turn the fixture into a pointer at `add`.
            .args(["-c", "filter.lfs.clean=", "-c", "filter.lfs.smudge="])
            .args([
                "-c",
                "filter.lfs.process=",
                "-c",
                "filter.lfs.required=false",
            ])
            .args(args)
            .output()
            .expect("git runs");
        assert!(
            out.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).trim().to_owned()
    }

    fn tempdir() -> tempfile::TempDir {
        crate::execution::git_exec::testkit::space_free_tempdir("nucleos-unit-repo-")
    }

    /// A profile whose git sees `global` as its global config, and nothing else of the host's.
    fn profile(global: &Path) -> Profile {
        let mut env = BTreeMap::new();
        for key in [
            "PATH",
            "SystemRoot",
            "windir",
            "ComSpec",
            "TEMP",
            "TMP",
            "HOME",
        ] {
            if let Ok(value) = std::env::var(key) {
                env.insert(key.to_owned(), value);
            }
        }
        env.insert("GIT_CONFIG_GLOBAL".to_owned(), global.display().to_string());
        env.insert("GIT_CONFIG_NOSYSTEM".to_owned(), "1".to_owned());
        Profile {
            writable: Vec::new(),
            readable: Vec::new(),
            egress: Egress::Closed,
            env,
            env_applied: true,
        }
    }

    /// An owner repo with one commit holding `files`; returns its commit id.
    fn owner_repo(dir: &Path, files: &[(&str, &str)]) -> String {
        run(dir, &["init", "--quiet", "--initial-branch=main"]);
        for (name, body) in files {
            std::fs::write(dir.join(name), body).expect("write file");
        }
        run(dir, &["add", "-A"]);
        run(dir, &["commit", "--quiet", "-m", "base"]);
        run(dir, &["rev-parse", "HEAD"])
    }

    #[tokio::test]
    async fn a_unit_repo_is_created_with_alternates_to_the_main_objects() {
        let scratch = tempdir();
        let owner = scratch.path().join("owner");
        std::fs::create_dir_all(&owner).unwrap();
        let sha = owner_repo(&owner, &[("a.txt", "hello")]);
        let unit = scratch.path().join("trees").join("run-1");
        let global = scratch.path().join("global.conf");
        std::fs::write(&global, "").unwrap();
        let main_objects = owner.join(".git").join("objects");

        create_unit_repo(&unit, &main_objects, &sha, &profile(&global))
            .await
            .expect("unit repo");

        let alternates =
            std::fs::read_to_string(unit.join(".git/objects/info/alternates")).unwrap();
        assert_eq!(alternates.trim_end(), git_path(&main_objects));
        assert!(!alternates.contains('\\'), "{alternates}");
        assert_eq!(
            std::fs::read_to_string(unit.join("a.txt")).unwrap(),
            "hello"
        );
        assert_eq!(run(&unit, &["rev-parse", "HEAD"]), sha);
        // The commit is reachable through the alternate, not copied: its loose object is absent.
        let loose = unit.join(".git/objects").join(&sha[..2]).join(&sha[2..]);
        assert!(!loose.exists(), "objects were copied: {}", loose.display());
    }

    #[tokio::test]
    async fn shadow_applies_the_owner_diff_inside_the_sandbox_including_untracked_and_excluding_ignored()
     {
        let scratch = tempdir();
        let owner = scratch.path().join("owner");
        std::fs::create_dir_all(&owner).unwrap();
        let sha = owner_repo(
            &owner,
            &[("a.txt", "hello\n"), (".gitignore", "secret.log\n")],
        );
        // Owner's work in progress: a tracked edit, an untracked file, an ignored file.
        std::fs::write(owner.join("a.txt"), "hello\nedited\n").unwrap();
        std::fs::write(owner.join("new.txt"), "fresh\n").unwrap();
        std::fs::write(owner.join("secret.log"), "do not leak\n").unwrap();
        let index_before = std::fs::read(owner.join(".git/index")).unwrap();

        let unit = scratch.path().join("trees").join("shadow-1");
        let global = scratch.path().join("global.conf");
        std::fs::write(&global, "").unwrap();
        create_shadow_repo(
            &unit,
            &owner,
            &owner.join(".git").join("objects"),
            &sha,
            &profile(&global),
        )
        .await
        .expect("shadow repo");

        assert_eq!(
            std::fs::read_to_string(unit.join("a.txt")).unwrap(),
            "hello\nedited\n"
        );
        assert_eq!(
            std::fs::read_to_string(unit.join("new.txt")).unwrap(),
            "fresh\n"
        );
        assert!(!unit.join("secret.log").exists(), "ignored file leaked");
        assert_eq!(run(&unit, &["rev-parse", "HEAD"]), sha);
        assert!(!unit.join(".git/shadow.patch").exists());
        // The owner's index is exactly as it was: the patch was built on a scratch index.
        assert_eq!(
            std::fs::read(owner.join(".git/index")).unwrap(),
            index_before
        );
        assert!(!run(&owner, &["status", "--porcelain"]).contains("A  "));
    }

    #[tokio::test]
    async fn the_unit_repo_never_reads_the_main_config_or_refs() {
        let scratch = tempdir();
        let owner = scratch.path().join("owner");
        std::fs::create_dir_all(&owner).unwrap();
        let sha = owner_repo(&owner, &[("a.txt", "x")]);
        run(&owner, &["config", "--local", "owner.marker", "secret"]);
        run(&owner, &["branch", "owner-branch"]);
        run(&owner, &["tag", "owner-tag"]);
        let unit = scratch.path().join("trees").join("run-2");
        let global = scratch.path().join("global.conf");
        std::fs::write(&global, "").unwrap();

        create_unit_repo(
            &unit,
            &owner.join(".git").join("objects"),
            &sha,
            &profile(&global),
        )
        .await
        .expect("unit repo");

        let config = std::fs::read_to_string(unit.join(".git/config")).unwrap();
        assert!(!config.contains("owner"), "{config}");
        assert!(!config.contains("marker"), "{config}");
        assert_eq!(run(&unit, &["for-each-ref"]), "", "no ref of the owner's");
        assert!(!unit.join(".git/packed-refs").exists());
        assert!(!unit.join(".git/refs/heads/owner-branch").exists());
        assert!(!unit.join(".git/refs/tags/owner-tag").exists());
    }

    #[tokio::test]
    async fn lfs_filters_are_neutralized_in_the_sandbox_git() {
        let scratch = tempdir();
        let owner = scratch.path().join("owner");
        std::fs::create_dir_all(&owner).unwrap();
        let sha = owner_repo(
            &owner,
            &[
                (
                    ".gitattributes",
                    "*.bin filter=lfs diff=lfs merge=lfs -text\n",
                ),
                ("big.bin", "real content\n"),
            ],
        );
        // The measured case: the account's global config has an LFS smudge that swaps the content
        // (here by its hash, standing in for the pointer) and insists on it.
        let global = scratch.path().join("global.conf");
        std::fs::write(
            &global,
            "[filter \"lfs\"]\n\tsmudge = git hash-object --stdin\n\trequired = true\n",
        )
        .unwrap();
        let unit = scratch.path().join("trees").join("run-3");

        create_unit_repo(
            &unit,
            &owner.join(".git").join("objects"),
            &sha,
            &profile(&global),
        )
        .await
        .expect("unit repo");

        let body = std::fs::read(unit.join("big.bin")).unwrap();
        assert_eq!(
            String::from_utf8_lossy(&body).replace("\r\n", "\n"),
            "real content\n"
        );
        let local = std::fs::read_to_string(unit.join(".git/config")).unwrap();
        assert!(
            local.contains("lfs"),
            "the neutralization is persisted: {local}"
        );
    }

    #[tokio::test]
    async fn the_queue_repo_is_a_sandbox_repo_at_the_merge_sha_and_is_rebuilt() {
        let scratch = tempdir();
        let owner = scratch.path().join("owner");
        std::fs::create_dir_all(&owner).unwrap();
        let first = owner_repo(&owner, &[("a.txt", "one")]);
        std::fs::write(owner.join("a.txt"), "two").unwrap();
        run(&owner, &["commit", "--quiet", "-am", "second"]);
        let second = run(&owner, &["rev-parse", "HEAD"]);
        let global = scratch.path().join("global.conf");
        std::fs::write(&global, "").unwrap();
        let trees = scratch.path().join("trees");
        let objects = owner.join(".git").join("objects");

        let dir = create_queue_repo(&trees, &objects, &first, &profile(&global))
            .await
            .expect("queue repo");
        assert_eq!(dir, queue_repo_dir(&trees));
        assert_ne!(dir, owner, "never the owner's checkout");
        assert_eq!(run(&dir, &["rev-parse", "HEAD"]), first);

        // The next merge replaces it.
        create_queue_repo(&trees, &objects, &second, &profile(&global))
            .await
            .expect("queue repo again");
        assert_eq!(run(&dir, &["rev-parse", "HEAD"]), second);
        assert_eq!(std::fs::read_to_string(dir.join("a.txt")).unwrap(), "two");
    }

    #[test]
    fn git_paths_use_forward_slashes_and_no_verbatim_prefix() {
        assert_eq!(git_path(Path::new(r"C:\a\b")), "C:/a/b");
        assert_eq!(git_path(Path::new(r"\\?\C:\a\b")), "C:/a/b");
        assert_eq!(git_path(Path::new("/a/b")), "/a/b");
    }
}
