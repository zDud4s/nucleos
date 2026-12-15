//! The one-request aggregate behind the journey diagram (§4.3): what is live in each stage, how
//! long the oldest has been there and why the stopped ones wait. Read only; `seq` is read before
//! the counts, so a count is never older than its `seq`.

use serde::Serialize;
use sqlx::{SqliteConnection, SqlitePool};

/// Items listed per stage; `count` still counts all of them.
pub const MAX_ITEMS: usize = 200;

#[derive(Debug, Serialize)]
pub struct Snapshot {
    pub seq: i64,
    pub stages: Vec<Stage>,
}

#[derive(Debug, Serialize)]
pub struct Stage {
    pub stage: &'static str,
    pub count: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub oldest_age_s: Option<i64>,
    pub items: Vec<Item>,
}

#[derive(Debug, Serialize)]
pub struct Item {
    pub id: String,
    pub kind: &'static str,
    pub state: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub age_s: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cause: Option<&'static str>,
}

/// `id, state, label, age in seconds`.
type Row = (String, String, Option<String>, Option<i64>);

fn item(kind: &'static str, (id, state, label, age_s): Row) -> Item {
    let cause = cause_of(&state);
    Item {
        id,
        kind,
        state,
        age_s: age_s.map(|age| age.max(0)),
        label,
        cause,
    }
}

fn cause_of(state: &str) -> Option<&'static str> {
    match state {
        "awaiting_approval" => Some("approval"),
        "awaiting_owner" => Some("decision"),
        "queued" => Some("queue"),
        "waiting_slot" => Some("slot"),
        "waiting_held" | "held" => Some("held"),
        _ => None,
    }
}

fn stage(stage: &'static str, items: Vec<Item>) -> Stage {
    let mut items = items;
    let count = items.len();
    let oldest_age_s = items.iter().filter_map(|item| item.age_s).max();
    // Oldest first, so the cap never drops the ones that have waited longest.
    items.sort_by_key(|item| std::cmp::Reverse(item.age_s));
    items.truncate(MAX_ITEMS);
    Stage {
        stage,
        count,
        oldest_age_s,
        items,
    }
}

pub async fn collect(pool: &SqlitePool) -> sqlx::Result<Snapshot> {
    // No transaction: it only reads (a deferred transaction is refused by the begin guard, and
    // an immediate one would take the write lock for a read). `seq` is read FIRST, so a transition that
    // lands during the reads is at worst replayed by a client that already reflects it.
    let mut tx = pool.acquire().await?;
    let seq: i64 = sqlx::query_scalar("SELECT COALESCE(MAX(seq), 0) FROM state_transitions")
        .fetch_one(&mut *tx)
        .await?;

    let mut request = Vec::new();
    let mut incident = Vec::new();
    claims(&mut tx, &mut request, &mut incident).await?;
    let run = runs(&mut tx).await?;
    let job = jobs(&mut tx).await?;
    let mut tree = Vec::new();
    let mut held = Vec::new();
    branches(&mut tx, &mut tree, &mut held).await?;
    let merge = merge_queue(&mut tx).await?;
    let mut postgate = Vec::new();
    post_merge(&mut tx, &mut postgate, &mut incident, &mut held).await?;
    drop(tx);

    Ok(Snapshot {
        seq,
        stages: vec![
            stage("request", request),
            stage("run", run),
            stage("job", job),
            stage("tree", tree),
            stage("merge", merge),
            stage("postgate", postgate),
            stage("held", held),
            stage("incident", incident),
        ],
    })
}

async fn runs(conn: &mut SqliteConnection) -> sqlx::Result<Vec<Item>> {
    let rows: Vec<Row> = sqlx::query_as(
        "SELECT CAST(id AS TEXT), status, project_id,
                CAST((julianday('now') - julianday(created_at)) * 86400 AS INTEGER)
           FROM runs WHERE status IN ('running', 'awaiting_approval')",
    )
    .fetch_all(conn)
    .await?;
    Ok(rows.into_iter().map(|row| item("run", row)).collect())
}

/// A `waiting` job names what it waits on: a concurrency slot, or else something holding it.
async fn jobs(conn: &mut SqliteConnection) -> sqlx::Result<Vec<Item>> {
    let rows: Vec<Row> = sqlx::query_as(
        "SELECT CAST(id AS TEXT),
                CASE WHEN status <> 'waiting' THEN status
                     WHEN wait_reason = 'slot' THEN 'waiting_slot'
                     ELSE 'waiting_held' END,
                COALESCE(rule_name, project_id),
                CAST((julianday('now') - julianday(created_at)) * 86400 AS INTEGER)
           FROM jobs WHERE status IN ('running', 'awaiting_approval', 'waiting')",
    )
    .fetch_all(conn)
    .await?;
    Ok(rows.into_iter().map(|row| item("job", row)).collect())
}

/// The branches still moving in every unfinished tree; a parked one is listed as held.
async fn branches(
    conn: &mut SqliteConnection,
    tree: &mut Vec<Item>,
    held: &mut Vec<Item>,
) -> sqlx::Result<()> {
    let trees: Vec<(String, String, Option<i64>)> = sqlx::query_as(
        "SELECT id, manifest,
                CAST((julianday('now') - julianday(created_at)) * 86400 AS INTEGER)
           FROM tree_jobs WHERE state <> 'finished'",
    )
    .fetch_all(conn)
    .await?;
    for (tree_id, manifest, age_s) in trees {
        let manifest: serde_json::Value = match serde_json::from_str(&manifest) {
            Ok(manifest) => manifest,
            Err(error) => {
                tracing::warn!(tree_id, %error, "ops snapshot: undecodable tree manifest");
                continue;
            }
        };
        let Some(branches) = manifest["branches"].as_object() else {
            continue;
        };
        for (name, branch) in branches {
            let (into, state) = match branch["state"].as_str() {
                None | Some("merged" | "dropped") => continue,
                Some("parked") => (&mut *held, "held"),
                Some(state) => (&mut *tree, state),
            };
            let row = (
                format!("{tree_id}/{name}"),
                state.to_owned(),
                Some(name.clone()),
                age_s,
            );
            into.push(item("tree_branch", row));
        }
    }
    Ok(())
}

async fn merge_queue(conn: &mut SqliteConnection) -> sqlx::Result<Vec<Item>> {
    let rows: Vec<Row> = sqlx::query_as(
        "SELECT CAST(id AS TEXT), status, op,
                CAST((julianday('now') - julianday(created_at)) * 86400 AS INTEGER)
           FROM vcs_requests
          WHERE status IN ('awaiting_approval', 'awaiting_owner', 'queued', 'awaiting_gate',
                           'running')",
    )
    .fetch_all(conn)
    .await?;
    Ok(rows
        .into_iter()
        .map(|row| item("vcs_request", row))
        .collect())
}

/// One item per project at most: a red outranks a running gate, which outranks a held one.
async fn post_merge(
    conn: &mut SqliteConnection,
    postgate: &mut Vec<Item>,
    incident: &mut Vec<Item>,
    held: &mut Vec<Item>,
) -> sqlx::Result<()> {
    let rows: Vec<Row> = sqlx::query_as(
        "SELECT project_id,
                CASE WHEN red_groups <> '[]' OR red_since_sha IS NOT NULL THEN 'red'
                     WHEN running_sha IS NOT NULL THEN 'running'
                     ELSE 'held' END,
                project_id,
                CAST((julianday('now') - julianday(
                    CASE WHEN red_since_sha IS NULL AND running_sha IS NOT NULL
                         THEN running_started_at ELSE updated_at END)) * 86400 AS INTEGER)
           FROM postgate_state
          WHERE red_groups <> '[]' OR red_since_sha IS NOT NULL OR running_sha IS NOT NULL
                OR held_note IS NOT NULL",
    )
    .fetch_all(conn)
    .await?;
    for row in rows {
        let into = match row.1.as_str() {
            "red" => &mut *incident,
            "running" => &mut *postgate,
            _ => &mut *held,
        };
        into.push(item("postgate", row));
    }
    Ok(())
}

/// Declared claims are requests for work; incident claims are incidents.
async fn claims(
    conn: &mut SqliteConnection,
    request: &mut Vec<Item>,
    incident: &mut Vec<Item>,
) -> sqlx::Result<()> {
    type ClaimRow = (String, String, String, Option<String>, Option<i64>);
    let rows: Vec<ClaimRow> = sqlx::query_as(
        "SELECT kind, CAST(id AS TEXT),
                CASE status WHEN 'open' THEN 'queued' WHEN 'claimed' THEN 'active' ELSE status END,
                title,
                CAST((julianday('now') - julianday(created_at)) * 86400 AS INTEGER)
           FROM task_claims WHERE status IN ('probing', 'open', 'claimed')",
    )
    .fetch_all(conn)
    .await?;
    for (kind, id, state, label, age_s) in rows {
        let into = if kind == "incident" {
            &mut *incident
        } else {
            &mut *request
        };
        into.push(item("task_claim", (id, state, label, age_s)));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn exec(pool: &SqlitePool, sql: &str) {
        sqlx::query(sqlx::AssertSqlSafe(sql.to_owned()))
            .execute(pool)
            .await
            .unwrap();
    }

    fn of<'a>(snapshot: &'a Snapshot, name: &str) -> &'a Stage {
        snapshot.stages.iter().find(|s| s.stage == name).unwrap()
    }

    #[tokio::test]
    async fn the_snapshot_aggregates_live_work_by_stage() {
        let pool = crate::testdb::fresh_pool().await;
        for (status, age) in [
            ("running", "-10 seconds"),
            ("awaiting_approval", "-2 hours"),
            ("completed", "-9 days"),
        ] {
            exec(
                &pool,
                &format!(
                    "INSERT INTO runs (project_id, prompt, status, created_at)
                     VALUES ('p', 'x', '{status}', datetime('now', '{age}'))"
                ),
            )
            .await;
        }
        exec(
            &pool,
            "INSERT INTO jobs (project_id, project_root, status, max_items, wait_reason, created_at)
             VALUES ('p', '/p', 'waiting', 1, 'slot', datetime('now'))",
        )
        .await;
        exec(
            &pool,
            "INSERT INTO postgate_state (project_id, target, red_groups)
             VALUES ('p', 'master', '[\"core\"]')",
        )
        .await;
        exec(
            &pool,
            r#"INSERT INTO tree_jobs (id, root_node_id, goal, state, manifest, created_at, updated_at)
               VALUES ('t', 'n', 'g', 'running',
                       '{"branches":{"a":{"state":"building"},"b":{"state":"parked"},"c":{"state":"merged"}}}',
                       datetime('now'), datetime('now'))"#,
        )
        .await;
        crate::transition::record(&pool, "run", 1, None, "running", "start", None)
            .await
            .unwrap();

        let snapshot = collect(&pool).await.unwrap();

        assert_eq!(snapshot.seq, 1);
        let run = of(&snapshot, "run");
        assert_eq!(run.count, 2);
        assert!(run.oldest_age_s.unwrap() >= 7_190);
        assert_eq!(run.items[0].cause, Some("approval"));
        assert_eq!(run.items[1].cause, None);
        let job = of(&snapshot, "job");
        assert_eq!(job.items[0].state, "waiting_slot");
        assert_eq!(job.items[0].cause, Some("slot"));
        assert_eq!(of(&snapshot, "tree").items[0].id, "t/a");
        assert_eq!(of(&snapshot, "held").items[0].id, "t/b");
        assert_eq!(of(&snapshot, "incident").items[0].state, "red");
        assert_eq!(of(&snapshot, "merge").count, 0);
        assert_eq!(of(&snapshot, "merge").oldest_age_s, None);
    }

    #[test]
    fn a_stage_counts_every_item_but_lists_the_oldest_ones() {
        let items = (0..MAX_ITEMS as i64 + 5)
            .map(|age| item("run", (age.to_string(), "running".into(), None, Some(age))))
            .collect();

        let stage = stage("run", items);

        assert_eq!(stage.count, MAX_ITEMS + 5);
        assert_eq!(stage.items.len(), MAX_ITEMS);
        assert_eq!(stage.items[0].age_s, Some(MAX_ITEMS as i64 + 4));
        assert_eq!(stage.oldest_age_s, Some(MAX_ITEMS as i64 + 4));
    }
}
