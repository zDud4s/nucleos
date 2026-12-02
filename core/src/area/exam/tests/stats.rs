//! The exact tests behind the A/A check (spec D5) and the infrastructure asymmetry gate (spec D4).

use super::*;

fn close(actual: f64, expected: f64, tolerance: f64) {
    assert!(
        (actual - expected).abs() <= tolerance,
        "{actual} is not within {tolerance} of {expected}"
    );
}

#[test]
fn binomial_known_values() {
    close(binomial_two_sided_p(9, 10, 0.5), 22.0 / 1024.0, 1e-12);
    close(binomial_two_sided_p(15, 30, 0.5), 1.0, 1e-12);
    close(
        binomial_two_sided_p(22, 30, 0.5),
        8_656_937.0 / 536_870_912.0,
        1e-9,
    );
    close(
        binomial_two_sided_p(23, 30, 0.5),
        2.0 * 2_804_012.0 / 1_073_741_824.0,
        1e-9,
    );
    close(
        binomial_two_sided_p(8, 30, 0.5),
        binomial_two_sided_p(22, 30, 0.5),
        1e-12,
    );
}

#[test]
fn binomial_edges_are_probabilities() {
    close(binomial_two_sided_p(0, 0, 0.5), 1.0, 0.0);
    close(binomial_two_sided_p(0, 10, 0.5), 2.0 / 1024.0, 1e-12);
    close(binomial_two_sided_p(10, 10, 0.5), 2.0 / 1024.0, 1e-12);
    for n in 0..=40 {
        for k in 0..=n {
            let p = binomial_two_sided_p(k, n, 0.5);
            assert!((0.0..=1.0).contains(&p), "k={k} n={n} p={p}");
        }
    }
    close(binomial_two_sided_p(11, 10, 0.5), 1.0, 0.0);
}

#[test]
fn fisher_known_values() {
    close(fisher_exact_two_sided_p(3, 1, 1, 3), 34.0 / 70.0, 1e-9);
    close(
        fisher_exact_two_sided_p(9, 1, 1, 9),
        202.0 / 184_756.0,
        1e-9,
    );
    close(
        fisher_exact_two_sided_p(10, 0, 0, 10),
        2.0 / 184_756.0,
        1e-12,
    );
    close(fisher_exact_two_sided_p(5, 5, 5, 5), 1.0, 1e-9);
    close(fisher_exact_two_sided_p(0, 0, 0, 0), 1.0, 0.0);
}

#[test]
fn aa_verdict_needs_thirty_discordant_pairs() {
    assert_eq!(aa_verdict(29, 29), AaVerdict::Insufficient);
    assert_eq!(aa_verdict(15, 30), AaVerdict::Pass);
    assert_eq!(aa_verdict(22, 30), AaVerdict::Pass);
    assert_eq!(aa_verdict(23, 30), AaVerdict::Fail);
    assert_eq!(aa_verdict(7, 30), AaVerdict::Fail);
    assert_eq!(aa_verdict(0, 0), AaVerdict::Insufficient);
}

#[test]
fn infra_asymmetry_needs_twenty_failures_and_p_below_one_percent() {
    assert!(infra_asymmetry_blocks(20, 80, 0, 100));
    // Only 10 failures, however lopsided.
    assert!(!infra_asymmetry_blocks(10, 90, 0, 100));
    // 20 failures, not lopsided enough.
    assert!(!infra_asymmetry_blocks(15, 85, 5, 95));
    assert!(!infra_asymmetry_blocks(0, 0, 0, 0));
}
