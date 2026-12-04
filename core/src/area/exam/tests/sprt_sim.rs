//! Monte Carlo check of the whole decision rule (spec acceptance criterion 12): SPRT, the pair cap with
//! ties counted, and task reuse with a per-task random effect. Seeded, so every run gives one answer.

use super::*;
use rand::rngs::StdRng;
use rand::{RngExt, SeedableRng};

/// Most times one task serves one principle in this simulation: the floor `EXAM_REUSE_MIN` of
/// `reuse_cap`.
///
/// Settled at 3, the spec's cap: `alpha_heterogeneous_null_is_at_most_five_percent` and the
/// homogeneous one pass at this value. If a change turns either red, lower this to 2, then 1 (spec
/// criterion 12).
const SIM_REUSE_CAP: i64 = 3;
const TRIALS: u32 = 4000;
const SEED: u64 = 0xE7A31;
const TIE_RATES: [f64; 3] = [0.3, 0.5, 0.7];

struct Scenario {
    tie_rate: f64,
    p_win: f64,
    task_sigma: f64,
    reuse_cap: i64,
    bank: usize,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
struct SimResult {
    promote: u32,
    expire: u32,
    inconclusive: u32,
    /// No task left under the reuse cap before a decision: not a promotion.
    exhausted: u32,
    trials: u32,
}

impl SimResult {
    fn promote_rate(&self) -> f64 {
        f64::from(self.promote) / f64::from(self.trials)
    }
}

struct Task {
    tie: f64,
    p_win: f64,
    uses: i64,
}

/// Standard normal by Box-Muller.
fn gaussian(rng: &mut StdRng) -> f64 {
    let radius = (-2.0 * (1.0 - rng.random::<f64>()).ln()).sqrt();
    radius * (std::f64::consts::TAU * rng.random::<f64>()).cos()
}

fn draw_bank(scenario: &Scenario, rng: &mut StdRng) -> Vec<Task> {
    let logit = (scenario.p_win / (1.0 - scenario.p_win)).ln();
    (0..scenario.bank)
        .map(|_| {
            let tie = (scenario.tie_rate + rng.random_range(-0.2..0.2)).clamp(0.0, 0.95);
            let shifted = logit + gaussian(rng) * scenario.task_sigma;
            Task {
                tie,
                p_win: 1.0 / (1.0 + (-shifted).exp()),
                uses: 0,
            }
        })
        .collect()
}

/// One trial is one principle: `None` when the bank ran out before a decision.
fn trial(scenario: &Scenario, rng: &mut StdRng) -> Option<SprtDecision> {
    let mut tasks = draw_bank(scenario, rng);
    let mut outcomes = Vec::with_capacity(SPRT_MAX_PAIRS);
    loop {
        let eligible: Vec<usize> = (0..tasks.len())
            .filter(|&i| tasks[i].uses < scenario.reuse_cap)
            .collect();
        if eligible.is_empty() {
            return None;
        }
        let task = &mut tasks[eligible[rng.random_range(0..eligible.len())]];
        task.uses += 1;
        outcomes.push(if rng.random::<f64>() < task.tie {
            PairOutcome::Tie
        } else if rng.random::<f64>() < task.p_win {
            PairOutcome::Win
        } else {
            PairOutcome::Loss
        });
        let decision = sprt_decision(&outcomes);
        if decision != SprtDecision::Continue {
            return Some(decision);
        }
    }
}

fn simulate(scenario: &Scenario, trials: u32, seed: u64) -> SimResult {
    let mut rng = StdRng::seed_from_u64(seed);
    let mut result = SimResult {
        trials,
        ..SimResult::default()
    };
    for _ in 0..trials {
        match trial(scenario, &mut rng) {
            Some(SprtDecision::Promote) => result.promote += 1,
            Some(SprtDecision::Expire) => result.expire += 1,
            Some(SprtDecision::Inconclusive) => result.inconclusive += 1,
            Some(SprtDecision::Continue) => unreachable!("a trial ends on a decision"),
            None => result.exhausted += 1,
        }
    }
    result
}

fn scenario(tie_rate: f64, p_win: f64, task_sigma: f64, reuse_cap: i64) -> Scenario {
    Scenario {
        tie_rate,
        p_win,
        task_sigma,
        reuse_cap,
        bank: 30,
    }
}

/// Runs one scenario per tie rate, prints each, then judges them all at once, so a failure reports
/// every measured rate and not only the first one over the bar. `passes` gets the tie rate and the
/// measured promote rate. Returns what was measured.
fn assert_promote_rates(
    name: &str,
    p_win: f64,
    task_sigma: f64,
    first_seed: u64,
    passes: impl Fn(f64, f64) -> bool,
) -> Vec<(f64, SimResult)> {
    let measured: Vec<(f64, SimResult)> = TIE_RATES
        .iter()
        .zip(first_seed..)
        .map(|(&tie, seed)| {
            let s = scenario(tie, p_win, task_sigma, SIM_REUSE_CAP);
            (tie, simulate(&s, TRIALS, seed))
        })
        .collect();
    let report: Vec<String> = measured
        .iter()
        .map(|(tie, r)| format!("tie={tie}: promote={:.4} {r:?}", r.promote_rate()))
        .collect();
    let report = format!("{name} (reuse_cap={SIM_REUSE_CAP}): {}", report.join("; "));
    eprintln!("{report}");
    assert!(
        measured
            .iter()
            .all(|(tie, r)| passes(*tie, r.promote_rate())),
        "{report}"
    );
    measured
}

#[test]
fn alpha_homogeneous_null_is_at_most_five_percent() {
    assert_promote_rates("alpha homogeneous", 0.5, 0.0, SEED, |_, rate| rate <= 0.05);
}

/// The principle helps some tasks and hurts others, net zero in logit: the case Wald's formula does
/// not cover once tasks are reused.
#[test]
fn alpha_heterogeneous_null_is_at_most_five_percent() {
    assert_promote_rates("alpha heterogeneous", 0.5, 0.8, SEED + 3, |_, rate| {
        rate <= 0.05
    });
}

/// The 0.75 power bar applies at 30% ties only (spec D14, criterion 12). The 50% and 70% rates are
/// reported and never gate; the `SPRT_*` constants, the 60-pair cap and the bar are unchanged.
///
/// A failure here is an owner decision, not a bug to fix: report the three measured rates and leave
/// the `SPRT_*` constants, the pair cap, the 0.75 bar and this test (no `#[ignore]`) as they are.
#[test]
fn power_at_p_075_is_at_least_75_percent() {
    let measured = assert_promote_rates("power", 0.75, 0.5, SEED + 6, |tie, rate| {
        (tie - 0.3).abs() > 1e-9 || rate >= 0.75
    });
    for (tie, result) in measured.iter().filter(|(tie, _)| (tie - 0.3).abs() > 1e-9) {
        eprintln!(
            "power at {:.0}% ties (reported, not required): {:.4}",
            tie * 100.0,
            result.promote_rate()
        );
    }
}

/// Guards against the simulator drifting: the same seed and scenario as the gated power rate, held
/// against the value measured for the spec.
#[test]
fn power_at_30_percent_ties_is_reported_with_its_reference() {
    let s = scenario(0.3, 0.75, 0.5, SIM_REUSE_CAP);
    let rate = simulate(&s, TRIALS, SEED + 6).promote_rate();
    eprintln!("power at 30% ties: {rate:.4} (reference 0.7755)");
    assert!(
        (rate - 0.7755).abs() <= 0.05,
        "power at 30% ties drifted: {rate:.4}, reference 0.7755"
    );
}

#[test]
fn a_single_use_per_task_is_never_worse_on_alpha() {
    let once = simulate(&scenario(0.5, 0.5, 0.8, 1), TRIALS, SEED + 9);
    let thrice = simulate(&scenario(0.5, 0.5, 0.8, 3), TRIALS, SEED + 9);
    eprintln!("cap 1: {once:?}; cap 3: {thrice:?}");
    assert!(
        once.promote_rate() <= thrice.promote_rate() + 0.01,
        "cap 1: {once:?}; cap 3: {thrice:?}"
    );
}

#[test]
fn the_simulation_is_deterministic() {
    let s = scenario(0.5, 0.75, 0.5, SIM_REUSE_CAP);
    assert_eq!(simulate(&s, 200, SEED), simulate(&s, 200, SEED));
}
