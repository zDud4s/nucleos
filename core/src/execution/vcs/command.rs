//! Shell-command recognition and queueability classification.

use super::*;

/// PURE: the command segments a shell string holds, in order, with any leading environment
/// assignments stripped. Quoted text and heredoc bodies are data, never segments (a heredoc that
/// merely mentioned a merge once got it performed); the grammar lives in `command_reader`. Not a
/// shell parser: nothing is expanded. Unlike the classifier's reader, this one keeps scanning a
/// line it cannot fully read, so "no merge here" is never concluded from an unreadable line.
pub fn shell_segments(command: &str) -> Vec<&str> {
    crate::command_reader::segments(command, crate::command_reader::Shell::Posix)
}
/// Where a segment's git command runs, as the line itself says it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SegmentDir {
    /// Nothing earlier in the line moved it: the session's own working directory.
    Session,
    /// Directories to apply in order, starting from the session's working directory: every
    /// `cd <dir>` before the segment, then the segment's own `git -C <dir>`.
    Steps(Vec<String>),
    /// The line moves the directory in a way this reader does not follow; holds the spelling.
    Unfollowable(String),
}
/// A shell segment with its `git -C <dir>` lifted out, and the directory it runs in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DirectedSegment {
    pub dir: SegmentDir,
    /// The segment as the parsers read it: `git -C x merge y` arrives here as `git merge y`.
    pub command: String,
}
/// PURE: `shell_segments`, plus the directory each one runs in. Followed: a `cd`/`pushd`/`chdir`/
/// `Set-Location` with one plain target, and `-C <dir>` right after `git`. Any other directory change
/// is `Unfollowable`, and the caller refuses a queue operation behind it rather than guess a branch.
pub fn directed_segments(command: &str) -> Vec<DirectedSegment> {
    let mut steps: Vec<String> = Vec::new();
    let mut lost: Option<String> = None;
    let mut out = Vec::new();
    for segment in shell_segments(command) {
        let tokens: Vec<&str> = segment.split_whitespace().collect();
        let Some(first) = tokens.first() else {
            continue;
        };
        let moves = |token: &str| {
            matches!(
                token.to_ascii_lowercase().as_str(),
                "cd" | "chdir" | "pushd" | "popd" | "set-location" | "sl"
            )
        };
        let bare = first.to_ascii_lowercase();
        // A directory change that is not the segment's own program — `{ cd x`, `if cd x`,
        // `then cd x` — still moves the shell, and this reader does not follow shell grammar.
        if !moves(first)
            && !first.eq_ignore_ascii_case("git")
            && tokens.iter().any(|token| moves(token))
        {
            lost = Some(format!("`{}`", segment.trim()));
            continue;
        }
        // The directory a `cd`/`-C` names is read from quote-aware words, so `"C:/My Repo"` is one
        // target and not two; the scans above stay on the plain tokens, where over-reading a quoted
        // `cd` only ever refuses.
        let owned_words = quoted_words(segment);
        let words: Vec<&str> = owned_words.iter().map(String::as_str).collect();
        if moves(first) {
            // A subshell's `cd` does not outlive it, and `shell_segments` splits on the parens
            // without saying where they were — so in a line holding any paren at all, no `cd` is
            // followed. Refusing a line that merely quotes one is the cheap direction to be wrong.
            let target = match words.as_slice() {
                [_, target] if bare != "popd" && !command.contains(['(', ')']) => {
                    followable_dir(target)
                }
                _ => None,
            };
            match target {
                Some(target) => steps.push(target),
                None => lost = Some(format!("`{}`", segment.trim())),
            }
            continue;
        }

        let mut own_steps = Vec::new();
        let mut parsed = segment.trim().to_owned();
        let mut own_lost = None;
        if first.eq_ignore_ascii_case("git") && words.get(1) == Some(&"-C") {
            let mut index = 1;
            while words.get(index) == Some(&"-C") {
                match words.get(index + 1).and_then(|dir| followable_dir(dir)) {
                    Some(dir) => own_steps.push(dir),
                    None => own_lost = Some(format!("`{}`", segment.trim())),
                }
                index += 2;
            }
            parsed = std::iter::once(*first)
                .chain(words.get(index..).unwrap_or(&[]).iter().copied())
                .collect::<Vec<_>>()
                .join(" ");
        }

        let parsed = without_quiet_redirects(&parsed);

        let dir = match lost.clone().or(own_lost) {
            Some(how) => SegmentDir::Unfollowable(how),
            None if steps.is_empty() && own_steps.is_empty() => SegmentDir::Session,
            None => SegmentDir::Steps(steps.iter().cloned().chain(own_steps).collect()),
        };
        out.push(DirectedSegment {
            dir,
            command: parsed,
        });
    }
    out
}
/// Redirections that only decide where a command's OUTPUT goes. An agent appends them to nearly every
/// git call (`git rebase master 2>&1 | tail -5`); the pipe already splits off, but `2>&1` stays in
/// the segment, makes it one token too long for the exact-shape parsers, and the call was refused
/// with the "unreadable spelling" wording although the command itself is the plain one.
const QUIET_REDIRECTS: &[&str] = &[
    "2>&1",
    ">/dev/null",
    "1>/dev/null",
    "2>/dev/null",
    "&>/dev/null",
];

/// PURE: `git merge`/`git rebase` with trailing output redirections (`QUIET_REDIRECTS`) removed, the
/// rest untouched. Only those two verbs: the queue answers the caller through the refusal text, so
/// where the output would have gone is irrelevant to them, and every other verb keeps its strict
/// shape (`git branch -d x 2>&1` stays refused, pinned by `a_branch_deletion_is_queued_or_refused…`).
fn without_quiet_redirects(segment: &str) -> String {
    let mut tokens: Vec<&str> = segment.split_whitespace().collect();
    let governed = tokens
        .first()
        .is_some_and(|t| t.eq_ignore_ascii_case("git"))
        && tokens.get(1).is_some_and(|verb| {
            verb.eq_ignore_ascii_case("merge") || verb.eq_ignore_ascii_case("rebase")
        });
    if !governed {
        return segment.to_owned();
    }
    while tokens.len() > 2 && tokens.last().is_some_and(|t| QUIET_REDIRECTS.contains(t)) {
        tokens.pop();
    }
    tokens.join(" ")
}
/// PURE: `segment` split on whitespace outside single or double quotes, each word as typed (its
/// quotes kept, so `followable_dir` still sees and strips them). `git -C "C:/My Repo" merge x` was
/// cut at the space, the half path read as unfollowable, and the refusal's own suggested spelling
/// failed the same way. An unterminated quote runs to the end of the segment and stays refused.
fn quoted_words(segment: &str) -> Vec<String> {
    let mut words = Vec::new();
    let mut current = String::new();
    let mut quote: Option<char> = None;
    let mut chars = segment.chars();
    while let Some(character) = chars.next() {
        // An escaped character is literal outside single quotes: `\"` opens no quote, so it cannot
        // swallow the words after it (`git branch \"x -D y` must still show its `-D`).
        if character == '\\' && quote != Some('\'') {
            current.push(character);
            current.extend(chars.next());
            continue;
        }
        match quote {
            Some(open) => {
                current.push(character);
                if character == open {
                    quote = None;
                }
            }
            None if character.is_whitespace() => {
                if !current.is_empty() {
                    words.push(std::mem::take(&mut current));
                }
            }
            None => {
                if character == '"' || character == '\'' {
                    quote = Some(character);
                }
                current.push(character);
            }
        }
    }
    if !current.is_empty() {
        words.push(current);
    }
    words
}
/// PURE: a `cd`/`-C` target this reader can follow without a shell, unquoted, or `None`.
pub(super) fn followable_dir(raw: &str) -> Option<String> {
    let unquoted = match raw.as_bytes() {
        [b'"', .., b'"'] | [b'\'', .., b'\''] if raw.len() >= 2 => &raw[1..raw.len() - 1],
        _ => raw,
    };
    let refused = unquoted.is_empty()
        || unquoted.starts_with(['-', '~'])
        || unquoted.contains([
            '$', '`', '*', '?', '(', ')', '{', '}', '<', '>', '"', '\'', '%', '!',
        ]);
    (!refused).then(|| unquoted.to_owned())
}
/// PURE: `/c/Projects/x` (Git Bash's spelling of a drive) as `C:/Projects/x`, or `None` when the
/// path is not one. Applied on Windows only, where a native `Path` reads the MSYS spelling as a
/// drive-relative path and lands somewhere else.
pub fn msys_drive_path(raw: &str) -> Option<String> {
    let rest = raw.strip_prefix('/')?;
    let mut chars = rest.chars();
    let drive = chars.next().filter(char::is_ascii_alphabetic)?;
    let tail = chars.as_str();
    if !(tail.is_empty() || tail.starts_with('/')) {
        return None;
    }
    Some(format!(
        "{}:{}",
        drive.to_ascii_uppercase(),
        if tail.is_empty() { "/" } else { tail }
    ))
}
/// PURE: the directory `steps` lead to from `session`, each one absolute or relative to the last.
pub fn resolve_segment_dir(session: &std::path::Path, steps: &[String]) -> std::path::PathBuf {
    steps.iter().fold(session.to_path_buf(), |current, step| {
        let native = if cfg!(windows) {
            msys_drive_path(step).unwrap_or_else(|| step.clone())
        } else {
            step.clone()
        };
        current.join(native)
    })
}
/// PURE: the merge a shell command asks for, in the queue's own terms, or `None`.
///
/// `git merge X` in a worktree on `B` means `Merge { source: X, target: B }`. Only `git merge <ref>`
/// with an optional `--no-ff` is admitted: every other spelling (`--squash`, `--abort`, a second
/// ref, `--ff`/`--ff-only`) is a different operation and keeps its direct behaviour. Nothing reaches
/// an argv from here (both names pass through `Branch`); the verb is case-folded, the ref is not.
/// A `target` of `HEAD` is refused: it names nothing once the row runs.
pub fn merge_from_command(command: &str, current_branch: &str) -> Option<Op> {
    let tokens: Vec<&str> = command.split_whitespace().collect();
    // Matched as whole shapes rather than by filtering the flag out of the token list: a filter
    // would turn `git --no-ff merge feature`, which git itself refuses, into a queued merge. A
    // `source` left holding `--no-ff` falls through to `Branch`, which refuses a leading dash.
    let [program, subcommand, source] = match tokens.as_slice() {
        [program, subcommand, source]
        | [program, subcommand, "--no-ff", source]
        | [program, subcommand, source, "--no-ff"] => [program, subcommand, source],
        _ => return None,
    };
    if !program.eq_ignore_ascii_case("git") || !subcommand.eq_ignore_ascii_case("merge") {
        return None;
    }
    if current_branch.trim() == "HEAD" {
        return None;
    }
    Some(Op::Merge {
        source: Branch::new(source).ok()?,
        target: Branch::new(current_branch).ok()?,
    })
}
/// PURE: the push a shell command asks for, in the queue's own terms, or `None`.
/// Only `git push <remote>` and `git push <remote> <branch>`: bare `git push` depends on config the
/// daemon does not control, `-u` would succeed without setting the upstream, and force/delete/tags/
/// all/mirror are different operations. The branch defaults to the worktree's; `HEAD` is refused.
pub fn push_from_command(command: &str, current_branch: &str) -> Option<Op> {
    // Each word as the shell hands it to git: `"git" push origin main` and `git pu\sh origin main`
    // are this push, and read raw they matched no shape and ran by hand. Not the backtick: in bash
    // it opens a command substitution, and dropping it would queue a branch nobody named.
    let words: Vec<String> = command
        .split_whitespace()
        .map(|word| shell_unescaped(word, &['\\']))
        .collect();
    let tokens: Vec<&str> = words.iter().map(String::as_str).collect();
    let (program, subcommand, remote, branch) = match tokens.as_slice() {
        [program, subcommand, remote] => (program, subcommand, remote, current_branch.trim()),
        [program, subcommand, remote, branch] => (program, subcommand, remote, *branch),
        _ => return None,
    };
    if !program.eq_ignore_ascii_case("git") || !subcommand.eq_ignore_ascii_case("push") {
        return None;
    }
    // Both routes, deliberately: `rev-parse --abbrev-ref` says `HEAD` for a detached worktree, and a
    // caller may equally have typed it. Neither is a branch this queue can push a week later.
    if branch == "HEAD" {
        return None;
    }
    Some(Op::Push {
        remote: Remote::new(remote).ok()?,
        branch: Branch::new(branch).ok()?,
    })
}
/// PURE: the tag a shell command asks for, in the queue's own terms, or `None`.
/// Only `git tag <name>` and `git tag <name> <branch>` (a lightweight tag): bare `git tag` is a
/// read, `-a`/`-s`/`-m` need a quoted message, `-d`/`-f` destroy or move a tag, and the list flags
/// are stopped by `TagName`. Branch default and `HEAD` refusal are as for `push_from_command`.
pub fn tag_from_command(command: &str, current_branch: &str) -> Option<Op> {
    let tokens: Vec<&str> = command.split_whitespace().collect();
    let (program, subcommand, name, at) = match tokens.as_slice() {
        [program, subcommand, name] => (program, subcommand, name, current_branch.trim()),
        [program, subcommand, name, at] => (program, subcommand, name, *at),
        _ => return None,
    };
    if !program.eq_ignore_ascii_case("git") || !subcommand.eq_ignore_ascii_case("tag") {
        return None;
    }
    if at == "HEAD" {
        return None;
    }
    Some(Op::Tag {
        name: TagName::new(name).ok()?,
        at: Branch::new(at).ok()?,
    })
}
/// PURE: the rebase a shell command asks for, in the queue's own terms, or `None`.
/// `git rebase X` on `B` means `Rebase { branch: B, onto: X }`. Every flag is refused (editor,
/// in-progress states, `--onto`, `--exec`), as is bare `git rebase`. The branch is the requester's
/// own worktree's, so `GitExecutor`'s holder check blocks it unless the project grants
/// `rebase-own-worktree`, in which case the session hook stamps `Op::Rebase::worktree` (left `None`
/// here) and the executor rebases inside it.
pub fn rebase_from_command(command: &str, current_branch: &str) -> Option<Op> {
    let tokens: Vec<&str> = command.split_whitespace().collect();
    let [program, subcommand, onto] = tokens.as_slice() else {
        return None;
    };
    if !program.eq_ignore_ascii_case("git") || !subcommand.eq_ignore_ascii_case("rebase") {
        return None;
    }
    if current_branch.trim() == "HEAD" {
        return None;
    }
    Some(Op::Rebase {
        branch: Branch::new(current_branch).ok()?,
        onto: Branch::new(onto).ok()?,
        worktree: None,
    })
}
/// PURE: the fetch a shell command asks for, in the queue's own terms, or `None`.
/// `git fetch <remote>` exactly: bare `git fetch` leaves its destination to config, and `--all`,
/// `--prune` and `--tags` are different operations the argv guard would not stop.
pub fn fetch_from_command(command: &str) -> Option<Op> {
    let tokens: Vec<&str> = command.split_whitespace().collect();
    let [program, subcommand, remote] = tokens.as_slice() else {
        return None;
    };
    if !program.eq_ignore_ascii_case("git") || !subcommand.eq_ignore_ascii_case("fetch") {
        return None;
    }
    Some(Op::Fetch {
        remote: Remote::new(remote).ok()?,
    })
}
/// PURE: the branch deletion a shell command asks for, in the queue's own terms, or `None`.
/// Only `-d`/`--delete`, and the flag is mandatory (`git branch <name>` creates a branch). `-d`
/// keeps git's own refusal to drop unreachable commits; `-D` is forwarded to `Op::Discard` by
/// `branch_discard_from_command`, which saves the tip first.
pub fn branch_delete_from_command(command: &str) -> Option<Op> {
    let tokens: Vec<&str> = command.split_whitespace().collect();
    let [program, subcommand, flag, branch] = tokens.as_slice() else {
        return None;
    };
    if !program.eq_ignore_ascii_case("git") || !subcommand.eq_ignore_ascii_case("branch") {
        return None;
    }
    // Case-sensitive on purpose, and it is the only place in these parsers where that is load-
    // bearing rather than incidental: `-d` and `-D` differ by case alone and mean the safe and the
    // unsafe thing. Folding here would turn every `-D` into the spelling this queue accepts.
    if *flag != "-d" && !flag.eq_ignore_ascii_case("--delete") {
        return None;
    }
    Some(Op::BranchDelete {
        branch: Branch::new(branch).ok()?,
    })
}
/// PURE: the forced branch deletion a shell command asks for, as `Op::Discard`, or `None`.
/// `git branch -D <b>`, `--delete --force <b>` and `-d -f <b>`; `-D` is case-sensitive and a lone
/// `-d` stays `branch_delete_from_command`'s. The flag is mandatory.
pub fn branch_discard_from_command(command: &str) -> Option<Op> {
    let tokens: Vec<&str> = command.split_whitespace().collect();
    if !tokens.first()?.eq_ignore_ascii_case("git")
        || !tokens.get(1)?.eq_ignore_ascii_case("branch")
    {
        return None;
    }
    let is_delete = |t: &str| t == "-d" || t.eq_ignore_ascii_case("--delete");
    let is_force = |t: &str| t == "-f" || t.eq_ignore_ascii_case("--force");
    let branch = match tokens.as_slice() {
        [_, _, "-D", branch] => branch,
        [_, _, a, b, branch] if (is_delete(a) && is_force(b)) || (is_force(a) && is_delete(b)) => {
            branch
        }
        _ => return None,
    };
    Some(Op::Discard {
        branch: Some(Branch::new(branch).ok()?),
        worktree: None,
    })
}
/// PURE: the worktree removal a shell command asks for, as `Op::Discard`, or `None`.
/// `git worktree remove <path>`, with `--force`/`-f` before the path. Other subcommands are never
/// read, and the worktree's branch is not named, so it is not deleted.
pub fn worktree_discard_from_command(command: &str) -> Option<Op> {
    let tokens: Vec<&str> = command.split_whitespace().collect();
    if !tokens.first()?.eq_ignore_ascii_case("git")
        || !tokens.get(1)?.eq_ignore_ascii_case("worktree")
        || !tokens.get(2)?.eq_ignore_ascii_case("remove")
    {
        return None;
    }
    let path = match &tokens[3..] {
        [path] => path,
        [flag, path] if *flag == "-f" || flag.eq_ignore_ascii_case("--force") => path,
        _ => return None,
    };
    if path.starts_with('-') {
        return None;
    }
    Some(Op::Discard {
        branch: None,
        worktree: Some(PathBuf::from(path)),
    })
}
/// Global git flags that swallow the token after them, so a verb scan does not read their VALUE as
/// the subcommand. `ask_daemon.py` has carried this list since it was written; the daemon did not,
/// and the asymmetry was a hole rather than a tidiness problem — `git -C <path> merge <branch>` put
/// `<path>` where the verb scan looks, matched no arm, and was ALLOWED by the function that refuses
/// merges. Mirrors `ask_daemon.py`.
pub const GIT_FLAGS_WITH_VALUES: &[&str] = &[
    "-C",
    "-c",
    "--git-dir",
    "--work-tree",
    "--namespace",
    "--exec-path",
];
/// `git merge` spellings that write nothing another session can see, and so stay this route's
/// business to leave alone: `--squash`, `--no-commit` and the in-progress `--abort`/`--continue`/
/// `--quit` are local to the caller's worktree. `--ff-only` moves a shared ref but stays listed.
pub(super) const MERGE_CALLER_LOCAL: &[&str] = &[
    "--squash",
    "--no-commit",
    "--abort",
    "--continue",
    "--quit",
    "--ff-only",
];
/// `git rebase` spellings that only touch a rebase already in progress, or only read it.
pub(super) const REBASE_CALLER_LOCAL: &[&str] = &[
    "--abort",
    "--skip",
    "--quit",
    "--continue",
    "--edit-todo",
    "--show-current-patch",
];
/// `git tag` flags that create or destroy a ref under `refs/tags/`.
pub(super) const TAG_WRITE_FLAGS: &[&str] = &[
    "-a",
    "-s",
    "-d",
    "-f",
    "-m",
    "-F",
    "-u",
    "--annotate",
    "--sign",
    "--delete",
    "--force",
    "--message",
    "--file",
    "--local-user",
];
/// `git tag` flags that only ever list. `git tag` with none of either is the listing too.
pub(super) const TAG_LIST_FLAGS: &[&str] = &[
    "-l",
    "-n",
    "-i",
    "--list",
    "--contains",
    "--no-contains",
    "--points-at",
    "--merged",
    "--no-merged",
    "--sort",
    "--format",
    "--column",
    "--ignore-case",
];
/// PURE: whether any of `flags` appears in `tokens`, as a whole token or as `--flag=value`. Exact
/// and case-sensitive, since dangerous twins differ by case alone (`-d` and `-D`).
pub(super) fn carries(tokens: &[&str], flags: &[&str]) -> bool {
    tokens.iter().any(|token| {
        flags.iter().any(|flag| {
            *token == *flag
                || (flag.starts_with("--")
                    && token.starts_with(flag)
                    && token.as_bytes().get(flag.len()) == Some(&b'='))
        })
    })
}
/// PURE: whether a `git tag` spelling the parser declined would still write a ref.
pub(super) fn tag_command_writes(args: &[&str]) -> bool {
    if carries(args, TAG_WRITE_FLAGS) {
        return true;
    }
    if carries(args, TAG_LIST_FLAGS) {
        return false;
    }
    // A name with no flag is the lightweight tag `tag_from_command` declined on shape alone
    // (`git tag v1 <sha>`, whose `at` must be a branch). No name at all is the listing.
    args.iter().any(|token| !token.starts_with('-'))
}
/// PURE: whether a `git branch` argument list asks for a deletion, in any spelling git accepts.
/// Not `carries`: git takes short flags in clusters (`-df`) and long options by unambiguous prefix
/// (`--del`). A cluster counts only when every letter is a `git branch` short flag, so
/// `--sort -committerdate` stays a listing.
pub(super) fn asks_to_delete(args: &[&str]) -> bool {
    const SHORT_FLAGS: &str = "acCdDfilmMqrtuv";
    args.iter().any(|token| {
        if let Some(long) = token.strip_prefix("--") {
            let name = long.split_once('=').map_or(long, |(name, _)| name);
            !name.is_empty() && "delete".starts_with(name)
        } else if let Some(cluster) = token.strip_prefix('-') {
            !cluster.is_empty()
                && cluster.chars().all(|letter| SHORT_FLAGS.contains(letter))
                && cluster.contains(['d', 'D'])
        } else {
            false
        }
    })
}
/// PURE: a word as the shell hands it to the program, as far as these readers need one: quotes
/// dropped, and the character after any of `escapes` taken literally (`\` in sh, `` ` `` in
/// PowerShell). Not a shell parser — nothing is expanded — only enough that a quote or an escape
/// typed inside a git word cannot hide which word it is.
pub(super) fn shell_unescaped(word: &str, escapes: &[char]) -> String {
    let mut out = String::with_capacity(word.len());
    let mut chars = word.chars();
    while let Some(character) = chars.next() {
        match character {
            '\'' | '"' => {}
            escape if escapes.contains(&escape) => out.extend(chars.next()),
            _ => out.push(character),
        }
    }
    out
}
/// PURE: why a command the parsers declined must still not be run by hand, or `None`.
/// "Declined by the queue" is not "fine to run directly": the line drawn is whether the spelling
/// writes something other sessions share (push, pull, `branch -D`, an unreadable merge). Spellings
/// that touch only the caller's own worktree or index, and read-only ones, stay silent. This is a
/// refusal, not an admission: the caller is told which spelling the queue does read.
pub fn unqueueable_but_shared(command: &str) -> Option<String> {
<<<<<<< HEAD
    let raw: Vec<&str> = command.split_whitespace().collect();
    // The segment must BEGIN with git, which separates a command from a mention (segments split on
    // newlines, so a prose line like "git push --force was allowed" would otherwise match). Every
    // word is read as the shell hands it to git, with both shells' escape characters, so
    // `"git" push --force` and `git pu\sh --force` are the same forced push; over-reading only
    // refuses. The program is also tried with its backslashes kept, where they separate a Windows path.
=======
    // Quote-aware, so a quoted `-C "C:/My Repo"` is one value for the verb scan to skip: split on
    // whitespace, `Repo"` stood where the verb is read, matched no arm and the merge was ALLOWED.
    let owned_raw = quoted_words(command);
    let raw: Vec<&str> = owned_raw.iter().map(String::as_str).collect();
    // **The segment must BEGIN with git, and that is what separates a command from a mention.**
    // Scanning for `git` anywhere inside it is what the first version did, and it refused this
    // feature's own commit message: segments split on newlines, so that `cd repo` and `git push` on
    // two lines are judged apart — which also turns a line of prose reading "git push --force was
    // allowed" into something shaped exactly like a command. Measured, not imagined: the commit
    // could not be written, and neither could the probe that found it.
    //
    // Requiring the program first costs nothing real. `cd x && git push` has already become two
    // segments by the time it arrives here, and the second begins with git. What it stops is every
    // quoted and narrated occurrence — most of them, in a repository whose commit messages argue
    // about git commands for a living.
    //
    // Every word is read as the shell hands it to git, with both shells' escape characters:
    // `"git" push --force`, `git pu\sh --force` and ``git pu`sh --force`` are the same forced push,
    // and read raw they matched no arm and were allowed. Over-reading here only ever refuses. The program is
    // also tried with its backslashes kept, because there they separate a Windows path, not escape.
>>>>>>> tree/spec-3560f79cd362-r1-42a8881d/w5-hooks
    let first = raw.first()?;
    let names_git = |word: &str| {
        let path = word.replace('\\', "/");
        let name = path.rsplit('/').next().unwrap_or_default();
        name.eq_ignore_ascii_case("git") || name.eq_ignore_ascii_case("git.exe")
    };
    if !names_git(&first.replace(['\'', '"'], ""))
        && !names_git(&shell_unescaped(first, &['\\', '`']))
    {
        return None;
    }
    let words: Vec<String> = raw
        .iter()
        .map(|word| shell_unescaped(word, &['\\', '`']))
        .collect();
    let tokens: Vec<&str> = words.iter().map(String::as_str).collect();
    // Skipping the VALUE of a global flag, not merely the flag. `find(|t| !t.starts_with('-'))`
    // reads `git -C <path> merge <branch>` as the verb `<path>`, which matches no arm below and
    // was therefore allowed — the same fail-open this function exists to close, one token earlier.
    let mut rest = 1;
    let verb = loop {
        let candidate = tokens.get(rest)?;
        if GIT_FLAGS_WITH_VALUES.contains(candidate) {
            rest += 2;
            continue;
        }
        if candidate.starts_with('-') {
            rest += 1;
            continue;
        }
        break candidate.to_ascii_lowercase();
    };
    // Everything after the verb. Anchored here rather than at a fixed index so the flag checks
    // below read `git -C <path> merge --squash` the same way they read `git merge --squash`.
    let args = tokens.get(rest + 1..).unwrap_or(&[]);

    match verb.as_str() {
        "push" => Some(
            // The pointer to `--land` lives here because this is where a finishing agent arrives.
            // "Deliver this work" and "push it somewhere" are the same thought to most callers, and
            // a refusal that only says what is wrong sends them looking for another way to push.
            "a push writes the remote, which is the shared thing this queue orders — and this \
             spelling is not one it can perform. Use `git push <remote>` or \
             `git push <remote> <branch>`, which it queues. If what you actually want is to \
             deliver this branch, that is `nucleos-core --land`: it asks the queue to merge your \
             branch into the branch the project is on, in order, and reports conflicts rather than \
             leaving you to resolve them."
                .to_owned(),
        ),
        "pull" => Some(
            "a pull is a fetch and then a merge, and it moves your branch on the way. It is two \
             queue operations, not one: run `git fetch <remote>`, then `git merge <remote>/<branch>`."
                .to_owned(),
        ),
        // `-D` first, for the sentence it earns. The difference between it and `-d` is the whole
        // reason deletion is offerable at all: `-d` asks git to refuse when the branch holds commits
        // nothing else reaches, and `-D` asks git to stop answering that.
        "branch"
            if args.contains(&"-D")
                || (carries(args, &["-d", "--delete"]) && carries(args, &["-f", "--force"])) =>
        {
            Some(
            "`-D` deletes a branch whose commits may be reachable from nowhere else, and this \
             spelling is not one the queue can read. It queues `git branch -D <branch>` (or \
             `--delete --force`, `-d -f`) as a command of its own, saving the tip under \
             `refs/nucleos/discarded/` first; `git branch -d <branch>` keeps git's own refusal."
                .to_owned(),
            )
        }
        // Every other deletion spelling (`git branch -d <b> 2>&1`, `-df`, `--del`) is refused here:
        // falling to `_ => None` would be read by `session_git_decision` as "not mine" and ALLOWED,
        // deleting the branch with no queue row. Refused rather than parsed more loosely, so the
        // exact-shape parser stays the only reader (it keeps `git branch <name>`, a creation, from
        // being queued as a deletion); the classifier's confinement rule also asks this arm.
        "branch" if asks_to_delete(args) => Some(
            "a branch deletion goes through the queue, and the queue reads one spelling of it: \
             `git branch -d <branch>`, one local branch, as a command of its own. This one carries \
             something that spelling does not — a redirection or a pipe after it, a `-C`, a second \
             name, a combined or abbreviated flag. Run `git branch -d <branch>` alone, as its own \
             command, and the queue will take it."
                .to_owned(),
        ),
        // What the queue's parsers could not read is refused by default from here down: the listed
        // caller-local spellings are the exceptions, and anything unlisted fails closed (an unread
        // `git merge --no-ff <b> -m "..."` was once allowed).
        "merge" if !carries(args, MERGE_CALLER_LOCAL) => Some(
            "a merge moves the branch you are standing on, and other sessions hold it — but this \
             spelling is not one the queue can perform. It queues `git merge <branch>` and `git \
             merge --no-ff <branch>`, and nothing carrying a message: the queue writes its own \
             (`merge <source> into <target>`), so accepting `-m` would drop yours in silence and \
             still report success. Run `git merge --no-ff <branch>` (no -m) from the worktree, or \
             `git -C <worktree> merge --no-ff <branch>`; a single leading `cd <worktree> &&` and a \
             trailing `2>&1` are read too. To deliver this branch, `nucleos-core --land` asks the queue to \
             merge it into the branch the project is on, in order."
                .to_owned(),
        ),
        "rebase" if !carries(args, REBASE_CALLER_LOCAL) => Some(
            "a rebase rewrites the branch you are standing on, which other sessions may already \
             hold, and the queue performs `git rebase <onto>` only. `-i` wants an editor nobody is \
             sitting at, `--onto` names a third ref the queue's two-field row cannot hold, and \
             bare `git rebase` replays onto an upstream configured in a repository the daemon does \
             not control. Run `git rebase <onto>` from the worktree, or `git -C <worktree> rebase \
             <onto>`; a single leading `cd <worktree> &&` and a trailing `2>&1` are read too."
                .to_owned(),
        ),
        "fetch" if !carries(args, &["--dry-run"]) => Some(
            "a fetch writes the remote-tracking refs every other session reads, and this spelling \
             is not one the queue can perform. It queues `git fetch <remote>` exactly — `--all` \
             fetches from remotes nobody named, `--prune` deletes tracking refs, and `--tags` \
             pulls in a namespace the refspec deliberately leaves out."
                .to_owned(),
        ),
        "tag" if tag_command_writes(args) => Some(
            "a tag writes a ref under `refs/tags/`, which every other session fetches, and this \
             spelling is not one the queue can perform. It queues the lightweight `git tag <name>` \
             and `git tag <name> <branch>`; `-a` and `-s` need a message, and a message is a \
             quoted shell argument these parsers exist to never read. Listing spellings are \
             untouched."
                .to_owned(),
        ),
        _ => None,
    }
}

#[cfg(test)]
mod discard_command_tests {
    use super::*;

    fn discard_branch(name: &str) -> Op {
        Op::Discard {
            branch: Some(name.into()),
            worktree: None,
        }
    }

    #[test]
    fn branch_discard_from_command_maps_capital_d_and_force_delete() {
        for command in [
            "git branch -D feature",
            "git branch --delete --force feature",
            "git branch -d -f feature",
            "git branch --force --delete feature",
        ] {
            assert_eq!(
                branch_discard_from_command(command),
                Some(discard_branch("feature")),
                "{command}"
            );
        }
    }

    #[test]
    fn branch_delete_from_command_still_rejects_capital_d() {
        for command in [
            "git branch -D feature",
            "git branch --delete --force feature",
            "git branch -d -f feature",
        ] {
            assert_eq!(branch_delete_from_command(command), None, "{command}");
        }
        assert_eq!(
            branch_delete_from_command("git branch -d feature"),
            Some(Op::BranchDelete {
                branch: "feature".into()
            })
        );
    }

    #[test]
    fn branch_discard_from_command_rejects_create_shape() {
        for command in [
            "git branch feature",
            "git branch",
            "git branch -d feature",
            "git branch --delete feature",
            "git branch -D",
            "git branch -D one two",
            "git branch -D --evil",
            "git branch -m old new",
            "git branch -dr origin/feature",
            "git branch -D feature 2>&1",
            "gh branch -D feature",
        ] {
            assert_eq!(branch_discard_from_command(command), None, "{command}");
        }
    }

    #[test]
    fn worktree_discard_from_command_maps_worktree_remove_with_and_without_force() {
        for command in [
            "git worktree remove ../wt",
            "git worktree remove --force ../wt",
            "git worktree remove -f ../wt",
        ] {
            assert_eq!(
                worktree_discard_from_command(command),
                Some(Op::Discard {
                    branch: None,
                    worktree: Some(PathBuf::from("../wt")),
                }),
                "{command}"
            );
        }
    }

    /// The op names no branch, so the executor has nothing to delete but the worktree.
    #[test]
    fn worktree_remove_command_keeps_branch() {
        let Some(Op::Discard { branch, worktree }) =
            worktree_discard_from_command("git worktree remove --force ../wt")
        else {
            panic!("a worktree removal is a Discard");
        };
        assert_eq!(branch, None);
        assert!(worktree.is_some());
    }

    #[test]
    fn worktree_discard_from_command_rejects_other_worktree_subcommands() {
        for command in [
            "git worktree add ../wt",
            "git worktree add ../wt -b feature",
            "git worktree list",
            "git worktree prune",
            "git worktree move a b",
            "git worktree remove",
            "git worktree remove --force",
            "git worktree remove a b",
            "git worktree remove --evil",
            "git worktree remove -f -f ../wt",
            "git worktree remove ../wt 2>&1",
            "git branch -D feature",
        ] {
            assert_eq!(worktree_discard_from_command(command), None, "{command}");
        }
    }

    #[test]
    fn a_discard_command_is_never_read_as_another_operation() {
        for command in ["git branch -D feature", "git worktree remove ../wt"] {
            assert_eq!(branch_delete_from_command(command), None, "{command}");
            assert_eq!(merge_from_command(command, "master"), None, "{command}");
            assert_eq!(rebase_from_command(command, "master"), None, "{command}");
        }
    }
}
