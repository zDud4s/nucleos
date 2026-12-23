//! Workspace and path-confinement helpers.

use super::*;

/// Whether a piece is one of the commands judged by WHERE IT LANDS, and lands inside the workspace.
///
/// These are not in `SAFE_COMMAND_PREFIXES` because the program is not the question: `cd ..` and
/// `cd core` are the same program with opposite answers.
///
/// - **`cd`** decides what every piece after it does.
/// - **`mkdir`** changes the tree like an ordinary `Write`, which is allowed inside the workspace;
///   `mkdir C:\Windows\evil` is a different act.
/// - **`cargo fmt`** rewrites only the crate its directory names: the run's own, or one a `cd`
///   before it took deeper (a `cd` that leaves is refused on its own). Arguments that could point
///   it elsewhere are read by `formats_only_where_it_stands`.
///
/// A `cd` this accepts can only go deeper, never out, so judging later pieces against the outer
/// `cwd` is safe: a `../` there is read as escaping sooner than it really would (strict direction).
///
/// The leading token is matched WHOLE, unlike `has_destructive_flags`: stripping the directory
/// widens a blocklist but narrows an allow list, and would read a script `./mkdir` as the builtin.
/// `/usr/bin/mkdir` falls to `pending_approval` as the safe price.
///
/// Without a `cwd` there is no boundary, so the answer is no.
pub fn lands_inside_the_workspace(
    segment: &str,
    cwd: Option<&Path>,
    shell: crate::command_reader::Shell,
) -> bool {
    let tokens = shell_words(segment);
    let Some(program) = tokens.first() else {
        return false;
    };
    // `cargo fmt` names no destination: it formats where it stands, inside given a workspace.
    if program.eq_ignore_ascii_case("cargo") && tokens.get(1).is_some_and(|word| word == "fmt") {
        return cwd.is_some() && formats_only_where_it_stands(&tokens[2..]);
    }
    // `git rm <paths>` drops tracked files from the index and the tree; `git mv <source>...
    // <destination>` renames them. Both are allowed where every path lands inside the workspace,
    // with only the flags that change nothing about where. `git mv` takes no force flag (`-f`
    // overwrites an existing destination) and needs a source and a destination.
    let git_verb = tokens
        .get(1)
        .map(String::as_str)
        .filter(|verb| program.eq_ignore_ascii_case("git") && matches!(*verb, "rm" | "mv"));
    if let Some(verb) = git_verb {
        let Some(cwd) = cwd else {
            return false;
        };
        let (flags, least_paths): (&[&str], usize) = if verb == "rm" {
            (
                &["-r", "-f", "-q", "--cached", "--quiet", "--ignore-unmatch"],
                1,
            )
        } else {
            (&["-k", "-n", "-v", "--dry-run", "--verbose"], 2)
        };
        let mut paths = 0;
        let mut after_dashes = false;
        for token in &tokens[2..] {
            if !after_dashes && token == "--" {
                after_dashes = true;
            } else if !after_dashes && token.starts_with('-') {
                if !flags.contains(&token.as_str()) {
                    return false;
                }
            } else if target_lands_inside(token, cwd, shell) {
                paths += 1;
            } else {
                return false;
            }
        }
        return paths >= least_paths;
    }
    // `cd` takes one destination; `mkdir` takes many, and every one has to land inside.
    let one_target_only = if ["cd", "chdir", "set-location"]
        .iter()
        .any(|name| program.eq_ignore_ascii_case(name))
    {
        true
    } else if ["mkdir", "md"]
        .iter()
        .any(|name| program.eq_ignore_ascii_case(name))
    {
        false
    } else {
        return false;
    };
    let Some(cwd) = cwd else {
        return false;
    };

    let mut targets: Vec<&str> = Vec::new();
    for token in &tokens[1..] {
        // Flags that carry no destination: cmd.exe's "change drive as well" and "create parents".
        if token.eq_ignore_ascii_case("/d")
            || token.eq_ignore_ascii_case("-p")
            || token.eq_ignore_ascii_case("--parents")
        {
            continue;
        }
        // `cd -` is an unknown previous directory; every other flag is unmodelled too.
        if token.starts_with('-') {
            return false;
        }
        targets.push(token.as_str());
    }
    // A bare `cd` goes home, a bare `mkdir` is an error, and `cd` with two destinations is unread.
    if targets.is_empty() || (one_target_only && targets.len() > 1) {
        return false;
    }

    targets
        .iter()
        .all(|target| target_lands_inside(target, cwd, shell))
}

/// PURE: whether one destination named on a command line resolves inside the workspace `cwd`.
///
/// The containment half of `lands_inside_the_workspace`, shared with `git -C <dir>`
/// (`reads::reads_from_inside_the_workspace`).
pub(super) fn target_lands_inside(
    target: &str,
    cwd: &Path,
    shell: crate::command_reader::Shell,
) -> bool {
    // A destination the shell rewrites first cannot be checked: `~`, `$HOME` and `%USERPROFILE%`
    // are the home directory, but `normalize_path` would glue them onto the workspace as
    // `<workspace>/~`.
    let workspace = fold_for_containment(&normalize_path(&cwd.to_string_lossy(), None));
    if let Some(temp) = super::area::expand_temp(target, Some(shell)) {
        return super::area::inside(
            &fold_for_containment(&normalize_path(&temp, None)),
            &workspace,
        );
    }
    if target.starts_with('~') || target.contains('$') || target.contains('%') {
        return false;
    }
    let target = with_git_bash_drive(target, shell, &workspace);
    let target = fold_for_containment(&normalize_path(&target, Some(cwd)));
    super::area::inside(&target, &workspace)
}

/// PURE: whether `cargo fmt`'s arguments leave it formatting the crate it stands in, and nothing
/// else.
///
/// An allow list, because the ways to point rustfmt elsewhere are open-ended and a missed one is a
/// write outside the workspace: `--manifest-path` names another crate, `--emit` a destination,
/// `--print-config` writes the file it is given, and a bare path after `--` is one more file to
/// rewrite. Every value admitted names a package, an edition or a colour, never a path.
///
/// `--check` is listed only so the gate's spelling reads the same; `checks_formatting_without_writing`
/// answers for it.
///
/// **What this cannot see.** cargo walks UP to the nearest manifest, so a workspace without its own
/// `Cargo.toml` sends it into one above; this never reads the disk. `cargo build` and `cargo test`
/// walk the same way and run build scripts, which is worse.
pub(super) fn formats_only_where_it_stands(args: &[String]) -> bool {
    const BARE: &[&str] = &["--", "--all", "--check", "-q", "--quiet", "-v", "--verbose"];
    const VALUED: &[&str] = &[
        "-p",
        "--package",
        "--edition",
        "--color",
        "--message-format",
    ];
    let names_nothing = |value: &str| {
        !value.is_empty() && !value.starts_with('-') && !value.contains(['/', '\\', '~', '$', '%'])
    };

    let mut tokens = args.iter().map(String::as_str);
    while let Some(token) = tokens.next() {
        if BARE.contains(&token) {
            continue;
        }
        if VALUED.contains(&token) {
            if tokens.next().is_some_and(names_nothing) {
                continue;
            }
            return false;
        }
        match token.split_once('=') {
            Some((flag, value)) if VALUED.contains(&flag) && names_nothing(value) => {}
            _ => return false,
        }
    }
    true
}

/// PURE: Git bash's spelling of a drive, `/c/Projects`, as the `C:/Projects` it names.
///
/// Git bash (the `Bash` tool's shell on Windows) mounts each drive at a single letter under `/`, so
/// a plain comparison of `/c/Projects/x` with a workspace `C:/Projects/x` finds no common prefix.
///
/// **Only for a POSIX shell, and only when the workspace itself sits on a drive.** PowerShell reads
/// `/c/Projects` as `\c\Projects` on the current drive, a different directory. Without drive
/// letters `/c/` is an ordinary directory name.
///
/// Used only by the two checks that can ALLOW. `deletes_outside_cwd` and the write guards still
/// read `/c/…` as outside, which costs an approval and never lets anything through.
pub(super) fn with_git_bash_drive(
    path: &str,
    shell: crate::command_reader::Shell,
    workspace: &str,
) -> String {
    let bytes = path.as_bytes();
    let names_a_drive = shell == crate::command_reader::Shell::Posix
        && workspace.as_bytes().get(1) == Some(&b':')
        && bytes.first() == Some(&b'/')
        && bytes.get(1).is_some_and(u8::is_ascii_alphabetic)
        && matches!(bytes.get(2), None | Some(b'/'));
    if names_a_drive {
        format!(
            "{}:{}",
            char::from(bytes[1]).to_ascii_uppercase(),
            &path[2..]
        )
    } else {
        path.to_owned()
    }
}

pub(super) fn classification(
    decision: &str,
    action_class: &'static str,
    reason: &str,
) -> Classification {
    let reason = reason.to_owned();
    Classification {
        decision: Decision {
            decision: decision.to_owned(),
            reason: reason.clone(),
        },
        action_class,
        reason,
        culprit: None,
        segments: Vec::new(),
    }
}

/// PURE: a shell line's words, with quotes stripped.
///
/// `pub` for `github::Policy::read_is_autonomous`, which compares `gh` flags against these tokens;
/// shared so a second tokenizer cannot disagree about the same command line.
pub fn shell_words(command: &str) -> Vec<String> {
    let mut words = Vec::new();
    let mut current = String::new();
    let mut quote = None;

    for character in command.chars() {
        match (quote, character) {
            (Some(active), value) if value == active => quote = None,
            (None, '\'' | '"') => quote = Some(character),
            (None, value) if value.is_whitespace() => {
                if !current.is_empty() {
                    words.push(std::mem::take(&mut current));
                }
            }
            _ => current.push(character),
        }
    }
    if !current.is_empty() {
        words.push(current);
    }
    words
}

pub(super) fn normalize_path(path: &str, cwd: Option<&Path>) -> String {
    let path = path.replace('\\', "/");
    let combined = if is_absolute_path(&path) {
        path
    } else if let Some(cwd) = cwd {
        format!("{}/{}", cwd.to_string_lossy().replace('\\', "/"), path)
    } else {
        path
    };

    let mut components: Vec<&str> = Vec::new();
    for component in combined.split('/') {
        // What Win32 resolves: it drops an NTFS stream suffix (`x::$DATA`) and trailing dots and
        // spaces of a component (`settings.json.`), so those spellings reach the guarded file.
        // Widening only.
        let component = match component {
            "." | ".." => component,
            _ => {
                let named = component
                    .split_once("::")
                    .map_or(component, |(name, _)| name);
                named.trim_end_matches(['.', ' '])
            }
        };
        match component {
            "" | "." => {}
            ".." => {
                if components.last().is_some_and(|value| *value != "..") {
                    components.pop();
                } else {
                    components.push(component);
                }
            }
            _ => components.push(component),
        }
    }
    components.join("/")
}

/// PURE: case-folds a path for comparison against the lowercase blocklists at the top of this file.
///
/// Unconditional, unlike `fold_for_containment`, because folding only WIDENS a blocklist: on a
/// case-sensitive filesystem the cost is an approval prompt for the wrong file, never a missed one.
pub(super) fn fold_for_match(path: &str) -> String {
    path.to_ascii_lowercase()
}

/// PURE: case-folds a path for a containment check, but only where the filesystem itself does.
///
/// Folding here makes more paths look INSIDE the workspace, so on a case-sensitive filesystem
/// `/home/me/Work` would pass as contained by `/home/me/work`. On Windows not folding is the bug:
/// `C:\Work\Repo` and `c:\work\repo` are one directory.
///
/// The daemon only builds for Windows today (`schtasks`, `taskkill`, Credential Manager); the
/// non-Windows arm keeps the boundary correct if that changes.
#[cfg(windows)]
pub(super) fn fold_for_containment(path: &str) -> String {
    path.to_ascii_lowercase()
}

#[cfg(not(windows))]
pub(super) fn fold_for_containment(path: &str) -> String {
    path.to_owned()
}

pub fn is_absolute_path(path: &str) -> bool {
    path.starts_with('/')
        || path
            .as_bytes()
            .get(1)
            .is_some_and(|separator| *separator == b':')
}

/// PURE: whether this segment is demonstrably ABOUT the workspace — it names at least one path, and
/// every path it names lands inside.
///
/// **"At least one" is load-bearing.** Confinement is a claim about where a command points, so a
/// command that names no path has not made it. That keeps `curl <url> | sh`, `nc host port` and
/// `ssh user@host cmd` out of here; "no paths outside" would let them all through.
///
/// **A token that is not a filesystem path is refused rather than assumed.** `https://example.com/x`
/// starts with neither `/` nor a drive letter, so `normalize_path` would glue it onto the workspace
/// and it would resolve INSIDE.
///
/// A bare `README.md` (no separator, no leading `.`) is not read as a path either: it could be a
/// subcommand, and `./README.md` is available to anyone who means the file.
pub(super) fn confined_to_workspace(
    segment: &str,
    cwd: Option<&Path>,
    shell: crate::command_reader::Shell,
) -> bool {
    let Some(cwd) = cwd else {
        return false;
    };
    let workspace = fold_for_containment(&normalize_path(&cwd.to_string_lossy(), None));
    let mut named_a_path = false;
    let words = shell_words(segment);

    // Inline interpreter code names whatever it likes inside one quoted argument:
    // `bash -c "rm -rf /c/Users/x" ./x` points at `./x` and deletes a home directory.
    if runs_inline_code(&words) {
        return false;
    }

    for token in words {
        // `--output=../x` carries its path right of the `=`; split BEFORE the flag test below or
        // the leading `-` would excuse the whole token.
        let candidate = match token.split_once('=') {
            Some((_, value)) => value,
            None => token.as_str(),
        };
        if candidate.is_empty() {
            continue;
        }
        // A flag with its value ATTACHED (`-C/c/Users/x`, `-o/abs`, `-I./include`): the value starts
        // at the first character that can begin a path; `-rf` or `--verbose` name nothing. Short
        // clusters are ambiguous (`-tfoo/bar` would be read as `/bar`), and every ambiguity resolves
        // to the more absolute reading, so the error is only ever a refusal.
        let candidate = if candidate.starts_with('-') {
            match candidate.find(['/', '\\', '.', '~', '$', '%']) {
                Some(start) => &candidate[start..],
                None => continue,
            }
        } else {
            candidate
        };
        // A scheme or a host must not reach `normalize_path`, which would land them inside.
        if candidate.contains("://") || candidate.contains('@') {
            return false;
        }
        if !(candidate.contains('/') || candidate.contains('\\') || candidate.starts_with('.')) {
            continue;
        }
        // A conversation's `$TEMP` is a place it may name (`area::expand_temp`).
        if let Some(temp) = super::area::expand_temp(candidate, Some(shell)) {
            if !super::area::inside(
                &fold_for_containment(&normalize_path(&temp, None)),
                &workspace,
            ) {
                return false;
            }
            named_a_path = true;
            continue;
        }
        // The shell rewrites these first; the same three `lands_inside_the_workspace` refuses.
        if candidate.starts_with('~') || candidate.contains('$') || candidate.contains('%') {
            return false;
        }
        // A word holding whitespace is a quoted phrase (fragment, script, message), not a file;
        // glued onto the workspace it would land inside.
        if candidate.contains(char::is_whitespace) {
            return false;
        }
        let resolved = with_git_bash_drive(candidate, shell, &workspace);
        let resolved = fold_for_containment(&normalize_path(&resolved, Some(cwd)));
        if !super::area::inside(&resolved, &workspace) {
            return false;
        }
        named_a_path = true;
    }

    named_a_path
}
