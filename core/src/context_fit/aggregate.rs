//! The context-fit aggregate: what one tree (or one window of trees) adds up to, read from the
//! stored `node_context_fit` cards. It is the one reader of two criteria of the tree-autonomy spec
//! that used to be measured by standalone scripts:
//!
//! - criterion 12, the initial context a leaf starts with (the median of `given.initial_context`
//!   over the leaf nodes' cards), and
//! - criterion 31, autonomy (a tree that finished without an owner decision; machine origins are
//!   `auto_default` and `agent`).
//!
//! The shares and counts here are arithmetic over the cards; no threshold of spec §5 lives here.

use serde::Serialize;
use serde_json::Value;
use sqlx::SqlitePool;

use super::Verdict;
use super::store::{Row, tree_rows};

/// Decision origins that are not the owner: the daemon's auto default and an agent's own answer.
const MACHINE_ORIGINS: [&str; 2] = ["auto_default", "agent"];

/// The node a tree's fit is worst at: the most verdicts, then the most fired signals, then the id.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct WorstNode {
    pub node_id: String,
    pub verdicts: Vec<String>,
    pub signals: Vec<String>,
}

/// Criterion 12: the initial context of the leaves.
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct InitialContext {
    /// Leaf nodes whose card knows their initial context.
    pub leaves: u32,
    pub median: Option<f64>,
}

/// Criterion 31 for one tree.
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct TreeAutonomy {
    /// The tree's job exists and is no longer open.
    pub finished: bool,
    /// `None` while the tree has not finished.
    pub without_intervention: Option<bool>,
}

/// What one tree's cards add up to.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct TreeAggregate {
    pub tree_id: String,
    pub nodes: u32,
    pub fit: u32,
    pub under: u32,
    pub over: u32,
    pub split: u32,
    pub fit_fraction: f64,
    pub under_fraction: f64,
    pub over_fraction: f64,
    pub split_fraction: f64,
    pub tokens: u64,
    pub tokens_per_node: f64,
    pub worst_node: Option<WorstNode>,
    pub initial_context: InitialContext,
    pub autonomy: TreeAutonomy,
}

fn fraction(part: u32, whole: u32) -> f64 {
    if whole == 0 {
        0.0
    } else {
        f64::from(part) / f64::from(whole)
    }
}

/// The middle of `values`: the middle one, or the mean of the two middle ones.
fn median(mut values: Vec<f64>) -> Option<f64> {
    if values.is_empty() {
        return None;
    }
    values.sort_by(f64::total_cmp);
    let mid = values.len() / 2;
    Some(if values.len() % 2 == 1 {
        values[mid]
    } else {
        (values[mid - 1] + values[mid]) / 2.0
    })
}

fn initial_of(row: &Row) -> Option<f64> {
    row.given.get("initial_context").and_then(Value::as_f64)
}

fn tokens_of(row: &Row) -> u64 {
    row.used.get("tokens").and_then(Value::as_u64).unwrap_or(0)
}

/// Pure half: the aggregate of `rows`, where `leaves` holds the ids of the rows that are leaves.
pub fn aggregate(
    tree_id: &str,
    rows: &[Row],
    leaves: &[String],
    autonomy: TreeAutonomy,
) -> TreeAggregate {
    let nodes = rows.len() as u32;
    let has = |row: &Row, verdict: Verdict| row.verdicts.iter().any(|v| v == verdict.as_str());
    let count = |verdict: Verdict| rows.iter().filter(|r| has(r, verdict)).count() as u32;
    let fit = rows.iter().filter(|r| r.verdicts.is_empty()).count() as u32;
    let (under, over, split) = (
        count(Verdict::Under),
        count(Verdict::Over),
        count(Verdict::Split),
    );
    let tokens: u64 = rows.iter().map(tokens_of).sum();
    let worst_node = rows
        .iter()
        .filter(|r| !r.verdicts.is_empty())
        .max_by(|a, b| {
            (a.verdicts.len(), a.evidence.len())
                .cmp(&(b.verdicts.len(), b.evidence.len()))
                // Ties go to the smaller id, so the answer does not depend on row order.
                .then_with(|| b.node_id.cmp(&a.node_id))
        })
        .map(|r| WorstNode {
            node_id: r.node_id.clone(),
            verdicts: r.verdicts.clone(),
            signals: r.evidence.iter().map(|e| e.signal.to_owned()).collect(),
        });
    let initials: Vec<f64> = rows
        .iter()
        .filter(|r| leaves.contains(&r.node_id))
        .filter_map(initial_of)
        .collect();
    TreeAggregate {
        tree_id: tree_id.to_owned(),
        nodes,
        fit,
        under,
        over,
        split,
        fit_fraction: fraction(fit, nodes),
        under_fraction: fraction(under, nodes),
        over_fraction: fraction(over, nodes),
        split_fraction: fraction(split, nodes),
        tokens,
        tokens_per_node: if nodes == 0 {
            0.0
        } else {
            tokens as f64 / f64::from(nodes)
        },
        worst_node,
        initial_context: InitialContext {
            leaves: initials.len() as u32,
            median: median(initials),
        },
        autonomy,
    }
}

/// Ids of the leaf nodes of one tree.
async fn leaf_ids(pool: &SqlitePool, tree_id: &str) -> Result<Vec<String>, sqlx::Error> {
    sqlx::query_scalar("SELECT id FROM work_nodes WHERE root_id = ? AND kind = 'leaf'")
        .bind(tree_id)
        .fetch_all(pool)
        .await
}

/// Whether the job of `tree_id` finished, and whether the owner stayed out of it.
async fn tree_autonomy(pool: &SqlitePool, tree_id: &str) -> Result<TreeAutonomy, sqlx::Error> {
    let job: Option<(String, String)> =
        sqlx::query_as("SELECT id, state FROM tree_jobs WHERE root_node_id = ?")
            .bind(tree_id)
            .fetch_optional(pool)
            .await?;
    let Some((job_id, state)) = job else {
        return Ok(TreeAutonomy::default());
    };
    if state == "open" {
        return Ok(TreeAutonomy::default());
    }
    let owner: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM decisions WHERE tree_id = ?1 AND answer IS NOT NULL \
         AND COALESCE(origin, '') NOT IN (?2, ?3)",
    )
    .bind(&job_id)
    .bind(MACHINE_ORIGINS[0])
    .bind(MACHINE_ORIGINS[1])
    .fetch_one(pool)
    .await?;
    Ok(TreeAutonomy {
        finished: true,
        without_intervention: Some(owner == 0),
    })
}

/// The aggregate of one tree, from its stored cards.
pub async fn tree_aggregate(
    pool: &SqlitePool,
    tree_id: &str,
) -> Result<TreeAggregate, sqlx::Error> {
    let rows = tree_rows(pool, tree_id).await?;
    let leaves = leaf_ids(pool, tree_id).await?;
    let autonomy = tree_autonomy(pool, tree_id).await?;
    Ok(aggregate(tree_id, &rows, &leaves, autonomy))
}

/// Criterion 31 over a window: the trees that finished and the ones among them without an owner
/// decision.
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct Autonomy {
    pub terminated: u32,
    pub without_intervention: u32,
    pub rate: Option<f64>,
}

/// Criteria 12 and 31 over a window, as `/analytics/context-fit` carries them.
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct Criteria {
    pub initial_context: InitialContext,
    pub autonomy: Autonomy,
}

/// The criteria of the window starting at `since` (RFC 3339).
pub async fn criteria(pool: &SqlitePool, since: &str) -> Result<Criteria, sqlx::Error> {
    let cards: Vec<(String,)> = sqlx::query_as(
        "SELECT f.given FROM node_context_fit f JOIN work_nodes n ON n.id = f.node_id \
         WHERE n.kind = 'leaf' AND f.computed_at >= ?",
    )
    .bind(since)
    .fetch_all(pool)
    .await?;
    let initials: Vec<f64> = cards
        .iter()
        .filter_map(|(given,)| serde_json::from_str::<Value>(given).ok())
        .filter_map(|given| given.get("initial_context").and_then(Value::as_f64))
        .collect();
    let terminated: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM tree_jobs WHERE state <> 'open' AND updated_at >= ?",
    )
    .bind(since)
    .fetch_one(pool)
    .await?;
    let intervened: i64 = sqlx::query_scalar(
        "SELECT COUNT(DISTINCT d.tree_id) FROM decisions d JOIN tree_jobs j ON j.id = d.tree_id \
         WHERE j.state <> 'open' AND j.updated_at >= ?1 AND d.answer IS NOT NULL \
         AND COALESCE(d.origin, '') NOT IN (?2, ?3)",
    )
    .bind(since)
    .bind(MACHINE_ORIGINS[0])
    .bind(MACHINE_ORIGINS[1])
    .fetch_one(pool)
    .await?;
    let terminated = terminated as u32;
    let without = terminated.saturating_sub(intervened as u32);
    Ok(Criteria {
        initial_context: InitialContext {
            leaves: initials.len() as u32,
            median: median(initials),
        },
        autonomy: Autonomy {
            terminated,
            without_intervention: without,
            rate: (terminated > 0).then(|| fraction(without, terminated)),
        },
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::context_fit::Evidence;
    use serde_json::json;

    fn row(
        id: &str,
        verdicts: &[&str],
        signals: &[&'static str],
        initial: i64,
        tokens: u64,
    ) -> Row {
        Row {
            node_id: id.to_owned(),
            tree_id: "t".to_owned(),
            layer: "core".to_owned(),
            verdicts: verdicts.iter().map(|v| (*v).to_owned()).collect(),
            evidence: signals
                .iter()
                .map(|s| Evidence {
                    signal: s,
                    value: 1.0,
                    threshold: 0.0,
                })
                .collect(),
            given: json!({ "initial_context": initial }),
            used: json!({ "tokens": tokens }),
            rules_version: 2,
            computed_at: "2026-12-01T00:00:00+00:00".to_owned(),
        }
    }

    #[test]
    fn fractions_tokens_per_node_and_the_worst_node() {
        let rows = vec![
            row("a", &[], &[], 100, 1000),
            row("b", &["under"], &["u2"], 300, 2000),
            row("c", &["over", "split"], &["o1", "s1", "s2"], 200, 3000),
            row("d", &[], &[], 400, 2000),
        ];
        let leaves: Vec<String> = ["a", "b", "c"].iter().map(|s| (*s).to_owned()).collect();
        let agg = aggregate("t", &rows, &leaves, TreeAutonomy::default());
        assert_eq!(
            (agg.nodes, agg.fit, agg.under, agg.over, agg.split),
            (4, 2, 1, 1, 1)
        );
        assert_eq!(agg.fit_fraction, 0.5);
        assert_eq!(agg.under_fraction, 0.25);
        assert_eq!(agg.tokens, 8000);
        assert_eq!(agg.tokens_per_node, 2000.0);
        assert_eq!(agg.worst_node.unwrap().node_id, "c");
        // Criterion 12: the median over the leaves only (d is not a leaf).
        assert_eq!(agg.initial_context.leaves, 3);
        assert_eq!(agg.initial_context.median, Some(200.0));
    }

    #[test]
    fn an_empty_tree_is_all_zeroes_and_has_no_worst_node() {
        let agg = aggregate("t", &[], &[], TreeAutonomy::default());
        assert_eq!(agg.nodes, 0);
        assert_eq!(agg.fit_fraction, 0.0);
        assert_eq!(agg.tokens_per_node, 0.0);
        assert!(agg.worst_node.is_none());
        assert_eq!(agg.initial_context.median, None);
    }

    #[test]
    fn the_median_of_an_even_count_is_the_mean_of_the_middle_two() {
        assert_eq!(median(vec![4.0, 1.0, 3.0, 2.0]), Some(2.5));
    }

    /// A root with two leaves, their cards stored, and a tree job in `state`.
    async fn stored_tree(state: &str) -> (SqlitePool, String) {
        use crate::work_nodes::{NodeLimits, OpenArgs};
        let pool = crate::testdb::fresh_pool().await;
        let open = |parent: Option<String>, kind: &str, title: &str| {
            let args = OpenArgs {
                parent_id: parent,
                kind: kind.into(),
                title: title.into(),
                goal: "g".into(),
                session_id: Some("s-agg".into()),
                ..OpenArgs::default()
            };
            let pool = pool.clone();
            async move {
                crate::work_nodes::open(&pool, None, &NodeLimits::default(), &args)
                    .await
                    .unwrap()
            }
        };
        let root = open(None, "root", "Root").await;
        let a = open(Some(root.id.clone()), "leaf", "A").await;
        let b = open(Some(root.id.clone()), "leaf", "B").await;
        let now = chrono::Utc::now().to_rfc3339();
        for (node, verdicts, initial, tokens) in [
            (&root.id, "[]", 999, 100),
            (&a.id, "[]", 1000, 1000),
            (&b.id, "[\"over\"]", 3000, 3000),
        ] {
            sqlx::query(
                "INSERT INTO node_context_fit (node_id, tree_id, layer, verdicts, given, used, \
                 rules_version, computed_at) VALUES (?, ?, 'core', ?, ?, ?, 2, ?)",
            )
            .bind(node)
            .bind(&root.id)
            .bind(verdicts)
            .bind(format!("{{\"initial_context\": {initial}}}"))
            .bind(format!("{{\"tokens\": {tokens}}}"))
            .bind(&now)
            .execute(&pool)
            .await
            .unwrap();
        }
        sqlx::query(
            "INSERT INTO tree_jobs (id, root_node_id, goal, state, manifest, created_at, \
             updated_at) VALUES ('job-agg', ?, 'g', ?, '{}', ?, ?)",
        )
        .bind(&root.id)
        .bind(state)
        .bind(&now)
        .bind(&now)
        .execute(&pool)
        .await
        .unwrap();
        (pool, root.id)
    }

    async fn decide(pool: &SqlitePool, id: &str, origin: &str, answer: Option<&str>) {
        sqlx::query(
            "INSERT INTO decisions (id, tree_id, question, answer, origin, at, status) \
             VALUES (?, 'job-agg', 'q', ?, ?, '2026-12-01T00:00:00+00:00', 'answered')",
        )
        .bind(id)
        .bind(answer)
        .bind(origin)
        .execute(pool)
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn the_stored_aggregate_carries_the_leaf_median_for_criterion_12() {
        let (pool, tree) = stored_tree("open").await;

        let agg = tree_aggregate(&pool, &tree).await.unwrap();

        assert_eq!(agg.nodes, 3);
        assert_eq!((agg.fit, agg.over), (2, 1));
        assert_eq!(agg.tokens, 4100);
        // The root (999) is not a leaf: the median is over 1000 and 3000.
        assert_eq!(agg.initial_context.leaves, 2);
        assert_eq!(agg.initial_context.median, Some(2000.0));
        assert_eq!(agg.worst_node.unwrap().verdicts, vec!["over".to_owned()]);
        assert_eq!(
            agg.autonomy,
            TreeAutonomy::default(),
            "an open tree has not finished"
        );
    }

    #[tokio::test]
    async fn the_stored_aggregate_carries_autonomy_for_criterion_31() {
        let (pool, tree) = stored_tree("done").await;
        decide(&pool, "d1", "auto_default", Some("yes")).await;
        decide(&pool, "d2", "agent", Some("no")).await;
        decide(&pool, "d3", "owner", None).await; // asked, never answered: not an intervention

        let machine_only = tree_aggregate(&pool, &tree).await.unwrap();
        assert!(machine_only.autonomy.finished);
        assert_eq!(machine_only.autonomy.without_intervention, Some(true));

        decide(&pool, "d4", "owner", Some("go")).await;
        let touched = tree_aggregate(&pool, &tree).await.unwrap();
        assert_eq!(touched.autonomy.without_intervention, Some(false));
    }

    #[tokio::test]
    async fn the_window_criteria_match_what_the_standalone_scripts_measure() {
        let (pool, _tree) = stored_tree("done").await;
        decide(&pool, "d1", "owner", Some("go")).await;
        let since = (chrono::Utc::now() - chrono::Duration::days(1)).to_rfc3339();

        let got = criteria(&pool, &since).await.unwrap();

        assert_eq!(got.initial_context.leaves, 2);
        assert_eq!(got.initial_context.median, Some(2000.0));
        assert_eq!(
            got.autonomy,
            Autonomy {
                terminated: 1,
                without_intervention: 0,
                rate: Some(0.0)
            }
        );
        let later = (chrono::Utc::now() + chrono::Duration::days(1)).to_rfc3339();
        let none = criteria(&pool, &later).await.unwrap();
        assert_eq!(none.autonomy.rate, None);
        assert_eq!(none.initial_context.median, None);
    }

    #[test]
    fn a_tie_for_worst_goes_to_the_smaller_id() {
        let rows = vec![
            row("z", &["under"], &["u1"], 1, 1),
            row("m", &["under"], &["u1"], 1, 1),
        ];
        let agg = aggregate("t", &rows, &[], TreeAutonomy::default());
        assert_eq!(agg.worst_node.unwrap().node_id, "m");
    }
}
