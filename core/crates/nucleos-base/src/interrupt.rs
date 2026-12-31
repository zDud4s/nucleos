//! Interrupting the statements of a caller that went away. Reached as
//! [`crate::storage::interrupt_on_drop`].
//!
//! The sqlx-sqlite worker only notices a dropped caller when it sends it a row, so a statement that
//! sends none for minutes keeps its pool slot for as long. Here the drop itself raises a flag, and
//! a SQLite progress handler on the connection reads it and ends the statement. No timer.
//!
//! Two halves, both needed: the pool is built with [`interruptible`] (every pool `storage::open`
//! and `storage::open_background` build already is), and the work a caller may abandon runs inside
//! [`interrupt_on_drop`].

use crate::storage::load::mark_acquired;
use sqlx::Connection;
use sqlx::sqlite::{SqliteConnection, SqlitePoolOptions};
use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

/// SQLite VM instructions between two reads of the flag.
const OPS_PER_CHECK: i32 = 1_000;

/// A slot held this long or longer is worth a log line: a third of the shared pool's acquire
/// timeout. A threshold for logging only, it bounds nothing.
const LONG_HOLD: Duration = Duration::from_secs(1);

/// The call site of an acquire made outside any [`holding`] scope.
const UNLABELLED: &str = "unlabelled";

tokio::task_local! {
    static SITE: Arc<str>;
}

/// Runs `work` with `site` as the call site logged for every slot it holds long, for the
/// connections it acquires on this task (not on tasks it spawns). The innermost label wins. `site`
/// is logged verbatim: name a place in the code or a route template, never a value from a request.
///
/// Signature: `pub async fn holding<F: Future>(site: impl Into<Arc<str>>, work: F) -> F::Output`
pub async fn holding<F: Future>(site: impl Into<Arc<str>>, work: F) -> F::Output {
    SITE.scope(site.into(), work).await
}

/// A slot that came back after [`LONG_HOLD`] or more.
struct LongHold {
    held: Duration,
    site: Arc<str>,
}

/// Since when and by whom each handed-out connection is held, by `sqlite3` handle address.
type HeldSlots = HashMap<usize, (Instant, Arc<str>)>;

/// The connections of one pool that are handed out.
#[derive(Clone)]
struct Holds {
    pool: &'static str,
    out: Arc<Mutex<HeldSlots>>,
}

impl Holds {
    fn new(pool: &'static str) -> Self {
        Self {
            pool,
            out: Arc::default(),
        }
    }

    fn lock(&self) -> MutexGuard<'_, HeldSlots> {
        self.out
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Notes that the connection `key` was handed to the current task.
    fn taken(&self, key: usize) {
        let site = SITE
            .try_with(Arc::clone)
            .unwrap_or_else(|_| Arc::from(UNLABELLED));
        self.lock().insert(key, (Instant::now(), site));
    }

    /// Forgets the connection `key`, and logs it when it was held long. No SQL or parameters.
    fn returned(&self, key: usize) {
        if let Some(hold) = self.finish(key, LONG_HOLD) {
            tracing::warn!(
                pool = self.pool,
                held_ms = hold.held.as_millis() as u64,
                site = %hold.site,
                "storage: pool slot held long"
            );
        }
    }

    fn finish(&self, key: usize, at_least: Duration) -> Option<LongHold> {
        let (since, site) = self.lock().remove(&key)?;
        let held = since.elapsed();
        (held >= at_least).then_some(LongHold { held, site })
    }
}

tokio::task_local! {
    /// Raised when the [`interrupt_on_drop`] scope this task is in is dropped unfinished.
    static ABANDONED: Arc<AtomicBool>;
}

/// The connections of one pool that carry a progress handler, by `sqlite3` handle address.
#[derive(Clone, Default)]
struct Armed(Arc<Mutex<HashSet<usize>>>);

impl Armed {
    fn lock(&self) -> MutexGuard<'_, HashSet<usize>> {
        self.0
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

/// Raises the flag on drop unless [`AbandonGuard::disarm`] ran first.
struct AbandonGuard(Option<Arc<AtomicBool>>);

impl AbandonGuard {
    fn disarm(mut self) {
        self.0 = None;
    }
}

impl Drop for AbandonGuard {
    fn drop(&mut self) {
        if let Some(abandoned) = self.0.take() {
            abandoned.store(true, Ordering::Release);
        }
    }
}

/// Runs `work`; if the returned future is dropped before it finishes (a timeout, a `select!` arm, a
/// client gone), the statement running on every pool connection `work` acquired is interrupted and
/// its slot comes back at once.
///
/// Signature: `pub async fn interrupt_on_drop<F: Future>(work: F) -> F::Output`
///
/// It covers connections acquired inside `work`, on this task, from an [`interruptible`] pool: not
/// one acquired before the call, and not one a task spawned by `work` acquires. An abandoned write
/// statement is rolled back by SQLite; a connection left inside a transaction is closed rather than
/// returned to the pool.
pub async fn interrupt_on_drop<F: Future>(work: F) -> F::Output {
    let abandoned = Arc::new(AtomicBool::new(false));
    let guard = AbandonGuard(Some(Arc::clone(&abandoned)));
    let output = ABANDONED.scope(abandoned, work).await;
    guard.disarm();
    output
}

/// Adds to a pool the hooks [`interrupt_on_drop`] needs. It sets `after_connect`, `before_acquire`
/// and `after_release`, so it replaces any the options already carry.
pub fn interruptible(options: SqlitePoolOptions) -> SqlitePoolOptions {
    hooks(options, None)
}

/// [`interruptible`], and long holds of this pool's slots are logged under the name `pool`, with
/// the [`holding`] call site. The same three hooks, since a pool has room for only one of each.
pub(crate) fn interruptible_logged(
    options: SqlitePoolOptions,
    pool: &'static str,
) -> SqlitePoolOptions {
    hooks(options, Some(Holds::new(pool)))
}

fn hooks(options: SqlitePoolOptions, holds: Option<Holds>) -> SqlitePoolOptions {
    let armed = Armed::default();
    let (on_connect, connect_holds) = (armed.clone(), holds.clone());
    let (on_acquire, acquire_holds) = (armed.clone(), holds.clone());
    options
        .after_connect(move |connection, _meta| {
            // Here and in `before_acquire`: a pool has one hook of each, so the write timing of
            // `storage::load` shares them.
            mark_acquired();
            Box::pin(arm(connection, on_connect.clone(), connect_holds.clone()))
        })
        .before_acquire(move |connection, _meta| {
            mark_acquired();
            let (armed, holds) = (on_acquire.clone(), acquire_holds.clone());
            Box::pin(async move { arm(connection, armed, holds).await.map(|()| true) })
        })
        .after_release(move |connection, _meta| {
            Box::pin(disarm(connection, armed.clone(), holds.clone()))
        })
}

/// Run as a connection is handed out: notes the hold, and installs the progress handler when the
/// acquiring task is inside an [`interrupt_on_drop`] scope.
async fn arm(
    connection: &mut SqliteConnection,
    armed: Armed,
    holds: Option<Holds>,
) -> Result<(), sqlx::Error> {
    let abandoned = ABANDONED.try_with(Arc::clone).ok();
    if abandoned.is_none() && holds.is_none() {
        return Ok(());
    }
    let mut handle = connection.lock_handle().await?;
    let key = handle.as_raw_handle().as_ptr() as usize;
    if let Some(holds) = holds {
        holds.taken(key);
    }
    if let Some(abandoned) = abandoned {
        handle.set_progress_handler(OPS_PER_CHECK, move || !abandoned.load(Ordering::Acquire));
        armed.lock().insert(key);
    }
    Ok(())
}

/// Removes the handler before the connection goes back to the pool, so the next user never meets
/// it. `false` (close the connection) when it is still inside a transaction: SQLite rolls one back
/// by itself when it interrupts a write, and sqlx's own ROLLBACK then fails and leaves its depth up.
async fn disarm(
    connection: &mut SqliteConnection,
    armed: Armed,
    holds: Option<Holds>,
) -> Result<bool, sqlx::Error> {
    if holds.is_none() && armed.lock().is_empty() {
        return Ok(true);
    }
    // Answered only after the worker has run everything queued before it, the abandoned statement
    // and the ROLLBACK of a dropped transaction included.
    let mut handle = connection.lock_handle().await?;
    let key = handle.as_raw_handle().as_ptr() as usize;
    if let Some(holds) = holds {
        holds.returned(key);
    }
    if !armed.lock().remove(&key) {
        return Ok(true);
    }
    handle.remove_progress_handler();
    drop(handle);
    Ok(!connection.is_in_transaction())
}

#[cfg(test)]
mod tests {
    use super::*;
    use sqlx::sqlite::{SqliteConnectOptions, SqlitePool};
    use std::time::Duration;

    /// Far longer than [`PROMPT`] when nothing interrupts it, and finite so a failure ends.
    const LONG_COUNT: &str = "WITH RECURSIVE c(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM c \
                              WHERE x < 1000000000) SELECT count(*) FROM c";
    const LONG_INSERT: &str = "INSERT INTO t WITH RECURSIVE c(x) AS (SELECT 1 UNION ALL SELECT \
                               x + 1 FROM c WHERE x < 1000000000) SELECT x FROM c";
    /// Enough instructions for a leftover handler to fire.
    const SHORT_COUNT: &str = "WITH RECURSIVE c(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM c \
                               WHERE x < 10000) SELECT count(*) FROM c";
    const ABANDON_AFTER: Duration = Duration::from_millis(200);
    const PROMPT: Duration = Duration::from_secs(10);

    async fn one_connection_pool(dir: &tempfile::TempDir) -> SqlitePool {
        let options = SqliteConnectOptions::new()
            .filename(dir.path().join("interrupt.db"))
            .create_if_missing(true);
        interruptible(SqlitePoolOptions::new().max_connections(1))
            .connect_with(options)
            .await
            .unwrap()
    }

    async fn count(pool: &SqlitePool, sql: &'static str) -> i64 {
        tokio::time::timeout(PROMPT, sqlx::query_scalar(sql).fetch_one(pool))
            .await
            .expect("the slot was not freed")
            .unwrap()
    }

    #[tokio::test]
    async fn a_hold_names_the_innermost_label_and_only_long_ones_are_reported() {
        let holds = Holds::new("test");
        holding("outer", async {
            holding("inner", async { holds.taken(1) }).await;
            holds.taken(2);
        })
        .await;
        holds.taken(3);

        assert_eq!(&*holds.finish(1, Duration::ZERO).unwrap().site, "inner");
        assert!(holds.finish(2, Duration::from_secs(3600)).is_none());
        assert_eq!(&*holds.finish(3, Duration::ZERO).unwrap().site, UNLABELLED);
        assert!(holds.finish(3, Duration::ZERO).is_none(), "forgotten");
    }

    #[tokio::test]
    async fn a_logged_pool_still_interrupts_and_forgets_returned_slots() {
        let dir = tempfile::tempdir().unwrap();
        let options = SqliteConnectOptions::new()
            .filename(dir.path().join("logged.db"))
            .create_if_missing(true);
        let pool = interruptible_logged(SqlitePoolOptions::new().max_connections(1), "test")
            .connect_with(options)
            .await
            .unwrap();

        let abandoned = tokio::time::timeout(
            ABANDON_AFTER,
            interrupt_on_drop(sqlx::query(LONG_COUNT).fetch_all(&pool)),
        )
        .await;
        assert!(abandoned.is_err(), "the query must still be running");
        assert_eq!(count(&pool, SHORT_COUNT).await, 10_000);
    }

    #[tokio::test]
    async fn dropping_a_long_query_frees_its_slot_at_once() {
        let dir = tempfile::tempdir().unwrap();
        let pool = one_connection_pool(&dir).await;

        let abandoned = tokio::time::timeout(
            ABANDON_AFTER,
            interrupt_on_drop(sqlx::query(LONG_COUNT).fetch_all(&pool)),
        )
        .await;
        assert!(abandoned.is_err(), "the query must still be running");

        assert_eq!(count(&pool, SHORT_COUNT).await, 10_000);
        let next_scope = interrupt_on_drop(count(&pool, SHORT_COUNT)).await;
        assert_eq!(next_scope, 10_000);
        assert_eq!(count(&pool, SHORT_COUNT).await, 10_000);
    }

    #[tokio::test]
    async fn dropping_a_write_transaction_leaves_the_connection_clean() {
        let dir = tempfile::tempdir().unwrap();
        let pool = one_connection_pool(&dir).await;
        sqlx::query("CREATE TABLE t (x INTEGER)")
            .execute(&pool)
            .await
            .unwrap();

        let abandoned = tokio::time::timeout(
            ABANDON_AFTER,
            interrupt_on_drop(async {
                let mut transaction = crate::storage::begin_write(&pool).await.unwrap();
                sqlx::query(LONG_INSERT)
                    .execute(&mut *transaction)
                    .await
                    .unwrap();
                transaction.commit().await.unwrap();
            }),
        )
        .await;
        assert!(abandoned.is_err(), "the insert must still be running");

        assert_eq!(count(&pool, "SELECT count(*) FROM t").await, 0);
        let next = tokio::time::timeout(PROMPT, pool.acquire())
            .await
            .expect("the slot was not freed")
            .unwrap();
        assert!(!next.is_in_transaction());
    }
}
