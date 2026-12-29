//! Guard for the `runs` surface of the router: it may sit in `apply` only once the router
//! discriminates between tasks. A router that advised 704 of 704 runs the same model (sonnet) has
//! nothing to apply: promoting `runs` would pin every run to that model. The shadow -> apply gate
//! for `agents` lives in `models::agent_report`; this module only adds the `runs` check.
//!
//! Fail-open: any read or write error leaves the surface as it is.

use serde::Serialize;
use sqlx::SqlitePool;

/// The router must have advised at least this many runs before its spread means anything.
const MIN_ADVISED_RUNS: i64 = 50;
/// ...and no single model may take more than this share of them (704/704 sonnet is 100%).
const MAX_TOP_SHARE_PCT: f64 = 90.0;

/// Whether the router tells tasks apart, given how many advised `runs` rows each model got. It does
/// not when there are too few to judge, one model only was advised, or one model takes more than
/// 90% of the advice.
pub fn router_discriminates(counts_by_model: &[i64]) -> bool {
    let total: i64 = counts_by_model.iter().sum();
    if total < MIN_ADVISED_RUNS {
        return false;
    }
    let live = counts_by_model.iter().filter(|c| **c > 0).count();
    let top = counts_by_model.iter().copied().max().unwrap_or(0);
    live >= 2 && (top as f64 * 100.0 / total as f64) <= MAX_TOP_SHARE_PCT
}

/// Advised-model counts over `runs` with usable advice (migration 0151 columns).
pub async fn runs_advice_counts(pool: &SqlitePool) -> Result<Vec<i64>, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT COUNT(*) FROM runs
         WHERE route_decision_id IS NOT NULL AND advised_model IS NOT NULL
         GROUP BY advised_model",
    )
    .fetch_all(pool)
    .await
}

/// What the report shows next to the `agents` gate; the owner flips the switch.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct RunsGate {
    /// `None` when the advice could not be read.
    pub runs_router_discriminates: Option<bool>,
}

pub async fn runs_gate(pool: &SqlitePool) -> RunsGate {
    RunsGate {
        runs_router_discriminates: runs_advice_counts(pool)
            .await
            .ok()
            .map(|c| router_discriminates(&c)),
    }
}

fn runs_mode(doc: &crate::models::route_doc::RouterDoc) -> &str {
    doc.surfaces
        .get("runs")
        .map(String::as_str)
        .unwrap_or(doc.mode.as_str())
        .trim()
}

/// Whether any `runs` launch can end up on the advice: `apply`, or an A/B arm while the router is on.
fn runs_advice_can_launch(doc: &crate::models::route_doc::RouterDoc) -> bool {
    match runs_mode(doc) {
        "apply" => true,
        "off" => false,
        _ => doc.ab_fraction > 0.0,
    }
}

/// Takes the advice away from the launches: `apply` falls back to `shadow`, the A/B arm closes.
fn stop_applying(doc: &mut crate::models::route_doc::RouterDoc) {
    if runs_mode(doc) == "apply" {
        doc.surfaces.insert("runs".into(), "shadow".into());
    }
    doc.ab_fraction = 0.0;
}

/// When the advice can launch `runs` (`apply`, or `ab_fraction > 0`) and the router does not
/// discriminate, writes `surfaces.runs = "shadow"` and `ab_fraction = 0`. Never the other
/// direction. Called after each recorded agent outcome.
pub async fn guard_runs_surface(pool: &SqlitePool) {
    use crate::models::route_doc::RouterDoc;
    use crate::settings::{Scope, get_opt};
    if !get_opt::<RouterDoc>(&Scope::Machine).is_some_and(|doc| runs_advice_can_launch(&doc)) {
        return;
    }
    let Ok(counts) = runs_advice_counts(pool).await else {
        tracing::warn!("runs surface guard could not read advice counts");
        return;
    };
    if router_discriminates(&counts) {
        return;
    }
    let written =
        crate::settings::update::<RouterDoc, _>(pool, &Scope::Machine, "runs-guard", stop_applying)
            .await;
    match written {
        Ok(_) => tracing::warn!(
            "the router does not discriminate yet; the runs surface stopped applying its advice"
        ),
        Err(e) => tracing::warn!("runs surface could not fall back to shadow: {e}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn all_sonnet_does_not_discriminate() {
        assert!(!router_discriminates(&[704]));
    }

    #[test]
    fn too_few_advised_runs_is_not_enough() {
        assert!(!router_discriminates(&[20, 20]));
    }

    #[test]
    fn a_dominant_model_over_90_percent_does_not_discriminate() {
        assert!(!router_discriminates(&[95, 5]));
        assert!(!router_discriminates(&[0, 100]));
    }

    #[test]
    fn a_real_spread_discriminates() {
        assert!(router_discriminates(&[60, 30, 10]));
        assert!(router_discriminates(&[90, 10]));
    }

    #[test]
    fn the_guard_closes_the_ab_arm_as_well_as_apply() {
        use crate::models::route_doc::RouterDoc;
        let doc = |mode: &str, ab_fraction| RouterDoc {
            mode: mode.to_owned(),
            ab_fraction,
            ..RouterDoc::default()
        };
        assert!(runs_advice_can_launch(&doc("apply", 0.0)));
        assert!(runs_advice_can_launch(&doc("shadow", 0.2)));
        assert!(!runs_advice_can_launch(&doc("shadow", 0.0)));
        assert!(!runs_advice_can_launch(&doc("off", 0.2)));

        let mut applying = doc("apply", 0.2);
        stop_applying(&mut applying);
        assert_eq!(
            (runs_mode(&applying), applying.ab_fraction),
            ("shadow", 0.0)
        );
        let mut splitting = doc("shadow", 0.2);
        stop_applying(&mut splitting);
        assert!(!runs_advice_can_launch(&splitting));
        assert!(splitting.surfaces.is_empty());
    }

    #[tokio::test]
    async fn counts_group_advised_models_and_ignore_unadvised_runs() {
        let pool = crate::testdb::fresh_pool().await;
        for (i, model) in [Some("sonnet"), Some("sonnet"), Some("haiku"), None]
            .into_iter()
            .enumerate()
        {
            sqlx::query(
                "INSERT INTO runs (prompt, status, created_at, route_mode, route_decision_id,
                                   advised_model)
                 VALUES ('p', 'completed', '2026-11-20T00:00:00+00:00', 'shadow', ?, ?)",
            )
            .bind(if i == 3 { None } else { Some(format!("d{i}")) })
            .bind(model)
            .execute(&pool)
            .await
            .unwrap();
        }
        let mut counts = runs_advice_counts(&pool).await.unwrap();
        counts.sort();
        assert_eq!(counts, vec![1, 2]);
        // Three advised runs: below the minimum, so the gate stays closed.
        assert_eq!(
            runs_gate(&pool).await.runs_router_discriminates,
            Some(false)
        );
    }
}
