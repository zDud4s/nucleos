//! The exam's design draws: the reuse cap, the seeded pair order and the seeded task draw.

use super::*;

#[test]
fn reuse_cap_is_sixty_over_admitted_with_a_floor_of_three() {
    let known = [
        (4, 15),
        (5, 12),
        (10, 6),
        (12, 5),
        (15, 4),
        (19, 4),
        (20, 3),
        (21, 3),
        (60, 3),
        (100, 3),
        (0, 3),
    ];
    for (admitted, cap) in known {
        assert_eq!(reuse_cap(admitted), cap, "admitted {admitted}");
    }
    for n in 1..=100_usize {
        let cap = reuse_cap(n);
        assert!(
            cap * n as i64 >= 60 || cap == EXAM_REUSE_MIN,
            "admitted {n}"
        );
    }
}

#[test]
fn pair_order_is_deterministic_per_seed() {
    for seed in 0..100 {
        assert_eq!(pair_order(seed), pair_order(seed));
    }
}

#[test]
fn pair_order_is_a_fair_coin() {
    let with_first = (0..10_000_u64)
        .filter(|&seed| pair_order(seed) == PairOrder::WithFirst)
        .count();
    assert!((4800..=5200).contains(&with_first), "{with_first}");
}

#[test]
fn pair_order_roundtrips_through_text() {
    assert_eq!(PairOrder::WithFirst.as_str(), "with_first");
    assert_eq!(PairOrder::WithoutFirst.as_str(), "without_first");
    for order in [PairOrder::WithFirst, PairOrder::WithoutFirst] {
        assert_eq!(PairOrder::parse(order.as_str()), Some(order));
    }
    assert_eq!(PairOrder::parse("aa"), None);
    assert_eq!(PairOrder::parse(""), None);
}

#[test]
fn draw_task_picks_only_tasks_under_the_cap() {
    for seed in 0..200 {
        assert_eq!(
            draw_task(&[(1, 3), (2, 2), (3, 3)], 3, seed),
            TaskDraw::Task(2)
        );
    }
}

#[test]
fn draw_task_is_uniform_among_the_eligible() {
    let mut counts = [0_usize; 3];
    for seed in 0..3000 {
        match draw_task(&[(1, 0), (2, 0), (3, 1)], 3, seed) {
            TaskDraw::Task(id) => counts[id as usize - 1] += 1,
            TaskDraw::Exhausted => panic!("tasks are under the cap"),
        }
    }
    for count in counts {
        assert!((850..=1150).contains(&count), "{counts:?}");
    }
}

#[test]
fn draw_task_same_seed_same_task() {
    let eligible = [(1, 0), (2, 0), (3, 0)];
    for seed in 0..100 {
        assert_eq!(draw_task(&eligible, 3, seed), draw_task(&eligible, 3, seed));
    }
}

#[test]
fn draw_task_is_exhausted_when_every_task_is_at_the_cap() {
    assert_eq!(draw_task(&[(1, 3), (2, 4)], 3, 7), TaskDraw::Exhausted);
    assert_eq!(draw_task(&[], 3, 7), TaskDraw::Exhausted);
    assert_eq!(draw_task(&[(1, 5)], reuse_cap(12), 7), TaskDraw::Exhausted);
    assert_eq!(draw_task(&[(1, 4)], reuse_cap(12), 7), TaskDraw::Task(1));
}

#[test]
fn new_pair_seed_differs_between_calls() {
    let seeds: std::collections::HashSet<u64> = (0..8).map(|_| new_pair_seed()).collect();
    assert_eq!(seeds.len(), 8);
}

#[test]
fn order_and_task_use_independent_streams() {
    let (mut drawn, mut with_first) = (0_usize, 0_usize);
    for seed in 0..2000 {
        if draw_task(&[(1, 0), (2, 0)], 3, seed) == TaskDraw::Task(1) {
            drawn += 1;
            if pair_order(seed) == PairOrder::WithFirst {
                with_first += 1;
            }
        }
    }
    let share = with_first as f64 / drawn as f64;
    assert!((0.45..=0.55).contains(&share), "{share}");
}
