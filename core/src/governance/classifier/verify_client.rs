//! Recognition of the daemon's own `--verify` client calls.

use super::*;

/// Whether `command` is exactly `nucleos-core --verify-ticket <digits>` or `nucleos-core --verify`,
/// each optionally followed by `--verify-wait <digits>` (and the `=` spellings of both flags).
///
/// Both ask the RUNNING daemon about a worktree or an existing ticket and print its verdict: they
/// never start a daemon, never submit anything the daemon would not accept from the session's own
/// worktree, and write nothing. Every other word after `nucleos-core` (`--land`, `--set-*`, a
/// second flag, a path) is left to the rest of the classifier, which asks a person.
///
/// The program word is the bare `nucleos-core` or the full path of THIS daemon's own executable
/// (`std::env::current_exe`), which is what the IDE box's `wait_with` names because the binary is
/// not on PATH; a double-quoted path may hold spaces. Any other path, even to a file with the same
/// name, is not the daemon and is left to the rest of the classifier.
///
/// `command` is the normalized (lower-cased) segment and `raw` the same segment as written: the
/// flags are read from the first, but a path is compared as written, since only Windows folds case.
pub(super) fn is_verify_client_call(command: &str, raw: &str) -> bool {
    fn digits(text: &str) -> bool {
        !text.is_empty() && text.bytes().all(|byte| byte.is_ascii_digit())
    }
    // The words below are decoded by `flag_words`, and the allow side never trusts a decoded
    // `$'...'` or `$"..."` word: refused here too, not only by the caller's shape guard.
    if has_ansi_c_or_locale_quote(command) || has_ansi_c_or_locale_quote(raw) {
        return false;
    }
    // PowerShell runs a quoted path with its call operator: `& "C:/x/nucleos-core.exe" --verify`.
    let command = command.trim_start().strip_prefix("& ").unwrap_or(command);
    let raw = raw.trim_start().strip_prefix("& ").unwrap_or(raw);
    let Some((program, arguments)) = split_program(command) else {
        return false;
    };
    let named_as_written = split_program(raw).is_some_and(|(word, _)| {
        is_daemon_exe(&word)
            || word
                .replace('\\', "/")
                .eq_ignore_ascii_case("c:/nucleos-dev/run/nucleos-core.exe")
    });
    if program != "nucleos-core" && !named_as_written {
        return false;
    }
    let words = flag_words(arguments);
    let mut rest: &[String] = &words;
    // The command proper: `--verify` (optionally `--full`), `--verify-ticket <n>` or
    // `--verify-ticket=<n>`.
    rest = match rest {
        [flag, full, tail @ ..] if flag == "--verify" && full == "--full" => tail,
        [flag, tail @ ..] if flag == "--verify" => tail,
        [flag, id, tail @ ..] if flag == "--verify-ticket" && digits(id) => tail,
        [flag, tail @ ..] if flag.strip_prefix("--verify-ticket=").is_some_and(digits) => tail,
        _ => return false,
    };
    // An optional wait limit, then nothing.
    match rest {
        [] => true,
        [flag, secs] => flag == "--verify-wait" && digits(secs),
        [flag] => flag.strip_prefix("--verify-wait=").is_some_and(digits),
        _ => false,
    }
}

/// PURE: the program word of `command` and the text after it. A word opening with a quote ends at
/// the next one of the same kind and must be followed by a space or the end; its backslashes are
/// kept as written, which `flag_words` would have eaten as escapes.
pub(super) fn split_program(command: &str) -> Option<(String, &str)> {
    let command = command.trim_start();
    if let Some(quote @ ('"' | '\'')) = command.chars().next() {
        let quoted = &command[1..];
        let end = quoted.find(quote)?;
        let rest = &quoted[end + 1..];
        if !(rest.is_empty() || rest.starts_with(char::is_whitespace)) {
            return None;
        }
        return Some((quoted[..end].to_owned(), rest));
    }
    let end = command.find(char::is_whitespace).unwrap_or(command.len());
    Some((command[..end].to_owned(), &command[end..]))
}

/// Whether `program`, as written in the command, names the running daemon's own executable.
pub(super) fn is_daemon_exe(program: &str) -> bool {
    std::env::current_exe().is_ok_and(|exe| same_executable(program, &exe.to_string_lossy()))
}

/// PURE: `program` is the path `exe`. Windows compares without case and with `/` for `\`, as the
/// file system does; elsewhere the paths must be identical, so a case-variant is not accepted.
pub(super) fn same_executable(program: &str, exe: &str) -> bool {
    if cfg!(windows) {
        let fold = |path: &str| path.replace('\\', "/").to_ascii_lowercase();
        !program.is_empty() && fold(program) == fold(exe)
    } else {
        !program.is_empty() && program == exe
    }
}
