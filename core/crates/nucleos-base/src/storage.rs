use sqlx::sqlite::{
    SqliteConnectOptions, SqliteJournalMode, SqlitePool, SqlitePoolOptions, SqliteSynchronous,
};
use std::path::Path;

pub mod load;

use crate::interrupt::interruptible_logged;
pub use crate::interrupt::{holding, interrupt_on_drop, interruptible};

/// The daemon's schema, embedded once. Every caller — `open` below, `testdb` and the tests that
/// migrate a pool of their own — goes through this one static instead of expanding
/// `sqlx::migrate!()` where it stands: each expansion embeds every migration again, and a bare
/// `migrate!()` resolves against whichever crate it is expanded in, which a crate split would move.
pub static MIGRATOR: sqlx::migrate::Migrator = sqlx::migrate!("../../migrations");

/// A write that has been made durable but is not yet visible at its destination.
#[must_use = "a staged write does nothing until it is committed"]
pub struct Staged {
    path: std::path::PathBuf,
}

static STAGED_WRITE_COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Writes `bytes` somewhere durable that is NOT `dest`, leaving `dest` as it was.
pub fn stage(dest: &std::path::Path, bytes: &[u8]) -> std::io::Result<Staged> {
    use std::io::Write;

    let parent = dest
        .parent()
        .filter(|path| !path.as_os_str().is_empty())
        .unwrap_or_else(|| std::path::Path::new("."));
    let sequence = STAGED_WRITE_COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let mut file_name = dest
        .file_name()
        .unwrap_or_else(|| std::ffi::OsStr::new("staged"))
        .to_os_string();
    file_name.push(format!(".{}.{}.tmp", std::process::id(), sequence));
    let path = parent.join(file_name);

    let mut file = std::fs::File::create(&path)?;
    file.write_all(bytes)?;
    file.sync_all()?;

    Ok(Staged { path })
}

/// Makes a staged write visible at its destination, replacing whatever was there.
pub fn commit(staged: Staged, dest: &std::path::Path) -> std::io::Result<()> {
    match std::fs::rename(&staged.path, dest) {
        Ok(()) => Ok(()),
        Err(error) => {
            // A failed commit must not accumulate anonymous staged files in repeated callers.
            let _ = std::fs::remove_file(&staged.path);
            Err(error)
        }
    }
}

/// Writes a file all-or-nothing: readers see the old bytes or the new ones, never a prefix.
///
/// `std::fs::write` truncates and then fills, so a process that dies in between leaves a file
/// that exists, is readable, and is wrong. Every caller here hands its file to something that
/// reads it immediately afterwards — an agent CLI, `schtasks` — so a truncated file is not a
/// state anyone notices before it is used.
pub fn write_atomic(dest: &std::path::Path, bytes: &[u8]) -> std::io::Result<()> {
    let staged = stage(dest, bytes)?;
    commit(staged, dest)
}

/// How much of the database each connection maps into memory. Mapped pages live in the OS file
/// cache, shared by every connection, so this costs address space rather than RAM per connection
/// — and a scan of an already-read table stops being thousands of `ReadFile` calls. Sized so the
/// whole hot database fits (under ~1 GB once blobs live outside it); SQLite maps only as much as
/// the file holds, and the bundled build caps the map at 0x7fff0000 bytes, above this value.
const MMAP_SIZE_BYTES: i64 = 1024 * 1024 * 1024;

/// Each connection's private page cache. SQLite's default is 2 MiB, which no hot table here fits.
/// Kept modest because it is per connection, times `max_connections`; the map above does the
/// heavy lifting.
///
/// R3: left at 16 MiB and 256 MiB of mmap on purpose. The spec sizes both to the hot database
/// AFTER F3 (blobs out of `nucleos.db`) and the read pool's width from M3's measurements; with
/// neither in, a new number would be a guess. The write connection (one) uses the same values.
const CACHE_SIZE_KIB: i64 = 16 * 1024;

/// `PRAGMA temp_store` value: temporary tables and indices (sorts, `GROUP BY`, `DISTINCT`) live
/// in memory instead of a temp file. They stay small on a hot database without blobs.
const TEMP_STORE: &str = "MEMORY";

/// After a checkpoint SQLite truncates the `-wal` file down to this size. Without it the file keeps
/// the size of the largest burst it ever held (47 MB on the owner's machine) for as long as the
/// daemon runs.
pub const WAL_SIZE_LIMIT_BYTES: i64 = 64 * 1024 * 1024;

/// How many connections the shared pool (the one `open` returns) and the read pool ([`read_db`])
/// may hold between them. In WAL mode readers run concurrently with each other and with the single
/// writer, and measured bursts of hooks, handlers and background tasks exceed five at once. Twelve
/// connections times the 16 MiB `CACHE_SIZE_KIB` page cache is 192 MiB in the worst case (208 MiB
/// with the [`open_background`] connection); the mmap region is shared and costs no extra RAM.
pub const POOL_MAX_CONNECTIONS: u32 = 12;

/// Connections of the read pool of the dashboard and analytics routes, taken out of
/// [`POOL_MAX_CONNECTIONS`]: slow page reads starve each other, never the hooks or a tree launch.
pub const READ_POOL_CONNECTIONS: u32 = 4;

/// How long a caller of the shared pool waits for a free connection before getting
/// `sqlx::Error::PoolTimedOut`. Kept below the hook budget (`HOOK_BUDGET` 15 s minus
/// `AFTER_JUDGE_MARGIN` 1 s), so a hook starved of a connection gets an error that the pretool
/// fail-closed path turns into a logged deny inside the budget, instead of the client timing out.
/// The bound is per acquire: a hook that makes several sequential pool calls, or that acquires and
/// then waits [`BUSY_TIMEOUT`] for the write lock, can still exceed the budget.
pub const POOL_ACQUIRE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(3);

/// How long a connection of the shared pool waits for SQLite's write lock before SQLITE_BUSY.
/// Stated rather than inherited: every fail-closed gate turns a database error into a refusal, so
/// how long a writer waits before becoming one is decided here. Short, because a writer waiting on
/// the lock pins a pool connection and long waits starve the pool.
pub const BUSY_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(6);

/// The busy_timeout of the background pool ([`open_background`]). Longer than [`BUSY_TIMEOUT`]
/// because nobody waits on that pool: a slow lock there delays a background ingest, not a hook.
pub const BACKGROUND_BUSY_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

/// How long a caller of the dedicated write pool waits in the queue for the single write
/// connection. Its own bound, not [`POOL_ACQUIRE_TIMEOUT`] (sized for twelve connections): a writer
/// queues behind every writer ahead of it, and each of those holds the connection for one short
/// transaction. Below the hook budget (15 s). On expiry the caller gets `PoolTimedOut`: critical
/// state retries through [`settle_write`], telemetry is W2's to shed. [`begin_write`] does not
/// retry a queue timeout (a retry would only rejoin the back of the queue), and a task that asks
/// for a second write connection while it holds the first gets this error, not a hang.
pub const WRITE_ACQUIRE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

/// The metrics label of the dedicated write pool.
pub const WRITE_POOL_LABEL: &str = "write";

/// Setting this environment variable to `1` makes [`open`] build the old single shared pool, with no
/// dedicated write connection: [`begin_write`] then goes through the shared pool and the
/// [`WRITE_GATE_PERMITS`] gate as it did before W1. Read once, at open (a restart applies it).
/// To be removed 7 days after W1 lands with no regression measured by M3.
pub const SHARED_WRITES_ENV: &str = "NUCLEOS_DB_SHARED_WRITES";

/// Pages of WAL after which a committing connection runs a passive checkpoint. Stated rather than
/// inherited: it is SQLite's default (1000 pages, ~4 MiB) and stays so, because the maintenance
/// loop ([`run_maintenance_loop`]) does the truncating checkpoints and a larger value only grows
/// the WAL that every reader has to search.
pub const WAL_AUTOCHECKPOINT_PAGES: i64 = 1000;

/// The shape of the pools [`open`] builds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PoolLayout {
    /// The shared pool (reads, and the writes that still go through it) plus one dedicated write
    /// connection in its own pool, which [`begin_write`] and [`write_db`] use.
    Split,
    /// One shared pool only: today's behaviour, and the one `open_for_test` keeps.
    Shared,
}

impl PoolLayout {
    /// `Shared` when [`SHARED_WRITES_ENV`] is `1` / `true` / `on` (the rollback switch), else `Split`.
    pub fn from_env() -> Self {
        Self::parse(std::env::var(SHARED_WRITES_ENV).ok().as_deref())
    }

    fn parse(value: Option<&str>) -> Self {
        match value.map(|v| v.trim().to_ascii_lowercase()).as_deref() {
            Some("1" | "true" | "on" | "yes") => PoolLayout::Shared,
            _ => PoolLayout::Split,
        }
    }
}

/// Everything that varies between the pools [`open`], `open_for_test` and the tests build.
#[derive(Clone, Copy)]
struct OpenSpec {
    acquire_timeout: std::time::Duration,
    write_acquire_timeout: std::time::Duration,
    keep_warm: bool,
    layout: PoolLayout,
    /// Whether [`READ_POOL_CONNECTIONS`] go to a read pool of their own.
    read_pool: bool,
}

/// The connect options every pool on the daemon's database shares; only the busy_timeout differs.
fn connect_options(db_path: &Path, busy_timeout: std::time::Duration) -> SqliteConnectOptions {
    SqliteConnectOptions::new()
        .filename(db_path)
        .create_if_missing(true)
        .journal_mode(SqliteJournalMode::Wal)
        // In WAL mode NORMAL skips the fsync on every commit (only checkpoints sync); a power cut
        // can lose the last commits but never corrupts the database. FULL cost an fsync per write.
        .synchronous(SqliteSynchronous::Normal)
        .busy_timeout(busy_timeout)
        // SQLite disables foreign keys per connection unless asked. The schema declares them
        // (`worktrees.run_id`, `action_grants.proposal_id`, ...), so without this they are
        // documentation only.
        .foreign_keys(true)
        .pragma("mmap_size", MMAP_SIZE_BYTES.to_string())
        .pragma("cache_size", (-CACHE_SIZE_KIB).to_string())
        .pragma("journal_size_limit", WAL_SIZE_LIMIT_BYTES.to_string())
        .pragma("wal_autocheckpoint", WAL_AUTOCHECKPOINT_PAGES.to_string())
        .pragma("temp_store", TEMP_STORE)
}

/// Opens the daemon's database and runs the migrations. Returns the shared pool, and opens beside
/// it the read pool [`read_db`] finds (the two share [`POOL_MAX_CONNECTIONS`]); unless the
/// rollback switch [`SHARED_WRITES_ENV`] is set, a dedicated single write connection is opened too
/// and registered for the database file, where [`begin_write`], [`write_db`] and [`truncate_wal`]
/// find it from the shared pool.
pub async fn open(db_path: &Path) -> Result<SqlitePool, sqlx::Error> {
    open_with_layout(db_path, PoolLayout::from_env()).await
}

/// [`open`] with the pool layout chosen by the caller instead of the environment.
pub async fn open_with_layout(
    db_path: &Path,
    layout: PoolLayout,
) -> Result<SqlitePool, sqlx::Error> {
    open_spec(
        db_path,
        OpenSpec {
            acquire_timeout: POOL_ACQUIRE_TIMEOUT,
            // The pool's own bound is the ceiling; the wait a caller actually gets is adaptive
            // (`write_latency::acquire_timeout`, applied in `begin_write`).
            write_acquire_timeout: crate::write_latency::global().config().max_wait,
            keep_warm: true,
            layout,
            read_pool: true,
        },
    )
    .await
}

/// Opens every connection of `pool` (`connections` of them) once, concurrently, then releases them
/// all. The per-connection setup (`PRAGMA journal_mode = WAL` took 100 s at worst under load) then
/// runs at startup instead of mid-load while it holds a pool slot. Best-effort: a connection that
/// fails here is opened lazily by its first user, as before.
async fn prewarm(pool: &SqlitePool, connections: u32) {
    let mut opening = tokio::task::JoinSet::new();
    for _ in 0..connections {
        let pool = pool.clone();
        opening.spawn(async move { pool.acquire().await });
    }
    // Held until every acquire finished, so the twelve are twelve distinct connections.
    let mut held = Vec::new();
    while let Some(joined) = opening.join_next().await {
        match joined {
            Ok(Ok(conn)) => held.push(conn),
            Ok(Err(error)) => {
                tracing::warn!(%error, "storage: pool pre-warm could not open a connection")
            }
            Err(error) => tracing::warn!(%error, "storage: pool pre-warm task failed"),
        }
    }
    tracing::debug!(connections = held.len(), "storage: pool pre-warmed");
}

/// How many times a connect that hit a lock race is retried, and the pause between tries.
const BUSY_RETRIES: u32 = 40;
const BUSY_RETRY_PAUSE: std::time::Duration = std::time::Duration::from_millis(50);

/// Runs `attempt` until it stops failing with a lock error (bounded by [`BUSY_RETRIES`]). The
/// first `PRAGMA journal_mode = WAL` on a new database can answer SQLITE_BUSY at once, without
/// consulting the busy_timeout, when another connection is doing the same.
async fn retry_on_busy<T, F, Fut>(mut attempt: F) -> Result<T, sqlx::Error>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Result<T, sqlx::Error>>,
{
    let mut tries = 0;
    loop {
        match attempt().await {
            Err(error) if is_busy(&error) && tries < BUSY_RETRIES => {
                tries += 1;
                tokio::time::sleep(BUSY_RETRY_PAUSE).await;
            }
            other => return other,
        }
    }
}

/// Creates the database file and puts it in WAL on one connection, closed afterwards. WAL is
/// persistent in the file, so the pool's own connections find it already set and their pragma
/// no longer contends for the lock.
async fn bootstrap_wal(db_path: &Path) -> Result<(), sqlx::Error> {
    use sqlx::{ConnectOptions, Connection};
    let conn = retry_on_busy(|| async {
        let options = connect_options(db_path, BUSY_TIMEOUT);
        options.connect().await
    })
    .await?;
    conn.close().await
}

/// Opens the pools [`open`] describes, so the pool settings live in one place. `spec.keep_warm`
/// asks sqlx to keep every connection open (`min_connections` = the maximum) and prewarms each
/// pool; tests leave it off.
///
/// Order: `bootstrap_wal` (the file, in WAL), then — in the split layout — the write pool and the
/// migrations on it, then the shared pool, so the read connections open on the final schema. In the
/// shared layout the migrations run on the shared pool, as before.
async fn open_spec(db_path: &Path, spec: OpenSpec) -> Result<SqlitePool, sqlx::Error> {
    if let Some(parent) = db_path.parent() {
        std::fs::create_dir_all(parent).map_err(sqlx::Error::Io)?;
    }
    // One connection creates the file and switches it to WAL before the pool's connections race.
    bootstrap_wal(db_path).await?;
    let write = match spec.layout {
        PoolLayout::Split => {
            let write = open_write_pool(db_path, &spec).await?;
            crate::storage::MIGRATOR.run(&write).await?;
            Some(write)
        }
        PoolLayout::Shared => None,
    };
    let shared_connections = if spec.read_pool {
        POOL_MAX_CONNECTIONS - READ_POOL_CONNECTIONS
    } else {
        POOL_MAX_CONNECTIONS
    };
    let pool = open_reading_pool(db_path, &spec, "shared", shared_connections).await?;
    if write.is_none() {
        crate::storage::MIGRATOR.run(&pool).await?;
    }
    if spec.keep_warm {
        prewarm(&pool, shared_connections).await;
    }
    if spec.read_pool {
        let read = open_reading_pool(db_path, &spec, "read", READ_POOL_CONNECTIONS).await?;
        if spec.keep_warm {
            prewarm(&read, READ_POOL_CONNECTIONS).await;
        }
        READ_POOLS.register(&pool, read);
    }
    if let Some(write) = write {
        if spec.keep_warm {
            prewarm(&write, 1).await;
        }
        WRITE_POOLS.register(&pool, write);
    }
    Ok(pool)
}

/// The shared pool or the read pool: the same setup, `connections` of them.
async fn open_reading_pool(
    db_path: &Path,
    spec: &OpenSpec,
    label: &'static str,
    connections: u32,
) -> Result<SqlitePool, sqlx::Error> {
    retry_on_busy(|| {
        interruptible_logged(SqlitePoolOptions::new(), label)
            .max_connections(connections)
            .min_connections(if spec.keep_warm { connections } else { 0 })
            .acquire_timeout(spec.acquire_timeout)
            // Connections are kept for the daemon's life. sqlx's defaults retire an idle one after
            // ten minutes and any one after thirty; the replacement pays `PRAGMA journal_mode =
            // WAL` (17-20 s under load, while holding a pool slot) and starts with a cold page cache.
            .idle_timeout(None)
            .max_lifetime(None)
            .connect_with(connect_options(db_path, BUSY_TIMEOUT))
    })
    .await
}

/// The dedicated write pool: ONE connection, so the writers of this process queue FIFO on sqlx's
/// fair acquire (holding no read connection and no SQLite lock while they wait), with
/// [`WRITE_ACQUIRE_TIMEOUT`] as the wait bound.
async fn open_write_pool(db_path: &Path, spec: &OpenSpec) -> Result<SqlitePool, sqlx::Error> {
    retry_on_busy(|| {
        interruptible_logged(SqlitePoolOptions::new(), WRITE_POOL_LABEL)
            .max_connections(1)
            .min_connections(u32::from(spec.keep_warm))
            .acquire_timeout(spec.write_acquire_timeout)
            .idle_timeout(None)
            .max_lifetime(None)
            .connect_with(connect_options(db_path, BUSY_TIMEOUT))
    })
    .await
}

/// The pools that stand beside a shared pool, one per database file. Keyed by file name like the
/// write gate, so a caller that holds only the shared pool (or a clone, or a single-connection
/// pool on the same file) finds them without a new argument.
struct Companions(std::sync::OnceLock<CompanionMap>);

type CompanionMap = std::sync::Mutex<std::collections::HashMap<std::path::PathBuf, SqlitePool>>;

/// The dedicated write pools of this process.
static WRITE_POOLS: Companions = Companions(std::sync::OnceLock::new());

/// The read pools of this process.
static READ_POOLS: Companions = Companions(std::sync::OnceLock::new());

impl Companions {
    fn lock(
        &self,
    ) -> std::sync::MutexGuard<'_, std::collections::HashMap<std::path::PathBuf, SqlitePool>> {
        self.0
            .get_or_init(Default::default)
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Registers `companion` for the file of `shared`, and closes it when `shared` is closed.
    fn register(&'static self, shared: &SqlitePool, companion: SqlitePool) {
        let key = companion.connect_options().get_filename().to_path_buf();
        self.lock().insert(key.clone(), companion.clone());
        let closing = shared.close_event();
        tokio::spawn(async move {
            closing.await;
            {
                // Only this pool's own entry: a reopen of the same file registered a newer one.
                let mut registry = self.lock();
                let still_ours = registry.get(&key).is_some_and(|current| {
                    std::sync::Arc::ptr_eq(&current.connect_options(), &companion.connect_options())
                });
                if still_ours {
                    registry.remove(&key);
                }
            }
            companion.close().await;
        });
    }

    /// The open companion of `pool`'s database. `None` when `pool` is closed.
    fn find(&self, pool: &SqlitePool) -> Option<SqlitePool> {
        if pool.is_closed() {
            return None;
        }
        let key = pool.connect_options().get_filename().to_path_buf();
        let companion = self.lock().get(&key)?.clone();
        (!companion.is_closed()).then_some(companion)
    }

    /// Takes the companion of `shared`'s database out of the registry and closes it.
    async fn close(&self, shared: &SqlitePool) {
        if let Some(companion) = self.find(shared) {
            let key = companion.connect_options().get_filename().to_path_buf();
            self.lock().remove(&key);
            companion.close().await;
        }
    }
}

/// The pool dashboard and analytics reads run on: the read pool of `shared`'s database, or `shared`
/// itself when there is none (every `open_for_test` pool).
pub fn read_db(shared: &SqlitePool) -> SqlitePool {
    // A single-connection pool of its own on the same file keeps its own connection.
    if shared.options().get_max_connections() == 1 {
        return shared.clone();
    }
    READ_POOLS.find(shared).unwrap_or_else(|| shared.clone())
}

/// The dedicated write pool on the same database file as `pool`, if one is open and `pool` is not
/// closed. `None` in the shared layout (and for every `open_for_test` pool).
fn dedicated_write_pool(pool: &SqlitePool) -> Option<SqlitePool> {
    let write = WRITE_POOLS.find(pool)?;
    // A single-connection pool of its own on the same file (devtime ingest, maintenance) keeps its
    // own connection: routing its writers into the shared queue would defeat its isolation. The
    // write pool itself is the one single-connection pool that maps to itself.
    let is_write_pool = std::sync::Arc::ptr_eq(&pool.connect_options(), &write.connect_options());
    if pool.options().get_max_connections() == 1 && !is_write_pool {
        return None;
    }
    Some(write)
}

/// The write side of a database: where autocommit writes go to queue behind [`begin_write`]'s
/// transactions instead of racing them for SQLite's lock.
#[derive(Clone)]
pub struct WriteDb {
    pool: SqlitePool,
    dedicated: bool,
}

impl WriteDb {
    /// The pool to run a write on (`.execute(write.pool())`). Never hold a connection from it while
    /// asking it for another: with one connection that waits for itself until
    /// [`WRITE_ACQUIRE_TIMEOUT`].
    pub fn pool(&self) -> &SqlitePool {
        &self.pool
    }

    /// Whether this is the dedicated single write connection (false in the shared layout).
    pub fn is_dedicated(&self) -> bool {
        self.dedicated
    }
}

/// The write side of the database `shared` is on: the dedicated write pool, or `shared` itself in
/// the shared layout, so callers need not know which mode the process runs in.
pub fn write_db(shared: &SqlitePool) -> WriteDb {
    match dedicated_write_pool(shared) {
        Some(pool) => WriteDb {
            pool,
            dedicated: true,
        },
        None => WriteDb {
            pool: shared.clone(),
            dedicated: false,
        },
    }
}

/// Closes the read pool and the dedicated write pool of `shared`'s database (if any) and then
/// `shared`: their connections are released before a test drops its directory.
pub async fn close_pools(shared: &SqlitePool) {
    READ_POOLS.close(shared).await;
    if dedicated_write_pool(shared).is_some() {
        WRITE_POOLS.close(shared).await;
    }
    shared.close().await;
}

/// Acquire timeout of the pools tests open: a hang guard, not the daemon's 3s bound. A private
/// test database that waits longer than 3s for its first connection is on a saturated disk
/// (parallel gates), not short of connections, so the production bound only produced flakes.
#[cfg(any(test, feature = "testkit"))]
pub const TEST_POOL_ACQUIRE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(60);

/// [`open`] for a fresh private test database, with [`TEST_POOL_ACQUIRE_TIMEOUT`] and the single
/// shared pool (no dedicated write connection), so the existing tests that mix `begin_write` with
/// plain pool writes keep their behaviour. Use [`open_split_for_test`] to test the split layout.
#[cfg(any(test, feature = "testkit"))]
pub async fn open_for_test(db_path: &Path) -> Result<SqlitePool, sqlx::Error> {
    open_spec(
        db_path,
        OpenSpec {
            acquire_timeout: TEST_POOL_ACQUIRE_TIMEOUT,
            write_acquire_timeout: TEST_POOL_ACQUIRE_TIMEOUT,
            keep_warm: false,
            layout: PoolLayout::Shared,
            read_pool: false,
        },
    )
    .await
}

/// [`open_for_test`] with the split layout (shared pool plus the dedicated write connection) and a
/// chosen write-queue timeout. Release it with [`close_pools`].
#[cfg(any(test, feature = "testkit"))]
pub async fn open_split_for_test(
    db_path: &Path,
    write_acquire_timeout: std::time::Duration,
) -> Result<SqlitePool, sqlx::Error> {
    open_spec(
        db_path,
        OpenSpec {
            acquire_timeout: TEST_POOL_ACQUIRE_TIMEOUT,
            write_acquire_timeout,
            keep_warm: false,
            layout: PoolLayout::Split,
            read_pool: false,
        },
    )
    .await
}

/// Opens a single-connection pool for long background writers (devtime ingest, the write queue)
/// and for maintenance work (online backup, incremental vacuum, pruning, lazy blob migration), so
/// their transactions queue on their own connection instead of taking a slot of the shared pool.
/// Every call opens a new connection: a maintenance task opens its own rather than sharing
/// another writer's. It runs no migrations: [`open`] must already have run on the same `db_path`.
pub async fn open_background(db_path: &Path) -> Result<SqlitePool, sqlx::Error> {
    interruptible(SqlitePoolOptions::new())
        .max_connections(1)
        .connect_with(connect_options(db_path, BACKGROUND_BUSY_TIMEOUT))
        .await
}

/// Whether no connection of `pool` is checked out right now: the cheap test a maintenance task
/// (backup scheduling, incremental vacuum, lazy migration) makes before starting a step, so it
/// runs while the shared pool is quiet. A snapshot, not a reservation: a caller may acquire a
/// connection the next instant. A connection a caller drops returns to the pool on a spawned
/// task, so the answer can lag a release by a moment. A closed pool is never idle.
pub fn pool_is_idle(pool: &SqlitePool) -> bool {
    !pool.is_closed() && pool.num_idle() >= pool.size() as usize
}

/// Whether `error` is transient and the same write may pass if tried again: SQLite's "database is
/// locked" (SQLITE_BUSY, any extended code such as BUSY_SNAPSHOT: another writer held the lock past
/// busy_timeout), or `sqlx::Error::PoolTimedOut` (every pooled connection was busy for the whole
/// acquire timeout), so that [`settle_write`] retries instead of losing a terminal write.
pub fn is_busy(error: &sqlx::Error) -> bool {
    if matches!(error, sqlx::Error::PoolTimedOut) {
        return true;
    }
    let Some(db) = error.as_database_error() else {
        return false;
    };
    match db.code().and_then(|code| code.parse::<i32>().ok()) {
        Some(code) => code & 0xff == 5,
        None => db.message().contains("database is locked"),
    }
}

/// A pause of `pause` plus up to half of it again, so writers that lost the lock together do not
/// retry together. Clock-derived: no RNG dependency for a spread that need not be uniform.
pub fn jittered(pause: std::time::Duration) -> std::time::Duration {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.subsec_nanos());
    let span = (pause.as_millis() as u64 / 2).max(1);
    pause + std::time::Duration::from_millis(u64::from(nanos / 1_000) % span)
}

/// Run `op` up to `attempts` times, pausing `pause` between tries, while `busy` says its error is a
/// busy database. Any other error, or the last busy one, is returned as it came.
pub async fn retry_busy<T, E, Fut>(
    attempts: u32,
    pause: std::time::Duration,
    busy: impl Fn(&E) -> bool,
    mut op: impl FnMut() -> Fut,
) -> Result<T, E>
where
    Fut: std::future::Future<Output = Result<T, E>>,
{
    let mut attempt = 1;
    loop {
        match op().await {
            Err(error) if attempt < attempts && busy(&error) => {
                tracing::info!(attempt, "storage: database busy, retrying the write");
                attempt += 1;
                tokio::time::sleep(jittered(pause)).await;
            }
            done => return done,
        }
    }
}

/// [`retry_busy`] for one autocommit statement, with the attempts and pause of [`begin_write`].
///
/// A statement that failed busy was not applied, so `op` runs it again from the start. `op` must be
/// ONE statement: a unit of several would repeat the ones that had already committed.
///
/// Each attempt is timed against the caller (`#[track_caller]`): past
/// [`load::LOCK_HOLD_WARN`] it is logged at WARN with the caller, and a lock or pool-timeout
/// failure is counted for that caller in [`load`].
///
/// The helper takes no pool, so it cannot route by itself: to queue the statement on the dedicated
/// write connection, run it on `write_db(&pool).pool()` inside `op` (never from a task that holds
/// a [`begin_write`] transaction on the same database: one write connection, no re-entry).
#[track_caller]
pub fn retry_write<T, Fut>(
    op: impl FnMut() -> Fut,
) -> impl std::future::Future<Output = Result<T, sqlx::Error>>
where
    Fut: std::future::Future<Output = Result<T, sqlx::Error>>,
{
    retry_write_at(std::panic::Location::caller(), op)
}

async fn retry_write_at<T, Fut>(
    site: &'static std::panic::Location<'static>,
    mut op: impl FnMut() -> Fut,
) -> Result<T, sqlx::Error>
where
    Fut: std::future::Future<Output = Result<T, sqlx::Error>>,
{
    retry_busy(BEGIN_WRITE_ATTEMPTS, BEGIN_WRITE_PAUSE, is_busy, || {
        load::measured_write(site, load::LOCK_HOLD_WARN, op())
    })
    .await
}

/// How many times a write that ends something is tried while the database is busy. Each attempt
/// already waits up to the pool's 3s acquire timeout plus its 3s busy_timeout (about 6s), so with
/// two [`SETTLE_PAUSE`]s of 500ms between the three attempts the worst case is about 19s. Nothing
/// that settles a run has an HTTP client waiting on it (they all run on background tasks), which is
/// why this is more generous than the owner-facing `capture::BUSY_ATTEMPTS`. Never use it in a
/// handler.
pub const SETTLE_ATTEMPTS: u32 = 3;

/// The pause between two attempts of [`settle_write`].
///
/// Not for an ordinary autocommit write: see [`retry_write`].
pub const SETTLE_PAUSE: std::time::Duration = std::time::Duration::from_millis(500);

/// Tries a write that ends something (a run, an item, a seat) up to [`SETTLE_ATTEMPTS`] times while
/// the database is busy, and logs at error level when it still fails. Returns whether it landed.
///
/// This replaces `let _ = sqlx::query("UPDATE runs SET status = ...")`: a terminal write that is
/// dropped without a line leaves the run `running` until the next start sweeps it, the team item
/// or council seat waiting on it stuck, and `cost_usd` NULL. `what` names the table or the kind of
/// row and `id` its key, so the log line says which one.
///
/// Timed and counted per caller like [`retry_write`].
#[track_caller]
pub fn settle_write<Fut>(
    what: &'static str,
    id: i64,
    op: impl FnMut() -> Fut,
) -> impl std::future::Future<Output = bool>
where
    Fut: std::future::Future<Output = Result<sqlx::sqlite::SqliteQueryResult, sqlx::Error>>,
{
    settle_write_at(std::panic::Location::caller(), what, id, op)
}

async fn settle_write_at<Fut>(
    site: &'static std::panic::Location<'static>,
    what: &'static str,
    id: i64,
    mut op: impl FnMut() -> Fut,
) -> bool
where
    Fut: std::future::Future<Output = Result<sqlx::sqlite::SqliteQueryResult, sqlx::Error>>,
{
    match retry_busy(SETTLE_ATTEMPTS, SETTLE_PAUSE, is_busy, || {
        load::measured_write(site, load::LOCK_HOLD_WARN, op())
    })
    .await
    {
        Ok(_) => true,
        Err(error) => {
            tracing::error!(
                what,
                id,
                %error,
                "storage: a terminal write was lost; the row keeps its old state"
            );
            false
        }
    }
}

/// How many times [`begin_write`] tries to take the write lock while the database is busy.
pub const BEGIN_WRITE_ATTEMPTS: u32 = 3;

/// The pause between two attempts of [`begin_write`].
pub const BEGIN_WRITE_PAUSE: std::time::Duration = std::time::Duration::from_millis(200);

/// Opens a transaction that is going to write, taking SQLite's write lock up front
/// (`BEGIN IMMEDIATE`), and tries again, a bounded number of times ([`BEGIN_WRITE_ATTEMPTS`]), while
/// the database is busy ([`is_busy`]).
///
/// Use it instead of a plain pool `begin` whenever the transaction READS before its first write. In WAL
/// mode a deferred transaction takes its read snapshot at the first `SELECT`; if another writer
/// commits before this one's first write, the upgrade fails at once with `SQLITE_BUSY_SNAPSHOT` and
/// `busy_timeout` does not apply, because no wait can make a stale snapshot current. Taking the lock
/// first makes the wait ordinary (the `busy_timeout`) and the read see the latest state. The
/// retry is safe because nothing has run inside the transaction yet when `BEGIN` fails.
///
/// Where the database was opened with a dedicated write connection ([`open`], not
/// [`SHARED_WRITES_ENV`]), the transaction takes THAT connection: writers of this process queue FIFO
/// on it for at most [`WRITE_ACQUIRE_TIMEOUT`], holding no read connection. The transaction owns
/// the one write connection until commit/rollback/drop, so inside it use only the `&mut` transaction:
/// never call `begin_write`, [`write_db`] writes, [`retry_write`] or [`settle_write`] on the same
/// database from a task that has one open (it waits for itself, and gets `PoolTimedOut` after the
/// timeout). A dropped transaction rolls back and the connection is reusable.
///
/// The transaction is measured against its caller (`#[track_caller]`): from `BEGIN IMMEDIATE` to
/// the commit or rollback, held longer than [`load::LOCK_HOLD_WARN`] it is logged at WARN with the
/// caller and the time. The wait to get it is recorded per pool, and a lock or pool-timeout
/// failure is counted for the caller, in [`load`]. The returned type is the plain sqlx
/// transaction: the measuring rides on SQLite's commit and rollback hooks.
#[track_caller]
pub fn begin_write(
    pool: &SqlitePool,
) -> impl std::future::Future<Output = Result<sqlx::Transaction<'static, sqlx::Sqlite>, sqlx::Error>>
{
    begin_write_at(pool, std::panic::Location::caller(), load::LOCK_HOLD_WARN)
}

/// [`begin_write`] for a given call site and hold threshold (tests pass a tiny one).
pub(crate) async fn begin_write_at(
    pool: &SqlitePool,
    site: &'static std::panic::Location<'static>,
    threshold: std::time::Duration,
) -> Result<sqlx::Transaction<'static, sqlx::Sqlite>, sqlx::Error> {
    // W1: with a dedicated write pool the queue is that pool's FIFO acquire (one connection), and
    // the gate below is redundant; without one (shared layout, `open_for_test`) it is as before.
    let dedicated = dedicated_write_pool(pool);
    let target = dedicated.as_ref().unwrap_or(pool);
    let gate = dedicated.is_none().then(|| write_gate(pool));
    let label = if dedicated.is_some() {
        WRITE_POOL_LABEL
    } else {
        load::pool_label(pool)
    };
    // A queue timeout is not retried on the write pool: the retry would only rejoin the back of the
    // queue, and 3 x the timeout is longer than any caller can wait.
    let busy = |error: &sqlx::Error| {
        is_busy(error) && !(dedicated.is_some() && matches!(error, sqlx::Error::PoolTimedOut))
    };
    let waiting = std::time::Instant::now();
    let result = retry_busy(BEGIN_WRITE_ATTEMPTS, BEGIN_WRITE_PAUSE, busy, || async {
        // Per attempt, so the pause between attempts does not hold a slot.
        let _slot = match &gate {
            Some(gate) => Some(
                gate.acquire()
                    .await
                    .expect("the write gate is never closed"),
            ),
            None => None,
        };
        let begin = target.begin_with("BEGIN IMMEDIATE");
        if dedicated.is_some() {
            // The write queue's wait follows the observed write latency instead of a fixed 10 s:
            // under a stall a request keeps waiting (up to the configured ceiling) rather than
            // failing at the old bound. Dropping `begin` on expiry just leaves the queue.
            let wait = crate::write_latency::acquire_timeout();
            tokio::time::timeout(wait, begin)
                .await
                .unwrap_or(Err(sqlx::Error::PoolTimedOut))
        } else {
            begin.await
        }
    })
    .await;
    if dedicated.is_some() {
        crate::write_latency::record(waiting.elapsed());
    }
    if dedicated.is_some() && matches!(&result, Err(sqlx::Error::PoolTimedOut)) {
        tracing::error!(
            caller = %load::site_key(site),
            "storage: the write queue timed out; a task that holds a write transaction while asking \
             for another one waits for itself"
        );
    }
    load::note_wait(label, site, waiting.elapsed(), result.as_ref().err());
    let mut tx = result?;
    load::global().record_write(label, load::now_minute());
    load::arm_hold(&mut tx, label, site, threshold).await;
    Ok(tx)
}

/// Opens a `BEGIN IMMEDIATE` transaction on `pool` exactly as given, with the same hold measure as
/// [`begin_write`] and none of its routing, gate or retry.
///
/// For a caller that already holds the pool it must write on (a background writer's own
/// single-connection pool, outside the main write queue): the transaction is timed against its
/// caller (`#[track_caller]`) from `BEGIN IMMEDIATE` to the commit or rollback, and held longer than
/// [`load::LOCK_HOLD_WARN`] it is logged at WARN with the caller and the time. The wait for the
/// connection is recorded per pool in [`load`].
#[track_caller]
pub fn begin_measured(
    pool: &SqlitePool,
) -> impl std::future::Future<Output = Result<sqlx::Transaction<'static, sqlx::Sqlite>, sqlx::Error>>
+ use<> {
    let site = std::panic::Location::caller();
    // An owned handle, and `use<>` so the opaque type captures no lifetime: the future does not
    // borrow a pool the caller built on the spot.
    let pool = pool.clone();
    async move { begin_measured_at(&pool, site, load::LOCK_HOLD_WARN).await }
}

/// [`begin_measured`] for a given call site and hold threshold (tests pass a tiny one).
pub(crate) async fn begin_measured_at(
    pool: &SqlitePool,
    site: &'static std::panic::Location<'static>,
    threshold: std::time::Duration,
) -> Result<sqlx::Transaction<'static, sqlx::Sqlite>, sqlx::Error> {
    let label = load::pool_label(pool);
    let waiting = std::time::Instant::now();
    let result = pool.begin_with("BEGIN IMMEDIATE").await;
    load::note_wait(label, site, waiting.elapsed(), result.as_ref().err());
    let mut tx = result?;
    load::global().record_write(label, load::now_minute());
    load::arm_hold(&mut tx, label, site, threshold).await;
    Ok(tx)
}

/// How many writers may be inside [`begin_write`]'s `BEGIN IMMEDIATE` (waiting for, or taking,
/// SQLite's single write lock) at once, per database. Writers beyond it wait on an async semaphore
/// WITHOUT a pool connection, so a burst of writers queued on the one WAL writer pins at most this
/// many connections and the rest of the shared pool stays free for readers (hooks).
pub const WRITE_GATE_PERMITS: usize = 2;

/// The writer gate of the database `pool` is on: one semaphore per database file for the process,
/// shared by every pool (and clone) on it, so the callers' signatures need no new argument.
fn write_gate(pool: &SqlitePool) -> std::sync::Arc<tokio::sync::Semaphore> {
    static GATES: std::sync::OnceLock<
        std::sync::Mutex<
            std::collections::HashMap<std::path::PathBuf, std::sync::Arc<tokio::sync::Semaphore>>,
        >,
    > = std::sync::OnceLock::new();
    let key = pool.connect_options().get_filename().to_path_buf();
    let mut gates = GATES
        .get_or_init(Default::default)
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    gates
        .entry(key)
        .or_insert_with(|| std::sync::Arc::new(tokio::sync::Semaphore::new(WRITE_GATE_PERMITS)))
        .clone()
}

/// Folds the write-ahead log back into the database file and truncates it to nothing. Returns
/// whether it could: a reader that is mid-query makes SQLite give up with `busy` set rather than
/// fail, and the next pass simply tries again, so `false` is not an error.
///
/// Runs on the dedicated write connection when there is one (a TRUNCATE needs the WAL's writer
/// lock anyway, so it queues with the writers instead of racing them).
pub async fn truncate_wal(pool: &SqlitePool) -> Result<bool, sqlx::Error> {
    let started = std::time::Instant::now();
    let target = write_db(pool);
    let (busy, log_frames, checkpointed): (i64, i64, i64) =
        sqlx::query_as("PRAGMA wal_checkpoint(TRUNCATE)")
            .fetch_one(target.pool())
            .await?;
    log_checkpoint(&CheckpointReport {
        mode: "TRUNCATE (truncate_wal)",
        busy,
        log_frames,
        checkpointed,
        elapsed: started.elapsed(),
    });
    Ok(busy == 0)
}

/// A checkpoint that took longer than this is logged at WARN.
pub const CHECKPOINT_WARN: std::time::Duration = std::time::Duration::from_secs(1);

/// A checkpoint that took longer than this is logged at INFO even if it moved no frames.
pub const CHECKPOINT_INFO_ABOVE: std::time::Duration = std::time::Duration::from_millis(100);

/// What one `PRAGMA wal_checkpoint` answered, and how long it took.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct CheckpointReport {
    pub mode: &'static str,
    /// 1 when the checkpoint could not finish because a reader or writer was in the way.
    pub busy: i64,
    /// Frames in the log when it ended.
    pub log_frames: i64,
    /// Frames moved into the database file.
    pub checkpointed: i64,
    pub elapsed: std::time::Duration,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CheckpointSeverity {
    Warn,
    Info,
    Debug,
}

/// WARN past [`CHECKPOINT_WARN`]; INFO when it did something (moved frames, or was blocked) or
/// took more than [`CHECKPOINT_INFO_ABOVE`]; DEBUG for an idle one.
pub(crate) fn checkpoint_severity(report: &CheckpointReport) -> CheckpointSeverity {
    if report.elapsed > CHECKPOINT_WARN {
        CheckpointSeverity::Warn
    } else if report.checkpointed > 0 || report.busy != 0 || report.elapsed > CHECKPOINT_INFO_ABOVE
    {
        CheckpointSeverity::Info
    } else {
        CheckpointSeverity::Debug
    }
}

fn log_checkpoint(report: &CheckpointReport) {
    macro_rules! emit {
        ($level:ident) => {
            tracing::$level!(
                mode = report.mode,
                busy = report.busy,
                blocked = report.busy != 0,
                log_frames = report.log_frames,
                checkpointed_frames = report.checkpointed,
                elapsed_ms = report.elapsed.as_millis() as u64,
                "storage: WAL checkpoint"
            )
        };
    }
    match checkpoint_severity(report) {
        CheckpointSeverity::Warn => emit!(warn),
        CheckpointSeverity::Info => emit!(info),
        CheckpointSeverity::Debug => emit!(debug),
    }
}

/// How often [`run_maintenance_loop`] checkpoints the WAL.
pub const WAL_CHECKPOINT_INTERVAL: std::time::Duration = std::time::Duration::from_secs(60);

/// A WAL longer than this, still so after [`WAL_STUCK_TICKS`] checkpoints in a row, is truncated.
pub const WAL_TRUNCATE_THRESHOLD_BYTES: i64 = 32 * 1024 * 1024;

/// How many consecutive checkpoints must leave the log above the threshold before a TRUNCATE.
pub const WAL_STUCK_TICKS: u32 = 3;

/// A checkpoint slower than this is logged at warn.
pub const SLOW_MAINTENANCE: std::time::Duration = std::time::Duration::from_secs(5);

/// The delay before the first `PRAGMA optimize`, so it stays out of the startup burst.
pub const OPTIMIZE_FIRST_DELAY: std::time::Duration = std::time::Duration::from_secs(5 * 60);

/// How often `PRAGMA optimize` runs after the first time.
pub const OPTIMIZE_INTERVAL: std::time::Duration = std::time::Duration::from_secs(6 * 60 * 60);

/// Sets the rows `PRAGMA optimize` samples per index (`analysis_limit` = 400), which bounds its
/// cost on a multi-gigabyte database. A literal, since sqlx refuses a formatted SQL string.
const ANALYSIS_LIMIT_SQL: &str = "PRAGMA analysis_limit = 400";

/// Runs `PRAGMA wal_checkpoint(<mode>)` and returns the frames now in the log. `truncate` picks
/// TRUNCATE, otherwise PASSIVE (which never blocks a reader or a writer).
pub async fn checkpoint_wal(pool: &SqlitePool, truncate: bool) -> Result<i64, sqlx::Error> {
    let (mode, sql) = if truncate {
        ("TRUNCATE", "PRAGMA wal_checkpoint(TRUNCATE)")
    } else {
        ("PASSIVE", "PRAGMA wal_checkpoint(PASSIVE)")
    };
    let started = std::time::Instant::now();
    let (busy, log_frames, checkpointed): (i64, i64, i64) =
        sqlx::query_as(sql).fetch_one(pool).await?;
    log_checkpoint(&CheckpointReport {
        mode,
        busy,
        log_frames,
        checkpointed,
        elapsed: started.elapsed(),
    });
    Ok(log_frames)
}

/// Refreshes the query planner's statistics: a bounded `PRAGMA optimize`, which analyzes only the
/// tables SQLite judges stale. The database had never been ANALYZEd.
pub async fn optimize_planner(pool: &SqlitePool) -> Result<(), sqlx::Error> {
    // One connection for both: `analysis_limit` is per connection.
    let mut conn = pool.acquire().await?;
    sqlx::query(ANALYSIS_LIMIT_SQL).execute(&mut *conn).await?;
    sqlx::query("PRAGMA optimize").execute(&mut *conn).await?;
    Ok(())
}

/// How often [`run_maintenance_loop`] logs the size sample of the database.
pub const DB_SAMPLE_INTERVAL: std::time::Duration = std::time::Duration::from_secs(24 * 60 * 60);

/// Logs, at INFO, how big the database is (pages, free pages, page size, file sizes) and keeps the
/// sample for the health API. A failed sample is a warning, not an error: it is a measurement.
async fn log_db_sample(pool: &SqlitePool) {
    match database_stats(pool).await {
        Ok(stats) => {
            tracing::info!(
                page_count = stats.page_count,
                freelist_count = stats.freelist_count,
                page_size = stats.page_size,
                db_bytes = stats.db_bytes,
                wal_bytes = stats.wal_bytes,
                reclaimable_bytes = stats.reclaimable_bytes,
                "storage: database sample"
            );
            load::global().set_db_sample(load::DbSample::from_stats(&stats));
        }
        Err(error) => tracing::warn!(%error, "storage: database sample failed"),
    }
}

/// Keeps the database healthy in the background, on a pool of its own (never the shared one):
/// a PASSIVE WAL checkpoint every [`WAL_CHECKPOINT_INTERVAL`], one TRUNCATE when the log stays above
/// [`WAL_TRUNCATE_THRESHOLD_BYTES`] for [`WAL_STUCK_TICKS`] ticks, and `PRAGMA optimize` shortly
/// after startup and then every [`OPTIMIZE_INTERVAL`]. Runs for the daemon's life, like its siblings.
pub async fn run_maintenance_loop(pool: SqlitePool) {
    use tokio::time::{Instant, MissedTickBehavior, interval_at};
    let start = Instant::now();
    let mut checkpoint = interval_at(start + WAL_CHECKPOINT_INTERVAL, WAL_CHECKPOINT_INTERVAL);
    let mut optimize = interval_at(start + OPTIMIZE_FIRST_DELAY, OPTIMIZE_INTERVAL);
    checkpoint.set_missed_tick_behavior(MissedTickBehavior::Delay);
    optimize.set_missed_tick_behavior(MissedTickBehavior::Delay);
    let mut stuck_ticks = 0u32;
    // One sample at startup, then one every DB_SAMPLE_INTERVAL.
    log_db_sample(&pool).await;
    let mut last_sample = Instant::now();
    loop {
        tokio::select! {
            _ = checkpoint.tick() => {
                if last_sample.elapsed() >= DB_SAMPLE_INTERVAL {
                    log_db_sample(&pool).await;
                    last_sample = Instant::now();
                }
                let began = std::time::Instant::now();
                let page_size = sqlx::query_scalar::<_, i64>("PRAGMA page_size")
                    .fetch_one(&pool)
                    .await
                    .unwrap_or(4096)
                    .max(512);
                let threshold_frames = WAL_TRUNCATE_THRESHOLD_BYTES / page_size;
                let mut truncated = false;
                let result = match checkpoint_wal(&pool, false).await {
                    Ok(frames) if frames > threshold_frames => {
                        stuck_ticks += 1;
                        if stuck_ticks >= WAL_STUCK_TICKS {
                            stuck_ticks = 0;
                            truncated = true;
                            checkpoint_wal(&pool, true).await
                        } else {
                            Ok(frames)
                        }
                    }
                    Ok(frames) => {
                        stuck_ticks = 0;
                        Ok(frames)
                    }
                    Err(error) => Err(error),
                };
                let elapsed = began.elapsed();
                match result {
                    Ok(frames) if elapsed > SLOW_MAINTENANCE => tracing::warn!(
                        frames, truncated, elapsed_ms = elapsed.as_millis() as u64,
                        "storage: WAL checkpoint was slow"
                    ),
                    Ok(frames) => tracing::debug!(
                        frames, truncated, elapsed_ms = elapsed.as_millis() as u64,
                        "storage: WAL checkpoint"
                    ),
                    Err(error) => tracing::warn!(%error, "storage: WAL checkpoint failed"),
                }
            }
            _ = optimize.tick() => {
                let began = std::time::Instant::now();
                match optimize_planner(&pool).await {
                    Ok(()) => tracing::debug!(
                        elapsed_ms = began.elapsed().as_millis() as u64,
                        "storage: PRAGMA optimize"
                    ),
                    Err(error) => tracing::warn!(%error, "storage: PRAGMA optimize failed"),
                }
            }
        }
    }
}

/// What the database file itself occupies, for the "Space" panel. Everything except the page
/// counts comes from the file system, so a database that is not file-backed reports sizes of zero.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct DatabaseStats {
    pub db_bytes: u64,
    pub wal_bytes: u64,
    pub page_size: i64,
    pub page_count: i64,
    pub freelist_count: i64,
    /// Pages a `VACUUM` would give back: the freelist, which the file keeps until then.
    pub reclaimable_bytes: u64,
}

pub async fn database_stats(pool: &SqlitePool) -> Result<DatabaseStats, sqlx::Error> {
    let page_size: i64 = sqlx::query_scalar("PRAGMA page_size")
        .fetch_one(pool)
        .await?;
    let page_count: i64 = sqlx::query_scalar("PRAGMA page_count")
        .fetch_one(pool)
        .await?;
    let freelist_count: i64 = sqlx::query_scalar("PRAGMA freelist_count")
        .fetch_one(pool)
        .await?;
    let (db_bytes, wal_bytes) = match database_file(pool).await? {
        Some(path) => (
            file_len(&path),
            file_len(&sibling_with_suffix(&path, "-wal")),
        ),
        None => (0, 0),
    };
    Ok(DatabaseStats {
        db_bytes,
        wal_bytes,
        page_size,
        page_count,
        freelist_count,
        reclaimable_bytes: u64::try_from(freelist_count.saturating_mul(page_size)).unwrap_or(0),
    })
}

/// The path of the live database file, or `None` for an in-memory one.
pub async fn database_file(pool: &SqlitePool) -> Result<Option<std::path::PathBuf>, sqlx::Error> {
    let rows: Vec<(i64, String, String)> = sqlx::query_as("PRAGMA database_list")
        .fetch_all(pool)
        .await?;
    Ok(rows
        .into_iter()
        .find_map(|(_, name, file)| (name == "main" && !file.is_empty()).then_some(file))
        .map(std::path::PathBuf::from))
}

fn sibling_with_suffix(path: &Path, suffix: &str) -> std::path::PathBuf {
    let mut name = path.as_os_str().to_os_string();
    name.push(suffix);
    std::path::PathBuf::from(name)
}

fn file_len(path: &Path) -> u64 {
    std::fs::metadata(path).map_or(0, |meta| meta.len())
}

/// Total size of every file under `path`; zero when it does not exist. Symlinks are not followed,
/// so a link out of the folder cannot make the number describe somebody else's disk.
pub fn directory_size(path: &Path) -> u64 {
    let Ok(entries) = std::fs::read_dir(path) else {
        return 0;
    };
    entries
        .filter_map(Result::ok)
        .map(|entry| match entry.file_type() {
            Ok(kind) if kind.is_dir() => directory_size(&entry.path()),
            Ok(kind) if kind.is_file() => entry.metadata().map_or(0, |meta| meta.len()),
            _ => 0,
        })
        .sum()
}

/// What `nucleos.db.*` files left beside the database (`nucleos.db.before-116-revert`, ...) occupy:
/// everything named `<database>.<something>`. The WAL and shared-memory files are `<database>-wal`
/// and `<database>-shm`, so the dot keeps them out.
pub fn loose_files_bytes(db_path: &Path) -> u64 {
    let (Some(directory), Some(name)) = (
        db_path.parent(),
        db_path.file_name().and_then(|name| name.to_str()),
    ) else {
        return 0;
    };
    let prefix = format!("{name}.");
    let Ok(entries) = std::fs::read_dir(directory) else {
        return 0;
    };
    entries
        .filter_map(Result::ok)
        .filter(|entry| {
            let file_name = entry.file_name();
            let file_name = file_name.to_string_lossy();
            file_name.starts_with(&prefix) && entry.file_type().is_ok_and(|kind| kind.is_file())
        })
        .map(|entry| entry.metadata().map_or(0, |meta| meta.len()))
        .sum()
}

/// A database on disk plus the directory holding it, for the tests that need a real file rather
/// than `sqlite::memory:` — WAL behaviour, migrations against a fresh file, a handler parked on a
/// pool while another connection watches it.
///
/// The obvious version leaks silently: `TempDir`'s drop IGNORES a removal error, and on Windows
/// SQLite still holds the file open, so the directory outlives the run and they accumulate.
///
/// So the pool has to be closed before the directory goes, which cannot be done in `Drop`: closing
/// is async, `#[tokio::test]` runs on a current-thread runtime, and dropping a pool schedules the
/// shutdown as a task ON that runtime, which blocking in `Drop` would starve. `close` is therefore
/// explicit and consuming, and `a_closed_temp_db_leaves_nothing_behind` notices if the call is
/// dropped.
#[cfg(any(test, feature = "testkit"))]
pub struct TempDb {
    pub pool: SqlitePool,
    dir: tempfile::TempDir,
}

#[cfg(any(test, feature = "testkit"))]
impl TempDb {
    pub async fn new() -> Self {
        // Under a parent of their own, swept of directories over an hour old by the first `new` of
        // every process. A test that panics before `close` (or never calls it) leaves its directory
        // behind (on Windows the open `nucleos.db` makes the TempDir's own removal fail silently),
        // and unswept those pile up in %TEMP%.
        static SWEEP: std::sync::Once = std::sync::Once::new();
        let parent = std::env::temp_dir().join("nucleos-testdb-dirs");
        std::fs::create_dir_all(&parent).expect("create database tempdir parent");
        SWEEP.call_once(|| {
            crate::testdb::sweep_dirs_older_than(&parent, std::time::Duration::from_secs(3600))
        });
        let dir = tempfile::tempdir_in(&parent).expect("create database tempdir");
        let path = dir.path().join("nucleos.db");
        // Seeded with the migrated image `testdb` caches, so `open` finds every migration applied
        // and only checks them instead of running the chain again.
        std::fs::write(&path, crate::testdb::migrated_image().await).expect("seed database");
        // `open_for_test` widens the pool acquire timeout, but a full gate run where thousands of
        // tests start databases at once can still hit a busy/timed-out first connection. The
        // seeded file is untouched by a failed attempt, so retrying a busy open is safe.
        let pool = retry_busy(4, std::time::Duration::from_millis(100), is_busy, || {
            open_for_test(&path)
        })
        .await
        .expect("open database");
        Self { pool, dir }
    }

    pub fn path(&self) -> &Path {
        self.dir.path()
    }

    /// Closes the pool, then lets the directory go. Consuming, so the order cannot be got wrong.
    pub async fn close(self) {
        self.pool.close().await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A real SQLITE_BUSY: one connection holds the write lock, a second with no busy_timeout writes.
    async fn a_busy_error() -> sqlx::Error {
        let (_dir, _holder, other) = locked_database().await;
        sqlx::query("INSERT INTO t VALUES (2)")
            .execute(&other)
            .await
            .unwrap_err()
    }

    /// A database file whose write lock is held by the returned connection, and a pool on it that
    /// does not wait for that lock.
    async fn locked_database() -> (
        tempfile::TempDir,
        std::sync::Arc<tokio::sync::Mutex<sqlx::SqliteConnection>>,
        SqlitePool,
    ) {
        use sqlx::{Connection, Executor};
        let dir = tempfile::tempdir().unwrap();
        let options = SqliteConnectOptions::new()
            .filename(dir.path().join("settle.db"))
            .create_if_missing(true)
            .journal_mode(SqliteJournalMode::Wal);
        let mut holder = sqlx::SqliteConnection::connect_with(&options)
            .await
            .unwrap();
        holder.execute("CREATE TABLE t (x INTEGER)").await.unwrap();
        holder.execute("BEGIN IMMEDIATE").await.unwrap();
        holder.execute("INSERT INTO t VALUES (1)").await.unwrap();
        let other = SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(options.busy_timeout(std::time::Duration::ZERO))
            .await
            .unwrap();
        (
            dir,
            std::sync::Arc::new(tokio::sync::Mutex::new(holder)),
            other,
        )
    }

    async fn busy_timeout_ms(pool: &SqlitePool) -> i64 {
        sqlx::query_scalar::<_, i64>("PRAGMA busy_timeout")
            .fetch_one(pool)
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn open_sets_the_shared_pool_limits() {
        let dir = tempfile::tempdir().unwrap();
        let pool = open(&dir.path().join("t.db")).await.unwrap();
        assert_eq!(
            pool.options().get_max_connections(),
            POOL_MAX_CONNECTIONS - READ_POOL_CONNECTIONS
        );
        assert_eq!(pool.options().get_acquire_timeout(), POOL_ACQUIRE_TIMEOUT);
        assert_eq!(pool.options().get_idle_timeout(), None);
        assert_eq!(pool.options().get_max_lifetime(), None);
        assert_eq!(
            busy_timeout_ms(&pool).await,
            BUSY_TIMEOUT.as_millis() as i64
        );
        // Closed before the directory drops: SQLite holds the file open on Windows.
        close_pools(&pool).await;
    }

    #[test]
    fn the_jitter_stays_within_half_again_of_the_pause() {
        let pause = std::time::Duration::from_millis(200);
        for _ in 0..50 {
            let j = jittered(pause);
            assert!(j >= pause && j < pause + std::time::Duration::from_millis(100));
        }
    }

    #[tokio::test]
    async fn retry_write_retries_a_busy_error_and_then_succeeds() {
        let calls = std::sync::atomic::AtomicU32::new(0);
        let out = retry_write(|| async {
            if calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst) < 2 {
                Err(sqlx::Error::PoolTimedOut)
            } else {
                Ok(7)
            }
        })
        .await;
        assert_eq!(out.unwrap(), 7);
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 3);
    }

    #[test]
    fn the_shared_busy_timeout_is_longer_than_the_old_three_seconds() {
        assert!(BUSY_TIMEOUT > std::time::Duration::from_secs(3));
    }

    #[tokio::test]
    async fn open_prewarms_every_connection_of_the_shared_pool() {
        let dir = tempfile::tempdir().unwrap();
        let pool = open(&dir.path().join("t.db")).await.unwrap();
        let connections = POOL_MAX_CONNECTIONS - READ_POOL_CONNECTIONS;
        assert_eq!(pool.options().get_min_connections(), connections);
        assert_eq!(pool.size(), connections);
        assert_eq!(read_db(&pool).size(), READ_POOL_CONNECTIONS);
        close_pools(&pool).await;
    }

    #[tokio::test]
    async fn a_saturated_read_pool_does_not_block_tree_launch_or_hooks() {
        let dir = tempfile::tempdir().unwrap();
        let pool = open_with_layout(&dir.path().join("read.db"), PoolLayout::Split)
            .await
            .unwrap();
        let reads = read_db(&pool);
        assert_eq!(
            reads.options().get_max_connections() + pool.options().get_max_connections(),
            POOL_MAX_CONNECTIONS,
            "the read pool is taken out of the total, not added to it"
        );
        let mut held = Vec::new();
        for _ in 0..READ_POOL_CONNECTIONS {
            held.push(reads.acquire().await.unwrap());
        }
        assert!(reads.try_acquire().is_none(), "the read pool is saturated");

        // What a hook and a tree launch do: a read on the shared pool, then a write transaction.
        tokio::time::timeout(std::time::Duration::from_secs(30), async {
            let one: i64 = sqlx::query_scalar("SELECT 1")
                .fetch_one(&pool)
                .await
                .unwrap();
            assert_eq!(one, 1);
            let mut launch = begin_write(&pool).await.unwrap();
            sqlx::query("CREATE TABLE launched (x INTEGER)")
                .execute(&mut *launch)
                .await
                .unwrap();
            launch.commit().await.unwrap();
        })
        .await
        .expect("the shared pool waited behind the read pool");

        drop(held);
        close_pools(&pool).await;
        assert!(
            reads.is_closed(),
            "the read pool closes with the shared one"
        );
    }

    #[tokio::test]
    async fn checkpoint_and_optimize_run_on_a_wal_database() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("t.db");
        let shared = open_for_test(&path).await.unwrap();
        sqlx::query("CREATE TABLE IF NOT EXISTS w (x INTEGER PRIMARY KEY, y INTEGER)")
            .execute(&shared)
            .await
            .unwrap();
        sqlx::query("CREATE INDEX IF NOT EXISTS w_y ON w (y)")
            .execute(&shared)
            .await
            .unwrap();
        for i in 0..50 {
            sqlx::query("INSERT INTO w (y) VALUES (?)")
                .bind(i % 5)
                .execute(&shared)
                .await
                .unwrap();
        }
        let background = open_background(&path).await.unwrap();
        let frames = checkpoint_wal(&background, false).await.unwrap();
        assert!(frames >= 0);
        checkpoint_wal(&background, true).await.unwrap();
        optimize_planner(&background).await.unwrap();
        background.close().await;
        close_pools(&shared).await;
    }

    #[tokio::test]
    async fn open_background_is_one_connection_with_a_long_busy_timeout() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("t.db");
        let shared = open(&path).await.unwrap();
        let background = open_background(&path).await.unwrap();
        assert_eq!(background.options().get_max_connections(), 1);
        assert_eq!(
            busy_timeout_ms(&background).await,
            BACKGROUND_BUSY_TIMEOUT.as_millis() as i64
        );
        // The migrations `open` ran are visible through the background pool.
        sqlx::query("SELECT COUNT(*) FROM runs")
            .fetch_one(&background)
            .await
            .unwrap();
        background.close().await;
        close_pools(&shared).await;
    }

    #[tokio::test]
    async fn pools_use_synchronous_normal() {
        const NORMAL: i64 = 1;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("t.db");
        let shared = open(&path).await.unwrap();
        let background = open_background(&path).await.unwrap();
        for pool in [&shared, &background] {
            let (level,): (i64,) = sqlx::query_as("PRAGMA synchronous")
                .fetch_one(pool)
                .await
                .unwrap();
            assert_eq!(level, NORMAL);
        }
        background.close().await;
        close_pools(&shared).await;
    }

    #[test]
    fn is_busy_counts_a_pool_timeout() {
        assert!(is_busy(&sqlx::Error::PoolTimedOut));
    }

    #[tokio::test]
    async fn is_busy_moved_keeps_its_answer() {
        assert!(is_busy(&a_busy_error().await));
        assert!(!is_busy(&sqlx::Error::RowNotFound));
        let pool = crate::testdb::fresh_pool().await;
        let syntax = sqlx::query("SELEC 1").execute(&pool).await.unwrap_err();
        assert!(!is_busy(&syntax));
    }

    #[tokio::test]
    async fn settle_write_retries_a_busy_write_and_lands_it() {
        use sqlx::Executor;
        let (_dir, holder, other) = locked_database().await;
        let mut calls = 0u32;
        let landed = settle_write("test row", 7, || {
            calls += 1;
            let first = calls == 1;
            let holder = holder.clone();
            let other = other.clone();
            async move {
                let outcome = sqlx::query("INSERT INTO t VALUES (2)")
                    .execute(&other)
                    .await;
                if first {
                    // The lock is released right after the first attempt failed against it.
                    holder.lock().await.execute("ROLLBACK").await.unwrap();
                }
                outcome
            }
        })
        .await;
        assert!(landed);
        assert_eq!(calls, 2);
        let rows: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM t WHERE x = 2")
            .fetch_one(&other)
            .await
            .unwrap();
        assert_eq!(rows, 1);
    }

    async fn counter_db() -> TempDb {
        let db = TempDb::new().await;
        sqlx::query("CREATE TABLE g2_counter (n INTEGER PRIMARY KEY)")
            .execute(&db.pool)
            .await
            .unwrap();
        db
    }

    /// The bug `begin_write` exists for: a deferred transaction reads, another writer commits, and
    /// the first one's write fails at once as busy, whatever the busy_timeout is.
    #[tokio::test]
    async fn a_deferred_read_then_write_fails_busy_when_another_writer_commits_between() {
        let db = counter_db().await;
        let mut tx = db.pool.begin().await.unwrap();
        let _: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM g2_counter")
            .fetch_one(&mut *tx)
            .await
            .unwrap();
        sqlx::query("INSERT INTO g2_counter (n) VALUES (100)")
            .execute(&db.pool)
            .await
            .unwrap();
        let started = std::time::Instant::now();
        let error = sqlx::query("INSERT INTO g2_counter (n) VALUES (101)")
            .execute(&mut *tx)
            .await
            .unwrap_err();
        assert!(is_busy(&error), "{error}");
        assert!(
            started.elapsed() < BUSY_TIMEOUT,
            "a stale snapshot does not wait for the lock"
        );
        drop(tx);
        db.close().await;
    }

    /// Concurrent read-then-write transactions through `begin_write`, on a WAL file with the
    /// production busy_timeout: every one lands, and none reads a stale count.
    #[tokio::test]
    async fn begin_write_serializes_concurrent_read_then_write_transactions() {
        const WRITERS: i64 = 8;
        let db = counter_db().await;
        let mut tasks = Vec::new();
        for _ in 0..WRITERS {
            let pool = db.pool.clone();
            tasks.push(tokio::spawn(async move {
                let mut tx = begin_write(&pool).await?;
                let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM g2_counter")
                    .fetch_one(&mut *tx)
                    .await?;
                // Holds the lock long enough that the others genuinely queue behind it.
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
                sqlx::query("INSERT INTO g2_counter (n) VALUES (?)")
                    .bind(count + 1)
                    .execute(&mut *tx)
                    .await?;
                tx.commit().await
            }));
        }
        for task in tasks {
            task.await.unwrap().expect("a begin_write writer lost");
        }
        let rows: Vec<i64> = sqlx::query_scalar("SELECT n FROM g2_counter ORDER BY n")
            .fetch_all(&db.pool)
            .await
            .unwrap();
        assert_eq!(rows, (1..=WRITERS).collect::<Vec<_>>());
        db.close().await;
    }

    /// G4: a burst of writers queued behind a held write lock must not take the readers'
    /// connections. Real WAL file, production busy_timeout and acquire timeout.
    #[tokio::test]
    async fn a_burst_of_writers_does_not_starve_readers_of_connections() {
        const WRITERS: usize = 40;
        let db = counter_db().await;
        let holder = begin_write(&db.pool).await.unwrap();
        let mut tasks = Vec::new();
        for n in 0..WRITERS {
            let pool = db.pool.clone();
            tasks.push(tokio::spawn(async move {
                let mut tx = begin_write(&pool).await?;
                sqlx::query("INSERT INTO g2_counter (n) VALUES (?)")
                    .bind(n as i64 + 1000)
                    .execute(&mut *tx)
                    .await?;
                tx.commit().await
            }));
        }
        // Let the burst reach the lock.
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        // Readers still get a connection at once, several at a time, while the writers wait.
        for _ in 0..5 {
            let mut held = Vec::new();
            // The holder pins one connection and the gate lets WRITE_GATE_PERMITS waiters pin one each.
            for _ in 0..(POOL_MAX_CONNECTIONS as usize - WRITE_GATE_PERMITS - 1) {
                held.push(
                    tokio::time::timeout(std::time::Duration::from_secs(3), db.pool.acquire())
                        .await
                        .expect("a reader waited for a connection under a write burst")
                        .unwrap(),
                );
            }
            drop(held);
        }
        holder.rollback().await.unwrap();
        for task in tasks {
            task.await.unwrap().expect("a queued writer lost");
        }
        let rows: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM g2_counter")
            .fetch_one(&db.pool)
            .await
            .unwrap();
        assert_eq!(rows, WRITERS as i64);
        db.close().await;
    }

    #[tokio::test]
    async fn begin_write_retries_while_the_lock_is_held_and_gives_up_after_the_attempts() {
        use sqlx::Executor;
        // The pool does not wait for the lock, so each attempt fails busy at once.
        let (_dir, holder, other) = locked_database().await;
        let started = std::time::Instant::now();
        let error = begin_write(&other).await.unwrap_err();
        assert!(is_busy(&error));
        assert!(started.elapsed() >= BEGIN_WRITE_PAUSE * (BEGIN_WRITE_ATTEMPTS - 1));
        // Once the lock is free it lands.
        holder.lock().await.execute("ROLLBACK").await.unwrap();
        let tx = begin_write(&other).await.unwrap();
        tx.rollback().await.unwrap();
    }

    /// Collects what the daemon logs while a test runs.
    #[derive(Clone, Default)]
    struct LogSink(std::sync::Arc<std::sync::Mutex<Vec<u8>>>);

    impl std::io::Write for LogSink {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for LogSink {
        type Writer = LogSink;
        fn make_writer(&'a self) -> LogSink {
            self.clone()
        }
    }

    /// The process-wide capture of everything this test binary logs, installed on first use.
    ///
    /// A scoped (`set_default`) subscriber cannot be made deterministic here: tracing caches each
    /// callsite's interest per process, and sibling tests running on other threads register and
    /// rebuild callsites against whatever dispatchers exist at that instant, so the ERROR callsite
    /// could be left cached as "never" for the capturing thread. A global subscriber is part of
    /// every interest computation on every thread, so no ordering of the other tests can starve it.
    /// Nothing else in this crate's tests installs a global subscriber (`logging::init` is not
    /// called from a test; its own test uses a scoped one, which only wins on its own thread).
    fn captured_logs() -> &'static LogSink {
        static CAPTURE: std::sync::OnceLock<LogSink> = std::sync::OnceLock::new();
        CAPTURE.get_or_init(|| {
            let sink = LogSink::default();
            let subscriber = tracing_subscriber::fmt()
                .with_writer(sink.clone())
                .with_ansi(false)
                .finish();
            tracing::subscriber::set_global_default(subscriber)
                .expect("no other test in this crate may install a global subscriber");
            sink
        })
    }

    #[tokio::test]
    async fn retry_write_runs_a_busy_statement_again_and_returns_its_value() {
        let mut calls = 0;

        let value = retry_write(|| {
            calls += 1;
            let first = calls == 1;
            async move {
                if first {
                    Err(sqlx::Error::PoolTimedOut)
                } else {
                    Ok(7)
                }
            }
        })
        .await;

        assert_eq!(value.unwrap(), 7);
        assert_eq!(calls, 2);
    }

    #[tokio::test]
    async fn retry_write_gives_up_after_the_attempts_and_skips_other_errors() {
        let mut calls = 0;
        let busy: Result<(), _> = retry_write(|| {
            calls += 1;
            async { Err(sqlx::Error::PoolTimedOut) }
        })
        .await;
        assert!(busy.is_err());
        assert_eq!(calls, BEGIN_WRITE_ATTEMPTS);

        let mut calls = 0;
        let other: Result<(), _> = retry_write(|| {
            calls += 1;
            async { Err(sqlx::Error::RowNotFound) }
        })
        .await;
        assert!(other.is_err());
        assert_eq!(calls, 1);
    }

    #[tokio::test]
    async fn settle_write_gives_up_after_three_busy_attempts_and_says_so() {
        let sink = captured_logs();
        let (_dir, _holder, other) = locked_database().await;
        let mut calls = 0u32;
        // A `what` no other test uses, so the assertions read this test's own line.
        let landed = settle_write("gives-up row", 4242, || {
            calls += 1;
            let other = other.clone();
            async move {
                sqlx::query("INSERT INTO t VALUES (2)")
                    .execute(&other)
                    .await
            }
        })
        .await;
        assert!(!landed);
        assert_eq!(calls, SETTLE_ATTEMPTS);
        let logged = String::from_utf8(sink.0.lock().unwrap().clone()).unwrap();
        let line = logged
            .lines()
            .find(|l| l.contains("gives-up row"))
            .unwrap_or_else(|| panic!("no line names the row: {logged}"));
        assert!(line.contains("ERROR"), "{line}");
        assert!(line.contains("4242"), "{line}");
    }

    #[tokio::test]
    async fn settle_write_does_not_retry_an_error_that_is_not_busy() {
        let pool = crate::testdb::fresh_pool().await;
        let mut calls = 0u32;
        let landed = settle_write("test row", 1, || {
            calls += 1;
            let pool = pool.clone();
            async move {
                sqlx::query("UPDATE no_such_table SET x = 1")
                    .execute(&pool)
                    .await
            }
        })
        .await;
        assert!(!landed);
        assert_eq!(calls, 1);
    }

    fn logged() -> String {
        String::from_utf8(captured_logs().0.lock().unwrap().clone()).unwrap()
    }

    #[tokio::test]
    async fn a_write_transaction_held_past_the_threshold_warns_with_its_caller_on_commit() {
        captured_logs();
        let db = TempDb::new().await;
        let site = std::panic::Location::caller();
        let key = load::site_key(site);
        let tx = begin_write_at(&db.pool, site, std::time::Duration::from_millis(5))
            .await
            .unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(60)).await;
        tx.commit().await.unwrap();

        let logged = logged();
        let line = logged
            .lines()
            .find(|l| l.contains(&key) && l.contains("held the write lock"))
            .unwrap_or_else(|| panic!("no hold warning for {key}: {logged}"));
        assert!(line.contains("WARN"), "{line}");
        assert!(line.contains("commit"), "{line}");
        let snapshot = load::global().snapshot_now();
        assert_eq!(snapshot.sites[&key].holds_over_threshold, 1);
        assert!(snapshot.sites[&key].longest_hold_ms >= 5);
        db.close().await;
    }

    #[tokio::test]
    async fn a_measured_transaction_on_a_given_pool_warns_with_its_caller_when_held_long() {
        captured_logs();
        let db = TempDb::new().await;
        let site = std::panic::Location::caller();
        let key = load::site_key(site);
        let tx = begin_measured_at(&db.pool, site, std::time::Duration::from_millis(5))
            .await
            .unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(60)).await;
        tx.commit().await.unwrap();

        let logged = logged();
        let line = logged
            .lines()
            .find(|l| l.contains(&key) && l.contains("held the write lock"))
            .unwrap_or_else(|| panic!("no hold warning for {key}: {logged}"));
        assert!(line.contains("commit"), "{line}");
        db.close().await;
    }

    #[tokio::test]
    async fn a_write_transaction_held_past_the_threshold_warns_on_rollback_too() {
        captured_logs();
        let db = TempDb::new().await;
        let site = std::panic::Location::caller();
        let key = load::site_key(site);
        let tx = begin_write_at(&db.pool, site, std::time::Duration::from_millis(5))
            .await
            .unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(60)).await;
        tx.rollback().await.unwrap();

        let logged = logged();
        let line = logged
            .lines()
            .find(|l| l.contains(&key) && l.contains("held the write lock"))
            .unwrap_or_else(|| panic!("no hold warning for {key}: {logged}"));
        assert!(line.contains("rollback"), "{line}");
        db.close().await;
    }

    #[tokio::test]
    async fn a_short_write_transaction_is_not_warned_about() {
        captured_logs();
        let db = TempDb::new().await;
        let site = std::panic::Location::caller();
        let key = load::site_key(site);
        let tx = begin_write_at(&db.pool, site, std::time::Duration::from_secs(60))
            .await
            .unwrap();
        tx.commit().await.unwrap();

        assert!(
            !logged()
                .lines()
                .any(|l| l.contains(&key) && l.contains("held the write lock")),
        );
        let snapshot = load::global().snapshot_now();
        assert_eq!(snapshot.sites[&key].holds_over_threshold, 0);
        // The next transaction on the same connection is measured on its own.
        let tx = begin_write_at(&db.pool, site, std::time::Duration::from_millis(5))
            .await
            .unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(60)).await;
        tx.commit().await.unwrap();
        assert_eq!(
            load::global().snapshot_now().sites[&key].holds_over_threshold,
            1
        );
        db.close().await;
    }

    #[tokio::test]
    async fn begin_write_records_its_wait_and_its_write() {
        let db = TempDb::new().await;
        let before = load::global().snapshot_now();
        let waits =
            |s: &load::LoadSnapshot| s.pools.get("shared").map_or(0, |p| p.acquire_wait.total());
        let writes = |s: &load::LoadSnapshot| s.pools.get("shared").map_or(0, |p| p.writes_total);
        let tx = begin_write(&db.pool).await.unwrap();
        tx.commit().await.unwrap();
        let after = load::global().snapshot_now();
        // Other tests share the global counters, so only the direction is asserted.
        assert!(waits(&after) > waits(&before));
        assert!(writes(&after) > writes(&before));
        db.close().await;
    }

    #[tokio::test]
    async fn begin_write_counts_a_lock_failure_for_its_caller() {
        let (_dir, _holder, other) = locked_database().await;
        let site = std::panic::Location::caller();
        let key = load::site_key(site);
        let error = begin_write_at(&other, site, load::LOCK_HOLD_WARN)
            .await
            .unwrap_err();
        assert!(is_busy(&error));
        // One failed attempt per try: the counter is per failed call, once.
        let snapshot = load::global().snapshot_now();
        assert_eq!(snapshot.sites[&key].locked_total, 1);
    }

    #[tokio::test]
    async fn a_read_slower_than_the_threshold_logs_its_caller() {
        captured_logs();
        let site = std::panic::Location::caller();
        let key = load::site_key(site);
        load::watched(
            site,
            std::time::Duration::from_millis(5),
            tokio::time::sleep(std::time::Duration::from_millis(40)),
        )
        .await;
        let logged = logged();
        let line = logged
            .lines()
            .find(|l| l.contains(&key) && l.contains("slow read"))
            .unwrap_or_else(|| panic!("no slow-read warning for {key}: {logged}"));
        assert!(line.contains("WARN"), "{line}");

        // A fast one leaves nothing, and an abandoned slow one still does.
        let fast_site = std::panic::Location::caller();
        load::watched(fast_site, std::time::Duration::from_secs(60), async {}).await;
        assert!(
            !self::logged()
                .lines()
                .any(|l| l.contains(&load::site_key(fast_site)) && l.contains("slow read"))
        );
    }

    #[test]
    fn a_checkpoint_is_logged_by_what_it_did_and_how_long_it_took() {
        let report = |busy, checkpointed, millis| CheckpointReport {
            mode: "PASSIVE",
            busy,
            log_frames: 10,
            checkpointed,
            elapsed: std::time::Duration::from_millis(millis),
        };
        // Idle and quick: debug only.
        assert_eq!(
            checkpoint_severity(&report(0, 0, 5)),
            CheckpointSeverity::Debug
        );
        // Moved frames, was blocked, or was slowish: info.
        assert_eq!(
            checkpoint_severity(&report(0, 4, 5)),
            CheckpointSeverity::Info
        );
        assert_eq!(
            checkpoint_severity(&report(1, 0, 5)),
            CheckpointSeverity::Info
        );
        assert_eq!(
            checkpoint_severity(&report(0, 0, 101)),
            CheckpointSeverity::Info
        );
        assert_eq!(
            checkpoint_severity(&report(0, 0, 100)),
            CheckpointSeverity::Debug
        );
        // Over a second: warn, whatever else.
        assert_eq!(
            checkpoint_severity(&report(0, 0, 1_001)),
            CheckpointSeverity::Warn
        );
    }

    #[tokio::test]
    async fn a_checkpoint_and_a_truncate_still_answer_and_log() {
        let db = TempDb::new().await;
        // Both end in `log_checkpoint`; the value they return is unchanged.
        let frames = checkpoint_wal(&db.pool, false).await.unwrap();
        assert!(frames >= 0);
        assert!(truncate_wal(&db.pool).await.unwrap());
        db.close().await;
    }

    #[tokio::test]
    async fn the_database_sample_reaches_the_load_snapshot() {
        let db = TempDb::new().await;
        log_db_sample(&db.pool).await;
        let sample = load::global()
            .snapshot_now()
            .db_sample
            .expect("a sample was taken");
        assert!(sample.page_count > 0);
        assert!(sample.page_size >= 512);
        db.close().await;
    }

    /// Two branches, two migrations, one number, and a merge that says nothing.
    ///
    /// `_sqlx_migrations.version` is the PRIMARY KEY, so a repeated number is neither a merge
    /// conflict nor a compile error: it is a panic inside `open` on the next start, after the
    /// first file of the pair was already applied and committed. The winner is recorded with its
    /// checksum, so only the loser can still be renumbered; rename the winner and every database
    /// that ran it refuses to open.
    ///
    /// The migrator's own list is walked rather than the directory, so this cannot drift from what
    /// ships: it is the same embedded list `open` runs.
    #[test]
    fn no_two_migrations_claim_the_same_version() {
        use std::collections::BTreeMap;

        let mut claimed: BTreeMap<i64, String> = BTreeMap::new();
        for migration in crate::storage::MIGRATOR.iter() {
            let description = migration.description.to_string();
            if let Some(first) = claimed.insert(migration.version, description.clone()) {
                panic!(
                    "migration {} is claimed twice, by '{first}' and by '{description}' -- \
                     renumber the one no database has applied yet",
                    migration.version
                );
            }
        }
    }

    /// Every column of `runs` as `(name, declared type, not null, default)`, in table order.
    async fn runs_columns(pool: &SqlitePool) -> Vec<(String, String, bool, Option<String>)> {
        sqlx::query_as(
            "SELECT name, type, \"notnull\", dflt_value FROM pragma_table_info('runs') ORDER BY cid",
        )
        .fetch_all(pool)
        .await
        .unwrap()
    }

    /// Every stored value of `runs`, quoted, keyed by row and column — a byte-level snapshot.
    async fn runs_values(pool: &SqlitePool) -> Vec<(i64, String, String)> {
        let mut values = Vec::new();
        for (column, ..) in runs_columns(pool).await {
            let rows: Vec<(i64, String)> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
                "SELECT id, quote(\"{column}\") FROM runs ORDER BY id"
            )))
            .fetch_all(pool)
            .await
            .unwrap();
            values.extend(rows.into_iter().map(|(id, v)| (id, column.clone(), v)));
        }
        values.sort();
        values
    }

    async fn schema_of(pool: &SqlitePool, sql: &str) -> Vec<String> {
        sqlx::query_scalar(sqlx::AssertSqlSafe(sql.to_owned()))
            .fetch_all(pool)
            .await
            .unwrap()
    }

    /// Migration `0154` rebuilds `runs` with its large text columns last.
    ///
    /// SQLite keeps a value too large for its page in a chain of overflow pages, and reading any
    /// column declared AFTER that value means walking the chain, so `budget`'s scan of
    /// `mode`/`cost_usd`/`created_at` read every run's whole output. The rebuild may move columns
    /// and nothing else: every row, value, default, index, foreign key and the AUTOINCREMENT
    /// high-water mark has to come out unchanged.
    #[tokio::test]
    async fn migration_0154_moves_the_large_runs_columns_last_and_keeps_everything_else() {
        let pool = crate::testdb::pool_migrated_through(153).await;
        // The real pool runs with foreign keys on; the rebuild has to survive that.
        sqlx::query("PRAGMA foreign_keys = ON")
            .execute(&pool)
            .await
            .unwrap();

        let big = "x".repeat(20_000);
        for (id, successor) in [(1_i64, None), (2, Some(1_i64)), (3, None)] {
            sqlx::query(
                "INSERT INTO runs (id, project_id, prompt, status, stdout, stderr, gate_output, \
                 created_at, mode, cost_usd, successor_run_id, tools_used, thought) \
                 VALUES (?, 'p', 'ask', 'completed', ?, 'err', 'gate', '2026-10-01T00:00:00Z', \
                 'shadow', 0.25, ?, '[\"Read\"]', 'hm')",
            )
            .bind(id)
            .bind(&big)
            .bind(successor)
            .execute(&pool)
            .await
            .unwrap();
        }
        // The high-water mark sits above the highest surviving id; a rebuild that re-derived it
        // from the rows would hand id 3 out again.
        sqlx::query("DELETE FROM runs WHERE id = 3")
            .execute(&pool)
            .await
            .unwrap();

        let columns_before = runs_columns(&pool).await;
        let values_before = runs_values(&pool).await;
        let indexes_before = schema_of(
            &pool,
            "SELECT sql FROM sqlite_master WHERE type = 'index' AND tbl_name = 'runs' \
             AND sql IS NOT NULL ORDER BY name",
        )
        .await;
        let children_before = schema_of(
            &pool,
            "SELECT m.name || '.' || f.\"from\" FROM sqlite_master m, pragma_foreign_key_list(m.name) f \
             WHERE m.type = 'table' AND f.\"table\" = 'runs' ORDER BY 1",
        )
        .await;

        // 0154 alone: later migrations may append columns with `ADD COLUMN`, which is not this
        // rebuild moving anything.
        crate::testdb::apply_migration(&pool, 154).await;

        let columns_after = runs_columns(&pool).await;
        let tail: Vec<&str> = columns_after[columns_after.len() - 7..]
            .iter()
            .map(|(name, ..)| name.as_str())
            .collect();
        assert_eq!(
            tail,
            [
                "tools_used",
                "prompt_images",
                "thought",
                "prompt",
                "gate_output",
                "stderr",
                "stdout"
            ]
        );
        let mut sorted_before = columns_before.clone();
        let mut sorted_after = columns_after.clone();
        sorted_before.sort();
        sorted_after.sort();
        assert_eq!(
            sorted_after, sorted_before,
            "a column changed beyond its position"
        );
        assert_eq!(runs_values(&pool).await, values_before);
        assert_eq!(
            schema_of(
                &pool,
                "SELECT sql FROM sqlite_master WHERE type = 'index' AND tbl_name = 'runs' \
                 AND sql IS NOT NULL ORDER BY name",
            )
            .await,
            indexes_before
        );
        assert_eq!(
            schema_of(
                &pool,
                "SELECT m.name || '.' || f.\"from\" FROM sqlite_master m, pragma_foreign_key_list(m.name) f \
                 WHERE m.type = 'table' AND f.\"table\" = 'runs' ORDER BY 1",
            )
            .await,
            children_before
        );
        let violations: Vec<String> =
            sqlx::query_scalar("SELECT \"table\" FROM pragma_foreign_key_check")
                .fetch_all(&pool)
                .await
                .unwrap();
        assert!(violations.is_empty(), "{violations:?}");
        let foreign_keys: i64 = sqlx::query_scalar("PRAGMA foreign_keys")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(
            foreign_keys, 1,
            "the migration must hand the connection back with foreign keys on"
        );

        let next: i64 = sqlx::query_scalar(
            "INSERT INTO runs (prompt, status, created_at) VALUES ('q', 'running', 'now') RETURNING id",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(next, 4);
    }

    /// Migration `0312` adds `runs.successor_reason` and backfills it from recorded facts only.
    #[tokio::test]
    async fn migration_0312_backfills_the_successor_reason_from_recorded_facts() {
        let pool = crate::testdb::pool_migrated_through(311).await;
        for (id, pending) in [
            (1_i64, None),
            (2, None),
            (3, None),
            (4, Some(9_i64)),
            (5, None),
            (6, None),
            (7, None),
        ] {
            sqlx::query(
                "INSERT INTO runs (id, prompt, status, mode, created_at, successor_run_id, \
                 pending_resume_proposal_id) \
                 VALUES (?, 'p', 'completed', 'real', '2026-10-01T00:00:00Z', NULL, ?)",
            )
            .bind(id)
            .bind(pending)
            .execute(&pool)
            .await
            .unwrap();
        }
        // `successor_run_id` is a self-reference: link it once every run exists.
        for (id, successor) in [(1_i64, 2_i64), (3, 4), (5, 6)] {
            sqlx::query("UPDATE runs SET successor_run_id = ? WHERE id = ?")
                .bind(successor)
                .bind(id)
                .execute(&pool)
                .await
                .unwrap();
        }
        sqlx::query(
            "INSERT INTO run_events (run_id, seq, kind, payload, created_at) \
             VALUES (1, 0, 'context_handoff', '{}', '2026-10-01T00:00:00Z')",
        )
        .execute(&pool)
        .await
        .unwrap();

        crate::testdb::apply_migrations_after(&pool, 311).await;

        let reasons: Vec<(i64, Option<String>)> =
            sqlx::query_as("SELECT id, successor_reason FROM runs ORDER BY id")
                .fetch_all(&pool)
                .await
                .unwrap();
        let reason = |id: i64| reasons.iter().find(|(i, _)| *i == id).unwrap().1.as_deref();
        assert_eq!(reason(1), Some("context_full"));
        assert_eq!(reason(3), Some("approval_approved"));
        assert_eq!(reason(5), None);
        assert_eq!(reason(7), None);
    }

    /// Every stored value of `table`, quoted and joined, keyed by `id` — a byte-level snapshot of
    /// the named columns.
    async fn rows_of(pool: &SqlitePool, table: &str, columns: &[&str]) -> Vec<(i64, String)> {
        let quoted = columns
            .iter()
            .map(|c| format!("quote({c})"))
            .collect::<Vec<_>>()
            .join(" || '|' || ");
        sqlx::query_as(sqlx::AssertSqlSafe(format!(
            "SELECT id, {quoted} FROM {table} ORDER BY id"
        )))
        .fetch_all(pool)
        .await
        .unwrap()
    }

    /// The constraints `0229` promises, whichever way the table was filled.
    async fn assert_job_nodes_keys(pool: &SqlitePool) {
        let insert = |node: &'static str, ordinal: Option<i64>, round: i64| {
            let pool = pool.clone();
            async move {
                sqlx::query(
                    "INSERT INTO job_nodes (job_id, node_id, ordinal, description, status, round) \
                     VALUES (1, ?, ?, 'x', 'pending', ?)",
                )
                .bind(node)
                .bind(ordinal)
                .bind(round)
                .execute(&pool)
                .await
            }
        };
        // An item ordinal is unique per (job, node), not per job.
        assert!(insert("implement", Some(0), 0).await.is_err());
        insert("review", Some(0), 0).await.unwrap();
        // A node outside a fan-out is unique per (job, node, round).
        insert("plan", None, 0).await.unwrap();
        assert!(insert("plan", None, 0).await.is_err());
        insert("plan", None, 1).await.unwrap();
    }

    /// Migration `0229` renames `job_items` to `job_nodes`, adds `node_id` and makes `ordinal`
    /// nullable. Other tables hold the row ids and name the table in `REFERENCES`: every id must
    /// survive, and the references must follow the rename.
    #[tokio::test]
    async fn migration_0229_renames_job_items_and_keeps_every_id_and_reference() {
        let pool = crate::testdb::pool_migrated_through(228).await;
        sqlx::query("PRAGMA foreign_keys = ON")
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query(
            "INSERT INTO agents (id, name, speciality, prompt, created_at, updated_at) \
             VALUES ('a1', 'a1', 's', 'p', '2026-10-01T00:00:00Z', '2026-10-01T00:00:00Z')",
        )
        .execute(&pool)
        .await
        .unwrap();
        for _ in 0..2 {
            sqlx::query(
                "INSERT INTO jobs (project_id, project_root, status, max_items, created_at) \
                 VALUES ('p', 'C:/work', 'implementing', 5, '2026-10-01T00:00:00Z')",
            )
            .execute(&pool)
            .await
            .unwrap();
        }
        // Ids 1..4; `full` rows have every column non-NULL.
        for (job, ordinal, full) in [
            (1_i64, 0_i64, false),
            (1, 1, true),
            (1, 2, false),
            (2, 0, true),
        ] {
            sqlx::query(
                "INSERT INTO job_items (job_id, ordinal, description, status, run_id, gate_status, \
                 checkpoint_sha, round, files, gate_attempts, gate_output, merge_base_sha, \
                 depends_on, agent_id) \
                 VALUES (?, ?, 'item', 'passed', ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
            )
            .bind(job)
            .bind(ordinal)
            .bind(full.then_some(1_i64))
            .bind(full.then_some("passed"))
            .bind(full.then_some("abc123"))
            .bind(if full { 1_i64 } else { 0 })
            .bind(full.then_some("[\"a\"]"))
            .bind(if full { 2_i64 } else { 0 })
            .bind(full.then_some("gate said no"))
            .bind(full.then_some("def456"))
            .bind(full.then_some("[0]"))
            .bind(full.then_some("a1"))
            .execute(&pool)
            .await
            .unwrap();
        }
        sqlx::query(
            "INSERT INTO runs (id, prompt, status, created_at, item_id) \
             VALUES (1, 'q', 'completed', 'now', 2)",
        )
        .execute(&pool)
        .await
        .unwrap();
        let known: i64 = sqlx::query_scalar(
            "INSERT INTO knowledge (layer, scope_kind, scope_id, source, kind, title, body, status, \
             created_at) VALUES ('semantic', 'project', 'p', 'run', 'memory', 't', 'b', 'active', \
             '2026-10-01T00:00:00Z') RETURNING id",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO run_knowledge (run_id, knowledge_id, shown, s_fts, s_scope, s_structure, \
             s_recency, s_use, at, item_id) \
             VALUES (1, ?, 1, 0.0, 1.0, 0.0, 0.0, 0.0, '2026-10-01T00:00:00Z', 3)",
        )
        .bind(known)
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO project_slots (project_id, slot, owner_kind, owner_id, claimed_at) \
             VALUES ('p', 0, 'item', 2, '2026-10-01T00:00:00Z')",
        )
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO worktrees (owner_kind, owner_id, project_id, project_root, path, branch, \
             created_at) VALUES ('item', 2, 'p', 'C:/work', 'C:/wt/2', 'wt/2', '2026-10-01T00:00:00Z')",
        )
        .execute(&pool)
        .await
        .unwrap();

        const COLUMNS: [&str; 14] = [
            "job_id",
            "ordinal",
            "description",
            "status",
            "run_id",
            "gate_status",
            "checkpoint_sha",
            "round",
            "files",
            "gate_attempts",
            "gate_output",
            "merge_base_sha",
            "depends_on",
            "agent_id",
        ];
        let before = rows_of(&pool, "job_items", &COLUMNS).await;
        assert_eq!(before.len(), 4);

        crate::testdb::apply_migration(&pool, 229).await;

        let tables: Vec<String> = sqlx::query_scalar(
            "SELECT name FROM sqlite_master WHERE type = 'table' AND name IN ('job_items', 'job_nodes')",
        )
        .fetch_all(&pool)
        .await
        .unwrap();
        assert_eq!(tables, ["job_nodes"]);
        assert_eq!(rows_of(&pool, "job_nodes", &COLUMNS).await, before);
        let node_ids: Vec<String> = sqlx::query_scalar("SELECT node_id FROM job_nodes ORDER BY id")
            .fetch_all(&pool)
            .await
            .unwrap();
        assert_eq!(node_ids, ["implement"; 4]);

        let violations: Vec<String> =
            sqlx::query_scalar("SELECT \"table\" FROM pragma_foreign_key_check")
                .fetch_all(&pool)
                .await
                .unwrap();
        assert!(violations.is_empty(), "{violations:?}");
        // The rename-first trick: the children now name the new table.
        for child in ["runs", "run_knowledge"] {
            let parent: String = sqlx::query_scalar(
                "SELECT \"table\" FROM pragma_foreign_key_list(?) WHERE \"from\" = 'item_id'",
            )
            .bind(child)
            .fetch_one(&pool)
            .await
            .unwrap();
            assert_eq!(parent, "job_nodes", "{child}.item_id");
        }
        for (table, owner) in [("project_slots", 2_i64), ("worktrees", 2)] {
            let resolved: i64 = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
                "SELECT COUNT(*) FROM {table} t JOIN job_nodes n ON n.id = t.owner_id \
                 WHERE t.owner_kind = 'item' AND n.id = {owner}"
            )))
            .fetch_one(&pool)
            .await
            .unwrap();
            assert_eq!(resolved, 1, "{table}");
        }
        let foreign_keys: i64 = sqlx::query_scalar("PRAGMA foreign_keys")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(foreign_keys, 1);

        assert_job_nodes_keys(&pool).await;
    }

    /// The same migration on a database with no rows builds the same keys.
    #[tokio::test]
    async fn migration_0229_on_an_empty_database_builds_the_same_schema() {
        let pool = crate::testdb::fresh_pool().await;
        sqlx::query(
            "INSERT INTO jobs (project_id, project_root, status, max_items, created_at) \
             VALUES ('p', 'C:/work', 'running', 5, '2026-10-01T00:00:00Z')",
        )
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO job_nodes (job_id, node_id, ordinal, description, status) \
             VALUES (1, 'implement', 0, 'item', 'pending')",
        )
        .execute(&pool)
        .await
        .unwrap();
        assert_job_nodes_keys(&pool).await;
        let old: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM sqlite_master WHERE tbl_name = 'job_items'")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(old, 0);
    }

    /// Migration `0231` takes the phase names out of `jobs.status`, gives every live job already
    /// past planning a passed `plan` node row, drops the write-only `stage_cursor` and adds the
    /// graph snapshot columns.
    #[tokio::test]
    async fn migration_0231_rewrites_phases_backfills_plan_rows_and_drops_stage_cursor() {
        let pool = crate::testdb::pool_migrated_through(230).await;
        // (status, resume_status, items, expected status, expected resume, plan row expected)
        #[allow(clippy::type_complexity)]
        let cases: [(&str, Option<&str>, i64, &str, Option<&str>, bool); 11] = [
            ("planning", None, 0, "running", None, false),
            ("implementing", None, 2, "running", None, true),
            ("implementing", None, 0, "running", None, true),
            ("gating", None, 1, "running", None, true),
            ("reviewing", None, 1, "running", None, true),
            (
                "waiting",
                Some("planning"),
                0,
                "waiting",
                Some("running"),
                false,
            ),
            (
                "waiting",
                Some("implementing"),
                1,
                "waiting",
                Some("running"),
                true,
            ),
            (
                "awaiting_approval",
                Some("gating"),
                1,
                "awaiting_approval",
                Some("running"),
                true,
            ),
            ("completed", None, 1, "completed", None, false),
            ("cancelled", None, 0, "cancelled", None, false),
            ("interrupted", None, 1, "interrupted", None, false),
        ];
        for (index, (status, resume, items, ..)) in cases.iter().enumerate() {
            let job = index as i64 + 1;
            sqlx::query(
                "INSERT INTO jobs (id, project_id, project_root, prompt, status, resume_status, \
                 max_items, head_sha, stage_cursor, created_at) \
                 VALUES (?, 'p', 'C:/work', 'do it', ?, ?, 5, 'sha1', ?, '2026-10-01T00:00:00Z')",
            )
            .bind(job)
            .bind(status)
            .bind(resume)
            .bind(if index == 1 { 3_i64 } else { 0 })
            .execute(&pool)
            .await
            .unwrap();
            for ordinal in 0..*items {
                sqlx::query(
                    "INSERT INTO job_nodes (job_id, node_id, ordinal, description, status) \
                     VALUES (?, 'implement', ?, 'item', 'pending')",
                )
                .bind(job)
                .bind(ordinal)
                .execute(&pool)
                .await
                .unwrap();
            }
        }

        crate::testdb::apply_migration(&pool, 231).await;

        for (index, (status, _, _, want_status, want_resume, want_plan)) in cases.iter().enumerate()
        {
            let job = index as i64 + 1;
            let (got_status, got_resume, prompt, head): (String, Option<String>, String, String) =
                sqlx::query_as(
                    "SELECT status, resume_status, prompt, head_sha FROM jobs WHERE id = ?",
                )
                .bind(job)
                .fetch_one(&pool)
                .await
                .unwrap();
            assert_eq!(got_status, *want_status, "job {job} ({status})");
            assert_eq!(got_resume.as_deref(), *want_resume, "job {job} resume");
            assert_eq!((prompt.as_str(), head.as_str()), ("do it", "sha1"));
            let plan_rows: i64 = sqlx::query_scalar(
                "SELECT COUNT(*) FROM job_nodes WHERE job_id = ? AND node_id = 'plan' \
                 AND ordinal IS NULL AND status = 'passed' AND round = 0",
            )
            .bind(job)
            .fetch_one(&pool)
            .await
            .unwrap();
            assert_eq!(
                plan_rows,
                i64::from(*want_plan),
                "job {job} ({status}) plan row"
            );
        }

        let columns: Vec<String> = sqlx::query_scalar("SELECT name FROM pragma_table_info('jobs')")
            .fetch_all(&pool)
            .await
            .unwrap();
        assert!(!columns.contains(&"stage_cursor".to_owned()));
        for added in ["graph_snapshot", "graph_bundle_ref", "graph_bundle_hash"] {
            assert!(columns.contains(&added.to_owned()), "{added}");
        }
        let filled: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM jobs WHERE graph_snapshot IS NOT NULL \
             OR graph_bundle_ref IS NOT NULL OR graph_bundle_hash IS NOT NULL",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(filled, 0);
    }

    /// Migration `0247` cuts the automatic chat history at the newest run.
    #[tokio::test]
    async fn migration_0247_seeds_the_history_cut_at_the_newest_run() {
        let pool = crate::testdb::pool_migrated_through(246).await;
        for _ in 0..3 {
            sqlx::query(
                "INSERT INTO runs (prompt, status, mode, created_at) \
                 VALUES ('p', 'completed', 'assistant', '2026-10-01T00:00:00Z')",
            )
            .execute(&pool)
            .await
            .unwrap();
        }
        crate::testdb::apply_migrations_after(&pool, 246).await;
        let cut: String = sqlx::query_scalar(
            "SELECT value FROM schema_meta WHERE key = 'distiller.chat_floor_run_id'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(cut, "3");

        let empty = crate::testdb::pool_migrated_through(246).await;
        crate::testdb::apply_migrations_after(&empty, 246).await;
        let cut: String = sqlx::query_scalar(
            "SELECT value FROM schema_meta WHERE key = 'distiller.chat_floor_run_id'",
        )
        .fetch_one(&empty)
        .await
        .unwrap();
        assert_eq!(cut, "0");
    }

    /// Migrations `0198` and `0202` index the `runs` lookups that were full scans of a 229 MB table.
    #[tokio::test]
    async fn the_runs_lookups_by_job_status_and_project_use_an_index() {
        let pool = crate::testdb::fresh_pool().await;
        for (sql, index) in [
            (
                "SELECT id, stdout FROM runs WHERE job_id = 1 AND stage = 'review' ORDER BY id",
                "idx_runs_job_id",
            ),
            (
                "SELECT id FROM runs WHERE status = 'awaiting_approval'",
                "runs_by_status_created",
            ),
            (
                "SELECT 1 FROM runs WHERE project_id = 'p' AND status = 'running'",
                "runs_by_project_status",
            ),
        ] {
            // `EXPLAIN QUERY PLAN` has four columns; the detail is the last.
            let detail: Vec<(i64, i64, i64, String)> =
                sqlx::query_as(sqlx::AssertSqlSafe(format!("EXPLAIN QUERY PLAN {sql}")))
                    .fetch_all(&pool)
                    .await
                    .unwrap();
            assert!(
                detail.iter().any(|row| row.3.contains(index)),
                "{sql} does not use {index}: {detail:?}"
            );
        }
    }

    /// Reads every tuning pragma on one connection of `pool`: (mmap_size, cache_size,
    /// wal_autocheckpoint, temp_store).
    async fn tuning_pragmas(pool: &SqlitePool) -> (i64, i64, i64, i64) {
        let mut conn = pool.acquire().await.unwrap();
        let mut values = [0i64; 4];
        for (value, pragma) in values.iter_mut().zip([
            "PRAGMA mmap_size",
            "PRAGMA cache_size",
            "PRAGMA wal_autocheckpoint",
            "PRAGMA temp_store",
        ]) {
            *value = sqlx::query_scalar(pragma)
                .fetch_one(&mut *conn)
                .await
                .unwrap();
        }
        (values[0], values[1], values[2], values[3])
    }

    /// The pool reads the database through a memory map and a page cache sized for it, rather than
    /// SQLite's 2 MiB default, so a repeated scan is served from memory instead of `ReadFile`; it
    /// sorts in memory and states its autocheckpoint. The background connection shares the options.
    #[tokio::test]
    async fn every_connection_maps_the_database_and_keeps_a_real_page_cache() {
        const TEMP_STORE_MEMORY: i64 = 2;
        let db = TempDb::new().await;
        let background = open_background(&db.path().join("nucleos.db"))
            .await
            .unwrap();
        let shared = tuning_pragmas(&db.pool).await;
        let own = tuning_pragmas(&background).await;
        let journal: String = sqlx::query_scalar("PRAGMA journal_mode")
            .fetch_one(&db.pool)
            .await
            .unwrap();
        background.close().await;
        db.close().await;
        assert_eq!(journal, "wal");
        let expected = (
            MMAP_SIZE_BYTES,
            -CACHE_SIZE_KIB,
            WAL_AUTOCHECKPOINT_PAGES,
            TEMP_STORE_MEMORY,
        );
        assert_eq!(shared, expected);
        assert_eq!(own, expected);
    }

    /// Waits (bounded) for `pool_is_idle` to answer `want`: a released connection returns to the
    /// pool on a spawned task, so the answer can lag the drop.
    async fn idle_becomes(pool: &SqlitePool, want: bool) -> bool {
        for _ in 0..200 {
            if pool_is_idle(pool) == want {
                return true;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        false
    }

    #[tokio::test]
    async fn the_pool_is_idle_only_while_no_connection_is_checked_out() {
        let db = TempDb::new().await;
        sqlx::query("SELECT 1").execute(&db.pool).await.unwrap();
        assert!(
            idle_becomes(&db.pool, true).await,
            "a quiet pool reads idle"
        );
        let held = db.pool.acquire().await.unwrap();
        assert!(
            !pool_is_idle(&db.pool),
            "a checked-out connection is not idle"
        );
        drop(held);
        assert!(
            idle_becomes(&db.pool, true).await,
            "a released connection counts idle again"
        );
        let pool = db.pool.clone();
        db.close().await;
        assert!(!pool_is_idle(&pool), "a closed pool is never idle");
    }

    /// A maintenance writer on its own connection holds a write transaction without taking a slot
    /// of the shared pool, which stays idle and keeps reading (WAL) meanwhile.
    #[tokio::test]
    async fn a_maintenance_connection_writes_outside_the_shared_pool() {
        let db = TempDb::new().await;
        let maintenance = open_background(&db.path().join("nucleos.db"))
            .await
            .unwrap();
        let mut tx = begin_write(&maintenance).await.unwrap();
        sqlx::query("CREATE TABLE maint_scratch (v INTEGER)")
            .execute(&mut *tx)
            .await
            .unwrap();
        sqlx::query("INSERT INTO maint_scratch (v) VALUES (1)")
            .execute(&mut *tx)
            .await
            .unwrap();
        assert!(
            idle_becomes(&db.pool, true).await,
            "the shared pool lent no connection"
        );
        // Readers on the shared pool are not blocked by the open write transaction (WAL), and do
        // not see its uncommitted table yet.
        let before: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM sqlite_master WHERE name = 'maint_scratch'")
                .fetch_one(&db.pool)
                .await
                .unwrap();
        assert_eq!(before, 0);
        tx.commit().await.unwrap();
        let seen: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM maint_scratch")
            .fetch_one(&db.pool)
            .await
            .unwrap();
        assert_eq!(seen, 1);
        let wal = db.path().join("nucleos.db-wal");
        assert!(wal.exists(), "the database runs on a real WAL file");
        maintenance.close().await;
        db.close().await;
    }

    /// R3: temp files live in memory and the WAL's autocheckpoint is stated, on every connection.
    #[tokio::test]
    async fn every_connection_keeps_temp_in_memory_and_an_explicit_autocheckpoint() {
        const MEMORY: i64 = 2;
        let db = TempDb::new().await;
        let temp_store: i64 = sqlx::query_scalar("PRAGMA temp_store")
            .fetch_one(&db.pool)
            .await
            .unwrap();
        let autocheckpoint: i64 = sqlx::query_scalar("PRAGMA wal_autocheckpoint")
            .fetch_one(&db.pool)
            .await
            .unwrap();
        db.close().await;
        assert_eq!(temp_store, MEMORY);
        assert_eq!(autocheckpoint, WAL_AUTOCHECKPOINT_PAGES);
    }

    // ---- W1: the dedicated write connection ----

    /// A file database opened in the split layout, with a `g2_counter` table created on the write side.
    async fn split_db(write_acquire: std::time::Duration) -> (tempfile::TempDir, SqlitePool) {
        let dir = tempfile::tempdir().unwrap();
        let shared = open_split_for_test(&dir.path().join("split.db"), write_acquire)
            .await
            .unwrap();
        sqlx::query("CREATE TABLE g2_counter (n INTEGER PRIMARY KEY)")
            .execute(write_db(&shared).pool())
            .await
            .unwrap();
        (dir, shared)
    }

    #[test]
    fn the_rollback_switch_selects_the_shared_layout() {
        assert_eq!(PoolLayout::parse(None), PoolLayout::Split);
        assert_eq!(PoolLayout::parse(Some("")), PoolLayout::Split);
        assert_eq!(PoolLayout::parse(Some("0")), PoolLayout::Split);
        assert_eq!(PoolLayout::parse(Some("1")), PoolLayout::Shared);
        assert_eq!(PoolLayout::parse(Some("true")), PoolLayout::Shared);
        assert_eq!(PoolLayout::parse(Some(" ON ")), PoolLayout::Shared);
    }

    #[tokio::test]
    async fn the_split_layout_has_one_dedicated_write_connection_and_migrates_on_it() {
        let (_dir, shared) = split_db(std::time::Duration::from_secs(5)).await;
        let write = write_db(&shared);
        assert!(write.is_dedicated());
        assert_eq!(write.pool().options().get_max_connections(), 1);
        assert_eq!(
            write.pool().options().get_acquire_timeout(),
            std::time::Duration::from_secs(5)
        );
        assert_eq!(shared.options().get_max_connections(), POOL_MAX_CONNECTIONS);
        // The migrations ran (on the write side) and the read pool sees them.
        sqlx::query("SELECT COUNT(*) FROM runs")
            .fetch_one(&shared)
            .await
            .unwrap();
        let mut tx = begin_write(&shared).await.unwrap();
        sqlx::query("INSERT INTO g2_counter (n) VALUES (1)")
            .execute(&mut *tx)
            .await
            .unwrap();
        tx.commit().await.unwrap();
        close_pools(&shared).await;
    }

    #[tokio::test]
    async fn open_for_test_keeps_the_single_pool_mode() {
        let db = TempDb::new().await;
        assert!(!write_db(&db.pool).is_dedicated());
        db.close().await;
    }

    /// The forbidden pattern (a second write connection asked for while one is held) does not hang:
    /// it fails with a clear error after the write queue's own timeout.
    #[tokio::test]
    async fn a_second_write_transaction_from_the_same_task_fails_instead_of_hanging() {
        let (_dir, shared) = split_db(std::time::Duration::from_millis(300)).await;
        let first = begin_write(&shared).await.unwrap();
        let started = std::time::Instant::now();
        let second = tokio::time::timeout(std::time::Duration::from_secs(5), begin_write(&shared))
            .await
            .expect("the nested begin_write hung");
        assert!(matches!(second, Err(sqlx::Error::PoolTimedOut)));
        assert!(started.elapsed() < std::time::Duration::from_secs(2));
        first.rollback().await.unwrap();
        // Still usable afterwards.
        begin_write(&shared)
            .await
            .unwrap()
            .rollback()
            .await
            .unwrap();
        close_pools(&shared).await;
    }

    /// A caller dropped while it waits in the write queue leaves the queue and the connection intact.
    #[tokio::test]
    async fn cancelling_a_begin_write_that_waits_leaves_the_write_connection_usable() {
        let (_dir, shared) = split_db(std::time::Duration::from_secs(5)).await;
        let holder = begin_write(&shared).await.unwrap();
        let waiter = {
            let shared = shared.clone();
            tokio::spawn(async move { begin_write(&shared).await.map(drop) })
        };
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        waiter.abort();
        let _ = waiter.await;
        holder.rollback().await.unwrap();
        let mut tx = tokio::time::timeout(std::time::Duration::from_secs(1), begin_write(&shared))
            .await
            .expect("the write connection was lost after a cancelled waiter")
            .unwrap();
        sqlx::query("INSERT INTO g2_counter (n) VALUES (1)")
            .execute(&mut *tx)
            .await
            .unwrap();
        tx.commit().await.unwrap();
        close_pools(&shared).await;
    }

    /// A task cancelled in the middle of its transaction hands the connection back with a rollback.
    #[tokio::test]
    async fn cancelling_a_task_in_the_middle_of_a_write_transaction_rolls_back_and_frees_the_connection()
     {
        let (_dir, shared) = split_db(std::time::Duration::from_secs(5)).await;
        let task = {
            let shared = shared.clone();
            tokio::spawn(async move {
                let mut tx = begin_write(&shared).await?;
                sqlx::query("INSERT INTO g2_counter (n) VALUES (7)")
                    .execute(&mut *tx)
                    .await?;
                std::future::pending::<()>().await;
                tx.commit().await
            })
        };
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        task.abort();
        let _ = task.await;
        let mut tx = tokio::time::timeout(std::time::Duration::from_secs(1), begin_write(&shared))
            .await
            .expect("the write connection was lost after a cancelled transaction")
            .unwrap();
        sqlx::query("INSERT INTO g2_counter (n) VALUES (8)")
            .execute(&mut *tx)
            .await
            .unwrap();
        tx.commit().await.unwrap();
        let rows: Vec<i64> = sqlx::query_scalar("SELECT n FROM g2_counter ORDER BY n")
            .fetch_all(&shared)
            .await
            .unwrap();
        assert_eq!(
            rows,
            vec![8],
            "the cancelled transaction must not have committed"
        );
        close_pools(&shared).await;
    }

    /// Scripts and other processes only read: a long external reader neither blocks the queue nor
    /// makes a writer wait.
    #[tokio::test]
    async fn an_external_long_reader_does_not_block_the_write_queue() {
        use sqlx::ConnectOptions;
        let (dir, shared) = split_db(std::time::Duration::from_secs(5)).await;
        let mut external = connect_options(&dir.path().join("split.db"), BUSY_TIMEOUT)
            .connect()
            .await
            .unwrap();
        sqlx::query("BEGIN").execute(&mut external).await.unwrap();
        let _: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM g2_counter")
            .fetch_one(&mut external)
            .await
            .unwrap();
        let started = std::time::Instant::now();
        for n in 0..20_i64 {
            let mut tx = begin_write(&shared).await.unwrap();
            sqlx::query("INSERT INTO g2_counter (n) VALUES (?)")
                .bind(n)
                .execute(&mut *tx)
                .await
                .unwrap();
            tx.commit().await.unwrap();
        }
        assert!(started.elapsed() < std::time::Duration::from_secs(2));
        sqlx::query("ROLLBACK")
            .execute(&mut external)
            .await
            .unwrap();
        sqlx::Connection::close(external).await.unwrap();
        close_pools(&shared).await;
    }

    /// F2's backup copy: SQLite refuses `VACUUM INTO` under `query_only` (measured: "attempt to
    /// write a readonly database"), so the backup needs a dedicated connection without it. That
    /// connection never writes the main file, and it takes no write lock.
    #[tokio::test]
    async fn vacuum_into_needs_a_connection_without_query_only() {
        use sqlx::ConnectOptions;
        let (dir, shared) = split_db(std::time::Duration::from_secs(5)).await;
        sqlx::query("INSERT INTO g2_counter (n) VALUES (42)")
            .execute(write_db(&shared).pool())
            .await
            .unwrap();
        let mut reader = connect_options(&dir.path().join("split.db"), BUSY_TIMEOUT)
            .pragma("query_only", "ON")
            .connect()
            .await
            .unwrap();
        let refused = sqlx::query("INSERT INTO g2_counter (n) VALUES (1)")
            .execute(&mut reader)
            .await
            .unwrap_err();
        assert!(
            refused.to_string().contains("readonly"),
            "query_only must refuse a write: {refused}"
        );
        let copy = dir.path().join("copy.db");
        let blocked = sqlx::query("VACUUM INTO ?")
            .bind(dir.path().join("blocked.db").to_string_lossy().into_owned())
            .execute(&mut reader)
            .await
            .unwrap_err();
        assert!(blocked.to_string().contains("readonly"), "{blocked}");
        sqlx::query("PRAGMA query_only = OFF")
            .execute(&mut reader)
            .await
            .unwrap();
        sqlx::query("VACUUM INTO ?")
            .bind(copy.to_string_lossy().into_owned())
            .execute(&mut reader)
            .await
            .expect("VACUUM INTO runs on a dedicated connection without query_only");
        sqlx::Connection::close(reader).await.unwrap();
        let mut copied = SqliteConnectOptions::new()
            .filename(&copy)
            .connect()
            .await
            .unwrap();
        let n: i64 = sqlx::query_scalar("SELECT n FROM g2_counter")
            .fetch_one(&mut copied)
            .await
            .unwrap();
        assert_eq!(n, 42);
        sqlx::Connection::close(copied).await.unwrap();
        close_pools(&shared).await;
    }

    const BURST_WRITERS: usize = 200;
    const BURST_READERS: usize = 12;
    /// The bound on one writer's total time (queue wait + its transaction) with 200 of them at once.
    /// The long readers outlast it, so a layout whose writers need a shared-pool connection fails.
    const BURST_P99_BOUND: std::time::Duration = std::time::Duration::from_secs(2);

    struct BurstOutcome {
        failures: Vec<String>,
        latencies: Vec<std::time::Duration>,
        rows: i64,
    }

    /// 200 daemon writers (half `begin_write`, half autocommit on the write side) start together
    /// while 12 readers hold a read transaction each, on a production-timeout pool in `layout`.
    async fn run_burst(layout: PoolLayout) -> BurstOutcome {
        let dir = tempfile::tempdir().unwrap();
        let shared = open_with_layout(&dir.path().join("burst.db"), layout)
            .await
            .unwrap();
        let write = write_db(&shared);
        sqlx::query("CREATE TABLE burst (n INTEGER PRIMARY KEY)")
            .execute(write.pool())
            .await
            .unwrap();

        let (release_tx, release_rx) = tokio::sync::watch::channel(false);
        let ready = std::sync::Arc::new(tokio::sync::Barrier::new(BURST_READERS + 1));
        let mut readers = tokio::task::JoinSet::new();
        for reader in 0..BURST_READERS {
            // Every connection of both reading pools: the shared one first, the rest reads.
            let pool = if reader < shared.options().get_max_connections() as usize {
                shared.clone()
            } else {
                read_db(&shared)
            };
            let ready = ready.clone();
            let mut release = release_rx.clone();
            readers.spawn(async move {
                let mut tx = pool.begin().await.unwrap();
                let _: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM burst")
                    .fetch_one(&mut *tx)
                    .await
                    .unwrap();
                ready.wait().await;
                let _ = tokio::time::timeout(std::time::Duration::from_secs(4), async {
                    let _ = release.wait_for(|done| *done).await;
                })
                .await;
                drop(tx);
            });
        }
        ready.wait().await;

        let mut writers = tokio::task::JoinSet::new();
        for i in 0..BURST_WRITERS {
            let shared = shared.clone();
            let write = write.clone();
            writers.spawn(async move {
                let started = std::time::Instant::now();
                let outcome: Result<(), sqlx::Error> = if i % 2 == 0 {
                    async {
                        let mut tx = begin_write(&shared).await?;
                        sqlx::query("INSERT INTO burst (n) VALUES (?)")
                            .bind(i as i64)
                            .execute(&mut *tx)
                            .await?;
                        tx.commit().await
                    }
                    .await
                } else {
                    sqlx::query("INSERT INTO burst (n) VALUES (?)")
                        .bind(i as i64)
                        .execute(write.pool())
                        .await
                        .map(|_| ())
                };
                (
                    started.elapsed(),
                    outcome.err().map(|error| error.to_string()),
                )
            });
        }
        let mut latencies = Vec::new();
        let mut failures = Vec::new();
        while let Some(done) = writers.join_next().await {
            let (elapsed, error) = done.unwrap();
            latencies.push(elapsed);
            failures.extend(error);
        }
        let _ = release_tx.send(true);
        while readers.join_next().await.is_some() {}
        let rows: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM burst")
            .fetch_one(&shared)
            .await
            .unwrap();
        close_pools(&shared).await;
        BurstOutcome {
            failures,
            latencies,
            rows,
        }
    }

    fn assert_burst_is_clean(outcome: &BurstOutcome) {
        assert!(
            outcome.failures.is_empty(),
            "burst: {} of {BURST_WRITERS} writers failed (locked / pool timed out), first: {:?}",
            outcome.failures.len(),
            outcome.failures.first()
        );
        assert_eq!(
            outcome.rows, BURST_WRITERS as i64,
            "burst: a write was lost"
        );
        let mut sorted = outcome.latencies.clone();
        sorted.sort();
        let p99 = sorted[(sorted.len() * 99 / 100).min(sorted.len() - 1)];
        assert!(
            p99 < BURST_P99_BOUND,
            "burst: p99 of a writer's total time was {p99:?}, bound {BURST_P99_BOUND:?}"
        );
    }

    /// W1 acceptance: no `database is locked`, no `pool timed out`, bounded p99, with every
    /// shared-pool connection held by a long reader.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_burst_of_200_writers_with_12_long_readers_finishes_clean_on_the_write_pool() {
        assert_burst_is_clean(&run_burst(PoolLayout::Split).await);
    }

    /// The RED half: the same burst on the rollback layout (today's shared pool) fails the same
    /// assertions. `--ignored` to run it; it takes ~10 s.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    #[ignore = "contrast: the rollback layout is expected to fail the burst"]
    #[should_panic(expected = "burst")]
    async fn the_same_burst_fails_on_the_shared_layout() {
        assert_burst_is_clean(&run_burst(PoolLayout::Shared).await);
    }

    #[test]
    fn an_uncommitted_write_leaves_the_destination_untouched() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("estado");
        std::fs::write(&path, b"antigo").unwrap();

        let staged = stage(&path, b"novo").unwrap();

        // Staging without committing is the only way to observe atomicity without killing this
        // process; a test that merely writes and reads back would pass either way.
        assert_eq!(std::fs::read(&path).unwrap(), b"antigo");

        commit(staged, &path).unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"novo");
    }

    #[test]
    fn an_atomic_write_replaces_the_file_in_full() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("estado");

        write_atomic(&path, b"conteudo antigo deliberadamente muito comprido").unwrap();
        write_atomic(&path, b"curto").unwrap();

        assert_eq!(std::fs::read(&path).unwrap(), b"curto");
    }

    #[test]
    fn an_atomic_write_creates_what_does_not_exist_yet() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("novo");

        write_atomic(&path, b"primeiro conteudo").unwrap();

        assert_eq!(std::fs::read(&path).unwrap(), b"primeiro conteudo");
    }

    #[test]
    fn an_atomic_write_leaves_no_temporaries() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("estado");

        write_atomic(&path, b"conteudo").unwrap();

        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    /// The guard for the whole mechanism above. It asserts the absence that every other test here
    /// depends on and none of them would notice: a leaked directory breaks nothing, it just stays.
    #[tokio::test]
    async fn a_closed_temp_db_leaves_nothing_behind() {
        let db = TempDb::new().await;
        let path = db.path().to_path_buf();
        assert!(
            path.exists(),
            "the directory should exist while the db is open"
        );

        db.close().await;

        assert!(
            !path.exists(),
            "the temp directory outlived its pool: {}",
            path.display()
        );
    }

    #[tokio::test]
    async fn open_creates_db_file_and_schema_meta_table() {
        let db = TempDb::new().await;

        assert!(db.path().join("nucleos.db").exists());
        // The table exists and holds only what migrations seed: the chat history cut (0247).
        let keys: Vec<String> = sqlx::query_scalar("SELECT key FROM schema_meta ORDER BY key")
            .fetch_all(&db.pool)
            .await
            .unwrap();
        assert_eq!(keys, vec!["distiller.chat_floor_run_id".to_string()]);
        db.close().await;
    }

    #[tokio::test]
    async fn open_creates_runs_table() {
        let db = TempDb::new().await;
        let pool = &db.pool;

        // Insert a row exercising every Autopilot-support column (project_id/cwd/session_id/cost_usd)
        // and read them back — proves the columns exist with the right types.
        sqlx::query(
            "INSERT INTO runs (project_id, cwd, prompt, status, session_id, cost_usd, created_at)
             VALUES (?, ?, ?, 'running', ?, ?, ?)",
        )
        .bind("proj-1")
        .bind("/tmp/proj-1")
        .bind("hello")
        .bind("sess-abc")
        .bind(0.42_f64)
        .bind("2026-07-17T00:00:00Z")
        .execute(pool)
        .await
        .unwrap();

        let row: (Option<String>, Option<String>, Option<String>, Option<f64>) = sqlx::query_as(
            "SELECT project_id, cwd, session_id, cost_usd FROM runs WHERE prompt = 'hello'",
        )
        .fetch_one(pool)
        .await
        .unwrap();
        assert_eq!(row.0.as_deref(), Some("proj-1"));
        assert_eq!(row.1.as_deref(), Some("/tmp/proj-1"));
        assert_eq!(row.2.as_deref(), Some("sess-abc"));
        assert_eq!(row.3, Some(0.42));
        db.close().await;
    }

    /// Fills a scratch table with `rows` rows of about 4 KiB each, in one write.
    async fn fill_scratch(pool: &SqlitePool, rows: i64) {
        sqlx::query("CREATE TABLE IF NOT EXISTS scratch (payload TEXT NOT NULL)")
            .execute(pool)
            .await
            .unwrap();
        sqlx::query(
            "WITH RECURSIVE c(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM c WHERE i < ?)              INSERT INTO scratch SELECT hex(randomblob(2048)) FROM c",
        )
        .bind(rows)
        .execute(pool)
        .await
        .unwrap();
    }

    /// The limit is a per-connection pragma, so it has to be on every connection the pool opens,
    /// and the checkpoint the retention loop runs has to leave the `-wal` empty rather than at
    /// whatever size the last burst grew it to.
    #[tokio::test]
    async fn the_wal_is_capped_after_a_checkpoint() {
        let db = TempDb::new().await;
        let pool = &db.pool;

        let limit: i64 = sqlx::query_scalar("PRAGMA journal_size_limit")
            .fetch_one(pool)
            .await
            .unwrap();
        assert_eq!(limit, WAL_SIZE_LIMIT_BYTES);

        fill_scratch(pool, 200).await;
        let before = database_stats(pool).await.unwrap();
        assert!(
            before.wal_bytes > 0,
            "the writes sit in the WAL until a checkpoint"
        );

        assert!(truncate_wal(pool).await.unwrap(), "nothing else is reading");
        let after = database_stats(pool).await.unwrap();
        assert_eq!(after.wal_bytes, 0);
        assert!(after.db_bytes >= before.page_size as u64 * 200 / 2);
        db.close().await;
    }

    #[tokio::test]
    async fn the_stats_count_the_pages_a_delete_leaves_behind() {
        let db = TempDb::new().await;
        let pool = &db.pool;
        fill_scratch(pool, 200).await;
        let full = database_stats(pool).await.unwrap();
        assert_eq!(full.reclaimable_bytes, 0);

        sqlx::query("DELETE FROM scratch")
            .execute(pool)
            .await
            .unwrap();
        let emptied = database_stats(pool).await.unwrap();
        assert!(emptied.freelist_count > 0);
        assert_eq!(
            emptied.reclaimable_bytes,
            emptied.freelist_count as u64 * emptied.page_size as u64
        );
        db.close().await;
    }

    #[test]
    fn folder_sizes_sum_nested_files_and_loose_copies_skip_the_wal() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("nucleos.db");
        for (name, len) in [
            ("nucleos.db", 10),
            ("nucleos.db-wal", 20),
            ("nucleos.db-shm", 30),
            ("nucleos.db.before-116-revert", 400),
            ("nucleos.db.old", 500),
            ("unrelated.db", 7000),
        ] {
            std::fs::write(dir.path().join(name), vec![0_u8; len]).unwrap();
        }
        assert_eq!(loose_files_bytes(&db), 900);

        let nested = dir.path().join("backups").join("deeper");
        std::fs::create_dir_all(&nested).unwrap();
        std::fs::write(nested.join("a"), vec![0_u8; 3]).unwrap();
        std::fs::write(dir.path().join("backups").join("b"), vec![0_u8; 4]).unwrap();
        assert_eq!(directory_size(&dir.path().join("backups")), 7);
        assert_eq!(directory_size(&dir.path().join("missing")), 0);
    }
}
