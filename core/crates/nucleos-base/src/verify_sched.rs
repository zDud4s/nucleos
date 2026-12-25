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

/// What [`reserve_filter`] let through.
pub struct Filtered<'a> {
    /// The candidates [`pick`] may choose from, in the order they came.
    pub eligible: Vec<Candidate<'a>>,
    /// Empty unless the reserve held a candidate back: then each project with units still kept
    /// free for it, and how many.
    pub held: Vec<(String, usize)>,
}

/// Drops the candidates that would take a unit kept free for another project.
///
/// `reserved` is each project's configured number of units and `limit` the ceiling on units in
/// flight, `running` of which are taken (`running_by_project` says by whom). All reserves together
/// take at most `limit - 1`, handed out by ascending project id. A project's reserve counts only
/// while it has demand (a candidate here or a unit running), minus what it already runs. A
/// candidate of priority `exempt_priority` or better, or of a project still below its reserve, is
/// never held. Whether there is room at all stays the caller's question.
pub fn reserve_filter<'a>(
    candidates: Vec<Candidate<'a>>,
    reserved: &[(String, i64)],
    running: usize,
    running_by_project: &HashMap<Option<String>, usize>,
    limit: usize,
    exempt_priority: i64,
) -> Filtered<'a> {
    let mut ordered: Vec<&(String, i64)> = reserved.iter().collect();
    ordered.sort();
    let mut budget = limit.saturating_sub(1);
    let mut unmet: Vec<(String, usize)> = Vec::new();
    for (project, wanted) in ordered {
        let share = usize::try_from((*wanted).max(0))
            .unwrap_or(usize::MAX)
            .min(budget);
        budget -= share;
        let used = running_by_project
            .get(&Some(project.clone()))
            .copied()
            .unwrap_or(0);
        let demand = used > 0
            || candidates
                .iter()
                .any(|c| c.project == Some(project.as_str()));
        if demand && share > used {
            unmet.push((project.clone(), share - used));
        }
    }
    let total: usize = unmet.iter().map(|(_, units)| units).sum();
    let before = candidates.len();
    let eligible: Vec<Candidate<'a>> = candidates
        .into_iter()
        .filter(|c| {
            c.priority <= exempt_priority
                || unmet.iter().any(|(p, _)| c.project == Some(p.as_str()))
                || running.saturating_add(total) < limit
        })
        .collect();
    if eligible.len() == before {
        unmet.clear();
    }
    Filtered {
        eligible,
        held: unmet,
    }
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

    /// The priority that is exempt from the reserve here: a fix re-gate (1) or better.
    const EXEMPT: i64 = 1;

    fn running(pairs: &[(&str, usize)]) -> HashMap<Option<String>, usize> {
        pairs
            .iter()
            .map(|(p, n)| (Some((*p).to_owned()), *n))
            .collect()
    }

    fn reserve(pairs: &[(&str, i64)]) -> Vec<(String, i64)> {
        pairs.iter().map(|(p, n)| ((*p).to_owned(), *n)).collect()
    }

    fn ids(filtered: &Filtered) -> Vec<i64> {
        filtered.eligible.iter().map(|c| c.id).collect()
    }

    #[test]
    fn gate_reserve_keeps_a_unit_for_the_reserved_project() {
        let reserved = reserve(&[("vip", 1)]);
        // Two of three units run `a`; `vip` has a unit queued, so the third is its own.
        let cs = vec![cand(1, "a", 2, 0), cand(2, "vip", 3, 1)];
        let out = reserve_filter(cs, &reserved, 2, &running(&[("a", 2)]), 3, EXEMPT);
        assert_eq!(ids(&out), [2]);
        assert_eq!(out.held, [("vip".to_owned(), 1)]);
        // Without demand from `vip` nothing is kept.
        let cs = vec![cand(1, "a", 2, 0)];
        let out = reserve_filter(cs, &reserved, 2, &running(&[("a", 2)]), 3, EXEMPT);
        assert_eq!(ids(&out), [1]);
        assert!(out.held.is_empty());
        // A running unit is demand, and it already fills the reserve of 1.
        let cs = vec![cand(1, "a", 2, 0)];
        let by = running(&[("a", 1), ("vip", 1)]);
        assert_eq!(ids(&reserve_filter(cs, &reserved, 2, &by, 3, EXEMPT)), [1]);
        // Reserves that do not fit are truncated by ascending project id, leaving one unit free.
        let reserved = reserve(&[("y", 5), ("x", 5)]);
        let cs = vec![cand(1, "a", 2, 0), cand(2, "x", 2, 0), cand(3, "y", 2, 0)];
        let out = reserve_filter(cs, &reserved, 1, &running(&[("a", 1)]), 3, EXEMPT);
        assert_eq!(out.held, [("x".to_owned(), 2)]);
        assert_eq!(ids(&out), [2]);
    }

    #[test]
    fn gate_reserve_exempts_fix_regate_and_interactive() {
        let cs = vec![
            cand(1, "a", 0, 0),
            cand(2, "a", 1, 0),
            cand(3, "a", 2, 0),
            cand(4, "a", 3, 0),
            cand(5, "vip", 3, 0),
        ];
        let reserved = reserve(&[("vip", 1)]);
        let out = reserve_filter(cs, &reserved, 1, &running(&[("a", 1)]), 2, EXEMPT);
        assert_eq!(ids(&out), [1, 2, 5]);
    }

    #[test]
    fn gate_reserve_without_reserve_picks_as_before() {
        let cs = || vec![cand(1, "a", 2, 0), cand(2, "b", 3, 1), cand(3, "b", 2, 2)];
        let ls = starts(&[("a", 4)]);
        for reserved in [reserve(&[]), reserve(&[("b", 0)])] {
            let out = reserve_filter(cs(), &reserved, 3, &running(&[("a", 3)]), 4, EXEMPT);
            assert_eq!(ids(&out), [1, 2, 3]);
            assert!(out.held.is_empty());
            assert_eq!(
                pick(&out.eligible, 4, &ls, 10, AGING),
                pick(&cs(), 4, &ls, 10, AGING)
            );
        }
    }

    #[test]
    fn gate_reserve_does_not_reorder_within_eligible_candidates() {
        // Two reserved projects below their reserve: they keep pick's own order between them.
        let reserved = reserve(&[("x", 1), ("y", 1)]);
        let cs = vec![
            cand(1, "a", 2, 0),
            cand(2, "y", 2, 5),
            cand(3, "x", 3, 0),
            cand(4, "x", 2, 9),
        ];
        let out = reserve_filter(cs, &reserved, 1, &running(&[("a", 1)]), 3, EXEMPT);
        assert_eq!(ids(&out), [2, 3, 4]);
        assert_eq!(pick(&out.eligible, 4, &HashMap::new(), 10, AGING), Some(2));
        assert_eq!(
            pick(&out.eligible, 4, &starts(&[("y", 3)]), 10, AGING),
            Some(4)
        );
    }

    #[test]
    fn gate_reserve_is_zero_when_max_units_is_one() {
        let cs = vec![cand(1, "a", 2, 0), cand(2, "vip", 2, 1)];
        let reserved = reserve(&[("vip", 4)]);
        let out = reserve_filter(cs, &reserved, 0, &HashMap::new(), 1, EXEMPT);
        assert_eq!(ids(&out), [1, 2]);
        assert!(out.held.is_empty());
    }
}
