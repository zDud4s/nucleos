//! A merge resolution is gated, and a rustfmt-only red (one wrapped `assert_eq!`, say) is
//! deterministic and fixable, so it must never fail a resolution. Before the run's gate, the daemon
//! formats the crates touched since the run's base commit, through `scripts/heavy.py`, and commits
//! what the formatter changed. The agent is not involved.
//!
//! When the tip is the merge itself the formatting is amended into it: a resolution is landed by its
//! two-parent tip, which a commit on top would bury. A tip that is already a fix commit gets a
//! separate commit.
//!
//! The optional pre-gate sanity check (`cargo check -p <crate> --tests`, enabled by
//! `NUCLEOS_RESOLVER_PRECHECK=1`) logs its errors.

use std::collections::BTreeSet;
use std::ffi::OsStr;
use std::path::Path;
use std::time::Duration;

const FMT_TIMEOUT: Duration = Duration::from_secs(300);
const CHECK_TIMEOUT: Duration = Duration::from_secs(900);
const COMMIT_MESSAGE: &str = "nucleos: autoformat resolution";
/// Tail of the check's output that is logged.
const CHECK_TAIL: usize = 4000;

/// A formatter invocation: `dir` relative to the worktree, then the argv run there.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub(super) struct Step {
    pub dir: String,
    pub argv: Vec<String>,
}

/// The nearest ancestor directory of `file` (worktree-relative, `/`-separated) for which `probe`
/// answers, the root being `""`.
fn nearest<T>(file: &str, probe: impl Fn(&str) -> Option<T>) -> Option<(String, T)> {
    let mut dir = file.rsplit_once('/').map_or("", |(d, _)| d);
    loop {
        if let Some(found) = probe(dir) {
            return Some((dir.to_owned(), found));
        }
        if dir.is_empty() {
            return None;
        }
        dir = dir.rsplit_once('/').map_or("", |(d, _)| d);
    }
}

/// The formatter steps for the files a resolution changed: `cargo fmt -p <package>` per Rust crate
/// (`package_of(dir)` is the package name of the manifest in `dir`) and `gofmt -w .` per Go module
/// (`has_go_mod(dir)`). Sorted and deduplicated; other files need no formatter.
pub(super) fn steps_for(
    files: &[String],
    package_of: impl Fn(&str) -> Option<String>,
    has_go_mod: impl Fn(&str) -> bool,
) -> Vec<Step> {
    let mut steps = BTreeSet::new();
    for file in files {
        let file = file.trim().trim_matches('/');
        if file.ends_with(".rs") || file.ends_with("Cargo.toml") {
            if let Some((dir, package)) = nearest(file, &package_of) {
                steps.insert(Step {
                    dir,
                    argv: ["cargo", "fmt", "-p", package.as_str()]
                        .map(str::to_owned)
                        .to_vec(),
                });
            }
        } else if file.ends_with(".go")
            && let Some((dir, ())) = nearest(file, |d| has_go_mod(d).then_some(()))
        {
            steps.insert(Step {
                dir,
                argv: ["gofmt", "-w", "."].map(str::to_owned).to_vec(),
            });
        }
    }
    steps.into_iter().collect()
}

/// The package name declared by a `Cargo.toml` text (`[package]` table); `None` for a pure workspace.
pub(super) fn package_name(manifest: &str) -> Option<String> {
    let mut in_package = false;
    for line in manifest.lines() {
        let line = line.trim();
        if line.starts_with('[') {
            in_package = line == "[package]";
        } else if in_package
            && let Some(rest) = line.strip_prefix("name")
            && let Some(value) = rest.trim_start().strip_prefix('=')
        {
            let name = value.trim().trim_matches('"');
            return (!name.is_empty()).then(|| name.to_owned());
        }
    }
    None
}

/// `argv` wrapped so the broker admits it: `python <worktree>/scripts/heavy.py --agent <agent> --
/// argv...`. The script path is absolute from the worktree root because a step runs in its own
/// directory (`core`), where a relative `scripts/heavy.py` does not exist.
pub(super) fn brokered(worktree: &Path, agent: &str, argv: &[String]) -> Vec<String> {
    let script = worktree.join("scripts").join("heavy.py");
    let mut full: Vec<String> = vec![
        "python".to_owned(),
        script.to_string_lossy().into_owned(),
        "--agent".to_owned(),
        agent.to_owned(),
        "--".to_owned(),
    ];
    full.extend(argv.iter().cloned());
    full
}

/// What the pre-gate step did.
#[derive(Debug, Default, PartialEq, Eq)]
pub(super) struct Outcome {
    /// The formatting was committed on the resolution's branch.
    pub committed: bool,
    /// Errors of the optional `cargo check`; `None` when it was off or clean.
    pub check_errors: Option<String>,
}

async fn run(
    worktree: &Path,
    dir: &str,
    argv: &[String],
    limit: Duration,
) -> Result<String, String> {
    let Some((program, args)) = argv.split_first() else {
        return Err("empty command".to_owned());
    };
    let mut command = tokio::process::Command::new(program);
    command
        .args(args)
        .current_dir(worktree.join(dir))
        .stdin(std::process::Stdio::null())
        .kill_on_drop(true);
    let output = tokio::time::timeout(limit, command.output())
        .await
        .map_err(|_| format!("{program} timed out"))?
        .map_err(|error| format!("{program}: {error}"))?;
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    if output.status.success() {
        Ok(text)
    } else {
        Err(text)
    }
}

/// `git -C <worktree> <args>`: stdout on success, stderr otherwise.
async fn git<I>(worktree: &Path, args: I) -> Result<String, String>
where
    I: IntoIterator,
    I::Item: AsRef<OsStr>,
{
    let mut command = crate::execution::worktree::git();
    command
        .arg("-C")
        .arg(worktree)
        .args(args)
        .stdin(std::process::Stdio::null());
    match command.output().await {
        Ok(out) if out.status.success() => Ok(String::from_utf8_lossy(&out.stdout).into_owned()),
        Ok(out) => Err(String::from_utf8_lossy(&out.stderr).into_owned()),
        Err(error) => Err(error.to_string()),
    }
}

/// Root-relative paths named by `git diff <revs>`.
async fn diff_names(worktree: &Path, revs: &[&str]) -> Result<BTreeSet<String>, String> {
    let mut args = vec!["diff", "--name-only", "--no-renames", "-z"];
    args.extend_from_slice(revs);
    let out = git(worktree, args).await?;
    Ok(out
        .split('\0')
        .filter(|path| !path.is_empty())
        .map(str::to_owned)
        .collect())
}

/// Commits `paths` and nothing else: amended into a merge tip, on top of any other.
async fn commit_formatting(worktree: &Path, paths: &[String]) -> Result<(), String> {
    let merge_tip = git(worktree, ["rev-parse", "-q", "--verify", "HEAD^2"])
        .await
        .is_ok();
    let mut args: Vec<String> = [
        "-c",
        "user.name=nucleos",
        "-c",
        "user.email=nucleos@localhost",
        "commit",
        "--no-verify",
    ]
    .map(str::to_owned)
    .to_vec();
    if merge_tip {
        args.extend(["--amend", "--no-edit"].map(str::to_owned));
    } else {
        args.extend(["-m", COMMIT_MESSAGE].map(str::to_owned));
    }
    args.extend(["--only", "--"].map(str::to_owned));
    args.extend(paths.iter().map(|path| format!(":(top,literal){path}")));
    git(worktree, args).await.map(drop)
}

/// Formats what changed in `worktree` since `base` and commits the formatter's diff. Fails open: a
/// formatter that cannot run is logged and the gate decides as it always did. A worktree with an
/// open merge is left alone.
pub(super) async fn format_resolution(worktree: &Path, agent: &str, base: &str) -> Outcome {
    let mut outcome = Outcome::default();
    if git(worktree, ["rev-parse", "-q", "--verify", "MERGE_HEAD"])
        .await
        .is_ok()
    {
        return outcome;
    }
    let files: Vec<String> = match diff_names(worktree, &[base, "HEAD"]).await {
        Ok(files) => files.into_iter().collect(),
        Err(error) => {
            tracing::warn!(%error, "resolver: could not list the resolution's files");
            return outcome;
        }
    };
    let steps = steps_for(
        &files,
        |dir| {
            std::fs::read_to_string(worktree.join(dir).join("Cargo.toml"))
                .ok()
                .and_then(|text| package_name(&text))
        },
        |dir| worktree.join(dir).join("go.mod").is_file(),
    );
    if steps.is_empty() {
        return outcome;
    }
    // What the agent left uncommitted is not the formatter's to commit.
    let Ok(left_over) = diff_names(worktree, &["HEAD"]).await else {
        return outcome;
    };
    for step in &steps {
        // `gofmt` is not a build tool: only cargo goes through the broker.
        let argv = if step.argv[0] == "cargo" {
            brokered(worktree, agent, &step.argv)
        } else {
            step.argv.clone()
        };
        if let Err(error) = run(worktree, &step.dir, &argv, FMT_TIMEOUT).await {
            tracing::warn!(%error, dir = %step.dir, "resolver: pre-gate formatter failed");
            return outcome;
        }
    }
    let formatted: Vec<String> = match diff_names(worktree, &["HEAD"]).await {
        Ok(now) => now.difference(&left_over).cloned().collect(),
        Err(error) => {
            tracing::warn!(%error, "resolver: could not list the formatting");
            return outcome;
        }
    };
    if !formatted.is_empty() {
        match commit_formatting(worktree, &formatted).await {
            Ok(()) => outcome.committed = true,
            Err(error) => tracing::warn!(%error, "resolver: could not commit the formatting"),
        }
    }
    if std::env::var("NUCLEOS_RESOLVER_PRECHECK").is_ok_and(|v| v == "1") {
        outcome.check_errors = precheck(worktree, agent, &steps).await;
    }
    outcome
}

/// The hook ahead of a run's own gate: a resolution run is formatted from the commit its tree was
/// born on, so fix commits on top of the merge are covered too. Any other run is left alone.
pub(crate) async fn before_run_gate(pool: &sqlx::SqlitePool, run_id: i64, worktree: &Path) {
    let found: Result<Option<(i64, String)>, sqlx::Error> = sqlx::query_as(
        "SELECT v.id, w.base_sha FROM vcs_requests v \
         JOIN worktrees w ON w.owner_kind = 'run' AND w.owner_id = v.resolution_run_id \
         WHERE v.resolution_run_id = ? AND w.removed_at IS NULL AND w.base_sha IS NOT NULL \
         LIMIT 1",
    )
    .bind(run_id)
    .fetch_optional(pool)
    .await;
    let (request_id, base) = match found {
        Ok(Some(found)) => found,
        Ok(None) => return,
        Err(error) => {
            tracing::warn!(run_id, %error, "resolver: could not look up the run to format");
            return;
        }
    };
    let agent = format!("resolver-{request_id}");
    let outcome = format_resolution(worktree, &agent, &base).await;
    if let Some(errors) = outcome.check_errors {
        tracing::warn!(vcs_request_id = request_id, %errors, "resolver: pre-gate check found errors");
    }
}

/// One `cargo check -p <crate> --tests` for the first Rust step; its output tail on failure.
async fn precheck(worktree: &Path, agent: &str, steps: &[Step]) -> Option<String> {
    let step = steps.iter().find(|s| s.argv[0] == "cargo")?;
    let mut argv = step.argv.clone();
    argv[1] = "check".to_owned();
    argv.push("--tests".to_owned());
    let command = brokered(worktree, agent, &argv);
    match run(worktree, &step.dir, &command, CHECK_TIMEOUT).await {
        Ok(_) => None,
        Err(text) => {
            let start = text.len().saturating_sub(CHECK_TAIL);
            let start = (start..=text.len())
                .find(|i| text.is_char_boundary(*i))
                .unwrap_or(0);
            Some(text[start..].to_owned())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pkgs(dir: &str) -> Option<String> {
        match dir {
            "core" => Some("nucleos-core".to_owned()),
            "shell/src-tauri" => Some("shell".to_owned()),
            _ => None,
        }
    }

    fn files(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| (*s).to_owned()).collect()
    }

    #[test]
    fn rust_files_map_to_one_cargo_fmt_per_crate() {
        let steps = steps_for(
            &files(&[
                "core/src/a.rs",
                "core/src/x/b.rs",
                "shell/src-tauri/src/main.rs",
                "README.md",
            ]),
            pkgs,
            |_| false,
        );
        let argvs: Vec<_> = steps.iter().map(|s| s.argv.join(" ")).collect();
        assert_eq!(argvs, ["cargo fmt -p nucleos-core", "cargo fmt -p shell"]);
        assert_eq!(steps[0].dir, "core");
    }

    #[test]
    fn go_files_map_to_gofmt_in_their_module() {
        let steps = steps_for(
            &files(&["sidecars/x/main.go"]),
            |_| None,
            |d| d == "sidecars/x",
        );
        assert_eq!(steps.len(), 1);
        assert_eq!(steps[0].argv, ["gofmt", "-w", "."]);
        assert_eq!(steps[0].dir, "sidecars/x");
    }

    #[test]
    fn files_outside_any_crate_need_no_formatter() {
        assert!(steps_for(&files(&["scripts/x.rs", "docs/a.md"]), |_| None, |_| false).is_empty());
    }

    #[test]
    fn the_package_name_comes_from_the_package_table() {
        let text =
            "[workspace]\nname = \"no\"\n[package]\nversion = \"1\"\nname = \"nucleos-core\"\n";
        assert_eq!(package_name(text).as_deref(), Some("nucleos-core"));
        assert_eq!(package_name("[workspace]\nmembers = []\n"), None);
    }

    #[test]
    fn commands_go_through_the_broker() {
        let worktree = Path::new("wt");
        let argv = brokered(worktree, "resolver-1", &files(&["cargo", "fmt", "-p", "x"]));
        let script = worktree.join("scripts").join("heavy.py");
        assert_eq!(
            argv.join(" "),
            format!(
                "python {} --agent resolver-1 -- cargo fmt -p x",
                script.display()
            )
        );
    }

    #[test]
    fn the_broker_script_is_the_worktree_roots_for_a_step_in_a_subdirectory() {
        let worktree = Path::new("wt");
        let steps = steps_for(&files(&["core/src/a.rs"]), pkgs, |_| false);
        assert_eq!(steps[0].dir, "core");
        let argv = brokered(worktree, "resolver-1", &steps[0].argv);
        // The step runs with its cwd in `wt/core`, so the script path must not be relative.
        assert_eq!(
            Path::new(&argv[1]),
            worktree.join("scripts").join("heavy.py")
        );
        assert_ne!(argv[1], "scripts/heavy.py");
    }

    async fn sh(repo: &Path, args: &[&str]) -> String {
        git(repo, args)
            .await
            .unwrap_or_else(|error| panic!("git {args:?}: {error}"))
            .trim()
            .to_owned()
    }

    fn write(repo: &Path, file: &str, text: &str) {
        let path = repo.join(file);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }

    async fn commit(repo: &Path, file: &str, text: &str) {
        write(repo, file, text);
        sh(repo, &["add", file]).await;
        sh(repo, &["commit", "-q", "-m", file]).await;
    }

    /// A merge of a branch carrying an unformatted file; returns the base it was made on. The broker
    /// is a stand-in that "formats" `fn  ` into `fn `, so no cargo runs.
    async fn merged_repo(repo: &Path) -> String {
        sh(repo, &["init", "-q", "-b", "main"]).await;
        for (key, value) in [
            ("user.name", "t"),
            ("user.email", "t@t"),
            ("core.autocrlf", "false"),
            ("commit.gpgsign", "false"),
        ] {
            sh(repo, &["config", key, value]).await;
        }
        write(repo, "Cargo.toml", "[package]\nname = \"x\"\n");
        write(
            repo,
            "scripts/heavy.py",
            concat!(
                "import pathlib\n",
                "root = pathlib.Path(__file__).resolve().parents[1]\n",
                "for f in (root / 'src').glob('*.rs'):\n",
                "    f.write_bytes(f.read_bytes().replace(b'fn  ', b'fn '))\n",
            ),
        );
        sh(repo, &["add", "-A"]).await;
        sh(repo, &["commit", "-q", "-m", "base"]).await;
        sh(repo, &["checkout", "-q", "-b", "side"]).await;
        commit(repo, "src/side.rs", "fn  side() {}\n").await;
        sh(repo, &["checkout", "-q", "main"]).await;
        commit(repo, "main.txt", "main\n").await;
        let base = sh(repo, &["rev-parse", "HEAD"]).await;
        sh(
            repo,
            &["merge", "-q", "--no-ff", "-m", "merge side", "side"],
        )
        .await;
        base
    }

    /// Run 7 owns a worktree born on `base`; `resolution` says whether a merge waits on it.
    async fn seed(pool: &sqlx::SqlitePool, repo: &Path, base: &str, resolution: bool) {
        sqlx::query(
            "INSERT INTO runs (id, project_id, prompt, status, mode, created_at) \
             VALUES (7, 'proj', 'resolve it', 'completed', 'worktree', '2026-01-01T00:00:00Z')",
        )
        .execute(pool)
        .await
        .unwrap();
        let tree = repo.to_string_lossy().into_owned();
        crate::execution::worktree::record(
            pool,
            crate::execution::worktree::Owner::Run(7),
            "proj",
            &tree,
            &tree,
            "main",
            Some(base),
        )
        .await
        .unwrap();
        if !resolution {
            return;
        }
        let resolved = crate::execution::vcs::ResolvedRepo::synthetic("proj", "C:/repo", "proj");
        let op = crate::execution::vcs::Op::Merge {
            source: "side".into(),
            target: "main".into(),
        };
        crate::execution::vcs::submit(pool, &resolved, &op, crate::execution::vcs::Origin::Shell)
            .await
            .unwrap();
        sqlx::query("UPDATE vcs_requests SET status = 'escalated', resolution_run_id = 7")
            .execute(pool)
            .await
            .unwrap();
    }

    fn side_file(repo: &Path) -> String {
        std::fs::read_to_string(repo.join("src/side.rs")).unwrap()
    }

    #[tokio::test]
    async fn an_unformatted_resolution_is_formatted_into_its_merge() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path();
        let base = merged_repo(repo).await;
        let pool = crate::testdb::fresh_pool().await;
        seed(&pool, repo, &base, true).await;
        write(repo, "scratch.txt", "agent leftovers\n");
        let before = sh(repo, &["rev-parse", "HEAD"]).await;

        before_run_gate(&pool, 7, repo).await;

        assert_ne!(sh(repo, &["rev-parse", "HEAD"]).await, before);
        assert_eq!(side_file(repo), "fn side() {}\n");
        // Still the two-parent tip a resolution is landed by.
        sh(repo, &["rev-parse", "--verify", "HEAD^2"]).await;
        assert_eq!(sh(repo, &["status", "--porcelain"]).await, "?? scratch.txt");
    }

    #[tokio::test]
    async fn a_fix_commit_on_the_merge_is_still_formatted() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path();
        let base = merged_repo(repo).await;
        let pool = crate::testdb::fresh_pool().await;
        seed(&pool, repo, &base, true).await;
        commit(repo, "src/fix.rs", "fn  fix() {}\n").await;
        let fix = sh(repo, &["rev-parse", "HEAD"]).await;

        before_run_gate(&pool, 7, repo).await;

        assert_eq!(sh(repo, &["rev-parse", "HEAD^"]).await, fix);
        assert_eq!(
            sh(repo, &["log", "-1", "--format=%s"]).await,
            COMMIT_MESSAGE
        );
        assert_eq!(side_file(repo), "fn side() {}\n");
        assert_eq!(sh(repo, &["status", "--porcelain"]).await, "");
    }

    #[tokio::test]
    async fn a_run_that_resolves_nothing_is_left_alone() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path();
        let base = merged_repo(repo).await;
        let pool = crate::testdb::fresh_pool().await;
        seed(&pool, repo, &base, false).await;
        let before = sh(repo, &["rev-parse", "HEAD"]).await;

        before_run_gate(&pool, 7, repo).await;

        assert_eq!(sh(repo, &["rev-parse", "HEAD"]).await, before);
        assert_eq!(side_file(repo), "fn  side() {}\n");
    }
}
