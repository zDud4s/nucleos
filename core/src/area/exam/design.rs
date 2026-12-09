//! The exam's design draws: how often a task may be reused, which condition of a pair runs first
//! and which task a pair gets. Every draw is a function of the pair's recorded seed.

use rand::rngs::StdRng;
use rand::{RngExt, SeedableRng};

use super::SPRT_MAX_PAIRS;

/// Floor of the reuse cap (D13).
pub const EXAM_REUSE_MIN: i64 = 3;

/// Distinct salts keep the order and the task draws of one seed independent.
const ORDER_SALT: u64 = 0x9E37_79B9_7F4A_7C15;
const DRAW_SALT: u64 = 0xC2B2_AE3D_27D4_EB4F;

/// How many pairs of one principle may use one task: `ceil(60 / admitted)`, never below
/// [`EXAM_REUSE_MIN`], so the admitted tasks can carry the SPRT to its pair cap (D13).
pub fn reuse_cap(admitted: usize) -> i64 {
    if admitted == 0 {
        return EXAM_REUSE_MIN;
    }
    (SPRT_MAX_PAIRS.div_ceil(admitted) as i64).max(EXAM_REUSE_MIN)
}

/// Which condition of a pair runs first (D3).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PairOrder {
    WithFirst,
    WithoutFirst,
}

impl PairOrder {
    pub fn as_str(self) -> &'static str {
        match self {
            PairOrder::WithFirst => "with_first",
            PairOrder::WithoutFirst => "without_first",
        }
    }

    pub fn parse(s: &str) -> Option<PairOrder> {
        match s {
            "with_first" => Some(PairOrder::WithFirst),
            "without_first" => Some(PairOrder::WithoutFirst),
            _ => None,
        }
    }
}

/// A fair coin over the pair's seed: the same seed always gives the same order (D3).
pub fn pair_order(seed: u64) -> PairOrder {
    if StdRng::seed_from_u64(seed ^ ORDER_SALT).random::<bool>() {
        PairOrder::WithFirst
    } else {
        PairOrder::WithoutFirst
    }
}

/// A fresh pair seed from the OS-seeded generator (D3).
pub fn new_pair_seed() -> u64 {
    rand::rng().random::<u64>()
}

/// The task a pair got, or none left under the cap.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TaskDraw {
    Task(i64),
    Exhausted,
}

/// Draws uniformly among the tasks this principle used fewer than `reuse_cap` times; `eligible`
/// holds `(task_id, uses by this principle)` (D4, D13).
pub fn draw_task(eligible: &[(i64, i64)], reuse_cap: i64, seed: u64) -> TaskDraw {
    let open: Vec<i64> = eligible
        .iter()
        .filter(|(_, uses)| *uses < reuse_cap)
        .map(|(id, _)| *id)
        .collect();
    if open.is_empty() {
        return TaskDraw::Exhausted;
    }
    let mut rng = StdRng::seed_from_u64(seed ^ DRAW_SALT);
    TaskDraw::Task(open[rng.random_range(0..open.len())])
}
