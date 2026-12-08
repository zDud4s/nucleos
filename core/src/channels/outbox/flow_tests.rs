//! Cross-step outbox flows (lease -> ack -> lease) that pin section 6.1/6.2 rules no single-step
//! test covers: a non-retryable failure unblocks its conversation, and the wire shape of a leased
//! `edit` (field table of section 6.1).

use std::time::Duration as StdDuration;

use chrono::{DateTime, Utc};

use super::{AckOutcome, Acked, ActionState, Class, NewAction, ack, enqueue, lease};
use crate::channels::contract::{self, ConversationKey, OutAction, OutPart, OutboxPoll};
use crate::state::AppState;

fn at(secs: i64) -> DateTime<Utc> {
    DateTime::from_timestamp(1_800_000_000 + secs, 0).unwrap()
}

fn hi() -> Vec<OutPart> {
    vec![OutPart::Text {
        text: "hi".to_string(),
    }]
}

async fn push(state: &AppState, conversation: &str, action: NewAction, now: DateTime<Utc>) -> i64 {
    let mut conn = state.pool.acquire().await.unwrap();
    enqueue(
        &mut conn,
        &ConversationKey::new("fake", conversation),
        action,
        Class::Turn,
        None,
        now,
    )
    .await
    .unwrap()
}

fn send() -> NewAction {
    NewAction::Send {
        reply_to: None,
        parts: hi(),
        buttons: None,
        silent: false,
    }
}

async fn poll(state: &AppState, now: DateTime<Utc>) -> OutboxPoll {
    lease(state, "fake", StdDuration::ZERO, now).await.unwrap()
}

fn ids(poll: &OutboxPoll) -> Vec<i64> {
    poll.actions
        .iter()
        .map(|a| match &a.action {
            OutAction::Send { id, .. }
            | OutAction::Edit { id, .. }
            | OutAction::AnswerAction { id, .. } => *id,
        })
        .collect()
}

async fn settle(state: &AppState, id: i64, verdict: contract::Ack, now: DateTime<Utc>) -> Acked {
    ack(state, "fake", id, verdict, None, now)
        .await
        .unwrap()
        .expect("the row exists on this channel")
}

/// Section 6.2: a non-retryable failure without a fallback leaves the action `failed` and the
/// conversation unblocked, so its next ordered action is leased at once.
#[tokio::test]
async fn a_non_retryable_failure_unblocks_the_next_action_of_the_conversation() {
    let state = crate::channels::testkit::state().await;
    let first = push(&state, "c1", send(), at(0)).await;
    let second = push(&state, "c1", send(), at(0)).await;

    assert_eq!(ids(&poll(&state, at(0)).await), vec![first]);
    // While the first is out, the second waits behind it.
    assert!(poll(&state, at(1)).await.actions.is_empty());

    let got = settle(
        &state,
        first,
        contract::Ack::Failed {
            failed: contract::Failure {
                retryable: false,
                retry_after_ms: None,
                reason: "chat_blocked".to_string(),
            },
        },
        at(2),
    )
    .await;
    assert_eq!(
        got,
        Acked::Settled(AckOutcome {
            state: ActionState::Failed,
            ignored: false,
        })
    );
    assert_eq!(ids(&poll(&state, at(3)).await), vec![second]);
}

/// Section 6.1 field table: a leased `edit` carries `id >= 1`, the conversation `ref` without the
/// `<channel>:` prefix, every platform ref of its target, and no `reply_to` /
/// `reply_to_platform_ref` at all.
#[tokio::test]
async fn a_leased_edit_has_the_wire_shape_of_the_field_table() {
    let state = crate::channels::testkit::state().await;
    // The channel can edit, so the edit below is delivered as an edit and not degraded to a send.
    sqlx::query(
        "INSERT INTO channel_presence (channel, kind, contract, capabilities, hello_at) \
         VALUES ('fake', 'fake', '1', '{\"edit\":true,\"max_text\":4096}', 't')",
    )
    .execute(&state.pool)
    .await
    .unwrap();

    let target = push(&state, "c1", send(), at(0)).await;
    assert_eq!(ids(&poll(&state, at(0)).await), vec![target]);
    settle(
        &state,
        target,
        contract::Ack::Ok {
            ok: true,
            platform_refs: vec!["p1".to_string(), "p2".to_string()],
        },
        at(1),
    )
    .await;

    let edit = push(
        &state,
        "c1",
        NewAction::Edit {
            target,
            parts: hi(),
            buttons: None,
        },
        at(2),
    )
    .await;
    let got = poll(&state, at(2)).await;
    assert_eq!(ids(&got), vec![edit]);
    let wire = serde_json::to_value(&got.actions[0].action).unwrap();
    assert_eq!(wire["type"], "edit", "{wire}");
    assert!(wire["id"].as_i64().unwrap() >= 1, "{wire}");
    assert_eq!(wire["conversation"], "c1", "{wire}");
    assert_eq!(wire["target"], target, "{wire}");
    assert_eq!(wire["target_platform_refs"], serde_json::json!(["p1", "p2"]));
    assert!(wire.get("reply_to").is_none(), "{wire}");
    assert!(wire.get("reply_to_platform_ref").is_none(), "{wire}");
}
