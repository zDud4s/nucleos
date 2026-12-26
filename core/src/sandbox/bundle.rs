//! Importing a unit's work into the owner's repository by bundle.
//!
//! The unit repo is the sandbox's: whatever it holds may have been written by a hostile agent. So
//! nothing is fetched from it directly. The flow is:
//!
//! 1. `git bundle create` runs *inside* the sandbox ([`create_bundle`]), producing one file;
//! 2. the file crosses to the owner through [`read_crossing`] (no link, no hard link, size ceiling);
//! 3. the owner runs `git fetch <bundle>` with `transfer.fsckObjects=true` into a private
//!    `refs/nucleos/incoming/run-N` ref;
//! 4. what arrived is judged: it must descend from the base, carry every blob it points at
//!    (`fsckObjects` checks the *shape* of objects, not that a LFS pointer's content exists), and
//!    obey the project's commit rules ([`CommitRules`], read from config outside the tree);
//! 5. only then does `refs/heads/nucleos/run-N` appear. A refusal leaves no branch behind.
//!
//! `refs/nucleos/base/run-N` pins the base commit while the import runs ([`protect_base`]) and is
//! removed at the end ([`release_base`]), success or not.
//!
//! Until Phase 3b the sandbox status is `NoBackend`: the sandbox side runs as the owner, and nothing
//! in the live run path calls this module yet.

use std::fmt;
use std::io;
use std::path::{Path, PathBuf};

use super::repo::{git_output, git_path};
use super::{CrossingError, Profile, read_crossing};

/// Ceiling for one bundle crossing the boundary.
pub const MAX_BUNDLE_BYTES: u64 = 1 << 30;

/// First line of every Git LFS pointer file.
const LFS_POINTER_HEAD: &[u8] = b"version https://git-lfs.github.com/spec/v1";

/// A pointer file is a few lines; anything bigger is not one.
const LFS_POINTER_MAX_BYTES: u64 = 1024;

/// What the project forbids in commits that come out of a unit. Loaded by the caller from project
/// config that lives outside the tree, so a unit cannot edit its own rules.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommitRules {
    /// Trailer names (`Co-Authored-By`): a message line starting `<name>:` is refused.
    pub forbidden_trailers: Vec<String>,
    /// Repo-root-relative folders or files (`ai`): the path itself or anything under it.
    pub forbidden_prefixes: Vec<String>,
    /// File or folder names refused at any depth (`.claude`, `AGENTS.md`).
    pub forbidden_names: Vec<String>,
}

impl CommitRules {
    /// The rules of this project when its config names none, with the attribution trailers this
    /// person's preferences refuse (none unless they forbid attribution).
    pub fn project_default() -> Self {
        Self::with_prefs(&crate::config::commit_prefs::resolve())
    }

    /// The structural defaults plus the trailers `prefs` forbids.
    pub fn with_prefs(prefs: &crate::config::commit_prefs::CommitPrefs) -> Self {
        Self {
            forbidden_trailers: prefs.forbidden_trailers(),
            forbidden_prefixes: vec!["ai".to_owned()],
            forbidden_names: vec![".claude".to_owned(), "AGENTS.md".to_owned()],
        }
    }

    /// Reads rules from config text: one `trailer: X`, `prefix: X` or `name: X` per line; `#`
    /// starts a comment; unknown lines are ignored.
    pub fn parse(text: &str) -> Self {
        let mut rules = Self {
            forbidden_trailers: Vec::new(),
            forbidden_prefixes: Vec::new(),
            forbidden_names: Vec::new(),
        };
        for line in text.lines() {
            let line = line.split('#').next().unwrap_or("").trim();
            let Some((key, value)) = line.split_once(':') else {
                continue;
            };
            let value = value.trim().trim_matches('/').to_owned();
            if value.is_empty() {
                continue;
            }
            match key.trim() {
                "trailer" => rules.forbidden_trailers.push(value),
                "prefix" => rules.forbidden_prefixes.push(value),
                "name" => rules.forbidden_names.push(value),
                _ => {}
            }
        }
        rules
    }

    /// Pathspecs that keep the forbidden paths out of `git add` / `git status`.
    pub fn exclude_pathspecs(&self) -> Vec<String> {
        let mut specs = Vec::new();
        for prefix in &self.forbidden_prefixes {
            specs.push(format!(":(exclude,icase){prefix}"));
        }
        for name in &self.forbidden_names {
            specs.push(format!(":(exclude,glob,icase)**/{name}"));
            specs.push(format!(":(exclude,glob,icase)**/{name}/**"));
        }
        specs
    }

    /// The first message line that is a forbidden trailer.
    fn trailer_in(&self, message: &str) -> Option<String> {
        message.lines().map(str::trim).find_map(|line| {
            let lower = line.to_ascii_lowercase();
            self.forbidden_trailers
                .iter()
                .any(|t| lower.starts_with(&format!("{}:", t.to_ascii_lowercase())))
                .then(|| line.to_owned())
        })
    }

    /// Whether `path` (git's `/`-separated form) is forbidden. Case-insensitive on purpose: the
    /// owner's file system may be.
    fn forbids_path(&self, path: &str) -> bool {
        let lower = path.to_ascii_lowercase();
        let by_prefix = self.forbidden_prefixes.iter().any(|p| {
            let p = p.to_ascii_lowercase();
            lower == p || lower.starts_with(&format!("{p}/"))
        });
        by_prefix
            || lower.split('/').any(|part| {
                self.forbidden_names
                    .iter()
                    .any(|n| n.eq_ignore_ascii_case(part))
            })
    }
}

/// Why an import was refused: a verdict about the bundle, not a failure of the machine.
#[derive(Debug)]
pub enum Refusal {
    /// The bundle builds on commits the owner repo does not have.
    MissingPrerequisite(String),
    /// `fsckObjects` (or the fetch itself) rejected the objects.
    Fsck(String),
    /// The tip does not descend from the base the unit was created at.
    NotDescended,
    /// A commit adds an LFS pointer whose content is neither in the bundle nor the owner's store.
    Lfs {
        commit: String,
        path: String,
        oid: String,
    },
    /// A commit message carries a forbidden trailer.
    Trailer { commit: String, line: String },
    /// A commit touches a forbidden path.
    ForbiddenPath { commit: String, path: String },
    /// The bundle file did not survive the crossing checks.
    Crossing(String),
}

impl fmt::Display for Refusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::MissingPrerequisite(m) => {
                write!(f, "the bundle needs commits the owner repo lacks: {m}")
            }
            Self::Fsck(m) => write!(f, "the objects were rejected: {m}"),
            Self::NotDescended => write!(f, "the bundle's tip does not descend from the base"),
            Self::Lfs { commit, path, oid } => write!(
                f,
                "commit {commit}: {path} is an LFS pointer (oid {oid}) whose content is not in the bundle"
            ),
            Self::Trailer { commit, line } => {
                write!(f, "commit {commit} carries the forbidden trailer `{line}`")
            }
            Self::ForbiddenPath { commit, path } => {
                write!(f, "commit {commit} touches the forbidden path {path}")
            }
            Self::Crossing(m) => write!(f, "the bundle file was refused at the crossing: {m}"),
        }
    }
}

/// An import either was refused or could not be attempted.
#[derive(Debug)]
pub enum BundleError {
    Refused(Refusal),
    Io(io::Error),
}

impl fmt::Display for BundleError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Refused(r) => write!(f, "import refused: {r}"),
            Self::Io(e) => write!(f, "{e}"),
        }
    }
}

impl std::error::Error for BundleError {}

impl From<io::Error> for BundleError {
    fn from(e: io::Error) -> Self {
        Self::Io(e)
    }
}

fn invalid(msg: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, msg.to_owned())
}

fn check_sha(sha: &str) -> io::Result<()> {
    if sha.is_empty() || !sha.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(invalid("not a commit id"));
    }
    Ok(())
}

/// Runs the owner's git (not the sandbox's) in `owner`, with hooks, fsmonitor, gc and the LFS
/// filters off, and answers with stdout; a failure carries stderr.
async fn owner_out(owner: &Path, args: &[&str]) -> io::Result<Vec<u8>> {
    let output = owner_run(owner, args).await?;
    if output.status.success() {
        return Ok(output.stdout);
    }
    Err(io::Error::other(format!(
        "git {args:?} failed ({}): {}",
        output.status,
        String::from_utf8_lossy(&output.stderr).trim()
    )))
}

async fn owner_run(owner: &Path, args: &[&str]) -> io::Result<std::process::Output> {
    let mut command = crate::execution::worktree::git();
    command.arg("-C").arg(owner);
    for setting in [
        "core.hooksPath=",
        "gc.auto=0",
        "filter.lfs.smudge=",
        "filter.lfs.clean=",
        "filter.lfs.process=",
        "filter.lfs.required=false",
    ] {
        command.arg("-c").arg(setting);
    }
    command.args(args).output().await
}

async fn owner_text(owner: &Path, args: &[&str]) -> io::Result<String> {
    let out = owner_out(owner, args).await?;
    Ok(String::from_utf8_lossy(&out).trim().to_owned())
}

/// Pins `base_sha` under `refs/nucleos/base/run-N` so the owner's gc cannot drop it while a unit
/// built on it is away.
pub async fn protect_base(owner: &Path, run_n: u64, base_sha: &str) -> io::Result<()> {
    check_sha(base_sha)?;
    let name = format!("refs/nucleos/base/run-{run_n}");
    owner_out(owner, &["update-ref", &name, base_sha])
        .await
        .map(drop)
}

/// Removes the protection ref. Absent is fine: this runs at the end of every import.
pub async fn release_base(owner: &Path, run_n: u64) -> io::Result<()> {
    let name = format!("refs/nucleos/base/run-{run_n}");
    let present = owner_run(owner, &["show-ref", "--verify", "--quiet", &name]).await?;
    if !present.status.success() {
        return Ok(());
    }
    owner_out(owner, &["update-ref", "-d", &name])
        .await
        .map(drop)
}

/// Creates the bundle of everything the unit committed since `base_sha`, inside the sandbox, and
/// answers with its path (inside the unit's `.git`). An empty range is an error from git.
pub async fn create_bundle(
    unit_dir: &Path,
    base_sha: &str,
    profile: &Profile,
) -> io::Result<PathBuf> {
    check_sha(base_sha)?;
    let out = unit_dir.join(".git").join("nucleos-out.bundle");
    let _ = tokio::fs::remove_file(&out).await;
    git_output(
        unit_dir,
        unit_dir,
        &["update-ref", "refs/nucleos/out", "HEAD"],
        profile,
    )
    .await?;
    let out_arg = git_path(&out);
    let exclude = format!("^{base_sha}");
    git_output(
        unit_dir,
        unit_dir,
        &["bundle", "create", &out_arg, "refs/nucleos/out", &exclude],
        profile,
    )
    .await?;
    Ok(out)
}

/// One whole import, from the unit's repo to `refs/heads/nucleos/run-N` of the owner's.
pub struct Import<'a> {
    pub owner_repo: &'a Path,
    pub unit_dir: &'a Path,
    pub run_n: u64,
    pub base_sha: &'a str,
    pub rules: &'a CommitRules,
    pub profile: &'a Profile,
}

/// Bundle in the sandbox, copy through the crossing, then [`import_bundle_file`]. Answers with the
/// imported tip.
pub async fn import_run(req: &Import<'_>) -> Result<String, BundleError> {
    let bundle = create_bundle(req.unit_dir, req.base_sha, req.profile).await?;
    let grant = [req.unit_dir.to_path_buf()];
    let bytes = read_crossing(&bundle, &grant, MAX_BUNDLE_BYTES).map_err(|e| match e {
        CrossingError::Io(e) => BundleError::Io(e),
        other => BundleError::Refused(Refusal::Crossing(other.to_string())),
    })?;

    // Staged where only the owner writes; the sandbox's copy is not read again.
    let staging = req.owner_repo.join(".git").join("nucleos-incoming");
    tokio::fs::create_dir_all(&staging).await?;
    let staged = staging.join(format!("run-{}.bundle", req.run_n));
    tokio::fs::write(&staged, bytes.as_bytes()).await?;
    let result =
        import_bundle_file(req.owner_repo, &staged, req.run_n, req.base_sha, req.rules).await;
    let _ = tokio::fs::remove_file(&staged).await;
    result
}

/// Fetches `bundle_file` into the owner repo and, if it passes every check, creates
/// `refs/heads/nucleos/run-N` at its tip. The base protection ref is held for the duration and
/// removed after, whatever the outcome.
pub async fn import_bundle_file(
    owner: &Path,
    bundle_file: &Path,
    run_n: u64,
    base_sha: &str,
    rules: &CommitRules,
) -> Result<String, BundleError> {
    check_sha(base_sha)?;
    protect_base(owner, run_n, base_sha).await?;
    let result = import_inner(owner, bundle_file, run_n, base_sha, rules).await;
    let released = release_base(owner, run_n).await;
    let tip = result?;
    released?;
    Ok(tip)
}

async fn import_inner(
    owner: &Path,
    bundle_file: &Path,
    run_n: u64,
    base_sha: &str,
    rules: &CommitRules,
) -> Result<String, BundleError> {
    /// True when every line of git's stderr is just an object id (after an optional `error:` or
    /// `fatal:` prefix). A recent git, run with `--quiet`, drops the "Repository lacks these
    /// prerequisite commits" header and prints only the missing ids.
    fn only_object_ids(stderr: &str) -> bool {
        let mut lines = stderr
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty())
            .peekable();
        lines.peek().is_some()
            && lines.all(|l| {
                let id = l
                    .strip_prefix("error:")
                    .or_else(|| l.strip_prefix("fatal:"))
                    .unwrap_or(l)
                    .trim();
                matches!(id.len(), 40 | 64) && id.bytes().all(|b| b.is_ascii_hexdigit())
            })
    }

    let incoming = format!("refs/nucleos/incoming/run-{run_n}");
    let branch = format!("refs/heads/nucleos/run-{run_n}");
    let source = git_path(bundle_file);
    let refspec = format!("+refs/nucleos/out:{incoming}");

    let fetched = owner_run(
        owner,
        &[
            "-c",
            "transfer.fsckObjects=true",
            "fetch",
            "--quiet",
            "--no-tags",
            "--no-write-fetch-head",
            &source,
            &refspec,
        ],
    )
    .await?;
    if !fetched.status.success() {
        let stderr = String::from_utf8_lossy(&fetched.stderr).trim().to_owned();
        let refusal = if stderr.contains("prerequisite") || only_object_ids(&stderr) {
            Refusal::MissingPrerequisite(stderr)
        } else {
            Refusal::Fsck(stderr)
        };
        return Err(BundleError::Refused(refusal));
    }

    // Whatever the verdict, the incoming ref does not outlive it.
    let verdict = judge_incoming(owner, &incoming, base_sha, rules).await;
    let tip = match verdict {
        Ok(tip) => tip,
        Err(e) => {
            let _ = owner_out(owner, &["update-ref", "-d", &incoming]).await;
            return Err(e);
        }
    };
    // An empty old value: the branch must not exist yet.
    let created = owner_out(owner, &["update-ref", &branch, &tip, ""]).await;
    let _ = owner_out(owner, &["update-ref", "-d", &incoming]).await;
    created?;
    Ok(tip)
}

/// Checks the fetched tip; answers with its id.
async fn judge_incoming(
    owner: &Path,
    incoming: &str,
    base_sha: &str,
    rules: &CommitRules,
) -> Result<String, BundleError> {
    let tip = owner_text(owner, &["rev-parse", "--verify", incoming]).await?;
    let descends = owner_run(owner, &["merge-base", "--is-ancestor", base_sha, &tip]).await?;
    if !descends.status.success() {
        return Err(BundleError::Refused(Refusal::NotDescended));
    }

    let git_dir = owner_text(owner, &["rev-parse", "--absolute-git-dir"]).await?;
    let lfs_store = PathBuf::from(git_dir).join("lfs").join("objects");
    let range = format!("{base_sha}..{tip}");
    let commits = owner_text(owner, &["rev-list", "--reverse", &range]).await?;
    for commit in commits.lines() {
        let message = owner_text(owner, &["show", "-s", "--format=%B", commit]).await?;
        if let Some(line) = rules.trailer_in(&message) {
            return Err(BundleError::Refused(Refusal::Trailer {
                commit: commit.to_owned(),
                line,
            }));
        }
        let raw = owner_out(
            owner,
            &[
                "diff-tree",
                "-r",
                "--raw",
                "-z",
                "--no-commit-id",
                "--no-renames",
                "-m",
                commit,
            ],
        )
        .await?;
        let mut fields = raw.split(|b| *b == 0).filter(|f| !f.is_empty());
        while let (Some(meta), Some(path)) = (fields.next(), fields.next()) {
            let path = String::from_utf8_lossy(path).into_owned();
            if rules.forbids_path(&path) {
                return Err(BundleError::Refused(Refusal::ForbiddenPath {
                    commit: commit.to_owned(),
                    path,
                }));
            }
            let meta = String::from_utf8_lossy(meta).into_owned();
            let parts: Vec<&str> = meta.trim_start_matches(':').split_whitespace().collect();
            let [_, dst_mode, _, dst_sha, status] = parts[..] else {
                continue;
            };
            if status.starts_with('D') || dst_mode == "160000" || dst_sha.bytes().all(|b| b == b'0')
            {
                continue;
            }
            check_lfs_blob(owner, &lfs_store, commit, &path, dst_sha).await?;
        }
    }
    Ok(tip)
}

/// Refuses a blob that is an LFS pointer whose content the owner's LFS store does not hold: the
/// pointer is all a bundle can carry, so the content would never arrive.
async fn check_lfs_blob(
    owner: &Path,
    lfs_store: &Path,
    commit: &str,
    path: &str,
    blob: &str,
) -> Result<(), BundleError> {
    let size: u64 = owner_text(owner, &["cat-file", "-s", blob])
        .await?
        .parse()
        .unwrap_or(u64::MAX);
    if size > LFS_POINTER_MAX_BYTES {
        return Ok(());
    }
    let body = owner_out(owner, &["cat-file", "blob", blob]).await?;
    if !body.starts_with(LFS_POINTER_HEAD) {
        return Ok(());
    }
    let text = String::from_utf8_lossy(&body);
    let oid = text
        .lines()
        .find_map(|l| l.strip_prefix("oid sha256:"))
        .unwrap_or("")
        .trim()
        .to_owned();
    let stored = oid.len() >= 4
        && oid.bytes().all(|b| b.is_ascii_hexdigit())
        && lfs_store
            .join(&oid[..2])
            .join(&oid[2..4])
            .join(&oid)
            .is_file();
    if stored {
        return Ok(());
    }
    Err(BundleError::Refused(Refusal::Lfs {
        commit: commit.to_owned(),
        path: path.to_owned(),
        oid,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sandbox::Egress;
    use crate::sandbox::repo::create_unit_repo;
    use std::collections::BTreeMap;
    use std::process::Command;

    fn run(dir: &Path, args: &[&str]) -> String {
        let out = Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(["-c", "user.name=t", "-c", "user.email=t@t"])
            .args(["-c", "commit.gpgsign=false", "-c", "core.autocrlf=false"])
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

    fn owner_repo(dir: &Path) -> String {
        std::fs::create_dir_all(dir).unwrap();
        run(dir, &["init", "--quiet", "--initial-branch=main"]);
        std::fs::write(dir.join("a.txt"), "base").unwrap();
        run(dir, &["add", "-A"]);
        run(dir, &["commit", "--quiet", "-m", "base"]);
        run(dir, &["rev-parse", "HEAD"])
    }

    struct Fixture {
        scratch: tempfile::TempDir,
        owner: PathBuf,
        base: String,
        profile: Profile,
    }

    impl Fixture {
        fn new() -> Self {
            let scratch =
                crate::execution::git_exec::testkit::space_free_tempdir("nucleos-bundle-");
            let owner = scratch.path().join("owner");
            let base = owner_repo(&owner);
            let global = scratch.path().join("global.conf");
            std::fs::write(&global, "").unwrap();
            let profile = profile(&global);
            Self {
                scratch,
                owner,
                base,
                profile,
            }
        }

        async fn unit(&self, n: u64) -> PathBuf {
            let unit = self.scratch.path().join("trees").join(format!("run-{n}"));
            create_unit_repo(
                &unit,
                &self.owner.join(".git").join("objects"),
                &self.base,
                &self.profile,
            )
            .await
            .expect("unit repo");
            unit
        }

        async fn import(
            &self,
            unit: &Path,
            n: u64,
            rules: &CommitRules,
        ) -> Result<String, BundleError> {
            import_run(&Import {
                owner_repo: &self.owner,
                unit_dir: unit,
                run_n: n,
                base_sha: &self.base,
                rules,
                profile: &self.profile,
            })
            .await
        }

        fn refs(&self) -> String {
            run(&self.owner, &["for-each-ref"])
        }
    }

    fn commit_file(unit: &Path, name: &str, body: &str, message: &str) {
        let path = unit.join(name);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, body).unwrap();
        run(unit, &["add", "-A"]);
        run(unit, &["commit", "--quiet", "-m", message]);
    }

    #[tokio::test]
    async fn a_clean_commit_is_imported_and_the_base_ref_is_gone() {
        let fx = Fixture::new();
        let unit = fx.unit(1).await;
        commit_file(&unit, "b.txt", "work", "feat: work");
        let tip = fx
            .import(&unit, 1, &CommitRules::project_default())
            .await
            .expect("imported");
        assert_eq!(tip, run(&unit, &["rev-parse", "HEAD"]));
        assert_eq!(
            run(&fx.owner, &["rev-parse", "refs/heads/nucleos/run-1"]),
            tip
        );
        let refs = fx.refs();
        assert!(!refs.contains("refs/nucleos/base/"), "{refs}");
        assert!(!refs.contains("refs/nucleos/incoming/"), "{refs}");
        assert_eq!(run(&fx.owner, &["rev-parse", "HEAD"]), fx.base);
    }

    #[tokio::test]
    async fn a_bundle_with_a_missing_prerequisite_object_is_refused() {
        let fx = Fixture::new();
        // A repo unrelated to the owner's: its second commit builds on one the owner never had.
        // Its base must differ in content: `owner_repo` twice within one second yields the very
        // same commit id, and then the "missing" prerequisite is one the owner already has.
        let third = fx.scratch.path().join("third");
        std::fs::create_dir_all(&third).unwrap();
        run(&third, &["init", "--quiet", "--initial-branch=main"]);
        std::fs::write(third.join("a.txt"), "an unrelated base").unwrap();
        run(&third, &["add", "-A"]);
        run(&third, &["commit", "--quiet", "-m", "unrelated base"]);
        std::fs::write(third.join("c.txt"), "more").unwrap();
        run(&third, &["add", "-A"]);
        run(&third, &["commit", "--quiet", "-m", "second"]);
        run(&third, &["update-ref", "refs/nucleos/out", "HEAD"]);
        let file = fx.scratch.path().join("third.bundle");
        run(
            &third,
            &[
                "bundle",
                "create",
                &git_path(&file),
                "refs/nucleos/out",
                "^HEAD~1",
            ],
        );
        let before = fx.refs();

        let err = import_bundle_file(
            &fx.owner,
            &file,
            9,
            &fx.base,
            &CommitRules::project_default(),
        )
        .await
        .expect_err("refused");

        assert!(
            matches!(err, BundleError::Refused(Refusal::MissingPrerequisite(_))),
            "{err}"
        );
        assert_eq!(fx.refs(), before, "no branch and no leftover ref");
    }

    #[tokio::test]
    async fn a_lfs_pointer_commit_is_refused_when_the_content_is_not_in_the_bundle() {
        let fx = Fixture::new();
        let oid = "ab".repeat(32);
        let pointer =
            format!("version https://git-lfs.github.com/spec/v1\noid sha256:{oid}\nsize 12\n");
        let unit = fx.unit(1).await;
        commit_file(&unit, "big.bin", &pointer, "feat: model");
        let rules = CommitRules::project_default();
        let before = fx.refs();

        let err = fx.import(&unit, 1, &rules).await.expect_err("refused");
        assert!(
            matches!(err, BundleError::Refused(Refusal::Lfs { .. })),
            "{err}"
        );
        assert!(err.to_string().contains("LFS"), "{err}");
        assert_eq!(fx.refs(), before);

        // The same pointer is fine once the owner's LFS store holds its content.
        let stored = fx
            .owner
            .join(".git/lfs/objects")
            .join(&oid[..2])
            .join(&oid[2..4]);
        std::fs::create_dir_all(&stored).unwrap();
        std::fs::write(stored.join(&oid), "twelve bytes").unwrap();
        fx.import(&unit, 2, &rules).await.expect("content present");
    }

    #[tokio::test]
    async fn a_commit_with_a_co_authored_by_line_is_refused_with_the_reason() {
        let fx = Fixture::new();
        let unit = fx.unit(1).await;
        commit_file(
            &unit,
            "b.txt",
            "work",
            "feat: work\n\nCo-Authored-By: Someone <s@x.y>",
        );
        let before = fx.refs();
        let forbid = crate::config::commit_prefs::CommitPrefs {
            language: None,
            forbid_attribution: true,
        };
        let err = fx
            .import(&unit, 1, &CommitRules::with_prefs(&forbid))
            .await
            .expect_err("refused");
        assert!(
            matches!(err, BundleError::Refused(Refusal::Trailer { .. })),
            "{err}"
        );
        assert!(err.to_string().contains("Co-Authored-By"), "{err}");
        assert_eq!(fx.refs(), before);
    }

    #[test]
    fn attribution_is_allowed_unless_the_person_forbids_it() {
        let allowed = CommitRules::with_prefs(&crate::config::commit_prefs::CommitPrefs::default());
        assert!(allowed.forbidden_trailers.is_empty());
        assert!(allowed.trailer_in("x\n\nCo-Authored-By: a").is_none());
    }

    #[tokio::test]
    async fn a_commit_touching_ai_claude_or_agents_paths_is_refused() {
        let fx = Fixture::new();
        let rules = CommitRules::project_default();
        let cases = [
            "ai/notes.md",
            ".claude/settings.json",
            "AGENTS.md",
            "sub/AGENTS.md",
        ];
        for (n, path) in (1u64..).zip(cases) {
            let unit = fx.unit(n).await;
            commit_file(&unit, path, "x", "chore: x");
            let err = fx.import(&unit, n, &rules).await.expect_err(path);
            assert!(
                matches!(err, BundleError::Refused(Refusal::ForbiddenPath { .. })),
                "{path}: {err}"
            );
        }
        let refs = fx.refs();
        assert!(!refs.contains("refs/heads/nucleos/"), "{refs}");
    }

    #[tokio::test]
    async fn fsck_failure_leaves_the_owner_repo_unchanged() {
        let fx = Fixture::new();
        let unit = fx.unit(1).await;
        // A commit whose author line is not an identity: written with `--literally`, which skips
        // the check that would stop `git commit` from making it.
        let tree = run(&unit, &["rev-parse", "HEAD^{tree}"]);
        let body = format!(
            "tree {tree}\nparent {}\nauthor bad\ncommitter bad\n\nbroken\n",
            fx.base
        );
        let file = fx.scratch.path().join("bad.commit");
        std::fs::write(&file, body).unwrap();
        let bad = run(
            &unit,
            &[
                "hash-object",
                "-t",
                "commit",
                "-w",
                "--literally",
                &file.display().to_string(),
            ],
        );
        run(&unit, &["update-ref", "--no-deref", "HEAD", &bad]);
        let before = fx.refs();

        let err = fx
            .import(&unit, 1, &CommitRules::project_default())
            .await
            .expect_err("fsck must refuse");

        assert!(
            matches!(err, BundleError::Refused(Refusal::Fsck(_))),
            "{err}"
        );
        assert_eq!(fx.refs(), before);
        assert_eq!(run(&fx.owner, &["rev-parse", "HEAD"]), fx.base);
    }

    #[test]
    fn rules_parse_and_become_pathspecs() {
        let rules =
            CommitRules::parse("# c\ntrailer: Co-Authored-By\nprefix: ai/\nname: .claude\n");
        assert_eq!(rules.forbidden_prefixes, ["ai"]);
        assert!(rules.forbids_path("ai/x"));
        assert!(rules.forbids_path("a/.claude/x"));
        assert!(!rules.forbids_path("aim/x"));
        assert!(rules.trailer_in("x\n\nco-authored-by: a").is_some());
        assert!(
            rules
                .exclude_pathspecs()
                .contains(&":(exclude,icase)ai".to_owned())
        );
    }
}
