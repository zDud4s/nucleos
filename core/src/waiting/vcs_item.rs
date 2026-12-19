//! The waiting item of a git queue request: a landing awaiting the owner, an exhausted daemon merge
//! into a tree, or any other escalated or blocked request.
//!
//! Split from `item_build.rs` (the shared helpers stay there). Nothing here writes; `choose` answers.

use serde_json::Value;

use super::build::{
    FACT_MAX, LINE_MAX, Projects, blank, choice, cut, facts, link, rfc3339, run_ref,
};
use super::item::{Category, Evidence, ItemType, ListRow, Queue, Tone, WaitingItem};
use crate::execution::vcs::{self, RequestSummary};

pub(super) const STATUS_AWAITING_OWNER: &str = "awaiting_owner";

/// Choice id of "Try again" on an exhausted daemon merge: `choose` re-queues it (`retry_merge_now`).
pub const VCS_RETRY_CHOICE: &str = "retry";
/// Choice id of "Drop branch" on an exhausted daemon merge: `choose` abandons the tree it was for.
pub const VCS_DROP_CHOICE: &str = "drop";

/// A daemon merge of master into a tree branch: the one escalation the owner can retry or drop.
/// It only reaches Waiting once its automatic retries are spent (`WANTS_A_PERSON_SQL`).
pub fn is_daemon_tree_merge(request: &RequestSummary) -> bool {
    let tree = |side: &Option<String>| side.as_deref().is_some_and(|s| s.starts_with("tree/"));
    request.origin == "daemon"
        && request.op == "merge"
        && request.status == "escalated"
        && tree(&request.target)
        && !tree(&request.source)
}

/// The conflict of an escalated merge, one disclosure: both sides, then the files git named.
fn conflict_evidence(request: &RequestSummary) -> Evidence {
    let row = |text: &str, note: &str| ListRow {
        mark: None,
        text: cut(text, FACT_MAX),
        note: Some(note.to_owned()),
        below: None,
        add: None,
        del: None,
    };
    let mut rows = vec![
        row(request.source.as_deref().unwrap_or_default(), "Source"),
        row(request.target.as_deref().unwrap_or_default(), "Target"),
    ];
    rows.extend(
        vcs::conflict_files_of(request.output_tail.as_deref().unwrap_or_default())
            .iter()
            .map(|file| row(file, "Conflict")),
    );
    Evidence::List {
        summary: Some("Show conflict".to_owned()),
        rows,
    }
}

/// A queue request that wants a person. `awaiting_owner` (it changes the test map) is a `merge`
/// with `[Merge, Put away]`; an exhausted daemon merge into a tree is `other` with `[Try again,
/// Drop branch]` and its conflict behind a disclosure; any other escalated or blocked request is
/// `other` with one choice, `dismiss` ("Put away"). The card carries labels, values and actions only.
pub fn vcs_item(request: &RequestSummary, projects: &Projects) -> WaitingItem {
    let awaiting = request.status == STATUS_AWAITING_OWNER;
    let mut item = if awaiting {
        blank(
            format!("vcs:{}", request.id),
            ItemType::Merge,
            "Merge",
            Category::Approvals,
            Queue::Git,
        )
    } else {
        blank(
            format!("vcs:{}", request.id),
            ItemType::Other,
            "Git",
            Category::Other,
            Queue::Git,
        )
    };
    let source = request.source.clone().unwrap_or_default();
    let target = request.target.clone().unwrap_or_default();
    let tree_merge = is_daemon_tree_merge(request);
    if awaiting {
        item.title = cut(&format!("Land {source} into {target}"), LINE_MAX);
        item.question = "Let it land?".to_owned();
        item.cause = "It changes the test map.".to_owned();
        item.choices = vec![
            choice(
                "approve",
                "Merge",
                "Merged",
                "The branch lands.",
                Tone::Affirm,
            ),
            choice(
                "reject",
                "Put away",
                "Put away",
                "The landing is refused and the branch stays where it is.",
                Tone::Neutral,
            ),
        ];
    } else if tree_merge {
        item.title = cut(&format!("Merge conflict: {source} into {target}"), LINE_MAX);
        item.question = item.title.clone();
        item.cause = cut(
            request.failure_reason.as_deref().unwrap_or_default(),
            FACT_MAX,
        );
        item.choices = vec![
            choice(
                VCS_RETRY_CHOICE,
                "Try again",
                "Retrying",
                "The merge is queued again against the current master.",
                Tone::Affirm,
            ),
            choice(
                VCS_DROP_CHOICE,
                "Drop branch",
                "Dropped",
                "The tree is abandoned and nothing of it lands.",
                Tone::Neutral,
            ),
        ];
    } else {
        item.title = cut(
            &format!("Git {} needs you ({})", request.op, request.status),
            LINE_MAX,
        );
        item.question = item.title.clone();
        item.cause = cut(
            request.failure_reason.as_deref().unwrap_or_default(),
            FACT_MAX,
        );
        if matches!(request.status.as_str(), "escalated" | "blocked") {
            item.choices = vec![choice(
                "dismiss",
                "Put away",
                "Put away",
                "The request is put away; nothing is retried.",
                Tone::Neutral,
            )];
        }
    }
    item.summary = item.title.clone();
    item.evidence = facts(vec![
        ("Operation", cut(&request.op, 40)),
        ("Status", cut(&request.status, 40)),
        ("Source", cut(&source, FACT_MAX)),
        ("Target", cut(&target, FACT_MAX)),
        ("Requested by", cut(&request.origin, 80)),
        (
            "Output",
            cut(request.output_tail.as_deref().unwrap_or_default(), FACT_MAX),
        ),
    ]);
    if tree_merge {
        item.evidence.push(conflict_evidence(request));
    }
    item.source = "Git queue".to_owned();
    item.created_at = rfc3339(&request.created_at);
    item.run = run_ref(request.resolution_run_id);
    item.links.push(link(
        "Open the git queue",
        "/git",
        &[("request", Value::from(request.id))],
    ));
    projects.place(&mut item, Some(request.project_id.as_str()));
    item
}
