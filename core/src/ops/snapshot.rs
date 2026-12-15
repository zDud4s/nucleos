//! The D1 aggregate behind `GET /ops/snapshot`; its shape is documented in `core/src/ops.rs`. Reads
//! only: every table here is written by its own module.

use chrono::{DateTime, NaiveDateTime, Utc};
use serde::Serialize;
use serde_json::Value;
use sqlx::SqlitePool;

const STAGES: [&str; 10] = [
    "inbox",
    "run",
    "job",
    "tree",
    "gate",
    "merge-queue",
    "held",
    "master",
    "postgate",
    "incident",
];
const MAX_ITEMS: usize = 100;
const TITLE_CHARS: usize = 120;
const MASTER_WINDOW_HOURS: i64 = 24;

#[derive(Debug, Serialize)]
pub(super) struct Snapshot {
    pub seq: i64,
    pub generated_at: String,
    pub stages: Vec<Stage>,
}

#[derive(Debug, Serialize)]
pub(super) struct Stage {
    pub stage: &'static str,
    pub count: usize,
    pub oldest_age_s: Option<i64>,
    pub items: Vec<Item>,
}

#[derive(Debug, Serialize)]
pub(super) struct Item {
    pub id: String,
    pub kind: &'static str,
    pub title: String,
    pub state: String,
    pub age_s: i64,
    pub cause: Option<String>,
}

/// `(stage, item)` pairs as the sources produce them.
struct Items {
    now: DateTime<Utc>,
    found: Vec<(&'static str, Item)>,
}

impl Items {
    #[allow(clippy::too_many_arguments)]
    fn push(
        &mut self,
        stage: &'static str,
        kind: &'static str,
        id: impl ToString,
        title: &str,
        state: &str,
        since: Option<&str>,
        cause: Option<&str>,
    ) {
        let age_s = since
            .and_then(parse_time)
            .map_or(0, |at| (self.now - at).num_seconds().max(0));
        let title = title.lines().next().unwrap_or("");
        self.found.push((
            stage,
            Item {
                id: id.to_string(),
                kind,
                title: title.chars().take(TITLE_CHARS).collect(),
                state: state.to_string(),
                age_s,
                cause: cause.map(str::to_string),
            },
        ));
    }
}

/// RFC 3339 as the daemon writes it, or SQLite's `CURRENT_TIMESTAMP` (UTC).
fn parse_time(text: &str) -> Option<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(text)
        .map(|at| at.with_timezone(&Utc))
        .ok()
        .or_else(|| {
            NaiveDateTime::parse_from_str(text, "%Y-%m-%d %H:%M:%S")
                .ok()
                .map(|at| at.and_utc())
        })
}

pub(super) async fn latest_seq(pool: &SqlitePool) -> sqlx::Result<i64> {
    sqlx::query_scalar("SELECT COALESCE(MAX(seq), 0) FROM state_transitions")
        .fetch_one(pool)
        .await
}

pub(super) async fn read(pool: &SqlitePool) -> sqlx::Result<Snapshot> {
    let seq = latest_seq(pool).await?;
    let now = Utc::now();
    let mut items = Items {
        now,
        found: Vec::new(),
    };
    claims(pool, &mut items).await?;
    runs(pool, &mut items).await?;
    jobs(pool, &mut items).await?;
    branches(pool, &mut items).await?;
    vcs(pool, &mut items).await?;
    postgate(pool, &mut items).await?;

    let mut stages: Vec<Stage> = STAGES
        .iter()
        .map(|&stage| Stage {
            stage,
            count: 0,
            oldest_age_s: None,
            items: Vec::new(),
        })
        .collect();
    for (name, item) in items.found {
        if let Some(stage) = stages.iter_mut().find(|stage| stage.stage == name) {
            stage.items.push(item);
        }
    }
    for stage in &mut stages {
        stage
            .items
            .sort_by_key(|item| std::cmp::Reverse(item.age_s));
        stage.count = stage.items.len();
        stage.oldest_age_s = stage.items.first().map(|item| item.age_s);
        stage.items.truncate(MAX_ITEMS);
    }
    Ok(Snapshot {
        seq,
        generated_at: now.to_rfc3339(),
        stages,
    })
}

async fn claims(pool: &SqlitePool, items: &mut Items) -> sqlx::Result<()> {
    let rows: Vec<(i64, String, String, String, String)> = sqlx::query_as(
        "SELECT id, kind, title, status, COALESCE(claimed_at, created_at) FROM task_claims
          WHERE status IN ('open', 'claimed', 'probing')",
    )
    .fetch_all(pool)
    .await?;
    for (id, kind, title, status, since) in rows {
        let (stage, kind) = if kind == "incident" {
            ("incident", "incident")
        } else {
            ("inbox", "task")
        };
        let cause = match status.as_str() {
            "open" => Some("unclaimed"),
            "probing" => Some("probe"),
            _ => None,
        };
        items.push(stage, kind, id, &title, &status, Some(&since), cause);
    }
    Ok(())
}

/// Runs of a job are left out: the job is the item.
async fn runs(pool: &SqlitePool, items: &mut Items) -> sqlx::Result<()> {
    let rows: Vec<(i64, String, String, String)> = sqlx::query_as(
        "SELECT id, substr(prompt, 1, 200), status, created_at FROM runs
          WHERE status IN ('running', 'awaiting_approval') AND job_id IS NULL",
    )
    .fetch_all(pool)
    .await?;
    for (id, prompt, status, since) in rows {
        let cause = (status == "awaiting_approval").then_some("approval");
        items.push("run", "run", id, &prompt, &status, Some(&since), cause);
    }
    Ok(())
}

async fn jobs(pool: &SqlitePool, items: &mut Items) -> sqlx::Result<()> {
    let rows: Vec<(i64, String, String, String)> = sqlx::query_as(
        "SELECT id, substr(COALESCE(prompt, rule_name, project_id), 1, 200), status, created_at
           FROM jobs WHERE status IN ('running', 'awaiting_approval', 'waiting')",
    )
    .fetch_all(pool)
    .await?;
    for (id, title, status, since) in rows {
        let cause = match status.as_str() {
            "awaiting_approval" => Some("approval"),
            "waiting" => Some("wait"),
            _ => None,
        };
        items.push("job", "job", id, &title, &status, Some(&since), cause);
    }
    Ok(())
}

/// A tree node is not a branch: the state shown is the branch's, from the manifest.
async fn branches(pool: &SqlitePool, items: &mut Items) -> sqlx::Result<()> {
    let rows: Vec<(String, String, String)> =
        sqlx::query_as("SELECT id, manifest, updated_at FROM tree_jobs WHERE state != 'finished'")
            .fetch_all(pool)
            .await?;
    for (tree, manifest, since) in rows {
        let Ok(manifest) = serde_json::from_str::<Value>(&manifest) else {
            continue;
        };
        let Some(branches) = manifest["branches"].as_object() else {
            continue;
        };
        for (name, branch) in branches {
            let state = branch["state"].as_str().unwrap_or("");
            let (stage, cause) = match state {
                "queued" => ("tree", Some("queue")),
                "open" => ("tree", Some("slot")),
                "building" | "fixing" | "reviewing" => ("tree", None),
                "parked" => ("tree", Some("decision")),
                "green" => ("tree", Some("merge")),
                "gating" => ("gate", Some("gate")),
                "red" => ("gate", Some("red")),
                // `merged` and `dropped` are over.
                _ => continue,
            };
            let id = format!("{tree}/{name}");
            items.push(stage, "branch", id, name, state, Some(&since), cause);
        }
    }
    Ok(())
}

async fn vcs(pool: &SqlitePool, items: &mut Items) -> sqlx::Result<()> {
    let landed_after = (items.now - chrono::Duration::hours(MASTER_WINDOW_HOURS)).to_rfc3339();
    #[allow(clippy::type_complexity)]
    let rows: Vec<(i64, String, String, String, String, Option<String>, Option<String>)> =
        sqlx::query_as(
            "SELECT id, op, substr(args, 1, 200), status, created_at, started_at, finished_at
               FROM vcs_requests
              WHERE status IN ('queued', 'running', 'awaiting_gate', 'awaiting_approval',
                               'awaiting_owner')
                 OR (status IN ('escalated', 'blocked') AND settled_at IS NULL)
                 OR (op = 'merge' AND status = 'succeeded' AND datetime(finished_at) >= datetime(?))",
        )
        .bind(landed_after)
        .fetch_all(pool)
        .await?;
    for (id, op, args, status, created, started, finished) in rows {
        let (stage, state, cause, since) = match status.as_str() {
            "queued" => ("merge-queue", status.as_str(), Some("queue"), Some(created)),
            "running" => (
                "merge-queue",
                status.as_str(),
                None,
                started.or(Some(created)),
            ),
            "awaiting_gate" => ("gate", status.as_str(), Some("gate"), Some(created)),
            "awaiting_approval" => ("held", status.as_str(), Some("approval"), Some(created)),
            "succeeded" => ("master", "landed", None, finished),
            _ => (
                "held",
                status.as_str(),
                Some("decision"),
                finished.or(Some(created)),
            ),
        };
        let title = format!("{op} {args}");
        items.push(stage, "vcs", id, &title, state, since.as_deref(), cause);
    }
    Ok(())
}

#[derive(sqlx::FromRow)]
struct PostgateRow {
    project_id: String,
    target: String,
    running_sha: Option<String>,
    probe_sha: Option<String>,
    red_groups: String,
    running_started_at: Option<String>,
    updated_at: String,
}

async fn postgate(pool: &SqlitePool, items: &mut Items) -> sqlx::Result<()> {
    let rows: Vec<PostgateRow> = sqlx::query_as(
        "SELECT project_id, target, running_sha, probe_sha, red_groups, running_started_at,
                updated_at
           FROM postgate_state",
    )
    .fetch_all(pool)
    .await?;
    for row in rows {
        let red = row.red_groups != "[]";
        let state = match (row.probe_sha, row.running_sha) {
            (Some(_), _) => "probing",
            (None, Some(_)) => "running",
            (None, None) if red => "red",
            (None, None) => continue,
        };
        let since = if state == "running" {
            row.running_started_at.unwrap_or(row.updated_at)
        } else {
            row.updated_at
        };
        let cause = red.then_some("red");
        let title = format!("{} {}", row.project_id, row.target);
        items.push(
            "postgate",
            "postgate",
            &row.project_id,
            &title,
            state,
            Some(&since),
            cause,
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn exec(pool: &SqlitePool, sql: &'static str) {
        sqlx::query(sql).execute(pool).await.unwrap();
    }

    fn stage<'a>(snapshot: &'a Snapshot, name: &str) -> &'a Stage {
        snapshot.stages.iter().find(|s| s.stage == name).unwrap()
    }

    #[tokio::test]
    async fn an_empty_database_lists_every_stage_with_nothing_in_it() {
        let pool = crate::testdb::fresh_pool().await;
        let snapshot = read(&pool).await.unwrap();
        let names: Vec<_> = snapshot.stages.iter().map(|s| s.stage).collect();
        assert_eq!(names, STAGES);
        assert!(
            snapshot
                .stages
                .iter()
                .all(|s| s.count == 0 && s.oldest_age_s.is_none())
        );
        assert_eq!(snapshot.seq, 0);
    }

    #[tokio::test]
    async fn each_source_lands_in_its_stage_with_a_cause() {
        let pool = crate::testdb::fresh_pool().await;
        exec(
            &pool,
            "INSERT INTO runs (prompt, status, created_at) VALUES
             ('first line\nsecond', 'awaiting_approval', '2026-01-01T00:00:00+00:00'),
             ('done', 'completed', '2026-01-01T00:00:00+00:00')",
        )
        .await;
        exec(
            &pool,
            "INSERT INTO jobs (project_id, project_root, status, max_items, created_at)
             VALUES ('p', '/p', 'waiting', 1, '2026-01-01T00:00:00+00:00')",
        )
        .await;
        exec(
            &pool,
            r#"INSERT INTO tree_jobs (id, root_node_id, goal, state, manifest, created_at, updated_at)
               VALUES ('t', 'n', 'g', 'running',
                 '{"branches":{"a":{"state":"parked"},"b":{"state":"red"},"c":{"state":"merged"}}}',
                 '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00')"#,
        )
        .await;
        exec(
            &pool,
            "INSERT INTO vcs_requests (op, args, project_id, project_root, origin, status, created_at)
             VALUES ('merge', '{}', 'p', '/p', 'human', 'queued', '2026-01-01T00:00:00+00:00'),
                    ('merge', '{}', 'p', '/p', 'human', 'awaiting_owner', '2026-01-01T00:00:00+00:00')",
        )
        .await;
        exec(
            &pool,
            "INSERT INTO task_claims (project_id, task_key, kind, title, status, created_at)
             VALUES ('p', 'k1', 'declared', 'a task', 'open', '2026-01-01T00:00:00+00:00'),
                    ('p', 'k2', 'incident', 'master red', 'claimed', '2026-01-01T00:00:00+00:00')",
        )
        .await;
        exec(
            &pool,
            "INSERT INTO postgate_state (project_id, target, running_sha)
             VALUES ('p', 'master', 'abc')",
        )
        .await;

        let snapshot = read(&pool).await.unwrap();
        let causes = |name: &str| -> Vec<Option<String>> {
            stage(&snapshot, name)
                .items
                .iter()
                .map(|item| item.cause.clone())
                .collect()
        };
        let word = |w: &str| vec![Some(w.to_string())];
        assert_eq!(causes("inbox"), word("unclaimed"));
        assert_eq!(causes("run"), word("approval"));
        assert_eq!(causes("job"), word("wait"));
        assert_eq!(causes("tree"), word("decision"));
        assert_eq!(causes("gate"), word("red"));
        assert_eq!(causes("merge-queue"), word("queue"));
        assert_eq!(causes("held"), word("decision"));
        assert_eq!(causes("postgate"), vec![None]);
        assert_eq!(causes("incident"), vec![None]);
        assert_eq!(stage(&snapshot, "master").count, 0);
        assert_eq!(stage(&snapshot, "run").items[0].title, "first line");
        assert!(stage(&snapshot, "run").oldest_age_s.unwrap() > 0);
        assert_eq!(stage(&snapshot, "tree").items[0].id, "t/a");
    }
}
