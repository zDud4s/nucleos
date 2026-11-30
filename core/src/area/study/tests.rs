use super::*;
use chrono::Duration;

async fn area(pool: &SqlitePool, slug: &str) {
    crate::area::ensure_area(pool, slug, slug).await.unwrap();
}

async fn row_state(pool: &SqlitePool, area: &str) -> (String, Option<String>) {
    sqlx::query_as("SELECT state, error FROM area_study_queue WHERE area = ? ORDER BY id DESC")
        .bind(area)
        .fetch_one(pool)
        .await
        .unwrap()
}

async fn flag(pool: &SqlitePool, slug: &str) -> (i64, Option<String>, Option<String>) {
    sqlx::query_as("SELECT study_in_flight, study_started_at, last_study_at FROM areas WHERE slug = ?")
        .bind(slug)
        .fetch_one(pool)
        .await
        .unwrap()
}

#[tokio::test]
async fn enqueue_study_queues_once_per_area_and_refuses_an_unknown_area() {
    let pool = crate::testdb::fresh_pool().await;
    area(&pool, "security").await;
    assert!(enqueue_study(&pool, "security", "new_area").await.unwrap());
    assert!(!enqueue_study(&pool, "security", "stale").await.unwrap());
    assert!(!enqueue_study(&pool, "nope", "new_area").await.unwrap());
    assert!(enqueue_study(&pool, "coding", "new_area").await.unwrap());
    assert!(!enqueue_study(&pool, "review", "bogus").await.unwrap());
}

#[tokio::test]
async fn enqueue_study_is_possible_again_once_the_open_row_is_done_or_failed() {
    let pool = crate::testdb::fresh_pool().await;
    area(&pool, "security").await;
    let now = Utc::now();
    assert!(enqueue_study(&pool, "security", "new_area").await.unwrap());
    let claimed = claim_next(&pool, now).await.unwrap().unwrap();
    finish(&pool, &claimed, Finish::Done, now).await.unwrap();
    assert!(enqueue_study(&pool, "security", "stale").await.unwrap());
    let claimed = claim_next(&pool, now).await.unwrap().unwrap();
    finish(&pool, &claimed, Finish::Failed("boom".to_owned()), now)
        .await
        .unwrap();
    assert!(enqueue_study(&pool, "security", "few_permanent").await.unwrap());
}

#[tokio::test]
async fn claim_next_takes_the_oldest_queued_row_and_sets_the_in_flight_flag() {
    let pool = crate::testdb::fresh_pool().await;
    area(&pool, "security").await;
    area(&pool, "legal").await;
    enqueue_study(&pool, "security", "new_area").await.unwrap();
    enqueue_study(&pool, "legal", "new_area").await.unwrap();
    let now = Utc::now();
    let claimed = claim_next(&pool, now).await.unwrap().unwrap();
    assert_eq!(claimed.area, "security");
    assert_eq!(claimed.display_name, "security");
    assert_eq!(row_state(&pool, "security").await.0, "running");
    assert_eq!(flag(&pool, "security").await.0, 1);
    assert!(flag(&pool, "security").await.1.is_some());
    assert_eq!(row_state(&pool, "legal").await.0, "queued");
}

#[tokio::test]
async fn claim_next_skips_an_area_whose_study_is_in_flight() {
    let pool = crate::testdb::fresh_pool().await;
    area(&pool, "security").await;
    area(&pool, "legal").await;
    enqueue_study(&pool, "security", "new_area").await.unwrap();
    enqueue_study(&pool, "legal", "new_area").await.unwrap();
    sqlx::query("UPDATE areas SET study_in_flight = 1 WHERE slug = 'security'")
        .execute(&pool)
        .await
        .unwrap();
    let claimed = claim_next(&pool, Utc::now()).await.unwrap().unwrap();
    assert_eq!(claimed.area, "legal");
    assert!(claim_next(&pool, Utc::now()).await.unwrap().is_none());
}

#[tokio::test]
async fn finish_done_sets_last_study_at_and_clears_the_flag() {
    let pool = crate::testdb::fresh_pool().await;
    area(&pool, "security").await;
    enqueue_study(&pool, "security", "new_area").await.unwrap();
    let now = Utc::now();
    let claimed = claim_next(&pool, now).await.unwrap().unwrap();
    finish(&pool, &claimed, Finish::Done, now).await.unwrap();
    assert_eq!(row_state(&pool, "security").await.0, "done");
    let (in_flight, started, last) = flag(&pool, "security").await;
    assert_eq!(in_flight, 0);
    assert!(started.is_none());
    assert!(last.is_some());
}

#[tokio::test]
async fn finish_failed_clears_the_flag_and_keeps_last_study_at_null() {
    let pool = crate::testdb::fresh_pool().await;
    area(&pool, "security").await;
    enqueue_study(&pool, "security", "new_area").await.unwrap();
    let now = Utc::now();
    let claimed = claim_next(&pool, now).await.unwrap().unwrap();
    let long = "x".repeat(900);
    finish(&pool, &claimed, Finish::Failed(long), now)
        .await
        .unwrap();
    let (state, error) = row_state(&pool, "security").await;
    assert_eq!(state, "failed");
    assert_eq!(error.unwrap().chars().count(), 500);
    let (in_flight, started, last) = flag(&pool, "security").await;
    assert_eq!(in_flight, 0);
    assert!(started.is_none());
    assert!(last.is_none());
}

#[tokio::test]
async fn finish_requeue_puts_the_row_back_to_queued() {
    let pool = crate::testdb::fresh_pool().await;
    area(&pool, "security").await;
    enqueue_study(&pool, "security", "new_area").await.unwrap();
    let now = Utc::now();
    let claimed = claim_next(&pool, now).await.unwrap().unwrap();
    finish(&pool, &claimed, Finish::Requeue, now).await.unwrap();
    assert_eq!(row_state(&pool, "security").await.0, "queued");
    let started: Option<String> =
        sqlx::query_scalar("SELECT started_at FROM area_study_queue WHERE area = 'security'")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert!(started.is_none());
    assert_eq!(flag(&pool, "security").await.0, 0);
    assert!(claim_next(&pool, now).await.unwrap().is_some());
}

#[tokio::test]
async fn reset_stale_recovers_a_row_left_running_by_a_dead_daemon() {
    let pool = crate::testdb::fresh_pool().await;
    area(&pool, "security").await;
    let now = Utc::now();
    let started = (now - Duration::hours(2)).to_rfc3339();
    sqlx::query(
        "INSERT INTO area_study_queue (area, reason, state, enqueued_at, started_at)
         VALUES ('security', 'new_area', 'running', ?, ?)",
    )
    .bind(&started)
    .bind(&started)
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query("UPDATE areas SET study_in_flight = 1, study_started_at = ? WHERE slug = 'security'")
        .bind(&started)
        .execute(&pool)
        .await
        .unwrap();
    assert_eq!(reset_stale(&pool, now).await.unwrap(), 1);
    let (state, error) = row_state(&pool, "security").await;
    assert_eq!(state, "failed");
    assert!(error.unwrap().contains("stale"));
    assert_eq!(flag(&pool, "security").await.0, 0);
    assert!(enqueue_study(&pool, "security", "stale").await.unwrap());
}

#[tokio::test]
async fn reset_stale_leaves_a_fresh_running_row_alone() {
    let pool = crate::testdb::fresh_pool().await;
    area(&pool, "security").await;
    enqueue_study(&pool, "security", "new_area").await.unwrap();
    let now = Utc::now();
    claim_next(&pool, now - Duration::minutes(5))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(reset_stale(&pool, now).await.unwrap(), 0);
    assert_eq!(row_state(&pool, "security").await.0, "running");
    assert_eq!(flag(&pool, "security").await.0, 1);
}

#[tokio::test]
async fn recover_on_start_fails_every_running_row_and_clears_every_flag() {
    let pool = crate::testdb::fresh_pool().await;
    area(&pool, "security").await;
    area(&pool, "legal").await;
    area(&pool, "ops").await;
    for slug in ["security", "legal", "ops"] {
        enqueue_study(&pool, slug, "new_area").await.unwrap();
    }
    let now = Utc::now();
    claim_next(&pool, now).await.unwrap().unwrap();
    claim_next(&pool, now).await.unwrap().unwrap();
    assert_eq!(recover_on_start(&pool).await.unwrap(), 2);
    assert_eq!(row_state(&pool, "security").await.0, "failed");
    assert_eq!(row_state(&pool, "legal").await.0, "failed");
    assert_eq!(row_state(&pool, "ops").await.0, "queued");
    let still: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM areas WHERE study_in_flight = 1")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(still, 0);
}

#[tokio::test]
async fn a_late_finish_after_reset_stale_leaves_a_newer_claim_alone() {
    let pool = crate::testdb::fresh_pool().await;
    area(&pool, "security").await;
    enqueue_study(&pool, "security", "new_area").await.unwrap();
    let now = Utc::now();
    let first = claim_next(&pool, now - Duration::hours(2)).await.unwrap().unwrap();
    assert_eq!(reset_stale(&pool, now).await.unwrap(), 1);
    enqueue_study(&pool, "security", "stale").await.unwrap();
    let second = claim_next(&pool, now).await.unwrap().unwrap();
    assert_ne!(first.id, second.id);
    finish(&pool, &first, Finish::Done, now).await.unwrap();
    assert_eq!(row_state(&pool, "security").await.0, "running");
    let (in_flight, _, last) = flag(&pool, "security").await;
    assert_eq!(in_flight, 1);
    assert!(last.is_none());
    finish(&pool, &second, Finish::Done, now).await.unwrap();
    assert_eq!(row_state(&pool, "security").await.0, "done");
    assert_eq!(flag(&pool, "security").await.0, 0);
}
