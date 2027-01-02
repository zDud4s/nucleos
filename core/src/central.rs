//! Central and nodes: one daemon is the central, the others are nodes that push their metrics to
//! it. This module holds what both sides share: the wire protocol version, the `schema_meta` keys
//! the feature owns, the role of this daemon, and the rules the central publishes.

pub mod clone;
pub mod context;
pub mod gate;
pub mod handoff;
pub mod holder;
pub mod ingest;
pub mod link;
pub mod metrics;
pub mod origin;
pub mod outbox;
pub mod payload;
pub mod readonly;
pub mod registry;
pub mod role;
pub mod rules;
pub mod sender;
pub mod span_days;
pub mod take;

/// The wire protocol version this build speaks. A node is accepted while the central's window
/// (`Rules::min_protocol..=max_protocol`) contains the version it announces.
pub const PROTOCOL_VERSION: u32 = 2;

/// `schema_meta` key holding this daemon's role (`central`, `node` or `unset`).
pub const ROLE_KEY: &str = "central.role";
/// `schema_meta` key holding the rules the central authored (JSON `rules::Rules`).
pub const RULES_KEY: &str = "central.rules";
/// `schema_meta` key holding the node's copy of the rules it last received from its central.
pub const RULES_COPY_KEY: &str = "central.rules_copy";
/// `schema_meta` key holding the node's last verdict from the central.
pub const VERDICT_KEY: &str = "central.verdict";
/// `schema_meta` key holding the node's link to its central.
pub const LINK_KEY: &str = "central.link";
/// `schema_meta` key present while the central answers this node's session with 401: the node was
/// removed there, or its session ended. Only a new pairing code brings it back.
pub const SESSION_REFUSED_KEY: &str = "central.session_refused";

/// Reads one `schema_meta` value.
pub(crate) async fn meta_get(pool: &sqlx::SqlitePool, key: &str) -> sqlx::Result<Option<String>> {
    sqlx::query_scalar("SELECT value FROM schema_meta WHERE key = ?")
        .bind(key)
        .fetch_optional(pool)
        .await
}

/// Writes one `schema_meta` value, replacing any earlier one.
pub async fn meta_set(pool: &sqlx::SqlitePool, key: &str, value: &str) -> sqlx::Result<()> {
    sqlx::query(
        "INSERT INTO schema_meta (key, value) VALUES (?, ?) \
         ON CONFLICT(key) DO UPDATE SET value = excluded.value",
    )
    .bind(key)
    .bind(value)
    .execute(pool)
    .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn protocol_version_is_two() {
        assert_eq!(PROTOCOL_VERSION, 2);
        let rules = rules::Authored::default();
        assert_eq!((rules.min_protocol, rules.max_protocol), (2, 2));
    }
}
