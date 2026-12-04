//! What the central's metric screens read beyond its own tables: the machines it can name, and the
//! per-day devtime rows the nodes replicated (`replica_rows` kind `devtime_sessions`, migration
//! 0324). The runs and quota figures are plain SQL over the `unified_*` views (0324, 0326); the
//! devtime day rows need `json_each`, so they are expanded here, into the shapes the analytics
//! assembly already sums.

use serde::Serialize;
use sqlx::SqlitePool;

use super::registry::MachineLabel;
pub use super::span_days::{SpanDayRow, bucket_of};

/// This machine, then every node device with a bound machine id, by name. The central's own name
/// is its host name. A node paired twice appears once, under its latest device's name.
pub async fn machines(pool: &SqlitePool) -> sqlx::Result<Vec<MachineLabel>> {
    let own = crate::machine_id::get_or_create(pool).await?;
    let rows: Vec<(String, String)> = sqlx::query_as(
        "SELECT machine_id, name FROM remote_devices
          WHERE kind = 'node' AND machine_id IS NOT NULL
          ORDER BY id DESC",
    )
    .fetch_all(pool)
    .await?;
    let mut nodes: Vec<MachineLabel> = Vec::new();
    for (machine_id, name) in rows {
        if machine_id != own && !nodes.iter().any(|node| node.machine_id == machine_id) {
            nodes.push(MachineLabel { machine_id, name });
        }
    }
    nodes.sort_by(|a, b| {
        a.name
            .cmp(&b.name)
            .then_with(|| a.machine_id.cmp(&b.machine_id))
    });
    let mut out = vec![MachineLabel {
        machine_id: own,
        name: super::registry::host_name(),
    }];
    out.extend(nodes);
    Ok(out)
}

/// A replicated message row: the node's per-day tokens for one model, effort, speed and residency,
/// at one request prompt length. The caller buckets `prompt` with [`bucket_of`] against the price
/// thresholds of the models in use.
#[derive(Debug, Clone, Default, PartialEq, sqlx::FromRow)]
pub struct ReplicaMessageRow {
    pub day: String,
    pub model: Option<String>,
    pub effort: Option<String>,
    pub speed: Option<String>,
    pub inference_geo: Option<String>,
    pub prompt: i64,
    pub input: i64,
    pub cache_read: i64,
    pub cache_creation: i64,
    pub cache_creation_1h: i64,
    pub cache_creation_unknown: i64,
    pub output: i64,
    pub messages: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, sqlx::FromRow)]
pub struct ReplicaTurnRow {
    pub day: String,
    pub turns: i64,
    pub interrupted: i64,
    pub corrections: i64,
    pub correction_known: i64,
}

/// Findings of one rule on one UTC day.
#[derive(Debug, Clone, PartialEq, Eq, sqlx::FromRow)]
pub struct ReplicaFindingRow {
    pub day: String,
    pub rule_id: String,
    pub findings: i64,
}

/// The replicated sessions' day rows, clipped to a window by day.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct DevtimeDayRows {
    pub spans: Vec<SpanDayRow>,
    pub messages: Vec<ReplicaMessageRow>,
    pub turns: Vec<ReplicaTurnRow>,
    pub findings: Vec<ReplicaFindingRow>,
}

/// The replicated sessions' counters for the quality strip, as `session_counts` reads them locally.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, sqlx::FromRow)]
pub struct ReplicaSessionCounts {
    pub sessions: i64,
    pub dirty: i64,
    pub unruled: i64,
}

/// The day rows of every replicated devtime session (of one machine and one project when given)
/// whose UTC day lies in `[since, until]`, the stamps' own days: a replica carries whole days, so
/// the window's edges are clipped by day, not by instant. Rows of one key are summed across
/// sessions.
pub async fn replica_day_rows(
    pool: &SqlitePool,
    machine: Option<&str>,
    project: Option<&str>,
    since: &str,
    until: &str,
) -> sqlx::Result<DevtimeDayRows> {
    let spans = sqlx::query_as::<_, SpanDayRow>(
        "SELECT json_extract(d.value, '$.day') AS day,
                json_extract(d.value, '$.kind') AS kind,
                json_extract(d.value, '$.waste') AS waste,
                json_extract(d.value, '$.rule_id') AS rule_id,
                json_extract(d.value, '$.lever') AS lever,
                json_extract(d.value, '$.confidence') AS confidence,
                json_extract(d.value, '$.lane_class') AS lane_class,
                CAST(SUM(json_extract(d.value, '$.ms')) AS INTEGER) AS ms
           FROM replica_rows r, json_each(r.payload, '$.day_rows.spans') d
          WHERE r.kind = 'devtime_sessions'
            AND (?1 IS NULL OR r.machine_id = ?1) AND (?2 IS NULL OR r.project_id = ?2)
            AND json_extract(d.value, '$.day') >= substr(?3, 1, 10)
            AND json_extract(d.value, '$.day') <= substr(?4, 1, 10)
          GROUP BY 1, 2, 3, 4, 5, 6, 7
          ORDER BY 1",
    )
    .bind(machine)
    .bind(project)
    .bind(since)
    .bind(until)
    .fetch_all(pool)
    .await?;
    let messages = sqlx::query_as::<_, ReplicaMessageRow>(
        "SELECT json_extract(d.value, '$.day') AS day,
                json_extract(d.value, '$.model') AS model,
                json_extract(d.value, '$.effort') AS effort,
                json_extract(d.value, '$.speed') AS speed,
                json_extract(d.value, '$.inference_geo') AS inference_geo,
                COALESCE(json_extract(d.value, '$.prompt'), 0) AS prompt,
                COALESCE(SUM(json_extract(d.value, '$.input')), 0) AS input,
                COALESCE(SUM(json_extract(d.value, '$.cache_read')), 0) AS cache_read,
                COALESCE(SUM(json_extract(d.value, '$.cache_creation')), 0) AS cache_creation,
                COALESCE(SUM(json_extract(d.value, '$.cache_creation_1h')), 0) AS cache_creation_1h,
                COALESCE(SUM(json_extract(d.value, '$.cache_creation_unknown')), 0)
                    AS cache_creation_unknown,
                COALESCE(SUM(json_extract(d.value, '$.output')), 0) AS output,
                COALESCE(SUM(json_extract(d.value, '$.messages')), 0) AS messages
           FROM replica_rows r, json_each(r.payload, '$.day_rows.messages') d
          WHERE r.kind = 'devtime_sessions'
            AND (?1 IS NULL OR r.machine_id = ?1) AND (?2 IS NULL OR r.project_id = ?2)
            AND json_extract(d.value, '$.day') >= substr(?3, 1, 10)
            AND json_extract(d.value, '$.day') <= substr(?4, 1, 10)
          GROUP BY 1, 2, 3, 4, 5, 6
          ORDER BY 1",
    )
    .bind(machine)
    .bind(project)
    .bind(since)
    .bind(until)
    .fetch_all(pool)
    .await?;
    let turns = sqlx::query_as::<_, ReplicaTurnRow>(
        "SELECT json_extract(d.value, '$.day') AS day,
                COALESCE(SUM(json_extract(d.value, '$.turns')), 0) AS turns,
                COALESCE(SUM(json_extract(d.value, '$.interrupted')), 0) AS interrupted,
                COALESCE(SUM(json_extract(d.value, '$.corrections')), 0) AS corrections,
                COALESCE(SUM(json_extract(d.value, '$.correction_known')), 0) AS correction_known
           FROM replica_rows r, json_each(r.payload, '$.day_rows.turns') d
          WHERE r.kind = 'devtime_sessions'
            AND (?1 IS NULL OR r.machine_id = ?1) AND (?2 IS NULL OR r.project_id = ?2)
            AND json_extract(d.value, '$.day') >= substr(?3, 1, 10)
            AND json_extract(d.value, '$.day') <= substr(?4, 1, 10)
          GROUP BY 1
          ORDER BY 1",
    )
    .bind(machine)
    .bind(project)
    .bind(since)
    .bind(until)
    .fetch_all(pool)
    .await?;
    let findings = sqlx::query_as::<_, ReplicaFindingRow>(
        "SELECT json_extract(d.value, '$.day') AS day,
                json_extract(d.value, '$.rule_id') AS rule_id,
                COALESCE(SUM(json_extract(d.value, '$.findings')), 0) AS findings
           FROM replica_rows r, json_each(r.payload, '$.day_rows.findings') d
          WHERE r.kind = 'devtime_sessions'
            AND (?1 IS NULL OR r.machine_id = ?1) AND (?2 IS NULL OR r.project_id = ?2)
            AND json_extract(d.value, '$.day') >= substr(?3, 1, 10)
            AND json_extract(d.value, '$.day') <= substr(?4, 1, 10)
          GROUP BY 1, 2
          ORDER BY 1, 2",
    )
    .bind(machine)
    .bind(project)
    .bind(since)
    .bind(until)
    .fetch_all(pool)
    .await?;
    Ok(DevtimeDayRows {
        spans,
        messages,
        turns,
        findings,
    })
}

/// The replicated sessions that overlap `[since, until)`, how many are dirty and how many were
/// never ruled: the same definition as the local `session_counts`.
pub async fn replica_session_counts(
    pool: &SqlitePool,
    machine: Option<&str>,
    project: Option<&str>,
    since: &str,
    until: &str,
) -> sqlx::Result<ReplicaSessionCounts> {
    sqlx::query_as::<_, ReplicaSessionCounts>(
        "SELECT COUNT(*) AS sessions,
                COALESCE(SUM(COALESCE(json_extract(payload, '$.dirty'), 0) <> 0), 0) AS dirty,
                COALESCE(SUM(json_extract(payload, '$.rules_version') IS NULL), 0) AS unruled
           FROM replica_rows
          WHERE kind = 'devtime_sessions'
            AND (?1 IS NULL OR machine_id = ?1) AND (?2 IS NULL OR project_id = ?2)
            AND COALESCE(json_extract(payload, '$.started_at'),
                         json_extract(payload, '$.updated_at')) < ?4
            AND COALESCE(json_extract(payload, '$.ended_at'),
                         json_extract(payload, '$.updated_at')) >= ?3",
    )
    .bind(machine)
    .bind(project)
    .bind(since)
    .bind(until)
    .fetch_one(pool)
    .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::central::PROTOCOL_VERSION;
    use crate::central::ingest::{Item, apply};
    use crate::central::rules::Rules;
    use serde_json::json;

    fn rules() -> Rules {
        Rules {
            protocol: PROTOCOL_VERSION,
            min_protocol: PROTOCOL_VERSION,
            max_protocol: PROTOCOL_VERSION,
            workflow_bundle: String::new(),
            central_machine_id: "central-m".into(),
        }
    }

    async fn bind_node(pool: &SqlitePool, name: &str, machine: &str, kind: &str, n: i64) {
        sqlx::query(
            "INSERT INTO remote_devices (name, access_level, session_hash, created_at, kind, machine_id)
             VALUES (?, 'read-only', ?, '2026-11-01T00:00:00Z', ?, ?)",
        )
        .bind(name)
        .bind(format!("hash-{n}"))
        .bind(kind)
        .bind(machine)
        .execute(pool)
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn machines_lists_the_central_and_each_bound_node_by_its_device_name() {
        let pool = crate::testdb::fresh_pool().await;
        let own = crate::machine_id::get_or_create(&pool).await.unwrap();
        // Alone: just itself.
        let alone = machines(&pool).await.unwrap();
        assert_eq!(alone.len(), 1);
        assert_eq!(alone[0].machine_id, own);

        bind_node(&pool, "tower", "m-tower", "node", 1).await;
        bind_node(&pool, "laptop", "m-laptop", "node", 2).await;
        // A browser device and an unbound node are not machines.
        bind_node(&pool, "phone", "m-phone", "browser", 3).await;
        sqlx::query(
            "INSERT INTO remote_devices (name, access_level, session_hash, created_at, kind)
             VALUES ('unbound', 'read-only', 'hash-4', '2026-11-01T00:00:00Z', 'node')",
        )
        .execute(&pool)
        .await
        .unwrap();

        let listed = machines(&pool).await.unwrap();
        let shape: Vec<(&str, &str)> = listed
            .iter()
            .map(|m| (m.machine_id.as_str(), m.name.as_str()))
            .collect();
        assert_eq!(listed[0].machine_id, own);
        assert_eq!(&shape[1..], &[("m-laptop", "laptop"), ("m-tower", "tower")]);
    }

    fn session_item(id: &str, project: &str, day_rows: serde_json::Value) -> Item {
        Item {
            kind: "devtime_sessions".into(),
            source_id: id.into(),
            seq: 1,
            payload: json!({
                "session_id": id, "project_id": project, "started_at": "2026-11-20T10:00:00.000Z",
                "ended_at": "2026-11-20T11:00:00.000Z", "dirty": 1, "updated_at": "2026-11-20T11:00:00.000Z",
                "day_rows": day_rows,
            }),
        }
    }

    fn day_rows(ms: i64, output: i64) -> serde_json::Value {
        json!({
            "spans": [{ "day": "2026-11-20", "kind": "tool", "waste": null, "rule_id": null,
                        "lever": null, "confidence": "measured", "lane_class": "main", "ms": ms }],
            "messages": [{ "day": "2026-11-20", "model": "m", "effort": null, "speed": null,
                           "inference_geo": null, "prompt": 500, "input": 5, "cache_read": 0,
                           "cache_creation": 0, "cache_creation_1h": 0, "cache_creation_unknown": 0,
                           "output": output, "messages": 1 }],
            "turns": [{ "day": "2026-11-20", "turns": 2, "interrupted": 1, "corrections": 0,
                        "correction_known": 2 }],
            "findings": [{ "day": "2026-11-20", "rule_id": "r1", "findings": 3 }],
        })
    }

    #[tokio::test]
    async fn replica_day_rows_sum_sessions_and_filter_by_machine_and_window() {
        let pool = crate::testdb::fresh_pool().await;
        apply(
            &pool,
            &rules(),
            "node-a",
            PROTOCOL_VERSION,
            &[
                session_item("s1", "p", day_rows(1000, 7)),
                session_item("s2", "p", day_rows(500, 3)),
            ],
        )
        .await
        .unwrap();
        apply(
            &pool,
            &rules(),
            "node-b",
            PROTOCOL_VERSION,
            &[session_item("s3", "q", day_rows(250, 1))],
        )
        .await
        .unwrap();
        let (since, until) = ("2026-11-19T00:00:00.000Z", "2026-11-21T00:00:00.000Z");

        let all = replica_day_rows(&pool, None, None, since, until)
            .await
            .unwrap();
        assert_eq!(all.spans.len(), 1);
        assert_eq!(all.spans[0].ms, 1750);
        assert_eq!(all.messages.len(), 1);
        assert_eq!((all.messages[0].output, all.messages[0].messages), (11, 3));
        assert_eq!((all.turns[0].turns, all.turns[0].interrupted), (6, 3));
        assert_eq!(all.findings[0].findings, 9);

        let a = replica_day_rows(&pool, Some("node-a"), None, since, until)
            .await
            .unwrap();
        assert_eq!(a.spans[0].ms, 1500);
        let project_q = replica_day_rows(&pool, None, Some("q"), since, until)
            .await
            .unwrap();
        assert_eq!(project_q.spans[0].ms, 250);
        let nobody = replica_day_rows(&pool, Some("nobody"), None, since, until)
            .await
            .unwrap();
        assert_eq!(nobody, DevtimeDayRows::default());
        // Outside the window by day.
        let later = replica_day_rows(
            &pool,
            None,
            None,
            "2026-11-21T00:00:00.000Z",
            "2026-11-22T00:00:00.000Z",
        )
        .await
        .unwrap();
        assert_eq!(later, DevtimeDayRows::default());

        let counts = replica_session_counts(&pool, None, None, since, until)
            .await
            .unwrap();
        assert_eq!((counts.sessions, counts.dirty, counts.unruled), (3, 3, 3));
        let one = replica_session_counts(&pool, Some("node-b"), None, since, until)
            .await
            .unwrap();
        assert_eq!(one.sessions, 1);
    }

    #[tokio::test]
    async fn the_unified_views_carry_both_sides_and_keep_machines_apart() {
        let pool = crate::testdb::fresh_pool().await;
        sqlx::query("INSERT INTO schema_meta (key, value) VALUES ('machine.id', 'native-m')")
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query(
            "INSERT INTO quota_readings (provider, window_name, used_fraction, fidelity, read_at)
             VALUES ('claude', '5h', 0.1, 'official', '2026-11-20T10:00:00Z')",
        )
        .execute(&pool)
        .await
        .unwrap();
        let reading = |source: &str| Item {
            kind: "quota_readings".into(),
            source_id: source.into(),
            seq: 1,
            payload: json!({ "provider": "claude", "window_name": "5h", "used_fraction": 0.5,
                              "fidelity": "official", "stale": 0, "read_at": "2026-11-20T10:00:00Z" }),
        };
        apply(
            &pool,
            &rules(),
            "node-a",
            PROTOCOL_VERSION,
            &[reading("claude|5h")],
        )
        .await
        .unwrap();
        apply(
            &pool,
            &rules(),
            "node-b",
            PROTOCOL_VERSION,
            &[reading("claude|5h")],
        )
        .await
        .unwrap();
        let rows: Vec<(String, f64)> = sqlx::query_as(
            "SELECT machine_id, used_fraction FROM unified_quota_readings
              WHERE provider = 'claude' AND window_name = '5h' ORDER BY machine_id",
        )
        .fetch_all(&pool)
        .await
        .unwrap();
        assert_eq!(
            rows,
            vec![
                ("native-m".into(), 0.1),
                ("node-a".into(), 0.5),
                ("node-b".into(), 0.5)
            ]
        );
    }

    #[tokio::test]
    async fn replica_rows_has_indexes_on_kind_with_completed_at_and_machine() {
        let pool = crate::testdb::fresh_pool().await;
        let names: Vec<String> = sqlx::query_scalar(
            "SELECT name FROM sqlite_master WHERE type = 'index' AND tbl_name = 'replica_rows'",
        )
        .fetch_all(&pool)
        .await
        .unwrap();
        assert!(names.contains(&"replica_rows_kind_completed".to_string()));
        assert!(names.contains(&"replica_rows_kind_machine".to_string()));
    }
}
