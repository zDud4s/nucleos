//! Automations whose trigger can never happen, because a setting it depends on is absent.
//!
//! [`missing_settings`] is the ONE answer to "why can this trigger not fire under these `autopilot`
//! rules". Everything else is built on it: [`hits`] is the check for one project (the HTTP door
//! refuses writes and reports `inert` rules with it), [`hits_in`] runs it over every project of a
//! settings snapshot and [`current_hits`] over the snapshot the daemon reads now. The health
//! readout (`automations` row) and the warn log at settings load/change are its readers.

use crate::automations::{Automations, Trigger};
use crate::config::AutopilotRules;
use crate::settings::{Document, Scope, Snapshot};

/// PURE: whether the owner placed any gate target. Also the `local_green` emitter's own check.
pub fn gate_targets_declared(rules: &AutopilotRules) -> bool {
    rules
        .gate_targets
        .as_ref()
        .is_some_and(|targets| !targets.is_empty())
}

/// PURE: the `autopilot` settings `trigger` needs and `rules` lack; empty when it can fire.
pub fn missing_settings(trigger: &Trigger, rules: &AutopilotRules) -> Vec<&'static str> {
    let mut missing = Vec::new();
    match trigger {
        Trigger::PublishedGreen => {
            // The post-gate tick only handles projects with it on, so without it neither
            // `local_green` nor `promoted` is ever emitted.
            if !rules.gate_after_land {
                missing.push("gate_after_land");
            }
            // With a release branch the `Promote` executor emits `promoted`. Without one the
            // event is `local_green`, which only a green covering the `gate_targets` emits.
            if rules.release_branch().is_none() && !gate_targets_declared(rules) {
                missing.push("gate_targets");
            }
        }
        // No settings prerequisite: `ci_watch` depends on pushes made by automations and on a
        // GitHub origin, not on the autopilot settings.
        Trigger::CiFinished { .. } => {}
    }
    missing
}

/// The trigger as the document spells it.
fn trigger_name(trigger: &Trigger) -> &'static str {
    match trigger {
        Trigger::PublishedGreen => "published_green",
        Trigger::CiFinished { .. } => "ci_finished",
    }
}

/// One enabled automation that can never fire.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Hit {
    pub project: String,
    pub automation: String,
    pub trigger: &'static str,
    /// A short sentence for the owner: `needs <setting> in autopilot settings`.
    pub reason: String,
}

/// PURE: the hits for one project's automations and autopilot rules. Disabled automations never hit.
pub fn hits(project: &str, automations: &Automations, rules: &AutopilotRules) -> Vec<Hit> {
    automations
        .rules
        .iter()
        .filter(|rule| rule.enabled)
        .filter_map(|rule| {
            let missing = missing_settings(&rule.on, rules);
            (!missing.is_empty()).then(|| Hit {
                project: project.to_owned(),
                automation: rule.name.clone(),
                trigger: trigger_name(&rule.on),
                reason: format!("needs {} in autopilot settings", missing.join(" and ")),
            })
        })
        .collect()
}

/// PURE over a snapshot: the hits of every project that stores an `automations` document (an
/// absent one is the presets, all switched off, so it cannot hit). A project whose documents
/// cannot be read is skipped: the `settings` row already speaks for it.
pub fn hits_in(snapshot: &Snapshot) -> Vec<Hit> {
    let mut out = Vec::new();
    for (scope, name, _) in snapshot.iter() {
        if name != Automations::NAME {
            continue;
        }
        if let Some(project) = scope.project_id() {
            out.extend(project_hits(snapshot, project));
        }
    }
    out
}

/// The hits of one project in `snapshot`; none when either document cannot be read.
pub fn project_hits(snapshot: &Snapshot, project: &str) -> Vec<Hit> {
    use crate::project::rules::read_from;
    match (
        read_from::<Automations>(snapshot, project),
        read_from::<AutopilotRules>(snapshot, project),
    ) {
        (Ok(automations), Ok(rules)) => hits(project, &automations, &rules),
        _ => Vec::new(),
    }
}

/// The hits for the settings the daemon reads right now, every project.
pub fn current_hits() -> Vec<Hit> {
    hits_in(&crate::settings::global().snapshot())
}

/// One warn line per hit.
pub fn warn(hits: &[Hit]) {
    for hit in hits {
        tracing::warn!(
            project = %hit.project,
            automation = %hit.automation,
            trigger = hit.trigger,
            "automation is enabled but can never fire: {}",
            hit.reason
        );
    }
}

/// At settings load: warn every hit of every project.
pub fn warn_all(snapshot: &Snapshot) {
    warn(&hits_in(snapshot));
}

/// After a document write: warn the hits of that project when the document is one the check reads.
pub fn warn_on_change(snapshot: &Snapshot, scope: &Scope, name: &str) {
    if name != Automations::NAME && name != AutopilotRules::NAME {
        return;
    }
    if let Some(project) = scope.project_id() {
        warn(&project_hits(snapshot, project));
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::*;
    use crate::config::GatePlace;

    fn automations(push_enabled: bool) -> Automations {
        let mut doc = Automations::default();
        for rule in &mut doc.rules {
            if rule.name == "push-when-green" {
                rule.enabled = push_enabled;
            }
        }
        doc
    }

    fn with_gate_targets() -> AutopilotRules {
        AutopilotRules {
            gate_after_land: true,
            gate_targets: Some(BTreeMap::from([("core".to_owned(), GatePlace::Local)])),
            ..AutopilotRules::default()
        }
    }

    fn with_release_branch() -> AutopilotRules {
        AutopilotRules {
            gate_after_land: true,
            release_branch: Some("release".to_owned()),
            ..AutopilotRules::default()
        }
    }

    #[test]
    fn published_green_needs_gate_after_land_and_gate_targets_by_default() {
        assert_eq!(
            missing_settings(&Trigger::PublishedGreen, &AutopilotRules::default()),
            vec!["gate_after_land", "gate_targets"]
        );
    }

    #[test]
    fn published_green_needs_gate_after_land_even_with_gate_targets() {
        let rules = AutopilotRules {
            gate_after_land: false,
            ..with_gate_targets()
        };
        assert_eq!(
            missing_settings(&Trigger::PublishedGreen, &rules),
            vec!["gate_after_land"]
        );
    }

    #[test]
    fn published_green_needs_gate_targets_when_unset_or_empty() {
        for gate_targets in [None, Some(BTreeMap::new())] {
            let rules = AutopilotRules {
                gate_targets,
                ..with_gate_targets()
            };
            assert_eq!(
                missing_settings(&Trigger::PublishedGreen, &rules),
                vec!["gate_targets"]
            );
        }
    }

    #[test]
    fn a_release_branch_needs_gate_after_land_but_no_gate_targets() {
        assert!(missing_settings(&Trigger::PublishedGreen, &with_release_branch()).is_empty());
        let rules = AutopilotRules {
            gate_after_land: false,
            ..with_release_branch()
        };
        assert_eq!(
            missing_settings(&Trigger::PublishedGreen, &rules),
            vec!["gate_after_land"]
        );
    }

    #[test]
    fn ci_finished_has_no_settings_prerequisite() {
        let trigger = Trigger::CiFinished {
            workflow: "gates".to_owned(),
        };
        assert!(missing_settings(&trigger, &AutopilotRules::default()).is_empty());
    }

    #[test]
    fn an_enabled_push_without_gate_targets_is_a_hit() {
        let rules = AutopilotRules {
            gate_targets: None,
            ..with_gate_targets()
        };
        let found = hits("p1", &automations(true), &rules);
        assert_eq!(found.len(), 1, "{found:?}");
        assert_eq!(found[0].project, "p1");
        assert_eq!(found[0].automation, "push-when-green");
        assert_eq!(found[0].trigger, "published_green");
        assert_eq!(found[0].reason, "needs gate_targets in autopilot settings");
    }

    #[test]
    fn setting_gate_targets_clears_the_hit() {
        assert!(hits("p1", &automations(true), &with_gate_targets()).is_empty());
    }

    #[test]
    fn a_release_branch_clears_the_hit() {
        assert!(hits("p1", &automations(true), &with_release_branch()).is_empty());
    }

    #[test]
    fn a_disabled_push_is_never_a_hit() {
        assert!(hits("p1", &automations(false), &AutopilotRules::default()).is_empty());
    }

    #[test]
    fn the_snapshot_walk_finds_each_project_and_skips_absent_documents() {
        let snapshot = Snapshot::default()
            .with_document(&Scope::project("p1"), automations(true))
            .with_document(&Scope::project("p2"), automations(true))
            .with_document(&Scope::project("p2"), with_gate_targets())
            .with_document(&Scope::project("p3"), with_gate_targets());
        let found = hits_in(&snapshot);
        assert_eq!(found.len(), 1, "{found:?}");
        assert_eq!(
            (found[0].project.as_str(), found[0].automation.as_str()),
            ("p1", "push-when-green")
        );
    }
}
