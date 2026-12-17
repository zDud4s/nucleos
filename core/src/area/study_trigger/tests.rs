use chrono::{Duration, Utc};
use sqlx::SqlitePool;

use super::*;

/// A pool where only `coding` can be due: the other seeded areas were studied just now.
async fn pool_with_coding_only() -> SqlitePool {
    let pool = crate::testdb::fresh_pool().await;
    sqlx::query("UPDATE areas SET last_study_at = ? WHERE slug != 'coding'")
        .bind(Utc::now().to_rfc3339())
        .execute(&pool)
        .await
        .unwrap();
    seed_subject(&pool, "coding").await;
    pool
}

/// A user agent assigned to `area`: the area can be examined.
async fn seed_subject(pool: &SqlitePool, area: &str) {
    sqlx::query(
        "INSERT INTO agents
           (id, name, speciality, prompt, engine, capabilities, source, package_ref, area, created_at, updated_at)
         VALUES (?, ?, 's', 'p', NULL, '[]', 'user', NULL, ?, 't', 't')",
    )
    .bind(format!("subject-{area}"))
    .bind(format!("subject-{area}"))
    .bind(area)
    .execute(pool)
    .await
    .unwrap();
}

async fn insert_area_rows(pool: &SqlitePool, area: &str, count: usize, trial: bool) {
    for i in 0..count {
        let title = format!(
            "{area} {} principle {i}",
            if trial { "trial" } else { "permanent" }
        );
        sqlx::query(
            "INSERT INTO knowledge
               (layer, scope_kind, scope_id, source, kind, title, body, fingerprint, status,
                trial, created_at, activated_at, folder_id)
             VALUES ('procedural', 'area', ?, 'study', 'memory', ?, 'body', ?, 'active', ?, ?, ?,
                     (SELECT id FROM brain_folders WHERE kind = 'inbox'))",
        )
        .bind(area)
        .bind(&title)
        .bind(crate::knowledge::title_fingerprint(&title))
        .bind(i64::from(trial))
        .bind(Utc::now().to_rfc3339())
        .bind(Utc::now().to_rfc3339())
        .execute(pool)
        .await
        .unwrap();
    }
}

async fn set_last_study(pool: &SqlitePool, at: Option<chrono::DateTime<Utc>>) {
    sqlx::query("UPDATE areas SET last_study_at = ? WHERE slug = 'coding'")
        .bind(at.map(|t| t.to_rfc3339()))
        .execute(pool)
        .await
        .unwrap();
}

async fn queue_rows(pool: &SqlitePool) -> i64 {
    sqlx::query_scalar("SELECT COUNT(*) FROM area_study_queue WHERE area = 'coding'")
        .fetch_one(pool)
        .await
        .unwrap()
}

async fn failed_row(pool: &SqlitePool, finished: chrono::DateTime<Utc>) {
    sqlx::query(
        "INSERT INTO area_study_queue (area, reason, state, error, enqueued_at, finished_at)
         VALUES ('coding', 'few_permanent', 'failed', 'boom', ?, ?)",
    )
    .bind((finished - Duration::minutes(5)).to_rfc3339())
    .bind(finished.to_rfc3339())
    .execute(pool)
    .await
    .unwrap();
}

#[tokio::test]
async fn an_area_with_six_permanent_principles_queues_a_study() {
    let pool = pool_with_coding_only().await;
    insert_area_rows(&pool, "coding", 6, false).await;
    set_last_study(&pool, Some(Utc::now() - Duration::days(30))).await;
    assert_eq!(tick(&pool, Utc::now()).await.unwrap(), 1);
    let (reason,): (String,) =
        sqlx::query_as("SELECT reason FROM area_study_queue WHERE area = 'coding'")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(reason, "few_permanent");
}

#[tokio::test]
async fn a_study_already_running_or_queued_prevents_a_second() {
    let pool = pool_with_coding_only().await;
    insert_area_rows(&pool, "coding", 6, false).await;
    assert_eq!(tick(&pool, Utc::now()).await.unwrap(), 1);
    assert_eq!(tick(&pool, Utc::now()).await.unwrap(), 0);
    assert_eq!(queue_rows(&pool).await, 1);

    sqlx::query("DELETE FROM area_study_queue")
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("UPDATE areas SET study_in_flight = 1 WHERE slug = 'coding'")
        .execute(&pool)
        .await
        .unwrap();
    assert_eq!(tick(&pool, Utc::now()).await.unwrap(), 0);
    assert_eq!(queue_rows(&pool).await, 0);
}

#[tokio::test]
async fn ten_permanent_and_studied_recently_is_not_due_but_ninety_days_old_is() {
    let pool = pool_with_coding_only().await;
    insert_area_rows(&pool, "coding", 10, false).await;
    let now = Utc::now();
    set_last_study(&pool, Some(now - Duration::days(89))).await;
    assert!(due_for_study(&pool, now).await.unwrap().is_empty());
    set_last_study(&pool, Some(now - Duration::days(91))).await;
    assert_eq!(
        due_for_study(&pool, now).await.unwrap(),
        vec![("coding".to_owned(), "stale")]
    );
    set_last_study(&pool, None).await;
    assert_eq!(
        due_for_study(&pool, now).await.unwrap(),
        vec![("coding".to_owned(), "stale")]
    );
}

#[tokio::test]
async fn trial_rows_do_not_count_as_permanent() {
    let pool = pool_with_coding_only().await;
    insert_area_rows(&pool, "coding", 9, false).await;
    insert_area_rows(&pool, "coding", 5, true).await;
    set_last_study(&pool, Some(Utc::now() - Duration::days(30))).await;
    assert_eq!(
        due_for_study(&pool, Utc::now()).await.unwrap(),
        vec![("coding".to_owned(), "few_permanent")]
    );
}

#[tokio::test]
async fn a_finished_study_is_not_repeated_within_the_gap_and_a_failed_one_waits_out_its_cooldown() {
    let pool = pool_with_coding_only().await;
    insert_area_rows(&pool, "coding", 3, false).await;
    let now = Utc::now();

    // Studied a day ago, still under 10 permanent: the gap holds it back.
    set_last_study(&pool, Some(now - Duration::days(1))).await;
    assert!(due_for_study(&pool, now).await.unwrap().is_empty());
    assert_eq!(tick(&pool, now).await.unwrap(), 0);

    // A failed study finished an hour ago: no re-enqueue.
    set_last_study(&pool, Some(now - Duration::days(30))).await;
    failed_row(&pool, now - Duration::hours(1)).await;
    assert!(due_for_study(&pool, now).await.unwrap().is_empty());
    assert_eq!(tick(&pool, now).await.unwrap(), 0);
    assert_eq!(queue_rows(&pool).await, 1);

    // The same failure 25 h old no longer blocks.
    sqlx::query("DELETE FROM area_study_queue")
        .execute(&pool)
        .await
        .unwrap();
    failed_row(&pool, now - Duration::hours(25)).await;
    assert_eq!(due_for_study(&pool, now).await.unwrap().len(), 1);
    assert_eq!(tick(&pool, now).await.unwrap(), 1);
}

#[tokio::test]
async fn an_area_at_the_trial_backlog_cap_is_not_studied() {
    let pool = pool_with_coding_only().await;
    insert_area_rows(&pool, "coding", 3, false).await;
    set_last_study(&pool, Some(Utc::now() - Duration::days(30))).await;
    insert_area_rows(
        &pool,
        "coding",
        (STUDY_TRIAL_BACKLOG_CAP - 1) as usize,
        true,
    )
    .await;
    assert_eq!(due_for_study(&pool, Utc::now()).await.unwrap().len(), 1);
    insert_area_rows(&pool, "coding", 1, true).await;
    assert!(due_for_study(&pool, Utc::now()).await.unwrap().is_empty());
    assert_eq!(tick(&pool, Utc::now()).await.unwrap(), 0);
    assert_eq!(queue_rows(&pool).await, 0);
}

#[tokio::test]
async fn an_area_without_an_exam_subject_is_not_studied() {
    let pool = pool_with_coding_only().await;
    insert_area_rows(&pool, "coding", 3, false).await;
    set_last_study(&pool, Some(Utc::now() - Duration::days(30))).await;
    sqlx::query("DELETE FROM agents WHERE area = 'coding'")
        .execute(&pool)
        .await
        .unwrap();
    assert!(due_for_study(&pool, Utc::now()).await.unwrap().is_empty());
    assert_eq!(tick(&pool, Utc::now()).await.unwrap(), 0);
    assert_eq!(queue_rows(&pool).await, 0);
}
