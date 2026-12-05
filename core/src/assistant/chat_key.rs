//! Which key a rooted turn's CLI carries, and when that key is minted.
//!
//! A key is minted only when a CLI process is SPAWNED. A kept process keeps the key it was spawned
//! with (its environment is handed over once), and minting rotates `chat_tokens`, so a key minted
//! for a turn that goes down a kept process would retire the key that process still holds.

/// The environment a turn's CLI is spawned with.
///
/// A turn that may keep a process carries an unstored placeholder key here, and [`rekey`] replaces
/// it at the moment `serve_turn` spawns one; a turn that cannot keep a process is keyed now, since
/// the process it starts is the one that holds the key.
pub(super) async fn turn_env(
    tool_policy: crate::execution::runner::ToolPolicy,
    may_live: bool,
    pool: &sqlx::SqlitePool,
    chat_id: &str,
    run_id: i64,
) -> Vec<(String, String)> {
    // Neither kind of turn carries the daemon's control token (the key that approves proposals
    // and disengages the kill switch): a rooted turn has Bash/Read/Write and could read its own
    // environment. It gets a scoped key and so cannot approve proposals or disengage the brake;
    // the person asking is at the machine, where both are one click away.
    //
    // The key is scoped to the CONVERSATION, not the turn: a CLI is handed its environment once at
    // spawn, so the process still presents it on later turns, and restarting a process per turn
    // is far slower. `auth::resolve` reads a `chat:` key against whichever turn is running.
    //
    // A process is keyed when SPAWNED, not when a turn is written to it. A turn that may keep a
    // process carries an unstored placeholder here and `serve_turn` mints the real key (see
    // [`rekey`]) at spawn; a path that skipped that is refused, since the placeholder matches nothing.
    let key = match tool_policy {
        crate::execution::runner::ToolPolicy::Unrestricted if may_live => {
            unstored_chat_key(chat_id)
        }
        // A Codex turn can still find a Claude process kept from an earlier turn (the pin moved).
        // Minting below retires its key, so it is evicted first.
        crate::execution::runner::ToolPolicy::Unrestricted => {
            super::evict_live(chat_id);
            fresh_chat_key(pool, chat_id).await
        }
        // An orchestrator turn gets the conversation's `Assistant` key, which reaches only
        // `ASSISTANT_ROUTES`; approve and kill-switch tools need the owner's own key.
        _ => fresh_assistant_key(pool, chat_id).await,
    };
    crate::execution::runs::run_env(&key, run_id, None, crate::speed::Capacity::solo(), false)
}

/// Puts a freshly minted key for the conversation into `env`, replacing the one it carries.
///
/// Called by `serve_turn` on the path that starts a process, and only there.
pub(super) async fn rekey(env: &mut Vec<(String, String)>, pool: &sqlx::SqlitePool, chat_id: &str) {
    let key = fresh_chat_key(pool, chat_id).await;
    match env
        .iter_mut()
        .find(|(name, _)| name == "NUCLEOS_DAEMON_TOKEN")
    {
        Some(entry) => entry.1 = key,
        None => env.push(("NUCLEOS_DAEMON_TOKEN".to_string(), key)),
    }
}

/// Mints the conversation's `Assistant` key, rotating the one stored for it. Fails closed like
/// [`fresh_chat_key`]: nothing stored means nothing matches.
pub(super) async fn fresh_assistant_key(pool: &sqlx::SqlitePool, chat_id: &str) -> String {
    match crate::sandbox::assistant_routes::mint_assistant_token(pool, chat_id).await {
        Ok(key) => key,
        Err(error) => {
            tracing::warn!(
                chat_id = %chat_id,
                %error,
                "could not store the assistant key — this turn's tool calls will be refused"
            );
            format!("assistant:{chat_id}.{}", crate::auth::mint_secret("chat"))
        }
    }
}

/// A conversation-scoped key that was never stored, so nothing can match it.
///
/// Fails closed: a request presenting it is refused rather than ungoverned.
pub(super) fn unstored_chat_key(chat_id: &str) -> String {
    format!("chat:{chat_id}.{}", crate::auth::mint_secret("chat"))
}

/// Mints the conversation's key, rotating the one stored for it.
///
/// Called exactly when a CLI process is about to be spawned with that key in its environment — the
/// previous key is retired, so it must never be minted for a turn written down a process that is
/// already holding the old one.
pub(super) async fn fresh_chat_key(pool: &sqlx::SqlitePool, chat_id: &str) -> String {
    match crate::auth::mint_chat_token(pool, chat_id).await {
        Ok(key) => key,
        Err(error) => {
            tracing::warn!(
                chat_id = %chat_id,
                %error,
                "could not store the conversation's key — this turn's tool calls will be refused"
            );
            // Nothing stored means nothing matches: the turn is refused rather than ungoverned.
            unstored_chat_key(chat_id)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A turn keyed now, because it cannot keep a process, retires the conversation's stored key.
    /// A process kept for that conversation holds the retired key, so it must not outlive the mint.
    #[tokio::test]
    async fn keying_a_turn_that_cannot_keep_a_process_evicts_the_kept_one() {
        let pool = crate::testdb::fresh_pool().await;
        let chat_id = "chat-key-evicts-kept";
        let (messages, _said) = tokio::sync::mpsc::unbounded_channel();
        let (_events, events_rx) = tokio::sync::mpsc::unbounded_channel();
        let (_stopped, stopped_rx) = tokio::sync::watch::channel(None);
        let kept = super::super::LiveChat::new(
            messages,
            events_rx,
            std::sync::Arc::new(std::sync::Mutex::new(Some("s-1".to_owned()))),
            tokio::spawn(async {}).abort_handle(),
            stopped_rx,
            crate::execution::runner::Permission::Default,
            None,
            super::super::live::SpawnShape::blank(),
            String::new(),
            None,
        );
        super::super::relock(&super::super::LIVE_CHATS).insert(chat_id.to_owned(), kept);

        turn_env(
            crate::execution::runner::ToolPolicy::Unrestricted,
            false,
            &pool,
            chat_id,
            1,
        )
        .await;

        assert!(
            !super::super::relock(&super::super::LIVE_CHATS).contains_key(chat_id),
            "a kept process outlived the key it holds"
        );
    }
}
