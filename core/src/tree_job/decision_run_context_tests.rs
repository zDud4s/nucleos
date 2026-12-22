use chrono::{Duration, Utc};
use sqlx::SqlitePool;

use super::*;
use crate::tree_job::model::{Branch, Manifest};

const AT: &str = "2020-01-01T00:00:00+00:00";

async fn pool() -> SqlitePool {
    let (state, _runner) = crate::execution::runs::testkit::test_state_with_runner(
        Some(std::time::Duration::from_secs(60)),
        std::time::Duration::from_secs(600),
    )
    .await;
    state.pool
}

async fn node(pool: &SqlitePool, id: &str, parent: Option<&str>, status: &str, summary: &str) {
    sqlx::query(
        "INSERT INTO work_nodes (id, root_id, parent_id, depth, kind, title, goal, status, summary,
                                 tree_job_id, created_at, updated_at)
         VALUES (?, 'root', ?, 1, 'orchestrator', ?, ?, ?, ?, 'tree', ?, ?)",
    )
    .bind(id)
    .bind(parent)
    .bind(format!("title of {id}"))
    .bind(format!("goal of {id}"))
    .bind(status)
    .bind(summary)
    .bind(AT)
    .bind(AT)
    .execute(pool)
    .await
    .unwrap();
}

async fn decision(
    pool: &SqlitePool,
    id: &str,
    tree: &str,
    question: &str,
    answer: Option<&str>,
    origin: &str,
    at: &str,
) {
    let status = if answer.is_some() { "answered" } else { "open" };
    sqlx::query(
        "INSERT INTO decisions (id, tree_id, node_id, question, answer, origin, at, status)
         VALUES (?, ?, 'n', ?, ?, ?, ?, ?)",
    )
    .bind(id)
    .bind(tree)
    .bind(question)
    .bind(answer)
    .bind(origin)
    .bind(at)
    .bind(status)
    .execute(pool)
    .await
    .unwrap();
}

#[test]
fn the_fingerprint_ignores_ids_numbers_and_case() {
    let a =
        "[kind:widen_paths] Branch ledger-wire-3 touched core/src/auth.rs 4 times (d-b9b5630f).";
    let b =
        "[kind:widen_paths] branch ledger-wire-7 touched Core/src/auth.rs 9 times (d-a198cea5).";
    assert_eq!(fingerprint(a), fingerprint(b));
    assert_ne!(fingerprint(a), fingerprint("Which way should the node go?"));
}

#[test]
fn the_deadline_passes_only_after_the_window() {
    let now = Utc::now();
    let recent = (now - Duration::seconds(DEADLINE_SECS - 60)).to_rfc3339();
    let old = (now - Duration::seconds(DEADLINE_SECS + 1)).to_rfc3339();
    assert!(!past_deadline(&recent, now));
    assert!(past_deadline(&old, now));
    assert!(!past_deadline("not a date", now));
}

#[tokio::test]
async fn an_owner_or_conductor_answer_to_the_same_question_is_the_precedent() {
    let pool = pool().await;
    decision(
        &pool,
        "d-old",
        "t1",
        "Branch api-1 needs a wider fence?",
        Some("retry"),
        "shell",
        AT,
    )
    .await;
    decision(
        &pool,
        "d-auto",
        "t1",
        "Branch api-2 needs a wider fence?",
        Some("stay"),
        "auto",
        "2021-01-01T00:00:00+00:00",
    )
    .await;
    decision(
        &pool,
        "d-other",
        "t1",
        "Something else entirely?",
        Some("x"),
        "shell",
        "2022-01-01T00:00:00+00:00",
    )
    .await;

    let found = find_precedent(&pool, "t1", "d-new", "Branch api-3 needs a wider fence?")
        .await
        .unwrap()
        .expect("a precedent");
    assert_eq!(found.id, "d-old", "an auto answer never counts");

    decision(
        &pool,
        "d-cond",
        "t2",
        "Branch api-9 needs a wider fence?",
        Some("widen it"),
        "conductor",
        "2023-01-01T00:00:00+00:00",
    )
    .await;
    let found = find_precedent(&pool, "t1", "d-new", "Branch api-3 needs a wider fence?")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        found.id, "d-old",
        "the same tree wins over a newer one elsewhere"
    );
    let found = find_precedent(&pool, "t3", "d-new", "Branch api-3 needs a wider fence?")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        found.id, "d-cond",
        "another tree's answer serves when this tree has none"
    );
    assert!(
        find_precedent(&pool, "t1", "d-old", "Never asked before?")
            .await
            .unwrap()
            .is_none()
    );
}

#[tokio::test]
async fn the_family_section_names_the_parent_and_the_siblings() {
    let pool = pool().await;
    node(&pool, "p", None, "running", "parent report text").await;
    node(&pool, "me", Some("p"), "running", "").await;
    node(&pool, "sib", Some("p"), "done", "sibling report text").await;
    let mut manifest = Manifest::new("tree", "feat/x", "Goal", "C:/nowhere", &[]);
    let mut branch = Branch::new("api", &[], "core", None);
    branch.state = "building".to_owned();
    branch.node_id = Some("sib".to_owned());
    manifest.branches.insert("api".to_owned(), branch);

    let text = family_section(&pool, &manifest, "me").await.unwrap();

    for part in [
        "Parent node p",
        "goal of p",
        "parent report text",
        "Sibling node sib (done)",
        "sibling report text",
        "Branch api is building",
    ] {
        assert!(text.contains(part), "{part}: {text}");
    }
    assert!(!text.contains("Sibling node me"), "{text}");
}

#[test]
fn the_rendered_context_reaches_the_prompt_bounded() {
    let precedent = Decision {
        id: "d-9".to_owned(),
        tree_id: Some("t".to_owned()),
        node_id: Some("n".to_owned()),
        question: "q".to_owned(),
        answer: Some("y".repeat(5000)),
        origin: Some("conductor".to_owned()),
        at: AT.to_owned(),
        status: "answered".to_owned(),
        triage_class: None,
        proposed_answer: None,
        created_at: Some(AT.to_owned()),
        answered_at: Some(AT.to_owned()),
    };
    let context = render("Parent node p", "abc123 fix thing", Some(&precedent));
    let prompt = crate::tree_job::auto_default::decision_prompt(
        "Ship B",
        "n7",
        "b1 is parked",
        "which way?",
        None,
        &context,
    );
    for part in [
        "Parent node p",
        "Recent master commits:\nabc123 fix thing",
        "Precedent: the same question was answered by conductor (d-9)",
        "which way?",
    ] {
        assert!(prompt.contains(part), "{part}: {prompt}");
    }
    assert!(!prompt.contains(&"y".repeat(MAX_PRECEDENT_CHARS + 100)));
    assert!(render("", "", None).is_empty());
}
