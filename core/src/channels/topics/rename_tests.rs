//! Renaming in place: a hello renames what an older release named otherwise, once, and a failure
//! keeps the old name and is told once per cause.

use std::collections::HashMap;
use std::sync::Arc;

use chrono::Utc;

use super::rename;
use crate::channels::registry::{self, ChannelConfig};
use crate::channels::routing;
use crate::channels::{ChannelsRuntime, contract, outbox, testkit};
use crate::state::AppState;

/// A primary `telegram` whose five topics exist (threads 10..14), the `trabalho` one still under
/// its first-release name.
async fn with_an_old_name() -> AppState {
    let mut state = testkit::state().await;
    let runtime =
        ChannelsRuntime::with_configs(HashMap::from([("telegram", ChannelConfig::default())]));
    runtime.presence.set_secrets_present("telegram", Vec::new());
    state.channels = Arc::new(runtime);
    sqlx::query("UPDATE channels_global SET primary_channel = 'telegram'")
        .execute(&state.pool)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO channel_identities (channel, sender_ref, conversation_ref, \
         conversation_kind, home, created_at) VALUES ('telegram', '42', '-100', 'group', 1, 't')",
    )
    .execute(&state.pool)
    .await
    .unwrap();
    let mut conn = state.pool.acquire().await.unwrap();
    routing::seed(&mut conn, "telegram").await.unwrap();
    drop(conn);

    hello(&state).await;
    let asked: Vec<i64> = sqlx::query_scalar(
        "SELECT id FROM channel_outbox WHERE verb = 'create_topic' AND state = 'pending' \
         ORDER BY id",
    )
    .fetch_all(&state.pool)
    .await
    .unwrap();
    for (index, id) in asked.into_iter().enumerate() {
        let thread = (10 + index).to_string();
        ack(&state, id, ok(&thread)).await;
    }
    sqlx::query("UPDATE channel_topics SET name = 'Trabalho' WHERE category = 'trabalho'")
        .execute(&state.pool)
        .await
        .unwrap();
    state
}

async fn hello(state: &AppState) {
    registry::record_hello(
        state,
        "telegram",
        &contract::Hello {
            kind: "telegram".into(),
            version: contract::CONTRACT_VERSION.into(),
            capabilities: contract::Capabilities {
                threads: true,
                topics: true,
                ..Default::default()
            },
        },
        Utc::now(),
    )
    .await
    .unwrap();
}

async fn ack(state: &AppState, id: i64, ack: contract::Ack) {
    outbox::ack(state, "telegram", id, ack, None, Utc::now())
        .await
        .unwrap();
}

fn ok(reference: &str) -> contract::Ack {
    contract::Ack::Ok {
        ok: true,
        platform_refs: vec![reference.to_owned()],
    }
}

fn permanent(reason: &str) -> contract::Ack {
    contract::Ack::Failed {
        failed: contract::Failure {
            retryable: false,
            retry_after_ms: None,
            reason: reason.to_owned(),
        },
    }
}

/// `(id, conversation, payload)` of every `rename_topic` ever queued.
async fn renames(state: &AppState) -> Vec<(i64, String, String)> {
    sqlx::query_as(
        "SELECT id, conversation, payload FROM channel_outbox \
         WHERE verb_ext = 'rename_topic' ORDER BY id",
    )
    .fetch_all(&state.pool)
    .await
    .unwrap()
}

async fn stored(state: &AppState) -> (String, String, Option<String>) {
    sqlx::query_as(
        "SELECT name, conversation_ref, rename_failure FROM channel_topics \
         WHERE channel = 'telegram' AND category = 'trabalho'",
    )
    .fetch_one(&state.pool)
    .await
    .unwrap()
}

#[tokio::test]
async fn a_hello_renames_an_old_name_in_place_and_a_second_run_sends_nothing() {
    let state = with_an_old_name().await;
    hello(&state).await;
    let asked = renames(&state).await;
    assert_eq!(asked.len(), 1, "{asked:?}");
    let (id, conversation, payload) = asked[0].clone();
    assert_eq!(conversation, "-100");
    let payload: serde_json::Value = serde_json::from_str(&payload).unwrap();
    assert_eq!(payload["thread_id"], "10");
    assert_eq!(payload["name"], "Work");
    assert_eq!(payload["category"], "trabalho");

    // Still queued: a second hello does not ask twice.
    hello(&state).await;
    assert_eq!(renames(&state).await.len(), 1);

    // What the adapter answers for a rename (and for "not modified"): ok, no refs.
    ack(
        &state,
        id,
        contract::Ack::Ok {
            ok: true,
            platform_refs: Vec::new(),
        },
    )
    .await;
    let (name, conversation_ref, failure) = stored(&state).await;
    assert_eq!(name, "Work");
    assert_eq!(conversation_ref, "-100:10", "the thread is kept");
    assert_eq!(failure, None);

    hello(&state).await;
    assert_eq!(renames(&state).await.len(), 1, "an equal name asks nothing");
    let created: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM channel_outbox WHERE verb = 'create_topic' AND state = 'pending'",
    )
    .fetch_one(&state.pool)
    .await
    .unwrap();
    assert_eq!(created, 0, "a rename never creates a topic");
}

#[tokio::test]
async fn a_failed_rename_keeps_the_name_retries_next_start_and_warns_once_per_cause() {
    let state = with_an_old_name().await;
    hello(&state).await;
    let (first, _, payload) = renames(&state).await[0].clone();
    ack(&state, first, permanent("no_rights")).await;
    let (name, _, failure) = stored(&state).await;
    assert_eq!(name, "Trabalho");
    let failure = failure.expect("the cause is remembered");

    // The next start asks again; the same cause is not told twice, a new one is.
    hello(&state).await;
    let again = renames(&state).await;
    assert_eq!(again.len(), 2);
    ack(&state, again[1].0, permanent("no_rights")).await;
    assert_eq!(stored(&state).await.0, "Trabalho");

    let mut conn = state.pool.acquire().await.unwrap();
    assert!(
        !rename::rename_failed(&mut conn, "telegram", &payload, &failure)
            .await
            .unwrap()
    );
    assert!(
        rename::rename_failed(&mut conn, "telegram", &payload, "other_cause")
            .await
            .unwrap()
    );
    assert!(
        !rename::rename_failed(&mut conn, "telegram", &payload, "other_cause")
            .await
            .unwrap()
    );
}

#[tokio::test]
async fn without_topics_nothing_is_renamed() {
    let state = with_an_old_name().await;
    registry::record_hello(
        &state,
        "telegram",
        &contract::Hello {
            kind: "telegram".into(),
            version: contract::CONTRACT_VERSION.into(),
            capabilities: contract::Capabilities {
                threads: true,
                ..Default::default()
            },
        },
        Utc::now(),
    )
    .await
    .unwrap();
    assert_eq!(
        rename::rename_stale_names(&state, "telegram", Utc::now())
            .await
            .unwrap(),
        0
    );
    assert!(renames(&state).await.is_empty());
}
