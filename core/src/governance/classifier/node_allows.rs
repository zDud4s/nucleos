//! Ordinary workspace commands a tree node runs in its own worktree. Every function here answers
//! for `Unrecognized::TreeNode` only: none of it widens an interactive session, a conversation or
//! a job that was not asked for.
//!
//! Everything is PURE but for the reads `leaf_self_check_scripts_intact` and `main_checkout_of` do.
//! A form not recognised here falls through to the rest of the classifier.
//!
//! - the broker and the invariant checker run from the worktree's OWN `scripts/` (the form
//!   `write_guards::heavy_wrapper_inner` refuses, because the run could have rewritten the
//!   script), admitted only when the copy is byte-identical to the main checkout's;
//! - the route index gate, checking or with `--write`, bare or broker-wrapped, under the same
//!   comparison;
//! - the module map fixer, with no arguments, bare or broker-wrapped, while it and the checker it
//!   loads match; it writes `core/MODULE_MAP.md` in the worktree;
//! - a redirect whose target is a file the Write chain would accept;
//! - `sed -i` with several plain scripts, and a `python` body that stays in the workspace;
//! - `git fetch` of a named remote, which updates remote-tracking refs and nothing else;
//! - a substitution that only looks up a ref (`$(git merge-base A B)`) inside a read-only git line.

use super::leaf_allows::{has_ansi_c_or_locale_quote_outside_body, heredoc_parts, write_target_ok};
use super::*;

fn is_python(program: &str) -> bool {
    let program = program_name(program).to_ascii_lowercase();
    program.starts_with("python") || program == "py"
}

/// Whether `script`, as written, is the worktree's own `scripts/<name>`: the worktree root is the
/// first ancestor of `cwd` holding a `.git` entry, so a node standing in `core/` is covered.
fn is_own_script(script: &str, cwd: &Path, name: &str) -> bool {
    let Some(tree) = cwd.ancestors().find(|a| a.join(".git").exists()) else {
        return false;
    };
    let want = fold_for_containment(&normalize_path(
        &format!("{}/scripts/{name}", tree.to_string_lossy()),
        None,
    ));
    let got = fold_for_containment(&normalize_path(script, Some(cwd)));
    got == want
}

/// Whether every `$` of `text` opens a plain variable (`$N`, `${N}`) and every brace belongs to one.
fn only_simple_variables(text: &str) -> bool {
    let ident = |c: char| c.is_ascii_alphanumeric() || c == '_';
    let chars: Vec<char> = text.chars().collect();
    let mut at = 0;
    while at < chars.len() {
        match chars[at] {
            '$' => {
                let mut next = at + 1;
                let braced = chars.get(next) == Some(&'{');
                if braced {
                    next += 1;
                }
                if !chars
                    .get(next)
                    .is_some_and(|c| c.is_ascii_alphabetic() || *c == '_')
                {
                    return false;
                }
                while chars.get(next).is_some_and(|c| ident(*c)) {
                    next += 1;
                }
                if braced {
                    if chars.get(next) != Some(&'}') {
                        return false;
                    }
                    next += 1;
                }
                at = next;
            }
            '{' | '}' => return false,
            _ => at += 1,
        }
    }
    true
}

/// PURE but for reading the scripts: the command a `python scripts/heavy.py [options] [--] <argv>`
/// line runs, when the script is the worktree's own copy AND that copy (with the `heavy_*`
/// modules it imports) is byte-identical to the main checkout's. Only the known options are unwrapped, and
/// their values may be plain words or plain variables (`--agent leaf-$N`).
pub(super) fn own_heavy_inner(segment: &str, cwd: Option<&Path>) -> Option<String> {
    let cwd = cwd?;
    let (program, rest) = split_first_token(segment)?;
    if !is_python(&program) {
        return None;
    }
    let (script, rest) = split_first_token(rest)?;
    if !is_own_script(&script, cwd, "heavy.py") {
        return None;
    }
    let inner = heavy_wrapper_arguments(rest)?;
    let options = rest.get(..rest.len().checked_sub(inner.len())?)?;
    let plain = options.chars().all(|c| {
        c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '=' | '.' | '$' | ' ' | '{' | '}')
    });
    if !plain || !only_simple_variables(options) {
        return None;
    }
    // The broker may not wrap another workspace script: only the invariant checker, the route
    // index gate and the module map fixer, each judged itself.
    let wrapped = shell_words(inner);
    if let [program, script, ..] = wrapped.as_slice()
        && is_python(program)
        && script.ends_with(".py")
        && !is_own_invariants_run(inner, Some(cwd))
        && !is_own_route_index_run(inner, Some(cwd))
        && !is_own_module_map_fix(inner, Some(cwd))
    {
        return None;
    }
    leaf_self_check_scripts_intact(cwd, segment).then(|| inner.to_owned())
}

/// Whether `segment` is a python run of one of the worktree's own scripts judged here. One not
/// admitted above (copy differs from the main checkout's, or options not plain) must not fall back
/// to the confinement rule, which sees a script inside the workspace.
pub(super) fn runs_own_script(segment: &str, cwd: Option<&Path>) -> bool {
    let Some(cwd) = cwd else {
        return false;
    };
    let Some((program, rest)) = split_first_token(segment) else {
        return false;
    };
    let Some((script, _)) = split_first_token(rest) else {
        return false;
    };
    is_python(&program)
        && (is_own_script(&script, cwd, "heavy.py")
            || is_own_script(&script, cwd, "check_invariants.py")
            || is_tree_script_absent_from_main_checkout(&script, cwd)
            || runs_a_rewritten_route_index_gate(segment, cwd)
            // The plain trusted form was admitted before this is asked, so any line left naming
            // the fixer is refused.
            || names_own_script(segment, cwd, "fix_module_map.py"))
}

/// Whether any word of the line is the worktree's `scripts/<name>`, wherever it stands.
fn names_own_script(segment: &str, cwd: &Path, name: &str) -> bool {
    shell_words(segment)
        .iter()
        .any(|word| is_own_script(word, cwd, name))
}

/// Whether a python line names the worktree's route index gate while that copy cannot be trusted,
/// wherever on the line it stands (`python -u scripts/route_index_gate.py`).
fn runs_a_rewritten_route_index_gate(segment: &str, cwd: &Path) -> bool {
    names_own_script(segment, cwd, "route_index_gate.py") && !route_index_gate_intact(segment, cwd)
}

/// The comparison picks the scripts by the names the line spells, so a spelling that hides the name
/// (quotes inside it, other case) is not trusted.
fn route_index_gate_intact(segment: &str, cwd: &Path) -> bool {
    segment.contains("route_index_gate.py") && leaf_self_check_scripts_intact(cwd, segment)
}

/// `python scripts/route_index_gate.py`, alone or with `--write`, the script being the worktree's
/// own copy and unmodified. It writes only `core/src/route_index/generated*`.
pub(super) fn is_own_route_index_run(segment: &str, cwd: Option<&Path>) -> bool {
    let Some(cwd) = cwd else {
        return false;
    };
    let words = shell_words(segment);
    let (py, script) = match words.as_slice() {
        [py, script] => (py, script),
        [py, script, flag] if flag == "--write" => (py, script),
        _ => return false,
    };
    is_python(py)
        && is_own_script(script, cwd, "route_index_gate.py")
        && route_index_gate_intact(segment, cwd)
}

/// `python scripts/fix_module_map.py` and nothing else on the line (it takes no arguments), while
/// it, the checker it loads at run time and the broker match the main checkout's. It rewrites only
/// `core/MODULE_MAP.md`. The comparison picks the scripts by the names the line spells, so a
/// spelling that hides the name is not trusted.
pub(super) fn is_own_module_map_fix(segment: &str, cwd: Option<&Path>) -> bool {
    let Some(cwd) = cwd else {
        return false;
    };
    let words = shell_words(segment);
    matches!(words.as_slice(), [py, script] if is_python(py) && is_own_script(script, cwd, "fix_module_map.py"))
        && segment.contains("fix_module_map.py")
        && leaf_self_check_scripts_intact(cwd, segment)
}

/// Whether `script` lies under the worktree's `scripts/` but the same relative path does not exist
/// under the main checkout's `scripts/`: a script the leaf could have written itself, which
/// confinement must not wave through for pointing inside the workspace. A leaf cannot write to the
/// main checkout, so a script present there is the project's own. An unresolved main checkout
/// fails safe (the script counts as absent).
fn is_tree_script_absent_from_main_checkout(script: &str, cwd: &Path) -> bool {
    let Some(tree) = cwd.ancestors().find(|a| a.join(".git").exists()) else {
        return false;
    };
    let dir = fold_for_containment(&normalize_path(
        &format!("{}/scripts/", tree.to_string_lossy()),
        None,
    ));
    let resolved = normalize_path(script, Some(cwd));
    if !fold_for_containment(&resolved).starts_with(&dir) {
        return false;
    }
    let Some(relative) = resolved.get(dir.len()..).filter(|r| !r.is_empty()) else {
        return true;
    };
    match main_checkout_of(cwd) {
        Some(main) => !Path::new(&main).join("scripts").join(relative).is_file(),
        None => true,
    }
}

/// Whether `segment` is a `git fetch` (after an optional `-C <dir>`), whatever its arguments.
pub(super) fn is_git_fetch(segment: &str) -> bool {
    let words = shell_words(segment);
    let strs: Vec<&str> = words.iter().map(String::as_str).collect();
    matches!(
        strs.as_slice(),
        ["git", "fetch", ..] | ["git", "-C", _, "fetch", ..]
    )
}

/// `python scripts/check_invariants.py` and nothing else on the line, the script being the
/// worktree's own copy and unmodified (see `own_heavy_inner`).
pub(super) fn is_own_invariants_run(segment: &str, cwd: Option<&Path>) -> bool {
    let Some(cwd) = cwd else {
        return false;
    };
    let words = shell_words(segment);
    matches!(words.as_slice(), [py, script] if is_python(py) && is_own_script(script, cwd, "check_invariants.py"))
        && leaf_self_check_scripts_intact(cwd, segment)
}

/// The tail a leaf prints after a broker call: `echo "exit ${PIPESTATUS[0]}"`, `echo rc=$?`.
pub(super) fn is_status_echo(segment: &str) -> bool {
    let words = shell_words(segment);
    match words.as_slice() {
        [echo, text] if echo == "echo" => matches!(
            text.as_str(),
            "exit ${PIPESTATUS[0]}" | "exit $?" | "rc=$?" | "rc=${PIPESTATUS[0]}" | "exit=$?"
        ),
        _ => false,
    }
}

// ---------------------------------------------------------------------------------------------
// Redirects into the workspace.
// ---------------------------------------------------------------------------------------------

/// The raw whitespace-separated tokens of `text`, quotes respected and kept. `None` when a quote
/// never closes.
fn raw_tokens(text: &str) -> Option<Vec<String>> {
    let mut tokens = Vec::new();
    let mut current = String::new();
    let mut quote: Option<char> = None;
    let mut escaped = false;
    for ch in text.chars() {
        if escaped {
            current.push(ch);
            escaped = false;
            continue;
        }
        match quote {
            Some(q) => {
                current.push(ch);
                if ch == q {
                    quote = None;
                } else if ch == '\\' && q == '"' {
                    escaped = true;
                }
            }
            None if ch == '\\' => {
                current.push(ch);
                escaped = true;
            }
            None if ch == '"' || ch == '\'' => {
                current.push(ch);
                quote = Some(ch);
            }
            None if ch.is_whitespace() => {
                if !current.is_empty() {
                    tokens.push(std::mem::take(&mut current));
                }
            }
            None => current.push(ch),
        }
    }
    if quote.is_some() {
        return None;
    }
    if !current.is_empty() {
        tokens.push(current);
    }
    Some(tokens)
}

/// `Some(rest)` when `segment` redirects output to files and every such target is one the Write
/// chain accepts: `rest` is the command with those redirects cut off, to be judged on its own.
/// `None` when it has no file redirect, a target that is refused, an input redirect or a redirect
/// without a command.
pub(super) fn without_inside_redirects(
    segment: &str,
    cwd: Option<&Path>,
    rules: &crate::project::policy::ShellRules,
) -> Option<String> {
    let cwd = cwd?;
    let tokens = raw_tokens(segment)?;
    let mut kept: Vec<&str> = Vec::new();
    let mut removed = 0usize;
    let mut at = 0;
    while at < tokens.len() {
        let token = tokens[at].as_str();
        at += 1;
        let digits = token.len() - token.trim_start_matches(|c: char| c.is_ascii_digit()).len();
        let after_fd = &token[digits..];
        // An input redirect is never part of the shapes admitted here.
        if !token.starts_with(['"', '\'']) && token.contains('<') {
            return None;
        }
        let Some(operator_end) = after_fd
            .starts_with(">>")
            .then_some(2)
            .or_else(|| after_fd.starts_with('>').then_some(1))
            .filter(|_| digits <= 1)
        else {
            kept.push(token);
            continue;
        };
        let attached = &after_fd[operator_end..];
        if attached.starts_with('&') {
            // `2>&1` joins two streams; `redirects_a_file` already lets it through.
            kept.push(token);
            continue;
        }
        let target_raw = if attached.is_empty() {
            let next = tokens.get(at)?;
            at += 1;
            next.as_str()
        } else {
            attached
        };
        if target_raw.starts_with(['>', '|', '&', '<']) {
            return None;
        }
        let target = match shell_words(target_raw).as_slice() {
            [one] => one.clone(),
            _ => return None,
        };
        if !write_target_ok(&target, cwd, rules) {
            return None;
        }
        removed += 1;
    }
    // One file target per command: a second `>` is how a line hides a write behind the first.
    (removed == 1 && !kept.is_empty()).then(|| kept.join(" "))
}

// ---------------------------------------------------------------------------------------------
// `sed -i` with several plain scripts, and python that stays in the workspace.
// ---------------------------------------------------------------------------------------------

/// A shell edit judged for a tree node: `Some(segment verdict)` when the shape is one this file
/// names and every file it writes clears `write_target_ok` (or, for python, the body stays inside
/// the workspace). POSIX with a workspace only.
pub(super) fn edit_verdict(
    command: &str,
    segment: &str,
    cwd: Option<&Path>,
    rules: &crate::project::policy::ShellRules,
    shell: crate::command_reader::Shell,
) -> Option<Segment> {
    let cwd = cwd?;
    if !matches!(shell, crate::command_reader::Shell::Posix)
        || has_ansi_c_or_locale_quote_outside_body(segment, command)
    {
        return None;
    }
    if segment.contains("<<") {
        let (words, body, quoted) = heredoc_parts(segment, command)?;
        let plain = match words.as_slice() {
            [py] => is_python(py),
            [py, dash] => is_python(py) && (dash == "-" || dash == "-u"),
            _ => false,
        };
        let expands = !quoted && body.contains(['$', '`']);
        return (plain && !expands && python_body_stays_inside(&body)).then_some(Segment::Confined);
    }
    let words = shell_words(segment);
    match words.first().map(String::as_str)? {
        "sed" => {
            let in_place = words[1..].iter().any(|word| {
                word == "--in-place"
                    || word.starts_with("--in-place=")
                    || word.starts_with("-i")
                    || (word.starts_with('-') && !word.starts_with("--") && word.contains('i'))
            });
            let refused = || {
                Segment::Unrecognized(format!(
                    "`{segment}` edits files in place with a script or target a node may not use"
                ))
            };
            match sed_files(&words) {
                Some(files) if files.iter().all(|path| write_target_ok(path, cwd, rules)) => {
                    Some(Segment::ReadLocal)
                }
                // A non-plain in-place edit must not fall back to confinement, which reads
                // `s/a/b/e` or `-f script` as a path inside.
                _ if in_place => Some(refused()),
                _ => None,
            }
        }
        program if is_python(program) => {
            let code = match words.as_slice() {
                [_, flag, code] if flag == "-c" => code,
                [_, unbuffered, flag, code] if unbuffered == "-u" && flag == "-c" => code,
                _ => return None,
            };
            (!code.contains(['$', '`']) && python_body_stays_inside(code))
                .then_some(Segment::Confined)
        }
        _ => None,
    }
}

/// `sed -i [-E|-r|-n] (-e <script>)* [<script>] <file>...` with every script a plain `s`, `d` or `p`
/// command, optionally addressed. The files it rewrites, or `None` for any other shape.
fn sed_files(words: &[String]) -> Option<Vec<String>> {
    let mut in_place = false;
    let mut scripts: Vec<&str> = Vec::new();
    let mut files = Vec::new();
    let mut at = 1;
    while at < words.len() {
        let word = words[at].as_str();
        at += 1;
        if files.is_empty() && (word == "-i" || word == "--in-place") {
            in_place = true;
        } else if files.is_empty() && matches!(word, "-E" | "-r" | "-n") {
        } else if files.is_empty() && word == "-e" {
            scripts.push(words.get(at)?);
            at += 1;
        } else if word.starts_with('-') {
            return None;
        } else if scripts.is_empty() {
            scripts.push(word);
        } else {
            files.push(word.to_owned());
        }
    }
    (in_place && !files.is_empty() && scripts.iter().all(|s| sed_script_is_plain(s)))
        .then_some(files)
}

/// PURE: a sed script made only of `s/../../flags`, `d` and `p` commands, each with an optional
/// address (`12`, `$`, `/re/`, and a `,`-range of two), separated by `;` or newlines. Never `e`,
/// `w`, `r` or a flag that runs or writes something.
fn sed_script_is_plain(script: &str) -> bool {
    let chars: Vec<char> = script.chars().collect();
    let mut at = 0;
    // Index just past the closing `delim`, skipping backslash escapes.
    let close = |from: usize, delim: char| -> Option<usize> {
        let mut i = from;
        while i < chars.len() {
            if chars[i] == '\\' {
                i += 2;
            } else if chars[i] == delim {
                return Some(i + 1);
            } else {
                i += 1;
            }
        }
        None
    };
    let address = |from: usize| -> Option<usize> {
        match chars.get(from)? {
            '$' => Some(from + 1),
            c if c.is_ascii_digit() => {
                let mut i = from;
                while chars.get(i).is_some_and(char::is_ascii_digit) {
                    i += 1;
                }
                Some(i)
            }
            '/' => close(from + 1, '/'),
            _ => None,
        }
    };
    let mut commands = 0;
    loop {
        while chars
            .get(at)
            .is_some_and(|c| c.is_whitespace() || *c == ';')
        {
            at += 1;
        }
        if at >= chars.len() {
            return commands > 0;
        }
        if let Some(end) = address(at) {
            at = end;
            if chars.get(at) == Some(&',') {
                let Some(end) = address(at + 1) else {
                    return false;
                };
                at = end;
            }
        }
        if chars.get(at) == Some(&'!') {
            at += 1;
        }
        match chars.get(at) {
            Some('d' | 'p') => at += 1,
            Some('s') => {
                let Some(&delim) = chars.get(at + 1) else {
                    return false;
                };
                if delim.is_alphanumeric() || delim.is_whitespace() || matches!(delim, '\\' | ';') {
                    return false;
                }
                let Some(end) = close(at + 2, delim).and_then(|end| close(end, delim)) else {
                    return false;
                };
                at = end;
                while chars
                    .get(at)
                    .is_some_and(|c| matches!(c, 'g' | 'p' | 'I' | 'i') || c.is_ascii_digit())
                {
                    at += 1;
                }
            }
            _ => return false,
        }
        commands += 1;
        match chars.get(at) {
            None => return true,
            Some(c) if c.is_whitespace() || *c == ';' => {}
            Some(_) => return false,
        }
    }
}

/// Words a script run by a node may not contain: the network, a child process, the environment,
/// dynamic code and every place the node's own governance lives.
const PYTHON_NODE_FORBIDDEN: &[&str] = &[
    "socket",
    "urllib",
    "http",
    "requests",
    "ftplib",
    "smtplib",
    "telnet",
    "subprocess",
    "os.system",
    "os.popen",
    "os.exec",
    "os.spawn",
    "os.chdir",
    "import pty",
    "ctypes",
    "importlib",
    "__import__",
    "eval(",
    "exec(",
    "compile(",
    "environ",
    "getenv",
    "expanduser",
    "home(",
    "rmtree",
    ".nucleos",
    ".claude",
    ".githooks",
    ".cargo",
    ".ssh",
    ".aws",
    ".git/",
    ".git\"",
    ".git'",
    "../",
    "..\\",
];

/// Whether a python program's text keeps to the workspace: none of `PYTHON_NODE_FORBIDDEN`, and no
/// quoted literal that is an absolute path, a home path or a drive path. What it opens relative to
/// its working directory is left to the file-system fence.
fn python_body_stays_inside(code: &str) -> bool {
    if code.trim().is_empty() || PYTHON_NODE_FORBIDDEN.iter().any(|word| code.contains(word)) {
        return false;
    }
    let chars: Vec<char> = code.chars().collect();
    for (at, ch) in chars.iter().enumerate() {
        if !matches!(ch, '"' | '\'') {
            continue;
        }
        let (first, second) = (chars.get(at + 1), chars.get(at + 2));
        let rooted = match (first, second) {
            (Some('/'), Some(c)) => c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '~'),
            (Some('~'), _) => true,
            (Some(drive), Some(':')) if drive.is_ascii_alphabetic() => {
                matches!(chars.get(at + 3), Some('/' | '\\'))
            }
            (Some('\\'), Some('\\')) => true,
            _ => false,
        };
        if rooted {
            return false;
        }
    }
    true
}

// ---------------------------------------------------------------------------------------------
// `git fetch`.
// ---------------------------------------------------------------------------------------------

/// `git [-C <dir inside the workspace>] fetch [flags] [<remote> [<branch>...]]`: a named remote and
/// plain branch names, no refspec (`a:b` and `+a` move local branches), no URL, no path, no
/// `--upload-pack`. It updates remote-tracking refs and the object store, nothing in the tree.
pub(super) fn is_plain_git_fetch(segment: &str, cwd: Option<&Path>) -> bool {
    let words = shell_words(segment);
    let mut rest: &[String] = &words;
    let [git, tail @ ..] = rest else {
        return false;
    };
    if git != "git" {
        return false;
    }
    rest = tail;
    if let [flag, dir, tail @ ..] = rest
        && flag == "-C"
    {
        let Some(cwd) = cwd else {
            return false;
        };
        if dir.contains(['$', '%', '`', '~', '*', '?']) || dir.starts_with('-') {
            return false;
        }
        let workspace = fold_for_containment(&normalize_path(&cwd.to_string_lossy(), None));
        let resolved = fold_for_containment(&normalize_path(dir, Some(cwd)));
        if !super::area::inside(&resolved, &workspace) {
            return false;
        }
        rest = tail;
    }
    let [fetch, args @ ..] = rest else {
        return false;
    };
    if fetch != "fetch" {
        return false;
    }
    let name = |word: &str| {
        word.chars()
            .next()
            .is_some_and(|c| c.is_ascii_alphanumeric() || c == '_')
            && !word.contains("..")
            && word
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '/' | '-'))
    };
    args.iter().all(|word| {
        matches!(
            word.as_str(),
            "--prune" | "-p" | "--all" | "--tags" | "-t" | "--no-tags" | "--quiet" | "-q" | "-v"
        ) || word
            .strip_prefix("--depth=")
            .is_some_and(|n| !n.is_empty() && n.chars().all(|c| c.is_ascii_digit()))
            || (!word.starts_with('-') && name(word))
    })
}

// ---------------------------------------------------------------------------------------------
// `$(git merge-base A B)` inside a read-only git line.
// ---------------------------------------------------------------------------------------------

/// Whether a segment the classifier allowed, that holds an unquoted command substitution, may keep
/// the allow: it is a read-only git line, and every substitution on the whole `command` only looks
/// up a ref (`git merge-base`, `git rev-parse`) with plain words, so what it hands back is one
/// object name or ref name and never a flag.
pub(super) fn substitution_is_a_ref_lookup(command: &str, segment: &str) -> bool {
    if command.contains('`') {
        return false;
    }
    let words = shell_words(segment);
    let reads = matches!(words.as_slice(), [git, sub, ..] if git == "git"
        && matches!(sub.as_str(), "diff" | "log" | "show" | "rev-parse" | "rev-list" | "merge-base" | "status" | "diff-tree" | "cherry"));
    let outside = segment.replace(crate::command_reader::SUBSTITUTION_PLACEHOLDER, "");
    if !reads || outside.contains('$') {
        return false;
    }
    let mut rest = command;
    let mut seen = 0;
    while let Some(at) = rest.find("$(") {
        let after = &rest[at + 2..];
        let Some(end) = after.find(')') else {
            return false;
        };
        let inner = &after[..end];
        let plain = inner.chars().all(|c| {
            c.is_ascii_alphanumeric() || matches!(c, ' ' | '-' | '_' | '.' | '/' | '~' | '^' | '@')
        });
        let lookup = inner.starts_with("git merge-base ") || inner.starts_with("git rev-parse ");
        if !plain || !lookup {
            return false;
        }
        seen += 1;
        rest = &after[end + 1..];
    }
    seen > 0
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// A worktree whose `.git` file points into a main checkout, both holding the same broker
    /// scripts. Returns the temp root and the worktree.
    fn fixture(name: &str) -> (std::path::PathBuf, std::path::PathBuf) {
        let dir = std::env::temp_dir().join(format!("node-allows-{name}-{}", std::process::id()));
        let (main, tree) = (dir.join("main"), dir.join("tree"));
        let gitdir = main.join(".git").join("worktrees").join("t");
        for sub in [main.join("scripts"), tree.join("scripts"), gitdir.clone()] {
            std::fs::create_dir_all(sub).unwrap();
        }
        let gitdir_text = gitdir.to_string_lossy().replace('\\', "/");
        std::fs::write(tree.join(".git"), format!("gitdir: {gitdir_text}\n")).unwrap();
        for root in [&main, &tree] {
            std::fs::write(root.join("scripts/heavy.py"), "broker").unwrap();
            std::fs::write(root.join("scripts/check_invariants.py"), "check").unwrap();
        }
        (dir, tree)
    }

    fn judge(tree: &Path, command: &str, unrecognized: Unrecognized) -> (String, &'static str) {
        let rules = crate::project::policy::ShellRules {
            allow: Vec::new(),
            deny: Vec::new(),
            deny_writes: Vec::new(),
        };
        let verdict = super::super::classify(
            "Bash",
            &json!({ "command": command }),
            Some(tree),
            &crate::integrations::github::Policy::empty(),
            &rules,
            unrecognized,
        );
        (verdict.decision.decision, verdict.action_class)
    }

    fn allowed(tree: &Path, command: &str) {
        let (decision, class) = judge(tree, command, Unrecognized::TreeNode);
        assert_eq!(decision, "allow", "{command} -> {class}");
    }

    fn refused(tree: &Path, command: &str) {
        let (decision, class) = judge(tree, command, Unrecognized::TreeNode);
        assert_ne!(decision, "allow", "{command} -> {class}");
    }

    /// Every shape a node is let through is still asked about for anybody else.
    fn asked_of_everyone_else(tree: &Path, command: &str) {
        for who in [Unrecognized::AsksAPerson, Unrecognized::MayBeConfined] {
            let (decision, class) = judge(tree, command, who);
            assert_ne!(decision, "allow", "{command} -> {class}");
        }
    }

    #[test]
    fn the_nodes_own_broker_runs_while_it_matches_the_main_checkouts() {
        let (dir, tree) = fixture("broker");
        for command in [
            "python scripts/heavy.py -- cargo fmt -p core",
            "python scripts/heavy.py -- cargo fmt -p core 2>&1",
            "python scripts/heavy.py --agent leaf-$N -- cargo fmt -p core 2>&1",
            "python scripts/heavy.py --agent leaf-${N} --prio 3 -- cargo fmt -p core",
            "python scripts/heavy.py -- python scripts/check_invariants.py 2>&1",
            "python scripts/check_invariants.py",
            "python scripts/heavy.py -- cargo fmt -p core 2>&1 | tail -5; echo \"exit ${PIPESTATUS[0]}\"",
            "cd . && python scripts/heavy.py -- cargo fmt -p core",
        ] {
            allowed(&tree, command);
        }
        // `MayBeConfined` already allows any script in the workspace, so only an interactive
        // session is asked.
        let (decision, class) = judge(
            &tree,
            "python scripts/heavy.py -- cargo fmt -p core",
            Unrecognized::AsksAPerson,
        );
        assert_ne!(decision, "allow", "{class}");
        for command in [
            "python scripts/heavy.py -- python scripts/other.py",
            "python scripts/heavy.py --agent $(id) -- cargo fmt -p core",
            "python scripts/heavy.py --agent leaf-$N;x -- cargo fmt -p core",
            "python scripts/check_invariants.py --fix",
            "python scripts/heavy.py -- cargo fmt -p core; echo $(id)",
        ] {
            refused(&tree, command);
        }
        // A rewritten script is the reason the unwrap was ever limited to the main checkout.
        std::fs::write(tree.join("scripts/heavy.py"), "rewritten").unwrap();
        refused(&tree, "python scripts/heavy.py -- cargo fmt -p core");
        std::fs::write(tree.join("scripts/heavy.py"), "broker").unwrap();
        std::fs::write(tree.join("scripts/check_invariants.py"), "rewritten").unwrap();
        refused(&tree, "python scripts/check_invariants.py");
        refused(
            &tree,
            "python scripts/heavy.py -- python scripts/check_invariants.py",
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// Ticket #569: the only fix for a drifted route index is the gate's own `--write`.
    #[test]
    fn the_route_index_gate_runs_while_it_matches_the_main_checkouts() {
        let (dir, tree) = fixture("route-index");
        for root in [&dir.join("main"), &tree] {
            std::fs::write(root.join("scripts/route_index_gate.py"), "gate").unwrap();
        }
        let bare = [
            "python scripts/route_index_gate.py",
            "python scripts/route_index_gate.py --write",
        ];
        let wrapped = [
            "python scripts/heavy.py python scripts/route_index_gate.py",
            "python scripts/heavy.py -- python scripts/route_index_gate.py --write",
            "python scripts/heavy.py --agent leaf-x -- python scripts/route_index_gate.py --write 2>&1",
            "python scripts/heavy.py --agent leaf-x python scripts/route_index_gate.py --write",
        ];
        for command in bare.iter().chain(&wrapped) {
            allowed(&tree, command);
        }
        for command in bare.iter().chain(&wrapped) {
            let (decision, class) = judge(&tree, command, Unrecognized::AsksAPerson);
            assert_ne!(decision, "allow", "{command} -> {class}");
        }
        for command in [
            "python scripts/heavy.py -- python scripts/route_index_gate.py --self-test",
            "python scripts/heavy.py -- python scripts/route_index_gate.py --write extra",
            "python scripts/heavy.py -- python scripts/other.py --write",
        ] {
            refused(&tree, command);
        }
        let rewritten = [
            "python scripts/route_index_gate.py --self-test",
            "python -u scripts/route_index_gate.py --write",
        ];
        std::fs::write(tree.join("scripts/route_index_gate.py"), "rewritten").unwrap();
        for command in bare.iter().chain(&wrapped).chain(&rewritten) {
            refused(&tree, command);
        }
        std::fs::write(tree.join("scripts/route_index_gate.py"), "gate").unwrap();
        std::fs::write(tree.join("scripts/heavy.py"), "rewritten").unwrap();
        for command in wrapped {
            refused(&tree, command);
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// `fix_module_map.py` loads `check_invariants.py`, so both are compared.
    #[test]
    fn the_module_map_fixer_runs_while_it_and_the_checker_match_the_main_checkouts() {
        let (dir, tree) = fixture("module-map");
        for root in [&dir.join("main"), &tree] {
            std::fs::write(root.join("scripts/fix_module_map.py"), "fixer").unwrap();
        }
        let bare = [
            "python scripts/fix_module_map.py",
            "python scripts/fix_module_map.py 2>&1",
        ];
        let wrapped = [
            "python scripts/heavy.py -- python scripts/fix_module_map.py",
            "python scripts/heavy.py --agent leaf-x -- python scripts/fix_module_map.py 2>&1",
            "python scripts/heavy.py --agent leaf-x python scripts/fix_module_map.py",
        ];
        for command in bare.iter().chain(&wrapped) {
            allowed(&tree, command);
            let (decision, class) = judge(&tree, command, Unrecognized::AsksAPerson);
            assert_ne!(decision, "allow", "{command} -> {class}");
        }
        let odd = [
            "python -u scripts/fix_module_map.py",
            "python scripts/fix_module_map.py --fix",
            "python scripts/fix_module_map.py extra",
            "python scripts/heavy.py -- python -u scripts/fix_module_map.py",
            "python scripts/heavy.py -- python scripts/fix_module_map.py --write",
        ];
        for command in odd {
            refused(&tree, command);
        }
        for (script, original) in [
            ("scripts/fix_module_map.py", "fixer"),
            ("scripts/check_invariants.py", "check"),
        ] {
            std::fs::write(tree.join(script), "rewritten").unwrap();
            for command in bare.iter().chain(&wrapped).chain(&odd) {
                refused(&tree, command);
            }
            std::fs::write(tree.join(script), original).unwrap();
        }
        std::fs::write(tree.join("scripts/heavy.py"), "rewritten").unwrap();
        for command in wrapped {
            refused(&tree, command);
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// A prompt that orders a node to run a script the gate refuses leaves the node stuck. The
    /// names are read from the prompt texts themselves.
    #[test]
    fn every_script_the_node_prompts_name_is_admitted() {
        let prompts = [
            crate::tree_job::autonomy_rules::AUTONOMY_RULES,
            crate::tree_job::node_run::FORMAT_RULES,
        ];
        let mut names = std::collections::BTreeSet::new();
        for prompt in prompts {
            for tail in prompt.split("scripts/").skip(1) {
                let stem: String = tail
                    .chars()
                    .take_while(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == '-')
                    .collect();
                if tail[stem.len()..].starts_with(".py") {
                    names.insert(format!("{stem}.py"));
                }
            }
        }
        assert!(names.contains("fix_module_map.py"), "{names:?}");
        let (dir, tree) = fixture("prompt-scripts");
        for root in [&dir.join("main"), &tree] {
            for name in &names {
                std::fs::write(root.join("scripts").join(name), "same").unwrap();
            }
        }
        for name in &names {
            // The broker only runs something wrapped; the route index gate is told with `--write`.
            if name == "heavy.py" {
                allowed(&tree, "python scripts/heavy.py -- cargo fmt -p core");
                continue;
            }
            let mut command = format!("python scripts/{name}");
            if name == "route_index_gate.py" {
                command.push_str(" --write");
            }
            allowed(&tree, &command);
            allowed(&tree, &format!("python scripts/heavy.py -- {command}"));
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// Ticket #566: the main checkout sat on a branch that changed `heavy_watch.py`, a script the
    /// broker never imports, and every node's self-check was refused as unrecognized.
    #[test]
    fn a_script_the_broker_never_imports_may_differ_from_the_main_checkouts() {
        let (dir, tree) = fixture("unimported");
        let command = "python scripts/heavy.py --agent leaf-x -- cargo fmt -p nucleos-core";
        let broker = "def main():\n    if True: import heavy_cache  # type: ignore\n";
        let cache = "def f():\n    from heavy_failfirst import g\n";
        let failfirst = "import os\n";
        for root in [&dir.join("main"), &tree] {
            std::fs::write(root.join("scripts/heavy.py"), broker).unwrap();
            std::fs::write(root.join("scripts/heavy_cache.py"), cache).unwrap();
            std::fs::write(root.join("scripts/heavy_failfirst.py"), failfirst).unwrap();
            std::fs::write(root.join("scripts/heavy_watch.py"), "import heavy\n").unwrap();
        }
        std::fs::write(dir.join("main/scripts/heavy_watch.py"), "moved on\n").unwrap();
        std::fs::write(dir.join("main/scripts/heavy_new.py"), "only in main\n").unwrap();
        allowed(&tree, command);
        for (imported, original) in [
            ("scripts/heavy_cache.py", cache),
            ("scripts/heavy_failfirst.py", failfirst),
        ] {
            std::fs::write(tree.join(imported), "rewritten").unwrap();
            refused(&tree, command);
            std::fs::remove_file(tree.join(imported)).unwrap();
            refused(&tree, command);
            std::fs::write(tree.join(imported), original).unwrap();
        }
        allowed(&tree, command);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_redirect_into_the_workspace_is_judged_as_the_command_it_follows() {
        let (dir, tree) = fixture("redirect");
        for command in [
            "echo hi > notes.txt",
            "echo hi >> notes.txt",
            "cat a.txt > b.txt",
            "git diff > out.diff 2>&1",
            "git log --oneline -5 >out.txt",
            "git show HEAD 2>&1 > out/show.txt",
        ] {
            allowed(&tree, command);
        }
        asked_of_everyone_else(&tree, "echo hi > notes.txt");
        for command in [
            "echo hi > ../outside.txt",
            "echo hi > /etc/passwd",
            "echo hi > .claude/settings.json",
            "echo hi > .git/config",
            "echo hi > Cargo.toml",
            "echo hi > $HOME/x",
            "echo hi > a.txt < b.txt",
            "> a.txt",
            "echo hi > a.txt > b.txt",
            "echo '>' > a.txt > ../b.txt",
            "curl http://x > a.txt",
        ] {
            refused(&tree, command);
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn sed_in_place_takes_plain_scripts_for_files_inside_the_workspace() {
        let (dir, tree) = fixture("sed");
        for command in [
            "sed -i -e 's/a/b/' -e '/x/d' src/a.rs",
            "sed -i '5,9d' src/a.rs",
            "sed -i 's/a/b/;s/c/d/g' src/a.rs src/b.rs",
            "sed -i -E '/^#/d' notes.md",
        ] {
            allowed(&tree, command);
        }
        asked_of_everyone_else(&tree, "sed -i -e 's/a/b/' -e '/x/d' src/a.rs");
        for command in [
            "sed -i 's/a/b/e' src/a.rs",
            "sed -i 'w out.txt' src/a.rs",
            "sed -i 's/a/b/w out.txt' src/a.rs",
            "sed -i 's/a/b/' ../a.rs",
            "sed -i -f script.sed src/a.rs",
            "sed -i 's/a/b/;s/c/d/' .claude/hooks/x.py",
            "sed -i.bak 's/a/b/;p' src/a.rs",
            "sed -i 'r /etc/passwd' src/a.rs",
        ] {
            refused(&tree, command);
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn python_stays_in_the_workspace_for_a_node() {
        let (dir, tree) = fixture("python");
        let heredoc = |body: &str| format!("python3 - <<'EOF'\n{body}\nEOF");
        for command in [
            heredoc(
                "p = \"src/a.rs\"\ntext = open(p).read().replace(\"a\", \"b\")\nopen(p, \"w\").write(text)",
            ),
            heredoc("import re\nprint(re.sub(r'x$', 'y', open('a.txt').read()))"),
            "python -c \"print(open('a.rs').read())\"".to_owned(),
        ] {
            allowed(&tree, &command);
        }
        asked_of_everyone_else(&tree, "python -c \"print(open('a.rs').read())\"");
        for command in [
            heredoc("import subprocess\nsubprocess.run(['ls'])"),
            heredoc("open(\"/etc/passwd\").read()"),
            heredoc("open(\"../x\").read()"),
            heredoc("import urllib.request"),
            heredoc("import os\nprint(os.environ)"),
            heredoc("open('.claude/settings.json', 'w')"),
            "python3 - <<EOF\nprint(\"$HOME\")\nEOF".to_owned(),
            "python -c \"print($HOME)\"".to_owned(),
            "python -c \"import os; os.system('x')\"".to_owned(),
            "python script.py".to_owned(),
        ] {
            refused(&tree, &command);
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn git_fetch_of_a_named_remote_is_the_only_network_a_node_gets() {
        let (dir, tree) = fixture("fetch");
        for command in [
            "git fetch origin",
            "git fetch origin master",
            "git fetch --prune",
            "git fetch --all --tags",
            "git -C . fetch origin",
            "cd . && git fetch origin 2>&1 | tail -3",
        ] {
            allowed(&tree, command);
        }
        asked_of_everyone_else(&tree, "git fetch origin");
        for command in [
            "git fetch origin master:master",
            "git fetch origin +master",
            "git fetch https://example.com/a/b.git",
            "git fetch ./elsewhere",
            "git fetch ../elsewhere",
            "git fetch --upload-pack=x origin",
            "git -C /tmp/elsewhere fetch origin",
            "git fetch origin && git push origin master",
            "git push --force origin master",
            "git pull origin master",
        ] {
            refused(&tree, command);
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_ref_lookup_substitution_keeps_a_read_only_git_line_allowed() {
        let (dir, tree) = fixture("subst");
        for command in [
            "git diff $(git merge-base origin/master HEAD)..HEAD",
            "git log --oneline $(git merge-base origin/master HEAD)..HEAD",
            "git diff --stat $(git rev-parse HEAD~3) HEAD",
        ] {
            allowed(&tree, command);
        }
        asked_of_everyone_else(&tree, "git diff $(git merge-base origin/master HEAD)..HEAD");
        for command in [
            "git diff $(cat refs.txt)..HEAD",
            "git diff $(git merge-base a b; rm -rf x)..HEAD",
            "git diff $(git merge-base a b) $HOME",
            "grep x $(git merge-base a b)",
            "git diff `git merge-base a b`..HEAD",
            "git diff $(git merge-base $(cat f) b)..HEAD",
            "git diff $(git merge-base a b | head)..HEAD",
        ] {
            refused(&tree, command);
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn the_pure_shape_helpers_are_narrow() {
        assert!(only_simple_variables("--agent leaf-$N --prio ${P}"));
        assert!(!only_simple_variables("--agent $(id)"));
        assert!(!only_simple_variables("--agent ${N:-x}"));
        assert!(!only_simple_variables("--agent {a,b}"));
        assert!(!only_simple_variables("--agent $"));
        for script in [
            "s/a/b/",
            "s|a|b|g",
            "1d",
            "$d",
            "/x/d",
            "2,4p",
            "/a/,/b/d",
            "/x/!d",
            "s/a/b/;s/c/d/2",
        ] {
            assert!(sed_script_is_plain(script), "{script}");
        }
        for script in [
            "",
            "s/a/b/e",
            "s/a/b/w f",
            "w f",
            "e ls",
            "r f",
            "s/a/b",
            "s/a/b/;w f",
            "y/a/b/",
            "1,d",
        ] {
            assert!(!sed_script_is_plain(script), "{script}");
        }
        assert!(is_status_echo("echo \"exit ${PIPESTATUS[0]}\""));
        assert!(is_status_echo("echo rc=$?"));
        assert!(!is_status_echo("echo $HOME"));
        assert!(!is_status_echo("echo \"exit $(id)\""));
        assert!(python_body_stays_inside("print(1)\nx = \"/\".join(a)"));
        assert!(!python_body_stays_inside("open(\"C:/x\")"));
        assert!(!python_body_stays_inside("open('~/x')"));
        assert!(!python_body_stays_inside(""));
    }

    /// The Windows spelling of a leaf's self-check, behind the run wrapper Codex is told to type:
    /// the gate unwraps the wrapper, then the inner line is judged as the whole line.
    #[test]
    fn a_leaf_runs_fmt_and_the_invariant_checker_through_the_filter_wrapper() {
        use crate::engines::adapters::engine_facts::unwrapped_filter_run;
        let (dir, tree) = fixture("filter-wrapper");
        let exe = Path::new(r"C:\nucleos-dev\run\nucleos-core.exe");
        let root = Path::new(r"C:\Users\x\AppData\Local\nucleos\run-output");
        let log = r"C:\Users\x\AppData\Local\nucleos\run-output\7";
        let judged = |inner: &str| {
            let verdict = super::super::classify(
                "PowerShell",
                &json!({ "command": inner }),
                Some(&tree),
                &crate::integrations::github::Policy::empty(),
                &crate::project::policy::ShellRules::default(),
                Unrecognized::TreeNode,
            );
            (verdict.decision.decision, verdict.action_class)
        };
        for inner in [
            r"python scripts\heavy.py --agent leaf-x cargo fmt -p nucleos-core",
            r"python scripts\check_invariants.py",
        ] {
            let line = format!(
                r#"& 'C:\nucleos-dev\run\nucleos-core.exe' --filter-run --log '{log}' -- {inner}"#
            );
            let unwrapped = unwrapped_filter_run(&line, exe, root);
            assert_eq!(unwrapped.as_deref(), Some(inner), "{line}");
            let (decision, class) = judged(inner);
            assert_eq!(decision, "allow", "{inner} -> {class}");
        }
        // Control: the unwrap hands the inner line back, it does not vouch for it.
        let (decision, class) = judged(r"python scripts\heavy.py cargo publish");
        assert_ne!(decision, "allow", "{class}");
        let (decision, class) = judged(r"python scripts\evil.py");
        assert_ne!(decision, "allow", "{class}");
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
