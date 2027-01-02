//! Prunes the contents of system sites: scratch, stall dumps and staged binaries (spec 7.5 #6, #11).
//!
//! Logs and backups already prune themselves (`logging.rs` rotation, `backup.rs` by count), and
//! `run_output`/`transcript` keep their `prune_logs` deleters, so none of them has a deleter here.
//! Every removal goes through `delete::remove_site`, which never follows a link, and waits for the
//! 10 minute quiet period of 10.1 #4 (checked locally on the entry's mtime: these sites have no
//! owner row, so the owner proof of rule 5 does not apply to them).

use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

use sqlx::SqlitePool;

use crate::resources::reclaim::delete;

const DAY: i64 = 24 * 60 * 60;
/// Scratch entries older than this go.
const SCRATCH_TTL_SECS: i64 = 7 * DAY;
/// `heavy-stall-*.txt` dumps live in scratch and are kept longer.
const DUMP_TTL_SECS: i64 = 14 * DAY;
/// A staged broker stamp not used for this long goes (the newest two are always kept).
const STAGED_TTL_SECS: i64 = DAY;
/// 10.1 #4: nothing written more recently than this is touched.
const MIN_AGE_SECS: i64 = 10 * 60;
/// Newest stamps kept regardless of age: the current one and the previous one.
const STAGED_KEEP: usize = 2;

#[derive(Debug, Default, PartialEq, Eq)]
pub struct PruneReport {
    /// Paths removed, or that a dry run would remove.
    pub deleted: Vec<PathBuf>,
    pub bytes_freed: u64,
    /// Paths a removal failed on, with the error text.
    pub failed: Vec<(PathBuf, String)>,
}

impl PruneReport {
    fn merge(&mut self, other: PruneReport) {
        self.deleted.extend(other.deleted);
        self.failed.extend(other.failed);
        self.bytes_freed += other.bytes_freed;
    }
}

fn mtime_secs(meta: &std::fs::Metadata) -> Option<i64> {
    let since = meta.modified().ok()?.duration_since(UNIX_EPOCH).ok()?;
    i64::try_from(since.as_secs()).ok()
}

/// Bytes below `path` by metadata only; a link counts as itself, never its target.
fn tree_bytes(path: &Path) -> u64 {
    let Ok(meta) = std::fs::symlink_metadata(path) else {
        return 0;
    };
    if crate::central::context::paths::is_link(&meta) || !meta.is_dir() {
        return meta.len();
    }
    std::fs::read_dir(path)
        .map(|entries| {
            entries
                .filter_map(Result::ok)
                .map(|entry| tree_bytes(&entry.path()))
                .sum()
        })
        .unwrap_or(0)
}

async fn remove(path: PathBuf, dry_run: bool, report: &mut PruneReport) {
    let bytes = tree_bytes(&path);
    if dry_run {
        report.deleted.push(path);
        report.bytes_freed += bytes;
        return;
    }
    match delete::remove_site(&path, bytes, &[]).await {
        Ok(done) => {
            report.deleted.push(path);
            report.bytes_freed += done.bytes_freed;
        }
        Err(error) => {
            tracing::warn!(path = %path.display(), %error, "prune could not remove a site");
            report.failed.push((path, error.to_string()));
        }
    }
}

/// An entry is old enough when it is past `ttl` and past the quiet period of 10.1 #4.
fn is_due(mtime: i64, now: i64, ttl: i64) -> bool {
    let age = now.saturating_sub(mtime);
    age > ttl && age >= MIN_AGE_SECS
}

fn is_stall_dump(name: &str) -> bool {
    name.starts_with("heavy-stall-") && name.ends_with(".txt")
}

/// `<dev home>\scratch`: entries older than 7 days go, `heavy-stall-*.txt` dumps at 14 days.
pub async fn prune_scratch(dev_home: &Path, now: i64, dry_run: bool) -> PruneReport {
    let mut report = PruneReport::default();
    let Ok(entries) = std::fs::read_dir(dev_home.join("scratch")) else {
        return report;
    };
    for entry in entries.filter_map(Result::ok) {
        let path = entry.path();
        let Ok(meta) = std::fs::symlink_metadata(&path) else {
            continue;
        };
        let Some(mtime) = mtime_secs(&meta) else {
            continue;
        };
        let ttl = if is_stall_dump(&entry.file_name().to_string_lossy()) {
            DUMP_TTL_SECS
        } else {
            SCRATCH_TTL_SECS
        };
        if is_due(mtime, now, ttl) {
            remove(path, dry_run, &mut report).await;
        }
    }
    report
}

/// Every stamp directory under `<dev home>\run\broker` with its mtime, newest first. Each
/// forwarded broker run touches its stamp, so the newest one is the one in use.
fn staged_stamps(dev_home: &Path) -> Vec<(PathBuf, i64)> {
    let Ok(entries) = std::fs::read_dir(dev_home.join("run").join("broker")) else {
        return Vec::new();
    };
    let mut stamps: Vec<(PathBuf, i64)> = entries
        .filter_map(Result::ok)
        .filter_map(|entry| {
            let name = entry.file_name().to_string_lossy().into_owned();
            // Half-written `.tmp-*` dirs are not stamps; a leftover is the broker's to clean.
            if name.starts_with('.') || name.ends_with(".reclaiming") {
                return None;
            }
            let meta = std::fs::symlink_metadata(entry.path()).ok()?;
            meta.is_dir().then_some(())?;
            Some((entry.path(), mtime_secs(&meta)?))
        })
        .collect();
    stamps.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    stamps
}

/// The stamp the broker is using now: the most recently touched version.
pub fn current_staged_stamp(dev_home: &Path) -> Option<String> {
    let (path, _) = staged_stamps(dev_home).into_iter().next()?;
    Some(path.file_name()?.to_string_lossy().into_owned())
}

/// `<dev home>\run\broker\<stamp>`: keeps the current stamp and the previous one, and removes
/// the others once unused for more than 24 hours. The current stamp is never removed.
pub async fn prune_staged_bin(dev_home: &Path, now: i64, dry_run: bool) -> PruneReport {
    let mut report = PruneReport::default();
    for (path, mtime) in staged_stamps(dev_home).into_iter().skip(STAGED_KEEP) {
        if is_due(mtime, now, STAGED_TTL_SECS) {
            remove(path, dry_run, &mut report).await;
        }
    }
    report
}

/// All the F0 prunes in one call; `reclaim::pass` runs it. `pool` and `data_dir` are reserved for
/// the observed sites (they have no deleter here) and for recording actions in a later phase.
pub async fn run_all(pool: &SqlitePool, data_dir: &Path, dev_home: &Path, now: i64) -> PruneReport {
    let _ = (pool, data_dir);
    let mut report = prune_scratch(dev_home, now, false).await;
    report.merge(prune_staged_bin(dev_home, now, false).await);
    // A crashed earlier delete leaves `*.reclaiming` next to the stamp it was removing.
    delete::resume_reclaiming(&dev_home.join("run").join("broker")).await;
    delete::resume_reclaiming(&dev_home.join("scratch")).await;
    report
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    const NOW: i64 = 2_000_000_000;

    fn age_days(path: &Path, days: i64) {
        age_secs(path, days * DAY);
    }

    fn age_secs(path: &Path, secs: i64) {
        let when = UNIX_EPOCH + Duration::from_secs(u64::try_from(NOW - secs).unwrap());
        let mut options = std::fs::OpenOptions::new();
        // Windows needs write access to set times, and FILE_FLAG_BACKUP_SEMANTICS to open a
        // directory as a handle at all.
        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt;
            options.write(true).custom_flags(0x0200_0000);
        }
        // Unix refuses to open a directory for writing, and the owner can set times without it.
        #[cfg(not(windows))]
        options.read(true);
        let file = options.open(path).unwrap();
        file.set_modified(when).unwrap();
    }

    fn touch(path: &Path) {
        std::fs::write(path, "x").unwrap();
    }

    #[tokio::test]
    async fn scratch_older_than_7_days_goes_dumps_at_14() {
        let home = tempfile::tempdir().unwrap();
        let scratch = home.path().join("scratch");
        std::fs::create_dir(&scratch).unwrap();
        let old = scratch.join("old.txt");
        let fresh = scratch.join("fresh.txt");
        let dump_8d = scratch.join("heavy-stall-1.txt");
        let dump_15d = scratch.join("heavy-stall-2.txt");
        for path in [&old, &fresh, &dump_8d, &dump_15d] {
            touch(path);
        }
        age_days(&old, 8);
        age_days(&fresh, 6);
        age_days(&dump_8d, 8);
        age_days(&dump_15d, 15);

        let report = prune_scratch(home.path(), NOW, false).await;
        assert!(!old.exists());
        assert!(fresh.exists());
        assert!(dump_8d.exists(), "a dump is kept for 14 days");
        assert!(!dump_15d.exists());
        assert_eq!(report.deleted.len(), 2);
        assert!(report.failed.is_empty());
    }

    fn stage(home: &Path, stamp: &str, age: i64) -> PathBuf {
        let dir = home.join("run").join("broker").join(stamp);
        std::fs::create_dir_all(&dir).unwrap();
        touch(&dir.join("heavy.py"));
        age_secs(&dir, age);
        dir
    }

    #[tokio::test]
    async fn staged_bin_keeps_current_and_previous_and_drops_stamps_over_24h() {
        let home = tempfile::tempdir().unwrap();
        let current = stage(home.path(), "cur", 2 * 3600);
        let previous = stage(home.path(), "prev", 3 * DAY);
        let old_a = stage(home.path(), "old-a", 4 * DAY);
        stage(home.path(), "third", 5 * 3600);
        // The two newest by mtime, `cur` (2 h) and `third` (5 h), are kept.
        let report = prune_staged_bin(home.path(), NOW, false).await;
        assert!(current.exists());
        assert!(home.path().join("run/broker/third").exists());
        assert!(!previous.exists());
        assert!(!old_a.exists());
        assert_eq!(report.deleted.len(), 2);
    }

    #[tokio::test]
    async fn a_third_stamp_under_24h_is_kept() {
        let home = tempfile::tempdir().unwrap();
        stage(home.path(), "a", 3600);
        stage(home.path(), "b", 2 * 3600);
        let c = stage(home.path(), "c", 20 * 3600);
        assert!(
            prune_staged_bin(home.path(), NOW, false)
                .await
                .deleted
                .is_empty()
        );
        assert!(c.exists());
    }

    #[tokio::test]
    async fn the_current_stamp_is_never_pruned_even_if_old() {
        let home = tempfile::tempdir().unwrap();
        // The only stamp, a week old: it is the current one and stays.
        let only = stage(home.path(), "only", 7 * DAY);
        assert_eq!(current_staged_stamp(home.path()).as_deref(), Some("only"));
        let report = prune_staged_bin(home.path(), NOW, false).await;
        assert!(only.exists());
        assert!(report.deleted.is_empty());
        // With a newer one in use, the old one is the previous and still stays.
        stage(home.path(), "newer", 3600);
        assert_eq!(current_staged_stamp(home.path()).as_deref(), Some("newer"));
        prune_staged_bin(home.path(), NOW, false).await;
        assert!(only.exists());
    }

    #[tokio::test]
    async fn prune_respects_dry_run() {
        let home = tempfile::tempdir().unwrap();
        let scratch = home.path().join("scratch");
        std::fs::create_dir(&scratch).unwrap();
        let old = scratch.join("old.txt");
        touch(&old);
        age_days(&old, 30);
        let stale = stage(home.path(), "s3", 9 * DAY);
        stage(home.path(), "s1", 3600);
        stage(home.path(), "s2", 7200);

        let mut report = prune_scratch(home.path(), NOW, true).await;
        report.merge(prune_staged_bin(home.path(), NOW, true).await);
        assert!(old.exists());
        assert!(stale.exists());
        assert_eq!(report.deleted.len(), 2);
        assert!(report.bytes_freed > 0);
    }

    #[tokio::test]
    async fn an_entry_inside_the_quiet_period_is_kept() {
        let home = tempfile::tempdir().unwrap();
        let scratch = home.path().join("scratch");
        std::fs::create_dir(&scratch).unwrap();
        let young = scratch.join("young.txt");
        touch(&young);
        age_secs(&young, 60);
        assert!(
            prune_scratch(home.path(), NOW, false)
                .await
                .deleted
                .is_empty()
        );
        assert!(young.exists());
    }
}
