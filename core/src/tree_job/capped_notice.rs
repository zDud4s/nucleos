//! Tells the owner, once per pending start, that a branch has stayed refused on the live-branch cap
//! for over an hour: the cap may be held by something dead, and only the owner can look. Marked on
//! the record under the job's lock, so a later sweep says nothing.

use serde_json::{Value, json};

use super::http::job_lock;
use super::store;
use crate::state::AppState;

/// How long a start must have waited, refused on the cap, before the owner is told.
const CAPPED_AFTER_HOURS: i64 = 1;
/// The record key saying the owner was already told of this incident.
const CAPPED_MARKER: &str = "capped_noted";
/// What the refusal of the per-tree live-branch cap says (see `slots::branch_admission`).
const CAP_TEXT: &str = "max_live_branches";

/// PURE: whether `record` was refused on the live-branch cap, has waited past
/// [`CAPPED_AFTER_HOURS`] as of `now`, and nobody was told. A record with no readable `queued_at`
/// has no age and is left as it is.
fn is_unnoted_capped(record: &Value, now: chrono::DateTime<chrono::Utc>) -> bool {
    record[CAPPED_MARKER] != json!(true)
        && record["reason"]
            .as_str()
            .is_some_and(|reason| reason.contains(CAP_TEXT))
        && record["queued_at"]
            .as_str()
            .and_then(|at| chrono::DateTime::parse_from_rfc3339(at).ok())
            .is_some_and(|at| at < now - chrono::Duration::hours(CAPPED_AFTER_HOURS))
}

/// Marks every such record of the job and returns the names of the ones just marked.
fn mark_capped(
    manifest: &mut super::model::Manifest,
    now: chrono::DateTime<chrono::Utc>,
) -> Vec<String> {
    let Some(pending) = manifest
        .extra
        .get_mut("pending_starts")
        .and_then(Value::as_object_mut)
    else {
        return Vec::new();
    };
    let mut marked = Vec::new();
    for (name, record) in pending.iter_mut() {
        if is_unnoted_capped(record, now)
            && let Some(fields) = record.as_object_mut()
        {
            fields.insert(CAPPED_MARKER.to_owned(), json!(true));
            marked.push(name.clone());
        }
    }
    marked
}

/// Notifies the owner once for each pending start of `job_id` held on the live-branch cap for more
/// than an hour. The marker is saved before the message goes out, so a failed send is a missed
/// notice, never a repeated one. Nothing is dropped or changed besides the marker.
pub(super) async fn note_capped(state: &AppState, job_id: &str) -> Result<(), String> {
    let lock = job_lock(job_id);
    let _guard = lock.lock().await;
    let Some(mut job) = store::load(&state.pool, job_id)
        .await
        .map_err(|e| e.to_string())?
    else {
        return Ok(());
    };
    if job.state == super::model::JOB_TERMINAL_STATE {
        return Ok(());
    }
    let marked = mark_capped(&mut job.manifest, chrono::Utc::now());
    if marked.is_empty() {
        return Ok(());
    }
    // `updated_at` stays: waiting is not progress.
    store::update(&state.pool, &job)
        .await
        .map_err(|e| e.to_string())?;
    // One message per tree, however many starts were just marked.
    let tree_name = store::short_name(&state.pool, &job).await;
    let text = capped_notice_text(&tree_name, &job.id, &marked);
    if let Err(error) = crate::storage::retry_write(|| notify_owner(state, text.clone())).await {
        tracing::warn!(job = %job.id, %error, "could not tell the owner of a capped start");
    }
    Ok(())
}

/// PURE: the one notice for a tree whose `branches` are refused on the cap: the first three names,
/// then a count of the rest.
fn capped_notice_text(tree_name: &str, tree_id: &str, branches: &[String]) -> String {
    const SHOWN: usize = 3;
    let mut names = branches
        .iter()
        .take(SHOWN)
        .map(String::as_str)
        .collect::<Vec<_>>()
        .join(", ");
    if branches.len() > SHOWN {
        names.push_str(&format!(" and {} more", branches.len() - SHOWN));
    }
    let noun = if branches.len() == 1 {
        "branch"
    } else {
        "branches"
    };
    let verb = if branches.len() == 1 { "has" } else { "have" };
    format!(
        "{tree_name} (tree {tree_id}): {noun} {names} {verb} been refused on the live-branch cap \
         for over an hour; a branch that holds a slot may be dead"
    )
}

/// Enqueues `text` to the primary channel's home conversation; with no destination the owner sees
/// it in the app only. `channels::owner_notice::notify_owner` does the same, but it compiles in the
/// app crate, above this one (the postgate watchdog keeps the same copy for the same reason).
async fn notify_owner(state: &AppState, text: String) -> sqlx::Result<bool> {
    use crate::channels::{access, contract, outbox};

    let Some(primary) = access::primary(&state.pool).await? else {
        return Ok(false);
    };
    let Some(home) = access::home_conversation(&state.pool, primary).await? else {
        return Ok(false);
    };
    let mut tx = crate::storage::begin_write(&state.pool).await?;
    outbox::enqueue(
        &mut tx,
        &contract::ConversationKey::new(primary, home),
        outbox::NewAction::Send {
            reply_to: None,
            parts: vec![contract::OutPart::Text { text }],
            buttons: None,
            silent: false,
        },
        outbox::Class::Notification,
        None,
        chrono::Utc::now(),
    )
    .await?;
    tx.commit().await?;
    outbox::wake(state, primary);
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ago(hours: i64) -> String {
        (chrono::Utc::now() - chrono::Duration::hours(hours)).to_rfc3339()
    }

    fn record(reason: &str, queued_at: &str) -> Value {
        json!({"reason": reason, "queued_at": queued_at})
    }

    const CAPPED: &str = "capacity: max_live_branches: 3 branches are live, the limit is 3";

    #[test]
    fn only_a_start_capped_for_over_an_hour_is_noted() {
        let now = chrono::Utc::now();
        assert!(is_unnoted_capped(&record(CAPPED, &ago(2)), now));
        assert!(!is_unnoted_capped(&record(CAPPED, &ago(0)), now));
        assert!(!is_unnoted_capped(&record("capacity: disk", &ago(5)), now));
        assert!(!is_unnoted_capped(&json!({"reason": CAPPED}), now));
    }

    #[test]
    fn a_noted_start_is_not_noted_again() {
        let now = chrono::Utc::now();
        let mut manifest = super::super::model::Manifest::new("t", "feat/t", "g", "/p", &[]);
        manifest.extra.insert(
            "pending_starts".to_owned(),
            json!({"a": record(CAPPED, &ago(3)), "b": record(CAPPED, &ago(0))}),
        );
        assert_eq!(mark_capped(&mut manifest, now), vec!["a".to_owned()]);
        assert!(mark_capped(&mut manifest, now).is_empty());
    }

    #[test]
    fn capped_notice_names_the_tree_by_its_first_goal_line_only() {
        let paragraph = "Later paragraph body that must never reach the owner. ".repeat(10);
        let big_goal = format!(
            "Fix the telegram spam\n\n{paragraph}\n\n{paragraph}\n\n{paragraph}\n\n{paragraph}"
        );
        assert!(big_goal.chars().count() >= 2000);
        let name = store::short_name_of(None, &big_goal);
        let text = capped_notice_text(&name, "tree-1", &["feat/a".to_owned()]);
        assert!(text.contains("Fix the telegram spam"));
        assert!(!text.contains("Later paragraph"));
        assert!(text.chars().count() < 300);
    }

    #[test]
    fn capped_notice_lists_three_branches_then_counts_the_rest() {
        let branches: Vec<String> = ["alpha", "bravo", "charlie", "delta", "echo"]
            .iter()
            .map(|name| (*name).to_owned())
            .collect();
        let text = capped_notice_text("Topics", "tree-1", &branches);
        assert!(text.contains("alpha"));
        assert!(text.contains("bravo"));
        assert!(text.contains("charlie"));
        assert!(text.contains("2 more"));
        assert!(!text.contains("delta"));
    }

    #[test]
    fn capped_notice_for_one_branch_names_it_and_the_tree() {
        let text = capped_notice_text("Topics", "tree-42", &["feat/only".to_owned()]);
        assert!(text.contains("feat/only"));
        assert!(text.contains("tree-42"));
    }
}
