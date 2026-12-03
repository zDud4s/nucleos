//! Expiry of area rows by area runs, idleness and age, and the exemptions.

use super::kit::seed_probe_set;
use super::*;

#[tokio::test]
async fn an_exhausted_in_flight_row_waits_180_days_not_60() {
    let pool = crate::testdb::fresh_pool().await;
    let k = trial_row_at(&pool, "coding", "x", "2026-08-01T00:00:00+00:00").await;
    let now = Utc.with_ymd_and_hms(2026, 11, 30, 0, 0, 0).unwrap(); // ~121 days
    assert_eq!(expire_live(&pool, now).await.unwrap(), 0);
    assert_eq!(row_status(&pool, k).await, "active");
    let later = Utc.with_ymd_and_hms(2027, 2, 15, 0, 0, 0).unwrap();
    assert_eq!(expire_live(&pool, later).await.unwrap(), 1);
}

/// `n` real runs of `agent` in `project`, created after every fixture trial start.
async fn seed_area_runs(pool: &sqlx::SqlitePool, agent: &str, n: usize, project: &str) {
    for _ in 0..n {
        let run_id = sqlx::query(
            "INSERT INTO runs (project_id, prompt, status, created_at)
             VALUES (?, 'p', 'completed', '2026-11-10T00:00:00+00:00')",
        )
        .bind(project)
        .execute(pool)
        .await
        .unwrap()
        .last_insert_rowid();
        sqlx::query("INSERT INTO run_loadout (run_id, agent_id, tools, resolved_at) VALUES (?, ?, '[]', 't')")
            .bind(run_id)
            .bind(agent)
            .execute(pool)
            .await
            .unwrap();
    }
}

/// `n` runs with no `team_items` / `run_loadout` link: what exam runs look like.
async fn seed_plain_runs(pool: &sqlx::SqlitePool, n: usize) {
    for _ in 0..n {
        sqlx::query("INSERT INTO runs (prompt, status, created_at) VALUES ('p', 'completed', '2026-11-10T00:00:00+00:00')")
            .execute(pool)
            .await
            .unwrap();
    }
}

async fn set_shown_count(pool: &sqlx::SqlitePool, id: i64, shown: i64) {
    sqlx::query("UPDATE knowledge SET shown_count = ? WHERE id = ?")
        .bind(shown)
        .bind(id)
        .execute(pool)
        .await
        .unwrap();
}

/// A confirmed (`trial = 0`) area row with `outcomes` outcomes, `green` of them green.
async fn permanent_area_row(
    pool: &sqlx::SqlitePool,
    area: &str,
    title: &str,
    outcomes: i64,
    green: i64,
) -> i64 {
    let id = trial_row(pool, area, title).await;
    sqlx::query("UPDATE knowledge SET trial = 0, outcome_count = ?, green_count = ? WHERE id = ?")
        .bind(outcomes)
        .bind(green)
        .bind(id)
        .execute(pool)
        .await
        .unwrap();
    id
}

#[tokio::test]
async fn an_in_flight_row_never_shown_in_100_area_runs_expires_counting_all_projects_and_teams() {
    let pool = crate::testdb::fresh_pool().await;
    seed_agent(&pool, "c1", Some("coding"), "package").await;
    let k = trial_row_at(&pool, "coding", "x", "2026-11-01T00:00:00+00:00").await;
    seed_probe_set(&pool, "coding", k, 1, "coding").await;
    seed_area_runs(&pool, "c1", 60, "projA").await;
    seed_area_runs(&pool, "c1", 40, "projB").await;
    let now = Utc.with_ymd_and_hms(2026, 11, 20, 0, 0, 0).unwrap();
    assert_eq!(expire_live(&pool, now).await.unwrap(), 1);
    assert_eq!(row_status(&pool, k).await, "expired");
}

#[tokio::test]
async fn ninety_nine_area_runs_do_not_expire_it_and_a_shown_row_is_exempt_from_idleness() {
    let pool = crate::testdb::fresh_pool().await;
    seed_agent(&pool, "c1", Some("coding"), "package").await;
    let idle = trial_row_at(&pool, "coding", "x", "2026-11-01T00:00:00+00:00").await;
    seed_probe_set(&pool, "coding", idle, 1, "coding").await;
    seed_area_runs(&pool, "c1", 99, "projA").await;
    let now = Utc.with_ymd_and_hms(2026, 11, 20, 0, 0, 0).unwrap();
    assert_eq!(expire_live(&pool, now).await.unwrap(), 0);
    assert_eq!(row_status(&pool, idle).await, "active");
    let shown = trial_row_at(&pool, "coding", "y", "2026-11-01T00:00:00+00:00").await;
    set_shown_count(&pool, shown, 1).await;
    seed_probe_set(&pool, "coding", shown, 1, "coding").await;
    seed_area_runs(&pool, "c1", 5, "projB").await; // 104 runs total
    expire_live(&pool, now).await.unwrap();
    assert_eq!(row_status(&pool, shown).await, "active");
    assert_eq!(row_status(&pool, idle).await, "expired"); // 104 >= 100 and never shown
}

#[tokio::test]
async fn exam_runs_do_not_count_as_area_runs() {
    let pool = crate::testdb::fresh_pool().await;
    seed_agent(&pool, "c1", Some("coding"), "package").await;
    let k = trial_row_at(&pool, "coding", "x", "2026-11-01T00:00:00+00:00").await;
    seed_plain_runs(&pool, 150).await;
    assert_eq!(
        area_runs_since(&pool, "coding", "2026-11-01T00:00:00+00:00")
            .await
            .unwrap(),
        0
    );
    assert_eq!(
        expire_live(&pool, Utc.with_ymd_and_hms(2026, 11, 20, 0, 0, 0).unwrap())
            .await
            .unwrap(),
        0
    );
    assert_eq!(row_status(&pool, k).await, "active");
}

#[tokio::test]
async fn age_expires_in_flight_rows_at_60_days_and_waiting_rows_only_at_180() {
    let pool = crate::testdb::fresh_pool().await;
    let old = "2026-08-01T00:00:00+00:00"; // ~121 days before `now`
    let rows = [
        trial_row_at(&pool, "coding", "a", old).await,
        trial_row_at(&pool, "coding", "b", old).await,
        trial_row_at(&pool, "coding", "c", old).await,
        trial_row_at(&pool, "coding", "d", old).await,
    ];
    for k in &rows[..3] {
        seed_probe_set(&pool, "coding", *k, 1, "coding").await;
    }
    let now = Utc.with_ymd_and_hms(2026, 11, 30, 0, 0, 0).unwrap();
    assert_eq!(expire_live(&pool, now).await.unwrap(), 3);
    assert_eq!(row_status(&pool, rows[3]).await, "active"); // a waiting row survives 121 days
    let later = Utc.with_ymd_and_hms(2027, 2, 15, 0, 0, 0).unwrap(); // > 180 days
    assert_eq!(expire_live(&pool, later).await.unwrap(), 1);
}

#[tokio::test]
async fn an_area_row_is_never_judged_by_the_green_rate_thresholds() {
    // 12 outcomes, 0 green, while a permanent area row sits at 100%: the project rule would withdraw it.
    let pool = crate::testdb::fresh_pool().await;
    let k = trial_row_at(&pool, "coding", "x", "2026-11-20T00:00:00+00:00").await;
    set_counts(&pool, k, 3, 12, 0).await;
    permanent_area_row(&pool, "coding", "y", 20, 20).await;
    assert_eq!(
        expire_live(&pool, Utc.with_ymd_and_hms(2026, 11, 21, 0, 0, 0).unwrap())
            .await
            .unwrap(),
        0
    );
    assert_eq!(row_status(&pool, k).await, "active");
}
