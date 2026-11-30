//! The engine-agnostic execution matrix: the same role map and the same tool calls under three engine
//! configurations (Codex only, Claude only, mixed), with no live model.
//!
//! It lives here and not in `core/tests/agnostic_matrix.rs` because `core/tests` is `autotests = false`
//! (those guards are compiled into the daemon binary's tests) and `phase_launch` is `pub(super)`.
//! The tree half of a launch is `resolve_choice` + `NodeLaunchRoute::from_choice`, the two calls
//! `tree_job::node_run::launch_route` makes; `node_gate` itself (the phase wall, the role table for a
//! non-Claude node) is exercised against a real database in `hooks/gate.rs`, so here the tables it reads
//! are asserted per engine instead.

use super::*;
use crate::engines::adapters::engine_facts::{
    gate_enforces_roles, read_only_sandbox, write_sandbox,
};
use crate::engines::choice::{EngineChoice, EngineSpec, RoleMap, resolve_choice};
use crate::models::route_advice::RunnerKind;
use crate::role_policy::{Role, phase_allows_tool, role_allows_tool};

const CODEX: Option<RunnerKind> = Some(RunnerKind::Codex);
const CLAUDE: Option<RunnerKind> = Some(RunnerKind::Claude);

fn short(text: &str) -> EngineSpec {
    EngineSpec::Short(text.to_owned())
}

/// One engine configuration and what it must resolve to. `None` is `Auto`: the router decides.
struct Config {
    name: &'static str,
    map: RoleMap,
    /// root, orchestrator, leaf.
    tree: [Option<RunnerKind>; 3],
    /// plan, execute, review, rescue.
    phases: [Option<RunnerKind>; 4],
}

const TREE_ROLES: [&str; 3] = ["root", "orchestrator", "leaf"];
const PHASE_NAMES: [&str; 4] = ["plan", "execute", "review", "rescue"];

fn configs() -> Vec<Config> {
    vec![
        Config {
            name: "codex-only",
            map: RoleMap {
                all: Some(short("codex")),
                ..RoleMap::default()
            },
            tree: [CODEX, CODEX, CODEX],
            phases: [CODEX, CODEX, CODEX, CODEX],
        },
        Config {
            name: "claude-only",
            map: RoleMap {
                all: Some(short("claude")),
                ..RoleMap::default()
            },
            tree: [CLAUDE, CLAUDE, CLAUDE],
            phases: [CLAUDE, CLAUDE, CLAUDE, CLAUDE],
        },
        Config {
            name: "mixed",
            map: RoleMap {
                root: Some(short("claude")),
                orchestrator: Some(short("codex")),
                leaf: Some(short("codex")),
                phases: [("review".to_owned(), short("claude"))].into(),
                ..RoleMap::default()
            },
            tree: [CLAUDE, CODEX, CODEX],
            // Only review is named: the other phases are left to the router.
            phases: [None, None, CLAUDE, None],
        },
    ]
}

fn runner_of(route: &NodeLaunchRoute) -> Option<RunnerKind> {
    route.pin.as_ref().map(|pin| pin.runner)
}

#[test]
fn tree_roles_resolve_to_the_expected_runner_pin() {
    for config in configs() {
        for (role, expected) in TREE_ROLES.iter().zip(config.tree) {
            let choice = resolve_choice(None, &config.map, role).unwrap();
            let route = NodeLaunchRoute::from_choice(choice.clone());
            assert_eq!(runner_of(&route), expected, "{} / {role}", config.name);
            match expected {
                // A pin is hard: the only runner allowed, so nothing widens it.
                Some(runner) => {
                    assert_eq!(
                        route.restrict_runners,
                        Some(vec![runner]),
                        "{} / {role}",
                        config.name
                    );
                    assert!(matches!(choice, EngineChoice::Pin(_)));
                }
                None => assert_eq!(
                    route,
                    NodeLaunchRoute::default(),
                    "{} / {role}",
                    config.name
                ),
            }
        }
    }
}

#[test]
fn each_phase_resolves_to_the_expected_runner_and_sandbox() {
    for config in configs() {
        for (phase, expected) in PHASE_NAMES.iter().zip(config.phases) {
            let route = phase_launch(Some(phase), None, &config.map)
                .unwrap()
                .unwrap_or_else(|| panic!("{} / {phase}: no route", config.name));
            assert_eq!(runner_of(&route), expected, "{} / {phase}", config.name);

            // Read-only where the engine has such a mode, and only for a read-only phase (`plan`, `review`:
            // `rescue` writes its handoff, so it gets the write sandbox); an engine with none (and an
            // unpinned phase) relies on the gate's phase wall alone.
            let read_only_phase = matches!(*phase, "plan" | "review");
            let expected_sandbox = expected.and_then(|runner| {
                if read_only_phase {
                    read_only_sandbox(runner.as_str())
                } else {
                    write_sandbox(runner.as_str())
                }
            });
            let sandbox = route.pin.as_ref().and_then(|pin| pin.sandbox);
            assert_eq!(sandbox, expected_sandbox, "{} / {phase}", config.name);
        }
    }
}

#[test]
fn a_request_engine_beats_the_configured_phase_choice_on_every_config() {
    for config in configs() {
        for engine in ["codex", "claude"] {
            let route = phase_launch(Some("review"), Some(&short(engine)), &config.map)
                .unwrap()
                .unwrap();
            let expected = RunnerKind::parse(engine);
            assert_eq!(runner_of(&route), expected, "{} / {engine}", config.name);
            assert_eq!(route.restrict_runners, expected.map(|runner| vec![runner]));
        }
    }
}

#[test]
fn the_same_tool_calls_get_the_same_phase_walls_on_both_engines() {
    // The phase wall is keyed by the phase and never by the engine: a config only changes who runs the
    // phase, not what the phase may do.
    let input = serde_json::json!({});
    for phase in ["plan", "review", "rescue"] {
        assert!(
            phase_allows_tool(phase, "Edit", &input).is_err(),
            "{phase}: Edit"
        );
        assert!(
            phase_allows_tool(phase, "Read", &input).is_ok(),
            "{phase}: Read"
        );
    }
    // Codex's spelling of an edit is walled like Claude's.
    let patch = serde_json::json!("*** Begin Patch\n*** Update File: a.rs\n*** End Patch");
    for phase in ["plan", "review", "rescue"] {
        assert!(
            phase_allows_tool(phase, "apply_patch", &patch).is_err(),
            "{phase}: apply_patch"
        );
    }
    assert!(phase_allows_tool("execute", "Edit", &input).is_ok());
}

#[test]
fn only_a_non_claude_leaf_is_held_to_the_role_table() {
    let input = serde_json::json!({});
    for config in configs() {
        let leaf = config.tree[2].expect("every config pins its leaf");
        let enforced = gate_enforces_roles(leaf.as_str());
        assert_eq!(enforced, leaf == RunnerKind::Codex, "{}", config.name);
        if enforced {
            // The gate applies the role table: a leaf opens no children, but reads and edits.
            assert!(
                role_allows_tool(Role::Leaf, "Agent", &input).is_err(),
                "{}",
                config.name
            );
            assert!(
                role_allows_tool(Role::Leaf, "Read", &input).is_ok(),
                "{}",
                config.name
            );
            assert!(
                role_allows_tool(Role::Leaf, "Edit", &input).is_ok(),
                "{}",
                config.name
            );
        }
        // A Claude node keeps its cockpit tool walls: the gate does not apply the table to it.
        assert!(!gate_enforces_roles("claude"));
    }
}
