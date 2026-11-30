use sqlx::SqlitePool;

async fn pool() -> SqlitePool {
    crate::testdb::fresh_pool().await
}

#[tokio::test]
async fn migration_seeds_three_areas_and_the_new_tables() {
    let pool = pool().await;
    let slugs: Vec<String> = sqlx::query_scalar("SELECT slug FROM areas ORDER BY slug")
        .fetch_all(&pool)
        .await
        .unwrap();
    assert_eq!(slugs, ["coding", "research", "review"]);
    for sql in [
        "SELECT COUNT(*) FROM area_study_queue",
        "SELECT COUNT(*) FROM area_exam_tasks",
        "SELECT COUNT(*) FROM area_exam_results",
    ] {
        let n: i64 = sqlx::query_scalar(sql)
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(n, 0);
    }
    sqlx::query("SELECT area FROM agents LIMIT 1")
        .fetch_optional(&pool)
        .await
        .unwrap();
    sqlx::query("SELECT team_run_id FROM distill_queue LIMIT 1")
        .fetch_optional(&pool)
        .await
        .unwrap();
}

#[tokio::test]
async fn two_team_end_rows_for_different_team_runs_both_insert() {
    let pool = pool().await;
    // Same cause, every other id NULL: only team_run_id differs.
    for run in ["tr-1", "tr-2"] {
        sqlx::query(
            "INSERT OR IGNORE INTO distill_queue (cause, project_id, team_run_id, status, not_before, created_at)
             VALUES ('team_run_ended', 'p', ?, 'pending', 't', 't')",
        )
        .bind(run)
        .execute(&pool)
        .await
        .unwrap();
    }
    let n: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM distill_queue WHERE cause = 'team_run_ended'")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(n, 2, "the unique key must include team_run_id");
    // The same team run twice is still one row.
    sqlx::query(
        "INSERT OR IGNORE INTO distill_queue (cause, project_id, team_run_id, status, not_before, created_at)
         VALUES ('team_run_ended', 'p', 'tr-1', 'pending', 't', 't')",
    )
    .execute(&pool)
    .await
    .unwrap();
    let n: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM distill_queue WHERE cause = 'team_run_ended'")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(n, 2);
}

#[tokio::test]
async fn the_backfill_statements_set_the_area_of_package_agents_by_package_ref_prefix() {
    let pool = pool().await;
    for (id, r) in [
        ("coder", "coder@1.2.0"),
        ("reviewer", "reviewer@1.0.0"),
        ("researcher", "researcher@0.3.0"),
        ("other", "other@1.0.0"),
    ] {
        sqlx::query(
            "INSERT INTO agents (id, name, speciality, prompt, engine, capabilities, source, package_ref, created_at, updated_at)
             VALUES (?, ?, 's', 'p', NULL, '[]', 'package', ?, 't', 't')",
        )
        .bind(id)
        .bind(id)
        .bind(r)
        .execute(&pool)
        .await
        .unwrap();
    }
    // Re-run only the UPDATE lines of the migration: the CREATE/INSERT lines are not idempotent.
    for line in include_str!("../../migrations/0356_areas.sql")
        .lines()
        .filter(|l| l.starts_with("UPDATE agents"))
    {
        sqlx::query(line).execute(&pool).await.unwrap();
    }
    let area = |id: &'static str| {
        let pool = pool.clone();
        async move {
            sqlx::query_scalar::<_, Option<String>>("SELECT area FROM agents WHERE id = ?")
                .bind(id)
                .fetch_one(&pool)
                .await
                .unwrap()
        }
    };
    assert_eq!(area("coder").await.as_deref(), Some("coding"));
    assert_eq!(area("reviewer").await.as_deref(), Some("review"));
    assert_eq!(area("researcher").await.as_deref(), Some("research"));
    assert_eq!(area("other").await, None);
}
