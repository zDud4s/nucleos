//! Automations that are switched on but can never fire, because a setting they depend on is absent.
//!
//! A TABLE of rules ([`PRECONDITIONS`]): each row names which automations it applies to and a pure
//! test over the project's `autopilot` rules meaning "this automation can never fire". Adding a new
//! inconsistency is one row. [`hits`] is the pure check for one project; [`hits_in`] runs it over
//! every project of a settings snapshot and [`current_hits`] over the snapshot the daemon reads now.
//! The health readout (`automations` row) and the warn log at settings load/change are its readers.

use crate::automations::{Action, AutomationRule, Automations, Trigger};
use crate::config::AutopilotRules;
use crate::settings::{Document, Scope, Snapshot};

/// One precondition: when `applies` holds for an enabled automation and `never_fires` holds for the
/// project's autopilot rules, the automation is switched on yet can never fire.
pub struct Precondition {
    /// A stable id for logs and tests.
    pub id: &'static str,
    /// Which automations the row concerns (trigger and action).
    pub applies: fn(&AutomationRule) -> bool,
    /// PURE: true when, under these rules, the automation can never fire.
    pub never_fires: fn(&AutopilotRules) -> bool,
    /// A short sentence for the owner.
    pub reason: &'static str,
}

/// The table. One row per known inconsistency.
pub const PRECONDITIONS: &[Precondition] = &[Precondition {
    id: "push_needs_gate_targets",
    applies: push_on_published_green,
    never_fires: no_gate_targets_and_no_release_branch,
    reason: "push on published_green answers local_green, which never fires without autopilot gate_targets (and no release_branch is set)",
}];

fn push_on_published_green(rule: &AutomationRule) -> bool {
    matches!(rule.on, Trigger::PublishedGreen) && matches!(rule.action, Action::Push { .. })
}

/// Without a release branch `published_green` is `local_green`, and the post-gate only answers it
/// when the green covers the declared `gate_targets` (`covers_local_targets`): none declared, never.
fn no_gate_targets_and_no_release_branch(rules: &AutopilotRules) -> bool {
    rules.gate_targets.is_none() && rules.release_branch().is_none()
}

/// One enabled automation that can never fire.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Hit {
    pub project: String,
    pub automation: String,
    pub rule: &'static str,
    pub reason: &'static str,
}

/// PURE: the hits for one project's automations and autopilot rules. Disabled automations never hit.
pub fn hits(project: &str, automations: &Automations, rules: &AutopilotRules) -> Vec<Hit> {
    let mut out = Vec::new();
    for automation in automations.rules.iter().filter(|rule| rule.enabled) {
        for row in PRECONDITIONS {
            if (row.applies)(automation) && (row.never_fires)(rules) {
                out.push(Hit {
                    project: project.to_owned(),
                    automation: automation.name.clone(),
                    rule: row.id,
                    reason: row.reason,
                });
            }
        }
    }
    out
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

fn project_hits(snapshot: &Snapshot, project: &str) -> Vec<Hit> {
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
            rule = hit.rule,
            "automation is enabled but can never fire: {}",
            hit.reason
        );
    }
}

/// At settings load: warn every hit of every project.
pub fn warn_all(snapshot: &Snapshot) {
    warn(&hits_in(snapshot));
}

/// After a document write: warn the hits of that project when the document is one the table reads.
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
            gate_targets: Some(BTreeMap::from([("core".to_owned(), GatePlace::Local)])),
            ..AutopilotRules::default()
        }
    }

    #[test]
    fn an_enabled_push_without_gate_targets_is_a_hit() {
        let found = hits("p1", &automations(true), &AutopilotRules::default());
        assert_eq!(found.len(), 1, "{found:?}");
        assert_eq!(found[0].project, "p1");
        assert_eq!(found[0].automation, "push-when-green");
        assert_eq!(found[0].rule, "push_needs_gate_targets");
    }

    #[test]
    fn setting_gate_targets_clears_the_hit() {
        assert!(hits("p1", &automations(true), &with_gate_targets()).is_empty());
    }

    #[test]
    fn a_release_branch_clears_the_hit() {
        let rules = AutopilotRules {
            release_branch: Some("release".to_owned()),
            ..AutopilotRules::default()
        };
        assert!(hits("p1", &automations(true), &rules).is_empty());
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
