//! The promotion report of the three context-fit pairs: `(context_fit, pointers)`,
//! `(context_fit, budget)` and `(inject, CTX)`. They have no rule in the devtime registry, so
//! there is no case precision and no avoidable cost to read; everything else of the generic
//! report ([`super::report::action_promotion_report`]) is kept, with the same thresholds:
//!
//! - the sample is the shadow `fire` rows at the current action version and rule version
//!   [`RULE_VERSION`], resolved, whose effective outcome is a hit or a miss (the owner's
//!   `useful` / `noise` mark prevails; these rows store no outcome of their own, so the marks are
//!   the outcome);
//! - the precision is the Wilson lower bound of hits over that sample, against
//!   `precision_wilson_lower` (it stands in for the rule's case precision);
//! - `sample_ok`, `human_ok` and the hit-rate floor are the generic ones
//!   (`effect_min_*`, `human_min_marks`, `shadow_hit_rate_min`: `inject` for `CTX`, `propose` for
//!   the learned suggestions, which are proposals to the owner);
//! - no cost is measured for these rows, so the mean-hit-cost and the avoidable-fraction criteria
//!   do not apply: `mean_hit_cost_ms` and `avoidable_*` are `None` and `regression_ok` holds.
//!
//! `ready` only signals: the owner promotes, and nothing acts before that.

use sqlx::SqlitePool;

use super::report::{PromotionReport, PromotionScope};
use crate::config::DevtimeActionsConfig;
use crate::devtime::precision::wilson_lower;
use crate::devtime::store::{ShadowRow, decisions_for};

/// The only `rule_version` the context-fit writers stamp on their rows.
pub const RULE_VERSION: i64 = 1;
/// `devtime_shadow.action` of the learned pointer and budget suggestions.
pub const CONTEXT_FIT_ACTION: &str = "context_fit";

const DAY_MS: i64 = 86_400_000;

/// Whether `(action, rule_id)` is one of the three context-fit pairs.
pub fn is_fit_pair(action: &str, rule_id: &str) -> bool {
    matches!(
        (action, rule_id),
        (CONTEXT_FIT_ACTION, "pointers" | "budget") | ("inject", "CTX")
    )
}

/// The three pairs, in listing order.
pub const FIT_PAIRS: [(&str, &str); 3] = [
    (CONTEXT_FIT_ACTION, "pointers"),
    (CONTEXT_FIT_ACTION, "budget"),
    ("inject", "CTX"),
];

fn effective(row: &ShadowRow) -> Option<bool> {
    match row.human_verdict.as_deref() {
        Some("useful") => Some(true),
        Some("noise") => Some(false),
        _ => match row.outcome.as_deref() {
            Some("hit") => Some(true),
            Some("miss") => Some(false),
            _ => None,
        },
    }
}

/// Builds the report of one context-fit pair. See the module contract.
pub async fn fit_promotion_report(
    pool: &SqlitePool,
    cfg: &DevtimeActionsConfig,
    scope: &PromotionScope<'_>,
) -> sqlx::Result<PromotionReport> {
    let rows = decisions_for(
        pool,
        scope.action,
        scope.rule_id,
        "shadow",
        &[scope.action_version],
    )
    .await?;
    let in_scope: Vec<&ShadowRow> = rows
        .iter()
        .filter(|r| r.rule_version == scope.rule_version)
        .filter(|r| scope.project_id.is_none_or(|p| r.project_id == p))
        .collect();
    let suppressed = in_scope.iter().filter(|r| r.decision == "suppress").count();
    let suppress_rate = (!in_scope.is_empty()).then(|| suppressed as f64 / in_scope.len() as f64);
    let counted: Vec<&ShadowRow> = in_scope
        .iter()
        .copied()
        .filter(|r| r.decision == "fire" && r.outcome_state == "resolved")
        .collect();
    let ignored = counted
        .iter()
        .filter(|r| r.human_verdict.is_none() && r.outcome.as_deref() == Some("ignored"))
        .count() as i64;
    let sample: Vec<(&ShadowRow, bool)> = counted
        .iter()
        .filter_map(|r| effective(r).map(|hit| (*r, hit)))
        .collect();
    let n_resolved = sample.len() as i64;
    let hits = sample.iter().filter(|(_, hit)| *hit).count() as i64;
    let n_sessions = sample
        .iter()
        .map(|(r, _)| r.session_id.as_deref().unwrap_or(r.subject_key.as_str()))
        .collect::<std::collections::HashSet<_>>()
        .len() as i64;
    let earliest = sample
        .iter()
        .filter_map(|(r, _)| chrono::DateTime::parse_from_rfc3339(&r.decided_at).ok())
        .map(|t| t.timestamp_millis())
        .min();
    let days_covered = earliest.map_or(0, |e| (scope.now_ms - e).div_euclid(DAY_MS));
    let sample_ok = n_resolved >= i64::from(cfg.effect_min_resolved)
        && n_sessions >= i64::from(cfg.effect_min_sessions)
        && days_covered >= i64::from(cfg.effect_min_days);

    let hit_rate = (n_resolved > 0).then(|| hits as f64 / n_resolved as f64);
    let hit_rate_min = if scope.action == "inject" {
        cfg.shadow_hit_rate_min.inject
    } else {
        cfg.shadow_hit_rate_min.propose
    };
    let shadow_approved = hit_rate.is_some_and(|h| h >= hit_rate_min);
    let lower = wilson_lower(hits, n_resolved);
    let action_eligible = lower >= cfg.precision_wilson_lower;

    let useful = counted
        .iter()
        .filter(|r| r.human_verdict.as_deref() == Some("useful"))
        .count() as i64;
    let noise = counted
        .iter()
        .filter(|r| r.human_verdict.as_deref() == Some("noise"))
        .count() as i64;
    let human_marks = useful + noise;
    let human_rate = (human_marks > 0).then(|| useful as f64 / human_marks as f64);
    let human_ok = human_marks >= i64::from(cfg.human_min_marks)
        && human_rate.is_some_and(|h| h >= hit_rate_min);

    Ok(PromotionReport {
        action_eligible,
        wilson_lower: lower,
        n_resolved,
        n_sessions,
        days_covered,
        sample_ok,
        hit_rate,
        mean_hit_cost_ms: None,
        shadow_approved,
        avoidable_now: None,
        avoidable_prev: None,
        regression_ok: true,
        human_marks,
        human_rate,
        human_ok,
        ready: action_eligible && sample_ok && shadow_approved && human_ok,
        median_hit_cost_ms: None,
        suppress_rate,
        ignored,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::devtime::actions::ACTION_VERSION;

    const NOW_MS: i64 = 1_791_196_200_000;

    fn ts(ms: i64) -> String {
        chrono::DateTime::from_timestamp_millis(ms)
            .unwrap()
            .format("%Y-%m-%dT%H:%M:%S%.3fZ")
            .to_string()
    }

    async fn seed(pool: &SqlitePool, action: &str, rule: &str, n: usize, noise: usize) {
        for i in 0..n {
            let at = NOW_MS - 20 * DAY_MS + i as i64 * 1000;
            let row = ShadowRow {
                action: action.into(),
                rule_id: rule.into(),
                project_id: "p1".into(),
                session_id: Some(format!("s{i}")),
                subject_key: format!("k{i}"),
                mode: "shadow".into(),
                decision: "fire".into(),
                template_id: "t".into(),
                params: "{}".into(),
                rule_version: RULE_VERSION,
                action_version: ACTION_VERSION,
                thresholds_hash: String::new(),
                rules_version: "1".into(),
                decided_at: ts(at),
                window_end_at: ts(at),
                outcome_state: "resolved".into(),
                resolved_at: Some(ts(at)),
                human_verdict: Some(if i < noise { "noise" } else { "useful" }.into()),
                ..ShadowRow::default()
            };
            assert!(
                crate::devtime::store::insert_decision(pool, &row)
                    .await
                    .unwrap()
            );
        }
    }

    fn scope<'a>(action: &'a str, rule: &'a str) -> PromotionScope<'a> {
        PromotionScope {
            action,
            rule_id: rule,
            project_id: None,
            rule_version: RULE_VERSION,
            action_version: ACTION_VERSION,
            now_ms: NOW_MS,
        }
    }

    #[tokio::test]
    async fn marked_rows_make_a_context_fit_pair_ready_and_a_weak_sample_does_not() {
        let pool = crate::testdb::fresh_pool().await;
        let cfg = DevtimeActionsConfig::default();
        seed(&pool, "context_fit", "pointers", 40, 0).await;
        seed(&pool, "inject", "CTX", 40, 20).await;
        let ok = fit_promotion_report(&pool, &cfg, &scope("context_fit", "pointers"))
            .await
            .unwrap();
        assert!(ok.ready, "{ok:?}");
        let weak = fit_promotion_report(&pool, &cfg, &scope("inject", "CTX"))
            .await
            .unwrap();
        assert!(!weak.ready && !weak.action_eligible, "{weak:?}");
        let empty = fit_promotion_report(&pool, &cfg, &scope("context_fit", "budget"))
            .await
            .unwrap();
        assert!(!empty.ready && empty.n_resolved == 0, "{empty:?}");
    }

    #[test]
    fn the_three_pairs_are_recognised_and_nothing_else() {
        for (a, r) in FIT_PAIRS {
            assert!(is_fit_pair(a, r));
        }
        assert!(!is_fit_pair("inject", "D3"));
        assert!(!is_fit_pair("context_fit", "D3"));
    }
}
