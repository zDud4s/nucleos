//! Tests of the skill/subagent materialization.

use super::*;

fn draft(kind: Kind, title: &str, grants: &[&str]) -> Draft {
    Draft {
        kind,
        title: title.into(),
        body: "Do the thing.".into(),
        grants: grants.iter().map(|g| (*g).to_owned()).collect(),
        evidence: Evidence::default(),
    }
}

fn ceiling() -> Ceiling {
    Ceiling::from_agents([vec!["Read", "Grep"]])
}

#[test]
fn a_skill_is_written_under_claude_skills() {
    let dir = tempfile::tempdir().unwrap();
    let out = materialize(
        dir.path(),
        &draft(Kind::Skill, "Run Gates", &[]),
        &ceiling(),
        None,
    )
    .unwrap();
    let Outcome::Written { path, .. } = out else {
        panic!("expected a write, got {out:?}");
    };
    assert_eq!(path, ".claude/skills/run-gates/SKILL.md");
    let text = std::fs::read_to_string(dir.path().join(&path)).unwrap();
    assert!(text.starts_with("---\nname: run-gates\n"));
    assert!(text.contains("Do the thing."));
}

#[test]
fn a_subagent_is_written_under_claude_agents_with_its_tools() {
    let dir = tempfile::tempdir().unwrap();
    let out = materialize(
        dir.path(),
        &draft(Kind::Subagent, "Scout", &["Read", "Grep"]),
        &ceiling(),
        None,
    )
    .unwrap();
    assert!(matches!(out, Outcome::Written { ref path, .. } if path == ".claude/agents/scout.md"));
    let text = std::fs::read_to_string(dir.path().join(".claude/agents/scout.md")).unwrap();
    assert!(text.contains("tools: Read, Grep"));
}

#[test]
fn a_subagent_without_tools_is_rejected_because_it_would_inherit_all() {
    let dir = tempfile::tempdir().unwrap();
    let out = materialize(
        dir.path(),
        &draft(Kind::Subagent, "Scout", &[]),
        &ceiling(),
        None,
    )
    .unwrap();
    assert!(matches!(out, Outcome::Rejected(_)));
    assert!(!dir.path().join(".claude").exists());
}

#[test]
fn a_tool_above_the_ceiling_is_a_capability_request_and_writes_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let out = materialize(
        dir.path(),
        &draft(Kind::Subagent, "Scout", &["Read", "Bash"]),
        &ceiling(),
        None,
    )
    .unwrap();
    assert_eq!(out, Outcome::CapabilityRequest(vec!["Bash".into()]));
    assert!(!dir.path().join(".claude").exists());
}

#[test]
fn untrusted_evidence_is_a_proposal_and_writes_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let mut d = draft(Kind::Skill, "From web", &[]);
    d.evidence = Evidence::from_tools(&["WebFetch"]);
    let out = materialize(dir.path(), &d, &ceiling(), None).unwrap();
    assert!(matches!(
        out,
        Outcome::Proposal(ProposalReason::Untrusted(_))
    ));
    assert!(!dir.path().join(".claude").exists());
}

#[test]
fn prompt_and_memory_are_not_materializable() {
    let dir = tempfile::tempdir().unwrap();
    for kind in [Kind::Prompt, Kind::Memory] {
        let out = materialize(dir.path(), &draft(kind, "Note", &[]), &ceiling(), None).unwrap();
        assert_eq!(out, Outcome::NotMaterializable(kind));
    }
}

#[test]
fn an_owner_content_name_is_rejected_by_the_invariants() {
    let dir = tempfile::tempdir().unwrap();
    let out = materialize(
        dir.path(),
        &draft(Kind::Subagent, "Specs", &["Read"]),
        &ceiling(),
        None,
    )
    .unwrap();
    // `.claude/agents/specs.md` has the stem `specs`.
    assert!(matches!(out, Outcome::Rejected(_)));
}

#[test]
fn a_title_with_no_usable_characters_is_rejected() {
    let dir = tempfile::tempdir().unwrap();
    let out = materialize(
        dir.path(),
        &draft(Kind::Skill, "!!!", &[]),
        &ceiling(),
        None,
    )
    .unwrap();
    assert!(matches!(out, Outcome::Rejected(_)));
}

#[test]
fn a_title_cannot_escape_the_project() {
    let dir = tempfile::tempdir().unwrap();
    let out = materialize(
        dir.path(),
        &draft(Kind::Skill, "../../evil", &[]),
        &ceiling(),
        None,
    )
    .unwrap();
    let Outcome::Written { path, .. } = out else {
        panic!("slug should have flattened the title");
    };
    assert_eq!(path, ".claude/skills/evil/SKILL.md");
}

#[test]
fn the_same_content_twice_is_unchanged() {
    let dir = tempfile::tempdir().unwrap();
    let d = draft(Kind::Skill, "Twice", &[]);
    materialize(dir.path(), &d, &ceiling(), None).unwrap();
    let out = materialize(dir.path(), &d, &ceiling(), None).unwrap();
    assert!(matches!(out, Outcome::Unchanged { .. }));
}

#[test]
fn a_hand_edited_file_is_never_overwritten() {
    let dir = tempfile::tempdir().unwrap();
    let d = draft(Kind::Skill, "Edited", &[]);
    let Outcome::Written { path, hash } = materialize(dir.path(), &d, &ceiling(), None).unwrap()
    else {
        panic!("first write");
    };
    std::fs::write(dir.path().join(&path), "mine").unwrap();
    let mut newer = d.clone();
    newer.body = "Changed.".into();
    let out = materialize(dir.path(), &newer, &ceiling(), Some(&hash)).unwrap();
    assert!(matches!(out, Outcome::HandEdited { .. }));
    assert_eq!(
        std::fs::read_to_string(dir.path().join(path)).unwrap(),
        "mine"
    );
}

#[test]
fn a_file_the_tuner_wrote_is_updated_when_the_hash_matches() {
    let dir = tempfile::tempdir().unwrap();
    let d = draft(Kind::Skill, "Evolving", &[]);
    let Outcome::Written { path, hash } = materialize(dir.path(), &d, &ceiling(), None).unwrap()
    else {
        panic!("first write");
    };
    let mut newer = d.clone();
    newer.body = "Changed.".into();
    let out = materialize(dir.path(), &newer, &ceiling(), Some(&hash)).unwrap();
    assert!(matches!(out, Outcome::Written { .. }));
    assert!(
        std::fs::read_to_string(dir.path().join(path))
            .unwrap()
            .contains("Changed.")
    );
}

#[test]
fn an_existing_file_with_no_record_is_left_alone() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join(".claude/skills/pre/SKILL.md");
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(&path, "owner's").unwrap();
    let out = materialize(
        dir.path(),
        &draft(Kind::Skill, "Pre", &[]),
        &ceiling(),
        None,
    )
    .unwrap();
    assert!(matches!(out, Outcome::HandEdited { .. }));
    assert_eq!(std::fs::read_to_string(path).unwrap(), "owner's");
}
