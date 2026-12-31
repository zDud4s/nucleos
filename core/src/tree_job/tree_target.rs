//! One cargo target dir per tree worktree, so a tree's repeated gates compile incrementally.
//!
//! The dirs live at `<dev home>/tree-target/<tree>/<worktree key>`. The incremental cache is keyed
//! by path, so no two worktrees share one. A tree's dir goes when the tree is finished; a branch's
//! goes with its worktree.

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use sqlx::SqlitePool;

use super::model::{JOB_TERMINAL_STATE, Manifest};
use super::slots::{normalize_root, worktree_tree_id};
use crate::execution::land::{TargetDirRemoval, remove_one_target_dir};
use crate::verify::runs as verify_runs;

/// Tells `scripts/heavy.py` to build cargo in this dir, incrementally and without sccache.
pub(crate) const TREE_TARGET_ENV: &str = "NUCLEOS_TREE_TARGET_DIR";
/// The directory under the dev home that holds one dir per tree.
pub(crate) const TREE_TARGETS_DIR: &str = "tree-target";

pub(crate) fn root_dir(dev_home: &Path) -> PathBuf {
    dev_home.join(TREE_TARGETS_DIR)
}

/// The name of `worktree`'s dir inside its tree's: the worktree's own dir name without the tree
/// prefix, which the parent already carries. Short paths matter to cargo on Windows.
fn worktree_key(tree_id: &str, worktree: &str) -> Option<String> {
    let path = normalize_root(worktree);
    let leaf = path.rsplit('/').next()?;
    let prefix = normalize_root(&format!("{tree_id}-"));
    let key = leaf.strip_prefix(&prefix).unwrap_or(leaf);
    (!matches!(key, "" | "." | "..")).then(|| key.to_owned())
}

/// The env of a gate unit running in `worktree`. Empty unless it is the worktree of an unfinished
/// tree and the unit is not one of the integration checkout's (post-merge gate, probes).
/// `direct_cargo` is a unit that runs cargo itself, with no `heavy.py` to read the dir's name.
pub(crate) async fn env(
    pool: &SqlitePool,
    dev_home: &Path,
    worktree: &str,
    requested_by: &str,
    direct_cargo: bool,
) -> Vec<(String, String)> {
    if verify_runs::is_postgate_family(requested_by)
        || requested_by == verify_runs::REQUESTED_BY_PROBE
    {
        return Vec::new();
    }
    let Some(tree) = worktree_tree_id(pool, worktree).await else {
        return Vec::new();
    };
    let Some(key) = worktree_key(&tree, worktree) else {
        return Vec::new();
    };
    let dir = root_dir(dev_home)
        .join(tree)
        .join(key)
        .to_string_lossy()
        .into_owned();
    let mut env = vec![(TREE_TARGET_ENV.to_owned(), dir.clone())];
    if direct_cargo {
        env.push(("CARGO_TARGET_DIR".to_owned(), dir));
        env.push(("CARGO_INCREMENTAL".to_owned(), "1".to_owned()));
        env.push(("RUSTC_WRAPPER".to_owned(), String::new()));
    }
    env
}

/// Deletes `<parent>/<name>` under the rules of the landed target dirs; `true` when it went.
fn remove(parent: &Path, name: &str) -> bool {
    match remove_one_target_dir(parent, name) {
        TargetDirRemoval::Removed(path) => {
            tracing::info!(path = %path.display(), "removed a tree target dir");
            true
        }
        TargetDirRemoval::Absent(_) => false,
        TargetDirRemoval::Skipped(path, reason) | TargetDirRemoval::Failed(path, reason) => {
            tracing::warn!(path = %path.display(), %reason, "tree target dir not removed");
            false
        }
    }
}

/// Deletes the whole dir of one tree, at once. Best effort: what a running build still holds is
/// left for the next sweep.
pub(crate) async fn remove_tree(dev_home: PathBuf, tree_id: &str) {
    let tree = tree_id.to_owned();
    let _ = tokio::task::spawn_blocking(move || remove(&root_dir(&dev_home), &tree)).await;
}

/// Deletes the dirs of finished trees, and in a live tree those of branches whose worktree is
/// gone. Only trees this database knows are touched: an unknown dir is the resources pass's to
/// judge. Returns how many dirs went.
pub(crate) async fn sweep(pool: &SqlitePool, dev_home: PathBuf) -> usize {
    if root_dir(&dev_home).symlink_metadata().is_err() {
        return 0;
    }
    let rows: Vec<(String, String, String)> =
        match sqlx::query_as("SELECT id, state, manifest FROM tree_jobs")
            .fetch_all(pool)
            .await
        {
            Ok(rows) => rows,
            Err(error) => {
                tracing::warn!(%error, "tree target sweep: tree jobs unreadable");
                return 0;
            }
        };
    tokio::task::spawn_blocking(move || sweep_rows(&root_dir(&dev_home), &rows))
        .await
        .unwrap_or(0)
}

fn sweep_rows(root: &Path, rows: &[(String, String, String)]) -> usize {
    let mut removed = 0;
    for (tree, state, manifest) in rows {
        let dir = root.join(tree);
        let Ok(meta) = dir.symlink_metadata() else {
            continue;
        };
        if state == JOB_TERMINAL_STATE {
            removed += usize::from(remove(root, tree));
            continue;
        }
        // A link is never entered: what stands behind it is not the tree's.
        if !meta.is_dir() || crate::central::context::paths::is_link(&meta) {
            continue;
        }
        let Ok(manifest) = serde_json::from_str::<Manifest>(manifest) else {
            continue;
        };
        let kept: HashSet<String> = manifest
            .branches
            .values()
            .filter_map(|branch| branch.worktree.as_deref())
            .filter(|worktree| Path::new(worktree).symlink_metadata().is_ok())
            .filter_map(|worktree| worktree_key(tree, worktree))
            .collect();
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for name in entries
            .flatten()
            .filter_map(|e| e.file_name().into_string().ok())
        {
            if !kept.contains(&normalize_root(&name)) {
                removed += usize::from(remove(&dir, &name));
            }
        }
    }
    removed
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tree_job::model::Branch;
    use crate::tree_job::store::{self, TreeJob};

    async fn save_tree(pool: &SqlitePool, id: &str, state: &str, worktrees: &[(&str, &Path)]) {
        let mut manifest = Manifest::new(id, "feat/tree", "goal", "/proj", &[]);
        for (name, worktree) in worktrees {
            let mut branch = Branch::new(name, &[], "core", None);
            branch.worktree = Some(worktree.to_string_lossy().into_owned());
            manifest.branches.insert(branch.name.clone(), branch);
        }
        let stamp = "2026-12-01T10:00:00+00:00".to_owned();
        let job = TreeJob {
            id: id.to_owned(),
            root_node_id: format!("root-{id}"),
            project_id: None,
            feature_branch: Some("feat/tree".to_owned()),
            goal: "goal".to_owned(),
            state: state.to_owned(),
            manifest,
            contract: None,
            created_at: stamp.clone(),
            updated_at: stamp,
        };
        store::save(pool, &job).await.unwrap();
    }

    fn value<'a>(env: &'a [(String, String)], key: &str) -> Option<&'a str> {
        env.iter()
            .find(|(name, _)| name == key)
            .map(|(_, value)| value.as_str())
    }

    #[tokio::test]
    async fn a_tree_gate_gets_a_dir_per_worktree() {
        let pool = crate::testdb::fresh_pool().await;
        let (a, b) = (Path::new("/wt/t1-a"), Path::new("/wt/t1-root"));
        save_tree(&pool, "t1", "open", &[("a", a), ("root", b)]).await;
        let home = Path::new("/dev");

        let a = env(&pool, home, "/wt/t1-a", "gate", false).await;
        let b = env(&pool, home, "/wt/t1-root", "gate", false).await;

        let expected = |key: &str| root_dir(home).join("t1").join(key);
        assert_eq!(a.len(), 1);
        assert_eq!(
            value(&a, TREE_TARGET_ENV).map(PathBuf::from),
            Some(expected("a"))
        );
        assert_eq!(
            value(&b, TREE_TARGET_ENV).map(PathBuf::from),
            Some(expected("root"))
        );
    }

    #[tokio::test]
    async fn a_direct_cargo_unit_also_gets_the_cargo_vars() {
        let pool = crate::testdb::fresh_pool().await;
        save_tree(&pool, "t1", "open", &[("a", Path::new("/wt/t1-a"))]).await;

        let env = env(&pool, Path::new("/dev"), "/wt/t1-a", "gate", true).await;

        assert_eq!(
            value(&env, "CARGO_TARGET_DIR"),
            value(&env, TREE_TARGET_ENV)
        );
        assert_eq!(value(&env, "CARGO_INCREMENTAL"), Some("1"));
        assert_eq!(value(&env, "RUSTC_WRAPPER"), Some(""));
    }

    #[tokio::test]
    async fn postgate_probe_finished_and_non_tree_units_get_nothing() {
        let pool = crate::testdb::fresh_pool().await;
        save_tree(&pool, "t1", "open", &[("a", Path::new("/wt/t1-a"))]).await;
        let done = Path::new("/wt/t2-a");
        save_tree(&pool, "t2", JOB_TERMINAL_STATE, &[("a", done)]).await;
        let home = Path::new("/dev");

        for requested_by in ["postgate", "probe", "bisect", "flake-check"] {
            let env = env(&pool, home, "/wt/t1-a", requested_by, true).await;
            assert!(env.is_empty(), "{requested_by}");
        }
        for worktree in ["/wt/postgate-nucleos", "/wt/t2-a"] {
            assert!(env(&pool, home, worktree, "gate", true).await.is_empty());
        }
    }

    fn filled(dir: PathBuf) -> PathBuf {
        std::fs::create_dir_all(dir.join("debug")).unwrap();
        std::fs::write(dir.join("debug").join("artifact"), b"x").unwrap();
        dir
    }

    #[tokio::test]
    async fn the_sweep_removes_finished_trees_and_gone_worktrees_only() {
        let pool = crate::testdb::fresh_pool().await;
        let home = tempfile::tempdir().unwrap();
        let standing = tempfile::tempdir().unwrap();
        let here = standing.path().join("t1-a");
        std::fs::create_dir(&here).unwrap();
        let gone = standing.path().join("t1-b");
        save_tree(&pool, "t1", "open", &[("a", &here), ("b", &gone)]).await;
        save_tree(&pool, "t2", JOB_TERMINAL_STATE, &[]).await;
        let root = root_dir(home.path());
        let kept = filled(root.join("t1").join("a"));
        let dropped = filled(root.join("t1").join("b"));
        let finished = filled(root.join("t2").join("a"));
        let unknown = filled(root.join("t3").join("a"));

        assert_eq!(sweep(&pool, home.path().to_path_buf()).await, 2);

        assert!(kept.exists());
        assert!(
            unknown.exists(),
            "the resources pass judges an unknown tree"
        );
        assert!(!dropped.exists());
        assert!(!finished.exists() && !root.join("t2").exists());
    }

    #[tokio::test]
    async fn an_abandoned_tree_loses_its_dir_at_once() {
        let home = tempfile::tempdir().unwrap();
        let mine = filled(root_dir(home.path()).join("t1").join("a"));
        let other = filled(root_dir(home.path()).join("t2").join("a"));

        remove_tree(home.path().to_path_buf(), "t1").await;

        assert!(!mine.exists() && other.exists());
    }

    #[test]
    fn a_key_drops_the_tree_prefix_and_never_names_the_parent() {
        assert_eq!(worktree_key("t1", "/wt/t1-api").as_deref(), Some("api"));
        assert_eq!(worktree_key("t1", "/wt/other").as_deref(), Some("other"));
        assert_eq!(worktree_key("t1", "/wt/.."), None);
    }
}
