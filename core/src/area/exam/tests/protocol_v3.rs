//! Protocol v3 schema (0381) and the probe-task tables (0382): the pair columns are part of the
//! validity predicate, the older rows stay readable but never count, and both migrations only add.

use super::validity::expected_predicate;
use super::*;

const AT: &str = "2026-12-02T00:00:00Z";

/// One valid v3 result with the full launch audit and pair columns, for the given task and round.
#[allow(clippy::too_many_arguments)]
pub(super) async fn seed_v3_row(
    pool: &sqlx::SqlitePool,
    knowledge_id: i64,
    task_id: i64,
    round: i64,
    pair_seq: i64,
    condition: &str,
    score: f64,
) {
    let arm_pos: i64 = if condition == "with" { 1 } else { 2 };
    sqlx::query(
        "INSERT INTO area_exam_results
           (knowledge_id, task_id, round, condition, score, created_at, protocol_version,
            subject_agent_id, principle_knowledge_id, principle_hash, runner, model, prompt_hash,
            pair_seq, pair_order, arm_pos, seed, context_hash)
         VALUES (?, ?, ?, ?, ?, ?, ?, 'subject', 1, ?, 'runner', 'model', 'prompt',
                 ?, 'with_first', ?, 0, 'ctx')",
    )
    .bind(knowledge_id)
    .bind(task_id)
    .bind(round)
    .bind(condition)
    .bind(score)
    .bind(AT)
    .bind(EXAM_PROTOCOL_VERSION)
    .bind((condition == "with").then_some("hash"))
    .bind(pair_seq)
    .bind(arm_pos)
    .execute(pool)
    .await
    .unwrap();
}

/// A valid v3 result whose task is the pair itself.
pub(super) async fn seed_v3_result(
    pool: &sqlx::SqlitePool,
    knowledge_id: i64,
    pair_seq: i64,
    arm_pos: i64,
    condition: &str,
    score: f64,
) {
    let round = (pair_seq - 1) / EXAM_K as i64 + 1;
    assert_eq!(arm_pos, if condition == "with" { 1 } else { 2 });
    seed_v3_row(
        pool,
        knowledge_id,
        pair_seq,
        round,
        pair_seq,
        condition,
        score,
    )
    .await;
}

/// A "with" row of knowledge 1 with the full audit and whatever pair columns the caller gives.
async fn insert_with_pair(
    pool: &sqlx::SqlitePool,
    pair_seq: Option<i64>,
    arm_pos: Option<i64>,
    seed: Option<i64>,
) -> sqlx::Result<sqlx::sqlite::SqliteQueryResult> {
    sqlx::query(
        "INSERT INTO area_exam_results
           (knowledge_id, task_id, round, condition, score, created_at, protocol_version,
            subject_agent_id, principle_knowledge_id, principle_hash, runner, model, prompt_hash,
            pair_seq, pair_order, arm_pos, seed, context_hash)
         VALUES (1, 1, 1, 'with', 1.0, ?, ?, 's', 1, 'h', 'r', 'm', 'x',
                 ?, 'with_first', ?, ?, 'ctx')",
    )
    .bind(AT)
    .bind(EXAM_PROTOCOL_VERSION)
    .bind(pair_seq)
    .bind(arm_pos)
    .bind(seed)
    .execute(pool)
    .await
}

/// A v2 row: the full 0360 audit, no pair columns.
async fn insert_v2_row(pool: &sqlx::SqlitePool, task_id: i64) {
    sqlx::query(
        "INSERT INTO area_exam_results
           (knowledge_id, task_id, round, condition, score, run_id, created_at, protocol_version,
            subject_agent_id, principle_knowledge_id, principle_hash, runner, model, effort,
            prompt_hash)
         VALUES (1, ?, 1, 'with', 1.0, 7, ?, 2, 's', 1, 'h', 'r', 'm', 'e', 'x')",
    )
    .bind(task_id)
    .bind(AT)
    .execute(pool)
    .await
    .unwrap();
}

async fn count(pool: &sqlx::SqlitePool, table: &str) -> i64 {
    // `table` is always a literal of this file.
    sqlx::query_scalar(sqlx::AssertSqlSafe(format!("SELECT COUNT(*) FROM {table}")))
        .fetch_one(pool)
        .await
        .unwrap()
}

async fn rows_of(pool: &sqlx::SqlitePool, sql: &'static str) -> Vec<String> {
    sqlx::query_scalar(sql).fetch_all(pool).await.unwrap()
}

async fn seed_legacy_tasks(pool: &sqlx::SqlitePool) {
    for id in 1..=3_i64 {
        sqlx::query(
            "INSERT INTO area_exam_tasks (id, area, kind, prompt, answer_key, created_at)
             VALUES (?, 'review', 'research', 'q', '{}', ?)",
        )
        .bind(id)
        .bind(AT)
        .execute(pool)
        .await
        .unwrap();
    }
}

const TASK_ROWS: &str = "SELECT json_array(id, area, kind, prompt, answer_key, created_at,
       retired_at, retired_reason)
     FROM area_exam_tasks ORDER BY id";

const RESULT_ROWS: &str = "SELECT json_array(id, knowledge_id, task_id, round, condition, score,
       run_id, created_at, protocol_version, subject_agent_id, principle_knowledge_id,
       principle_hash, runner, model, effort, prompt_hash, invalidated_at, invalidated_reason)
     FROM area_exam_results ORDER BY id";

fn error_text(out: sqlx::Result<sqlx::sqlite::SqliteQueryResult>) -> String {
    out.expect_err("the statement must be refused").to_string()
}

#[test]
fn protocol_version_is_three() {
    assert_eq!(EXAM_PROTOCOL_VERSION, 3);
    assert_eq!(exam_protocol_version!(), "3");
}

#[tokio::test]
async fn a_v3_row_without_pair_columns_is_rejected_by_the_trigger() {
    let pool = crate::testdb::fresh_pool().await;
    let error = error_text(insert_with_pair(&pool, Some(1), Some(1), None).await);
    assert!(error.contains("exam result v3 requires"), "{error}");
    insert_with_pair(&pool, Some(1), Some(1), Some(0))
        .await
        .unwrap();
    assert!(
        insert_with_pair(&pool, Some(2), Some(3), Some(0))
            .await
            .is_err()
    );
}

#[tokio::test]
async fn a_valid_v3_row_matches_the_macro_and_a_v2_row_never_does() {
    let pool = crate::testdb::fresh_pool().await;
    seed_v3_result(&pool, 1, 1, 1, "with", 1.0).await;
    insert_v2_row(&pool, 2).await;
    let valid: i64 = sqlx::query_scalar(concat!(
        "SELECT COUNT(*) FROM area_exam_results WHERE ",
        valid_result_sql!()
    ))
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(valid, 1);
    assert_eq!(count(&pool, "area_exam_results").await, 2);
}

#[tokio::test]
async fn the_unique_index_covers_the_pair() {
    let pool = crate::testdb::fresh_pool().await;
    seed_v3_result(&pool, 1, 1, 1, "with", 1.0).await;
    seed_v3_result(&pool, 1, 1, 2, "without", 0.0).await;
    // Another task and round, same pair and arm: still the same key.
    let error = error_text(
        sqlx::query(
            "INSERT INTO area_exam_results
               (knowledge_id, task_id, round, condition, score, created_at, protocol_version,
                subject_agent_id, principle_knowledge_id, principle_hash, runner, model,
                prompt_hash, pair_seq, pair_order, arm_pos, seed, context_hash)
             VALUES (1, 9, 9, 'with', 0.0, ?, ?, 's', 1, 'h', 'r', 'm', 'x',
                     1, 'with_first', 1, 0, 'ctx')",
        )
        .bind(AT)
        .bind(EXAM_PROTOCOL_VERSION)
        .execute(&pool)
        .await,
    );
    assert!(error.contains("UNIQUE"), "{error}");
    sqlx::query(
        "INSERT INTO area_exam_results
           (knowledge_id, task_id, round, condition, score, created_at, protocol_version,
            pair_seq, arm_pos, invalidated_at, invalidated_reason)
         VALUES (1, 1, 1, 'with', 0.0, ?, ?, 1, 1, ?, 'test')",
    )
    .bind(AT)
    .bind(EXAM_PROTOCOL_VERSION)
    .bind(AT)
    .execute(&pool)
    .await
    .unwrap();
}

async fn insert_aa(
    pool: &sqlx::SqlitePool,
    arm_pos: i64,
    run_order: i64,
    invalidated: Option<&str>,
) -> sqlx::Result<sqlx::sqlite::SqliteQueryResult> {
    sqlx::query(
        "INSERT INTO area_exam_aa_runs
           (area, pair_seq, arm_pos, run_order, seed, task_id, score, checks_passed, checks_total,
            runner, model, prompt_hash, context_hash, protocol_version, invalidated_at,
            invalidated_reason, created_at)
         VALUES ('review', 1, ?, ?, 0, 1, 0.6, 3, 5, 'r', 'm', 'x', 'ctx', ?, ?, ?, ?)",
    )
    .bind(arm_pos)
    .bind(run_order)
    .bind(EXAM_PROTOCOL_VERSION)
    .bind(invalidated)
    .bind(invalidated.map(|_| "test"))
    .bind(AT)
    .execute(pool)
    .await
}

#[tokio::test]
async fn an_aa_pair_lives_in_its_own_table() {
    let pool = crate::testdb::fresh_pool().await;
    insert_aa(&pool, 1, 1, None).await.unwrap();
    insert_aa(&pool, 2, 2, None).await.unwrap();
    let error = error_text(insert_aa(&pool, 1, 1, None).await);
    assert!(error.contains("UNIQUE"), "{error}");
    insert_aa(&pool, 1, 1, Some(AT)).await.unwrap();
    assert_eq!(count(&pool, "area_exam_results").await, 0);
    // The principle table still refuses a "with" row without its principle hash.
    let bad = sqlx::query(
        "INSERT INTO area_exam_results
           (knowledge_id, task_id, round, condition, score, created_at, protocol_version,
            subject_agent_id, principle_knowledge_id, runner, model, prompt_hash,
            pair_seq, pair_order, arm_pos, seed, context_hash)
         VALUES (1, 1, 1, 'with', 1.0, ?, ?, 's', 1, 'r', 'm', 'x', 1, 'with_first', 1, 0, 'ctx')",
    )
    .bind(AT)
    .bind(EXAM_PROTOCOL_VERSION)
    .execute(&pool)
    .await;
    assert!(bad.is_err());
    assert_eq!(count(&pool, "area_exam_results").await, 0);
}

#[tokio::test]
async fn migration_0378_is_additive() {
    let pool = crate::testdb::pool_migrated_through(380).await;
    seed_legacy_tasks(&pool).await;
    insert_v2_row(&pool, 1).await;
    insert_v2_row(&pool, 2).await;
    let results = rows_of(&pool, RESULT_ROWS).await;
    let tasks = rows_of(&pool, TASK_ROWS).await;
    crate::testdb::apply_migration(&pool, 381).await;
    assert_eq!(rows_of(&pool, RESULT_ROWS).await, results);
    assert_eq!(rows_of(&pool, TASK_ROWS).await, tasks);
    for table in [
        "area_exam_calibration_runs",
        "area_exam_infra_failures",
        "area_exam_aa_runs",
        "area_exam_aa_checks",
        "area_exam_verdicts",
    ] {
        assert_eq!(count(&pool, table).await, 0, "{table}");
    }
    let graded: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM area_exam_results
         WHERE checks_passed IS NOT NULL OR checks_total IS NOT NULL",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(graded, 0);
}

#[tokio::test]
async fn v2_rows_are_not_rewritten() {
    let pool = crate::testdb::pool_migrated_through(380).await;
    insert_v2_row(&pool, 1).await;
    crate::testdb::apply_migration(&pool, 381).await;
    let invalidated: Option<String> =
        sqlx::query_scalar("SELECT invalidated_at FROM area_exam_results")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(invalidated, None);
}

#[tokio::test]
async fn the_v3_triggers_use_the_macro_predicate() {
    let pool = crate::testdb::fresh_pool().await;
    let sql: String = sqlx::query_scalar(
        "SELECT sql FROM sqlite_master WHERE type = 'index' AND name = 'idx_area_exam_results_valid'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert!(sql.contains(VALID_RESULT_SQL), "{sql}");
    for name in [
        "trg_area_exam_results_v3_insert",
        "trg_area_exam_results_v3_update",
    ] {
        let sql: String = sqlx::query_scalar("SELECT sql FROM sqlite_master WHERE name = ?")
            .bind(name)
            .fetch_one(&pool)
            .await
            .unwrap();
        assert!(sql.contains(valid_result_sql!("NEW")), "{name}: {sql}");
    }
}

#[test]
fn the_migration_text_matches_the_constants() {
    assert_eq!(VALID_RESULT_SQL, expected_predicate(""));
    assert_eq!(valid_result_sql!("r"), expected_predicate("r."));
    let migration = include_str!("../../../../migrations/0381_exam_protocol_v3.sql");
    assert!(
        migration.contains(&expected_predicate("")),
        "the index WHERE drifted"
    );
    assert!(
        migration.contains(&expected_predicate("NEW.")),
        "the trigger guard drifted"
    );
}

#[tokio::test]
async fn graded_score_columns_exist_and_are_nullable() {
    let pool = crate::testdb::fresh_pool().await;
    seed_v3_result(&pool, 1, 1, 1, "with", 0.6).await;
    sqlx::query("UPDATE area_exam_results SET checks_passed = 3, checks_total = 5")
        .execute(&pool)
        .await
        .unwrap();
    seed_v3_result(&pool, 1, 2, 1, "with", 1.0).await;
    let graded: Vec<(f64, Option<i64>, Option<i64>)> = sqlx::query_as(
        "SELECT score, checks_passed, checks_total FROM area_exam_results ORDER BY pair_seq",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(graded, vec![(0.6, Some(3), Some(5)), (1.0, None, None)]);
}

#[tokio::test]
async fn migration_0379_is_additive_and_adds_the_probe_tables() {
    let pool = crate::testdb::pool_migrated_through(381).await;
    seed_legacy_tasks(&pool).await;
    let tasks = rows_of(&pool, TASK_ROWS).await;
    crate::testdb::apply_migration(&pool, 382).await;
    assert_eq!(rows_of(&pool, TASK_ROWS).await, tasks);
    let filled: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM area_exam_tasks
         WHERE calibrated_at IS NOT NULL OR knowledge_id IS NOT NULL
            OR principle_hash IS NOT NULL OR checks IS NOT NULL OR decision_question IS NOT NULL",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(filled, 0);
    assert_eq!(count(&pool, "area_exam_task_sets").await, 0);
    assert_eq!(count(&pool, "area_exam_filter_answers").await, 0);
}

async fn insert_task_set(
    pool: &sqlx::SqlitePool,
    hash: &str,
    status: &str,
) -> sqlx::Result<sqlx::sqlite::SqliteQueryResult> {
    sqlx::query(
        "INSERT INTO area_exam_task_sets
           (knowledge_id, principle_hash, status, protocol_version, created_at, updated_at)
         VALUES (1, ?, ?, ?, ?, ?)",
    )
    .bind(hash)
    .bind(status)
    .bind(EXAM_PROTOCOL_VERSION)
    .bind(AT)
    .bind(AT)
    .execute(pool)
    .await
}

#[tokio::test]
async fn a_task_set_is_unique_per_principle_and_hash() {
    let pool = crate::testdb::fresh_pool().await;
    insert_task_set(&pool, "a", "superseded").await.unwrap();
    let error = error_text(insert_task_set(&pool, "a", "generated").await);
    assert!(error.contains("UNIQUE"), "{error}");
    insert_task_set(&pool, "b", "generated").await.unwrap();
}

async fn insert_filter_answer(
    pool: &sqlx::SqlitePool,
    condition: &str,
) -> sqlx::Result<sqlx::sqlite::SqliteQueryResult> {
    sqlx::query(
        "INSERT INTO area_exam_filter_answers
           (task_id, knowledge_id, condition, reply, picks_principle, created_at)
         VALUES (1, 1, ?, 'B', 1, ?)",
    )
    .bind(condition)
    .bind(AT)
    .execute(pool)
    .await
}

#[tokio::test]
async fn a_filter_answer_is_unique_per_task_and_condition() {
    let pool = crate::testdb::fresh_pool().await;
    insert_filter_answer(&pool, "with").await.unwrap();
    insert_filter_answer(&pool, "without").await.unwrap();
    let error = error_text(insert_filter_answer(&pool, "with").await);
    assert!(error.contains("UNIQUE"), "{error}");
    let error = error_text(insert_filter_answer(&pool, "other").await);
    assert!(error.contains("CHECK"), "{error}");
}

#[tokio::test]
async fn the_calibration_and_aa_tables_carry_the_check_counts() {
    let pool = crate::testdb::fresh_pool().await;
    sqlx::query(
        "INSERT INTO area_exam_calibration_runs
           (task_id, score, checks_passed, checks_total, protocol_version, created_at)
         VALUES (1, 0.6, 3, 5, ?, ?)",
    )
    .bind(EXAM_PROTOCOL_VERSION)
    .bind(AT)
    .execute(&pool)
    .await
    .unwrap();
    insert_aa(&pool, 1, 1, None).await.unwrap();
    for table in ["area_exam_calibration_runs", "area_exam_aa_runs"] {
        let counts: (i64, i64) = sqlx::query_as(sqlx::AssertSqlSafe(format!(
            "SELECT checks_passed, checks_total FROM {table}"
        )))
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(counts, (3, 5), "{table}");
    }
}
