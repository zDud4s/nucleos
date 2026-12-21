//! The project's `tree:` settings a tree open reads: the integration branch and the links.

use std::path::Path;

use serde_yaml::Value;

use super::git;
use crate::agents::prefix::state_dir_for;

/// The integration branch and the links, each key resolved on its own: `tree:` of
/// `<state_dir>/project.yaml` first, then `tree:` of the repository's
/// `.nucleos/workflow/speed.yaml`. The integration branch defaults to the branch the main checkout
/// is on, then to `master`. A missing or unreadable file counts as not setting the key.
pub(crate) async fn project_tree_config(root: &str) -> (String, Vec<String>) {
    let project =
        state_dir_for(Path::new(root)).and_then(|dir| tree_block(&dir.join("project.yaml")));
    let speed = tree_block(&Path::new(root).join(".nucleos/workflow/speed.yaml"));
    let key = |name: &str| {
        [&project, &speed]
            .into_iter()
            .flatten()
            .find_map(|tree| tree.get(name).filter(|value| !value.is_null()))
    };
    let links = key("links")
        .and_then(Value::as_sequence)
        .map(|links| {
            links
                .iter()
                .filter_map(|link| link.as_str().map(str::to_owned))
                .collect()
        })
        .unwrap_or_default();
    let base = match key("base_branch").and_then(Value::as_str) {
        Some(base) => base.to_owned(),
        None => git(root, &["symbolic-ref", "--short", "HEAD"])
            .await
            .ok()
            .filter(|branch| !branch.is_empty())
            .unwrap_or_else(|| "master".to_owned()),
    };
    (base, links)
}

/// Whether a branch is brought up to the last green integration branch before its gate starts:
/// `fresh_before_gate` in the same `tree:` blocks as `base_branch` (`project.yaml` first, then
/// `speed.yaml`). Off unless a file says `true`.
pub(crate) async fn project_fresh_before_gate(root: &str) -> bool {
    let project =
        state_dir_for(Path::new(root)).and_then(|dir| tree_block(&dir.join("project.yaml")));
    let speed = tree_block(&Path::new(root).join(".nucleos/workflow/speed.yaml"));
    [&project, &speed]
        .into_iter()
        .flatten()
        .find_map(|tree| {
            tree.get("fresh_before_gate")
                .filter(|value| !value.is_null())
        })
        .and_then(Value::as_bool)
        .unwrap_or(false)
}

/// The `tree:` block of the YAML file at `path`.
fn tree_block(path: &Path) -> Option<Value> {
    let text = std::fs::read_to_string(path).ok()?;
    serde_yaml::from_str::<Value>(&text)
        .ok()?
        .get("tree")
        .cloned()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A root with a state dir; each `tree` body is written when given.
    fn project(project_yaml: Option<&str>, speed_yaml: Option<&str>) -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        let state = dir.path().join("state");
        let workflow = dir.path().join(".nucleos/workflow");
        std::fs::create_dir_all(&state).unwrap();
        std::fs::create_dir_all(&workflow).unwrap();
        let pointer = serde_json::json!({ "state_dir": state.to_string_lossy() });
        std::fs::write(workflow.join("project.json"), pointer.to_string()).unwrap();
        if let Some(text) = project_yaml {
            std::fs::write(state.join("project.yaml"), text).unwrap();
        }
        if let Some(text) = speed_yaml {
            std::fs::write(workflow.join("speed.yaml"), text).unwrap();
        }
        dir
    }

    async fn read(dir: &tempfile::TempDir) -> (String, Vec<String>) {
        project_tree_config(&dir.path().to_string_lossy()).await
    }

    #[tokio::test]
    async fn fresh_before_gate_is_off_unless_a_file_turns_it_on() {
        let root = |dir: &tempfile::TempDir| dir.path().to_string_lossy().into_owned();
        let off = project(None, Some("tree:\n  base_branch: dev\n"));
        assert!(!project_fresh_before_gate(&root(&off)).await);
        let speed = project(None, Some("tree:\n  fresh_before_gate: true\n"));
        assert!(project_fresh_before_gate(&root(&speed)).await);
        let overridden = project(
            Some("tree:\n  fresh_before_gate: false\n"),
            Some("tree:\n  fresh_before_gate: true\n"),
        );
        assert!(!project_fresh_before_gate(&root(&overridden)).await);
    }

    #[tokio::test]
    async fn links_and_base_branch_come_from_the_state_dirs_project_yaml() {
        let dir = project(
            Some("tree:\n  links: [shell/node_modules]\n  base_branch: trunk\n"),
            Some("tree:\n  links: [other]\n  base_branch: old\n"),
        );
        assert_eq!(
            read(&dir).await,
            ("trunk".to_owned(), vec!["shell/node_modules".to_owned()])
        );
    }

    #[tokio::test]
    async fn a_key_project_yaml_does_not_set_falls_back_to_speed_yaml() {
        let speed = "tree:\n  links: [deps]\n  base_branch: dev\n";
        let expected = ("dev".to_owned(), vec!["deps".to_owned()]);
        for project_yaml in [None, Some("tree:\n  floor_gb: 1\n"), Some(": not yaml : [")] {
            let dir = project(project_yaml, Some(speed));
            assert_eq!(read(&dir).await, expected, "{project_yaml:?}");
        }
        let dir = project(Some("tree:\n  base_branch: trunk\n"), Some(speed));
        assert_eq!(
            read(&dir).await,
            ("trunk".to_owned(), vec!["deps".to_owned()])
        );
    }
}
