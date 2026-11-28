//! Picks the next verification unit to start. Pure: the executor feeds it the queue,
//! the free capacity and when each project last started something.

use std::collections::HashMap;

/// A queued request, as far as scheduling cares.
pub struct Candidate<'a> {
    pub id: i64,
    pub project: Option<&'a str>,
    pub priority: i64,
    pub weight: i64,
    pub enqueued_ms: i64,
}

/// The priority a candidate competes at: one level better once it waited a full `aging_ms`, and
/// never more. Aging is capped at one level above the candidate's own class, so a priority-2 run
/// can reach 1 but never 0.
pub fn effective_priority(c: &Candidate, now_ms: i64, aging_ms: i64) -> i64 {
    let waited = now_ms.saturating_sub(c.enqueued_ms).max(0);
    let levels = (waited / aging_ms.max(1)).min(1);
    c.priority.saturating_sub(levels).max(0)
}

/// Bounded bypass of a head that does not fit. Once the head waited `after_ms`, smaller units may
/// start around it, but only until it waited `after_ms + window_ms`: past that the queue drains
/// until the head fits, so it is never starved. A zero `window_ms` disables bypass.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Bypass {
    pub after_ms: i64,
    pub window_ms: i64,
}

impl Bypass {
    pub const OFF: Bypass = Bypass {
        after_ms: 0,
        window_ms: 0,
    };

    fn allows(&self, head_waited_ms: i64) -> bool {
        self.window_ms > 0
            && head_waited_ms >= self.after_ms
            && head_waited_ms < self.after_ms.saturating_add(self.window_ms)
    }
}

type Key = (i64, bool, Option<u64>, i64, i64);

/// Sort key, lower first: effective priority, then a fresh run before one that merely aged into
/// the level (so an aged priority-2 never overtakes a fresh priority-1), then the project whose
/// last start is oldest (`None`, never started, first), then FIFO, then `id`.
fn key(
    c: &Candidate,
    last_start: &HashMap<Option<String>, u64>,
    now_ms: i64,
    aging_ms: i64,
) -> Key {
    let effective = effective_priority(c, now_ms, aging_ms);
    let started = last_start.get(&c.project.map(str::to_owned)).copied();
    (
        effective,
        effective < c.priority,
        started,
        c.enqueued_ms,
        c.id,
    )
}

/// The id to start now, or `None` when the queue is empty or its head does not fit.
/// A head that does not fit blocks the queue: nothing behind it jumps ahead.
pub fn pick(
    candidates: &[Candidate],
    free: i64,
    last_start: &HashMap<Option<String>, u64>,
    now_ms: i64,
    aging_ms: i64,
) -> Option<i64> {
    pick_with_bypass(candidates, free, last_start, now_ms, aging_ms, Bypass::OFF)
}

/// [`pick`], except that a head that does not fit may be bypassed within `bypass`'s window by the
/// best-ordered candidate that does fit.
pub fn pick_with_bypass(
    candidates: &[Candidate],
    free: i64,
    last_start: &HashMap<Option<String>, u64>,
    now_ms: i64,
    aging_ms: i64,
    bypass: Bypass,
) -> Option<i64> {
    let order = |c: &&Candidate| key(c, last_start, now_ms, aging_ms);
    let head = candidates.iter().min_by_key(order)?;
    if head.weight <= free {
        return Some(head.id);
    }
    let waited = now_ms.saturating_sub(head.enqueued_ms).max(0);
    if !bypass.allows(waited) {
        return None;
    }
    candidates
        .iter()
        .filter(|c| c.weight <= free)
        .min_by_key(order)
        .map(|c| c.id)
}

#[cfg(test)]
mod tests {
    use super::*;

    const AGING: i64 = 1_000;

    fn cand(id: i64, project: &str, priority: i64, enqueued_ms: i64) -> Candidate<'_> {
        Candidate {
            id,
            project: Some(project),
            priority,
            weight: 1,
            enqueued_ms,
        }
    }

    fn starts(pairs: &[(&str, u64)]) -> HashMap<Option<String>, u64> {
        pairs
            .iter()
            .map(|(p, n)| (Some((*p).to_owned()), *n))
            .collect()
    }

    #[test]
    fn a_fix_regate_goes_before_a_new_branch_gate_before_background_work() {
        // 0 owner, 1 fix re-gate, 2 new branch gate, 3 background (`verify::runs::PRIORITY_*`).
        let cs = [cand(1, "a", 3, 0), cand(2, "a", 2, 1), cand(3, "a", 1, 2)];
        assert_eq!(pick(&cs, 4, &HashMap::new(), 3, AGING), Some(3));
        let cs = [cand(1, "a", 3, 0), cand(2, "a", 2, 1)];
        assert_eq!(pick(&cs, 4, &HashMap::new(), 3, AGING), Some(2));
    }

    #[test]
    fn the_interactive_request_goes_first() {
        let cs = [cand(1, "a", 2, 0), cand(2, "a", 0, 10), cand(3, "a", 1, 5)];
        assert_eq!(pick(&cs, 4, &HashMap::new(), 10, AGING), Some(2));
    }

    #[test]
    fn an_aged_request_climbs_one_level_and_no_more() {
        let aged = cand(1, "a", 2, 0);
        assert_eq!(effective_priority(&aged, 1_000, AGING), 1);
        assert_eq!(effective_priority(&aged, 999, AGING), 2);
        // Competes as 1, not 0: a fresh interactive request still beats it.
        let cs = [aged, cand(2, "a", 0, 1_000)];
        assert_eq!(pick(&cs, 4, &HashMap::new(), 1_000, AGING), Some(2));
        // And it never overtakes a fresh priority-1 request, even though both compete at 1.
        let cs = [cand(3, "a", 2, 0), cand(4, "a", 1, 1_000)];
        assert_eq!(pick(&cs, 4, &HashMap::new(), 1_000, AGING), Some(4));
    }

    #[test]
    fn aging_is_capped_at_one_level_above_the_class() {
        let c = cand(1, "a", 3, 0);
        assert_eq!(effective_priority(&c, 999, AGING), 3);
        assert_eq!(effective_priority(&c, 1_000, AGING), 2);
        assert_eq!(effective_priority(&c, 9_000, AGING), 2);
    }

    #[test]
    fn an_aged_priority_2_never_overtakes_a_fresh_priority_1() {
        // Even long aged, and even from a project that started less recently.
        let ls = starts(&[("old", 1), ("new", 9)]);
        let cs = [cand(1, "old", 2, 0), cand(2, "new", 1, 99_000)];
        assert_eq!(pick(&cs, 4, &ls, 100_000, AGING), Some(2));
    }

    #[test]
    fn an_aged_run_still_beats_a_fresh_run_of_its_own_class() {
        let ls = starts(&[("old", 1), ("new", 9)]);
        // A fresh priority 3 from a project that started less recently would win on turns, but
        // the aged run is already at level 2.
        let cs = [cand(1, "old", 3, 0), cand(2, "new", 3, 5_000)];
        assert_eq!(pick(&cs, 4, &ls, 5_000, AGING), Some(1));
        let ls = starts(&[("old", 9), ("new", 1)]);
        assert_eq!(pick(&cs, 4, &ls, 5_000, AGING), Some(1));
    }

    fn heavy_head() -> [Candidate<'static>; 2] {
        let mut heavy = cand(1, "a", 1, 0);
        heavy.weight = 3;
        [heavy, cand(2, "a", 1, 1)]
    }

    const BYPASS: Bypass = Bypass {
        after_ms: 500,
        window_ms: 1_000,
    };

    #[test]
    fn a_smaller_run_bypasses_a_stuck_head_only_inside_the_window() {
        let cs = heavy_head();
        let ls = HashMap::new();
        let go = |now| pick_with_bypass(&cs, 1, &ls, now, AGING, BYPASS);
        assert_eq!(go(499), None);
        assert_eq!(go(500), Some(2));
        assert_eq!(go(999), Some(2));
        // Window over: the queue drains so the head cannot be starved.
        assert_eq!(go(1_500), None);
    }

    #[test]
    fn a_head_that_fits_is_never_bypassed() {
        let cs = heavy_head();
        assert_eq!(
            pick_with_bypass(&cs, 3, &HashMap::new(), 600, AGING, BYPASS),
            Some(1)
        );
    }

    #[test]
    fn a_zero_window_disables_bypass() {
        let cs = heavy_head();
        let off = Bypass {
            after_ms: 0,
            window_ms: 0,
        };
        assert_eq!(
            pick_with_bypass(&cs, 1, &HashMap::new(), 600, AGING, off),
            None
        );
    }

    #[test]
    fn aging_never_goes_below_the_top_level() {
        let c = cand(1, "a", 0, 0);
        assert_eq!(effective_priority(&c, 1_000_000, AGING), 0);
    }

    #[test]
    fn projects_take_turns_within_a_level() {
        let cs = [
            cand(1, "a", 1, 0),
            cand(2, "a", 1, 1),
            cand(3, "a", 1, 2),
            cand(4, "b", 1, 3),
        ];
        // A started last (higher counter), so B goes next despite being enqueued last.
        let ls = starts(&[("a", 5), ("b", 2)]);
        assert_eq!(pick(&cs, 4, &ls, 10, AGING), Some(4));
    }

    #[test]
    fn a_project_that_never_started_goes_before_one_that_did() {
        let cs = [cand(1, "a", 1, 0), cand(2, "b", 1, 5)];
        let ls = starts(&[("a", 1)]);
        assert_eq!(pick(&cs, 4, &ls, 10, AGING), Some(2));
    }

    #[test]
    fn fifo_within_a_project() {
        let cs = [cand(2, "a", 1, 7), cand(1, "a", 1, 3), cand(3, "a", 1, 3)];
        // Same enqueue time falls back to the lower id.
        assert_eq!(pick(&cs, 4, &HashMap::new(), 10, AGING), Some(1));
    }

    #[test]
    fn a_head_that_does_not_fit_blocks_the_queue() {
        let mut heavy = cand(1, "a", 1, 0);
        heavy.weight = 2;
        let light = cand(2, "a", 1, 1);
        let cs = [heavy, light];
        assert_eq!(pick(&cs, 1, &HashMap::new(), 10, AGING), None);
        assert_eq!(pick(&cs, 2, &HashMap::new(), 10, AGING), Some(1));
    }

    #[test]
    fn an_empty_queue_picks_nothing() {
        assert_eq!(pick(&[], 4, &HashMap::new(), 10, AGING), None);
    }
}
