//! Budget of automatic ticket trees (spec gates-sob-carga 4.3, G3).
//!
//! `tickets.auto_trees_max` (default 1, in `.nucleos/workflow/speed.yaml`) bounds the trees the launch
//! loop keeps alive for tickets nobody took: past it a due ticket stays `open` (queued in the task
//! list) without counting an attempt. Tickets of the same `topic:` or with the same hint paths merge
//! into the oldest live one, so they yield a single tree. A ticket whose only evidence is an
//! `infra_red` verdict ([`INFRA_RED_EVIDENCE`]) is never opened.

use std::path::Path;

use chrono::{DateTime, Utc};
use sqlx::SqlitePool;

use super::auto_launchable;
use crate::task_claims::Closer;
use crate::task_claims::store;
use crate::task_claims::{Status, TaskRow};

/// Value of `detail.evidence` that marks a ticket as backed only by an infrastructure red.
pub const INFRA_RED_EVIDENCE: &str = "infra_red";
/// The `detail` field that carries the evidence marker.
pub const EVIDENCE_FIELD: &str = "evidence";
/// The default of `tickets.auto_trees_max`.
pub const DEFAULT_AUTO_TREES_MAX: usize = 1;
const TOPIC_PREFIX: &str = "topic:";

/// Whether the ticket's only evidence is an `infra_red` verdict: it is not opened.
pub fn only_infra_red(task: &TaskRow) -> bool {
    task.detail.get(EVIDENCE_FIELD).and_then(|v| v.as_str()) == Some(INFRA_RED_EVIDENCE)
}

/// `tickets.auto_trees_max` of a `speed.yaml` text, else the default.
pub fn auto_trees_max_from_yaml(text: &str) -> usize {
    serde_yaml::from_str::<serde_yaml::Value>(text)
        .ok()
        .as_ref()
        .and_then(|doc| doc.get("tickets"))
        .and_then(|tickets| tickets.get("auto_trees_max"))
        .and_then(serde_yaml::Value::as_u64)
        .and_then(|cap| usize::try_from(cap).ok())
        .unwrap_or(DEFAULT_AUTO_TREES_MAX)
}

fn auto_trees_max(project_root: &str) -> usize {
    std::fs::read_to_string(Path::new(project_root).join(".nucleos/workflow/speed.yaml"))
        .map(|text| auto_trees_max_from_yaml(&text))
        .unwrap_or(DEFAULT_AUTO_TREES_MAX)
}

/// The topic of a ticket: the rest of a `topic:` key, else `detail.topic`.
fn topic_of(task: &TaskRow) -> Option<String> {
    task.key
        .as_str()
        .strip_prefix(TOPIC_PREFIX)
        .map(str::to_owned)
        .or_else(|| task.detail.get("topic")?.as_str().map(str::to_owned))
        .filter(|topic| !topic.is_empty())
}

fn sorted(paths: &[String]) -> Vec<&str> {
    let mut paths: Vec<&str> = paths.iter().map(String::as_str).collect();
    paths.sort_unstable();
    paths.dedup();
    paths
}

/// Whether two tickets are one piece of work: the same topic, or the same non-empty hint paths.
pub fn same_work(a: &TaskRow, b: &TaskRow) -> bool {
    let topic = topic_of(a).is_some() && topic_of(a) == topic_of(b);
    let paths = !a.hint_paths.is_empty() && sorted(&a.hint_paths) == sorted(&b.hint_paths);
    topic || paths
}

/// The older live ticket of the project that `task` merges into, if any.
async fn oldest_match(pool: &SqlitePool, task: &TaskRow) -> sqlx::Result<Option<TaskRow>> {
    let ids: Vec<i64> = sqlx::query_scalar(
        "SELECT id FROM task_claims WHERE project_id = ? AND id < ? AND status IN ('open', 'claimed')
         ORDER BY id",
    )
    .bind(&task.project_id)
    .bind(task.id)
    .fetch_all(pool)
    .await?;
    for id in ids {
        let mut conn = pool.acquire().await?;
        let Some(older) = store::row_by_id(&mut conn, id).await? else {
            continue;
        };
        drop(conn);
        if auto_launchable(older.key.as_str()) && same_work(&older, task) {
            return Ok(Some(older));
        }
    }
    Ok(None)
}

/// Merges `task` into the oldest matching live ticket: links it there and closes it. Returns whether
/// it merged (the caller then launches nothing for `task`).
pub async fn merge_into_oldest(
    pool: &SqlitePool,
    task: &TaskRow,
    now: DateTime<Utc>,
) -> sqlx::Result<bool> {
    let Some(oldest) = oldest_match(pool, task).await? else {
        return Ok(false);
    };
    sqlx::query("UPDATE task_claims SET linked_to = ? WHERE id = ?")
        .bind(oldest.id)
        .bind(task.id)
        .execute(pool)
        .await?;
    let note = format!("merged into #{}", oldest.id);
    store::done(pool, task.id, Closer::Resolved, &note, now).await
}

/// Whether the automatic ticket trees alive (`ticket-<id>-<k>` jobs not finished) fill the budget.
pub async fn budget_full(pool: &SqlitePool, project_id: &str) -> bool {
    let max = match crate::governance::autopilot::root_of(pool, project_id).await {
        Ok(Some(root)) => auto_trees_max(&root),
        _ => DEFAULT_AUTO_TREES_MAX,
    };
    let live: Result<i64, _> = sqlx::query_scalar(
        "SELECT COUNT(*) FROM tree_jobs WHERE id GLOB 'ticket-[0-9]*-[0-9]*' AND state != ?",
    )
    .bind(crate::tree_job::model::JOB_TERMINAL_STATE)
    .fetch_one(pool)
    .await;
    // A read that fails never blocks a launch.
    live.is_ok_and(|live| usize::try_from(live).unwrap_or(usize::MAX) >= max)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::task_claims::{TaskKind, testing};
    use chrono::TimeZone;

    fn t0() -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 12, 5, 10, 0, 0).unwrap()
    }

    #[test]
    fn auto_trees_max_defaults_to_one_and_reads_the_yaml() {
        assert_eq!(auto_trees_max_from_yaml(""), 1);
        assert_eq!(
            auto_trees_max_from_yaml("tickets:\n  auto_trees_max: 3\n"),
            3
        );
        assert_eq!(auto_trees_max_from_yaml("tickets: {}\n"), 1);
    }

    #[test]
    fn only_an_infra_red_marker_blocks_opening() {
        let mut row = testing::row("file:core/a.rs", 1);
        assert!(!only_infra_red(&row));
        row.detail = serde_json::json!({ EVIDENCE_FIELD: INFRA_RED_EVIDENCE });
        assert!(only_infra_red(&row));
    }

    #[test]
    fn same_topic_or_same_hint_paths_is_the_same_work() {
        let mut a = testing::row("topic:flaky", 1);
        let mut b = testing::row("topic:flaky", 2);
        assert!(same_work(&a, &b));
        b = testing::row("topic:other", 2);
        assert!(!same_work(&a, &b));
        a.hint_paths = vec!["x.rs".into(), "y.rs".into()];
        b.hint_paths = vec!["y.rs".into(), "x.rs".into()];
        assert!(same_work(&a, &b));
        a.hint_paths.clear();
        b.hint_paths.clear();
        assert!(!same_work(&a, &b));
    }

    async fn open(pool: &SqlitePool, key: &str, hints: &[&str]) -> i64 {
        let mut new = testing::new_task(key, TaskKind::Declared);
        new.hint_paths = hints.iter().map(|p| (*p).to_owned()).collect();
        store::create_or_adopt_open(pool, "alpha", new, t0())
            .await
            .unwrap()
            .id
    }

    async fn load(pool: &SqlitePool, id: i64) -> TaskRow {
        let mut conn = pool.acquire().await.unwrap();
        store::row_by_id(&mut conn, id).await.unwrap().unwrap()
    }

    async fn insert_tree(pool: &SqlitePool, id: &str, state: &str) {
        sqlx::query(
            "INSERT INTO tree_jobs (id, root_node_id, goal, state, manifest, created_at, updated_at)
             VALUES (?, ?, 'g', ?, '{}', 't', 't')",
        )
        .bind(id)
        .bind(format!("root-{id}"))
        .bind(state)
        .execute(pool)
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn two_tickets_with_the_same_hint_paths_merge_into_the_oldest() {
        let pool = crate::testdb::fresh_pool().await;
        let first = open(&pool, "file:core/a.rs", &["core/a.rs"]).await;
        let second = open(&pool, "file:core/b.rs", &["core/a.rs"]).await;
        let third = open(&pool, "file:core/c.rs", &["core/c.rs"]).await;
        assert!(
            !merge_into_oldest(&pool, &load(&pool, first).await, t0())
                .await
                .unwrap()
        );
        assert!(
            merge_into_oldest(&pool, &load(&pool, second).await, t0())
                .await
                .unwrap()
        );
        assert!(
            !merge_into_oldest(&pool, &load(&pool, third).await, t0())
                .await
                .unwrap()
        );
        let merged = load(&pool, second).await;
        assert_eq!(merged.status, Status::Done);
        assert_eq!(merged.linked_to, Some(first));
        assert_eq!(load(&pool, first).await.status, Status::Open);
    }

    #[tokio::test]
    async fn a_live_ticket_tree_fills_the_budget_until_it_finishes() {
        let pool = crate::testdb::fresh_pool().await;
        assert!(!budget_full(&pool, "alpha").await);
        insert_tree(&pool, "ticket-7-1", "running").await;
        // A tree that is not a ticket tree does not count.
        insert_tree(&pool, "spec-1", "running").await;
        assert!(budget_full(&pool, "alpha").await);
        sqlx::query("UPDATE tree_jobs SET state = ? WHERE id = 'ticket-7-1'")
            .bind(crate::tree_job::model::JOB_TERMINAL_STATE)
            .execute(&pool)
            .await
            .unwrap();
        assert!(!budget_full(&pool, "alpha").await);
    }
}
