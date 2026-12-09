//! The shell's two topic routes. Owner scope only: a channel key is refused by `auth.rs`.

use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use chrono::Utc;
use serde::Serialize;

use super::lifecycle::{self, DELETED};
use crate::channels::access::{database_failure, home_conversation, resolve_channel};
use crate::channels::routing::Category;
use crate::channels::{outbox, registry, strings};
use crate::state::AppState;

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/channels/{channel}/topics", get(get_topics))
        .route(
            "/channels/{channel}/topics/{category}/recreate",
            post(post_recreate),
        )
}

#[derive(Serialize)]
struct Readout {
    supported: bool,
    topics_auto: bool,
    topics: Vec<TopicStatus>,
}

#[derive(Serialize)]
struct TopicStatus {
    category: &'static str,
    state: Option<String>,
    reason: Option<String>,
}

async fn readout(state: &AppState, channel: &str) -> sqlx::Result<Readout> {
    let config = state.channels.config(channel).unwrap_or_default();
    let capabilities = registry::capabilities(state, channel).await;
    let rows: Vec<(String, Option<String>, String, Option<String>)> = sqlx::query_as(
        "SELECT category, conversation_ref, state, reason FROM channel_topics WHERE channel = ?",
    )
    .bind(channel)
    .fetch_all(&state.pool)
    .await?;
    let topics = Category::TOPICS
        .iter()
        .filter_map(|category| category.key())
        .map(|key| {
            let row = rows.iter().find(|row| row.0 == key);
            let (status, reason) = match lifecycle::configured(&config, key) {
                // The owner's own topic is working until a send said it is gone.
                Some(own) => match row {
                    Some(row)
                        if row.1.as_deref() == Some(own) && row.3.as_deref() == Some(DELETED) =>
                    {
                        (Some("unavailable".to_owned()), Some(DELETED.to_owned()))
                    }
                    _ => (Some("active".to_owned()), None),
                },
                None => match row {
                    Some(row) => (
                        Some(row.2.clone()),
                        row.3.clone().filter(|_| row.2 != "active"),
                    ),
                    None => (None, None),
                },
            };
            TopicStatus {
                category: key,
                state: status,
                reason,
            }
        })
        .collect();
    Ok(Readout {
        supported: capabilities.topics && capabilities.threads,
        topics_auto: config.topics_auto(),
        topics,
    })
}

/// `GET /channels/{channel}/topics`: the state of the five category topics.
async fn get_topics(State(state): State<AppState>, Path(channel): Path<String>) -> Response {
    let manifest = match resolve_channel(&channel) {
        Ok(manifest) => manifest,
        Err(refusal) => return refusal,
    };
    match readout(&state, manifest.id).await {
        Ok(readout) => Json(readout).into_response(),
        Err(error) => database_failure(&error, "topics"),
    }
}

/// `POST /channels/{channel}/topics/{category}/recreate`: forces one new creation, 204; 409 for
/// a configured topic, a channel without `topics` or without a home.
async fn post_recreate(
    State(state): State<AppState>,
    Path((channel, category)): Path<(String, String)>,
) -> Response {
    let manifest = match resolve_channel(&channel) {
        Ok(manifest) => manifest,
        Err(refusal) => return refusal,
    };
    let Some(category) = Category::from_key(&category).filter(|c| c.key().is_some()) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    match recreate(&state, manifest.id, category).await {
        Ok(true) => StatusCode::NO_CONTENT.into_response(),
        Ok(false) => StatusCode::CONFLICT.into_response(),
        Err(error) => database_failure(&error, "topic recreate"),
    }
}

/// `false` when refused. One transaction, so a dropped request leaves nothing half done.
async fn recreate(
    state: &AppState,
    channel: &'static str,
    category: Category,
) -> sqlx::Result<bool> {
    let Some(key) = category.key() else {
        return Ok(false);
    };
    let config = state.channels.config(channel).unwrap_or_default();
    let capabilities = registry::capabilities(state, channel).await;
    if lifecycle::configured(&config, key).is_some()
        || !(capabilities.topics && capabilities.threads)
    {
        return Ok(false);
    }
    let Some(home) = home_conversation(&state.pool, channel).await? else {
        return Ok(false);
    };
    let now = Utc::now();
    let mut tx = crate::storage::begin_write(&state.pool).await?;
    lifecycle::cancel_creations(&mut tx, channel, Some(key), now).await?;
    sqlx::query(
        "INSERT INTO channel_topics (channel, category, name, state, created_at) \
         VALUES (?, ?, ?, 'creating', ?) ON CONFLICT(channel, category) DO UPDATE SET \
             state = 'creating', notified_at = NULL, created_at = excluded.created_at",
    )
    .bind(channel)
    .bind(key)
    .bind(strings::topic_name(category))
    .bind(lifecycle::stamp(now))
    .execute(&mut *tx)
    .await?;
    lifecycle::enqueue_creation(&mut tx, channel, &home, category, now).await?;
    tx.commit().await?;
    outbox::wake(state, channel);
    Ok(true)
}
