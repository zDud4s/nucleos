//! Regenerates a project's derived files in a resolution before its first gate.
//!
//! A merge can leave a file that is computed from others (a checksum manifest, say) without the
//! merged side's entries. The project declares how to rebuild it in `nucleos.derived.yaml`, and the
//! daemon runs that step itself: the agent is not involved, and no side of a conflict is checked out.
//!
//! The declaration is read from the PROJECT ROOT, never from the resolution worktree, so what the
//! agent edited cannot choose what the daemon executes. The result is amended into the merge commit,
//! because `finished_merge_head` and `verify_resolution` require a two-parent tip.
//!
//! Fails open: any error is logged and the gate decides as it always did.

use std::path::Path;
use std::time::Duration;

use serde::Deserialize;

const DECLARATION: &str = "nucleos.derived.yaml";
const STEP_TIMEOUT: Duration = Duration::from_secs(300);

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Declaration {
    #[serde(default)]
    derived_files: Vec<Step>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
struct Step {
    /// Globs of the inputs: the step runs only if the merge changed one.
    paths: Vec<String>,
    /// The files the command rewrites; nothing else is staged.
    outputs: Vec<String>,
    /// Argv, run in the worktree without a shell.
    command: Vec<String>,
}

/// The conflict-marker verdict of `premark::before_gate`; when it lets a resolution run through to
/// its gate, the project's declared steps run in the worktree first.
pub(crate) async fn before_gate(
    pool: &sqlx::SqlitePool,
    run_id: i64,
    worktree: &Path,
    project_root: &str,
) -> Option<crate::gate::GateOutcome> {
    let refused = super::premark::before_gate(pool, run_id, worktree).await;
    if refused.is_none() && super::premark::is_resolution(pool, run_id).await {
        regenerate(worktree, Path::new(project_root)).await;
    }
    refused
}

/// The steps declared at `project_root`; none when the file is missing or malformed.
fn declared(project_root: &Path) -> Vec<Step> {
    let text = match std::fs::read_to_string(project_root.join(DECLARATION)) {
        Ok(text) => text,
        Err(error) => {
            if error.kind() != std::io::ErrorKind::NotFound {
                tracing::warn!(%error, "resolver: could not read {DECLARATION}; skipped");
            }
            return Vec::new();
        }
    };
    match serde_yaml::from_str::<Declaration>(&text) {
        Ok(declaration) => declaration.derived_files,
        Err(error) => {
            tracing::warn!(%error, "resolver: {DECLARATION} is malformed; skipped");
            Vec::new()
        }
    }
}

/// Runs the declared steps whose inputs the merge in `worktree` changed and amends their outputs
/// into the merge commit. A HEAD that is not a two-parent merge is left alone.
async fn regenerate(worktree: &Path, project_root: &Path) {
    let steps = declared(project_root);
    if steps.is_empty() {
        return;
    }
    let Some(base) = super::merge_scope::merge_base_of_parents(worktree).await else {
        return;
    };
    if let Err(error) = apply(worktree, &base, &steps).await {
        tracing::warn!(%error, "resolver: could not regenerate derived files");
    }
}

async fn apply(worktree: &Path, base: &str, steps: &[Step]) -> Result<(), String> {
    let changed = git(
        worktree,
        &["diff", "--name-only", "--no-renames", "-z", base, "HEAD"],
    )
    .await?;
    let due: Vec<&Step> = steps
        .iter()
        .filter(|step| {
            changed.split('\0').any(|file| {
                !file.is_empty()
                    && step
                        .paths
                        .iter()
                        .any(|pattern| crate::unique_keys::path_matches(pattern, file))
            })
        })
        .collect();
    // The amend takes the whole index, so anything already staged would ride into the merge.
    git(worktree, &["diff", "--cached", "--quiet"])
        .await
        .map_err(|error| format!("the index is not clean: {error}"))?;

    let mut outputs: Vec<&str> = Vec::new();
    for step in due {
        match run(worktree, &step.command).await {
            Ok(()) => outputs.extend(step.outputs.iter().map(String::as_str)),
            Err(error) => {
                tracing::warn!(%error, command = ?step.command, "resolver: derived step failed");
            }
        }
    }
    if outputs.is_empty() {
        return Ok(());
    }
    for &output in &outputs {
        // One at a time: a declared output that does not exist must not keep the others out.
        if let Err(error) = git(worktree, &["add", "--", output]).await {
            tracing::warn!(%error, output, "resolver: could not stage a derived file");
        }
    }
    if git(worktree, &["diff", "--cached", "--quiet"])
        .await
        .is_ok()
    {
        return Ok(());
    }
    git(
        worktree,
        &[
            "-c",
            "user.name=nucleos",
            "-c",
            "user.email=nucleos@localhost",
            "commit",
            "--amend",
            "--no-edit",
            "--no-verify",
        ],
    )
    .await
    .map(|_| ())
}

/// The variables that would point git (ours or the step's) away from the worktree.
const GIT_LOCATION_VARS: [&str; 4] = [
    "GIT_DIR",
    "GIT_WORK_TREE",
    "GIT_INDEX_FILE",
    "GIT_COMMON_DIR",
];

/// Stdout of a git call in `dir`; `Err` on a non-zero exit.
async fn git(dir: &Path, args: &[&str]) -> Result<String, String> {
    let mut command = crate::execution::worktree::git();
    command
        .arg("-C")
        .arg(dir)
        .args(args)
        .stdin(std::process::Stdio::null())
        .kill_on_drop(true);
    for var in GIT_LOCATION_VARS {
        command.env_remove(var);
    }
    let output = command
        .output()
        .await
        .map_err(|error| format!("git: {error}"))?;
    if !output.status.success() {
        return Err(format!(
            "git {} exited {}: {}",
            args.join(" "),
            output.status,
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

/// One declared command: argv, no shell, in the worktree.
async fn run(worktree: &Path, argv: &[String]) -> Result<(), String> {
    let Some((program, args)) = argv.split_first() else {
        return Err("empty command".to_owned());
    };
    let mut command = tokio::process::Command::new(program);
    command
        .args(args)
        .current_dir(worktree)
        .stdin(std::process::Stdio::null())
        .kill_on_drop(true);
    for var in GIT_LOCATION_VARS {
        command.env_remove(var);
    }
    let output = tokio::time::timeout(STEP_TIMEOUT, command.output())
        .await
        .map_err(|_| format!("{program} timed out"))?
        .map_err(|error| format!("{program}: {error}"))?;
    if output.status.success() {
        return Ok(());
    }
    Err(format!(
        "{program} exited {}: {}{}",
        output.status,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Lists every migration the manifest lacks, and leaves `ran` behind to show it was run.
    const FIXTURE: &str = r#"
import pathlib
manifest = pathlib.Path("manifest.txt")
listed = manifest.read_text().split()
for path in sorted(pathlib.Path("migrations").glob("*.sql")):
    if path.name not in listed:
        listed.append(path.name)
manifest.write_bytes("".join(name + "\n" for name in listed).encode())
pathlib.Path("ran").write_text("yes")
"#;

    const DECLARED: &str = r#"
derived_files:
  - paths: ["migrations/*.sql"]
    outputs: ["manifest.txt"]
    command: ["python", "derive.py"]
"#;

    async fn ok(dir: &Path, args: &[&str]) -> String {
        let mut full = vec![
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@localhost",
            "-c",
            "core.autocrlf=false",
        ];
        full.extend_from_slice(args);
        git(dir, &full).await.expect("git")
    }

    async fn commit(dir: &Path, file: &str, text: &str) {
        let path = dir.join(file);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
        ok(dir, &["add", "--", file]).await;
        ok(dir, &["commit", "-q", "-m", file]).await;
    }

    /// A repository whose HEAD merges `side_file` into a main that gained its own commit.
    async fn merged(side_file: &str) -> tempfile::TempDir {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path();
        ok(path, &["init", "-q", "-b", "main"]).await;
        ok(path, &["config", "core.autocrlf", "false"]).await;
        std::fs::write(path.join(".gitignore"), "ran\n").unwrap();
        ok(path, &["add", ".gitignore"]).await;
        commit(path, "derive.py", FIXTURE).await;
        commit(path, "manifest.txt", "").await;
        ok(path, &["checkout", "-q", "-b", "side"]).await;
        commit(path, side_file, "side").await;
        ok(path, &["checkout", "-q", "main"]).await;
        commit(path, "other.txt", "main").await;
        ok(path, &["merge", "-q", "--no-ff", "-m", "merge", "side"]).await;
        dir
    }

    fn root_declaring(text: &str) -> tempfile::TempDir {
        let root = tempfile::tempdir().expect("tempdir");
        std::fs::write(root.path().join(DECLARATION), text).unwrap();
        root
    }

    #[test]
    fn the_declared_step_is_read_from_the_project_root() {
        let root = root_declaring(DECLARED);
        let steps = declared(root.path());
        assert_eq!(steps.len(), 1);
        assert_eq!(steps[0].command, ["python", "derive.py"]);

        let empty = tempfile::tempdir().expect("tempdir");
        assert!(declared(empty.path()).is_empty());
        assert!(declared(root_declaring("derived_files: 3").path()).is_empty());
    }

    #[tokio::test]
    async fn a_merged_migration_is_recorded_in_the_merge_commit() {
        let dir = merged("migrations/0002.sql").await;
        let path = dir.path();
        let parents = ok(path, &["rev-parse", "HEAD^1", "HEAD^2"]).await;

        regenerate(path, root_declaring(DECLARED).path()).await;

        let manifest = ok(path, &["show", "HEAD:manifest.txt"]).await;
        assert_eq!(manifest.trim(), "0002.sql");
        assert_eq!(ok(path, &["rev-parse", "HEAD^1", "HEAD^2"]).await, parents);
        assert_eq!(ok(path, &["status", "--porcelain"]).await, "");
    }

    #[tokio::test]
    async fn a_merge_that_changed_no_declared_input_runs_nothing() {
        let dir = merged("notes.txt").await;
        let path = dir.path();
        let head = ok(path, &["rev-parse", "HEAD"]).await;

        regenerate(path, root_declaring(DECLARED).path()).await;

        assert!(!path.join("ran").exists());
        assert_eq!(ok(path, &["rev-parse", "HEAD"]).await, head);
    }

    #[test]
    fn this_repository_declares_the_migration_manifest() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .expect("the repository root");
        let steps = declared(root);
        assert_eq!(steps.len(), 1);
        assert_eq!(steps[0].paths, ["core/migrations/*.sql"]);
        assert_eq!(steps[0].outputs, ["scripts/migration_checksums.txt"]);
        assert_eq!(
            steps[0].command,
            [
                "python",
                "scripts/check_invariants.py",
                "--record-migrations"
            ]
        );
    }
}
