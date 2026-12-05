//! Tests of the tier 3 proposals.

use super::*;
use crate::tuner::{Evidence, PieceKind};
use crate::workflows::param_store::Mode;

fn change(target: Target, evidence: Evidence) -> Change {
    Change {
        target,
        evidence,
        grants: Vec::new(),
        mode: Mode::Auto,
        current: None,
        proposed: None,
    }
}

fn local() -> Target {
    Target::LocalPiece {
        kind: PieceKind::Skill,
        path: ".claude/skills/x/SKILL.md".into(),
    }
}

fn measured() -> Vec<Measurement> {
    vec![Measurement {
        metric: Metric::TokensPerTask,
        baseline: Some(120.0),
        expected: Some(90.0),
        samples: 8,
    }]
}

#[test]
fn a_shared_change_becomes_a_proposal_with_its_numbers() {
    let change = change(Target::Shared(SharedScope::Routing), Evidence::default());
    let proposal = prepare(
        &change,
        &Ceiling::default(),
        "route small tasks",
        measured(),
    )
    .unwrap();
    assert_eq!(proposal.reason, ProposalReason::Tier3);
    let text = proposal.render();
    assert!(text.contains("routing"));
    assert!(text.contains("tokens per task: baseline 120, expected 90 (8 tasks)"));
}

#[test]
fn an_untrusted_local_change_is_a_proposal_naming_the_tool() {
    let change = change(local(), Evidence::from_tools(&["WebFetch"]));
    let proposal = prepare(&change, &Ceiling::default(), "why", measured()).unwrap();
    assert!(matches!(proposal.reason, ProposalReason::Untrusted(_)));
    assert!(proposal.render().contains("WebFetch"));
}

#[test]
fn a_proposal_without_measurements_is_refused() {
    let change = change(
        Target::Shared(SharedScope::DispatchTable),
        Evidence::default(),
    );
    let result = prepare(&change, &Ceiling::default(), "w", vec![]);
    assert_eq!(result, Err(NotPrepared::NoMeasurements));
}

#[test]
fn a_change_the_gates_would_apply_or_reject_is_not_a_proposal() {
    let applied = prepare(
        &change(local(), Evidence::default()),
        &Ceiling::default(),
        "w",
        measured(),
    );
    assert!(matches!(
        applied,
        Err(NotPrepared::OtherVerdict(Verdict::Apply(_)))
    ));
    let code = Target::ProjectCode {
        path: "src/a.rs".into(),
    };
    let rejected = prepare(
        &change(code, Evidence::default()),
        &Ceiling::default(),
        "w",
        measured(),
    );
    assert!(matches!(
        rejected,
        Err(NotPrepared::OtherVerdict(Verdict::Rejected(_)))
    ));
}

#[test]
fn unmeasured_numbers_are_said_so() {
    let change = change(
        Target::Shared(SharedScope::PhaseStructure),
        Evidence::default(),
    );
    let m = vec![Measurement {
        metric: Metric::OwnerInterventions,
        baseline: None,
        expected: None,
        samples: 0,
    }];
    let text = prepare(&change, &Ceiling::default(), "w", m)
        .unwrap()
        .render();
    assert!(text.contains("baseline not measured, expected not measured"));
}
