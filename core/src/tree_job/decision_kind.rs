//! The kind of a tree decision, read from its STRUCTURE and not from the whole text.
//!
//! `decisions` has no kind column, and a question is `header` + optional `\n\nThe node's own
//! report:\n...` suffix (`gate_summary::reason_suffix`). The old classifier searched the whole text
//! for "budget" and the like, so a handoff that merely mentioned a budget sent an ordinary question
//! to the owner with no decision run. Now:
//!
//! 1. A call site that carries a [`tag`] prefix on its question (the tag wins). The tag exists, but
//!    callers only use it where they choose to; an untagged question is classified by wording.
//! 2. Otherwise a wording fallback runs over the HEADER only (the first paragraph), never over the
//!    appended handoff or reason, for the budget/widen/ticket wording.
//! 3. Governance is the exception: a question that names a governance path ANYWHERE (header or the
//!    appended handoff) and would otherwise be `ordinary` is `governance_file`, owner-bound.
//!
//! Also here: the decision run's escape hatch (`OWNER`) and [`is_governance_path`], the one
//! predicate for the files a self-answer or an automatic widening must never touch.

use super::auto_resolve::DecisionKind;

const TAG_START: &str = "[kind:";

/// Governance names, lowercase. A name ending in `/` is a directory prefix (matched at the start of
/// a path or after any `/`); any other is a file name or path suffix (matched on a `/` boundary).
/// Only the owner may say these change: test gates, build manifests, hooks, workflow state, agent
/// config and the bundled skills/agents/workflow, CI.
const GOVERNANCE_NAMES: &[&str] = &[
    "nucleos.tests.yaml",
    "cargo.toml", // core/Cargo.toml and every other manifest
    "cargo.lock",
    "scripts/gates.sh",
    ".githooks/",
    ".nucleos/",
    ".claude/",
    "core/assets/nucleos-dev/",
    ".github/workflows/",
];

/// Whether `path` is a governance file (see [`GOVERNANCE_NAMES`]); `\` and `/` are the same.
pub(super) fn is_governance_path(path: &str) -> bool {
    let path = path.replace('\\', "/").to_lowercase();
    let path = path.trim_start_matches("./");
    GOVERNANCE_NAMES.iter().any(|name| {
        if name.ends_with('/') {
            path.starts_with(name) || path.contains(&format!("/{name}"))
        } else {
            path == *name || path.ends_with(&format!("/{name}"))
        }
    })
}

/// Whether free text names a governance path anywhere: a token that is one, or a governance name
/// as a substring.
pub(super) fn names_governance(text: &str) -> bool {
    let lower = text.replace('\\', "/").to_lowercase();
    GOVERNANCE_NAMES.iter().any(|name| lower.contains(name))
        || lower
            .split(|c: char| !(c.is_alphanumeric() || matches!(c, '/' | '.' | '_' | '-')))
            .any(is_governance_path)
}

/// `question` prefixed with the tag of `kind`. The call site that raises an owner-only question
/// uses this, so nothing has to guess its kind from the wording.
pub fn tag(kind: DecisionKind, question: &str) -> String {
    format!("{TAG_START}{}] {question}", kind.as_str())
}

/// `(tag, rest)`: the kind tag a question starts with, if any, and the question without it.
fn split_tag(question: &str) -> (Option<&str>, &str) {
    let trimmed = question.trim_start();
    if let Some(rest) = trimmed.strip_prefix(TAG_START)
        && let Some((kind, body)) = rest.split_once(']')
    {
        return (Some(kind.trim()), body.trim_start());
    }
    (None, question)
}

/// The question without its kind tag.
pub(super) fn strip_tag(question: &str) -> &str {
    split_tag(question).1
}

/// The header of a question: its first paragraph, tag removed. The appended handoff/reason is never
/// part of it.
pub(super) fn header_of(question: &str) -> &str {
    let body = strip_tag(question);
    let end = [body.find("\n\n"), body.find("\r\n\r\n")]
        .into_iter()
        .flatten()
        .min()
        .unwrap_or(body.len());
    body[..end].trim()
}

/// The kind of `question` as the text `auto_resolve::verdict` takes. An unknown tag is owner-only.
pub(super) fn kind_of(question: &str) -> &'static str {
    let base = match split_tag(question).0 {
        Some(tag) => DecisionKind::parse(tag).map_or("unknown", DecisionKind::as_str),
        None => from_header_wording(header_of(question)),
    };
    if base == "ordinary" && names_governance(strip_tag(question)) {
        return "governance_file";
    }
    base
}

/// The fallback for a question whose call site did not tag it: wording, header only.
fn from_header_wording(header: &str) -> &'static str {
    let lower = header.to_lowercase();
    if names_governance(header) {
        "governance_file"
    } else if lower.contains("widen") && lower.contains("path") {
        "widen_paths"
    } else if lower.contains("budget") {
        "budget_raise"
    } else if lower.contains("ticket #") || lower.contains("pick an owner") {
        "ticket_ownership"
    } else {
        "ordinary"
    }
}

/// Whether a decision run's reply says "this is the owner's": it starts with the word `OWNER`.
pub(super) fn wants_owner(answer: &str) -> bool {
    answer
        .trim_start()
        .split(|c: char| !c.is_alphanumeric())
        .next()
        .is_some_and(|word| word == "OWNER")
}

/// Whether a self-answer is about a governance file: the whole question (header AND appended
/// handoff) or the answer names one. Either way the decision is the owner's.
pub(super) fn governance_in_play(question: &str, answer: &str) -> bool {
    names_governance(question) || names_governance(answer)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tree_job::auto_resolve::is_owner_only;

    #[test]
    fn a_handoff_that_mentions_a_budget_does_not_make_the_question_owner_only() {
        let question = "node n1 of branch api reported blocked; how should it go on?\n\n\
                        The node's own report:\nBlocked reason: the budget for tokens looked tight \
                        and I wanted to widen the path set";
        assert_eq!(kind_of(question), "ordinary");
        assert!(!is_owner_only(kind_of(question)));
    }

    #[test]
    fn the_header_alone_still_falls_back_on_wording() {
        assert_eq!(
            kind_of("Raise the budget, or say how the node should go on."),
            "budget_raise"
        );
        assert_eq!(kind_of("Widen the declared paths to core/?"), "widen_paths");
        assert_eq!(
            kind_of("Ticket #5 was launched twice. Pick an owner."),
            "ticket_ownership"
        );
    }

    #[test]
    fn a_tag_wins_over_the_wording_and_is_not_part_of_the_header() {
        let tagged = tag(
            DecisionKind::BudgetRaise,
            "Node n1 is stuck; how should it go on?",
        );
        assert_eq!(kind_of(&tagged), "budget_raise");
        assert_eq!(header_of(&tagged), "Node n1 is stuck; how should it go on?");
        assert_eq!(strip_tag(&tagged), "Node n1 is stuck; how should it go on?");
        let ordinary = tag(DecisionKind::Ordinary, "Raise the budget?");
        assert_eq!(kind_of(&ordinary), "ordinary");
        assert_eq!(kind_of("[kind:nonsense] hello"), "unknown");
        assert!(is_owner_only(kind_of("[kind:nonsense] hello")));
    }

    #[test]
    fn governance_stays_owner_only() {
        assert_eq!(kind_of("May I edit nucleos.tests.yaml?"), "governance_file");
        assert_eq!(kind_of("May I edit scripts/gates.sh?"), "governance_file");
        assert_eq!(
            kind_of("Add a dependency in core/Cargo.toml?"),
            "governance_file"
        );
        assert_eq!(
            kind_of(&tag(
                DecisionKind::GovernanceFile,
                "node n1 was denied; how to go on?"
            )),
            "governance_file"
        );
        assert!(is_owner_only("governance_file"));
        assert!(governance_in_play(
            "stuck\n\nThe node's own report:\nneeds nucleos.tests.yaml changed",
            "Add the entry"
        ));
        assert!(governance_in_play(
            "stuck on a test",
            "Add the entry to nucleos.tests.yaml"
        ));
        assert!(!governance_in_play("stuck on a test", "Retry the node"));
    }

    #[test]
    fn a_governance_path_named_only_in_the_handoff_makes_the_question_owner_bound() {
        let question = "node n1 reported blocked; how should it go on?\n\n\
                        The node's own report:\nI need to edit core\\Cargo.toml";
        assert_eq!(kind_of(question), "governance_file");
        assert!(is_owner_only(kind_of(question)));
        assert_eq!(
            kind_of(&tag(DecisionKind::Ordinary, question)),
            "governance_file"
        );
    }

    #[test]
    fn governance_paths_are_recognised() {
        for path in [
            "nucleos.tests.yaml",
            "sub/nucleos.tests.yaml",
            "core/Cargo.toml",
            "sidecars/echo/Cargo.toml",
            "Cargo.lock",
            "scripts/gates.sh",
            ".githooks/pre-commit",
            ".nucleos/workflow/workflow.md",
            ".claude/settings.json",
            "core/assets/nucleos-dev/.claude/skills/x/SKILL.md",
            ".github/workflows/ci.yml",
            "core\\Cargo.toml",
            "./scripts/gates.sh",
        ] {
            assert!(is_governance_path(path), "{path}");
        }
        for path in [
            "core/src/main.rs",
            "scripts/gates.sh.bak",
            "core/src/cargo.tomlx",
            "docs/githooks.md",
            "shell/package.json",
        ] {
            assert!(!is_governance_path(path), "{path}");
        }
    }

    #[test]
    fn only_the_word_owner_at_the_start_escalates() {
        assert!(wants_owner("OWNER: this changes the spec's scope"));
        assert!(wants_owner("  OWNER\nwhy"));
        assert!(!wants_owner("The owner already said yes"));
        assert!(!wants_owner("OWNERSHIP of the ticket stays with n1"));
        assert!(!wants_owner("go left"));
    }
}
