//! Formats a resolution before its gate can see it.
//!
//! A merge resolution is gated, and a rustfmt-only red (one wrapped `assert_eq!`, say) is deterministic and fixable, so it must never fail a resolution. Before
//! the gate is (re)run, the daemon formats the crates the merge touched, through `scripts/heavy.py`,
//! and commits the result on the resolution's branch. The agent is not involved.
//!
//! The optional pre-gate sanity check (`cargo check -p <crate> --tests`, one per resolution, enabled
//! by `NUCLEOS_RESOLVER_PRECHECK=1`) hands its errors back to the caller, which owns the agent session.

use std::collections::{BTreeSet, HashSet};
use std::path::Path;
use std::sync::Mutex;
use std::time::Duration;

const FMT_TIMEOUT: Duration = Duration::from_secs(300);
const CHECK_TIMEOUT: Duration = Duration::from_secs(900);
const COMMIT_MESSAGE: &str = "nucleos: autoformat resolution";
/// Tail of the check's output carried back to the agent.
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

/// The formatter steps for the files a merge changed: `cargo fmt -p <package>` per Rust crate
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
    /// A formatting commit was made on the resolution's branch.
    pub committed: bool,
    /// Errors of the optional `cargo check`, for the agent's own session; `None` when it was off or clean.
    pub check_errors: Option<String>,
}

/// Resolutions already handled in this process, so a gate that stays pending is not re-formatted
/// on every tick.
static DONE: Mutex<Option<HashSet<(i64, String)>>> = Mutex::new(None);

/// True the first time it is asked for `key`.
pub(super) fn first_time(key: &(i64, String)) -> bool {
    let mut done = DONE.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    done.get_or_insert_with(HashSet::new).insert(key.clone())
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

async fn changed_files(worktree: &Path) -> Vec<String> {
    let Some(base) = super::merge_scope::merge_base_of_parents(worktree).await else {
        return Vec::new();
    };
    let mut command = crate::execution::worktree::git();
    command
        .arg("-C")
        .arg(worktree)
        .args(["diff", "--name-only", &base, "HEAD"])
        .stdin(std::process::Stdio::null());
    match command.output().await {
        Ok(out) if out.status.success() => String::from_utf8_lossy(&out.stdout)
            .lines()
            .map(str::to_owned)
            .collect(),
        _ => Vec::new(),
    }
}

async fn dirty(worktree: &Path) -> bool {
    let mut command = crate::execution::worktree::git();
    command
        .arg("-C")
        .arg(worktree)
        .args(["status", "--porcelain"])
        .stdin(std::process::Stdio::null());
    matches!(command.output().await, Ok(out) if out.status.success() && !out.stdout.is_empty())
}

/// Formats what the merge in `worktree` changed and commits any diff. Fails open: a formatter that
/// cannot run is logged and the gate decides as it always did. A worktree whose HEAD is not a
/// two-parent merge is left alone.
pub(super) async fn format_resolution(worktree: &Path, agent: &str) -> Outcome {
    let files = changed_files(worktree).await;
    let steps = steps_for(
        &files,
        |dir| {
            std::fs::read_to_string(worktree.join(dir).join("Cargo.toml"))
                .ok()
                .and_then(|text| package_name(&text))
        },
        |dir| worktree.join(dir).join("go.mod").is_file(),
    );
    let mut outcome = Outcome::default();
    if steps.is_empty() {
        return outcome;
    }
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
    if dirty(worktree).await {
        match crate::execution::worktree::checkpoint_with_message(worktree, COMMIT_MESSAGE).await {
            Ok(_) => outcome.committed = true,
            Err(error) => tracing::warn!(%error, "resolver: could not commit the formatting"),
        }
    }
    if std::env::var("NUCLEOS_RESOLVER_PRECHECK").is_ok_and(|v| v == "1") {
        outcome.check_errors = precheck(worktree, agent, &steps).await;
    }
    outcome
}

/// The resolver's hook: for a resolution whose gate is red (`failed`/`errored`), formats it once
/// per (request, head) and logs what the optional pre-gate check found.
pub(super) async fn before_gate(
    request_id: i64,
    head: &str,
    worktree: &str,
    gate_status: &Option<String>,
) {
    if !matches!(gate_status.as_deref(), Some("failed" | "errored"))
        || !first_time(&(request_id, head.to_owned()))
    {
        return;
    }
    let agent = format!("resolver-{request_id}");
    let outcome = format_resolution(Path::new(worktree), &agent).await;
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

    #[test]
    fn a_resolution_is_formatted_once_per_head() {
        let key = (900_001, "abc".to_owned());
        assert!(first_time(&key));
        assert!(!first_time(&key));
        assert!(first_time(&(900_001, "def".to_owned())));
    }
}
