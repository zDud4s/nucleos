//! Shell-text shape and output-safety predicates.

use super::*;

/// PURE: whether one command redirects to or from a FILE, as opposed to joining two streams.
///
/// Read per command, not per line: in `ls x 2>&1; echo y` the token is `2>&1;`, so segmentation
/// must come first. Anything but the exact `N>&M` shape counts (`> out.txt`, `2>>out.txt`,
/// `>&out.txt`), and so does `<`. `&>out.txt` never arrives here: the lone `&` refuses the line
/// one level up. Read outside quotes (as `has_shell_control`), so `git commit -m "a > b"` is not a
/// redirect.
pub(super) fn redirects_a_file(segment: &str) -> bool {
    let Some(masked) = crate::command_reader::without_quoted_text(segment) else {
        return true;
    };
    masked.contains('<')
        || masked
            .split_whitespace()
            .any(|token| token.contains('>') && !touches_no_file(token))
}

/// PURE: whether a redirect token names something that is not a file — another stream, or the bit
/// bucket. The only exceptions to "a `>` means a file write", because the TARGET is not a file.
pub(super) fn touches_no_file(token: &str) -> bool {
    is_fd_duplication(token) || discards_output(token)
}

/// PURE: whether a redirect throws its output away — `2>/dev/null`, `>NUL`.
///
/// Both spellings are the null device: `NUL` is reserved in every Windows directory, which also
/// makes `/dev/null` resolve to the device, so neither can create a file. The left side must be
/// empty or a descriptor number, as in `is_fd_duplication`: `foo>nul` has a program in its leading
/// part.
pub(super) fn discards_output(token: &str) -> bool {
    let Some(marker) = token.rfind('>') else {
        return false;
    };
    let (left, target) = token.split_at(marker);
    let target = target.trim_start_matches('>');
    let left = left.trim_end_matches('>');
    left.bytes().all(|byte| byte.is_ascii_digit())
        && (target.eq_ignore_ascii_case("/dev/null") || target.eq_ignore_ascii_case("nul"))
}

/// PURE: whether a token is a file-descriptor duplication — `2>&1`, `1>&2`, `2>&-`.
///
/// A NUMBER on the right points one stream at another; a WORD points at a file. `>&out.txt` and
/// `&>out.txt` must keep being refused, so both sides are checked and an empty left side fails.
pub(super) fn is_fd_duplication(token: &str) -> bool {
    let Some((left, right)) = token.split_once(">&") else {
        return false;
    };
    !left.is_empty()
        && left.bytes().all(|byte| byte.is_ascii_digit())
        && !right.is_empty()
        && (right == "-" || right.bytes().all(|byte| byte.is_ascii_digit()))
}

/// PURE: the same line with its stream joins and discards taken out, so nothing downstream sees a
/// `>` that was never going to reach a file.
///
/// A `>` glued to a filename (`2>out.txt`, `>&out.txt`) sits in a token that fails
/// `is_fd_duplication`, survives, and still refuses the line.
///
/// **The whitespace between tokens is copied through untouched**: `\n` and `\r` are statement
/// separators that `shell_segments` cuts on, and collapsing them would let a second command ride in
/// behind a safe leading token.
pub(super) fn strip_fd_duplications(command: &str) -> String {
    if !command.contains('>') {
        return command.to_owned();
    }
    let mut stripped = String::with_capacity(command.len());
    let mut rest = command;
    while !rest.is_empty() {
        let gap = rest
            .find(|character: char| !character.is_whitespace())
            .unwrap_or(rest.len());
        stripped.push_str(&rest[..gap]);
        rest = &rest[gap..];

        let token_end = rest.find(char::is_whitespace).unwrap_or(rest.len());
        let token = &rest[..token_end];
        if !touches_no_file(token) {
            stripped.push_str(token);
        }
        rest = &rest[token_end..];
    }
    stripped
}

/// PURE: the one form every command and every declared prefix is compared in — runs of whitespace
/// collapsed to a single ASCII space, both ends trimmed, ASCII letters folded to lower case.
///
/// It does THAT and nothing else: no quote handling, path work or tokenization. `project_policy`
/// pushes a person's declared prefix through it, so a surprise here is a surprise in a refusal.
///
/// The case fold is `to_ascii_lowercase`, so a non-ASCII capital survives it: `deny = "çurl"` does
/// not match `ÇURL http://x` even though both sides pass through this function. Accepted because:
///
/// 1. **A non-ASCII program name is not in the threat model.** Every program this daemon runs and
///    every entry on the compiled lists is ASCII.
/// 2. **`to_lowercase` would not close it either.** Windows case-insensitivity comes from NTFS's
///    uppercase table, not Unicode simple casing, so the wider fold has different misses.
/// 3. **Widening it would change the COMPILED path** (`matches_any_phrase`, `has_destructive_flags`,
///    `APPROVAL_COMMAND_PATTERNS`, `is_safe_command`, `shell_form_is_readable`), and `to_lowercase`
///    can change a string's byte LENGTH (`İ` becomes `i` + U+0307), moving a `starts_with` or
///    `contains` verdict.
///
/// Exposed rather than reimplemented so both sides share one fold.
pub fn normalize_command(command: &str) -> String {
    command
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_ascii_lowercase()
}

pub(super) fn matches_any_phrase(command: &str, patterns: &[&str]) -> bool {
    let padded = format!(" {command} ");
    patterns
        .iter()
        .any(|pattern| padded.contains(&format!(" {pattern} ")))
}

/// PURE: the program a token actually names, with its directory and `.exe` taken off.
///
/// Matching the whole token would let `/bin/rm -rf x` past a list that denies `rm -rf x`.
pub fn program_name(token: &str) -> &str {
    // A subshell `(rm`, `(Remove-Item`, `$(rm`, `@(ri` or script block `{rm` names the same
    // program; left on, the opener would hide it from every list.
    let token = token.trim_start_matches(['(', '{', '$', '@']);
    let base = token.rsplit(['/', '\\']).next().unwrap_or(token);
    base.strip_suffix(".exe").unwrap_or(base)
}

/// PURE: whether the arguments after an `rm` ask for a recursive force delete.
///
/// Accumulated across tokens, so `rm -r -f x` is denied like `rm -rf x` rather than falling
/// through to `pending_approval`.
pub(super) fn rm_deletes_recursively_and_forcibly(rest: &[&str]) -> bool {
    let (mut recursive, mut forced) = (false, false);
    for token in rest {
        let Some(flag) = token.strip_prefix('-') else {
            continue;
        };
        match flag.strip_prefix('-') {
            // A long option is a whole word, not a bag of letters: `--force` is not `-r -f`.
            Some(long) => {
                recursive |= long == "recursive";
                forced |= long == "force";
            }
            // A short cluster is a bag. `-R` is the real GNU spelling too, and the command has
            // already been lowercased, so both cases are the same character here.
            None => {
                recursive |= flag.contains('r');
                forced |= flag.contains('f');
            }
        }
    }
    recursive && forced
}

/// PURE: whether a token is `-Recurse` or `-Force` as PowerShell would read it.
///
/// PowerShell accepts any unambiguous prefix of a parameter name, so `Remove-Item -rec -fo` is
/// `-Recurse -Force` and an exact-name match never saw it. Matching by prefix over-matches on
/// purpose: a spelling PowerShell would itself reject as ambiguous is not one worth waving through.
pub(super) fn is_powershell_delete_switch(token: &str) -> bool {
    match token.strip_prefix('-') {
        Some(name) if !name.is_empty() => "recurse".starts_with(name) || "force".starts_with(name),
        _ => false,
    }
}

/// Whether the command asks for a destructive delete, wherever in the line it says so.
///
/// Scanned from every position, because `sudo rm -rf`, `busybox rm -rf` and `xargs rm -rf` put the
/// real command in an argument. This over-matches (a commit message quoting `rm -r -f` is denied)
/// but no wider than the phrase blocklist, which matches ` rm -rf ` anywhere.
///
/// The program is read from the RAW word and only its arguments are dequoted (`flag_words`), so
/// `find . "-delete"` is still a delete while a message opening on `"rm -rf` starts none.
///
/// Raw words are split from the line with backslash-newlines joined, as `flag_words` does, so
/// `index + 1` stays in range (extra readings only shift `rest` earlier, which over-matches). The
/// slice uses `get`, so a mismatch is a missed match rather than a panic.
pub(super) fn has_destructive_flags(command: &str) -> bool {
    // The kernel ends an argument at a literal NUL but `dequoted` drops it: read the line cut
    // there too, so `find . -delete<NUL>x` is still `-delete`.
    if let Some((before, _)) = command.split_once('\0')
        && has_destructive_flags(before)
    {
        return true;
    }
    let joined = command.replace("\\\r\n", "").replace("\\\n", "");
    let raw: Vec<_> = joined.split_whitespace().collect();
    let words = flag_words(command);
    let tokens: Vec<&str> = words.iter().map(String::as_str).collect();
    raw.iter().enumerate().any(|(index, token)| {
        let rest = tokens.get(index + 1..).unwrap_or(&[]);
        match program_name(token) {
            "rm" => rm_deletes_recursively_and_forcibly(rest),
            // Under PowerShell `rd`, `rmdir`, `del`, `erase` and `ri` alias `Remove-Item`, so each
            // is read with cmd's switches AND PowerShell's (`ri -r -fo` is `-Recurse -Force`).
            "rd" | "rmdir" => {
                rest.contains(&"/s") || rest.iter().any(|token| is_powershell_delete_switch(token))
            }
            "del" | "erase" => rest
                .iter()
                .any(|token| matches!(*token, "/s" | "/q") || is_powershell_delete_switch(token)),
            "remove-item" | "ri" => rest.iter().any(|token| is_powershell_delete_switch(token)),
            // `find . -delete` IS a recursive force delete, so it is denied like `rm -rf`.
            "find" => rest.contains(&"-delete"),
            _ => false,
        }
    })
}

/// Metacharacters that let a command do something other than what its leading token says.
///
/// Command substitution counts too, and hides *inside* an argument: `$(...)` and backticks run a
/// nested command first, so `ls $(rm -rf ~)` is an `rm`. The safe-prefix match only inspects the
/// leading token, and the phrase blocklist pads with spaces, so the `rm` behind `(` never matches
/// " rm -rf ". Backtick is also PowerShell's escape character.
///
/// `$` alone is deliberately not here: bare `$VAR` expands to an argument rather than executing.
///
/// A backstop: `classify_shell_command` reaches `is_safe_command` only via the command reader
/// (refuses `$(`, backticks and a lone `&`, cuts at separators) and `classify_segment` (refuses
/// `<` and file-reaching `>`). It stays for any caller passing a whole line.
///
/// **Read outside quotes**, since the walk keeps a quoted `|` inside its argument (`grep -n
/// "^mod \|^pub mod "` must not be refused). Substitution is the exception and is read RAW:
/// `"$(whoami)"` and backticks run from inside double quotes, so masking would hide them.
pub(super) fn has_shell_control(command: &str) -> bool {
    if has_command_substitution(command) {
        return true;
    }
    // An unterminated quote's extent cannot be proved and masks to no metacharacters: refuse.
    let Some(masked) = crate::command_reader::without_quoted_text(command) else {
        return true;
    };
    const SHELL_CONTROL: &[char] = &[';', '|', '&', '>', '<', '\n', '\r'];
    masked.contains(SHELL_CONTROL)
}

/// PURE: whether the command line itself holds a backtick or `$(` (which also covers `$((`).
///
/// The body of a heredoc with a QUOTED delimiter (`<<'EOF'`, `<<"EOF"`) is literal text the shell
/// never parses, so a `$(` or backtick in it (a python or markdown snippet) is not substitution
/// and is not looked at. An UNQUOTED delimiter still expands them, so that body stays in.
pub(crate) fn has_command_substitution(command: &str) -> bool {
    let shell_text = without_literal_heredoc_bodies(command);
    shell_text.contains('`') || shell_text.contains("$(")
}

/// PURE: `command` with the lines of every quoted-delimiter heredoc body (and its terminator)
/// dropped; the opener line stays. No terminator found means the body runs to the end.
pub(crate) fn without_literal_heredoc_bodies(command: &str) -> String {
    let mut kept: Vec<&str> = Vec::new();
    let mut ending: Option<&str> = None;
    for line in command.lines() {
        if let Some(tag) = ending {
            if line.trim() == tag {
                ending = None;
            }
            continue;
        }
        kept.push(line);
        ending = literal_heredoc_tag(line);
    }
    kept.join("\n")
}

/// PURE: the delimiter of a quoted heredoc opened on this line (`<<'EOF'`, `<<-"EOF"`).
fn literal_heredoc_tag(line: &str) -> Option<&str> {
    let after = &line[line.find("<<")? + 2..];
    if after.starts_with('<') {
        return None; // `<<<` is a here-string, not a heredoc
    }
    let after = after.strip_prefix('-').unwrap_or(after).trim_start();
    let quote = after.chars().next().filter(|c| matches!(c, '\'' | '"'))?;
    let inside = &after[1..];
    let tag = &inside[..inside.find(quote)?];
    (!tag.is_empty()).then_some(tag)
}

pub(super) fn is_safe_command(command: &str) -> bool {
    shell_form_is_readable(command)
        && (SAFE_EXACT_COMMANDS.contains(&command)
            || matches_command_prefix(command, SAFE_COMMAND_PREFIXES)
            || checks_formatting_without_writing(command)
            || typechecks_without_emitting(command)
            || super::grammar::reads_by_grammar(command))
}

/// `npx tsc --noEmit [-p <path>] [--pretty]`: the TypeScript type check, the JS spelling of
/// `cargo check`. An explicit allow-list rather than a prefix, because `tsc` has flags that write
/// (`--outDir`, `--outFile`, `--build`, `--incremental`'s build-info file) and `-p` names a file.
/// `-p`/`--project` must carry a relative path that stays inside the workspace (no `..`, no drive,
/// no leading separator, no `~`/`$`/`%`). Anything else, a second program included, is `false`.
/// `command` is normalized, so `--noEmit` arrives as `--noemit`.
pub fn typechecks_without_emitting(command: &str) -> bool {
    let words = flag_words(command);
    let mut tokens = words.iter().map(String::as_str);
    if tokens.next() != Some("npx") || tokens.next() != Some("tsc") {
        return false;
    }
    let rest: Vec<&str> = tokens.collect();
    if !rest.contains(&"--noemit") {
        return false;
    }
    let path_stays_inside = |value: &str| {
        !value.is_empty()
            && !value.starts_with(['/', '\\', '-', '~'])
            && !value.contains([':', '$', '%'])
            && !value.split(['/', '\\']).any(|part| part == "..")
    };
    let mut index = 0;
    while index < rest.len() {
        match rest[index] {
            "--noemit" | "--pretty" | "--skiplibcheck" => index += 1,
            "-p" | "--project" => match rest.get(index + 1) {
                Some(value) if path_stays_inside(value) => index += 2,
                _ => return false,
            },
            _ => return false,
        }
    }
    true
}

/// PowerShell's output shapers — `Select-Object -First 100`, `Sort-Object CPU`, `Format-Table` —
/// which is how a pipeline is cut and sorted there, the way `head` and `sort` are here.
///
/// Refused as soon as a script block, subexpression, variable or splat appears: `Select-Object
/// @{e={...}}` and `Sort-Object { ... }` RUN the block per row, i.e. `Invoke-Expression` in
/// disguise. `Where-Object` is absent for the same reason (its grammar is a script block), and so
/// is its alias `where`.
///
/// Kept out of `is_safe_command`, which serves the shell-agnostic lists. `sleep`/`Start-Sleep` are
/// absent on purpose: an unbounded pause holds the run like `tail -f`.
pub(super) fn shapes_output_only(command: &str) -> bool {
    const SHAPERS: &[&str] = &[
        "select-object",
        "sort-object",
        "measure-object",
        "format-table",
        "format-list",
        "format-wide",
        "ft",
        "fl",
    ];
    shell_form_is_readable(command)
        && command
            .split_whitespace()
            .next()
            .is_some_and(|program| SHAPERS.contains(&program))
        && !command.contains(['{', '(', '$', '@'])
}

/// `cargo fmt` with `--check` anywhere in it: rustfmt reports what it would change and writes
/// nothing.
///
/// A rule rather than a list entry, because the list matches a prefix and this flag moves (the gate
/// runs `cargo fmt --all -- --check`).
///
/// `--emit` is refused beside it: it tells rustfmt where to write. Plain `cargo fmt` rewrites the
/// tree and is judged by where it lands (`lands_inside_the_workspace`).
///
/// **No list entry for `cargo fmt --check` may exist**: the lists are read as an OR, so it would let
/// `cargo fmt --check -- --emit files` through whatever this guard says.
pub fn checks_formatting_without_writing(command: &str) -> bool {
    let words = flag_words(command);
    let mut tokens = words.iter().map(String::as_str);
    tokens.next().map(program_name) == Some("cargo")
        && tokens.next() == Some("fmt")
        && words.iter().any(|token| token == "--check")
        && !words.iter().any(|token| token.starts_with("--emit"))
}

/// PURE: every whitespace-separated word of `command` as the program will receive it, for the
/// flag guards below to compare against their lists.
///
/// The shell strips quotes and backslash escapes before a program sees a word, so `"-exec"`,
/// `'-exec'`, `-ex""ec` and `-exe\c` all reach `find` as `-exec`; compared raw they would slip past
/// the `-exec` guard. `grammar::unquoted` drops only quotes because its callers read PATHS, where a
/// Windows `\` is a separator; here a word bash reads as a flag after dropping `\` must be seen as
/// that flag.
///
/// Splitting on raw whitespace breaks a quoted string with spaces into several words, which
/// over-matches (`rg "a -exec b"` is refused) — the cheap side.
pub(super) fn flag_words(command: &str) -> Vec<String> {
    // Bash deletes a backslash-newline pair outside quotes and inside double quotes, so
    // `"-\<newline>exec"` is the single word `-exec`; splitting first would cut it into non-flags.
    // Joining also joins inside single quotes, which only over-matches. (`normalize_command`
    // already turns the newline into a space on the classify path; this serves raw callers.)
    //
    // Classify lowercases the line first, so bash's `\U0000002d` arrives as `\u0000002d`,
    // indistinguishable from the four-digit `\u`. Each ambiguous `\u` (see `dequoted_readings`) is
    // read BOTH ways, per escape, and every distinct word is emitted. The guards only refuse, so an
    // extra word costs a redundant refusal. A word with too many ambiguous escapes keeps the
    // all-narrow and all-wide readings; the allow side never decodes it, since
    // `has_ansi_c_or_locale_quote` refuses every `$'` line.
    //
    // A `$'...'` string may hold whitespace (`$'\0 x'-delete` is the one word `-delete` to bash),
    // which the raw split cuts across words. Each such word is ALSO read joined with the raw words
    // after it up to the one that closes the string, so the guards see the word bash builds.
    // The join is per word, as `dequoted` reads it; extra readings can only refuse more.
    let mut words = Vec::new();
    for piece in reading_pieces(command) {
        push_readings(&piece, &mut words);
    }
    words
}

/// The most raw words one `$'...'` span is joined across (see `reading_pieces`). Past it the span
/// is cut, costing only the deny side a reading (the allow side refuses every `$'` line). Without
/// a cap, thousands of `'$'` words would re-open a span at every word: quadratic readings.
const MAX_ANSI_C_SPAN_WORDS: usize = 64;

/// PURE: the pieces `flag_words` reads, in order: every raw whitespace-separated word of the line
/// with its backslash-newlines joined, each one that leaves a `$'...'` string open followed by the
/// span of raw words joined up to the one that closes it (at most `MAX_ANSI_C_SPAN_WORDS`).
///
/// The open state is tracked incrementally (`AnsiCLexer`), so a span is lexed once.
fn reading_pieces(command: &str) -> Vec<String> {
    let joined = command.replace("\\\r\n", "").replace("\\\n", "");
    let raw: Vec<&str> = joined.split_whitespace().collect();
    let mut pieces = Vec::new();
    for (index, word) in raw.iter().enumerate() {
        pieces.push((*word).to_string());
        let mut lexer = AnsiCLexer::default();
        lexer.feed(word);
        if lexer.is_open() {
            let mut span = (*word).to_string();
            for next in raw[index + 1..].iter().take(MAX_ANSI_C_SPAN_WORDS - 1) {
                span.push(' ');
                span.push_str(next);
                lexer.feed(" ");
                lexer.feed(next);
                if !lexer.is_open() {
                    break;
                }
            }
            pieces.push(span);
        }
    }
    pieces
}

/// Where a left-to-right lex of a word stands with respect to `$'...'` strings, lexed exactly as
/// `dequoted` and `decode_ansi_c_body` do. Digit escape arguments are plain characters here (they
/// never move a closing quote), and a NUL ends a string's text but not its lexing.
#[derive(Default, Clone, Copy, PartialEq, Eq)]
enum AnsiCLexer {
    /// Outside any `$'...'` string.
    #[default]
    Outside,
    /// Outside, just after a `$` (a `'` next opens a string).
    OutsideDollar,
    /// Outside, just after a `\`, which takes the next character.
    OutsideEscape,
    /// Inside a string's body.
    Body,
    /// Inside, just after a `\`.
    BodyEscape,
    /// Inside, just after `\c`, which takes the next character whatever it is (`\c'` does not
    /// close, `\c\` is one escape).
    BodyControl,
}

impl AnsiCLexer {
    fn feed(&mut self, text: &str) {
        for character in text.chars() {
            self.step(character);
        }
    }

    fn step(&mut self, character: char) {
        *self = match (*self, character) {
            (Self::OutsideDollar, '\'') => Self::Body,
            (Self::Outside | Self::OutsideDollar, '$') => Self::OutsideDollar,
            (Self::Outside | Self::OutsideDollar, '\\') => Self::OutsideEscape,
            (Self::Outside | Self::OutsideDollar | Self::OutsideEscape, _) => Self::Outside,
            (Self::Body, '\'') => Self::Outside,
            (Self::Body, '\\') => Self::BodyEscape,
            (Self::BodyEscape, 'c') => Self::BodyControl,
            (Self::Body | Self::BodyEscape | Self::BodyControl, _) => Self::Body,
        };
    }

    /// Whether the text fed so far leaves a `$'...'` string unclosed.
    fn is_open(self) -> bool {
        matches!(self, Self::Body | Self::BodyEscape | Self::BodyControl)
    }
}

/// Appends every reading of one word to `words` (see `flag_words`).
fn push_readings(word: &str, words: &mut Vec<String>) {
    match dequoted_readings(word) {
        Some(readings) => words.extend(readings),
        // Over the cap a mix of narrow and wide `\u` readings is missed. That gap is the deny
        // side's alone: the allow side refuses the line whole (`has_ansi_c_or_locale_quote`) and it
        // reaches the judge.
        None => {
            let mut seen = 0;
            let wide = dequoted(word, &|_| true, &mut seen);
            let narrow = dequoted(word, &|_| false, &mut seen);
            if narrow != wide {
                words.push(wide);
            }
            words.push(narrow);
        }
    }
}

/// PURE: whether the raw text of `command` holds `$'` or `$"` anywhere, inside other quotes or not.
///
/// The allow side does not decode ANSI-C (`$'...'`) or locale (`$"..."`) quoting at all: such a
/// line is never read-local and goes to the judge, because the decoder and bash have disagreed
/// (whitespace-split strings, case-lost `\u`, `cargo 'fmt$' --check` decoding to `fmt` while bash
/// runs `cargo-fmt$`) and refusing more is the safe side. It also refuses `rg 'foo$' x`, where
/// bash reads `$` literally, at the cost of a judge call. The deny side (`has_destructive_flags`
/// and its guards) still decodes both forms through `flag_words`, where extra readings only refuse.
pub(super) fn has_ansi_c_or_locale_quote(command: &str) -> bool {
    command.contains("$'") || command.contains("$\"")
}

/// The most ambiguous `\u` escapes one word may hold and still have every reading emitted (six is
/// 64 readings). Over the cap only the all-wide and all-narrow readings are kept (`push_readings`).
const MAX_AMBIGUOUS_U_ESCAPES: usize = 6;

/// PURE: every distinct way `word` can reach the program, one per choice of four or eight digits
/// for each ambiguous lowercase `\u` escape inside `$'...'` (one followed by more than four hex
/// digits, where the two readings differ). An unambiguous word has exactly one reading. `None`
/// when the word holds more than `MAX_AMBIGUOUS_U_ESCAPES` of them.
///
/// The all-wide pass counts the escapes: a wide reading only decodes to NUL (hiding later escapes)
/// when the narrow one does too, so no pass sees more. Any pass that does is treated as over the cap.
fn dequoted_readings(word: &str) -> Option<Vec<String>> {
    let mut seen = 0;
    let widest = dequoted(word, &|_| true, &mut seen);
    if seen > MAX_AMBIGUOUS_U_ESCAPES {
        return None;
    }
    let mut readings = vec![widest];
    // Widest first, all-narrow last.
    for mask in (0u32..(1u32 << seen)).rev() {
        let mut count = 0;
        let wide = |index: usize| index < 32 && (mask >> index) & 1 == 1;
        let reading = dequoted(word, &wide, &mut count);
        if count > seen {
            return None;
        }
        if !readings.contains(&reading) {
            readings.push(reading);
        }
    }
    Some(readings)
}

/// PURE: one word without its quotes and with each backslash escape replaced by the character it
/// escapes.
///
/// Bash's `$'...'` (ANSI-C) and `$"..."` (locale) quoting are read too: `$'-exec'` must not
/// dequote to `$-exec` while bash hands `find` a plain `-exec`, and escapes (`\x2d`, `\055`) spell
/// the same flag without writing it.
///
/// An escape that decodes to NUL ends the `$'...'` STRING, not the word: bash keeps whatever
/// follows the closing quote, so `$'-delete\0'`, `$'-exec\c@'` and `$'-exec\u0000'` reach the
/// program as the bare flag, and `$'\0'-delete` as `-delete`. Cutting the whole word at the NUL
/// would give an empty word the guards never match. A literal NUL is dropped, as bash does.
///
/// The command reader treats `$'` as an ordinary quote, so nothing upstream refuses the form. Every
/// caller only refuses, so decoding too much costs a redundant refusal and too little is the bug.
///
/// `wide(index)` says whether the `index`-th ambiguous lowercase `\u` (see `dequoted_readings`)
/// reads eight hex digits (a `\U` whose case was lost) instead of four; `ambiguous` counts them.
fn dequoted(word: &str, wide: &dyn Fn(usize) -> bool, ambiguous: &mut usize) -> String {
    let mut out = String::with_capacity(word.len());
    let mut chars = word.chars().peekable();
    while let Some(character) = chars.next() {
        match character {
            '$' if chars.peek() == Some(&'\'') => {
                chars.next();
                decode_ansi_c_body(&mut chars, &mut out, wide, ambiguous);
            }
            // The leading `$` of a locale string is not part of the word.
            '$' if chars.peek() == Some(&'"') => {}
            '\'' | '"' | '\0' => {}
            '\\' => out.extend(chars.next().filter(|&c| c != '\0')),
            _ => out.push(character),
        }
    }
    out
}

/// PURE: the text of a `$'...'` string up to its closing quote, escapes decoded the way bash does,
/// appended to `out`. An escape bash would leave alone is kept literally, backslash included. After
/// an escape that decodes to NUL the rest of the string is still lexed but its text discarded, so
/// escapes pair up as before the NUL (`\c\` is one escape, and the `\'` after it does not close).
///
/// Returns whether the closing quote was reached; `false` means the string ran off the end of the
/// text it was handed.
fn decode_ansi_c_body(
    chars: &mut std::iter::Peekable<std::str::Chars<'_>>,
    out: &mut String,
    wide: &dyn Fn(usize) -> bool,
    ambiguous: &mut usize,
) -> bool {
    // Reads up to `max` digits of `radix` and returns their value, or `None` when there are none.
    fn number(
        chars: &mut std::iter::Peekable<std::str::Chars<'_>>,
        radix: u32,
        max: usize,
    ) -> Option<u32> {
        let mut value: Option<u32> = None;
        for _ in 0..max {
            let Some(digit) = chars.peek().and_then(|c| c.to_digit(radix)) else {
                break;
            };
            chars.next();
            value = Some(
                value
                    .unwrap_or(0)
                    .saturating_mul(radix)
                    .saturating_add(digit),
            );
        }
        value
    }
    // Set once an escape decodes to NUL: the rest is still lexed but nothing more reaches `out`,
    // and its `\u` escapes are not counted (they decode to nothing). A flag, not recursion, which
    // overflowed the stack on tens of thousands of `\0` escapes.
    let mut drop_output = false;
    while let Some(character) = chars.next() {
        match character {
            '\'' => return true,
            '\\' => {
                let Some(escape) = chars.next() else {
                    if !drop_output {
                        out.push('\\');
                    }
                    return false;
                };
                let decoded = match escape {
                    'a' => Some('\u{7}'),
                    'b' => Some('\u{8}'),
                    'e' | 'E' => Some('\u{1b}'),
                    'f' => Some('\u{c}'),
                    'n' => Some('\n'),
                    'r' => Some('\r'),
                    't' => Some('\t'),
                    'v' => Some('\u{b}'),
                    '\\' | '\'' | '"' | '?' => Some(escape),
                    'x' => number(chars, 16, 2).map(|v| char::from_u32(v).unwrap_or('\u{fffd}')),
                    'u' => {
                        // Ambiguous only when a fifth hex digit follows: with four or fewer both
                        // readings consume the same digits.
                        let hex = chars.clone().take_while(char::is_ascii_hexdigit);
                        let digits = if !drop_output && hex.take(5).count() == 5 {
                            let index = *ambiguous;
                            *ambiguous += 1;
                            if wide(index) { 8 } else { 4 }
                        } else {
                            4
                        };
                        number(chars, 16, digits).map(|v| char::from_u32(v).unwrap_or('\u{fffd}'))
                    }
                    'U' => number(chars, 16, 8).map(|v| char::from_u32(v).unwrap_or('\u{fffd}')),
                    '0'..='7' => {
                        // The first digit is already consumed; up to two more follow, so the
                        // value is `first` followed by those digits in base 8. Bash keeps the
                        // low byte of an overlong one.
                        let mut value = escape.to_digit(8).unwrap_or(0);
                        for _ in 0..2 {
                            let Some(digit) = chars.peek().and_then(|c| c.to_digit(8)) else {
                                break;
                            };
                            chars.next();
                            value = value * 8 + digit;
                        }
                        char::from_u32(value & 0xff)
                    }
                    'c' => chars.next().map(|c| ((c as u32) & 0x1f) as u8 as char),
                    _ => None,
                };
                if drop_output {
                    continue;
                }
                match decoded {
                    // A NUL ends the string's text; the word goes on after the closing quote.
                    Some('\0') => drop_output = true,
                    Some(c) => out.push(c),
                    // `\x` with no digits, an unknown escape: bash keeps both characters.
                    None => {
                        out.push('\\');
                        out.push(escape);
                    }
                }
            }
            // A literal NUL byte is dropped, as bash drops it from its input.
            '\0' => {}
            _ if drop_output => {}
            _ => out.push(character),
        }
    }
    false
}

/// The guards a command has to clear before ANY list may say yes to it, separate from the lists so
/// a command named in `~/.nucleos/github.yaml` clears exactly the shape guards a compiled entry does.
///
/// Every clause only ever REFUSES, so an overlap costs a redundant check and a gap costs an allowed
/// `-exec`; hence `find_executes_or_writes` sits beside the flag guards.
///
/// Visible to the crate because `POST /projects/{id}/shell-rules` asks it of a prefix about to be
/// WRITTEN DOWN, so storing and deciding cannot disagree.
///
/// **That route asks it of an `allow` and never of a `deny`.** These guards sit above `rules.allows`
/// in `classify_segment`, so an `allow` of a refused shape could never fire. They sit above NOTHING
/// on the deny side: `classify_shell_command` consults `rules.denies` at the line level before the
/// segment loop, so a project's refusal of `tail -f`, `sort -o`, `find . -exec` or `curl … | sh`
/// is enforced, and guarding the deny side would refuse to store the refusals most worth having.
pub fn shell_form_is_readable(command: &str) -> bool {
    // First, before every flag guard and positional consumer.
    !has_ansi_c_or_locale_quote(command)
        // A literal NUL is refused: the kernel ends an argument there but `dequoted` drops it, so
        // `find . -delete<NUL>x` read the second way hides `-delete`. No honest command has one.
        && !command.contains('\0')
        && !has_shell_control(command)
        && !flag_words(command).iter().any(|token| token == "--fix")
        && !writes_an_output_file(command)
        && !forces_external_diff_or_textconv(command)
        && !runs_a_helper_command(command)
        && !uses_a_flag_its_program_makes_dangerous(command)
        && !find_executes_or_writes(command)
}

/// `--output=<file>` is a *diff* option, so every safe history command (`git log`, `git show`,
/// `git diff`) becomes a file write with one flag. Rejecting the whole `--output` family also costs
/// display-only spellings (`--output-indicator-new`), the cheap side.
/// `find`'s spelling is `-fprint`, `-fprintf`, `-fprint0` and `-fls`: each writes the walk to a
/// path, possibly outside the workspace.
pub(super) fn writes_an_output_file(command: &str) -> bool {
    flag_words(command).iter().any(|token| {
        token.starts_with("--output") || token.starts_with("-fprint") || token == "-fls"
    })
}

/// Whether the command asks an otherwise-safe program to run a second program for it.
///
/// Every entry is a flag that takes a COMMAND as its value: `find . -exec sh -c '...' \;` is an
/// `sh`, and `rg --pre ./x.sh pattern` runs `./x.sh` per file. The safe-prefix match reads only the
/// first token and the destructive blocklist matches known program names, so neither sees it.
///
/// Matched as WHOLE tokens, load-bearing for `--pre`: `git log --pretty=oneline` starts with it.
pub(super) fn runs_a_helper_command(command: &str) -> bool {
    const RUNS_A_COMMAND: &[&str] = &[
        // find: `-ok`/`-okdir` prompt first, but the prompt goes to a stdin nobody is holding.
        "-exec",
        "-execdir",
        "-ok",
        "-okdir",
        // ripgrep: `--pre` names a preprocessor run per file, `--hostname-bin` a command run to
        // build hyperlinks. `--pre-glob` is meaningless without `--pre` but listed so neither
        // half reads as permitted alone.
        "--pre",
        "--pre-glob",
        "--hostname-bin",
    ];
    // The same flags with the command ATTACHED (`rg --pre=./x.sh`), matched on the `=` so
    // `--pretty=oneline` stays different. `--compress-program` is GNU `sort`'s; GNU accepts any
    // unambiguous long-option prefix, and `--co` is already unambiguous on `sort`.
    const RUNS_A_COMMAND_ATTACHED: &[&str] = &["--pre=", "--pre-glob=", "--hostname-bin="];
    flag_words(command).iter().map(String::as_str).any(|token| {
        RUNS_A_COMMAND.contains(&token)
            || RUNS_A_COMMAND_ATTACHED
                .iter()
                .any(|flag| token.starts_with(flag))
            || (token.starts_with("--co") && "--compress-program".starts_with(token_name(token)))
    })
}

/// PURE: whether a path value given to a flag that writes (or, for pytest, deletes) it resolves
/// STRICTLY inside the workspace, read lexically because the shape guards have no `cwd`.
///
/// Relative and inside: `cover.out`, `tmp/x` and `./out/c.out` pass; an absolute or drive path, `~`,
/// anything with a `$` or `%` the shell rewrites, and any `..` climbing out do not. "Strictly" is
/// for pytest's `--basetemp`, which is deleted before the run: a value normalizing to the workspace
/// root (`.`, `./`, `tmp/..`, empty) or above would empty the workspace. Resolution is
/// `normalize_path` with no `cwd`, which keeps a leading `..` it cannot pop.
fn relative_path_stays_inside(value: &str) -> bool {
    use super::paths::{is_absolute_path, normalize_path};
    if value.is_empty()
        || value.starts_with('~')
        || value.contains('$')
        || value.contains('%')
        || is_absolute_path(&value.replace('\\', "/"))
    {
        return false;
    }
    let resolved = normalize_path(value, None);
    !resolved.is_empty() && resolved != ".." && !resolved.starts_with("../")
}

/// PURE: whether `tokens[index]` is a flag whose path value (attached after `=` or the next word)
/// is missing or does not stay inside the workspace.
fn flag_value_leaves_the_workspace(tokens: &[&str], index: usize) -> bool {
    match tokens[index].split_once('=') {
        Some((_, value)) => !relative_path_stays_inside(value),
        None => tokens
            .get(index + 1)
            .is_none_or(|value| !relative_path_stays_inside(value)),
    }
}

/// PURE: whether a pytest argument list names a `--basetemp` (attached `--basetemp=x` or apart
/// `--basetemp x`, or an unambiguous prefix argparse would expand) whose value is not a directory
/// strictly inside the workspace.
fn removes_a_basetemp(tokens: &[&str]) -> bool {
    tokens.iter().enumerate().any(|(index, token)| {
        token.strip_prefix("--").is_some_and(|long| {
            let name = token_name(long);
            name.len() >= 4
                && "basetemp".starts_with(name)
                && flag_value_leaves_the_workspace(tokens, index)
        })
    })
}

/// pytest long options (including plugins') whose value is a FILE it writes.
const PYTEST_FILE_FLAGS: &[&str] = &[
    "junitxml",
    "junit-xml",
    "resultlog",
    "report-log",
    "html",
    "json-report-file",
];

/// Long options that prefix one of `PYTEST_FILE_FLAGS` but take no path: argparse matches an exact
/// name before expanding a prefix, so `--json-report` is not `--json-report-file`.
const PYTEST_SWITCHES_SHARING_A_PREFIX: &[&str] = &["json-report"];

/// `pytest-cov` report types whose `--cov-report=<type>:<dest>` form names a file or directory it
/// writes. The bare type writes a default inside the run's directory, and `term`/`term-missing`
/// take a modifier after the colon, not a path.
const COV_REPORT_TYPES_WITH_A_PATH: &[&str] = &[
    "xml",
    "html",
    "json",
    "lcov",
    "annotate",
    "markdown",
    "markdown-append",
];

/// PURE: whether a pytest argument list names a report file (`--junitxml`, `--resultlog`,
/// `--report-log`, `--html`, `--json-report-file`, or a `--cov-report=<type>:<path>`) whose path is
/// not a relative one that stays inside the workspace.
///
/// The sibling of `removes_a_basetemp`, read the same way. These WRITE rather than delete, so
/// `-coverprofile`'s rule applies: `--junitxml=/c/Users/x/j.xml` writes outside the workspace and
/// no containment guard sees it, since those read a tool call's `file_path`.
fn writes_a_report_outside_the_workspace(tokens: &[&str]) -> bool {
    tokens.iter().enumerate().any(|(index, token)| {
        token.strip_prefix("--").is_some_and(|long| {
            let name = token_name(long);
            if name.len() < 4 || PYTEST_SWITCHES_SHARING_A_PREFIX.contains(&name) {
                return false;
            }
            if PYTEST_FILE_FLAGS.iter().any(|flag| flag.starts_with(name)) {
                return flag_value_leaves_the_workspace(tokens, index);
            }
            if "cov-report".starts_with(name) {
                let value = match token.split_once('=') {
                    Some((_, value)) => Some(value),
                    None => tokens.get(index + 1).copied(),
                };
                return value.and_then(|value| value.split_once(':')).is_some_and(
                    |(kind, path)| {
                        COV_REPORT_TYPES_WITH_A_PATH.contains(&kind)
                            && !relative_path_stays_inside(path)
                    },
                );
            }
            false
        })
    })
}

/// PURE: whether a pytest argument list carries a flag that deletes or writes a path outside the
/// workspace. See `removes_a_basetemp` and `writes_a_report_outside_the_workspace`.
fn pytest_reaches_outside(tokens: &[&str]) -> bool {
    removes_a_basetemp(tokens) || writes_a_report_outside_the_workspace(tokens)
}

/// PURE: a long option's name without its attached `=value`.
pub(super) fn token_name(token: &str) -> &str {
    token.split_once('=').map_or(token, |(name, _)| name)
}

/// Whether the command uses a flag that is harmless on most programs and a file write on this one.
///
/// `-o` forces the program to be known: on `go build`/`go test` it names an output binary, so
/// `go build -o ../../evil.exe` writes outside the workspace unseen by the containment guards
/// (they read a tool call's `file_path`); on `grep` it means `--only-matching`.
///
/// The other rejections (`--fix`, `--output`, `--ext-diff`) are global because no allowed program
/// gives them a second meaning.
pub(super) fn uses_a_flag_its_program_makes_dangerous(command: &str) -> bool {
    let words = flag_words(command);
    let mut tokens = words.iter().map(String::as_str);
    let Some(program) = tokens.next().map(program_name) else {
        return false;
    };
    match program {
        // `-o` takes a path on `go build`/`go test` and `sort`, so `go build -o ../../x.exe` writes
        // outside the workspace unseen by the containment guards. Go takes `-o x`, `-o=x` and
        // `--o=x` alike; `-exec`, `-toolexec` and `-vettool` name a program it runs.
        //
        // The profile, trace and coverage flags write wherever their value points, so they are
        // refused unless the value is a relative path inside the workspace
        // (`-coverprofile=cover.out`); `-o`, `-exec`, `-toolexec` and `-vettool` are refused
        // whatever the value. `go test` passes each as `-test.<name>`, so that prefix is read through.
        "go" => {
            let rest: Vec<&str> = tokens.collect();
            rest.iter().enumerate().any(|(index, token)| {
                let name = token_name(token.trim_start_matches('-'));
                let name = name.strip_prefix("test.").unwrap_or(name);
                token.starts_with('-')
                    && match name {
                        "o" | "exec" | "toolexec" | "vettool" => true,
                        "coverprofile"
                        | "cpuprofile"
                        | "memprofile"
                        | "blockprofile"
                        | "mutexprofile"
                        | "trace"
                        | "outputdir"
                        | "gocoverdir"
                        | "debug-trace"
                        | "debug-actiongraph"
                        | "debug-runtime-trace" => flag_value_leaves_the_workspace(&rest, index),
                        _ => false,
                    }
            })
        }
        // pytest REMOVES its `--basetemp` directory before the run, a recursive delete of whatever
        // it names (`--basetemp=.` empties the workspace). Refused unless the value is strictly
        // inside the workspace, in every spelling including the module form (program is the
        // interpreter). Its report flags write a file and follow `-coverprofile`'s rule instead.
        "pytest" | "py.test" => pytest_reaches_outside(&tokens.collect::<Vec<_>>()),
        "python" | "python3" | "py" => {
            let rest: Vec<&str> = tokens.collect();
            let runs_pytest =
                rest.windows(2).any(|pair| pair == ["-m", "pytest"]) || rest.contains(&"-mpytest");
            runs_pytest && pytest_reaches_outside(&rest)
        }
        // GNU `sort`: short options cluster with the value attached (`-o~/.bashrc`, `-no out`) and
        // a long option may be any unambiguous prefix (`--out=x`). So any short cluster holding an
        // `o`, and any long option starting `--o`, is the output file. Also catches `-to`, a
        // false alarm.
        "sort" => tokens.any(|token| match token.strip_prefix("--") {
            Some(long) => long.starts_with('o'),
            None => token.starts_with('-') && token.contains('o'),
        }),
        // `git reflog` is on the read list for its default subcommand, but `expire` and `delete`
        // destroy the last copy of a commit a reset walked away from. Read here because the
        // READING form takes arguments nobody can enumerate.
        //
        // `git grep -O<pager>` / `--open-files-in-pager[=<pager>]` hands the matches to an
        // arbitrary program. The line is lowercased, so `-O` looks like `-o`: every short cluster
        // holding an `o` is refused on `git grep`; `--only-matching` stays allowed. `--open` is an
        // unambiguous prefix git also accepts.
        "git" => match tokens.next() {
            Some("reflog") => tokens.any(|token| matches!(token, "expire" | "delete")),
            Some("grep") => tokens.any(|token| match token.strip_prefix("--") {
                Some(long) => {
                    let name = token_name(long);
                    name.len() >= 2 && "open-files-in-pager".starts_with(name)
                }
                None => token.starts_with('-') && token.contains('o'),
            }),
            _ => false,
        },
        // `tail -f` never returns, hanging an autonomous run until its ceiling. `-F` needs no arm:
        // the command is already lowercased.
        "tail" => tokens.any(|token| matches!(token, "-f" | "--follow")),
        // `date -s <time>` / `--set` sets the system clock. A short cluster holding an `s` is
        // refused too (`-us`); `date` has no other short `s` option, so no false alarm.
        "date" => tokens.any(|token| match token.strip_prefix("--") {
            Some(long) => token_name(long).starts_with('s'), // `--set`, or any prefix of it
            None => token.starts_with('-') && token.contains('s'),
        }),
        _ => false,
    }
}

/// `--ext-diff` forces a repo-configured external diff driver to run — arbitrary command
/// execution, not a read — on `git log`/`git show`, where it is off by default; rejecting the
/// token closes that door. On `git diff` a configured driver can already run with no flag at
/// all, a config-driven residual a lexical classifier cannot see and this does NOT close.
/// `--textconv` likewise forces a configured textconv filter where it would not otherwise run.
/// `--no-ext-diff` / `--no-textconv` disable the drivers (the safe direction) and must not match.
pub(super) fn forces_external_diff_or_textconv(command: &str) -> bool {
    flag_words(command)
        .iter()
        .any(|token| token.starts_with("--ext-diff") || token.starts_with("--textconv"))
}

/// `find`'s options that stop it being a search: `-exec`/`-execdir`/`-ok`/`-okdir` hand every hit
/// to a command, `-delete` removes what matched, and the `-fprint` family writes a file.
///
/// Checked on every token of every command, not only when the program is `find`: nothing else in
/// the safe set spells these, and deciding which token IS the program is what `sudo`, `busybox` and
/// `xargs` defeat.
pub(super) fn find_executes_or_writes(command: &str) -> bool {
    const EXECUTES_OR_WRITES: &[&str] = &[
        "-delete", "-exec", "-execdir", "-ok", "-okdir", "-fprint", "-fprintf", "-fls",
    ];
    flag_words(command)
        .iter()
        .any(|token| EXECUTES_OR_WRITES.contains(&token.as_str()))
}

/// `pub` for `project_policy::ShellRules`, which measures declared prefixes with the same rule as
/// the compiled list. Generic over the element so `&[&str]` and `&[String]` share one function.
pub fn matches_command_prefix<S: AsRef<str>>(command: &str, prefixes: &[S]) -> bool {
    prefixes.iter().any(|prefix| {
        let prefix = prefix.as_ref();
        command == prefix || command.starts_with(&format!("{prefix} "))
    })
}

#[cfg(test)]
mod heredoc_substitution_tests {
    use super::*;

    #[test]
    fn substitution_inside_a_quoted_heredoc_body_is_not_substitution() {
        for body in ["x = $(1)", "y = $((1 + 2))", "z = `ls`"] {
            let command = format!("python - <<'EOF'\n{body}\nEOF");
            assert!(!has_command_substitution(&command), "{body}");
        }
        assert!(!has_command_substitution("cat <<\"END\"\n$(a)\nEND"));
        assert!(!has_command_substitution("cat <<-'END'\n\t$(a)\n\tEND"));
    }

    #[test]
    fn substitution_on_the_command_line_still_fires() {
        assert!(has_command_substitution("echo $(whoami)"));
        assert!(has_command_substitution("echo $((1+1))"));
        assert!(has_command_substitution("echo `id`"));
        assert!(has_command_substitution("cat <<'EOF' $(whoami)\nbody\nEOF"));
    }

    #[test]
    fn substitution_after_the_heredoc_terminator_still_fires() {
        assert!(has_command_substitution(
            "cat <<'EOF'\nbody\nEOF\necho $(id)"
        ));
    }

    #[test]
    fn an_unquoted_heredoc_body_still_expands_and_still_fires() {
        assert!(has_command_substitution("cat <<EOF\n$(id)\nEOF"));
        assert!(has_command_substitution("cat <<EOF\n`id`\nEOF"));
    }

    #[test]
    fn a_here_string_is_not_a_heredoc() {
        assert!(has_command_substitution("cat <<<'x'\n$(id)"));
    }

    #[test]
    fn has_shell_control_still_refuses_a_heredoc_command() {
        assert!(has_shell_control("python - <<'EOF'\nx = $(1)\nEOF"));
    }
}
