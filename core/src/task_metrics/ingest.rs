//! Ingestion of task metrics from what the daemon already records: tree jobs (request), landed
//! specs (integration), the tree's run telemetry (tokens, cost) and the owner's prompts (devtime
//! turns, or prompt text handed in by a hook). Every step is idempotent.

use chrono::{DateTime, Utc};
use sqlx::SqlitePool;

use super::model::{InterventionKind, InterventionVocab, SizeClass, classify_prompt};
use crate::tree_cost::ledger::tree_cost;

/// The size of the project's memory against its budget at one moment, in tokens.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MemorySnapshot {
    pub tokens: i64,
    pub budget: i64,
}

impl MemorySnapshot {
    pub fn in_budget(self) -> bool {
        self.tokens <= self.budget
    }
}

fn parse_ts(value: &str) -> Option<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(value)
        .ok()
        .map(|dt| dt.with_timezone(&Utc))
}

/// Writes (or refreshes) one task row per tree job of `project_id`. The request is the job's
/// creation; the integration is the landing of a spec built by the job (`specs.landed_at`). The
/// memory flag is taken from `memory` once, when the task is first seen integrated, and never
/// rewritten after. Returns the number of tasks written.
pub async fn ingest_trees(
    pool: &SqlitePool,
    project_id: &str,
    memory: Option<MemorySnapshot>,
    now: DateTime<Utc>,
) -> sqlx::Result<usize> {
    let jobs: Vec<(String, String, String, String)> = sqlx::query_as(
        "SELECT id, root_node_id, goal, created_at FROM tree_jobs WHERE project_id = ?",
    )
    .bind(project_id)
    .fetch_all(pool)
    .await?;
    let stamp = now.to_rfc3339();
    for (job_id, root_id, goal, created_at) in &jobs {
        let integrated_at: Option<String> = sqlx::query_scalar(
            "SELECT MIN(landed_at) FROM specs WHERE tree_id = ? AND landed_at IS NOT NULL",
        )
        .bind(job_id)
        .fetch_one(pool)
        .await?;
        let leaves: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM work_nodes WHERE root_id = ? AND kind = 'leaf'",
        )
        .bind(root_id)
        .fetch_one(pool)
        .await?;
        let cost = tree_cost(pool, root_id, now).await?;
        let tokens = cost.input_tokens
            + cost.output_tokens
            + cost.cache_read_tokens
            + cost.cache_creation_tokens;
        let memory_flag = integrated_at
            .as_ref()
            .and(memory)
            .map(|snapshot| i64::from(snapshot.in_budget()));
        sqlx::query(
            "INSERT INTO task_metrics (id, project_id, root_id, source, title, size_class, requested_at, \
                integrated_at, tokens, cost_usd, memory_in_budget, created_at, updated_at) \
             VALUES (?, ?, ?, 'tree', ?, ?, ?, ?, ?, ?, ?, ?, ?) \
             ON CONFLICT(id) DO UPDATE SET \
                title = excluded.title, size_class = excluded.size_class, \
                integrated_at = COALESCE(task_metrics.integrated_at, excluded.integrated_at), \
                tokens = excluded.tokens, cost_usd = excluded.cost_usd, \
                memory_in_budget = COALESCE(task_metrics.memory_in_budget, excluded.memory_in_budget), \
                updated_at = excluded.updated_at",
        )
        .bind(job_id)
        .bind(project_id)
        .bind(root_id)
        .bind(goal.lines().next().unwrap_or("").chars().take(120).collect::<String>())
        .bind(SizeClass::from_leaf_count(leaves).as_str())
        .bind(created_at)
        .bind(&integrated_at)
        .bind(tokens)
        .bind(cost.total_usd)
        .bind(memory_flag)
        .bind(&stamp)
        .bind(&stamp)
        .execute(pool)
        .await?;
    }
    Ok(jobs.len())
}

/// A task's window, for attributing an intervention to it.
struct Window {
    id: String,
    requested: DateTime<Utc>,
    integrated: Option<DateTime<Utc>>,
}

async fn load_windows(pool: &SqlitePool, project_id: &str) -> sqlx::Result<Vec<Window>> {
    let rows: Vec<(String, String, Option<String>)> = sqlx::query_as(
        "SELECT id, requested_at, integrated_at FROM task_metrics WHERE project_id = ?",
    )
    .bind(project_id)
    .fetch_all(pool)
    .await?;
    Ok(rows
        .into_iter()
        .filter_map(|(id, requested, integrated)| {
            Some(Window {
                id,
                requested: parse_ts(&requested)?,
                integrated: integrated.as_deref().and_then(parse_ts),
            })
        })
        .collect())
}

/// The task open at `at`: the most recently requested one whose window contains it. An owner
/// prompt answers one task, so overlapping tasks never double-count it.
fn attribute(windows: &[Window], at: DateTime<Utc>) -> Option<&Window> {
    windows
        .iter()
        .filter(|w| w.requested <= at && w.integrated.is_none_or(|end| at <= end))
        .max_by_key(|w| w.requested)
}

async fn insert_intervention(
    pool: &SqlitePool,
    task_id: &str,
    kind: InterventionKind,
    at: DateTime<Utc>,
    source: &str,
    source_ref: &str,
) -> sqlx::Result<bool> {
    let result = sqlx::query(
        "INSERT OR IGNORE INTO task_interventions (task_id, kind, at, source, source_ref) \
         VALUES (?, ?, ?, ?, ?)",
    )
    .bind(task_id)
    .bind(kind.as_str())
    .bind(at.to_rfc3339())
    .bind(source)
    .bind(source_ref)
    .execute(pool)
    .await?;
    Ok(result.rows_affected() > 0)
}

/// Records one owner intervention against the task of `project_id` open at `at`. Returns that
/// task's id, or `None` when no task was open (the intervention belongs to no task). `source` +
/// `source_ref` identify the prompt, so a replay adds nothing.
pub async fn record_intervention(
    pool: &SqlitePool,
    project_id: &str,
    kind: InterventionKind,
    at: DateTime<Utc>,
    source: &str,
    source_ref: &str,
) -> sqlx::Result<Option<String>> {
    let windows = load_windows(pool, project_id).await?;
    let Some(window) = attribute(&windows, at) else {
        return Ok(None);
    };
    insert_intervention(pool, &window.id, kind, at, source, source_ref).await?;
    Ok(Some(window.id.clone()))
}

/// Classifies an owner prompt with `vocab` and records it when it is an intervention. `None` for a
/// prompt that is not one, or that falls in no task.
pub async fn ingest_prompt(
    pool: &SqlitePool,
    project_id: &str,
    text: &str,
    at: DateTime<Utc>,
    source_ref: &str,
    vocab: &InterventionVocab,
) -> sqlx::Result<Option<InterventionKind>> {
    let Some(kind) = classify_prompt(text, vocab) else {
        return Ok(None);
    };
    let task = record_intervention(pool, project_id, kind, at, "prompt", source_ref).await?;
    Ok(task.map(|_| kind))
}

/// Records, as `Correction` interventions, the devtime turns of the project's sessions that open
/// with a correction (`devtime_turns.opens_with_correction`), attributed to the task open when the
/// turn began. Devtime stores only that flag, not the prompt text, so the other kinds come through
/// `ingest_prompt`. Returns how many interventions are new.
pub async fn ingest_devtime_corrections(
    pool: &SqlitePool,
    project_id: &str,
) -> sqlx::Result<usize> {
    let windows = load_windows(pool, project_id).await?;
    if windows.is_empty() {
        return Ok(0);
    }
    let turns: Vec<(String, i64, String)> = sqlx::query_as(
        "SELECT t.session_id, t.seq, t.started_at FROM devtime_turns t \
         JOIN devtime_sessions s ON s.session_id = t.session_id \
         WHERE s.project_id = ? AND t.opens_with_correction = 1",
    )
    .bind(project_id)
    .fetch_all(pool)
    .await?;
    let mut added = 0;
    for (session_id, seq, started_at) in turns {
        let Some(at) = parse_ts(&started_at) else {
            continue;
        };
        let Some(window) = attribute(&windows, at) else {
            continue;
        };
        let source_ref = format!("{session_id}:{seq}");
        if insert_intervention(
            pool,
            &window.id,
            InterventionKind::Correction,
            at,
            "devtime",
            &source_ref,
        )
        .await?
        {
            added += 1;
        }
    }
    Ok(added)
}

#[cfg(test)]
mod tests {
    use super::*;

    const T0: &str = "2026-11-01T10:00:00+00:00";
    const T1: &str = "2026-11-01T12:00:00+00:00";
    const NOW: &str = "2026-11-02T00:00:00+00:00";

    fn at(value: &str) -> DateTime<Utc> {
        parse_ts(value).unwrap()
    }

    async fn insert_job(pool: &SqlitePool, id: &str, project: &str, created: &str) {
        sqlx::query(
            "INSERT INTO tree_jobs (id, root_node_id, project_id, goal, state, manifest, created_at, updated_at) \
             VALUES (?, ?, ?, 'do the thing\nmore', 'running', '{}', ?, ?)",
        )
        .bind(id)
        .bind(format!("root-{id}"))
        .bind(project)
        .bind(created)
        .bind(created)
        .execute(pool)
        .await
        .unwrap();
    }

    async fn insert_leaves(pool: &SqlitePool, root: &str, count: usize) {
        for n in 0..count {
            sqlx::query(
                "INSERT INTO work_nodes (id, root_id, depth, kind, title, goal, status, created_at, updated_at) \
                 VALUES (?, ?, 1, 'leaf', 't', 'g', 'done', ?, ?)",
            )
            .bind(format!("{root}-leaf-{n}"))
            .bind(root)
            .bind(T0)
            .bind(T0)
            .execute(pool)
            .await
            .unwrap();
        }
    }

    async fn land(pool: &SqlitePool, spec: &str, job: &str, landed: &str) {
        sqlx::query(
            "INSERT INTO specs (id, path, content_sha, tree_id, landed_at, created_at, updated_at) \
             VALUES (?, ?, 'sha', ?, ?, ?, ?)",
        )
        .bind(spec)
        .bind(format!("{spec}.md"))
        .bind(job)
        .bind(landed)
        .bind(T0)
        .bind(T0)
        .execute(pool)
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn trees_become_tasks_with_request_and_integration() {
        let pool = crate::testdb::fresh_pool().await;
        insert_job(&pool, "j1", "p", T0).await;
        insert_job(&pool, "j2", "p", T0).await;
        insert_job(&pool, "other", "q", T0).await;
        insert_leaves(&pool, "root-j1", 3).await;
        land(&pool, "s1", "j1", T1).await;

        let memory = Some(MemorySnapshot {
            tokens: 900,
            budget: 2000,
        });
        assert_eq!(ingest_trees(&pool, "p", memory, at(NOW)).await.unwrap(), 2);

        let row: (String, String, String, Option<String>, Option<i64>) = sqlx::query_as(
            "SELECT title, size_class, requested_at, integrated_at, memory_in_budget \
             FROM task_metrics WHERE id = 'j1'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(row.0, "do the thing");
        assert_eq!(row.1, "medium");
        assert_eq!(row.2, T0);
        assert_eq!(row.3.as_deref(), Some(T1));
        assert_eq!(row.4, Some(1));

        // Not landed: no integration and no memory flag yet.
        let open: (Option<String>, Option<i64>) = sqlx::query_as(
            "SELECT integrated_at, memory_in_budget FROM task_metrics WHERE id = 'j2'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(open, (None, None));

        let others: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM task_metrics WHERE project_id = 'q'")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(others, 0, "another project's job is not ingested");
    }

    #[tokio::test]
    async fn memory_flag_and_integration_are_never_rewritten() {
        let pool = crate::testdb::fresh_pool().await;
        insert_job(&pool, "j1", "p", T0).await;
        land(&pool, "s1", "j1", T1).await;
        ingest_trees(
            &pool,
            "p",
            Some(MemorySnapshot {
                tokens: 5000,
                budget: 2000,
            }),
            at(NOW),
        )
        .await
        .unwrap();
        // A later pass with a healthy memory does not turn the flag round.
        ingest_trees(
            &pool,
            "p",
            Some(MemorySnapshot {
                tokens: 10,
                budget: 2000,
            }),
            at(NOW),
        )
        .await
        .unwrap();
        let flag: Option<i64> =
            sqlx::query_scalar("SELECT memory_in_budget FROM task_metrics WHERE id = 'j1'")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(flag, Some(0));
        let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM task_metrics")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(count, 1, "ingesting twice does not duplicate the task");
    }

    #[tokio::test]
    async fn prompts_are_attributed_to_the_task_open_at_the_time() {
        let pool = crate::testdb::fresh_pool().await;
        insert_job(&pool, "j1", "p", T0).await;
        land(&pool, "s1", "j1", T1).await;
        ingest_trees(&pool, "p", None, at(NOW)).await.unwrap();
        let vocab = InterventionVocab {
            status_ping: vec!["status".into()],
            ..InterventionVocab::default()
        };

        let inside = ingest_prompt(
            &pool,
            "p",
            "status?",
            at("2026-11-01T11:00:00+00:00"),
            "m1",
            &vocab,
        )
        .await
        .unwrap();
        assert_eq!(inside, Some(InterventionKind::StatusPing));
        // Replay: same source_ref adds nothing.
        ingest_prompt(
            &pool,
            "p",
            "status?",
            at("2026-11-01T11:00:00+00:00"),
            "m1",
            &vocab,
        )
        .await
        .unwrap();
        // After the integration, before the request, not an intervention: nothing recorded.
        let late = ingest_prompt(
            &pool,
            "p",
            "status?",
            at("2026-11-01T13:00:00+00:00"),
            "m2",
            &vocab,
        )
        .await
        .unwrap();
        let early = ingest_prompt(
            &pool,
            "p",
            "status?",
            at("2026-11-01T09:00:00+00:00"),
            "m3",
            &vocab,
        )
        .await
        .unwrap();
        let plain = ingest_prompt(
            &pool,
            "p",
            "build it",
            at("2026-11-01T11:00:00+00:00"),
            "m4",
            &vocab,
        )
        .await
        .unwrap();
        assert_eq!((late, early, plain), (None, None, None));

        let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM task_interventions")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(count, 1);
    }

    #[tokio::test]
    async fn overlapping_tasks_take_the_latest_requested() {
        let pool = crate::testdb::fresh_pool().await;
        insert_job(&pool, "old", "p", T0).await;
        insert_job(&pool, "new", "p", "2026-11-01T11:00:00+00:00").await;
        ingest_trees(&pool, "p", None, at(NOW)).await.unwrap();
        let task = record_intervention(
            &pool,
            "p",
            InterventionKind::Approval,
            at("2026-11-01T11:30:00+00:00"),
            "prompt",
            "x",
        )
        .await
        .unwrap();
        assert_eq!(task.as_deref(), Some("new"));
    }

    #[tokio::test]
    async fn devtime_corrections_become_interventions() {
        let pool = crate::testdb::fresh_pool().await;
        insert_job(&pool, "j1", "p", T0).await;
        ingest_trees(&pool, "p", None, at(NOW)).await.unwrap();
        sqlx::query(
            "INSERT INTO devtime_sessions (session_id, project_id, parser_version, updated_at) \
             VALUES ('s1', 'p', 1, ?)",
        )
        .bind(T0)
        .execute(&pool)
        .await
        .unwrap();
        for (seq, flag, started) in [
            (1, 1, "2026-11-01T10:30:00Z"),
            (2, 0, "2026-11-01T10:40:00Z"),
            (3, 1, "2026-10-01T10:30:00Z"),
        ] {
            sqlx::query(
                "INSERT INTO devtime_turns (session_id, seq, started_at, ended_at, opens_with_correction, parser_version) \
                 VALUES ('s1', ?, ?, ?, ?, 1)",
            )
            .bind(seq)
            .bind(started)
            .bind(started)
            .bind(flag)
            .execute(&pool)
            .await
            .unwrap();
        }

        assert_eq!(ingest_devtime_corrections(&pool, "p").await.unwrap(), 1);
        assert_eq!(ingest_devtime_corrections(&pool, "p").await.unwrap(), 0);
        let kind: String = sqlx::query_scalar("SELECT kind FROM task_interventions")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(kind, "correction");
    }
}
