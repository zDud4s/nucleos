//! `memory.md`, `decisions.md` and `memory-archive.md` are generated from the entries store, so a
//! skill must never tell an agent to edit them. The only writers are the `memory_append` and
//! `decision_append` tools; a correction is an append whose `supersedes` names the old entry.
//! Reading and grep-slicing lines stay legal.

use std::fs;
use std::path::{Path, PathBuf};

const EDIT_VERBS: [&str; 4] = ["append", "edit", "write", "rewrite"];
const GENERATED: [&str; 2] = ["memory.md", "decisions.md"];
const TOOLS: [&str; 2] = ["memory_append", "decision_append"];

fn collect(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            collect(&path, out);
        } else {
            out.push(path);
        }
    }
}

/// Every file under the two trees of the bundle that agents read.
fn bundle_files() -> Vec<PathBuf> {
    // Compiled into the `nucleos-daemon` binary's unit tests (see `src/main.rs`): its package is
    // `core/crates/nucleos-daemon`, two levels below `core/`.
    let root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("..")
        .join("assets")
        .join("nucleos-dev");
    let mut files = Vec::new();
    collect(&root.join(".claude"), &mut files);
    collect(&root.join(".nucleos").join("workflow"), &mut files);
    assert!(!files.is_empty(), "the bundle trees must exist");
    files
}

#[test]
fn skills_never_tell_an_agent_to_edit_the_generated_files() {
    let mut offenders = Vec::new();
    let mut superseded_tool = Vec::new();
    for file in bundle_files() {
        let Ok(text) = fs::read_to_string(&file) else {
            continue;
        };
        if text.contains("context_supersede") {
            superseded_tool.push(file.display().to_string());
        }
        for (n, line) in text.lines().enumerate() {
            let lower = line.to_lowercase();
            let names_file = GENERATED.iter().any(|g| lower.contains(g));
            let edits = EDIT_VERBS.iter().any(|v| lower.contains(v));
            let names_tool = TOOLS.iter().any(|t| lower.contains(t));
            if names_file && edits && !names_tool {
                offenders.push(format!("{}:{}: {}", file.display(), n + 1, line.trim()));
            }
        }
    }
    assert!(
        offenders.is_empty(),
        "lines pair an edit verb with a generated file and name no append tool:\n{}",
        offenders.join("\n")
    );
    assert!(
        superseded_tool.is_empty(),
        "there is no `context_supersede` tool; supersession is the `supersedes` field: {superseded_tool:?}"
    );
}
