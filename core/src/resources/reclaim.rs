//! Reclaim by retention: which sites are due, in what order, and their deletion.
//!
//! One pass (`pass`) is: the age-based prunes (`prune::run_all`), then every due tree target and
//! worktree site, ordered by `order::order`, each gated by the 10.1 safety rules before the
//! junction-safe deleter runs. Nothing here decides a deletion on its own: `retention::evaluate`
//! says a site is due, `rules::check` says it may go, `delete::remove_site` removes it. The size
//! caps (`caps::enforce_caps`) run last, over the same path.

use std::path::{Path, PathBuf};
use std::time::Duration;

use sqlx::SqlitePool;

use crate::resources::config::ResourceConfig;
use crate::resources::kinds::{SiteKind, SiteState};
use crate::resources::ledger::{self, ActionRow, SiteFilter, SiteRow};
use crate::resources::owners::{self, BranchOwner, OwnerMap};
use crate::resources::prune::{self, PruneReport};
use crate::resources::retention::{self, Due, EvalInput, OwnerState};
use crate::tree_job::{open, tree_target};

pub mod caps;
pub mod delete;
pub mod order;
pub mod rules;

pub use caps::{CapAction, CapTable, cap_table, enforce_caps};
use order::Candidate;
use rules::{GitProof, SafetyInput, Verdict};

/// How often the retention pass runs.
const PASS_EVERY: Duration = Duration::from_secs(300);
/// A dropped branch keeps its worktree this long after the drop, so a wrong drop can be undone.
const WORKTREE_DROP_HOLD_SECS: i64 = 24 * 60 * 60;
/// The most sites of one kind a pass looks at.
const LIST_LIMIT: i64 = 10_000;
/// The kinds this pass reclaims; every other kind has its own path (prune, caps) or is never deleted.
const PASS_KINDS: [SiteKind; 4] = [
    SiteKind::CargoTargetBranch,
    SiteKind::TreeTarget,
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
    /// A dry run only: what a real pass would have deleted. Empty otherwise.
    pub would_delete: Vec<PathBuf>,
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
        match pass(&pool, &cfg, &data_dir, &dev_home, now, false).await {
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

/// One retention pass at `now` (Unix seconds). With `dry_run` nothing is deleted, pruned, written
/// to the ledger or marked: the paths a real pass would delete come back in `would_delete`.
pub async fn pass(
    pool: &SqlitePool,
    cfg: &ResourceConfig,
    data_dir: &Path,
    dev_home: &Path,
    now: i64,
    dry_run: bool,
) -> sqlx::Result<PassReport> {
    let mut report = PassReport::default();
    if !dry_run {
        report.pruned = prune::run_all(pool, data_dir, dev_home, now).await;
    }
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
            if let Some(pending) = evaluate_site(pool, &owners, site, now, dry_run).await? {
                due.push(pending);
            }
        }
    }

    let candidates = due.iter().map(|p| candidate_of(p, now)).collect();
    for candidate in order::order(candidates) {
        let Some(pending) = due.iter().find(|p| p.site.id == candidate.id) else {
            continue;
        };
        if dry_run {
            preview_one(cfg, dev_home, pending, now, &mut report).await;
        } else {
            reclaim_one(pool, cfg, dev_home, pending, now, &mut report).await?;
        }
    }

    for action in enforce_caps(pool, cfg, &cap_table(cfg), dev_home, now, dry_run).await? {
        match action {
            CapAction::Evicted { path, bytes_freed } => {
                report.bytes_freed = report.bytes_freed.saturating_add(bytes_freed);
                report.deleted.push(path);
            }
            CapAction::Failed { path, error } => report.failed.push((path, error)),
            CapAction::WouldEvict { path, .. } => report.would_delete.push(path),
            CapAction::Breach(_) | CapAction::Warn(_) => {}
        }
    }
    Ok(report)
}

fn candidate_of(pending: &Pending, now: i64) -> Candidate {
    let site = &pending.site;
    Candidate {
        id: site.id,
        kind: site.kind,
        bytes: pending.bytes,
        age_secs: now.saturating_sub(site.last_used_at.unwrap_or(site.created_at)),
    }
}

/// The owner of a site, and the manifest branch when a tree owns it.
async fn owner_of(
    pool: &SqlitePool,
    owners: &OwnerMap,
    site: &SiteRow,
) -> sqlx::Result<(OwnerState, Option<BranchOwner>)> {
    let owner_id = site.owner_id.clone().unwrap_or_default();
    let (raw, branch) = match site.owner_kind.as_str() {
        "branch" => (owners.for_leaf(&owner_id), owners.get(&owner_id).cloned()),
        kind => (owners::run_owner(pool, kind, &owner_id).await?, None),
    };
    let since = site.last_used_at.unwrap_or(site.created_at);
    Ok((owners::with_since(raw, since), branch))
}

/// Resolves the owner, refreshes `reclaim_at` and answers the site when it is due.
async fn evaluate_site(
    pool: &SqlitePool,
    owners: &OwnerMap,
    site: SiteRow,
    now: i64,
    dry_run: bool,
) -> sqlx::Result<Option<Pending>> {
    let (owner, branch) = owner_of(pool, owners, &site).await?;
    let bytes = site.bytes_last.map_or(0, |b| u64::try_from(b).unwrap_or(0));
    let input = EvalInput {
        site: &site,
        owner,
        now,
        bytes,
    };
    let reclaim_at = retention::compute_reclaim_at(&input);
    if !dry_run && reclaim_at != site.reclaim_at {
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
        SiteKind::TreeTarget => Some(tree_target::root_dir(dev_home)),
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

/// What the safety rules say about a due site; reads only.
async fn verdict_of(cfg: &ResourceConfig, dev_home: &Path, pending: &Pending, now: i64) -> Verdict {
    let site = &pending.site;
    let path = PathBuf::from(&site.path);
    let Some(fence) = fence_of(pending, dev_home) else {
        return Verdict::Skip("outside_fence".to_owned());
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
    rules::check(&SafetyInput {
        kind: site.kind,
        path: &path,
        pinned: site.pinned,
        owner: pending.owner,
        now,
        // A finished or unknown tree's cache is rebuildable and ~10 GB per worktree: no age hold.
        min_age: match site.kind {
            SiteKind::TreeTarget => Duration::ZERO,
            _ => cfg.reclaim_min_age,
        },
        fence: &fence,
        git,
    })
    .await
}

/// The dry-run twin of `reclaim_one`: the same verdict, no write of any kind.
async fn preview_one(
    cfg: &ResourceConfig,
    dev_home: &Path,
    pending: &Pending,
    now: i64,
    report: &mut PassReport,
) {
    let path = PathBuf::from(&pending.site.path);
    match verdict_of(cfg, dev_home, pending, now).await {
        Verdict::Skip(reason) if reason == "missing" => {}
        Verdict::Skip(reason) => report.skipped.push((path, reason)),
        Verdict::Delete => report.would_delete.push(path),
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
    match verdict_of(cfg, dev_home, pending, now).await {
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

    pub(super) const HOUR: i64 = 3600;
    const STAMP: &str = "2026-12-01T10:00:00+00:00";

    pub(super) fn secs(text: &str) -> i64 {
        chrono::DateTime::parse_from_rfc3339(text)
            .unwrap()
            .timestamp()
    }

    /// A stamp from the real clock, for tests that need the rules to run: the fixture files carry
    /// real write times, so a `now` behind them holds the site as `too_young`.
    pub(super) fn stamp_now() -> String {
        chrono::Utc::now().to_rfc3339()
    }

    pub(super) fn cfg() -> ResourceConfig {
        let mut cfg = ResourceConfig::defaults();
        cfg.reclaim_min_age = Duration::ZERO;
        cfg
    }

    pub(super) async fn save_tree(
        pool: &SqlitePool,
        tree: &str,
        root: &Path,
        branches: Vec<Branch>,
    ) {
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

    pub(super) fn ended(name: &str, state: &str, key: &str, at: &str) -> Branch {
        let mut branch = Branch::new(name, &[], "core", None);
        branch.state = state.to_owned();
        branch.git_branch = Some(open::git_branch_name("t1", name));
        branch.extra.insert(key.to_owned(), json!(at));
        branch
    }

    pub(super) fn live(name: &str) -> Branch {
        let mut branch = Branch::new(name, &[], "core", None);
        branch.state = "building".to_owned();
        branch
    }

    /// Registers a branch target under `dev_home/cargo-target/<leaf>` with one file in it.
    pub(super) async fn target_site(
        pool: &SqlitePool,
        dev_home: &Path,
        tree: &str,
        name: &str,
    ) -> SiteRow {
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

    pub(super) async fn actions(pool: &SqlitePool) -> Vec<(Option<String>, Option<String>)> {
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

        let report = pass(&pool, &cfg(), data.path(), home.path(), now, false)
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
    async fn a_gone_trees_target_goes_at_once_and_a_live_trees_stays() {
        let pool = crate::testdb::fresh_pool().await;
        let home = tempfile::tempdir().unwrap();
        let data = tempfile::tempdir().unwrap();
        save_tree(&pool, "t1", home.path(), vec![live("a")]).await;
        let mut sites = Vec::new();
        for tree in ["t1", "gone"] {
            let dir = tree_target::root_dir(home.path()).join(tree);
            fs::create_dir_all(dir.join("a")).unwrap();
            fs::write(dir.join("a").join("artifact.bin"), b"x").unwrap();
            let spec = SiteSpec {
                kind: SiteKind::TreeTarget,
                path: dir,
                project_id: None,
                owner: Owner {
                    kind: OwnerKind::Tree,
                    id: Some(tree.to_owned()),
                },
                created_by: Creator::Nucleos,
                cap_bytes: None,
                retention: SiteKind::TreeTarget.default_retention(),
            };
            let id = ledger::register(&pool, &spec, 0).await.unwrap();
            sites.push(ledger::get(&pool, id).await.unwrap().unwrap());
        }

        // The stock config, whose age hold must not apply to a tree target just written.
        let report = pass(
            &pool,
            &ResourceConfig::defaults(),
            data.path(),
            home.path(),
            secs(&stamp_now()),
            false,
        )
        .await
        .unwrap();

        assert_eq!(report.deleted, vec![PathBuf::from(&sites[1].path)]);
        assert!(Path::new(&sites[0].path).exists());
        assert!(!Path::new(&sites[1].path).exists());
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
            false,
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
            false,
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
            false,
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

        let report = pass(&pool, &cfg(), data.path(), home.path(), now, false)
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
        pass(&pool, &cfg(), data.path(), home.path(), now + 300, false)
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
            false,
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

        let report = pass(&pool, &cfg(), data.path(), home.path(), 0, false)
            .await
            .unwrap();

        assert_eq!(report.pruned, before);
    }

    #[tokio::test]
    async fn a_target_is_kept_at_59_minutes_and_deleted_at_61() {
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
        let at = secs(&merged_at);

        let early = pass(&pool, &cfg(), data.path(), home.path(), at + 59 * 60, false)
            .await
            .unwrap();
        assert!(early.deleted.is_empty());
        assert!(Path::new(&site.path).exists());

        let late = pass(&pool, &cfg(), data.path(), home.path(), at + 61 * 60, false)
            .await
            .unwrap();
        assert_eq!(late.deleted, vec![PathBuf::from(&site.path)]);
        assert!(!Path::new(&site.path).exists());
    }

    #[tokio::test]
    async fn target_of_an_abandoned_tree_is_deleted_too() {
        let pool = crate::testdb::fresh_pool().await;
        let home = tempfile::tempdir().unwrap();
        let data = tempfile::tempdir().unwrap();
        // Both branches are still moving; only the tree's own end retires them.
        save_tree(&pool, "t1", home.path(), vec![live("a"), live("b")]).await;
        let finished_at = stamp_now();
        sqlx::query("UPDATE tree_jobs SET state = ?1, updated_at = ?2 WHERE id = 't1'")
            .bind(crate::tree_job::model::JOB_TERMINAL_STATE)
            .bind(&finished_at)
            .execute(&pool)
            .await
            .unwrap();
        let a = target_site(&pool, home.path(), "t1", "a").await;
        let b = target_site(&pool, home.path(), "t1", "b").await;

        let report = pass(
            &pool,
            &cfg(),
            data.path(),
            home.path(),
            secs(&finished_at) + HOUR + 1,
            false,
        )
        .await
        .unwrap();

        assert_eq!(report.deleted.len(), 2);
        assert!(!Path::new(&a.path).exists());
        assert!(!Path::new(&b.path).exists());
    }

    #[tokio::test]
    async fn orphan_target_waits_24h_of_absence() {
        let pool = crate::testdb::fresh_pool().await;
        let home = tempfile::tempdir().unwrap();
        let data = tempfile::tempdir().unwrap();
        // No tree knows this branch: the owner is missing from the moment the site was last used.
        let site = target_site(&pool, home.path(), "gone", "x").await;
        let seen = secs(&stamp_now());
        sqlx::query("UPDATE write_sites SET last_used_at = ?1 WHERE id = ?2")
            .bind(seen)
            .bind(site.id)
            .execute(&pool)
            .await
            .unwrap();

        let early = pass(
            &pool,
            &cfg(),
            data.path(),
            home.path(),
            seen + 23 * HOUR,
            false,
        )
        .await
        .unwrap();
        assert!(early.deleted.is_empty());
        assert!(Path::new(&site.path).exists());

        let late = pass(
            &pool,
            &cfg(),
            data.path(),
            home.path(),
            seen + 24 * HOUR + 1,
            false,
        )
        .await
        .unwrap();
        assert_eq!(late.deleted, vec![PathBuf::from(&site.path)]);
        assert!(!Path::new(&site.path).exists());
    }

    #[tokio::test]
    async fn target_in_worktree_goes_when_the_item_ends_but_checkout_stays() {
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
        let checkout = home.path().join(TREES_MARKER).join("item-1");
        let target = checkout.join(TARGET_DIR_NAME);
        fs::create_dir_all(&target).unwrap();
        fs::write(target.join("artifact.bin"), b"x").unwrap();
        fs::write(checkout.join("lib.rs"), b"work").unwrap();
        register(&pool, SiteKind::TargetInWorktree, &target, "t1", "a").await;

        let report = pass(
            &pool,
            &cfg(),
            data.path(),
            home.path(),
            secs(&merged_at) + HOUR + 1,
            false,
        )
        .await
        .unwrap();

        assert_eq!(report.deleted, vec![target.clone()]);
        assert!(!target.exists());
        assert!(checkout.join("lib.rs").exists());
    }

    #[tokio::test]
    async fn dry_run_reports_without_deleting() {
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

        let report = pass(
            &pool,
            &cfg(),
            data.path(),
            home.path(),
            secs(&merged_at) + HOUR + 1,
            true,
        )
        .await
        .unwrap();

        assert_eq!(report.would_delete, vec![PathBuf::from(&site.path)]);
        assert!(report.deleted.is_empty());
        assert_eq!(report.bytes_freed, 0);
        assert!(Path::new(&site.path).join("artifact.bin").exists());
        assert!(actions(&pool).await.is_empty());
        let row = ledger::get(&pool, site.id).await.unwrap().unwrap();
        assert_eq!(row.state, site.state);
        assert_eq!(row.reclaim_at, site.reclaim_at);
        assert_eq!(row.held_reason, site.held_reason);
    }

    #[tokio::test]
    async fn a_skipped_site_writes_a_skip_action_row() {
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
        // A due target that does not sit under `<dev home>/cargo-target`: the fence holds it.
        let stray = home
            .path()
            .join("elsewhere")
            .join(open::dir_leaf("t1", "a"));
        fs::create_dir_all(&stray).unwrap();
        let site = register(&pool, SiteKind::CargoTargetBranch, &stray, "t1", "a").await;

        let report = pass(
            &pool,
            &cfg(),
            data.path(),
            home.path(),
            secs(&merged_at) + HOUR + 1,
            false,
        )
        .await
        .unwrap();

        assert!(report.deleted.is_empty());
        assert!(stray.exists());
        assert_eq!(
            report.skipped,
            vec![(stray.clone(), "outside_fence".to_owned())]
        );
        assert_eq!(
            actions(&pool).await,
            vec![(
                // The ledger stores paths with forward slashes on every platform.
                Some(stray.to_string_lossy().replace('\\', "/")),
                Some("skipped:outside_fence".to_owned())
            )]
        );
        let row = ledger::get(&pool, site.id).await.unwrap().unwrap();
        assert_eq!(row.held_reason.as_deref(), Some("outside_fence"));
    }

    #[tokio::test]
    async fn observed_kinds_are_not_touched() {
        let pool = crate::testdb::fresh_pool().await;
        let home = tempfile::tempdir().unwrap();
        let data = tempfile::tempdir().unwrap();
        let pool_dir = home.path().join(".cargo-target-pool-1");
        fs::create_dir_all(&pool_dir).unwrap();
        let site = register(&pool, SiteKind::TargetPool, &pool_dir, "t1", "a").await;

        let report = pass(&pool, &cfg(), data.path(), home.path(), 1 << 40, false)
            .await
            .unwrap();

        assert!(report.deleted.is_empty());
        assert!(pool_dir.exists());
        let row = ledger::get(&pool, site.id).await.unwrap().unwrap();
        assert_eq!(row.state, site.state);
    }
}

#[cfg(test)]
mod caps_tests {
    use super::caps::{CapBreach, CapScope, SiteUsage, over_cap};
    use super::tests::{HOUR, actions, cfg, ended, live, save_tree, secs, stamp_now, target_site};
    use super::*;

    const GIB: u64 = 1 << 30;
    const KIND: SiteKind = SiteKind::CargoTargetBranch;

    /// Fakes what the sizer would have measured, and when the site was last written.
    async fn seed(pool: &SqlitePool, site: &SiteRow, gib: u64, last_used_at: i64) {
        let bytes = i64::try_from(gib * GIB).unwrap();
        ledger::set_size(pool, site.id, bytes, 0).await.unwrap();
        sqlx::query("UPDATE write_sites SET last_used_at = ?1 WHERE id = ?2")
            .bind(last_used_at)
            .bind(site.id)
            .execute(pool)
            .await
            .unwrap();
    }

    #[test]
    fn over_cap_reports_each_scope_above_its_cap() {
        let caps = cap_table(&ResourceConfig::defaults());
        let usage = |id, kind, project: &str, gib: u64| SiteUsage {
            id,
            kind,
            project: Some(project.to_owned()),
            bytes: gib * GIB,
        };
        let sites = [
            usage(1, KIND, "p", 26),
            usage(2, SiteKind::WorktreeBranch, "p", 40),
            usage(3, SiteKind::WorktreeBranch, "p", 30),
            usage(4, SiteKind::WorktreeBranch, "q", 59),
            usage(5, SiteKind::Db, "p", 500),
        ];

        assert_eq!(
            over_cap(&sites, &caps),
            vec![
                CapBreach {
                    kind: KIND,
                    scope: CapScope::Site(1),
                    bytes: 26 * GIB,
                    cap: 25 * GIB,
                },
                CapBreach {
                    kind: SiteKind::WorktreeBranch,
                    scope: CapScope::Project(Some("p".to_owned())),
                    bytes: 70 * GIB,
                    cap: 60 * GIB,
                },
            ]
        );
    }

    #[tokio::test]
    async fn kind_total_over_cap_evicts_eligible_sites_oldest_first() {
        let pool = crate::testdb::fresh_pool().await;
        let tmp = tempfile::tempdir().unwrap();
        let (root, dev_home) = (tmp.path().join("repo"), tmp.path().join("dev"));
        let stamp = stamp_now();
        let branches = ["new", "old", "mid"]
            .map(|name| ended(name, "merged", "merged_at", &stamp))
            .to_vec();
        save_tree(&pool, "t1", &root, branches).await;
        let new = target_site(&pool, &dev_home, "t1", "new").await;
        let old = target_site(&pool, &dev_home, "t1", "old").await;
        let mid = target_site(&pool, &dev_home, "t1", "mid").await;
        seed(&pool, &new, 20, 3000).await;
        seed(&pool, &old, 20, 1000).await;
        seed(&pool, &mid, 20, 2000).await;
        let mut caps = CapTable::default();
        caps.global.insert(KIND, 25 * GIB);
        let now = secs(&stamp) + HOUR + 1;

        let dry = enforce_caps(&pool, &cfg(), &caps, &dev_home, now, true)
            .await
            .unwrap();
        let would = |site: &SiteRow| CapAction::WouldEvict {
            path: PathBuf::from(&site.path),
            bytes: 20 * GIB,
        };
        assert_eq!(dry, vec![would(&old), would(&mid)]);
        assert!(Path::new(&old.path).exists() && Path::new(&mid.path).exists());
        assert!(actions(&pool).await.is_empty());

        let done = enforce_caps(&pool, &cfg(), &caps, &dev_home, now, false)
            .await
            .unwrap();
        let evicted = |site: &SiteRow| CapAction::Evicted {
            path: PathBuf::from(&site.path),
            bytes_freed: 20 * GIB,
        };
        assert_eq!(done, vec![evicted(&old), evicted(&mid)]);
        assert!(!Path::new(&old.path).exists() && !Path::new(&mid.path).exists());
        assert!(Path::new(&new.path).exists());
    }

    #[tokio::test]
    async fn cap_never_evicts_a_live_or_unproven_site_it_records_a_breach() {
        let pool = crate::testdb::fresh_pool().await;
        let tmp = tempfile::tempdir().unwrap();
        let (root, dev_home) = (tmp.path().join("repo"), tmp.path().join("dev"));
        save_tree(&pool, "t1", &root, vec![live("busy")]).await;
        let busy = target_site(&pool, &dev_home, "t1", "busy").await;
        let unproven = target_site(&pool, &dev_home, "gone", "x").await;
        let now = secs(&stamp_now()) + HOUR + 1;
        seed(&pool, &busy, 20, now - HOUR).await;
        seed(&pool, &unproven, 20, now - HOUR).await;
        let mut caps = CapTable::default();
        caps.per_site.insert(KIND, 15 * GIB);
        caps.global.insert(KIND, 25 * GIB);

        let done = enforce_caps(&pool, &cfg(), &caps, &dev_home, now, false)
            .await
            .unwrap();

        let breach = |scope, gib: u64, cap: u64| CapBreach {
            kind: KIND,
            scope,
            bytes: gib * GIB,
            cap: cap * GIB,
        };
        assert_eq!(
            done,
            vec![
                CapAction::Warn(breach(CapScope::Site(busy.id), 20, 15)),
                CapAction::Breach(breach(CapScope::Site(unproven.id), 20, 15)),
                CapAction::Breach(breach(CapScope::Global, 40, 25)),
            ]
        );
        assert!(Path::new(&busy.path).join("artifact.bin").exists());
        assert!(Path::new(&unproven.path).join("artifact.bin").exists());
        let recorded = vec![
            (Some(unproven.path.clone()), Some("breach".to_owned())),
            (
                Some("cargo_target_branch:global".to_owned()),
                Some("breach".to_owned()),
            ),
        ];
        assert_eq!(actions(&pool).await, recorded);
        let breaches: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM resource_actions WHERE action = 'cap_breach'")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(breaches, 2);

        // A breach that lasts is not recorded again by the next pass.
        enforce_caps(&pool, &cfg(), &caps, &dev_home, now + 300, false)
            .await
            .unwrap();
        assert_eq!(actions(&pool).await, recorded);
    }

    #[tokio::test]
    async fn no_kind_is_over_cap_after_one_pass() {
        let pool = crate::testdb::fresh_pool().await;
        let tmp = tempfile::tempdir().unwrap();
        let (root, dev_home) = (tmp.path().join("repo"), tmp.path().join("dev"));
        let stamp = stamp_now();
        let names: Vec<String> = (0..13).map(|i| format!("b{i}")).collect();
        let branches = names
            .iter()
            .map(|name| ended(name, "merged", "merged_at", &stamp))
            .collect();
        save_tree(&pool, "t1", &root, branches).await;
        for name in &names {
            let site = target_site(&pool, &dev_home, "t1", name).await;
            seed(&pool, &site, 10, 0).await;
        }
        let cfg = cfg();
        let now = secs(&stamp) + HOUR + 1;

        pass(&pool, &cfg, tmp.path(), &dev_home, now, false)
            .await
            .unwrap();

        let filter = SiteFilter {
            kind: Some(KIND),
            ..SiteFilter::default()
        };
        let left: Vec<SiteUsage> = ledger::list(&pool, &filter, LIST_LIMIT)
            .await
            .unwrap()
            .into_iter()
            .filter(|site| site.state != SiteState::Gone)
            .map(|site| SiteUsage {
                id: site.id,
                kind: site.kind,
                project: site.project_id,
                bytes: site.bytes_last.unwrap_or(0) as u64,
            })
            .collect();
        assert_eq!(over_cap(&left, &cap_table(&cfg)), Vec::new());
    }
}
