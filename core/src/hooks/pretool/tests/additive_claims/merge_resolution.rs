//! Resolving a conflicted `nucleos.tests.yaml`: the checkout's line endings, the two-branch case
//! with new groups on both sides, and what the hook records in the feed.

use super::*;
use crate::execution::git_exec::run_git;
use crate::tests_map_merge::{Verdict, classify};
use serde_yaml::Value;
use std::ffi::OsStr;
use std::time::Duration;

const BASE: &str = include_str!("../../../../tests_map_merge/fixtures/case_1094/base.yaml");
const OURS: &str = include_str!("../../../../tests_map_merge/fixtures/case_1094/ours.yaml");
const THEIRS: &str = include_str!("../../../../tests_map_merge/fixtures/case_1094/theirs.yaml");

fn worktree_text(fixture: &Fixture) -> String {
    std::fs::read_to_string(fixture.file()).unwrap()
}

/// The conflicted merge of the two-branch case, with the files its new groups claim, and the
/// merged result a resolution has to hold.
async fn two_branches() -> (Fixture, String) {
    let fixture = conflicted_between(BASE, OURS, THEIRS).await;
    let Verdict::AdditionOnly {
        merged,
        from_ours,
        from_theirs,
        ..
    } = classify(BASE, OURS, THEIRS)
    else {
        panic!("both sides only add");
    };
    for claim in from_ours
        .iter()
        .chain(&from_theirs)
        .flat_map(|entry| &entry.claims)
    {
        touch(&fixture.root, claim);
    }
    (fixture, merged)
}

async fn feed(fixture: &Fixture, kind: &str) -> Vec<String> {
    sqlx::query_scalar("SELECT summary FROM feed WHERE kind = ? AND run_id = ? ORDER BY id")
        .bind(kind)
        .bind(fixture.run_id)
        .fetch_all(&fixture.state.pool)
        .await
        .unwrap()
}

async fn commit_of(fixture: &Fixture, args: &[&str]) -> String {
    let args: Vec<&OsStr> = args.iter().map(OsStr::new).collect();
    let answer = run_git(&fixture.root, &args, Duration::from_secs(30))
        .await
        .unwrap();
    answer.stdout.trim().to_owned()
}

fn refused_without_a_ticket(decision: &Decision) {
    assert_unapproved(decision);
    assert!(
        decision
            .reason
            .contains("no approved ticket bound to this tree"),
        "{:?}",
        decision.reason
    );
}

#[tokio::test]
async fn a_crlf_checkout_still_takes_an_lf_edit_of_the_conflict() {
    let fixture = conflicted().await;
    let conflict = worktree_text(&fixture).replace("\r\n", "\n");
    std::fs::write(fixture.file(), conflict.replace('\n', "\r\n")).unwrap();
    let start = conflict.find("<<<<<<< ").unwrap();
    let marker = start + conflict[start..].find("\n>>>>>>> ").unwrap() + 1;
    let end = marker + conflict[marker..].find('\n').unwrap() + 1;

    allowed(
        &fixture
            .edit(
                &conflict[start..end],
                "      reads: [core/, VERSION, ours.rs, theirs.rs]\n",
            )
            .await,
    );
}

#[tokio::test]
async fn an_edit_keeping_the_new_groups_of_both_branches_is_allowed() {
    let (fixture, merged) = two_branches().await;

    allowed(&fixture.edit(&worktree_text(&fixture), &merged).await);
}

#[tokio::test]
async fn an_edit_dropping_a_group_of_either_branch_is_refused() {
    let (fixture, merged) = two_branches().await;
    let conflict = worktree_text(&fixture);

    for group in ["push_gates", "devtime-bench"] {
        let mut doc: Value = serde_yaml::from_str(&merged).unwrap();
        let groups = doc["tests"]["groups"].as_mapping_mut().unwrap();
        assert!(groups.remove(group).is_some(), "{group} is in the union");
        let without = serde_yaml::to_string(&doc).unwrap();

        refused_without_a_ticket(&fixture.edit(&conflict, &without).await);
    }
}

#[tokio::test]
async fn a_change_with_no_merge_open_is_refused() {
    let fixture = Fixture::new(&["src/**", "nucleos.tests.yaml"]).await;

    refused_without_a_ticket(&fixture.edit("gates.sh docs", "gates.sh nothing").await);
}

#[tokio::test]
async fn the_feed_records_who_resolved_the_merge_and_what_each_side_added() {
    let fixture = conflicted().await;
    let ours = commit_of(&fixture, &["rev-parse", "HEAD"]).await;
    let theirs = commit_of(&fixture, &["rev-parse", "MERGE_HEAD"]).await;
    let base = commit_of(&fixture, &["merge-base", "HEAD", "MERGE_HEAD"]).await;

    allowed(&fixture.write(&side("ours.rs, theirs.rs")).await);

    let lines = feed(&fixture, "action_authorized").await;
    assert_eq!(lines.len(), 1, "{lines:?}");
    for part in [
        "origin hook".to_owned(),
        "nucleos.tests.yaml".to_owned(),
        format!("base {base}"),
        format!("ours {ours}"),
        format!("theirs {theirs}"),
        "+core.reads+theirs.rs (from_theirs)".to_owned(),
        "+core.reads+ours.rs (from_ours)".to_owned(),
    ] {
        assert!(lines[0].contains(&part), "no `{part}` in {}", lines[0]);
    }
    assert!(!lines[0].contains("tree none"), "{}", lines[0]);
}

#[tokio::test]
async fn a_merge_that_needs_the_owner_records_why() {
    let command = |to: &str| LISTS.replace("gates.sh core", to);
    let fixture = conflicted_between(LISTS, &command("ours.sh"), &command("theirs.sh")).await;

    refused_without_a_ticket(&fixture.write(&command("ours.sh")).await);
    // A retry of the same edit must not notify the owner twice.
    refused_without_a_ticket(&fixture.write(&command("ours.sh")).await);

    let lines = feed(&fixture, "tree_needs_owner").await;
    assert_eq!(lines.len(), 1, "{lines:?}");
    for part in ["origin hook", "changed", "core.command"] {
        assert!(lines[0].contains(part), "no `{part}` in {}", lines[0]);
    }
}
