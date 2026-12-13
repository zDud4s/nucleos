//! Retention for the tables that had none: finished `tree_jobs`, closed `work_nodes` and
//! `verify_runs.output_tail` (spec item G9).
//!
//! Nothing is deleted. The large JSON columns of an old row are emptied and the row, with every
//! column a list or a summary shows (goal, title, state, summary, handoff path, status, exit code,
//! timings), is kept, so history never dangles. Each pass works in batches of [`PRUNE_BATCH`], one
//! statement per batch, each under [`retry_busy`] so a busy database is retried rather than lost.

use super::lifecycle::PRUNE_BATCH;
use crate::storage::{SETTLE_ATTEMPTS, SETTLE_PAUSE, is_busy, retry_busy};

/// Age past which a finished tree job (`state = 'finished'`) drops the bulk of its manifest
/// (records, attempts, disk samples, extra keys) and its contract. Branches and costs stay.
pub const TREE_JOB_RETENTION_DAYS: i64 = 30;

/// Age past which a closed work node (done, failed or handoff, with `closed_at`) drops its
/// `decisions` and `pointers` arrays. A `blocked` node may still be resumed, so it is never aged.
pub const WORK_NODE_RETENTION_DAYS: i64 = 30;

/// Age past which a verification run drops `output_tail`; the verdict, exit code and failed tests
/// stay. Shorter than the others because the tail is the biggest column and only useful while the
/// failure is being fixed.
pub const VERIFY_OUTPUT_RETENTION_DAYS: i64 = 14;

/// What one retention pass emptied.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct PrunedHotRows {
    pub tree_jobs: u64,
    pub work_nodes: u64,
    pub verify_outputs: u64,
}

/// Runs the three passes with the default ages.
pub async fn prune_hot_rows(
    pool: &sqlx::SqlitePool,
    now: chrono::DateTime<chrono::Utc>,
) -> sqlx::Result<PrunedHotRows> {
    prune_hot_rows_in_batches(
        pool,
        now,
        PRUNE_BATCH,
        TREE_JOB_RETENTION_DAYS,
        WORK_NODE_RETENTION_DAYS,
        VERIFY_OUTPUT_RETENTION_DAYS,
    )
    .await
}

/// [`prune_hot_rows`] with the batch size and the three ages explicit. An age or batch of zero
/// (or less) disables that pass.
pub(super) async fn prune_hot_rows_in_batches(
    pool: &sqlx::SqlitePool,
    now: chrono::DateTime<chrono::Utc>,
    batch: u64,
    tree_job_days: i64,
    work_node_days: i64,
    verify_days: i64,
) -> sqlx::Result<PrunedHotRows> {
    // RFC 3339 text on both sides, as `prune_transcripts` does: never SQLite's `datetime()`.
    let cutoff = |days: i64| (now - chrono::Duration::days(days)).to_rfc3339();
    let mut pruned = PrunedHotRows::default();
    if batch == 0 {
        return Ok(pruned);
    }
    if tree_job_days > 0 {
        pruned.tree_jobs = run_batches(
            pool,
            batch,
            // `retention_trimmed` marks a trimmed manifest so the next sweep skips it; the
            // `Manifest` model keeps unknown keys in `extra`, so it still deserializes.
            "UPDATE tree_jobs SET contract = NULL, manifest = json_object(\
                 'version', json_extract(manifest, '$.version'), \
                 'tree_id', json_extract(manifest, '$.tree_id'), \
                 'feature_branch', json_extract(manifest, '$.feature_branch'), \
                 'goal', json_extract(manifest, '$.goal'), \
                 'created_at', json_extract(manifest, '$.created_at'), \
                 'state', json_extract(manifest, '$.state'), \
                 'project_root', json_extract(manifest, '$.project_root'), \
                 'dirty_owner_files', json('[]'), \
                 'branches', json(COALESCE(json_extract(manifest, '$.branches'), '{}')), \
                 'records', json('[]'), 'attempts', json('{}'), \
                 'costs_gb', json(COALESCE(json_extract(manifest, '$.costs_gb'), '{}')), \
                 'disk_samples', json('[]'), 'park', NULL, 'retention_trimmed', json('true')) \
             WHERE id IN (SELECT id FROM tree_jobs \
                 WHERE state = 'finished' AND updated_at < ? \
                   AND json_valid(manifest) \
                   AND json_extract(manifest, '$.retention_trimmed') IS NULL \
                 LIMIT ?)",
            &cutoff(tree_job_days),
        )
        .await?;
    }
    if work_node_days > 0 {
        pruned.work_nodes = run_batches(
            pool,
            batch,
            "UPDATE work_nodes SET decisions = '[]', pointers = '[]' \
             WHERE id IN (SELECT id FROM work_nodes \
                 WHERE status IN ('done', 'failed', 'handoff') \
                   AND closed_at IS NOT NULL AND closed_at < ? \
                   AND (decisions <> '[]' OR pointers <> '[]') \
                 LIMIT ?)",
            &cutoff(work_node_days),
        )
        .await?;
    }
    if verify_days > 0 {
        pruned.verify_outputs = run_batches(
            pool,
            batch,
            "UPDATE verify_runs SET output_tail = NULL \
             WHERE id IN (SELECT id FROM verify_runs \
                 WHERE output_tail IS NOT NULL AND finished_at < ? LIMIT ?)",
            &cutoff(verify_days),
        )
        .await?;
    }
    Ok(pruned)
}

/// Runs `sql` (binds: cutoff, batch) until a batch changes fewer rows than the batch size.
async fn run_batches(
    pool: &sqlx::SqlitePool,
    batch: u64,
    sql: &'static str,
    cutoff: &str,
) -> sqlx::Result<u64> {
    let mut total = 0u64;
    loop {
        let done = retry_busy(SETTLE_ATTEMPTS, SETTLE_PAUSE, is_busy, || {
            sqlx::query(sql)
                .bind(cutoff)
                .bind(batch as i64)
                .execute(pool)
        })
        .await?
        .rows_affected();
        total += done;
        if done < batch {
            return Ok(total);
        }
        // Lets other writers in between two batches.
        tokio::task::yield_now().await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(text: &str) -> chrono::DateTime<chrono::Utc> {
        chrono::DateTime::parse_from_rfc3339(text)
            .unwrap()
            .with_timezone(&chrono::Utc)
    }

    async fn job(pool: &sqlx::SqlitePool, id: &str, state: &str, updated: &str) {
        let manifest = serde_json::json!({
            "version": 1, "tree_id": id, "feature_branch": "f", "goal": "g",
            "created_at": updated, "state": state, "project_root": "/p",
            "dirty_owner_files": ["a"], "branches": {"b": {
                "name": "b", "paths": [], "layer": "l", "base": null, "state": "merged",
                "git_branch": null, "worktree": null, "target_dir": null, "node_id": null,
                "gates": [], "reviews": [], "park": null
            }},
            "records": [{"x": 1}], "attempts": {"b": 1}, "costs_gb": {},
            "disk_samples": [1], "park": null
        });
        sqlx::query(
            "INSERT INTO tree_jobs (id, root_node_id, goal, state, manifest, contract, \
             created_at, updated_at) VALUES (?, ?, 'the goal', ?, ?, 'c', ?, ?)",
        )
        .bind(id)
        .bind(format!("root-{id}"))
        .bind(state)
        .bind(manifest.to_string())
        .bind(updated)
        .bind(updated)
        .execute(pool)
        .await
        .unwrap();
    }

    async fn node(pool: &sqlx::SqlitePool, id: &str, status: &str, closed: Option<&str>) {
        sqlx::query(
            "INSERT INTO work_nodes (id, root_id, depth, kind, title, goal, status, summary, \
             decisions, pointers, created_at, updated_at, closed_at) \
             VALUES (?, 'r', 1, 'leaf', 'the title', 'g', ?, 'the summary', '[\"d\"]', '[\"p\"]', \
             '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00', ?)",
        )
        .bind(id)
        .bind(status)
        .bind(closed)
        .execute(pool)
        .await
        .unwrap();
    }

    async fn verify(pool: &sqlx::SqlitePool, finished: &str) -> i64 {
        sqlx::query_scalar(
            "INSERT INTO verify_runs (worktree, scope, origin, requested_by, argv, status, \
             exit_code, duration_ms, started_at, finished_at, output_tail) \
             VALUES ('w', 'full', 'gate', 'gate', '[]', 'failed', 1, 5, ?, ?, 'tail') \
             RETURNING id",
        )
        .bind(finished)
        .bind(finished)
        .fetch_one(pool)
        .await
        .unwrap()
    }

    #[tokio::test]
    async fn old_finished_rows_are_trimmed_and_recent_or_open_ones_kept() {
        let pool = crate::testdb::fresh_pool().await;
        let now = at("2026-12-13T12:00:00+00:00");
        let old = "2026-10-01T00:00:00+00:00";
        let recent = "2026-12-10T00:00:00+00:00";
        job(&pool, "old-done", "finished", old).await;
        job(&pool, "recent-done", "finished", recent).await;
        job(&pool, "old-open", "running", old).await;
        node(&pool, "old-closed", "done", Some(old)).await;
        node(&pool, "recent-closed", "done", Some(recent)).await;
        node(&pool, "old-open", "running", None).await;
        node(&pool, "old-blocked", "blocked", Some(old)).await;
        let old_v = verify(&pool, old).await;
        let new_v = verify(&pool, recent).await;

        // Batch of 1 forces several statements per pass.
        let pruned = prune_hot_rows_in_batches(&pool, now, 1, 30, 30, 14)
            .await
            .unwrap();
        assert_eq!(
            pruned,
            PrunedHotRows {
                tree_jobs: 1,
                work_nodes: 1,
                verify_outputs: 1
            }
        );

        let (goal, state, manifest, contract): (String, String, String, Option<String>) =
            sqlx::query_as(
                "SELECT goal, state, manifest, contract FROM tree_jobs WHERE id = 'old-done'",
            )
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!((goal.as_str(), state.as_str()), ("the goal", "finished"));
        assert!(contract.is_none());
        let manifest: crate::tree_job::model::Manifest = serde_json::from_str(&manifest).unwrap();
        assert!(manifest.records.is_empty() && manifest.attempts.is_empty());
        assert_eq!(manifest.goal, "g");
        assert!(manifest.branches.contains_key("b"));
        for id in ["recent-done", "old-open"] {
            let (m, c): (String, Option<String>) =
                sqlx::query_as("SELECT manifest, contract FROM tree_jobs WHERE id = ?")
                    .bind(id)
                    .fetch_one(&pool)
                    .await
                    .unwrap();
            assert!(m.contains("\"records\""), "{id}");
            assert!(m.contains("\"x\""), "{id}");
            assert!(c.is_some(), "{id}");
        }

        let rows: Vec<(String, String, String, String, Option<String>)> = sqlx::query_as(
            "SELECT id, decisions, pointers, title, summary FROM work_nodes ORDER BY id",
        )
        .fetch_all(&pool)
        .await
        .unwrap();
        for (id, decisions, pointers, title, summary) in rows {
            assert_eq!(title, "the title");
            assert_eq!(summary.as_deref(), Some("the summary"));
            let trimmed = id == "old-closed";
            assert_eq!(decisions == "[]", trimmed, "{id}");
            assert_eq!(pointers == "[]", trimmed, "{id}");
        }

        for (id, trimmed) in [(old_v, true), (new_v, false)] {
            let (tail, status, exit): (Option<String>, String, Option<i64>) = sqlx::query_as(
                "SELECT output_tail, status, exit_code FROM verify_runs WHERE id = ?",
            )
            .bind(id)
            .fetch_one(&pool)
            .await
            .unwrap();
            assert_eq!(tail.is_none(), trimmed);
            assert_eq!((status.as_str(), exit), ("failed", Some(1)));
        }

        // A second pass has nothing left to do.
        let again = prune_hot_rows_in_batches(&pool, now, 1, 30, 30, 14)
            .await
            .unwrap();
        assert_eq!(again, PrunedHotRows::default());
    }

    #[tokio::test]
    async fn a_zero_age_disables_its_pass() {
        let pool = crate::testdb::fresh_pool().await;
        let now = at("2026-12-13T12:00:00+00:00");
        verify(&pool, "2026-01-01T00:00:00+00:00").await;
        let pruned = prune_hot_rows_in_batches(&pool, now, 10, 0, 0, 0)
            .await
            .unwrap();
        assert_eq!(pruned, PrunedHotRows::default());
    }
}
