//! `memory.md`, `decisions.md` and `memory-archive.md` under the state dir are generated from the
//! project's context entries, so no run edits them: a hand edit would only be imported back as a
//! second, unreviewed writer. The way in is `memory_append` / `decision_append`.

use super::*;
use crate::governance::classifier::{WRITE_TOOLS, is_absolute_path};

const GENERATED_FILES: [&str; 3] = ["memory.md", "decisions.md", "memory-archive.md"];

/// What the denial says; the Python hook (`ask_daemon.py`) carries the same sentence.
pub(super) const REFUSAL: &str = "memory.md, decisions.md and memory-archive.md are generated from \
the project's context entries and take no direct edits. Add a fact with the `memory_append` tool \
and a decision with the `decision_append` tool; a correction is an append with `supersedes` (find \
the ids with `context_list`).";

/// A path spelled lexically: `\` read as `/`, `.` and empty parts dropped, `..` applied, and case
/// folded on Windows only (a Unix filesystem tells `A` from `a`).
fn lexical_key(path: &str) -> String {
    let unified = path.replace('\\', "/");
    let mut parts: Vec<&str> = Vec::new();
    for part in unified.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            other => parts.push(other),
        }
    }
    let joined = format!(
        "{}{}",
        if unified.starts_with('/') { "/" } else { "" },
        parts.join("/")
    );
    if cfg!(windows) {
        joined.to_lowercase()
    } else {
        joined
    }
}

/// True when `path` is one of the three generated files directly under `state_dir`.
pub fn is_generated_context_file(state_dir: &Path, path: &Path) -> bool {
    let key = lexical_key(&path.to_string_lossy());
    let Some((parent, name)) = key.rsplit_once('/') else {
        return false;
    };
    GENERATED_FILES.iter().any(|file| {
        name == if cfg!(windows) {
            file.to_lowercase()
        } else {
            (*file).to_owned()
        }
    }) && parent == lexical_key(&state_dir.to_string_lossy())
}

/// Refuses a Write/Edit of a generated file. `None` for any other tool, for a run not in flight
/// (no `cwd`) and for a project with no state dir: fail-open, like the other path rules.
pub(super) fn write_decision(
    payload: &PreToolUsePayload,
    cwd: Option<&Path>,
) -> Option<Json<Decision>> {
    let tool = payload.tool_name.as_str();
    if !WRITE_TOOLS.contains(&tool) && tool != "MultiEdit" {
        return None;
    }
    let cwd = cwd?;
    let state_dir = crate::agents::prefix::state_dir_for(
        &crate::agents::prefix::project_root_from(cwd).unwrap_or_else(|| cwd.to_path_buf()),
    )?;
    let cwd_text = cwd.to_string_lossy().replace('\\', "/");
    let hit = ["file_path", "notebook_path"]
        .iter()
        .filter_map(|key| payload.tool_input.get(*key).and_then(Value::as_str))
        .any(|path| {
            let path = path.replace('\\', "/");
            let full = if is_absolute_path(&path) {
                path
            } else {
                format!("{}/{path}", cwd_text.trim_end_matches('/'))
            };
            is_generated_context_file(&state_dir, Path::new(&full))
        });
    hit.then(|| {
        Json(Decision {
            decision: "deny".to_owned(),
            reason: REFUSAL.to_owned(),
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_three_files_directly_under_the_state_dir_are_generated() {
        let dir = Path::new("/home/u/.nucleos/projects/p");
        for name in ["memory.md", "decisions.md", "memory-archive.md"] {
            assert!(is_generated_context_file(dir, &dir.join(name)), "{name}");
        }
        assert!(is_generated_context_file(
            dir,
            Path::new("/home/u/.nucleos/projects/p/notes/../memory.md")
        ));
        assert!(!is_generated_context_file(
            dir,
            &dir.join("notes/memory.md")
        ));
        assert!(!is_generated_context_file(dir, &dir.join("plans.md")));
        assert!(!is_generated_context_file(
            dir,
            Path::new("/elsewhere/memory.md")
        ));
    }

    #[test]
    fn backslash_spellings_name_the_same_file() {
        let dir = Path::new(r"C:\Users\u\.nucleos\projects\p");
        assert!(is_generated_context_file(
            dir,
            Path::new(r"C:\Users\u\.nucleos\projects\p\decisions.md")
        ));
    }
}
