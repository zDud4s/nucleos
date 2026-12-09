//! The `machine` filter of the run history (`GET /runs?machine=<id>`). A machine other than this
//! one is read from the central's copy of its runs (`replica_rows`, kind `runs`). The replica is a
//! slim projection: it carries no prompt, route, chat or job, so those fields of a row are empty or
//! `None`, and the filters that test them (`q`, `chat_id`) match nothing. An absent or blank id,
//! and this machine's own id, are no filter: `search` as before.

use sqlx::SqlitePool;

use super::api::{RunSearchResult, SearchFilter, search};

/// The run history for `machine`: this machine's own (or no) id lists the native runs, any other id
/// lists that machine's replicated runs and never a native row.
pub async fn search_for_machine(
    pool: &SqlitePool,
    machine: Option<&str>,
    filter: &SearchFilter,
) -> sqlx::Result<Vec<RunSearchResult>> {
    let Some(machine) = machine.map(str::trim).filter(|m| !m.is_empty()) else {
        return search(pool, filter).await;
    };
    if machine == crate::machine_id::get_or_create(pool).await? {
        return search(pool, filter).await;
    }
    replica_search(pool, machine, filter).await
}

/// Searches the replicated runs of `machine`, newest first, with the filters the replica can
/// answer.
pub async fn replica_search(
    pool: &SqlitePool,
    machine: &str,
    filter: &SearchFilter,
) -> sqlx::Result<Vec<RunSearchResult>> {
    // The prompt, the chat and the events are not replicated: a filter on them has no row to match.
    if filter.q.is_some() || filter.chat_id.is_some() {
        return Ok(Vec::new());
    }
    let mut query = sqlx::QueryBuilder::<sqlx::Sqlite>::new(
        "SELECT CAST(source_id AS INTEGER) AS id, CAST(project_id AS TEXT) AS project_id,
                COALESCE(status, '') AS status, COALESCE(mode, '') AS mode,
                COALESCE(created_at, '') AS created_at, completed_at, cost_usd,
                '' AS prompt_excerpt,
                json_extract(payload, '$.model') AS model, NULL AS effort,
                json_extract(payload, '$.runner') AS runner, NULL AS route_mode,
                NULL AS route_decision_id, NULL AS advised_runner, NULL AS advised_model,
                NULL AS advised_effort, NULL AS route_failed,
                CAST(account_id AS TEXT) AS account_id, NULL AS chat_id,
                NULL AS launched_by_chat_id, NULL AS launched_by_chat_title, NULL AS job_id,
                NULL AS tree_job_id, NULL AS chat_title, NULL AS turns, NULL AS running_turns
         FROM replica_rows WHERE kind = 'runs' AND machine_id = ",
    );
    query.push_bind(machine);
    if let Some(project_id) = &filter.project_id {
        query.push(" AND project_id = ").push_bind(project_id);
    }
    if let Some(status) = &filter.status {
        query.push(" AND status = ").push_bind(status);
    }
    if let Some(mode) = &filter.mode {
        query.push(" AND mode = ").push_bind(mode);
    }
    if filter.live {
        query.push(" AND status IN (");
        let mut statuses = query.separated(", ");
        for status in crate::execution::concurrency::LIVE_RUN_STATUSES {
            statuses.push_bind(status);
        }
        query.push(")");
    }
    if let Some(since) = &filter.since {
        query
            .push(" AND created_at >= ")
            .push_bind(since.to_rfc3339());
    }
    if let Some(until) = &filter.until {
        query
            .push(" AND created_at <= ")
            .push_bind(until.to_rfc3339());
    }
    if filter.hide_chat_turns {
        query.push(" AND mode <> 'assistant'");
    }
    if let Some(before) = filter.before {
        // Keyset cursor, as in `search`, over this machine's own run ids. An unknown cursor
        // compares against NULL and matches nothing.
        let anchor = "(SELECT a.created_at FROM replica_rows AS a WHERE a.kind = 'runs' \
                      AND a.machine_id = replica_rows.machine_id AND a.source_id = CAST(";
        query
            .push(" AND (created_at < ")
            .push(anchor)
            .push_bind(before)
            .push(" AS TEXT)) OR (created_at = ")
            .push(anchor)
            .push_bind(before)
            .push(" AS TEXT)) AND CAST(source_id AS INTEGER) < ")
            .push_bind(before)
            .push("))");
    }
    query
        .push(" ORDER BY created_at DESC, id DESC LIMIT ")
        .push_bind(filter.limit);
    query
        .build_query_as::<RunSearchResult>()
        .fetch_all(pool)
        .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const NODE: &str = "node-m1";

    fn filter() -> SearchFilter {
        SearchFilter {
            project_id: None,
            status: None,
            mode: None,
            q: None,
            since: None,
            until: None,
            limit: 50,
            live: false,
            chat_id: None,
            group_by_chat: false,
            hide_chat_turns: false,
            before: None,
        }
    }

    async fn replica(
        pool: &SqlitePool,
        machine: &str,
        id: i64,
        project: &str,
        status: &str,
        at: &str,
    ) {
        let payload = json!({
            "id": id, "project_id": project, "status": status, "mode": "worktree",
            "created_at": at, "completed_at": null, "cost_usd": 0.5, "model": "m", "runner": "claude",
        });
        sqlx::query(
            "INSERT INTO replica_rows (machine_id, kind, source_id, payload, source_seq, received_at)
             VALUES (?, 'runs', ?, ?, 1, '2026-11-26T00:00:00Z')",
        )
        .bind(machine)
        .bind(id.to_string())
        .bind(payload.to_string())
        .execute(pool)
        .await
        .unwrap();
    }

    async fn native(pool: &SqlitePool, prompt: &str, status: &str, at: &str) {
        sqlx::query(
            "INSERT INTO runs (prompt, status, mode, created_at) VALUES (?, ?, 'worktree', ?)",
        )
        .bind(prompt)
        .bind(status)
        .bind(at)
        .execute(pool)
        .await
        .unwrap();
    }

    async fn ids(pool: &SqlitePool, machine: Option<&str>, filter: &SearchFilter) -> Vec<i64> {
        search_for_machine(pool, machine, filter)
            .await
            .unwrap()
            .iter()
            .map(|r| r.id)
            .collect()
    }

    async fn seeded() -> SqlitePool {
        let pool = crate::testdb::fresh_pool().await;
        replica(&pool, NODE, 1, "pa", "completed", "2026-11-01T10:00:00Z").await;
        replica(&pool, NODE, 2, "pb", "failed", "2026-11-02T10:00:00Z").await;
        replica(&pool, NODE, 3, "pa", "completed", "2026-11-03T10:00:00Z").await;
        replica(
            &pool,
            "other-m",
            9,
            "pa",
            "completed",
            "2026-11-04T10:00:00Z",
        )
        .await;
        native(&pool, "native prompt", "completed", "2026-11-05T10:00:00Z").await;
        pool
    }

    #[tokio::test]
    async fn runs_with_a_foreign_machine_list_its_replica_rows() {
        let pool = seeded().await;
        assert_eq!(ids(&pool, Some(NODE), &filter()).await, vec![3, 2, 1]);

        let rows = search_for_machine(&pool, Some(NODE), &filter())
            .await
            .unwrap();
        assert_eq!(rows[0].project_id.as_deref(), Some("pa"));
        assert_eq!(rows[0].status, "completed");
        assert_eq!(rows[0].cost_usd, Some(0.5));
        assert_eq!(rows[0].prompt_excerpt, "");
        assert_eq!(rows[0].chat_id, None);
        assert_eq!(rows[0].job_id, None);
        assert_eq!(rows[0].route_mode, None);

        let by_project = SearchFilter {
            project_id: Some("pa".into()),
            ..filter()
        };
        assert_eq!(ids(&pool, Some(NODE), &by_project).await, vec![3, 1]);
        let by_status = SearchFilter {
            status: Some("failed".into()),
            ..filter()
        };
        assert_eq!(ids(&pool, Some(NODE), &by_status).await, vec![2]);
        let limited = SearchFilter {
            limit: 2,
            ..filter()
        };
        assert_eq!(ids(&pool, Some(NODE), &limited).await, vec![3, 2]);
        let older = SearchFilter {
            before: Some(3),
            ..filter()
        };
        assert_eq!(ids(&pool, Some(NODE), &older).await, vec![2, 1]);
        let page = SearchFilter {
            before: Some(3),
            limit: 1,
            ..filter()
        };
        assert_eq!(ids(&pool, Some(NODE), &page).await, vec![2]);
        let unknown = SearchFilter {
            before: Some(99),
            ..filter()
        };
        assert!(ids(&pool, Some(NODE), &unknown).await.is_empty());
    }

    #[tokio::test]
    async fn runs_without_machine_are_unchanged() {
        let pool = seeded().await;
        let expected = search(&pool, &filter()).await.unwrap();
        assert_eq!(expected.len(), 1);
        assert_eq!(
            search_for_machine(&pool, None, &filter()).await.unwrap(),
            expected
        );
        assert_eq!(
            search_for_machine(&pool, Some(""), &filter())
                .await
                .unwrap(),
            expected
        );
        assert_eq!(
            search_for_machine(&pool, Some("  "), &filter())
                .await
                .unwrap(),
            expected
        );
    }

    #[tokio::test]
    async fn runs_with_own_machine_id_equal_the_native_list() {
        let pool = seeded().await;
        let own = crate::machine_id::get_or_create(&pool).await.unwrap();
        let expected = search(&pool, &filter()).await.unwrap();
        assert_eq!(
            search_for_machine(&pool, Some(&own), &filter())
                .await
                .unwrap(),
            expected
        );
        let padded = format!(" {own} ");
        assert_eq!(
            search_for_machine(&pool, Some(&padded), &filter())
                .await
                .unwrap(),
            expected
        );
    }

    #[tokio::test]
    async fn foreign_machine_never_leaks_native_rows() {
        let pool = seeded().await;
        let native_ids = ids(&pool, None, &filter()).await;
        assert_eq!(native_ids.len(), 1);
        // A machine with no replica rows lists nothing, whatever the native table holds.
        assert!(ids(&pool, Some("empty-m"), &filter()).await.is_empty());
        let rows = search_for_machine(&pool, Some(NODE), &filter())
            .await
            .unwrap();
        assert!(rows.iter().all(|r| r.prompt_excerpt.is_empty()));
        assert!(rows.iter().all(|r| r.created_at != "2026-11-05T10:00:00Z"));
        // Prompt and chat filters have nothing to match in a replica.
        let q = SearchFilter {
            q: Some("native".into()),
            ..filter()
        };
        assert!(ids(&pool, Some(NODE), &q).await.is_empty());
    }
}
