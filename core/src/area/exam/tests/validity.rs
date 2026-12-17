//! Exam result validity: the invalid rows of the old exam protocol are kept but ignored by every
//! reader, the tasks they wrongly retired come back, and the automatic effects are suspended.

use super::*;

const RETIRED_AT: &str = "2026-11-30T20:08:26.917Z";
const RESULT_AT: &str = "2026-11-30T20:08:00Z";

async fn seed_knowledge(pool: &sqlx::SqlitePool, id: i64, area: &str) {
    let title = format!("principle {id}");
    // A pool migrated only through 358 predates the folders (the column arrives with the later
    // migration), so the folder is named only when the column exists. The table name is a
    // placeholder on purpose: this is the one fixture that writes a pre-folder schema.
    let table = "knowledge";
    let folders: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM pragma_table_info('knowledge') WHERE name = 'folder_id'",
    )
    .fetch_one(pool)
    .await
    .unwrap();
    let (column, value) = if folders > 0 {
        (
            ", folder_id",
            ", (SELECT id FROM brain_folders WHERE kind = 'inbox')",
        )
    } else {
        ("", "")
    };
    // Audited: `table`, `column` and `value` are literals chosen in this function, never input.
    sqlx::query(sqlx::AssertSqlSafe(format!(
        "INSERT INTO {table}
           (id, layer, scope_kind, scope_id, source, kind, title, body, fingerprint, status, trial, created_at{column})
         VALUES (?, 'procedural', 'area', ?, 'owner', 'memory', ?, 'a body', ?, 'active', 1, '2026-11-30T00:00:00+00:00'{value})"
    )))
    .bind(id)
    .bind(area)
    .bind(&title)
    .bind(crate::knowledge::title_fingerprint(&title))
    .execute(pool)
    .await
    .unwrap();
}

/// A research task "question id" / "answer id" with an explicit id, optionally retired.
async fn seed_task_row(
    pool: &sqlx::SqlitePool,
    id: i64,
    area: &str,
    retired: Option<(&str, &str)>,
) {
    sqlx::query(
        "INSERT INTO area_exam_tasks
           (id, area, kind, prompt, answer_key, created_at, retired_at, retired_reason)
         VALUES (?, ?, 'research', ?, ?, '2026-11-29T00:00:00Z', ?, ?)",
    )
    .bind(id)
    .bind(area)
    .bind(format!("question {id}"))
    .bind(json!({"answers": [format!("answer {id}")], "quote": "q"}).to_string())
    .bind(retired.map(|r| r.0))
    .bind(retired.map(|r| r.1))
    .execute(pool)
    .await
    .unwrap();
}

async fn seed_result(
    pool: &sqlx::SqlitePool,
    k: i64,
    task: i64,
    round: i64,
    condition: &str,
    score: f64,
    version: Option<i64>,
) {
    let hash = (condition == "with").then_some("hash");
    // Older rows are also seeded before migration 0381, where the pair columns do not exist.
    let query = if version >= Some(EXAM_PROTOCOL_VERSION) {
        sqlx::query(
            "INSERT INTO area_exam_results
               (knowledge_id, task_id, round, condition, score, created_at, protocol_version, subject_agent_id, principle_knowledge_id, runner, model, prompt_hash, principle_hash,
                pair_seq, pair_order, arm_pos, seed, context_hash)
             VALUES (?, ?, ?, ?, ?, ?, ?, 'subject', 1, 'runner', 'model', 'prompt', ?, ?, 'with_first', ?, 0, 'ctx')",
        )
        .bind(k)
        .bind(task)
        .bind(round)
        .bind(condition)
        .bind(score)
        .bind(RESULT_AT)
        .bind(version)
        .bind(hash)
        .bind((round - 1) * EXAM_K as i64 + task)
        .bind(if condition == "with" { 1_i64 } else { 2 })
    } else {
        sqlx::query(
            "INSERT INTO area_exam_results
               (knowledge_id, task_id, round, condition, score, created_at, protocol_version, subject_agent_id, principle_knowledge_id, runner, model, prompt_hash, principle_hash)
             VALUES (?, ?, ?, ?, ?, ?, ?, 'subject', 1, 'runner', 'model', 'prompt', ?)",
        )
        .bind(k)
        .bind(task)
        .bind(round)
        .bind(condition)
        .bind(score)
        .bind(RESULT_AT)
        .bind(version)
        .bind(hash)
    };
    query.execute(pool).await.unwrap();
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

async fn unversioned_count(pool: &sqlx::SqlitePool, k: i64) -> i64 {
    sqlx::query_scalar(
        "SELECT COUNT(*) FROM area_exam_results WHERE knowledge_id = ? AND protocol_version IS NULL",
    )
    .bind(k)
    .fetch_one(pool)
    .await
    .unwrap()
}

/// The ids of the area's tasks that are not retired.
async fn live_ids(pool: &sqlx::SqlitePool, area: &str) -> Vec<i64> {
    sqlx::query_scalar(
        "SELECT id FROM area_exam_tasks WHERE area = ? AND retired_at IS NULL ORDER BY id",
    )
    .bind(area)
    .fetch_all(pool)
    .await
    .unwrap()
}

type KnowledgeSnapshot = Vec<(i64, String, i64, String, String)>;

async fn knowledge_snapshot(pool: &sqlx::SqlitePool) -> KnowledgeSnapshot {
    sqlx::query_as("SELECT id, status, trial, title, body FROM knowledge ORDER BY id")
        .fetch_all(pool)
        .await
        .unwrap()
}

/// A migrated database with the reviewer subject agent and `n` live tasks 1..=n in `review`.
async fn review_pool(n: i64) -> sqlx::SqlitePool {
    let pool = crate::testdb::fresh_pool().await;
    seed_agent(&pool, "reviewer", Some("review"), "package").await;
    for id in 1..=n {
        seed_task_row(&pool, id, "review", None).await;
    }
    pool
}

/// The production state, through migration 0360 only: knowledge 247/248 in trial, tasks 15-19
/// retired `non_discriminating` on 20 old rows, a `broken_key` task (20), a `non_discriminating`
/// task that also has a VALID result (21), a live task (22) and a hand-retired task (23).
async fn seed_scenario(pool: &sqlx::SqlitePool) {
    seed_agent(pool, "reviewer", Some("review"), "package").await;
    seed_knowledge(pool, 247, "review").await;
    seed_knowledge(pool, 248, "review").await;
    for id in 15..=19 {
        seed_task_row(pool, id, "review", Some((RETIRED_AT, "non_discriminating"))).await;
    }
    seed_task_row(pool, 20, "review", Some((RETIRED_AT, "broken_key"))).await;
    seed_task_row(pool, 21, "review", Some((RETIRED_AT, "non_discriminating"))).await;
    seed_task_row(pool, 22, "review", None).await;
    seed_task_row(pool, 23, "review", Some((RETIRED_AT, "manual"))).await;
    // The 20 old rows: no protocol version.
    for k in [247, 248] {
        for task in 15..=19 {
            for condition in ["with", "without"] {
                seed_result(pool, k, task, 1, condition, 1.0, None).await;
            }
        }
    }
    // Other retired tasks, each with four old equal rows.
    for (task, score) in [(20, 0.0), (21, 1.0), (23, 1.0)] {
        for round in 1..=2 {
            for condition in ["with", "without"] {
                seed_result(pool, 249, task, round, condition, score, None).await;
            }
        }
    }
    // Task 21 also has one valid result: it must stay retired.
    // A valid row needs the pair columns (0381) and a round reads the task checks (0382); only
    // those two are applied, so 0361 does not run early.
    crate::testdb::apply_migration(pool, 381).await;
    crate::testdb::apply_migration(pool, 382).await;
    seed_result(pool, 900, 21, 1, "with", 1.0, Some(EXAM_PROTOCOL_VERSION)).await;
}

#[tokio::test]
async fn migration_stamps_old_rows_invalid_and_restores_the_wrongly_retired_tasks() {
    let pool = crate::testdb::pool_migrated_through(358).await;
    seed_knowledge(&pool, 247, "review").await;
    for id in 15..=19 {
        seed_task_row(
            &pool,
            id,
            "review",
            Some((RETIRED_AT, "non_discriminating")),
        )
        .await;
    }
    seed_task_row(&pool, 20, "review", Some((RETIRED_AT, "broken_key"))).await;
    seed_task_row(&pool, 23, "review", Some((RETIRED_AT, "manual"))).await;
    for task in [15, 16, 17, 18, 19, 20, 23] {
        for condition in ["with", "without"] {
            for round in 1..=2 {
                // 15-19: both conditions ran the byte-identical prompt (the proven cause);
                // 20: the prompts differ; 23: no run row at all.
                let prompt = if task == 20 && condition == "with" {
                    format!("question {task} + principle")
                } else {
                    format!("question {task}")
                };
                let run_id: Option<i64> = if task == 23 {
                    None
                } else {
                    Some(
                        sqlx::query(
                            "INSERT INTO runs (prompt, status, mode, created_at)
                             VALUES (?, 'completed', 'worktree', 't')",
                        )
                        .bind(prompt)
                        .execute(&pool)
                        .await
                        .unwrap()
                        .last_insert_rowid(),
                    )
                };
                sqlx::query(
                    "INSERT INTO area_exam_results
                       (knowledge_id, task_id, round, condition, score, created_at, run_id)
                     VALUES (247, ?, ?, ?, ?, ?, ?)",
                )
                .bind(task)
                .bind(round)
                .bind(condition)
                .bind(if task == 20 { 0.0 } else { 1.0 })
                .bind(RESULT_AT)
                .bind(run_id)
                .execute(&pool)
                .await
                .unwrap();
            }
        }
    }
    crate::testdb::apply_migrations_after(&pool, 358).await;

    type Stamped = (Option<i64>, Option<String>, Option<String>, i64);
    let rows: Vec<Stamped> = sqlx::query_as(
        "SELECT protocol_version, invalidated_at, invalidated_reason, task_id FROM area_exam_results",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(rows.len(), 28, "no row may be deleted");
    for (version, at, reason, task) in rows {
        assert_eq!(version, None);
        assert!(at.is_some(), "every old row is stamped invalid");
        // Proven only where both conditions ran the identical prompt; anything else is unaudited.
        let expected = if (15..=19).contains(&task) {
            "principle_not_delivered"
        } else {
            "unaudited_legacy"
        };
        assert_eq!(reason.as_deref(), Some(expected), "task {task}");
    }
    assert_eq!(valid_count(&pool, 247).await, 0);

    // 0361 already restored the causal ones; the broken_key and the hand-retired stay retired.
    assert_eq!(live_ids(&pool, "review").await, vec![15, 16, 17, 18, 19]);
    assert_eq!(restore_wrongly_retired_tasks(&pool).await.unwrap(), 0);
    assert_eq!(row_state(&pool, 247).await, ("active".to_string(), 1));
}

#[tokio::test]
async fn restoration_and_the_exam_start_clean_while_the_old_rows_stay_ignored() {
    let pool = crate::testdb::pool_migrated_through(360).await;
    seed_scenario(&pool).await;
    let before = knowledge_snapshot(&pool).await;

    // The old rows are invisible to every reader before anything runs.
    assert_eq!(valid_count(&pool, 247).await, 0);
    assert_eq!(live_ids(&pool, "review").await, vec![22]);

    assert_eq!(restore_wrongly_retired_tasks(&pool).await.unwrap(), 5);
    assert_eq!(
        live_ids(&pool, "review").await,
        vec![15, 16, 17, 18, 19, 22],
        "review has at least EXAM_K live tasks again"
    );

    // The original retirement is preserved before it is cleared.
    let kept: Vec<(i64, String, String)> = sqlx::query_as(
        "SELECT task_id, prior_retired_at, prior_retired_reason
         FROM area_exam_task_restorations ORDER BY task_id",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(
        kept,
        (15..=19)
            .map(|id| (id, RETIRED_AT.to_string(), "non_discriminating".to_string()))
            .collect::<Vec<_>>()
    );
    // broken_key, the task with a valid result and the hand-retired one stay retired.
    for (id, reason) in [
        (20, "broken_key"),
        (21, "non_discriminating"),
        (23, "manual"),
    ] {
        let state: (Option<String>, Option<String>) =
            sqlx::query_as("SELECT retired_at, retired_reason FROM area_exam_tasks WHERE id = ?")
                .bind(id)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(
            state,
            (Some(RETIRED_AT.to_string()), Some(reason.to_string()))
        );
    }
    // The 20 old rows are all still there.
    assert_eq!(unversioned_count(&pool, 247).await, 10);
    assert_eq!(unversioned_count(&pool, 248).await, 10);
    // Restoration touched no knowledge row.
    assert_eq!(knowledge_snapshot(&pool).await, before);

    // A row inserted without a protocol version is ignored by every reader.
    seed_result(&pool, 247, 15, 2, "with", 1.0, None).await;
    assert_eq!(valid_count(&pool, 247).await, 0);

    // 247/248 keep their trial slots.
    assert_eq!(
        crate::area::exam::in_flight(&pool, "review").await.unwrap(),
        vec![247, 248]
    );
    assert_eq!(row_state(&pool, 247).await, ("active".to_string(), 1));
    assert_eq!(row_state(&pool, 248).await, ("active".to_string(), 1));
}

#[tokio::test]
async fn restoration_happens_once_per_task() {
    let pool = crate::testdb::pool_migrated_through(360).await;
    seed_scenario(&pool).await;
    assert_eq!(restore_wrongly_retired_tasks(&pool).await.unwrap(), 5);
    assert_eq!(restore_wrongly_retired_tasks(&pool).await.unwrap(), 0);
    // A task retired again after its restoration is not put back a second time.
    retire_task(&pool, 15, "non_discriminating").await.unwrap();
    assert_eq!(restore_wrongly_retired_tasks(&pool).await.unwrap(), 0);
    assert!(!live_ids(&pool, "review").await.contains(&15));
}

/// The current predicate (v3: audit plus pair identity), with the version literal from the constant.
pub(super) fn expected_predicate(prefix: &str) -> String {
    let p = prefix;
    format!(
        "{p}invalidated_at IS NULL AND {p}protocol_version >= {EXAM_PROTOCOL_VERSION} \
         AND {p}subject_agent_id IS NOT NULL AND {p}principle_knowledge_id IS NOT NULL \
         AND {p}runner IS NOT NULL AND {p}model IS NOT NULL AND {p}prompt_hash IS NOT NULL \
         AND {p}pair_seq IS NOT NULL AND {p}pair_order IS NOT NULL AND {p}arm_pos IN (1, 2) \
         AND {p}seed IS NOT NULL AND {p}context_hash IS NOT NULL \
         AND (({p}condition = 'with' AND {p}principle_hash IS NOT NULL) \
         OR ({p}condition = 'without' AND {p}principle_hash IS NULL))"
    )
}

/// The predicate as the applied migrations 0360 and 0361 wrote it, which never changes.
fn v2_predicate(prefix: &str) -> String {
    let p = prefix;
    format!(
        "{p}invalidated_at IS NULL AND {p}protocol_version >= 2 \
         AND {p}subject_agent_id IS NOT NULL AND {p}principle_knowledge_id IS NOT NULL \
         AND {p}runner IS NOT NULL AND {p}model IS NOT NULL AND {p}prompt_hash IS NOT NULL \
         AND (({p}condition = 'with' AND {p}principle_hash IS NOT NULL) \
         OR ({p}condition = 'without' AND {p}principle_hash IS NULL))"
    )
}

#[tokio::test]
async fn the_historic_sql_keeps_the_v2_predicate() {
    let restore = crate::area::exam::restore::restore_sql();
    assert!(
        restore.contains(&v2_predicate("r.")),
        "0361 lost the predicate"
    );
    assert!(restore.contains(") >= 4"));
    let migration = include_str!("../../../../migrations/0360_exam_result_validity.sql");
    assert!(
        migration.contains(&v2_predicate("")),
        "the index WHERE drifted"
    );
    assert!(
        migration.contains(&v2_predicate("NEW.")),
        "the trigger guard drifted"
    );
}

const INSERT_V2: &str = "INSERT INTO area_exam_results
   (knowledge_id, task_id, round, condition, score, created_at, protocol_version,
    subject_agent_id, principle_knowledge_id, principle_hash, runner, model, prompt_hash,
    pair_seq, pair_order, arm_pos, seed, context_hash)
 VALUES (1, 1, 1, 'with', 1.0, ?, ?, ?, ?, ?, ?, ?, ?, 1, 'with_first', 1, 0, 'ctx')";

async fn insert_v2(
    pool: &sqlx::SqlitePool,
    subject: Option<&str>,
    principle: Option<i64>,
    hash: Option<&str>,
    runner: Option<&str>,
    model: Option<&str>,
    prompt: Option<&str>,
) -> sqlx::Result<sqlx::sqlite::SqliteQueryResult> {
    sqlx::query(INSERT_V2)
        .bind(RESULT_AT)
        .bind(EXAM_PROTOCOL_VERSION)
        .bind(subject)
        .bind(principle)
        .bind(hash)
        .bind(runner)
        .bind(model)
        .bind(prompt)
        .execute(pool)
        .await
}

#[tokio::test]
async fn a_v2_row_without_metadata_is_rejected() {
    let pool = review_pool(1).await;
    seed_knowledge(&pool, 1, "review").await;
    let (s, p, h, r, m, x) = (
        Some("s"),
        Some(1),
        Some("h"),
        Some("r"),
        Some("m"),
        Some("x"),
    );
    // Each mandatory column missing on its own, then a "with" row without its principle hash.
    for (i, row) in [
        (None, p, h, r, m, x),
        (s, None, h, r, m, x),
        (s, p, None, r, m, x),
        (s, p, h, None, m, x),
        (s, p, h, r, None, x),
        (s, p, h, r, m, None),
    ]
    .into_iter()
    .enumerate()
    {
        let out = insert_v2(&pool, row.0, row.1, row.2, row.3, row.4, row.5).await;
        assert!(out.is_err(), "case {i} was accepted");
    }
    // A "without" row must not carry a principle hash.
    let bad = sqlx::query(
        "INSERT INTO area_exam_results
           (knowledge_id, task_id, round, condition, score, created_at, protocol_version,
            subject_agent_id, principle_knowledge_id, principle_hash, runner, model, prompt_hash,
            pair_seq, pair_order, arm_pos, seed, context_hash)
         VALUES (1, 1, 1, 'without', 1.0, ?, ?, 's', 1, 'h', 'r', 'm', 'x', 1, 'with_first', 2, 0, 'ctx')",
    )
    .bind(RESULT_AT)
    .bind(EXAM_PROTOCOL_VERSION)
    .execute(&pool)
    .await;
    assert!(bad.is_err());
    // The complete row (effort left NULL) is accepted and counts.
    insert_v2(&pool, s, p, h, r, m, x).await.unwrap();
    assert_eq!(valid_count(&pool, 1).await, 1);
}

#[tokio::test]
async fn an_update_that_strips_metadata_is_rejected() {
    let pool = review_pool(1).await;
    seed_knowledge(&pool, 1, "review").await;
    insert_v2(
        &pool,
        Some("s"),
        Some(1),
        Some("h"),
        Some("r"),
        Some("m"),
        Some("x"),
    )
    .await
    .unwrap();
    for column in [
        "subject_agent_id",
        "principle_knowledge_id",
        "principle_hash",
        "runner",
        "model",
        "prompt_hash",
    ] {
        // `column` comes from the fixed literal list above, so the SQL is safe.
        let out = sqlx::query(sqlx::AssertSqlSafe(format!(
            "UPDATE area_exam_results SET {column} = NULL"
        )))
        .execute(&pool)
        .await;
        assert!(out.is_err(), "stripping {column} was accepted");
    }
    // Promoting a row with no audit to v2 is the same strip, seen from the version.
    seed_result(&pool, 1, 2, 1, "with", 1.0, None).await;
    sqlx::query(
        "UPDATE area_exam_results SET runner = NULL, protocol_version = NULL WHERE task_id = 2",
    )
    .execute(&pool)
    .await
    .unwrap();
    let out = sqlx::query("UPDATE area_exam_results SET protocol_version = ? WHERE task_id = 2")
        .bind(EXAM_PROTOCOL_VERSION)
        .execute(&pool)
        .await;
    assert!(out.is_err());
    assert_eq!(valid_count(&pool, 1).await, 1);
}

#[tokio::test]
async fn invalidating_a_row_is_allowed() {
    let pool = review_pool(1).await;
    seed_knowledge(&pool, 1, "review").await;
    insert_v2(
        &pool,
        Some("s"),
        Some(1),
        Some("h"),
        Some("r"),
        Some("m"),
        Some("x"),
    )
    .await
    .unwrap();
    // A reason is mandatory with an invalidation, from either statement.
    let no_reason = sqlx::query("UPDATE area_exam_results SET invalidated_at = ?")
        .bind(RESULT_AT)
        .execute(&pool)
        .await;
    assert!(no_reason.is_err());
    sqlx::query("UPDATE area_exam_results SET invalidated_at = ?, invalidated_reason = 'test'")
        .bind(RESULT_AT)
        .execute(&pool)
        .await
        .unwrap();
    assert_eq!(valid_count(&pool, 1).await, 0);
    // An invalidated row may even lose its audit: it does not claim to be evidence.
    sqlx::query("UPDATE area_exam_results SET runner = NULL")
        .execute(&pool)
        .await
        .unwrap();
    let bare = sqlx::query(
        "INSERT INTO area_exam_results
           (knowledge_id, task_id, round, condition, score, created_at, protocol_version, invalidated_at)
         VALUES (1, 1, 1, 'with', 1.0, ?, ?, ?)",
    )
    .bind(RESULT_AT)
    .bind(EXAM_PROTOCOL_VERSION)
    .bind(RESULT_AT)
    .execute(&pool)
    .await;
    assert!(bare.is_err(), "an invalidation without a reason is refused");
}

#[tokio::test]
async fn a_row_from_an_old_binary_never_counts_as_valid() {
    let pool = review_pool(1).await;
    seed_knowledge(&pool, 1, "review").await;
    // Exactly what the previous binary writes: no version, no audit, no invalidation.
    for _ in 0..3 {
        for condition in ["with", "without"] {
            sqlx::query(
                "INSERT INTO area_exam_results (knowledge_id, task_id, round, condition, score, run_id, created_at)
                 VALUES (1, 1, 1, ?, 1.0, NULL, ?)",
            )
            .bind(condition)
            .bind(RESULT_AT)
            .execute(&pool)
            .await
            .unwrap();
        }
    }
    assert_eq!(valid_count(&pool, 1).await, 0);
    // It does not hold the unique key either: a v2 row of the same key goes in.
    insert_v2(
        &pool,
        Some("s"),
        Some(1),
        Some("h"),
        Some("r"),
        Some("m"),
        Some("x"),
    )
    .await
    .unwrap();
    assert_eq!(valid_count(&pool, 1).await, 1);
}

#[tokio::test]
async fn only_one_valid_row_per_round_task_and_condition() {
    let pool = review_pool(1).await;
    seed_knowledge(&pool, 1, "review").await;
    seed_result(&pool, 1, 1, 1, "with", 1.0, Some(EXAM_PROTOCOL_VERSION)).await;
    let duplicate = sqlx::query(
        "INSERT INTO area_exam_results
           (knowledge_id, task_id, round, condition, score, created_at, protocol_version, subject_agent_id, principle_knowledge_id, runner, model, prompt_hash, principle_hash, pair_seq, pair_order, arm_pos, seed, context_hash)
         VALUES (1, 1, 1, 'with', 0.0, ?, ?, 'subject', 1, 'runner', 'model', 'prompt', 'hash', 1, 'with_first', 1, 0, 'ctx')",
    )
    .bind(RESULT_AT)
    .bind(EXAM_PROTOCOL_VERSION)
    .execute(&pool)
    .await;
    assert!(
        duplicate.is_err(),
        "a second valid row of the same key is rejected"
    );
    // Invalid rows are history: any number of them may share the key.
    seed_result(&pool, 1, 1, 1, "with", 0.0, None).await;
    seed_result(&pool, 1, 1, 1, "with", 0.0, None).await;
    seed_result(&pool, 1, 1, 1, "with", 0.0, Some(EXAM_PROTOCOL_VERSION - 1)).await;
}

#[tokio::test]
async fn invalid_rows_do_not_count_for_the_pair_number() {
    let pool = review_pool(0).await;
    seed_knowledge(&pool, 1, "review").await;
    let tasks = super::kit::seed_probe_set(&pool, "review", 1, 5, "research").await;
    // Invalid rows at pair 1: the first real pair is still pair 1.
    for task in &tasks {
        for condition in ["with", "without"] {
            seed_result(&pool, 1, *task, 1, condition, 1.0, None).await;
        }
    }
    let runner = super::kit::KitRunner::new(|_: &super::kit::Call| super::kit::Reply::Right);
    let exec = FakeExec::panicking();
    for pair in 1..=2_i64 {
        let out = run_pairs(&pool, &runner, &exec, "review", 1, 1)
            .await
            .unwrap();
        assert_eq!(out, PairBatchOutcome::Ran { pairs: 1 });
        assert_eq!(valid_count(&pool, 1).await, 2 * pair);
        let last: i64 = sqlx::query_scalar(concat!(
            "SELECT MAX(round) FROM area_exam_results WHERE ",
            valid_result_sql!()
        ))
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(last, pair);
    }
}

#[tokio::test]
async fn the_area_view_ignores_invalid_rows() {
    let pool = review_pool(5).await;
    seed_knowledge(&pool, 1, "review").await;
    for task in 1..=5 {
        seed_result(&pool, 1, task, 1, "with", 1.0, None).await;
        seed_result(&pool, 1, task, 1, "without", 0.0, None).await;
    }
    let detail = crate::area::views::detail(&pool, "review")
        .await
        .unwrap()
        .unwrap();
    let exam = detail.rows[0].exam.as_ref().unwrap();
    assert_eq!(exam.rounds, 0);
    assert_eq!(exam.gain, None);
}

/// A runner whose answers carry no launch audit, as a runner that launches no real run would.
struct UnauditedRunner;

#[async_trait::async_trait]
impl ExamRunner for UnauditedRunner {
    async fn run(
        &self,
        _subject: &str,
        _principle: Option<&Principle>,
        _task_prompt: &str,
    ) -> Result<ExamOutput, String> {
        Ok(ExamOutput {
            text: "answer".to_string(),
            run_id: None,
            audit: None,
        })
    }
}

#[tokio::test]
async fn a_pair_whose_answers_have_no_audit_fails_closed() {
    let pool = review_pool(0).await;
    seed_knowledge(&pool, 1, "review").await;
    let exec = FakeExec::panicking();
    super::kit::seed_probe_set(&pool, "review", 1, 5, "research").await;
    let out = run_pairs(&pool, &UnauditedRunner, &exec, "review", 1, 1)
        .await
        .unwrap();
    assert!(matches!(out, PairBatchOutcome::Infra(_)), "{out:?}");
    let rows: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM area_exam_results")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(rows, 0, "no row is written without an audit");
}
