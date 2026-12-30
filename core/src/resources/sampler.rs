//! The sampler task (spec 5.2): reads each probe at its class cadence and hands the samples to
//! the telemetry store.
//!
//! One task ([`run`]) joins one loop per [`ProbeClass`] and one persistence loop, so a database
//! wait never delays a tick. Probes run on a blocking thread, each behind `catch_unwind`: one that
//! fails or panics reports an unknown value with a reason and the others carry on. The latest
//! state lives in memory; a tick does no database I/O. Every [`FLUSH_EVERY`] the telemetry store is
//! flushed to `resources.db` (never `nucleos.db`), and compacted once an hour.
//!
//! The sampler also measures what it costs itself (spec 5.4), observation only: it warns when its
//! CPU passes [`CPU_LIMIT_PCT`] and disables nothing.

use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError};
use std::time::Duration;

use serde::Serialize;
use serde_json::{Value, json};
use sqlx::SqlitePool;
use tokio::time::{Instant, MissedTickBehavior};

use crate::resources::config::ResourceConfig;
use crate::resources::kinds::{Creator, Owner, OwnerKind, Retention, SiteKind, SiteSpec};
use crate::resources::probe::{Probe, ProbeClass, Sample, system_probes};
use crate::resources::telemetry::{self, DEFAULT_CAP_BYTES, SeriesQuery, SeriesResult, Telemetry};
use crate::resources::{caches, ledger, reconcile, samples_db};

/// How often the telemetry store is written to `resources.db`.
const FLUSH_EVERY: Duration = Duration::from_secs(60);
/// How often `resources.db` is compacted, in seconds.
const COMPACT_EVERY_SECS: i64 = 3600;
/// The sampler's idle CPU allowance, as a percentage of one CPU (spec 5.4).
pub const CPU_LIMIT_PCT: f64 = 0.5;
/// How long the sampler runs before its CPU average is worth warning about.
const WARMUP: Duration = Duration::from_secs(60);
/// What one stored row is taken to weigh when estimating the bytes written.
const ESTIMATED_ROW_BYTES: u64 = 64;

/// The sampler of this process, set by [`run`]. Unset means telemetry is off.
static CURRENT: OnceLock<Arc<Sampler>> = OnceLock::new();

/// The running sampler, if telemetry is on.
pub fn current() -> Option<Arc<Sampler>> {
    CURRENT.get().cloned()
}

/// The latest reading of one series.
#[derive(Clone, Debug, Serialize)]
struct Reading {
    series: String,
    scope: String,
    value: Option<f64>,
    at: i64,
    source: &'static str,
    reason: Option<String>,
}

impl From<&Sample> for Reading {
    fn from(sample: &Sample) -> Self {
        Self {
            series: sample.series.name.to_string(),
            scope: sample.series.scope.clone(),
            value: sample.value,
            at: sample.at,
            source: sample.source,
            reason: sample.reason.clone(),
        }
    }
}

struct ProbeState {
    name: &'static str,
    class: ProbeClass,
    readings: Vec<Reading>,
    /// Why the probe as a whole has nothing: not sampled yet, or it panicked.
    failure: Option<&'static str>,
    sampled_at: Option<i64>,
}

impl ProbeState {
    fn view(&self) -> Value {
        let mut sources: Vec<&str> = Vec::new();
        let mut reasons: Vec<&str> = self.failure.into_iter().collect();
        for reading in &self.readings {
            if !sources.contains(&reading.source) {
                sources.push(reading.source);
            }
            if let Some(reason) = reading.reason.as_deref()
                && !reasons.contains(&reason)
            {
                reasons.push(reason);
            }
        }
        let class = match self.class {
            ProbeClass::Fast => "fast",
            ProbeClass::Medium => "medium",
            ProbeClass::Slow => "slow",
        };
        let joined = |parts: Vec<&str>| (!parts.is_empty()).then(|| parts.join("; "));
        json!({
            "name": self.name,
            "class": class,
            "source": joined(sources),
            "reason": joined(reasons),
            "sampled_at": self.sampled_at,
        })
    }
}

/// A probe and its place in the state list.
type Slot = (usize, Box<dyn Probe>);

/// The latest state of every probe, the telemetry ring and the sampler's own cost.
pub struct Sampler {
    telemetry: Telemetry,
    probes: Mutex<Vec<ProbeState>>,
    db: OnceLock<SqlitePool>,
    started: Instant,
    cpu_nanos: AtomicU64,
    cpu_measured: AtomicBool,
    bytes_written: AtomicU64,
}

impl Sampler {
    /// A sampler over `probes`, which must be the list later given to [`Sampler::sample_loop`].
    pub fn new(probes: &[Box<dyn Probe>]) -> Self {
        let states = probes
            .iter()
            .map(|probe| ProbeState {
                name: probe.name(),
                class: probe.class(),
                readings: Vec::new(),
                failure: Some("not sampled yet"),
                sampled_at: None,
            })
            .collect();
        Self {
            telemetry: Telemetry::new(),
            probes: Mutex::new(states),
            db: OnceLock::new(),
            started: Instant::now(),
            cpu_nanos: AtomicU64::new(0),
            cpu_measured: AtomicBool::new(false),
            bytes_written: AtomicU64::new(0),
        }
    }

    /// Hands the sampler the `resources.db` pool its series queries and flushes use.
    pub fn attach_db(&self, db: SqlitePool) {
        let _ = self.db.set(db);
    }

    fn states(&self) -> MutexGuard<'_, Vec<ProbeState>> {
        self.probes.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Reads each probe once. Blocking: it runs on a blocking thread.
    fn sample(&self, probes: &mut [Slot], at: i64) {
        let cpu_before = thread_cpu();
        for (index, probe) in probes {
            let result = catch_unwind(AssertUnwindSafe(|| probe.sample(at)));
            if let Ok(samples) = &result {
                for sample in samples {
                    self.telemetry.push(sample);
                }
            }
            let mut states = self.states();
            let Some(state) = states.get_mut(*index) else {
                continue;
            };
            state.sampled_at = Some(at);
            match result {
                Ok(samples) => {
                    state.readings = samples.iter().map(Reading::from).collect();
                    state.failure = None;
                }
                Err(_) => {
                    for reading in &mut state.readings {
                        reading.value = None;
                        reading.at = at;
                        reading.reason = None;
                    }
                    state.failure = Some("probe panicked");
                }
            }
        }
        if let (Some(before), Some(after)) = (cpu_before, thread_cpu()) {
            let spent = after.saturating_sub(before).as_nanos();
            self.cpu_nanos
                .fetch_add(u64::try_from(spent).unwrap_or(u64::MAX), Ordering::Relaxed);
            self.cpu_measured.store(true, Ordering::Relaxed);
        }
    }

    async fn class_loop(
        self: Arc<Self>,
        class: ProbeClass,
        mut probes: Vec<Slot>,
        clock: impl Fn() -> i64,
    ) {
        if probes.is_empty() {
            return;
        }
        let mut interval = tokio::time::interval(class.interval());
        interval.set_missed_tick_behavior(MissedTickBehavior::Skip);
        loop {
            interval.tick().await;
            let sampler = self.clone();
            let at = clock();
            let tick = tokio::task::spawn_blocking(move || {
                sampler.sample(&mut probes, at);
                probes
            });
            probes = match tick.await {
                Ok(probes) => probes,
                Err(err) => {
                    tracing::warn!(error = %err, "resources: a sampling tick was lost");
                    return;
                }
            };
        }
    }

    /// Ticks every probe at its class cadence, for ever.
    pub async fn sample_loop(
        self: Arc<Self>,
        probes: Vec<Box<dyn Probe>>,
        clock: impl Fn() -> i64 + Clone,
    ) {
        let (mut fast, mut medium, mut slow) = (Vec::new(), Vec::new(), Vec::new());
        for (index, probe) in probes.into_iter().enumerate() {
            match probe.class() {
                ProbeClass::Fast => fast.push((index, probe)),
                ProbeClass::Medium => medium.push((index, probe)),
                ProbeClass::Slow => slow.push((index, probe)),
            }
        }
        tokio::join!(
            self.clone()
                .class_loop(ProbeClass::Fast, fast, clock.clone()),
            self.clone()
                .class_loop(ProbeClass::Medium, medium, clock.clone()),
            self.class_loop(ProbeClass::Slow, slow, clock),
        );
    }

    /// One flush, plus a compaction when the last one is an hour old.
    async fn persist_step(&self, db: &SqlitePool, now: i64, compacted_at: &mut Option<i64>) {
        match self.telemetry.flush(db, now).await {
            Ok(rows) => {
                let bytes = (rows as u64).saturating_mul(ESTIMATED_ROW_BYTES);
                self.bytes_written.fetch_add(bytes, Ordering::Relaxed);
            }
            Err(err) => tracing::warn!(error = %err, "resources: telemetry flush failed"),
        }
        if compacted_at.is_none_or(|at| now - at >= COMPACT_EVERY_SECS) {
            match telemetry::compact(db, now, DEFAULT_CAP_BYTES).await {
                Ok(_) => *compacted_at = Some(now),
                Err(err) => tracing::warn!(error = %err, "resources: telemetry compaction failed"),
            }
        }
        if let Some(cpu_pct) = self.cpu_pct()
            && cpu_pct > CPU_LIMIT_PCT
            && self.started.elapsed() >= WARMUP
        {
            tracing::warn!(
                cpu_pct,
                limit_pct = CPU_LIMIT_PCT,
                "resources: the sampler is using more CPU than its idle allowance"
            );
        }
    }

    async fn persist_loop(&self, data_dir: &Path, clock: impl Fn() -> i64) {
        let mut interval = tokio::time::interval_at(Instant::now() + FLUSH_EVERY, FLUSH_EVERY);
        interval.set_missed_tick_behavior(MissedTickBehavior::Skip);
        let mut compacted_at = None;
        loop {
            interval.tick().await;
            if self.db.get().is_none() {
                match samples_db::open(data_dir).await {
                    Ok(db) => self.attach_db(db),
                    Err(err) => tracing::warn!(error = %err, "resources: cannot open resources.db"),
                }
            }
            if let Some(db) = self.db.get() {
                self.persist_step(db, clock(), &mut compacted_at).await;
            }
        }
    }

    /// The sampler's average CPU since it started, as a percentage of one CPU.
    fn cpu_pct(&self) -> Option<f64> {
        let elapsed = self.started.elapsed().as_secs_f64();
        if !self.cpu_measured.load(Ordering::Relaxed) || elapsed <= 0.0 {
            return None;
        }
        let cpu = Duration::from_nanos(self.cpu_nanos.load(Ordering::Relaxed)).as_secs_f64();
        Some(cpu / elapsed * 100.0)
    }

    /// The body of `GET /resources/status`.
    pub fn status(&self) -> Value {
        let (values, probes) = {
            let states = self.states();
            let values: Vec<Reading> = states
                .iter()
                .flat_map(|state| state.readings.iter().cloned())
                .collect();
            let probes: Vec<Value> = states.iter().map(ProbeState::view).collect();
            (values, probes)
        };
        let cpu_pct = self.cpu_pct();
        json!({
            "telemetry": "on",
            "values": values,
            "probes": probes,
            "overhead": {
                "cpu_pct": cpu_pct,
                "cpu_limit_pct": CPU_LIMIT_PCT,
                "over_limit": cpu_pct.is_some_and(|pct| pct > CPU_LIMIT_PCT),
                "rss_bytes": process_rss_bytes(),
                "telemetry_bytes_written": self.bytes_written.load(Ordering::Relaxed),
            },
        })
    }

    /// The stored points of one series; `None` while `resources.db` is not open.
    pub async fn series(
        &self,
        query: &SeriesQuery,
        now: i64,
    ) -> sqlx::Result<Option<SeriesResult>> {
        match self.db.get() {
            Some(db) => self.telemetry.query(db, query, now).await.map(Some),
            None => Ok(None),
        }
    }
}

/// CPU time the calling thread has used.
#[cfg(windows)]
fn thread_cpu() -> Option<Duration> {
    use windows_sys::Win32::Foundation::FILETIME;
    use windows_sys::Win32::System::Threading::{GetCurrentThread, GetThreadTimes};

    let zero = FILETIME {
        dwLowDateTime: 0,
        dwHighDateTime: 0,
    };
    let (mut created, mut exited, mut kernel, mut user) = (zero, zero, zero, zero);
    // SAFETY: the pseudo-handle is always valid and the four out-pointers are live locals.
    let ok = unsafe {
        GetThreadTimes(
            GetCurrentThread(),
            &mut created,
            &mut exited,
            &mut kernel,
            &mut user,
        )
    };
    let ticks = |t: FILETIME| (u64::from(t.dwHighDateTime) << 32) | u64::from(t.dwLowDateTime);
    // A FILETIME tick is 100 ns.
    (ok != 0).then(|| Duration::from_nanos((ticks(kernel) + ticks(user)) * 100))
}

#[cfg(not(windows))]
fn thread_cpu() -> Option<Duration> {
    None
}

/// The resident set of this process (the whole daemon, not the sampler's share).
#[cfg(windows)]
fn process_rss_bytes() -> Option<u64> {
    use windows_sys::Win32::System::ProcessStatus::{
        GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS,
    };
    use windows_sys::Win32::System::Threading::GetCurrentProcess;

    let size = u32::try_from(std::mem::size_of::<PROCESS_MEMORY_COUNTERS>()).ok()?;
    // SAFETY: the struct is plain integers, so all zeroes is a valid value of it.
    let mut counters: PROCESS_MEMORY_COUNTERS = unsafe { std::mem::zeroed() };
    // SAFETY: the pseudo-handle is always valid and `size` is the size of the live out-struct.
    let ok = unsafe { GetProcessMemoryInfo(GetCurrentProcess(), &mut counters, size) };
    (ok != 0).then_some(counters.WorkingSetSize as u64)
}

#[cfg(not(windows))]
fn process_rss_bytes() -> Option<u64> {
    None
}

/// The directories whose volumes the disk probe watches.
fn disk_paths(
    cfg: &ResourceConfig,
    data_dir: &Path,
    dev_home: &Path,
    project_roots: Vec<PathBuf>,
) -> Vec<PathBuf> {
    let sccache = caches::relocation_env(cfg, dev_home, data_dir)
        .into_iter()
        .find(|(key, _)| key == "SCCACHE_DIR")
        .map(|(_, value)| PathBuf::from(value))
        .or_else(|| std::env::var_os("SCCACHE_DIR").map(PathBuf::from));
    let mut paths = vec![dev_home.to_path_buf(), data_dir.to_path_buf()];
    paths.extend(sccache);
    paths.extend(project_roots);
    paths
}

/// The `telemetry_db` ledger site: `resources.db` itself (spec 13.2).
fn telemetry_site(data_dir: &Path) -> SiteSpec {
    SiteSpec {
        kind: SiteKind::Db,
        path: data_dir.join("resources.db"),
        project_id: None,
        owner: Owner {
            kind: OwnerKind::System,
            id: Some("telemetry_db".to_string()),
        },
        created_by: Creator::Nucleos,
        cap_bytes: Some(DEFAULT_CAP_BYTES),
        retention: Retention::Never,
    }
}

fn unix_now() -> i64 {
    chrono::Utc::now().timestamp()
}

/// The sampler task. Returns at once when telemetry is off; the ledger flag only decides whether
/// `resources.db` is registered as a write site.
pub async fn run(pool: SqlitePool, data_dir: PathBuf, dev_home: PathBuf, cfg: ResourceConfig) {
    if !cfg.telemetry_on() {
        return;
    }
    let roots = reconcile::project_roots(&pool).await;
    let probes = system_probes(disk_paths(&cfg, &data_dir, &dev_home, roots));
    let sampler = Arc::new(Sampler::new(&probes));
    if CURRENT.set(sampler.clone()).is_err() {
        return;
    }
    match samples_db::open(&data_dir).await {
        Ok(db) => {
            sampler.telemetry.restore(&db, unix_now()).await;
            sampler.attach_db(db);
            if cfg.ledger_on()
                && let Err(err) =
                    ledger::register(&pool, &telemetry_site(&data_dir), unix_now()).await
            {
                tracing::warn!(error = %err, "resources: cannot register resources.db");
            }
        }
        // The persistence loop tries again; sampling does not wait for it.
        Err(err) => tracing::warn!(error = %err, "resources: cannot open resources.db"),
    }
    tokio::join!(
        sampler.clone().sample_loop(probes, unix_now),
        sampler.persist_loop(&data_dir, unix_now),
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::resources::probe::SeriesId;
    use crate::resources::probe::fake::FakeProbe;

    struct PanicProbe;

    impl Probe for PanicProbe {
        fn name(&self) -> &'static str {
            "boom"
        }
        fn class(&self) -> ProbeClass {
            ProbeClass::Fast
        }
        fn sample(&mut self, _at: i64) -> Vec<Sample> {
            panic!("probe failure under test");
        }
    }

    fn fake(name: &'static str, class: ProbeClass, value: Result<f64, String>) -> FakeProbe {
        FakeProbe::new(name, class).then(vec![(SeriesId::global(name), value)])
    }

    fn probe<'a>(status: &'a Value, name: &str) -> &'a Value {
        status["probes"]
            .as_array()
            .expect("probes")
            .iter()
            .find(|probe| probe["name"] == name)
            .expect("probe listed")
    }

    #[tokio::test(start_paused = true)]
    async fn each_class_ticks_at_its_own_cadence() {
        let fast = fake("fast_one", ProbeClass::Fast, Ok(1.0));
        let medium = fake("medium_one", ProbeClass::Medium, Ok(2.0));
        let slow = fake("slow_one", ProbeClass::Slow, Ok(3.0));
        let calls = [fast.calls(), medium.calls(), slow.calls()];
        let probes: Vec<Box<dyn Probe>> = vec![Box::new(fast), Box::new(medium), Box::new(slow)];
        let sampler = Arc::new(Sampler::new(&probes));
        let task = tokio::spawn(sampler.clone().sample_loop(probes, || 100));

        tokio::time::sleep(Duration::from_millis(31_500)).await;
        task.abort();

        let calls: Vec<usize> = calls.iter().map(|c| c.load(Ordering::SeqCst)).collect();
        assert_eq!(calls, vec![16, 7, 2]);
        assert_eq!(sampler.status()["values"].as_array().map(Vec::len), Some(3));
    }

    #[tokio::test(start_paused = true)]
    async fn a_failing_or_panicking_probe_does_not_stop_the_others() {
        let good = fake("good", ProbeClass::Fast, Ok(7.0));
        let calls = good.calls();
        let probes: Vec<Box<dyn Probe>> = vec![
            Box::new(PanicProbe),
            Box::new(fake(
                "broken",
                ProbeClass::Fast,
                Err("no counter".to_string()),
            )),
            Box::new(good),
        ];
        let sampler = Arc::new(Sampler::new(&probes));
        let task = tokio::spawn(sampler.clone().sample_loop(probes, || 100));

        tokio::time::sleep(Duration::from_millis(4_500)).await;
        task.abort();

        assert_eq!(calls.load(Ordering::SeqCst), 3);
        let status = sampler.status();
        assert_eq!(probe(&status, "boom")["reason"], "probe panicked");
        assert_eq!(probe(&status, "broken")["reason"], "no counter");
        assert_eq!(probe(&status, "good")["reason"], Value::Null);
        assert_eq!(probe(&status, "good")["source"], "fake");
    }

    #[tokio::test]
    async fn a_persist_step_writes_the_samples_and_counts_the_bytes() {
        let dir = tempfile::tempdir().expect("temp dir");
        let db = samples_db::open(dir.path()).await.expect("resources.db");
        let probes: Vec<Box<dyn Probe>> =
            vec![Box::new(fake("ram_free_mb", ProbeClass::Fast, Ok(5.0)))];
        let sampler = Sampler::new(&probes);
        let mut slots: Vec<Slot> = probes.into_iter().enumerate().collect();
        sampler.sample(&mut slots, 600);
        sampler.attach_db(db.clone());

        let mut compacted_at = None;
        sampler.persist_step(&db, 700, &mut compacted_at).await;

        assert_eq!(compacted_at, Some(700));
        assert!(sampler.status()["overhead"]["telemetry_bytes_written"].as_u64() > Some(0));
        sampler.persist_step(&db, 760, &mut compacted_at).await;
        assert_eq!(compacted_at, Some(700), "compaction is hourly");
    }

    /// Spec 5.4: the idle allowance is 0.5% of one CPU. A fast tick comes every 2 s, so reading
    /// every probe once must cost under 10 ms of CPU. CPU time, not wall time, so a loaded machine
    /// does not move it; many rounds because Windows accounts thread time in coarse steps.
    #[tokio::test]
    async fn a_tick_of_the_real_probes_is_within_the_cpu_allowance() {
        const ROUNDS: i64 = 100;
        let dir = tempfile::tempdir().expect("temp dir");
        let probes = system_probes(vec![dir.path().to_path_buf()]);
        let sampler = Sampler::new(&probes);
        let mut slots: Vec<Slot> = probes.into_iter().enumerate().collect();
        for at in 0..ROUNDS {
            sampler.sample(&mut slots, at);
        }

        let per_tick = Duration::from_nanos(sampler.cpu_nanos.load(Ordering::Relaxed)) / 100;
        let pct = per_tick.as_secs_f64() / ProbeClass::Fast.interval().as_secs_f64() * 100.0;
        eprintln!("sampler tick: {per_tick:?} of CPU, {pct:.4}% of one CPU at the fast cadence");
        assert!(pct < CPU_LIMIT_PCT, "{pct}% of one CPU");
    }

    #[test]
    fn disk_paths_cover_the_dev_home_the_data_dir_and_the_project_roots() {
        let paths = disk_paths(
            &ResourceConfig::defaults(),
            Path::new("data"),
            Path::new("dev"),
            vec![PathBuf::from("project")],
        );
        for expected in ["dev", "data", "project"] {
            assert!(paths.contains(&PathBuf::from(expected)), "{expected}");
        }
    }
}
