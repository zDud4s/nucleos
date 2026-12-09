//! Exact two-sided tests and the two gate predicates built on them (spec D4/D5). Pure.

/// Spec D5: discordant pairs the A/A check needs before it says anything.
pub const AA_MIN_DISCORDANT: u64 = 30;
/// Spec D5: the A/A check fails below this two-sided p-value.
pub const AA_ALPHA: f64 = 0.01;
/// Spec D4: infrastructure failures are asymmetric below this two-sided p-value.
pub const INFRA_ASYMMETRY_P: f64 = 0.01;
/// Spec D4: failures needed, over both conditions, before the asymmetry gate may block.
pub const INFRA_MIN_FAILURES: u64 = 20;

/// Relative slack for "as probable as the observed outcome", so symmetric terms that differ only by
/// rounding are both counted.
const TIE_SLACK: f64 = 1e-7;

/// `ln C(n, k)`, summed in log space so large `n` cannot overflow. `k <= n`.
fn ln_choose(n: u64, k: u64) -> f64 {
    (1..=k.min(n - k))
        .map(|i| ((n - i + 1) as f64 / i as f64).ln())
        .sum()
}

/// Sum of the probabilities no larger than the observed one, given their logarithms.
fn two_sided(ln_probabilities: impl Iterator<Item = f64>, ln_observed: f64) -> f64 {
    let limit = ln_observed + TIE_SLACK.ln_1p();
    ln_probabilities
        .filter(|&ln_p| ln_p <= limit)
        .map(f64::exp)
        .sum::<f64>()
        .min(1.0)
}

/// Exact two-sided binomial p-value of `successes` out of `n` under `p0`. With no trials, or more
/// successes than trials, there is no evidence: 1.0.
pub fn binomial_two_sided_p(successes: u64, n: u64, p0: f64) -> f64 {
    if n == 0 || successes > n {
        return 1.0;
    }
    // A certain outcome under p0 = 0 or 1: anything else is impossible.
    if p0 <= 0.0 {
        return if successes == 0 { 1.0 } else { 0.0 };
    }
    if p0 >= 1.0 {
        return if successes == n { 1.0 } else { 0.0 };
    }
    let ln_pmf = |k: u64| ln_choose(n, k) + k as f64 * p0.ln() + (n - k) as f64 * (-p0).ln_1p();
    two_sided((0..=n).map(ln_pmf), ln_pmf(successes))
}

/// Fisher's exact two-sided p-value of the table `[[a, b], [c, d]]`. An empty table gives 1.0.
pub fn fisher_exact_two_sided_p(a: u64, b: u64, c: u64, d: u64) -> f64 {
    let (row1, row2, col1) = (a + b, c + d, a + c);
    let total = row1 + row2;
    let ln_denominator = ln_choose(total, col1);
    // Hypergeometric: the top-left cell with the margins held fixed.
    let ln_pmf = |x: u64| ln_choose(row1, x) + ln_choose(row2, col1 - x) - ln_denominator;
    two_sided(
        (col1.saturating_sub(row2)..=row1.min(col1)).map(ln_pmf),
        ln_pmf(a),
    )
}

/// What the A/A comparison says about the exam itself.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AaVerdict {
    Insufficient,
    Pass,
    Fail,
}

/// Spec D5: with two identical conditions, the first should win about half of the discordant pairs.
pub fn aa_verdict(first_wins: u64, discordant: u64) -> AaVerdict {
    if discordant < AA_MIN_DISCORDANT {
        AaVerdict::Insufficient
    } else if binomial_two_sided_p(first_wins, discordant, 0.5) < AA_ALPHA {
        AaVerdict::Fail
    } else {
        AaVerdict::Pass
    }
}

/// Spec D4: whether infrastructure failures fall unevenly enough on the two conditions to block.
pub fn infra_asymmetry_blocks(
    with_fail: u64,
    with_ok: u64,
    without_fail: u64,
    without_ok: u64,
) -> bool {
    with_fail + without_fail >= INFRA_MIN_FAILURES
        && fisher_exact_two_sided_p(with_fail, with_ok, without_fail, without_ok)
            < INFRA_ASYMMETRY_P
}
