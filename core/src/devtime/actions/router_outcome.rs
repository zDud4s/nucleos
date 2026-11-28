//! Verified per-attempt outcomes for the llm-router (spec section 7.1).
//!
//! An attempt's `verified` mark is `passed`, `failed` or `not_measured`. Only the first two are
//! facts the router can learn from; `not_measured` is never sent. A report goes out only for a run
//! that carries a router `decision_id`: an interactive session has none, so nothing new is sent for
//! it. The functions are pure; the caller owns the HTTP call
//! (`route_advice::report_detached` -> `POST /v1/route/{id}/outcome`).

use crate::models::route_advice::Outcome;

/// The router outcome for one verified mark, `None` for `not_measured` or an unknown mark.
pub fn outcome_of_verified(mark: &str) -> Option<Outcome> {
    match mark {
        "passed" => Some(Outcome::Pass),
        "failed" => Some(Outcome::Fail),
        _ => None,
    }
}

/// What to report for a run: the aggregate of its attempts' marks, only when the run has a
/// non-empty `decision_id`. A `failed` attempt wins over a `passed` one, as in `aggregate_verified`.
pub fn report_for_run(decision_id: Option<&str>, marks: &[String]) -> Option<(String, Outcome)> {
    let id = decision_id.filter(|id| !id.is_empty())?;
    let outcome = outcome_of_verified(super::outcome::aggregate_verified(marks))?;
    Some((id.to_string(), outcome))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn marks(m: &[&str]) -> Vec<String> {
        m.iter().map(|s| (*s).to_string()).collect()
    }

    #[test]
    fn passed_and_failed_map_and_not_measured_never_does() {
        assert_eq!(outcome_of_verified("passed"), Some(Outcome::Pass));
        assert_eq!(outcome_of_verified("failed"), Some(Outcome::Fail));
        assert_eq!(outcome_of_verified("not_measured"), None);
        assert_eq!(outcome_of_verified("anything"), None);
    }

    #[test]
    fn a_run_with_a_decision_id_reports_its_aggregate() {
        let r = report_for_run(Some("rt_1"), &marks(&["passed", "failed"]));
        assert_eq!(r, Some(("rt_1".to_string(), Outcome::Fail)));
        let r = report_for_run(Some("rt_1"), &marks(&["not_measured", "passed"]));
        assert_eq!(r, Some(("rt_1".to_string(), Outcome::Pass)));
    }

    #[test]
    fn an_interactive_session_reports_nothing() {
        assert_eq!(report_for_run(None, &marks(&["passed"])), None);
        assert_eq!(report_for_run(Some(""), &marks(&["failed"])), None);
    }

    #[test]
    fn nothing_measured_reports_nothing() {
        assert_eq!(
            report_for_run(Some("rt_1"), &marks(&["not_measured"])),
            None
        );
        assert_eq!(report_for_run(Some("rt_1"), &[]), None);
    }
}
