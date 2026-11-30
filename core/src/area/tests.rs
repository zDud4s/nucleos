use super::*;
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

async fn insert_agent(pool: &SqlitePool, id: &str, source: &str) {
    sqlx::query(
        "INSERT INTO agents
           (id, name, speciality, prompt, engine, capabilities, source, package_ref, created_at, updated_at)
         VALUES (?, ?, 's', 'p', NULL, '[]', ?, ?, 't', 't')",
    )
    .bind(id)
    .bind(id)
    .bind(source)
    .bind((source == "package").then(|| format!("pkg/{id}")))
    .execute(pool)
    .await
    .unwrap();
}

async fn insert_row(pool: &SqlitePool, scope_id: &str, status: &str, trial: i64) {
    sqlx::query(
        "INSERT INTO knowledge
           (layer, scope_kind, scope_id, source, kind, title, body, status, trial, created_at)
         VALUES ('procedural', 'area', ?, 'owner', 'memory', 't', 'b', ?, ?, '2026-11-30T00:00:00+00:00')",
    )
    .bind(scope_id)
    .bind(status)
    .bind(trial)
    .execute(pool)
    .await
    .unwrap();
}

/// A deterministic embedder: "coding"/"programming" texts point one way, "legal" another, the rest
/// a third, so only the intended pairs are similar.
struct Stub;

#[async_trait::async_trait]
impl crate::embed::Embedder for Stub {
    fn model(&self) -> &str {
        "stub"
    }
    async fn embed(&self, text: &str) -> std::io::Result<Vec<f32>> {
        Ok(if text.contains("coding") || text.contains("programming") {
            vec![1.0, 0.0, 0.0]
        } else if text.contains("legal") {
            vec![0.0, 0.0, 1.0]
        } else {
            vec![0.0, 1.0, 0.0]
        })
    }
}

#[tokio::test]
async fn area_of_is_none_for_null_unknown_agent_and_deleted_area() {
    let pool = pool().await;
    assert_eq!(area_of(&pool, "nobody").await.unwrap(), None);
    insert_agent(&pool, "a", "user").await;
    assert_eq!(area_of(&pool, "a").await.unwrap(), None);
    sqlx::query("UPDATE agents SET area = 'ghost' WHERE id = 'a'")
        .execute(&pool)
        .await
        .unwrap();
    assert_eq!(area_of(&pool, "a").await.unwrap(), None);
    sqlx::query("UPDATE agents SET area = 'coding' WHERE id = 'a'")
        .execute(&pool)
        .await
        .unwrap();
    assert_eq!(area_of(&pool, "a").await.unwrap().as_deref(), Some("coding"));
}

#[tokio::test]
async fn ensure_area_creates_once() {
    let pool = pool().await;
    assert!(ensure_area(&pool, "legal", "Legal").await.unwrap());
    assert!(!ensure_area(&pool, "legal", "Legal").await.unwrap());
    assert_eq!(list_areas(&pool).await.unwrap().len(), 4);
    assert_eq!(get_area(&pool, "legal").await.unwrap().unwrap().display_name, "Legal");
    assert_eq!(get_area(&pool, "nope").await.unwrap(), None);
}

#[test]
fn slugs_are_normalised() {
    assert_eq!(normalise_slug(" Legal Review ").as_deref(), Some("legal-review"));
    assert_eq!(normalise_slug("data_science").as_deref(), Some("data-science"));
    assert_eq!(normalise_slug("x"), None);
    assert_eq!(normalise_slug(&"a".repeat(41)), None);
}

#[tokio::test]
async fn programming_resolves_to_coding_and_a_distinct_slug_stays_new() {
    let pool = pool().await;
    let e = Stub;
    assert_eq!(
        nearest_existing_area_with(&pool, Some(&e), "programming").await.unwrap().as_deref(),
        Some("coding")
    );
    assert_eq!(nearest_existing_area_with(&pool, Some(&e), "legal").await.unwrap(), None);
    assert_eq!(nearest_existing_area_with(&pool, None, "programming").await.unwrap(), None);
}

#[tokio::test]
async fn set_agent_area_checks_both_ends() {
    let pool = pool().await;
    assert!(matches!(
        set_agent_area(&pool, "nobody", Some("coding")).await,
        Err(SetAreaError::NoSuchAgent)
    ));
    insert_agent(&pool, "a", "user").await;
    assert!(matches!(
        set_agent_area(&pool, "a", Some("ghost")).await,
        Err(SetAreaError::NoSuchArea)
    ));
    set_agent_area(&pool, "a", Some("coding")).await.unwrap();
    assert_eq!(area_of(&pool, "a").await.unwrap().as_deref(), Some("coding"));
    assert_eq!(agents_in_area(&pool, "coding").await.unwrap(), ["a"]);
    assert_eq!(areas_of_all(&pool).await.unwrap().get("a").map(String::as_str), Some("coding"));
    set_agent_area(&pool, "a", None).await.unwrap();
    assert_eq!(area_of(&pool, "a").await.unwrap(), None);
}

#[tokio::test]
async fn counts_split_permanent_from_trial() {
    let pool = pool().await;
    insert_row(&pool, "coding", "active", 0).await;
    insert_row(&pool, "coding", "active", 0).await;
    insert_row(&pool, "coding", "active", 1).await;
    insert_row(&pool, "coding", "reverted", 0).await;
    insert_row(&pool, "review", "active", 0).await;
    assert_eq!(permanent_count(&pool, "coding").await.unwrap(), 2);
    assert_eq!(trial_rows(&pool, "coding").await.unwrap(), 1);
}

#[tokio::test]
async fn a_package_install_sets_the_area_only_when_unset() {
    let pool = pool().await;
    insert_agent(&pool, "a", "package").await;
    set_package_area(&pool, "a", "coder").await.unwrap();
    assert_eq!(area_of(&pool, "a").await.unwrap().as_deref(), Some("coding"));
    set_agent_area(&pool, "a", Some("review")).await.unwrap();
    set_package_area(&pool, "a", "coder").await.unwrap();
    assert_eq!(area_of(&pool, "a").await.unwrap().as_deref(), Some("review"));
    insert_agent(&pool, "b", "package").await;
    set_package_area(&pool, "b", "mystery").await.unwrap();
    assert_eq!(area_of(&pool, "b").await.unwrap(), None);
}

use super::classify::{classify_speciality, classify_user_agents};

#[test]
fn speciality_keywords_pick_an_area() {
    assert_eq!(classify_speciality("programador Rust"), Some("coding"));
    assert_eq!(
        classify_speciality("reads contracts and flags what binds us"),
        None
    );
    // First match wins: coding is ahead of review in the table.
    assert_eq!(classify_speciality("code reviewer"), Some("coding"));
    assert_eq!(
        classify_speciality("independent audit of claims"),
        Some("review")
    );
}

#[test]
fn keywords_match_only_at_word_starts() {
    assert_eq!(classify_speciality("Trust and safety"), None);
    assert_eq!(classify_speciality("Decoder ring collector"), None);
    assert_eq!(classify_speciality("Senior developer"), Some("coding"));
    assert_eq!(classify_speciality("Code reviewer"), Some("coding"));
    assert_eq!(classify_speciality("QA lead"), Some("review"));
    assert_eq!(classify_speciality("Qatar liaison"), None);
}

#[tokio::test]
async fn classification_runs_once_and_never_touches_set_areas() {
    let pool = pool().await;
    for (id, speciality, area) in [
        ("rustacean", "rust developer", None),
        ("lawyer", "reads contracts", None),
        ("owner-set", "rust developer", Some("review")),
    ] {
        insert_agent(&pool, id, "user").await;
        sqlx::query("UPDATE agents SET speciality = ?, area = ? WHERE id = ?")
            .bind(speciality)
            .bind(area)
            .bind(id)
            .execute(&pool)
            .await
            .unwrap();
    }
    insert_agent(&pool, "pkg", "package").await;
    sqlx::query("UPDATE agents SET speciality = 'rust developer' WHERE id = 'pkg'")
        .execute(&pool)
        .await
        .unwrap();

    assert_eq!(classify_user_agents(&pool).await.unwrap(), 1);
    assert_eq!(classify_user_agents(&pool).await.unwrap(), 0);

    assert_eq!(
        area_of(&pool, "rustacean").await.unwrap().as_deref(),
        Some("coding")
    );
    assert_eq!(area_of(&pool, "lawyer").await.unwrap(), None);
    assert_eq!(
        area_of(&pool, "owner-set").await.unwrap().as_deref(),
        Some("review")
    );
    assert_eq!(area_of(&pool, "pkg").await.unwrap(), None);
}
