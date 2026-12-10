//! The life of a category topic: who asks for it, what its ack settles and what happens when the
//! platform says it is gone. `channel_topics` is written here and in the recreate route.

use std::collections::{BTreeMap, HashMap};
use std::sync::Mutex;

use chrono::{DateTime, Duration, SecondsFormat, Utc};
use serde::Deserialize;
use sqlx::{Sqlite, SqliteConnection, Transaction};

use super::TopicMap;
use crate::channels::contract::{self, Button, ConversationKey, OutPart};
use crate::channels::outbox::{self, Class, NewAction, Subject};
use crate::channels::registry::{self, ChannelConfig};
use crate::channels::routing::Category;
use crate::channels::strings::{self, Text};
use crate::state::AppState;

/// The feed kind of the owner notice (always routed to Geral).
const NOTICE_KIND: &str = "channel_topics_unavailable";
/// A creation unanswered for this long is given up: its ack may have been lost.
const CREATING_TIMEOUT: Duration = Duration::minutes(10);
pub(super) const DELETED: &str = "deleted";

/// The `topics`/`topics_auto` last seen per channel: a change makes `unavailable` rows eligible
/// once. Memory only; a restart is followed by a `hello`, which does the same.
#[derive(Default)]
pub struct SeenConfigs(Mutex<HashMap<&'static str, SeenConfig>>);

/// One channel's `topics` and `topics_auto`.
type SeenConfig = (BTreeMap<String, String>, bool);

impl SeenConfigs {
    fn changed(&self, channel: &'static str, config: &ChannelConfig) -> bool {
        let now = (config.topics.clone(), config.topics_auto());
        let mut seen = self
            .0
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        seen.insert(channel, now.clone())
            .is_some_and(|before| before != now)
    }
}

pub(super) fn stamp(at: DateTime<Utc>) -> String {
    at.to_rfc3339_opts(SecondsFormat::Secs, true)
}

/// The owner's own `topics` value of a category; an empty one counts as absent.
pub(super) fn configured<'a>(config: &'a ChannelConfig, category: &str) -> Option<&'a str> {
    config
        .topics
        .get(category)
        .map(String::as_str)
        .filter(|value| !value.trim().is_empty())
}

/// Asks for the category topics that are missing or `stale`; with `repair` (a `hello`, or a
/// config change seen here) the `unavailable` ones too, and on a `hello` the renames of
/// `rename::rename_stale_names`. Idempotent: only whoever inserts or
/// moves the row to `creating` enqueues the `CreateTopic`.
pub async fn ensure(
    state: &AppState,
    channel: &'static str,
    now: DateTime<Utc>,
    repair: bool,
) -> sqlx::Result<()> {
    let hello = repair;
    let config = state.channels.config(channel).unwrap_or_default();
    let changed = state.channels.topics_seen.changed(channel, &config);
    let repair = repair || changed;
    let capabilities = registry::capabilities(state, channel).await;
    let supported = capabilities.topics && capabilities.threads;
    let home = crate::channels::access::home_conversation(&state.pool, channel).await?;

    let mut tx = crate::storage::begin_write(&state.pool).await?;
    let overdue: Vec<String> = sqlx::query_scalar(
        "UPDATE channel_topics SET state = 'unavailable' \
         WHERE channel = ? AND state = 'creating' AND created_at < ? RETURNING category",
    )
    .bind(channel)
    .bind(stamp(now - CREATING_TIMEOUT))
    .fetch_all(&mut *tx)
    .await?;
    for category in &overdue {
        cancel_creations(&mut tx, channel, Some(category), now).await?;
    }
    if !supported {
        // Nothing may reach an adapter that does not take the verb.
        cancel_creations(&mut tx, channel, None, now).await?;
        sqlx::query(
            "UPDATE channel_topics SET state = 'unavailable' \
             WHERE channel = ? AND state = 'creating'",
        )
        .bind(channel)
        .execute(&mut *tx)
        .await?;
    }
    let mut asked = false;
    if supported
        && config.topics_auto()
        && let Some(home) = home.as_deref()
    {
        for category in Category::TOPICS {
            let Some(key) = category.key() else { continue };
            if configured(&config, key).is_some() {
                continue;
            }
            let inserted = sqlx::query(
                "INSERT INTO channel_topics (channel, category, name, state, created_at) \
                 VALUES (?, ?, ?, 'creating', ?) ON CONFLICT DO NOTHING",
            )
            .bind(channel)
            .bind(key)
            .bind(strings::topic_name(category))
            .bind(stamp(now))
            .execute(&mut *tx)
            .await?
            .rows_affected();
            // The reason, the notice mark and the old ref stay: the same cause does not tell the
            // owner twice, and a straggler to the old topic is still recognised.
            let again = inserted == 0
                && sqlx::query(
                    "UPDATE channel_topics SET state = 'creating', created_at = ? \
                     WHERE channel = ? AND category = ? \
                       AND (state = 'stale' OR (state = 'unavailable' AND ?))",
                )
                .bind(stamp(now))
                .bind(channel)
                .bind(key)
                .bind(repair)
                .execute(&mut *tx)
                .await?
                .rows_affected()
                    > 0;
            if inserted > 0 || again {
                enqueue_creation(&mut tx, channel, home, category, now).await?;
                asked = true;
            }
        }
    }
    tx.commit().await?;
    if asked {
        outbox::wake(state, channel);
    }
    // A (re)start renames in place the topics an older release named otherwise.
    if hello {
        super::rename::rename_stale_names(state, channel, now).await?;
    }
    Ok(())
}

/// One `CreateTopic` in the home's chat (the ref without its thread).
pub(super) async fn enqueue_creation(
    conn: &mut SqliteConnection,
    channel: &'static str,
    home: &str,
    category: Category,
    now: DateTime<Utc>,
) -> sqlx::Result<()> {
    let Some(key) = category.key() else {
        return Ok(());
    };
    let chat = home.split(':').next().unwrap_or(home);
    outbox::enqueue(
        conn,
        &ConversationKey::new(channel, chat),
        NewAction::CreateTopic {
            name: strings::topic_name(category).to_owned(),
            category: key.to_owned(),
        },
        Class::Command,
        None,
        now,
    )
    .await?;
    Ok(())
}

/// Settles the open `create_topic` rows of one category, or of the whole channel.
pub(super) async fn cancel_creations(
    conn: &mut SqliteConnection,
    channel: &str,
    category: Option<&str>,
    now: DateTime<Utc>,
) -> sqlx::Result<()> {
    sqlx::query(
        "UPDATE channel_outbox SET state = 'failed', fail_reason = 'topic_superseded', \
         lease_until = NULL, settled_at = ? \
         WHERE channel = ? AND verb = 'create_topic' AND state IN ('pending', 'leased') \
           AND (? IS NULL OR json_extract(payload, '$.category') = ?)",
    )
    .bind(stamp(now))
    .bind(channel)
    .bind(category)
    .bind(category)
    .execute(conn)
    .await?;
    Ok(())
}

#[derive(Deserialize)]
struct Creation {
    category: String,
    /// What the topic was created with; a recreated row may still hold an older name.
    #[serde(default)]
    name: Option<String>,
}

/// The ok ack of a `create_topic`: the topic is `active` and queued lines follow it.
pub async fn created(
    conn: &mut SqliteConnection,
    channel: &str,
    chat: &str,
    payload: &str,
    thread: &str,
) -> sqlx::Result<()> {
    let Ok(Creation { category, name }) = serde_json::from_str(payload) else {
        return Ok(());
    };
    let new = format!("{chat}:{thread}");
    let old: Option<String> = sqlx::query_scalar::<_, Option<String>>(
        "SELECT conversation_ref FROM channel_topics WHERE channel = ? AND category = ?",
    )
    .bind(channel)
    .bind(&category)
    .fetch_optional(&mut *conn)
    .await?
    .flatten();
    // `deleted` and its notice mark survive the recreation: that cause is told only once.
    sqlx::query(
        "UPDATE channel_topics SET conversation_ref = ?, state = 'active', \
         name = COALESCE(?, name), \
         reason = CASE WHEN reason = 'deleted' THEN reason END, \
         notified_at = CASE WHEN reason = 'deleted' THEN notified_at END \
         WHERE channel = ? AND category = ?",
    )
    .bind(&new)
    .bind(name)
    .bind(channel)
    .bind(&category)
    .execute(&mut *conn)
    .await?;
    if let Some(old) = old.filter(|old| *old != new) {
        sqlx::query(
            "UPDATE channel_outbox SET conversation = ? \
             WHERE channel = ? AND conversation = ? AND state = 'pending'",
        )
        .bind(&new)
        .bind(channel)
        .bind(old)
        .execute(conn)
        .await?;
    }
    Ok(())
}

/// The permanent failure of a `create_topic`. `not_forum` takes every topic of the channel with
/// it, `no_rights` those not already working; anything else only its own category.
pub async fn creation_failed(
    conn: &mut SqliteConnection,
    state: &AppState,
    channel: &str,
    payload: &str,
    reason: &str,
    now: DateTime<Utc>,
) -> sqlx::Result<()> {
    let Ok(Creation { category, .. }) = serde_json::from_str(payload) else {
        return Ok(());
    };
    let not_forum = reason.ends_with(contract::REASON_NOT_FORUM);
    let cause = if not_forum {
        contract::REASON_NOT_FORUM
    } else if reason.ends_with(contract::REASON_NO_RIGHTS) {
        contract::REASON_NO_RIGHTS
    } else {
        sqlx::query(
            "UPDATE channel_topics SET state = 'unavailable' WHERE channel = ? AND category = ?",
        )
        .bind(channel)
        .bind(&category)
        .execute(conn)
        .await?;
        return Ok(());
    };
    let config = state.channels.config(channel).unwrap_or_default();
    for key in Category::TOPICS.iter().filter_map(|c| c.key()) {
        if configured(&config, key).is_some() {
            continue;
        }
        sqlx::query(
            "UPDATE channel_topics SET state = 'unavailable', \
             notified_at = CASE WHEN reason = ? THEN notified_at END, reason = ? \
             WHERE channel = ? AND category = ? AND (? OR state <> 'active')",
        )
        .bind(cause)
        .bind(cause)
        .bind(channel)
        .bind(key)
        .bind(not_forum)
        .execute(&mut *conn)
        .await?;
    }
    cancel_creations(&mut *conn, channel, None, now).await?;
    notify(conn, channel, cause, now).await
}

/// One feed line per channel and cause; `notified_at` is what remembers it.
async fn notify(
    conn: &mut SqliteConnection,
    channel: &str,
    cause: &str,
    now: DateTime<Utc>,
) -> sqlx::Result<()> {
    let (rows, told): (i64, i64) = sqlx::query_as(
        "SELECT COUNT(*), COUNT(notified_at) FROM channel_topics WHERE channel = ? AND reason = ?",
    )
    .bind(channel)
    .bind(cause)
    .fetch_one(&mut *conn)
    .await?;
    if rows == 0 {
        return Ok(());
    }
    if told == 0 {
        let text = strings::render(&Text::TopicsUnavailable {
            channel: channel.to_owned(),
            cause: cause.to_owned(),
        });
        nucleos_base::feed::append_on(&mut *conn, None, NOTICE_KIND, &text, None, None).await?;
    }
    sqlx::query(
        "UPDATE channel_topics SET notified_at = COALESCE(notified_at, ?) \
         WHERE channel = ? AND reason = ?",
    )
    .bind(stamp(now))
    .bind(channel)
    .bind(cause)
    .execute(conn)
    .await?;
    Ok(())
}

/// A failed row whose thread is missing on the platform.
pub struct Lost<'a> {
    pub channel: &'static str,
    pub id: i64,
    pub conversation: &'a str,
    pub action: &'a str,
    pub payload: &'a str,
    pub class: &'a str,
    pub subject: Option<&'a str>,
}

/// The part of a stored send/edit payload the re-routed copy carries.
#[derive(Deserialize)]
struct Body {
    parts: Vec<OutPart>,
    #[serde(default)]
    buttons: Option<Vec<Vec<Button>>>,
    #[serde(default)]
    silent: bool,
}

/// Handles the loss of a category topic; `false` when the conversation is not one. A created topic
/// turns `stale`; Outros and the owner's own turn `unavailable`, so no sweep recreates them. The
/// content goes once to Outros, else home. A replacement row is never re-routed.
pub async fn topic_lost(
    tx: &mut Transaction<'_, Sqlite>,
    state: &AppState,
    lost: &Lost<'_>,
    now: DateTime<Utc>,
) -> sqlx::Result<bool> {
    let channel = lost.channel;
    let config = state.channels.config(channel).unwrap_or_default();
    // Same query as `access::home_conversation`, on the open transaction.
    let home: Option<String> = sqlx::query_scalar(
        "SELECT conversation_ref FROM channel_identities WHERE channel = ? AND home = 1",
    )
    .bind(channel)
    .fetch_optional(&mut **tx)
    .await?;
    if home.as_deref() == Some(lost.conversation) {
        return Ok(false);
    }
    let owned: Vec<Category> = Category::TOPICS
        .into_iter()
        .filter(|c| c.key().and_then(|k| configured(&config, k)) == Some(lost.conversation))
        .collect();
    let known: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM channel_topics WHERE channel = ? AND conversation_ref = ?",
    )
    .bind(channel)
    .bind(lost.conversation)
    .fetch_one(&mut **tx)
    .await?;
    if owned.is_empty() && known == 0 {
        return Ok(false);
    }
    for category in owned {
        let Some(key) = category.key() else { continue };
        sqlx::query(
            "INSERT INTO channel_topics \
             (channel, category, conversation_ref, name, state, reason, created_at) \
             VALUES (?, ?, ?, ?, 'unavailable', 'deleted', ?) \
             ON CONFLICT(channel, category) DO UPDATE SET \
                 conversation_ref = excluded.conversation_ref, state = 'unavailable', \
                 notified_at = CASE WHEN reason = 'deleted' THEN notified_at END, \
                 reason = 'deleted'",
        )
        .bind(channel)
        .bind(key)
        .bind(lost.conversation)
        .bind(strings::topic_name(category))
        .bind(stamp(now))
        .execute(&mut **tx)
        .await?;
    }
    sqlx::query(
        "UPDATE channel_topics SET \
         state = CASE WHEN category = 'outros' THEN 'unavailable' ELSE 'stale' END, \
         notified_at = CASE WHEN reason = 'deleted' THEN notified_at END, reason = 'deleted' \
         WHERE channel = ? AND conversation_ref = ? AND state = 'active'",
    )
    .bind(channel)
    .bind(lost.conversation)
    .execute(&mut **tx)
    .await?;
    notify(tx, channel, DELETED, now).await?;
    reroute(tx, &config, home.as_deref(), lost, now).await?;
    Ok(true)
}

async fn reroute(
    tx: &mut Transaction<'_, Sqlite>,
    config: &ChannelConfig,
    home: Option<&str>,
    lost: &Lost<'_>,
    now: DateTime<Utc>,
) -> sqlx::Result<()> {
    let Some(home) = home else {
        return Ok(());
    };
    if lost.class == Class::Progress.as_str() || lost.action == "answer_action" {
        return Ok(());
    }
    let Some(class) = Class::parse(lost.class) else {
        return Ok(());
    };
    // The persisted guard: this row is itself a replacement.
    let rerouted: Option<i64> =
        sqlx::query_scalar("SELECT id FROM channel_outbox WHERE replaced_by = ?")
            .bind(lost.id)
            .fetch_optional(&mut **tx)
            .await?;
    if rerouted.is_some() {
        return Ok(());
    }
    let Ok(body) = serde_json::from_str::<Body>(lost.payload) else {
        return Ok(());
    };
    // A configured topic known to be gone is not a place to fall back to.
    let gone: Vec<String> = sqlx::query_scalar(
        "SELECT conversation_ref FROM channel_topics \
         WHERE channel = ? AND reason = 'deleted' AND state <> 'active' \
           AND conversation_ref IS NOT NULL",
    )
    .bind(lost.channel)
    .fetch_all(&mut **tx)
    .await?;
    let map = TopicMap::load_on(tx, lost.channel, &config.topics).await?;
    let mut target = map.fallback(home);
    if gone.iter().any(|dead| dead == target) {
        target = home;
    }
    if target == lost.conversation {
        return Ok(());
    }
    let replacement = outbox::enqueue(
        tx,
        &ConversationKey::new(lost.channel, target),
        NewAction::Send {
            reply_to: None,
            parts: body.parts,
            buttons: body.buttons,
            silent: body.silent,
        },
        class,
        lost.subject.and_then(Subject::from_text),
        now,
    )
    .await?;
    sqlx::query("UPDATE channel_outbox SET replaced_by = ? WHERE id = ?")
        .bind(replacement)
        .bind(lost.id)
        .execute(&mut **tx)
        .await?;
    Ok(())
}
