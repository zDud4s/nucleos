//! The rules the central publishes to its nodes: which protocol versions it accepts, which
//! workflow bundle they run, and which machine is the central. Only meaningful on the central;
//! a node keeps a copy of what it last received (`store_copy` / `stored_copy`).

use serde::{Deserialize, Serialize};
use sqlx::SqlitePool;

use super::{PROTOCOL_VERSION, RULES_COPY_KEY, RULES_KEY, VERDICT_KEY, meta_get, meta_set};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Rules {
    pub protocol: u32,
    pub min_protocol: u32,
    pub max_protocol: u32,
    pub workflow_bundle: String,
    pub central_machine_id: String,
}

/// What the central's owner authors: the machine id and the protocol it speaks are not theirs to
/// set, so they are not stored here.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Authored {
    pub min_protocol: u32,
    pub max_protocol: u32,
    #[serde(default)]
    pub workflow_bundle: String,
}

impl Default for Authored {
    fn default() -> Self {
        Authored {
            min_protocol: PROTOCOL_VERSION,
            max_protocol: PROTOCOL_VERSION,
            workflow_bundle: String::new(),
        }
    }
}

/// Stores the authored rules (the central's own).
pub async fn store_authored(pool: &SqlitePool, authored: &Authored) -> sqlx::Result<()> {
    let text = serde_json::to_string(authored).map_err(|e| sqlx::Error::Encode(Box::new(e)))?;
    meta_set(pool, RULES_KEY, &text).await
}

/// The rules this daemon publishes as the central: the stored ones (defaults `min = max =
/// PROTOCOL_VERSION`, empty bundle) plus this machine's id. Not meaningful on a node.
pub async fn current(pool: &SqlitePool) -> sqlx::Result<Rules> {
    let authored: Authored = meta_get(pool, RULES_KEY)
        .await?
        .and_then(|text| serde_json::from_str(&text).ok())
        .unwrap_or_default();
    Ok(Rules {
        protocol: PROTOCOL_VERSION,
        min_protocol: authored.min_protocol,
        max_protocol: authored.max_protocol,
        workflow_bundle: authored.workflow_bundle,
        central_machine_id: crate::machine_id::get_or_create(pool).await?,
    })
}

/// Whether a node announcing `node_protocol` is inside the window.
pub fn accepts(rules: &Rules, node_protocol: u32) -> bool {
    (rules.min_protocol..=rules.max_protocol).contains(&node_protocol)
}

/// Keeps the node's copy of the rules it last received from its central.
pub async fn store_copy(pool: &SqlitePool, rules: &Rules) -> sqlx::Result<()> {
    let text = serde_json::to_string(rules).map_err(|e| sqlx::Error::Encode(Box::new(e)))?;
    meta_set(pool, RULES_COPY_KEY, &text).await
}

/// The node's copy, `None` before the first one arrived (or if it is unreadable).
pub async fn stored_copy(pool: &SqlitePool) -> Option<Rules> {
    let text = meta_get(pool, RULES_COPY_KEY).await.ok().flatten()?;
    serde_json::from_str(&text).ok()
}

/// What the central last said about this node's protocol.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verdict {
    Ok,
    Outdated,
}

impl Verdict {
    fn as_str(self) -> &'static str {
        match self {
            Verdict::Ok => "ok",
            Verdict::Outdated => "outdated",
        }
    }
}

/// Records the node's last verdict from the central (`schema_meta` `central.verdict`).
pub async fn store_verdict(pool: &SqlitePool, verdict: Verdict) -> sqlx::Result<()> {
    meta_set(pool, VERDICT_KEY, verdict.as_str()).await
}

impl Verdict {
    /// Parses the text stored under `central.verdict`; `None` for anything unknown.
    pub(super) fn from_stored(text: &str) -> Option<Verdict> {
        match text {
            "ok" => Some(Verdict::Ok),
            "outdated" => Some(Verdict::Outdated),
            _ => None,
        }
    }
}

/// The stored verdict, `None` before the first push got an answer.
pub async fn stored_verdict(pool: &SqlitePool) -> sqlx::Result<Option<Verdict>> {
    Ok(meta_get(pool, VERDICT_KEY)
        .await?
        .and_then(|text| Verdict::from_stored(&text)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::central::role::{self, Role};

    #[tokio::test]
    async fn rules_default_to_the_built_in_protocol_and_name_the_central() {
        let pool = crate::testdb::fresh_pool().await;
        role::set(&pool, Role::Central).await.unwrap();
        let rules = current(&pool).await.unwrap();
        assert_eq!(rules.protocol, PROTOCOL_VERSION);
        assert_eq!(rules.min_protocol, PROTOCOL_VERSION);
        assert_eq!(rules.max_protocol, PROTOCOL_VERSION);
        assert_eq!(
            rules.central_machine_id,
            crate::machine_id::get_or_create(&pool).await.unwrap()
        );
    }

    fn window(min: u32, max: u32) -> Rules {
        Rules {
            protocol: PROTOCOL_VERSION,
            min_protocol: min,
            max_protocol: max,
            workflow_bundle: String::new(),
            central_machine_id: "m".into(),
        }
    }

    #[test]
    fn accepts_only_inside_the_window() {
        let rules = window(2, 3);
        assert!(!accepts(&rules, 1));
        assert!(accepts(&rules, 2));
        assert!(accepts(&rules, 3));
        assert!(!accepts(&rules, 4));
    }

    #[tokio::test]
    async fn the_node_copy_round_trips_and_is_absent_before_the_first() {
        let pool = crate::testdb::fresh_pool().await;
        assert_eq!(stored_copy(&pool).await, None);
        let rules = window(1, 2);
        store_copy(&pool, &rules).await.unwrap();
        assert_eq!(stored_copy(&pool).await, Some(rules));
    }

    #[tokio::test]
    async fn authored_rules_are_published_by_current() {
        let pool = crate::testdb::fresh_pool().await;
        store_authored(
            &pool,
            &Authored {
                min_protocol: 1,
                max_protocol: 4,
                workflow_bundle: "b1".into(),
            },
        )
        .await
        .unwrap();
        let rules = current(&pool).await.unwrap();
        assert_eq!((rules.min_protocol, rules.max_protocol), (1, 4));
        assert_eq!(rules.workflow_bundle, "b1");
    }

    #[tokio::test]
    async fn the_verdict_round_trips() {
        let pool = crate::testdb::fresh_pool().await;
        assert_eq!(stored_verdict(&pool).await.unwrap(), None);
        store_verdict(&pool, Verdict::Outdated).await.unwrap();
        assert_eq!(
            stored_verdict(&pool).await.unwrap(),
            Some(Verdict::Outdated)
        );
        store_verdict(&pool, Verdict::Ok).await.unwrap();
        assert_eq!(stored_verdict(&pool).await.unwrap(), Some(Verdict::Ok));
    }
}
