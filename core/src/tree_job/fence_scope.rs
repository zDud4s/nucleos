//! What the path fence counts against a branch, and what it may let through on its own.
//!
//! Four filters sit in front of [`super::path_fence::check_leaf_diff`], and one rule behind it:
//!
//! - **Files that came from the integration branch.** A branch cut from a stale base, or one that
//!   merged `master`, shows master's own diff in `target...branch`. A file whose content on the
//!   branch equals the project's default branch is not the branch's work, so it is dropped before
//!   the fence looks at it.
//! - **Files no own commit touched.** Only files a non-merge commit on the branch's first-parent
//!   line touched (and no other ref has) count; the rest arrived by merging master, the feature
//!   branch or another branch, even if those moved on since.
//! - **Formatter-only changes.** The daemon's `nucleos: autoformat` commit runs `cargo fmt` over the
//!   whole crate, so it rewrites files the leaf never touched. A file whose two versions differ
//!   only in layout (whitespace outside string/char/comment text, trailing commas) is formatting,
//!   not a change.
//! - **Governance files** ([`is_governance_path`]) are never auto-widened.
//! - **Shared append-only files** ([`SHARED_APPEND_ONLY`]) are never fenced.
//! - **A small unowned remainder** (at most [`AUTO_WIDEN_MAX`] files, none declared by a working
//!   sibling) is widened into the branch's paths by the driver, with a feed line, instead of
//!   opening a decision.

use super::decision_kind::is_governance_path;
use super::docs_paths::owns;

/// Files any leaf may change whatever its `paths`, because every leaf appends to them and a
/// conflict is resolved by regenerating, not by choosing a side.
///
/// - `core/MODULE_MAP.md`: one row per module; leaves add rows, a merge conflict is cleared by
///   `scripts/fix_module_map.py`. Without the exemption a leaf blocks on a one-line row owned by
///   whichever sibling is still running.
pub(super) const SHARED_APPEND_ONLY: &[&str] = &["core/MODULE_MAP.md"];

/// Out-of-path files a driver may widen into a branch's paths on its own; more than this goes to
/// the owner.
pub(super) const AUTO_WIDEN_MAX: usize = 5;

pub(super) fn is_shared_append_only(file: &str) -> bool {
    SHARED_APPEND_ONLY.contains(&file)
}

/// `changed` without the files that are identical to the integration branch: `differing` is what
/// `git diff --name-only <integration> <branch>` lists.
pub(super) fn not_from_integration(changed: &[String], differing: &[String]) -> Vec<String> {
    changed
        .iter()
        .filter(|file| differing.contains(file))
        .cloned()
        .collect()
}

/// `changed` reduced to the branch's own work: a file stays only when it differs from the current
/// default branch (`vs_default`) AND from the default-branch commit the branch merged
/// (`vs_merge_base`, `git diff --name-only <merge-base> <branch>`), so files that merely equal an
/// older merged master drop out.
pub(super) fn own_work(
    changed: &[String],
    vs_default: &[String],
    vs_merge_base: &[String],
) -> Vec<String> {
    not_from_integration(&not_from_integration(changed, vs_default), vs_merge_base)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Lang {
    Rust,
    Go,
    Script,
}

fn lang_of(file: &str) -> Option<Lang> {
    let ext = |e: &str| file.ends_with(e);
    if ext(".rs") {
        Some(Lang::Rust)
    } else if ext(".go") {
        Some(Lang::Go)
    } else if [".ts", ".tsx", ".js", ".jsx", ".mjs"]
        .iter()
        .any(|e| ext(e))
    {
        Some(Lang::Script)
    } else {
        None
    }
}

fn is_ident(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

/// Words after which a `(` opens a tuple or a condition, not a call.
const NOT_CALLEES: &[&str] = &[
    "return", "in", "if", "match", "while", "for", "let", "else", "break", "yield", "as", "mut",
    "move", "ref", "await",
];

/// Whether a `(` written right after `out` is a call (or macro call): `f(`, `vec!(`.
fn call_like(out: &str) -> bool {
    if out.ends_with('!') {
        return true;
    }
    let head = out.trim_end_matches(is_ident);
    let word = &out[head.len()..];
    !word.is_empty() && !NOT_CALLEES.contains(&word)
}

/// Index of the closing `quote` of the literal that opens at `start`, or `None` when unterminated.
fn scan_quoted(cs: &[char], start: usize, quote: char, escapes: bool) -> Option<usize> {
    let mut j = start + 1;
    while j < cs.len() {
        if escapes && cs[j] == '\\' {
            j += 2;
        } else if cs[j] == quote {
            return Some(j);
        } else {
            j += 1;
        }
    }
    None
}

/// A source reduced to what a formatter leaves alone: string, char and comment text verbatim;
/// whitespace outside them dropped (kept as one space only between two identifier characters); a
/// trailing comma dropped before a closer. In Rust a comma before `)` is dropped only for a call
/// or a group that has another comma, so the one-element tuple `(a,)` never equals `(a)`.
/// `None` when a literal cannot be scanned: the file is then not format-only.
fn skeleton(lang: Lang, source: &str) -> Option<String> {
    struct Group {
        call_like: bool,
        commas: usize,
    }
    let cs: Vec<char> = source.chars().collect();
    let mut out = String::new();
    let mut stack: Vec<Group> = Vec::new();
    let mut space = false;
    let mut i = 0;
    while i < cs.len() {
        let c = cs[i];
        let next = cs.get(i + 1).copied();
        if c.is_whitespace() {
            space = true;
            i += 1;
            continue;
        }
        // Comments are text: copied verbatim (a line comment loses only trailing blanks).
        if c == '/' && next == Some('/') {
            let end = cs[i..]
                .iter()
                .position(|x| *x == '\n')
                .map_or(cs.len(), |p| i + p);
            let text: String = cs[i..end].iter().collect();
            out.push_str(text.trim_end());
            out.push('\n');
            space = false;
            i = end;
            continue;
        }
        if c == '/' && next == Some('*') {
            let end = (i + 2..cs.len().saturating_sub(1))
                .find(|j| cs[*j] == '*' && cs[*j + 1] == '/')?
                + 2;
            out.extend(&cs[i..end]);
            space = false;
            i = end;
            continue;
        }
        // Rust raw strings `r"..."`, `r#"..."#`, `br"..."`.
        if lang == Lang::Rust && c == 'r' {
            let mut before = out.chars().rev();
            let starts_word = match before.next() {
                None => true,
                Some('b') => before.next().is_none_or(|p| !is_ident(p)),
                Some(p) => !is_ident(p),
            };
            let mut j = i + 1;
            while cs.get(j) == Some(&'#') {
                j += 1;
            }
            if starts_word && cs.get(j) == Some(&'"') {
                let hashes = j - i - 1;
                let end = (j + 1..cs.len()).find(|k| {
                    cs[*k] == '"' && (1..=hashes).all(|h| cs.get(*k + h) == Some(&'#'))
                })? + hashes;
                out.extend(&cs[i..=end]);
                space = false;
                i = end + 1;
                continue;
            }
        }
        let literal_end = match c {
            '"' => Some(scan_quoted(&cs, i, '"', true)?),
            '`' if lang != Lang::Rust => Some(scan_quoted(&cs, i, '`', lang == Lang::Script)?),
            '\'' if lang == Lang::Script => Some(scan_quoted(&cs, i, '\'', true)?),
            // A Rust or Go char literal; anything else after `'` is a lifetime or label.
            '\'' if next == Some('\\') => Some(scan_quoted(&cs, i, '\'', true)?),
            '\'' if cs.get(i + 2) == Some(&'\'') => Some(i + 2),
            _ => None,
        };
        if let Some(end) = literal_end {
            out.extend(&cs[i..=end]);
            space = false;
            i = end + 1;
            continue;
        }
        match c {
            '(' | '[' | '{' => stack.push(Group {
                call_like: c == '(' && lang == Lang::Rust && call_like(&out),
                commas: 0,
            }),
            ')' | ']' | '}' => {
                stack.pop();
            }
            ',' => {
                let after = cs[i + 1..].iter().find(|x| !x.is_whitespace()).copied();
                let group = stack.last_mut();
                let droppable = match after {
                    Some(')') if lang == Lang::Rust => {
                        group.as_ref().is_some_and(|g| g.call_like || g.commas >= 1)
                    }
                    Some(')' | ']' | '}') => true,
                    _ => false,
                };
                if let Some(group) = group {
                    group.commas += 1;
                }
                space = false;
                i += 1;
                if !droppable {
                    out.push(',');
                }
                continue;
            }
            _ => {}
        }
        if space && is_ident(c) && out.chars().last().is_some_and(is_ident) {
            out.push(' ');
        }
        space = false;
        out.push(c);
        i += 1;
    }
    Some(out)
}

/// Whether `file` is a formatted language and its two versions differ only in layout.
pub(super) fn same_modulo_format(file: &str, before: &str, after: &str) -> bool {
    let Some(lang) = lang_of(file) else {
        return false;
    };
    match (skeleton(lang, before), skeleton(lang, after)) {
        (Some(a), Some(b)) => a == b,
        _ => false,
    }
}

/// Whether an out-of-path set may be widened by the driver: small, non-empty, none of it
/// declared by a sibling that is still working (`taken` is that overlap), and none of it a
/// governance file (those are never widened automatically).
pub(super) fn auto_widen_ok(outside: &[String], taken: &[String]) -> bool {
    !outside.is_empty()
        && outside.len() <= AUTO_WIDEN_MAX
        && taken.is_empty()
        && !outside.iter().any(|file| is_governance_path(file))
}

/// `paths` plus `files`, each as an exact path, without duplicates or files already owned.
pub(super) fn widened(paths: &[String], files: &[String]) -> Vec<String> {
    let mut out = paths.to_vec();
    for file in files {
        if !out.iter().any(|glob| owns(glob, file)) {
            out.push(file.clone());
        }
    }
    out
}

/// The feed line written when the driver widens a branch itself.
pub(super) fn widen_note(goal: &str, branch: &str, files: &[String]) -> String {
    format!(
        "{goal}: the tree widened the paths of branch {branch} by itself (fence) — {} unowned \
         file(s), no working sibling declares them: {}",
        files.len(),
        files.join(", ")
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(items: &[&str]) -> Vec<String> {
        items.iter().map(|item| (*item).to_owned()).collect()
    }

    #[test]
    fn files_equal_to_the_integration_branch_are_dropped() {
        let changed = s(&["README.md", "core/src/a.rs", ".config/nextest.toml"]);
        let differing = s(&["core/src/a.rs"]);
        assert_eq!(
            not_from_integration(&changed, &differing),
            s(&["core/src/a.rs"])
        );
        assert!(not_from_integration(&changed, &[]).is_empty());
    }

    #[test]
    fn files_equal_to_an_older_merged_master_are_dropped() {
        let changed = s(&["merged.rs", "own.rs", "moved.rs"]);
        let vs_default = s(&["merged.rs", "own.rs", "moved.rs"]);
        let vs_merge_base = s(&["own.rs", "moved.rs"]);
        assert_eq!(
            own_work(&changed, &vs_default, &vs_merge_base),
            s(&["own.rs", "moved.rs"])
        );
        // Equal to current master: dropped whatever the merge base says.
        assert_eq!(
            own_work(&changed, &s(&["own.rs"]), &changed),
            s(&["own.rs"])
        );
    }

    #[test]
    fn a_rustfmt_rewrite_is_not_a_change() {
        let before = "assert!(\n    decision.reason.contains(\"x\"),\n    \"{}\",\n    decision.reason\n);\n";
        let after = "assert!(\n    decision\n        .reason\n        .contains(\"x\"),\n    \"{}\",\n    decision.reason\n);\n";
        assert!(same_modulo_format("core/src/hooks.rs", before, after));
        // A trailing comma added by the formatter is layout too.
        assert!(same_modulo_format("a.rs", "f(a,\n b)", "f(\n a,\n b,\n)"));
    }

    #[test]
    fn a_real_edit_or_an_unformatted_file_is_still_a_change() {
        assert!(!same_modulo_format("a.rs", "let x = 1;", "let x = 2;"));
        assert!(!same_modulo_format("notes.md", "a b", "a  b"));
        assert!(!same_modulo_format("a.rs", "", "fn f() {}"));
    }

    #[test]
    fn formatting_never_hides_string_or_tuple_changes() {
        assert!(!same_modulo_format(
            "a.rs",
            "let s = \"a b\";",
            "let s = \"ab\";"
        ));
        assert!(!same_modulo_format(
            "a.rs",
            "let s = \"a,b\";",
            "let s = \"ab\";"
        ));
        assert!(!same_modulo_format("a.ts", "f('a b')", "f('ab')"));
        assert!(!same_modulo_format("a.rs", "let t = (a);", "let t = (a,);"));
        assert!(!same_modulo_format(
            "a.rs",
            "let x: (u8,) = y;",
            "let x: (u8) = y;"
        ));
        assert!(!same_modulo_format(
            "a.rs",
            "let s = r\"a b\";",
            "let s = r\"ab\";"
        ));
        // An unterminated literal is never format-only.
        assert!(!same_modulo_format("a.rs", "let s = \"a;", "let s = \"a;"));
        // Real rustfmt rewraps still are.
        assert!(same_modulo_format(
            "a.rs",
            "f(a, b)",
            "f(\n    a,\n    b,\n)"
        ));
        assert!(same_modulo_format(
            "a.rs",
            "let x = foo(a, b).bar();",
            "let x = foo(a, b)\n    .bar();"
        ));
        assert!(same_modulo_format(
            "a.rs",
            "let t = (a, b);",
            "let t = (\n    a,\n    b,\n);"
        ));
        assert!(same_modulo_format(
            "a.rs",
            "let s = \"a b\";",
            "let s =\n    \"a b\";"
        ));
        assert!(same_modulo_format("a.ts", "f(a, b)", "f(\n  a,\n  b,\n)"));
    }

    #[test]
    fn a_governance_file_is_never_auto_widened() {
        assert!(auto_widen_ok(&s(&["core/src/a.rs", "core/src/b.rs"]), &[]));
        assert!(!auto_widen_ok(
            &s(&["core/src/a.rs", "nucleos.tests.yaml"]),
            &[]
        ));
        assert!(!auto_widen_ok(
            &s(&["core/src/a.rs", "core/Cargo.toml"]),
            &[]
        ));
        assert!(!auto_widen_ok(&s(&["core/src/a.rs", ".claude/x.md"]), &[]));
    }

    #[test]
    fn the_module_map_is_the_only_shared_file() {
        assert!(is_shared_append_only("core/MODULE_MAP.md"));
        assert!(!is_shared_append_only("core/src/hooks.rs"));
    }

    #[test]
    fn a_small_unowned_set_is_widened_and_a_large_or_owned_one_is_not() {
        let few = s(&["a", "b", "c", "d", "e"]);
        assert!(auto_widen_ok(&few, &[]));
        assert!(!auto_widen_ok(&s(&["a", "b", "c", "d", "e", "f"]), &[]));
        assert!(!auto_widen_ok(&few, &s(&["a"])));
        assert!(!auto_widen_ok(&[], &[]));
    }

    #[test]
    fn widening_adds_each_file_once() {
        let paths = s(&["core/src/x/**"]);
        let files = s(&["core/src/x/a.rs", "core/src/hooks.rs", "core/src/hooks.rs"]);
        assert_eq!(
            widened(&paths, &files),
            s(&["core/src/x/**", "core/src/hooks.rs"])
        );
    }

    #[test]
    fn the_widen_note_names_the_branch_and_files() {
        let note = widen_note("goal", "leaf-1", &s(&["a.rs", "b.rs"]));
        assert!(
            note.contains("leaf-1") && note.contains("a.rs, b.rs") && note.contains("2 unowned")
        );
    }
}
