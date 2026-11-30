//! HTTP face of the tree journal: the log per tree and branch, the briefing and its snapshots, the
//! "Seen" mark and the trees overview.
//!
//! Routes (all GET unless noted):
//! - `/trees/{id}/journal?branch=<name>` -> `{ "tree_id", "branch": null | "<name>", "entries": [Entry] }`
//!   where `Entry` is `{ id, tree_job_id, branch, node_id, seq, at, kind, author, text, payload }`.
//! - `/journal/briefing` -> `{ "snapshot_id": 7, "briefing": <Briefing> }`, the briefing since the
//!   last visit (or the last 24 hours), stored as a snapshot. See `briefing` for the `Briefing` shape.
//! - `/journal/briefing/{id}` -> `{ "snapshot_id", "created_at", "briefing" }`, a stored snapshot as
//!   it was shown.
//! - POST `/journal/seen` with `{ "snapshot_id": 7 }` (optional) -> `{ "moved": true, "last_visit": "<rfc3339>" }`.
//!   The mark is the snapshot's window end, else now. The first Seen wins: a later one only moves
//!   the mark forward, never back, and `moved` says whether it did.
//! - `/journal/trees` -> `{ "trees": [Tree] }` with
//!   `Tree = { id, title, has_title, purpose, state, created_at, waiting: null | Waiting, cost, branches: [Branch] }`,
//!   `Waiting = { since, wait_secs, wait_human, why, decision_id, branch, what_to_do }`,
//!   `cost = { runs, usd, unmeasured_runs }` and
//!   `Branch = { name, state, node_id, purpose, what_it_did, what_changes_for_you, journal: [Entry], gates: [..] }`.
//!   The three sentences are owner-facing and null until the node closes. Trees shown are the open
//!   ones plus those finished in the last 7 days.

use axum::Json;
use axum::Router;
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::routing::{get, post};
use chrono::{Duration, Utc};
use serde::Deserialize;
use serde_json::{Value, json};
use sqlx::SqlitePool;

use super::briefing::{
    self, JobInfo, human_duration, load_jobs, open_decisions, shorten, wait_secs,
};
use super::{fmt_time, list_branch, list_tree, load_snapshot, mark_seen};
use crate::state::AppState;

/// How long a finished tree stays in the overview, in days.
const FINISHED_VISIBLE_DAYS: i64 = 7;

type Refusal = (StatusCode, Json<Value>);

fn refuse(status: StatusCode, message: impl Into<String>) -> Refusal {
    (status, Json(json!({ "error": message.into() })))
}

fn internal(error: impl std::fmt::Display) -> Refusal {
    refuse(StatusCode::INTERNAL_SERVER_ERROR, error.to_string())
}

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/trees/{id}/journal", get(get_tree_journal))
        .route("/journal/briefing", get(get_briefing))
        .route("/journal/briefing/{id}", get(get_briefing_snapshot))
        .route("/journal/seen", post(post_seen))
        .route("/journal/trees", get(get_journal_trees))
}

#[derive(Debug, Deserialize)]
struct JournalQuery {
    branch: Option<String>,
}

async fn tree_exists(pool: &SqlitePool, id: &str) -> Result<(), Refusal> {
    let found: Option<String> = sqlx::query_scalar("SELECT id FROM tree_jobs WHERE id = ?1")
        .bind(id)
        .fetch_optional(pool)
        .await
        .map_err(internal)?;
    found
        .map(|_| ())
        .ok_or_else(|| refuse(StatusCode::NOT_FOUND, format!("tree job {id} not found")))
}

/// Lists the journal of a tree, or of one branch with `?branch=`.
async fn get_tree_journal(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Query(query): Query<JournalQuery>,
) -> Result<Json<Value>, Refusal> {
    tree_exists(&state.pool, &id).await?;
    let entries = match query.branch.as_deref() {
        Some(branch) => list_branch(&state.pool, &id, branch).await,
        None => list_tree(&state.pool, &id).await,
    }
    .map_err(internal)?;
    Ok(Json(json!({
        "tree_id": id,
        "branch": query.branch,
        "entries": entries,
    })))
}

/// Shows the briefing since the last visit and stores it as a snapshot.
async fn get_briefing(State(state): State<AppState>) -> Result<Json<Value>, Refusal> {
    let (snapshot_id, body) = briefing::current(&state.pool, Utc::now())
        .await
        .map_err(internal)?;
    Ok(Json(
        json!({ "snapshot_id": snapshot_id, "briefing": body }),
    ))
}

/// Reopens a stored briefing snapshot as it was shown.
async fn get_briefing_snapshot(
    State(state): State<AppState>,
    Path(id): Path<i64>,
) -> Result<Json<Value>, Refusal> {
    let snapshot = load_snapshot(&state.pool, id)
        .await
        .map_err(internal)?
        .ok_or_else(|| refuse(StatusCode::NOT_FOUND, format!("snapshot {id} not found")))?;
    Ok(Json(json!({
        "snapshot_id": snapshot.id,
        "created_at": snapshot.created_at,
        "briefing": snapshot.body,
    })))
}

#[derive(Debug, Default, Deserialize)]
struct SeenBody {
    snapshot_id: Option<i64>,
}

/// Marks the briefing as seen, which sets the global last visit.
async fn post_seen(
    State(state): State<AppState>,
    body: Option<Json<SeenBody>>,
) -> Result<Json<Value>, Refusal> {
    let snapshot_id = body.and_then(|b| b.0.snapshot_id);
    let at = match snapshot_id {
        Some(id) => {
            load_snapshot(&state.pool, id)
                .await
                .map_err(internal)?
                .ok_or_else(|| refuse(StatusCode::NOT_FOUND, format!("snapshot {id} not found")))?
                .window_to
        }
        None => Utc::now(),
    };
    let moved = mark_seen(&state.pool, at).await.map_err(internal)?;
    let last = super::last_visit(&state.pool).await.map_err(internal)?;
    Ok(Json(json!({
        "moved": moved,
        "last_visit": last.map(fmt_time),
    })))
}

/// Gives the trees overview: title, state, who is waited on, cost and every branch.
async fn get_journal_trees(State(state): State<AppState>) -> Result<Json<Value>, Refusal> {
    let trees = overview(&state.pool, Utc::now()).await.map_err(internal)?;
    Ok(Json(json!({ "trees": trees })))
}

/// The overview JSON, split from the handler so a test can call it with a fixed clock.
pub(crate) async fn overview(
    pool: &SqlitePool,
    now: chrono::DateTime<Utc>,
) -> sqlx::Result<Vec<Value>> {
    let jobs = load_jobs(pool).await?;
    let decisions = open_decisions(pool).await?;
    let cutoff = now - Duration::days(FINISHED_VISIBLE_DAYS);
    let mut out = Vec::new();
    for job in &jobs {
        if job.is_finished() && !job.finished_at().is_some_and(|t| t >= cutoff) {
            continue;
        }
        out.push(tree_json(pool, job, &decisions, now).await?);
    }
    Ok(out)
}

async fn tree_json(
    pool: &SqlitePool,
    job: &JobInfo,
    decisions: &[briefing::OpenDecision],
    now: chrono::DateTime<Utc>,
) -> sqlx::Result<Value> {
    let (title, has_title) = job.title();
    let waiting = decisions
        .iter()
        .find(|d| d.tree_id == job.id)
        .filter(|_| !job.is_finished())
        .map(|d| {
            let secs = wait_secs(&d.at, now);
            json!({
                "since": d.at,
                "wait_secs": secs,
                "wait_human": human_duration(secs),
                "why": d.question,
                "decision_id": d.id,
                "branch": d.node_id.as_deref().and_then(|n| job.branch_of_node(n)),
                "what_to_do": format!("Answer: {}", shorten(&d.question, 120)),
            })
        });

    let cost: Option<(i64, Option<f64>, i64)> = sqlx::query_as(
        "SELECT runs, measured_usd, unmeasured_runs FROM tree_run_costs \
         WHERE root_id = (SELECT root_node_id FROM tree_jobs WHERE id = ?1)",
    )
    .bind(&job.id)
    .fetch_optional(pool)
    .await?;
    let (runs, usd, unmeasured) = cost.unwrap_or((0, None, 0));

    let mut branches = Vec::new();
    for (name, branch) in job.branches() {
        let node_id = branch.get("node_id").and_then(Value::as_str);
        let sentences: Option<(Option<String>, Option<String>, Option<String>)> = match node_id {
            Some(node) => sqlx::query_as(
                "SELECT purpose, what_it_did, what_changes_for_you FROM work_nodes WHERE id = ?1",
            )
            .bind(node)
            .fetch_optional(pool)
            .await?,
            None => None,
        };
        let (purpose, what_it_did, what_changes) = sentences.unwrap_or((None, None, None));
        branches.push(json!({
            "name": name,
            "state": branch.get("state").and_then(Value::as_str),
            "node_id": node_id,
            "purpose": purpose,
            "what_it_did": what_it_did,
            "what_changes_for_you": what_changes,
            "journal": list_branch(pool, &job.id, name).await?,
            "gates": branch.get("gates").cloned().unwrap_or_else(|| json!([])),
        }));
    }

    Ok(json!({
        "id": job.id,
        "title": title,
        "has_title": has_title,
        "purpose": job.purpose,
        "state": job.state,
        "created_at": job.created_at,
        "waiting": waiting,
        "cost": { "runs": runs, "usd": usd.unwrap_or(0.0), "unmeasured_runs": unmeasured },
        "branches": branches,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tree_journal::{Fact, Kind, append};

    #[tokio::test]
    async fn the_overview_lists_open_trees_with_wait_sentences_and_journal() {
        let pool = crate::testdb::fresh_pool().await;
        let manifest = json!({"branches": {"api": {"node_id": "n1", "state": "green", "gates": [{"status": "green"}]}}});
        sqlx::query(
            "INSERT INTO tree_jobs (id, root_node_id, goal, state, manifest, created_at, updated_at, title) \
             VALUES ('t1', 't1', 'g', 'running', ?1, '2026-11-27T00:00:00Z', '2026-11-27T00:00:00Z', 'Fix login')",
        )
        .bind(manifest.to_string())
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO tree_jobs (id, root_node_id, goal, state, manifest, created_at, updated_at) \
             VALUES ('old', 'old', 'g', 'finished', '{}', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')",
        )
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO decisions (id, tree_id, node_id, question, at, status) \
             VALUES ('d1', 't1', 'n1', 'Which way?', '2026-11-27T12:00:00Z', 'open')",
        )
        .execute(&pool)
        .await
        .unwrap();
        append(
            &pool,
            Fact {
                tree_job_id: "t1",
                branch: "api",
                node_id: Some("n1"),
                kind: Kind::Note,
                author: "n1",
                text: "hello",
                payload: None,
            },
        )
        .await
        .unwrap();
        let now = chrono::DateTime::parse_from_rfc3339("2026-11-28T12:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let trees = overview(&pool, now).await.unwrap();
        assert_eq!(trees.len(), 1);
        let t = &trees[0];
        assert_eq!(t["title"], "Fix login");
        assert_eq!(t["waiting"]["wait_secs"], 86_400);
        assert_eq!(t["waiting"]["branch"], "api");
        assert_eq!(t["branches"][0]["journal"][0]["text"], "hello");
        assert_eq!(t["branches"][0]["gates"][0]["status"], "green");
        assert_eq!(t["cost"]["runs"], 0);
    }
}
