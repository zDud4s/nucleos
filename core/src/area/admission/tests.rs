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
            created_at, activated_at, folder_id)
         VALUES ('procedural', 'area', ?, 'study', 'memory', ?, ?, ?, 'active', ?, ?,
                 (SELECT id FROM brain_folders WHERE kind = 'inbox'))",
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
        embed::store_in(&mut conn, id, "fake", vector)
            .await
            .unwrap();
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
            created_at, ended_at, folder_id)
         VALUES ('procedural', 'area', ?, 'study', 'memory', ?, 'old body', ?, ?,
                 '2026-01-01T00:00:00+00:00', ?,
                 (SELECT id FROM brain_folders WHERE kind = 'inbox'))",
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
    let v = precheck_with(
        &pool,
        None,
        "coding",
        &cand("Clean code", "Write clean code."),
    )
    .await
    .unwrap();
    assert!(
        matches!(v, Verdict::Reject(RejectReason::NotActionable)),
        "{v:?}"
    );
}

/// Criterion 24: the spec's own banal example, too short for rule (1) and unverifiable.
#[tokio::test]
async fn escreve_codigo_limpo_is_rejected() {
    let pool = crate::testdb::fresh_pool().await;
    let v = precheck_with(
        &pool,
        None,
        "coding",
        &cand("escreve código limpo", "escreve código limpo"),
    )
    .await
    .unwrap();
    assert!(
        matches!(v, Verdict::Reject(RejectReason::NotActionable)),
        "{v:?}"
    );
}

#[tokio::test]
async fn a_concrete_actionable_principle_is_admitted() {
    let pool = crate::testdb::fresh_pool().await;
    let v = precheck_with(
        &pool,
        None,
        "coding",
        &cand("Validate at the boundary", GOOD_BODY),
    )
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
        assert!(
            matches!(v, Verdict::Reject(RejectReason::NotGeneral)),
            "{body}: {v:?}"
        );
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
    let id = seed_active(
        &pool,
        "coding",
        "Check inputs early",
        GOOD_BODY,
        Some(&[1.0, 0.0]),
    )
    .await;
    let c = cand("Reject malformed values", GOOD_BODY);

    let same = FakeEmbedder::new("fake", vec![], Some(vec![1.0, 0.0]));
    let v = precheck_with(&pool, Some(&same), "coding", &c)
        .await
        .unwrap();
    assert_eq!(v, Verdict::Reject(RejectReason::Duplicate(id)));

    let orthogonal = FakeEmbedder::new("fake", vec![], Some(vec![0.0, 1.0]));
    let v = precheck_with(&pool, Some(&orthogonal), "coding", &c)
        .await
        .unwrap();
    assert_eq!(v, Verdict::Admit);
}

#[tokio::test]
async fn a_duplicate_by_fingerprint_is_rejected_without_an_embedder() {
    let pool = crate::testdb::fresh_pool().await;
    let id = seed_active(
        &pool,
        "coding",
        "Validate at the boundary",
        "Old body.",
        None,
    )
    .await;
    let v = precheck_with(
        &pool,
        None,
        "coding",
        &cand("validate at the boundary.", GOOD_BODY),
    )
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
    let reverted = seed_dead(
        &pool,
        "coding",
        title,
        "reverted",
        Utc::now() - Duration::days(90),
    )
    .await;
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
    assert_eq!(
        v,
        Verdict::Admit,
        "an expired row past the cool-off no longer blocks"
    );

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
    seed_dead(
        &pool,
        "review",
        title,
        "reverted",
        Utc::now() - Duration::days(1),
    )
    .await;
    seed_active(&pool, "review", title, "Other body.", Some(&[1.0, 0.0])).await;
    let embedder = FakeEmbedder::new("fake", vec![], Some(vec![1.0, 0.0]));
    let v = precheck_with(&pool, Some(&embedder), "coding", &cand(title, GOOD_BODY))
        .await
        .unwrap();
    assert_eq!(v, Verdict::Admit);
}

use crate::area::agent_run::AgentRunError;
use crate::area::agent_run::fake::FakeAgentText;

fn three() -> Vec<Candidate> {
    vec![
        cand("One", GOOD_BODY),
        cand("Two", GOOD_BODY),
        cand("Three", GOOD_BODY),
    ]
}

fn fenced(json: &str) -> String {
    format!("My assessment follows.\n```json\n{json}\n```\n")
}

fn unavailable_all(n: usize) -> Vec<Verdict> {
    vec![Verdict::Reject(RejectReason::JudgeRejected(JUDGE_UNAVAILABLE.to_owned())); n]
}

#[tokio::test]
async fn one_reviewer_run_judges_the_whole_batch_in_order() {
    let reply = fenced(
        r#"{"verdicts":[{"i":0,"accept":true,"reason":"ok"},{"i":1,"accept":false,"reason":"vague"},{"i":2,"accept":true,"reason":"ok"}]}"#,
    );
    let fake = FakeAgentText::new().reply("reviewer", &reply);
    let out = admit_batch_with(&fake, "coding", three()).await;
    assert_eq!(
        out,
        vec![
            Verdict::Admit,
            Verdict::Reject(RejectReason::JudgeRejected("vague".to_owned())),
            Verdict::Admit
        ]
    );
    let calls = fake.calls.lock().unwrap();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].0, "reviewer");
    assert!(
        calls[0].1.contains("Three"),
        "the task lists every candidate"
    );
}

#[tokio::test]
async fn a_missing_verdict_rejects_only_that_item() {
    let reply = fenced(r#"{"verdicts":[{"i":0,"accept":true},{"i":2,"accept":"yes"}]}"#);
    let fake = FakeAgentText::new().reply("reviewer", &reply);
    let out = admit_batch_with(&fake, "coding", three()).await;
    assert_eq!(out[0], Verdict::Admit);
    for v in &out[1..] {
        assert!(
            matches!(v, Verdict::Reject(RejectReason::JudgeRejected(r)) if r.starts_with("judge omitted")),
            "{v:?}"
        );
    }
}

#[test]
fn an_index_beyond_the_batch_is_ignored() {
    let out = parse_verdicts(
        r#"{"verdicts":[{"i":0,"accept":true},{"i":9,"accept":true}]}"#,
        1,
    );
    assert_eq!(out, vec![Verdict::Admit]);
}

#[test]
fn the_last_fenced_block_wins_and_a_bare_object_is_a_fallback() {
    let reply = "```json\n{\"verdicts\":[{\"i\":0,\"accept\":false,\"reason\":\"first\"}]}\n```\nOn reflection:\n```json\n{\"verdicts\":[{\"i\":0,\"accept\":true}]}\n```";
    assert_eq!(parse_verdicts(reply, 1), vec![Verdict::Admit]);
    let bare = "Verdict: {\"verdicts\":[{\"i\":0,\"accept\":true}]} done";
    assert_eq!(parse_verdicts(bare, 1), vec![Verdict::Admit]);
}

#[tokio::test]
async fn an_unparseable_reply_fails_closed_for_every_item() {
    let fake = FakeAgentText::new().reply("reviewer", "I think they are all fine.");
    let out = admit_batch_with(&fake, "coding", three()).await;
    assert_eq!(out, unavailable_all(3));
    let broken = FakeAgentText::new().reply("reviewer", "```json\n{\"verdicts\": [\n```");
    assert_eq!(
        admit_batch_with(&broken, "coding", three()).await,
        unavailable_all(3)
    );
}

#[tokio::test]
async fn a_driver_error_or_deferral_fails_closed() {
    for error in [
        AgentRunError::Failed("boom".to_owned()),
        AgentRunError::Deferred("limit".to_owned()),
    ] {
        let fake = FakeAgentText::new().error("reviewer", error);
        assert_eq!(
            admit_batch_with(&fake, "coding", three()).await,
            unavailable_all(3)
        );
    }
}

#[tokio::test]
async fn an_empty_batch_runs_nothing() {
    let fake = FakeAgentText::new();
    assert!(admit_batch_with(&fake, "coding", vec![]).await.is_empty());
    assert_eq!(fake.calls.lock().unwrap().len(), 0);
}

#[tokio::test]
async fn the_judge_is_never_the_researcher() {
    let fake = FakeAgentText::new()
        .reply("reviewer", "no json")
        .reply("reviewer", "no json");
    admit_batch_with(&fake, "coding", three()).await;
    admit_batch_with(&fake, "coding", three()).await;
    let calls = fake.calls.lock().unwrap();
    assert_eq!(calls.len(), 2);
    assert!(calls.iter().all(|call| call.0 == "reviewer"));
}

#[tokio::test]
async fn log_rejection_writes_a_rejected_row_and_an_event_and_tombstones_it() {
    let pool = crate::testdb::fresh_pool().await;
    let c = cand("Validate at the boundary", GOOD_BODY);
    log_rejection(
        &pool,
        "coding",
        &c,
        &RejectReason::JudgeRejected("vague".to_owned()),
    )
    .await
    .unwrap();
    let (id, status, source, ended): (i64, String, String, Option<String>) = sqlx::query_as(
        "SELECT id, status, source, ended_at FROM knowledge
         WHERE scope_kind = 'area' AND scope_id = 'coding'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(
        (status.as_str(), source.as_str()),
        ("rejected", "admission")
    );
    assert!(ended.is_some());
    let (from, to, note): (Option<String>, String, String) = sqlx::query_as(
        "SELECT from_status, to_status, note FROM knowledge_events WHERE knowledge_id = ?",
    )
    .bind(id)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!((from, to.as_str()), (None, "rejected"));
    assert_eq!(note, "admission: judge: vague");
    let again = precheck_with(&pool, None, "coding", &c).await.unwrap();
    assert_eq!(again, Verdict::Reject(RejectReason::Tombstoned(id)));
}

async fn rejected_rows(pool: &SqlitePool) -> (i64, i64) {
    sqlx::query_as(
        "SELECT (SELECT COUNT(*) FROM knowledge WHERE status = 'rejected'),
                (SELECT COUNT(*) FROM knowledge_events)",
    )
    .fetch_one(pool)
    .await
    .unwrap()
}

#[tokio::test]
async fn an_outage_or_an_omitted_item_writes_no_row_and_no_event() {
    let pool = crate::testdb::fresh_pool().await;
    let c = cand("Validate at the boundary", GOOD_BODY);
    for reason in [
        JUDGE_UNAVAILABLE.to_owned(),
        "judge omitted item 2".to_owned(),
    ] {
        let why = RejectReason::JudgeRejected(reason);
        assert!(is_retryable(&why));
        log_rejection(&pool, "coding", &c, &why).await.unwrap();
    }
    assert_eq!(rejected_rows(&pool).await, (0, 0));
    let real = RejectReason::JudgeRejected("vague".to_owned());
    assert!(!is_retryable(&real));
    log_rejection(&pool, "coding", &c, &real).await.unwrap();
    assert_eq!(rejected_rows(&pool).await, (1, 1));
}

#[test]
fn an_invalid_last_fence_with_an_inline_example_admits_nothing() {
    let reply = "Use the shape {\"verdicts\":[{\"i\":0,\"accept\":true}]} as asked.\n```json\n{\"verdicts\": [\n```";
    assert_eq!(parse_verdicts(reply, 1), unavailable_all(1));
}

#[tokio::test]
async fn log_rejection_signed_records_the_signature_and_a_skip_marker_does_not_tombstone() {
    let pool = crate::testdb::fresh_pool().await;
    let c = cand("Validate at the boundary", GOOD_BODY);
    log_rejection_signed(
        &pool,
        "coding",
        &c,
        &RejectReason::JudgeRejected("vague".to_owned()),
        Some("team:abc"),
    )
    .await
    .unwrap();
    log_skip_marker(&pool, "coding", "team:def", "a flaky service", "no rule")
        .await
        .unwrap();
    let rows: Vec<(String, Option<String>, Option<String>)> =
        sqlx::query_as("SELECT status, fingerprint, gate_signature FROM knowledge ORDER BY id")
            .fetch_all(&pool)
            .await
            .unwrap();
    assert_eq!(rows.len(), 2);
    assert!(rows.iter().all(|r| r.0 == "rejected"));
    assert_eq!(rows[0].2.as_deref(), Some("team:abc"));
    assert!(rows[0].1.is_some());
    assert_eq!(rows[1].1, None);
    assert_eq!(rows[1].2.as_deref(), Some("team:def"));
    let events: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM knowledge_events")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(events, 2);
    let other = cand("Name the failing step first", GOOD_BODY);
    assert_eq!(
        precheck_with(&pool, None, "coding", &other).await.unwrap(),
        Verdict::Admit
    );
}
