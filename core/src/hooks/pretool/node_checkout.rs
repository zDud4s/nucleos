//! Keeps a node run inside its own worktree (ticket #44): the checkout guard of the PreToolUse
//! decision, with the lexical path helpers it needs.

use std::path::Path;

use super::run_cache;
use super::*;

/// The git subcommands that change the index, the history or the working tree of a checkout.
const CHECKOUT_MUTATORS: [&str; 10] = [
    "commit",
    "add",
    "checkout",
    "reset",
    "stash",
    "merge",
    "rebase",
    "cherry-pick",
    "switch",
    "revert",
];

/// `path` (joined onto `base` when relative) as one lexical, slash-separated, `..`-resolved
/// string without its leading `/`; `None` when a `..` climbs above the first segment.
fn lexical_absolute(path: &str, base: &Path) -> Option<String> {
    let strip = |text: String| match text.strip_prefix("//?/") {
        Some(rest) if cfg!(windows) => rest.to_owned(),
        _ => text,
    };
    let path = strip(path.replace('\\', "/"));
    let full = if crate::governance::classifier::is_absolute_path(&path) {
        path
    } else {
        let base = strip(base.to_string_lossy().replace('\\', "/"));
        format!("{}/{path}", base.trim_end_matches('/'))
    };
    let mut parts: Vec<&str> = Vec::new();
    for part in full.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                parts.pop()?;
            }
            _ => parts.push(part),
        }
    }
    (!parts.is_empty()).then(|| parts.join("/"))
}

/// Whether `path` is `root` or lies under it (both from `lexical_absolute`).
fn lexically_within(root: &str, path: &str) -> bool {
    let fold = |text: &str| {
        if cfg!(windows) {
            text.to_ascii_lowercase()
        } else {
            text.to_owned()
        }
    };
    let (root, path) = (fold(root), fold(path));
    path == root || path.starts_with(&format!("{root}/"))
}

/// The checkout a run works in: the nearest ancestor of `cwd` holding a `.git`, else `cwd`.
fn worktree_root(cwd: &Path) -> std::path::PathBuf {
    cwd.ancestors()
        .find(|dir| dir.join(".git").exists())
        .unwrap_or(cwd)
        .to_path_buf()
}

/// Whether the HEAD of the checkout at `root` is a symbolic ref to an integration branch. `.git`
/// is a file in a linked worktree (`gitdir: <path>`) and a directory in a main checkout.
/// Fail-open: anything unreadable is `false`.
fn head_is_integration_branch(root: &Path) -> bool {
    let dot_git = root.join(".git");
    let git_dir = if dot_git.is_file() {
        let Ok(text) = std::fs::read_to_string(&dot_git) else {
            return false;
        };
        let Some(dir) = text.trim().strip_prefix("gitdir:") else {
            return false;
        };
        root.join(dir.trim())
    } else {
        dot_git
    };
    let Ok(head) = std::fs::read_to_string(git_dir.join("HEAD")) else {
        return false;
    };
    head.trim()
        .strip_prefix("ref: refs/heads/")
        .is_some_and(|branch| matches!(branch, "master" | "main"))
}

fn node_checkout_deny(what: &str) -> Json<Decision> {
    Json(Decision {
        decision: "deny".to_owned(),
        reason: format!(
            "a node run works only inside its own worktree: {what}. Never touch the main \
             checkout or the integration branch; the orchestrator lands your work. If you \
             truly need it, close the node as blocked and give the reason."
        ),
    })
}

/// Keeps a node run inside its own worktree (ticket #44): a Write/Edit/NotebookEdit outside it, and
/// a mutating `git` aimed outside it (`-C`, `--git-dir`, `--work-tree`, `cd`) or run where HEAD is
/// the integration branch, are refused before the classifier. The project's state directory (the
/// node's handoff report, declared docs) stays writable. `None` for a run with
/// no node, one not in flight (no `cwd`), and anything that stays inside: fail-open.
pub(super) async fn node_checkout_decision(
    state: &AppState,
    payload: &PreToolUsePayload,
    run_id: i64,
    cwd: Option<&Path>,
) -> Option<Json<Decision>> {
    let tool = payload.tool_name.as_str();
    let is_write = crate::governance::classifier::WRITE_TOOLS.contains(&tool)
        || matches!(tool, "MultiEdit" | "NotebookEdit");
    let is_shell = matches!(tool, "Bash" | "PowerShell");
    if !is_write && !is_shell {
        return None;
    }
    let cwd = cwd?;
    let facts = run_cache::run_facts(state, run_id, true).await.ok()??;
    let node = facts.node.as_ref()?;
    let root = worktree_root(cwd);
    let root_text = lexical_absolute(&root.to_string_lossy(), Path::new("/"))?;

    if is_write {
        let mut allowed_dirs: Vec<std::path::PathBuf> = Vec::new();
        if let Some(machine) = state.machine_config_root.as_deref() {
            allowed_dirs.push(machine.to_path_buf());
            allowed_dirs.extend(
                node.project_id
                    .as_deref()
                    .and_then(|project| crate::project::state::dir(machine, project)),
            );
        }
        allowed_dirs.extend(
            crate::agents::prefix::project_root_from(cwd)
                .and_then(|project| crate::agents::prefix::state_dir_for(&project)),
        );
        let allowed_dirs: Vec<String> = allowed_dirs
            .iter()
            .filter_map(|dir| lexical_absolute(&dir.to_string_lossy(), Path::new("/")))
            .collect();
        let outside = ["file_path", "notebook_path"]
            .iter()
            .filter_map(|key| payload.tool_input.get(*key).and_then(Value::as_str))
            .any(|path| match lexical_absolute(path, &root) {
                None => true,
                Some(path) => {
                    !lexically_within(&root_text, &path)
                        && !allowed_dirs.iter().any(|dir| lexically_within(dir, &path))
                }
            });
        return outside.then(|| node_checkout_deny("this path lies outside it"));
    }

    let command = payload.tool_input.get("command").and_then(Value::as_str)?;
    for segment in crate::execution::vcs::directed_segments(command) {
        let mut words = crate::governance::classifier::shell_words(&segment.command).into_iter();
        let is_git = words.next().is_some_and(|word| {
            word.rsplit(['/', '\\'])
                .next()
                .is_some_and(|name| name.eq_ignore_ascii_case("git"))
        });
        if !is_git {
            continue;
        }
        let mut targets: Vec<String> = Vec::new();
        let mut subcommand: Option<String> = None;
        while let Some(word) = words.next() {
            if matches!(word.as_str(), "-C" | "--git-dir" | "--work-tree") {
                targets.extend(words.next());
            } else if let Some(value) = word
                .strip_prefix("--git-dir=")
                .or_else(|| word.strip_prefix("--work-tree="))
            {
                targets.push(value.to_owned());
            } else if matches!(word.as_str(), "-c" | "--namespace") {
                words.next();
            } else if !word.starts_with('-') {
                subcommand = Some(word.to_ascii_lowercase());
                break;
            }
        }
        let Some(subcommand) = subcommand.filter(|name| CHECKOUT_MUTATORS.contains(&name.as_str()))
        else {
            continue;
        };
        let base = match &segment.dir {
            crate::execution::vcs::SegmentDir::Session => cwd.to_path_buf(),
            crate::execution::vcs::SegmentDir::Steps(steps) => {
                crate::execution::vcs::resolve_segment_dir(cwd, steps)
            }
            crate::execution::vcs::SegmentDir::Unfollowable(_) => {
                return Some(node_checkout_deny(
                    "this git command runs in a directory that cannot be followed",
                ));
            }
        };
        let aimed_outside = std::iter::once(base.to_string_lossy().into_owned())
            .chain(targets)
            .any(|dir| {
                lexical_absolute(&dir, &base).is_none_or(|dir| !lexically_within(&root_text, &dir))
            });
        if aimed_outside {
            return Some(node_checkout_deny(
                "this git command is aimed at a directory outside it",
            ));
        }
        if !matches!(subcommand.as_str(), "checkout" | "switch")
            && head_is_integration_branch(&root)
        {
            return Some(node_checkout_deny(
                "its HEAD is the integration branch, so this git command would change it",
            ));
        }
    }
    None
}
