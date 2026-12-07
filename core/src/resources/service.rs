//! The daemon task that runs the resource manager's periodic passes.
//!
//! Every minute it writes the queued registrations to the ledger, reconciles the managed roots
//! against it (at startup, then hourly), and sizes the sites that are due on a background-priority
//! blocking thread. Once a day it thins the size samples and prunes the audit log. It runs whenever
//! the ledger flag is on, whatever `enabled` says: the F0 flags are independent of it.

use std::path::{Path, PathBuf};
use std::time::Duration;

use sqlx::SqlitePool;

use crate::resources::caches;
use crate::resources::config::ResourceConfig;
use crate::resources::kinds::{Creator, Owner, OwnerKind, SiteKind, SiteSpec};
use crate::resources::ledger;
use crate::resources::pool_config;
use crate::resources::reclaim;
use crate::resources::reconcile::{self, ManagedRoots, ReconcileReport};
use crate::resources::samples_db;
use crate::resources::sites;
use crate::resources::sizer::{self, SizerMemo};

/// How often the loop wakes.
const TICK_EVERY: Duration = Duration::from_secs(60);
/// How often a full reconciliation runs.
const RECONCILE_EVERY_SECS: i64 = 3600;
/// How often the samples are thinned and the audit log pruned.
const DAILY_EVERY_SECS: i64 = 24 * 3600;

/// The relocation variables whose value is a directory to create.
const PATH_KEYS: [&str; 5] = [
    "SCCACHE_DIR",
    "GOMODCACHE",
    "GOCACHE",
    "npm_config_cache",
    "PLAYWRIGHT_BROWSERS_PATH",
];

/// The dev home the daemon manages, for the caller that spawns `run` from outside this crate.
pub fn dev_home() -> PathBuf {
    crate::tree_job::machine_dirs::dev_home()
}

/// What one pass did. `reconciled` is `None` when reconciliation was not due (or failed).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TickReport {
    pub flushed: usize,
    pub reconciled: Option<ReconcileReport>,
    pub sized: usize,
}

/// One pass: flush, reconcile when due, size. A failing step is logged and the others still run.
pub async fn tick(
    pool: &SqlitePool,
    samples: &SqlitePool,
    roots: &ManagedRoots,
    memo: &mut SizerMemo,
    now: i64,
    last_reconcile: &mut i64,
) -> TickReport {
    let mut report = TickReport::default();
    match sites::flush(pool, now).await {
        Ok(n) => report.flushed = n,
        Err(err) => tracing::warn!(error = %err, "resources: flushing registrations failed"),
    }
    if now.saturating_sub(*last_reconcile) >= RECONCILE_EVERY_SECS {
        // Stamped before the pass, so a failing reconciliation waits its hour like a good one.
        *last_reconcile = now;
        match reconcile::reconcile(pool, roots, now).await {
            Ok(r) => report.reconciled = Some(r),
            Err(err) => tracing::warn!(error = %err, "resources: reconciliation failed"),
        }
    }
    report.sized = size_in_background(pool, samples, memo, now).await;
    report
}

/// Runs `size_due_sites` on a blocking thread at background I/O priority; the walk is file-system
/// work that must not stall the runtime. Failures count as zero sites sized.
async fn size_in_background(
    pool: &SqlitePool,
    samples: &SqlitePool,
    memo: &mut SizerMemo,
    now: i64,
) -> usize {
    let (pool, samples) = (pool.clone(), samples.clone());
    let mut owned = std::mem::take(memo);
    let handle = tokio::runtime::Handle::current();
    let joined = tokio::task::spawn_blocking(move || {
        let sized = with_background_priority(|| {
            handle.block_on(sizer::size_due_sites(&pool, &samples, now, &mut owned))
        });
        (sized, owned)
    })
    .await;
    match joined {
        Ok((sized, owned)) => {
            *memo = owned;
            sized.unwrap_or_else(|err| {
                tracing::debug!(error = %err, "resources: sizing failed");
                0
            })
        }
        // A panicked walk loses its cursors; the next pass starts the walks afresh.
        Err(err) => {
            tracing::debug!(error = %err, "resources: sizing task failed");
            0
        }
    }
}

/// Runs `work` with the current thread in background mode (lower CPU and I/O priority) and
/// restores it afterwards: blocking threads are pooled and run other work next.
#[cfg(windows)]
fn with_background_priority<T>(work: impl FnOnce() -> T) -> T {
    use windows_sys::Win32::System::Threading::{GetCurrentThread, SetThreadPriority};
    // The same values `sandbox::win::scan` uses.
    const THREAD_MODE_BACKGROUND_BEGIN: i32 = 0x0001_0000;
    const THREAD_MODE_BACKGROUND_END: i32 = 0x0002_0000;
    // SAFETY: the pseudo-handle of the current thread is always valid; a failure only leaves
    // the priority unchanged.
    unsafe { SetThreadPriority(GetCurrentThread(), THREAD_MODE_BACKGROUND_BEGIN) };
    let out = work();
    // SAFETY: as above.
    unsafe { SetThreadPriority(GetCurrentThread(), THREAD_MODE_BACKGROUND_END) };
    out
}

/// Elsewhere the priority is left alone: a raised nice value cannot be lowered again by an
/// unprivileged process, and the pooled thread would keep it for unrelated work.
#[cfg(not(windows))]
fn with_background_priority<T>(work: impl FnOnce() -> T) -> T {
    work()
}

/// Creates the relocated tool-cache directories through the sanctioned `ensure_dir`.
fn ensure_cache_dirs(cfg: &ResourceConfig, dev_home: &Path, data_dir: &Path) {
    for (key, value) in caches::relocation_env(cfg, dev_home, data_dir) {
        if !PATH_KEYS.contains(&key.as_str()) || value.is_empty() {
            continue;
        }
        let spec = SiteSpec {
            kind: SiteKind::ToolCache,
            path: PathBuf::from(&value),
            project_id: None,
            owner: Owner {
                kind: OwnerKind::ToolShared,
                id: None,
            },
            created_by: Creator::Nucleos,
            cap_bytes: SiteKind::ToolCache.default_cap_bytes(),
            retention: SiteKind::ToolCache.default_retention(),
        };
        if let Err(err) = sites::ensure_dir(spec) {
            tracing::warn!(key = %key, path = %value, error = %err, "resources: cache dir not created");
        }
    }
}

/// The daily upkeep: thin the size samples and prune the audit log.
async fn daily(pool: &SqlitePool, samples: &SqlitePool, now: i64) {
    if let Err(err) = samples_db::downsample(samples, now).await {
        tracing::warn!(error = %err, "resources: downsampling failed");
    }
    if let Err(err) = ledger::prune_actions(pool, now).await {
        tracing::warn!(error = %err, "resources: pruning actions failed");
    }
}

/// The resource service. Returns at once when the ledger is off; otherwise never returns.
pub async fn run(pool: SqlitePool, data_dir: PathBuf, dev_home: PathBuf, cfg: ResourceConfig) {
    if !cfg.ledger_on() {
        return;
    }
    let samples = match samples_db::open(&data_dir).await {
        Ok(samples) => samples,
        Err(err) => {
            tracing::warn!(error = %err, "resources: samples database unavailable; service off");
            return;
        }
    };
    if let Err(err) = pool_config::write_heavy_config(&cfg, &dev_home) {
        tracing::warn!(error = %err, "resources: writing the heavy pool config failed");
    }
    ensure_cache_dirs(&cfg, &dev_home, &data_dir);
    if cfg.retention_on() {
        tokio::spawn(reclaim::run_loop(pool.clone(), cfg.clone()));
    }

    let mut memo = SizerMemo::default();
    // `i64::MIN` makes the first pass reconcile and run the daily upkeep.
    let mut last_reconcile = i64::MIN;
    let mut last_daily = i64::MIN;
    let mut interval = tokio::time::interval(TICK_EVERY);
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        interval.tick().await;
        let now = chrono::Utc::now().timestamp();
        let roots = ManagedRoots {
            dev_home: dev_home.clone(),
            data_dir: data_dir.clone(),
            project_roots: reconcile::project_roots(&pool).await,
        };
        tick(&pool, &samples, &roots, &mut memo, now, &mut last_reconcile).await;
        if now.saturating_sub(last_daily) >= DAILY_EVERY_SECS {
            last_daily = now;
            daily(&pool, &samples, now).await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use crate::resources::ledger::SiteFilter;

    const MIB: usize = 1 << 20;

    struct Fixture {
        _dev: tempfile::TempDir,
        _data: tempfile::TempDir,
        roots: ManagedRoots,
        pool: SqlitePool,
        samples: SqlitePool,
    }

    async fn fixture() -> Fixture {
        let dev = tempfile::tempdir().unwrap();
        let data = tempfile::tempdir().unwrap();
        let roots = ManagedRoots {
            dev_home: dev.path().to_path_buf(),
            data_dir: data.path().to_path_buf(),
            project_roots: vec![],
        };
        let samples = samples_db::open(data.path()).await.unwrap();
        Fixture {
            _dev: dev,
            _data: data,
            roots,
            pool: crate::testdb::fresh_pool().await,
            samples,
        }
    }

    #[tokio::test]
    async fn tick_flushes_reconciles_and_sizes_in_one_pass() {
        let fx = fixture().await;
        let leaf = fx.roots.dev_home.join("cargo-target").join("leaf-one");
        std::fs::create_dir_all(&leaf).unwrap();
        std::fs::write(leaf.join("blob"), vec![0u8; MIB]).unwrap();

        let mut memo = SizerMemo::default();
        let mut last = i64::MIN;
        let report = tick(
            &fx.pool,
            &fx.samples,
            &fx.roots,
            &mut memo,
            10_000,
            &mut last,
        )
        .await;

        assert!(report.reconciled.is_some(), "{report:?}");
        assert!(report.sized >= 1, "{report:?}");
        assert_eq!(last, 10_000);
        let row = ledger::get_by_path(&fx.pool, &leaf.to_string_lossy())
            .await
            .unwrap()
            .expect("the cargo-target dir is registered");
        assert_eq!(row.kind, SiteKind::CargoTargetBranch);
        assert!(row.bytes_last.unwrap_or(0) >= MIB as i64, "{row:?}");
    }

    #[tokio::test]
    async fn reconcile_runs_hourly_not_every_tick() {
        let fx = fixture().await;
        let mut memo = SizerMemo::default();
        let mut last = i64::MIN;
        let t0 = 50_000;

        let first = tick(&fx.pool, &fx.samples, &fx.roots, &mut memo, t0, &mut last).await;
        assert!(first.reconciled.is_some());

        // A directory appearing between passes is only picked up by the next reconciliation.
        let leaf = fx.roots.dev_home.join("cargo-target").join("late");
        std::fs::create_dir_all(&leaf).unwrap();
        let path = leaf.to_string_lossy().into_owned();

        let soon = tick(
            &fx.pool,
            &fx.samples,
            &fx.roots,
            &mut memo,
            t0 + 60,
            &mut last,
        )
        .await;
        assert!(soon.reconciled.is_none());
        let later = tick(
            &fx.pool,
            &fx.samples,
            &fx.roots,
            &mut memo,
            t0 + 3599,
            &mut last,
        )
        .await;
        assert!(later.reconciled.is_none());
        assert!(
            ledger::get_by_path(&fx.pool, &path)
                .await
                .unwrap()
                .is_none()
        );

        let hourly = tick(
            &fx.pool,
            &fx.samples,
            &fx.roots,
            &mut memo,
            t0 + 3600,
            &mut last,
        )
        .await;
        assert!(hourly.reconciled.is_some());
        assert_eq!(last, t0 + 3600);
        assert!(
            ledger::get_by_path(&fx.pool, &path)
                .await
                .unwrap()
                .is_some()
        );
    }

    #[tokio::test]
    async fn run_returns_at_once_when_ledger_is_off() {
        let dev = tempfile::tempdir().unwrap();
        let data = tempfile::tempdir().unwrap();
        let cfg = ResourceConfig {
            ledger: false,
            ..ResourceConfig::defaults()
        };
        let pool = crate::testdb::fresh_pool().await;
        tokio::time::timeout(
            Duration::from_secs(5),
            run(
                pool,
                data.path().to_path_buf(),
                dev.path().to_path_buf(),
                cfg,
            ),
        )
        .await
        .expect("run returns when the ledger is off");
        // It did not even open the samples database.
        assert!(!data.path().join("resources.db").exists());
    }

    #[tokio::test]
    async fn run_still_runs_with_enabled_false() {
        let dev = tempfile::tempdir().unwrap();
        let data = tempfile::tempdir().unwrap();
        let leaf = dev.path().join("cargo-target").join("leaf-run");
        std::fs::create_dir_all(&leaf).unwrap();
        let cfg = ResourceConfig {
            enabled: false,
            ..ResourceConfig::defaults()
        };
        let pool = crate::testdb::fresh_pool().await;
        let path = leaf.to_string_lossy().into_owned();

        let task = tokio::spawn(run(
            pool.clone(),
            data.path().to_path_buf(),
            dev.path().to_path_buf(),
            cfg,
        ));
        // The first pass runs at once; wait for it to register the directory.
        let mut registered = false;
        for _ in 0..100 {
            if ledger::get_by_path(&pool, &path).await.unwrap().is_some() {
                registered = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert!(!task.is_finished(), "the service keeps running");
        task.abort();
        assert!(registered, "the first pass reconciled with enabled = false");
        assert!(data.path().join("resources.db").exists());
        let rows = ledger::list(&pool, &SiteFilter::default(), 100)
            .await
            .unwrap();
        assert!(!rows.is_empty());
    }
}
