use sqlx::SqlitePool;

use super::*;

/// Inserts a team with its own director, one run in `state` (terminal states get `finished_at`) and one
/// item per `(ordinal, agent_id, area)`; the area lands in `agents.area`.
pub(crate) async fn seed_run(
    pool: &SqlitePool,
    team_run_id: &str,
    state: &str,
    items: &[(i64, &str, Option<&str>)],
) {
    let now = "2026-01-01T00:00:00Z";
    let team_id = format!("team-{team_run_id}");
    let director = format!("director-{team_run_id}");
    insert_agent(pool, &director, None).await;
    sqlx::query(
        "INSERT INTO teams (id, name, mission, director_agent_id, max_rounds, max_parallel,
                            created_at, updated_at)
         VALUES (?, ?, 'm', ?, 3, 2, ?, ?)",
    )
    .bind(&team_id)
    .bind(&team_id)
    .bind(&director)
    .bind(now)
    .bind(now)
    .execute(pool)
    .await
    .unwrap();
    let finished = if crate::team::TERMINAL_STATES.contains(&state) {
        Some(now)
    } else {
        None
    };
    sqlx::query(
        "INSERT INTO team_runs (id, team_id, request, workspace, token, state, created_at,
                                updated_at, finished_at)
         VALUES (?, ?, 'req', '/tmp/ws', 'tok', ?, ?, ?, ?)",
    )
    .bind(team_run_id)
    .bind(&team_id)
    .bind(state)
    .bind(now)
    .bind(now)
    .bind(finished)
    .execute(pool)
    .await
    .unwrap();
    for (ordinal, agent_id, area) in items {
        insert_agent(pool, agent_id, *area).await;
        sqlx::query(
            "INSERT INTO team_items (team_run_id, ordinal, round, agent_id, description, state)
             VALUES (?, ?, 0, ?, 'work', 'done')",
        )
        .bind(team_run_id)
        .bind(ordinal)
        .bind(agent_id)
        .execute(pool)
        .await
        .unwrap();
    }
}

async fn insert_agent(pool: &SqlitePool, id: &str, area: Option<&str>) {
    sqlx::query(
        "INSERT OR IGNORE INTO agents
             (id, name, speciality, prompt, engine, model, capabilities, area, created_at, updated_at)
         VALUES (?, ?, 's', 'p', 'claude', NULL, '[]', ?, '2026-01-01T00:00:00Z',
                 '2026-01-01T00:00:00Z')",
    )
    .bind(id)
    .bind(id)
    .bind(area)
    .execute(pool)
    .await
    .unwrap();
}

pub(super) async fn seed_action(
    pool: &SqlitePool,
    team_run_id: &str,
    ordinal: Option<i64>,
    kind: &str,
    proposal_id: i64,
) {
    sqlx::query(
        "INSERT INTO team_actions (team_run_id, ordinal, kind, payload, why, proposal_id, state,
                                   created_at)
         VALUES (?, ?, ?, '{}', 'because', ?, 'pending', '2026-01-01T00:00:00Z')",
    )
    .bind(team_run_id)
    .bind(ordinal)
    .bind(kind)
    .bind(proposal_id)
    .execute(pool)
    .await
    .unwrap();
}

async fn set_run_state(pool: &SqlitePool, team_run_id: &str, state: &str) {
    sqlx::query("UPDATE team_runs SET state = ?, finished_at = ? WHERE id = ?")
        .bind(state)
        .bind(chrono::Utc::now().to_rfc3339())
        .bind(team_run_id)
        .execute(pool)
        .await
        .unwrap();
}

#[tokio::test]
async fn enqueue_team_end_writes_one_row_per_run_and_is_idempotent() {
    let pool = crate::testdb::fresh_pool().await;
    seed_run(&pool, "tr-1", "failed", &[(1, "coder-1", Some("coding"))]).await;
    seed_run(&pool, "tr-2", "failed", &[(1, "coder-1", Some("coding"))]).await;
    assert!(enqueue_team_end(&pool, "tr-1").await.unwrap());
    assert!(
        !enqueue_team_end(&pool, "tr-1").await.unwrap(),
        "second call is a no-op"
    );
    assert!(
        enqueue_team_end(&pool, "tr-2").await.unwrap(),
        "a second run is a second row"
    );
    let n: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM distill_queue WHERE cause='team_run_ended'")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(n, 2);
}

#[tokio::test]
async fn a_run_with_no_area_agent_enqueues_nothing() {
    let pool = crate::testdb::fresh_pool().await;
    seed_run(&pool, "tr-3", "failed", &[(1, "plain", None)]).await;
    assert!(!enqueue_team_end(&pool, "tr-3").await.unwrap());
}

#[tokio::test]
async fn a_refusal_after_the_run_ended_enqueues_a_late_row_but_not_while_live() {
    let pool = crate::testdb::fresh_pool().await;
    seed_run(&pool, "tr-4", "working", &[(1, "coder-1", Some("coding"))]).await;
    seed_action(&pool, "tr-4", Some(1), "send_email", 77).await;
    assert!(
        !enqueue_team_refusal(&pool, 77).await.unwrap(),
        "live run: finish will do it"
    );
    set_run_state(&pool, "tr-4", "failed").await;
    assert!(enqueue_team_end(&pool, "tr-4").await.unwrap());
    assert!(
        enqueue_team_refusal(&pool, 77).await.unwrap(),
        "late refusal needs its own row"
    );
    assert!(!enqueue_team_refusal(&pool, 77).await.unwrap());
}

fn occ(run: &str, agent: &str, area: &str, fp: &str, kind: OccurrenceKind) -> Occurrence {
    Occurrence {
        team_run_id: run.into(),
        agent_id: agent.into(),
        area: area.into(),
        fingerprint: fp.into(),
        headline: String::new(),
        kind,
        evidence_id: String::new(),
        excerpt: String::new(),
        target_signature: fp.into(),
    }
}

#[test]
fn two_equal_failures_in_one_run_count_once() {
    let o = [
        occ("r1", "a1", "coding", "F", OccurrenceKind::Failure),
        occ("r1", "a2", "coding", "F", OccurrenceKind::Failure),
    ];
    assert!(repeats(&o).is_empty());
}

#[test]
fn the_same_failure_in_two_runs_is_a_repeat_with_both_cases() {
    let o = [
        occ("r1", "a1", "coding", "F", OccurrenceKind::Failure),
        occ("r2", "a1", "coding", "F", OccurrenceKind::Failure),
    ];
    let r = repeats(&o);
    assert_eq!(r.len(), 1);
    assert_eq!(r[0].occurrences.len(), 2);
}

#[test]
fn one_refusal_and_one_failure_with_the_same_signature_in_two_runs_count_as_two() {
    let o = [
        occ("r1", "a1", "coding", "F", OccurrenceKind::Refusal),
        occ("r2", "a1", "coding", "F", OccurrenceKind::Failure),
    ];
    assert_eq!(repeats(&o).len(), 1);
}

#[test]
fn the_same_signature_in_two_different_areas_is_two_isolated_errors() {
    let o = [
        occ("r1", "a1", "coding", "F", OccurrenceKind::Failure),
        occ("r2", "b1", "review", "F", OccurrenceKind::Failure),
    ];
    assert!(repeats(&o).is_empty());
}

#[test]
fn an_isolated_error_yields_nothing() {
    assert!(repeats(&[occ("r1", "a1", "coding", "F", OccurrenceKind::Failure)]).is_empty());
}

async fn set_item_run(
    pool: &SqlitePool,
    team_run_id: &str,
    ordinal: i64,
    status: &str,
    stderr: &str,
) {
    let id: i64 = sqlx::query_scalar(
        "INSERT INTO runs (prompt, status, created_at, stdout, stderr)
         VALUES ('p', ?, '2026-11-20T00:00:00+00:00', '', ?) RETURNING id",
    )
    .bind(status)
    .bind(stderr)
    .fetch_one(pool)
    .await
    .unwrap();
    sqlx::query(
        "UPDATE team_items SET state = 'failed', run_id = ? WHERE team_run_id = ? AND ordinal = ?",
    )
    .bind(id)
    .bind(team_run_id)
    .bind(ordinal)
    .execute(pool)
    .await
    .unwrap();
}

async fn reject_action(
    pool: &SqlitePool,
    team_run_id: &str,
    ordinal: Option<i64>,
    kind: &str,
    n: i64,
) {
    seed_action(pool, team_run_id, ordinal, kind, n).await;
    sqlx::query(
        "UPDATE team_actions SET state = 'failed', error = 'rejected' WHERE proposal_id = ?",
    )
    .bind(n)
    .execute(pool)
    .await
    .unwrap();
}

async fn finish_at(pool: &SqlitePool, team_run_id: &str, at: chrono::DateTime<chrono::Utc>) {
    sqlx::query("UPDATE team_runs SET finished_at = ? WHERE id = ?")
        .bind(at.to_rfc3339())
        .bind(team_run_id)
        .execute(pool)
        .await
        .unwrap();
}

#[tokio::test]
async fn gather_reads_failed_items_and_refusals_but_not_cancelled_runs_or_director_actions() {
    let pool = crate::testdb::fresh_pool().await;
    let now = chrono::Utc::now();
    seed_run(
        &pool,
        "r1",
        "failed",
        &[
            (1, "c1", Some("coding")),
            (2, "c2", Some("coding")),
            (3, "n1", None),
        ],
    )
    .await;
    finish_at(&pool, "r1", now).await;
    set_item_run(&pool, "r1", 1, "failed", "error: boom in run-12").await;
    set_item_run(&pool, "r1", 2, "cancelled", "error: killed").await;
    set_item_run(&pool, "r1", 3, "failed", "error: no area").await;
    reject_action(&pool, "r1", Some(1), "send_email", 1).await;
    reject_action(&pool, "r1", None, "send_email", 2).await;

    seed_run(&pool, "r0", "failed", &[(1, "c3", Some("coding"))]).await;
    finish_at(&pool, "r0", now - chrono::Duration::days(100)).await;
    set_item_run(&pool, "r0", 1, "failed", "error: boom in run-12").await;

    let got = gather_occurrences(&pool, now).await.unwrap();
    assert_eq!(got.len(), 2, "{got:?}");
    assert!(
        got.iter()
            .all(|o| o.area == "coding" && o.team_run_id == "r1")
    );
    let refusal = got
        .iter()
        .find(|o| o.kind == OccurrenceKind::Refusal)
        .unwrap();
    assert_eq!(
        refusal.fingerprint,
        crate::knowledge::failure_signature(&refusal_text("send_email"))
            .unwrap()
            .fingerprint
    );
    assert_eq!(refusal.target_signature, "refused:send_email");
    assert!(got.iter().any(|o| o.kind == OccurrenceKind::Failure));
}

fn api_error_stdout(status: &str) -> String {
    format!(
        "{{\"type\":\"system\",\"subtype\":\"init\",\"session_id\":\"s\"}}\n\
         {{\"type\":\"result\",\"subtype\":\"success\",\"is_error\":true,\
         \"terminal_reason\":\"api_error\",\"api_error_status\":{status},\
         \"result\":\"API Error\"}}"
    )
}

#[tokio::test]
async fn an_infra_failure_is_not_an_occurrence() {
    let pool = crate::testdb::fresh_pool().await;
    let now = chrono::Utc::now();
    for (run, status) in [("r1", "429"), ("r2", "503"), ("r3", "400")] {
        seed_run(&pool, run, "failed", &[(1, "c1", Some("coding"))]).await;
        finish_at(&pool, run, now).await;
        set_item_run(&pool, run, 1, "failed", "error: boom in run-12").await;
        sqlx::query(
            "UPDATE runs SET stdout = ? WHERE id = (SELECT run_id FROM team_items
                                                     WHERE team_run_id = ? AND ordinal = 1)",
        )
        .bind(api_error_stdout(status))
        .bind(run)
        .execute(&pool)
        .await
        .unwrap();
    }
    let got = gather_occurrences(&pool, now).await.unwrap();
    // The rate limit and the 5xx are the platform's; the 400 is the request's own, so it counts.
    assert_eq!(got.len(), 1, "{got:?}");
    assert_eq!(got[0].team_run_id, "r3");
}

#[tokio::test]
async fn the_failure_scan_is_bounded_to_the_most_recent_items() {
    let pool = crate::testdb::fresh_pool().await;
    let now = chrono::Utc::now();
    let total = MAX_FAILED_ITEMS + 5;
    for n in 0..total {
        let run = format!("r{n}");
        seed_run(
            &pool,
            &run,
            "failed",
            &[(1, &format!("c{n}"), Some("coding"))],
        )
        .await;
        finish_at(&pool, &run, now - chrono::Duration::minutes(n)).await;
        set_item_run(&pool, &run, 1, "failed", "error: boom in run-12").await;
    }
    let got = gather_occurrences(&pool, now).await.unwrap();
    assert_eq!(got.len() as i64, MAX_FAILED_ITEMS);
    assert!(
        got.iter().any(|o| o.team_run_id == "r0"),
        "the most recent run is kept"
    );
    assert!(
        got.iter()
            .all(|o| o.team_run_id != format!("r{}", total - 1)),
        "the oldest run is dropped"
    );
}

#[test]
fn a_group_mixing_refusals_and_failures_targets_the_failure_fingerprint() {
    let mut refusal = occ("r1", "a1", "coding", "F", OccurrenceKind::Refusal);
    refusal.target_signature = "refused:send_email".into();
    let failure = occ("r2", "a1", "coding", "F", OccurrenceKind::Failure);
    let r = repeats(&[refusal.clone(), failure]);
    assert_eq!(
        r[0].target_signature, "F",
        "only a fingerprint can be matched by real use"
    );
    let mut second = refusal.clone();
    second.team_run_id = "r3".into();
    let r = repeats(&[refusal, second]);
    assert_eq!(r[0].target_signature, "refused:send_email");
}

// ---- generalise, classify, admit, write ----

use chrono::Utc;

use crate::map::intent::Extractor;

const GENERAL: &str = r#"[{"layer":"procedural","title":"Read the failing assertion before editing","body":"When a test fails, read the assertion and the value it compared before changing code; fix the cause, not the symptom.","files":[]}]"#;
const PROJECT_FACT: &str = r#"[{"layer":"semantic","title":"Project X keeps sessions in Redis","body":"The project X keeps sessions in Redis at src/session/store.ts.","files":["src/session/store.ts"]}]"#;

fn answering(stdout: &str) -> crate::execution::runner::FakeCommandRunner {
    crate::execution::runner::FakeCommandRunner {
        canned: std::sync::Mutex::new(Some(crate::execution::runner::RunOutcome {
            exit_code: 0,
            stdout: stdout.to_owned(),
            stderr: String::new(),
            session_id: None,
            cost_usd: None,
            input_tokens: None,
            output_tokens: None,
            cache_read_tokens: None,
            cache_creation_tokens: None,
            num_turns: None,
            compacted: false,
            model_requested: false,
        })),
        ..Default::default()
    }
}

/// A finished team run whose one item (ordinal 1) of `agent` in `area` failed with `stderr`.
async fn seed_failed_item(pool: &SqlitePool, run: &str, agent: &str, area: &str, stderr: &str) {
    seed_run(pool, run, "failed", &[(1, agent, Some(area))]).await;
    finish_at(pool, run, Utc::now()).await;
    set_item_run(pool, run, 1, "failed", stderr).await;
}

async fn area_rows(pool: &SqlitePool) -> i64 {
    sqlx::query_scalar("SELECT COUNT(*) FROM knowledge WHERE scope_kind='area'")
        .fetch_one(pool)
        .await
        .unwrap()
}

#[tokio::test]
async fn two_equal_failures_in_two_runs_make_one_candidate_with_two_evidence_cases() {
    let pool = crate::testdb::fresh_pool().await;
    seed_failed_item(
        &pool,
        "tr-1",
        "coder-1",
        "coding",
        "error: assertion failed in run-3",
    )
    .await;
    seed_failed_item(
        &pool,
        "tr-2",
        "coder-1",
        "coding",
        "error: assertion failed in run-5",
    )
    .await;
    let planned = plan_candidates(
        &pool,
        Extractor::Cli(&answering(GENERAL)),
        "tr-2",
        Utc::now(),
    )
    .await
    .unwrap();
    assert_eq!(planned.len(), 1);
    let ev: Vec<serde_json::Value> = serde_json::from_str(&planned[0].1.evidence).unwrap();
    assert_eq!(ev.iter().filter(|e| e["t"] == "run").count(), 2);
    assert_eq!(ev.iter().filter(|e| e["t"] == "team_run").count(), 2);
    assert_eq!(planned[0].0, "coding");
}

#[tokio::test]
async fn a_single_failure_makes_no_candidate_and_never_asks_the_model() {
    let pool = crate::testdb::fresh_pool().await;
    seed_failed_item(&pool, "tr-1", "coder-1", "coding", "error: boom in run-12").await;
    let runner = answering(GENERAL);
    let planned = plan_candidates(&pool, Extractor::Cli(&runner), "tr-1", Utc::now())
        .await
        .unwrap();
    assert!(planned.is_empty());
    assert!(
        runner.canned.lock().unwrap().is_some(),
        "the canned answer was never consumed: no model call"
    );
}

#[tokio::test]
async fn a_project_fact_generalisation_is_not_written_to_the_area_and_routes_to_its_project() {
    let pool = crate::testdb::fresh_pool().await;
    seed_failed_item(&pool, "tr-1", "coder-1", "coding", "error: boom in run-12").await;
    seed_failed_item(&pool, "tr-2", "coder-1", "coding", "error: boom in run-34").await;
    let planned = plan_candidates(
        &pool,
        Extractor::Cli(&answering(PROJECT_FACT)),
        "tr-2",
        Utc::now(),
    )
    .await
    .unwrap();
    assert_eq!(planned.len(), 1);
    assert_eq!(planned[0].1.disposition, Disposition::ProjectFact);
    assert_eq!(planned[0].1.project, None, "no run had a project");
    let rows = vec![(planned[0].0.clone(), planned[0].1.clone(), Verdict::Admit)];
    assert_eq!(write_admitted(&pool, rows).await.unwrap(), 0);
    assert_eq!(area_rows(&pool).await, 0);
    let all: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM knowledge")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(all, 0, "without a project the fact is dropped");

    sqlx::query("UPDATE runs SET project_id = 'proj-a'")
        .execute(&pool)
        .await
        .unwrap();
    let again = plan_candidates(
        &pool,
        Extractor::Cli(&answering(PROJECT_FACT)),
        "tr-2",
        Utc::now(),
    )
    .await
    .unwrap();
    assert_eq!(again[0].1.project.as_deref(), Some("proj-a"));
    let rows = vec![(again[0].0.clone(), again[0].1.clone(), Verdict::Admit)];
    assert_eq!(write_admitted(&pool, rows).await.unwrap(), 0);
    let project_rows: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM knowledge WHERE scope_kind='project' AND scope_id='proj-a' AND trial=1",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(project_rows, 1);
    assert_eq!(area_rows(&pool).await, 0);
}

fn lesson(title: &str, body: &str, files: &[&str]) -> Lesson {
    Lesson {
        layer: crate::knowledge::Layer::Procedural,
        title: title.into(),
        body: body.into(),
        owner: false,
        files: files.iter().map(|f| f.to_string()).collect(),
    }
}

#[test]
fn classify_marks_files_paths_and_versions_as_project_facts_and_a_plain_rule_as_a_candidate() {
    let none: [String; 0] = [];
    let plain = lesson(
        "Read first",
        "Read the assertion before editing code; fix the cause.",
        &[],
    );
    assert_eq!(classify(&plain, &none), Disposition::Candidate);
    let with_file = lesson(
        "Read first",
        "Read the assertion before editing.",
        &["a.rs"],
    );
    assert_eq!(classify(&with_file, &none), Disposition::ProjectFact);
    let versioned = lesson(
        "Pin it",
        "Keep the lock file in sync with tokio 1.38.2.",
        &[],
    );
    assert_eq!(classify(&versioned, &none), Disposition::ProjectFact);
    let named = lesson(
        "Use acme",
        "Never call the acme service without a timeout.",
        &[],
    );
    assert_eq!(
        classify(&named, &["acme".to_owned()]),
        Disposition::ProjectFact
    );
    assert_eq!(
        classify(&lesson(" ", "x", &[]), &none),
        Disposition::Nothing
    );
}

async fn plan_one_failure_repeat(pool: &SqlitePool) -> Proposed {
    seed_failed_item(
        pool,
        "tr-1",
        "coder-1",
        "coding",
        "error: assertion failed in run-3",
    )
    .await;
    seed_failed_item(
        pool,
        "tr-2",
        "coder-1",
        "coding",
        "error: assertion failed in run-5",
    )
    .await;
    let mut planned = plan_candidates(
        pool,
        Extractor::Cli(&answering(GENERAL)),
        "tr-2",
        Utc::now(),
    )
    .await
    .unwrap();
    planned.remove(0).1
}

#[tokio::test]
async fn write_admitted_writes_trial_rows_in_scope_area_with_the_fingerprint_and_skips_rejected() {
    use crate::area::admission::RejectReason;
    let pool = crate::testdb::fresh_pool().await;
    let first = plan_one_failure_repeat(&pool).await;
    let mut second = first.clone();
    second.candidate.title = "Another rule".into();
    let fp = first.repeat.fingerprint.clone();
    let n = write_admitted(
        &pool,
        vec![
            ("coding".into(), first, Verdict::Admit),
            (
                "coding".into(),
                second,
                Verdict::Reject(RejectReason::NotGeneral),
            ),
        ],
    )
    .await
    .unwrap();
    assert_eq!(n, 1);
    let (scope_kind, scope_id, trial, status, source, cause, fingerprint, gate): (
        String,
        String,
        i64,
        String,
        String,
        String,
        String,
        Option<String>,
    ) = sqlx::query_as(
        "SELECT scope_kind, scope_id, trial, status, source, distill_cause, fingerprint,
                gate_signature
           FROM knowledge",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(
        (
            scope_kind.as_str(),
            scope_id.as_str(),
            trial,
            status.as_str()
        ),
        ("area", "coding", 1, "active")
    );
    assert_eq!(
        (source.as_str(), cause.as_str()),
        ("distiller", "team_run_ended")
    );
    assert_eq!(fingerprint, format!("team:{fp}"));
    assert_eq!(
        gate.as_deref(),
        Some(fp.as_str()),
        "real use matches on the failure fingerprint"
    );
    let events: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM knowledge_events WHERE note = 'created'")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(events, 1);
}

#[tokio::test]
async fn a_refusal_repeat_is_written_with_the_refused_kind_as_its_gate_signature() {
    let pool = crate::testdb::fresh_pool().await;
    for (i, run) in ["tr-1", "tr-2"].into_iter().enumerate() {
        seed_run(&pool, run, "failed", &[(1, "coder-1", Some("coding"))]).await;
        finish_at(&pool, run, Utc::now()).await;
        reject_action(&pool, run, Some(1), "send_email", 10 + i as i64).await;
    }
    let mut planned = plan_candidates(
        &pool,
        Extractor::Cli(&answering(GENERAL)),
        "tr-2",
        Utc::now(),
    )
    .await
    .unwrap();
    assert_eq!(planned.len(), 1);
    let (area, p) = planned.remove(0);
    let ev: Vec<serde_json::Value> = serde_json::from_str(&p.evidence).unwrap();
    assert_eq!(ev.iter().filter(|e| e["t"] == "team_action").count(), 2);
    assert_eq!(
        write_admitted(&pool, vec![(area, p, Verdict::Admit)])
            .await
            .unwrap(),
        1
    );
    let gate: Option<String> = sqlx::query_scalar("SELECT gate_signature FROM knowledge")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(gate.as_deref(), Some("refused:send_email"));
}

#[tokio::test]
async fn a_signature_already_in_the_area_library_is_not_proposed_again() {
    let pool = crate::testdb::fresh_pool().await;
    let p = plan_one_failure_repeat(&pool).await;
    assert_eq!(
        write_admitted(&pool, vec![("coding".into(), p, Verdict::Admit)])
            .await
            .unwrap(),
        1
    );
    seed_failed_item(
        &pool,
        "tr-3",
        "coder-1",
        "coding",
        "error: assertion failed left 7 right 8",
    )
    .await;
    let runner = answering(GENERAL);
    let again = plan_candidates(&pool, Extractor::Cli(&runner), "tr-3", Utc::now())
        .await
        .unwrap();
    assert!(again.is_empty());
    assert!(
        runner.canned.lock().unwrap().is_some(),
        "no model call for a known signature"
    );
}

#[tokio::test]
async fn a_whole_team_error_with_no_area_agent_writes_nothing() {
    let pool = crate::testdb::fresh_pool().await;
    for run in ["tr-1", "tr-2"] {
        seed_run(&pool, run, "failed", &[(1, "plain", None)]).await;
        finish_at(&pool, run, Utc::now()).await;
        set_item_run(&pool, run, 1, "failed", "error: boom in run-12").await;
    }
    let planned = plan_candidates(
        &pool,
        Extractor::Cli(&answering(GENERAL)),
        "tr-2",
        Utc::now(),
    )
    .await
    .unwrap();
    assert!(planned.is_empty());
    assert_eq!(area_rows(&pool).await, 0);
}

#[tokio::test]
async fn claim_team_end_takes_team_rows_only_and_claim_next_leaves_them() {
    let pool = crate::testdb::fresh_pool().await;
    sqlx::query(
        "INSERT INTO distill_queue (cause, project_id, job_id, status, attempts, created_at)
         VALUES ('job_landed', 'p', 1, 'pending', 0, '2026-01-01T00:00:00Z')",
    )
    .execute(&pool)
    .await
    .unwrap();
    seed_run(&pool, "tr-1", "failed", &[(1, "coder-1", Some("coding"))]).await;
    assert!(enqueue_team_end(&pool, "tr-1").await.unwrap());
    let now = Utc::now();
    let team = crate::distill::claim_team_end(&pool, now)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(team.team_run_id.as_deref(), Some("tr-1"));
    assert!(
        crate::distill::claim_team_end(&pool, now)
            .await
            .unwrap()
            .is_none()
    );
    let job = crate::distill::claim_next(&pool, now)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(job.cause, "job_landed");
}

async fn seed_two_run_repeat(pool: &SqlitePool) {
    seed_failed_item(
        pool,
        "tr-1",
        "coder-1",
        "coding",
        "error: assertion failed in run-3",
    )
    .await;
    seed_failed_item(
        pool,
        "tr-2",
        "coder-1",
        "coding",
        "error: assertion failed in run-5",
    )
    .await;
}

async fn skip_markers(pool: &SqlitePool) -> Vec<(String, Option<String>, Option<String>)> {
    sqlx::query_as(
        "SELECT status, fingerprint, gate_signature FROM knowledge
          WHERE source = 'admission' AND scope_kind = 'area' AND scope_id = 'coding'",
    )
    .fetch_all(pool)
    .await
    .unwrap()
}

#[tokio::test]
async fn an_empty_generalisation_leaves_a_marker_so_the_repeat_is_not_asked_again() {
    let pool = crate::testdb::fresh_pool().await;
    seed_two_run_repeat(&pool).await;
    let planned = plan_candidates(&pool, Extractor::Cli(&answering("[]")), "tr-2", Utc::now())
        .await
        .unwrap();
    assert!(planned.is_empty());
    let markers = skip_markers(&pool).await;
    assert_eq!(markers.len(), 1);
    assert_eq!(markers[0].0, "rejected");
    assert_eq!(markers[0].1, None);
    assert!(markers[0].2.as_deref().unwrap().starts_with("team:"));

    let runner = answering(GENERAL);
    let again = plan_candidates(&pool, Extractor::Cli(&runner), "tr-2", Utc::now())
        .await
        .unwrap();
    assert!(again.is_empty());
    assert!(
        runner.canned.lock().unwrap().is_some(),
        "no model call for a marked repeat"
    );
    assert_eq!(skip_markers(&pool).await.len(), 1);
}

#[tokio::test]
async fn an_unreadable_answer_skips_that_repeat_with_a_marker_instead_of_failing_the_row() {
    let pool = crate::testdb::fresh_pool().await;
    seed_two_run_repeat(&pool).await;
    let planned = plan_candidates(
        &pool,
        Extractor::Cli(&answering("this is not json at all")),
        "tr-2",
        Utc::now(),
    )
    .await
    .expect("a bad answer is not a row error");
    assert!(planned.is_empty());
    assert_eq!(skip_markers(&pool).await.len(), 1);
    let runner = answering(GENERAL);
    assert!(
        plan_candidates(&pool, Extractor::Cli(&runner), "tr-2", Utc::now())
            .await
            .unwrap()
            .is_empty()
    );
    assert!(runner.canned.lock().unwrap().is_some());
}

#[tokio::test]
async fn a_rejected_team_candidate_carries_the_signature_and_is_not_proposed_again() {
    use crate::area::admission::{RejectReason, log_rejection_signed};
    let pool = crate::testdb::fresh_pool().await;
    let p = plan_one_failure_repeat(&pool).await;
    let signature = format!("team:{}", p.repeat.fingerprint);
    log_rejection_signed(
        &pool,
        "coding",
        &p.candidate,
        &RejectReason::JudgeRejected("vague".into()),
        Some(&signature),
    )
    .await
    .unwrap();
    let markers = skip_markers(&pool).await;
    assert_eq!(markers.len(), 1);
    assert_eq!(markers[0].2.as_deref(), Some(signature.as_str()));
    let runner = answering(GENERAL);
    let again = plan_candidates(&pool, Extractor::Cli(&runner), "tr-2", Utc::now())
        .await
        .unwrap();
    assert!(again.is_empty());
    assert!(runner.canned.lock().unwrap().is_some());
}

#[tokio::test]
async fn a_row_with_less_than_two_calls_of_budget_asks_nothing_and_reports_over_budget() {
    let pool = crate::testdb::fresh_pool().await;
    seed_two_run_repeat(&pool).await;
    let runner = answering(GENERAL);
    let result = plan_within(&pool, Extractor::Cli(&runner), "tr-2", Utc::now(), 0).await;
    assert!(matches!(result, Err(TeamError::OverBudget)));
    assert!(runner.canned.lock().unwrap().is_some());

    let (planned, calls) = plan_within(&pool, Extractor::Cli(&runner), "tr-2", Utc::now(), 1)
        .await
        .unwrap();
    assert_eq!((planned.len(), calls), (1, 1));
}

#[tokio::test]
async fn two_actions_refused_by_the_owner_in_two_runs_are_a_repeat() {
    let pool = crate::testdb::fresh_pool().await;
    for (run, proposal) in [("tr-1", 31), ("tr-2", 32)] {
        seed_run(&pool, run, "done", &[(1, "coder-1", Some("coding"))]).await;
        finish_at(&pool, run, Utc::now()).await;
        seed_action(&pool, run, Some(1), "send_email", proposal).await;
        crate::team::refuse_action(&pool, proposal).await.unwrap();
    }
    let got = repeats(&gather_occurrences(&pool, Utc::now()).await.unwrap());
    assert_eq!(got.len(), 1);
    assert_eq!(got[0].occurrences.len(), 2);
}

#[tokio::test]
async fn evidence_is_capped_at_twenty_and_keeps_the_newest_cases() {
    let pool = crate::testdb::fresh_pool().await;
    let now = Utc::now();
    for n in 0..25 {
        let run = format!("tr-{n}");
        let agent = format!("c{n}");
        seed_run(&pool, &run, "failed", &[(1, &agent, Some("coding"))]).await;
        finish_at(&pool, &run, now - chrono::Duration::minutes(n)).await;
        set_item_run(&pool, &run, 1, "failed", "error: boom in run-12").await;
    }
    let got = repeats(&gather_occurrences(&pool, now).await.unwrap());
    let evidence: Vec<serde_json::Value> = serde_json::from_str(&evidence_of(&got[0])).unwrap();
    assert_eq!(evidence.len(), 20);
    assert!(evidence.iter().all(|e| e["t"] == "run"));
    let newest: i64 =
        sqlx::query_scalar("SELECT run_id FROM team_items WHERE team_run_id = 'tr-0'")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert!(evidence.iter().any(|e| e["id"] == newest));
}

#[tokio::test]
async fn project_x_stores_sessions_in_y_is_rejected_from_the_area_and_goes_to_project_memory() {
    let pool = crate::testdb::fresh_pool().await;
    sqlx::query("INSERT INTO autopilot_state (project_id, mode) VALUES ('acme-billing', 'off')")
        .execute(&pool)
        .await
        .unwrap();
    seed_two_run_repeat(&pool).await;
    sqlx::query("UPDATE runs SET project_id = 'acme-billing'")
        .execute(&pool)
        .await
        .unwrap();
    // No files and no path: the project's name alone makes it a project fact.
    let fact = r#"[{"layer":"semantic","title":"Where sessions live","body":"The project acme-billing stores sessions in Redis.","files":[]}]"#;
    let planned = plan_candidates(&pool, Extractor::Cli(&answering(fact)), "tr-2", Utc::now())
        .await
        .unwrap();
    assert_eq!(planned[0].1.disposition, Disposition::ProjectFact);
    let rows = vec![(planned[0].0.clone(), planned[0].1.clone(), Verdict::Admit)];
    assert_eq!(write_admitted(&pool, rows).await.unwrap(), 0);
    reject_project_facts(&pool, &planned).await.unwrap();

    let area: Vec<String> =
        sqlx::query_scalar("SELECT status FROM knowledge WHERE scope_kind = 'area'")
            .fetch_all(&pool)
            .await
            .unwrap();
    assert_eq!(area, ["rejected"]);
    let project: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM knowledge WHERE scope_kind = 'project' AND scope_id = 'acme-billing'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(project, 1);
}
