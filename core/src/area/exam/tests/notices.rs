//! Where the owner's exam notices go.

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;

use super::*;
use crate::channels::registry::{self, ChannelConfig};
use crate::channels::{ChannelsRuntime, contract, testkit};

const HOME: &str = "-100";

/// A state whose primary is `telegram`, with threads, a home and an Other topic.
async fn ready() -> crate::state::AppState {
    let mut state = testkit::state().await;
    let mut configs = HashMap::new();
    configs.insert(
        "telegram",
        ChannelConfig {
            topics: BTreeMap::from([("outros".to_owned(), "-100:5".to_owned())]),
            ..Default::default()
        },
    );
    state.channels = Arc::new(ChannelsRuntime::with_configs(configs));
    state
        .channels
        .presence
        .set_secrets_present("telegram", Vec::new());
    let hello = contract::Hello {
        kind: "telegram".into(),
        version: contract::CONTRACT_VERSION.into(),
        capabilities: contract::Capabilities {
            threads: true,
            ..Default::default()
        },
    };
    registry::record_hello(&state, "telegram", &hello, Utc::now())
        .await
        .unwrap();
    sqlx::query("UPDATE channels_global SET primary_channel = 'telegram'")
        .execute(&state.pool)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO channel_identities (channel, sender_ref, conversation_ref, \
         conversation_kind, home, created_at) VALUES ('telegram', '42', ?, 'group', 1, 't')",
    )
    .bind(HOME)
    .execute(&state.pool)
    .await
    .unwrap();
    state
}

async fn conversations(state: &crate::state::AppState) -> Vec<String> {
    sqlx::query_scalar("SELECT conversation FROM channel_outbox ORDER BY id")
        .fetch_all(&state.pool)
        .await
        .unwrap()
}

#[tokio::test]
async fn a_notice_that_changes_no_decision_is_not_sent() {
    let state = ready().await;
    let notice = format!("principle 7: {NO_DECISION_CHANGE}, net 0 of 8 questions");
    send_notices(&state, &[notice]).await;
    assert!(conversations(&state).await.is_empty());
}

#[tokio::test]
async fn other_exam_notices_go_to_the_other_topic() {
    let state = ready().await;
    let notice = "principle 7: no discriminating tasks, left in trial".to_owned();
    send_notices(&state, &[notice]).await;
    assert_eq!(conversations(&state).await, vec!["-100:5".to_owned()]);
}

#[tokio::test]
async fn an_exam_notice_reaches_the_channel_as_one_line() {
    let state = ready().await;
    let notice = "Area a: infra failures differ\n  between the two conditions.".to_owned();
    send_notices(&state, &[notice]).await;
    // The payload is JSON, so a newline in the text would show as `\n`.
    let text: String = sqlx::query_scalar("SELECT payload FROM channel_outbox")
        .fetch_one(&state.pool)
        .await
        .unwrap();
    assert!(
        text.contains("Area a: infra failures differ between the two conditions."),
        "{text}"
    );
    assert!(!text.contains("\\n"), "{text}");
}
