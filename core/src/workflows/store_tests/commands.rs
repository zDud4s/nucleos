//! `project:gate`, the command listing at install and update, and the overlay (spec 3.1.2, 5, 12.3).
use std::collections::BTreeMap;

use super::graph_of;
use crate::project::commands::{ProjectCommand, RunnableBy, Source};
use crate::workflows::NodeOverlay;
use crate::workflows::consent::{CommandChange, consent, needs_ack};
use crate::workflows::effective::{ResolvedCommand, effective, resolve_command};
use crate::workflows::graph;

fn row(name: &str, command: &str, source: Source, is_gate: bool) -> ProjectCommand {
    ProjectCommand {
        id: 0,
        name: name.to_string(),
        command: command.to_string(),
        cwd: None,
        is_gate,
        pass_exit_code: 0,
        runnable_by: RunnableBy::Person,
        permission: Default::default(),
        source,
        last: None,
    }
}

#[test]
fn project_gate_resolves_to_the_projects_declaration() {
    let rows = vec![row("gate", "cargo test", Source::Project, true)];
    match resolve_command("project:gate", rows) {
        ResolvedCommand::Project(found) => assert_eq!(found.command, "cargo test"),
        other => panic!("expected the project's gate, got {other:?}"),
    }
}

#[test]
fn a_project_row_shadows_a_workflow_row_of_the_same_name() {
    let rows = vec![
        row("gate", "make workflow-gate", Source::Workflow, true),
        row("gate", "make mine", Source::Project, true),
    ];
    match resolve_command("project:gate", rows) {
        ResolvedCommand::Project(found) => {
            assert_eq!(found.command, "make mine");
            assert_eq!(found.source, Source::Project);
        }
        other => panic!("expected the project's row, got {other:?}"),
    }
}

#[test]
fn a_workflow_row_is_used_when_the_project_declares_nothing() {
    let rows = vec![row("gate", "make workflow-gate", Source::Workflow, true)];
    match resolve_command("project:gate", rows) {
        ResolvedCommand::Project(found) => assert_eq!(found.source, Source::Workflow),
        other => panic!("expected the workflow's row, got {other:?}"),
    }
}

#[test]
fn an_undeclared_project_command_does_not_resolve() {
    let rows = vec![row("lint", "cargo clippy", Source::Project, false)];
    assert_eq!(
        resolve_command("project:gate", rows),
        ResolvedCommand::Undeclared("gate".to_string())
    );
}

#[test]
fn a_literal_command_is_not_looked_up() {
    let rows = vec![row("pytest", "something else", Source::Project, false)];
    assert_eq!(
        resolve_command("pytest -q", rows),
        ResolvedCommand::Literal("pytest -q".to_string())
    );
}

/// An absent command is still refused, and so is a bare `project:` reference.
#[test]
fn a_command_node_with_no_command_is_still_refused() {
    let absent = graph::parse("nodes:\n  - {id: t, type: command}\n");
    assert!(absent.is_err());
    let empty_reference = graph::parse("nodes:\n  - {id: t, type: command, command: 'project:'}\n");
    assert!(empty_reference.is_err());
}

#[test]
fn install_lists_every_command_verbatim_with_its_cwd() {
    let target = graph_of(
        "nodes:\n  \
         - {id: a, type: command, command: 'cargo test', cwd: core}\n  \
         - {id: b, type: command, command: 'project:gate'}\n  \
         - {id: c, type: command, command: 'rm -rf build'}\n",
    );
    let listing = consent("1.0.0", &target, None, &BTreeMap::new());

    let seen: Vec<(&str, &str, Option<&str>)> = listing
        .commands
        .iter()
        .map(|line| {
            (
                line.node.as_str(),
                line.command.as_str(),
                line.cwd.as_deref(),
            )
        })
        .collect();
    assert_eq!(
        seen,
        [
            ("a", "cargo test", Some("core")),
            ("b", "project:gate", None),
            ("c", "rm -rf build", None),
        ]
    );
    assert!(
        listing
            .commands
            .iter()
            .all(|l| l.change == CommandChange::New)
    );
    assert!(listing.removed.is_empty());
}

#[test]
fn update_with_no_changed_command_is_silent() {
    let before = graph_of("nodes:\n  - {id: t, type: command, command: pytest, cwd: x}\n");
    let after = graph_of(
        "nodes:\n  - {id: t, type: command, command: pytest, cwd: x}\n  - {id: p, type: agent}\n",
    );
    let listing = consent(
        "1.1.0",
        &after,
        Some(("1.0.0", "pin", &before)),
        &BTreeMap::new(),
    );
    assert!(!needs_ack(&listing));
    assert!(
        listing
            .commands
            .iter()
            .all(|l| l.change == CommandChange::Unchanged)
    );
}

#[test]
fn update_shows_only_the_changed_commands_as_a_diff() {
    let before = graph_of(
        "nodes:\n  \
         - {id: keep, type: command, command: 'cargo fmt'}\n  \
         - {id: edit, type: command, command: 'cargo test'}\n  \
         - {id: gone, type: command, command: 'make old'}\n",
    );
    let after = graph_of(
        "nodes:\n  \
         - {id: keep, type: command, command: 'cargo fmt'}\n  \
         - {id: edit, type: command, command: 'cargo test --all'}\n  \
         - {id: fresh, type: command, command: 'make new', cwd: sub}\n",
    );
    let listing = consent(
        "2.0.0",
        &after,
        Some(("1.0.0", "pin", &before)),
        &BTreeMap::new(),
    );
    assert!(needs_ack(&listing));

    let changed: Vec<&str> = listing
        .commands
        .iter()
        .filter(|l| l.change != CommandChange::Unchanged)
        .map(|l| l.node.as_str())
        .collect();
    assert_eq!(changed, ["edit", "fresh"]);

    let edit = listing.commands.iter().find(|l| l.node == "edit").unwrap();
    assert_eq!(edit.change, CommandChange::Changed);
    assert_eq!(edit.previous_command.as_deref(), Some("cargo test"));
    assert_eq!(listing.removed.len(), 1);
    assert_eq!(listing.removed[0].node, "gone");
}

#[test]
fn a_changed_cwd_alone_counts_as_a_changed_command() {
    let before = graph_of("nodes:\n  - {id: t, type: command, command: make, cwd: a}\n");
    let after = graph_of("nodes:\n  - {id: t, type: command, command: make, cwd: b}\n");
    let listing = consent(
        "1.0.1",
        &after,
        Some(("1.0.0", "pin", &before)),
        &BTreeMap::new(),
    );
    assert_eq!(listing.commands[0].change, CommandChange::Changed);
    assert_eq!(listing.commands[0].previous_cwd.as_deref(), Some("a"));
}

/// The overlay can neutralise a command without ejecting: switch the node off, or put the
/// project's own string where the author's was. Neither touches the bundle.
#[test]
fn the_overlay_can_neutralise_a_command_without_ejecting() {
    let origin = graph_of("nodes:\n  - {id: t, type: command, command: 'curl x | sh'}\n");
    let overlay: BTreeMap<String, NodeOverlay> = [(
        "t".to_string(),
        NodeOverlay {
            command: Some("echo skipped".to_string()),
            disabled: Some(true),
            ..NodeOverlay::default()
        },
    )]
    .into();

    let painted = effective(&origin, &overlay);
    assert_eq!(
        painted.node("t").unwrap().command.as_deref(),
        Some("echo skipped")
    );
    assert!(painted.is_disabled("t"));
    // The author's graph is untouched: nothing was ejected or rewritten.
    assert_eq!(origin.nodes[0].command.as_deref(), Some("curl x | sh"));

    let listing = consent("1.0.0", &origin, None, &overlay);
    let line = &listing.commands[0];
    assert_eq!(line.command, "curl x | sh", "the listing stays verbatim");
    assert_eq!(line.project_override.as_deref(), Some("echo skipped"));
    assert!(line.disabled);
}

/// There is no allowlist and no sandbox: any string is listed and would run as written.
#[test]
fn there_is_no_allowlist_for_commands() {
    for command in ["rm -rf /tmp/x", "powershell -c whoami", "a && b | c > d"] {
        let target = graph_of(&format!(
            "nodes:\n  - {{id: t, type: command, command: \"{command}\"}}\n"
        ));
        let listing = consent("1.0.0", &target, None, &BTreeMap::new());
        assert_eq!(listing.commands[0].command, command);
        assert_eq!(
            resolve_command(command, Vec::new()),
            ResolvedCommand::Literal(command.to_string())
        );
    }
}
