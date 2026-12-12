//! Query-plan regression guards for the hot reads, run against production-like `sqlite_stat1`.
//!
//! A freshly migrated test database is empty and has no statistics, so the planner cannot tell a
//! 200k-row `runs` from a 3-row one and a bad plan stays hidden until it meets the real file. These
//! tests load row counts and index selectivities of the scale the owner's database has, reopen the
//! file so the planner reads them, and assert that no hot read scans a big table.
//!
//! The SQL below is copied from the call sites named in each comment (the tree cost statement is
//! the shared constant); when a call site changes, change the copy with it.

use sqlx::SqlitePool;
use sqlx::sqlite::{SqliteConnectOptions, SqlitePoolOptions};

/// `(table, rows)` of the production-like fixture.
const TABLE_ROWS: &[(&str, i64)] = &[
    ("runs", 200_000),
    ("work_nodes", 100_000),
    ("work_node_runs", 150_000),
    // Few rows are ever 'running' or 'queued'; the partial indexes below say so.
    ("verify_runs", 50_000),
    ("channel_outbox", 50_000),
    ("feed", 1_000_000),
    ("shadow_decisions", 1_000_000),
    ("branch_gc_dry_runs", 20),
];

/// Hand-written `sqlite_stat1` lines (`"N avg_rows_per_prefix_1 ..."`) by index name, for the
/// indexes the hot reads depend on. Every other index of a fixture table gets `generic_stat`.
const INDEX_STATS: &[(&str, &str)] = &[
    // A tree has ~20 nodes.
    ("work_nodes_root", "100000 20"),
    ("sqlite_autoindex_work_node_runs_1", "150000 2 1"),
    ("work_node_runs_by_run", "150000 1"),
    // Partial indexes hold only the matching rows.
    ("verify_runs_running", "5 5"),
    ("verify_runs_live", "12 6"),
    // ~3 channels, ~4 states, settled rows spread over time.
    ("channel_outbox_failed", "50000 16000 4000 2"),
    ("runs_by_created", "200000 1 1"),
    ("runs_by_status_created", "200000 40000 1"),
    ("runs_by_project_status", "200000 20000 4000"),
];

/// Stat line for an index without a hand-written one: the first column splits the rows 50 ways,
/// each further column 10 ways, a unique index ends at 1, and a partial index holds 1/20 of them.
fn generic_stat(rows: i64, columns: usize, unique: bool, partial: bool) -> String {
    let n = if partial { (rows / 20).max(1) } else { rows };
    let mut line = n.to_string();
    let mut average = (n / 50).max(1);
    for position in 0..columns {
        if position > 0 {
            average = (average / 10).max(1);
        }
        let last = position + 1 == columns;
        line.push(' ');
        let value = if unique && last { 1 } else { average };
        line.push_str(&value.to_string());
    }
    line
}

/// A migrated database whose `sqlite_stat1` holds the fixture, opened on a connection that loaded
/// the schema after the statistics were written. The first pool is returned too: it owns the
/// database file, which goes when it is dropped.
async fn seeded_pool() -> (SqlitePool, SqlitePool) {
    let owner = crate::testdb::fresh_shared_pool().await;
    // `ANALYZE` on empty tables only creates `sqlite_stat1`; the fixture replaces what it wrote.
    sqlx::query("ANALYZE").execute(&owner).await.unwrap();
    sqlx::query("DELETE FROM sqlite_stat1")
        .execute(&owner)
        .await
        .unwrap();
    for (table, rows) in TABLE_ROWS {
        sqlx::query("INSERT INTO sqlite_stat1 (tbl, idx, stat) VALUES (?, NULL, ?)")
            .bind(table)
            .bind(rows.to_string())
            .execute(&owner)
            .await
            .unwrap();
        let indexes: Vec<(i64, String, i64, String, i64)> =
            sqlx::query_as(sqlx::AssertSqlSafe(format!("PRAGMA index_list('{table}')")))
                .fetch_all(&owner)
                .await
                .unwrap();
        for (_, index, unique, _, partial) in indexes {
            let columns = sqlx::query(sqlx::AssertSqlSafe(format!("PRAGMA index_info('{index}')")))
                .fetch_all(&owner)
                .await
                .unwrap()
                .len();
            let stat = INDEX_STATS
                .iter()
                .find(|(name, _)| *name == index)
                .map_or_else(
                    || generic_stat(*rows, columns, unique != 0, partial != 0),
                    |(_, stat)| (*stat).to_owned(),
                );
            sqlx::query("INSERT INTO sqlite_stat1 (tbl, idx, stat) VALUES (?, ?, ?)")
                .bind(table)
                .bind(&index)
                .bind(stat)
                .execute(&owner)
                .await
                .unwrap();
        }
    }
    sqlx::query("PRAGMA wal_checkpoint(TRUNCATE)")
        .execute(&owner)
        .await
        .unwrap();
    let file: (i64, String, String) = sqlx::query_as("PRAGMA database_list")
        .fetch_one(&owner)
        .await
        .unwrap();
    // New connections read `sqlite_stat1` while they load the schema; the owner's already have it.
    let reader = SqlitePoolOptions::new()
        .max_connections(1)
        .connect_with(SqliteConnectOptions::new().filename(&file.2))
        .await
        .unwrap();
    (owner, reader)
}

/// The detail lines of `EXPLAIN QUERY PLAN <sql>` with one text parameter bound per `?`.
async fn plan(pool: &SqlitePool, sql: &str, binds: &[&str]) -> Vec<String> {
    let mut query = sqlx::query_as::<_, (i64, i64, i64, String)>(sqlx::AssertSqlSafe(format!(
        "EXPLAIN QUERY PLAN {sql}"
    )));
    for bind in binds {
        query = query.bind((*bind).to_owned());
    }
    query
        .fetch_all(pool)
        .await
        .unwrap()
        .into_iter()
        .map(|step| step.3)
        .collect()
}

/// Fails when a step reads all of one of `tables` (a table name or the alias the query gives it).
/// A scan of a covering index is still a full scan and fails too; a scan of a temp b-tree, a CTE or
/// a table not listed passes.
fn assert_no_scan(plan: &[String], tables: &[&str]) {
    for step in plan {
        let Some(rest) = step.strip_prefix("SCAN ") else {
            continue;
        };
        let rest = rest.strip_prefix("TABLE ").unwrap_or(rest);
        let target = rest.split_whitespace().next().unwrap_or("");
        assert!(
            !tables.contains(&target),
            "full scan of `{target}` in {plan:#?}"
        );
    }
}

/// Like [`assert_no_scan`], but a `SCAN <table> USING COVERING INDEX <name>` with `name` in
/// `allowed_indexes` passes: an ordered index walk that `LIMIT` stops early reads a page, not the table.
fn assert_no_scan_except(plan: &[String], tables: &[&str], allowed_indexes: &[&str]) {
    let rest: Vec<String> = plan
        .iter()
        .filter(|step| {
            !allowed_indexes
                .iter()
                .any(|index| step.ends_with(&format!("USING COVERING INDEX {index}")))
        })
        .cloned()
        .collect();
    assert_no_scan(&rest, tables);
}

/// Fails unless some step is a `SEARCH` that mentions `needle`.
fn assert_searches(plan: &[String], needle: &str) {
    assert!(
        plan.iter()
            .any(|step| step.starts_with("SEARCH") && step.contains(needle)),
        "no SEARCH with `{needle}` in {plan:#?}"
    );
}

#[test]
fn a_scan_of_a_listed_table_is_caught_and_a_search_is_not() {
    let scan = ["SCAN runs USING COVERING INDEX runs_by_created".to_owned()];
    assert!(std::panic::catch_unwind(|| assert_no_scan(&scan, &["runs"])).is_err());
    let search = ["SEARCH runs USING INDEX runs_by_created (created_at>?)".to_owned()];
    assert_no_scan(&search, &["runs"]);
    let other = ["SCAN tiny".to_owned()];
    assert_no_scan(&other, &["runs"]);
}

#[tokio::test]
async fn tree_run_costs_by_root_id_never_scans_the_big_tables() {
    let (_owner, pool) = seeded_pool().await;
    // `tree_cost::ledger::root_run_totals` and `tree_cost` share this statement.
    let by_root = plan(
        &pool,
        crate::tree_cost::ledger::TREE_RUN_COSTS_BY_ROOT_SQL,
        &["root"],
    )
    .await;
    for plan in [by_root] {
        // Aliases of `tree_run_ids` / `tree_run_costs` and of its tables, as the view names them.
        assert_no_scan(
            &plan,
            &[
                "work_nodes",
                "work_node_runs",
                "runs",
                "n",
                "h",
                "r",
                "t",
                "tree_run_ids",
                "tree_run_costs",
            ],
        );
    }
}

#[tokio::test]
async fn the_running_verify_reaper_read_searches_the_partial_index() {
    let (_owner, pool) = seeded_pool().await;
    // `verify::exec::orphan_reaper`, the first query (line 15).
    let plan = plan(
        &pool,
        "SELECT id, started_at, timeout_ms FROM verify_runs WHERE status = 'running'",
        &[],
    )
    .await;
    assert_no_scan(&plan, &["verify_runs"]);
    assert_searches(&plan, "verify_runs");
}

#[tokio::test]
async fn the_failed_outbox_count_searches_by_channel_state_and_settled_at() {
    let (_owner, pool) = seeded_pool().await;
    // `channels::outbox` test `the_failed_count_searches_by_channel_state_and_settled_at`; the
    // production count has the same shape.
    let plan = plan(
        &pool,
        "SELECT COUNT(*) FROM channel_outbox \
         WHERE channel = ? AND state = 'failed' AND settled_at >= ?",
        &["telegram", "2026-01-01"],
    )
    .await;
    assert_no_scan(&plan, &["channel_outbox"]);
    assert_searches(&plan, "channel_outbox_failed");
}

#[tokio::test]
async fn the_branch_gc_dry_run_marker_reads_neither_feed_nor_scans() {
    let (_owner, pool) = seeded_pool().await;
    // `task_claims::branch_gc::dry_run_done` (line 175).
    let plan = plan(
        &pool,
        "SELECT 1 FROM branch_gc_dry_runs WHERE project_id = ?",
        &["p1"],
    )
    .await;
    assert_no_scan(&plan, &["feed", "branch_gc_dry_runs"]);
    assert!(
        plan.iter().all(|step| !step.contains("feed")),
        "feed in {plan:#?}"
    );
}

#[tokio::test]
async fn the_runs_search_id_page_never_scans_runs() {
    let (_owner, pool) = seeded_pool().await;
    // `execution::runs::api::search`, the page-of-ids step: `push_search_filters` is private to
    // that module, so the three filter shapes of its own plan test are spelled out here.
    for (sql, binds, allowed) in [
        // No filter: the ordered walk of `runs_search_cover`, stopped by the LIMIT, is allowed.
        (
            "SELECT id FROM runs WHERE 1 = 1 ORDER BY created_at DESC, id DESC LIMIT 50",
            vec![],
            &["runs_search_cover"][..],
        ),
        (
            "SELECT id FROM runs WHERE 1 = 1 AND project_id = ? \
             ORDER BY created_at DESC, id DESC LIMIT 50",
            vec!["p1"],
            &[][..],
        ),
        (
            "SELECT id FROM runs WHERE 1 = 1 AND project_id = ? AND status = ? \
             ORDER BY created_at DESC, id DESC LIMIT 50",
            vec!["p1", "completed"],
            &[][..],
        ),
    ] {
        let plan = plan(&pool, sql, &binds).await;
        assert_no_scan_except(&plan, &["runs"], allowed);
    }
}
