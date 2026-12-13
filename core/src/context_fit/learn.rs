//! Closing the loop of the context-fit card: what the
//! cards of past nodes say about the *next* node's context.
//!
//! * **Learned pointers.** Across the earlier nodes whose owned paths overlap the new node's, a
//!   file read outside the given set in at least `learn_min_nodes` nodes is suggested as a pointer;
//!   a pointer never read in at least that many nodes is suggested for removal. `owned_paths` is
//!   never touched: widening it stays the parent's decision.
//! * **Budget.** Per layer, the share of `split` nodes and of fits that peaked under 30% of their
//!   ceiling suggests moving `leaf_budget` down or up. Never applied by this module.
//!
//! Shadow first: the two `devtime_action_state` pairs
//! (`context_fit`, `pointers`) and (`context_fit`, `budget`) default to `shadow`, where each
//! suggestion is only logged in `devtime_shadow` and nothing reaches a node. `live` applies the
//! pointer changes to a new node's list and hands them back to whoever opens it ([`with_learned`]),
//! and makes the budget a `proposals` row of kind `context-fit-budget` for the owner. The pure half ([`suggest_pointers`], [`propose_budget`])
//! reads [`Sample`]s; the IO half reads `node_context_fit` and is fail-open: [`run`] is called
//! from `store::record_close` and never errors the close.

use std::collections::{BTreeMap, BTreeSet};

use serde::Serialize;
use serde_json::{Value, json};
use sqlx::SqlitePool;

use super::Thresholds;
use super::store::{layer_of, thresholds};
use crate::work_nodes::{self, Node};

/// `devtime_shadow.action` and `devtime_action_state.action` of this module.
pub const ACTION: &str = "context_fit";
/// The rule id of the pointer suggestions.
pub const POINTERS_RULE: &str = "pointers";
/// The rule id of the budget proposal.
pub const BUDGET_RULE: &str = "budget";
/// `proposals.kind` of a live budget proposal.
pub const BUDGET_KIND: &str = "context-fit-budget";

// Every threshold of this module (nodes that must agree, shares, percents, window, limits) is a
// field `learn_*` of the `context_fit` section of `devtime.yaml` (`Thresholds`); the defaults live
// only in `DevtimeContextFitConfig::default`.

// ---------------------------------------------------------------------------------------------
// Pure half
// ---------------------------------------------------------------------------------------------

/// What one stored card says, as far as the two learners care.
#[derive(Debug, Clone, Default)]
pub struct Sample {
    pub verdicts: Vec<String>,
    /// Repo-relative files read outside the given set before the first edit.
    pub outside: Vec<String>,
    /// The pointers the node read, and those it never opened.
    pub read: Vec<String>,
    pub unread: Vec<String>,
    pub peak: Option<i64>,
    pub ceiling: Option<i64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Change {
    Add,
    Remove,
}

impl Change {
    fn as_str(self) -> &'static str {
        match self {
            Change::Add => "add",
            Change::Remove => "remove",
        }
    }
}

/// One pointer to add to, or retire from, a node, and how many earlier nodes back it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Suggestion {
    pub change: Change,
    pub path: String,
    pub nodes: usize,
}

fn distinct(paths: &[String]) -> BTreeSet<&str> {
    paths.iter().map(String::as_str).collect()
}

/// The pointer changes the samples support. A file read outside the given set counts as read, so
/// one path is never both added and removed. Pure; never mentions `owned_paths`.
pub fn suggest_pointers(samples: &[Sample], cfg: &Thresholds) -> Vec<Suggestion> {
    let min_nodes = cfg.learn_min_nodes as usize;
    let mut outside: BTreeMap<&str, usize> = BTreeMap::new();
    let mut unread: BTreeMap<&str, usize> = BTreeMap::new();
    let mut ever_read: BTreeSet<&str> = BTreeSet::new();
    for sample in samples {
        for path in distinct(&sample.outside) {
            *outside.entry(path).or_default() += 1;
        }
        for path in distinct(&sample.unread) {
            *unread.entry(path).or_default() += 1;
        }
        ever_read.extend(
            sample
                .read
                .iter()
                .chain(&sample.outside)
                .map(String::as_str),
        );
    }
    let mut out: Vec<Suggestion> = outside
        .into_iter()
        .filter(|(_, nodes)| *nodes >= min_nodes)
        .map(|(path, nodes)| Suggestion {
            change: Change::Add,
            path: path.to_owned(),
            nodes,
        })
        .chain(
            unread
                .into_iter()
                .filter(|(path, nodes)| *nodes >= min_nodes && !ever_read.contains(path))
                .map(|(path, nodes)| Suggestion {
                    change: Change::Remove,
                    path: path.to_owned(),
                    nodes,
                }),
        )
        .collect();
    out.sort_by(|a, b| {
        b.nodes
            .cmp(&a.nodes)
            .then(a.change.cmp(&b.change))
            .then_with(|| a.path.cmp(&b.path))
    });
    out
}

/// A `leaf_budget` adjustment for one layer, with the counts behind it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Budget {
    pub current: i64,
    pub proposed: i64,
    pub nodes: usize,
    pub split: usize,
    pub over: usize,
    /// Fits whose peak stayed under `learn_small_peak_percent` of their ceiling.
    pub small_fit: usize,
}

fn rounded(tokens: i64) -> i64 {
    ((tokens + 500) / 1000 * 1000).max(1000)
}

/// The budget the samples of one layer argue for, or `None` when they are too few or agree with
/// the current one. Down with many `split`, up with many fits that used under 30% of the ceiling.
pub fn propose_budget(samples: &[Sample], cfg: &Thresholds) -> Option<Budget> {
    if samples.len() < cfg.learn_budget_min_nodes as usize {
        return None;
    }
    let mut ceilings: BTreeMap<i64, usize> = BTreeMap::new();
    for ceiling in samples.iter().filter_map(|s| s.ceiling).filter(|c| *c > 0) {
        *ceilings.entry(ceiling).or_default() += 1;
    }
    let current = ceilings
        .into_iter()
        .max_by_key(|(ceiling, count)| (*count, *ceiling))
        .map(|(ceiling, _)| ceiling)?;
    let has = |s: &Sample, verdict: &str| s.verdicts.iter().any(|v| v == verdict);
    let split = samples.iter().filter(|s| has(s, "split")).count();
    let over = samples.iter().filter(|s| has(s, "over")).count();
    let small_fit = samples
        .iter()
        .filter(|s| s.verdicts.is_empty())
        .filter(|s| match (s.peak, s.ceiling) {
            (Some(peak), Some(ceiling)) if ceiling > 0 => {
                peak * 100 < ceiling * i64::from(cfg.learn_small_peak_percent)
            }
            _ => false,
        })
        .count();
    let n = samples.len() as f64;
    let percent = if split as f64 / n >= cfg.learn_split_share {
        i64::from(cfg.learn_step_down_percent)
    } else if small_fit as f64 / n >= cfg.learn_small_fit_share {
        i64::from(cfg.learn_step_up_percent)
    } else {
        return None;
    };
    let proposed = rounded(current * percent / 100);
    (proposed != current).then_some(Budget {
        current,
        proposed,
        nodes: samples.len(),
        split,
        over,
        small_fit,
    })
}

// ---------------------------------------------------------------------------------------------
// IO half
// ---------------------------------------------------------------------------------------------

/// A pair's mode in `devtime_action_state`; a missing row is `Shadow`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    Off,
    Shadow,
    Live,
}

/// The mode of `(context_fit, rule)`. A read error is `Off`: no suggestion without knowing it
/// may be made.
pub async fn mode(pool: &SqlitePool, rule: &str) -> Mode {
    match sqlx::query_scalar::<_, String>(
        "SELECT mode FROM devtime_action_state WHERE action = ? AND rule_id = ?",
    )
    .bind(ACTION)
    .bind(rule)
    .fetch_optional(pool)
    .await
    {
        Ok(Some(mode)) => match mode.as_str() {
            "live" => Mode::Live,
            "off" => Mode::Off,
            _ => Mode::Shadow,
        },
        Ok(None) => Mode::Shadow,
        Err(error) => {
            tracing::debug!(%error, "context fit learn: the action state is unreadable");
            Mode::Off
        }
    }
}

fn strings(value: &Value) -> Vec<String> {
    value
        .as_array()
        .map(|items| {
            items
                .iter()
                .filter_map(|v| v.as_str().map(str::to_owned))
                .collect()
        })
        .unwrap_or_default()
}

fn since(cfg: &Thresholds) -> String {
    (chrono::Utc::now() - chrono::Duration::days(i64::from(cfg.learn_window_days))).to_rfc3339()
}

fn sample(verdicts: &str, given: &str, used: &str) -> Sample {
    let given: Value = serde_json::from_str(given).unwrap_or(Value::Null);
    let used: Value = serde_json::from_str(used).unwrap_or(Value::Null);
    Sample {
        verdicts: serde_json::from_str(verdicts).unwrap_or_default(),
        outside: strings(&used["outside_paths"]),
        read: strings(&used["pointers_read_paths"]),
        unread: strings(&used["pointers_unread_paths"]),
        peak: used["peak"].as_i64(),
        ceiling: given["ceiling"].as_i64(),
    }
}

/// The recent cards of the nodes whose owned paths overlap `owned_paths`, newest first: what the
/// pointer suggestions are learned from. The layer plays no part.
async fn samples_overlapping(
    pool: &SqlitePool,
    owned_paths: &[String],
    cfg: &Thresholds,
) -> Vec<Sample> {
    if owned_paths.is_empty() {
        return Vec::new();
    }
    let rows: Vec<(String, String, String, String)> = sqlx::query_as(
        "SELECT f.verdicts, f.given, f.used, n.owned_paths FROM node_context_fit f \
         JOIN work_nodes n ON n.id = f.node_id \
         WHERE f.computed_at >= ? ORDER BY f.computed_at DESC",
    )
    .bind(since(cfg))
    .fetch_all(pool)
    .await
    .unwrap_or_default();
    rows.into_iter()
        .filter(|(.., theirs)| {
            let theirs: Vec<String> = serde_json::from_str(theirs).unwrap_or_default();
            work_nodes::sets_overlap(owned_paths, &theirs).is_some()
        })
        .take(cfg.learn_sample_limit as usize)
        .map(|(verdicts, given, used, _)| sample(&verdicts, &given, &used))
        .collect()
}

/// The recent cards of `layer`, newest first: what the budget is learned from.
async fn samples_of(pool: &SqlitePool, layer: &str, cfg: &Thresholds) -> Vec<Sample> {
    let rows: Vec<(String, String, String)> = sqlx::query_as(
        "SELECT verdicts, given, used FROM node_context_fit \
         WHERE layer = ? AND computed_at >= ? ORDER BY computed_at DESC LIMIT ?",
    )
    .bind(layer)
    .bind(since(cfg))
    .bind(i64::from(cfg.learn_sample_limit))
    .fetch_all(pool)
    .await
    .unwrap_or_default();
    rows.into_iter()
        .map(|(verdicts, given, used)| sample(&verdicts, &given, &used))
        .collect()
}

/// Logs one suggestion in `devtime_shadow`. The unique key makes a repeat a no-op. The row is
/// written `resolved`: nothing is observed for it, so the outcome sweeper must not expire it.
async fn log_shadow(
    pool: &SqlitePool,
    rule: &str,
    project_id: &str,
    subject_key: &str,
    params: &Value,
) -> Result<(), sqlx::Error> {
    let now = chrono::Utc::now()
        .format("%Y-%m-%dT%H:%M:%S%.3fZ")
        .to_string();
    sqlx::query(
        "INSERT INTO devtime_shadow (action, rule_id, project_id, subject_key, mode, decision, \
         template_id, params, rule_version, action_version, thresholds_hash, rules_version, \
         decided_at, window_end_at, outcome_state, resolved_at) \
         VALUES (?, ?, ?, ?, 'shadow', 'fire', ?, ?, 1, 1, '', ?, ?, ?, 'resolved', ?) \
         ON CONFLICT DO NOTHING",
    )
    .bind(ACTION)
    .bind(rule)
    .bind(project_id)
    .bind(subject_key)
    .bind(format!("{ACTION}.{rule}.v1"))
    .bind(params.to_string())
    .bind(super::RULES_VERSION.to_string())
    .bind(&now)
    .bind(&now)
    .bind(&now)
    .execute(pool)
    .await?;
    Ok(())
}

/// Files the owner's proposal for a layer's budget unless one is already pending for it.
async fn file_budget_proposal(
    pool: &SqlitePool,
    project_id: Option<&str>,
    layer: &str,
    budget: &Budget,
    cfg: &Thresholds,
) -> Result<(), sqlx::Error> {
    let open: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM proposals WHERE kind = ? AND status = 'pending' \
         AND json_extract(tool_input, '$.layer') = ?",
    )
    .bind(BUDGET_KIND)
    .bind(layer)
    .fetch_one(pool)
    .await?;
    if open > 0 {
        return Ok(());
    }
    let payload = budget_payload(layer, budget);
    let reasoning = format!(
        "Context fit: of the last {} {layer} nodes, {} were split and {} fit under {}% of \
         the ceiling; proposing leaf_budget {} -> {}.",
        budget.nodes,
        budget.split,
        budget.small_fit,
        cfg.learn_small_peak_percent,
        budget.current,
        budget.proposed
    );
    sqlx::query(
        "INSERT INTO proposals (kind, status, project_id, reasoning, tool_input, created_at) \
         VALUES (?, 'pending', ?, ?, ?, ?)",
    )
    .bind(BUDGET_KIND)
    .bind(project_id)
    .bind(reasoning)
    .bind(payload.to_string())
    .bind(chrono::Utc::now().to_rfc3339())
    .execute(pool)
    .await?;
    nucleos_base::wake::bump(nucleos_base::wake::Topic::Proposals);
    Ok(())
}

fn budget_payload(layer: &str, budget: &Budget) -> Value {
    json!({
        "layer": layer,
        "current": budget.current,
        "proposed": budget.proposed,
        "evidence": {
            "nodes": budget.nodes,
            "split": budget.split,
            "over": budget.over,
            "small_fit": budget.small_fit,
        },
    })
}

/// Runs both learners for the node that just closed. Fail-open: a failure is logged and never
/// reaches the close.
pub async fn run(pool: &SqlitePool, node: &Node) {
    if let Err(error) = run_for(pool, &node.owned_paths, node.project_id.as_deref()).await {
        tracing::warn!(node = %node.id, %error, "context fit learning failed");
    }
}

/// The body of [`run`]: pointers over the nodes overlapping `owned_paths`, the budget over their
/// layer.
pub async fn run_for(
    pool: &SqlitePool,
    owned_paths: &[String],
    project_id: Option<&str>,
) -> Result<(), sqlx::Error> {
    let layer = layer_of(owned_paths);
    let (pointers_mode, budget_mode) = (
        mode(pool, POINTERS_RULE).await,
        mode(pool, BUDGET_RULE).await,
    );
    let cfg = thresholds();
    // Live pointers are not recorded: they are read fresh by `with_learned` when a node opens.
    if pointers_mode == Mode::Shadow {
        let samples = samples_overlapping(pool, owned_paths, &cfg).await;
        for suggestion in suggest_pointers(&samples, &cfg) {
            let key = format!("{layer}|{}|{}", suggestion.change.as_str(), suggestion.path);
            let params = json!({
                "layer": layer,
                "change": suggestion.change.as_str(),
                "path": suggestion.path,
                "nodes": suggestion.nodes,
            });
            log_shadow(pool, POINTERS_RULE, project_id.unwrap_or(""), &key, &params).await?;
        }
    }
    if budget_mode == Mode::Off || layer == "none" {
        return Ok(());
    }
    let Some(budget) = propose_budget(&samples_of(pool, &layer, &cfg).await, &cfg) else {
        return Ok(());
    };
    if budget_mode == Mode::Live {
        file_budget_proposal(pool, project_id, &layer, &budget, &cfg).await?;
    } else {
        let key = format!("{layer}|{}->{}", budget.current, budget.proposed);
        let params = budget_payload(&layer, &budget);
        log_shadow(pool, BUDGET_RULE, project_id.unwrap_or(""), &key, &params).await?;
    }
    Ok(())
}

/// What a node about to open gets from the learner.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Learned {
    /// The list to store on the node.
    pub pointers: Vec<String>,
    /// The suggestions to hand back to whoever opens it; empty unless the pair is `live`.
    pub suggestions: Vec<Suggestion>,
}

/// The pointers a node about to open should get. Only when the pointer pair is `live`: `given`
/// without the pointers never read, plus up to `learn_max_pointers` files that earlier nodes with
/// overlapping paths had to find by themselves and that the owned paths do not already cover. In
/// shadow (the default) or off, `given` comes back unchanged and there are no suggestions. Never
/// changes owned paths.
pub async fn with_learned(
    pool: &SqlitePool,
    owned_paths: &[String],
    given: Vec<String>,
) -> Learned {
    let mut learned = Learned {
        pointers: given,
        suggestions: Vec::new(),
    };
    if mode(pool, POINTERS_RULE).await != Mode::Live {
        return learned;
    }
    let cfg = thresholds();
    let samples = samples_overlapping(pool, owned_paths, &cfg).await;
    let mut added = 0;
    for suggestion in suggest_pointers(&samples, &cfg) {
        match suggestion.change {
            Change::Remove => learned.pointers.retain(|p| *p != suggestion.path),
            Change::Add => {
                let owned = owned_paths
                    .iter()
                    .any(|glob| work_nodes::path_contained(&suggestion.path, glob));
                if owned || added == cfg.learn_max_pointers as usize {
                    continue;
                }
                added += 1;
                if !learned.pointers.contains(&suggestion.path) {
                    learned.pointers.push(suggestion.path.clone());
                }
            }
        }
        learned.suggestions.push(suggestion);
    }
    learned
}

const POINTERS_OPEN: &str = "\n\n<!-- node-pointers -->\n";
const POINTERS_CLOSE: &str = "<!-- /node-pointers -->";

/// `prompt` ending with the node's pointer list, for an agent that has no `node.md` to read it
/// from. A list already there (a relaunch's stored prompt) is replaced; no pointers, no list.
pub fn with_pointer_list(prompt: &str, pointers: &[String]) -> String {
    let mut text = prompt.to_owned();
    if let Some(start) = text.find(POINTERS_OPEN)
        && let Some(length) = text[start..].find(POINTERS_CLOSE)
    {
        text.replace_range(start..start + length + POINTERS_CLOSE.len(), "");
    }
    if pointers.is_empty() {
        return text;
    }
    let list: String = pointers.iter().map(|p| format!("- {p}\n")).collect();
    format!(
        "{}{POINTERS_OPEN}## Pointers\n{list}{POINTERS_CLOSE}",
        text.trim_end()
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(outside: &[&str], read: &[&str], unread: &[&str]) -> Sample {
        let own = |xs: &[&str]| xs.iter().map(|x| (*x).to_owned()).collect();
        Sample {
            outside: own(outside),
            read: own(read),
            unread: own(unread),
            ..Sample::default()
        }
    }

    fn shaped(verdict: &[&str], peak: i64) -> Sample {
        Sample {
            verdicts: verdict.iter().map(|v| (*v).to_owned()).collect(),
            peak: Some(peak),
            ceiling: Some(100_000),
            ..Sample::default()
        }
    }

    #[test]
    fn three_nodes_reading_the_same_outside_file_suggest_one_pointer() {
        let samples = vec![
            s(&["core/src/x.rs"], &[], &[]),
            s(&["core/src/x.rs", "core/src/y.rs"], &[], &[]),
            s(&["core/src/x.rs"], &[], &[]),
        ];
        assert_eq!(
            suggest_pointers(&samples, &Thresholds::default()),
            vec![Suggestion {
                change: Change::Add,
                path: "core/src/x.rs".into(),
                nodes: 3
            }]
        );
    }

    #[test]
    fn two_nodes_suggest_nothing() {
        let samples = vec![
            s(&["core/src/x.rs"], &[], &[]),
            s(&["core/src/x.rs"], &[], &[]),
        ];
        assert!(suggest_pointers(&samples, &Thresholds::default()).is_empty());
        // The number of nodes that must agree is the config's, not a literal.
        let eager = Thresholds {
            learn_min_nodes: 2,
            ..Thresholds::default()
        };
        assert_eq!(suggest_pointers(&samples, &eager).len(), 1);
    }

    #[test]
    fn a_pointer_never_read_in_three_nodes_is_suggested_for_removal() {
        let samples = vec![
            s(&[], &[], &["docs/a.md"]),
            s(&[], &[], &["docs/a.md"]),
            s(&[], &[], &["docs/a.md"]),
        ];
        let out = suggest_pointers(&samples, &Thresholds::default());
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].change, Change::Remove);
        assert_eq!(out[0].path, "docs/a.md");

        let mut with_a_read = samples;
        with_a_read.push(s(&[], &["docs/a.md"], &[]));
        assert!(
            suggest_pointers(&with_a_read, &Thresholds::default()).is_empty(),
            "one read keeps it"
        );
    }

    #[test]
    fn the_budget_goes_down_with_many_split_and_up_with_many_small_fits() {
        let mut split: Vec<Sample> = (0..4).map(|_| shaped(&["split"], 90_000)).collect();
        split.extend((0..6).map(|_| shaped(&[], 60_000)));
        let cfg = Thresholds::default();
        let down = propose_budget(&split, &cfg).expect("4 of 10 split");
        assert_eq!(
            (down.current, down.proposed, down.split),
            (100_000, 75_000, 4)
        );

        let small: Vec<Sample> = (0..10).map(|_| shaped(&[], 20_000)).collect();
        let up = propose_budget(&small, &cfg).expect("all small fits");
        assert_eq!((up.proposed, up.small_fit), (125_000, 10));

        assert_eq!(propose_budget(&small[..9], &cfg), None, "too few cards");
        let calm: Vec<Sample> = (0..10).map(|_| shaped(&[], 60_000)).collect();
        assert_eq!(propose_budget(&calm, &cfg), None);
    }

    #[test]
    fn the_budget_steps_and_minimum_come_from_the_config() {
        let small: Vec<Sample> = (0..9).map(|_| shaped(&[], 20_000)).collect();
        let cfg = Thresholds {
            learn_budget_min_nodes: 9,
            learn_step_up_percent: 150,
            ..Thresholds::default()
        };
        let up = propose_budget(&small, &cfg).expect("9 cards are enough here");
        assert_eq!(up.proposed, 150_000);
        // A fit counts as small only under the configured percent of its ceiling.
        let strict = Thresholds {
            learn_small_peak_percent: 10,
            ..cfg
        };
        assert_eq!(propose_budget(&small, &strict), None);
    }

    /// A stored card of the `core` layer and the node it is about, which owns `glob`.
    async fn insert_card_owning(
        pool: &SqlitePool,
        node: &str,
        glob: &str,
        used: &Value,
        given: &Value,
    ) {
        let now = chrono::Utc::now().to_rfc3339();
        sqlx::query(
            "INSERT INTO work_nodes \
             (id, root_id, depth, kind, title, goal, status, owned_paths, created_at, updated_at) \
             VALUES (?, ?, 0, 'leaf', 't', 'g', 'done', ?, ?, ?)",
        )
        .bind(node)
        .bind(node)
        .bind(json!([glob]).to_string())
        .bind(&now)
        .bind(&now)
        .execute(pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO node_context_fit \
             (node_id, tree_id, layer, verdicts, evidence, given, used, rules_version, computed_at) \
             VALUES (?, 't', 'core', '[]', '[]', ?, ?, 2, ?)",
        )
        .bind(node)
        .bind(given.to_string())
        .bind(used.to_string())
        .bind(&now)
        .execute(pool)
        .await
        .unwrap();
    }

    async fn insert_card(pool: &SqlitePool, node: &str, used: &Value, given: &Value) {
        insert_card_owning(pool, node, "core/src/a/**", used, given).await;
    }

    fn list(paths: &[&str]) -> Vec<String> {
        paths.iter().map(|p| (*p).to_owned()).collect()
    }

    async fn count(pool: &SqlitePool, sql: &str) -> i64 {
        sqlx::query_scalar(sqlx::AssertSqlSafe(sql.to_owned()))
            .fetch_one(pool)
            .await
            .unwrap()
    }

    async fn set_live(pool: &SqlitePool, rule: &str) {
        sqlx::query(
            "INSERT INTO devtime_action_state (action, rule_id, mode, since, changed_by) \
             VALUES (?, ?, 'live', 'now', 'owner')",
        )
        .bind(ACTION)
        .bind(rule)
        .execute(pool)
        .await
        .unwrap();
    }

    /// Three earlier nodes that read `core/src/x.rs` unasked and never opened `docs/stale.md`.
    async fn three_nodes_reading_x(pool: &SqlitePool) {
        for node in ["a", "b", "c"] {
            let used = json!({
                "outside_paths": ["core/src/x.rs"],
                "pointers_unread_paths": ["docs/stale.md"],
                "peak": 10_000,
            });
            insert_card(pool, node, &used, &json!({"ceiling": 100_000})).await;
        }
    }

    #[tokio::test]
    async fn shadow_logs_the_suggestions_once_and_changes_nothing() {
        let pool = crate::testdb::fresh_pool().await;
        three_nodes_reading_x(&pool).await;
        let mine = list(&["core/src/a/**"]);

        run_for(&pool, &mine, Some("p")).await.unwrap();
        run_for(&pool, &mine, Some("p")).await.unwrap();

        let logged = count(
            &pool,
            "SELECT COUNT(*) FROM devtime_shadow WHERE action = 'context_fit' \
             AND rule_id = 'pointers' AND mode = 'shadow'",
        )
        .await;
        assert_eq!(logged, 2, "one add and one removal, deduped by key");
        let given = list(&["docs/stale.md"]);
        assert_eq!(
            with_learned(&pool, &mine, given.clone()).await,
            Learned {
                pointers: given,
                suggestions: Vec::new()
            }
        );
    }

    #[tokio::test]
    async fn live_adds_the_learned_pointer_drops_the_unread_one_and_says_so() {
        let pool = crate::testdb::fresh_pool().await;
        three_nodes_reading_x(&pool).await;
        set_live(&pool, POINTERS_RULE).await;
        let mine = list(&["core/src/a/**"]);

        let got = with_learned(&pool, &mine, list(&["docs/a.md", "docs/stale.md"])).await;

        assert_eq!(got.pointers, list(&["docs/a.md", "core/src/x.rs"]));
        assert_eq!(
            serde_json::to_value(&got.suggestions).unwrap(),
            json!([
                {"change": "add", "path": "core/src/x.rs", "nodes": 3},
                {"change": "remove", "path": "docs/stale.md", "nodes": 3},
            ])
        );
    }

    #[tokio::test]
    async fn pointers_are_learned_only_from_nodes_with_overlapping_paths() {
        let pool = crate::testdb::fresh_pool().await;
        // All three are in the `core` layer; only their paths tell them apart.
        three_nodes_reading_x(&pool).await;
        set_live(&pool, POINTERS_RULE).await;

        let elsewhere = with_learned(&pool, &list(&["core/src/b/**"]), Vec::new()).await;
        assert_eq!(elsewhere, Learned::default());

        let inside = with_learned(&pool, &list(&["core/src/a/one.rs"]), Vec::new()).await;
        assert_eq!(inside.pointers, list(&["core/src/x.rs"]));
    }

    #[tokio::test]
    async fn a_path_the_node_already_owns_is_not_added_as_a_pointer() {
        let pool = crate::testdb::fresh_pool().await;
        for node in ["a", "b", "c"] {
            let used = json!({"outside_paths": ["core/src/x.rs"]});
            insert_card_owning(&pool, node, "core/src/**", &used, &json!({})).await;
        }
        set_live(&pool, POINTERS_RULE).await;

        let got = with_learned(&pool, &list(&["core/src/x.rs"]), Vec::new()).await;

        assert_eq!(got, Learned::default());
    }

    #[test]
    fn a_file_read_outside_the_given_set_is_not_suggested_for_removal() {
        let samples = vec![
            s(&[], &[], &["docs/a.md"]),
            s(&[], &[], &["docs/a.md"]),
            s(&[], &[], &["docs/a.md"]),
            s(&["docs/a.md"], &[], &[]),
        ];
        assert!(suggest_pointers(&samples, &Thresholds::default()).is_empty());
    }

    #[test]
    fn the_pointer_list_ends_the_prompt_and_is_replaced_not_repeated() {
        assert_eq!(with_pointer_list("Do it.", &[]), "Do it.");
        let first = with_pointer_list("Do it.", &list(&["a.rs"]));
        assert!(first.starts_with("Do it.\n"), "{first}");
        assert!(first.contains("## Pointers\n- a.rs\n"), "{first}");
        let relaunched = format!("{first}\n\nContinue.");
        let second = with_pointer_list(&relaunched, &list(&["b.rs"]));
        assert_eq!(second.matches("## Pointers").count(), 1, "{second}");
        assert!(second.contains("- b.rs"), "{second}");
        assert!(!second.contains("- a.rs"), "{second}");
        assert!(second.contains("Continue."), "{second}");
        assert_eq!(with_pointer_list(&first, &[]), "Do it.");
    }

    #[tokio::test]
    async fn the_budget_proposal_is_filed_once_per_layer_and_never_applied() {
        let pool = crate::testdb::fresh_pool().await;
        for i in 0..10 {
            let used = json!({"peak": 10_000});
            insert_card(&pool, &format!("n{i}"), &used, &json!({"ceiling": 100_000})).await;
        }
        set_live(&pool, BUDGET_RULE).await;
        let mine = list(&["core/src/a/**"]);

        run_for(&pool, &mine, Some("p")).await.unwrap();
        run_for(&pool, &mine, Some("p")).await.unwrap();

        let (kind, payload): (String, String) =
            sqlx::query_as("SELECT kind, tool_input FROM proposals")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(kind, BUDGET_KIND);
        let payload: Value = serde_json::from_str(&payload).unwrap();
        assert_eq!(payload["layer"], "core");
        assert_eq!(payload["current"], 100_000);
        assert_eq!(payload["proposed"], 125_000);
        assert_eq!(payload["evidence"]["small_fit"], 10);
        assert_eq!(count(&pool, "SELECT COUNT(*) FROM proposals").await, 1);
    }

    #[tokio::test]
    async fn a_shadow_budget_is_only_logged() {
        let pool = crate::testdb::fresh_pool().await;
        for i in 0..10 {
            let used = json!({"peak": 10_000});
            insert_card(&pool, &format!("n{i}"), &used, &json!({"ceiling": 100_000})).await;
        }

        run_for(&pool, &list(&["core/src/a/**"]), Some("p"))
            .await
            .unwrap();

        assert_eq!(count(&pool, "SELECT COUNT(*) FROM proposals").await, 0);
        let logged = count(
            &pool,
            "SELECT COUNT(*) FROM devtime_shadow WHERE rule_id = 'budget'",
        )
        .await;
        assert_eq!(logged, 1);
    }

    #[tokio::test]
    async fn an_off_pair_writes_nothing() {
        let pool = crate::testdb::fresh_pool().await;
        three_nodes_reading_x(&pool).await;
        sqlx::query(
            "INSERT INTO devtime_action_state (action, rule_id, mode, since, changed_by) \
             VALUES ('context_fit', 'pointers', 'off', 'now', 'owner'), \
             ('context_fit', 'budget', 'off', 'now', 'owner')",
        )
        .execute(&pool)
        .await
        .unwrap();
        run_for(&pool, &list(&["core/src/a/**"]), None)
            .await
            .unwrap();
        assert_eq!(count(&pool, "SELECT COUNT(*) FROM devtime_shadow").await, 0);
    }
}
