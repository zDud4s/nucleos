//! Tests of decision triage with a fake engine: no model is called, every test has a timeout.

use std::future::Future;
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use chrono::Utc;
use sqlx::SqlitePool;

use super::*;
use crate::decision_events::{Filter, detector, store};

const LIMIT: Duration = Duration::from_secs(2);

/// Runs one test body under a hard timeout.
async fn bounded<F: Future>(body: F) -> F::Output {
    tokio::time::timeout(Duration::from_secs(30), body)
        .await
        .expect("test timed out")
}

/// A scripted engine: replies in order, counts its calls.
struct Fake {
    replies: Mutex<Vec<Result<String, String>>>,
    calls: AtomicUsize,
    hang: bool,
}

impl Fake {
    fn new(replies: Vec<Result<String, String>>) -> Self {
        Self {
            replies: Mutex::new(replies),
            calls: AtomicUsize::new(0),
            hang: false,
        }
    }

    fn calls(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }
}

#[async_trait::async_trait]
impl TriageEngine for Fake {
    async fn triage(&self, _input: &Input) -> Result<EngineReply, String> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        if self.hang {
            std::future::pending::<()>().await;
        }
        let next = self.replies.lock().unwrap().remove(0);
        next.map(|text| EngineReply {
            text,
            run_id: Some("run-1".to_owned()),
        })
    }
}

async fn put(pool: &SqlitePool, id: &str, question: &str, status: &str) {
    sqlx::query(
        "INSERT INTO decisions (id, tree_id, node_id, question, answer, origin, at, status)
         VALUES (?, 'tree-1', 'node-1', ?, NULL, 'test', ?, ?)",
    )
    .bind(id)
    .bind(question)
    .bind(Utc::now().to_rfc3339())
    .bind(status)
    .execute(pool)
    .await
    .unwrap();
}

type Stored = (Option<String>, Option<String>, String, Option<String>);

async fn stored(pool: &SqlitePool, id: &str) -> Stored {
    sqlx::query_as(
        "SELECT triage_class, proposed_answer, status, answer FROM decisions WHERE id = ?",
    )
    .bind(id)
    .fetch_one(pool)
    .await
    .unwrap()
}

const TECHNICAL: &str = r#"{"class":"technical","proposed_answer":"retry the land"}"#;

#[tokio::test]
async fn classification_and_proposal_are_stored() {
    bounded(async {
        let pool = crate::testdb::fresh_pool().await;
        put(&pool, "d1", "land failed: retry?", "open").await;
        let engine = Fake::new(vec![Ok(TECHNICAL.to_owned())]);
        assert_eq!(triage_pending(&pool, &engine, LIMIT).await.unwrap(), 1);
        let (class, proposal, _, _) = stored(&pool, "d1").await;
        assert_eq!(class.as_deref(), Some("technical"));
        assert_eq!(proposal.as_deref(), Some("retry the land"));
    })
    .await;
}

#[tokio::test]
async fn triage_never_answers_and_owner_gets_no_proposal() {
    bounded(async {
        let pool = crate::testdb::fresh_pool().await;
        put(&pool, "d1", "drop the branch?", "open").await;
        let reply = r#"{"class":"owner","proposed_answer":"drop it"}"#;
        let engine = Fake::new(vec![Ok(reply.to_owned())]);
        triage_pending(&pool, &engine, LIMIT).await.unwrap();
        let (class, proposal, status, answer) = stored(&pool, "d1").await;
        assert_eq!(class.as_deref(), Some("owner"));
        assert_eq!(proposal, None);
        assert_eq!((status.as_str(), answer), ("open", None));
    })
    .await;
}

#[tokio::test]
async fn identical_reasks_reuse_the_triage_without_a_run() {
    bounded(async {
        let pool = crate::testdb::fresh_pool().await;
        put(&pool, "d1", "cap wait", "open").await;
        let engine = Fake::new(vec![Ok(r#"{"class":"noise"}"#.to_owned())]);
        triage_pending(&pool, &engine, LIMIT).await.unwrap();
        put(&pool, "d2", "cap wait", "open").await;
        assert_eq!(triage_pending(&pool, &engine, LIMIT).await.unwrap(), 1);
        assert_eq!(engine.calls(), 1);
        assert_eq!(stored(&pool, "d2").await.0.as_deref(), Some("noise"));
    })
    .await;
}

#[tokio::test]
async fn a_reopened_decision_keeps_its_triage() {
    bounded(async {
        let pool = crate::testdb::fresh_pool().await;
        put(&pool, "d1", "q", "open").await;
        let engine = Fake::new(vec![Ok(TECHNICAL.to_owned())]);
        triage_pending(&pool, &engine, LIMIT).await.unwrap();
        sqlx::query("UPDATE decisions SET status = 'answered' WHERE id = 'd1'")
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query("UPDATE decisions SET status = 'open' WHERE id = 'd1'")
            .execute(&pool)
            .await
            .unwrap();
        assert_eq!(triage_pending(&pool, &engine, LIMIT).await.unwrap(), 0);
        assert_eq!(engine.calls(), 1);
    })
    .await;
}

#[tokio::test]
async fn failure_and_timeout_fall_back_to_a_plain_event() {
    bounded(async {
        let pool = crate::testdb::fresh_pool().await;
        put(&pool, "d1", "q1", "open").await;
        put(&pool, "d2", "q2", "open").await;
        let mut hanging = Fake::new(Vec::new());
        hanging.hang = true;
        triage_pending(&pool, &hanging, Duration::from_millis(50))
            .await
            .unwrap();
        assert_eq!(stored(&pool, "d1").await.0.as_deref(), Some(UNCLASSIFIED));
        let broken = Fake::new(vec![Err("capped".to_owned())]);
        put(&pool, "d3", "q3", "open").await;
        triage_pending(&pool, &broken, LIMIT).await.unwrap();
        assert_eq!(stored(&pool, "d3").await.0.as_deref(), Some(UNCLASSIFIED));
        // The events carry no class, and a class filter still lets them through.
        detector::run_once(&pool).await.unwrap();
        let only_owner = Filter {
            classes: vec!["owner".to_owned()],
            ..Filter::default()
        };
        let page = store::read_since(&pool, 0, 50, &only_owner).await.unwrap();
        assert_eq!(page.events.len(), 3);
        assert!(page.events.iter().all(|e| e.triage_class.is_none()));
    })
    .await;
}

#[tokio::test]
async fn noise_is_not_on_the_filtered_stream_and_triaged_is_emitted() {
    bounded(async {
        let pool = crate::testdb::fresh_pool().await;
        put(&pool, "noisy", "cap wait", "open").await;
        put(&pool, "tech", "land failed", "open").await;
        let engine = Fake::new(vec![
            Ok(r#"{"class":"noise"}"#.to_owned()),
            Ok(TECHNICAL.to_owned()),
        ]);
        triage_pending(&pool, &engine, LIMIT).await.unwrap();
        detector::run_once(&pool).await.unwrap();
        let wanted = Filter {
            classes: vec!["technical".to_owned(), "owner".to_owned()],
            ..Filter::default()
        };
        let page = store::read_since(&pool, 0, 50, &wanted).await.unwrap();
        assert!(page.events.iter().all(|e| e.decision_id == "tech"));
        assert!(
            page.events
                .iter()
                .any(|e| e.event == crate::decision_events::TRIAGED
                    && e.proposed_answer.as_deref() == Some("retry the land"))
        );
        let all = store::read_since(&pool, 0, 50, &Filter::default())
            .await
            .unwrap();
        assert!(all.events.iter().any(|e| e.decision_id == "noisy"));
    })
    .await;
}

#[test]
fn replies_are_read_strictly() {
    assert_eq!(parse_reply("noise"), None);
    assert_eq!(parse_reply(r#"{"class":"technical"}"#), None);
    let fenced = "```json\n{\"class\":\"technical\",\"proposed_answer\":\" go \"}\n```";
    assert_eq!(
        parse_reply(fenced).unwrap().proposed_answer.as_deref(),
        Some("go")
    );
}
