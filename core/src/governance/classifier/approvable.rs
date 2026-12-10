//! Which paths an owner-approved ticket may open (#483): files under a `.claude/skills/`,
//! `.claude/agents/` or `.claude/hooks/` directory, `nucleos.tests.yaml` and
//! `core/hooks/ask_daemon.py`, and nothing else.

use super::write_guards::{
    names_machine_settings, targets_file_that_runs_on_next_command, writes_outside_cwd,
};
use super::*;

const APPROVABLE_DIRS: [&str; 3] = [".claude/skills/", ".claude/agents/", ".claude/hooks/"];

const TEST_MAP: &str = "nucleos.tests.yaml";

/// The source of the hook; its `.claude/hooks/` copy must stay byte-equal to it.
const HOOK_SOURCE: &str = "core/hooks/ask_daemon.py";

/// Where state and never-committed material (memory, decisions, plans, specs) live.
const NEVER_APPROVABLE_SEGMENTS: [&str; 2] = [".nucleos", ".ai"];

/// PURE: `relative` (worktree-root relative) in the classifier's normal form, when it is a path the
/// owner may approve; `None` for anything else, including absolute and climbing paths.
pub fn approvable_relative_path(relative: &str) -> Option<String> {
    if is_absolute_path(&relative.replace('\\', "/")) {
        return None;
    }
    let normalized = normalize_path(relative, None);
    if normalized.contains(':')
        || normalized.split('/').any(|part| {
            part == ".." || NEVER_APPROVABLE_SEGMENTS.contains(&fold_for_match(part).as_str())
        })
    {
        return None;
    }
    let folded = fold_for_match(&normalized);
    let under = |dir: &str| folded.starts_with(dir) || folded.contains(&format!("/{dir}"));
    let guarded_otherwise = SELF_GOVERNING_DIRS
        .iter()
        .any(|dir| !APPROVABLE_DIRS.contains(dir) && under(dir))
        || SELF_GOVERNING_FILES
            .iter()
            .any(|file| *file != TEST_MAP && path_has_suffix(&folded, file));
    let listed = APPROVABLE_DIRS.iter().any(|dir| under(dir))
        || path_has_suffix(&folded, TEST_MAP)
        || folded == HOOK_SOURCE;
    if !listed
        || guarded_otherwise
        || names_machine_settings(&normalized)
        || targets_file_that_runs_on_next_command(
            &serde_json::json!({ "file_path": normalized }),
            None,
        )
    {
        return None;
    }
    Some(normalized)
}

/// The approvable worktree-relative path a file tool writing `file_path` from `cwd` lands on. It
/// must stay inside `cwd`, through links too.
pub fn approvable_target(file_path: &str, cwd: &Path) -> Option<String> {
    let input = serde_json::json!({ "file_path": file_path });
    if names_machine_settings(file_path) || writes_outside_cwd(&input, Some(cwd)) {
        return None;
    }
    let target = normalize_path(file_path, Some(cwd));
    let root = normalize_path(&cwd.to_string_lossy(), None);
    let prefix = format!("{}/", fold_for_containment(&root));
    if !fold_for_containment(&target).starts_with(&prefix) {
        return None;
    }
    approvable_relative_path(target.get(prefix.len()..)?)
}

/// PURE: whether an approved path and a target are the same file on this filesystem.
pub fn same_approved_path(approved: &str, target: &str) -> bool {
    fold_for_containment(approved) == fold_for_containment(target)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_listed_files_are_approvable() {
        for path in [
            ".claude/hooks/ask_daemon.py",
            "core/hooks/ask_daemon.py",
            "nucleos.tests.yaml",
            ".claude/skills/x/SKILL.md",
            ".claude\\agents\\wf-leaf.md",
            "core/assets/nucleos-dev/.claude/skills/x/SKILL.md",
        ] {
            assert!(approvable_relative_path(path).is_some(), "{path}");
        }
        for path in [
            ".claude/settings.json",
            ".claude/settings.local.json",
            ".claude/commands/x.md",
            ".nucleos/workflows/x.md",
            ".nucleos/projects/p/memory.md",
            ".nucleos/projects/p/decisions.md",
            ".nucleos/projects/p/plans/x.md",
            ".ai/specs/x.md",
            "memory.md",
            "decisions.md",
            "plans/x.md",
            "docs/specs/x.md",
            "core/hooks/stop_timer.py",
            ".claude/hooks/conftest.py",
            ".claude/skills/../settings.json",
            "../.claude/skills/x/SKILL.md",
            ".claude/skills/x/.claude/commands/a.md",
            ".claude/skills/x/package.json",
            ".agents/skills/x/SKILL.md",
            "C:/work/repo/.claude/skills/x",
            "/etc/.claude/skills/x",
            ".claude/skills",
            "src/main.rs",
        ] {
            assert_eq!(approvable_relative_path(path), None, "{path}");
        }
    }

    #[test]
    fn a_target_is_read_the_way_the_classifier_reads_it() {
        let cwd = Path::new("C:/work/repo");
        let expected = ".claude/skills/x/SKILL.md";
        for spelling in [
            "C:\\work\\repo\\.claude\\skills\\x\\SKILL.md",
            ".claude/skills/y/../x/SKILL.md",
            ".claude/skills./x/SKILL.md::$DATA",
        ] {
            assert_eq!(
                approvable_target(spelling, cwd).as_deref(),
                Some(expected),
                "{spelling}"
            );
        }
        assert_eq!(
            approvable_target("C:/work/other/.claude/skills/x/SKILL.md", cwd),
            None
        );
    }
}
