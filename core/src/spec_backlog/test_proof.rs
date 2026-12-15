//! Deterministic proof of a criterion that names a test: the test exists, unignored, in the
//! worktree's test code, and the gate the caller measured on that checkout is green. No reviewer
//! run, and never a doubt.
//!
//! A green gate stores no list of passed tests, so a green verify of the audited checkout plus the
//! test's existence is the proof. Rust, Python and Go tests are recognised.

use std::path::Path;

use super::model::{Criterion, CriterionKind};

/// A file larger than this is not searched.
const SEARCH_READ_LIMIT: u64 = 4 * 1024 * 1024;

/// What the caller measured on the audited checkout. An unmeasured gate has no value here: the
/// audit holds before asking.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GateResult {
    Green,
    /// The names of the tests that failed; empty when the gate failed before running any.
    Red {
        failed: Vec<String>,
        /// The tests the gate's log shows as passed; one named here and not in `failed` is proven
        /// although the gate as a whole is red.
        passed: Vec<String>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TestProof {
    /// Met; `evidence` is the `file:line` of the first named test.
    Proven { evidence: String },
    /// Unmet, with what to tell the tree.
    Refuted { reason: String },
}

/// A test name read from a criterion. An `optional` one is a `cargo test` filter, which may as well
/// name a module: it counts only when a test of that name exists.
#[derive(Debug, Clone, PartialEq, Eq)]
struct NamedTest {
    name: String,
    optional: bool,
}

/// The test names the criterion's verify hint gives (its text too, for a `test` criterion), in
/// order, once each.
fn named_in(criterion: &Criterion) -> Vec<NamedTest> {
    let mut found: Vec<NamedTest> = Vec::new();
    let text = (criterion.kind == CriterionKind::Test).then_some(criterion.text.as_str());
    for source in criterion.verify_hint.as_deref().into_iter().chain(text) {
        let mut previous = String::new();
        // Inside `test a, b and c`.
        let mut listing = false;
        let mut cargo = false;
        let mut flag_value = false;
        for raw in source.split_whitespace() {
            let quoted = raw.trim_matches(|c: char| "`'\"()[]<>{},;.!?".contains(c));
            let token = quoted.trim_matches(|c: char| "`'\":".contains(c));
            let lower = token.to_ascii_lowercase();
            if matches!(lower.as_str(), "test" | "teste" | "tests" | "testes") {
                cargo |= previous == "cargo" || previous == "nextest";
                listing = !cargo;
                previous = lower;
                continue;
            }
            previous = lower;
            if flag_value {
                flag_value = false;
                continue;
            }
            if cargo
                && matches!(
                    token,
                    "-p" | "--package" | "--test" | "--bin" | "--features"
                )
            {
                flag_value = true;
                continue;
            }
            if matches!(token, "" | "and" | "e") {
                continue;
            }
            // A pytest node id keeps only what follows the file.
            let path = match token.split_once("::") {
                Some((head, tail)) if head.contains(['/', '.']) => tail,
                _ => token,
            };
            // A trailing `::` is a module filter, not a test.
            let is_path = !quoted.ends_with("::")
                && path
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == ':');
            let name = path.rsplit("::").next().unwrap_or("");
            let shaped = name.contains('_')
                || path.contains("::")
                || (name.len() > 4 && name.starts_with("Test"));
            let explicit = is_path
                && !name.is_empty()
                && ((listing && shaped)
                    || path.starts_with("tests::")
                    || path.contains("::tests::")
                    || name.starts_with("test_"));
            let filter = !explicit && cargo && is_path && !name.is_empty() && shaped;
            listing &= explicit;
            if (explicit || filter) && !found.iter().any(|test| test.name == path) {
                found.push(NamedTest {
                    name: path.to_owned(),
                    optional: filter,
                });
            }
        }
    }
    found
}

/// Whether the criterion is a test criterion: its kind is `test`, or its verify hint names a test.
/// The owner's `decision` criteria never are.
pub fn is_test_criterion(criterion: &Criterion) -> bool {
    match criterion.kind {
        CriterionKind::Decision => false,
        CriterionKind::Test => true,
        _ => named_in(criterion).iter().any(|test| !test.optional),
    }
}

/// Proves or refutes a test criterion from the worktree and the gate. `cited_tests` are the report's
/// test names for this criterion, used only for a `test` criterion that names none itself.
///
/// `None` means there is no named test to decide from, so the criterion is the reviewer's: not a
/// test criterion, or one such as "the suite passes". Reads the worktree synchronously.
pub fn prove(
    worktree: &Path,
    criterion: &Criterion,
    cited_tests: &[String],
    gate: &GateResult,
) -> Option<TestProof> {
    if criterion.kind == CriterionKind::Decision {
        return None;
    }
    let mut named = named_in(criterion);
    if named.is_empty() && criterion.kind == CriterionKind::Test {
        named = cited_tests
            .iter()
            .map(|name| NamedTest {
                name: name.clone(),
                optional: false,
            })
            .collect();
    }
    let mut evidence = None;
    for test in &named {
        match find_test(worktree, &test.name) {
            Found::At(location) => {
                let name = last_segment(&test.name);
                let seen_passing = matches!(gate, GateResult::Red { failed, passed }
                    if passed.iter().any(|ok| last_segment(ok) == name)
                        && !failed.iter().any(|bad| last_segment(bad) == name));
                if let GateResult::Red { failed, .. } = gate
                    && !seen_passing
                {
                    let reason = if failed.iter().any(|failed| last_segment(failed) == name) {
                        format!("the test `{}` failed in the gate", test.name)
                    } else {
                        format!(
                            "the gate is red, so the test `{}` is not proven to pass",
                            test.name
                        )
                    };
                    return Some(TestProof::Refuted { reason });
                }
                evidence.get_or_insert(location);
            }
            Found::Ignored(location) => {
                return Some(TestProof::Refuted {
                    reason: format!("the test `{}` is ignored ({location})", test.name),
                });
            }
            Found::Nowhere if test.optional => {}
            Found::Nowhere => {
                return Some(TestProof::Refuted {
                    reason: format!("the test `{}` does not exist in the worktree", test.name),
                });
            }
        }
    }
    evidence.map(|evidence| TestProof::Proven { evidence })
}

fn last_segment(name: &str) -> &str {
    name.rsplit("::").next().unwrap_or(name)
}

enum Found {
    /// `file:line`, relative to the worktree with `/`.
    At(String),
    Ignored(String),
    Nowhere,
}

/// The test called `name` (possibly `module::name`) in the worktree. Among several of that name, the
/// one whose path holds more of the modules wins, then a running one over an ignored one.
fn find_test(worktree: &Path, name: &str) -> Found {
    let wanted = last_segment(name);
    let modules: Vec<&str> = name
        .split("::")
        .filter(|segment| !matches!(*segment, "tests" | "crate") && *segment != wanted)
        .collect();
    let mut files = Vec::new();
    source_files(worktree, "", &mut files);
    files.sort();
    let mut best: Option<((usize, bool), String)> = None;
    for file in files {
        let full = worktree.join(&file);
        if std::fs::metadata(&full).is_ok_and(|meta| meta.len() > SEARCH_READ_LIMIT) {
            continue;
        }
        let Ok(text) = std::fs::read_to_string(&full) else {
            continue;
        };
        if !text.contains(wanted) {
            continue;
        }
        let segments: Vec<&str> = file
            .split('/')
            .map(|segment| segment.split('.').next().unwrap_or(segment))
            .collect();
        let score = modules
            .iter()
            .filter(|module| segments.contains(module))
            .count();
        for (line, ignored) in tests_named(&file, &text, wanted) {
            let rank = (score, !ignored);
            if best.as_ref().is_none_or(|(held, _)| rank > *held) {
                best = Some((rank, format!("{file}:{line}")));
            }
        }
    }
    match best {
        Some(((_, true), location)) => Found::At(location),
        Some((_, location)) => Found::Ignored(location),
        None => Found::Nowhere,
    }
}

/// The source files under `worktree`, skipping hidden, vendored and build directories and links.
fn source_files(worktree: &Path, directory: &str, out: &mut Vec<String>) {
    let Ok(entries) = std::fs::read_dir(worktree.join(directory)) else {
        return;
    };
    for entry in entries.flatten() {
        let Ok(kind) = entry.file_type() else {
            continue;
        };
        let name = entry.file_name().to_string_lossy().into_owned();
        let path = if directory.is_empty() {
            name.clone()
        } else {
            format!("{directory}/{name}")
        };
        if kind.is_dir() {
            let skipped = name.starts_with('.')
                || matches!(name.as_str(), "target" | "node_modules" | "vendor");
            if !skipped {
                source_files(worktree, &path, out);
            }
        } else if kind.is_file()
            && (name.ends_with(".rs")
                || name.ends_with("_test.go")
                || (name.ends_with(".py")
                    && (name.starts_with("test_") || name.ends_with("_test.py"))))
        {
            out.push(path);
        }
    }
}

/// The line of each test function called `name` in `text`, and whether it is ignored or skipped.
fn tests_named(file: &str, text: &str, name: &str) -> Vec<(usize, bool)> {
    let rust = file.ends_with(".rs");
    let go = file.ends_with(".go");
    let mut found = Vec::new();
    // The attributes (or decorators) waiting for the item they sit on.
    let mut attributes: Vec<String> = Vec::new();
    // An attribute still open at the end of its line, and its bracket depth.
    let mut open = String::new();
    let mut depth = 0i32;
    for (index, line) in text.lines().enumerate() {
        let mut rest = line.trim();
        if rust {
            // Takes the attributes off the front of the line.
            while depth > 0 || rest.starts_with("#[") {
                let mut end = None;
                for (at, c) in rest.char_indices() {
                    match c {
                        '[' => depth += 1,
                        ']' => {
                            depth -= 1;
                            if depth == 0 {
                                end = Some(at + 1);
                                break;
                            }
                        }
                        _ => {}
                    }
                }
                let Some(end) = end else {
                    open.push_str(rest);
                    rest = "";
                    break;
                };
                open.push_str(&rest[..end]);
                attributes.push(std::mem::take(&mut open));
                rest = rest[end..].trim_start();
            }
            if rest.is_empty() || rest.starts_with("//") {
                continue;
            }
        } else if rest.starts_with('@') {
            attributes.push(rest.to_owned());
            continue;
        } else if rest.is_empty() || rest.starts_with('#') || rest.starts_with("//") {
            continue;
        }
        let mut head = rest;
        for prefix in ["pub(crate) ", "pub(super) ", "pub ", "async ", "unsafe "] {
            head = head.strip_prefix(prefix).unwrap_or(head);
        }
        let keyword = if rust {
            "fn "
        } else if go {
            "func "
        } else {
            "def "
        };
        let is_it = head
            .strip_prefix(keyword)
            .and_then(|after| after.strip_prefix(name))
            .is_some_and(|after| after.starts_with(['(', '<']));
        let is_test = if rust {
            attributes
                .iter()
                .any(|attribute| is_test_attribute(attribute))
        } else if go {
            name.starts_with("Test")
        } else {
            name.starts_with("test")
        };
        if is_it && is_test {
            let ignored = attributes.iter().any(|attribute| {
                if rust {
                    attribute.starts_with("#[ignore")
                        || (attribute.starts_with("#[cfg_attr") && attribute.contains("ignore"))
                } else {
                    attribute.contains("skip")
                }
            });
            found.push((index + 1, ignored));
        }
        attributes.clear();
    }
    found
}

/// `#[test]`, `#[tokio::test(..)]`, `#[rstest]`, `#[test_case(..)]`.
fn is_test_attribute(attribute: &str) -> bool {
    let path = attribute
        .trim_start_matches("#[")
        .split(['(', ']', '='])
        .next()
        .unwrap_or("")
        .trim();
    matches!(last_segment(path), "test" | "rstest" | "test_case")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::spec_backlog::model::CriterionStatus;

    fn criterion(kind: CriterionKind, text: &str, hint: Option<&str>) -> Criterion {
        Criterion {
            id: 1,
            spec_id: "spec-1".to_owned(),
            ordinal: 1,
            text: text.to_owned(),
            kind,
            verify_hint: hint.map(str::to_owned),
            status: CriterionStatus::Open,
            evidence: None,
            reviewer_run_id: None,
            spec_sha: "sha-1".to_owned(),
            checked_at: None,
        }
    }

    fn names(criterion: &Criterion) -> Vec<(String, bool)> {
        named_in(criterion)
            .into_iter()
            .map(|test| (test.name, test.optional))
            .collect()
    }

    #[test]
    fn test_names_are_read_from_the_hint() {
        let read = |hint: &str| names(&criterion(CriterionKind::Behavior, "It works", Some(hint)));
        let explicit = |name: &str| (name.to_owned(), false);

        assert_eq!(
            read("`core/src/audit.rs`, teste `named_one_is_proved`."),
            vec![explicit("named_one_is_proved")]
        );
        assert_eq!(
            read("tests `a_b`, `c_d` and x::tests::e"),
            vec![explicit("a_b"), explicit("c_d"), explicit("x::tests::e")]
        );
        assert_eq!(
            read("tests/test_x.py::test_adds"),
            vec![explicit("test_adds")]
        );
        assert_eq!(
            read("cargo test -p my_crate --lib some_filter report::"),
            vec![("some_filter".to_owned(), true)]
        );
        assert!(read("the test suite passes, see `needs_owner` in src/a_b.rs").is_empty());
        assert!(!is_test_criterion(&criterion(
            CriterionKind::Decision,
            "Pick one",
            Some("test `a_b`")
        )));
    }

    #[test]
    fn a_named_test_is_proven_or_refuted_never_doubted() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("src")).unwrap();
        std::fs::write(
            dir.path().join("src/widget.rs"),
            "fn not_a_test() {}\n\
             #[cfg(test)]\n\
             mod tests {\n\
             \x20   #[tokio::test(\n\
             \x20       flavor = \"multi_thread\"\n\
             \x20   )]\n\
             \x20   async fn it_renders() {}\n\
             \x20   #[test]\n\
             \x20   #[ignore = \"slow\"]\n\
             \x20   fn it_scrolls() {}\n\
             }\n",
        )
        .unwrap();
        let prove_hint = |hint: &str, gate: &GateResult| {
            prove(
                dir.path(),
                &criterion(CriterionKind::Behavior, "It works", Some(hint)),
                &[],
                gate,
            )
        };
        let refuted = |proof: Option<TestProof>| match proof {
            Some(TestProof::Refuted { reason }) => reason,
            other => panic!("not refuted: {other:?}"),
        };
        let green = GateResult::Green;

        assert_eq!(
            prove_hint("test `widget::tests::it_renders`", &green),
            Some(TestProof::Proven {
                evidence: "src/widget.rs:7".to_owned()
            })
        );
        let red = GateResult::Red {
            failed: vec!["widget::tests::it_renders".to_owned()],
            passed: Vec::new(),
        };
        assert!(refuted(prove_hint("test `it_renders`", &red)).contains("failed"));
        let broken = GateResult::Red {
            failed: Vec::new(),
            passed: Vec::new(),
        };
        assert!(refuted(prove_hint("test `it_renders`", &broken)).contains("not proven"));
        // A red gate whose log shows the test passing still proves it.
        let other_red = GateResult::Red {
            failed: vec!["other::tests::broken".to_owned()],
            passed: vec!["widget::tests::it_renders".to_owned()],
        };
        assert_eq!(
            prove_hint("test `it_renders`", &other_red),
            Some(TestProof::Proven {
                evidence: "src/widget.rs:7".to_owned()
            })
        );
        assert!(refuted(prove_hint("test `it_scrolls`", &green)).contains("ignored"));
        assert!(refuted(prove_hint("test `it_is_missing`", &green)).contains("does not exist"));
        assert!(refuted(prove_hint("test `not_a_test`", &green)).contains("does not exist"));
        // A filter naming no test, and a suite criterion, are the reviewer's.
        assert_eq!(prove_hint("cargo test --lib some_module", &green), None);
        assert_eq!(prove_hint("cargo test", &green), None);
        // A `test` criterion that names none takes the report's cited test.
        let suite = criterion(CriterionKind::Test, "Rendering is tested", None);
        assert!(matches!(
            prove(dir.path(), &suite, &["it_renders".to_owned()], &green),
            Some(TestProof::Proven { .. })
        ));
    }
}
