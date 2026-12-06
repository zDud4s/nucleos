//! Read queries over task metrics: the four metrics that judge a workflow change, aggregated per
//! window and per comparability bucket (size class). A window holds the tasks integrated in
//! `[from, to)`; a baseline window and a test window are two calls.

use std::collections::{BTreeMap, HashMap};

use chrono::{DateTime, Utc};
use serde::Serialize;
use sqlx::SqlitePool;

use super::model::{InterventionKind, SizeClass};

/// The four metrics of the tasks of one size class integrated in a window.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct BucketMetrics {
    pub size_class: SizeClass,
    pub tasks: i64,
    /// Request → integration, in seconds.
    pub median_duration_secs: f64,
    pub mean_duration_secs: f64,
    pub mean_tokens: f64,
    pub mean_cost_usd: f64,
    /// Tasks whose memory flag is known, and how many of those had memory within budget.
    pub memory_known: i64,
    pub memory_in_budget: i64,
    pub interventions: i64,
    pub interventions_per_task: f64,
    pub interventions_by_kind: BTreeMap<InterventionKind, i64>,
}

/// One window of a project: its buckets, ordered by size class. An empty window has no buckets.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct WindowMetrics {
    pub from: DateTime<Utc>,
    pub to: DateTime<Utc>,
    pub buckets: Vec<BucketMetrics>,
}

impl WindowMetrics {
    pub fn bucket(&self, class: SizeClass) -> Option<&BucketMetrics> {
        self.buckets.iter().find(|b| b.size_class == class)
    }

    pub fn total_tasks(&self) -> i64 {
        self.buckets.iter().map(|b| b.tasks).sum()
    }
}

struct TaskRow {
    id: String,
    class: SizeClass,
    duration_secs: f64,
    tokens: i64,
    cost_usd: f64,
    memory_in_budget: Option<i64>,
}

fn median(sorted: &[f64]) -> f64 {
    let n = sorted.len();
    if n % 2 == 1 {
        sorted[n / 2]
    } else {
        (sorted[n / 2 - 1] + sorted[n / 2]) / 2.0
    }
}

/// One `task_metrics` row as selected: id, size class, requested_at, integrated_at, tokens,
/// cost_usd, memory_in_budget.
type RawRow = (String, String, String, String, i64, f64, Option<i64>);

/// The metrics of `project_id`'s tasks integrated in `[from, to)`, grouped by size class. A task
/// with an unreadable timestamp or an unknown class is left out rather than guessed.
pub async fn window_metrics(
    pool: &SqlitePool,
    project_id: &str,
    from: DateTime<Utc>,
    to: DateTime<Utc>,
) -> sqlx::Result<WindowMetrics> {
    let rows: Vec<RawRow> = sqlx::query_as(
        "SELECT id, size_class, requested_at, integrated_at, tokens, cost_usd, memory_in_budget \
         FROM task_metrics WHERE project_id = ? AND integrated_at IS NOT NULL",
    )
    .bind(project_id)
    .fetch_all(pool)
    .await?;
    let parse = |value: &str| {
        DateTime::parse_from_rfc3339(value)
            .ok()
            .map(|dt| dt.with_timezone(&Utc))
    };
    let tasks: Vec<TaskRow> = rows
        .into_iter()
        .filter_map(
            |(id, class, requested, integrated, tokens, cost_usd, memory)| {
                let (requested, integrated) = (parse(&requested)?, parse(&integrated)?);
                if integrated < from || integrated >= to {
                    return None;
                }
                Some(TaskRow {
                    id,
                    class: SizeClass::parse(&class)?,
                    duration_secs: (integrated - requested).num_milliseconds() as f64 / 1000.0,
                    tokens,
                    cost_usd,
                    memory_in_budget: memory,
                })
            },
        )
        .collect();

    let counts: Vec<(String, String, i64)> = sqlx::query_as(
        "SELECT i.task_id, i.kind, COUNT(*) FROM task_interventions i \
         JOIN task_metrics t ON t.id = i.task_id WHERE t.project_id = ? \
         GROUP BY i.task_id, i.kind",
    )
    .bind(project_id)
    .fetch_all(pool)
    .await?;
    let mut by_task: HashMap<String, Vec<(InterventionKind, i64)>> = HashMap::new();
    for (task_id, kind, count) in counts {
        if let Some(kind) = InterventionKind::parse(&kind) {
            by_task.entry(task_id).or_default().push((kind, count));
        }
    }

    let mut grouped: BTreeMap<SizeClass, Vec<&TaskRow>> = BTreeMap::new();
    for task in &tasks {
        grouped.entry(task.class).or_default().push(task);
    }
    let buckets = grouped
        .into_iter()
        .map(|(class, group)| {
            let n = group.len() as f64;
            let mut durations: Vec<f64> = group.iter().map(|t| t.duration_secs).collect();
            durations.sort_by(f64::total_cmp);
            let mut by_kind = BTreeMap::new();
            for task in &group {
                for (kind, count) in by_task.get(&task.id).into_iter().flatten() {
                    *by_kind.entry(*kind).or_insert(0) += count;
                }
            }
            let interventions: i64 = by_kind.values().sum();
            BucketMetrics {
                size_class: class,
                tasks: group.len() as i64,
                median_duration_secs: median(&durations),
                mean_duration_secs: durations.iter().sum::<f64>() / n,
                mean_tokens: group.iter().map(|t| t.tokens as f64).sum::<f64>() / n,
                mean_cost_usd: group.iter().map(|t| t.cost_usd).sum::<f64>() / n,
                memory_known: group
                    .iter()
                    .filter(|t| t.memory_in_budget.is_some())
                    .count() as i64,
                memory_in_budget: group
                    .iter()
                    .filter(|t| t.memory_in_budget == Some(1))
                    .count() as i64,
                interventions,
                interventions_per_task: interventions as f64 / n,
                interventions_by_kind: by_kind,
            }
        })
        .collect();
    Ok(WindowMetrics { from, to, buckets })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(value: &str) -> DateTime<Utc> {
        DateTime::parse_from_rfc3339(value)
            .unwrap()
            .with_timezone(&Utc)
    }

    #[allow(clippy::too_many_arguments)]
    async fn task(
        pool: &SqlitePool,
        id: &str,
        class: &str,
        requested: &str,
        integrated: Option<&str>,
        tokens: i64,
        cost: f64,
        memory: Option<i64>,
    ) {
        sqlx::query(
            "INSERT INTO task_metrics (id, project_id, source, size_class, requested_at, integrated_at, \
                tokens, cost_usd, memory_in_budget, created_at, updated_at) \
             VALUES (?, 'p', 'tree', ?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(id)
        .bind(class)
        .bind(requested)
        .bind(integrated)
        .bind(tokens)
        .bind(cost)
        .bind(memory)
        .bind(requested)
        .bind(requested)
        .execute(pool)
        .await
        .unwrap();
    }

    async fn intervene(pool: &SqlitePool, task: &str, kind: &str, n: usize) {
        for i in 0..n {
            sqlx::query(
                "INSERT INTO task_interventions (task_id, kind, at, source, source_ref) \
                 VALUES (?, ?, '2026-11-01T00:00:00+00:00', 'prompt', ?)",
            )
            .bind(task)
            .bind(kind)
            .bind(format!("{task}-{kind}-{i}"))
            .execute(pool)
            .await
            .unwrap();
        }
    }

    #[tokio::test]
    async fn aggregates_the_four_metrics_per_size_bucket() {
        let pool = crate::testdb::fresh_pool().await;
        // Medium: 1h, 2h and 6h tasks.
        task(
            &pool,
            "a",
            "medium",
            "2026-11-01T10:00:00Z",
            Some("2026-11-01T11:00:00Z"),
            100,
            1.0,
            Some(1),
        )
        .await;
        task(
            &pool,
            "b",
            "medium",
            "2026-11-01T10:00:00Z",
            Some("2026-11-01T12:00:00Z"),
            300,
            3.0,
            Some(0),
        )
        .await;
        task(
            &pool,
            "c",
            "medium",
            "2026-11-01T10:00:00Z",
            Some("2026-11-01T16:00:00Z"),
            200,
            2.0,
            None,
        )
        .await;
        // Small, in the window.
        task(
            &pool,
            "d",
            "small",
            "2026-11-02T10:00:00Z",
            Some("2026-11-02T10:30:00Z"),
            10,
            0.1,
            Some(1),
        )
        .await;
        intervene(&pool, "a", "status_ping", 2).await;
        intervene(&pool, "b", "approval", 1).await;
        intervene(&pool, "b", "correction", 1).await;

        let window = window_metrics(
            &pool,
            "p",
            at("2026-11-01T00:00:00Z"),
            at("2026-11-03T00:00:00Z"),
        )
        .await
        .unwrap();
        assert_eq!(window.total_tasks(), 4);
        assert_eq!(window.buckets.len(), 2);

        let medium = window.bucket(SizeClass::Medium).unwrap();
        assert_eq!(medium.tasks, 3);
        assert_eq!(medium.median_duration_secs, 7200.0);
        assert_eq!(medium.mean_duration_secs, 3.0 * 3600.0);
        assert_eq!(medium.mean_tokens, 200.0);
        assert!((medium.mean_cost_usd - 2.0).abs() < 1e-9);
        assert_eq!((medium.memory_known, medium.memory_in_budget), (2, 1));
        assert_eq!(medium.interventions, 4);
        assert!((medium.interventions_per_task - 4.0 / 3.0).abs() < 1e-9);
        assert_eq!(
            medium.interventions_by_kind[&InterventionKind::StatusPing],
            2
        );
        assert_eq!(
            medium.interventions_by_kind[&InterventionKind::Correction],
            1
        );

        let small = window.bucket(SizeClass::Small).unwrap();
        assert_eq!(small.tasks, 1);
        assert_eq!(small.interventions, 0);
        assert_eq!(small.interventions_per_task, 0.0);
    }

    #[tokio::test]
    async fn window_is_half_open_and_skips_open_tasks() {
        let pool = crate::testdb::fresh_pool().await;
        task(
            &pool,
            "in",
            "small",
            "2026-11-01T10:00:00Z",
            Some("2026-11-02T00:00:00Z"),
            1,
            0.0,
            None,
        )
        .await;
        task(
            &pool,
            "out",
            "small",
            "2026-11-01T10:00:00Z",
            Some("2026-11-03T00:00:00Z"),
            1,
            0.0,
            None,
        )
        .await;
        task(
            &pool,
            "open",
            "small",
            "2026-11-01T10:00:00Z",
            None,
            1,
            0.0,
            None,
        )
        .await;

        let window = window_metrics(
            &pool,
            "p",
            at("2026-11-02T00:00:00Z"),
            at("2026-11-03T00:00:00Z"),
        )
        .await
        .unwrap();
        assert_eq!(window.total_tasks(), 1, "only `in` lands in [from, to)");

        let empty = window_metrics(
            &pool,
            "other",
            at("2026-11-01T00:00:00Z"),
            at("2026-12-01T00:00:00Z"),
        )
        .await
        .unwrap();
        assert!(empty.buckets.is_empty());
    }
}
