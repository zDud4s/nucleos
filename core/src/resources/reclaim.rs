//! Reclaim by retention: which sites are due, in what order, and their deletion.
//!
//! One pass (`pass`) is: the age-based prunes (`prune::run_all`), then every due tree target and
//! worktree site, ordered by `order::order`, each gated by the 10.1 safety rules before the
//! junction-safe deleter runs. Nothing here decides a deletion on its own: `retention::evaluate`
//! says a site is due, `rules::check` says it may go, `delete::remove_site` removes it.

use std::path::{Path, PathBuf};
use std::time::Duration;

use sqlx::SqlitePool;

use crate::resources::config::ResourceConfig;
use crate::resources::kinds::{SiteKind, SiteState};
use crate::resources::ledger::{self, ActionRow, SiteFilter, SiteRow};
use crate::resources::owners::{self, BranchOwner, OwnerMap};
use crate::resources::prune::{self, PruneReport};
use crate::resources::retention::{self, Due, EvalInput, OwnerState};
use crate::tree_job::open;

pub mod delete;
pub mod order;
pub mod rules;

use order::Candidate;
use rules::{GitProof, SafetyInput, Verdict};

/// How often the retention pass runs.
const PASS_EVERY: Duration = Duration::from_secs(300);
/// A dropped branch keeps its worktree this long after the drop, so a wrong drop can be undone.
const WORKTREE_DROP_HOLD_SECS: i64 = 24 * 60 * 60;
/// The most sites of one kind a pass looks at.
const LIST_LIMIT: i64 = 10_000;
/// The kinds this pass reclaims; every other kind has its own path (prune, caps) or is never deleted.
const PASS_KINDS: [SiteKind; 3] = [
    SiteKind::CargoTargetBranch,
    SiteKind::TargetInWorktree,
    SiteKind::WorktreeBranch,
];
/// The ref a branch must be contained in before its worktree may go.
const INTEGRATION_REF: &str = "HEAD";
/// The directory name of a tree-run target inside a run worktree.
const TARGET_DIR_NAME: &str = "target";
/// The marker of the directory holding run, job and item worktrees.
const TREES_MARKER: &str = ".nucleos-trees";

/// What one pass did.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct PassReport {
    pub pruned: PruneReport,
    pub deleted: Vec<PathBuf>,
    /// Due sites the safety rules held, with the reason.
    pub skipped: Vec<(PathBuf, String)>,
    pub failed: Vec<(PathBuf, String)>,
    pub bytes_freed: u64,
}

/// Runs `pass` every `PASS_EVERY`. The data dir and dev home are resolved here, the way the service
/// resolves them, so the spawn in `service.rs` keeps its two-argument call.
pub async fn run_loop(pool: SqlitePool, cfg: ResourceConfig) {
    let data_dir = match crate::data_dir::data_dir() {
        Ok(dir) => dir,
        Err(err) => {
            tracing::warn!(error = %err, "resources: no data dir; retention pass off");
            return;
        }
    };
    let dev_home = crate::resources::service::dev_home();
    let mut interval = tokio::time::interval(PASS_EVERY);
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        interval.tick().await;
        let now = chrono::Utc::now().timestamp();
        match pass(&pool, &cfg, &data_dir, &dev_home, now).await {
            Ok(report) => {
                if !report.deleted.is_empty() || !report.failed.is_empty() {
                    tracing::info!(
                        deleted = report.deleted.len(),
                        failed = report.failed.len(),
                        bytes_freed = report.bytes_freed,
                        "resources: retention pass"
                    );
                }
            }
            Err(err) => tracing::warn!(error = %err, "resources: retention pass failed"),
        }
    }
}

/// A site that is due, with what the safety rules need to judge it.
struct Pending {
    site: SiteRow,
    owner: OwnerState,
    bytes: u64,
    branch: Option<BranchOwner>,
}

/// One retention pass at `now` (Unix seconds).
pub async fn pass(
    pool: &SqlitePool,
    cfg: &ResourceConfig,
    data_dir: &Path,
    dev_home: &Path,
    now: i64,
) -> sqlx::Result<PassReport> {
    let mut report = PassReport {
        pruned: prune::run_all(pool, data_dir, dev_home, now).await,
        ..PassReport::default()
    };
    let owners = owners::load_branch_owners(pool, now).await?;
    let mut due = Vec::new();
    for kind in PASS_KINDS {
        let filter = SiteFilter {
            kind: Some(kind),
            ..SiteFilter::default()
        };
        for site in ledger::list(pool, &filter, LIST_LIMIT).await? {
            if matches!(site.state, SiteState::Gone | SiteState::Reclaiming) {
                continue;
            }
            if let Some(pending) = evaluate_site(pool, &owners, site, now).await? {
                due.push(pending);
            }
        }
    }

    let candidates = due
        .iter()
        .map(|p| Candidate {
            id: p.site.id,
            kind: p.site.kind,
            bytes: p.bytes,
            age_secs: now.saturating_sub(p.site.last_used_at.unwrap_or(p.site.created_at)),
        })
        .collect();
    for candidate in order::order(candidates) {
        let Some(pending) = due.iter().find(|p| p.site.id == candidate.id) else {
            continue;
        };
        reclaim_one(pool, cfg, dev_home, pending, now, &mut report).await?;
    }

    // T14 seam: `enforce_caps(pool, cfg, ...)` goes here, after retention and before returning.
    Ok(report)
}

/// Resolves the owner, refreshes `reclaim_at` and answers the site when it is due.
async fn evaluate_site(
    pool: &SqlitePool,
    owners: &OwnerMap,
    site: SiteRow,
    now: i64,
) -> sqlx::Result<Option<Pending>> {
    let owner_id = site.owner_id.clone().unwrap_or_default();
    let (raw, branch) = match site.owner_kind.as_str() {
        "branch" => (owners.for_leaf(&owner_id), owners.get(&owner_id).cloned()),
        kind => (owners::run_owner(pool, kind, &owner_id).await?, None),
    };
    let since = site.last_used_at.unwrap_or(site.created_at);
    let owner = owners::with_since(raw, since);
    let bytes = site.bytes_last.map_or(0, |b| u64::try_from(b).unwrap_or(0));
    let input = EvalInput {
        site: &site,
        owner,
        now,
        bytes,
    };
    let reclaim_at = retention::compute_reclaim_at(&input);
    if reclaim_at != site.reclaim_at {
        ledger::set_reclaim_at(pool, site.id, reclaim_at).await?;
    }
    if !matches!(retention::evaluate(&input), Due::Due { .. }) {
        return Ok(None);
    }
    // A dropped branch's worktree waits a full day after the drop; the TTL alone is an hour.
    if site.kind == SiteKind::WorktreeBranch {
        let held = match owner {
            OwnerState::Ended { at } => now < at.saturating_add(WORKTREE_DROP_HOLD_SECS),
            _ => false,
        };
        if held {
            return Ok(None);
        }
    }
    Ok(Some(Pending {
        site,
        owner,
        bytes,
        branch,
    }))
}

/// The directory a site's path must sit directly under, or `None` when it has no known fence.
fn fence_of(pending: &Pending, dev_home: &Path) -> Option<PathBuf> {
    let path = Path::new(&pending.site.path);
    match pending.site.kind {
        SiteKind::CargoTargetBranch => Some(dev_home.join("cargo-target")),
        SiteKind::WorktreeBranch => match &pending.branch {
            Some(branch) => Some(branch.project_root.join(open::WORKTREES_DIR)),
            None => path
                .parent()
                .filter(|p| p.ends_with(open::WORKTREES_DIR))
                .map(Path::to_path_buf),
        },
        SiteKind::TargetInWorktree => {
            let in_trees = path
                .components()
                .any(|c| c.as_os_str() == std::ffi::OsStr::new(TREES_MARKER));
            let named = path.file_name() == Some(std::ffi::OsStr::new(TARGET_DIR_NAME));
            if in_trees && named {
                path.parent().map(Path::to_path_buf)
            } else {
                None
            }
        }
        _ => None,
    }
}

async fn reclaim_one(
    pool: &SqlitePool,
    cfg: &ResourceConfig,
    dev_home: &Path,
    pending: &Pending,
    now: i64,
    report: &mut PassReport,
) -> sqlx::Result<()> {
    let site = &pending.site;
    let path = PathBuf::from(&site.path);
    let Some(fence) = fence_of(pending, dev_home) else {
        return hold(pool, pending, "outside_fence", now, report).await;
    };
    let git = match (&pending.branch, site.kind) {
        (Some(branch), SiteKind::WorktreeBranch) => {
            branch.git_branch.as_deref().map(|git_branch| GitProof {
                project_root: &branch.project_root,
                git_branch,
                integrated_refs: vec![INTEGRATION_REF.to_owned()],
            })
        }
        _ => None,
    };
    let verdict = rules::check(&SafetyInput {
        kind: site.kind,
        path: &path,
        pinned: site.pinned,
        owner: pending.owner,
        now,
        min_age: cfg.reclaim_min_age,
        fence: &fence,
        git,
    })
    .await;
    match verdict {
        Verdict::Skip(reason) if reason == "missing" => {
            ledger::set_state(pool, site.id, SiteState::Gone).await?;
            ledger::set_held(pool, site.id, None).await
        }
        Verdict::Skip(reason) => hold(pool, pending, &reason, now, report).await,
        Verdict::Delete => {
            ledger::set_state(pool, site.id, SiteState::Reclaiming).await?;
            match delete::remove_site(&path, pending.bytes, &[]).await {
                Ok(done) => {
                    ledger::set_state(pool, site.id, SiteState::Gone).await?;
                    ledger::set_held(pool, site.id, None).await?;
                    record(pool, pending, "deleted", None, now).await?;
                    report.bytes_freed = report.bytes_freed.saturating_add(done.bytes_freed);
                    report.deleted.push(path);
                    Ok(())
                }
                Err(err) => {
                    // The delete did not finish; the site is still there for the next pass.
                    ledger::set_state(pool, site.id, SiteState::Orphan).await?;
                    record(pool, pending, "failed", Some(err.to_string()), now).await?;
                    report.failed.push((path, err.to_string()));
                    Ok(())
                }
            }
        }
    }
}

/// Keeps a due site and says why. The audit row is written only when the reason changes, so a
/// site held for days is not logged every five minutes.
async fn hold(
    pool: &SqlitePool,
    pending: &Pending,
    reason: &str,
    now: i64,
    report: &mut PassReport,
) -> sqlx::Result<()> {
    if pending.site.held_reason.as_deref() != Some(reason) {
        ledger::set_held(pool, pending.site.id, Some(reason)).await?;
        record(pool, pending, &format!("skipped:{reason}"), None, now).await?;
    }
    report
        .skipped
        .push((PathBuf::from(&pending.site.path), reason.to_owned()));
    Ok(())
}

async fn record(
    pool: &SqlitePool,
    pending: &Pending,
    outcome: &str,
    reason: Option<String>,
    now: i64,
) -> sqlx::Result<()> {
    let site = &pending.site;
    ledger::record_action(
        pool,
        &ActionRow {
            at: now,
            resource: "disk".to_owned(),
            rung: None,
            action: "reclaim".to_owned(),
            target: Some(site.path.clone()),
            project_id: site.project_id.clone(),
            permission: Some("retention".to_owned()),
            outcome: Some(outcome.to_owned()),
            reason,
            before_json: None,
            after_json: None,
            decision_id: None,
        },
    )
    .await
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;
    use crate::resources::kinds::{Creator, Owner, OwnerKind, SiteSpec};
    use crate::tree_job::model::{Branch, Manifest};
    use crate::tree_job::store::{self, TreeJob};
    use serde_json::json;

    const HOUR: i64 = 3600;
    const STAMP: &str = "2026-12-01T10:00:00+00:00";

    fn secs(text: &str) -> i64 {
        chrono::DateTime::parse_from_rfc3339(text)
            .unwrap()
            .timestamp()
    }

    /// A stamp from the real clock, for tests that need the rules to run: the fixture files carry
    /// real write times, so a `now` behind them holds the site as `too_young`.
    fn stamp_now() -> String {
        chrono::Utc::now().to_rfc3339()
    }

    fn cfg() -> ResourceConfig {
        let mut cfg = ResourceConfig::defaults();
        cfg.reclaim_min_age = Duration::ZERO;
        cfg
    }

    async fn save_tree(pool: &SqlitePool, tree: &str, root: &Path, branches: Vec<Branch>) {
        let mut manifest = Manifest::new(tree, "feat/tree", "goal", &root.to_string_lossy(), &[]);
        for branch in branches {
            manifest.branches.insert(branch.name.clone(), branch);
        }
        let job = TreeJob {
            id: tree.to_owned(),
            root_node_id: format!("root-{tree}"),
            project_id: None,
            feature_branch: Some("feat/tree".to_owned()),
            goal: "goal".to_owned(),
            state: "open".to_owned(),
            manifest,
            contract: None,
            created_at: STAMP.to_owned(),
            updated_at: STAMP.to_owned(),
        };
        store::save(pool, &job).await.unwrap();
    }

    fn ended(name: &str, state: &str, key: &str, at: &str) -> Branch {
        let mut branch = Branch::new(name, &[], "core", None);
        branch.state = state.to_owned();
        branch.git_branch = Some(open::git_branch_name("t1", name));
        branch.extra.insert(key.to_owned(), json!(at));
        branch
    }

    fn live(name: &str) -> Branch {
        let mut branch = Branch::new(name, &[], "core", None);
        branch.state = "building".to_owned();
        branch
    }

    /// Registers a branch target under `dev_home/cargo-target/<leaf>` with one file in it.
    async fn target_site(pool: &SqlitePool, dev_home: &Path, tree: &str, name: &str) -> SiteRow {
        let dir = open::target_dir(dev_home, tree, name);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("artifact.bin"), b"x").unwrap();
        register(pool, SiteKind::CargoTargetBranch, &dir, tree, name).await
    }

    async fn register(
        pool: &SqlitePool,
        kind: SiteKind,
        path: &Path,
        tree: &str,
        name: &str,
    ) -> SiteRow {
        let id = ledger::register(
            pool,
            &SiteSpec {
                kind,
                path: path.to_path_buf(),
                project_id: None,
                owner: Owner {
                    kind: OwnerKind::Branch,
                    id: Some(open::dir_leaf(tree, name)),
                },
                created_by: Creator::Nucleos,
                cap_bytes: None,
                retention: kind.default_retention(),
            },
            0,
        )
        .await
        .unwrap();
        ledger::get(pool, id).await.unwrap().unwrap()
    }

    async fn actions(pool: &SqlitePool) -> Vec<(Option<String>, Option<String>)> {
        sqlx::query_as("SELECT target, outcome FROM resource_actions ORDER BY id")
            .fetch_all(pool)
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn a_merged_branch_target_is_deleted_after_its_ttl() {
        let pool = crate::testdb::fresh_pool().await;
        let home = tempfile::tempdir().unwrap();
        let data = tempfile::tempdir().unwrap();
        let merged_at = stamp_now();
        save_tree(
            &pool,
            "t1",
            home.path(),
            vec![ended("a", "merged", "merged_at", &merged_at)],
        )
        .await;
        let site = target_site(&pool, home.path(), "t1", "a").await;
        let now = secs(&merged_at) + HOUR + 1;

        let report = pass(&pool, &cfg(), data.path(), home.path(), now)
            .await
            .unwrap();

        assert_eq!(report.deleted, vec![PathBuf::from(&site.path)]);
        assert!(!Path::new(&site.path).exists());
        let row = ledger::get(&pool, site.id).await.unwrap().unwrap();
        assert_eq!(row.state, SiteState::Gone);
        let log = actions(&pool).await;
        assert_eq!(log.len(), 1);
        assert_eq!(log[0].1.as_deref(), Some("deleted"));
    }

    #[tokio::test]
    async fn a_target_is_kept_until_its_ttl_has_passed() {
        let pool = crate::testdb::fresh_pool().await;
        let home = tempfile::tempdir().unwrap();
        let data = tempfile::tempdir().unwrap();
        let merged_at = "2026-12-01T12:00:00+00:00";
        save_tree(
            &pool,
            "t1",
            home.path(),
            vec![ended("a", "merged", "merged_at", merged_at)],
        )
        .await;
        let site = target_site(&pool, home.path(), "t1", "a").await;

        let report = pass(
            &pool,
            &cfg(),
            data.path(),
            home.path(),
            secs(merged_at) + HOUR - 1,
        )
        .await
        .unwrap();

        assert!(report.deleted.is_empty());
        assert!(Path::new(&site.path).exists());
        let row = ledger::get(&pool, site.id).await.unwrap().unwrap();
        assert_eq!(row.reclaim_at, Some(secs(merged_at) + HOUR));
    }

    #[tokio::test]
    async fn a_live_branch_target_is_never_deleted() {
        let pool = crate::testdb::fresh_pool().await;
        let home = tempfile::tempdir().unwrap();
        let data = tempfile::tempdir().unwrap();
        save_tree(&pool, "t1", home.path(), vec![live("a")]).await;
        let site = target_site(&pool, home.path(), "t1", "a").await;

        let report = pass(
            &pool,
            &cfg(),
            data.path(),
            home.path(),
            secs(STAMP) + 90 * 24 * HOUR,
        )
        .await
        .unwrap();

        assert!(report.deleted.is_empty());
        assert!(Path::new(&site.path).exists());
    }

    #[tokio::test]
    async fn a_pinned_site_is_kept_even_when_its_owner_ended() {
        let pool = crate::testdb::fresh_pool().await;
        let home = tempfile::tempdir().unwrap();
        let data = tempfile::tempdir().unwrap();
        let merged_at = "2026-12-01T12:00:00+00:00";
        save_tree(
            &pool,
            "t1",
            home.path(),
            vec![ended("a", "merged", "merged_at", merged_at)],
        )
        .await;
        let site = target_site(&pool, home.path(), "t1", "a").await;
        sqlx::query("UPDATE write_sites SET pinned = 1 WHERE id = ?")
            .bind(site.id)
            .execute(&pool)
            .await
            .unwrap();

        let report = pass(
            &pool,
            &cfg(),
            data.path(),
            home.path(),
            secs(merged_at) + 10 * HOUR,
        )
        .await
        .unwrap();

        assert!(report.deleted.is_empty());
        assert!(Path::new(&site.path).exists());
    }

    #[tokio::test]
    async fn a_dropped_worktree_without_a_git_proof_is_held_not_deleted() {
        let pool = crate::testdb::fresh_pool().await;
        let home = tempfile::tempdir().unwrap();
        let data = tempfile::tempdir().unwrap();
        let dropped_at = stamp_now();
        // The project root is a plain directory, so git cannot prove the branch is integrated.
        save_tree(
            &pool,
            "t1",
            home.path(),
            vec![ended("a", "dropped", "dropped_at", &dropped_at)],
        )
        .await;
        let worktree = open::worktree_path(home.path(), "t1", "a");
        fs::create_dir_all(&worktree).unwrap();
        fs::write(worktree.join("work.rs"), b"unsaved").unwrap();
        let site = register(&pool, SiteKind::WorktreeBranch, &worktree, "t1", "a").await;
        let now = secs(&dropped_at) + 48 * HOUR;

        let report = pass(&pool, &cfg(), data.path(), home.path(), now)
            .await
            .unwrap();

        assert!(report.deleted.is_empty());
        assert!(worktree.join("work.rs").exists());
        assert_eq!(report.skipped.len(), 1);
        let row = ledger::get(&pool, site.id).await.unwrap().unwrap();
        // Held by the git rules, not by an earlier check such as `too_young`.
        assert!(
            matches!(
                row.held_reason.as_deref(),
                Some("status_unreadable" | "dirty" | "held_unmerged")
            ),
            "{:?}",
            row.held_reason
        );
        assert_eq!(actions(&pool).await.len(), 1);

        // The same hold on the next pass is not logged again.
        pass(&pool, &cfg(), data.path(), home.path(), now + 300)
            .await
            .unwrap();
        assert_eq!(actions(&pool).await.len(), 1);
    }

    #[tokio::test]
    async fn a_dropped_worktree_waits_24h_after_the_drop() {
        let pool = crate::testdb::fresh_pool().await;
        let home = tempfile::tempdir().unwrap();
        let data = tempfile::tempdir().unwrap();
        let dropped_at = "2026-12-01T12:00:00+00:00";
        save_tree(
            &pool,
            "t1",
            home.path(),
            vec![ended("a", "dropped", "dropped_at", dropped_at)],
        )
        .await;
        let worktree = open::worktree_path(home.path(), "t1", "a");
        fs::create_dir_all(&worktree).unwrap();
        register(&pool, SiteKind::WorktreeBranch, &worktree, "t1", "a").await;

        let report = pass(
            &pool,
            &cfg(),
            data.path(),
            home.path(),
            secs(dropped_at) + 24 * HOUR - 1,
        )
        .await
        .unwrap();

        // Not yet due, so the rules never even ran: no skip, no audit row.
        assert!(report.deleted.is_empty());
        assert!(report.skipped.is_empty());
        assert!(actions(&pool).await.is_empty());
    }

    #[tokio::test]
    async fn the_pass_runs_the_age_prunes_first() {
        let pool = crate::testdb::fresh_pool().await;
        let home = tempfile::tempdir().unwrap();
        let data = tempfile::tempdir().unwrap();
        let before = prune::run_all(&pool, data.path(), home.path(), 0).await;

        let report = pass(&pool, &cfg(), data.path(), home.path(), 0)
            .await
            .unwrap();

        assert_eq!(report.pruned, before);
    }

    #[tokio::test]
    async fn observed_kinds_are_not_touched() {
        let pool = crate::testdb::fresh_pool().await;
        let home = tempfile::tempdir().unwrap();
        let data = tempfile::tempdir().unwrap();
        let pool_dir = home.path().join(".cargo-target-pool-1");
        fs::create_dir_all(&pool_dir).unwrap();
        let site = register(&pool, SiteKind::TargetPool, &pool_dir, "t1", "a").await;

        let report = pass(&pool, &cfg(), data.path(), home.path(), 1 << 40)
            .await
            .unwrap();

        assert!(report.deleted.is_empty());
        assert!(pool_dir.exists());
        let row = ledger::get(&pool, site.id).await.unwrap().unwrap();
        assert_eq!(row.state, site.state);
    }
}
