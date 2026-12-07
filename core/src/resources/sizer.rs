//! Measures how much each write site occupies.
//!
//! Metadata only (no file reads), resumable by cursor, and links are never entered.

use crate::resources::kinds::{SiteKind, SiteState};
use crate::resources::ledger::{self, SiteFilter, SiteRow};
use crate::resources::samples_db;
use sqlx::SqlitePool;
use std::collections::HashMap;
use std::path::{Path, PathBuf};

/// Files visited per tick before the walk yields.
pub const FILES_PER_TICK: usize = 50_000;

/// A full re-walk happens every this many cycles regardless of the heuristic.
pub const FULL_WALK_EVERY: u32 = 12;

/// Where a walk stopped: the directories still to visit and the running totals.
#[derive(Debug, Clone, Default)]
pub struct SizeCursor {
    stack: Vec<PathBuf>,
    bytes: u64,
    files: u64,
    links: Vec<PathBuf>,
}

/// The outcome of one step. Totals are cumulative across the steps of one walk.
#[derive(Debug, Clone, Default)]
pub struct SizeResult {
    pub bytes: u64,
    pub files: u64,
    pub done: bool,
    pub links: Vec<PathBuf>,
}

/// What a previous walk saw, for the "nothing changed" heuristic.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SiteSizeMemo {
    pub root_mtime_secs: i64,
    pub entries: u64,
    pub cycles_since_full: u32,
}

#[cfg(windows)]
fn is_link(meta: &std::fs::Metadata) -> bool {
    use std::os::windows::fs::MetadataExt;
    const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
    meta.file_type().is_symlink() || meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
}

#[cfg(not(windows))]
fn is_link(meta: &std::fs::Metadata) -> bool {
    meta.file_type().is_symlink()
}

/// The cursor of a fresh walk, or the whole answer when `root` is not a plain directory:
/// a file counts itself, a link is listed and never entered, a missing root is empty.
fn start(root: &Path) -> Result<SizeCursor, SizeResult> {
    let mut single = SizeResult {
        done: true,
        ..SizeResult::default()
    };
    let Ok(meta) = std::fs::symlink_metadata(root) else {
        return Err(single);
    };
    if is_link(&meta) {
        single.links.push(root.to_path_buf());
        return Err(single);
    }
    if !meta.is_dir() {
        single.bytes = meta.len();
        single.files = 1;
        return Err(single);
    }
    Ok(SizeCursor {
        stack: vec![root.to_path_buf()],
        ..SizeCursor::default()
    })
}

/// Walk up to `budget` entries below `root`, resuming from `cursor`.
///
/// Symlinks and junctions add no bytes and are listed in `links`; a link target is sized only
/// through its own site.
pub fn size_step(
    root: &Path,
    cursor: Option<SizeCursor>,
    budget: usize,
) -> (SizeResult, Option<SizeCursor>) {
    let (result, next, _) = counted_step(root, cursor, budget);
    (result, next)
}

/// `size_step` that also answers how many entries this step visited.
fn counted_step(
    root: &Path,
    cursor: Option<SizeCursor>,
    budget: usize,
) -> (SizeResult, Option<SizeCursor>, usize) {
    let mut cur = match cursor {
        Some(cur) => cur,
        None => match start(root) {
            Ok(cur) => cur,
            Err(single) => return (single, None, 1),
        },
    };
    let mut seen = 0usize;
    while seen < budget {
        let Some(dir) = cur.stack.pop() else { break };
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            seen += 1;
            let path = entry.path();
            let Ok(meta) = std::fs::symlink_metadata(&path) else {
                continue;
            };
            if is_link(&meta) {
                cur.links.push(path);
            } else if meta.is_dir() {
                cur.stack.push(path);
            } else {
                cur.files += 1;
                cur.bytes += meta.len();
            }
        }
    }
    let done = cur.stack.is_empty();
    let result = SizeResult {
        bytes: cur.bytes,
        files: cur.files,
        done,
        links: cur.links.clone(),
    };
    (result, if done { None } else { Some(cur) }, seen)
}

fn root_stamp(root: &Path) -> Option<(i64, u64)> {
    let meta = std::fs::symlink_metadata(root).ok()?;
    let mtime = meta
        .modified()
        .ok()?
        .duration_since(std::time::UNIX_EPOCH)
        .ok()?
        .as_secs() as i64;
    let entries = std::fs::read_dir(root).ok()?.count() as u64;
    Some((mtime, entries))
}

/// Records what a just-finished full walk of `root` looked like.
pub fn memo_for(root: &Path) -> Option<SiteSizeMemo> {
    let (root_mtime_secs, entries) = root_stamp(root)?;
    Some(SiteSizeMemo {
        root_mtime_secs,
        entries,
        cycles_since_full: 0,
    })
}

/// True when the root's mtime and entry count match the memo and a full re-walk is not yet due.
pub fn unchanged_since(root: &Path, last: &SiteSizeMemo) -> bool {
    if last.cycles_since_full + 1 >= FULL_WALK_EVERY {
        return false;
    }
    root_stamp(root) == Some((last.root_mtime_secs, last.entries))
}

/// Seconds between two sizings of a site: small sites are re-sized often, big ones rarely.
pub fn cadence_secs(kind: SiteKind, bytes: u64) -> u64 {
    const GIB: u64 = 1 << 30;
    let base = match bytes {
        b if b < GIB => 300,
        b if b < 10 * GIB => 900,
        _ => 3600,
    };
    // Fast-churning kinds never wait longer than 15 minutes.
    let capped = match kind {
        SiteKind::Scratch | SiteKind::StagedBin => base.min(900),
        _ => base,
    };
    capped.clamp(300, 3600)
}

/// Per-site progress the sizer keeps between ticks (in memory only: a restart re-walks).
#[derive(Debug, Default)]
pub struct SizerMemo {
    sites: HashMap<i64, SiteProgress>,
}

#[derive(Debug, Default)]
struct SiteProgress {
    cursor: Option<SizeCursor>,
    last: Option<SiteSizeMemo>,
}

fn is_due(row: &SiteRow, now: i64, in_progress: bool) -> bool {
    if in_progress {
        return true;
    }
    let Some(sized_at) = row.sized_at else {
        return true;
    };
    let bytes = u64::try_from(row.bytes_last.unwrap_or(0)).unwrap_or(0);
    now - sized_at >= cadence_secs(row.kind, bytes) as i64
}

fn as_i64(n: u64) -> i64 {
    i64::try_from(n).unwrap_or(i64::MAX)
}

/// Sizes the sites that are due, spending at most `FILES_PER_TICK` entries in total. A walk that
/// runs out of budget resumes on the next call. Returns how many sites got a new size.
pub async fn size_due_sites(
    pool: &SqlitePool,
    samples: &SqlitePool,
    now: i64,
    memo: &mut SizerMemo,
) -> sqlx::Result<usize> {
    let rows = ledger::list(pool, &SiteFilter::default(), i64::MAX).await?;
    let live_ids: std::collections::HashSet<i64> = rows.iter().map(|r| r.id).collect();
    memo.sites.retain(|id, _| live_ids.contains(id));
    let mut budget = FILES_PER_TICK;
    let mut sized = 0usize;
    for row in rows {
        if budget == 0 {
            break;
        }
        if matches!(row.state, SiteState::Gone | SiteState::Reclaiming) {
            continue;
        }
        let progress = memo.sites.entry(row.id).or_default();
        if !is_due(&row, now, progress.cursor.is_some()) {
            continue;
        }
        let root = PathBuf::from(&row.path);
        if std::fs::symlink_metadata(&root).is_err() {
            // Reconciliation marks a vanished site gone; nothing to measure.
            progress.cursor = None;
            continue;
        }
        if progress.cursor.is_none() {
            if let Some(last) = progress.last.as_mut() {
                if unchanged_since(&root, last) {
                    last.cycles_since_full += 1;
                    ledger::set_size(pool, row.id, row.bytes_last.unwrap_or(0), now).await?;
                    sized += 1;
                    continue;
                }
            }
        }
        let (res, next, seen) = counted_step(&root, progress.cursor.take(), budget);
        budget = budget.saturating_sub(seen.max(1));
        if !res.done {
            progress.cursor = next;
            continue;
        }
        progress.last = memo_for(&root);
        ledger::set_size(pool, row.id, as_i64(res.bytes), now).await?;
        samples_db::add_sample(samples, row.id, now, as_i64(res.bytes), as_i64(res.files)).await?;
        sized += 1;
    }
    Ok(sized)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tree(files: usize) -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        for i in 0..files {
            let sub = dir.path().join(format!("d{}", i % 3));
            std::fs::create_dir_all(&sub).unwrap();
            std::fs::write(sub.join(format!("f{i}")), vec![0u8; 10]).unwrap();
        }
        dir
    }

    fn walk_all(root: &Path, budget: usize) -> (SizeResult, usize) {
        let mut cursor = None;
        let mut calls = 0;
        loop {
            let (res, next) = size_step(root, cursor, budget);
            calls += 1;
            if res.done {
                return (res, calls);
            }
            cursor = next;
        }
    }

    #[test]
    fn size_step_counts_bytes_and_files() {
        let dir = tree(10);
        let (res, next) = size_step(dir.path(), None, FILES_PER_TICK);
        assert!(res.done && next.is_none());
        assert_eq!((res.bytes, res.files), (100, 10));
    }

    #[test]
    fn budget_splits_a_walk_across_ticks_and_resumes() {
        let dir = tree(10);
        let (whole, _) = walk_all(dir.path(), FILES_PER_TICK);
        let (split, calls) = walk_all(dir.path(), 3);
        assert!(calls > 1);
        assert_eq!((split.bytes, split.files), (whole.bytes, whole.files));
    }

    #[test]
    fn sizer_counts_a_junction_target_once() {
        let outer = tempfile::tempdir().unwrap();
        let target = outer.path().join("target_site");
        std::fs::create_dir_all(&target).unwrap();
        std::fs::write(target.join("big"), vec![0u8; 100]).unwrap();
        let site = outer.path().join("site");
        std::fs::create_dir_all(&site).unwrap();
        let link = site.join("link");
        #[cfg(windows)]
        {
            let status = std::process::Command::new("cmd")
                .args(["/c", "mklink", "/J"])
                .arg(&link)
                .arg(&target)
                .output()
                .unwrap();
            assert!(status.status.success());
        }
        #[cfg(not(windows))]
        std::os::unix::fs::symlink(&target, &link).unwrap();

        let (own, _) = size_step(&site, None, FILES_PER_TICK);
        assert_eq!(own.bytes, 0, "a link adds nothing to the site holding it");
        assert_eq!(own.links, vec![link]);
        let (target_size, _) = size_step(&target, None, FILES_PER_TICK);
        assert_eq!(target_size.bytes, 100);
    }

    #[test]
    fn unchanged_root_skips_the_walk() {
        let dir = tree(4);
        let memo = memo_for(dir.path()).unwrap();
        assert!(unchanged_since(dir.path(), &memo));
        std::fs::write(dir.path().join("new"), b"x").unwrap();
        assert!(!unchanged_since(dir.path(), &memo));
        let stale = SiteSizeMemo {
            cycles_since_full: FULL_WALK_EVERY - 1,
            ..memo
        };
        assert!(
            !unchanged_since(dir.path(), &stale),
            "the 12th cycle re-walks"
        );
    }

    #[test]
    fn cadence_is_bounded_between_5_and_60_minutes() {
        for kind in [SiteKind::Scratch, SiteKind::CargoTargetBranch, SiteKind::Db] {
            for bytes in [0, 1 << 20, 5 << 30, 500 << 30] {
                let c = cadence_secs(kind, bytes);
                assert!((300..=3600).contains(&c));
            }
        }
    }

    #[test]
    fn a_file_site_counts_itself() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("nucleos.db");
        std::fs::write(&file, vec![0u8; 7]).unwrap();
        let (res, next) = size_step(&file, None, FILES_PER_TICK);
        assert!(res.done && next.is_none());
        assert_eq!((res.bytes, res.files), (7, 1));
    }

    #[tokio::test]
    async fn size_due_sites_records_size_and_sample_then_waits_for_cadence() {
        use crate::resources::kinds::{Creator, Owner, OwnerKind, SiteSpec};
        let pool = crate::testdb::fresh_pool().await;
        let data = tempfile::tempdir().unwrap();
        let samples = samples_db::open(data.path()).await.unwrap();
        let site = tree(10);
        let spec = SiteSpec {
            kind: SiteKind::Scratch,
            path: site.path().to_path_buf(),
            project_id: None,
            owner: Owner {
                kind: OwnerKind::System,
                id: None,
            },
            created_by: Creator::Nucleos,
            cap_bytes: None,
            retention: SiteKind::Scratch.default_retention(),
        };
        let id = ledger::register(&pool, &spec, 1_000).await.unwrap();
        let mut memo = SizerMemo::default();

        let n = size_due_sites(&pool, &samples, 1_000, &mut memo)
            .await
            .unwrap();
        assert_eq!(n, 1);
        let row = ledger::get(&pool, id).await.unwrap().unwrap();
        assert_eq!(row.bytes_last, Some(100));
        let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM write_site_samples")
            .fetch_one(&samples)
            .await
            .unwrap();
        assert_eq!(count, 1);

        let again = size_due_sites(&pool, &samples, 1_010, &mut memo)
            .await
            .unwrap();
        assert_eq!(again, 0, "not due before its cadence");
        samples.close().await;
    }
}
