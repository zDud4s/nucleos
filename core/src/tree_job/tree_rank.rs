//! `<heavy state dir>/tree_rank.json`: the active trees, for the heavy-command broker
//! (`scripts/heavy.py`), which only reads it. Rewritten on each driver tick, best effort:
//! `{"written_ms": <unix ms>, "trees": {"<tree job id>": {"open_branches": <n>, "active_since_ms": <ms>}}}`.

use std::path::{Path, PathBuf};

use serde_json::{Map, Value, json};

use super::store::TreeJob;

const FILE_NAME: &str = "tree_rank.json";

/// PURE: the instant of an RFC 3339 text in unix milliseconds.
fn millis(text: &str) -> Option<i64> {
    chrono::DateTime::parse_from_rfc3339(text)
        .ok()
        .map(|at| at.timestamp_millis())
}

/// PURE: the file's content for `jobs`. A tree opened before `active_since` was recorded counts
/// from its launch.
fn content(jobs: &[TreeJob], written_ms: i64) -> Value {
    let trees: Map<String, Value> = jobs
        .iter()
        .filter(|job| super::active_limit::is_active(job))
        .map(|job| {
            let open = job
                .manifest
                .branches
                .values()
                .filter(|branch| !matches!(branch.state.as_str(), "merged" | "dropped"))
                .count();
            let since = job
                .manifest
                .extra
                .get(super::active_limit::ACTIVE_SINCE_KEY)
                .and_then(Value::as_str)
                .and_then(millis)
                .or_else(|| millis(&job.created_at))
                .unwrap_or(written_ms);
            let entry = json!({ "open_branches": open, "active_since_ms": since });
            (job.id.clone(), entry)
        })
        .collect();
    json!({ "written_ms": written_ms, "trees": trees })
}

/// Replaces the file in `dir` atomically: a temp file of this process, then a rename. A missing
/// `dir` is left alone: the broker creates it on first use, and before that nothing reads the file.
fn write(dir: &Path, jobs: &[TreeJob], written_ms: i64) -> std::io::Result<()> {
    if !dir.is_dir() {
        return Ok(());
    }
    let temp = dir.join(format!("{FILE_NAME}.{}.tmp", std::process::id()));
    std::fs::write(&temp, content(jobs, written_ms).to_string())?;
    std::fs::rename(&temp, dir.join(FILE_NAME)).inspect_err(|_| {
        let _ = std::fs::remove_file(&temp);
    })
}

/// Unit tests write nothing here: they must not touch the real home directory.
fn state_dir() -> Option<PathBuf> {
    if cfg!(test) {
        return None;
    }
    super::self_check::heavy_state_dir()
}

/// Rewrites the file from `jobs`; a failure is only logged.
pub(super) fn refresh(jobs: &[TreeJob]) {
    let Some(dir) = state_dir() else {
        return;
    };
    if let Err(error) = write(&dir, jobs, chrono::Utc::now().timestamp_millis()) {
        tracing::warn!(%error, "could not write the tree rank file");
    }
}

#[cfg(test)]
mod tests {
    use super::super::active_limit::tests::{branch, tree};
    use super::*;

    #[test]
    fn the_file_lists_only_active_trees_with_their_open_branches() {
        let mut active = tree("a", "C:/p1");
        branch(&mut active, "root", "building");
        branch(&mut active, "done", "merged");
        branch(&mut active, "gone", "dropped");
        branch(&mut active, "next", "queued");
        active.manifest.extra.insert(
            "active_since".to_owned(),
            json!("1970-01-01T00:00:02+00:00"),
        );
        let fresh = tree("b", "C:/p1");
        let mut elsewhere = tree("c", "C:/p2");
        branch(&mut elsewhere, "root", "open");

        let value = content(&[active, fresh, elsewhere], 9);

        assert_eq!(value["written_ms"], json!(9));
        assert_eq!(
            value["trees"]["a"],
            json!({ "open_branches": 2, "active_since_ms": 2000 })
        );
        assert_eq!(value["trees"]["c"]["open_branches"], json!(1));
        assert!(value["trees"].get("b").is_none());
    }

    #[test]
    fn writing_replaces_the_file_and_leaves_no_temp_behind() {
        let dir = tempfile::tempdir().unwrap();
        write(dir.path(), &[], 1).unwrap();
        write(dir.path(), &[], 2).unwrap();

        let text = std::fs::read_to_string(dir.path().join(FILE_NAME)).unwrap();
        let value: Value = serde_json::from_str(&text).unwrap();
        assert_eq!(value, json!({ "written_ms": 2, "trees": {} }));
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);

        let missing = dir.path().join("absent");
        write(&missing, &[], 3).unwrap();
        assert!(!missing.exists());
    }
}
