//! Compares the managed roots on disk with the ledger.
//!
//! Scans one level below each managed root (never walks files: the sizer does), registers what
//! it recognises, records the rest as `Unclassified` orphans and marks vanished rows `Gone`.

use crate::resources::kinds::{Creator, Owner, OwnerKind, SiteKind, SiteSpec, SiteState};
use crate::resources::ledger::{self, SiteFilter};
use crate::tree_job::tree_target::TREE_TARGETS_DIR;
use sqlx::SqlitePool;
use std::collections::BTreeMap;
use std::path::{Component, Path, PathBuf};

/// What one reconciliation pass did and saw.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ReconcileReport {
    pub registered: usize,
    pub gone: usize,
    pub unclassified_bytes: u64,
    pub managed_bytes: u64,
}

/// The directories whose children are managed.
#[derive(Debug, Clone)]
pub struct ManagedRoots {
    pub dev_home: PathBuf,
    pub data_dir: PathBuf,
    pub project_roots: Vec<PathBuf>,
}

fn owner(kind: OwnerKind, id: Option<&str>) -> Owner {
    Owner {
        kind,
        id: id.map(str::to_string),
    }
}

fn names(path: &Path) -> Vec<String> {
    path.components()
        .filter_map(|c| match c {
            Component::Normal(s) => Some(s.to_string_lossy().into_owned()),
            _ => None,
        })
        .collect()
}

/// A local equivalent of `worktree::gc::owner_from_dir_name` (that one is private to its module).
/// Nothing here splits on `.`: `job-5.artifacts` is not job 5.
fn owner_from_dir_name(name: &str) -> Option<Owner> {
    for (prefix, kind) in [
        ("run-", OwnerKind::Run),
        ("job-", OwnerKind::Job),
        ("item-", OwnerKind::Item),
    ] {
        if let Some(rest) = name.strip_prefix(prefix) {
            return rest.parse::<i64>().ok().map(|_| owner(kind, Some(rest)));
        }
    }
    None
}

/// What `rel` (the components below a root) is, by path pattern alone.
fn classify_below(rel: &[String], base: &[(&str, SiteKind)]) -> Option<SiteKind> {
    let first = rel.first()?;
    base.iter()
        .find(|(n, _)| first.eq_ignore_ascii_case(n))
        .map(|(_, k)| *k)
}

/// Classifies `path` by pattern: `None` when it matches no inventory row.
pub fn classify_path(roots: &ManagedRoots, path: &Path) -> Option<(SiteKind, Owner)> {
    let system = || owner(OwnerKind::System, None);
    let shared = || owner(OwnerKind::ToolShared, None);

    // Tree worktrees: `<parent>/.nucleos-trees/<proj>/{run|job|item}-N[/target]`.
    let all = names(path);
    if let Some(i) = all.iter().position(|n| n == ".nucleos-trees") {
        let tail = &all[i + 1..];
        if tail.len() == 2 {
            let o = owner_from_dir_name(&tail[1])?;
            return Some((SiteKind::WorktreeRun, o));
        }
        if tail.len() == 3 && tail[2] == "target" {
            let o = owner_from_dir_name(&tail[1])?;
            return Some((SiteKind::TargetInWorktree, o));
        }
        return None;
    }

    if let Ok(rel) = path.strip_prefix(&roots.dev_home) {
        let rel = names(rel);
        let first = rel.first()?;
        let k = |kind| Some((kind, system()));
        if first.eq_ignore_ascii_case("cargo-target") {
            return match rel.len() {
                2 => Some((
                    SiteKind::CargoTargetBranch,
                    owner(OwnerKind::Branch, Some(&rel[1])),
                )),
                _ => None,
            };
        }
        if first.eq_ignore_ascii_case(TREE_TARGETS_DIR) {
            return match rel.len() {
                2 => Some((SiteKind::TreeTarget, owner(OwnerKind::Tree, Some(&rel[1])))),
                _ => None,
            };
        }
        if first.starts_with(".cargo-target-pool-") && rel.len() == 1 {
            return k(SiteKind::TargetPool);
        }
        if first.eq_ignore_ascii_case("run") {
            return match rel.len() {
                1 => k(SiteKind::StagedBin),
                3 if rel[1].eq_ignore_ascii_case("broker") => k(SiteKind::StagedBin),
                _ => None,
            };
        }
        if first.eq_ignore_ascii_case("scratch") && rel.len() == 2 {
            return k(SiteKind::Scratch);
        }
        if first.eq_ignore_ascii_case("archive") && rel.len() == 1 {
            return k(SiteKind::Archive);
        }
        if first.eq_ignore_ascii_case("caches") && rel.len() == 2 {
            return Some((SiteKind::ToolCache, shared()));
        }
        // The shared sccache before relocation lived straight under the dev home.
        if first.eq_ignore_ascii_case("sccache") && rel.len() == 1 {
            return Some((SiteKind::ToolCache, shared()));
        }
        return None;
    }

    if let Ok(rel) = path.strip_prefix(&roots.data_dir) {
        let rel = names(rel);
        let table = [
            ("nucleos.db", SiteKind::Db),
            ("transcripts", SiteKind::Transcript),
            ("logs", SiteKind::Log),
            ("backups", SiteKind::Backup),
            ("browsers", SiteKind::BrowserInstall),
        ];
        if rel.len() == 1 {
            // The SQLite side files (`-wal`, `-shm`) and `resources.db` are database bytes too.
            let lower = rel[0].to_ascii_lowercase();
            if lower.starts_with("nucleos.db") || lower.starts_with("resources.db") {
                return Some((SiteKind::Db, system()));
            }
            return classify_below(&rel, &table).map(|k| (k, system()));
        }
        if rel.len() == 2 && rel[0].eq_ignore_ascii_case("run-output") {
            return Some((SiteKind::RunOutput, owner(OwnerKind::Run, Some(&rel[1]))));
        }
        return None;
    }

    for root in &roots.project_roots {
        if let Ok(rel) = path.strip_prefix(root) {
            let rel = names(rel);
            if rel.len() == 3 && rel[0] == ".claude" && rel[1] == "worktrees" {
                return Some((
                    SiteKind::WorktreeBranch,
                    owner(OwnerKind::Branch, Some(&rel[2])),
                ));
            }
            return None;
        }
    }

    // `C:\Projects\.cargo-target*` and friends live outside every managed root.
    let leaf = all.last()?;
    if leaf.starts_with(".cargo-target") {
        return Some((SiteKind::LegacyTarget, system()));
    }
    None
}

/// The directories whose children are candidate sites. `true` means an unrecognised child is
/// recorded as `Unclassified`; `false` (a project's parent directory, which holds the user's
/// own folders) registers only what matches a pattern.
fn containers(roots: &ManagedRoots) -> BTreeMap<PathBuf, bool> {
    let mut out = BTreeMap::new();
    let dev = &roots.dev_home;
    for dir in [
        dev.clone(),
        dev.join("cargo-target"),
        dev.join(TREE_TARGETS_DIR),
        dev.join("run").join("broker"),
        dev.join("scratch"),
        dev.join("caches"),
        roots.data_dir.clone(),
        roots.data_dir.join("run-output"),
    ] {
        out.insert(dir, true);
    }
    for root in &roots.project_roots {
        out.insert(root.join(".claude").join("worktrees"), true);
        let Some(parent) = root.parent() else {
            continue;
        };
        out.entry(parent.to_path_buf()).or_insert(false);
        if let Ok(projects) = std::fs::read_dir(parent.join(".nucleos-trees")) {
            for p in projects.flatten() {
                if p.file_type().is_ok_and(|t| t.is_dir()) {
                    out.insert(p.path(), true);
                }
            }
        }
    }
    out
}

fn children(dir: &Path) -> Vec<(PathBuf, std::fs::Metadata)> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    entries
        .flatten()
        .filter_map(|e| {
            let path = e.path();
            std::fs::symlink_metadata(&path).ok().map(|m| (path, m))
        })
        .collect()
}

fn spec_for(path: &Path, kind: SiteKind, owner: Owner, created_by: Creator) -> SiteSpec {
    SiteSpec {
        kind,
        path: path.to_path_buf(),
        project_id: None,
        owner,
        created_by,
        cap_bytes: kind.default_cap_bytes(),
        retention: kind.default_retention(),
    }
}

/// Registers one candidate and adds its known size to the report.
async fn visit(
    pool: &SqlitePool,
    path: &Path,
    meta: &std::fs::Metadata,
    class: Option<(SiteKind, Owner)>,
    now: i64,
    report: &mut ReconcileReport,
) -> sqlx::Result<()> {
    let existing = ledger::get_by_path(pool, &path.to_string_lossy()).await?;
    // A file's size is metadata; a directory's is whatever the sizer last measured.
    let bytes = if meta.is_file() {
        meta.len()
    } else {
        existing
            .as_ref()
            .and_then(|r| r.bytes_last)
            .and_then(|b| u64::try_from(b).ok())
            .unwrap_or(0)
    };
    report.managed_bytes += bytes;
    // A row registered by its creator keeps its kind, even one no pattern here recognises.
    let known = existing
        .as_ref()
        .is_some_and(|r| r.kind != SiteKind::Unclassified);
    let spec = match class {
        Some((kind, owner)) => spec_for(path, kind, owner, Creator::Nucleos),
        None if known => {
            if let Some(row) = existing.as_ref().filter(|r| r.state == SiteState::Gone) {
                ledger::set_state(pool, row.id, SiteState::Live).await?;
            }
            return Ok(());
        }
        None => {
            report.unclassified_bytes += bytes;
            let owner = Owner {
                kind: OwnerKind::System,
                id: None,
            };
            spec_for(path, SiteKind::Unclassified, owner, Creator::Unknown)
        }
    };
    let id = ledger::register(pool, &spec, now).await?;
    if existing.is_none() {
        report.registered += 1;
    }
    // A new (or reappeared) unknown is an orphan; a known one keeps whatever state it reached.
    let fresh = existing.as_ref().is_none_or(|r| r.state == SiteState::Gone);
    if spec.kind == SiteKind::Unclassified && fresh {
        ledger::set_state(pool, id, SiteState::Orphan).await?;
    }
    Ok(())
}

/// One reconciliation pass over the managed roots.
pub async fn reconcile(
    pool: &SqlitePool,
    roots: &ManagedRoots,
    now: i64,
) -> sqlx::Result<ReconcileReport> {
    let mut report = ReconcileReport::default();
    let boxes = containers(roots);
    for (dir, record_unknown) in &boxes {
        for (path, meta) in children(dir) {
            if boxes.contains_key(&path) {
                continue;
            }
            let class = classify_path(roots, &path);
            if class.is_none() && !*record_unknown {
                continue;
            }
            let is_checkout = matches!(class, Some((SiteKind::WorktreeRun, _)));
            visit(pool, &path, &meta, class, now, &mut report).await?;
            // A `target/` inside a tree checkout is its own site.
            let target = path.join("target");
            if is_checkout && let Ok(tmeta) = std::fs::symlink_metadata(&target) {
                let tclass = classify_path(roots, &target);
                visit(pool, &target, &tmeta, tclass, now, &mut report).await?;
            }
        }
    }
    for row in ledger::list(pool, &SiteFilter::default(), i64::MAX).await? {
        if row.state != SiteState::Gone && std::fs::symlink_metadata(&row.path).is_err() {
            ledger::set_state(pool, row.id, SiteState::Gone).await?;
            report.gone += 1;
        }
    }
    if report.unclassified_bytes.saturating_mul(100) > report.managed_bytes {
        tracing::warn!(
            unclassified = report.unclassified_bytes,
            managed = report.managed_bytes,
            "resources: unclassified bytes exceed 1% of the managed roots"
        );
    }
    Ok(report)
}

/// The distinct project roots the daemon has made worktrees for. A query failure answers empty:
/// the dev home and data dir are still reconciled.
pub async fn project_roots(pool: &SqlitePool) -> Vec<PathBuf> {
    sqlx::query_scalar::<_, String>("SELECT DISTINCT project_root FROM worktrees")
        .fetch_all(pool)
        .await
        .unwrap_or_default()
        .into_iter()
        .map(PathBuf::from)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::resources::kinds::Retention;

    fn roots() -> ManagedRoots {
        ManagedRoots {
            dev_home: PathBuf::from("/dev"),
            data_dir: PathBuf::from("/data"),
            project_roots: vec![PathBuf::from("/proj/nucleos")],
        }
    }

    #[test]
    fn classify_path_covers_every_inventory_row() {
        let cases: &[(&str, SiteKind)] = &[
            ("/dev/cargo-target/leaf-1", SiteKind::CargoTargetBranch),
            ("/dev/tree-target/tree-1", SiteKind::TreeTarget),
            (
                "/proj/nucleos/.claude/worktrees/leaf-1",
                SiteKind::WorktreeBranch,
            ),
            ("/proj/.nucleos-trees/nucleos/run-7", SiteKind::WorktreeRun),
            ("/proj/.nucleos-trees/nucleos/job-8", SiteKind::WorktreeRun),
            ("/proj/.nucleos-trees/nucleos/item-9", SiteKind::WorktreeRun),
            (
                "/proj/.nucleos-trees/nucleos/item-9/target",
                SiteKind::TargetInWorktree,
            ),
            ("/dev/.cargo-target-pool-2", SiteKind::TargetPool),
            ("/dev/run", SiteKind::StagedBin),
            ("/dev/run/broker/20261204", SiteKind::StagedBin),
            ("/dev/scratch/heavy-stall-1.txt", SiteKind::Scratch),
            ("/dev/archive", SiteKind::Archive),
            ("/dev/caches/sccache", SiteKind::ToolCache),
            ("/Projects/.cargo-target", SiteKind::LegacyTarget),
            ("/data/nucleos.db", SiteKind::Db),
            ("/data/run-output/abc", SiteKind::RunOutput),
            ("/data/transcripts", SiteKind::Transcript),
            ("/data/logs", SiteKind::Log),
            ("/data/backups", SiteKind::Backup),
        ];
        for (p, want) in cases {
            let got = classify_path(&roots(), Path::new(p)).map(|(k, _)| k);
            assert_eq!(got, Some(*want), "{p}");
        }
    }

    #[test]
    fn branch_and_run_owners_carry_their_ids() {
        let (_, o) = classify_path(&roots(), Path::new("/dev/cargo-target/leaf-1")).unwrap();
        assert_eq!(
            (o.kind, o.id.as_deref()),
            (OwnerKind::Branch, Some("leaf-1"))
        );
        let (_, o) = classify_path(&roots(), Path::new("/proj/.nucleos-trees/p/job-8")).unwrap();
        assert_eq!((o.kind, o.id.as_deref()), (OwnerKind::Job, Some("8")));
    }

    #[test]
    fn unknown_and_lookalike_names_do_not_classify() {
        assert!(classify_path(&roots(), Path::new("/dev/mystery")).is_none());
        assert!(
            classify_path(
                &roots(),
                Path::new("/proj/.nucleos-trees/p/job-5.artifacts")
            )
            .is_none()
        );
    }

    fn temp_roots(dev: &Path, data: &Path) -> ManagedRoots {
        ManagedRoots {
            dev_home: dev.to_path_buf(),
            data_dir: data.to_path_buf(),
            project_roots: Vec::new(),
        }
    }

    async fn row(pool: &SqlitePool, path: &Path) -> ledger::SiteRow {
        ledger::get_by_path(pool, &path.to_string_lossy())
            .await
            .unwrap()
            .unwrap_or_else(|| panic!("no row for {}", path.display()))
    }

    #[tokio::test]
    async fn unknown_directory_under_a_managed_root_is_unclassified_orphan() {
        let pool = crate::testdb::fresh_pool().await;
        let (dev, data) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let mystery = dev.path().join("mystery");
        std::fs::create_dir(&mystery).unwrap();
        let roots = temp_roots(dev.path(), data.path());

        let report = reconcile(&pool, &roots, 1_000).await.unwrap();
        assert_eq!(report.registered, 1);
        let r = row(&pool, &mystery).await;
        assert_eq!(r.kind, SiteKind::Unclassified);
        assert_eq!(r.state, SiteState::Orphan);
        assert_eq!(r.retention, Retention::Never);
        // A second pass registers nothing new.
        let again = reconcile(&pool, &roots, 2_000).await.unwrap();
        assert_eq!(again.registered, 0);
    }

    #[tokio::test]
    async fn missing_directory_marks_the_row_gone() {
        let pool = crate::testdb::fresh_pool().await;
        let (dev, data) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let archive = dev.path().join("archive");
        std::fs::create_dir(&archive).unwrap();
        let roots = temp_roots(dev.path(), data.path());
        reconcile(&pool, &roots, 1_000).await.unwrap();
        assert_eq!(row(&pool, &archive).await.state, SiteState::Live);

        // The directory vanishes; renaming leaves a sibling the test does not look at.
        std::fs::rename(&archive, data.path().join("moved")).unwrap();
        let report = reconcile(&pool, &roots, 2_000).await.unwrap();
        assert!(report.gone >= 1);
        assert_eq!(row(&pool, &archive).await.state, SiteState::Gone);
    }

    #[tokio::test]
    async fn the_target_pool_is_registered_observed_and_never_deletable() {
        let pool = crate::testdb::fresh_pool().await;
        let (dev, data) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let slot = dev.path().join(".cargo-target-pool-1");
        std::fs::create_dir(&slot).unwrap();
        reconcile(&pool, &temp_roots(dev.path(), data.path()), 1_000)
            .await
            .unwrap();
        let r = row(&pool, &slot).await;
        assert_eq!(r.kind, SiteKind::TargetPool);
        assert_eq!(r.retention, Retention::Never);
        assert_eq!(r.state, SiteState::Live);
    }

    #[tokio::test]
    async fn unclassified_share_under_one_percent_on_a_classified_tree() {
        let pool = crate::testdb::fresh_pool().await;
        let (dev, data) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let d = dev.path();
        let fill = |dir: PathBuf, bytes: usize| {
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join("blob"), vec![0u8; bytes]).unwrap();
        };
        fill(d.join(".cargo-target-pool-1"), 50_000);
        fill(d.join("cargo-target").join("leaf-1"), 20_000);
        fill(d.join("run"), 5_000);
        fill(d.join("archive"), 5_000);
        fill(d.join("caches").join("sccache"), 10_000);
        fill(d.join("scratch").join("job"), 1_000);
        fill(data.path().join("logs"), 2_000);
        std::fs::write(data.path().join("nucleos.db"), vec![0u8; 4_000]).unwrap();
        std::fs::write(d.join("stray.txt"), b"tiny").unwrap();
        let roots = temp_roots(d, data.path());

        reconcile(&pool, &roots, 1_000).await.unwrap();
        let samples = samples_pool().await;
        let mut memo = crate::resources::sizer::SizerMemo::default();
        crate::resources::sizer::size_due_sites(&pool, &samples.1, 1_000, &mut memo)
            .await
            .unwrap();
        let report = reconcile(&pool, &roots, 2_000).await.unwrap();
        assert!(report.managed_bytes >= 97_000, "{report:?}");
        assert_eq!(report.unclassified_bytes, 4);
        assert!(
            report.unclassified_bytes * 100 <= report.managed_bytes,
            "{report:?}"
        );
    }

    async fn samples_pool() -> (tempfile::TempDir, SqlitePool) {
        let dir = tempfile::tempdir().unwrap();
        let pool = crate::resources::samples_db::open(dir.path())
            .await
            .unwrap();
        (dir, pool)
    }
}
