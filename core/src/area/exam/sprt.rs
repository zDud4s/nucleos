//! Wald's sequential probability ratio test over discordant pairs (spec D1/D2). Pure: the decision is
//! recomputable from the pair outcomes alone, with no stored state.

/// Spec D2: nominal rate of false promotion, "alfa = 0,05".
pub const SPRT_ALPHA: f64 = 0.05;
/// Spec D2: nominal rate of a missed promotion, "beta = 0,20".
pub const SPRT_BETA: f64 = 0.20;
/// Spec D2: "H0: p = 0,5 (o princípio não ajuda)", `p` = P(win) among discordant pairs.
pub const SPRT_P0: f64 = 0.5;
/// Spec D2: "H1: p = 0,75 (ajuda de forma relevante)".
pub const SPRT_P1: f64 = 0.75;
/// Spec D2: "ao atingir 60 pares (incluindo empates) sem fronteira: expirar com motivo `inconclusive`".
pub const SPRT_MAX_PAIRS: usize = 60;

/// Slack for the boundary comparisons, so rounding in the running sum cannot flip a decision.
const SPRT_SLACK: f64 = 1e-9;

/// Spec D2: promotion boundary `A = ln((1-beta)/alfa)` = +2.7726.
pub fn sprt_promote_boundary() -> f64 {
    ((1.0 - SPRT_BETA) / SPRT_ALPHA).ln()
}

/// Spec D2: expiry boundary `B = ln(beta/(1-alfa))` = -1.5581.
pub fn sprt_expire_boundary() -> f64 {
    (SPRT_BETA / (1.0 - SPRT_ALPHA)).ln()
}

/// Spec D2: increment per win, `ln(0,75/0,5)` = +0.4055.
pub fn sprt_win_step() -> f64 {
    (SPRT_P1 / SPRT_P0).ln()
}

/// Spec D2: increment per loss, `ln(0,25/0,5)` = -0.6931.
pub fn sprt_loss_step() -> f64 {
    ((1.0 - SPRT_P1) / (1.0 - SPRT_P0)).ln()
}

/// One pair, seen from the condition with the principle.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PairOutcome {
    Win,
    Loss,
    Tie,
}

impl PairOutcome {
    /// Spec D1: win if `with > without`, loss if lower, tie if equal.
    pub fn from_scores(with: f64, without: f64) -> PairOutcome {
        if with > without {
            PairOutcome::Win
        } else if with < without {
            PairOutcome::Loss
        } else {
            PairOutcome::Tie
        }
    }
}

/// What the pairs so far say about the principle.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SprtDecision {
    Promote,
    Expire,
    /// The pair cap was reached between the boundaries.
    Inconclusive,
    Continue,
}

/// The log likelihood ratio `S` of `wins` and `losses`. Ties never change it.
pub fn sprt_statistic(wins: usize, losses: usize) -> f64 {
    wins as f64 * sprt_win_step() + losses as f64 * sprt_loss_step()
}

/// Walks the pairs in the order they ran. The first boundary crossed is final; pairs past
/// [`SPRT_MAX_PAIRS`] are ignored, and a crossing on the last pair beats the cap.
pub fn sprt_decision(outcomes: &[PairOutcome]) -> SprtDecision {
    let (mut wins, mut losses) = (0, 0);
    for outcome in outcomes.iter().take(SPRT_MAX_PAIRS) {
        match outcome {
            PairOutcome::Win => wins += 1,
            PairOutcome::Loss => losses += 1,
            PairOutcome::Tie => {}
        }
        let s = sprt_statistic(wins, losses);
        if s >= sprt_promote_boundary() - SPRT_SLACK {
            return SprtDecision::Promote;
        }
        if s <= sprt_expire_boundary() + SPRT_SLACK {
            return SprtDecision::Expire;
        }
    }
    if outcomes.len() >= SPRT_MAX_PAIRS {
        SprtDecision::Inconclusive
    } else {
        SprtDecision::Continue
    }
}
