//! Looks up whether a site's owner is still alive.
//!
//! Tree worktrees and cargo targets are owned by a branch of a tree job. The ledger's own owner
//! columns are never trusted for that: the answer comes from the `tree_jobs` manifests, keyed by the
//! directory leaf (`open::dir_leaf`) the site is named after. Run, job and item sites are answered
//! from their own rows, with the same terminal status lists as the worktree collector
//! (`execution::worktree::gc::GC_CANDIDATES_SQL`).

use std::collections::HashMap;
use std::path::PathBuf;

use chrono::DateTime;
use sqlx::SqlitePool;

use crate::resources::retention::OwnerState;
use crate::tree_job::model::{Branch, JOB_TERMINAL_STATE, Manifest};
use crate::tree_job::open;

/// The branch a tree opens first. Mirrors `tree_job::root::ROOT_BRANCH`, which is private to
/// `tree_job`; a tree's root branch always owns a worktree and a target dir of its own.
const ROOT_BRANCH: &str = "root";

/// Placeholder `since` of a `Missing` owner: the caller replaces it (see [`with_since`]). It is the
/// largest value so that a caller who forgets stays on the safe side and nothing becomes due.
pub const UNSET_SINCE: i64 = i64::MAX;

/// A branch of a tree, as its manifest describes it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BranchOwner {
    pub tree_id: String,
    pub branch: String,
    pub git_branch: Option<String>,
    pub project_root: PathBuf,
    pub state: OwnerState,
}

/// Every branch of every tree job, by directory leaf.
#[derive(Debug, Default)]
pub struct OwnerMap {
    by_leaf: HashMap<String, BranchOwner>,
}

impl OwnerMap {
    /// The state of the branch whose directory leaf is `leaf`; `Missing` when no tree knows it.
    pub fn for_leaf(&self, leaf: &str) -> OwnerState {
        self.by_leaf
            .get(leaf)
            .map_or(OwnerState::Missing { since: UNSET_SINCE }, |owner| {
                owner.state
            })
    }

    pub fn get(&self, leaf: &str) -> Option<&BranchOwner> {
        self.by_leaf.get(leaf)
    }

    pub fn len(&self) -> usize {
        self.by_leaf.len()
    }

    pub fn is_empty(&self) -> bool {
        self.by_leaf.is_empty()
    }
}

/// Gives a `Missing` owner the instant it was first seen absent; other states pass through.
pub fn with_since(owner: OwnerState, since: i64) -> OwnerState {
    match owner {
        OwnerState::Missing { .. } => OwnerState::Missing { since },
        other => other,
    }
}

/// RFC 3339 text to Unix seconds.
fn parse_secs(text: &str) -> Option<i64> {
    DateTime::parse_from_rfc3339(text)
        .ok()
        .map(|time| time.timestamp())
}

/// The instant a manifest branch ended, `None` while it is still moving. A `merged` or `dropped`
/// branch ends at its own stamp (or the row's `updated_at` when the stamp is absent); every other
/// branch ends with the tree, at `finish.at`, once the job is finished.
fn branch_state(branch: Option<&Branch>, finish_at: Option<i64>, updated_at: i64) -> OwnerState {
    let own_end = branch.and_then(|branch| {
        let key = match branch.state.as_str() {
            "merged" => "merged_at",
            "dropped" => "dropped_at",
            _ => return None,
        };
        let stamp = branch.extra.get(key).and_then(|value| value.as_str());
        Some(stamp.and_then(parse_secs).unwrap_or(updated_at))
    });
    match own_end.or(finish_at) {
        Some(at) => OwnerState::Ended { at },
        None => OwnerState::Live,
    }
}

fn finish_secs(manifest: &Manifest, updated_at: i64) -> i64 {
    manifest
        .extra
        .get("finish")
        .and_then(|finish| finish.get("at"))
        .and_then(|at| at.as_str())
        .and_then(parse_secs)
        .unwrap_or(updated_at)
}

/// Reads every tree job and maps each branch (and each tree's root branch) to its owner state.
/// A manifest that does not parse is skipped: its sites then read `Missing`, which waits 24 h of
/// absence and still passes every safety rule, so a bad row never makes anything due early.
pub async fn load_branch_owners(pool: &SqlitePool, now: i64) -> sqlx::Result<OwnerMap> {
    let rows: Vec<(String, String, String, String)> =
        sqlx::query_as("SELECT id, state, manifest, updated_at FROM tree_jobs")
            .fetch_all(pool)
            .await?;
    let mut by_leaf = HashMap::new();
    for (tree_id, job_state, manifest, updated_at) in rows {
        let Ok(manifest) = serde_json::from_str::<Manifest>(&manifest) else {
            continue;
        };
        let updated_at = parse_secs(&updated_at).unwrap_or(now);
        let finished = job_state == JOB_TERMINAL_STATE;
        let finish_at = finished.then(|| finish_secs(&manifest, updated_at));
        let project_root = PathBuf::from(&manifest.project_root);
        for (name, branch) in &manifest.branches {
            let state = branch_state(Some(branch), finish_at, updated_at);
            by_leaf.insert(
                open::dir_leaf(&tree_id, name),
                BranchOwner {
                    tree_id: tree_id.clone(),
                    branch: name.clone(),
                    git_branch: branch.git_branch.clone(),
                    project_root: project_root.clone(),
                    state,
                },
            );
        }
        // The root branch may not be in the manifest yet (a start that died half way); it is
        // owned by the tree itself, so it ends with it.
        by_leaf
            .entry(open::dir_leaf(&tree_id, ROOT_BRANCH))
            .or_insert_with(|| BranchOwner {
                tree_id: tree_id.clone(),
                branch: ROOT_BRANCH.to_owned(),
                git_branch: Some(open::git_branch_name(&tree_id, ROOT_BRANCH)),
                project_root: project_root.clone(),
                state: branch_state(None, finish_at, updated_at),
            });
    }
    Ok(OwnerMap { by_leaf })
}

/// Terminal statuses of a run, as in `GC_CANDIDATES_SQL`.
const RUN_TERMINAL: &str =
    "'completed','failed','cancelled','timed_out','interrupted','superseded'";
/// Terminal statuses of a job, as in `GC_CANDIDATES_SQL`.
const JOB_TERMINAL: &str = "'completed','failed','gate_failed','gate_errored','expired','stopped',\
     'cancelled','interrupted'";

/// A tree's state. A tree with no row has nothing left that could use what it owns, so it reads as
/// ended long ago rather than `Missing`, which would hold it for a day.
async fn tree_owner(pool: &SqlitePool, tree_id: &str) -> sqlx::Result<OwnerState> {
    let row: Option<(String, String, String)> =
        sqlx::query_as("SELECT state, manifest, updated_at FROM tree_jobs WHERE id = ?")
            .bind(tree_id)
            .fetch_optional(pool)
            .await?;
    Ok(match row {
        None => OwnerState::Ended { at: 0 },
        Some((state, manifest, updated_at)) if state == JOB_TERMINAL_STATE => {
            let updated_at = parse_secs(&updated_at).unwrap_or(0);
            let at = serde_json::from_str::<Manifest>(&manifest)
                .map_or(updated_at, |manifest| finish_secs(&manifest, updated_at));
            OwnerState::Ended { at }
        }
        Some(_) => OwnerState::Live,
    })
}

/// The state of a tree, run, job or item owner. A run, job or item id with no row is `Missing` with
/// `UNSET_SINCE`; any other owner kind is answered `Live`, so nothing it owns is ever due.
pub async fn run_owner(
    pool: &SqlitePool,
    owner_kind: &str,
    owner_id: &str,
) -> sqlx::Result<OwnerState> {
    let sql = match owner_kind {
        "run" => format!(
            "SELECT CASE WHEN status IN ({RUN_TERMINAL}) THEN 1 ELSE 0 END, completed_at \
             FROM runs WHERE id = ?"
        ),
        "job" => format!(
            "SELECT CASE WHEN status IN ({JOB_TERMINAL}) THEN 1 ELSE 0 END, completed_at \
             FROM jobs WHERE id = ?"
        ),
        "item" => format!(
            "SELECT CASE WHEN j.status IN ({JOB_TERMINAL}) THEN 1 ELSE 0 END, j.completed_at \
             FROM job_nodes i JOIN jobs j ON j.id = i.job_id WHERE i.id = ?"
        ),
        "tree" => return tree_owner(pool, owner_id).await,
        _ => return Ok(OwnerState::Live),
    };
    // The text is assembled from the constant status lists above and fixed table names; the only
    // caller-supplied value, `owner_id`, is bound.
    let row: Option<(i64, Option<String>)> = sqlx::query_as(sqlx::AssertSqlSafe(sql))
        .bind(owner_id)
        .fetch_optional(pool)
        .await?;
    Ok(match row {
        None => OwnerState::Missing { since: UNSET_SINCE },
        Some((0, _)) => OwnerState::Live,
        // A terminal row without a completion stamp is treated as ended just now by the caller's
        // clock being later than 0; `0` keeps the TTL measured from the epoch, so it is due at
        // once only if the other proofs agree.
        Some((_, completed_at)) => OwnerState::Ended {
            at: completed_at.as_deref().and_then(parse_secs).unwrap_or(0),
        },
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tree_job::store::{self, TreeJob};
    use serde_json::json;

    const CREATED: &str = "2026-12-01T10:00:00+00:00";
    const UPDATED: &str = "2026-12-02T10:00:00+00:00";

    fn secs(text: &str) -> i64 {
        parse_secs(text).unwrap()
    }

    fn job(id: &str, state: &str, branches: Vec<Branch>) -> TreeJob {
        let mut manifest = Manifest::new(id, "feat/tree", "Ship it", "C:/Projects/nucleos", &[]);
        manifest.state = state.to_owned();
        for branch in branches {
            manifest.branches.insert(branch.name.clone(), branch);
        }
        TreeJob {
            id: id.to_owned(),
            root_node_id: format!("root-{id}"),
            project_id: None,
            feature_branch: Some("feat/tree".to_owned()),
            goal: "Ship it".to_owned(),
            state: state.to_owned(),
            manifest,
            contract: None,
            created_at: CREATED.to_owned(),
            updated_at: UPDATED.to_owned(),
        }
    }

    fn branch(name: &str, state: &str, stamp: Option<(&str, &str)>) -> Branch {
        let mut branch = Branch::new(name, &[], "core", None);
        branch.state = state.to_owned();
        if let Some((key, at)) = stamp {
            branch.extra.insert(key.to_owned(), json!(at));
        }
        branch
    }

    #[tokio::test]
    async fn merged_branch_ends_at_merged_at() {
        let pool = crate::testdb::fresh_pool().await;
        let at = "2026-12-01T12:00:00+00:00";
        let tree = job(
            "t-merged",
            "open",
            vec![branch("a", "merged", Some(("merged_at", at)))],
        );
        store::save(&pool, &tree).await.unwrap();

        let owners = load_branch_owners(&pool, 0).await.unwrap();

        assert_eq!(
            owners.for_leaf(&open::dir_leaf("t-merged", "a")),
            OwnerState::Ended { at: secs(at) }
        );
    }

    #[tokio::test]
    async fn dropped_branch_ends_at_dropped_at() {
        let pool = crate::testdb::fresh_pool().await;
        let at = "2026-12-01T13:00:00+00:00";
        let tree = job(
            "t-dropped",
            "open",
            vec![branch("b", "dropped", Some(("dropped_at", at)))],
        );
        store::save(&pool, &tree).await.unwrap();

        let owners = load_branch_owners(&pool, 0).await.unwrap();

        assert_eq!(
            owners.for_leaf(&open::dir_leaf("t-dropped", "b")),
            OwnerState::Ended { at: secs(at) }
        );
    }

    #[tokio::test]
    async fn finished_tree_ends_all_its_branches_at_finish_at() {
        let pool = crate::testdb::fresh_pool().await;
        let at = "2026-12-03T09:00:00+00:00";
        let mut tree = job(
            "t-done",
            JOB_TERMINAL_STATE,
            vec![branch("a", "green", None), branch("b", "red", None)],
        );
        tree.manifest.extra.insert(
            "finish".to_owned(),
            json!({"status": "abandoned", "at": at}),
        );
        store::save(&pool, &tree).await.unwrap();

        let owners = load_branch_owners(&pool, 0).await.unwrap();

        for name in ["a", "b", ROOT_BRANCH] {
            assert_eq!(
                owners.for_leaf(&open::dir_leaf("t-done", name)),
                OwnerState::Ended { at: secs(at) },
                "{name}"
            );
        }
    }

    #[tokio::test]
    async fn parked_and_live_branches_stay_live() {
        let pool = crate::testdb::fresh_pool().await;
        let tree = job(
            "t-live",
            "open",
            vec![
                branch("p", "parked", None),
                branch("g", "gating", None),
                branch("q", "queued", None),
            ],
        );
        store::save(&pool, &tree).await.unwrap();

        let owners = load_branch_owners(&pool, 0).await.unwrap();

        for name in ["p", "g", "q", ROOT_BRANCH] {
            assert_eq!(
                owners.for_leaf(&open::dir_leaf("t-live", name)),
                OwnerState::Live,
                "{name}"
            );
        }
    }

    #[tokio::test]
    async fn unknown_leaf_is_missing() {
        let pool = crate::testdb::fresh_pool().await;

        let owners = load_branch_owners(&pool, 0).await.unwrap();

        assert!(owners.is_empty());
        assert_eq!(
            owners.for_leaf("nobody-here"),
            OwnerState::Missing { since: UNSET_SINCE }
        );
        assert_eq!(
            with_since(owners.for_leaf("nobody-here"), 42),
            OwnerState::Missing { since: 42 }
        );
    }

    #[tokio::test]
    async fn long_branch_names_resolve_through_the_hashed_leaf() {
        let pool = crate::testdb::fresh_pool().await;
        let name = "a-very-long-branch-name-".repeat(5);
        let at = "2026-12-01T12:00:00+00:00";
        let tree = job(
            "t-long",
            "open",
            vec![branch(&name, "merged", Some(("merged_at", at)))],
        );
        store::save(&pool, &tree).await.unwrap();

        let owners = load_branch_owners(&pool, 0).await.unwrap();

        let leaf = open::dir_leaf("t-long", &name);
        assert_ne!(leaf, format!("t-long-{name}"), "the leaf must be hashed");
        assert_eq!(owners.for_leaf(&leaf), OwnerState::Ended { at: secs(at) });
        assert_eq!(owners.get(&leaf).unwrap().branch, name);
    }
}
