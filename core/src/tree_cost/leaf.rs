//! What each leaf of a tree cost: the sum of its attempts, broken down by model.
//!
//! An attempt is one run of the leaf. The runs of a node are its current `work_nodes.run_id` united
//! with its `work_node_runs` history (migration 0270), the same union `tree_run_costs` counts, so a
//! hand-over or a resume stays one more attempt of the same leaf. Attempts are numbered in run
//! order and each keeps its own model, so a cheap attempt and a later, dearer one stay apart. No
//! cascade is recorded anywhere, so none is inferred here: a label is an ordinal and a model.
//!
//! Money is `runs.cost_usd` and nothing else: a run that reported none is counted in
//! `unmeasured_runs` and adds nothing (`ledger::tree_cost` prices those, and adds the judges). The
//! total input of a run is input + cache creation + cache read; `input_tokens` alone is only the
//! uncached part. `model` is what the run row records, `None` when it records none, and a model the
//! run's own subagents used is not split out.

use serde::Serialize;
use sqlx::SqlitePool;

/// The sums over a set of attempts.
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct Totals {
    pub attempts: i64,
    /// Attempts that reported no cost, a running one included; `cost_usd` leaves them out.
    pub unmeasured_runs: i64,
    pub cost_usd: f64,
    pub input_tokens: i64,
    pub cache_creation_tokens: i64,
    pub cache_read_tokens: i64,
    pub total_input_tokens: i64,
    pub output_tokens: i64,
}

impl Totals {
    fn add(&mut self, attempt: &Attempt) {
        self.attempts += 1;
        self.unmeasured_runs += i64::from(attempt.cost_usd.is_none());
        self.cost_usd += attempt.cost_usd.unwrap_or(0.0);
        self.input_tokens += attempt.input_tokens;
        self.cache_creation_tokens += attempt.cache_creation_tokens;
        self.cache_read_tokens += attempt.cache_read_tokens;
        self.total_input_tokens += attempt.total_input_tokens;
        self.output_tokens += attempt.output_tokens;
    }
}

/// One run of a leaf.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Attempt {
    /// 1 for the leaf's first run.
    pub attempt: usize,
    pub run_id: i64,
    pub status: String,
    pub model: Option<String>,
    pub effort: Option<String>,
    pub runner: Option<String>,
    pub cost_usd: Option<f64>,
    pub input_tokens: i64,
    pub cache_creation_tokens: i64,
    pub cache_read_tokens: i64,
    pub total_input_tokens: i64,
    pub output_tokens: i64,
}

/// The attempts of one leaf that ran the same model.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ModelTotals {
    pub model: Option<String>,
    #[serde(flatten)]
    pub totals: Totals,
}

/// One leaf that has run at least once.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct LeafCost {
    pub node_id: String,
    pub title: String,
    pub status: String,
    pub total: Totals,
    /// In the order each model first ran.
    pub by_model: Vec<ModelTotals>,
    pub attempts: Vec<Attempt>,
}

#[derive(sqlx::FromRow)]
struct AttemptRow {
    node_id: String,
    title: String,
    node_status: String,
    run_id: i64,
    status: String,
    model: Option<String>,
    effort: Option<String>,
    runner: Option<String>,
    cost_usd: Option<f64>,
    input_tokens: i64,
    cache_creation_tokens: i64,
    cache_read_tokens: i64,
    output_tokens: i64,
}

/// One parameter, `?1`, the root id. The filter sits inside each arm of the union for the reason
/// given on `ledger::TREE_RUN_COSTS_BY_ROOT_SQL`.
const LEAF_ATTEMPTS_SQL: &str = "\
SELECT n.id AS node_id, n.title AS title, n.status AS node_status,
       r.id AS run_id, r.status AS status, r.model AS model, r.effort AS effort,
       r.runner AS runner, r.cost_usd AS cost_usd,
       COALESCE(r.input_tokens, 0) AS input_tokens,
       COALESCE(r.cache_creation_tokens, 0) AS cache_creation_tokens,
       COALESCE(r.cache_read_tokens, 0) AS cache_read_tokens,
       COALESCE(r.output_tokens, 0) AS output_tokens
FROM (
    SELECT n.id AS node_id, CAST(n.run_id AS INTEGER) AS run_id
    FROM work_nodes n
    WHERE n.root_id = ?1 AND n.kind = 'leaf' AND n.run_id IS NOT NULL
    UNION
    SELECT h.node_id AS node_id, h.run_id AS run_id
    FROM work_node_runs h
    JOIN work_nodes n ON n.id = h.node_id
    WHERE n.root_id = ?1 AND n.kind = 'leaf'
) ids
JOIN work_nodes n ON n.id = ids.node_id
JOIN runs r ON r.id = ids.run_id
ORDER BY n.created_at, n.id, r.id";

/// The leaves of the tree rooted at `root_id` that have run, oldest node first. A leaf that never
/// launched a run is not listed.
pub async fn leaf_costs(pool: &SqlitePool, root_id: &str) -> sqlx::Result<Vec<LeafCost>> {
    let rows: Vec<AttemptRow> = sqlx::query_as(LEAF_ATTEMPTS_SQL)
        .bind(root_id)
        .fetch_all(pool)
        .await?;

    let mut leaves: Vec<LeafCost> = Vec::new();
    for row in rows {
        if leaves.last().is_none_or(|leaf| leaf.node_id != row.node_id) {
            leaves.push(LeafCost {
                node_id: row.node_id,
                title: row.title,
                status: row.node_status,
                total: Totals::default(),
                by_model: Vec::new(),
                attempts: Vec::new(),
            });
        }
        let Some(leaf) = leaves.last_mut() else {
            continue;
        };
        let attempt = Attempt {
            attempt: leaf.attempts.len() + 1,
            run_id: row.run_id,
            status: row.status,
            model: row.model,
            effort: row.effort,
            runner: row.runner,
            cost_usd: row.cost_usd,
            input_tokens: row.input_tokens,
            cache_creation_tokens: row.cache_creation_tokens,
            cache_read_tokens: row.cache_read_tokens,
            total_input_tokens: row.input_tokens
                + row.cache_creation_tokens
                + row.cache_read_tokens,
            output_tokens: row.output_tokens,
        };
        leaf.total.add(&attempt);
        match leaf.by_model.iter_mut().find(|m| m.model == attempt.model) {
            Some(model) => model.totals.add(&attempt),
            None => {
                let mut totals = Totals::default();
                totals.add(&attempt);
                leaf.by_model.push(ModelTotals {
                    model: attempt.model.clone(),
                    totals,
                });
            }
        }
        leaf.attempts.push(attempt);
    }
    Ok(leaves)
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: &str = "2026-10-30T10:00:00+00:00";
    const EPSILON: f64 = 1e-9;

    async fn insert_node(
        pool: &SqlitePool,
        id: &str,
        root_id: &str,
        kind: &str,
        run_id: Option<i64>,
    ) {
        sqlx::query(
            "INSERT INTO work_nodes (id, root_id, depth, kind, title, goal, status, run_id, created_at, updated_at) \
             VALUES (?, ?, 0, ?, 't', 'g', 'done', ?, ?, ?)",
        )
        .bind(id)
        .bind(root_id)
        .bind(kind)
        .bind(run_id.map(|run| run.to_string()))
        .bind(NOW)
        .bind(NOW)
        .execute(pool)
        .await
        .unwrap();
    }

    async fn past_run(pool: &SqlitePool, node_id: &str, run_id: i64) {
        sqlx::query("INSERT INTO work_node_runs (node_id, run_id) VALUES (?, ?)")
            .bind(node_id)
            .bind(run_id)
            .execute(pool)
            .await
            .unwrap();
    }

    /// A run with 100 uncached, 20 cache creation, 10 cache read and 5 output tokens.
    async fn insert_run(pool: &SqlitePool, model: Option<&str>, cost: Option<f64>) -> i64 {
        sqlx::query(
            "INSERT INTO runs (prompt, status, model, cost_usd, created_at, input_tokens, \
             output_tokens, cache_creation_tokens, cache_read_tokens) \
             VALUES ('p', 'completed', ?, ?, ?, 100, 5, 20, 10)",
        )
        .bind(model)
        .bind(cost)
        .bind(NOW)
        .execute(pool)
        .await
        .unwrap()
        .last_insert_rowid()
    }

    #[tokio::test]
    async fn leaf_sum_equals_the_sum_of_its_runs() {
        let pool = crate::testdb::fresh_pool().await;
        let first = insert_run(&pool, Some("cheap"), Some(0.1)).await;
        let second = insert_run(&pool, Some("dear"), Some(0.7)).await;
        let third = insert_run(&pool, Some("cheap"), Some(0.2)).await;
        let other = insert_run(&pool, Some("cheap"), Some(9.0)).await;
        // The current run is also in the history, and must count once.
        insert_node(&pool, "leaf-1", "root-1", "leaf", Some(third)).await;
        for run in [first, second, third] {
            past_run(&pool, "leaf-1", run).await;
        }
        insert_node(&pool, "leaf-2", "root-1", "leaf", Some(other)).await;

        let leaves = leaf_costs(&pool, "root-1").await.unwrap();

        assert_eq!(leaves.len(), 2);
        for leaf in &leaves {
            let ids: Vec<i64> = leaf.attempts.iter().map(|a| a.run_id).collect();
            let mut expected = 0.0;
            for id in &ids {
                let cost: f64 = sqlx::query_scalar("SELECT cost_usd FROM runs WHERE id = ?")
                    .bind(id)
                    .fetch_one(&pool)
                    .await
                    .unwrap();
                expected += cost;
            }
            assert!((leaf.total.cost_usd - expected).abs() < EPSILON);
            let by_model: f64 = leaf.by_model.iter().map(|m| m.totals.cost_usd).sum();
            assert!((by_model - expected).abs() < EPSILON);
        }
        assert_eq!(leaves[0].total.attempts, 3);
        assert!((leaves[0].total.cost_usd - 1.0).abs() < EPSILON);
    }

    #[tokio::test]
    async fn attempts_are_numbered_and_split_by_model() {
        let pool = crate::testdb::fresh_pool().await;
        let cheap = insert_run(&pool, Some("cheap"), Some(0.1)).await;
        let dear = insert_run(&pool, Some("dear"), Some(0.7)).await;
        let unrecorded = insert_run(&pool, None, None).await;
        insert_node(&pool, "leaf-1", "root-1", "leaf", Some(unrecorded)).await;
        past_run(&pool, "leaf-1", cheap).await;
        past_run(&pool, "leaf-1", dear).await;

        let leaf = leaf_costs(&pool, "root-1").await.unwrap().remove(0);

        let labels: Vec<(usize, i64, Option<&str>)> = leaf
            .attempts
            .iter()
            .map(|a| (a.attempt, a.run_id, a.model.as_deref()))
            .collect();
        assert_eq!(
            labels,
            [
                (1, cheap, Some("cheap")),
                (2, dear, Some("dear")),
                (3, unrecorded, None)
            ]
        );
        assert_eq!(leaf.by_model.len(), 3);
        assert_eq!(leaf.total.unmeasured_runs, 1);
        assert_eq!(leaf.by_model[2].totals.unmeasured_runs, 1);
        // Total input counts the cache fields, per attempt and summed.
        assert_eq!(leaf.attempts[0].total_input_tokens, 130);
        assert_eq!(leaf.total.total_input_tokens, 390);
        assert_eq!(leaf.total.input_tokens, 300);
        assert_eq!(leaf.total.cache_creation_tokens, 60);
        assert_eq!(leaf.total.cache_read_tokens, 30);
        assert_eq!(leaf.total.output_tokens, 15);
    }

    #[tokio::test]
    async fn ten_leaves_with_several_attempts_each_add_up_to_their_runs() {
        let pool = crate::testdb::fresh_pool().await;
        // Per leaf: two or three cheap attempts, then one on the escalated model.
        let mut seeded: Vec<(String, Vec<i64>, usize)> = Vec::new();
        for n in 0..10 {
            let id = format!("leaf-{n:02}");
            let cheap = 2 + n % 2;
            let mut runs = Vec::new();
            for attempt in 0..=cheap {
                let model = if attempt < cheap {
                    "cheap"
                } else {
                    "escalated"
                };
                let cost = 0.01 * (n * 10 + attempt + 1) as f64;
                runs.push(insert_run(&pool, Some(model), Some(cost)).await);
            }
            insert_node(&pool, &id, "root-1", "leaf", runs.last().copied()).await;
            for run in &runs[..cheap] {
                past_run(&pool, &id, *run).await;
            }
            seeded.push((id, runs, cheap));
        }

        let leaves = leaf_costs(&pool, "root-1").await.unwrap();

        assert_eq!(leaves.len(), 10);
        for (leaf, (id, runs, cheap)) in leaves.iter().zip(&seeded) {
            assert_eq!(&leaf.node_id, id);
            let listed: Vec<i64> = leaf.attempts.iter().map(|a| a.run_id).collect();
            assert_eq!(&listed, runs);

            let mut cost = 0.0;
            let mut total_input = 0;
            for run in runs {
                let (run_cost, run_input): (f64, i64) = sqlx::query_as(
                    "SELECT cost_usd, input_tokens + cache_creation_tokens + cache_read_tokens \
                     FROM runs WHERE id = ?",
                )
                .bind(run)
                .fetch_one(&pool)
                .await
                .unwrap();
                cost += run_cost;
                total_input += run_input;
            }
            assert!((leaf.total.cost_usd - cost).abs() < EPSILON);
            assert_eq!(leaf.total.total_input_tokens, total_input);

            let by_model: Vec<(Option<&str>, i64)> = leaf
                .by_model
                .iter()
                .map(|m| (m.model.as_deref(), m.totals.attempts))
                .collect();
            assert_eq!(
                by_model,
                [(Some("cheap"), *cheap as i64), (Some("escalated"), 1)]
            );
            let split: f64 = leaf.by_model.iter().map(|m| m.totals.cost_usd).sum();
            assert!((split - cost).abs() < EPSILON);
        }
    }

    #[tokio::test]
    async fn only_leaves_of_the_asked_tree_that_ran_are_listed() {
        let pool = crate::testdb::fresh_pool().await;
        let own = insert_run(&pool, None, Some(1.0)).await;
        let root_run = insert_run(&pool, None, Some(2.0)).await;
        let foreign = insert_run(&pool, None, Some(3.0)).await;
        insert_node(&pool, "root-1", "root-1", "root", Some(root_run)).await;
        insert_node(&pool, "leaf-1", "root-1", "leaf", Some(own)).await;
        insert_node(&pool, "leaf-idle", "root-1", "leaf", None).await;
        insert_node(&pool, "leaf-other", "root-2", "leaf", Some(foreign)).await;

        let leaves = leaf_costs(&pool, "root-1").await.unwrap();

        let ids: Vec<&str> = leaves.iter().map(|l| l.node_id.as_str()).collect();
        assert_eq!(ids, ["leaf-1"]);
        assert!(leaf_costs(&pool, "unknown").await.unwrap().is_empty());
    }
}
