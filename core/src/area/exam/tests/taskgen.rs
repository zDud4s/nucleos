//! The per-principle task generator (design D13).

use super::kit::{KitRunner, Reply, candidate_json};
use super::*;

const LINE: &str = "Always validate input before parsing it.";

async fn setup() -> (sqlx::SqlitePool, i64) {
    let pool = crate::testdb::fresh_pool().await;
    seed_agent(&pool, "subject", Some("research"), "package").await;
    let k = trial_row(&pool, "research", "Cite the source").await;
    (pool, k)
}

fn generating(n: usize) -> KitRunner {
    KitRunner::new(move |_| Reply::Generated(n))
}

fn line_of(k: i64, body: &str) -> String {
    Principle {
        id: k,
        title: "Cite the source".to_string(),
        body: body.to_string(),
    }
    .line()
}

fn array(items: Vec<serde_json::Value>) -> String {
    serde_json::Value::Array(items).to_string()
}

fn candidates(n: usize) -> String {
    array((0..n).map(candidate_json).collect())
}

/// The parsed count of one valid candidate after `edit` changed it.
fn kept_after(edit: impl Fn(&mut serde_json::Value)) -> usize {
    let mut c = candidate_json(0);
    edit(&mut c);
    parse_candidates(&array(vec![c]), LINE).len()
}

async fn sets(pool: &sqlx::SqlitePool) -> Vec<(String, String, Option<String>, Option<String>)> {
    sqlx::query_as(
        "SELECT status, principle_hash, generator_runner, generator_model
         FROM area_exam_task_sets ORDER BY id",
    )
    .fetch_all(pool)
    .await
    .unwrap()
}

async fn task_count(pool: &sqlx::SqlitePool) -> i64 {
    sqlx::query_scalar("SELECT COUNT(*) FROM area_exam_tasks")
        .fetch_one(pool)
        .await
        .unwrap()
}

#[test]
fn principle_text_hash_is_stable_and_text_sensitive() {
    assert_eq!(principle_text_hash(LINE), principle_text_hash(LINE));
    assert_ne!(
        principle_text_hash(LINE),
        principle_text_hash("Always validate input before parsing it!")
    );
    assert_eq!(principle_text_hash(LINE).len(), 64);
}

#[test]
fn generator_prompt_asks_for_twelve_and_forbids_naming_the_principle() {
    let kinds = [TaskKind::Coding, TaskKind::Review, TaskKind::Research];
    for kind in kinds {
        let prompt = generator_prompt(kind, LINE);
        assert_eq!(prompt.matches(LINE).count(), 1);
        assert!(prompt.contains("12"));
        assert!(prompt.to_lowercase().contains("do not name"));
        for field in ["prompt", "checks", "question", "principle_option"] {
            assert!(prompt.contains(field), "{field}");
        }
    }
    let research = generator_prompt(TaskKind::Research, LINE);
    for word in ["final_answer_equals", "quote_in_prompt", "RESPOSTA:"] {
        assert!(research.contains(word), "{word}");
    }
    let review = generator_prompt(TaskKind::Review, LINE);
    assert!(review.contains("regex") && review.contains("not_regex"));
    let coding = generator_prompt(TaskKind::Coding, LINE);
    assert!(coding.contains("test_case"));
    assert!(research != review && review != coding && research != coding);
}

#[test]
fn parse_candidates_keeps_valid_ones() {
    assert_eq!(parse_candidates(&candidates(12), LINE).len(), 12);
    let fenced = format!(
        "Here are the tasks [as asked]:\n```json\n{}\n```\nDone.",
        candidates(12)
    );
    assert_eq!(parse_candidates(&fenced, LINE).len(), 12);
}

#[test]
fn a_candidate_naming_the_principle_is_dropped() {
    let named = "Remember:  ALWAYS validate\n input before   parsing it. Now do it.";
    assert_eq!(kept_after(|c| c["prompt"] = json!(named)), 0);
    assert_eq!(kept_after(|c| c["question"]["text"] = json!(named)), 0);
    assert_eq!(kept_after(|c| c["prompt"] = json!("Read this input.")), 1);
}

#[test]
fn a_candidate_with_fewer_than_five_checks_is_dropped() {
    assert_eq!(
        kept_after(|c| {
            c["checks"].as_array_mut().unwrap().pop();
        }),
        0
    );
}

#[test]
fn a_candidate_with_an_invalid_regex_is_dropped() {
    assert_eq!(kept_after(|c| c["checks"][0]["spec"] = json!("(")), 0);
}

#[test]
fn a_candidate_with_a_malformed_question_is_dropped() {
    assert_eq!(kept_after(|_| {}), 1);
    let bad = [
        ("options", json!(["a", "b"])),
        ("options", json!(["a", "b", "c", "d", "e"])),
        ("options", json!(["a", "a", "c"])),
        ("principle_option", json!("D")),
        ("text", json!("  ")),
    ];
    for (field, value) in bad {
        assert_eq!(
            kept_after(|c| c["question"][field] = value.clone()),
            0,
            "{field} {value}"
        );
    }
}

#[test]
fn an_empty_prompt_or_non_json_output_yields_no_candidates() {
    assert_eq!(kept_after(|c| c["prompt"] = json!(" ")), 0);
    let object = candidate_json(0).to_string();
    for output in ["", "sorry", "[]", object.as_str()] {
        assert!(parse_candidates(output, LINE).is_empty(), "{output}");
    }
}

#[test]
fn candidates_are_capped_at_twelve() {
    let parsed = parse_candidates(&candidates(15), LINE);
    assert_eq!(parsed.len(), GEN_CANDIDATES);
    assert_eq!(parsed, parse_candidates(&candidates(12), LINE));
}

#[tokio::test]
async fn ensure_task_set_runs_the_generator_once() {
    let (pool, k) = setup().await;
    let runner = generating(12);
    let out = ensure_task_set(&pool, &runner, "research", k)
        .await
        .unwrap();
    assert!(
        matches!(out, GenOutcome::Generated { candidates: 12 }),
        "{out:?}"
    );
    assert_eq!(runner.calls(), 1);
    let call = &runner.seen()[0];
    assert!(call.principle.is_none() && !call.pinned);

    let hash = principle_text_hash(&line_of(k, "a body"));
    assert_eq!(
        sets(&pool).await,
        vec![(
            "generated".to_string(),
            hash.clone(),
            Some("kit".to_string()),
            Some("kit-model".to_string())
        )]
    );
    let rows: Vec<(String, String, String)> = sqlx::query_as(
        "SELECT kind, checks, decision_question FROM area_exam_tasks
         WHERE knowledge_id = ? AND principle_hash = ?
           AND calibrated_at IS NULL AND retired_at IS NULL",
    )
    .bind(k)
    .bind(&hash)
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(rows.len(), 12);
    for (kind, checks, question) in rows {
        assert_eq!(kind, "research");
        assert_eq!(parse_checks(&checks).unwrap().len(), 5);
        let question: DecisionQuestion = serde_json::from_str(&question).unwrap();
        assert_eq!(question.options.len(), 3);
    }

    let again = ensure_task_set(&pool, &runner, "research", k)
        .await
        .unwrap();
    assert!(matches!(again, GenOutcome::NotNeeded), "{again:?}");
    assert_eq!(runner.calls(), 1);
}

#[tokio::test]
async fn generated_prompts_never_contain_the_principle_line() {
    let (pool, k) = setup().await;
    ensure_task_set(&pool, &generating(12), "research", k)
        .await
        .unwrap();
    let prompts: Vec<String> = sqlx::query_scalar("SELECT prompt FROM area_exam_tasks")
        .fetch_all(&pool)
        .await
        .unwrap();
    assert_eq!(prompts.len(), 12);
    let line = line_of(k, "a body");
    assert!(prompts.iter().all(|p| !p.contains(&line)));
}

#[tokio::test]
async fn one_to_three_valid_candidates_are_stored() {
    let (pool, k) = setup().await;
    let out = ensure_task_set(&pool, &generating(3), "research", k)
        .await
        .unwrap();
    assert!(
        matches!(out, GenOutcome::Generated { candidates: 3 }),
        "{out:?}"
    );
    assert_eq!(task_count(&pool).await, 3);
    assert_eq!(sets(&pool).await[0].0, "generated");
}

#[tokio::test]
async fn zero_valid_candidates_is_an_infra_outcome_and_writes_nothing() {
    let (pool, k) = setup().await;
    for runner in [
        generating(0),
        KitRunner::new(|_| Reply::Infra("down".to_string())),
    ] {
        let out = ensure_task_set(&pool, &runner, "research", k)
            .await
            .unwrap();
        assert!(matches!(out, GenOutcome::Infra(_)), "{out:?}");
        assert!(sets(&pool).await.is_empty());
        assert_eq!(task_count(&pool).await, 0);
    }
    let out = ensure_task_set(&pool, &generating(2), "research", k)
        .await
        .unwrap();
    assert!(
        matches!(out, GenOutcome::Generated { candidates: 2 }),
        "{out:?}"
    );
}

#[tokio::test]
async fn a_changed_principle_text_supersedes_the_old_set() {
    let (pool, k) = setup().await;
    let runner = generating(2);
    ensure_task_set(&pool, &runner, "research", k)
        .await
        .unwrap();
    for (body, calls) in [("another body", 2), ("a body", 3)] {
        sqlx::query("UPDATE knowledge SET body = ? WHERE id = ?")
            .bind(body)
            .bind(k)
            .execute(&pool)
            .await
            .unwrap();
        let out = ensure_task_set(&pool, &runner, "research", k)
            .await
            .unwrap();
        assert!(
            matches!(out, GenOutcome::Generated { candidates: 2 }),
            "{out:?}"
        );
        assert_eq!(runner.calls(), calls);
        assert_eq!(
            set_status(&pool, k).await.unwrap(),
            Some(SetStatus::Generated)
        );
        let statuses: Vec<(String, String)> =
            sets(&pool).await.into_iter().map(|s| (s.1, s.0)).collect();
        let current = principle_text_hash(&line_of(k, body));
        for (hash, status) in statuses {
            let expected = if hash == current {
                "generated"
            } else {
                "superseded"
            };
            assert_eq!(status, expected);
        }
        let live: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM area_exam_tasks WHERE retired_at IS NULL AND principle_hash = ?",
        )
        .bind(&current)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(live, 2);
        let stale: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM area_exam_tasks
             WHERE principle_hash <> ?
               AND (retired_at IS NULL OR retired_reason <> 'principle_changed')",
        )
        .bind(&current)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(stale, 0);
    }
}

#[tokio::test]
async fn set_status_is_none_without_a_set_and_follows_the_current_hash() {
    let (pool, k) = setup().await;
    assert_eq!(set_status(&pool, k).await.unwrap(), None);
    ensure_task_set(&pool, &generating(1), "research", k)
        .await
        .unwrap();
    assert_eq!(
        set_status(&pool, k).await.unwrap(),
        Some(SetStatus::Generated)
    );
    sqlx::query("UPDATE knowledge SET body = 'changed' WHERE id = ?")
        .bind(k)
        .execute(&pool)
        .await
        .unwrap();
    assert_eq!(set_status(&pool, k).await.unwrap(), None);
}

#[tokio::test]
async fn a_non_active_or_non_trial_principle_gets_no_set() {
    for change in [
        "UPDATE knowledge SET status = 'expired' WHERE id = ?",
        "UPDATE knowledge SET trial = 0 WHERE id = ?",
    ] {
        let (pool, k) = setup().await;
        sqlx::query(change)
            .bind(k)
            .execute(&pool)
            .await
            .unwrap();
        let runner = generating(12);
        let out = ensure_task_set(&pool, &runner, "research", k)
            .await
            .unwrap();
        assert!(matches!(out, GenOutcome::NotNeeded), "{out:?}");
        assert_eq!(runner.calls(), 0);
        assert!(sets(&pool).await.is_empty());
    }
}
