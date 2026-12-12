//! PURE: whether a `sed` invocation can only read files and write to stdout.
//!
//! `sed` stays off the prefix list (`-i` edits in place, `w` and `W` write, `e` executes, `r` and
//! `R` read a named file). This parses the invocation and its script properly, and says yes only
//! when every option and every command is in the read-only set. Anything it cannot parse, or does
//! not know, is a no.
//!
//! It reads the RAW segment, not the normalized one: normalizing lowercases (`-E` becomes `-e`,
//! `P` becomes `p`) and folds a newline inside a quoted script into a space, which would glue the
//! next command onto an `a` text and hide it.

use super::grammar::quoted_words;

/// Whether the segment is a `sed` that can only read its operands and print to stdout.
///
/// Options: `-n -E -r -s -z -u --posix` and their long names, `-e SCRIPT` / `--expression=SCRIPT`
/// (repeatable). `-i`/`--in-place` in any spelling, `-f`/`--file` (the script is unseen) and every
/// unknown option are refused. File operands are fine, except those that leave the workspace the
/// way the shell would resolve them (`~`, `..`), which the confinement rules judge instead.
pub(super) fn reads_only(segment: &str) -> bool {
    let Some(words) = quoted_words(segment) else {
        return false;
    };
    let Some((&"sed", arguments)) = words.split_first() else {
        return false;
    };
    let mut scripts: Vec<String> = Vec::new();
    let mut positionals: Vec<String> = Vec::new();
    let mut arguments = arguments.iter();
    while let Some(word) = arguments.next() {
        let Some(value) = dequote(word) else {
            return false;
        };
        if let Some(long) = value.strip_prefix("--") {
            match long {
                "quiet" | "silent" | "regexp-extended" | "separate" | "null-data"
                | "unbuffered" | "posix" | "sandbox" => {}
                "expression" => {
                    let Some(next) = arguments.next().and_then(|next| dequote(next)) else {
                        return false;
                    };
                    scripts.push(next);
                }
                _ => match long.strip_prefix("expression=") {
                    Some(script) => scripts.push(script.to_owned()),
                    None => return false,
                },
            }
        } else if value.len() > 1 && value.starts_with('-') {
            let cluster: Vec<char> = value.chars().skip(1).collect();
            for (at, flag) in cluster.iter().enumerate() {
                match *flag {
                    'n' | 'E' | 'r' | 's' | 'z' | 'u' => {}
                    'e' => {
                        let attached: String = cluster[at + 1..].iter().collect();
                        if attached.is_empty() {
                            let Some(next) = arguments.next().and_then(|next| dequote(next)) else {
                                return false;
                            };
                            scripts.push(next);
                        } else {
                            scripts.push(attached);
                        }
                        break;
                    }
                    _ => return false,
                }
            }
        } else {
            positionals.push(value);
        }
    }
    if scripts.is_empty() {
        if positionals.is_empty() {
            return false;
        }
        scripts.push(positionals.remove(0));
    }
    positionals.iter().all(|operand| operand_is_plain(operand))
        && script_is_read_only(&scripts.join("\n"))
}

/// A file operand that names no place the shell would rewrite or that climbs out of the tree.
fn operand_is_plain(operand: &str) -> bool {
    !operand.is_empty()
        && !operand.starts_with('~')
        && !operand.split(['/', '\\']).any(|part| part == "..")
}

/// PURE: what the program receives for one shell word, or `None` when that cannot be proved.
///
/// Single quotes are literal. Double quotes are accepted only without `$`, a backtick, a backslash
/// or `!`, so nothing in them expands. Outside quotes only a plain set of characters is accepted:
/// a glob, a brace, a `~` or a backslash would be rewritten by the shell before `sed` sees it.
fn dequote(word: &str) -> Option<String> {
    let mut out = String::new();
    let mut quote: Option<char> = None;
    for character in word.chars() {
        match quote {
            Some(open) if character == open => quote = None,
            Some('"') if matches!(character, '$' | '`' | '\\' | '!') => return None,
            Some(_) => out.push(character),
            None if matches!(character, '\'' | '"') => quote = Some(character),
            None if character.is_ascii_alphanumeric()
                || matches!(
                    character,
                    ',' | '.' | '_' | '-' | '=' | '/' | ':' | '@' | '+' | '%'
                ) =>
            {
                out.push(character);
            }
            None => return None,
        }
    }
    quote.is_none().then_some(out)
}

/// PURE: whether a whole sed script (its `-e` pieces joined by newlines) only uses read-only
/// commands, parsed to the end. `false` on any parse failure.
fn script_is_read_only(script: &str) -> bool {
    let chars: Vec<char> = script.chars().collect();
    Parser {
        chars: &chars,
        at: 0,
    }
    .run()
}

struct Parser<'a> {
    chars: &'a [char],
    at: usize,
}

impl Parser<'_> {
    fn peek(&self) -> Option<char> {
        self.chars.get(self.at).copied()
    }

    fn peek_at(&self, offset: usize) -> Option<char> {
        self.chars.get(self.at + offset).copied()
    }

    fn skip_blanks(&mut self) {
        while matches!(self.peek(), Some(' ' | '\t')) {
            self.at += 1;
        }
    }

    fn skip_digits(&mut self) -> bool {
        let from = self.at;
        while self.peek().is_some_and(|c| c.is_ascii_digit()) {
            self.at += 1;
        }
        self.at > from
    }

    fn run(mut self) -> bool {
        let mut depth = 0usize;
        loop {
            while matches!(self.peek(), Some(' ' | '\t' | '\n' | '\r' | ';')) {
                self.at += 1;
            }
            let Some(first) = self.peek() else {
                return depth == 0;
            };
            if first == '#' {
                while self.peek().is_some_and(|c| c != '\n') {
                    self.at += 1;
                }
                continue;
            }
            let Some(addressed) = self.addresses() else {
                return false;
            };
            let Some(command) = self.peek() else {
                return false;
            };
            self.at += 1;
            let ok = match command {
                '{' => {
                    depth += 1;
                    true
                }
                '}' => {
                    if addressed || depth == 0 {
                        return false;
                    }
                    depth -= 1;
                    self.end_of_command()
                }
                'p' | 'P' | 'd' | 'D' | 'n' | 'N' | 'g' | 'G' | 'h' | 'H' | 'x' | 'z' | '=' => {
                    self.end_of_command()
                }
                'l' | 'q' | 'Q' => {
                    self.skip_blanks();
                    self.skip_digits();
                    self.end_of_command()
                }
                ':' => !addressed && self.label(false),
                'b' | 't' | 'T' => self.label(true),
                'a' | 'i' | 'c' => self.text(),
                's' => self.substitute(),
                'y' => self.transliterate(),
                'v' => {
                    self.skip_blanks();
                    while self
                        .peek()
                        .is_some_and(|c| !c.is_whitespace() && c != ';' && c != '}')
                    {
                        self.at += 1;
                    }
                    self.end_of_command()
                }
                // `w W r R e F` and anything unknown.
                _ => false,
            };
            if !ok {
                return false;
            }
        }
    }

    /// The optional `addr1[,addr2]` and any `!`s. `Some(true)` when an address was present.
    fn addresses(&mut self) -> Option<bool> {
        let mut present = false;
        if self.address()? {
            present = true;
            self.skip_blanks();
            if self.peek() == Some(',') {
                self.at += 1;
                self.skip_blanks();
                match self.peek() {
                    Some('+' | '~') => {
                        self.at += 1;
                        if !self.skip_digits() {
                            return None;
                        }
                    }
                    _ => {
                        if !self.address()? {
                            return None;
                        }
                    }
                }
            }
        }
        self.skip_blanks();
        while self.peek() == Some('!') {
            present = true;
            self.at += 1;
            self.skip_blanks();
        }
        Some(present)
    }

    /// One address: `N`, `N~M`, `$`, `/re/` or `\cREc` (each regex with `I`/`M` flags).
    /// `Some(false)` when there is none here, `None` when one starts and does not parse.
    fn address(&mut self) -> Option<bool> {
        match self.peek() {
            Some(c) if c.is_ascii_digit() => {
                self.skip_digits();
                if self.peek() == Some('~') {
                    self.at += 1;
                    if !self.skip_digits() {
                        return None;
                    }
                }
                Some(true)
            }
            Some('$') => {
                self.at += 1;
                Some(true)
            }
            Some(first @ ('/' | '\\')) => {
                self.at += 1;
                let delimiter = if first == '\\' {
                    let custom = self.peek()?;
                    if matches!(custom, '\n' | '\\' | ' ' | '\t') {
                        return None;
                    }
                    self.at += 1;
                    custom
                } else {
                    '/'
                };
                self.at = scan_delimited(self.chars, self.at, delimiter, true)?;
                while matches!(self.peek(), Some('I' | 'M')) {
                    self.at += 1;
                }
                Some(true)
            }
            _ => Some(false),
        }
    }

    /// After a command: blanks, then the end of the script, `;`, a newline, `}` or a comment.
    fn end_of_command(&mut self) -> bool {
        self.skip_blanks();
        matches!(self.peek(), None | Some(';' | '\n' | '\r' | '}' | '#'))
    }

    /// A label. It ends at whitespace or `;`, and for a branch also at `}`: where sed ends it later
    /// the braces will not balance and the script is refused, never the reverse.
    fn label(&mut self, branch: bool) -> bool {
        self.skip_blanks();
        while self
            .peek()
            .is_some_and(|c| !c.is_whitespace() && c != ';' && !(branch && c == '}'))
        {
            self.at += 1;
        }
        self.end_of_command()
    }

    /// The text of `a`, `i` and `c`: the classic `a\` newline form and the GNU one-liner, both read
    /// to the first newline that is not escaped. It swallows `;` and `}`, as sed does.
    fn text(&mut self) -> bool {
        self.skip_blanks();
        if self.peek() == Some('\\') {
            self.at += 1;
            self.skip_blanks();
            if self.peek() == Some('\r') {
                self.at += 1;
            }
            if self.peek() == Some('\n') {
                self.at += 1;
            }
        }
        while let Some(c) = self.peek() {
            match c {
                '\\' => self.at += 2,
                '\n' => break,
                _ => self.at += 1,
            }
        }
        self.at = self.at.min(self.chars.len());
        true
    }

    fn delimiter(&mut self) -> Option<char> {
        let delimiter = self.peek()?;
        if matches!(delimiter, '\n' | '\r' | '\\' | ' ' | '\t') {
            return None;
        }
        self.at += 1;
        Some(delimiter)
    }

    /// `s/regex/replacement/flags`, with `g p i I m M` and digits as the only flags.
    fn substitute(&mut self) -> bool {
        let Some(delimiter) = self.delimiter() else {
            return false;
        };
        let Some(after_regex) = scan_delimited(self.chars, self.at, delimiter, true) else {
            return false;
        };
        let Some(after_replacement) = scan_delimited(self.chars, after_regex, delimiter, false)
        else {
            return false;
        };
        self.at = after_replacement;
        while matches!(
            self.peek(),
            Some('g' | 'p' | 'i' | 'I' | 'm' | 'M' | '0'..='9')
        ) {
            self.at += 1;
        }
        self.end_of_command()
    }

    /// `y/source/target/`.
    fn transliterate(&mut self) -> bool {
        let Some(delimiter) = self.delimiter() else {
            return false;
        };
        let Some(after_source) = scan_delimited(self.chars, self.at, delimiter, false) else {
            return false;
        };
        let Some(after_target) = scan_delimited(self.chars, after_source, delimiter, false) else {
            return false;
        };
        self.at = after_target;
        self.end_of_command()
    }
}

/// PURE: the index just past the closing `delimiter` of a regex or replacement that starts at
/// `from`. A backslash takes the next character with it, so `\/` does not close it. In a regex a
/// `[...]` bracket expression is skipped whole; a delimiter or `\]` inside one is ambiguous between
/// sed versions, so it is refused (`None`) rather than guessed.
fn scan_delimited(chars: &[char], from: usize, delimiter: char, brackets: bool) -> Option<usize> {
    let mut at = from;
    loop {
        let c = *chars.get(at)?;
        if c == delimiter {
            return Some(at + 1);
        }
        match c {
            '\\' => {
                chars.get(at + 1)?;
                at += 2;
            }
            '[' if brackets => at = bracket_end(chars, at, delimiter)?,
            _ => at += 1,
        }
    }
}

/// PURE: the index just past the `]` closing the bracket expression opened at `open`.
fn bracket_end(chars: &[char], open: usize, delimiter: char) -> Option<usize> {
    let mut at = open + 1;
    if chars.get(at) == Some(&'^') {
        at += 1;
    }
    // A `]` straight after the opener is a member, not the close.
    if chars.get(at) == Some(&']') {
        at += 1;
    }
    loop {
        let c = *chars.get(at)?;
        if c == delimiter || c == '\n' {
            return None;
        }
        match c {
            ']' => return Some(at + 1),
            '[' if matches!(chars.get(at + 1), Some(':' | '.' | '=')) => {
                let kind = chars[at + 1];
                at += 2;
                loop {
                    let inner = *chars.get(at)?;
                    if inner == delimiter || inner == '\n' {
                        return None;
                    }
                    if inner == kind && chars.get(at + 1) == Some(&']') {
                        at += 2;
                        break;
                    }
                    at += 1;
                }
            }
            '\\' if chars.get(at + 1) == Some(&']') || chars.get(at + 1) == Some(&delimiter) => {
                return None;
            }
            _ => at += 1,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::reads_only;

    #[test]
    fn read_only_spellings_are_allowed() {
        for command in [
            "sed -n '/re/p' f",
            "sed 's/a/b/g' f",
            "sed -e 's/x/y/' -e '3d' f",
            "sed -E 's#a|b#c#2' f",
            "sed -n '1~2{p;=}' f",
            "sed '/^#/d;s/[[:space:]]*$//' f",
            "sed 'y/abc/xyz/' f",
            "sed '$!N;P;D' f",
            "sed '2a hello' f",
            "sed -n 1,40p f",
            "sed -nE 's/a/b/p' f",
            "sed -ne 'p' f",
            "sed --expression='s/a/b/' f",
            "sed -s -n '$=' a b",
            "sed '1,+2d;/a/,/b/I!d' f",
            r"sed '\,x,d' f",
            "sed ':a;N;$!ba;s/\\n/ /g' f",
            "sed '/x/{n;d}' f",
            "sed '/a/b end;s/x/y/;:end' f",
            "sed '1!G;h;$!d' f",
            "sed '1i\\\nheader' f",
            "sed 's/a\\/b/c/' f",
            "sed '5q' f",
            "sed -n '$p' -",
            "sed p",
        ] {
            assert!(reads_only(command), "{command}");
        }
    }

    #[test]
    fn writing_executing_and_unknown_spellings_are_refused() {
        for command in [
            "sed -i 's/a/b/' f",
            "sed -i.bak 's/a/b/' f",
            "sed --in-place 's/a/b/' f",
            "sed -ni p f",
            "sed -n p f -i",
            "sed -n p f '-i'",
            "sed 's/a/b/w out' f",
            "sed 's/a/b/e' f",
            "sed '1w out' f",
            "sed 'e ls' f",
            "sed -f script.sed f",
            "sed --file=script.sed f",
            "sed 'r /etc/passwd' f",
            "sed 'R /etc/passwd' f",
            "sed '/a/W out' f",
            "sed 's/a\\/b/c/w x' f",
            "sed 's/[/]/x/w y' f",
            "sed 's/a/b/ w x' f",
            "sed '/x/{p' f",
            "sed 'p}' f",
            "sed 'F' f",
            "sed --bogus p f",
            "sed -l 5 p f",
            "sed 's/a/b' f",
            "sed 'k' f",
            "sed",
            "sed -n",
            // The script is shell-expanded, or the operand leaves the tree.
            "sed -n \"10,$p\" f",
            "sed -n 10,$p f",
            "sed p ~/.ssh/id_rsa",
            "sed p ../../etc/passwd",
            "sed p *.rs",
            "sed 'a foo\nw out' f2 -i",
            // Text commands swallow the line, so a command after a newline is still seen.
            "sed '1a foo\nw out' f",
            "sed 'a\\\nfoo\nw out' f",
            "sed -e 'a foo' -e 'w out' f",
        ] {
            assert!(!reads_only(command), "{command}");
        }
    }

    #[test]
    fn a_semicolon_after_a_text_command_is_text_not_a_separator() {
        // `a` swallows the rest of its line, including a `w` that only looks like a command.
        assert!(reads_only("sed '1a foo; w out' f"));
    }
}
