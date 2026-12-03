//! Integrated check of migrations 0358..0362 against a copy of the production history.
//! Ignored by default: it needs a snapshot of the live database taken at migration 357
//! (`NUCLEOS_EXAM_SNAPSHOT`, default below). The source is only ever read; the test works on a copy.

use super::*;
use sqlx::sqlite::{SqliteConnectOptions, SqlitePoolOptions};
use std::collections::{BTreeMap, BTreeSet, HashMap};

const DEFAULT_SNAPSHOT: &str = "C:/nucleos-dev/scratch/exam-history/nucleos-snapshot.db";
const WORK_DB: &str = "C:/nucleos-dev/scratch/exam-history/work.db";

type TaskState = (Option<String>, Option<String>);

async fn open_copy() -> sqlx::SqlitePool {
    let src = std::env::var("NUCLEOS_EXAM_SNAPSHOT").unwrap_or_else(|_| DEFAULT_SNAPSHOT.into());
    assert!(
        std::path::Path::new(&src).is_file(),
        "exam history snapshot not found at {src}; set NUCLEOS_EXAM_SNAPSHOT to a copy of nucleos.db taken at migration 357"
    );
    for suffix in ["", "-wal", "-shm"] {
        let _ = std::fs::remove_file(format!("{WORK_DB}{suffix}"));
    }
    std::fs::copy(&src, WORK_DB).expect("copy the snapshot to the work database");
    let options = SqliteConnectOptions::new()
        .filename(WORK_DB)
        .create_if_missing(false)
        .foreign_keys(false);
    SqlitePoolOptions::new()
        .max_connections(1)
        .connect_with(options)
        .await
        .expect("open the work copy")
}

async fn task_states(pool: &sqlx::SqlitePool) -> BTreeMap<i64, TaskState> {
    let rows: Vec<(i64, Option<String>, Option<String>)> =
        sqlx::query_as("SELECT id, retired_at, retired_reason FROM area_exam_tasks ORDER BY id")
            .fetch_all(pool)
            .await
            .unwrap();
    rows.into_iter().map(|(i, a, r)| (i, (a, r))).collect()
}

/// Every column of a knowledge row that exists before the migrations, as one JSON array.
async fn knowledge_rows(pool: &sqlx::SqlitePool, cols: &[String], ids: &[i64]) -> Vec<String> {
    let list = cols
        .iter()
        .map(|c| format!("\"{c}\""))
        .collect::<Vec<_>>()
        .join(", ");
    let mut out = Vec::new();
    for id in ids {
        // `list` is the table's own column names, read from pragma_table_info.
        let row: Option<String> = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
            "SELECT json_array({list}) FROM knowledge WHERE id = ?"
        )))
        .bind(id)
        .fetch_optional(pool)
        .await
        .unwrap();
        out.push(row.unwrap_or_else(|| panic!("knowledge row {id} missing")));
    }
    out
}

async fn restorations(pool: &sqlx::SqlitePool) -> Vec<(i64, String, String, String, String)> {
    sqlx::query_as(
        "SELECT task_id, prior_retired_at, prior_retired_reason, basis, restored_at
           FROM area_exam_task_restorations ORDER BY id",
    )
    .fetch_all(pool)
    .await
    .unwrap()
}

async fn reasons(pool: &sqlx::SqlitePool) -> Vec<(i64, Option<String>, Option<String>)> {
    sqlx::query_as(
        "SELECT id, invalidated_at, invalidated_reason FROM area_exam_results ORDER BY id",
    )
    .fetch_all(pool)
    .await
    .unwrap()
}

async fn valid_count(pool: &sqlx::SqlitePool, k: i64) -> i64 {
    sqlx::query_scalar(concat!(
        "SELECT COUNT(*) FROM area_exam_results WHERE knowledge_id = ? AND ",
        valid_result_sql!()
    ))
    .bind(k)
    .fetch_one(pool)
    .await
    .unwrap()
}

#[tokio::test]
#[ignore = "needs a snapshot of the production database"]
async fn migrations_0358_to_0362_on_the_production_history() {
    let pool = open_copy().await;

    // ---- pre-migration facts ----
    let pre_rows: Vec<(i64, i64, i64, i64, String, Option<i64>)> = sqlx::query_as(
        "SELECT id, knowledge_id, round, task_id, condition, run_id FROM area_exam_results ORDER BY id",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    assert!(!pre_rows.is_empty(), "the snapshot holds no exam results");
    let prompts: HashMap<i64, Option<String>> = sqlx::query_as::<_, (i64, Option<String>)>(
        "SELECT id, prompt FROM runs WHERE id IN (SELECT run_id FROM area_exam_results)",
    )
    .fetch_all(&pool)
    .await
    .unwrap()
    .into_iter()
    .collect();
    let prompt_of = |run: Option<i64>| run.and_then(|r| prompts.get(&r).cloned().flatten());
    // The expectation, computed independently of the migration SQL: a row is proven undelivered
    // when it has at least one partner and every partner's prompt equals its own.
    let mut expected: BTreeMap<i64, &str> = BTreeMap::new();
    for (id, k, round, task, cond, run) in &pre_rows {
        let partners: Vec<_> = pre_rows
            .iter()
            .filter(|p| p.1 == *k && p.2 == *round && p.3 == *task && p.4 != *cond)
            .collect();
        let mine = prompt_of(*run);
        let proven = !partners.is_empty()
            && mine.is_some()
            && partners.iter().all(|p| prompt_of(p.5) == mine);
        expected.insert(
            *id,
            if proven {
                "principle_not_delivered"
            } else {
                "unaudited_legacy"
            },
        );
    }
    let proven_count = expected
        .values()
        .filter(|r| **r == "principle_not_delivered")
        .count();
    assert_eq!(
        pre_rows.len(),
        20,
        "production history changed: expected 20 results"
    );
    assert_eq!(
        proven_count, 20,
        "all 20 pre-existing rows should be proven undelivered"
    );

    let tasks_before = task_states(&pool).await;
    let retired_before: BTreeSet<i64> = tasks_before
        .iter()
        .filter(|(_, s)| s.0.is_some())
        .map(|(i, _)| *i)
        .collect();
    let trial_ids = [247_i64, 248];
    let cols: Vec<String> = sqlx::query_scalar("SELECT name FROM pragma_table_info('knowledge')")
        .fetch_all(&pool)
        .await
        .unwrap();
    let knowledge_before = knowledge_rows(&pool, &cols, &trial_ids).await;

    // ---- migrate ----
    sqlx::migrate!("./migrations").run(&pool).await.unwrap();

    // 1. nothing deleted, every old row invalidated with the computed reason.
    let after = reasons(&pool).await;
    assert_eq!(after.len(), pre_rows.len());
    for (id, at, reason) in &after {
        assert!(at.is_some(), "result {id} not invalidated");
        assert_eq!(
            reason.as_deref(),
            Some(expected[id]),
            "reason of result {id}"
        );
    }
    let n: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM area_exam_results WHERE invalidated_reason = 'principle_not_delivered'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(n, 20);

    // 2. tasks 15-19 live again, one restoration each with the prior values.
    let tasks_after = task_states(&pool).await;
    let restored = restorations(&pool).await;
    let restored_ids: BTreeSet<i64> = restored.iter().map(|r| r.0).collect();
    assert_eq!(
        restored.len(),
        restored_ids.len(),
        "one restoration per task"
    );
    assert_eq!(restored_ids, (15..=19).collect::<BTreeSet<i64>>());
    for (task, prior_at, prior_reason, _, _) in &restored {
        let before = &tasks_before[task];
        assert_eq!(
            before.0.as_deref(),
            Some(prior_at.as_str()),
            "prior_retired_at of {task}"
        );
        assert_eq!(
            before.1.as_deref(),
            Some(prior_reason.as_str()),
            "prior reason of {task}"
        );
        assert_eq!(tasks_after[task], (None, None), "task {task} still retired");
    }

    // 3. review has enough live tasks.
    let live: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM area_exam_tasks WHERE area = 'review' AND retired_at IS NULL",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert!(live >= EXAM_K as i64, "review has {live} live tasks");

    // 4. independently retired tasks stay retired, untouched.
    for id in retired_before.difference(&restored_ids) {
        assert_eq!(
            tasks_after[id], tasks_before[id],
            "task {id} must stay retired"
        );
    }
    assert_eq!(tasks_after.len(), tasks_before.len());

    // 5. knowledge 247 / 248: no valid evidence, round restarts at 1, row unchanged.
    for k in trial_ids {
        assert_eq!(valid_count(&pool, k).await, 0, "valid results of {k}");
        // No valid row means the next pair starts the numbering again.
        let newest: Option<(i64, i64)> = sqlx::query_as(concat!(
            "SELECT round, COUNT(*) FROM area_exam_results WHERE knowledge_id = ? AND ",
            valid_result_sql!(),
            " GROUP BY round ORDER BY round DESC LIMIT 1"
        ))
        .bind(k)
        .fetch_optional(&pool)
        .await
        .unwrap();
        assert!(newest.is_none(), "next round of {k} must be 1");
    }
    assert_eq!(
        knowledge_rows(&pool, &cols, &trial_ids).await,
        knowledge_before
    );
    let marked: Vec<Option<String>> =
        sqlx::query_scalar("SELECT revalidation FROM knowledge WHERE id IN (247, 248)")
            .fetch_all(&pool)
            .await
            .unwrap();
    assert!(
        marked.iter().all(Option::is_none),
        "0362 must not touch trial rows"
    );

    // 6. schema objects and their behaviour (rolled back).
    for name in [
        "trg_area_exam_results_v3_insert",
        "trg_area_exam_results_v3_update",
        "trg_area_exam_results_reason_insert",
        "trg_area_exam_results_reason_update",
        "idx_area_exam_results_valid",
    ] {
        let found: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM sqlite_master WHERE name = ?")
            .bind(name)
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(found, 1, "{name} missing");
    }
    let insert = "INSERT INTO area_exam_results
        (knowledge_id, task_id, round, condition, score, created_at, protocol_version)
        VALUES (247, 15, 99, 'with', 1.0, '2026-12-02T00:00:00Z', ?)";
    let mut tx = crate::storage::begin_write(&pool).await.unwrap();
    assert!(
        sqlx::query(insert)
            .bind(EXAM_PROTOCOL_VERSION)
            .execute(&mut *tx)
            .await
            .is_err(),
        "a v3 row without audit must be rejected"
    );
    sqlx::query(insert)
        .bind(None::<i64>)
        .execute(&mut *tx)
        .await
        .expect("an old-binary row must still insert");
    let valid: i64 = sqlx::query_scalar(concat!(
        "SELECT COUNT(*) FROM area_exam_results WHERE round = 99 AND ",
        valid_result_sql!()
    ))
    .fetch_one(&mut *tx)
    .await
    .unwrap();
    assert_eq!(valid, 0, "an old-binary row is never valid");
    tx.rollback().await.unwrap();

    // 7. idempotency.
    let (res_before, rest_before, tasks_snap) = (
        reasons(&pool).await,
        restorations(&pool).await,
        task_states(&pool).await,
    );
    sqlx::migrate!("./migrations").run(&pool).await.unwrap();
    let m360 = include_str!("../../../../migrations/0360_exam_result_validity.sql");
    let start = m360.find("UPDATE area_exam_results").expect("0360 UPDATE");
    let end = start + m360[start..].find(';').expect("end of 0360 UPDATE") + 1;
    sqlx::raw_sql(&m360[start..end])
        .execute(&pool)
        .await
        .unwrap();
    sqlx::raw_sql(include_str!(
        "../../../../migrations/0361_restore_wrongly_retired_exam_tasks.sql"
    ))
    .execute(&pool)
    .await
    .unwrap();
    assert_eq!(reasons(&pool).await, res_before);
    assert_eq!(restorations(&pool).await, rest_before);
    assert_eq!(task_states(&pool).await, tasks_snap);
}
