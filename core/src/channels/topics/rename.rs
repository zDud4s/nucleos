//! Renaming the category topics in place when their stored name is not the canonical one (the
//! Portuguese names of the first release). The thread is kept: nothing is ever created here.
//! `channel_topics.name` changes only on an ok ack; a failure keeps the old name, warns once per
//! cause (`rename_failure` remembers it) and is tried again at the next startup.

use chrono::{DateTime, Utc};
use serde::Deserialize;
use sqlx::SqliteConnection;

use super::lifecycle::configured;
use crate::channels::contract::ConversationKey;
use crate::channels::outbox::{self, Class, NewAction};
use crate::channels::registry;
use crate::channels::routing::Category;
use crate::state::AppState;

/// Asks for a `RenameTopic` for each active topic whose stored name differs from its category's
/// name. Idempotent: an equal name, or a rename already queued, asks for nothing. Returns how many
/// renames were queued.
pub async fn rename_stale_names(
    state: &AppState,
    channel: &'static str,
    now: DateTime<Utc>,
) -> sqlx::Result<usize> {
    let capabilities = registry::capabilities(state, channel).await;
    if !(capabilities.topics && capabilities.threads) {
        return Ok(0);
    }
    let config = state.channels.config(channel).unwrap_or_default();
    let mut tx = crate::storage::begin_write(&state.pool).await?;
    let rows: Vec<(String, String, String)> = sqlx::query_as(
        "SELECT t.category, t.name, t.conversation_ref FROM channel_topics t \
         WHERE t.channel = ? AND t.state = 'active' AND t.conversation_ref IS NOT NULL \
           AND NOT EXISTS (SELECT 1 FROM channel_outbox o \
               WHERE o.channel = t.channel AND o.verb_ext = 'rename_topic' \
                 AND o.state IN ('pending', 'leased') \
                 AND json_extract(o.payload, '$.category') = t.category)",
    )
    .bind(channel)
    .fetch_all(&mut *tx)
    .await?;
    let mut asked = 0;
    for (key, stored, conversation_ref) in rows {
        let Some(category) = Category::from_key(&key) else {
            continue;
        };
        let canonical = category.name();
        // The owner's own topic is theirs to name.
        if stored == canonical || configured(&config, &key).is_some() {
            continue;
        }
        let Some((chat, thread)) = conversation_ref.split_once(':') else {
            continue;
        };
        if chat.is_empty() || thread.is_empty() {
            continue;
        }
        outbox::enqueue(
            &mut tx,
            &ConversationKey::new(channel, chat),
            NewAction::RenameTopic {
                thread_id: thread.to_owned(),
                name: canonical.to_owned(),
                category: key.clone(),
            },
            Class::Command,
            None,
            now,
        )
        .await?;
        asked += 1;
    }
    tx.commit().await?;
    if asked > 0 {
        outbox::wake(state, channel);
    }
    Ok(asked)
}

#[derive(Deserialize)]
struct Rename {
    category: String,
    name: String,
}

/// The ok ack of a `rename_topic` (the adapter counts "not modified" as ok): the stored name is
/// the new one and the remembered failure is forgotten.
pub async fn renamed(
    conn: &mut SqliteConnection,
    channel: &str,
    payload: &str,
) -> sqlx::Result<()> {
    let Ok(Rename { category, name }) = serde_json::from_str(payload) else {
        return Ok(());
    };
    sqlx::query(
        "UPDATE channel_topics SET name = ?, rename_failure = NULL \
         WHERE channel = ? AND category = ?",
    )
    .bind(name)
    .bind(channel)
    .bind(category)
    .execute(conn)
    .await?;
    Ok(())
}

/// The permanent failure of a `rename_topic`: the old name stays. Warns only when the cause is new
/// for this topic, so a rename refused at every startup for the same reason is told once. Answers
/// whether it warned.
pub async fn rename_failed(
    conn: &mut SqliteConnection,
    channel: &str,
    payload: &str,
    reason: &str,
) -> sqlx::Result<bool> {
    let Ok(Rename { category, name }) = serde_json::from_str(payload) else {
        return Ok(false);
    };
    let changed = sqlx::query(
        "UPDATE channel_topics SET rename_failure = ? \
         WHERE channel = ? AND category = ? AND rename_failure IS NOT ?",
    )
    .bind(reason)
    .bind(channel)
    .bind(&category)
    .bind(reason)
    .execute(conn)
    .await?
    .rows_affected();
    let warned = changed > 0;
    if warned {
        tracing::warn!(
            channel,
            category,
            name,
            reason,
            "topic rename failed; the old name stays and the next startup tries again"
        );
    }
    Ok(warned)
}
