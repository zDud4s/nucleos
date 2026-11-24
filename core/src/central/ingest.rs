//! The central's receiving side: applies the batches its nodes push, idempotently, into
//! `replica_rows` (migration 0324), and sums native and replicated runs together.
//!
//! The machine a row is stored under is always the authenticated node device's, never anything the
//! payload claims. State kinds are replaced only by an equal or newer `seq`, so a late duplicate
//! never rolls a row back; append-only kinds keep their first payload. A batch is one transaction.

use serde::{Deserialize, Serialize};
use sqlx::SqlitePool;

use super::rules::{Rules, accepts};

/// One row a node pushes: its kind, the source row's key on the node, the node's change counter and
/// the slim projection (`central::payload`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Item {
    pub kind: String,
    pub source_id: String,
    pub seq: i64,
    pub payload: serde_json::Value,
}

/// The acknowledgement of one item: what the node deletes from its outbox (when `seq` still matches).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Ack {
    pub kind: String,
    pub source_id: String,
    pub seq: i64,
}

/// The wire answer of `POST /central/ingest`: the acknowledged items, or a refusal naming why the
/// batch was not applied.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct PushReply {
    pub accepted: Vec<Ack>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub refusal: Option<String>,
}

#[derive(Debug)]
pub enum IngestError {
    /// The node's protocol is outside the central's window.
    Outdated,
    /// The authenticated machine is the central itself: a node must never push as the central.
    SelfAddressed,
    /// A kind this central does not know. `apply` skips such an item rather than failing the batch;
    /// the variant is for callers that validate a single item.
    UnknownKind(String),
    Storage(sqlx::Error),
}

impl From<sqlx::Error> for IngestError {
    fn from(error: sqlx::Error) -> Self {
        IngestError::Storage(error)
    }
}

impl std::fmt::Display for IngestError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            IngestError::Outdated => write!(f, "protocol outdated"),
            IngestError::SelfAddressed => {
                write!(f, "batch addressed from the central's own machine")
            }
            IngestError::UnknownKind(kind) => write!(f, "unknown kind {kind}"),
            IngestError::Storage(error) => write!(f, "storage: {error}"),
        }
    }
}

impl std::error::Error for IngestError {}

/// Kinds whose row is replaced by a newer state of the same source row.
const STATE_KINDS: &[&str] = &["runs", "devtime_sessions", "quota_readings"];
/// Kinds that are written once and never change. (`project` is the third accepted kind: it feeds
/// `central::registry`, not `replica_rows`.)
const APPEND_ONLY_KINDS: &[&str] = &["workflow_records", "quota_history"];

/// Applies one batch from the node authenticated as `authed_machine_id`. Returns the acks of the
/// items it processed (applied, or recognised as older than what it holds); an item of an unknown
/// kind is left out, so the node keeps it and the rest of the batch still lands.
pub async fn apply(
    pool: &SqlitePool,
    rules: &Rules,
    authed_machine_id: &str,
    protocol: u32,
    items: &[Item],
) -> Result<Vec<Ack>, IngestError> {
    if authed_machine_id == rules.central_machine_id {
        return Err(IngestError::SelfAddressed);
    }
    if !accepts(rules, protocol) {
        return Err(IngestError::Outdated);
    }
    let mut tx = pool.begin().await?;
    let mut acks = Vec::with_capacity(items.len());
    for item in items {
        let payload = item.payload.to_string();
        if STATE_KINDS.contains(&item.kind.as_str()) {
            sqlx::query(
                "INSERT INTO replica_rows (machine_id, kind, source_id, payload, source_seq, received_at) \
                 VALUES (?, ?, ?, ?, ?, strftime('%Y-%m-%dT%H:%M:%fZ', 'now')) \
                 ON CONFLICT (machine_id, kind, source_id) DO UPDATE SET \
                     payload = excluded.payload, source_seq = excluded.source_seq, \
                     received_at = excluded.received_at \
                 WHERE excluded.source_seq >= replica_rows.source_seq",
            )
            .bind(authed_machine_id)
            .bind(&item.kind)
            .bind(&item.source_id)
            .bind(&payload)
            .bind(item.seq)
            .execute(&mut *tx)
            .await?;
        } else if APPEND_ONLY_KINDS.contains(&item.kind.as_str()) {
            sqlx::query(
                "INSERT INTO replica_rows (machine_id, kind, source_id, payload, source_seq, received_at) \
                 VALUES (?, ?, ?, ?, ?, strftime('%Y-%m-%dT%H:%M:%fZ', 'now')) \
                 ON CONFLICT (machine_id, kind, source_id) DO NOTHING",
            )
            .bind(authed_machine_id)
            .bind(&item.kind)
            .bind(&item.source_id)
            .bind(&payload)
            .bind(item.seq)
            .execute(&mut *tx)
            .await?;
        } else if item.kind == "project" {
            // The project registry, not a replica row: the uid is the central's to mint.
            let Some(slug) = item.payload["slug"].as_str() else {
                continue;
            };
            let remote = item.payload["remote"].as_str();
            let stamp = chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
            super::registry::assign_in(&mut tx, slug, remote, authed_machine_id, &stamp).await?;
        } else {
            continue;
        }
        acks.push(Ack {
            kind: item.kind.clone(),
            source_id: item.source_id.clone(),
            seq: item.seq,
        });
    }
    tx.commit().await?;
    Ok(acks)
}

/// Runs and their cost across the central's own and every node's, optionally for one machine.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct Totals {
    pub runs: i64,
    pub cost_usd: f64,
}

pub async fn totals(pool: &SqlitePool, machine: Option<&str>) -> sqlx::Result<Totals> {
    let (runs, cost_usd): (i64, f64) = sqlx::query_as(
        "SELECT COUNT(*), COALESCE(SUM(cost_usd), 0.0) FROM unified_runs \
         WHERE (? IS NULL OR machine_id = ?)",
    )
    .bind(machine)
    .bind(machine)
    .fetch_one(pool)
    .await?;
    Ok(Totals { runs, cost_usd })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::central::PROTOCOL_VERSION;
    use serde_json::json;

    const CENTRAL: &str = "central-m";

    fn rules() -> Rules {
        Rules {
            protocol: PROTOCOL_VERSION,
            min_protocol: PROTOCOL_VERSION,
            max_protocol: PROTOCOL_VERSION,
            workflow_bundle: String::new(),
            central_machine_id: CENTRAL.into(),
        }
    }

    fn run_item(id: &str, seq: i64, cost: f64) -> Item {
        Item {
            kind: "runs".into(),
            source_id: id.into(),
            seq,
            payload: json!({ "id": id, "status": "done", "cost_usd": cost }),
        }
    }

    async fn rows(pool: &SqlitePool) -> i64 {
        sqlx::query_scalar("SELECT COUNT(*) FROM replica_rows")
            .fetch_one(pool)
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn the_same_batch_twice_leaves_one_row_per_key_and_equal_totals() {
        let pool = crate::testdb::fresh_pool().await;
        let batch = vec![run_item("1", 1, 0.5), run_item("2", 1, 0.25)];
        let first = apply(&pool, &rules(), "node-a", PROTOCOL_VERSION, &batch)
            .await
            .unwrap();
        let before = totals(&pool, None).await.unwrap();
        let second = apply(&pool, &rules(), "node-a", PROTOCOL_VERSION, &batch)
            .await
            .unwrap();
        assert_eq!(first, second);
        assert_eq!(rows(&pool).await, 2);
        assert_eq!(totals(&pool, None).await.unwrap(), before);
        assert_eq!(before.runs, 2);
        assert!((before.cost_usd - 0.75).abs() < 1e-9);
    }

    #[tokio::test]
    async fn a_later_seq_replaces_the_run_and_an_older_one_does_not() {
        let pool = crate::testdb::fresh_pool().await;
        apply(
            &pool,
            &rules(),
            "node-a",
            PROTOCOL_VERSION,
            &[run_item("1", 2, 1.0)],
        )
        .await
        .unwrap();
        apply(
            &pool,
            &rules(),
            "node-a",
            PROTOCOL_VERSION,
            &[run_item("1", 3, 2.0)],
        )
        .await
        .unwrap();
        // The late duplicate of seq 2 arrives after seq 3.
        let acks = apply(
            &pool,
            &rules(),
            "node-a",
            PROTOCOL_VERSION,
            &[run_item("1", 2, 1.0)],
        )
        .await
        .unwrap();
        assert_eq!(acks.len(), 1, "an old item is still acknowledged");
        let t = totals(&pool, Some("node-a")).await.unwrap();
        assert_eq!(t.runs, 1);
        assert!((t.cost_usd - 2.0).abs() < 1e-9);
    }

    #[tokio::test]
    async fn a_native_run_and_a_replica_run_each_count_once() {
        let pool = crate::testdb::fresh_pool().await;
        sqlx::query(
            "INSERT INTO runs (id, prompt, status, created_at, cost_usd, machine_id) \
             VALUES (7, 'p', 'done', 't', 1.0, ?)",
        )
        .bind(CENTRAL)
        .execute(&pool)
        .await
        .unwrap();
        apply(
            &pool,
            &rules(),
            "node-a",
            PROTOCOL_VERSION,
            &[run_item("7", 1, 3.0)],
        )
        .await
        .unwrap();
        assert_eq!(totals(&pool, None).await.unwrap().runs, 2);
        assert_eq!(totals(&pool, Some(CENTRAL)).await.unwrap().runs, 1);
        assert_eq!(totals(&pool, Some("node-a")).await.unwrap().runs, 1);
    }

    #[tokio::test]
    async fn a_batch_addressed_from_the_centrals_own_machine_id_is_refused() {
        let pool = crate::testdb::fresh_pool().await;
        let result = apply(
            &pool,
            &rules(),
            CENTRAL,
            PROTOCOL_VERSION,
            &[run_item("1", 1, 1.0)],
        )
        .await;
        assert!(matches!(result, Err(IngestError::SelfAddressed)));
        assert_eq!(rows(&pool).await, 0);
    }

    #[tokio::test]
    async fn the_machine_id_in_the_payload_is_ignored() {
        let pool = crate::testdb::fresh_pool().await;
        let mut item = run_item("1", 1, 1.0);
        item.payload["machine_id"] = json!("someone-else");
        apply(&pool, &rules(), "node-a", PROTOCOL_VERSION, &[item])
            .await
            .unwrap();
        let stored: String = sqlx::query_scalar("SELECT machine_id FROM replica_rows")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(stored, "node-a");
        assert_eq!(totals(&pool, Some("someone-else")).await.unwrap().runs, 0);
    }

    #[tokio::test]
    async fn workflow_records_are_append_only() {
        let pool = crate::testdb::fresh_pool().await;
        let item = |text: &str| Item {
            kind: "workflow_records".into(),
            source_id: "5".into(),
            seq: 1,
            payload: json!({ "text": text }),
        };
        apply(
            &pool,
            &rules(),
            "node-a",
            PROTOCOL_VERSION,
            &[item("first")],
        )
        .await
        .unwrap();
        apply(
            &pool,
            &rules(),
            "node-a",
            PROTOCOL_VERSION,
            &[item("second")],
        )
        .await
        .unwrap();
        let payload: String = sqlx::query_scalar("SELECT payload FROM replica_rows")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert!(payload.contains("first") && !payload.contains("second"));
    }

    #[tokio::test]
    async fn an_outdated_protocol_is_refused_and_writes_nothing() {
        let pool = crate::testdb::fresh_pool().await;
        let result = apply(
            &pool,
            &rules(),
            "node-a",
            PROTOCOL_VERSION + 1,
            &[run_item("1", 1, 1.0)],
        )
        .await;
        assert!(matches!(result, Err(IngestError::Outdated)));
        assert_eq!(rows(&pool).await, 0);
    }

    #[tokio::test]
    async fn a_project_item_registers_the_project_under_the_authenticated_machine() {
        let pool = crate::testdb::fresh_pool().await;
        let item = |remote: &str| Item {
            kind: "project".into(),
            source_id: "app".into(),
            seq: 1,
            payload: json!({ "slug": "app", "remote": remote, "machine_id": "someone-else" }),
        };
        let acks = apply(
            &pool,
            &rules(),
            "node-a",
            PROTOCOL_VERSION,
            &[item("https://h/x/app.git")],
        )
        .await
        .unwrap();
        assert_eq!(acks.len(), 1);
        apply(
            &pool,
            &rules(),
            "node-b",
            PROTOCOL_VERSION,
            &[item("https://H/x/app")],
        )
        .await
        .unwrap();
        let view = crate::central::registry::snapshot(&pool).await.unwrap();
        assert_eq!(view.projects.len(), 1);
        let machines: Vec<&str> = view.projects[0]
            .machines
            .iter()
            .map(|m| m.machine_id.as_str())
            .collect();
        assert_eq!(machines, ["node-a", "node-b"]);
        assert_eq!(rows(&pool).await, 0, "the registry is not a replica row");
    }

    #[tokio::test]
    async fn one_unknown_kind_does_not_reject_the_rest() {
        let pool = crate::testdb::fresh_pool().await;
        let odd = Item {
            kind: "mystery".into(),
            source_id: "x".into(),
            seq: 1,
            payload: json!({}),
        };
        let acks = apply(
            &pool,
            &rules(),
            "node-a",
            PROTOCOL_VERSION,
            &[odd, run_item("1", 1, 1.0)],
        )
        .await
        .unwrap();
        assert_eq!(acks.len(), 1);
        assert_eq!(acks[0].kind, "runs");
        assert_eq!(rows(&pool).await, 1);
    }

    /// Pushes everything due in `pool`'s outbox into the same pool as if it were the central, then
    /// acknowledges it, like one sender tick.
    async fn push_outbox(pool: &SqlitePool) {
        let batch = crate::central::outbox::next_batch(pool, 100).await.unwrap();
        let mut items = Vec::new();
        for row in &batch {
            let payload = crate::central::payload::build(pool, row)
                .await
                .unwrap()
                .unwrap();
            items.push(Item {
                kind: row.kind.clone(),
                source_id: row.source_id.clone(),
                seq: row.seq,
                payload,
            });
        }
        apply(pool, &rules(), "node-a", PROTOCOL_VERSION, &items)
            .await
            .unwrap();
        crate::central::outbox::ack(pool, &batch).await.unwrap();
    }

    #[tokio::test]
    async fn a_change_after_an_ack_still_reaches_the_central() {
        let pool = crate::testdb::fresh_pool().await;
        crate::central::meta_set(&pool, crate::central::LINK_KEY, "{}")
            .await
            .unwrap();
        let id = sqlx::query(
            "INSERT INTO runs (prompt, status, created_at) VALUES ('p', 'running', 't')",
        )
        .execute(&pool)
        .await
        .unwrap()
        .last_insert_rowid();
        // Several changes inside one poll, then the push and its ack deletes the outbox row.
        for _ in 0..3 {
            sqlx::query("UPDATE runs SET cost_usd = COALESCE(cost_usd, 0) + 1 WHERE id = ?")
                .bind(id)
                .execute(&pool)
                .await
                .unwrap();
        }
        push_outbox(&pool).await;
        let stored = |pool: SqlitePool| async move {
            sqlx::query_as::<_, (String, i64)>(
                "SELECT payload, source_seq FROM replica_rows WHERE kind = 'runs'",
            )
            .fetch_one(&pool)
            .await
            .unwrap()
        };
        let (_, first_seq) = stored(pool.clone()).await;

        // The outbox seq is unix-millis: let one millisecond pass so the second push is strictly newer.
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        sqlx::query("UPDATE runs SET status = 'completed' WHERE id = ?")
            .bind(id)
            .execute(&pool)
            .await
            .unwrap();
        push_outbox(&pool).await;
        let (payload, second_seq) = stored(pool.clone()).await;
        assert!(second_seq > first_seq);
        assert!(
            payload.contains("completed"),
            "the central kept a stale row: {payload}"
        );
    }

    #[tokio::test]
    async fn a_seq_ahead_of_the_clock_survives_the_ack() {
        let pool = crate::testdb::fresh_pool().await;
        crate::central::meta_set(&pool, crate::central::LINK_KEY, "{}")
            .await
            .unwrap();
        let id = sqlx::query(
            "INSERT INTO runs (prompt, status, created_at) VALUES ('p', 'running', 't')",
        )
        .execute(&pool)
        .await
        .unwrap()
        .last_insert_rowid();
        let queued_seq = |pool: SqlitePool| async move {
            sqlx::query_scalar::<_, i64>("SELECT seq FROM outbox WHERE kind = 'runs'")
                .fetch_one(&pool)
                .await
                .unwrap()
        };
        let mut seen = vec![queued_seq(pool.clone()).await];
        // Many changes in one burst push seq well past the clock.
        for _ in 0..50 {
            sqlx::query("UPDATE runs SET cost_usd = COALESCE(cost_usd, 0) + 1 WHERE id = ?")
                .bind(id)
                .execute(&pool)
                .await
                .unwrap();
            seen.push(queued_seq(pool.clone()).await);
        }
        push_outbox(&pool).await;
        let gone: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM outbox")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(gone, 0, "the ack should have deleted the outbox row");

        sqlx::query("UPDATE runs SET status = 'completed' WHERE id = ?")
            .bind(id)
            .execute(&pool)
            .await
            .unwrap();
        let after = queued_seq(pool.clone()).await;
        let highest = *seen.iter().max().unwrap();
        assert!(
            after > highest,
            "seq {after} after the ack is not above the earlier {highest}"
        );
    }
}
