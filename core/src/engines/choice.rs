//! Which engine runs a node: the per-project `engine_choice` settings document, the launch override, and
//! the one function that folds them (`resolve_choice`).
//!
//! A choice is written as `"<runner>"`, `"<runner>/<model>"` or `{runner, model, effort}`. Names are parsed
//! through the engine table (`RunnerKind::parse`), so an unknown runner is an error and never a silent
//! fallback to some default engine.

use std::collections::BTreeMap;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::engines::Transport;
use crate::models::route_advice::RunnerKind;

/// The phase names a role map may key `phases` by.
pub const PHASES: [&str; 9] = [
    "plan",
    "execute",
    "review",
    "rescue",
    "maintenance",
    "bootstrap",
    "red",
    "green",
    "refactor",
];

/// One engine choice as written in settings or a launch override: a `"<runner>"` or `"<runner>/<model>"`
/// string, or a `{runner, model?, effort?}` object.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(untagged)]
pub enum EngineSpec {
    Short(String),
    Full {
        runner: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        model: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        effort: Option<String>,
    },
}

/// A parsed choice: a known runner with an optional model and effort.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EnginePin {
    pub runner: RunnerKind,
    pub model: Option<String>,
    pub effort: Option<String>,
}

/// What a role resolves to: nothing named (the router decides) or a pinned engine.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EngineChoice {
    Auto,
    Pin(EnginePin),
}

/// A value that names no known runner or phase; the text names the value and the known names.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChoiceError(pub String);

impl std::fmt::Display for ChoiceError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for ChoiceError {}

/// The ids of the runners a choice may name: the CLI rows of the engine table.
fn known_runners() -> Vec<&'static str> {
    crate::engines::TABLE
        .iter()
        .filter(|row| row.transport == Transport::Cli)
        .map(|row| row.id)
        .collect()
}

impl EngineSpec {
    /// Parses the spec; `"runner/model"` splits at the first `/`.
    pub fn pin(&self) -> Result<EnginePin, ChoiceError> {
        let (runner, model, effort) = match self {
            EngineSpec::Short(text) => match text.split_once('/') {
                Some((runner, model)) => (runner, Some(model), None),
                None => (text.as_str(), None, None),
            },
            EngineSpec::Full {
                runner,
                model,
                effort,
            } => (runner.as_str(), model.as_deref(), effort.as_deref()),
        };
        let runner_kind = RunnerKind::parse(runner.trim()).ok_or_else(|| {
            ChoiceError(format!(
                "`{runner}` is not a known engine; the known engines are: {}",
                known_runners().join(", ")
            ))
        })?;
        let clean = |value: Option<&str>| {
            value
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .map(str::to_string)
        };
        Ok(EnginePin {
            runner: runner_kind,
            model: clean(model),
            effort: clean(effort),
        })
    }
}

/// Engine choices by role, and the project's `engine_choice` settings document.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RoleMap {
    /// The choice for every role that has none of its own.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub all: Option<EngineSpec>,
    /// The root node of a tree.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub root: Option<EngineSpec>,
    /// An orchestrating node.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub orchestrator: Option<EngineSpec>,
    /// A leaf node.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub leaf: Option<EngineSpec>,
    /// The choice per phase name (plan, execute, review, rescue, maintenance, bootstrap, red, green,
    /// refactor).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub phases: BTreeMap<String, EngineSpec>,
}

impl RoleMap {
    /// Every spec parses and every phase name is a known phase.
    pub fn validate(&self) -> Result<(), ChoiceError> {
        for spec in [&self.all, &self.root, &self.orchestrator, &self.leaf]
            .into_iter()
            .flatten()
        {
            spec.pin()?;
        }
        for (phase, spec) in &self.phases {
            if !PHASES.contains(&phase.as_str()) {
                return Err(ChoiceError(format!(
                    "`{phase}` is not a known phase; the known phases are: {}",
                    PHASES.join(", ")
                )));
            }
            spec.pin()?;
        }
        Ok(())
    }

    /// Whether it names nothing at all.
    pub fn empty(&self) -> bool {
        self.all.is_none()
            && self.root.is_none()
            && self.orchestrator.is_none()
            && self.leaf.is_none()
            && self.phases.is_empty()
    }

    /// What this map names for `role`: the role's own entry, else `all`.
    fn pick(&self, role: &str) -> Option<&EngineSpec> {
        let own = match role {
            "root" => self.root.as_ref(),
            "orchestrator" => self.orchestrator.as_ref(),
            "leaf" => self.leaf.as_ref(),
            phase => self.phases.get(phase),
        };
        own.or(self.all.as_ref())
    }
}

/// A launch argument: a string (all roles) or a role map.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(untagged)]
pub enum EngineArg {
    All(String),
    Roles(Box<RoleMap>),
}

impl EngineArg {
    pub fn into_role_map(self) -> RoleMap {
        match self {
            EngineArg::All(text) => RoleMap {
                all: Some(EngineSpec::Short(text)),
                ..RoleMap::default()
            },
            EngineArg::Roles(map) => *map,
        }
    }
}

/// The engine for `role` (`root`, `orchestrator`, `leaf` or a phase name).
///
/// Precedence: override role > override `all` > project role > project `all` > `Auto`. An override that
/// names anything for this role always wins over the project. An unknown runner is an `Err`.
pub fn resolve_choice(
    launch_override: Option<&RoleMap>,
    project: &RoleMap,
    role: &str,
) -> Result<EngineChoice, ChoiceError> {
    let spec = launch_override
        .and_then(|map| map.pick(role))
        .or_else(|| project.pick(role));
    match spec {
        Some(spec) => spec.pin().map(EngineChoice::Pin),
        None => Ok(EngineChoice::Auto),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn short(text: &str) -> Option<EngineSpec> {
        Some(EngineSpec::Short(text.to_string()))
    }

    fn pin_of(runner: RunnerKind) -> EngineChoice {
        EngineChoice::Pin(EnginePin {
            runner,
            model: None,
            effort: None,
        })
    }

    #[test]
    fn the_override_beats_the_project_config() {
        let project = RoleMap {
            leaf: short("claude"),
            ..RoleMap::default()
        };
        let launch = RoleMap {
            leaf: short("codex"),
            ..RoleMap::default()
        };
        assert_eq!(
            resolve_choice(Some(&launch), &project, "leaf").unwrap(),
            pin_of(RunnerKind::Codex)
        );
    }

    #[test]
    fn a_project_role_beats_auto() {
        let project = RoleMap {
            phases: BTreeMap::from([("review".to_string(), EngineSpec::Short("codex".into()))]),
            ..RoleMap::default()
        };
        assert_eq!(
            resolve_choice(None, &project, "review").unwrap(),
            pin_of(RunnerKind::Codex)
        );
        assert_eq!(
            resolve_choice(None, &project, "plan").unwrap(),
            EngineChoice::Auto
        );
    }

    #[test]
    fn no_choice_is_auto() {
        let empty = RoleMap::default();
        assert!(empty.empty());
        for role in ["root", "orchestrator", "leaf", "execute"] {
            assert_eq!(
                resolve_choice(Some(&empty), &empty, role).unwrap(),
                EngineChoice::Auto
            );
        }
    }

    #[test]
    fn an_unknown_engine_is_an_error() {
        let project = RoleMap {
            leaf: short("nope"),
            ..RoleMap::default()
        };
        let error = resolve_choice(None, &project, "leaf").unwrap_err();
        assert!(error.0.contains("nope"), "{error}");
        assert!(error.0.contains(RunnerKind::Claude.as_str()), "{error}");
        assert!(project.validate().is_err());
    }

    #[test]
    fn all_is_overridden_by_a_role() {
        let project = RoleMap {
            all: short("claude"),
            leaf: short("codex"),
            ..RoleMap::default()
        };
        assert_eq!(
            resolve_choice(None, &project, "leaf").unwrap(),
            pin_of(RunnerKind::Codex)
        );
        assert_eq!(
            resolve_choice(None, &project, "root").unwrap(),
            pin_of(RunnerKind::Claude)
        );
        assert_eq!(
            resolve_choice(None, &project, "red").unwrap(),
            pin_of(RunnerKind::Claude)
        );
    }

    #[test]
    fn an_override_all_beats_a_project_role() {
        let project = RoleMap {
            leaf: short("claude"),
            ..RoleMap::default()
        };
        let launch = RoleMap {
            all: short("codex"),
            ..RoleMap::default()
        };
        assert_eq!(
            resolve_choice(Some(&launch), &project, "leaf").unwrap(),
            pin_of(RunnerKind::Codex)
        );
    }

    #[test]
    fn a_model_suffix_is_split_off() {
        let pin = EngineSpec::Short("codex/some-model/x".into())
            .pin()
            .unwrap();
        assert_eq!(pin.runner, RunnerKind::Codex);
        assert_eq!(pin.model.as_deref(), Some("some-model/x"));
        assert_eq!(pin.effort, None);
        let full = EngineSpec::Full {
            runner: "claude".into(),
            model: Some("m".into()),
            effort: Some("high".into()),
        }
        .pin()
        .unwrap();
        assert_eq!(full.runner, RunnerKind::Claude);
        assert_eq!(full.model.as_deref(), Some("m"));
        assert_eq!(full.effort.as_deref(), Some("high"));
    }

    #[test]
    fn an_engine_arg_string_means_all_roles() {
        let arg: EngineArg = serde_json::from_str("\"codex\"").unwrap();
        let map = arg.into_role_map();
        assert_eq!(map.all, short("codex"));
        assert!(map.leaf.is_none() && map.phases.is_empty());
        let roles: EngineArg = serde_json::from_str(r#"{"leaf":"claude"}"#).unwrap();
        assert_eq!(roles.into_role_map().leaf, short("claude"));
    }

    #[test]
    fn a_phase_name_that_is_unknown_is_rejected() {
        let map = RoleMap {
            phases: BTreeMap::from([("dance".to_string(), EngineSpec::Short("claude".into()))]),
            ..RoleMap::default()
        };
        let error = map.validate().unwrap_err();
        assert!(error.0.contains("dance"), "{error}");
        let good = RoleMap {
            phases: BTreeMap::from([("red".to_string(), EngineSpec::Short("claude".into()))]),
            ..RoleMap::default()
        };
        assert!(good.validate().is_ok());
    }
}
