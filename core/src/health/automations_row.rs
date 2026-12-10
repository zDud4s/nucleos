//! The `automations` row: automations the owner switched on that can never fire, because a setting
//! they depend on is absent (see `crate::automations::preconditions`). Computed live from the
//! settings snapshot, so it clears by itself once the missing setting is written.

use std::collections::BTreeSet;
use std::sync::{LazyLock, Mutex, PoisonError};

use super::{FailureCategory, SubsystemReadout};
use crate::automations::preconditions::Hit;

/// `counts` keys are `&'static str`. A `<project>/<automation>` key is interned here once and
/// reused afterwards, so the leak is bounded by the distinct pairs ever seen, not by requests.
static KEYS: LazyLock<Mutex<BTreeSet<&'static str>>> = LazyLock::new(Default::default);

fn intern(key: String) -> &'static str {
    let mut keys = KEYS.lock().unwrap_or_else(PoisonError::into_inner);
    if let Some(found) = keys.get(key.as_str()) {
        return found;
    }
    let leaked: &'static str = Box::leak(key.into_boxed_str());
    keys.insert(leaked);
    leaked
}

/// PURE (apart from interning the keys): `ok` with no hits; `degraded` + `NotConfigured` with
/// `counts` keyed by `<project>/<automation>` otherwise. `degraded` and not `down`: nothing stops,
/// one automation the owner expects simply never runs.
pub(super) fn automations_row(hits: &[Hit]) -> SubsystemReadout {
    if hits.is_empty() {
        return SubsystemReadout::ok("automations");
    }
    let mut counts = std::collections::BTreeMap::new();
    for hit in hits {
        let key = intern(format!("{}/{}", hit.project, hit.automation));
        *counts.entry(key).or_insert(0) += 1;
    }
    let mut row = SubsystemReadout::degraded("automations", FailureCategory::NotConfigured);
    row.counts = Some(counts);
    row
}

/// The automations row for the snapshot the daemon is reading right now.
pub(super) async fn automations_probe() -> SubsystemReadout {
    automations_row(&crate::automations::preconditions::current_hits())
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::*;
    use crate::automations::Automations;
    use crate::automations::preconditions::hits;
    use crate::config::{AutopilotRules, GatePlace};
    use crate::health::HealthState;

    fn push_enabled(enabled: bool) -> Automations {
        let mut doc = Automations::default();
        for rule in &mut doc.rules {
            if rule.name == "push-when-green" {
                rule.enabled = enabled;
            }
        }
        doc
    }

    #[test]
    fn an_enabled_push_without_gate_targets_is_a_degraded_row_naming_it() {
        let row = automations_row(&hits("p1", &push_enabled(true), &AutopilotRules::default()));
        assert_eq!(
            (row.name, row.status),
            ("automations", HealthState::Degraded)
        );
        assert_eq!(row.reason, Some(FailureCategory::NotConfigured));
        let counts = row.counts.expect("the hits are counted");
        assert_eq!(counts.get("p1/push-when-green"), Some(&1));
    }

    #[test]
    fn gate_targets_set_is_an_ok_row() {
        let rules = AutopilotRules {
            gate_after_land: true,
            gate_targets: Some(BTreeMap::from([("core".to_owned(), GatePlace::Local)])),
            ..AutopilotRules::default()
        };
        let row = automations_row(&hits("p1", &push_enabled(true), &rules));
        assert_eq!((row.name, row.status), ("automations", HealthState::Ok));
        assert!(row.reason.is_none() && row.counts.is_none());
    }

    #[test]
    fn a_disabled_push_is_an_ok_row() {
        let row = automations_row(&hits(
            "p1",
            &push_enabled(false),
            &AutopilotRules::default(),
        ));
        assert_eq!(row.status, HealthState::Ok);
    }
}
