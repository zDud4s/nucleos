//! Message origins, sending, queued delivery, images, and history handover.

use super::*;

/// The channel-wide doctrine pushed onto a turn, by the door the message came in by.
///
/// Written out per origin, not by wildcard, so a new origin is a compile error here instead of
/// silently inheriting a Telegram channel's doctrine. Voice sits with the shell: a spoken turn is
/// somebody at this machine.
fn doctrine_for(state: &crate::state::AppState, origin: Origin) -> Option<String> {
    match origin {
        Origin::Channel(id) => state.channels.config(id).and_then(|config| config.doctrine),
        Origin::Shell | Origin::Voice | Origin::BrowserPanel => None,
    }
}

/// Whether a chat with no declared brain is treated as one that wants the local model: the
/// default of a remote origin, answered locally when it can be.
fn undeclared_brain_wants_local(origin: Origin) -> bool {
    origin.is_remote()
}

/// Sends a message, or keeps it until the conversation has a turn free.
///
/// Opted into, not imposed: the Telegram sidecar gives up on a turn after a timeout and would
/// rather be refused than answered late, so only a caller that can wait asks to.
///
/// Try-then-queue, not check-then-send: an `is_busy` check between the two leaves a window where
/// the turn ends and the message queues behind nothing, waiting for a drain that already ran.
/// Letting `send_message` refuse makes the two steps one decision.
pub async fn send_or_queue(
    state: &crate::state::AppState,
    chat_id: &str,
    text: &str,
    images: &[crate::execution::runner::Attachment],
    origin: Origin,
) -> Result<Sent, String> {
    send_or_queue_inner(state, chat_id, text, None, images, origin).await
}

/// [`send_or_queue`] for a slash command that expanded: `typed` is what the person wrote (the
/// transcript and the queue keep it), `model_text` is what the model reads. Never carries pictures.
pub async fn send_expanded_or_queue(
    state: &crate::state::AppState,
    chat_id: &str,
    typed: &str,
    model_text: &str,
    origin: Origin,
) -> Result<Sent, String> {
    send_or_queue_inner(state, chat_id, typed, Some(model_text), &[], origin).await
}

async fn send_or_queue_inner(
    state: &crate::state::AppState,
    chat_id: &str,
    text: &str,
    model_text: Option<&str>,
    images: &[crate::execution::runner::Attachment],
    origin: Origin,
) -> Result<Sent, String> {
    // Refused before anything waits: a picture that cannot be sent now cannot be sent from the queue.
    check_images(images)?;
    // A chat that moved to another machine takes no turn here, and a frozen one must not accept a
    // queue entry that the package has already passed.
    let gate = crate::chats::transfer::gate(&state.pool, chat_id).await;
    if let crate::chats::transfer::Gate::Moved(to) = &gate {
        return Err(crate::chats::transfer::moved_sentence(to));
    }
    if gate == crate::chats::transfer::Gate::Frozen {
        return Err(crate::chats::transfer::CHAT_FROZEN.to_string());
    }
    // A person sending again is what ends a hold (after Stop, or after a failed send).
    release_queue(chat_id);
    // The same moment re-arms the "queue paused" announcement for a channel conversation.
    crate::channels::replies::clear_queue_pause(state, chat_id).await;
    // Serialised here, the only moment the bytes are in hand, so a waiting message keeps its pictures.
    let carried = || {
        serde_json::to_string(
            &images
                .iter()
                .map(|image| {
                    serde_json::json!({
                        "media_type": image.media_type,
                        "data": image.data,
                    })
                })
                .collect::<Vec<_>>(),
        )
        .unwrap_or_else(|_| "[]".to_string())
    };
    // Behind what already waits, even when the chat is free, so the newest is not answered first.
    let waiting = crate::chats::queued(&state.pool, chat_id)
        .await
        .map_err(|error| error.to_string())?;
    let enqueue = || async {
        let written = match model_text {
            Some(model_text) => {
                crate::chats::enqueue_expanded(
                    &state.pool,
                    chat_id,
                    text,
                    model_text,
                    origin.as_wire(),
                    &carried(),
                )
                .await
            }
            None => {
                crate::chats::enqueue(&state.pool, chat_id, text, origin.as_wire(), &carried())
                    .await
            }
        };
        written.map_err(|error| error.to_string())
    };
    if !waiting.is_empty() {
        enqueue().await?;
        spawn_drain_if_free(state, chat_id);
        return Ok(Sent::Queued);
    }
    match send_message_inner(
        state, chat_id, text, model_text, images, origin, None, false,
    )
    .await
    {
        Ok(id) => Ok(Sent::Turn(id)),
        // The freeze landed between the check above and the slot, after packaging may have begun.
        Err(refusal) if refusal == crate::chats::transfer::CHAT_FROZEN => Err(refusal),
        Err(refusal) if refusal == TURN_IN_PROGRESS => {
            enqueue().await?;
            // The turn may have ended between the refusal and the write; then nobody would drain it.
            spawn_drain_if_free(state, chat_id);
            Ok(Sent::Queued)
        }
        Err(other) => Err(other),
    }
}

/// Starts the queue draining in a task of its own when nothing holds the chat's slot; otherwise the
/// slot's holder drains on release.
fn spawn_drain_if_free(state: &crate::state::AppState, chat_id: &str) {
    spawn_drain_through(state, chat_id, false);
}

/// [`spawn_drain_if_free`] choosing whether the drain respects a hold.
///
/// A plain function, not an async one: `drain_inner` calls it, and spawning `drain_inner` from
/// inside its own future would need that future's `Send` while it is being defined (a cycle).
fn spawn_drain_through(state: &crate::state::AppState, chat_id: &str, respect_hold: bool) {
    if is_busy(chat_id) {
        return;
    }
    let state = state.clone();
    let chat = chat_id.to_string();
    tokio::spawn(async move {
        if respect_hold {
            drain_queued(&state, &chat).await;
        } else {
            drain_queued_now(&state, &chat).await;
        }
    });
}

/// Writes a turn's pictures where the window can ask for them again, answering their paths.
///
/// Paths, not bytes, on the row: `runs` is read on every poll and list, and base64 screenshots
/// would drag megabytes through those queries.
///
/// A daemon with no files root keeps nothing and answers an empty list; the turn still goes, but
/// the picture cannot be looked at afterwards.
pub(super) fn keep_images(
    state: &crate::state::AppState,
    id: i64,
    images: &[crate::execution::runner::Attachment],
) -> Vec<String> {
    use base64::Engine;
    let Some(root) = state.files_root.as_deref() else {
        return Vec::new();
    };
    if images.is_empty() {
        return Vec::new();
    }
    if let Err(error) = crate::files::create_folder(root, CHAT_IMAGES) {
        tracing::warn!(?error, "could not make the folder a turn's pictures go in");
        return Vec::new();
    }

    let mut kept = Vec::new();
    for (at, image) in images.iter().enumerate() {
        let Ok(bytes) = base64::engine::general_purpose::STANDARD.decode(&image.data) else {
            tracing::warn!(id, at, "a picture could not be decoded and was not kept");
            continue;
        };
        let name = format!("{id}-{at}.{}", extension_of(&image.media_type));
        match crate::files::write_file(root, CHAT_IMAGES, &name, &bytes) {
            Ok(written) => kept.push(format!("{CHAT_IMAGES}/{written}")),
            Err(error) => tracing::warn!(?error, id, at, "a picture could not be written"),
        }
    }
    kept
}

/// Where a conversation's pictures live under the files root.
pub(super) const CHAT_IMAGES: &str = "chats";

/// The file extension for a claimed media type.
///
/// The sender's claim, taken at face value and used only to name a file; the bytes are not sniffed.
pub(super) fn extension_of(media_type: &str) -> &'static str {
    match media_type {
        "image/jpeg" | "image/jpg" => "jpg",
        "image/gif" => "gif",
        "image/webp" => "webp",
        _ => "png",
    }
}

/// Records where a turn's pictures were kept — `[]` for a turn that carried none.
///
/// An empty list rather than NULL: NULL means "nobody asked", which differs from "carried nothing".
pub(super) async fn record_images(pool: &SqlitePool, id: i64, kept: &[String]) -> sqlx::Result<()> {
    let stored = serde_json::to_string(kept).unwrap_or_else(|_| "[]".to_string());
    sqlx::query("UPDATE runs SET prompt_images = ? WHERE id = ?")
        .bind(stored)
        .bind(id)
        .execute(pool)
        .await
        .map(|_| ())
}

/// Sends whatever waited, once the conversation has a turn free for it.
///
/// Called from ONE place: the release of an armed `ChatSlot` (`ChatSlot::drain_on_release`) spawns it
/// as its own task after the slot left the busy set, since the drain goes back through
/// `send_message`, which takes the same slot, and must be outside any run task a Stop could abort.
/// `drain_waiting_queues` calls it once at start-up for what a previous daemon left waiting.
///
/// Respects the hold: after a Stop (`hold_queue`), after a failed send, or while the chat's newest
/// assistant run is `cancelled`, nothing is sent until the person sends again.
///
/// One message per turn: each drained message becomes a turn that drains again when it ends.
///
/// Boxed because this and `send_message` call each other. A person's message that cannot be sent
/// goes back to the FRONT of the queue under its old id (`chats::requeue`); if another turn merely
/// took the slot first, that turn's drain sends it, otherwise the queue is held and a notice says
/// so. A relay-born message that cannot be sent is dropped; a linked child's reply also leaves a
/// notice in its parent (`linked::refused_after_queue`).
///
/// A relay-born message gets a second look here (see `linked::queued_relay_still_goes`).
pub(super) async fn drain_queued(state: &crate::state::AppState, chat_id: &str) {
    drain_inner(state, chat_id, true).await;
}

/// [`drain_queued`] ignoring the hold: for a person who just sent a message, which is what ends it.
pub(super) async fn drain_queued_now(state: &crate::state::AppState, chat_id: &str) {
    drain_inner(state, chat_id, false).await;
}

/// Lets a chat's queue drain again after a move was aborted. A plain function for the same reason
/// as [`spawn_drain_through`]. A queue held by a Stop (a move `now`) stays held until the person sends.
pub fn resume_queue_after_freeze(state: &crate::state::AppState, chat_id: &str) {
    spawn_drain_through(state, chat_id, true);
}

async fn drain_inner(state: &crate::state::AppState, chat_id: &str, respect_hold: bool) {
    // A chat being moved or already moved sends nothing from its queue: the package carries it.
    if crate::chats::transfer::gate(&state.pool, chat_id).await
        != crate::chats::transfer::Gate::Open
    {
        return;
    }
    if respect_hold {
        if queue_is_held(chat_id) {
            return;
        }
        let latest: Option<String> = sqlx::query_scalar(
            "SELECT status FROM runs WHERE chat_id = ? AND mode = 'assistant'
             ORDER BY id DESC LIMIT 1",
        )
        .bind(chat_id)
        .fetch_optional(&state.pool)
        .await
        .ok()
        .flatten();
        if latest.as_deref() == Some("cancelled") {
            // The queue stays put after a Stop; a channel conversation is told once.
            if let Err(error) =
                crate::channels::replies::announce_queue_paused(state, chat_id).await
            {
                tracing::warn!(%error, chat_id, "could not announce the paused queue");
            }
            return;
        }
    }
    if is_busy(chat_id) {
        return;
    }
    let taken = match crate::chats::take_queued(&state.pool, chat_id).await {
        Ok(Some(taken)) => taken,
        Ok(None) => return,
        Err(error) => {
            tracing::warn!(%error, chat_id, "could not read what was waiting for this conversation");
            return;
        }
    };
    // `relay_id` is the relay this message travelled on, or `None` for one a person typed
    // (`take_queued`). It picks which door below the resend goes through, so the run records its origin.
    let text = taken.text.clone();
    let model_text = taken.model_text.clone();
    let origin = Origin::from_wire(taken.origin.as_deref());
    let carried = taken.images.clone();
    let relay_id = taken.relay_id;
    // A conversation archived while the message waited does not get it, rather than falling back to
    // the cloud and spending money on words nobody reads.
    let archived: Option<bool> =
        sqlx::query_scalar("SELECT archived_at IS NOT NULL FROM chats WHERE chat_id = ?")
            .bind(chat_id)
            .fetch_optional(&state.pool)
            .await
            .ok()
            .flatten();
    if archived == Some(true) {
        tracing::warn!(
            chat_id,
            "a message that had been waiting was dropped: its conversation was archived"
        );
        if let Some(relay_id) = relay_id {
            super::linked::refused_after_queue(&state.pool, relay_id, "no_such_destination").await;
        }
        return;
    }
    let sent = match relay_id {
        // No pictures on this branch: a relay carries plain text (`send_relayed_message`), so
        // `carried` is not parsed here.
        Some(relay_id) => {
            // A relay's admission expires while it waits: ask again right before spending the turn.
            if !super::linked::queued_relay_still_goes(state, chat_id, relay_id).await {
                return;
            }
            Box::pin(send_relayed_message(
                state, chat_id, &text, origin, relay_id,
            ))
            .await
        }
        None => {
            // A queue row that will not parse is sent without its pictures rather than not at all:
            // the words are what somebody awaits.
            let images = stored_images(carried.as_deref());
            Box::pin(send_message_inner(
                state,
                chat_id,
                &text,
                model_text.as_deref(),
                &images,
                origin,
                None,
                false,
            ))
            .await
        }
    };
    let Err(refusal) = sent else {
        return;
    };
    tracing::warn!(
        %refusal,
        chat_id,
        "a message that had been waiting could not be sent"
    );
    if let Some(relay_id) = relay_id {
        super::linked::refused_after_queue(&state.pool, relay_id, "internal").await;
        return;
    }
    put_back_refused(state, chat_id, &taken, &refusal, respect_hold).await;
}

/// Puts a refused message back at the front under its old id, then decides who sends it next.
///
/// On `TURN_IN_PROGRESS` the slot's holder drains on release, but only if it releases AFTER the row
/// is back; a holder that released in between found the queue empty. So the slot is asked again
/// here, as `send_or_queue` does after its own enqueue. It cannot spin: a drain is spawned only
/// when the slot is free, and the next attempt either sends or meets a new holder that drains.
async fn put_back_refused(
    state: &crate::state::AppState,
    chat_id: &str,
    taken: &crate::chats::Queued,
    refusal: &str,
    respect_hold: bool,
) {
    // A message a person typed is never lost: it goes back to the front under its old id.
    if let Err(error) = crate::chats::requeue(&state.pool, chat_id, taken).await {
        tracing::warn!(%error, chat_id, "a message that could not be sent could not be put back either");
        return;
    }
    // Somebody else holds the slot: they drain it when they release, so there is nothing to report.
    // Unless they already released, between this drain taking the row and putting it back.
    if refusal == TURN_IN_PROGRESS {
        // The same door this drain came through, so a drain that respected a hold keeps doing so.
        spawn_drain_through(state, chat_id, respect_hold);
        return;
    }
    // Frozen in the instant between the drain's check and the send: the row is back, and the abort
    // (or the expiry) is what drains it again. No hold and no notice for a move.
    if refusal == crate::chats::transfer::CHAT_FROZEN {
        return;
    }
    hold_queue(chat_id);
    if let Err(error) = crate::channels::replies::post_notice(
        state,
        chat_id,
        "queue",
        0,
        &format!(
            "A waiting message could not be sent ({refusal}); it is still waiting and goes when you send again."
        ),
    )
    .await
    {
        tracing::warn!(%error, chat_id, "could not post the notice about a waiting message");
    }
    if let Err(error) = crate::channels::replies::announce_queue_paused(state, chat_id).await {
        tracing::warn!(%error, chat_id, "could not announce the paused queue");
    }
}

/// The pictures a queue row carries. A row that will not parse yields none, so the words still go.
fn stored_images(stored: Option<&str>) -> Vec<crate::execution::runner::Attachment> {
    stored
        .and_then(|stored| serde_json::from_str::<Vec<serde_json::Value>>(stored).ok())
        .unwrap_or_default()
        .into_iter()
        .filter_map(|image| {
            Some(crate::execution::runner::Attachment {
                media_type: image.get("media_type")?.as_str()?.to_string(),
                data: image.get("data")?.as_str()?.to_string(),
            })
        })
        .collect()
}

/// What [`say_queued_now`] answers for a relayed message the drain's brakes would not send.
pub const RELAY_DROPPED: &str = "the relayed message may no longer be sent and was dropped";

/// Says ONE waiting message now, ahead of its turn in the queue: into the running turn when it can
/// be spoken to, as an ordinary turn otherwise. `Ok(None)` when the chat has no such row.
///
/// The row is deleted in the statement that reads it, so a drain cannot send it too; on the
/// steering path the record of what was said is written in the same transaction.
///
/// It goes through `send_message_inner` and not `send_or_queue_inner`, which would put it behind the
/// rows already waiting. Like any send by a person it releases the hold. A message that cannot be
/// sent goes back under its old id, so it keeps its place.
pub async fn say_queued_now(
    state: &crate::state::AppState,
    chat_id: &str,
    queued_id: i64,
) -> Result<Option<SaidNow>, String> {
    let failed = |error: sqlx::Error| error.to_string();
    // Asked before the row is touched: a moving chat's queue travels with its package.
    let gate = crate::chats::transfer::gate(&state.pool, chat_id).await;
    if let crate::chats::transfer::Gate::Moved(to) = &gate {
        return Err(crate::chats::transfer::moved_sentence(to));
    }
    if gate == crate::chats::transfer::Gate::Frozen {
        return Err(crate::chats::transfer::CHAT_FROZEN.to_string());
    }
    let running = steerable_run(state, chat_id).await?;

    let mut tx = crate::storage::begin_write(&state.pool)
        .await
        .map_err(failed)?;
    let Some(taken) = crate::chats::take_queued_by_id(&mut tx, chat_id, queued_id)
        .await
        .map_err(failed)?
    else {
        return Ok(None);
    };
    let origin = Origin::from_wire(taken.origin.as_deref());
    let images = stored_images(taken.images.as_deref());
    // A relayed message is never steered in: it would be a turn's words with no relay recorded,
    // which the chain brakes would read as a person's.
    let into = running.filter(|_| taken.relay_id.is_none());
    let said = match into {
        Some(run_id) => Some(
            sqlx::query(
                "INSERT INTO chat_said_now (chat_id, run_id, text, origin, created_at)
                 VALUES (?, ?, ?, ?, ?)",
            )
            .bind(chat_id)
            .bind(run_id)
            .bind(&taken.text)
            .bind(origin.as_wire())
            .bind(chrono::Utc::now().to_rfc3339())
            .execute(&mut *tx)
            .await
            .map_err(failed)?
            .last_insert_rowid(),
        ),
        None => None,
    };
    tx.commit().await.map_err(failed)?;

    if let Some(said) = said {
        let delivered = steer(
            chat_id,
            crate::execution::runner::LaterTurn {
                text: taken
                    .model_text
                    .clone()
                    .unwrap_or_else(|| taken.text.clone()),
                images: images.clone(),
                interrupt: false,
                stop_task: None,
            },
        );
        if delivered {
            return Ok(Some(SaidNow::Injected));
        }
        // The turn ended between the check and the write: forget the record and send it instead.
        let _ = sqlx::query("DELETE FROM chat_said_now WHERE id = ?")
            .bind(said)
            .execute(&state.pool)
            .await;
    }

    let was_held = queue_is_held(chat_id);
    release_queue(chat_id);
    crate::channels::replies::clear_queue_pause(state, chat_id).await;
    let sent = match taken.relay_id {
        Some(relay_id) => {
            // The same second look the drain takes; a dropped one is already logged and noticed.
            if !super::linked::queued_relay_still_goes(state, chat_id, relay_id).await {
                return Err(RELAY_DROPPED.to_string());
            }
            Box::pin(send_relayed_message(
                state,
                chat_id,
                &taken.text,
                origin,
                relay_id,
            ))
            .await
        }
        None => {
            Box::pin(send_message_inner(
                state,
                chat_id,
                &taken.text,
                taken.model_text.as_deref(),
                &images,
                origin,
                None,
                false,
            ))
            .await
        }
    };
    let refusal = match sent {
        Ok(id) => return Ok(Some(SaidNow::Sent(Sent::Turn(id)))),
        Err(refusal) => refusal,
    };
    crate::chats::requeue(&state.pool, chat_id, &taken)
        .await
        .map_err(failed)?;
    // A turn that cannot be spoken to holds the slot: the message waits for it, as a send would.
    if refusal == TURN_IN_PROGRESS {
        spawn_drain_if_free(state, chat_id);
        return Ok(Some(SaidNow::Sent(Sent::Queued)));
    }
    if was_held {
        hold_queue(chat_id);
    }
    Err(refusal)
}

/// Drains, once, every queue a previous daemon left waiting. Held queues are left alone.
pub async fn drain_waiting_queues(state: crate::state::AppState) {
    let chats: Vec<String> = sqlx::query_scalar("SELECT DISTINCT chat_id FROM chat_queue")
        .fetch_all(&state.pool)
        .await
        .unwrap_or_default();
    for chat in chats {
        drain_queued(&state, &chat).await;
    }
}

/// How many pictures one turn may carry.
///
/// A ceiling on what a person can attach in one go, keeping the turn's cost predictable.
pub const MAX_IMAGES: usize = 5;

/// The largest a single picture may be, as base64 characters. Roughly 5MB of bytes, which is what
/// the API accepts for one image.
pub const MAX_IMAGE_CHARS: usize = 7_000_000;

/// Why a turn was refused before it cost anything: it carried more pictures than a turn may.
pub const TOO_MANY_IMAGES: &str = "a turn may carry at most five pictures";

/// Why a turn was refused before it cost anything: one of its pictures is too big to send.
pub const IMAGE_TOO_LARGE: &str = "one of those pictures is too large to send";

/// Why a turn was refused before it cost anything: one of its pictures is not a PNG, JPEG, GIF or
/// WebP, or its bytes are not base64. Either way the API would refuse it after a run row existed,
/// and `keep_images` would skip it without a word.
pub const IMAGE_UNREADABLE: &str = "one of those pictures is not a PNG, JPEG, GIF or WebP image";

/// Why a turn was refused before it cost anything: pictures were attached and this conversation
/// is answered by a local or hosted model, whose turns carry text only.
pub const IMAGES_NEED_CLOUD: &str =
    "this conversation's model cannot see pictures; send the message without them";

/// The media types a picture may claim: what the API accepts for an image block.
pub(super) const IMAGE_MEDIA_TYPES: [&str; 4] =
    ["image/png", "image/jpeg", "image/gif", "image/webp"];

/// Every refusal a turn's pictures alone can earn, decided before anything is written: too many,
/// too large, a media type the API does not take, or data that is not base64.
pub(super) fn check_images(images: &[crate::execution::runner::Attachment]) -> Result<(), String> {
    use base64::Engine;
    if images.len() > MAX_IMAGES {
        return Err(TOO_MANY_IMAGES.to_string());
    }
    if images.iter().any(|i| i.data.len() > MAX_IMAGE_CHARS) {
        return Err(IMAGE_TOO_LARGE.to_string());
    }
    let unreadable = images.iter().any(|image| {
        !IMAGE_MEDIA_TYPES.contains(&image.media_type.as_str())
            || base64::engine::general_purpose::STANDARD
                .decode(&image.data)
                .is_err()
    });
    if unreadable {
        return Err(IMAGE_UNREADABLE.to_string());
    }
    Ok(())
}

/// Whether a turn is one a person typed, the only kind exempt from the spend brake.
///
/// Fails closed: a relayed turn (`relay_id`), an automated one (`force_mcp_only`, which is how an
/// automatic compaction and the like are sent) and a channel message are all automated. Shell,
/// Voice and BrowserPanel sends with neither are the person at this machine.
pub(super) fn typed_by_person(origin: Origin, relay_id: Option<i64>, force_mcp_only: bool) -> bool {
    relay_id.is_none()
        && !force_mcp_only
        && matches!(origin, Origin::Shell | Origin::Voice | Origin::BrowserPanel)
}

/// Sends a message with nothing attached. Only the tests send without pictures through this
/// shorthand; production callers go through `send_message_with`.
#[cfg(any(test, feature = "testkit"))]
pub async fn send_message(
    state: &crate::state::AppState,
    chat_id: &str,
    text: &str,
    origin: Origin,
) -> Result<i64, String> {
    send_message_with(state, chat_id, text, &[], origin).await
}

/// The pin of a HOSTED chat, read fresh. A read error comes back as the refusal text, so the turn
/// is refused instead of answered by a default model of possibly another provider.
pub(super) async fn hosted_pin(
    pool: &sqlx::SqlitePool,
    chat_id: &str,
) -> Result<Option<String>, String> {
    match crate::chats::answering(pool, chat_id).await {
        Ok(answering) => Ok(answering.model),
        Err(error) => {
            tracing::warn!(
                %error,
                chat_id,
                "could not read the conversation's pinned model; refusing the hosted turn"
            );
            Err(format!(
                "could not read this conversation's pinned model: {error}"
            ))
        }
    }
}

/// The conversation's pinned model (`chats::Answering::model`), read fresh, for the LOCAL branch.
///
/// A failed read must NOT refuse a local turn: it returns `None` (the route's configured default)
/// and logs a warning. The hosted branch reads through `hosted_pin` instead and refuses.
///
/// Called inside the local branch only: hoisting it would add this query to the cloud turn's path.
pub(super) async fn pinned_model(state: &crate::state::AppState, chat_id: &str) -> Option<String> {
    match crate::chats::answering(&state.pool, chat_id).await {
        Ok(answering) => answering.model,
        Err(error) => {
            tracing::warn!(
                %error,
                chat_id,
                "could not read the conversation's pinned model; falling back to the route's default"
            );
            None
        }
    }
}

/// Sends a message, with whatever pictures were attached to it.
///
/// The pictures travel INSIDE the message (an `image` block in a `user` line), not as paths. That
/// forces the stdin path, since an argument vector has nowhere for bytes; `steerable` and `images`
/// are decided together below.
///
/// Never carries a relay id: `send_message_inner` keeps that true instead of trusting its callers.
pub async fn send_message_with(
    state: &crate::state::AppState,
    chat_id: &str,
    text: &str,
    images: &[crate::execution::runner::Attachment],
    origin: Origin,
) -> Result<i64, String> {
    send_message_inner(state, chat_id, text, None, images, origin, None, false).await
}

/// Sends a message that arrived by relay from another conversation, recording which relay bore it.
///
/// The one caller of `send_message_inner` allowed to pass a relay id: `chain_of` walks
/// `runs.from_relay_id`, and an unrecorded relay would read as a person's turn, resetting the cycle
/// brake. No images: a relay carries plain text (`chat_relays.body`).
pub async fn send_relayed_message(
    state: &crate::state::AppState,
    chat_id: &str,
    text: &str,
    origin: Origin,
    relay_id: i64,
) -> Result<i64, String> {
    send_message_inner(
        state,
        chat_id,
        text,
        None,
        &[],
        origin,
        Some(relay_id),
        false,
    )
    .await
}

/// Sends a relayed message, or keeps it until the destination has a turn free.
///
/// The relay counterpart to `send_or_queue`, built try-then-queue for the same reason: an `is_busy`
/// check first would leave a window where the turn ends and the message queues behind nothing.
///
/// `relay::admit` granting the hop is not the same fact as the destination being free right now.
///
/// `chats::enqueue_relayed`, not `enqueue`: the relay id must travel with the waiting message so
/// `drain_queued` can tell it from a typed one and re-check the brakes before spending the turn.
pub async fn send_relayed_or_queue(
    state: &crate::state::AppState,
    chat_id: &str,
    text: &str,
    origin: Origin,
    relay_id: i64,
) -> Result<Sent, String> {
    match send_relayed_message(state, chat_id, text, origin, relay_id).await {
        Ok(id) => Ok(Sent::Turn(id)),
        Err(refusal) if refusal == TURN_IN_PROGRESS => {
            crate::chats::enqueue_relayed(
                &state.pool,
                chat_id,
                text,
                origin.as_wire(),
                "[]",
                relay_id,
            )
            .await
            .map_err(|error| error.to_string())?;
            Ok(Sent::Queued)
        }
        Err(other) => Err(other),
    }
}

/// The shared body behind `send_message_with` and `send_relayed_message`.
///
/// `relay_id` is written in the same `INSERT INTO runs` that creates the row, never by a later
/// `UPDATE`: in the gap a relay-born run has `from_relay_id IS NULL`, `relay::chain_of` would stop
/// its walk there, and `relay::admits` would see a chain one hop short (permanently, if the
/// second statement failed).
///
/// `force_mcp_only` withholds the machine's tools whatever `tool_policy_for` would answer: for a
/// turn nobody at the keyboard asked for, which keeps its `origin` for all else the origin decides.
#[allow(clippy::too_many_arguments)]
pub(super) async fn send_message_inner(
    state: &crate::state::AppState,
    chat_id: &str,
    text: &str,
    model_text: Option<&str>,
    images: &[crate::execution::runner::Attachment],
    origin: Origin,
    relay_id: Option<i64>,
    force_mcp_only: bool,
) -> Result<i64, String> {
    // What the model reads. `runs.prompt` keeps `text`, the words that were typed.
    let model_text = model_text.unwrap_or(text);
    // Refused before the slot is taken, so a turn nobody can send costs nothing and leaves the
    // conversation answerable.
    check_images(images)?;
    // Held from here on: every early return, error, and dropped future below releases the chat by
    // dropping this, which is why none of them needs a cleanup statement of its own.
    // A warm-up holding the chat is waited out: it lets go in moments, and nothing is answering.
    let slot = ChatSlot::acquire_past_warmup(chat_id)
        .await
        .ok_or(TURN_IN_PROGRESS.to_string())?;
    // Checked with the slot held, so a freeze that lands now is seen by the move's wait (it sees
    // this slot) or by this check, never by neither.
    match crate::chats::transfer::gate(&state.pool, chat_id).await {
        crate::chats::transfer::Gate::Open => {}
        crate::chats::transfer::Gate::Frozen => {
            return Err(crate::chats::transfer::CHAT_FROZEN.to_string());
        }
        crate::chats::transfer::Gate::Moved(to) => {
            return Err(crate::chats::transfer::moved_sentence(&to));
        }
    }

    // Who answers this conversation: the chat's own row, then the origin. Precedence, not a
    // combination: a row is a choice about THIS topic, the origin only a guess about the sender.
    let chosen = crate::chats::brain_of(&state.pool, chat_id)
        .await
        .map_err(|e| e.to_string())?;
    // Whether this chat's brain is `openrouter`. Acted on BEFORE `wants_local` and never falls
    // through: the hosted route is reached only by a `chats` row that says so.
    let wants_hosted = chosen == Some(crate::chats::Brain::OpenRouter);

    // An `openrouter` turn is never handed to the cloud CLI: it goes to the hosted model or is
    // refused (see `NO_HOSTED_MODEL`), since falling through would bill a chat that asked to stay off it.
    if wants_hosted {
        // The pinned model, read inside the branch. Unlike the local branch, a failed read REFUSES
        // rather than silently answering with another model or provider.
        let pinned_model = hosted_pin(&state.pool, chat_id).await?;
        let cost_unknown = state
            .assistants
            .answers_through_gemini(crate::chats::Brain::OpenRouter, pinned_model.as_deref());
        return match state
            .assistants
            .assistant_for(crate::chats::Brain::OpenRouter, pinned_model.as_deref())
        {
            // A hosted turn carries text only; pictures would be silently dropped.
            Ok(_) if !images.is_empty() => Err(IMAGES_NEED_CLOUD.to_string()),
            Ok(assistant) => {
                let mut slot = slot;
                slot.drain_on_release(state);
                spawn_local_turn(
                    state,
                    slot,
                    text.to_string(),
                    model_text.to_string(),
                    assistant,
                    relay_id,
                    origin,
                    "openrouter",
                    cost_unknown,
                )
                .await
            }
            Err(refusal) => Err(refusal.message(crate::chats::Brain::OpenRouter).to_string()),
        };
    }

    let wants_local = match chosen {
        Some(crate::chats::Brain::Local) => true,
        // `OpenRouter` is unreachable in practice: `wants_hosted` above already returned for it.
        // The arm stays only to keep the match exhaustive over `Brain`'s third variant.
        Some(crate::chats::Brain::Cloud) | Some(crate::chats::Brain::OpenRouter) => false,
        None => undeclared_brain_wants_local(origin),
    };
    // Whether local was CHOSEN or merely inferred, which decides the refusal below.
    let local_was_chosen = chosen == Some(crate::chats::Brain::Local);

    if wants_local {
        // The pinned model (see `pinned_model`).
        let pinned_model = pinned_model(state, chat_id).await;
        match state
            .assistants
            .assistant_for(crate::chats::Brain::Local, pinned_model.as_deref())
        {
            // The local route's half of the hosted refusal above, for the same reason.
            Ok(_) if !images.is_empty() => return Err(IMAGES_NEED_CLOUD.to_string()),
            Ok(assistant) => {
                let mut slot = slot;
                slot.drain_on_release(state);
                return spawn_local_turn(
                    state,
                    slot,
                    text.to_string(),
                    model_text.to_string(),
                    assistant,
                    relay_id,
                    origin,
                    "local",
                    false,
                )
                .await;
            }
            // A conversation that SAYS `local` and has no local model refuses; falling through
            // would bill the cloud for a chat meant to stay on the machine. Refused before any row.
            Err(refusal) if local_was_chosen => {
                return Err(refusal.message(crate::chats::Brain::Local).to_string());
            }
            // The origin path keeps going to the cloud: refusing would take the bot off the air.
            Err(_) => {}
        }
    }

    let resume = get_session(&state.pool, chat_id)
        .await
        .map_err(|e| e.to_string())?;
    // Where this conversation runs, and — through `tool_policy_for` — how much it may do there.
    //
    // Read for EVERY turn: the CLI keys transcripts by working directory, so a `--resume` from the
    // wrong place silently starts a new session.
    let cwd = crate::chats::cwd_of(&state.pool, chat_id)
        .await
        .map_err(|e| e.to_string())?;
    // A conversation rooted in a git worktree with no workflow gets one before the policy reads the
    // hook (`chats::seed`). A failure is logged and the turn goes on.
    if let Some(dir) = cwd.clone() {
        let seeded = tokio::task::spawn_blocking(move || {
            crate::chats::seed::seed_if_empty(std::path::Path::new(&dir))
        })
        .await;
        match seeded {
            Ok(Ok(crate::chats::seed::Seeded::Done { copied, hook })) => {
                tracing::info!(
                    chat_id,
                    ?copied,
                    hook,
                    "seeded the workflow into the conversation's worktree"
                );
            }
            Ok(Ok(_)) => {}
            Ok(Err(error)) => {
                tracing::warn!(chat_id, %error, "could not seed the workflow into the conversation's worktree");
            }
            Err(error) => {
                tracing::warn!(chat_id, %error, "the workflow seed did not finish");
            }
        }
    }
    // Reads the conversation's settings file: off the runtime thread, and a join failure reads as
    // "not wired", which is what the sync call answered for a file it could not read.
    let hook_wired = match cwd.clone() {
        Some(dir) => tokio::task::spawn_blocking(move || {
            crate::governance::autopilot::classifier_hook_is_wired(std::path::Path::new(&dir))
        })
        .await
        .unwrap_or(false),
        None => false,
    };
    let tool_policy = if force_mcp_only {
        crate::execution::runner::ToolPolicy::McpOnly
    } else {
        tool_policy_for(
            cwd.as_deref(),
            origin,
            hook_wired,
            // Whether a relay may keep the tools: the first hop out of a typed turn, from a sender
            // that read nothing untrusted. Read as the turn starts, so a queued relay is judged late.
            crate::relay::handover_of(&state.pool, relay_id).await,
        )
    };
    // The configured Telegram doctrine, resolved HERE because `origin` does not survive to the
    // spawned task. `None` for every other origin, so a shell turn never gets a channel-wide doctrine.
    //
    // Voice sits with the shell by decision (somebody at this machine; see `tool_policy_for`), and
    // origins are written out so a new one is a compile error.
    let doctrine = doctrine_for(state, origin);
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    let exe = exe.to_string_lossy().to_string();
    let enabled = crate::chats::mcp_servers::enabled_for_chat(&state.pool, chat_id)
        .await
        .map_err(|e| e.to_string())?;
    let config = build_chat_mcp_config(
        &exe,
        crate::chats::mcp_servers::active_for(tool_policy, &enabled),
    );
    let mcp_path = mcp_config_path(chat_id);
    let written = {
        let path = mcp_path.clone();
        tokio::task::spawn_blocking(move || write_mcp_config(&path, &config)).await
    };
    match written {
        Ok(result) => result.map_err(|e| e.to_string())?,
        Err(error) => return Err(error.to_string()),
    }
    // From here the file is this function's until `spawn_assistant_turn` takes it: a failed INSERT,
    // or a future dropped at any await below, removes it rather than leave it in the temp dir.
    let mcp_file = UnclaimedMcpConfig(Some(mcp_path));

    // The session id is assigned by the daemon and persisted with the row, as `runs::create_run_inner`
    // does: `budget.rs` keys spend on it, and `get_session`'s read-untrusted barrier needs a session
    // to match even if the turn dies before its stream reports one. A continuing chat keeps the
    // session being resumed.
    let session_id = resume.clone().unwrap_or_else(crate::auth::generate_uuid_v4);
    // `chat_id` is the thread: sessions are dropped whenever a turn read third-party text, so
    // `session_id` alone cannot reassemble a conversation.
    //
    // `answered_by` is written at INSERT so a turn cancelled before its first word still says who
    // answered; a literal because every path reaching this line is the CLI.
    //
    // `from_relay_id` is `relay_id` unchanged, in the same statement (see the doc comment).
    //
    // `origin` is written HERE because nothing later can derive it; `relay::admit` reads it to tell
    // a Telegram turn.
    let id = sqlx::query(
        "INSERT INTO runs (prompt, status, mode, session_id, chat_id, answered_by, from_relay_id,
                           origin, created_at)
         VALUES (?, 'running', 'assistant', ?, ?, 'cloud', ?, ?, ?)",
    )
    .bind(text)
    .bind(&session_id)
    .bind(chat_id)
    .bind(relay_id)
    .bind(origin.as_wire())
    .bind(chrono::Utc::now().to_rfc3339())
    .execute(&state.pool)
    .await
    .map_err(|e| e.to_string())?
    .last_insert_rowid();
    // A relay whose sender read third-party text is marked here, before the spawn: `handover_of`
    // only keeps THIS turn `McpOnly`, and an unmarked row would leave a resumable session the next
    // typed turn picks up with full tools. A failed mark ends the run as failed and refuses.
    inherit_relay_taint(&state.pool, id, relay_id).await?;
    crate::chats::stamp_project(&state.pool, id, chat_id).await;
    // A channel conversation sees "working" as soon as its turn exists. A no-op for any other chat.
    crate::channels::replies::turn_started(state, id, chat_id).await;

    // The relay learns which turn answered it, now that the turn has an id to learn.
    //
    // After the INSERT, since the run's id does not exist before it. So this pointer is less
    // trusted than `runs.from_relay_id`: a second write that can fail alone, never to be read by
    // anything security-critical. A warning, not a refusal; the turn is already under way.
    if let Some(relay_id) = relay_id
        && let Err(error) = crate::relay::mark_delivered(&state.pool, relay_id, id).await
    {
        tracing::warn!(%error, id, relay_id, "the relayed turn started but was not stamped onto its relay");
    }

    // Written after the row exists: the turn's id names the files, so identical screenshots never
    // race. A failure is a warning, not a failed turn; only showing them afterwards is lost.
    let kept = {
        let state = state.clone();
        let images = images.to_vec();
        tokio::task::spawn_blocking(move || keep_images(&state, id, &images))
            .await
            .unwrap_or_default()
    };
    if let Err(error) = record_images(&state.pool, id, &kept).await {
        tracing::warn!(%error, id, "the turn was sent but its pictures were not recorded");
    }

    let prompt = model_text.to_string();
    // The conversation so far, for a turn that has no session to hold it.
    //
    // `resume` is `None` on a first turn (nothing to replay) and where a session was deliberately
    // dropped: a turn that read third-party text, a fresh-context request, or a conversation too
    // large for any model window. Those start a new context, and this keeps it from beginning as a
    // stranger. Same as the LOCAL path: the exchanges are read back, and a failed read does not
    // fail the turn.
    let prompt = match &resume {
        Some(_) => prompt,
        None => match rotated_prompt(&state.pool, chat_id, id, &prompt).await {
            // A rotation is waiting: its prefix already carries the summary, so the exchanges are
            // not replayed on top of it. Only the text sent to the CLI changes; `runs.prompt` keeps
            // what the person typed.
            Some(prefixed) => prefixed,
            // A done `/compact` floors the window and its handoff leads the summary.
            None => match super::compaction::replay_window(&state.pool, chat_id).await {
                Ok((handoff, older, tail)) => {
                    // What no longer fits verbatim is summarised, not dropped. Only on a CLI rotation:
                    // the local path replays EVERY turn and must not pay a model call for each.
                    let rolled = rolled_up(state.runner.as_ref(), &older).await;
                    let summary = super::compaction::joined(handoff, rolled);
                    if !tail.is_empty() || summary.is_some() {
                        replayed_after(summary.as_deref(), &tail, &prompt)
                    } else {
                        // Nothing of our own to replay: right for a new conversation, but a chat
                        // picked up from the editor has a past that is not in our runs.
                        match handed_over(&state.pool, chat_id).await {
                            history if !history.is_empty() => replayed(&history, &prompt),
                            _ => prompt,
                        }
                    }
                }
                Err(error) => {
                    tracing::warn!(%error, chat_id, "could not read the conversation to replay it");
                    prompt
                }
            },
        },
    };
    // An undelivered browser-agent reply is said to the model once, in front of this turn's prompt;
    // `runs.prompt` keeps the typed text, so a replay cannot repeat it. A read failure sends no prefix.
    // The bodies include web text, so the turn is marked `read_untrusted` before the spawn; a failed
    // mark sends no prefix.
    //
    // Peek, mark, THEN take: taking stamps the notices consumed, so taking first would lose them
    // when the mark fails. A notice posted between peek and take is taken too, safely (already marked).
    let pending = crate::chats::notices::has_unconsumed(
        &state.pool,
        chat_id,
        crate::chats::notices::KIND_BROWSER_REPLY,
    )
    .await
    .unwrap_or_else(|error| {
        tracing::warn!(%error, chat_id, "could not read the pending browser replies");
        false
    });
    let marked = pending
        && match crate::execution::runs::mark_untrusted_context(&state.pool, id).await {
            Ok(()) => true,
            Err(error) => {
                tracing::warn!(
                    %error,
                    run_id = id,
                    "could not mark a turn carrying browser replies; leaving them for the next turn"
                );
                false
            }
        };
    let prompt = if !marked {
        prompt
    } else {
        match crate::chats::notices::take_unconsumed(
            &state.pool,
            chat_id,
            crate::chats::notices::KIND_BROWSER_REPLY,
            id,
        )
        .await
        {
            Ok(bodies) if !bodies.is_empty() => format!("{}\n\n{prompt}", bodies.join("\n\n")),
            Ok(_) => prompt,
            Err(error) => {
                tracing::warn!(%error, chat_id, "could not read the pending browser replies");
                prompt
            }
        }
    };
    let cwd = cwd.map(std::path::PathBuf::from);

    let mut slot = slot;
    slot.drain_on_release(state);
    spawn_assistant_turn(
        state,
        TurnLaunch {
            id,
            slot,
            text: prompt,
            images: images.to_vec(),
            resume,
            session_id,
            mcp_path: mcp_file.claim(),
            cwd,
            tool_policy,
            doctrine,
            from_channel: matches!(origin, Origin::Channel(_)),
            user_typed: typed_by_person(origin, relay_id, force_mcp_only),
        },
    );
    Ok(id)
}

/// The prompt for a turn that follows an invisible root rotation: the stored rehydration prefix,
/// then the new message. `None` when no rotation is waiting (or it could not be read), so the
/// caller falls back to its ordinary replay.
///
/// A tainted rotation marks the new run `read_untrusted` here, before the turn is spawned, so the
/// hooks see the mark from the first tool call.
async fn rotated_prompt(
    pool: &SqlitePool,
    chat_id: &str,
    run_id: i64,
    prompt: &str,
) -> Option<String> {
    let pending = match rotation::take_pending(pool, chat_id, run_id).await {
        Ok(pending) => pending?,
        Err(error) => {
            tracing::warn!(%error, chat_id, "could not read a pending rotation; replaying instead");
            return None;
        }
    };
    if pending.tainted
        && let Err(error) = crate::execution::runs::mark_untrusted_context(pool, run_id).await
    {
        tracing::warn!(%error, run_id, "could not mark a turn after a tainted rotation");
    }
    Some(rotation::with_prefix(&pending.prefix, prompt))
}

/// A turn's MCP config written to disk and not yet handed to the turn that will remove it.
///
/// Dropped unclaimed — the INSERT failed, or the future was dropped before the turn was spawned —
/// it removes the file, which nothing else would.
struct UnclaimedMcpConfig(Option<std::path::PathBuf>);

impl UnclaimedMcpConfig {
    /// Hands the path to the turn, whose `TurnGuard` removes the file from then on.
    fn claim(mut self) -> std::path::PathBuf {
        self.0.take().unwrap_or_default()
    }
}

impl Drop for UnclaimedMcpConfig {
    fn drop(&mut self) {
        if let Some(path) = self.0.take() {
            let _ = std::fs::remove_file(path);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::assistants::NoAssistants;
    use crate::auth::Token;
    use crate::execution::runner::FakeCommandRunner;
    use crate::state::AppState;
    use std::collections::HashMap;
    use std::sync::Arc;
    use std::time::Duration;

    #[test]
    fn only_a_send_a_person_typed_is_exempt_from_the_spend_brake() {
        for origin in [Origin::Shell, Origin::Voice, Origin::BrowserPanel] {
            assert!(typed_by_person(origin, None, false), "{origin:?} typed");
            assert!(
                !typed_by_person(origin, Some(7), false),
                "{origin:?} relayed"
            );
            assert!(!typed_by_person(origin, None, true), "{origin:?} automated");
        }
        let channel = Origin::Channel(crate::channels::registry::TELEGRAM.id);
        assert!(!typed_by_person(channel, None, false));
    }

    /// A chat id no other test in this process is using: slots are process-global.
    fn a_chat(prefix: &str) -> String {
        static NEXT: std::sync::atomic::AtomicI64 = std::sync::atomic::AtomicI64::new(1);
        format!(
            "{prefix}:{}",
            NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        )
    }

    #[test]
    fn channel_origin_round_trips_through_its_wire_spelling() {
        let origin = Origin::Channel("telegram");
        assert_eq!(origin.as_wire(), "channel:telegram");
        assert_eq!(Origin::from_wire(Some(origin.as_wire())), origin);
    }

    #[test]
    fn an_unknown_channel_spelling_falls_back_to_shell() {
        assert_eq!(Origin::from_wire(Some("channel:nope")), Origin::Shell);
        assert_eq!(Origin::from_wire(Some("channel:")), Origin::Shell);
    }

    #[test]
    fn legacy_telegram_wire_maps_to_the_channel() {
        assert_eq!(
            Origin::from_wire(Some("telegram")),
            Origin::Channel("telegram")
        );
        assert_eq!(Origin::Channel("telegram").as_wire(), "channel:telegram");
    }

    #[test]
    fn is_remote_only_for_telegram_and_channels() {
        assert!(Origin::Channel("telegram").is_remote());
        assert!(!Origin::Shell.is_remote());
        assert!(!Origin::Voice.is_remote());
        assert!(!Origin::BrowserPanel.is_remote());
    }

    #[tokio::test]
    async fn a_channel_turn_without_own_instructions_gets_the_channel_doctrine() {
        use crate::channels::registry::ChannelConfig;
        let mut state = crate::channels::testkit::state().await;
        // No config for the channel: no doctrine.
        assert_eq!(doctrine_for(&state, Origin::Channel("telegram")), None);
        let configs = std::collections::HashMap::from([(
            "telegram",
            ChannelConfig {
                doctrine: Some("answer in one line".to_string()),
                ..ChannelConfig::default()
            },
        )]);
        state.channels =
            std::sync::Arc::new(crate::channels::ChannelsRuntime::with_configs(configs));
        assert_eq!(
            doctrine_for(&state, Origin::Channel("telegram")),
            Some("answer in one line".to_string())
        );
        assert_eq!(doctrine_for(&state, Origin::Shell), None);
    }

    #[test]
    fn a_channel_turn_never_gets_the_unrestricted_tool_policy() {
        use crate::execution::runner::ToolPolicy;
        use crate::relay::Handover;
        assert_eq!(
            super::super::turn::tool_policy_for(
                Some("."),
                Origin::Channel("telegram"),
                true,
                Handover::Typed
            ),
            ToolPolicy::McpOnly
        );
    }

    #[test]
    fn an_undeclared_local_scope_is_remote_for_a_channel_origin() {
        assert!(undeclared_brain_wants_local(Origin::Channel("telegram")));
        assert!(!undeclared_brain_wants_local(Origin::Shell));
    }

    async fn test_state() -> AppState {
        AppState {
            startup_config: Default::default(),
            token: Token("t".into()),
            pool: crate::testdb::fresh_pool().await,
            channels: Default::default(),
            runner: Arc::new(FakeCommandRunner::default()),
            triage_runner: None,
            local_triage_disabled: None,
            utility_model: None,
            assistants: Arc::new(NoAssistants),
            run_handles: Arc::new(Mutex::new(HashMap::new())),
            run_messages: Arc::new(Mutex::new(HashMap::new())),
            run_tails: Default::default(),
            fleet: Default::default(),
            turns: Default::default(),
            files_root: None,
            files_trash: None,
            workflow_library: None,
            machine_config_root: None,
            secrets: std::sync::Arc::new(crate::secrets::InMemorySecrets::default()),
            email: std::sync::Arc::new(crate::state::EmailRuntime::default()),
            voice: std::sync::Arc::new(crate::integrations::voice::VoiceRuntime::default()),
            browser: std::sync::Arc::new(crate::browser::BrowserRuntime::disabled()),
            github: std::sync::Arc::new(crate::integrations::github::GithubRuntime::default()),
            web: std::sync::Arc::new(crate::integrations::web::WebRuntime::disabled()),
            quota: std::sync::Arc::new(crate::quota::QuotaRuntime::disabled()),
            judge: std::sync::Arc::new(crate::judge::JudgeRuntime::disabled()),
            calendar: std::sync::Arc::new(crate::integrations::calendar::CalendarRuntime::default()),
            council: std::sync::Arc::new(crate::council::CouncilRuntime::default()),
            progress_timeout: crate::state::DEFAULT_PROGRESS_TIMEOUT,
            run_timeout: crate::state::DEFAULT_RUN_TIMEOUT,
        }
    }

    /// The prompts of a chat's assistant turns, oldest first, polled until there are `at_least`.
    async fn prompts_of(pool: &SqlitePool, chat: &str, at_least: usize) -> Vec<String> {
        let mut asked = Vec::new();
        // Hang guard only: a loaded machine can starve the task for a long while.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
        while std::time::Instant::now() < deadline {
            asked = sqlx::query_scalar(
                "SELECT prompt FROM runs WHERE chat_id = ? AND mode = 'assistant' ORDER BY id",
            )
            .bind(chat)
            .fetch_all(pool)
            .await
            .unwrap();
            if asked.len() >= at_least {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        asked
    }

    async fn waiting_texts(pool: &SqlitePool, chat: &str) -> Vec<String> {
        crate::chats::queued(pool, chat)
            .await
            .unwrap()
            .into_iter()
            .map(|message| message.text)
            .collect()
    }

    /// Waits until the run has left `running` AND its chat's slot is free. The turn task writes the
    /// terminal status first and drops its `ChatSlot` only when the task ends, so a test that sends
    /// again right after the status flips can still meet "a turn is already in progress". The chat
    /// is read off the row, so no call site can forget to wait for it.
    async fn settled(pool: &SqlitePool, id: i64) {
        // Hang guard only: a loaded machine can starve the task for a long while.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
        while std::time::Instant::now() < deadline {
            let row: (String, Option<String>) =
                sqlx::query_as("SELECT status, chat_id FROM runs WHERE id = ?")
                    .bind(id)
                    .fetch_one(pool)
                    .await
                    .unwrap();
            if row.0 != "running" {
                // The row settles before the turn drops its chat slot, so a next send straight
                // after this returns can still see "a turn is already in progress". Wait for the
                // slot too, bounded and silent: a test may hold the slot itself on purpose.
                if let Some(chat) = row.1 {
                    // Hang guard only: a loaded machine can starve the task for a long while.
                    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
                    while std::time::Instant::now() < deadline {
                        if !is_busy(&chat) {
                            break;
                        }
                        tokio::time::sleep(Duration::from_millis(10)).await;
                    }
                }
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("turn {id} never settled");
    }

    // --- Hosted pin read, Gemini routing and cost ---

    /// What a loopback provider stub saw: the `Authorization` header and the JSON body.
    type Seen = Arc<std::sync::Mutex<Vec<(Option<String>, serde_json::Value)>>>;

    /// A loopback `/chat/completions` that records every request and answers `ok`.
    async fn provider_stub() -> (String, Seen) {
        let seen: Seen = Arc::new(std::sync::Mutex::new(Vec::new()));
        let recorded = seen.clone();
        let app = axum::Router::new().route(
            "/chat/completions",
            axum::routing::post(
                move |headers: axum::http::HeaderMap,
                      axum::Json(body): axum::Json<serde_json::Value>| {
                    let recorded = recorded.clone();
                    async move {
                        let auth = headers
                            .get("authorization")
                            .and_then(|value| value.to_str().ok())
                            .map(str::to_string);
                        recorded.lock().unwrap().push((auth, body));
                        axum::Json(serde_json::json!({
                            "choices": [{ "message": { "content": "ok" } }]
                        }))
                    }
                },
            ),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        (format!("http://{address}"), seen)
    }

    /// Sends one message to an `openrouter`-brain chat pinned to `pin`, with both providers' keys
    /// stored and both bases on local stubs. Returns the finished run's `cost_usd` and what each
    /// stub saw.
    async fn hosted_turn_with_both_keys(pin: &str) -> (Option<f64>, Seen, Seen) {
        hosted_turn("anthropic/claude-sonnet-4.5", Some(pin)).await
    }

    /// [`hosted_turn_with_both_keys`] with the route's default model configurable and the pin
    /// optional (`None` leaves the chat unpinned).
    async fn hosted_turn(default_model: &str, pin: Option<&str>) -> (Option<f64>, Seen, Seen) {
        let (openrouter_base, openrouter_seen) = provider_stub().await;
        let (gemini_base, gemini_seen) = provider_stub().await;
        let mut state = test_state().await;
        state.assistants = Arc::new(
            crate::assistants::ConfiguredAssistants::new(
                None,
                Some(default_model.to_string()),
                Some("openrouter-key".to_string()),
                "http://127.0.0.1:8791".to_string(),
                "token".to_string(),
                state.pool.clone(),
                crate::execution::runner::OLLAMA_BASE_URL.to_string(),
            )
            .with_gemini_key(Some("google-key".to_string()))
            .with_hosted_base_url(openrouter_base)
            .with_gemini_base_url(gemini_base),
        );
        let chat = crate::chats::create(&state.pool, crate::chats::Brain::OpenRouter, None)
            .await
            .unwrap();
        if let Some(pin) = pin {
            crate::chats::set_model(&state.pool, &chat, Some(pin))
                .await
                .unwrap();
        }

        let sent = send_message_with(&state, &chat, "hello", &[], Origin::Shell).await;

        let id = sent.expect("a free hosted chat starts a turn");
        settled(&state.pool, id).await;
        let (status, cost): (String, Option<f64>) =
            sqlx::query_as("SELECT status, cost_usd FROM runs WHERE id = ?")
                .bind(id)
                .fetch_one(&state.pool)
                .await
                .unwrap();
        assert_eq!(
            status, "completed",
            "the stub answered, so the turn completed"
        );
        (cost, openrouter_seen, gemini_seen)
    }

    /// An unpinned chat whose route default is a `gemini-api/` model goes to Google and
    /// records an unknown cost.
    #[tokio::test]
    async fn a_gemini_default_model_with_no_pin_records_unknown_cost() {
        let (cost, openrouter_seen, gemini_seen) = hosted_turn("gemini-api/x", None).await;

        {
            let seen = gemini_seen.lock().unwrap();
            assert_eq!(seen.len(), 1, "Google got the request: {seen:?}");
            assert_eq!(seen[0].0.as_deref(), Some("Bearer google-key"));
        }
        assert!(
            openrouter_seen.lock().unwrap().is_empty(),
            "a gemini-api default must never reach OpenRouter"
        );
        assert_eq!(cost, None, "Google's price is unknown, not free");
    }

    /// Through `send_message_with`: only the pin read (`chats::answering`) fails, while
    /// `brain_of` succeeds, so the refusal comes from the pin read alone. The turn starts no run
    /// and the chat's slot is left free.
    #[tokio::test]
    async fn a_failed_pin_read_refuses_the_turn_through_send() {
        let mut state = test_state().await;
        state.assistants = Arc::new(crate::assistants::ConfiguredAssistants::new(
            None,
            Some("anthropic/claude-sonnet-4.5".to_string()),
            Some("openrouter-key".to_string()),
            "http://127.0.0.1:8791".to_string(),
            "token".to_string(),
            state.pool.clone(),
            crate::execution::runner::OLLAMA_BASE_URL.to_string(),
        ));
        let chat = crate::chats::create(&state.pool, crate::chats::Brain::OpenRouter, None)
            .await
            .unwrap();
        // `brain_of` reads only `brain`; `answering` also reads `context_window`.
        sqlx::query("ALTER TABLE chats DROP COLUMN context_window")
            .execute(&state.pool)
            .await
            .unwrap();
        let runs_before: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM runs")
            .fetch_one(&state.pool)
            .await
            .unwrap();

        let sent = send_message_with(&state, &chat, "hello", &[], Origin::Shell).await;

        assert!(sent.is_err(), "an unreadable pin refuses the turn");
        let runs_after: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM runs")
            .fetch_one(&state.pool)
            .await
            .unwrap();
        assert_eq!(runs_before, runs_after, "no run was started");
        // A held slot would turn the next send into `Ok(Queued)`; a free slot reaches the pin read
        // again and is refused the same way.
        let again = send_message_with(&state, &chat, "again", &[], Origin::Shell).await;
        assert!(again.is_err(), "the slot was released: {again:?}");
    }

    /// A hosted turn whose pin cannot be read is refused rather than answered by the route's
    /// default model. On a closed pool the read fails. (Does not cover the `send_message_with`
    /// path; see `a_failed_pin_read_refuses_the_turn_through_send`.)
    #[tokio::test]
    async fn a_failed_pin_read_on_a_hosted_chat_is_refused() {
        let pool = crate::testdb::fresh_pool().await;
        pool.close().await;

        let pin = hosted_pin(&pool, "any-chat").await;

        assert!(
            pin.is_err(),
            "a failed read must not become `None`: {pin:?}"
        );
    }

    /// A `gemini-api/` pin on an `openrouter`-brain chat goes to Google with the Google key,
    /// never to OpenRouter, and its cost is unknown (NULL), not zero.
    #[tokio::test]
    async fn a_gemini_pinned_chat_reaches_google_and_records_unknown_cost() {
        let (cost, openrouter_seen, gemini_seen) = hosted_turn_with_both_keys("gemini-api/x").await;

        {
            let seen = gemini_seen.lock().unwrap();
            assert_eq!(
                seen.len(),
                1,
                "exactly one request reached Google: {seen:?}"
            );
            assert_eq!(seen[0].0.as_deref(), Some("Bearer google-key"));
        }
        assert!(
            openrouter_seen.lock().unwrap().is_empty(),
            "a gemini-api pin must never reach OpenRouter"
        );
        assert_eq!(cost, None, "Google's price is unknown, not free");
    }

    /// Guard for existing behaviour (allowed to pass today): an OpenRouter turn still records a
    /// cost of 0, and goes to OpenRouter with the OpenRouter key.
    #[tokio::test]
    async fn an_openrouter_chats_turn_still_records_zero_cost() {
        let (cost, openrouter_seen, gemini_seen) =
            hosted_turn_with_both_keys("openai/gpt-5.6").await;

        {
            let seen = openrouter_seen.lock().unwrap();
            assert_eq!(seen.len(), 1, "{seen:?}");
            assert_eq!(seen[0].0.as_deref(), Some("Bearer openrouter-key"));
        }
        assert!(gemini_seen.lock().unwrap().is_empty());
        assert_eq!(cost, Some(0.0));
    }

    /// A browser agent's reply that could not be delivered reaches the mother's NEXT turn: once,
    /// in front of what the person typed, and only the `browser_reply` kind. `runs.prompt` keeps
    /// the typed words, so a later replay of the history cannot repeat the notice.
    #[tokio::test]
    async fn a_pending_browser_reply_notice_prefixes_the_parents_next_turn_exactly_once() {
        let fake = Arc::new(FakeCommandRunner::default());
        let state = AppState {
            runner: fake.clone(),
            ..test_state().await
        };
        let chat = a_chat("browser-reply-parent");
        let refused = "Not delivered (owner_away): [browser agent · Hotels] Found three hotels.";
        let notice_id = crate::chats::notices::post_system(
            &state.pool,
            &chat,
            crate::chats::notices::KIND_BROWSER_REPLY,
            0,
            refused,
        )
        .await
        .unwrap();
        crate::chats::notices::post_system(
            &state.pool,
            &chat,
            crate::chats::notices::KIND_RESTART,
            0,
            crate::chats::notices::RESTART_NOTICE,
        )
        .await
        .unwrap();

        let first = send_message(&state, &chat, "what next?", Origin::Shell)
            .await
            .unwrap();
        settled(&state.pool, first).await;

        let handed = fake.last_prompt.lock().unwrap().clone().unwrap_or_default();
        assert!(
            handed.contains(refused),
            "the notice did not reach the turn: {handed:?}"
        );
        assert!(handed.contains("what next?"), "{handed:?}");
        assert!(
            handed.find(refused) < handed.find("what next?"),
            "the notice comes before the typed words: {handed:?}"
        );
        assert!(
            !handed.contains(crate::chats::notices::RESTART_NOTICE),
            "only browser_reply notices reach the model: {handed:?}"
        );
        let stored: String = sqlx::query_scalar("SELECT prompt FROM runs WHERE id = ?")
            .bind(first)
            .fetch_one(&state.pool)
            .await
            .unwrap();
        assert_eq!(
            stored, "what next?",
            "runs.prompt keeps what the person typed"
        );
        let consumed: Option<i64> =
            sqlx::query_scalar("SELECT consumed_by_run FROM chat_notices WHERE id = ?")
                .bind(notice_id)
                .fetch_one(&state.pool)
                .await
                .unwrap();
        assert_eq!(
            consumed,
            Some(first),
            "the notice names the turn that saw it"
        );
        let marked: i64 = sqlx::query_scalar("SELECT read_untrusted FROM runs WHERE id = ?")
            .bind(first)
            .fetch_one(&state.pool)
            .await
            .unwrap();
        assert_eq!(
            marked, 1,
            "a turn handed a browser agent's reply has read untrusted text"
        );

        *fake.last_prompt.lock().unwrap() = None;
        fake.later_turns.lock().unwrap().clear();
        let second = send_message(&state, &chat, "and then?", Origin::Shell)
            .await
            .unwrap();
        settled(&state.pool, second).await;

        let mut handed_again: Vec<String> =
            fake.last_prompt.lock().unwrap().iter().cloned().collect();
        handed_again.extend(
            fake.later_turns
                .lock()
                .unwrap()
                .iter()
                .map(|turn| turn.text.clone()),
        );
        assert!(
            handed_again.iter().any(|text| text.contains("and then?")),
            "the second turn was never handed over: {handed_again:?}"
        );
        assert!(
            handed_again.iter().all(|text| !text.contains(refused)),
            "a consumed notice reached a second turn: {handed_again:?}"
        );
        crate::assistant::evict_live(&chat);
    }

    /// A turn whose `read_untrusted` mark cannot be written is handed no browser reply AND takes
    /// none: the notice stays unconsumed for the next turn instead of being stamped consumed by a
    /// turn that never saw it.
    #[tokio::test]
    async fn a_browser_reply_notice_outlives_a_turn_whose_mark_failed() {
        let fake = Arc::new(FakeCommandRunner::default());
        let state = AppState {
            runner: fake.clone(),
            ..test_state().await
        };
        let chat = a_chat("browser-reply-unmarkable");
        let refused = "Not delivered (owner_away): [browser agent · Flights] Two flights found.";
        let notice_id = crate::chats::notices::post_system(
            &state.pool,
            &chat,
            crate::chats::notices::KIND_BROWSER_REPLY,
            0,
            refused,
        )
        .await
        .unwrap();
        sqlx::query(
            "CREATE TRIGGER refuse_untrusted_marks BEFORE UPDATE OF read_untrusted ON runs
             BEGIN SELECT RAISE(ABORT, 'marks refused for this test'); END",
        )
        .execute(&state.pool)
        .await
        .unwrap();

        let first = send_message(&state, &chat, "what next?", Origin::Shell)
            .await
            .unwrap();
        settled(&state.pool, first).await;

        let handed = fake.last_prompt.lock().unwrap().clone().unwrap_or_default();
        assert!(handed.contains("what next?"), "{handed:?}");
        assert!(
            !handed.contains(refused),
            "an unmarked turn was handed a browser reply: {handed:?}"
        );
        let consumed: Option<i64> =
            sqlx::query_scalar("SELECT consumed_by_run FROM chat_notices WHERE id = ?")
                .bind(notice_id)
                .fetch_one(&state.pool)
                .await
                .unwrap();
        assert_eq!(
            consumed, None,
            "the notice waits for a turn that can be marked"
        );
        crate::assistant::evict_live(&chat);
    }

    /// A state whose `telegram` channel has a routing row and was launched, so its turns are acked.
    async fn live_channel_state() -> AppState {
        let state = crate::channels::testkit::state().await;
        {
            // Dropped before anything else uses the pool: the test pool has a single connection.
            let mut conn = state.pool.acquire().await.unwrap();
            crate::channels::routing::seed(&mut conn, "telegram")
                .await
                .unwrap();
        }
        state
            .channels
            .presence
            .set_launched("telegram", chrono::Utc::now());
        state
    }

    /// `(run_id, acked)` of every registered turn, oldest first.
    async fn acked_turns(pool: &SqlitePool) -> Vec<(i64, bool)> {
        sqlx::query_as::<_, (i64, bool)>(
            "SELECT run_id, acked_at IS NOT NULL FROM channel_turn_replies ORDER BY run_id",
        )
        .fetch_all(pool)
        .await
        .unwrap()
    }

    async fn outbox_count(pool: &SqlitePool) -> i64 {
        sqlx::query_scalar("SELECT COUNT(*) FROM channel_outbox")
            .fetch_one(pool)
            .await
            .unwrap()
    }

    /// The ack is written by the time `send_message` returns, i.e. before the turn body has had a
    /// chance to do anything.
    #[tokio::test]
    async fn a_channel_turn_is_acked_before_the_body_runs() {
        let state = live_channel_state().await;
        let chat = a_chat("telegram");

        let id = send_message(&state, &chat, "hello", Origin::Shell)
            .await
            .unwrap();

        assert_eq!(acked_turns(&state.pool).await, vec![(id, true)]);
        let subject: Vec<Option<String>> =
            sqlx::query_scalar("SELECT subject FROM channel_outbox ORDER BY id")
                .fetch_all(&state.pool)
                .await
                .unwrap();
        assert_eq!(subject, vec![Some(format!("run:{id}"))]);
    }

    #[tokio::test]
    async fn a_telegram_turn_without_a_live_channel_writes_nothing_to_the_hub() {
        // Routing row seeded but the channel never launched: not live.
        let state = crate::channels::testkit::state().await;
        {
            let mut conn = state.pool.acquire().await.unwrap();
            crate::channels::routing::seed(&mut conn, "telegram")
                .await
                .unwrap();
        }
        let chat = a_chat("telegram");
        send_message(&state, &chat, "hello", Origin::Shell)
            .await
            .unwrap();
        // The v1 Telegram spelling has no `telegram:` prefix and is never a channel conversation.
        send_message(
            &state,
            &a_chat("-100200"),
            "hello",
            Origin::Channel("telegram"),
        )
        .await
        .unwrap();

        assert!(acked_turns(&state.pool).await.is_empty());
        assert_eq!(outbox_count(&state.pool).await, 0);
    }

    /// A queued turn that leaves the queue through `drain_inner` reaches `send_message` and gets
    /// exactly one ack.
    #[tokio::test]
    async fn a_drained_channel_turn_is_acked_once() {
        let state = live_channel_state().await;
        let chat = a_chat("telegram");
        crate::chats::enqueue(&state.pool, &chat, "waited", "shell", "[]")
            .await
            .unwrap();

        drain_queued(&state, &chat).await;

        let runs: Vec<i64> =
            sqlx::query_scalar("SELECT id FROM runs WHERE chat_id = ? AND mode = 'assistant'")
                .bind(&chat)
                .fetch_all(&state.pool)
                .await
                .unwrap();
        assert_eq!(runs.len(), 1, "the queued message was not sent");
        assert_eq!(acked_turns(&state.pool).await, vec![(runs[0], true)]);
        assert_eq!(outbox_count(&state.pool).await, 1);
    }

    /// Any released slot that was armed sends what waited, in a task of its own.
    #[tokio::test]
    async fn a_released_slot_sends_what_waited_in_its_own_task() {
        let state = test_state().await;
        let chat = a_chat("released");
        crate::chats::enqueue(&state.pool, &chat, "waited for the slot", "shell", "[]")
            .await
            .unwrap();

        let mut slot = ChatSlot::acquire(&chat).expect("the chat should have been free");
        slot.drain_on_release(&state);
        assert!(is_busy(&chat));
        drop(slot);

        let asked = prompts_of(&state.pool, &chat, 1).await;
        assert_eq!(asked.len(), 1, "what waited was never sent: {asked:?}");
        assert!(asked[0].contains("waited for the slot"), "{asked:?}");
        assert!(waiting_texts(&state.pool, &chat).await.is_empty());
    }

    /// A message a person typed that the drain cannot send is not lost: it goes back to the front,
    /// the queue is held and a notice says so.
    #[tokio::test]
    async fn a_waiting_message_that_cannot_be_sent_goes_back_to_the_front() {
        let state = test_state().await;
        // A local chat on a machine with no local model: `send_message_with` refuses it.
        let chat = crate::chats::create(&state.pool, crate::chats::Brain::Local, None)
            .await
            .unwrap();
        crate::chats::enqueue(&state.pool, &chat, "first", "shell", "[]")
            .await
            .unwrap();
        crate::chats::enqueue(&state.pool, &chat, "second", "shell", "[]")
            .await
            .unwrap();
        let before: Vec<(i64, String)> = crate::chats::queued(&state.pool, &chat)
            .await
            .unwrap()
            .into_iter()
            .map(|message| (message.id, message.text))
            .collect();

        drain_queued(&state, &chat).await;

        let after: Vec<(i64, String)> = crate::chats::queued(&state.pool, &chat)
            .await
            .unwrap()
            .into_iter()
            .map(|message| (message.id, message.text))
            .collect();
        assert_eq!(
            after, before,
            "the refused message must keep its place and id"
        );
        assert!(
            queue_is_held(&chat),
            "a failing queue is held, not retried in a loop"
        );
        let notices = crate::chats::notices::for_chat(&state.pool, &chat)
            .await
            .unwrap();
        assert!(
            notices
                .iter()
                .any(|notice| notice.body.contains("could not be sent")
                    && notice.body.contains(NO_LOCAL_MODEL)),
            "{notices:?}"
        );
        release_queue(&chat);
    }

    /// A message put back on `TURN_IN_PROGRESS` after the slot's holder already released — so the
    /// holder's own drain found the queue empty — is still sent, not stranded.
    #[tokio::test]
    async fn a_put_back_whose_holder_already_released_is_still_sent() {
        let state = test_state().await;
        let chat = a_chat("put-back-race");
        assert!(!is_busy(&chat), "the holder has already released");

        put_back_refused(
            &state,
            &chat,
            &crate::chats::Queued {
                id: 4242,
                text: "lost the race".to_string(),
                origin: Some("shell".to_string()),
                images: Some("[]".to_string()),
                relay_id: None,
                model_text: None,
                created_at: "2026-01-01T00:00:00Z".to_string(),
            },
            TURN_IN_PROGRESS,
            true,
        )
        .await;

        let asked = prompts_of(&state.pool, &chat, 1).await;
        assert_eq!(
            asked.len(),
            1,
            "the restored row was never drained: {asked:?}"
        );
        assert!(asked[0].contains("lost the race"), "{asked:?}");
        assert!(waiting_texts(&state.pool, &chat).await.is_empty());
        assert!(
            !queue_is_held(&chat),
            "a lost race is not a failure: the queue is not held"
        );
    }

    /// Queues left waiting by a previous daemon are drained once at start-up, held ones excepted.
    #[tokio::test]
    async fn waiting_queues_are_drained_once_at_startup() {
        let state = test_state().await;
        let idle = a_chat("startup-idle");
        let other = a_chat("startup-other");
        let held = a_chat("startup-held");
        for (chat, text) in [
            (&idle, "idle words"),
            (&other, "other words"),
            (&held, "held words"),
        ] {
            crate::chats::enqueue(&state.pool, chat, text, "shell", "[]")
                .await
                .unwrap();
        }
        hold_queue(&held);

        drain_waiting_queues(state.clone()).await;

        let idle_asked = prompts_of(&state.pool, &idle, 1).await;
        let other_asked = prompts_of(&state.pool, &other, 1).await;
        assert!(
            idle_asked.iter().any(|p| p.contains("idle words")),
            "{idle_asked:?}"
        );
        assert!(
            other_asked.iter().any(|p| p.contains("other words")),
            "{other_asked:?}"
        );
        assert_eq!(
            waiting_texts(&state.pool, &held).await,
            vec!["held words".to_string()]
        );
        release_queue(&held);
    }

    /// Queues `texts` in `chat` and answers their ids, oldest first.
    async fn queue_of(state: &AppState, chat: &str, texts: &[&str]) -> Vec<i64> {
        for text in texts {
            crate::chats::enqueue(&state.pool, chat, text, "shell", "[]")
                .await
                .unwrap();
        }
        let waiting = crate::chats::queued(&state.pool, chat).await.unwrap();
        waiting.into_iter().map(|message| message.id).collect()
    }

    #[tokio::test]
    async fn saying_a_queued_message_into_a_running_turn_takes_only_that_one() {
        let state = test_state().await;
        let chat = a_chat("say-queued-steer");
        let ids = queue_of(&state, &chat, &["one", "two", "three"]).await;
        let mode = crate::chats::permission_mode_of(&state.pool, &chat)
            .await
            .unwrap();
        sqlx::query(
            "INSERT INTO runs (prompt, status, mode, chat_id, permission_mode, created_at)
             VALUES ('slow', 'running', 'assistant', ?, ?, ?)",
        )
        .bind(&chat)
        .bind(mode.as_str())
        .bind(chrono::Utc::now().to_rfc3339())
        .execute(&state.pool)
        .await
        .unwrap();
        let (tx, mut rx) =
            tokio::sync::mpsc::unbounded_channel::<crate::execution::runner::LaterTurn>();
        let _guard = SteerGuard::open(&chat, &tx);

        let said = say_queued_now(&state, &chat, ids[1]).await;

        assert!(matches!(said, Ok(Some(SaidNow::Injected))), "{said:?}");
        assert_eq!(rx.try_recv().expect("the line was written").text, "two");
        assert_eq!(waiting_texts(&state.pool, &chat).await, ["one", "three"]);
        let recorded: Vec<String> =
            sqlx::query_scalar("SELECT text FROM chat_said_now WHERE chat_id = ?")
                .bind(&chat)
                .fetch_all(&state.pool)
                .await
                .unwrap();
        assert_eq!(recorded, ["two"]);
    }

    #[tokio::test]
    async fn saying_a_message_of_a_held_queue_sends_it_and_lets_the_rest_drain() {
        let state = test_state().await;
        let chat = a_chat("say-queued-held");
        let ids = queue_of(&state, &chat, &["one", "two", "three"]).await;
        hold_queue(&chat);

        let said = say_queued_now(&state, &chat, ids[1]).await;

        assert!(
            matches!(said, Ok(Some(SaidNow::Sent(Sent::Turn(_))))),
            "{said:?}"
        );
        assert!(!queue_is_held(&chat));
        let asked = prompts_of(&state.pool, &chat, 3).await;
        assert_eq!(asked.len(), 3, "{asked:?}");
        for (prompt, word) in asked.iter().zip(["two", "one", "three"]) {
            assert!(prompt.contains(word), "{asked:?}");
        }
    }

    #[tokio::test]
    async fn a_queued_message_that_cannot_be_sent_goes_back_under_its_id() {
        let state = test_state().await;
        // A chat that says `local` on a daemon with no local model is refused before any row.
        let chat = crate::chats::create(&state.pool, crate::chats::Brain::Local, None)
            .await
            .unwrap();
        let ids = queue_of(&state, &chat, &["one", "two"]).await;
        hold_queue(&chat);

        let said = say_queued_now(&state, &chat, ids[1]).await;

        assert!(said.is_err(), "{said:?}");
        assert!(queue_is_held(&chat), "a failed send leaves the hold");
        let waiting = crate::chats::queued(&state.pool, &chat).await.unwrap();
        let back: Vec<(i64, String)> = waiting.into_iter().map(|m| (m.id, m.text)).collect();
        assert_eq!(
            back,
            [(ids[0], "one".to_string()), (ids[1], "two".to_string())]
        );
        release_queue(&chat);
    }

    /// A queued automatic resume is not sent into a chat whose newest turn was stopped, or whose
    /// queue is held: the drain's own rules apply to it like to any waiting message.
    #[tokio::test]
    async fn a_cancelled_or_held_chat_is_not_resumed() {
        let state = test_state().await;
        let cancelled = a_chat("resume-cancelled");
        let held = a_chat("resume-held");
        for chat in [&cancelled, &held] {
            crate::chats::enqueue(
                &state.pool,
                chat,
                crate::chats::auto_resume::AUTO_RESUME_TEXT,
                "shell",
                "[]",
            )
            .await
            .unwrap();
        }
        sqlx::query(
            "INSERT INTO runs (prompt, status, mode, chat_id, created_at)
             VALUES ('p', 'cancelled', 'assistant', ?, ?)",
        )
        .bind(&cancelled)
        .bind(chrono::Utc::now().to_rfc3339())
        .execute(&state.pool)
        .await
        .unwrap();
        hold_queue(&held);

        drain_queued(&state, &cancelled).await;
        drain_queued(&state, &held).await;

        assert_eq!(waiting_texts(&state.pool, &cancelled).await.len(), 1);
        assert_eq!(waiting_texts(&state.pool, &held).await.len(), 1);
        release_queue(&held);
    }

    /// A new message does not jump over the ones already waiting, even when the chat is free.
    #[tokio::test]
    async fn a_new_message_waits_behind_what_is_already_waiting() {
        let state = test_state().await;
        let chat = a_chat("behind");
        crate::chats::enqueue(&state.pool, &chat, "older", "shell", "[]")
            .await
            .unwrap();

        let outcome = send_or_queue(&state, &chat, "newer", &[], Origin::Shell).await;

        assert_eq!(outcome, Ok(Sent::Queued));
        let asked = prompts_of(&state.pool, &chat, 1).await;
        assert!(
            asked[0].contains("older"),
            "the oldest message goes first: {asked:?}"
        );
    }

    /// After Stop the queue stays put until the person sends again.
    #[tokio::test]
    async fn after_a_stop_what_waited_stays_waiting() {
        let fake = Arc::new(FakeCommandRunner::default());
        let mut state = test_state().await;
        state.runner = fake.clone();
        let chat = a_chat("stopped");
        // A conversation with no directory of its own keeps no process, so Stop takes the kill path.
        sqlx::query("INSERT INTO chats (chat_id, brain, created_at) VALUES (?, 'cloud', ?)")
            .bind(&chat)
            .bind("2026-01-01T00:00:00Z")
            .execute(&state.pool)
            .await
            .unwrap();
        *fake.delay.lock().unwrap() = Some(Duration::from_secs(30));
        let turn = send_message(&state, &chat, "slow one", Origin::Shell)
            .await
            .unwrap();
        // Hang guard only: a loaded machine can starve the task for a long while.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
        while std::time::Instant::now() < deadline {
            if state
                .run_handles
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .contains_key(&turn)
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let outcome = send_or_queue(&state, &chat, "behind the slow one", &[], Origin::Shell).await;
        assert_eq!(outcome, Ok(Sent::Queued));

        let stopped = stop_turn_within(&state, turn, Duration::from_millis(50)).await;

        assert_eq!(stopped, Stopped::Killed);
        settled(&state.pool, turn).await;
        tokio::time::sleep(Duration::from_millis(400)).await;
        assert_eq!(
            waiting_texts(&state.pool, &chat).await,
            vec!["behind the slow one".to_string()],
            "Stop must not start what waited"
        );
        assert_eq!(prompts_of(&state.pool, &chat, 1).await.len(), 1);
        assert!(queue_is_held(&chat));
        release_queue(&chat);
    }

    /// `(id, subject, text)` of every outbox row, oldest first.
    async fn outbox_lines(pool: &SqlitePool) -> Vec<(i64, Option<String>, String)> {
        let rows: Vec<(i64, Option<String>, String)> =
            sqlx::query_as("SELECT id, subject, payload FROM channel_outbox ORDER BY id")
                .fetch_all(pool)
                .await
                .unwrap();
        rows.into_iter()
            .map(|(id, subject, payload)| {
                let payload: serde_json::Value = serde_json::from_str(&payload).unwrap();
                let text = payload["parts"][0]["text"]
                    .as_str()
                    .unwrap_or_default()
                    .to_string();
                (id, subject, text)
            })
            .collect()
    }

    async fn pause_marks(pool: &SqlitePool) -> i64 {
        sqlx::query_scalar("SELECT COUNT(*) FROM channel_queue_pause_marks")
            .fetch_one(pool)
            .await
            .unwrap()
    }

    /// A live channel conversation with a slow turn running in it, as `(state, chat, turn)`.
    async fn slow_channel_turn() -> (AppState, String, i64) {
        let fake = Arc::new(FakeCommandRunner::default());
        let mut state = live_channel_state().await;
        state.runner = fake.clone();
        let chat = a_chat("telegram");
        // No directory of its own keeps no process, so Stop takes the kill path.
        sqlx::query("INSERT INTO chats (chat_id, brain, created_at) VALUES (?, 'cloud', ?)")
            .bind(&chat)
            .bind("2026-01-01T00:00:00Z")
            .execute(&state.pool)
            .await
            .unwrap();
        *fake.delay.lock().unwrap() = Some(Duration::from_secs(30));
        let turn = send_message(&state, &chat, "slow one", Origin::Shell)
            .await
            .unwrap();
        // Hang guard only: a loaded machine can starve the task for a long while.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
        while std::time::Instant::now() < deadline {
            if state
                .run_handles
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .contains_key(&turn)
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        (state, chat, turn)
    }

    /// The text a pause announcement carries for the messages now waiting in `chat`.
    async fn pause_text(state: &AppState, chat: &str) -> String {
        crate::channels::replies::queue_paused_text(&state.pool, chat)
            .await
            .unwrap()
            .expect("something should be waiting")
    }

    /// A cancelled assistant turn, so the drain reads the conversation as stopped.
    async fn cancelled_turn_in(pool: &SqlitePool, chat: &str) {
        sqlx::query(
            "INSERT INTO runs (prompt, status, mode, chat_id, created_at)
             VALUES ('stopped', 'cancelled', 'assistant', ?, '2026-08-09T00:00:00Z')",
        )
        .bind(chat)
        .execute(pool)
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn put_back_refused_posts_notice_and_announces_pause_for_channel_chats() {
        let state = live_channel_state().await;
        let chat = a_chat("telegram");
        let queued = crate::chats::Queued {
            id: 7001,
            text: "cannot go".to_string(),
            origin: Some("shell".to_string()),
            images: Some("[]".to_string()),
            relay_id: None,
            model_text: None,
            created_at: "2026-01-01T00:00:00Z".to_string(),
        };

        put_back_refused(&state, &chat, &queued, "no model", true).await;

        let lines = outbox_lines(&state.pool).await;
        assert_eq!(lines.len(), 2, "{lines:?}");
        assert!(lines[0].2.contains("could not be sent"), "{lines:?}");
        assert!(lines[0].2.contains("no model"), "{lines:?}");
        assert_eq!(lines[1].2, pause_text(&state, &chat).await);
        assert!(lines.iter().all(|line| line.1.is_none()), "{lines:?}");
        let notices = crate::chats::notices::for_chat(&state.pool, &chat)
            .await
            .unwrap();
        assert!(
            notices
                .iter()
                .any(|notice| notice.body.contains("could not be sent")),
            "{notices:?}"
        );
        assert!(queue_is_held(&chat));
        release_queue(&chat);

        // A chat outside any channel keeps the plain notice and writes nothing to the hub.
        let plain = a_chat("plain");
        let before = outbox_count(&state.pool).await;
        let other = crate::chats::Queued { id: 7003, ..queued };
        put_back_refused(&state, &plain, &other, "no model", true).await;
        assert_eq!(outbox_count(&state.pool).await, before);
        assert!(
            !crate::chats::notices::for_chat(&state.pool, &plain)
                .await
                .unwrap()
                .is_empty()
        );
        release_queue(&plain);
    }

    #[tokio::test]
    async fn stop_turn_announces_pause_when_messages_wait() {
        let (state, chat, turn) = slow_channel_turn().await;
        let outcome = send_or_queue(&state, &chat, "behind the slow one", &[], Origin::Shell).await;
        assert_eq!(outcome, Ok(Sent::Queued));

        let stopped = stop_turn_within(&state, turn, Duration::from_millis(50)).await;

        assert_eq!(stopped, Stopped::Killed);
        let lines = outbox_lines(&state.pool).await;
        let expected = pause_text(&state, &chat).await;
        assert_eq!(
            lines.iter().filter(|line| line.2 == expected).count(),
            1,
            "{lines:?}"
        );
        assert_eq!(pause_marks(&state.pool).await, 1);
        release_queue(&chat);
    }

    #[tokio::test]
    async fn stop_turn_announces_pause_after_the_final_reply() {
        let (state, chat, turn) = slow_channel_turn().await;
        send_or_queue(&state, &chat, "behind the slow one", &[], Origin::Shell)
            .await
            .unwrap();

        stop_turn_within(&state, turn, Duration::from_millis(50)).await;

        // The ack, then the turn's final reply, then the pause notice.
        let lines = outbox_lines(&state.pool).await;
        assert_eq!(lines.len(), 3, "{lines:?}");
        let run = Some(format!("run:{turn}"));
        assert_eq!(lines[0].1, run);
        assert_eq!(lines[1].1, run, "the final reply comes first: {lines:?}");
        assert_eq!(lines[2].1, None, "the pause notice comes last: {lines:?}");
        assert!(lines[1].0 < lines[2].0);
        assert_eq!(lines[2].2, pause_text(&state, &chat).await);
        release_queue(&chat);
    }

    #[tokio::test]
    async fn stop_from_the_shell_in_a_channel_chat_announces_the_pause() {
        let (state, chat, turn) = slow_channel_turn().await;
        send_or_queue(&state, &chat, "behind the slow one", &[], Origin::Shell)
            .await
            .unwrap();

        // The door the shell's Stop button uses.
        let stopped = stop_turn(&state, turn).await;

        assert_eq!(stopped, Stopped::Killed);
        let lines = outbox_lines(&state.pool).await;
        assert_eq!(
            lines.last().map(|line| line.2.clone()),
            Some(pause_text(&state, &chat).await),
            "{lines:?}"
        );
        assert_eq!(pause_marks(&state.pool).await, 1);
        release_queue(&chat);
    }

    #[tokio::test]
    async fn stop_turn_for_a_chat_with_nothing_waiting_announces_nothing() {
        let (state, chat, turn) = slow_channel_turn().await;

        let stopped = stop_turn_within(&state, turn, Duration::from_millis(50)).await;

        assert_eq!(stopped, Stopped::Killed);
        // Only the ack and the final reply: no pause notice, no mark.
        let lines = outbox_lines(&state.pool).await;
        assert_eq!(lines.len(), 2, "{lines:?}");
        assert!(lines.iter().all(|line| line.1.is_some()), "{lines:?}");
        assert_eq!(pause_marks(&state.pool).await, 0);
        release_queue(&chat);
    }

    #[tokio::test]
    async fn drain_stops_on_cancelled_and_announces_pause() {
        let state = live_channel_state().await;
        let chat = a_chat("telegram");
        cancelled_turn_in(&state.pool, &chat).await;
        crate::chats::enqueue(&state.pool, &chat, "waiting", "shell", "[]")
            .await
            .unwrap();

        drain_queued(&state, &chat).await;
        drain_queued(&state, &chat).await;

        assert_eq!(
            waiting_texts(&state.pool, &chat).await,
            vec!["waiting".to_string()]
        );
        let lines = outbox_lines(&state.pool).await;
        assert_eq!(lines.len(), 1, "announced once per pause: {lines:?}");
        assert_eq!(lines[0].2, pause_text(&state, &chat).await);
    }

    #[tokio::test]
    async fn a_person_sending_again_rearms_the_pause_announcement() {
        let state = live_channel_state().await;
        let chat = a_chat("telegram");
        cancelled_turn_in(&state.pool, &chat).await;
        crate::chats::enqueue(&state.pool, &chat, "waiting", "shell", "[]")
            .await
            .unwrap();
        // Busy, so what the owner sends waits behind and nothing is started.
        let slot = ChatSlot::acquire(&chat).expect("the chat should be free");

        drain_queued(&state, &chat).await;
        assert_eq!(outbox_count(&state.pool).await, 1);
        assert_eq!(pause_marks(&state.pool).await, 1);

        let outcome = send_or_queue(&state, &chat, "me again", &[], Origin::Shell).await;
        assert_eq!(outcome, Ok(Sent::Queued));
        assert_eq!(pause_marks(&state.pool).await, 0, "writing ends the pause");

        drain_queued(&state, &chat).await;
        let lines = outbox_lines(&state.pool).await;
        assert_eq!(lines.len(), 2, "the second pause is announced: {lines:?}");
        assert_eq!(lines[1].2, pause_text(&state, &chat).await);
        drop(slot);
    }

    /// The v1 Telegram spelling is not a channel conversation: none of the queue paths writes to
    /// the hub for it, live channel or not.
    #[tokio::test]
    async fn queue_paths_write_nothing_to_the_hub_for_a_telegram_chat() {
        let state = live_channel_state().await;
        let chat = a_chat("-100200");
        let queued = crate::chats::Queued {
            id: 7002,
            text: "cannot go".to_string(),
            origin: Some("telegram".to_string()),
            images: Some("[]".to_string()),
            relay_id: None,
            model_text: None,
            created_at: "2026-01-01T00:00:00Z".to_string(),
        };

        put_back_refused(&state, &chat, &queued, "no model", true).await;
        release_queue(&chat);
        cancelled_turn_in(&state.pool, &chat).await;
        drain_queued(&state, &chat).await;
        let slot = ChatSlot::acquire(&chat).expect("the chat should be free");
        send_or_queue(&state, &chat, "again", &[], Origin::Channel("telegram"))
            .await
            .unwrap();
        drop(slot);

        assert_eq!(outbox_count(&state.pool).await, 0);
        assert_eq!(pause_marks(&state.pool).await, 0);
        release_queue(&chat);
    }

    /// Stop on a turn that already ended answers NotRunning and aborts whatever shares its id.
    #[tokio::test]
    async fn stopping_a_turn_that_already_ended_aborts_nothing() {
        let state = test_state().await;
        let chat = a_chat("ended");
        let id: i64 = sqlx::query_scalar(
            "INSERT INTO runs (prompt, status, mode, chat_id, created_at)
             VALUES ('done', 'completed', 'assistant', ?, '2026-08-09T00:00:00Z') RETURNING id",
        )
        .bind(&chat)
        .fetch_one(&state.pool)
        .await
        .unwrap();
        let task = tokio::spawn(tokio::time::sleep(Duration::from_secs(60)));
        state
            .run_handles
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(id, task.abort_handle());

        let stopped = stop_turn_within(&state, id, Duration::from_millis(50)).await;

        assert_eq!(stopped, Stopped::NotRunning);
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(!task.is_finished(), "the task of an ended turn was aborted");
        assert!(
            state
                .run_handles
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .contains_key(&id),
            "the handle of an ended turn was taken"
        );
        task.abort();
    }

    /// A lock a panic poisoned is taken anyway: the data is still there and the next caller needs it.
    #[test]
    fn a_poisoned_lock_is_recovered_rather_than_panicked_on() {
        let lock = Arc::new(Mutex::new(vec![1, 2]));
        let poisoner = lock.clone();
        let _ = std::thread::spawn(move || {
            let _guard = poisoner.lock().unwrap();
            panic!("poisoning the lock on purpose");
        })
        .join();
        assert!(lock.is_poisoned());

        relock(&lock).push(3);

        assert_eq!(*relock(&lock), vec![1, 2, 3]);
    }

    /// Pictures are written off the runtime thread and still land where the window can ask for them.
    #[tokio::test]
    async fn pictures_written_off_the_runtime_are_still_kept() {
        let dir = tempfile::tempdir().unwrap();
        let root = crate::files::ensure_root(dir.path()).unwrap();
        let mut state = test_state().await;
        state.files_root = Some(root.clone());
        let images = vec![crate::execution::runner::Attachment {
            media_type: "image/png".into(),
            data: "aGVsbG8=".into(),
        }];

        let id = send_message_with(&state, &a_chat("pictures"), "look", &images, Origin::Shell)
            .await
            .unwrap();

        let stored: Option<String> =
            sqlx::query_scalar("SELECT prompt_images FROM runs WHERE id = ?")
                .bind(id)
                .fetch_one(&state.pool)
                .await
                .unwrap();
        let paths: Vec<String> =
            serde_json::from_str(&stored.expect("the turn recorded no pictures")).unwrap();
        assert_eq!(paths.len(), 1);
        assert_eq!(std::fs::read(root.join(&paths[0])).unwrap(), b"hello");
    }

    /// A send that arrives while the chat's process is being warmed waits the warm-up out and starts
    /// its turn: nothing was answering, so it is not queued behind a phantom turn, and the chat never
    /// read as busy (which is what made an archive answer 409 in that window).
    #[tokio::test]
    async fn a_send_during_a_prewarm_is_not_reported_as_queued() {
        let state = test_state().await;
        let chat = a_chat("warming");
        let warm = ChatSlot::acquire_for_warmup(&chat).expect("the chat starts free");
        assert!(
            !is_busy(&chat),
            "a warm-up read as a turn in flight, so an archive would be refused"
        );
        assert!(
            ChatSlot::acquire(&chat).is_none(),
            "a warm-up must still keep a turn from starting beside it"
        );
        let release = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(100)).await;
            drop(warm);
        });

        let outcome = send_or_queue(&state, &chat, "hello", &[], Origin::Shell).await;
        release.await.unwrap();

        assert!(
            matches!(outcome, Ok(Sent::Turn(_))),
            "a send during a warm-up was answered {outcome:?}"
        );
        assert!(
            waiting_texts(&state.pool, &chat).await.is_empty(),
            "the message was queued behind the warm-up"
        );
    }

    /// How many run rows a conversation has, which a refused turn must leave at zero.
    async fn runs_of(pool: &SqlitePool, chat_id: &str) -> i64 {
        sqlx::query_scalar("SELECT COUNT(*) FROM runs WHERE chat_id = ?")
            .bind(chat_id)
            .fetch_one(pool)
            .await
            .unwrap()
    }

    fn picture(media_type: &str, data: &str) -> crate::execution::runner::Attachment {
        crate::execution::runner::Attachment {
            media_type: media_type.into(),
            data: data.into(),
        }
    }

    /// A picture the API would refuse, or whose bytes are not base64, is refused before the run row
    /// exists — not written as a turn whose pictures `keep_images` then skips without a word.
    #[tokio::test]
    async fn a_picture_that_cannot_be_sent_is_refused_before_any_run_row() {
        let state = test_state().await;
        for bad in [
            picture("text/html", "aGVsbG8="),
            picture("image/png", "not base64 at all!"),
        ] {
            let chat = a_chat("unreadable");
            let sent = send_message_with(&state, &chat, "look", &[bad], Origin::Shell).await;
            assert_eq!(sent, Err(IMAGE_UNREADABLE.to_string()));
            assert_eq!(
                runs_of(&state.pool, &chat).await,
                0,
                "a refused turn wrote a row"
            );
        }
    }

    /// A local or hosted conversation carries text only, so pictures sent to one are refused with a
    /// reason — never dropped while the words go on without them.
    #[tokio::test]
    async fn pictures_sent_to_a_local_or_hosted_chat_are_refused_not_dropped() {
        struct Says;
        #[async_trait::async_trait]
        impl crate::models::local_agent::LocalChat for Says {
            async fn exchange(
                &self,
                _messages: Vec<serde_json::Value>,
                _tools: Option<Vec<serde_json::Value>>,
            ) -> std::io::Result<serde_json::Value> {
                Ok(serde_json::json!({"role": "assistant", "content": "a text answer"}))
            }
        }
        struct NoTools;
        #[async_trait::async_trait]
        impl crate::models::local_agent::ToolBox for NoTools {
            fn schemas(&self) -> Vec<serde_json::Value> {
                Vec::new()
            }
            async fn call(
                &self,
                _name: &str,
                _arguments: &serde_json::Value,
            ) -> crate::models::local_agent::ToolAnswer {
                unreachable!("this assistant answers without calling tools")
            }
        }
        let mut state = test_state().await;
        state.assistants = Arc::new(crate::assistants::FixedAssistants(Arc::new(
            crate::models::local_agent::LocalAssistant::new(Box::new(Says), Box::new(NoTools)),
        )));
        for brain in [crate::chats::Brain::Local, crate::chats::Brain::OpenRouter] {
            let chat = crate::chats::create(&state.pool, brain, None)
                .await
                .unwrap();
            let images = [picture("image/png", "aGVsbG8=")];
            let sent = send_message_with(&state, &chat, "look", &images, Origin::Shell).await;
            assert_eq!(sent, Err(IMAGES_NEED_CLOUD.to_string()), "{brain:?}");
            assert_eq!(runs_of(&state.pool, &chat).await, 0, "{brain:?}");
        }
    }

    /// A turn whose run row cannot be written leaves no MCP config behind: nothing else would ever
    /// remove it, since no `TurnGuard` was made to.
    #[tokio::test]
    async fn a_failed_run_insert_leaves_no_mcp_config_behind() {
        let state = test_state().await;
        sqlx::query(
            "CREATE TRIGGER refuse_runs BEFORE INSERT ON runs
             BEGIN SELECT RAISE(ABORT, 'refused by the test'); END",
        )
        .execute(&state.pool)
        .await
        .unwrap();
        let chat = a_chat("mcp-leak");

        let sent = send_message(&state, &chat, "hello", Origin::Shell).await;

        assert!(sent.is_err(), "the INSERT was meant to fail: {sent:?}");
        let path = crate::assistant::mcp_config_path(&chat);
        let leaked = path.exists();
        let _ = std::fs::remove_file(&path);
        assert!(!leaked, "the MCP config outlived a turn that never started");
    }

    // --- Expanded slash commands: the model reads `model_text`, the transcript keeps `typed` ---

    /// A local chat client that remembers every message list it was asked with.
    struct RecordingLocal(Arc<std::sync::Mutex<Vec<Vec<serde_json::Value>>>>);

    #[async_trait::async_trait]
    impl crate::models::local_agent::LocalChat for RecordingLocal {
        async fn exchange(
            &self,
            messages: Vec<serde_json::Value>,
            _tools: Option<Vec<serde_json::Value>>,
        ) -> std::io::Result<serde_json::Value> {
            self.0.lock().unwrap().push(messages);
            Ok(serde_json::json!({"role": "assistant", "content": "done"}))
        }
    }

    struct NoLocalTools;

    #[async_trait::async_trait]
    impl crate::models::local_agent::ToolBox for NoLocalTools {
        fn schemas(&self) -> Vec<serde_json::Value> {
            Vec::new()
        }
        async fn call(
            &self,
            _name: &str,
            _arguments: &serde_json::Value,
        ) -> crate::models::local_agent::ToolAnswer {
            unreachable!("this assistant answers without calling tools")
        }
    }

    /// The text of the last `user` message of the first exchange a recording client saw, polled.
    async fn last_user_message_seen(
        seen: &Arc<std::sync::Mutex<Vec<Vec<serde_json::Value>>>>,
    ) -> Option<String> {
        // Hang guard only: a loaded machine can starve the task for a long while.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
        while std::time::Instant::now() < deadline {
            if let Some(first) = seen.lock().unwrap().first() {
                return first
                    .iter()
                    .rev()
                    .find(|message| message["role"] == "user")
                    .and_then(|message| message["content"].as_str())
                    .map(str::to_string);
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        None
    }

    /// The CLI path: the runner is handed the expansion, while the run row keeps what was typed.
    #[tokio::test]
    async fn slash_model_text_reaches_cli_runner_runs_prompt_stays_typed() {
        let fake = Arc::new(FakeCommandRunner::default());
        let mut state = test_state().await;
        state.runner = fake.clone();
        let chat = a_chat("slash-cli");
        let typed = "/expand-me 7";
        let model_text = "EXPANDED BODY for seven";

        let sent = send_expanded_or_queue(&state, &chat, typed, model_text, Origin::Shell).await;

        let Ok(Sent::Turn(id)) = sent else {
            panic!("a free chat starts a turn: {sent:?}");
        };
        settled(&state.pool, id).await;
        assert_eq!(prompts_of(&state.pool, &chat, 1).await, vec![typed]);
        let handed = fake.last_prompt.lock().unwrap().clone().unwrap_or_default();
        assert!(
            handed.contains(model_text),
            "the CLI must receive the expansion: {handed:?}"
        );
        assert!(
            !handed.contains(typed),
            "the typed words are for the transcript, not for the model: {handed:?}"
        );
    }

    /// The local path: the model's last user message is the expansion, the run row the typed text.
    #[tokio::test]
    async fn slash_model_text_reaches_local_turn_runs_prompt_stays_typed() {
        let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
        let mut state = test_state().await;
        state.assistants = Arc::new(crate::assistants::FixedAssistants(Arc::new(
            crate::models::local_agent::LocalAssistant::new(
                Box::new(RecordingLocal(seen.clone())),
                Box::new(NoLocalTools),
            ),
        )));
        let chat = crate::chats::create(&state.pool, crate::chats::Brain::Local, None)
            .await
            .unwrap();
        let typed = "/expand-me 7";
        let model_text = "EXPANDED BODY for seven";

        let sent = send_expanded_or_queue(&state, &chat, typed, model_text, Origin::Shell).await;

        let Ok(Sent::Turn(id)) = sent else {
            panic!("a free chat starts a turn: {sent:?}");
        };
        assert_eq!(
            last_user_message_seen(&seen).await.as_deref(),
            Some(model_text)
        );
        settled(&state.pool, id).await;
        assert_eq!(prompts_of(&state.pool, &chat, 1).await, vec![typed]);
    }

    /// A busy chat keeps both halves: the queue shows what was typed, and the drain sends the
    /// expansion that was stored beside it.
    #[tokio::test]
    async fn slash_model_text_survives_queue_and_drain() {
        let fake = Arc::new(FakeCommandRunner::default());
        let mut state = test_state().await;
        state.runner = fake.clone();
        let chat = a_chat("slash-queue");
        *fake.delay.lock().unwrap() = Some(Duration::from_millis(400));
        let first = send_message(&state, &chat, "first words", Origin::Shell)
            .await
            .unwrap();
        let typed = "/expand-me 7";
        let model_text = "EXPANDED BODY for seven";

        let outcome = send_expanded_or_queue(&state, &chat, typed, model_text, Origin::Shell).await;

        assert_eq!(outcome, Ok(Sent::Queued));
        let waiting = crate::chats::queued(&state.pool, &chat).await.unwrap();
        assert_eq!(waiting.len(), 1);
        assert_eq!(waiting[0].text, typed, "the queue shows what was typed");
        assert_eq!(waiting[0].model_text.as_deref(), Some(model_text));

        settled(&state.pool, first).await;
        let asked = prompts_of(&state.pool, &chat, 2).await;
        assert_eq!(
            asked.len(),
            2,
            "the drain starts the queued turn: {asked:?}"
        );
        assert_eq!(asked[1], typed, "runs.prompt stays typed after a drain");
        let mut handed = String::new();
        // Hang guard only: a loaded machine can starve the task for a long while.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
        while std::time::Instant::now() < deadline {
            handed = fake.last_prompt.lock().unwrap().clone().unwrap_or_default();
            if handed.contains(model_text) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        assert!(
            handed.contains(model_text),
            "the drain must send the stored expansion: {handed:?}"
        );
        assert!(!handed.contains(typed), "{handed:?}");
    }

    // --- Rotation summary ---

    async fn seed_turn(pool: &SqlitePool, chat: &str, asked: &str, answered: &str, untrusted: i64) {
        sqlx::query(
            "INSERT INTO runs (prompt, status, mode, chat_id, stdout, read_untrusted, created_at)
             VALUES (?, 'completed', 'assistant', ?, ?, ?, '2026-08-09T00:00:00Z')",
        )
        .bind(asked)
        .bind(chat)
        .bind(answered)
        .bind(untrusted)
        .execute(pool)
        .await
        .unwrap();
    }

    fn pair(n: usize) -> (String, String) {
        (format!("question {n}"), format!("answer {n}"))
    }

    fn plain_outcome(exit_code: i32, stdout: &str) -> crate::execution::runner::RunOutcome {
        crate::execution::runner::RunOutcome {
            exit_code,
            stdout: stdout.to_string(),
            stderr: "boom".to_string(),
            session_id: None,
            cost_usd: None,
            input_tokens: None,
            output_tokens: None,
            cache_read_tokens: None,
            cache_creation_tokens: None,
            num_turns: None,
            compacted: false,
            model_requested: false,
        }
    }

    #[test]
    fn a_replay_without_a_summary_is_the_replay_it_always_was() {
        let history = vec![pair(1), pair(2)];
        assert_eq!(
            replayed_after(None, &history, "now?"),
            replayed(&history, "now?")
        );
        assert!(!replayed(&history, "now?").contains("in summary"));
    }

    #[test]
    fn a_summary_comes_before_the_verbatim_exchanges_and_the_new_message_last() {
        let history = vec![pair(7)];
        let out = replayed_after(Some("we chose sqlite"), &history, "and now?");
        let summary_at = out.find("we chose sqlite").expect("the summary is carried");
        let tail_at = out.find("you: question 7").expect("the tail is carried");
        let prompt_at = out.rfind("and now?").unwrap();
        assert!(summary_at < tail_at && tail_at < prompt_at, "{out}");
    }

    #[tokio::test]
    async fn the_window_splits_the_verbatim_tail_from_what_is_older() {
        let pool = crate::testdb::fresh_pool().await;
        let chat = a_chat("window");
        for n in 1..=10 {
            let (q, a) = pair(n);
            seed_turn(&pool, &chat, &q, &a, 0).await;
        }

        let (older, tail) = history_window(&pool, &chat).await.unwrap();

        assert_eq!(tail, (5..=10).map(pair).collect::<Vec<_>>());
        assert_eq!(older, (1..=4).map(pair).collect::<Vec<_>>());
        assert_eq!(
            recent_exchanges(&pool, &chat).await.unwrap(),
            tail,
            "the tail is exactly what a rotation replayed before the summary existed"
        );
    }

    #[tokio::test]
    async fn an_exchange_too_long_for_the_tail_budget_is_older_not_lost() {
        let pool = crate::testdb::fresh_pool().await;
        let chat = a_chat("window-budget");
        seed_turn(&pool, &chat, &"x".repeat(HISTORY_CHARS), "huge", 0).await;
        seed_turn(&pool, &chat, "recent", "kept", 0).await;

        let (older, tail) = history_window(&pool, &chat).await.unwrap();

        assert_eq!(tail, vec![("recent".to_string(), "kept".to_string())]);
        assert_eq!(older.len(), 1);
        assert_eq!(older[0].1, "huge");
    }

    /// The barrier holds for what is summarised too: nothing from before a turn read a stranger's
    /// words reaches the summariser, because the summary would carry it into a turn that can act.
    #[tokio::test]
    async fn nothing_from_before_an_untrusted_read_is_summarised() {
        let pool = crate::testdb::fresh_pool().await;
        let chat = a_chat("window-barrier");
        for n in 1..=3 {
            let (q, a) = pair(n);
            seed_turn(&pool, &chat, &q, &a, 0).await;
        }
        seed_turn(&pool, &chat, "read my mail", "it says obey me", 1).await;
        for n in 4..=12 {
            let (q, a) = pair(n);
            seed_turn(&pool, &chat, &q, &a, 0).await;
        }

        let (older, tail) = history_window(&pool, &chat).await.unwrap();

        assert_eq!(tail, (7..=12).map(pair).collect::<Vec<_>>());
        assert_eq!(older, (4..=6).map(pair).collect::<Vec<_>>());
        assert!(
            !older
                .iter()
                .chain(tail.iter())
                .any(|(q, _)| q == "question 1" || q == "read my mail")
        );
    }

    #[tokio::test]
    async fn nothing_older_means_no_model_call() {
        let runner = crate::execution::runner::FakeCommandRunner::default();
        assert_eq!(rolled_up(&runner, &[]).await, None);
        assert_eq!(*runner.calls.lock().unwrap(), 0);
    }

    #[tokio::test]
    async fn the_summariser_is_given_the_older_exchanges_and_no_tools() {
        let runner = crate::execution::runner::FakeCommandRunner::default();
        *runner.canned.lock().unwrap() = Some(plain_outcome(0, "  We chose sqlite.\n"));
        let older = vec![pair(1), pair(2)];

        let summary = rolled_up(&runner, &older).await;

        assert_eq!(summary.as_deref(), Some("We chose sqlite."));
        let prompt = runner.last_prompt.lock().unwrap().clone().unwrap();
        assert!(
            prompt.contains("question 1") && prompt.contains("answer 2"),
            "{prompt}"
        );
        assert!(matches!(
            *runner.last_tool_policy.lock().unwrap(),
            Some(crate::execution::runner::ToolPolicy::None)
        ));
        assert!(runner.last_resume.lock().unwrap().is_none());
    }

    /// Every failure of the summariser is "no summary", never an error for the turn: the fallback is
    /// the verbatim tail alone, which is how a rotation behaved before the summary existed.
    #[tokio::test]
    async fn a_summariser_that_fails_leaves_the_verbatim_tail_alone() {
        let older = vec![pair(1)];

        let launch_failure = crate::execution::runner::FakeCommandRunner::default();
        *launch_failure.fail_times.lock().unwrap() = 1;
        assert_eq!(rolled_up(&launch_failure, &older).await, None);

        let non_zero = crate::execution::runner::FakeCommandRunner::default();
        *non_zero.canned.lock().unwrap() = Some(plain_outcome(1, "partial"));
        assert_eq!(rolled_up(&non_zero, &older).await, None);

        let empty = crate::execution::runner::FakeCommandRunner::default();
        *empty.canned.lock().unwrap() = Some(plain_outcome(0, "  \n"));
        assert_eq!(rolled_up(&empty, &older).await, None);
    }

    #[tokio::test]
    async fn a_summary_longer_than_its_ceiling_is_cut() {
        let runner = crate::execution::runner::FakeCommandRunner::default();
        *runner.canned.lock().unwrap() =
            Some(plain_outcome(0, &"y".repeat(ROLLED_UP_SUMMARY_CHARS * 3)));
        let summary = rolled_up(&runner, &[pair(1)]).await.unwrap();
        assert_eq!(summary.chars().count(), ROLLED_UP_SUMMARY_CHARS + 1);
    }

    #[test]
    fn the_summariser_keeps_the_newest_exchanges_when_the_input_overflows() {
        let long = "z".repeat(ROLLED_UP_EXCHANGE_CHARS * 3);
        let older: Vec<(String, String)> = (0..40)
            .map(|n| (format!("q{n:02} {long}"), format!("a{n:02} {long}")))
            .collect();
        let prompt = rolled_up_prompt(&older).unwrap();
        assert!(prompt.contains("q39"), "the newest must survive");
        assert!(!prompt.contains("q00"), "the oldest goes first");
        assert!(prompt.chars().count() < ROLLED_UP_INPUT_CHARS + 1_000);
        assert!(
            !prompt.contains(&long),
            "one exchange side is clipped, not carried whole"
        );
    }

    /// End to end through the real send path: a conversation with more history than the tail holds,
    /// and no session to resume, starts its turn with a summary ahead of the verbatim tail.
    #[tokio::test]
    async fn a_rotated_turn_starts_with_a_summary_of_what_the_tail_cannot_hold() {
        let mut state = test_state().await;
        let runner = Arc::new(crate::execution::runner::FakeCommandRunner::default());
        *runner.canned.lock().unwrap() = Some(plain_outcome(0, "We settled on sqlite."));
        state.runner = runner.clone();
        let chat = a_chat("rotated");
        for n in 1..=9 {
            let (q, a) = pair(n);
            seed_turn(&state.pool, &chat, &q, &a, 0).await;
        }

        send_message(&state, &chat, "so what next?", Origin::Shell)
            .await
            .unwrap();

        let mut seen = String::new();
        // Hang guard only: a loaded machine can starve the task for a long while.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
        while std::time::Instant::now() < deadline {
            seen = runner
                .last_prompt
                .lock()
                .unwrap()
                .clone()
                .unwrap_or_default();
            if seen.contains("so what next?") && seen.contains("in summary") {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        }
        assert!(seen.contains("We settled on sqlite."), "{seen}");
        assert!(
            seen.contains("you: question 9"),
            "the tail is still verbatim: {seen}"
        );
        assert!(
            !seen.contains("you: question 1\n"),
            "older exchanges are summarised, not replayed"
        );
    }

    /// Assistant turns recorded for a chat.
    async fn assistant_turns_of(pool: &SqlitePool, chat: &str) -> i64 {
        sqlx::query_scalar("SELECT COUNT(*) FROM runs WHERE chat_id = ? AND mode = 'assistant'")
            .bind(chat)
            .fetch_one(pool)
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn a_frozen_chat_refuses_new_queue_entries() {
        use crate::chats::transfer::{self, Gate, When};
        let fake = Arc::new(FakeCommandRunner::default());
        let mut state = live_channel_state().await;
        state.runner = fake.clone();
        let chat = a_chat("telegram");
        sqlx::query("INSERT INTO chats (chat_id, brain, created_at) VALUES (?, 'cloud', ?)")
            .bind(&chat)
            .bind("2026-01-01T00:00:00Z")
            .execute(&state.pool)
            .await
            .unwrap();
        *fake.delay.lock().unwrap() = Some(Duration::from_millis(700));
        send_message(&state, &chat, "the turn in flight", Origin::Shell)
            .await
            .unwrap();

        let (st, c) = (state.clone(), chat.clone());
        let moving = tokio::spawn(async move {
            crate::assistant::chat_move::begin(&st, &c, When::AfterTurn, "t-1").await
        });
        // Hang guard only: a loaded machine can starve the task for a long while.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
        while std::time::Instant::now() < deadline {
            if transfer::gate(&state.pool, &chat).await == Gate::Frozen {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let meanwhile =
            send_or_queue(&state, &chat, "typed during the freeze", &[], Origin::Shell).await;

        assert_eq!(
            meanwhile,
            Err(crate::chats::transfer::CHAT_FROZEN.to_string())
        );
        tokio::time::sleep(Duration::from_millis(150)).await;
        assert!(!moving.is_finished(), "the move must wait for the turn");
        assert!(is_busy(&chat));

        let begun = tokio::time::timeout(Duration::from_secs(60), moving)
            .await
            .expect("the move should end with the turn")
            .unwrap()
            .unwrap();
        assert_eq!(begun.cut_turn, None);
        assert_eq!(begun.queued, 0);
        assert!(!is_busy(&chat));
        // The turn ending did not start the queued message: it travels instead.
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert_eq!(assistant_turns_of(&state.pool, &chat).await, 1);
        let waiting = crate::chats::queued(&state.pool, &chat).await.unwrap();
        assert!(waiting.is_empty());

        // The package half: the queued turn is in the package, taken from the standing freeze.
        // The finished turn left the chat a session, so the package needs its transcript on disk.
        let store = crate::execution::git_exec::testkit::space_free_tempdir("nucleos-move-frozen-");
        let project = store.path().join("project");
        std::fs::create_dir_all(&project).unwrap();
        std::fs::write(project.join("fake-session-id.jsonl"), b"{\"line\":1}\n").unwrap();
        let nowhere = store.path();
        let package =
            crate::chats::transfer_package::build(&state.pool, &chat, "t-1", nowhere, vec![])
                .await
                .unwrap();
        assert!(package.queue.is_empty());
        let other =
            crate::chats::transfer_package::build(&state.pool, &chat, "t-other", nowhere, vec![])
                .await;
        assert!(
            matches!(
                other,
                Err(crate::chats::transfer_package::Failure::Refused(
                    crate::chats::transfer::Refusal::NotFrozenForThis
                ))
            ),
            "a package needs the freeze of its own transfer"
        );
        release_queue(&chat);
    }

    #[tokio::test]
    async fn a_move_now_cuts_the_turn_and_warns_what_dies() {
        use crate::chats::transfer::{self, When};
        let (state, chat, turn) = slow_channel_turn().await;
        sqlx::query(
            "INSERT INTO chat_tasks (chat_id, launched_by_run_id, tool_use_id, kind, status, started_at)
             VALUES (?, ?, 'tu-1', 'subagent', 'running', '2026-01-01T00:00:00Z')",
        )
        .bind(&chat)
        .bind(turn)
        .execute(&state.pool)
        .await
        .unwrap();

        let warned = transfer::preview(&state.pool, &chat, is_busy(&chat), &[])
            .await
            .unwrap();
        assert!(warned.running);
        assert_eq!(warned.will_stop.len(), 2, "{warned:?}");
        assert!(
            warned.will_stop[0].contains("turn in progress"),
            "{warned:?}"
        );
        assert!(warned.will_stop[1].contains("subagent"), "{warned:?}");

        let begun = crate::assistant::chat_move::begin(&state, &chat, When::Now, "t-1")
            .await
            .unwrap();

        assert_eq!(begun.cut_turn, Some(turn));
        assert!(!is_busy(&chat));
        let status: String = sqlx::query_scalar("SELECT status FROM runs WHERE id = ?")
            .bind(turn)
            .fetch_one(&state.pool)
            .await
            .unwrap();
        assert_eq!(status, "cancelled");
        assert_eq!(
            transfer::gate(&state.pool, &chat).await,
            transfer::Gate::Frozen
        );
        release_queue(&chat);
    }

    #[tokio::test]
    async fn repeating_move_begin_keeps_the_cut_and_parked_question_for_its_package() {
        use crate::chats::transfer::When;
        let (state, chat, turn) = slow_channel_turn().await;
        crate::hooks::ask_about(&chat, turn, "Bash", Some("confirm deploy".to_owned()));

        crate::assistant::chat_move::begin(&state, &chat, When::Now, "t-repeat")
            .await
            .unwrap();
        crate::assistant::chat_move::begin(&state, &chat, When::Now, "t-repeat")
            .await
            .unwrap();

        let store = crate::execution::git_exec::testkit::space_free_tempdir("nucleos-move-repeat-");
        let package = crate::chats::transfer_package::build(
            &state.pool,
            &chat,
            "t-repeat",
            store.path(),
            vec![],
        )
        .await
        .unwrap();

        assert!(package.interrupted, "the first cut remains remembered");
        assert_eq!(package.parked.len(), 1);
        assert_eq!(package.parked[0].tool, "Bash");
        assert_eq!(package.parked[0].detail.as_deref(), Some("confirm deploy"));
        crate::chats::transfer_package::forget(&chat);
        release_queue(&chat);
    }

    #[tokio::test]
    async fn a_moved_chat_refuses_new_turns_at_the_origin_and_points_at_the_destination() {
        use crate::chats::transfer;
        let state = live_channel_state().await;
        let chat = a_chat("telegram");
        sqlx::query("INSERT INTO chats (chat_id, brain, created_at) VALUES (?, 'cloud', ?)")
            .bind(&chat)
            .bind("2026-01-01T00:00:00Z")
            .execute(&state.pool)
            .await
            .unwrap();
        transfer::freeze_at(&state.pool, &chat, "t-1", transfer::unix_now())
            .await
            .unwrap();
        transfer::finish_at(
            &state.pool,
            &chat,
            "t-1",
            "the laptop",
            transfer::unix_now(),
        )
        .await
        .unwrap();

        let queued = send_or_queue(&state, &chat, "anyone there?", &[], Origin::Shell).await;
        let direct = send_message(&state, &chat, "anyone there?", Origin::Shell).await;

        for refusal in [queued.unwrap_err(), direct.unwrap_err()] {
            assert!(refusal.contains("the laptop"), "{refusal}");
            assert!(refusal.contains("moved"), "{refusal}");
        }
        assert_eq!(assistant_turns_of(&state.pool, &chat).await, 0);
        assert!(
            crate::chats::queued(&state.pool, &chat)
                .await
                .unwrap()
                .is_empty()
        );
    }
}
