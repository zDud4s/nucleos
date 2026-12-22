//! Rule 2 (classify the questions of a changed spec) and rule 4 (check a question before it is
//! published), driven by a scripted host instead of the model.

use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};

use sqlx::SqlitePool;

use super::answer_check::{CallBudget, ClassifierRequest, Mode, Settings};
use super::answered_in_spec::{
    Added, AnswerHost, Phase, add_question_checked, classify_marked, load_phase, mark_pending,
    save_phase,
};
use super::model::Spec;
use super::store;
use super::triage_rules::{RunReport, reopen, run_rules, run_rules_with};

const SPEC: &str = "# Title\n\n## 0.1 Cargo home\nOD-R3: no relocation of CARGO_HOME,\n  opt-in per project.\n\n## 9 Other\nOther text that is long enough here.\n";
const QUOTE: &str = "no relocation of CARGO_HOME, opt-in per project";
const QUESTION: &str = "Should the CARGO_HOME relocation be opt-in per project?";

fn reply(kind: &str, quote: &str, confidence: &str) -> String {
    format!(
        r#"{{"verdict":"{kind}","quote":"{quote}","value":"no relocation","section":"0.1","confidence":"{confidence}"}}"#
    )
}

struct Fake {
    reply: Mutex<Result<String, String>>,
    text: Mutex<Option<String>>,
    calls: AtomicUsize,
    budget: Mutex<CallBudget>,
}

impl Fake {
    fn new(reply: Result<String, String>) -> Self {
        Self {
            reply: Mutex::new(reply),
            text: Mutex::new(Some(SPEC.to_owned())),
            calls: AtomicUsize::new(0),
            budget: Mutex::new(CallBudget::default()),
        }
    }

    fn calls(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }
}

#[async_trait::async_trait]
impl AnswerHost for Fake {
    async fn classify(&self, _: &Spec, _: &ClassifierRequest) -> Result<String, String> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.reply.lock().unwrap().clone()
    }
    async fn spec_text(&self, _: &Spec) -> Option<String> {
        self.text.lock().unwrap().clone()
    }
    fn budget(&self) -> &Mutex<CallBudget> {
        &self.budget
    }
}

async fn setup(pool: &SqlitePool, live: bool) -> String {
    let id = store::upsert_by_path(pool, None, "a.md", "Title", "sha-1")
        .await
        .unwrap()
        .id;
    let phase = Phase {
        settings: Settings {
            mode: if live { Mode::Live } else { Mode::Shadow },
            ..Settings::default()
        },
        rule4: false,
    };
    save_phase(pool, &phase).await.unwrap();
    id
}

async fn row(
    pool: &SqlitePool,
    id: &str,
) -> (String, Option<String>, Option<String>, Option<String>) {
    sqlx::query_as(
        "SELECT status, closed_by, closed_reason, answer FROM spec_questions WHERE id = ?",
    )
    .bind(id)
    .fetch_one(pool)
    .await
    .unwrap()
}

async fn pending(pool: &SqlitePool, spec_id: &str) -> i64 {
    sqlx::query_scalar("SELECT classify_pending FROM specs WHERE id = ?")
        .bind(spec_id)
        .fetch_one(pool)
        .await
        .unwrap()
}

async fn pass(pool: &SqlitePool, host: &Fake) -> RunReport {
    let mut report = RunReport::default();
    classify_marked(pool, host, &mut report).await.unwrap();
    report
}

#[tokio::test]
async fn the_defaults_are_shadow_and_rule_four_off() {
    let pool = crate::testdb::fresh_pool().await;
    let phase = load_phase(&pool).await.unwrap();
    assert_eq!(phase.settings.mode, Mode::Shadow);
    assert!(!phase.rule4);
}

#[tokio::test]
async fn a_scan_that_finds_a_changed_spec_marks_it() {
    let pool = crate::testdb::fresh_pool().await;
    let id = setup(&pool, true).await;
    assert_eq!(pending(&pool, &id).await, 0);
    mark_pending(&pool, &id).await.unwrap();
    assert_eq!(pending(&pool, &id).await, 1);
}

#[tokio::test]
async fn shadow_mode_calls_the_model_and_closes_nothing() {
    let pool = crate::testdb::fresh_pool().await;
    let id = setup(&pool, false).await;
    let q = store::add_question(&pool, &id, QUESTION).await.unwrap();
    mark_pending(&pool, &id).await.unwrap();
    let host = Fake::new(Ok(reply("ANSWERED", QUOTE, "high")));
    let report = pass(&pool, &host).await;
    assert_eq!(host.calls(), 1);
    assert_eq!(report.total_closed(), 0);
    assert_eq!(row(&pool, &q).await.0, "open");
    assert_eq!(pending(&pool, &id).await, 0, "the mark is consumed");
}

#[tokio::test]
async fn live_mode_closes_with_the_answer_the_hash_and_the_rule_actor() {
    let pool = crate::testdb::fresh_pool().await;
    let id = setup(&pool, true).await;
    let q = store::add_question(&pool, &id, QUESTION).await.unwrap();
    mark_pending(&pool, &id).await.unwrap();
    let host = Fake::new(Ok(reply("ANSWERED", QUOTE, "high")));
    let report = pass(&pool, &host).await;
    assert_eq!(report.closed.get("answered_in_spec"), Some(&1));
    let (status, by, reason, answer) = row(&pool, &q).await;
    assert_eq!(status, "closed");
    assert_eq!(by.as_deref(), Some("rule:answered_in_spec"));
    assert_eq!(reason.as_deref(), Some("answered"));
    let answer = answer.unwrap();
    assert!(answer.contains("no relocation"), "{answer}");
    assert!(answer.contains(QUOTE), "{answer}");
    assert!(answer.contains("0.1 Cargo home"), "{answer}");
    let hash: Option<String> =
        sqlx::query_scalar("SELECT section_hash FROM spec_questions WHERE id = ?")
            .bind(&q)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert!(hash.is_some_and(|h| h.len() == 64));
}

#[tokio::test]
async fn an_unmarked_spec_is_not_classified_and_a_second_pass_does_nothing() {
    let pool = crate::testdb::fresh_pool().await;
    let id = setup(&pool, true).await;
    store::add_question(&pool, &id, QUESTION).await.unwrap();
    let host = Fake::new(Ok(reply("ANSWERED", QUOTE, "high")));
    pass(&pool, &host).await;
    assert_eq!(host.calls(), 0);
    mark_pending(&pool, &id).await.unwrap();
    pass(&pool, &host).await;
    pass(&pool, &host).await;
    assert_eq!(host.calls(), 1);
}

#[tokio::test]
async fn a_quote_the_spec_does_not_hold_or_a_weak_verdict_leaves_the_question_open() {
    for verdict in [
        reply(
            "ANSWERED",
            "this sentence is nowhere in the spec text",
            "high",
        ),
        reply("ANSWERED", QUOTE, "medium"),
        reply("OPEN", QUOTE, "high"),
        reply("UNSURE", QUOTE, "high"),
        "not json".to_owned(),
    ] {
        let pool = crate::testdb::fresh_pool().await;
        let id = setup(&pool, true).await;
        let q = store::add_question(&pool, &id, QUESTION).await.unwrap();
        mark_pending(&pool, &id).await.unwrap();
        pass(&pool, &Fake::new(Ok(verdict.clone()))).await;
        assert_eq!(row(&pool, &q).await.0, "open", "{verdict}");
    }
}

#[tokio::test]
async fn a_failing_model_leaves_the_question_open() {
    let pool = crate::testdb::fresh_pool().await;
    let id = setup(&pool, true).await;
    let q = store::add_question(&pool, &id, QUESTION).await.unwrap();
    mark_pending(&pool, &id).await.unwrap();
    pass(&pool, &Fake::new(Err("down".to_owned()))).await;
    assert_eq!(row(&pool, &q).await.0, "open");
}

#[tokio::test]
async fn superseded_keeps_the_question_open_and_attaches_the_suggestion() {
    let pool = crate::testdb::fresh_pool().await;
    let id = setup(&pool, true).await;
    let q = store::add_question(&pool, &id, QUESTION).await.unwrap();
    mark_pending(&pool, &id).await.unwrap();
    let report = pass(&pool, &Fake::new(Ok(reply("SUPERSEDED", QUOTE, "high")))).await;
    assert_eq!(report.total_closed(), 0);
    assert_eq!(row(&pool, &q).await.0, "open");
    let suggestion: Option<String> =
        sqlx::query_scalar("SELECT suggestion FROM spec_questions WHERE id = ?")
            .bind(&q)
            .fetch_one(&pool)
            .await
            .unwrap();
    let suggestion = suggestion.unwrap();
    assert!(suggestion.contains(QUOTE) && suggestion.contains("0.1 Cargo home"));
}

#[tokio::test]
async fn shadow_mode_attaches_no_suggestion() {
    let pool = crate::testdb::fresh_pool().await;
    let id = setup(&pool, false).await;
    let q = store::add_question(&pool, &id, QUESTION).await.unwrap();
    mark_pending(&pool, &id).await.unwrap();
    pass(&pool, &Fake::new(Ok(reply("SUPERSEDED", QUOTE, "high")))).await;
    let suggestion: Option<String> =
        sqlx::query_scalar("SELECT suggestion FROM spec_questions WHERE id = ?")
            .bind(&q)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert!(suggestion.is_none());
}

#[tokio::test]
async fn a_pass_classifies_at_most_sixty_questions_in_creation_order() {
    let pool = crate::testdb::fresh_pool().await;
    let id = setup(&pool, true).await;
    for n in 0..65 {
        sqlx::query(
            "INSERT INTO spec_questions (id, spec_id, question, status, created_at) \
             VALUES (?, ?, ?, 'open', ?)",
        )
        .bind(format!("sq-{n:03}"))
        .bind(&id)
        .bind(format!("{QUESTION} variant {n}"))
        .bind(format!("2026-12-01T00:00:{n:02}Z"))
        .execute(&pool)
        .await
        .unwrap();
    }
    mark_pending(&pool, &id).await.unwrap();
    let host = Fake::new(Ok(reply("ANSWERED", QUOTE, "high")));
    let report = pass(&pool, &host).await;
    assert_eq!(host.calls(), 60);
    assert_eq!(report.total_closed(), 60);
    assert_eq!(row(&pool, "sq-059").await.0, "closed");
    assert_eq!(row(&pool, "sq-060").await.0, "open");
}

#[tokio::test]
async fn a_spent_daily_cap_stops_the_pass_and_keeps_the_mark() {
    let pool = crate::testdb::fresh_pool().await;
    let id = setup(&pool, true).await;
    let q = store::add_question(&pool, &id, QUESTION).await.unwrap();
    save_phase(
        &pool,
        &Phase {
            settings: Settings {
                mode: Mode::Live,
                daily_call_cap: 0,
                ..Settings::default()
            },
            rule4: false,
        },
    )
    .await
    .unwrap();
    mark_pending(&pool, &id).await.unwrap();
    let host = Fake::new(Ok(reply("ANSWERED", QUOTE, "high")));
    pass(&pool, &host).await;
    assert_eq!(host.calls(), 0);
    assert_eq!(row(&pool, &q).await.0, "open");
    assert_eq!(pending(&pool, &id).await, 1);
}

#[tokio::test]
async fn a_spec_whose_text_cannot_be_read_keeps_its_mark() {
    let pool = crate::testdb::fresh_pool().await;
    let id = setup(&pool, true).await;
    store::add_question(&pool, &id, QUESTION).await.unwrap();
    mark_pending(&pool, &id).await.unwrap();
    let host = Fake::new(Ok(reply("ANSWERED", QUOTE, "high")));
    *host.text.lock().unwrap() = None;
    pass(&pool, &host).await;
    assert_eq!(pending(&pool, &id).await, 1);
}

#[tokio::test]
async fn a_reopened_question_is_reclassified_only_when_its_section_changed() {
    let pool = crate::testdb::fresh_pool().await;
    let id = setup(&pool, true).await;
    let q = store::add_question(&pool, &id, QUESTION).await.unwrap();
    mark_pending(&pool, &id).await.unwrap();
    let host = Fake::new(Ok(reply("ANSWERED", QUOTE, "high")));
    pass(&pool, &host).await;
    reopen(&pool, &q, "owner").await.unwrap();

    // Same section: the owner's reopen stands.
    mark_pending(&pool, &id).await.unwrap();
    pass(&pool, &host).await;
    assert_eq!(row(&pool, &q).await.0, "open");

    // The section changed (the quote is still there, the section's text is not the same).
    *host.text.lock().unwrap() =
        Some(SPEC.replace("opt-in per project.", "opt-in per project.\n  Revised."));
    mark_pending(&pool, &id).await.unwrap();
    let report = pass(&pool, &host).await;
    assert_eq!(report.closed.get("answered_in_spec"), Some(&1));
    assert_eq!(row(&pool, &q).await.0, "closed");
}

#[tokio::test]
async fn a_reopened_question_a_rule_never_closed_is_left_to_the_owner() {
    let pool = crate::testdb::fresh_pool().await;
    let id = setup(&pool, true).await;
    let q = store::add_question(&pool, &id, QUESTION).await.unwrap();
    sqlx::query(
        "UPDATE spec_questions SET status='closed', closed_reason='duplicate' WHERE id = ?",
    )
    .bind(&q)
    .execute(&pool)
    .await
    .unwrap();
    reopen(&pool, &q, "owner").await.unwrap();
    mark_pending(&pool, &id).await.unwrap();
    let host = Fake::new(Ok(reply("ANSWERED", QUOTE, "high")));
    pass(&pool, &host).await;
    assert_eq!(host.calls(), 0);
}

#[tokio::test]
async fn run_rules_with_a_host_classifies_and_run_rules_alone_does_not() {
    let pool = crate::testdb::fresh_pool().await;
    let id = setup(&pool, true).await;
    let q = store::add_question(&pool, &id, QUESTION).await.unwrap();
    mark_pending(&pool, &id).await.unwrap();
    run_rules(&pool, false).await.unwrap();
    assert_eq!(row(&pool, &q).await.0, "open");
    let host = Fake::new(Ok(reply("ANSWERED", QUOTE, "high")));
    let dynamic: &dyn AnswerHost = &host;
    let report = run_rules_with(&pool, false, Some(dynamic)).await.unwrap();
    assert_eq!(report.closed.get("answered_in_spec"), Some(&1));
    let again = run_rules_with(&pool, false, Some(dynamic)).await.unwrap();
    assert_eq!(again.total_closed(), 0);
}

async fn rule4_on(pool: &SqlitePool, live: bool) -> String {
    let id = setup(pool, live).await;
    save_phase(
        pool,
        &Phase {
            settings: Settings {
                mode: if live { Mode::Live } else { Mode::Shadow },
                ..Settings::default()
            },
            rule4: true,
        },
    )
    .await
    .unwrap();
    id
}

#[tokio::test]
async fn rule_four_off_publishes_without_calling_the_model() {
    let pool = crate::testdb::fresh_pool().await;
    let id = setup(&pool, true).await;
    let host = Fake::new(Ok(reply("ANSWERED", QUOTE, "high")));
    let added = add_question_checked(&pool, &host, &id, QUESTION, false)
        .await
        .unwrap();
    assert!(matches!(added, Added::Published { .. }));
    assert_eq!(host.calls(), 0);
}

#[tokio::test]
async fn rule_four_answered_is_not_published_and_returns_the_answer() {
    let pool = crate::testdb::fresh_pool().await;
    let id = rule4_on(&pool, true).await;
    let host = Fake::new(Ok(reply("ANSWERED", QUOTE, "high")));
    let added = add_question_checked(&pool, &host, &id, QUESTION, false)
        .await
        .unwrap();
    let Added::AlreadyAnswered {
        value,
        quote,
        location,
    } = added
    else {
        panic!("expected already_answered, got {added:?}");
    };
    assert_eq!(value, "no relocation");
    assert!(quote.contains("CARGO_HOME"));
    assert_eq!(location, "a.md");
    assert!(store::list_questions(&pool, &id).await.unwrap().is_empty());
}

#[tokio::test]
async fn rule_four_force_publishes_even_when_answered() {
    let pool = crate::testdb::fresh_pool().await;
    let id = rule4_on(&pool, true).await;
    let host = Fake::new(Ok(reply("ANSWERED", QUOTE, "high")));
    let added = add_question_checked(&pool, &host, &id, QUESTION, true)
        .await
        .unwrap();
    assert!(matches!(added, Added::Published { .. }));
    assert_eq!(host.calls(), 0);
    assert_eq!(store::list_questions(&pool, &id).await.unwrap().len(), 1);
}

#[tokio::test]
async fn rule_four_publishes_on_superseded_with_the_suggestion_and_on_every_failure() {
    let pool = crate::testdb::fresh_pool().await;
    let id = rule4_on(&pool, true).await;
    let host = Fake::new(Ok(reply("SUPERSEDED", QUOTE, "high")));
    let Added::Published { id: q, suggestion } =
        add_question_checked(&pool, &host, &id, QUESTION, false)
            .await
            .unwrap()
    else {
        panic!("a SUPERSEDED question must be published");
    };
    assert!(suggestion.is_some_and(|s| s.contains(QUOTE)));
    assert_eq!(row(&pool, &q).await.0, "open");

    for verdict in [
        Ok(reply("OPEN", QUOTE, "high")),
        Ok(reply("UNSURE", QUOTE, "high")),
        Ok("garbage".to_owned()),
        Err("down".to_owned()),
    ] {
        let host = Fake::new(verdict);
        let text = format!("{QUESTION} again {}", host.calls());
        let added = add_question_checked(&pool, &host, &id, &text, false)
            .await
            .unwrap();
        assert!(matches!(added, Added::Published { .. }));
    }
}

#[tokio::test]
async fn rule_four_in_shadow_mode_publishes_and_only_logs() {
    let pool = crate::testdb::fresh_pool().await;
    let id = rule4_on(&pool, false).await;
    let host = Fake::new(Ok(reply("ANSWERED", QUOTE, "high")));
    let added = add_question_checked(&pool, &host, &id, QUESTION, false)
        .await
        .unwrap();
    assert!(matches!(added, Added::Published { .. }));
    assert_eq!(host.calls(), 1);
}

#[tokio::test]
async fn rule_four_offers_the_answered_questions_as_decisions_at_most_five() {
    let pool = crate::testdb::fresh_pool().await;
    let id = rule4_on(&pool, true).await;
    for n in 0..7 {
        sqlx::query(
            "INSERT INTO spec_questions (id, spec_id, question, answer, status, created_at, answered_at) \
             VALUES (?, ?, ?, ?, 'answered', ?, ?)",
        )
        .bind(format!("sq-ans-{n}"))
        .bind(&id)
        .bind(format!("Earlier question {n}?"))
        .bind(format!("Answer {n}"))
        .bind(format!("2026-12-01T00:00:0{n}Z"))
        .bind(format!("2026-12-02T00:00:0{n}Z"))
        .execute(&pool)
        .await
        .unwrap();
    }
    let decisions = super::answered_in_spec::answered_decisions(&pool, &id)
        .await
        .unwrap();
    assert_eq!(decisions.len(), 5);
    assert!(decisions.iter().all(|d| d.text.contains("Answer")));
}
