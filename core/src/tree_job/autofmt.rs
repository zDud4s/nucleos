//! The daemon formats a branch itself: a rustfmt-only gate failure is deterministic and fixable, so
//! a tree never stops (or spends a leaf fix) on it.
//!
//! Three entries in `driver.rs` use this module: `red` (the findings name only formatter steps),
//! `at_work` after a leaf ended `done` (Rust paths the branch owns, before the gate) and `at_work`
//! for a leaf that ended `blocked` asking only that the controller run the formatter. The formatter
//! is chosen by the step label the gate already prints (`core: fmt`, `shell/src-tauri: fmt`,
//! `sidecars/x: gofmt`). `cargo fmt` and `gofmt -w` compile nothing and take no target dir, so no
//! broker slot is needed. Runs are counted on the branch (`extra["autofmt_runs"]`, cap
//! [`AUTOFMT_CAP`]) so a formatter that never settles falls back to the leaf hint. The formatting is
//! amended into the node's own HEAD commit; only when that is not safe is it a
//! `nucleos: autoformat` commit of its own.

use std::path::Path;
use std::time::Duration;

use serde_json::Value;

use super::driver::git;
use super::model::Branch;
use super::path_fence::outside_files;
use crate::execution::worktree::CheckpointContext;

/// Daemon-side formatter runs allowed per branch; past it the leaf is asked.
pub(super) const AUTOFMT_CAP: i64 = 3;
const RUNS_KEY: &str = "autofmt_runs";
const FMT_TIMEOUT: Duration = Duration::from_secs(300);
const COMMIT_MESSAGE: &str = "nucleos: autoformat";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Tool {
    CargoFmt,
    GoFmt,
}

/// One formatter run: the tool and the directory (relative to the worktree, `""` = its root).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Step {
    pub dir: String,
    pub tool: Tool,
}

/// The step labels a gate output names as failed: `FAIL <label>` lines and the two-space list
/// under `gates FAILED:`.
fn failed_labels(findings: &str) -> Vec<String> {
    let mut labels = Vec::new();
    let mut listing = false;
    for line in findings.lines() {
        let trimmed = line.trim();
        if let Some(label) = trimmed.strip_prefix("FAIL ") {
            labels.push(label.trim().to_owned());
        } else if trimmed == "gates FAILED:" {
            listing = true;
        } else if listing && line.starts_with("  ") && !line.starts_with("   ") {
            labels.push(trimmed.to_owned());
        } else if !line.starts_with(' ') {
            listing = false;
        }
    }
    labels.sort();
    labels.dedup();
    labels
}

fn tool_of(label: &str) -> Option<(&str, Tool)> {
    if let Some(prefix) = label.strip_suffix(": gofmt") {
        return Some((prefix, Tool::GoFmt));
    }
    label
        .strip_suffix(": fmt")
        .map(|prefix| (prefix, Tool::CargoFmt))
}

/// True when the findings fail on formatter steps only: at least one, and nothing else (no other
/// failed step, compiler error, panic or failed test).
pub(super) fn fmt_only(findings: &str) -> bool {
    let labels = failed_labels(findings);
    if labels.is_empty() || labels.iter().any(|label| tool_of(label).is_none()) {
        return false;
    }
    !findings.lines().map(str::trim).any(|line| {
        line.starts_with("error")
            || line.starts_with("thread '")
            || line.contains("panicked at")
            || (line.starts_with("test ") && line.ends_with("FAILED"))
    })
}

/// The formatter steps the findings call for. A label's prefix is a directory when `dir_exists`
/// says so, else the gate group (`core`), which runs from the worktree root.
pub(super) fn steps_from_findings(findings: &str, dir_exists: impl Fn(&str) -> bool) -> Vec<Step> {
    let mut steps: Vec<Step> = Vec::new();
    for label in failed_labels(findings) {
        let Some((prefix, tool)) = tool_of(&label) else {
            continue;
        };
        let dir = if dir_exists(prefix) { prefix } else { "" };
        let step = Step {
            dir: dir.to_owned(),
            tool,
        };
        if !steps.contains(&step) {
            steps.push(step);
        }
    }
    steps
}

/// The `cargo fmt` steps for the Rust files a branch owns: one per nearest directory holding a
/// `Cargo.toml` (`has_manifest`), looked up from each owned path up to the worktree root.
pub(super) fn steps_for_paths(paths: &[String], has_manifest: impl Fn(&str) -> bool) -> Vec<Step> {
    let mut steps: Vec<Step> = Vec::new();
    for path in paths {
        let path = path.trim().trim_end_matches("**").trim_end_matches('*');
        let path = path.trim_matches('/');
        let is_rust = path.ends_with(".rs") || path.ends_with("Cargo.toml");
        let mut dir = path;
        let mut found = None;
        loop {
            if has_manifest(dir) {
                found = Some(dir);
                break;
            }
            match dir.rfind('/') {
                Some(cut) => dir = &dir[..cut],
                None if dir.is_empty() => break,
                None => dir = "",
            }
        }
        let Some(dir) = found else { continue };
        // A file other than Rust source or a manifest is not the formatter's business; a
        // directory (an owned `core/**`) may hold Rust, so it still counts.
        let leaf = path.rsplit('/').next().unwrap_or(path);
        if !is_rust && leaf.contains('.') {
            continue;
        }
        let step = Step {
            dir: dir.to_owned(),
            tool: Tool::CargoFmt,
        };
        if !steps.contains(&step) {
            steps.push(step);
        }
    }
    steps
}

fn section<'a>(text: &'a str, title: &str) -> &'a str {
    let marker = format!("## {title}");
    let Some(start) = text.find(&marker) else {
        return "";
    };
    let rest = &text[start + marker.len()..];
    rest.find("\n## ").map_or(rest, |end| &rest[..end]).trim()
}

fn names_formatter(text: &str) -> bool {
    let text = text.to_lowercase();
    ["cargo fmt", "rustfmt", "gofmt", "formatter"]
        .iter()
        .any(|word| text.contains(word))
}

/// True when a `blocked` handoff asks for nothing but a formatter run: its blocked reason names a
/// formatter and every command it leaves to the root is a formatting one.
pub(super) fn blocked_asks_only_formatter(handoff: &str) -> bool {
    if !names_formatter(section(handoff, "Blocked reason")) {
        return false;
    }
    section(handoff, "Commands for the root")
        .lines()
        .map(|line| {
            line.trim()
                .trim_start_matches(['-', '*', ' '])
                .to_lowercase()
        })
        .filter(|line| !line.is_empty() && line != "none")
        .all(|line| line.contains("fmt") || line.contains("format"))
}

/// Formatter runs already spent on the branch.
pub(super) fn runs(branch: &Branch) -> i64 {
    branch
        .extra
        .get(RUNS_KEY)
        .and_then(Value::as_i64)
        .unwrap_or(0)
}

pub(super) fn allowed(branch: &Branch) -> bool {
    runs(branch) < AUTOFMT_CAP
}

pub(super) fn count_run(branch: &mut Branch) {
    branch
        .extra
        .insert(RUNS_KEY.to_owned(), Value::from(runs(branch) + 1));
}

async fn run_step(worktree: &Path, step: &Step) -> Result<(), String> {
    let (program, args): (&str, &[&str]) = match step.tool {
        Tool::CargoFmt => ("cargo", &["fmt", "--all"]),
        Tool::GoFmt => ("gofmt", &["-w", "."]),
    };
    let mut command = tokio::process::Command::new(program);
    command
        .args(args)
        .current_dir(worktree.join(&step.dir))
        .stdin(std::process::Stdio::null())
        .kill_on_drop(true);
    let output = tokio::time::timeout(FMT_TIMEOUT, command.output())
        .await
        .map_err(|_| format!("{program} timed out"))?
        .map_err(|error| format!("{program}: {error}"))?;
    if output.status.success() {
        Ok(())
    } else {
        Err(format!(
            "{program} failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        ))
    }
}

async fn dirty(worktree: &Path) -> Result<bool, String> {
    let output = tokio::process::Command::new("git")
        .args(["-c", "core.fsmonitor="])
        .arg("-C")
        .arg(worktree)
        .args(["status", "--porcelain"])
        .stdin(std::process::Stdio::null())
        .kill_on_drop(true)
        .output()
        .await
        .map_err(|error| format!("git status: {error}"))?;
    Ok(!output.stdout.is_empty())
}

/// PURE: the formatter-touched files the branch never changed itself. A whole-tree formatter also
/// rewraps files with pre-existing drift, and the merge path-fence then refuses the branch for
/// touching files outside its declared paths. A file is listed only when it is not in the branch's
/// committed diff (`own`), was clean before the formatter ran (`dirty_before`; a dirty or untracked
/// file is the node's work and must not be destroyed) and lies outside the declared `paths`: drift
/// inside the owned paths is committed, because the gate's whole-workspace fmt check stays red on it.
/// Paths are compared with `/` separators. Empty `paths` restrict nothing, so nothing is listed.
fn files_to_revert(
    fmt_touched: &[String],
    own: &[String],
    dirty_before: &[String],
    paths: &[String],
) -> Vec<String> {
    let norm = |path: &str| path.trim().replace('\\', "/");
    let keep: std::collections::HashSet<String> = own
        .iter()
        .chain(dirty_before)
        .map(|path| norm(path))
        .collect();
    let candidates: Vec<String> = fmt_touched
        .iter()
        .map(|path| norm(path))
        .filter(|path| !path.is_empty() && !keep.contains(path))
        .collect();
    outside_files(paths, &candidates)
}

fn name_lines(text: &str) -> Vec<String> {
    text.lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(str::to_owned)
        .collect()
}

/// Every file that is modified (staged or not) or untracked right now: the node's own work, which
/// the formatter revert must never touch. `None` when git cannot answer.
async fn dirty_snapshot(worktree: &Path) -> Option<Vec<String>> {
    let root = worktree.to_string_lossy().into_owned();
    let tracked = git(
        &root,
        &["-c", "core.quotepath=off", "diff", "--name-only", "HEAD"],
    )
    .await
    .ok()?;
    let untracked = git(
        &root,
        &[
            "-c",
            "core.quotepath=off",
            "ls-files",
            "--others",
            "--exclude-standard",
        ],
    )
    .await
    .ok()?;
    let mut files = name_lines(&tracked);
    files.extend(name_lines(&untracked));
    Some(files)
}

/// Restores every file the formatter rewrote that was clean before it ran and that the branch's
/// own diff (against its merge base with the default branch) does not contain. When HEAD is the
/// merge base there is no branch work to tell the formatter's drift from, so nothing is reverted.
/// Any git failure commits the whole formatter diff and is logged.
async fn revert_foreign_rewrites(
    worktree: &Path,
    dirty_before: Option<&[String]>,
    paths: &[String],
) {
    let Some(dirty_before) = dirty_before else {
        return;
    };
    if paths.is_empty() {
        return;
    }
    let root = worktree.to_string_lossy().into_owned();
    let result: Result<(), String> = async {
        let mut base = None;
        for name in ["master", "main"] {
            if let Ok(found) = git(&root, &["merge-base", "HEAD", name]).await
                && !found.is_empty()
            {
                base = Some(found);
                break;
            }
        }
        let base = base.ok_or_else(|| "no merge base with master or main".to_owned())?;
        if git(&root, &["rev-parse", "HEAD"]).await? == base {
            return Ok(());
        }
        let own = git(
            &root,
            &[
                "-c",
                "core.quotepath=off",
                "diff",
                "--name-only",
                &format!("{base}...HEAD"),
            ],
        )
        .await?;
        let touched = git(&root, &["-c", "core.quotepath=off", "diff", "--name-only"]).await?;
        let foreign = files_to_revert(
            &name_lines(&touched),
            &name_lines(&own),
            dirty_before,
            paths,
        );
        for file in &foreign {
            git(&root, &["checkout", "--", file]).await?;
        }
        Ok(())
    }
    .await;
    if let Err(error) = result {
        tracing::warn!(%error, worktree = %worktree.display(), "autofmt: could not restrict the formatter to the branch's own files");
    }
}

/// `format_scoped` with no declared paths: nothing is reverted. Test-only entry point.
#[cfg(test)]
pub(super) async fn format_worktree(
    worktree: &Path,
    steps: &[Step],
    ctx: &CheckpointContext,
) -> Result<bool, String> {
    format_scoped(worktree, steps, ctx, &[]).await
}

/// Whether HEAD may be rewritten: a checked-out branch other than master/main, a HEAD with exactly
/// one parent, and no other branch, remote ref or tag holding it (so it was not inherited from the
/// branch the node was cut from, and nothing was cut from it). Any git failure answers no.
async fn head_is_own(root: &str) -> bool {
    let Ok(current) = git(root, &["symbolic-ref", "-q", "HEAD"]).await else {
        return false;
    };
    if matches!(current.as_str(), "refs/heads/master" | "refs/heads/main") {
        return false;
    }
    let single_parent = git(root, &["rev-list", "--parents", "-n", "1", "HEAD"])
        .await
        .is_ok_and(|line| line.split_whitespace().count() == 2);
    single_parent
        && git(
            root,
            &[
                "for-each-ref",
                "--contains",
                "HEAD",
                "--format=%(refname)",
                "refs/heads",
                "refs/remotes",
                "refs/tags",
            ],
        )
        .await
        .is_ok_and(|holders| holders == current)
}

/// Amends the formatter's changes into HEAD, keeping its message and author. False when HEAD is not
/// the node's own, a file is gone (the checkpoint path guards deletions) or git refuses, as it does
/// for an amend that would leave the commit empty: the caller then commits separately.
/// The caller has already checkpointed, which refuses a path that is not a worktree root.
async fn fold_into_head(worktree: &Path) -> bool {
    let root = worktree.to_string_lossy().into_owned();
    if !head_is_own(&root).await {
        return false;
    }
    let deleted = git(&root, &["diff", "--name-only", "--diff-filter=D", "HEAD"]).await;
    if !deleted.is_ok_and(|files| files.is_empty()) {
        return false;
    }
    let amend: &[&str] = &[
        "-c",
        "user.name=nucleos",
        "-c",
        "user.email=nucleos@localhost",
        "commit",
        "--amend",
        "--no-edit",
        "--no-verify",
    ];
    for args in [&["add", "-A"][..], amend] {
        let done = crate::execution::worktree::git()
            .arg("-C")
            .arg(worktree)
            .args(args)
            .stdin(std::process::Stdio::null())
            .kill_on_drop(true)
            .output()
            .await;
        if !done.is_ok_and(|output| output.status.success()) {
            return false;
        }
    }
    true
}

/// Formats the worktree with `steps` and commits what changed. Answers whether anything changed.
/// Work the node left uncommitted is checkpointed first. The formatter's diff is folded into HEAD
/// when that commit is the node's own (see `head_is_own`), else it is a commit of its own. Either
/// way HEAD gets a new sha.
/// `paths` are the branch's declared paths: formatter rewrites outside them are reverted (see
/// `files_to_revert`); empty `paths` revert nothing.
pub(super) async fn format_scoped(
    worktree: &Path,
    steps: &[Step],
    ctx: &CheckpointContext,
    paths: &[String],
) -> Result<bool, String> {
    // Taken before the checkpoint and the formatter: whatever is dirty now is the node's own work.
    let dirty_before = dirty_snapshot(worktree).await;
    crate::execution::worktree::checkpoint_for(worktree, ctx)
        .await
        .map_err(|error| error.to_string())?;
    for step in steps {
        run_step(worktree, step).await?;
    }
    revert_foreign_rewrites(worktree, dirty_before.as_deref(), paths).await;
    if !dirty(worktree).await? {
        return Ok(false);
    }
    if !fold_into_head(worktree).await {
        crate::execution::worktree::checkpoint_with_message(worktree, COMMIT_MESSAGE)
            .await
            .map_err(|error| error.to_string())?;
    }
    Ok(true)
}

/// The `dir_exists`/`has_manifest` probes over a real worktree.
pub(super) fn dir_probe(worktree: &Path) -> impl Fn(&str) -> bool + '_ {
    move |dir| !dir.is_empty() && worktree.join(dir).is_dir()
}

pub(super) fn manifest_probe(worktree: &Path) -> impl Fn(&str) -> bool + '_ {
    move |dir| worktree.join(dir).join("Cargo.toml").is_file()
}

/// Formats a branch for the formatter steps a red gate named. True when that produced a new commit
/// (so a re-gate sees a new HEAD); false when nothing changed, the budget is spent or it failed:
/// the caller then falls back to asking the leaf.
pub(super) async fn heal_red(branch: &Branch, findings: &str, ctx: &CheckpointContext) -> bool {
    if !fmt_only(findings) || !allowed(branch) {
        return false;
    }
    let Some(worktree) = branch.worktree.as_deref().map(Path::new) else {
        return false;
    };
    let steps = steps_from_findings(findings, dir_probe(worktree));
    match format_scoped(worktree, &steps, ctx, &branch.paths).await {
        Ok(changed) => changed,
        Err(error) => {
            tracing::warn!(%error, worktree = %worktree.display(), "heal_red: formatter failed");
            false
        }
    }
}

/// Formats the Rust paths a branch owns before its gate. `Ok(true)` when a commit was made,
/// `Ok(false)` when nothing ran (no worktree, not allowed, no steps) or nothing changed, `Err`
/// when the formatter failed (also logged).
pub(super) async fn format_owned(branch: &Branch, ctx: &CheckpointContext) -> Result<bool, String> {
    let Some(worktree) = branch.worktree.as_deref().map(Path::new) else {
        return Ok(false);
    };
    if !allowed(branch) {
        return Ok(false);
    }
    let steps = steps_for_paths(&branch.paths, manifest_probe(worktree));
    if steps.is_empty() {
        return Ok(false);
    }
    let result = format_scoped(worktree, &steps, ctx, &branch.paths).await;
    if let Err(error) = &result {
        tracing::warn!(%error, worktree = %worktree.display(), "format_owned: formatter failed");
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    const FMT_RED: &str = "gates FAILED:\n  core: fmt\n      Diff in x.rs:1";

    fn v(items: &[&str]) -> Vec<String> {
        items.iter().map(|item| (*item).to_owned()).collect()
    }

    fn core_paths() -> Vec<String> {
        v(&["core/src/a.rs", "core/src/b.rs"])
    }

    #[test]
    fn revert_keeps_a_file_the_branch_changed() {
        assert!(
            files_to_revert(
                &v(&["core/src/a.rs"]),
                &v(&["core/src/a.rs"]),
                &[],
                &core_paths()
            )
            .is_empty()
        );
    }

    #[test]
    fn revert_never_lists_a_file_that_was_dirty_before_the_formatter() {
        assert_eq!(
            files_to_revert(
                &v(&["core/src/a.rs", "other/b.rs"]),
                &[],
                &v(&[r"core\src\a.rs"]),
                &core_paths()
            ),
            v(&["other/b.rs"])
        );
        assert!(
            files_to_revert(&v(&["other/b.rs"]), &[], &v(&["other/b.rs"]), &core_paths())
                .is_empty()
        );
    }

    #[test]
    fn revert_lists_a_clean_file_outside_the_paths_the_branch_never_touched() {
        assert_eq!(
            files_to_revert(
                &v(&["core/src/a.rs", "core/src/hooks.rs"]),
                &v(&["core/src/a.rs"]),
                &[],
                &core_paths()
            ),
            v(&["core/src/hooks.rs"])
        );
    }

    #[test]
    fn revert_keeps_a_clean_file_inside_the_paths_the_branch_never_touched() {
        assert!(
            files_to_revert(
                &v(&["core/src/b.rs"]),
                &v(&["core/src/a.rs"]),
                &[],
                &core_paths()
            )
            .is_empty()
        );
    }

    #[test]
    fn revert_with_unknown_paths_lists_nothing() {
        assert!(files_to_revert(&v(&["a.rs", "b.rs"]), &[], &[], &[]).is_empty());
    }

    #[test]
    fn revert_compares_paths_with_forward_slashes() {
        assert!(
            files_to_revert(
                &v(&[r"core\src\a.rs"]),
                &v(&["core/src/a.rs"]),
                &[],
                &core_paths()
            )
            .is_empty()
        );
        assert_eq!(
            files_to_revert(
                &v(&[r"other\src\b.rs"]),
                &v(&["core/src/a.rs"]),
                &[],
                &core_paths()
            ),
            v(&["other/src/b.rs"])
        );
    }

    #[test]
    fn a_rustfmt_only_red_is_fmt_only() {
        assert!(fmt_only(FMT_RED));
        assert!(fmt_only("FAIL core: fmt\ngates FAILED:\n  core: fmt"));
    }

    #[test]
    fn a_red_with_another_failure_is_not_fmt_only() {
        assert!(!fmt_only(
            "FAIL core: clippy\ngates FAILED:\n  core: clippy"
        ));
        assert!(!fmt_only(
            "FAIL core: fmt\nFAIL core: test\ngates FAILED:\n  core: fmt\n  core: test"
        ));
        assert!(!fmt_only(
            "gates FAILED:\n  core: fmt\nerror[E0432]: unresolved import"
        ));
        assert!(!fmt_only("note: run fmt later"));
    }

    #[test]
    fn steps_follow_the_label_prefix() {
        let findings = "gates FAILED:\n  core: fmt\n  shell/src-tauri: fmt\n  sidecars/x: gofmt";
        let exists = |dir: &str| dir == "shell/src-tauri" || dir == "sidecars/x";
        let steps = steps_from_findings(findings, exists);
        assert_eq!(
            steps,
            vec![
                Step {
                    dir: String::new(),
                    tool: Tool::CargoFmt
                },
                Step {
                    dir: "shell/src-tauri".into(),
                    tool: Tool::CargoFmt
                },
                Step {
                    dir: "sidecars/x".into(),
                    tool: Tool::GoFmt
                },
            ]
        );
    }

    #[test]
    fn rust_paths_give_one_cargo_fmt_per_nearest_manifest() {
        let manifest = |dir: &str| matches!(dir, "" | "shell/src-tauri");
        let paths = vec![
            "core/src/tree_job/x.rs".to_owned(),
            "core/src/y.rs".to_owned(),
            "shell/src-tauri/src/main.rs".to_owned(),
        ];
        let steps = steps_for_paths(&paths, manifest);
        assert_eq!(steps.len(), 2, "{steps:?}");
        assert_eq!(steps[0].dir, "");
        assert_eq!(steps[1].dir, "shell/src-tauri");
    }

    #[test]
    fn non_rust_paths_give_no_step() {
        let manifest = |dir: &str| dir.is_empty();
        assert!(steps_for_paths(&["docs/a.md".to_owned()], manifest).is_empty());
        assert!(steps_for_paths(&["shell/src/app.ts".to_owned()], manifest).is_empty());
    }

    #[test]
    fn a_blocked_handoff_asking_only_for_the_formatter_is_recognised() {
        let handoff = "## Blocked reason\nI may not run cargo; the controller must run `cargo fmt -p nucleos-core`.\n\n## Commands for the root\n- cargo fmt -p nucleos-core\n\n## Open items\nnone";
        assert!(blocked_asks_only_formatter(handoff));
    }

    #[test]
    fn a_blocked_handoff_with_other_asks_is_not_a_formatter_ask() {
        let other = "## Blocked reason\nThe contract is missing a decision.\n\n## Commands for the root\n- none";
        assert!(!blocked_asks_only_formatter(other));
        let mixed = "## Blocked reason\nNeeds cargo fmt and a test run.\n\n## Commands for the root\n- cargo fmt -p nucleos-core\n- cargo test -p nucleos-core x";
        assert!(!blocked_asks_only_formatter(mixed));
    }

    #[test]
    fn the_run_cap_bounds_the_daemon_formatter() {
        let mut branch = Branch::new("b", &[], "code", None);
        assert!(allowed(&branch));
        for _ in 0..AUTOFMT_CAP {
            count_run(&mut branch);
        }
        assert!(!allowed(&branch));
    }
}
