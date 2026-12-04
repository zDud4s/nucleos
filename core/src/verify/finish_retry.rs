//! Recording a finished unit survives a busy database. `verify_runs::finish` is the one write that
//! turns a `running` row terminal; when it failed with `database is locked` the row stayed
//! `running` for hours (verify_runs 4616 and 4640). A transient SQLite error is retried a few
//! times with a doubling backoff, about 46 s in all, before the caller gives up and logs.

use std::future::Future;
use std::time::Duration;

use sqlx::SqlitePool;

use crate::verify::runs as verify_runs;

/// Attempts in all, the first included.
const TRIES: u32 = 16;
const FIRST_DELAY: Duration = Duration::from_millis(50);
const MAX_DELAY: Duration = Duration::from_secs(5);

/// Total time slept when every attempt fails transiently.
#[cfg(test)]
fn total_backoff(tries: u32, first: Duration, max: Duration) -> Duration {
    let mut delay = first;
    let mut total = Duration::ZERO;
    for _ in 1..tries {
        total += delay;
        delay = delay.saturating_mul(2).min(max);
    }
    total
}

/// A failure that a moment later may not repeat: the write lock was taken, or the pool had no
/// free connection in time.
pub(crate) fn is_transient(error: &sqlx::Error) -> bool {
    if matches!(error, sqlx::Error::PoolTimedOut) {
        return true;
    }
    let text = error.to_string().to_lowercase();
    text.contains("database is locked")
        || text.contains("database table is locked")
        || text.contains("pool timed out")
}

/// Runs `op` up to `tries` times, sleeping `first_delay`, then double (capped at `max_delay`),
/// between attempts, and only while the error is transient. Returns the last result.
pub(crate) async fn retry<T, F, Fut>(
    tries: u32,
    first_delay: Duration,
    max_delay: Duration,
    mut op: F,
) -> sqlx::Result<T>
where
    F: FnMut() -> Fut,
    Fut: Future<Output = sqlx::Result<T>>,
{
    let mut delay = first_delay;
    let mut attempt = 1;
    loop {
        match op().await {
            Err(error) if attempt < tries && is_transient(&error) => {
                tracing::debug!(%error, attempt, "verify: transient database error, retrying");
                tokio::time::sleep(delay).await;
                delay = delay.saturating_mul(2).min(max_delay);
                attempt += 1;
            }
            result => return result,
        }
    }
}

/// `verify_runs::finish`, retried on a transient error.
pub(crate) async fn finish(
    pool: &SqlitePool,
    id: i64,
    status: &str,
    exit_code: Option<i64>,
    duration_ms: i64,
    output_tail: Option<&str>,
) -> sqlx::Result<()> {
    retry(TRIES, FIRST_DELAY, MAX_DELAY, || {
        verify_runs::finish(pool, id, status, exit_code, duration_ms, output_tail)
    })
    .await
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicU32, Ordering};

    use super::*;

    const TINY: Duration = Duration::from_millis(1);

    fn locked() -> sqlx::Error {
        sqlx::Error::PoolTimedOut
    }

    #[tokio::test]
    async fn retry_succeeds_after_transient_failures() {
        let calls = AtomicU32::new(0);
        let result = retry(TRIES, TINY, TINY, || async {
            if calls.fetch_add(1, Ordering::SeqCst) < 3 {
                Err(locked())
            } else {
                Ok(7)
            }
        })
        .await;
        assert_eq!(result.unwrap(), 7);
        assert_eq!(calls.load(Ordering::SeqCst), 4);
    }

    #[tokio::test]
    async fn retry_gives_up_after_the_bound() {
        let calls = AtomicU32::new(0);
        let result: sqlx::Result<()> = retry(TRIES, TINY, TINY, || async {
            calls.fetch_add(1, Ordering::SeqCst);
            Err(locked())
        })
        .await;
        assert!(result.is_err());
        assert_eq!(calls.load(Ordering::SeqCst), TRIES);
    }

    #[tokio::test]
    async fn retry_does_not_repeat_a_permanent_error() {
        let calls = AtomicU32::new(0);
        let result: sqlx::Result<()> = retry(TRIES, TINY, TINY, || async {
            calls.fetch_add(1, Ordering::SeqCst);
            Err(sqlx::Error::RowNotFound)
        })
        .await;
        assert!(result.is_err());
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn the_budget_outlasts_a_long_lock() {
        let total = total_backoff(TRIES, FIRST_DELAY, MAX_DELAY);
        assert!(total >= Duration::from_secs(30), "{total:?}");
        assert!(total <= Duration::from_secs(60), "{total:?}");
    }

    #[test]
    fn locked_and_pool_timeouts_are_transient() {
        assert!(is_transient(&sqlx::Error::PoolTimedOut));
        assert!(!is_transient(&sqlx::Error::RowNotFound));
    }
}
