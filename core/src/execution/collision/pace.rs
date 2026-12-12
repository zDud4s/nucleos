//! Pacing of the collision measuring pass: which trees a pass looks at, and which it leaves alone.
//!
//! Three pieces, all kept out of `collision.rs`: a rotating cursor (so a fleet larger than one
//! pass's cap is measured in turns rather than always the same head), a due check (an unchanged
//! HEAD + index skips the tree, live or not), and an in-flight registry (a measurement that outlived
//! the pass's budget is still running, so the next pass does not launch it again).

use std::collections::HashSet;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

/// The longest a LIVE tree's stored measurement is trusted on an unchanged fingerprint. A live
/// owner can edit a tracked file without touching the index, which the fingerprint cannot see, so
/// this is far shorter than the finished-tree ceiling.
pub(super) const LIVE_REMEASURE_AFTER: Duration = Duration::from_secs(60);

/// The ceiling that applies to a tree, by whether its owner may still be writing.
pub(super) fn ceiling(live: bool) -> Duration {
    if live {
        LIVE_REMEASURE_AFTER
    } else {
        super::REMEASURE_AFTER
    }
}

static CURSOR: AtomicUsize = AtomicUsize::new(0);

/// Where the next pass starts in the candidate list.
pub(super) fn cursor() -> usize {
    CURSOR.load(Ordering::Relaxed)
}

/// Moves the cursor past the `taken` trees a pass handled.
pub(super) fn advance(taken: usize) {
    CURSOR.fetch_add(taken, Ordering::Relaxed);
}

/// PURE: `items` rotated left so it starts at `cursor % len`.
pub(super) fn rotate<T>(mut items: Vec<T>, cursor: usize) -> Vec<T> {
    if !items.is_empty() {
        let by = cursor % items.len();
        items.rotate_left(by);
    }
    items
}

type Key = (String, i64);

fn running() -> &'static Mutex<HashSet<Key>> {
    static RUNNING: OnceLock<Mutex<HashSet<Key>>> = OnceLock::new();
    RUNNING.get_or_init(Default::default)
}

/// Proof that a tree's measurement is running; dropping it (when the blocking work ends, however it
/// ends) lets the tree be measured again.
pub(super) struct InFlight(Key);

impl InFlight {
    /// `None` when this tree's previous measurement has not finished.
    pub(super) fn claim(key: &Key) -> Option<InFlight> {
        let mut set = running().lock().unwrap_or_else(|e| e.into_inner());
        set.insert(key.clone()).then(|| InFlight(key.clone()))
    }

    pub(super) fn is_running(key: &Key) -> bool {
        running()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .contains(key)
    }
}

impl Drop for InFlight {
    fn drop(&mut self) {
        running()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&self.0);
    }
}

/// PURE: whether an unchanged-or-not fingerprint leaves the tree due, by its owner's ceiling.
pub(super) fn due(
    prev: Option<&(super::Fingerprint, Instant)>,
    now_fp: Option<&super::Fingerprint>,
    live: bool,
    now: Instant,
) -> bool {
    match (prev, now_fp) {
        (Some((old, at)), Some(new)) => {
            old != new || now.saturating_duration_since(*at) >= ceiling(live)
        }
        _ => true,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fp(tag: u64) -> super::super::Fingerprint {
        let at = std::time::UNIX_EPOCH + Duration::from_secs(tag);
        super::super::Fingerprint {
            path: "t".into(),
            base_sha: "a".repeat(40),
            index: (at, 1),
            head: at,
            root: at,
        }
    }

    #[test]
    fn rotation_starts_where_the_cursor_points_and_wraps() {
        assert_eq!(rotate(vec![1, 2, 3, 4], 0), vec![1, 2, 3, 4]);
        assert_eq!(rotate(vec![1, 2, 3, 4], 1), vec![2, 3, 4, 1]);
        assert_eq!(rotate(vec![1, 2, 3, 4], 6), vec![3, 4, 1, 2]);
        assert_eq!(rotate(Vec::<i32>::new(), 5), Vec::<i32>::new());
    }

    #[test]
    fn successive_passes_cover_a_fleet_larger_than_the_cap() {
        let fleet: Vec<usize> = (0..60).collect();
        let mut seen = HashSet::new();
        let mut cursor = 0;
        for _ in 0..4 {
            let pass = rotate(fleet.clone(), cursor);
            let taken: Vec<_> = pass.into_iter().take(16).collect();
            cursor += taken.len();
            seen.extend(taken);
        }
        assert_eq!(seen.len(), 60);
    }

    #[test]
    fn a_live_tree_is_skipped_on_an_unchanged_fingerprint_until_its_shorter_ceiling() {
        let then = Instant::now();
        let prev = (fp(1), then);
        let soon = then + Duration::from_secs(5);
        assert!(!due(Some(&prev), Some(&fp(1)), true, soon));
        assert!(!due(Some(&prev), Some(&fp(1)), false, soon));
        assert!(due(Some(&prev), Some(&fp(2)), true, soon));
        let later = then + LIVE_REMEASURE_AFTER;
        assert!(due(Some(&prev), Some(&fp(1)), true, later));
        assert!(!due(Some(&prev), Some(&fp(1)), false, later));
    }

    #[test]
    fn nothing_remembered_or_no_fingerprint_is_due() {
        let now = Instant::now();
        assert!(due(None, Some(&fp(1)), true, now));
        assert!(due(Some(&(fp(1), now)), None, false, now));
    }

    #[test]
    fn a_running_measurement_cannot_be_claimed_again_until_it_ends() {
        let key = ("pace-test".to_string(), 987_654);
        let first = InFlight::claim(&key).expect("first claim");
        assert!(InFlight::is_running(&key));
        assert!(InFlight::claim(&key).is_none());
        drop(first);
        assert!(!InFlight::is_running(&key));
        assert!(InFlight::claim(&key).is_some());
    }
}
