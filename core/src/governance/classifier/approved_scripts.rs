//! The three repo scripts on the safe list, for every mode: `scripts/check_invariants.py` (reads),
//! `scripts/fix_module_map.py` (rewrites `core/MODULE_MAP.md`) and `scripts/new-migration.py`
//! (writes one new file under `core/migrations`), bare or through the worktree's own
//! `scripts/heavy.py`, with plain arguments; `new-migration.py` takes exactly one, a migration name.
//! Only the worktree's own copy counts, and only while it matches the main checkout's
//! (`leaf_self_check_scripts_intact`).

use super::*;

const CHECKER: &str = "check_invariants.py";
const FIXER: &str = "fix_module_map.py";
const MIGRATION: &str = "new-migration.py";

/// PURE: a program word that names the interpreter found on `PATH`, never a file by its path.
pub(super) fn is_path_python(program: &str) -> bool {
    matches!(
        program,
        "python" | "python3" | "py" | "python.exe" | "py.exe"
    )
}

/// PURE: an argument no shell reads as anything but itself.
pub(super) fn is_plain_argument(argument: &str) -> bool {
    argument.chars().all(|c| {
        c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '=' | '.' | '/' | '\\' | ':' | ',')
    })
}

/// PURE: the migration creator's own name rule, `^[a-z][a-z0-9]*(_[a-z0-9]+)*$`.
fn is_migration_name(argument: &str) -> bool {
    argument.starts_with(|c: char| c.is_ascii_lowercase())
        && argument.split('_').all(|part| {
            !part.is_empty()
                && part
                    .chars()
                    .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit())
        })
}

/// The verdict on one of the three scripts run directly; `None` for anything else.
pub(super) fn direct_run(segment: &str, cwd: Option<&Path>) -> Option<Segment> {
    let cwd = cwd?;
    let words = shell_words(segment);
    // `-I` (isolated mode) only stops the interpreter reading `PYTHON*` variables, the user site
    // and the script directory from `sys.path`: it narrows what runs, so it is the one accepted
    // interpreter option.
    let words: Vec<String> = match words.as_slice() {
        [program, flag, rest @ ..] if flag == "-I" => std::iter::once(program.clone())
            .chain(rest.iter().cloned())
            .collect(),
        _ => words,
    };
    let [program, script, arguments @ ..] = words.as_slice() else {
        return None;
    };
    if !is_path_python(program) || !arguments.iter().all(|a| is_plain_argument(a)) {
        return None;
    }
    let name = [CHECKER, FIXER, MIGRATION]
        .into_iter()
        .find(|name| node_allows::is_own_script(script, cwd, name))?;
    if name == MIGRATION && !matches!(arguments, [only] if is_migration_name(only)) {
        return None;
    }
    // The comparison picks the scripts by the names the line spells, so a spelling that hides the
    // name is not trusted.
    if !segment.contains(name) || !leaf_self_check_scripts_intact(cwd, segment) {
        return None;
    }
    Some(if name == CHECKER {
        Segment::ReadLocal
    } else {
        Segment::Confined
    })
}

/// `direct_run`, bare or through the worktree's own broker. The broker is unwrapped here for these
/// three scripts only; what else a tree node may wrap is `node_allows`'s to say.
pub(super) fn approved_run(segment: &str, cwd: Option<&Path>) -> Option<Segment> {
    if let Some(verdict) = direct_run(segment, cwd) {
        return Some(verdict);
    }
    let (program, _) = split_first_token(segment)?;
    // A variable among the broker's options could expand to more words.
    if !is_path_python(&program) || segment.contains('$') {
        return None;
    }
    direct_run(&node_allows::own_heavy_inner(segment, cwd)?, cwd)
}

/// PURE: whether a python line names one of the three scripts after a `cd` went somewhere else. The
/// path was judged against the run's own directory, so the shell may open a different file.
pub(super) fn names_one_after_a_move(segment: &str) -> bool {
    split_first_token(segment).is_some_and(|(program, _)| is_path_python(&program))
        && [CHECKER, FIXER, MIGRATION]
            .iter()
            .any(|name| segment.contains(name))
}

/// PURE: whether a directory change leaves the shell somewhere other than `cwd`.
pub(super) fn moves_away(segment: &str, cwd: Option<&Path>) -> bool {
    let Some(cwd) = cwd else {
        return true;
    };
    let folded = |path: &str| fold_for_containment(&normalize_path(path, Some(cwd)));
    match shell_words(segment).as_slice() {
        [_, target] => {
            folded(target).trim_end_matches('/')
                != folded(&cwd.to_string_lossy()).trim_end_matches('/')
        }
        _ => true,
    }
}

#[cfg(test)]
mod tests;
