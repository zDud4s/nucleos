//! Every data backfill under `core/src` must be registered by `core/src/main.rs`.
//!
//! A `pub fn register_backfill` nobody calls compiles, passes its own tests and never runs, so the
//! rows it should move stay where they were. This reads the sources as text and matches calls by
//! module path, because several modules use the same function name.

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};

const NAMES: [&str; 2] = ["register_backfill", "register_backfills"];

/// The crates a path in `main.rs` may start with when it names a module of `core/src`.
const CRATES: [&str; 4] = ["nucleos_core", "nucleos_app", "nucleos_http", "crate"];

/// `core/`, two levels above the `nucleos-daemon` package this test runs in. Resolved at runtime,
/// not with `env!`, for the reason `module_map.rs` gives.
fn core_root() -> PathBuf {
    let package = std::env::current_dir().expect("the working directory should be readable");
    let root = package
        .parent()
        .and_then(Path::parent)
        .expect("the daemon package sits two levels below core/")
        .to_path_buf();
    assert!(
        root.join("src/main.rs").is_file(),
        "{} has no src/main.rs; run this test through cargo",
        root.display()
    );
    root
}

/// `source` with comments and the contents of string literals blanked, so that neither a
/// commented-out call nor a quoted one counts.
fn code_only(source: &str) -> String {
    let chars = source.chars().collect::<Vec<_>>();
    let at = |i: usize| chars.get(i).copied();
    let mut out = String::with_capacity(source.len());
    let mut i = 0;
    while let Some(c) = at(i) {
        let next = at(i + 1);
        if c == '/' && next == Some('/') {
            while at(i).is_some_and(|c| c != '\n') {
                i += 1;
            }
        } else if c == '/' && next == Some('*') {
            let mut depth = 0;
            while let Some(c) = at(i) {
                if c == '/' && at(i + 1) == Some('*') {
                    depth += 1;
                    i += 2;
                } else if c == '*' && at(i + 1) == Some('/') {
                    depth -= 1;
                    i += 2;
                    if depth == 0 {
                        break;
                    }
                } else {
                    if c == '\n' {
                        out.push('\n');
                    }
                    i += 1;
                }
            }
            out.push(' ');
        } else if c == '\'' && next == Some('\\') {
            // An escaped char literal (`'\''`, `'\n'`): skip to its closing quote.
            i += 3;
            while at(i).is_some_and(|c| c != '\'') {
                i += 1;
            }
            i += 1;
            out.push(' ');
        } else if c == '\'' && at(i + 2) == Some('\'') {
            i += 3;
            out.push(' ');
        } else if c == '"' {
            // A raw string is `r`, some `#`, then the quote; it ends at the quote and as many `#`.
            let hashes = chars[..i].iter().rev().take_while(|&&c| c == '#').count();
            let raw = i > hashes && chars[i - hashes - 1] == 'r';
            i += 1;
            while let Some(c) = at(i) {
                if !raw && c == '\\' {
                    i += 2;
                    continue;
                }
                i += 1;
                if c == '"' && (!raw || (0..hashes).all(|n| at(i + n) == Some('#'))) {
                    break;
                }
            }
            out.push_str("\"\"");
        } else {
            out.push(c);
            i += 1;
        }
    }
    out
}

fn is_path_char(c: char) -> bool {
    c.is_alphanumeric() || c == '_' || c == ':'
}

/// The paths of the backfill registrations `code` calls, without the leading crate name.
fn called_paths(code: &str) -> BTreeSet<String> {
    let mut found = BTreeSet::new();
    for (open, _) in code.match_indices('(') {
        let before = code[..open].trim_end();
        let head = before.trim_end_matches(is_path_char);
        if head.trim_end().ends_with("fn") {
            continue;
        }
        let Some((first, rest)) = before[head.len()..].split_once("::") else {
            continue;
        };
        let name = rest.rsplit("::").next().unwrap_or(rest);
        if CRATES.contains(&first) && NAMES.contains(&name) {
            found.insert(rest.to_owned());
        }
    }
    found
}

/// The module path of a file, from its path under `core/src` (`a/b.rs` and `a/b/mod.rs` are `a::b`).
fn module_of(relative: &Path) -> Vec<String> {
    let mut parts = relative
        .with_extension("")
        .components()
        .map(|part| part.as_os_str().to_string_lossy().into_owned())
        .collect::<Vec<_>>();
    if parts
        .last()
        .is_some_and(|last| last == "mod" || last == "lib")
    {
        parts.pop();
    }
    parts
}

/// Every `.rs` file under `core/src`, as its module path and its code.
fn modules(src: &Path) -> Vec<(Vec<String>, String)> {
    let mut found = Vec::new();
    let mut pending = vec![src.to_path_buf()];
    while let Some(dir) = pending.pop() {
        for entry in fs::read_dir(&dir).expect("the source directory should be readable") {
            let path = entry.expect("a source entry should be readable").path();
            if path.is_dir() {
                pending.push(path);
            } else if path.extension().is_some_and(|e| e == "rs") {
                let text = fs::read_to_string(&path).expect("a source file should be readable");
                let relative = path.strip_prefix(src).expect("the file is under src");
                found.push((module_of(relative), code_only(&text)));
            }
        }
    }
    found.sort();
    found
}

/// The items of one `use` tree, braces expanded: `a::{b, c as d}` is `a::b` and `a::c as d`.
fn expand_use(tree: &str) -> Vec<String> {
    let Some((prefix, rest)) = tree.split_once('{') else {
        return vec![tree.trim().to_owned()];
    };
    let inner = rest.rsplit_once('}').map_or(rest, |(inner, _)| inner);
    let mut items = Vec::new();
    let (mut depth, mut start) = (0, 0);
    for (i, c) in inner.char_indices().chain([(inner.len(), ',')]) {
        match c {
            '{' => depth += 1,
            '}' => depth -= 1,
            ',' if depth == 0 => {
                let item = inner[start..i].trim();
                if !item.is_empty() {
                    items.extend(expand_use(&format!("{}{item}", prefix.trim())));
                }
                start = i + 1;
            }
            _ => {}
        }
    }
    items
}

/// Every `pub use` as `(exported path, target path)`; a glob has `*` as the last segment of both.
fn re_exports(modules: &[(Vec<String>, String)]) -> Vec<(Vec<String>, Vec<String>)> {
    let mut found = Vec::new();
    for (module, code) in modules {
        for (at, keyword) in code.match_indices("pub use ") {
            let tree = &code[at + keyword.len()..];
            let tree = &tree[..tree.find(';').unwrap_or(tree.len())];
            for item in expand_use(tree) {
                let (path, alias) = match item.split_once(" as ") {
                    Some((path, alias)) => (path.trim(), Some(alias.trim())),
                    None => (item.as_str(), None),
                };
                let mut target = module.clone();
                for (i, segment) in path.split("::").map(str::trim).enumerate() {
                    match segment {
                        "crate" if i == 0 => target.clear(),
                        "super" => {
                            target.pop();
                        }
                        "self" => {}
                        _ => target.push(segment.to_owned()),
                    }
                }
                let Some(last) = target.last() else { continue };
                let mut exported = module.clone();
                exported.push(alias.map_or_else(|| last.clone(), str::to_owned));
                found.push((exported, target));
            }
        }
    }
    found
}

/// Every path `definition` can be called by: its own, and each one a `pub use` gives it.
fn aliases(definition: Vec<String>, exports: &[(Vec<String>, Vec<String>)]) -> BTreeSet<String> {
    let mut seen = BTreeSet::from([definition.clone()]);
    let mut pending = vec![definition];
    while let Some(path) = pending.pop() {
        for (exported, target) in exports {
            let (exported, target) = match target.split_last() {
                Some((star, parent)) if star == "*" => (&exported[..exported.len() - 1], parent),
                _ => (exported.as_slice(), target.as_slice()),
            };
            let Some(rest) = path.strip_prefix(target) else {
                continue;
            };
            let other = [exported, rest].concat();
            // The length bound stops a `pub use` cycle from growing paths without end.
            if other.len() <= 16 && seen.insert(other.clone()) {
                pending.push(other);
            }
        }
    }
    seen.into_iter().map(|path| path.join("::")).collect()
}

/// The path of each registration defined in `modules` that no path in `called` reaches.
fn missing(modules: &[(Vec<String>, String)], called: &BTreeSet<String>) -> (usize, Vec<String>) {
    let exports = re_exports(modules);
    let mut count = 0;
    let mut uncalled = Vec::new();
    for (module, code) in modules {
        for name in NAMES {
            let defined = ["pub fn ", "pub async fn "]
                .iter()
                .any(|head| code.contains(&format!("{head}{name}(")));
            if !defined {
                continue;
            }
            count += 1;
            let mut definition = module.clone();
            definition.push(name.to_owned());
            let full = definition.join("::");
            if aliases(definition, &exports).is_disjoint(called) {
                uncalled.push(full);
            }
        }
    }
    (count, uncalled)
}

#[test]
fn main_registers_every_backfill() {
    let src = core_root().join("src");
    let main = fs::read_to_string(src.join("main.rs"))
        .expect("main.rs should be readable")
        .replace("\r\n", "\n");
    // A call from main.rs's own tests registers nothing in the daemon.
    let production = main
        .split("#[cfg(test)]\nmod tests")
        .next()
        .expect("split yields at least one part");

    let (count, uncalled) = missing(&modules(&src), &called_paths(&code_only(production)));

    assert!(
        count > 0,
        "found no `pub fn register_backfill` under {}: this check is reading the wrong place",
        src.display()
    );
    assert!(
        uncalled.is_empty(),
        "core/src/main.rs does not call these backfill registrations: {uncalled:?}\n\
         Call each by its full path (`nucleos_core::<module>::<fn>()`) before \
         `backfill::run_registered`."
    );
}

#[test]
fn a_call_counts_only_for_its_own_module_and_only_when_live() {
    let definition = "pub fn register_backfill() {}".to_owned();
    let path = |parts: &[&str]| parts.iter().map(|p| (*p).to_owned()).collect::<Vec<_>>();
    let modules = vec![
        (
            path(&["a"]),
            "pub use inner::{register_backfill};".to_owned(),
        ),
        (path(&["a", "inner"]), definition.clone()),
        (path(&["b"]), definition.clone()),
        (path(&["c"]), definition),
    ];
    let main = code_only(
        r#"
        nucleos_core::a::register_backfill();
        // nucleos_core::b::register_backfill();
        /* nucleos_core::b::register_backfill(); */
        let quoted = "nucleos_core::c::register_backfill()";
        "#,
    );

    let (count, uncalled) = missing(&modules, &called_paths(&main));

    assert_eq!(count, 3);
    assert_eq!(uncalled, ["b::register_backfill", "c::register_backfill"]);
}
