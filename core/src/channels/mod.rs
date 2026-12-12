//! The channel hub: message channels as adapters over one contract. `ChannelsRuntime::default()`
//! is inert: no configs and no channel is launched.

pub mod access;
pub mod bus;
pub mod contract;
pub mod inbound_limit;
pub mod outbox;
pub mod registry;
pub mod replies;
pub mod routing;
#[cfg(test)]
pub mod schema;
pub mod streaming;
pub mod strings;
#[cfg(test)]
mod switch_tests;
pub mod telegram_switch;
#[cfg(any(test, feature = "testkit"))]
pub mod testkit;
pub mod tokens;
pub mod topics;

use std::collections::HashMap;
use std::path::Path;
use std::sync::RwLock;

use axum::Router;

use crate::state::AppState;

/// Everything the channel hub keeps in memory. Durable state lives in the `channel_*` tables.
///
/// `Default` is the inert hub: no configs, no presence. There is no bus here: `main.rs` builds a
/// `ChannelsBus` and hands it to the loops as a parameter.
#[derive(Default)]
pub struct ChannelsRuntime {
    /// One long-poll waker per channel, plus the ephemeral `typing` set.
    pub outbox: outbox::Waiters,
    /// Who is connected, since when, and the last `hello`. Memory only.
    pub presence: registry::Presence,
    /// Each channel's `channels/<id>` settings document, read at startup and re-read by
    /// [`ChannelsRuntime::reload`] when one is published through the settings routes.
    pub configs: RwLock<HashMap<&'static str, registry::ChannelConfig>>,
    /// The topic settings last seen, so a change retries the unavailable topics once.
    pub topics_seen: topics::lifecycle::SeenConfigs,
    /// The feed messages sent in the last few minutes, so a repeat is not sent.
    pub recent: routing::Recent,
}

impl ChannelsRuntime {
    /// Built by `main.rs` from the machine-config root; `None` gives the inert hub.
    pub fn load(machine_config_root: Option<&Path>) -> Self {
        Self::with_configs(registry::load_configs(machine_config_root))
    }

    /// Same, from configs already loaded (tests, and the reload after a settings edit).
    pub fn with_configs(configs: HashMap<&'static str, registry::ChannelConfig>) -> Self {
        Self {
            configs: RwLock::new(configs),
            ..Self::default()
        }
    }

    /// Re-reads every channel's document from the settings snapshot and swaps the map in, so a
    /// settings edit made through the app applies to the next turn without a restart. Absent or
    /// unreadable documents read as defaults, exactly as at startup. `root` is ignored: it only
    /// keeps the signature of `load`.
    pub fn reload(&self, root: &Path) {
        let fresh = registry::load_configs(Some(root));
        if let Ok(mut configs) = self.configs.write() {
            *configs = fresh;
        }
    }

    /// A clone of one channel's config; `None` for an unknown id or a missing file.
    pub fn config(&self, channel: &str) -> Option<registry::ChannelConfig> {
        self.configs.read().ok()?.get(channel).cloned()
    }
}

/// The routes of the hub that live in `nucleos-core`: the outbox and the access management. The
/// ingest and media routes sit in `nucleos-app` (they drive assistant turns), whose
/// `channels::routes()` merges these and is what `http.rs` mounts.
pub fn routes() -> Router<AppState> {
    Router::new()
        .merge(outbox::routes())
        .merge(access::routes())
        .merge(topics::http::routes())
}

/// The channel a request speaks for, taken from the authenticated scope and never from the body.
/// Only a channel's own key is admitted: the control key has no channel to speak for
/// and gets a bare 403, and a key on another channel's path (which `require_token` already refuses)
/// gets the `channel_mismatch` body.
// The refusal is a ready-made HTTP response the caller returns as is; boxing it would only add noise.
#[allow(clippy::result_large_err)]
pub fn own_channel(
    scope: &crate::auth::Scope,
    named: &str,
) -> Result<&'static str, axum::response::Response> {
    use crate::auth::{Scope, Service};
    use axum::Json;
    use axum::http::StatusCode;
    use axum::response::IntoResponse;
    match scope {
        Scope::Service(Service::Channel(id)) if *id == named => Ok(*id),
        Scope::Service(Service::Channel(_)) => Err((
            StatusCode::FORBIDDEN,
            Json(serde_json::json!({ "error": "channel_mismatch" })),
        )
            .into_response()),
        _ => Err(StatusCode::FORBIDDEN.into_response()),
    }
}

/// The 400 body `{error, at}` from a failed decode.
pub fn contract_error(error: contract::ContractError) -> axum::response::Response {
    use axum::Json;
    use axum::http::StatusCode;
    use axum::response::IntoResponse;
    (
        StatusCode::BAD_REQUEST,
        Json(contract::ErrorResponse::from(error)),
    )
        .into_response()
}

/// The name a media row is shown under: its stored name, else its mime. Lives here, not in the
/// app's `media` module, because the outbox degrades unsendable media parts to text with it.
pub async fn display_name<'e, E>(executor: E, media_id: &str) -> sqlx::Result<Option<String>>
where
    E: sqlx::Executor<'e, Database = sqlx::Sqlite>,
{
    let row: Option<(Option<String>, String)> =
        sqlx::query_as("SELECT name, mime FROM channel_media WHERE id = ?")
            .bind(media_id)
            .fetch_optional(executor)
            .await?;
    Ok(row.map(|(name, mime)| name.filter(|n| !n.is_empty()).unwrap_or(mime)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_default_hub_is_inert() {
        assert!(ChannelsRuntime::default().config("telegram").is_none());
    }

    #[tokio::test]
    async fn reload_picks_up_a_changed_document() {
        use crate::settings::{self, Scope};
        // `Home::new()` first and no `settings::testing::install`: the discipline for the global snapshot.
        let home = crate::project::rules::testing::Home::new();
        let pool = crate::testdb::fresh_pool().await;
        settings::put(
            &pool,
            &Scope::Machine,
            "channels/telegram",
            &serde_json::json!({ "doctrine": "a" }),
            "test",
            None,
        )
        .await
        .expect("channels/telegram is a registered document");
        let hub = ChannelsRuntime::load(Some(home.path()));
        assert!(hub.config("telegram").unwrap().stream_edits());

        settings::put(
            &pool,
            &Scope::Machine,
            "channels/telegram",
            &serde_json::json!({ "stream_edits": false }),
            "test",
            Some(1),
        )
        .await
        .expect("the second version is accepted");
        assert!(
            hub.config("telegram").unwrap().stream_edits(),
            "the hub keeps what it loaded until it is told to reload"
        );
        hub.reload(home.path());
        assert!(!hub.config("telegram").unwrap().stream_edits());
    }

    #[test]
    fn routes_merge_without_a_path_conflict() {
        // axum panics on a conflicting route, so building the router is the assertion.
        let _ = Router::<AppState>::new().merge(routes());
    }
}
