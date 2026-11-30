use chrono::{Duration, Utc};
use sqlx::SqlitePool;

use super::*;
use crate::embed::fake::FakeEmbedder;
use crate::knowledge::title_fingerprint;

const GOOD_BODY: &str = "Validate every external input at the boundary and reject malformed values instead of repairing them; a test feeding malformed input must fail loudly.";

fn cand(title: &str, body: &str) -> Candidate {
    Candidate {
        title: title.to_owned(),
        body: body.to_owned(),
        source_cite: None,
    }
}

/// An active permanent row of `area`, embedded with `vector` under model "fake" when given.
async fn seed_active(
    pool: &SqlitePool,
    area: &str,
    title: &str,
    body: &str,
    vector: Option<&[f32]>,
) -> i64 {
    let id = sqlx::query(
        "INSERT INTO knowledge
           (layer, scope_kind, scope_id, source, kind, title, body, fingerprint, status,
            created_at, activated_at)
         VALUES ('procedural', 'area', ?, 'study', 'memory', ?, ?, ?, 'active', ?, ?)",
    )
    .bind(area)
    .bind(title)
    .bind(body)
    .bind(title_fingerprint(title))
    .bind(Utc::now().to_rfc3339())
    .bind(Utc::now().to_rfc3339())
    .execute(pool)
    .await
    .unwrap()
    .last_insert_rowid();
    if let Some(vector) = vector {
        let mut conn = pool.acquire().await.unwrap();
        embed::store_in(&mut conn, id, "fake", vector).await.unwrap();
    }
    id
}

async fn seed_dead(
    pool: &SqlitePool,
    area: &str,
    title: &str,
    status: &str,
    ended_at: chrono::DateTime<Utc>,
) -> i64 {
    sqlx::query(
        "INSERT INTO knowledge
           (layer, scope_kind, scope_id, source, kind, title, body, fingerprint, status,
            created_at, ended_at)
         VALUES ('procedural', 'area', ?, 'study', 'memory', ?, 'old body', ?, ?,
                 '2026-01-01T00:00:00+00:00', ?)",
    )
    .bind(area)
    .bind(title)
    .bind(title_fingerprint(title))
    .bind(status)
    .bind(ended_at.to_rfc3339())
    .execute(pool)
    .await
    .unwrap()
    .last_insert_rowid()
}

#[tokio::test]
async fn a_banal_principle_is_rejected_as_not_actionable() {
    let pool = crate::testdb::fresh_pool().await;
    let v = precheck_with(&pool, None, "coding", &cand("Clean code", "Write clean code."))
        .await
        .unwrap();
    assert!(matches!(v, Verdict::Reject(RejectReason::NotActionable)), "{v:?}");
}

#[tokio::test]
async fn a_concrete_actionable_principle_is_admitted() {
    let pool = crate::testdb::fresh_pool().await;
    let v = precheck_with(&pool, None, "coding", &cand("Validate at the boundary", GOOD_BODY))
        .await
        .unwrap();
    assert!(matches!(v, Verdict::Admit), "{v:?}");
}

#[tokio::test]
async fn a_project_fact_is_rejected_as_not_general() {
    let pool = crate::testdb::fresh_pool().await;
    sqlx::query("INSERT INTO autopilot_state (project_id, mode) VALUES ('acme-billing', 'off')")
        .execute(&pool)
        .await
        .unwrap();
    for body in [
        "Keep the helpers in core/src/foo.rs and never move them out of there.",
        "Pin the parser to v1.2.3 and never upgrade it without a test run.",
        "Always read the thread of #1234 before you touch the retry logic again.",
        "Always run the acme-billing nightly job before you merge any change.",
    ] {
        let v = precheck_with(&pool, None, "coding", &cand("A fact", body))
            .await
            .unwrap();
        assert!(matches!(v, Verdict::Reject(RejectReason::NotGeneral)), "{body}: {v:?}");
    }
}

#[test]
fn looks_project_specific_is_public_and_flags_paths_ids_versions_and_project_names() {
    let names = vec!["acme-billing".to_owned()];
    assert!(looks_project_specific("see core/src/foo.rs", &names));
    assert!(looks_project_specific("fixed in v1.2.3", &names));
    assert!(looks_project_specific("the Acme-Billing service", &names));
    assert!(!looks_project_specific(
        "Validate every external input at the boundary",
        &names
    ));
}

#[tokio::test]
async fn a_281_char_body_is_too_long_and_a_280_char_body_is_not() {
    let pool = crate::testdb::fresh_pool().await;
    let long: String = "Validate input at the boundary. "
        .repeat(12)
        .chars()
        .take(281)
        .collect();
    let v = precheck_with(&pool, None, "coding", &cand("Validate", &long))
        .await
        .unwrap();
    assert!(matches!(v, Verdict::Reject(RejectReason::TooLong)), "{v:?}");

    let exact: String = long.chars().take(280).collect();
    let v = precheck_with(&pool, None, "coding", &cand("Validate", &exact))
        .await
        .unwrap();
    assert!(matches!(v, Verdict::Admit), "{v:?}");
}

#[tokio::test]
async fn a_duplicate_by_embedding_is_rejected_with_the_existing_id() {
    let pool = crate::testdb::fresh_pool().await;
    let id = seed_active(&pool, "coding", "Check inputs early", GOOD_BODY, Some(&[1.0, 0.0])).await;
    let c = cand("Reject malformed values", GOOD_BODY);

    let same = FakeEmbedder::new("fake", vec![], Some(vec![1.0, 0.0]));
    let v = precheck_with(&pool, Some(&same), "coding", &c).await.unwrap();
    assert_eq!(v, Verdict::Reject(RejectReason::Duplicate(id)));

    let orthogonal = FakeEmbedder::new("fake", vec![], Some(vec![0.0, 1.0]));
    let v = precheck_with(&pool, Some(&orthogonal), "coding", &c).await.unwrap();
    assert_eq!(v, Verdict::Admit);
}

#[tokio::test]
async fn a_duplicate_by_fingerprint_is_rejected_without_an_embedder() {
    let pool = crate::testdb::fresh_pool().await;
    let id = seed_active(&pool, "coding", "Validate at the boundary", "Old body.", None).await;
    let v = precheck_with(&pool, None, "coding", &cand("validate at the boundary.", GOOD_BODY))
        .await
        .unwrap();
    assert_eq!(v, Verdict::Reject(RejectReason::Duplicate(id)));
}

#[tokio::test]
async fn a_near_row_with_opposite_polarity_is_a_contradiction() {
    let pool = crate::testdb::fresh_pool().await;
    let id = seed_active(
        &pool,
        "coding",
        "Always mock the clock",
        "Always mock the clock in unit tests so time dependent code runs the same everywhere.",
        Some(&[1.0, 0.0]),
    )
    .await;
    // Cosine 0.85 with [1, 0]: inside [sim_near 0.80, sim_same 0.92) of a non-qwen3 model.
    let embedder = FakeEmbedder::new("fake", vec![], Some(vec![0.85, 0.527]));
    let v = precheck_with(
        &pool,
        Some(&embedder),
        "coding",
        &cand(
            "Never mock the clock",
            "Never mock the clock in unit tests; inject a fake time source instead.",
        ),
    )
    .await
    .unwrap();
    assert_eq!(v, Verdict::Reject(RejectReason::Contradiction(id)));
}

#[tokio::test]
async fn a_reverted_row_blocks_the_same_principle_and_an_old_expired_row_does_not() {
    let pool = crate::testdb::fresh_pool().await;
    let title = "Validate at the boundary";
    let reverted =
        seed_dead(&pool, "coding", title, "reverted", Utc::now() - Duration::days(90)).await;
    let c = cand(title, GOOD_BODY);
    let v = precheck_with(&pool, None, "coding", &c).await.unwrap();
    assert_eq!(v, Verdict::Reject(RejectReason::Tombstoned(reverted)));

    sqlx::query("UPDATE knowledge SET status = 'expired', ended_at = ? WHERE id = ?")
        .bind((Utc::now() - Duration::days(31)).to_rfc3339())
        .bind(reverted)
        .execute(&pool)
        .await
        .unwrap();
    let v = precheck_with(&pool, None, "coding", &c).await.unwrap();
    assert_eq!(v, Verdict::Admit, "an expired row past the cool-off no longer blocks");

    sqlx::query("UPDATE knowledge SET ended_at = ? WHERE id = ?")
        .bind((Utc::now() - Duration::days(5)).to_rfc3339())
        .bind(reverted)
        .execute(&pool)
        .await
        .unwrap();
    let v = precheck_with(&pool, None, "coding", &c).await.unwrap();
    assert_eq!(v, Verdict::Reject(RejectReason::Tombstoned(reverted)));
}

#[tokio::test]
async fn a_row_of_another_area_never_blocks_this_one() {
    let pool = crate::testdb::fresh_pool().await;
    let title = "Validate at the boundary";
    seed_dead(&pool, "review", title, "reverted", Utc::now() - Duration::days(1)).await;
    seed_active(&pool, "review", title, "Other body.", Some(&[1.0, 0.0])).await;
    let embedder = FakeEmbedder::new("fake", vec![], Some(vec![1.0, 0.0]));
    let v = precheck_with(&pool, Some(&embedder), "coding", &cand(title, GOOD_BODY))
        .await
        .unwrap();
    assert_eq!(v, Verdict::Admit);
}
