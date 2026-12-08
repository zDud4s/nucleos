//! The pure SPRT decision over pair outcomes (spec D2, acceptance criterion 1).

use super::*;

use PairOutcome::{Loss, Tie, Win};

/// `w` wins, then `l` losses, then `t` ties.
fn seq(w: usize, l: usize, t: usize) -> Vec<PairOutcome> {
    let mut out = vec![Win; w];
    out.extend(vec![Loss; l]);
    out.extend(vec![Tie; t]);
    out
}

/// `n` discordant pairs whose walk never leaves `(B, A)`: a win while `S` is low, a loss otherwise.
/// A strict win/loss alternation would drift down by 0.29 per two pairs and cross `B`.
fn between_the_boundaries(n: usize) -> Vec<PairOutcome> {
    let (mut wins, mut losses) = (0, 0);
    (0..n)
        .map(|_| {
            if sprt_statistic(wins, losses) < 0.4 {
                wins += 1;
                Win
            } else {
                losses += 1;
                Loss
            }
        })
        .collect()
}

#[test]
fn boundaries_match_the_spec() {
    assert!((sprt_promote_boundary() - 2.7726).abs() < 1e-3);
    assert!((sprt_promote_boundary() - (0.8f64 / 0.05).ln()).abs() < 1e-12);
    assert!((sprt_expire_boundary() - (-1.5581)).abs() < 1e-3);
    assert!((sprt_win_step() - 0.4055).abs() < 1e-3);
    assert!((sprt_loss_step() - (-std::f64::consts::LN_2)).abs() < 1e-3);
}

#[test]
fn seven_straight_wins_promote() {
    assert_eq!(sprt_decision(&seq(7, 0, 0)), SprtDecision::Promote);
    assert!((sprt_statistic(7, 0) - 2.838).abs() < 1e-3);
}

#[test]
fn six_wins_continue() {
    assert_eq!(sprt_decision(&seq(6, 0, 0)), SprtDecision::Continue);
}

#[test]
fn eight_wins_one_loss_continue_nine_promote() {
    let eight = [seq(4, 1, 0), seq(4, 0, 0)].concat();
    assert_eq!(sprt_decision(&eight), SprtDecision::Continue);
    let nine = [seq(4, 1, 0), seq(5, 0, 0)].concat();
    assert_eq!(sprt_decision(&nine), SprtDecision::Promote);
}

#[test]
fn three_straight_losses_expire() {
    assert_eq!(sprt_decision(&seq(0, 3, 0)), SprtDecision::Expire);
    assert_eq!(sprt_decision(&seq(0, 2, 0)), SprtDecision::Continue);
}

#[test]
fn sixty_pairs_between_boundaries_is_inconclusive() {
    assert_eq!(
        sprt_decision(&between_the_boundaries(60)),
        SprtDecision::Inconclusive
    );
    assert_eq!(
        sprt_decision(&between_the_boundaries(59)),
        SprtDecision::Continue
    );
}

#[test]
fn ties_count_toward_the_cap_only() {
    assert_eq!(sprt_decision(&seq(0, 0, 60)), SprtDecision::Inconclusive);
    assert_eq!(sprt_decision(&seq(0, 0, 59)), SprtDecision::Continue);
    assert_eq!(sprt_decision(&seq(7, 0, 40)), SprtDecision::Promote);
    assert_eq!(sprt_decision(&[Tie, Tie, Tie]), SprtDecision::Continue);
    let ties_first = [seq(0, 0, 20), seq(7, 0, 0)].concat();
    assert_eq!(sprt_decision(&ties_first), SprtDecision::Promote);
}

#[test]
fn crossing_a_boundary_is_final() {
    assert_eq!(sprt_decision(&seq(7, 5, 0)), SprtDecision::Promote);
    let losses_first = [seq(0, 3, 0), seq(20, 0, 0)].concat();
    assert_eq!(sprt_decision(&losses_first), SprtDecision::Expire);
}

#[test]
fn a_crossing_on_the_sixtieth_pair_still_promotes() {
    let late = [seq(0, 0, 53), seq(7, 0, 0)].concat();
    assert_eq!(sprt_decision(&late), SprtDecision::Promote);
}

#[test]
fn from_scores_orders_with_against_without() {
    assert_eq!(PairOutcome::from_scores(1.0, 0.0), Win);
    assert_eq!(PairOutcome::from_scores(0.0, 1.0), Loss);
    assert_eq!(PairOutcome::from_scores(1.0, 1.0), Tie);
    assert_eq!(PairOutcome::from_scores(0.0, 0.0), Tie);
    assert_eq!(PairOutcome::from_scores(0.4, 0.4), Tie);
}

#[test]
fn empty_slice_continues() {
    assert_eq!(sprt_decision(&[]), SprtDecision::Continue);
}

#[test]
fn sprt_decision_ignores_pairs_after_the_cap() {
    let past_the_cap = [seq(0, 0, 60), seq(10, 0, 0)].concat();
    assert_eq!(sprt_decision(&past_the_cap), SprtDecision::Inconclusive);
}
