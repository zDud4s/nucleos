//! The push/merge/deploy approval helpers: which piece of a line hits one.

use super::*;

/// The segment of a line that matched an approval pattern, falling back to the whole text.
pub(super) fn approval_segment(
    texts: &[&str],
    shell: crate::command_reader::Shell,
    cwd: Option<&Path>,
) -> String {
    for text in texts {
        let hits = |piece: &str| {
            let normalized = normalize_command(&strip_fd_duplications(piece));
            (matches_any_phrase(&normalized, APPROVAL_COMMAND_PATTERNS)
                || names_approval_command_word(&normalized))
                && !(cwd.is_some() && leaf_allows::is_plain_git_merge(&normalized))
        };
        if let Some(piece) = crate::command_reader::segments(text, shell)
            .iter()
            .find(|piece| hits(piece))
        {
            return piece.trim().to_owned();
        }
    }
    texts.first().map_or_else(String::new, |t| (*t).to_owned())
}

/// Whether one command text needs the push/merge/deploy approval. Whole-text pattern hits and
/// approval command words count as before, with ONE exemption: when every piece that hits is a
/// plain `git merge` and the run has a workspace, the merge lands in the run's own worktree and is
/// not the approval's business (`git push`, `gh pr merge`, publishes and tags keep it). Without a
/// workspace nothing is exempt.
pub(super) fn text_needs_approval(
    text: &str,
    shell: crate::command_reader::Shell,
    cwd: Option<&Path>,
) -> bool {
    let hit = matches_any_phrase(&normalize_command(text), APPROVAL_COMMAND_PATTERNS)
        || runs_an_approval_command_word(text, shell);
    if !hit {
        return false;
    }
    if cwd.is_none() {
        return true;
    }
    let pieces = crate::command_reader::segments(text, shell);
    let hitting: Vec<String> = pieces
        .iter()
        .map(|piece| normalize_command(&strip_fd_duplications(piece)))
        .filter(|normalized| {
            matches_any_phrase(normalized, APPROVAL_COMMAND_PATTERNS)
                || names_approval_command_word(normalized)
        })
        .collect();
    hitting.is_empty()
        || !hitting
            .iter()
            .all(|normalized| leaf_allows::is_plain_git_merge(normalized))
}

/// PURE: whether `text`, or any simple command inside it, has an approval command word (`deploy`,
/// `git tag`) as its COMMAND WORD. See `names_approval_command_word`.
pub(super) fn runs_an_approval_command_word(
    text: &str,
    shell: crate::command_reader::Shell,
) -> bool {
    names_approval_command_word(&normalize_command(&strip_fd_duplications(text)))
        || crate::command_reader::segments(text, shell)
            .iter()
            .any(|piece| {
                names_approval_command_word(&normalize_command(&strip_fd_duplications(piece)))
            })
}

/// PURE: whether one normalized simple command runs `deploy` or `git tag`. The program is the first
/// word after leading `NAME=value` assignments, so `grep deploy x` and `echo deploy` do not match,
/// and `git -C dir tag v1` does. A deploy SCRIPT is a deploy too (spec D2, AC26): `./deploy.sh`,
/// `bash scripts/deploy.sh`, `npm run deploy`, `yarn deploy:prod`, `make deploy`.
pub(super) fn names_approval_command_word(normalized: &str) -> bool {
    let mut words = normalized
        .split(' ')
        .skip_while(|w| w.contains('=') && !w.starts_with('-'));
    let Some(first) = words.next() else {
        return false;
    };
    let mut operands = words
        .clone()
        .filter(|w| !w.starts_with('-'))
        .map(|w| w.trim_matches(['"', '\'']));
    match program_name(first) {
        "deploy" => true,
        // A package script or a build target named `deploy` (`deploy:prod` is the npm convention).
        "npm" | "pnpm" | "yarn" | "bun" | "make" | "just" => operands
            .find(|w| !matches!(*w, "run" | "run-script"))
            .is_some_and(|w| w == "deploy" || w.starts_with("deploy:")),
        // An interpreter handed a deploy script: its first operand is the program that runs.
        "sh" | "bash" | "zsh" | "pwsh" | "powershell" | "python" | "python3" | "node" => {
            operands.next().is_some_and(is_deploy_script)
        }
        "git" => {
            while let Some(word) = words.next() {
                if matches!(word, "-c" | "--git-dir" | "--work-tree" | "--namespace") {
                    words.next();
                } else if !word.starts_with('-') {
                    return word == "tag";
                }
            }
            false
        }
        _ => is_deploy_script(first),
    }
}

/// PURE: whether a word names a script file called `deploy` (`./deploy.sh`, `scripts\deploy.ps1`).
/// The extension is required, so the bare `deploy` program stays the arm above.
fn is_deploy_script(word: &str) -> bool {
    program_name(word)
        .split_once('.')
        .is_some_and(|(stem, _)| stem == "deploy")
}
