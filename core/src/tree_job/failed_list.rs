//! The list of failed tests a red gate hands to its fix leaf, grouped by file, in the shape the
//! gate summary of `scripts/gates.sh` prints:
//!
//! ```text
//! failed tests: <total>
//! in <file>: <test>, <test>
//! ... and <M> more failed tests not named
//! ```
//!
//! The summary's own list is taken when the output has one; otherwise the list is built from the
//! failed test ids, so one fix run still addresses every failure together.

use crate::knowledge::strip_ansi;
use crate::verify::plan::Ticket;

/// The most tests a list names.
const NAMED_MAX: usize = 30;
/// The longest list kept, in bytes: room for `NAMED_MAX` sentence-like test names and their files.
pub(super) const LIST_MAX: usize = 3000;

const HEADER: &str = "failed tests: ";

fn is_header(line: &str) -> bool {
    line.strip_prefix(HEADER)
        .is_some_and(|total| !total.is_empty() && total.bytes().all(|b| b.is_ascii_digit()))
}

fn continues_block(line: &str) -> bool {
    (line.starts_with("in ") && line.contains(": ")) || line.starts_with("... and ")
}

/// Whether `text` holds a list.
pub(super) fn has_list(text: &str) -> bool {
    text.lines().any(|line| is_header(line.trim()))
}

/// The lists in `output`, trimmed, each distinct one once.
fn blocks(output: &str) -> Vec<String> {
    let output = strip_ansi(output);
    let mut found: Vec<String> = Vec::new();
    let mut lines = output.lines().map(str::trim).peekable();
    while let Some(line) = lines.next() {
        if !is_header(line) {
            continue;
        }
        let mut block = line.to_owned();
        while let Some(next) = lines.next_if(|next| continues_block(next)) {
            block.push('\n');
            block.push_str(next);
        }
        if !found.contains(&block) {
            found.push(block);
        }
    }
    found
}

/// `text` without its lists, so that a log tail does not repeat them.
pub(super) fn without_lists(text: &str) -> String {
    let mut inside = false;
    text.split_inclusive('\n')
        .filter(|line| {
            let line = line.trim();
            inside = is_header(line) || (inside && continues_block(line));
            !inside
        })
        .collect()
}

/// The test a nextest final-status line names: `FAIL [ 0.010s] (n/m) <binary> <test>`. `TRY n`
/// lines are attempts, not outcomes, and name none.
fn nextest_failed(line: &str) -> Option<&str> {
    const STATUSES: [&str; 7] = [
        "FAIL",
        "LEAK-FAIL",
        "EXEC-FAIL",
        "TIMEOUT",
        "SIGSEGV",
        "SIGABRT",
        "ABORT",
    ];
    let line = line.trim();
    let status = line.split_whitespace().next()?;
    if !STATUSES.contains(&status) || !line[status.len()..].trim_start().starts_with('[') {
        return None;
    }
    let after = line.split_once(']')?.1.trim_start();
    let after = match after
        .strip_prefix('(')
        .and_then(|rest| rest.split_once(')'))
    {
        Some((_, rest)) => rest,
        None => after,
    };
    after.split_whitespace().nth(1)
}

/// The failed tests the lines of `output` name (libtest and nextest), in order, once each.
pub(super) fn parsed_names(output: &str) -> Vec<String> {
    let output = strip_ansi(output);
    let mut names: Vec<String> = Vec::new();
    for line in output.lines().map(str::trim) {
        let libtest = line
            .strip_prefix("test ")
            .and_then(|rest| rest.strip_suffix(" ... FAILED"))
            .filter(|name| !name.contains(char::is_whitespace));
        if let Some(name) = libtest.or_else(|| nextest_failed(line))
            && !names.iter().any(|seen| seen == name)
        {
            names.push(name.to_owned());
        }
    }
    names
}

/// A test id as (file, test): vitest `file > ...`, pytest `file.py::...`, else the module path
/// without its `tests` module.
fn file_and_test(id: &str) -> (&str, &str) {
    if let Some(parts) = id.split_once(" > ") {
        return parts;
    }
    if let Some((file, test)) = id.split_once("::")
        && file.ends_with(".py")
    {
        return (file, test);
    }
    match id.rsplit_once("::") {
        Some((module, test)) => (module.strip_suffix("::tests").unwrap_or(module), test),
        None => ("(crate root)", id),
    }
}

/// The list of `names` (repeats ignored): the total, the first `NAMED_MAX` grouped by file and how
/// many are left unnamed. Empty without names.
pub(super) fn block_of(names: &[String]) -> String {
    let mut unique: Vec<&str> = Vec::new();
    for name in names {
        if !unique.contains(&name.as_str()) {
            unique.push(name);
        }
    }
    if unique.is_empty() {
        return String::new();
    }
    let mut files: Vec<(&str, Vec<&str>)> = Vec::new();
    for id in unique.iter().take(NAMED_MAX) {
        let (file, test) = file_and_test(id);
        match files.iter_mut().find(|(held, _)| *held == file) {
            Some((_, tests)) => tests.push(test),
            None => files.push((file, vec![test])),
        }
    }
    let mut block = format!("{HEADER}{}", unique.len());
    for (file, tests) in files {
        block.push_str(&format!("\nin {file}: {}", tests.join(", ")));
    }
    if unique.len() > NAMED_MAX {
        block.push_str(&format!(
            "\n... and {} more failed tests not named",
            unique.len() - NAMED_MAX
        ));
    }
    block
}

/// `list` within `LIST_MAX`, cut between two names and saying so.
fn capped(list: String) -> String {
    const CUT: &str = "\n... list cut";
    if list.len() <= LIST_MAX {
        return list;
    }
    let mut end = LIST_MAX - CUT.len();
    while !list.is_char_boundary(end) {
        end -= 1;
    }
    let head = &list[..end];
    let at = head.rfind(", ").max(head.rfind('\n')).unwrap_or(end);
    format!("{}{CUT}", &head[..at])
}

/// The list of the whole `output`: the one the gate summary printed, else one built from the
/// failed test lines. Empty when neither names a test.
pub(super) fn of_output(output: &str) -> String {
    let printed = blocks(output);
    if printed.is_empty() {
        capped(block_of(&parsed_names(output)))
    } else {
        capped(printed.join("\n"))
    }
}

/// The list to append to the summary of a red `ticket` for its failed units whose output printed
/// none: their recorded test ids, which cover what the kept tail lost. Indented like the gate's.
pub(super) fn unprinted(ticket: &Ticket) -> Option<String> {
    let mut names: Vec<String> = Vec::new();
    for unit in ticket.units.iter().filter(|unit| unit.status == "failed") {
        let tail = unit.output_tail.as_deref().unwrap_or("");
        if !blocks(tail).is_empty() {
            continue;
        }
        let recorded: Vec<String> = unit
            .failed_tests
            .iter()
            .flatten()
            .filter(|id| !crate::verify::failures::is_unnamed(id))
            .cloned()
            .collect();
        if recorded.is_empty() {
            names.extend(parsed_names(tail));
        } else {
            names.extend(recorded);
        }
    }
    let list = capped(block_of(&names));
    (!list.is_empty()).then(|| format!("\n      {}", list.replace('\n', "\n      ")))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names(ids: &[&str]) -> Vec<String> {
        ids.iter().map(|id| (*id).to_owned()).collect()
    }

    #[test]
    fn names_are_grouped_by_file_and_counted() {
        let list = block_of(&names(&[
            "a::b::tests::one",
            "c::tests::two",
            "a::b::tests::three",
            "a::b::tests::one",
            "tests/t.py::x",
            "lone",
        ]));
        assert_eq!(
            list,
            "failed tests: 5\nin a::b: one, three\nin c: two\nin tests/t.py: x\nin (crate root): lone"
        );
        assert_eq!(block_of(&[]), "");
    }

    #[test]
    fn at_most_thirty_are_named_and_the_total_is_kept() {
        let ids: Vec<String> = (0..45).map(|n| format!("m::tests::t{n:02}")).collect();
        let list = block_of(&ids);
        assert!(list.starts_with("failed tests: 45\nin m: t00, "), "{list}");
        assert!(list.contains("t29"), "{list}");
        assert!(!list.contains("t30"), "{list}");
        assert!(list.ends_with("... and 15 more failed tests not named"));
    }

    #[test]
    fn long_names_are_cut_between_names_within_the_cap() {
        let ids: Vec<String> = (0..30)
            .map(|n| format!("m::{}{n}", "x".repeat(200)))
            .collect();
        let list = capped(block_of(&ids));
        assert!(list.len() <= LIST_MAX, "{}", list.len());
        assert!(list.ends_with("\n... list cut"), "{list}");
    }

    #[test]
    fn the_printed_list_is_kept_whole_and_once() {
        let output = "      FAIL [   0.010s] c m::tests::a\n\
                      \ngates FAILED:\n  core: test\n      failed tests: 41\n      \
                      in src/a.rs: a, b\n      in src/b.rs: c\n      \
                      ... and 38 more failed tests not named\n      error: test run failed\n";
        let list = "failed tests: 41\nin src/a.rs: a, b\nin src/b.rs: c\n\
                    ... and 38 more failed tests not named";
        assert_eq!(of_output(&format!("{output}{output}")), list);
        let rest = without_lists(output);
        assert!(!has_list(&rest) && !rest.contains("src/a.rs"), "{rest}");
        assert!(rest.contains("error: test run failed"), "{rest}");
    }

    #[test]
    fn nextest_and_libtest_lines_build_the_list_when_none_was_printed() {
        let output = "        FAIL [   0.010s] (1/9) nucleos-core m::tests::boom\n\
                      \x20       TRY 1 FAIL [   0.010s] nucleos-core m::tests::flaky\n\
                      \x20       TIMEOUT [  60.000s] nucleos-app n::tests::hangs\n\
                      test m::tests::bang ... FAILED\nFAIL core: test\n";
        assert_eq!(
            of_output(output),
            "failed tests: 3\nin m: boom, bang\nin n: hangs"
        );
        assert_eq!(of_output("error: could not compile\n"), "");
    }
}
