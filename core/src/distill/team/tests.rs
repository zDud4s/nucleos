use sqlx::SqlitePool;

use super::*;

/// Inserts a team with its own director, one run in `state` (terminal states get `finished_at`) and one
/// item per `(ordinal, agent_id, area)`; the area lands in `agents.area`.
pub(super) async fn seed_run(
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
