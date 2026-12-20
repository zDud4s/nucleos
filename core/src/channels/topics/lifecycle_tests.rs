//! The 'Criação' cases: what a hello asks for, what the acks settle, and what a lost topic does.

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;

use chrono::{DateTime, Duration, Utc};

use super::lifecycle;
use crate::channels::registry::{self, ChannelConfig};
use crate::channels::routing::{self, Wanted};
use crate::channels::{ChannelsRuntime, contract, outbox, testkit};
use crate::state::AppState;

const HOME: &str = "-100";

fn runtime(config: ChannelConfig) -> Arc<ChannelsRuntime> {
    let runtime = ChannelsRuntime::with_configs(HashMap::from([("telegram", config)]));
    runtime.presence.set_secrets_present("telegram", Vec::new());
    Arc::new(runtime)
}

/// A primary `telegram` with a group home and a seeded routing row; no hello yet.
async fn primed(config: ChannelConfig) -> AppState {
    let mut state = testkit::state().await;
    state.channels = runtime(config);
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
    let mut conn = state.pool.acquire().await.unwrap();
    routing::seed(&mut conn, "telegram").await.unwrap();
    drop(conn);
    state
}

async fn hello(state: &AppState, topics: bool) {
    let capabilities = contract::Capabilities {
        threads: true,
        topics,
        ..Default::default()
    };
    registry::record_hello(
        state,
        "telegram",
        &contract::Hello {
            kind: "telegram".into(),
            version: contract::CONTRACT_VERSION.into(),
            capabilities,
        },
        Utc::now(),
    )
    .await
    .unwrap();
}

async fn pass(state: &AppState, now: DateTime<Utc>) {
    let wanted = Wanted {
        feed: true,
        ..Wanted::default()
    };
    routing::route_once(state, now, wanted).await.unwrap();
}

/// `(id, category)` of every `create_topic` still waiting.
async fn creations(state: &AppState) -> Vec<(i64, String)> {
    sqlx::query_as(
        "SELECT id, json_extract(payload, '$.category') FROM channel_outbox \
         WHERE verb = 'create_topic' AND state = 'pending' ORDER BY id",
    )
    .fetch_all(&state.pool)
    .await
    .unwrap()
}

/// `(id, conversation, payload)` of every send.
async fn sends(state: &AppState) -> Vec<(i64, String, String)> {
    sqlx::query_as(
        "SELECT id, conversation, payload FROM channel_outbox WHERE action = 'send' ORDER BY id",
    )
    .fetch_all(&state.pool)
    .await
    .unwrap()
}

async fn topic(state: &AppState, category: &str) -> (String, Option<String>) {
    sqlx::query_as(
        "SELECT state, reason FROM channel_topics WHERE channel = 'telegram' AND category = ?",
    )
    .bind(category)
    .fetch_one(&state.pool)
    .await
    .unwrap()
}

async fn notices(state: &AppState) -> i64 {
    sqlx::query_scalar("SELECT COUNT(*) FROM feed WHERE kind = 'channel_topics_unavailable'")
        .fetch_one(&state.pool)
        .await
        .unwrap()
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

/// Acks every waiting creation: thread `10`, `11`, ... in the order asked.
async fn accept_all(state: &AppState) {
    for (index, (id, _)) in creations(state).await.into_iter().enumerate() {
        ack(state, id, ok(&(10 + index).to_string())).await;
    }
}

#[tokio::test]
async fn a_hello_with_topics_asks_for_the_five_once() {
    let state = primed(ChannelConfig::default()).await;
    hello(&state, true).await;
    let asked: Vec<String> = creations(&state)
        .await
        .into_iter()
        .map(|(_, category)| category)
        .collect();
    assert_eq!(
        asked,
        ["trabalho", "verificacao", "limpeza", "falhas", "outros"]
    );

    hello(&state, true).await;
    pass(&state, Utc::now()).await;
    // A restart: the same database, an empty hub.
    let mut restarted = state.clone();
    restarted.channels = runtime(ChannelConfig::default());
    hello(&restarted, true).await;
    assert_eq!(creations(&restarted).await.len(), 5);
}

#[tokio::test]
async fn a_channel_without_topics_is_never_asked() {
    let state = primed(ChannelConfig::default()).await;
    hello(&state, false).await;
    pass(&state, Utc::now()).await;
    assert!(creations(&state).await.is_empty());
}

#[tokio::test]
async fn a_configured_topic_counts_as_existing() {
    let config = ChannelConfig {
        topics: BTreeMap::from([("falhas".to_owned(), "-100:3".to_owned())]),
        ..Default::default()
    };
    let state = primed(config).await;
    hello(&state, true).await;
    let asked = creations(&state).await;
    assert_eq!(asked.len(), 4);
    assert!(asked.iter().all(|(_, category)| category != "falhas"));
}

#[tokio::test]
async fn an_ok_ack_stores_the_ref_of_the_topic() {
    let state = primed(ChannelConfig::default()).await;
    hello(&state, true).await;
    accept_all(&state).await;
    let stored: (String, String) = sqlx::query_as(
        "SELECT state, conversation_ref FROM channel_topics WHERE category = 'trabalho'",
    )
    .fetch_one(&state.pool)
    .await
    .unwrap();
    assert_eq!(stored, ("active".to_owned(), "-100:10".to_owned()));
}

#[tokio::test]
async fn an_unanswered_creation_is_given_up_after_ten_minutes() {
    let state = primed(ChannelConfig::default()).await;
    hello(&state, true).await;
    lifecycle::ensure(
        &state,
        "telegram",
        Utc::now() + Duration::minutes(11),
        false,
    )
    .await
    .unwrap();
    assert_eq!(topic(&state, "limpeza").await.0, "unavailable");
    assert!(creations(&state).await.is_empty());
}

#[tokio::test]
async fn not_forum_is_told_once_and_retried_only_on_a_new_connection() {
    let state = primed(ChannelConfig::default()).await;
    hello(&state, true).await;
    let (first, _) = creations(&state).await[0].clone();
    ack(&state, first, permanent("not_forum")).await;

    assert_eq!(
        topic(&state, "outros").await,
        ("unavailable".to_owned(), Some("not_forum".to_owned()))
    );
    assert!(creations(&state).await.is_empty());
    pass(&state, Utc::now()).await;
    assert!(creations(&state).await.is_empty());
    assert_eq!(notices(&state).await, 1);

    hello(&state, true).await;
    let again = creations(&state).await;
    assert_eq!(again.len(), 5);
    ack(&state, again[0].0, permanent("not_forum")).await;
    assert_eq!(notices(&state).await, 1);
}

#[tokio::test]
async fn a_deleted_topic_reroutes_once_and_is_recreated_once() {
    let state = primed(ChannelConfig::default()).await;
    hello(&state, true).await;
    accept_all(&state).await;
    // A Limpeza line: its topic is thread 12, Outros is thread 14.
    nucleos_base::feed::append(
        &state.pool,
        None,
        "worktree_gate_scoped",
        "a line",
        None,
        None,
    )
    .await
    .unwrap();
    pass(&state, Utc::now()).await;
    let first = sends(&state).await;
    assert_eq!(first.len(), 1, "{first:?}");
    let (id, lost_ref, payload) = first[0].clone();
    assert_eq!(lost_ref, "-100:12");

    ack(&state, id, permanent("thread_not_found")).await;
    assert_eq!(
        topic(&state, "limpeza").await,
        ("stale".to_owned(), Some("deleted".to_owned()))
    );
    let after = sends(&state).await;
    assert_eq!(after.len(), 2, "{after:?}");
    let (replacement, target, copy) = after[1].clone();
    assert_eq!(target, "-100:14");
    let text = |payload: &str| {
        let value: serde_json::Value = serde_json::from_str(payload).unwrap();
        value["parts"].clone()
    };
    assert_eq!(text(&copy), text(&payload));

    ack(&state, replacement, permanent("thread_not_found")).await;
    assert_eq!(sends(&state).await.len(), 2);

    pass(&state, Utc::now()).await;
    pass(&state, Utc::now()).await;
    // Only the topic of the line comes back; the lost Outros does not.
    let asked = creations(&state).await;
    assert_eq!(asked.len(), 1, "{asked:?}");
    assert_eq!(asked[0].1, "limpeza");
    assert_eq!(
        topic(&state, "outros").await,
        ("unavailable".to_owned(), Some("deleted".to_owned()))
    );
    assert_eq!(notices(&state).await, 1);
}

#[tokio::test]
async fn a_deleted_outros_topic_reroutes_home_and_is_not_recreated() {
    let state = primed(ChannelConfig::default()).await;
    hello(&state, true).await;
    accept_all(&state).await;
    nucleos_base::feed::append(&state.pool, None, "backup_taken", "a line", None, None)
        .await
        .unwrap();
    pass(&state, Utc::now()).await;
    let (id, lost_ref, _) = sends(&state).await[0].clone();
    assert_eq!(lost_ref, "-100:14");

    ack(&state, id, permanent("thread_not_found")).await;
    let after = sends(&state).await;
    assert_eq!(after.len(), 2, "{after:?}");
    assert_eq!(after[1].1, HOME);

    pass(&state, Utc::now()).await;
    pass(&state, Utc::now()).await;
    assert!(creations(&state).await.is_empty());
    assert_eq!(
        topic(&state, "outros").await,
        ("unavailable".to_owned(), Some("deleted".to_owned()))
    );
    assert_eq!(notices(&state).await, 1);
}

/// One Limpeza line while its topic is still `creating`, with or without Outros acked; the
/// conversations it was sent to.
async fn sent_before_the_ack(outros_active: bool) -> Vec<String> {
    let state = primed(ChannelConfig::default()).await;
    hello(&state, true).await;
    if outros_active {
        let asked = creations(&state).await;
        let (outros, _) = asked.iter().find(|(_, c)| c == "outros").unwrap();
        ack(&state, *outros, ok("14")).await;
    }
    nucleos_base::feed::append(
        &state.pool,
        None,
        "worktree_gate_scoped",
        "a line",
        None,
        None,
    )
    .await
    .unwrap();
    pass(&state, Utc::now()).await;
    assert_eq!(topic(&state, "limpeza").await.0, "creating");
    sends(&state)
        .await
        .into_iter()
        .map(|(_, conversation, _)| conversation)
        .collect()
}

#[tokio::test]
async fn before_the_ack_a_line_goes_to_an_active_outros() {
    assert_eq!(sent_before_the_ack(true).await, ["-100:14"]);
}

#[tokio::test]
async fn before_any_ack_a_line_goes_home() {
    assert_eq!(sent_before_the_ack(false).await, [HOME]);
}

#[tokio::test]
async fn no_rights_is_told_once_and_retried_once_when_topics_auto_changes() {
    let state = primed(ChannelConfig::default()).await;
    hello(&state, true).await;
    let (first, _) = creations(&state).await[0].clone();
    ack(&state, first, permanent("no_rights")).await;

    for category in ["trabalho", "verificacao", "limpeza", "falhas", "outros"] {
        assert_eq!(
            topic(&state, category).await,
            ("unavailable".to_owned(), Some("no_rights".to_owned())),
            "{category}"
        );
    }
    pass(&state, Utc::now()).await;
    pass(&state, Utc::now()).await;
    assert!(creations(&state).await.is_empty());
    assert_eq!(notices(&state).await, 1);

    let set_auto = |value: bool| {
        let mut configs = state.channels.configs.write().unwrap();
        configs.get_mut("telegram").unwrap().topics_auto = Some(value);
    };
    set_auto(false);
    pass(&state, Utc::now()).await;
    assert!(creations(&state).await.is_empty());
    set_auto(true);
    pass(&state, Utc::now()).await;
    let again = creations(&state).await;
    assert_eq!(again.len(), 5, "{again:?}");
    pass(&state, Utc::now()).await;
    assert_eq!(creations(&state).await, again);

    ack(&state, again[0].0, permanent("no_rights")).await;
    pass(&state, Utc::now()).await;
    assert!(creations(&state).await.is_empty());
    assert_eq!(notices(&state).await, 1);
}

#[tokio::test]
async fn a_deleted_configured_topic_is_never_recreated() {
    let config = ChannelConfig {
        topics: BTreeMap::from(
            ["trabalho", "verificacao", "limpeza", "falhas", "outros"]
                .map(|key| (key.to_owned(), format!("-100:{key}"))),
        ),
        ..Default::default()
    };
    let state = primed(config).await;
    hello(&state, true).await;
    assert!(creations(&state).await.is_empty());
    nucleos_base::feed::append(&state.pool, None, "backup_taken", "a line", None, None)
        .await
        .unwrap();
    pass(&state, Utc::now()).await;
    let (id, lost_ref, _) = sends(&state).await[0].clone();
    assert_ne!(lost_ref, HOME);
    ack(&state, id, permanent("thread_not_found")).await;

    hello(&state, true).await;
    assert!(creations(&state).await.is_empty());
    assert_eq!(sends(&state).await.len(), 2);
    assert_eq!(notices(&state).await, 1);
}

#[tokio::test]
async fn a_transient_creation_failure_retries_without_a_notice_or_a_state_change() {
    let state = primed(ChannelConfig::default()).await;
    hello(&state, true).await;
    let (first, _) = creations(&state).await[0].clone();
    let transient = contract::Ack::Failed {
        failed: contract::Failure {
            retryable: true,
            retry_after_ms: Some(1000),
            reason: "network".to_owned(),
        },
    };
    ack(&state, first, transient).await;

    assert_eq!(creations(&state).await.len(), 5);
    assert_eq!(
        topic(&state, "trabalho").await,
        ("creating".to_owned(), None)
    );
    assert_eq!(notices(&state).await, 0);
}
