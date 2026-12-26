//! The self-check a tree leaf may run before closing: the invariant checker and the module map
//! fixer, bare or wrapped by `python scripts/heavy.py`, and, wrapped with the leaf's `--agent`,
//! the formatter and (only with the setting on) a crate check (`cargo check -p <crate> --tests` or
//! `cargo clippy -p <crate> --tests`). PURE form checks plus one comparison of the scripts with
//! the main checkout's copies.

use std::io::Read;
use std::path::Path;
use std::time::{Duration, Instant};

use super::approved_scripts::{is_path_python, is_plain_argument};
use super::shell_shape::program_name;
use super::write_guards::{heavy_wrapper_arguments, main_checkout_of, split_first_token};

/// PURE: whether `command` is exactly one of the self-check forms:
/// `python scripts/check_invariants.py [args]` or `python scripts/fix_module_map.py [args]`, bare
/// or wrapped by `python scripts/heavy.py`; or, wrapped with `--agent leaf-<id>`,
/// `cargo fmt -p <crate>` and (only with `self_check`) `cargo check -p <crate> --tests` or
/// `cargo clippy -p <crate> --tests`. Any metacharacter, quote or other shape is `false`. Script
/// trust is `leaf_self_check_scripts_intact`'s job.
pub fn leaf_self_check_form(command: &str, self_check: bool) -> bool {
    // Harmless dressing (`timeout N`, `2>&1`, `| tail -N`, `; echo rc=$?`) is parsed as whole
    // pieces, so the core below still sees no metacharacter.
    let mut pieces = command.split(';');
    let main = pieces.next().unwrap_or("");
    let dressing_ok = pieces.all(|piece| {
        let words: Vec<&str> = piece.split_whitespace().collect();
        matches!(
            words.as_slice(),
            ["echo", "rc=$?"] | ["git", "status"] | ["git", "status", "--short" | "-s"]
        )
    });
    if !dressing_ok {
        return false;
    }
    let is_count = |w: &str| !w.is_empty() && w.chars().all(|c| c.is_ascii_digit());
    let mut stages = main.split('|');
    let core = stages.next().unwrap_or("");
    let cut_ok = match (stages.next(), stages.next()) {
        (None, _) => true,
        (Some(cut), None) => {
            let words: Vec<&str> = cut.split_whitespace().collect();
            match words.as_slice() {
                ["tail" | "head", n] => n.strip_prefix('-').is_some_and(is_count),
                ["tail" | "head", "-n", n] => is_count(n),
                _ => false,
            }
        }
        _ => false,
    };
    if !cut_ok {
        return false;
    }
    let mut core_words: Vec<&str> = core.split_whitespace().collect();
    if core_words.last() == Some(&"2>&1") {
        core_words.pop();
    }
    if core_words.first() == Some(&"timeout") && core_words.get(1).is_some_and(|n| is_count(n)) {
        core_words.drain(..2);
    }
    leaf_self_check_core(&core_words.join(" "), self_check)
}

/// PURE: the form with no dressing around it. See `leaf_self_check_form`.
fn leaf_self_check_core(command: &str, self_check: bool) -> bool {
    const FORBIDDEN: &[char] = &[
        ';', '|', '&', '<', '>', '$', '`', '\n', '\r', '(', ')', '{', '}', '*', '?', '~', '!', '#',
        '\'', '"',
    ];
    if command.contains(FORBIDDEN) {
        return false;
    }
    let script_is = |token: &str, name: &str| {
        let token = token.replace('\\', "/");
        token.strip_prefix("./").unwrap_or(&token) == name
    };
    let is_python = |token: &str| {
        let program = program_name(token).to_ascii_lowercase();
        program.starts_with("python") || program == "py"
    };
    // The two safe-listed repo scripts, which need no broker and so no leaf `--agent`.
    // A single `-I` right after the interpreter is accepted, as `approved_scripts::direct_run`
    // does: isolated mode only narrows what the interpreter loads.
    let approved = |words: &[&str]| {
        let words: Vec<&str> = match words {
            [py, "-I", rest @ ..] => std::iter::once(*py).chain(rest.iter().copied()).collect(),
            _ => words.to_vec(),
        };
        matches!(words.as_slice(), [py, script, arguments @ ..]
            if is_path_python(py)
                && (script_is(script, "scripts/check_invariants.py")
                    || script_is(script, "scripts/fix_module_map.py"))
                && arguments.iter().all(|a| is_plain_argument(a)))
    };
    if approved(&command.split_whitespace().collect::<Vec<_>>()) {
        return true;
    }
    let Some((program, rest)) = split_first_token(command) else {
        return false;
    };
    let Some((script, rest)) = split_first_token(rest) else {
        return false;
    };
    if !is_python(&program) || !script_is(&script, "scripts/heavy.py") {
        return false;
    }
    let Some(wrapped) = heavy_wrapper_arguments(rest) else {
        return false;
    };
    let words: Vec<&str> = wrapped.split_whitespace().collect();
    let crate_name_ok = |name: &str| {
        !name.starts_with('-')
            && !name.is_empty()
            && name
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
    };
    if approved(&words) {
        return true;
    }
    if leaf_agent_option(rest).is_none() {
        return false;
    }
    match words.as_slice() {
        ["cargo", "fmt", "-p", name] => crate_name_ok(name),
        ["cargo", "check" | "clippy", "-p", name, "--tests"] => self_check && crate_name_ok(name),
        _ => false,
    }
}

/// PURE: the `<id>` of the single `--agent leaf-<id>` (or `--agent=leaf-<id>`) among the broker
/// options before the wrapped argv; `None` when `--agent` is missing, repeated, or not `leaf-`
/// followed by a non-empty id of ASCII alphanumerics, `-` or `_`. Option shapes beyond that are
/// `heavy_wrapper_arguments`'s to judge.
fn leaf_agent_option(mut rest: &str) -> Option<String> {
    let mut agent = None;
    let mut seen = 0;
    while let Some((token, after)) = split_first_token(rest) {
        if token == "--" {
            break;
        }
        let split = token
            .starts_with("--")
            .then(|| token.split_once('='))
            .flatten();
        let (name, value, after) = if let Some((name, value)) = split {
            (name.to_owned(), value.to_owned(), after)
        } else if matches!(
            token.as_str(),
            "--prio" | "--agent" | "--kind" | "--wait-max"
        ) {
            let (value, after_value) = split_first_token(after)?;
            (token.clone(), value, after_value)
        } else {
            // The first non-option token starts the wrapped argv.
            break;
        };
        if name == "--agent" {
            seen += 1;
            agent = Some(value);
        }
        rest = after;
    }
    let id = agent
        .filter(|_| seen == 1)?
        .strip_prefix("leaf-")?
        .to_owned();
    let id_ok = !id.is_empty()
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_');
    id_ok.then_some(id)
}

/// One deadline for all the git calls of one `leaf_self_check_scripts_intact` call.
const GIT_DEADLINE: Duration = Duration::from_secs(8);

/// Whether the scripts a self-check would run are byte-identical to the main checkout's, or else
/// the copy the tree inherited from the trunk (see `inherited_from_trunk`); the worktree's copy
/// could have been rewritten by the run: the broker, every `heavy_*` module it
/// imports, directly or through another, and the checker, route index gate, module map fixer and
/// migration creator when `command` names them (the fixer loads the checker, so naming it compares
/// both). A `heavy_*.py` nothing imports is not run, so it is not compared: the main checkout may
/// sit on a branch that changed one. Any failure to resolve or read is `false`.
pub fn leaf_self_check_scripts_intact(cwd: &Path, command: &str) -> bool {
    let Some(main) = main_checkout_of(cwd) else {
        return false;
    };
    let Some(tree) = cwd.ancestors().find(|a| a.join(".git").exists()) else {
        return false;
    };
    let deadline = Instant::now() + GIT_DEADLINE;
    let (main_scripts, tree_scripts) = (Path::new(&main).join("scripts"), tree.join("scripts"));
    let mut names = vec!["heavy.py".to_owned()];
    let fixes_map = command.contains("fix_module_map");
    if fixes_map {
        names.push("fix_module_map.py".to_owned());
    }
    if fixes_map || command.contains("check_invariants") {
        names.push("check_invariants.py".to_owned());
    }
    if command.contains("route_index_gate") {
        names.push("route_index_gate.py".to_owned());
    }
    if command.contains("new-migration") {
        names.push("new-migration.py".to_owned());
    }
    // The list grows while it is walked, so an imported module's own imports are compared too.
    let mut next = 0;
    while let Some(name) = names.get(next) {
        let Ok(b) = std::fs::read(tree_scripts.join(name)) else {
            return untrusted(name);
        };
        let same = std::fs::read(main_scripts.join(name)).is_ok_and(|a| a == b);
        if !same && !inherited_from_trunk(tree, Path::new(&main), name, &b, deadline) {
            return untrusted(name);
        }
        for import in heavy_imports(&String::from_utf8_lossy(&b)) {
            let Some(files) = imported_files(&tree_scripts, &import) else {
                return untrusted(&import.module);
            };
            for file in files {
                if !names.contains(&file) {
                    names.push(file);
                }
            }
        }
        next += 1;
    }
    true
}

/// Says which script failed the comparison, so a refused self-check can be explained.
fn untrusted(name: &str) -> bool {
    tracing::info!(script = name, "leaf self-check: script not trusted");
    false
}

/// Whether the tree's copy of `scripts/<name>` (`tree_bytes`) is the one it inherited from the
/// trunk: unmodified in its working tree relative to its own HEAD, and equal to the blob at the
/// merge-base of the tree's HEAD and the main checkout's HEAD. That admits a tree cut before the
/// trunk changed the script, and refuses a script the leaf edited or committed a change to. Any git
/// failure is `false`.
fn inherited_from_trunk(
    tree: &Path,
    main: &Path,
    name: &str,
    tree_bytes: &[u8],
    deadline: Instant,
) -> bool {
    let path = format!("scripts/{name}");
    let Some(clean) = git_stdout(tree, deadline, &["status", "--porcelain", "--", &path]) else {
        return false;
    };
    if !clean.stdout.is_empty() {
        return false;
    }
    let (Some(tree_head), Some(main_head)) = (
        git_stdout(tree, deadline, &["rev-parse", "HEAD"]),
        git_stdout(main, deadline, &["rev-parse", "HEAD"]),
    ) else {
        return false;
    };
    let (tree_head, main_head) = (text_of(&tree_head), text_of(&main_head));
    if tree_head.is_empty() || main_head.is_empty() {
        return false;
    }
    let Some(base) = git_stdout(tree, deadline, &["merge-base", &tree_head, &main_head]) else {
        return false;
    };
    let base = text_of(&base);
    if base.is_empty() {
        return false;
    }
    git_stdout(tree, deadline, &["show", &format!("{base}:{path}")])
        .is_some_and(|blob| blob.stdout == tree_bytes)
}

/// The captured stdout of a successful git run.
struct GitOut {
    stdout: Vec<u8>,
}

fn text_of(out: &GitOut) -> String {
    String::from_utf8_lossy(&out.stdout).trim().to_owned()
}

/// Runs `git -C <dir> <args>` synchronously with the repository-redirecting environment cleared;
/// `None` when it cannot start, exits non-zero or outlives `deadline`.
fn git_stdout(dir: &Path, deadline: Instant, args: &[&str]) -> Option<GitOut> {
    let mut command = std::process::Command::new("git");
    command
        .arg("-C")
        .arg(dir)
        .args(args)
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE");
    run_until(command, deadline).map(|stdout| GitOut { stdout })
}

/// Runs `command` (stdin null, stderr discarded) and returns its stdout if it exits successfully
/// before `deadline`. Stdout is drained on a helper thread so a large output cannot look like a
/// hang. On expiry the child is killed and reaped; the helper is never joined, so a grandchild
/// holding the pipe open cannot block past the deadline.
fn run_until(mut command: std::process::Command, deadline: Instant) -> Option<Vec<u8>> {
    use std::process::Stdio;
    let mut child = command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let mut pipe = child.stdout.take()?;
    let (sender, receiver) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut bytes = Vec::new();
        let _ = pipe.read_to_end(&mut bytes);
        let _ = sender.send(bytes);
    });
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(10));
            }
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
        }
    };
    let left = deadline.saturating_duration_since(Instant::now());
    let bytes = receiver.recv_timeout(left).ok()?;
    status.success().then_some(bytes)
}

/// One import of a `heavy_*` module or package, with the names that may be submodules of it.
struct HeavyImport {
    module: String,
    names: Vec<String>,
}

/// PURE: the `heavy_*` imports of a Python source, wherever the statement sits (the broker imports
/// them inside functions).
fn heavy_imports(source: &str) -> Vec<HeavyImport> {
    let dotted = |text: &str| -> String {
        text.trim_start()
            .chars()
            .take_while(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.'))
            .collect()
    };
    // `a.b` is submodule `b` of `a`; without a dot, `listed` are the candidates.
    let import = |path: String, listed: &str| {
        let (module, names) = match path.split_once('.') {
            Some((head, sub)) => (head.to_owned(), vec![sub.replace('.', "/")]),
            None => {
                let list = listed.trim_start().trim_start_matches('(');
                let names = list.split(',').map(dotted).filter(|n| !n.is_empty());
                (path, names.collect())
            }
        };
        module
            .starts_with("heavy_")
            .then_some(HeavyImport { module, names })
    };
    let mut imports = Vec::new();
    for line in source.lines() {
        let code = line.split('#').next().unwrap_or("");
        for statement in code.split([';', ':']).map(str::trim) {
            if let Some(rest) = statement.strip_prefix("from ") {
                let (path, listed) = rest.split_once(" import ").unwrap_or((rest, ""));
                imports.extend(import(dotted(path), listed));
            } else if let Some(rest) = statement.strip_prefix("import ") {
                imports.extend(rest.split(',').filter_map(|item| import(dotted(item), "")));
            }
        }
    }
    imports
}

/// The files under `scripts` that the import runs: the module or the package `__init__`, and each
/// name that is a submodule of it. A directory without an `__init__` (`heavy_tests`) is a namespace
/// package, resolved by its submodules alone. All of them are returned when several exist, so a file
/// added to shadow another is compared too. `None` when the import resolves to nothing.
fn imported_files(scripts: &Path, import: &HeavyImport) -> Option<Vec<String>> {
    let held = |base: &str| -> Vec<String> {
        [format!("{base}.py"), format!("{base}/__init__.py")]
            .into_iter()
            .filter(|file| scripts.join(file).is_file())
            .collect()
    };
    let mut files = held(&import.module);
    let is_module = !files.is_empty();
    let mut all_submodules = !import.names.is_empty();
    for name in &import.names {
        let found = held(&format!("{}/{name}", import.module));
        all_submodules &= !found.is_empty();
        files.extend(found);
    }
    (is_module || all_submodules).then_some(files)
}

#[cfg(test)]
mod tests;
