//! Outbox acknowledgement handling: ack, renew and the thread fallback.
//!
//! `attempts` is not touched here: it is counted when the action is leased. A retryable
//! failure puts the same row back to `pending` with a later `due_at`; the tenth delivery without an
//! `ok` is permanent.
//!
//! Contract 1.1: an ack echoes the `lease_generation` of the delivery it settles. One that no longer
//! matches an open row is the late ack of a lease that expired and was handed out again; it is
//! ignored (409 `not_leased`), so it neither settles nor re-pends the row under the new lease.
//! Contract 1.2: a renewal may echo it too, with the same outcome. Both are counted per channel in
//! `channel_outbox_stale`, so the count survives a restart.

use chrono::{DateTime, Duration, Utc};
use serde::{Deserialize, Serialize};

use super::{Class, FailReason, NewAction, Subject, enqueue, stamp, wake};
use crate::channels::contract::{self, Button, ConversationKey, MAX_RETRY_AFTER_MS, OutPart};
use crate::channels::registry;
use crate::channels::strings::{self, Text};
use crate::channels::topics::lifecycle::{self, Lost};
use crate::channels::topics::rename;
use crate::state::AppState;

/// Deliveries allowed without an `ok`.
const MAX_DELIVERIES: i64 = 10;
/// How far `renew` pushes the lease.
const RENEW: Duration = Duration::seconds(60);
/// Backoff of a retryable failure: 2 s, doubling per delivery, never above 5 minutes.
const BACKOFF_BASE_MS: i64 = 2_000;
const BACKOFF_MAX_MS: i64 = 5 * 60 * 1_000;
/// The adapter reason that triggers the home-conversation fallback.
const THREAD_NOT_FOUND: &str = "thread_not_found";
/// The adapter reason of an edit whose new parts differ in shape from the target's refs (section
/// 6.2): the core sends the content anew instead.
const EDIT_UNSUPPORTED_SHAPE: &str = "edit_unsupported_shape";

/// What `POST .../outbox/{id}/ack` answers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct AckOutcome {
    pub state: ActionState,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub ignored: bool,
}

/// What `ack` did with an acknowledgement.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Acked {
    /// Applied, or answered `ignored` on a row that was already settled.
    Settled(AckOutcome),
    /// The ack carried the generation of a lease the open row no longer holds: nothing changed.
    Stale { generation: i64, current: i64 },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ActionState {
    Pending,
    Done,
    Failed,
}

/// What the ack decided for the row.
enum Decision {
    Done(Vec<String>),
    Retry { due_at: DateTime<Utc> },
    Fail(FailReason),
}

/// The part of a stored payload a fallback copy needs (send and edit share these fields).
#[derive(Deserialize)]
struct Body {
    parts: Vec<OutPart>,
    #[serde(default)]
    buttons: Option<Vec<Vec<Button>>>,
    #[serde(default)]
    silent: bool,
}

fn backoff_ms(attempts: i64) -> i64 {
    let exponent = (attempts - 1).clamp(0, 20) as u32;
    BACKOFF_BASE_MS
        .saturating_mul(1_i64 << exponent)
        .min(BACKOFF_MAX_MS)
}

/// `best_effort` is a progress row: any failure, retryable or not, is final (it is stale by the
/// time a retry would run, and must not hold back the ordered lane).
fn decide(ack: contract::Ack, attempts: i64, now: DateTime<Utc>, best_effort: bool) -> Decision {
    match ack {
        contract::Ack::Ok {
            ok: true,
            platform_refs,
        } => Decision::Done(platform_refs),
        contract::Ack::Ok { ok: false, .. } => {
            Decision::Fail(FailReason::Adapter("ack_not_ok".to_string()))
        }
        contract::Ack::Failed { failed } => {
            if !failed.retryable || best_effort {
                return Decision::Fail(FailReason::Adapter(failed.reason));
            }
            if attempts >= MAX_DELIVERIES {
                return Decision::Fail(FailReason::AttemptsExhausted);
            }
            let asked = failed.retry_after_ms.unwrap_or(0).min(MAX_RETRY_AFTER_MS) as i64;
            let delay = asked.max(backoff_ms(attempts));
            Decision::Retry {
                due_at: now + Duration::milliseconds(delay),
            }
        }
    }
}

/// Settles one acknowledgement. `None` = no such row on this channel (404). A late ack of a row
/// that is already `done`/`failed` changes nothing and answers `ignored`. `generation` is the lease
/// generation the ack echoes (`None`: an adapter of contract 1.0, applied without the check); on an
/// open row whose `lease_generation` differs it is `Stale`, logged, counted and changes nothing.
/// Wakes the channel at the end: the next action of the conversation may now be due.
pub async fn ack(
    state: &AppState,
    channel: &'static str,
    id: i64,
    ack: contract::Ack,
    generation: Option<i64>,
    now: DateTime<Utc>,
) -> sqlx::Result<Option<Acked>> {
    let stamped = stamp(now);
    let mut tx = crate::storage::begin_write(&state.pool).await?;
    type OutboxRow = (
        String,
        i64,
        String,
        String,
        String,
        String,
        Option<String>,
        i64,
    );
    let row: Option<OutboxRow> = sqlx::query_as(
        "SELECT state, attempts, conversation, COALESCE(verb_ext, verb, action), payload, class, subject, lease_generation \
             FROM channel_outbox WHERE id = ? AND channel = ?",
    )
    .bind(id)
    .bind(channel)
    .fetch_optional(&mut *tx)
    .await?;
    let Some((row_state, attempts, conversation, action, payload, class, subject, current)) = row
    else {
        return Ok(None);
    };
    match row_state.as_str() {
        "leased" | "pending" => {}
        "done" => {
            return Ok(Some(Acked::Settled(AckOutcome {
                state: ActionState::Done,
                ignored: true,
            })));
        }
        _ => {
            return Ok(Some(Acked::Settled(AckOutcome {
                state: ActionState::Failed,
                ignored: true,
            })));
        }
    }
    if let Some(generation) = generation.filter(|g| *g != current) {
        // Committed before answering: dropping the transaction would roll the count back.
        note_stale(&mut tx, channel, StaleKind::Ack, now).await?;
        tx.commit().await?;
        tracing::warn!(
            channel,
            id,
            generation,
            current,
            "outbox ack ignored: its lease expired and the action was leased again"
        );
        return Ok(Some(Acked::Stale {
            generation,
            current,
        }));
    }

    let creation = action == "create_topic";
    let renaming = action == "rename_topic";
    let decision = match decide(ack, attempts, now, class == Class::Progress.as_str()) {
        // A creation that names no thread created nothing we can address.
        Decision::Done(refs) if creation && refs.first().is_none_or(|r| r.is_empty()) => {
            Decision::Fail(FailReason::Adapter("no_thread_id".to_string()))
        }
        decision => decision,
    };
    let outcome_state = match decision {
        Decision::Done(refs) => {
            if creation && let Some(thread) = refs.first() {
                lifecycle::created(&mut tx, channel, &conversation, &payload, thread).await?;
            }
            if renaming {
                rename::renamed(&mut tx, channel, &payload).await?;
            }
            let refs =
                serde_json::to_string(&refs).map_err(|e| sqlx::Error::Encode(Box::new(e)))?;
            sqlx::query(
                "UPDATE channel_outbox SET state = 'done', platform_refs = ?, lease_until = NULL, \
                 fail_reason = NULL, settled_at = ? WHERE id = ?",
            )
            .bind(refs)
            .bind(&stamped)
            .bind(id)
            .execute(&mut *tx)
            .await?;
            ActionState::Done
        }
        Decision::Retry { due_at } => {
            sqlx::query(
                "UPDATE channel_outbox SET state = 'pending', due_at = ?, lease_until = NULL \
                 WHERE id = ?",
            )
            .bind(stamp(due_at))
            .bind(id)
            .execute(&mut *tx)
            .await?;
            ActionState::Pending
        }
        Decision::Fail(reason) => {
            sqlx::query(
                "UPDATE channel_outbox SET state = 'failed', fail_reason = ?, lease_until = NULL, \
                 settled_at = ? WHERE id = ?",
            )
            .bind(reason.to_text())
            .bind(&stamped)
            .bind(id)
            .execute(&mut *tx)
            .await?;
            if creation {
                let why = reason.to_text();
                lifecycle::creation_failed(&mut tx, state, channel, &payload, &why, now).await?;
            } else if renaming {
                // The old name stays; the next startup tries again. Never re-routed: nothing to carry.
                let why = reason.to_text();
                let _warned = rename::rename_failed(&mut tx, channel, &payload, &why).await?;
            } else if reason == FailReason::Adapter(THREAD_NOT_FOUND.to_string())
                // A lost category topic has its own re-route; the rest is a project thread.
                && !lifecycle::topic_lost(
                    &mut tx,
                    state,
                    &Lost {
                        channel,
                        id,
                        conversation: &conversation,
                        action: &action,
                        payload: &payload,
                        class: &class,
                        subject: subject.as_deref(),
                    },
                    now,
                )
                .await?
                && class != Class::Progress.as_str()
            {
                fall_back(
                    &mut tx,
                    state,
                    channel,
                    id,
                    &conversation,
                    &action,
                    &payload,
                    &class,
                    subject.as_deref(),
                    now,
                )
                .await?;
            } else if action == "edit"
                && reason == FailReason::Adapter(EDIT_UNSUPPORTED_SHAPE.to_string())
                && class != Class::Progress.as_str()
            {
                resend(
                    &mut tx,
                    channel,
                    id,
                    &conversation,
                    &payload,
                    &class,
                    subject.as_deref(),
                    now,
                )
                .await?;
            }
            ActionState::Failed
        }
    };
    tx.commit().await?;
    wake(state, channel);
    Ok(Some(Acked::Settled(AckOutcome {
        state: outcome_state,
        ignored: false,
    })))
}

/// A project thread that no longer exists: the same content goes to the home conversation, marked
/// with the project, and the failed original points at its replacement. Silent when the
/// conversation is not a mapped project thread, there is no home, or the action has no text to
/// carry (`answer_action`). An `edit` becomes a `send`: its target lives in the lost thread.
#[allow(clippy::too_many_arguments)]
async fn fall_back(
    tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    state: &AppState,
    channel: &'static str,
    id: i64,
    conversation: &str,
    action: &str,
    payload: &str,
    class: &str,
    subject: Option<&str>,
    now: DateTime<Utc>,
) -> sqlx::Result<()> {
    if action == "answer_action" {
        return Ok(());
    }
    let Some(config) = state.channels.config(channel) else {
        return Ok(());
    };
    let Some(project) = registry::project_for_conversation(&config, conversation) else {
        return Ok(());
    };
    // Same query as `access::home_conversation`, on the open transaction.
    let home: Option<String> = sqlx::query_scalar(
        "SELECT conversation_ref FROM channel_identities WHERE channel = ? AND home = 1",
    )
    .bind(channel)
    .fetch_optional(&mut **tx)
    .await?;
    let Some(home) = home.filter(|home| home != conversation) else {
        return Ok(());
    };
    let (Ok(body), Some(class)) = (serde_json::from_str::<Body>(payload), Class::parse(class))
    else {
        return Ok(());
    };

    let prefix = strings::render(&Text::ProjectPrefix { project });
    let mut parts = body.parts;
    match parts.first_mut() {
        Some(OutPart::Text { text }) => text.insert_str(0, &prefix),
        _ => parts.insert(0, OutPart::Text { text: prefix }),
    }
    let replacement = enqueue(
        tx,
        &ConversationKey::new(channel, &home),
        NewAction::Send {
            reply_to: None,
            parts,
            buttons: body.buttons,
            silent: body.silent,
        },
        class,
        subject.and_then(Subject::from_text),
        now,
    )
    .await?;
    sqlx::query("UPDATE channel_outbox SET replaced_by = ? WHERE id = ?")
        .bind(replacement)
        .bind(id)
        .execute(&mut **tx)
        .await?;
    Ok(())
}

/// An `edit` the adapter refused as `edit_unsupported_shape`: its content becomes a new `send` in
/// the same conversation and the failed edit points at it (`replaced_by`), so a later edit of the
/// same target follows the chain to the message that now carries it.
#[allow(clippy::too_many_arguments)]
async fn resend(
    tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    channel: &'static str,
    id: i64,
    conversation: &str,
    payload: &str,
    class: &str,
    subject: Option<&str>,
    now: DateTime<Utc>,
) -> sqlx::Result<()> {
    let (Ok(body), Some(class)) = (serde_json::from_str::<Body>(payload), Class::parse(class))
    else {
        return Ok(());
    };
    let replacement = enqueue(
        tx,
        &ConversationKey::new(channel, conversation),
        NewAction::Send {
            reply_to: None,
            parts: body.parts,
            buttons: body.buttons,
            silent: body.silent,
        },
        class,
        subject.and_then(Subject::from_text),
        now,
    )
    .await?;
    sqlx::query("UPDATE channel_outbox SET replaced_by = ? WHERE id = ?")
        .bind(replacement)
        .bind(id)
        .execute(&mut **tx)
        .await?;
    Ok(())
}

/// What `POST .../outbox/{id}/renew` answers.
#[derive(Debug, Serialize)]
pub struct Renewed {
    pub lease_until: DateTime<Utc>,
}

#[derive(Debug)]
pub enum RenewError {
    NotFound,
    NotLeased,
    /// The renewal echoed a lease generation the open row no longer holds.
    Stale,
    Db(sqlx::Error),
}

/// Which call a stale generation was caught on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StaleKind {
    Ack,
    Renew,
}

/// Adds one to the persisted stale count of `channel` for `kind`, creating the row on the first one.
async fn note_stale(
    conn: &mut sqlx::SqliteConnection,
    channel: &str,
    kind: StaleKind,
    now: DateTime<Utc>,
) -> sqlx::Result<()> {
    let (acks, renews) = match kind {
        StaleKind::Ack => (1_i64, 0_i64),
        StaleKind::Renew => (0, 1),
    };
    sqlx::query(
        "INSERT INTO channel_outbox_stale (channel, stale_acks, stale_renews, last_at) \
         VALUES (?, ?, ?, ?) \
         ON CONFLICT(channel) DO UPDATE SET \
             stale_acks = stale_acks + excluded.stale_acks, \
             stale_renews = stale_renews + excluded.stale_renews, \
             last_at = excluded.last_at",
    )
    .bind(channel)
    .bind(acks)
    .bind(renews)
    .bind(stamp(now))
    .execute(conn)
    .await?;
    Ok(())
}

/// The persisted stale counts of one channel as `(acks, renewals)`; zeros when none was ever stale.
pub async fn stale_counts(pool: &sqlx::SqlitePool, channel: &str) -> sqlx::Result<(i64, i64)> {
    let row: Option<(i64, i64)> = sqlx::query_as(
        "SELECT stale_acks, stale_renews FROM channel_outbox_stale WHERE channel = ?",
    )
    .bind(channel)
    .fetch_optional(pool)
    .await?;
    Ok(row.unwrap_or((0, 0)))
}

/// Extends the lease of a row still `leased` on this channel by 60 s from `now`. `generation` is
/// the lease generation the renewal echoes (`None`: an adapter older than contract 1.2, renewed
/// without the check); on an open row whose `lease_generation` differs it is `Stale`, logged,
/// counted and changes nothing.
pub async fn renew(
    pool: &sqlx::SqlitePool,
    channel: &str,
    id: i64,
    generation: Option<i64>,
    now: DateTime<Utc>,
) -> Result<Renewed, RenewError> {
    let until = now + RENEW;
    let updated = sqlx::query(
        "UPDATE channel_outbox SET lease_until = ? \
         WHERE id = ? AND channel = ? AND state = 'leased' \
           AND (? IS NULL OR lease_generation = ?)",
    )
    .bind(stamp(until))
    .bind(id)
    .bind(channel)
    .bind(generation)
    .bind(generation)
    .execute(pool)
    .await
    .map_err(RenewError::Db)?;
    if updated.rows_affected() > 0 {
        return Ok(Renewed { lease_until: until });
    }
    let row: Option<(String, i64)> = sqlx::query_as(
        "SELECT state, lease_generation FROM channel_outbox WHERE id = ? AND channel = ?",
    )
    .bind(id)
    .bind(channel)
    .fetch_optional(pool)
    .await
    .map_err(RenewError::Db)?;
    let Some((row_state, current)) = row else {
        return Err(RenewError::NotFound);
    };
    // Only an open row has a newer lease to be stale against; a settled one is just not leased.
    if let (Some(generation), "leased" | "pending") =
        (generation.filter(|g| *g != current), row_state.as_str())
    {
        let mut conn = pool.acquire().await.map_err(RenewError::Db)?;
        note_stale(&mut conn, channel, StaleKind::Renew, now)
            .await
            .map_err(RenewError::Db)?;
        tracing::warn!(
            channel,
            id,
            generation,
            current,
            "outbox renew ignored: its lease expired and the action was leased again"
        );
        return Err(RenewError::Stale);
    }
    Err(RenewError::NotLeased)
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::sync::Arc;
    use std::time::Duration as StdDuration;

    use super::super::{enqueue, lease};
    use super::*;
    use crate::channels::ChannelsRuntime;
    use crate::channels::contract::Failure;
    use sqlx::SqlitePool;

    fn at(secs: i64) -> DateTime<Utc> {
        DateTime::from_timestamp(1_800_000_000 + secs, 0).unwrap()
    }

    async fn push_to(state: &AppState, conversation: &str) -> i64 {
        let mut conn = state.pool.acquire().await.unwrap();
        enqueue(
            &mut conn,
            &ConversationKey::new("fake", conversation),
            NewAction::Send {
                reply_to: None,
                parts: vec![OutPart::Text {
                    text: "hi".to_string(),
                }],
                buttons: None,
                silent: false,
            },
            Class::Turn,
            None,
            at(0),
        )
        .await
        .unwrap()
    }

    async fn push(state: &AppState) -> i64 {
        push_to(state, "c1").await
    }

    async fn push_progress_edit(state: &AppState, conversation: &str, target: i64) -> i64 {
        let mut conn = state.pool.acquire().await.unwrap();
        enqueue(
            &mut conn,
            &ConversationKey::new("fake", conversation),
            NewAction::Edit {
                target,
                parts: vec![OutPart::Text {
                    text: "working".to_string(),
                }],
                buttons: None,
            },
            Class::Progress,
            Some(Subject::Run(1)),
            at(0),
        )
        .await
        .unwrap()
    }

    async fn deliver(state: &AppState, now: DateTime<Utc>) {
        lease(state, "fake", StdDuration::ZERO, now).await.unwrap();
    }

    fn ok(refs: &[&str]) -> contract::Ack {
        contract::Ack::Ok {
            ok: true,
            platform_refs: refs.iter().map(|r| r.to_string()).collect(),
        }
    }

    fn failed(retryable: bool, retry_after_ms: Option<u64>, reason: &str) -> contract::Ack {
        contract::Ack::Failed {
            failed: Failure {
                retryable,
                retry_after_ms,
                reason: reason.to_string(),
            },
        }
    }

    async fn settle(
        state: &AppState,
        id: i64,
        ack_body: contract::Ack,
        now: DateTime<Utc>,
    ) -> Option<AckOutcome> {
        settle_as(state, id, ack_body, None, now).await
    }

    /// `settle` with the lease generation the ack echoes; panics on a `Stale` answer.
    async fn settle_as(
        state: &AppState,
        id: i64,
        ack_body: contract::Ack,
        generation: Option<i64>,
        now: DateTime<Utc>,
    ) -> Option<AckOutcome> {
        match ack(state, "fake", id, ack_body, generation, now)
            .await
            .unwrap()?
        {
            Acked::Settled(outcome) => Some(outcome),
            stale @ Acked::Stale { .. } => panic!("ack of {id} was {stale:?}"),
        }
    }

    async fn generation_of(pool: &SqlitePool, id: i64) -> i64 {
        sqlx::query_scalar("SELECT lease_generation FROM channel_outbox WHERE id = ?")
            .bind(id)
            .fetch_one(pool)
            .await
            .unwrap()
    }

    /// `(state, attempts, fail_reason, lease_until, settled_at, due_at)`.
    #[allow(clippy::type_complexity)]
    async fn row(
        pool: &SqlitePool,
        id: i64,
    ) -> (
        String,
        i64,
        Option<String>,
        Option<String>,
        Option<String>,
        String,
    ) {
        sqlx::query_as(
            "SELECT state, attempts, fail_reason, lease_until, settled_at, due_at \
             FROM channel_outbox WHERE id = ?",
        )
        .bind(id)
        .fetch_one(pool)
        .await
        .unwrap()
    }

    async fn refs_of(pool: &SqlitePool, id: i64) -> Option<String> {
        sqlx::query_scalar("SELECT platform_refs FROM channel_outbox WHERE id = ?")
            .bind(id)
            .fetch_one(pool)
            .await
            .unwrap()
    }

    fn outcome(state: ActionState, ignored: bool) -> Option<AckOutcome> {
        Some(AckOutcome { state, ignored })
    }

    #[tokio::test]
    async fn progress_failure_is_never_retried_nor_blocks_the_lane() {
        let state = crate::channels::testkit::state().await;
        // The channel can edit, so the progress edits below are delivered instead of dropped.
        sqlx::query(
            "INSERT INTO channel_presence (channel, kind, contract, capabilities, hello_at)              VALUES ('fake', 'fake', '1', '{\"edit\":true,\"max_text\":4096}', 't')",
        )
        .execute(&state.pool)
        .await
        .unwrap();
        let target = push(&state).await;
        deliver(&state, at(0)).await;
        settle(&state, target, ok(&["p1"]), at(1)).await;
        let retryable = push_progress_edit(&state, "c1", target).await;
        let behind = push(&state).await;

        deliver(&state, at(2)).await;
        let got = settle(
            &state,
            retryable,
            failed(true, Some(500), "rate_limited"),
            at(3),
        )
        .await;
        assert_eq!(got, outcome(ActionState::Failed, false));
        let (st, attempts, reason, lease, settled, _) = row(&state.pool, retryable).await;
        assert_eq!((st.as_str(), attempts), ("failed", 1));
        assert_eq!(reason.as_deref(), Some("rate_limited"));
        assert_eq!((lease, settled.is_some()), (None, true));

        // The row behind it is delivered on the very next poll, not after a backoff.
        deliver(&state, at(3)).await;
        assert_eq!(row(&state.pool, behind).await.0, "leased");

        // A permanent failure is final as well.
        settle(&state, behind, ok(&["p2"]), at(4)).await;
        let permanent = push_progress_edit(&state, "c1", target).await;
        deliver(&state, at(5)).await;
        let got = settle(
            &state,
            permanent,
            failed(false, None, "message_gone"),
            at(6),
        )
        .await;
        assert_eq!(got, outcome(ActionState::Failed, false));
        assert_eq!(row(&state.pool, permanent).await.0, "failed");
    }

    #[tokio::test]
    async fn ok_settles_and_stores_platform_refs() {
        let state = crate::channels::testkit::state().await;
        let id = push(&state).await;
        deliver(&state, at(0)).await;

        let got = settle(&state, id, ok(&["993", "994"]), at(5)).await;
        assert_eq!(got, outcome(ActionState::Done, false));
        let (st, attempts, reason, lease_until, settled, _) = row(&state.pool, id).await;
        assert_eq!((st.as_str(), attempts), ("done", 1));
        assert_eq!(reason, None);
        assert_eq!(lease_until, None);
        assert_eq!(settled, Some(stamp(at(5))));
        assert_eq!(
            refs_of(&state.pool, id).await.as_deref(),
            Some(r#"["993","994"]"#)
        );
    }

    #[tokio::test]
    async fn ok_without_platform_refs_settles_done_with_an_empty_list() {
        let state = crate::channels::testkit::state().await;
        let id = push(&state).await;
        deliver(&state, at(0)).await;

        let got = settle(&state, id, ok(&[]), at(5)).await;
        assert_eq!(got, outcome(ActionState::Done, false));
        assert_eq!(row(&state.pool, id).await.0, "done");
        assert_eq!(refs_of(&state.pool, id).await.as_deref(), Some("[]"));
    }

    #[tokio::test]
    async fn a_late_ok_on_a_failed_row_is_ignored() {
        let state = crate::channels::testkit::state().await;
        let id = push(&state).await;
        deliver(&state, at(0)).await;
        settle(&state, id, failed(false, None, "chat_gone"), at(1)).await;

        let got = settle(&state, id, ok(&["1"]), at(2)).await;
        assert_eq!(got, outcome(ActionState::Failed, true));
        let (st, _, reason, _, settled, _) = row(&state.pool, id).await;
        assert_eq!(st, "failed");
        assert_eq!(reason.as_deref(), Some("chat_gone"));
        assert_eq!(settled, Some(stamp(at(1))));
        assert_eq!(refs_of(&state.pool, id).await, None);
    }

    #[tokio::test]
    async fn a_late_ack_on_done_is_ignored_with_state_done() {
        let state = crate::channels::testkit::state().await;
        let id = push(&state).await;
        deliver(&state, at(0)).await;
        settle(&state, id, ok(&["1"]), at(1)).await;

        let got = settle(&state, id, failed(true, None, "rate_limited"), at(2)).await;
        assert_eq!(got, outcome(ActionState::Done, true));
        assert_eq!(row(&state.pool, id).await.0, "done");
        assert_eq!(refs_of(&state.pool, id).await.as_deref(), Some(r#"["1"]"#));
    }

    #[tokio::test]
    async fn retryable_backs_off_exponentially_and_keeps_the_id() {
        let state = crate::channels::testkit::state().await;
        let id = push(&state).await;

        // Delivery 1 fails at t=10: due 2 s later.
        deliver(&state, at(0)).await;
        let got = settle(&state, id, failed(true, None, "rate_limited"), at(10)).await;
        assert_eq!(got, outcome(ActionState::Pending, false));
        let (st, attempts, _, lease_until, settled, due) = row(&state.pool, id).await;
        assert_eq!((st.as_str(), attempts), ("pending", 1));
        assert_eq!((lease_until, settled), (None, None));
        assert_eq!(due, stamp(at(12)));

        // Delivery 2: 4 s. Delivery 3: 8 s. `attempts` only moves with the lease.
        deliver(&state, at(12)).await;
        settle(&state, id, failed(true, None, "rate_limited"), at(20)).await;
        let (_, attempts, _, _, _, due) = row(&state.pool, id).await;
        assert_eq!((attempts, due), (2, stamp(at(24))));

        deliver(&state, at(24)).await;
        settle(&state, id, failed(true, None, "rate_limited"), at(30)).await;
        let (st, attempts, _, _, _, due) = row(&state.pool, id).await;
        assert_eq!((st.as_str(), attempts, due), ("pending", 3, stamp(at(38))));
    }

    #[tokio::test]
    async fn retry_after_wins_when_larger_than_the_backoff() {
        let state = crate::channels::testkit::state().await;
        let id = push(&state).await;
        deliver(&state, at(0)).await;

        settle(
            &state,
            id,
            failed(true, Some(45_000), "rate_limited"),
            at(10),
        )
        .await;
        assert_eq!(row(&state.pool, id).await.5, stamp(at(55)));
    }

    #[tokio::test]
    async fn retry_after_is_capped_at_24_hours() {
        let state = crate::channels::testkit::state().await;
        let id = push(&state).await;
        deliver(&state, at(0)).await;

        settle(
            &state,
            id,
            failed(true, Some(u64::MAX / 2), "rate_limited"),
            at(10),
        )
        .await;
        assert_eq!(row(&state.pool, id).await.5, stamp(at(10 + 24 * 60 * 60)));
    }

    #[tokio::test]
    async fn a_retryable_failure_blocks_the_next_action_of_that_conversation_but_not_others() {
        let state = crate::channels::testkit::state().await;
        let first = push_to(&state, "c1").await;
        let second = push_to(&state, "c1").await;
        let other = push_to(&state, "c2").await;
        let other_next = push_to(&state, "c2").await;

        deliver(&state, at(0)).await;
        settle(
            &state,
            first,
            failed(true, Some(60_000), "rate_limited"),
            at(1),
        )
        .await;
        settle(&state, other, ok(&["9"]), at(1)).await;

        let got = lease(&state, "fake", StdDuration::ZERO, at(2))
            .await
            .unwrap();
        let ids: Vec<i64> = got
            .actions
            .iter()
            .map(|a| match &a.action {
                contract::OutAction::Send { id, .. }
                | contract::OutAction::Edit { id, .. }
                | contract::OutAction::AnswerAction { id, .. }
                | contract::OutAction::CreateTopic { id, .. }
                | contract::OutAction::RenameTopic { id, .. } => *id,
            })
            .collect();
        assert_eq!(ids, vec![other_next]);
        assert_ne!(ids, vec![second]);
    }

    #[tokio::test]
    async fn ten_deliveries_without_ok_make_it_permanent() {
        let state = crate::channels::testkit::state().await;
        let id = push(&state).await;
        deliver(&state, at(0)).await;

        // The ninth delivery may still be retried.
        sqlx::query("UPDATE channel_outbox SET attempts = 9 WHERE id = ?")
            .bind(id)
            .execute(&state.pool)
            .await
            .unwrap();
        let got = settle(&state, id, failed(true, None, "rate_limited"), at(1)).await;
        assert_eq!(got, outcome(ActionState::Pending, false));

        // The tenth delivery failed: no more retries.
        sqlx::query("UPDATE channel_outbox SET state = 'leased', attempts = 10 WHERE id = ?")
            .bind(id)
            .execute(&state.pool)
            .await
            .unwrap();
        let got = settle(&state, id, failed(true, None, "rate_limited"), at(2)).await;
        assert_eq!(got, outcome(ActionState::Failed, false));
        let (st, attempts, reason, lease_until, settled, _) = row(&state.pool, id).await;
        assert_eq!((st.as_str(), attempts), ("failed", 10));
        assert_eq!(reason.as_deref(), Some("attempts_exhausted"));
        assert_eq!(lease_until, None);
        assert_eq!(settled, Some(stamp(at(2))));
    }

    #[tokio::test]
    async fn thread_not_found_falls_back_to_home_with_a_project_prefix_and_marks_replaced_by() {
        let mut state = crate::channels::testkit::state().await;
        let config = registry::ChannelConfig {
            projects: [("alpha".to_string(), "thread-7".to_string())].into(),
            ..registry::ChannelConfig::default()
        };
        state.channels = Arc::new(ChannelsRuntime::with_configs(HashMap::from([(
            "fake", config,
        )])));
        sqlx::query(
            "INSERT INTO channel_identities (channel, sender_ref, conversation_ref, \
             conversation_kind, home, created_at) VALUES ('fake', 'u1', 'home', 'private', 1, 't')",
        )
        .execute(&state.pool)
        .await
        .unwrap();
        let id = push_to(&state, "thread-7").await;
        deliver(&state, at(0)).await;

        let got = settle(&state, id, failed(false, None, THREAD_NOT_FOUND), at(3)).await;
        assert_eq!(got, outcome(ActionState::Failed, false));

        let (st, _, reason, _, settled, _) = row(&state.pool, id).await;
        assert_eq!(st, "failed");
        assert_eq!(reason.as_deref(), Some(THREAD_NOT_FOUND));
        assert_eq!(settled, Some(stamp(at(3))));
        let replaced_by: Option<i64> =
            sqlx::query_scalar("SELECT replaced_by FROM channel_outbox WHERE id = ?")
                .bind(id)
                .fetch_one(&state.pool)
                .await
                .unwrap();
        let new_id = replaced_by.expect("the original points at its replacement");

        let (conversation, lane, action, class, new_state, payload): (
            String,
            String,
            String,
            String,
            String,
            String,
        ) = sqlx::query_as(
            "SELECT conversation, lane, action, class, state, payload \
             FROM channel_outbox WHERE id = ?",
        )
        .bind(new_id)
        .fetch_one(&state.pool)
        .await
        .unwrap();
        assert_eq!(
            (conversation.as_str(), lane.as_str(), action.as_str()),
            ("home", "ordered", "send")
        );
        assert_eq!((class.as_str(), new_state.as_str()), ("turn", "pending"));
        let payload: serde_json::Value = serde_json::from_str(&payload).unwrap();
        assert_eq!(payload["parts"][0]["text"], "[alpha] hi");
    }

    #[tokio::test]
    async fn unsupported_capability_does_not_fall_back() {
        let state = crate::channels::testkit::state().await;
        let id = push(&state).await;
        deliver(&state, at(0)).await;

        let got = settle(
            &state,
            id,
            failed(false, None, "unsupported_capability"),
            at(1),
        )
        .await;
        assert_eq!(got, outcome(ActionState::Failed, false));
        let rows: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM channel_outbox")
            .fetch_one(&state.pool)
            .await
            .unwrap();
        assert_eq!(rows, 1);
    }

    #[tokio::test]
    async fn an_edit_refused_as_unsupported_shape_becomes_a_new_send() {
        let state = crate::channels::testkit::state().await;
        // The channel can edit, so the edit below is delivered as an edit.
        sqlx::query(
            "INSERT INTO channel_presence (channel, kind, contract, capabilities, hello_at) \
             VALUES ('fake', 'fake', '1', '{\"edit\":true,\"max_text\":4096}', 't')",
        )
        .execute(&state.pool)
        .await
        .unwrap();
        let target = push(&state).await;
        deliver(&state, at(0)).await;
        settle(&state, target, ok(&["p1"]), at(1)).await;
        let edit = {
            let mut conn = state.pool.acquire().await.unwrap();
            enqueue(
                &mut conn,
                &ConversationKey::new("fake", "c1"),
                NewAction::Edit {
                    target,
                    parts: vec![OutPart::Text {
                        text: "final".to_string(),
                    }],
                    buttons: None,
                },
                Class::Turn,
                None,
                at(2),
            )
            .await
            .unwrap()
        };
        deliver(&state, at(2)).await;
        let action: String = sqlx::query_scalar("SELECT action FROM channel_outbox WHERE id = ?")
            .bind(edit)
            .fetch_one(&state.pool)
            .await
            .unwrap();
        assert_eq!(action, "edit");

        let got = settle(
            &state,
            edit,
            failed(false, None, EDIT_UNSUPPORTED_SHAPE),
            at(3),
        )
        .await;
        assert_eq!(got, outcome(ActionState::Failed, false));
        let (st, _, reason, _, _, _) = row(&state.pool, edit).await;
        assert_eq!(st, "failed");
        assert_eq!(reason.as_deref(), Some(EDIT_UNSUPPORTED_SHAPE));
        let replaced_by: Option<i64> =
            sqlx::query_scalar("SELECT replaced_by FROM channel_outbox WHERE id = ?")
                .bind(edit)
                .fetch_one(&state.pool)
                .await
                .unwrap();
        let new_id = replaced_by.expect("the refused edit points at its new send");

        let (conversation, action, class, new_state, payload): (
            String,
            String,
            String,
            String,
            String,
        ) = sqlx::query_as(
            "SELECT conversation, action, class, state, payload FROM channel_outbox WHERE id = ?",
        )
        .bind(new_id)
        .fetch_one(&state.pool)
        .await
        .unwrap();
        assert_eq!(
            (conversation.as_str(), action.as_str(), class.as_str()),
            ("c1", "send", "turn")
        );
        assert_eq!(new_state, "pending");
        let payload: serde_json::Value = serde_json::from_str(&payload).unwrap();
        assert_eq!(payload["parts"][0]["text"], "final");
        assert!(payload.get("target").is_none());
    }

    #[tokio::test]
    async fn a_permanent_failure_without_fallback_just_fails() {
        let state = crate::channels::testkit::state().await;
        let id = push(&state).await;
        deliver(&state, at(0)).await;

        // `thread_not_found` on a conversation that is no mapped project: nothing to fall back to.
        let got = settle(&state, id, failed(false, None, THREAD_NOT_FOUND), at(1)).await;
        assert_eq!(got, outcome(ActionState::Failed, false));
        let (st, _, reason, _, settled, _) = row(&state.pool, id).await;
        assert_eq!(st, "failed");
        assert_eq!(reason.as_deref(), Some(THREAD_NOT_FOUND));
        assert_eq!(settled, Some(stamp(at(1))));
        let rows: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM channel_outbox")
            .fetch_one(&state.pool)
            .await
            .unwrap();
        assert_eq!(rows, 1);
    }

    #[tokio::test]
    async fn ack_of_an_unknown_id_is_none() {
        let state = crate::channels::testkit::state().await;
        assert_eq!(settle(&state, 999, ok(&[]), at(0)).await, None);

        // A row of another channel is not this channel's row either.
        let id = push(&state).await;
        let other = ack(&state, "telegram", id, ok(&[]), None, at(0))
            .await
            .unwrap();
        assert_eq!(other, None);
        assert_eq!(row(&state.pool, id).await.0, "pending");
    }

    #[tokio::test]
    async fn ack_out_of_order_between_conversations_is_fine() {
        let state = crate::channels::testkit::state().await;
        let a = push_to(&state, "c1").await;
        let b = push_to(&state, "c2").await;
        deliver(&state, at(0)).await;

        assert_eq!(
            settle(&state, b, ok(&["2"]), at(1)).await,
            outcome(ActionState::Done, false)
        );
        assert_eq!(
            settle(&state, a, ok(&["1"]), at(2)).await,
            outcome(ActionState::Done, false)
        );
        assert_eq!(row(&state.pool, a).await.0, "done");
        assert_eq!(row(&state.pool, b).await.0, "done");
    }

    /// A's lease expires, B leases the row again, then A's late retryable failure
    /// arrives. It carries A's generation, so it is ignored and the row stays leased by B.
    #[tokio::test]
    async fn a_late_ack_of_an_expired_lease_does_not_repend_the_released_row() {
        let state = crate::channels::testkit::state().await;
        let id = push(&state).await;
        deliver(&state, at(0)).await; // A: generation 1, lease until 60
        assert_eq!(generation_of(&state.pool, id).await, 1);
        deliver(&state, at(61)).await; // expired; B: generation 2, lease until 121
        assert_eq!(generation_of(&state.pool, id).await, 2);
        assert_eq!(stale_counts(&state.pool, "fake").await.unwrap(), (0, 0));

        let late = ack(
            &state,
            "fake",
            id,
            failed(true, None, "network"),
            Some(1),
            at(62),
        )
        .await
        .unwrap();
        assert_eq!(
            late,
            Some(Acked::Stale {
                generation: 1,
                current: 2
            })
        );
        let (st, attempts, reason, lease_until, settled, _) = row(&state.pool, id).await;
        assert_eq!((st.as_str(), attempts), ("leased", 2));
        assert_eq!(lease_until, Some(stamp(at(121))));
        assert_eq!((reason, settled), (None, None));
        assert_eq!(stale_counts(&state.pool, "fake").await.unwrap(), (1, 0));

        // B's own ack still settles it.
        assert_eq!(
            settle_as(&state, id, ok(&["7"]), Some(2), at(63)).await,
            outcome(ActionState::Done, false)
        );
        assert_eq!(row(&state.pool, id).await.0, "done");
    }

    #[tokio::test]
    async fn an_ack_with_the_current_generation_or_none_is_applied() {
        let state = crate::channels::testkit::state().await;
        let current = push_to(&state, "c1").await;
        let legacy = push_to(&state, "c2").await;
        deliver(&state, at(0)).await;
        deliver(&state, at(61)).await;

        assert_eq!(
            settle_as(
                &state,
                current,
                failed(true, None, "network"),
                Some(2),
                at(62)
            )
            .await,
            outcome(ActionState::Pending, false)
        );
        // Contract 1.0 adapters send no generation: their ack is applied as before.
        assert_eq!(
            settle(&state, legacy, ok(&["1"]), at(62)).await,
            outcome(ActionState::Done, false)
        );
    }

    #[tokio::test]
    async fn a_stale_generation_on_a_settled_row_is_a_late_ack() {
        let state = crate::channels::testkit::state().await;
        let id = push(&state).await;
        deliver(&state, at(0)).await;
        settle_as(&state, id, ok(&["1"]), Some(1), at(1)).await;
        assert_eq!(
            settle_as(&state, id, failed(true, None, "network"), Some(9), at(2)).await,
            outcome(ActionState::Done, true)
        );
        assert_eq!(stale_counts(&state.pool, "fake").await.unwrap(), (0, 0));
    }

    #[tokio::test]
    async fn renew_extends_a_held_lease() {
        let state = crate::channels::testkit::state().await;
        let id = push(&state).await;
        deliver(&state, at(0)).await;
        assert_eq!(row(&state.pool, id).await.3, Some(stamp(at(60))));

        let renewed = renew(&state.pool, "fake", id, None, at(30)).await.unwrap();
        assert_eq!(renewed.lease_until, at(90));
        assert_eq!(row(&state.pool, id).await.3, Some(stamp(at(90))));
    }

    /// A renewal echoing the generation the row holds extends the lease; one echoing an older
    /// generation (the lease expired and the row was leased again) changes nothing and is counted.
    #[tokio::test]
    async fn a_stale_renew_is_not_leased_and_counted() {
        let state = crate::channels::testkit::state().await;
        let id = push(&state).await;
        deliver(&state, at(0)).await; // A: generation 1, lease until 60
        deliver(&state, at(61)).await; // expired; B: generation 2, lease until 121

        assert!(matches!(
            renew(&state.pool, "fake", id, Some(1), at(62)).await,
            Err(RenewError::Stale)
        ));
        assert_eq!(row(&state.pool, id).await.3, Some(stamp(at(121))));
        assert_eq!(stale_counts(&state.pool, "fake").await.unwrap(), (0, 1));

        let renewed = renew(&state.pool, "fake", id, Some(2), at(70))
            .await
            .unwrap();
        assert_eq!(renewed.lease_until, at(130));
        assert_eq!(stale_counts(&state.pool, "fake").await.unwrap(), (0, 1));
    }

    #[tokio::test]
    async fn a_stale_generation_renew_on_a_settled_row_is_plain_not_leased() {
        let state = crate::channels::testkit::state().await;
        let id = push(&state).await;
        deliver(&state, at(0)).await;
        settle_as(&state, id, ok(&["1"]), Some(1), at(1)).await;

        assert!(matches!(
            renew(&state.pool, "fake", id, Some(9), at(2)).await,
            Err(RenewError::NotLeased)
        ));
        assert_eq!(stale_counts(&state.pool, "fake").await.unwrap(), (0, 0));
    }

    /// The count lives in the database: acks and renewals add up per channel.
    #[tokio::test]
    async fn stale_acks_and_renews_accumulate_in_the_table() {
        let state = crate::channels::testkit::state().await;
        let id = push(&state).await;
        deliver(&state, at(0)).await;
        deliver(&state, at(61)).await;
        for n in 0..2 {
            let late = ack(&state, "fake", id, ok(&["1"]), Some(1), at(62 + n))
                .await
                .unwrap();
            assert!(matches!(late, Some(Acked::Stale { .. })));
        }
        renew(&state.pool, "fake", id, Some(1), at(65))
            .await
            .unwrap_err();
        assert_eq!(stale_counts(&state.pool, "fake").await.unwrap(), (2, 1));
        assert_eq!(stale_counts(&state.pool, "other").await.unwrap(), (0, 0));
    }

    #[tokio::test]
    async fn renew_after_done_is_not_leased() {
        let state = crate::channels::testkit::state().await;
        let id = push(&state).await;
        deliver(&state, at(0)).await;
        settle(&state, id, ok(&["1"]), at(1)).await;

        assert!(matches!(
            renew(&state.pool, "fake", id, None, at(2)).await,
            Err(RenewError::NotLeased)
        ));
        assert!(matches!(
            renew(&state.pool, "fake", id + 100, None, at(2)).await,
            Err(RenewError::NotFound)
        ));
    }

    #[tokio::test]
    async fn ack_wakes_the_channel_waiter() {
        let state = crate::channels::testkit::state().await;
        let id = push(&state).await;
        deliver(&state, at(0)).await;

        // Armed before the ack, like a long-poll that is already waiting.
        let notify = state.channels.outbox.waiter("fake");
        let mut notified = std::pin::pin!(notify.notified());
        notified.as_mut().enable();

        settle(&state, id, ok(&["1"]), at(1)).await;
        let woke = tokio::time::timeout(StdDuration::from_secs(2), notified).await;
        assert!(woke.is_ok());
    }

    fn leased_ids(poll: &contract::OutboxPoll) -> Vec<i64> {
        poll.actions
            .iter()
            .map(|a| match &a.action {
                contract::OutAction::Send { id, .. }
                | contract::OutAction::Edit { id, .. }
                | contract::OutAction::AnswerAction { id, .. }
                | contract::OutAction::CreateTopic { id, .. }
                | contract::OutAction::RenameTopic { id, .. } => *id,
            })
            .collect()
    }

    /// Section 6.2: a non-retryable failure without a fallback leaves the action `failed` and the
    /// conversation unblocked, so its next ordered action is leased on the very next poll.
    #[tokio::test]
    async fn a_non_retryable_failure_unblocks_the_next_action_of_the_conversation() {
        let state = crate::channels::testkit::state().await;
        let first = push(&state).await;
        let second = push(&state).await;

        let got = lease(&state, "fake", StdDuration::ZERO, at(0))
            .await
            .unwrap();
        assert_eq!(leased_ids(&got), vec![first]);
        // While the first is out, the second waits behind it.
        let got = lease(&state, "fake", StdDuration::ZERO, at(1))
            .await
            .unwrap();
        assert!(got.actions.is_empty());

        let got = settle(&state, first, failed(false, None, "chat_blocked"), at(2)).await;
        assert_eq!(got, outcome(ActionState::Failed, false));
        let got = lease(&state, "fake", StdDuration::ZERO, at(3))
            .await
            .unwrap();
        assert_eq!(leased_ids(&got), vec![second]);
    }

    /// Section 6.1 field table: a leased `edit` carries `id >= 1`, the conversation `ref` without
    /// the `<channel>:` prefix, every platform ref of its target, and no `reply_to` /
    /// `reply_to_platform_ref` at all.
    #[tokio::test]
    async fn a_leased_edit_has_the_wire_shape_of_the_field_table() {
        let state = crate::channels::testkit::state().await;
        // The channel can edit, so the edit below is delivered as an edit, not degraded to a send.
        sqlx::query(
            "INSERT INTO channel_presence (channel, kind, contract, capabilities, hello_at) \
             VALUES ('fake', 'fake', '1', '{\"edit\":true,\"max_text\":4096}', 't')",
        )
        .execute(&state.pool)
        .await
        .unwrap();
        let target = push(&state).await;
        deliver(&state, at(0)).await;
        settle(&state, target, ok(&["p1", "p2"]), at(1)).await;
        let edit = {
            let mut conn = state.pool.acquire().await.unwrap();
            enqueue(
                &mut conn,
                &ConversationKey::new("fake", "c1"),
                NewAction::Edit {
                    target,
                    parts: vec![OutPart::Text {
                        text: "final".to_string(),
                    }],
                    buttons: None,
                },
                Class::Turn,
                None,
                at(2),
            )
            .await
            .unwrap()
        };

        let got = lease(&state, "fake", StdDuration::ZERO, at(2))
            .await
            .unwrap();
        assert_eq!(leased_ids(&got), vec![edit]);
        let wire = serde_json::to_value(&got.actions[0].action).unwrap();
        assert_eq!(wire["type"], "edit", "{wire}");
        assert!(wire["id"].as_i64().unwrap() >= 1, "{wire}");
        assert_eq!(wire["conversation"], "c1", "{wire}");
        assert_eq!(wire["target"], target, "{wire}");
        assert_eq!(
            wire["target_platform_refs"],
            serde_json::json!(["p1", "p2"])
        );
        assert!(wire.get("reply_to").is_none(), "{wire}");
        assert!(wire.get("reply_to_platform_ref").is_none(), "{wire}");
    }
}
