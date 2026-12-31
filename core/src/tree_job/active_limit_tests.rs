use serde_json::json;

use super::*;
use crate::tree_job::model::{Branch, Manifest};

/// A tree of `root`, launched at a time ordered by `id`, with no branch yet.
pub(in crate::tree_job) fn tree(id: &str, root: &str) -> TreeJob {
    let manifest = Manifest::new(id, "feat/tree", "Ship it", root, &[]);
    let at = format!("2026-12-01T10:00:00+00:00#{id}");
    TreeJob {
        id: id.to_owned(),
        root_node_id: format!("{id}-root"),
        project_id: Some("project-1".to_owned()),
        feature_branch: Some("feat/tree".to_owned()),
        goal: "Ship it".to_owned(),
        state: "open".to_owned(),
        manifest,
        contract: None,
        created_at: at.clone(),
        updated_at: at,
    }
}

pub(in crate::tree_job) fn branch(job: &mut TreeJob, name: &str, state: &str) {
    let mut branch = Branch::new(name, &[], "code", None);
    branch.state = state.to_owned();
    job.manifest.branches.insert(name.to_owned(), branch);
}

fn running(id: &str) -> TreeJob {
    let mut job = tree(id, "C:/p1");
    branch(&mut job, "root", "building");
    job
}

fn waiting(id: &str) -> TreeJob {
    let mut job = tree(id, "C:/p1");
    job.manifest.extra.insert(
        "root_start".to_owned(),
        json!({ "wait": true, "error": "the branch is not admitted: max_active_trees: full" }),
    );
    job
}

#[test]
fn the_cap_comes_from_the_speed_config_and_defaults_to_five() {
    assert_eq!(cap_from_yaml("tree:\n  max_active_trees: 2\n"), 2);
    assert_eq!(cap_from_yaml("tree:\n  max_active_trees: 0\n"), 5);
    assert_eq!(cap_from_yaml("tree: {}\n"), 5);
}

#[test]
fn a_new_tree_is_refused_at_the_cap_and_told_why() {
    let others = [running("a"), running("b")];
    let new = tree("z", "C:/p1");

    assert_eq!(refusal_among(&new, &others, 3), None);
    let reason = refusal_among(&new, &others, 2).expect("at the cap");
    assert!(
        reason.contains("max_active_trees: 2 trees are active"),
        "{reason}"
    );
    assert!(reason.contains("limit is 2"), "{reason}");
}

#[test]
fn parked_blocked_waiting_after_finished_and_other_projects_hold_no_slot() {
    let mut parked = running("a");
    parked.state = "parked".to_owned();
    let mut blocked = running("b");
    branch(&mut blocked, "work", "parked");
    let mut after = running("c");
    after.manifest.extra.insert("after".to_owned(), json!({}));
    let mut finished = running("d");
    finished.state = "finished".to_owned();
    let mut elsewhere = tree("e", "C:/p2");
    branch(&mut elsewhere, "root", "building");

    let others = [
        parked,
        blocked,
        after,
        finished,
        elsewhere,
        tree("f", "C:/p1"),
    ];

    assert_eq!(refusal_among(&tree("z", "C:/p1"), &others, 1), None);
}

#[test]
fn a_parked_branch_beside_a_working_one_keeps_the_slot() {
    let mut job = running("a");
    branch(&mut job, "asked", "parked");
    branch(&mut job, "work", "building");

    assert!(is_active(&job));
}

#[test]
fn a_tree_already_started_is_never_refused_even_over_the_cap() {
    let others = [running("a"), running("b"), running("c")];
    let mut resumed = tree("z", "C:/p1");
    branch(&mut resumed, "root", "merged");
    branch(&mut resumed, "next", "queued");

    assert_eq!(refusal_among(&resumed, &others, 1), None);
}

#[test]
fn a_free_slot_goes_to_the_older_waiting_tree() {
    let others = [running("a"), waiting("b"), waiting("c")];

    assert_eq!(refusal_among(&others[1], &others, 2), None);
    assert!(refusal_among(&others[2], &others, 2).is_some());
}

#[test]
fn a_vip_tree_jumps_the_queue_but_still_counts() {
    let mut vip = tree("z", "C:/p1");
    vip.manifest
        .extra
        .insert("priority".to_owned(), json!(true));
    let others = [running("a"), waiting("b")];

    assert_eq!(refusal_among(&vip, &others, 2), None);
    assert!(refusal_among(&vip, &others, 1).is_some());
}

#[test]
fn the_first_start_is_stamped_once() {
    let mut job = tree("a", "C:/p1");
    mark_started(&mut job);
    let first = job.manifest.extra[ACTIVE_SINCE_KEY].clone();
    mark_started(&mut job);

    assert!(started(&job));
    assert_eq!(job.manifest.extra[ACTIVE_SINCE_KEY], first);
}
