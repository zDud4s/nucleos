//! Areas (`/areas`, `/agents/{id}/area`). Owner routes: in no `auth.rs` table, so default-deny
//! leaves them to Control/Admin, like `/knowledge`.

use axum::routing::put;

use super::*;

pub(super) fn routes() -> Router<AppState> {
    Router::new()
        .route("/areas", get(list_areas_route).post(create_area_route))
        .route("/areas/{slug}", get(get_area_route))
        .route("/agents/{id}/area", put(put_agent_area))
}

async fn list_areas_route(
    State(state): State<AppState>,
) -> Result<Json<Vec<crate::area::views::AreaSummary>>, StatusCode> {
    crate::area::views::summaries(&state.pool)
        .await
        .map(Json)
        .map_err(|error| {
            tracing::warn!(%error, "listing areas failed");
            StatusCode::INTERNAL_SERVER_ERROR
        })
}

#[derive(Deserialize)]
struct CreateAreaBody {
    name: String,
}

/// The owner makes an area by name. The slug is the normalised name; a name with no usable
/// slug is refused with 422. An area that already exists answers 200, a new one 201.
async fn create_area_route(
    State(state): State<AppState>,
    Json(body): Json<CreateAreaBody>,
) -> Result<(StatusCode, Json<serde_json::Value>), StatusCode> {
    let Some(slug) = crate::area::normalise_slug(&body.name) else {
        return Err(StatusCode::UNPROCESSABLE_ENTITY);
    };
    let display_name = body.name.trim().to_owned();
    // Uncancellable: the area row and its first study are one act. A client disconnect between the
    // insert and the enqueue would otherwise leave an area that never gets studied.
    uncancellable(async move {
        let created = {
            let mut connection = state.pool.acquire().await.map_err(|error| {
                tracing::warn!(%error, "creating an area failed");
                StatusCode::INTERNAL_SERVER_ERROR
            })?;
            crate::area::ensure_area_in(&mut connection, &slug, &display_name)
                .await
                .map_err(|error| {
                    tracing::warn!(%slug, %error, "creating an area failed");
                    StatusCode::INTERNAL_SERVER_ERROR
                })?
            // The connection drops here, before the enqueue takes its own.
        };
        let status = if created {
            // Best effort: the area exists either way.
            if let Err(error) =
                crate::area::study::enqueue_study(&state.pool, &slug, "new_area").await
            {
                tracing::warn!(%error, area = %slug, "could not queue the first study of a new area");
            }
            StatusCode::CREATED
        } else {
            StatusCode::OK
        };
        Ok((status, Json(serde_json::json!({ "slug": slug }))))
    })
    .await?
}

async fn get_area_route(
    State(state): State<AppState>,
    Path(slug): Path<String>,
) -> Result<Json<crate::area::views::AreaDetail>, StatusCode> {
    match crate::area::views::detail(&state.pool, &slug).await {
        Ok(Some(found)) => Ok(Json(found)),
        Ok(None) => Err(StatusCode::NOT_FOUND),
        Err(error) => {
            tracing::warn!(%slug, %error, "reading area failed");
            Err(StatusCode::INTERNAL_SERVER_ERROR)
        }
    }
}

#[derive(Deserialize)]
struct AreaBody {
    area: Option<String>,
}

async fn put_agent_area(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Json(body): Json<AreaBody>,
) -> StatusCode {
    match crate::area::set_agent_area(&state.pool, &id, body.area.as_deref()).await {
        Ok(()) => StatusCode::NO_CONTENT,
        Err(crate::area::SetAreaError::NoSuchAgent) => StatusCode::NOT_FOUND,
        Err(crate::area::SetAreaError::NoSuchArea) => StatusCode::UNPROCESSABLE_ENTITY,
        Err(crate::area::SetAreaError::Db(error)) => {
            tracing::warn!(agent_id = %id, %error, "setting the agent's area failed");
            StatusCode::INTERNAL_SERVER_ERROR
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use tower::ServiceExt;

    async fn post_area(state: &AppState, name: &str) -> StatusCode {
        let request = axum::http::Request::builder()
            .method("POST")
            .uri("/areas")
            .header("Authorization", "Bearer test-token")
            .header("Content-Type", "application/json")
            .body(Body::from(serde_json::json!({ "name": name }).to_string()))
            .unwrap();
        build_router(state.clone())
            .oneshot(request)
            .await
            .unwrap()
            .status()
    }

    async fn queued(state: &AppState, slug: &str) -> i64 {
        sqlx::query_scalar(
            "SELECT COUNT(*) FROM area_study_queue WHERE area = ? AND reason = 'new_area'",
        )
        .bind(slug)
        .fetch_one(&state.pool)
        .await
        .unwrap()
    }

    #[tokio::test]
    async fn a_new_area_queues_one_first_study_and_an_existing_one_queues_none() {
        let state = super::super::tests::test_state().await;
        assert_eq!(post_area(&state, "Data Science").await, StatusCode::CREATED);
        assert_eq!(queued(&state, "data-science").await, 1);
        assert_eq!(post_area(&state, "Data Science").await, StatusCode::OK);
        assert_eq!(queued(&state, "data-science").await, 1);
        let total: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM area_study_queue")
            .fetch_one(&state.pool)
            .await
            .unwrap();
        assert_eq!(total, 1);
    }
}

/// Two promises about stored data: a line the owner removes leaves the next specialist prompt, and
/// every measurement of the feature is a query over what is already recorded. The writers are the
/// real ones wherever one exists, so a changed note or column fails here.
#[cfg(test)]
mod measure_tests {
    use axum::body::Body;
    use axum::http::{Request, StatusCode};
    use sqlx::SqlitePool;
    use tower::ServiceExt;

    use super::super::{build_router, tests::test_state};
    use crate::area::admission::{Candidate, RejectReason, log_rejection, log_rejection_signed};
    use crate::area::block::{block_for_agent, build_block_with, record_shown};
    use crate::area::exam::{self, NewTask, TaskKind};
    use crate::state::AppState;

    async fn post(state: &AppState, uri: String, body: serde_json::Value) -> StatusCode {
        let request = Request::builder()
            .method("POST")
            .uri(uri)
            .header("Authorization", "Bearer test-token")
            .header("Content-Type", "application/json")
            .body(Body::from(body.to_string()))
            .unwrap();
        build_router(state.clone())
            .oneshot(request)
            .await
            .unwrap()
            .status()
    }

    async fn agent(pool: &SqlitePool, id: &str, area: &str) {
        sqlx::query(
            "INSERT INTO agents (id, name, speciality, prompt, engine, capabilities, source, area, created_at, updated_at)
             VALUES (?, ?, 's', 'p', NULL, '[]', 'user', ?, 't', 't')",
        )
        .bind(id)
        .bind(id)
        .bind(area)
        .execute(pool)
        .await
        .unwrap();
    }

    /// An active area principle; `source` is who proposed it.
    async fn principle(pool: &SqlitePool, area: &str, title: &str, trial: i64) -> i64 {
        sqlx::query(
            "INSERT INTO knowledge
               (layer, scope_kind, scope_id, source, kind, title, body, status, trial, created_at, trial_started_at, folder_id)
             VALUES ('procedural', 'area', ?, 'study', 'memory', ?, 'Check the exit code before reading output.',
                     'active', ?, '2026-11-01T00:00:00+00:00',
                     CASE WHEN ? = 1 THEN '2026-11-01T00:00:00+00:00' END,
                     (SELECT id FROM brain_folders WHERE kind = 'inbox'))",
        )
        .bind(area)
        .bind(title)
        .bind(trial)
        .bind(trial)
        .execute(pool)
        .await
        .unwrap()
        .last_insert_rowid()
    }

    async fn run(pool: &SqlitePool, prompt: &str, gate_output: Option<&str>) -> i64 {
        sqlx::query(
            "INSERT INTO runs (prompt, status, mode, gate_status, gate_output, created_at)
             VALUES (?, 'completed', 'worktree', ?, ?, '2026-12-01T00:00:00+00:00')",
        )
        .bind(prompt)
        .bind(gate_output.map(|_| "failed"))
        .bind(gate_output)
        .execute(pool)
        .await
        .unwrap()
        .last_insert_rowid()
    }

    async fn loadout(pool: &SqlitePool, run_id: i64, agent_id: &str) {
        sqlx::query(
            "INSERT INTO run_loadout (run_id, agent_id, tools, resolved_at) VALUES (?, ?, '[]', 't')",
        )
        .bind(run_id)
        .bind(agent_id)
        .execute(pool)
        .await
        .unwrap();
    }

    async fn count(pool: &SqlitePool, sql: &'static str) -> i64 {
        sqlx::query_scalar(sql).fetch_one(pool).await.unwrap()
    }

    #[tokio::test]
    async fn a_removed_permanent_line_is_not_in_the_next_specialist_prompt() {
        let state = test_state().await;
        agent(&state.pool, "a", "coding").await;
        let gone = principle(&state.pool, "coding", "Removed rule", 0).await;
        principle(&state.pool, "coding", "Kept rule", 0).await;
        let before = block_for_agent(&state.pool, "a", "task").await;
        assert!(before.text.contains("Removed rule"));

        let status = post(
            &state,
            format!("/knowledge/{gone}/revert"),
            serde_json::json!({ "note": "removed by the owner" }),
        )
        .await;
        assert_eq!(status, StatusCode::NO_CONTENT);

        let after = block_for_agent(&state.pool, "a", "task").await;
        assert!(!after.text.contains("Removed rule"), "{}", after.text);
        assert!(after.text.contains("Kept rule"));
        assert!(!after.shown_ids.contains(&gone));
    }

    #[tokio::test]
    async fn a_removed_trial_line_is_not_in_the_next_specialist_prompt() {
        let state = test_state().await;
        let gone = principle(&state.pool, "coding", "Trial rule", 1).await;
        let before = build_block_with(&state.pool, "coding", "task", true)
            .await
            .unwrap();
        assert!(before.text.contains("Trial rule"));

        let status = post(
            &state,
            format!("/knowledge/{gone}/retire-trial"),
            serde_json::json!({}),
        )
        .await;
        assert!(status.is_success(), "{status}");

        let after = build_block_with(&state.pool, "coding", "task", true)
            .await
            .unwrap();
        assert!(!after.text.contains("Trial rule"), "{}", after.text);
        assert!(after.shown_ids.is_empty());
    }

    #[tokio::test]
    async fn admitted_and_rejected_are_countable_by_reason_area_and_origin() {
        let pool = crate::testdb::fresh_pool().await;
        principle(&pool, "coding", "From a study", 1).await;
        let candidate = |title: &str| Candidate {
            title: title.to_owned(),
            body: "body".to_owned(),
            source_cite: None,
        };
        log_rejection(&pool, "coding", &candidate("one"), &RejectReason::TooLong)
            .await
            .unwrap();
        log_rejection_signed(
            &pool,
            "coding",
            &candidate("two"),
            &RejectReason::NotGeneral,
            Some("team:abc"),
        )
        .await
        .unwrap();

        // A rejection the error loop made carries its signature; a study's carries none.
        let rejected: Vec<(String, String, String, i64)> = sqlx::query_as(
            "SELECT k.scope_id,
                    CASE WHEN k.gate_signature IS NULL THEN 'study' ELSE 'error' END AS origin,
                    e.note, COUNT(*)
               FROM knowledge_events e JOIN knowledge k ON k.id = e.knowledge_id
              WHERE k.scope_kind = 'area' AND e.to_status = 'rejected' AND e.note LIKE 'admission: %'
              GROUP BY 1, 2, 3 ORDER BY 2",
        )
        .fetch_all(&pool)
        .await
        .unwrap();
        let row = |origin: &str, note: &str| {
            (
                "coding".to_owned(),
                origin.to_owned(),
                note.to_owned(),
                1_i64,
            )
        };
        assert_eq!(
            rejected,
            vec![
                row("error", "admission: not general"),
                row("study", "admission: too long"),
            ]
        );
        let admitted = count(
            &pool,
            "SELECT COUNT(*) FROM knowledge
              WHERE scope_kind = 'area' AND scope_id = 'coding'
                AND source <> 'admission' AND status <> 'rejected'",
        )
        .await;
        assert_eq!(admitted, 1);
    }

    #[tokio::test]
    async fn gain_per_principle_and_exam_runs_per_area_per_month_are_queryable() {
        let pool = crate::testdb::fresh_pool().await;
        let id = principle(&pool, "coding", "Examined", 1).await;
        for (condition, score, arm) in [("with", 1.0_f64, 1_i64), ("without", 0.25, 2)] {
            sqlx::query(
                "INSERT INTO area_exam_results (knowledge_id, task_id, round, condition, score, run_id, created_at, protocol_version, subject_agent_id, principle_knowledge_id, runner, model, prompt_hash, principle_hash, pair_seq, pair_order, arm_pos, seed, context_hash)
                 VALUES (?, 1, 1, ?, ?, ?, '2026-12-03T00:00:00+00:00', ?, 'subject', ?, 'runner', 'model', 'prompt', ?, 1, 'with_first', ?, 0, 'ctx')",
            )
            .bind(id)
            .bind(condition)
            .bind(score)
            .bind(arm)
            .bind(exam::EXAM_PROTOCOL_VERSION)
            .bind(id)
            .bind((condition == "with").then_some("hash"))
            .bind(arm)
            .execute(&pool)
            .await
            .unwrap();
        }

        let gain: f64 = sqlx::query_scalar(
            "SELECT AVG(w.score - o.score)
               FROM area_exam_results w
               JOIN area_exam_results o
                 ON o.knowledge_id = w.knowledge_id AND o.pair_seq = w.pair_seq
                AND o.condition = 'without'
              WHERE w.condition = 'with' AND w.knowledge_id = ?
                AND w.invalidated_at IS NULL AND o.invalidated_at IS NULL",
        )
        .bind(id)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(gain, 0.75);

        let monthly: Vec<(String, String, i64)> = sqlx::query_as(
            "SELECT k.scope_id, substr(r.created_at, 1, 7), COUNT(r.run_id)
               FROM area_exam_results r JOIN knowledge k ON k.id = r.knowledge_id
              GROUP BY 1, 2",
        )
        .fetch_all(&pool)
        .await
        .unwrap();
        assert_eq!(
            monthly,
            vec![("coding".to_owned(), "2026-12".to_owned(), 2)]
        );
    }

    #[tokio::test]
    async fn error_signature_repetition_is_derivable_from_stored_gate_output() {
        let pool = crate::testdb::fresh_pool().await;
        agent(&pool, "a", "coding").await;
        let output = "error[E0308]: mismatched types in the parser";
        for _ in 0..2 {
            let id = run(&pool, "p", Some(output)).await;
            loadout(&pool, id, "a").await;
        }

        let failures: Vec<(String, String)> = sqlx::query_as(
            "SELECT a.area, r.gate_output FROM runs r
               JOIN run_loadout l ON l.run_id = r.id JOIN agents a ON a.id = l.agent_id
              WHERE r.gate_status IN ('failed', 'errored') AND r.gate_output IS NOT NULL",
        )
        .fetch_all(&pool)
        .await
        .unwrap();
        let mut seen = std::collections::HashMap::new();
        for (area, text) in failures {
            let signature = crate::knowledge::failure_signature(&text).unwrap();
            *seen.entry((area, signature.fingerprint)).or_insert(0) += 1;
        }
        assert_eq!(seen.into_values().collect::<Vec<_>>(), vec![2]);
    }

    #[tokio::test]
    async fn promotion_by_exam_and_removal_by_the_owner_are_told_apart_by_their_events() {
        let state = test_state().await;
        let pool = &state.pool;
        let examined = principle(pool, "coding", "Promoted by exam", 1).await;
        let kept = principle(pool, "coding", "Kept by owner", 1).await;
        let trial = principle(pool, "coding", "Removed on trial", 1).await;
        let permanent = principle(pool, "coding", "Removed later", 0).await;
        // The note the exam writes on a promotion starts with this prefix.
        crate::knowledge::confirm_trial_noted(pool, examined, "exam: SPRT promote, 9 wins")
            .await
            .unwrap();
        let none = serde_json::json!({});
        let kept_uri = format!("/knowledge/{kept}/confirm-trial");
        assert!(post(&state, kept_uri, none.clone()).await.is_success());
        let trial_uri = format!("/knowledge/{trial}/retire-trial");
        assert!(post(&state, trial_uri, none).await.is_success());
        let permanent_uri = format!("/knowledge/{permanent}/revert");
        let note = serde_json::json!({ "note": "removed by the owner" });
        assert!(post(&state, permanent_uri, note).await.is_success());

        let by_exam = count(
            pool,
            "SELECT COUNT(*) FROM knowledge_events
              WHERE from_status = 'active' AND to_status = 'active' AND note LIKE 'exam: SPRT promote%'",
        )
        .await;
        assert_eq!(by_exam, 1);
        // Only the owner's route retires a trial row with 'rejected during trial'.
        let by_owner = count(
            pool,
            "SELECT COUNT(*) FROM knowledge_events
              WHERE to_status = 'reverted' AND note IN ('removed by the owner', 'rejected during trial')",
        )
        .await;
        assert_eq!(by_owner, 2);
    }

    #[tokio::test]
    async fn retirement_by_real_use_is_countable_from_its_event_note() {
        let pool = crate::testdb::fresh_pool().await;
        agent(&pool, "a", "coding").await;
        let output = "error[E0308]: mismatched types in the parser";
        let signature = crate::knowledge::failure_signature(output)
            .unwrap()
            .fingerprint;
        let permanent = principle(&pool, "coding", "Permanent", 0).await;
        let trial = principle(&pool, "coding", "On trial", 1).await;
        sqlx::query("UPDATE knowledge SET gate_signature = ?")
            .bind(&signature)
            .execute(&pool)
            .await
            .unwrap();
        for _ in 0..exam::REAL_USE_RECUR {
            let id = run(&pool, "p", Some(output)).await;
            loadout(&pool, id, "a").await;
            record_shown(&pool, id, &[permanent, trial]).await.unwrap();
        }

        exam::demote_by_real_use(&pool, "coding", chrono::Utc::now())
            .await
            .unwrap();

        let retired = count(
            &pool,
            "SELECT COUNT(*) FROM knowledge_events
              WHERE note LIKE 'real use: %' OR note LIKE 'trial: target failure kept recurring%'",
        )
        .await;
        assert_eq!(retired, 2);
    }

    #[tokio::test]
    async fn the_share_of_exam_tasks_retired_is_queryable_by_area() {
        let pool = crate::testdb::fresh_pool().await;
        let mut ids = Vec::new();
        for n in 0..2 {
            let task = NewTask {
                kind: TaskKind::Research,
                prompt: format!("question {n}"),
                answer_key: serde_json::json!({"answers": ["forty two"], "quote": "forty two"}),
                source_ref: None,
            };
            let id = exam::add_task(&pool, "coding", &task).await.unwrap();
            ids.push(id.expect("a mechanical key"));
        }
        exam::retire_task(&pool, ids[0], "calibration_out_of_band")
            .await
            .unwrap();

        let share: f64 = sqlx::query_scalar(
            "SELECT AVG(retired_at IS NOT NULL) FROM area_exam_tasks WHERE area = 'coding'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(share, 0.5);
    }

    #[tokio::test]
    async fn area_chars_per_prompt_and_shown_counts_come_from_the_stored_run() {
        let pool = crate::testdb::fresh_pool().await;
        agent(&pool, "a", "coding").await;
        let id = principle(&pool, "coding", "Stored", 0).await;
        let block = block_for_agent(&pool, "a", "task").await;
        // The launch stores the whole prompt, area block inside, and traces the shown rows.
        let prompt = format!(
            "own\n\n{}\n\nYou are working inside a department",
            block.text
        );
        let run_id = run(&pool, &prompt, None).await;
        record_shown(&pool, run_id, &block.shown_ids).await.unwrap();

        let chars: i64 = sqlx::query_scalar(
            "SELECT instr(tail, char(10, 10) || 'You are working inside a department') - 1
               FROM (SELECT substr(prompt, instr(prompt, 'Craft principles for your area (')) AS tail
                       FROM runs WHERE instr(prompt, 'Craft principles for your area (') > 0)",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(chars, block.text.chars().count() as i64);
        let shown: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM run_knowledge WHERE knowledge_id = ? AND shown = 1",
        )
        .bind(id)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(shown, 1);
    }
}
