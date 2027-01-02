//! The central's receiving side: applies the batches its nodes push, idempotently, into
//! `replica_rows` (migration 0324), and sums native and replicated runs together.
//!
//! The machine a row is stored under is always the authenticated node device's, never anything the
//! payload claims. State kinds are replaced only by an equal or newer `seq`, so a late duplicate
//! never rolls a row back; append-only kinds keep their first payload. A batch is one transaction.

use serde::{Deserialize, Serialize};
use sqlx::{SqliteConnection, SqlitePool};

use super::context::entries::{self, Entry, EntryKind};
use super::context::files::{self, CONTEXT_FILE_KIND, FileVersion};
use super::context::lessons;
use super::outbox::CONTEXT_ENTRY_KIND;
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
/// Kinds that are written once and never change. (`project` and `context_entry` are accepted too:
/// they feed `central::registry` and the context tables, not `replica_rows`.)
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
    // `project` items first (a stable sort keeps the rest in order): a descriptor and the entries
    // that name its project may travel in one batch, in any order.
    let mut ordered: Vec<&Item> = items.iter().collect();
    ordered.sort_by_key(|item| item.kind != "project");
    for item in ordered {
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
        } else if item.kind == CONTEXT_ENTRY_KIND {
            // Left unacknowledged when it is malformed or its project is not resolvable yet: the
            // node keeps it and sends it again once the `project` descriptor has landed.
            if !apply_entry(&mut tx, authed_machine_id, item).await? {
                continue;
            }
        } else if item.kind == CONTEXT_FILE_KIND {
            // Same rule as entries: unacknowledged while malformed or the project is unknown. A
            // refused path, an oversize file or a secret is dropped and acknowledged.
            if !apply_file(&mut tx, authed_machine_id, item).await? {
                continue;
            }
        } else if item.kind == lessons::LESSON_KIND {
            // Same rule again; what may not travel is dropped and acknowledged.
            let p = &item.payload;
            if p["share_id"].as_str() != Some(item.source_id.as_str()) {
                continue;
            }
            let slug = p["slug"].as_str().unwrap_or_default();
            let Some(uid) = resolve_uid(&mut tx, authed_machine_id, slug, p).await? else {
                continue;
            };
            if !lessons::ingest(&mut tx, &uid, authed_machine_id, p).await? {
                continue;
            }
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

/// Applies one `context_entry` item into the central's own tables. The project is resolved from
/// the payload's slug and remote among the projects the authenticated machine registered; the
/// origin is always that machine, whatever the payload claims. Returns `false` when the item is
/// malformed or its project is unknown.
async fn apply_entry(
    conn: &mut SqliteConnection,
    machine_id: &str,
    item: &Item,
) -> sqlx::Result<bool> {
    let Some(entry) = entry_of(item, machine_id) else {
        return Ok(false);
    };
    let Some(uid) = resolve_uid(conn, machine_id, &entry.project_id, &item.payload).await? else {
        return Ok(false);
    };
    // A secret is quarantined and the item still acknowledged (it will never become acceptable).
    entries::store_on_central_in(conn, &uid, &entry).await?;
    Ok(true)
}

/// The uid of the project a payload names (`slug` given, `remote` read from the payload) among the
/// projects `machine_id` registered, or `None`.
async fn resolve_uid(
    conn: &mut SqliteConnection,
    machine_id: &str,
    slug: &str,
    payload: &serde_json::Value,
) -> sqlx::Result<Option<String>> {
    let remote = payload["remote"]
        .as_str()
        .map(super::registry::normalize_remote)
        .filter(|r| !r.is_empty());
    sqlx::query_scalar(
        "SELECT p.project_uid FROM central_projects p
         JOIN central_project_nodes n ON n.project_uid = p.project_uid
         WHERE n.machine_id = ? AND p.slug = ?
           AND ((? IS NULL AND p.remote IS NULL) OR p.remote = ?)
         ORDER BY n.last_seen DESC, p.project_uid LIMIT 1",
    )
    .bind(machine_id)
    .bind(slug)
    .bind(&remote)
    .bind(&remote)
    .fetch_optional(conn)
    .await
}

/// Applies one `context_file` item through `files::ingest_version`. The origin is the authenticated
/// machine; the sha is recomputed from the content. `false` when malformed or the project unknown.
async fn apply_file(
    conn: &mut SqliteConnection,
    machine_id: &str,
    item: &Item,
) -> sqlx::Result<bool> {
    let p = &item.payload;
    let (Some(version_id), Some(slug), Some(rel_path), Some(content), Some(created_at)) = (
        p["version_id"].as_str().filter(|id| *id == item.source_id),
        p["slug"].as_str(),
        p["rel_path"].as_str(),
        p["content"].as_str(),
        p["created_at"].as_str(),
    ) else {
        return Ok(false);
    };
    let Some(uid) = resolve_uid(conn, machine_id, slug, p).await? else {
        return Ok(false);
    };
    let v = FileVersion {
        version_id: version_id.to_owned(),
        project_id: slug.to_owned(),
        rel_path: rel_path.to_owned(),
        sha256: String::new(),
        content: content.to_owned(),
        origin_machine_id: machine_id.to_owned(),
        parent_version_id: p["parent_version_id"].as_str().map(str::to_owned),
        created_at: created_at.to_owned(),
    };
    files::ingest_version(conn, &uid, v).await?;
    Ok(true)
}

/// The entry a `context_entry` payload describes, with `machine_id` as its origin and the payload's
/// slug as its display `project_id`. `None` when a field is missing or the id is not the item's.
fn entry_of(item: &Item, machine_id: &str) -> Option<Entry> {
    let p = &item.payload;
    let entry_id = p["entry_id"].as_str().filter(|id| *id == item.source_id)?;
    let supersedes = p["supersedes"]
        .as_array()?
        .iter()
        .map(|v| v.as_str().map(str::to_owned))
        .collect::<Option<Vec<_>>>()?;
    Some(Entry {
        entry_id: entry_id.to_owned(),
        project_id: p["slug"].as_str()?.to_owned(),
        kind: EntryKind::parse(p["kind"].as_str()?)?,
        origin_machine_id: machine_id.to_owned(),
        topic: p["topic"].as_str()?.to_owned(),
        body: p["body"].as_str()?.to_owned(),
        supersedes,
        created_at: p["created_at"].as_str()?.to_owned(),
    })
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

    mod context_entries {
        use super::*;
        use crate::central::context::entries::{self, EntryKind};
        use crate::central::context::view::{ViewHeader, render};
        use crate::central::role::{self, Role};
        use crate::central::{payload, registry};

        const REMOTE: &str = "https://h/x/app.git";
        const T: &str = "2026-11-22T10:00:00.000Z";

        fn project_item(slug: &str, remote: Option<&str>) -> Item {
            Item {
                kind: "project".into(),
                source_id: slug.into(),
                seq: 1,
                payload: json!({ "slug": slug, "remote": remote }),
            }
        }

        fn entry_item(id: &str, slug: &str, remote: Option<&str>, body: &str) -> Item {
            Item {
                kind: "context_entry".into(),
                source_id: id.into(),
                seq: 1,
                payload: json!({
                    "entry_id": id, "slug": slug, "remote": remote, "kind": "memory",
                    "topic": "t", "body": body, "supersedes": [], "created_at": T,
                }),
            }
        }

        async fn push(pool: &SqlitePool, machine: &str, items: &[Item]) -> Vec<Ack> {
            apply(pool, &rules(), machine, PROTOCOL_VERSION, items)
                .await
                .unwrap()
        }

        async fn count(pool: &SqlitePool, table: &str) -> i64 {
            // Safe: test helper, `table` is always a literal table name.
            sqlx::query_scalar(sqlx::AssertSqlSafe(format!("SELECT COUNT(*) FROM {table}")))
                .fetch_one(pool)
                .await
                .unwrap()
        }

        async fn logged_ids(pool: &SqlitePool) -> Vec<String> {
            sqlx::query_scalar("SELECT item_id FROM context_log ORDER BY item_id")
                .fetch_all(pool)
                .await
                .unwrap()
        }

        async fn two_entries_each(pool: &SqlitePool, order: [&str; 2]) {
            for machine in order {
                let items = [
                    entry_item(&format!("{machine}-1"), "app", Some(REMOTE), "one"),
                    entry_item(&format!("{machine}-2"), "app", Some(REMOTE), "two"),
                ];
                let mut batch = vec![project_item("app", Some(REMOTE))];
                batch.extend(items);
                assert_eq!(push(pool, machine, &batch).await.len(), 3);
            }
        }

        #[tokio::test]
        async fn the_same_entry_batch_twice_leaves_one_log_row() {
            let pool = crate::testdb::fresh_pool().await;
            let batch = [
                project_item("app", Some(REMOTE)),
                entry_item("e1", "app", Some(REMOTE), "fact"),
            ];
            let first = push(&pool, "node-a", &batch).await;
            let second = push(&pool, "node-a", &batch).await;
            assert_eq!(first.len(), 2);
            assert_eq!(first.len(), second.len());
            assert_eq!(count(&pool, "context_log").await, 1);
            assert_eq!(count(&pool, "context_entries").await, 1);
        }

        #[tokio::test]
        async fn two_nodes_offline_entries_merge_to_the_union() {
            let ab = crate::testdb::fresh_pool().await;
            two_entries_each(&ab, ["node-a", "node-b"]).await;
            let ba = crate::testdb::fresh_pool().await;
            two_entries_each(&ba, ["node-b", "node-a"]).await;
            assert_eq!(logged_ids(&ab).await.len(), 4);
            assert_eq!(logged_ids(&ab).await, logged_ids(&ba).await);
            let uids: Vec<String> =
                sqlx::query_scalar("SELECT DISTINCT project_uid FROM context_log")
                    .fetch_all(&ab)
                    .await
                    .unwrap();
            assert_eq!(uids.len(), 1, "one project for the same slug and remote");
        }

        #[tokio::test]
        async fn the_central_as_target_renders_the_union() {
            let pool = crate::testdb::fresh_pool().await;
            role::set(&pool, Role::Central).await.unwrap();
            let own = crate::machine_id::get_or_create(&pool).await.unwrap();
            // What `register_local` does for the central's own project.
            registry::assign(&pool, "app", Some(REMOTE), &own, T)
                .await
                .unwrap();
            two_entries_each(&pool, ["node-a", "node-b"]).await;
            entries::append(&pool, "app", EntryKind::Memory, "t", "central fact", &[])
                .await
                .unwrap();
            let header = ViewHeader {
                memory: "# Memory".into(),
                decisions: "# Decisions".into(),
            };
            let views = render(&pool, "app", &header).await.unwrap();
            // Both nodes wrote "one" and "two": every entry is kept, and the view
            // says each fact once.
            assert_eq!(views.memory.matches("\n- ").count(), 3, "{}", views.memory);
            for fact in ["one", "two"] {
                assert_eq!(views.memory.matches(fact).count(), 1, "{}", views.memory);
            }
            assert!(views.memory.contains("central fact"));
            assert_eq!(count(&pool, "context_entries").await, 5);
            let unset: i64 = sqlx::query_scalar(
                "SELECT COUNT(*) FROM context_entries WHERE project_uid IS NULL",
            )
            .fetch_one(&pool)
            .await
            .unwrap();
            assert_eq!(unset, 0);
        }

        #[tokio::test]
        async fn an_entry_for_a_project_the_central_cannot_resolve_is_not_acked_and_lands_after_the_descriptor()
         {
            let pool = crate::testdb::fresh_pool().await;
            let entry = entry_item("e1", "app", Some(REMOTE), "fact");
            let early = push(&pool, "node-a", std::slice::from_ref(&entry)).await;
            assert!(early.is_empty());
            assert_eq!(count(&pool, "context_log").await, 0);
            assert_eq!(count(&pool, "context_entries").await, 0);

            push(&pool, "node-a", &[project_item("app", Some(REMOTE))]).await;
            assert_eq!(push(&pool, "node-a", &[entry]).await.len(), 1);
            assert_eq!(count(&pool, "context_log").await, 1);
        }

        #[tokio::test]
        async fn a_project_item_in_the_same_batch_is_applied_before_its_entries() {
            let pool = crate::testdb::fresh_pool().await;
            let batch = [
                entry_item("e1", "app", Some(REMOTE), "fact"),
                project_item("app", Some(REMOTE)),
            ];
            assert_eq!(push(&pool, "node-a", &batch).await.len(), 2);
            assert_eq!(count(&pool, "context_log").await, 1);
        }

        #[tokio::test]
        async fn the_payload_origin_is_ignored_the_authenticated_machine_wins() {
            let pool = crate::testdb::fresh_pool().await;
            let mut entry = entry_item("e1", "app", Some(REMOTE), "fact");
            entry.payload["origin_machine_id"] = json!("someone-else");
            entry.payload["machine_id"] = json!("someone-else");
            push(&pool, "node-a", &[project_item("app", Some(REMOTE)), entry]).await;
            let log: String = sqlx::query_scalar("SELECT origin_machine_id FROM context_log")
                .fetch_one(&pool)
                .await
                .unwrap();
            let stored: String =
                sqlx::query_scalar("SELECT origin_machine_id FROM context_entries")
                    .fetch_one(&pool)
                    .await
                    .unwrap();
            assert_eq!((log.as_str(), stored.as_str()), ("node-a", "node-a"));
        }

        #[tokio::test]
        async fn an_ingested_entry_with_a_secret_is_quarantined_acked_and_not_logged_as_an_entry() {
            let pool = crate::testdb::fresh_pool().await;
            let secret = "key sk-ant-api03-abcdefghijklmnopqrstuvwxyz";
            let batch = [
                project_item("app", Some(REMOTE)),
                entry_item("e1", "app", Some(REMOTE), secret),
            ];
            assert_eq!(push(&pool, "node-a", &batch).await.len(), 2);
            assert_eq!(count(&pool, "context_entries").await, 0);
            assert_eq!(count(&pool, "context_log").await, 0);
            assert_eq!(count(&pool, "context_quarantine").await, 1);
        }

        #[tokio::test]
        async fn two_remote_less_projects_with_the_same_slug_stay_apart_on_the_central() {
            let pool = crate::testdb::fresh_pool().await;
            for (machine, id, body) in [("node-a", "ea", "from a"), ("node-b", "eb", "from b")] {
                let batch = [
                    project_item("notes", None),
                    entry_item(id, "notes", None, body),
                ];
                assert_eq!(push(&pool, machine, &batch).await.len(), 2);
            }
            let uids: Vec<String> =
                sqlx::query_scalar("SELECT project_uid FROM context_log ORDER BY item_id")
                    .fetch_all(&pool)
                    .await
                    .unwrap();
            assert_eq!(uids.len(), 2);
            assert_ne!(uids[0], uids[1]);
            for (uid, body) in uids.iter().zip(["from a", "from b"]) {
                let live = entries::live_by_uid(&pool, uid, EntryKind::Memory)
                    .await
                    .unwrap();
                assert_eq!(live.len(), 1);
                assert_eq!(live[0].body, body);
            }
        }

        #[tokio::test]
        async fn the_logged_payload_is_the_wire_form_with_the_registered_slug() {
            let pool = crate::testdb::fresh_pool().await;
            let batch = [
                project_item("app", Some(REMOTE)),
                entry_item("e1", "app", Some(REMOTE), "fact"),
            ];
            push(&pool, "node-a", &batch).await;
            let text: String = sqlx::query_scalar("SELECT payload FROM context_log")
                .fetch_one(&pool)
                .await
                .unwrap();
            let logged: serde_json::Value = serde_json::from_str(&text).unwrap();
            let entry = entries::get(&pool, "e1").await.unwrap().unwrap();
            assert_eq!(logged, payload::entry_json(&entry, "app", Some(REMOTE)));
        }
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
