//! Tests of the tuner gates: one block per gate, all through `evaluate`.

use serde_json::json;

use super::*;
use crate::tuner::{Change, ProposalReason, Verdict, evaluate};
use crate::workflows::param_manifest::{ParamDecl, ParamType};
use crate::workflows::param_store::Mode;

fn decl(tier: u8) -> ParamDecl {
    ParamDecl {
        name: "some.knob".into(),
        ty: ParamType::Int,
        min: Some(1.0),
        max: Some(9.0),
        values: Vec::new(),
        default: None,
        tier,
        file: "x.yaml".into(),
        key: "knob".into(),
        description: None,
    }
}

fn change(target: Target) -> Change {
    Change {
        target,
        evidence: Evidence::default(),
        grants: Vec::new(),
        mode: Mode::Auto,
        current: Some(json!(3)),
        proposed: Some(json!(5)),
    }
}

fn piece(path: &str) -> Target {
    Target::LocalPiece {
        kind: PieceKind::Skill,
        path: path.into(),
    }
}

fn ceiling(tools: &[&str]) -> Ceiling {
    Ceiling::from_agents([tools.to_vec()])
}

fn rejected(verdict: &Verdict) -> bool {
    matches!(verdict, Verdict::Rejected(_))
}

// -- tier classification --

#[test]
fn a_declared_tier_one_parameter_is_applied_autonomously() {
    let verdict = evaluate(&change(Target::Param(decl(1))), &Ceiling::default());
    assert_eq!(verdict, Verdict::Apply(Tier::One));
}

#[test]
fn a_declared_parameter_the_bundle_reserves_is_a_proposal() {
    let verdict = evaluate(&change(Target::Param(decl(2))), &Ceiling::default());
    assert_eq!(verdict, Verdict::Proposal(ProposalReason::Tier3));
}

#[test]
fn project_local_pieces_and_overlay_targets_are_tier_two() {
    for target in [
        piece("skills/tidy/SKILL.md"),
        Target::Overlay {
            path: "agents/reviewer.md".into(),
        },
    ] {
        let verdict = evaluate(&change(target), &Ceiling::default());
        assert_eq!(verdict, Verdict::Apply(Tier::Two));
    }
}

#[test]
fn every_shared_kind_is_a_proposal_never_applied() {
    let shared = [
        SharedScope::BundleLibrary("b".into()),
        SharedScope::MachineScope("m".into()),
        SharedScope::OtherProject("p".into()),
        SharedScope::PhaseStructure,
        SharedScope::Routing,
        SharedScope::DispatchTable,
    ];
    for scope in shared {
        let verdict = evaluate(&change(Target::Shared(scope)), &Ceiling::default());
        assert_eq!(verdict, Verdict::Proposal(ProposalReason::Tier3));
    }
    let verdict = evaluate(
        &change(Target::NewCapability("x".into())),
        &Ceiling::default(),
    );
    assert_eq!(verdict, Verdict::Proposal(ProposalReason::Tier3));
}

#[test]
fn a_path_outside_the_project_is_rejected() {
    for path in [
        "../x.md",
        "/etc/x",
        "a/../b.md",
        "C:/x.md",
        "a\\b.md",
        "",
        "a//b.md",
    ] {
        assert!(
            rejected(&evaluate(&change(piece(path)), &Ceiling::default())),
            "{path}"
        );
    }
}

// -- untouchable invariants --

#[test]
fn memory_decisions_plans_and_specs_are_untouchable() {
    for path in [
        "memory.md",
        "x/Decisions.md",
        "plans/p.md",
        "docs/specs/s.md",
        "memory/m.md",
    ] {
        assert!(
            rejected(&evaluate(&change(piece(path)), &Ceiling::default())),
            "{path}"
        );
    }
}

#[test]
fn gates_and_git_files_are_untouchable() {
    for path in [
        "scripts/gates.sh",
        ".github/workflows/ci.yml",
        ".git/config",
        ".githooks/pre-commit",
    ] {
        let target = Target::Overlay { path: path.into() };
        assert!(
            rejected(&evaluate(&change(target), &Ceiling::default())),
            "{path}"
        );
    }
}

#[test]
fn project_code_is_never_touched() {
    let target = Target::ProjectCode {
        path: "src/main.rs".into(),
    };
    assert!(rejected(&evaluate(&change(target), &Ceiling::default())));
}

// -- provenance --

#[test]
fn evidence_with_an_untrusted_tool_use_is_proposal_only() {
    for tool in [
        "WebFetch",
        "websearch",
        "mcp__nucleos__web_read",
        "get_email",
        "download_file",
    ] {
        let mut c = change(Target::Param(decl(1)));
        c.evidence = Evidence::from_tools(&["Read", tool]);
        assert!(
            matches!(
                evaluate(&c, &Ceiling::default()),
                Verdict::Proposal(ProposalReason::Untrusted(_))
            ),
            "{tool}"
        );
    }
}

#[test]
fn evidence_wrapped_in_the_untrusted_marker_is_proposal_only() {
    let mut c = change(piece("skills/a/SKILL.md"));
    c.evidence = Evidence::from_tools(&["Read"]).with_output("x <<<untrusted:abc>>> y");
    assert!(matches!(
        evaluate(&c, &Ceiling::default()),
        Verdict::Proposal(ProposalReason::Untrusted(_))
    ));
}

#[test]
fn evidence_from_trusted_tools_only_does_not_block() {
    let mut c = change(Target::Param(decl(1)));
    c.evidence = Evidence::from_tools(&["Read", "Grep", "mcp__nucleos__verify"]);
    assert_eq!(evaluate(&c, &Ceiling::default()), Verdict::Apply(Tier::One));
}

// -- privilege ceiling --

#[test]
fn a_grant_within_the_union_of_existing_agents_is_applied() {
    let ceiling = Ceiling::from_agents([vec!["Read", "Grep"], vec!["mcp__nucleos__verify"]]);
    let mut c = change(piece("agents/new.md"));
    c.grants = vec!["verify".into(), "Read".into()];
    assert_eq!(evaluate(&c, &ceiling), Verdict::Apply(Tier::Two));
}

#[test]
fn a_grant_above_the_ceiling_routes_to_a_capability_request() {
    let mut c = change(piece("agents/new.md"));
    c.grants = vec!["Read".into(), "Bash".into(), "Bash".into(), "Write".into()];
    assert_eq!(
        evaluate(&c, &ceiling(&["Read"])),
        Verdict::CapabilityRequest(vec!["Bash".into(), "Write".into()])
    );
}

// -- fixed mode --

#[test]
fn a_fixed_parameter_is_only_a_suggestion_with_numbers() {
    let mut c = change(Target::Param(decl(1)));
    c.mode = Mode::Fixed;
    assert_eq!(
        evaluate(&c, &Ceiling::default()),
        Verdict::Suggestion {
            current: Some(json!(3)),
            proposed: Some(json!(5)),
        }
    );
}

// -- order --

#[test]
fn an_invariant_beats_every_later_gate() {
    let mut c = change(piece("memory.md"));
    c.evidence = Evidence::from_tools(&["WebFetch"]);
    c.grants = vec!["Bash".into()];
    assert!(rejected(&evaluate(&c, &Ceiling::default())));
}

#[test]
fn tier_three_stays_a_proposal_whatever_the_evidence() {
    let mut c = change(Target::Shared(SharedScope::Routing));
    c.evidence = Evidence::from_tools(&["WebFetch"]);
    assert_eq!(
        evaluate(&c, &Ceiling::default()),
        Verdict::Proposal(ProposalReason::Tier3)
    );
}
