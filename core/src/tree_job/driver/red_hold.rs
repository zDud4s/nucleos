//! A red branch that has not changed is not re-gated only because its base moved.
//!
//! If the branch's last gate was red, it has no commit of its own since that gate, and the base's
//! delta touches nothing of the failure's signature, a catch-up would only repeat the same red. The
//! signature is the files of the failing tests plus the `reads` of the red test groups
//! (`nucleos.tests.yaml`): a delta inside it may have fixed an inherited red, so the catch-up runs.
//!
//! [`decide`] is the pure decision; [`skip_reason`] gathers its facts from git and the branch record
//! and fails open (`None`, "catch up as before") whenever one of them is missing.

use serde_json::Value;

use super::catchup::{diff_touches, git_ref, signature_of};
use super::git;
use crate::tests_map::{self, MapState};
use crate::tree_job::model::Branch;
use crate::tree_job::store::TreeJob;

/// The key of `Branch.extra` that says why the last catch-up was skipped (one line).
pub(super) const SKIPPED_KEY: &str = "regate_skipped";

/// What the catch-up path does with a branch.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Decision {
    Regate,
    /// Not re-gated; the one-line reason is shown on the branch.
    Skip(String),
}

/// Everything [`decide`] needs, already read.
pub(super) struct Facts<'a> {
    /// The branch's last gate verdict was red.
    pub last_red: bool,
    /// The HEAD the red gate measured, and the branch's HEAD now. Either unknown means "regate".
    pub gated_head: Option<&'a str>,
    pub head: Option<&'a str>,
    /// Failed test ids and the `reads` of the red groups.
    pub failed_ids: &'a [String],
    pub reads: &'a [String],
    /// Files changed by the base since the branch forked from it.
    pub delta: &'a [String],
}

pub(super) fn decide(facts: &Facts<'_>) -> Decision {
    if !facts.last_red {
        return Decision::Regate;
    }
    let (Some(gated), Some(head)) = (facts.gated_head, facts.head) else {
        return Decision::Regate;
    };
    if gated != head {
        return Decision::Regate;
    }
    // A red with no test ids (invariants, clippy, a compile error) has no known signature: any delta
    // may be the fix, so it is never held.
    if facts.failed_ids.is_empty() && facts.reads.is_empty() {
        return Decision::Regate;
    }
    let in_reads = facts.delta.iter().any(|file| {
        let file = file.replace('\\', "/");
        facts
            .reads
            .iter()
            .any(|read| tests_map::matches(read, &file))
    });
    if in_reads || diff_touches(facts.delta, facts.failed_ids) {
        return Decision::Regate;
    }
    Decision::Skip(format!(
        "red since {gated} with no new commit; the base's {} changed file(s) do not touch its failure",
        facts.delta.len()
    ))
}

fn last_verdict_is_red(branch: &Branch) -> bool {
    branch
        .gates
        .iter()
        .rev()
        .filter_map(|entry| entry.get("verdict").and_then(Value::as_str))
        .find(|verdict| matches!(*verdict, "green" | "red" | "inherited"))
        == Some("red")
}

/// The HEAD the branch's red gate measured, as the gate remembered it.
pub(super) fn gated_head(branch: &Branch) -> Option<String> {
    ["gate_ticket", "gate_check_ticket"]
        .iter()
        .filter_map(|key| branch.extra.get(*key)?.get("head")?.as_str())
        .next()
        .map(str::to_owned)
}

/// The reason to skip the catch-up of `name` against `base`, or `None` to catch up as before.
pub(super) async fn skip_reason(job: &TreeJob, name: &str, base: &str) -> Option<String> {
    let branch = job.manifest.branches.get(name)?;
    if branch.state != "red" || !last_verdict_is_red(branch) {
        return None;
    }
    let gated = gated_head(branch)?;
    let git_branch = branch.git_branch.as_deref()?;
    let root = job.manifest.project_root.as_str();
    let head = git(root, &["rev-parse", "--verify", &git_ref(git_branch)])
        .await
        .ok()?;
    let base_ref = git_ref(base);
    let fork = git(root, &["merge-base", &git_ref(git_branch), &base_ref])
        .await
        .ok()?;
    let range = format!("{}..{base_ref}", fork.trim());
    let listing = git(root, &["diff", "--name-only", &range]).await.ok()?;
    let delta: Vec<String> = listing.lines().map(str::to_owned).collect();
    let failed_ids = signature_of(branch);
    let groups: Vec<&str> = branch
        .extra
        .get("gate_red_tests")
        .and_then(Value::as_object)
        .map(|map| map.keys().map(String::as_str).collect())
        .unwrap_or_default();
    // No failed ids and no red groups: the failure's signature is unknown, catch up as before.
    if groups.is_empty() && failed_ids.is_empty() {
        return None;
    }
    let reads: Vec<String> = match tests_map::load(std::path::Path::new(root)) {
        MapState::Valid(map) => groups
            .iter()
            .filter_map(|group| map.tests.groups.get(*group))
            .flat_map(|group| group.reads.clone().unwrap_or_else(|| vec![String::new()]))
            .collect(),
        // Without a usable map the groups' inputs are unknown: catch up as before.
        _ => return None,
    };
    // A group with no `reads` reads the whole tree: any delta is inside its signature.
    if reads.iter().any(String::is_empty) {
        return None;
    }
    let head = head.trim().to_owned();
    let facts = Facts {
        last_red: true,
        gated_head: Some(&gated),
        head: Some(&head),
        failed_ids: &failed_ids,
        reads: &reads,
        delta: &delta,
    };
    match decide(&facts) {
        Decision::Skip(reason) => Some(reason),
        Decision::Regate => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn v(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| (*s).to_owned()).collect()
    }

    const IDS: [&str; 1] = ["tree_job::gate::tests::red_is_recorded"];

    fn facts<'a>(
        head: &'a str,
        ids: &'a [String],
        reads: &'a [String],
        delta: &'a [String],
    ) -> Facts<'a> {
        Facts {
            last_red: true,
            gated_head: Some("aaa"),
            head: Some(head),
            failed_ids: ids,
            reads,
            delta,
        }
    }

    #[test]
    fn a_red_unchanged_branch_is_not_regated_when_master_moves() {
        let ids = v(&IDS);
        let reads = v(&["core/src/verify/"]);
        let delta = v(&["site/index.html", "core/src/tree_job/landing.rs"]);
        assert!(matches!(
            decide(&facts("aaa", &ids, &reads, &delta)),
            Decision::Skip(_)
        ));
    }

    #[test]
    fn a_red_branch_is_regated_when_master_touches_its_failure_files() {
        let ids = v(&IDS);
        let reads = v(&["core/src/verify/"]);
        let in_test_file = v(&["core/src/tree_job/gate.rs"]);
        let in_reads = v(&["core/src/verify/fingerprint.rs"]);
        assert_eq!(
            decide(&facts("aaa", &ids, &reads, &in_test_file)),
            Decision::Regate
        );
        assert_eq!(
            decide(&facts("aaa", &ids, &reads, &in_reads)),
            Decision::Regate
        );
    }

    #[test]
    fn an_empty_signature_regates_whatever_the_delta() {
        let none = v(&[]);
        let touching = v(&["core/MODULE_MAP.md"]);
        assert_eq!(
            decide(&facts("aaa", &none, &none, &touching)),
            Decision::Regate
        );
        assert_eq!(decide(&facts("aaa", &none, &none, &none)), Decision::Regate);
    }

    // `a_red_unchanged_branch_is_not_regated_when_master_moves` above is the known-signature skip.

    #[test]
    fn a_red_branch_with_a_new_commit_is_regated() {
        let ids = v(&IDS);
        let reads = v(&["core/src/verify/"]);
        let delta = v(&["site/index.html"]);
        assert_eq!(
            decide(&facts("bbb", &ids, &reads, &delta)),
            Decision::Regate
        );
    }
}
