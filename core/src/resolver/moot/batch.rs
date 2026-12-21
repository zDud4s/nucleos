//! The bounded, rotating batch `settle_moot` checks on each resolver tick.
//!
//! A full pass makes up to a handful of git calls per open row, under one 45 s step timeout. When it
//! timed out the loop was dropped and the next tick restarted at the first row, so later rows were
//! never reached. A tick now checks a bounded batch, and the cursor (the id of the last row it
//! started on, kept in the resolver loop's memory so no migration is needed) makes the next tick
//! start after it. The cursor moves before a row is checked: a row that hangs is skipped by the
//! next tick instead of hanging it again.

use std::sync::atomic::{AtomicI64, Ordering};
use std::time::Duration;

/// The most rows one tick starts on.
pub(super) const BATCH_ROWS: usize = 6;

/// Once a tick has spent this long it starts no further row. A row's git calls share one 10 s
/// deadline, so a tick ends within about `BATCH_BUDGET + 10 s`, well inside the 45 s step timeout.
pub(super) const BATCH_BUDGET: Duration = Duration::from_secs(20);

/// Where the last tick stopped: the id of the last row it started on, `0` before the first tick.
#[derive(Default)]
pub(in crate::resolver) struct MootCursor(AtomicI64);

impl MootCursor {
    pub(super) fn get(&self) -> i64 {
        self.0.load(Ordering::Relaxed)
    }

    pub(super) fn set(&self, id: i64) {
        self.0.store(id, Ordering::Relaxed);
    }
}

/// `rows` (sorted by id) reordered so those after `cursor` come first and the rest follow: the rows
/// checked longest ago go first, and the order wraps around once the end is reached.
pub(super) fn rotate<T>(mut rows: Vec<T>, cursor: i64, id_of: impl Fn(&T) -> i64) -> Vec<T> {
    let split = rows.partition_point(|row| id_of(row) <= cursor);
    rows.rotate_left(split);
    rows
}

/// Time one row spent, split by what it waited on.
#[derive(Default)]
pub(super) struct RowTiming {
    /// `branch_exists`, `is_landed` and `is_ancestor`.
    pub(super) git: Duration,
    /// `merge_verdict`: its own database reads and git calls together.
    pub(super) verdict: Duration,
    /// The `vcs::settle` write.
    pub(super) settle: Duration,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rotation_starts_after_the_cursor_and_wraps() {
        let ids = vec![2_i64, 5, 9, 12];
        assert_eq!(rotate(ids.clone(), 0, |id| *id), vec![2, 5, 9, 12]);
        assert_eq!(rotate(ids.clone(), 5, |id| *id), vec![9, 12, 2, 5]);
        assert_eq!(rotate(ids.clone(), 12, |id| *id), vec![2, 5, 9, 12]);
        assert_eq!(rotate(ids, 7, |id| *id), vec![9, 12, 2, 5]);
    }
}
