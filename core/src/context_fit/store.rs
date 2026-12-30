//! The IO half of the context-fit card: gathers one node's inputs from rows already in the
//! database, runs [`super::assess`], and keeps the card in `node_context_fit`.
//!
//! Best effort end to end. A source table with nothing for the node leaves its signal at `None`
//! (it abstains); a query that fails is logged at debug and treated the same way. [`record_close`]
//! is called from `work_nodes::close` and never fails it: a card that could not be computed is
//! logged and the close stands.

use std::collections::BTreeMap;

use serde::Serialize;
use serde_json::Value;
use sqlx::SqlitePool;

use super::{Card, Evidence, Inputs, RULES_VERSION, Thresholds, Verdict, assess, percentile};
use crate::work_nodes::{self, Node};

/// The feed kind of the line a close with a verdict leaves behind.
pub const FEED_KIND: &str = "work_tree_context_fit";

/// The runs of node `?1`: the history table plus the current `work_nodes.run_id`.
const NODE_RUNS: &str = "(SELECT run_id FROM work_node_runs WHERE node_id = ?1 \
     UNION SELECT CAST(run_id AS INTEGER) FROM work_nodes WHERE id = ?1 AND run_id IS NOT NULL)";

/// Words in a blocked node's own text that mean it stopped for lack of information (u6).
const ASKING_WORDS: [&str; 8] = [
    "?", "need", "missing", "which", "unclear", "precisa", "falta", "não sei",
];

// ---------------------------------------------------------------------------------------------
// Thresholds
// ---------------------------------------------------------------------------------------------

/// The `context_fit` section of the `devtime` document, or the defaults.
pub fn thresholds() -> Thresholds {
    crate::settings::get_opt::<crate::config::DevtimeConfig>(&crate::settings::Scope::Machine)
        .map(|doc| doc.context_fit.clone())
        .unwrap_or_default()
}

// ---------------------------------------------------------------------------------------------
// Gathering
// ---------------------------------------------------------------------------------------------

/// A node's layer: the first path segment most of its owned paths start with, `none` without
/// paths. `core/src/a.rs` and `core/src/b.rs` are `core`; ties go to the alphabetically first.
pub fn layer_of(owned_paths: &[String]) -> String {
    let mut counts: BTreeMap<String, usize> = BTreeMap::new();
    for path in owned_paths {
        let normal = path.replace('\\', "/");
        let first = normal
            .trim_start_matches("./")
            .split('/')
            .next()
            .unwrap_or("");
        if !first.is_empty() && !first.contains(['*', '?']) {
            *counts.entry(first.to_owned()).or_default() += 1;
        }
    }
    counts
        .into_iter()
        .max_by(|a, b| a.1.cmp(&b.1).then_with(|| b.0.cmp(&a.0)))
        .map_or_else(|| "none".to_owned(), |(layer, _)| layer)
}

/// True when `path` (possibly absolute, from a transcript) lies in `given`: some trailing run of
/// its segments is contained in the glob.
fn path_is_given(path: &str, given: &[String]) -> bool {
    let normal = path.replace('\\', "/");
    let segments: Vec<&str> = normal.split('/').filter(|s| !s.is_empty()).collect();
    (0..segments.len()).any(|start| {
        let tail = segments[start..].join("/");
        given
            .iter()
            .any(|glob| work_nodes::path_contained(&tail, glob))
    })
}

fn strings(value: &str) -> Vec<String> {
    serde_json::from_str::<Vec<Value>>(value)
        .unwrap_or_default()
        .iter()
        .filter_map(|v| v.as_str().map(str::to_owned))
        .collect()
}

/// What the run's attempts say: the reads outside the given before the first edit, and how many
/// pointers were read at all. `None` when the run has no ingested attempts.
#[cfg(test)]
fn read_signals(
    attempts: &[(String, String)],
    owned: &[String],
    pointers: &[String],
) -> (Option<u32>, Option<u32>) {
    let detail = read_detail(attempts, owned, pointers, "none");
    (detail.outside_count, detail.pointers_read)
}

/// The read signals plus the paths behind them, for the pointer learner.
#[derive(Debug, Default)]
struct ReadDetail {
    outside_count: Option<u32>,
    pointers_read: Option<u32>,
    /// Outside reads, made repo-relative so nodes in different worktrees compare equal.
    outside: Vec<String>,
    read: Vec<String>,
    unread: Vec<String>,
}

/// Cuts an absolute transcript path back to the repo-relative one: from the first segment named
/// like the node's layer. Without a layer or a match the path is only slash-normalized.
fn repo_relative(path: &str, layer: &str) -> String {
    let normal = path.replace('\\', "/");
    let segments: Vec<&str> = normal.split('/').filter(|s| !s.is_empty()).collect();
    match segments.iter().position(|s| *s == layer) {
        Some(at) if layer != "none" => segments[at..].join("/"),
        _ => normal,
    }
}

fn read_detail(
    attempts: &[(String, String)],
    owned: &[String],
    pointers: &[String],
    layer: &str,
) -> ReadDetail {
    if attempts.is_empty() {
        return ReadDetail::default();
    }
    let given: Vec<String> = owned.iter().chain(pointers).cloned().collect();
    let mut outside: Vec<String> = Vec::new();
    let mut edited = false;
    let mut read_any: Vec<String> = Vec::new();
    for (reads, edits) in attempts {
        let reads = strings(reads);
        if !edited {
            for read in &reads {
                if !given.is_empty() && !path_is_given(read, &given) && !outside.contains(read) {
                    outside.push(read.clone());
                }
            }
        }
        read_any.extend(reads);
        if !strings(edits).is_empty() {
            edited = true;
        }
    }
    let outside_count = (!given.is_empty()).then_some(outside.len() as u32);
    let (read, unread): (Vec<String>, Vec<String>) =
        pointers.iter().cloned().partition(|pointer| {
            read_any
                .iter()
                .any(|read| path_is_given(read, std::slice::from_ref(pointer)))
        });
    ReadDetail {
        outside_count,
        pointers_read: (!pointers.is_empty()).then_some(read.len() as u32),
        outside: outside.iter().map(|p| repo_relative(p, layer)).collect(),
        read,
        unread,
    }
}

async fn count(pool: &SqlitePool, sql: &str, node_id: &str) -> u32 {
    match sqlx::query_scalar::<_, i64>(sqlx::AssertSqlSafe(sql.to_owned()))
        .bind(node_id)
        .fetch_one(pool)
        .await
    {
        Ok(n) => u32::try_from(n).unwrap_or(0),
        Err(error) => {
            tracing::debug!(node = node_id, %error, "context fit: a count source is unavailable");
            0
        }
    }
}

/// Reads the inputs of `node`. Never fails: a missing source abstains.
pub async fn gather(pool: &SqlitePool, node: &Node, cfg: &Thresholds) -> Inputs {
    let id = node.id.as_str();
    let mut inputs = Inputs {
        layer: layer_of(&node.owned_paths),
        owned_paths: node.owned_paths.clone(),
        pointers: node.pointers.clone(),
        context_ceiling: node.budget_tokens,
        context_peak: node.context_peak,
        status: node.status.clone(),
        ..Inputs::default()
    };

    // The runs: first launch's initial context, last launch's tools, the peak and the tokens.
    type RunRow = (Option<i64>, Option<String>, Option<i64>, i64);
    let runs_sql = format!(
        "SELECT initial_context, tools_given, context_peak, \
         COALESCE(input_tokens, 0) + COALESCE(output_tokens, 0) \
         FROM runs WHERE id IN {NODE_RUNS} ORDER BY id"
    );
    let runs: Vec<RunRow> = sqlx::query_as(sqlx::AssertSqlSafe(runs_sql))
        .bind(id)
        .fetch_all(pool)
        .await
        .unwrap_or_default();
    if !runs.is_empty() {
        inputs.initial_context = runs.first().and_then(|r| r.0);
        inputs.tools_given = runs.last().and_then(|r| r.1.as_deref()).map(strings);
        inputs.context_peak = runs
            .iter()
            .filter_map(|r| r.2)
            .chain(node.context_peak)
            .max();
        inputs.tokens = Some(runs.iter().map(|r| r.3).sum());
    }

    inputs.fence_refusals = count(
        pool,
        &format!(
            "SELECT COUNT(*) FROM shadow_decisions WHERE reason = 'node_scope' \
             AND run_id IN {NODE_RUNS}"
        ),
        id,
    )
    .await;
    inputs.tools_requested = count(
        pool,
        &format!(
            "SELECT COUNT(*) FROM loadout_tools WHERE source = 'request' \
             AND CAST(run_id AS INTEGER) IN {NODE_RUNS}"
        ),
        id,
    )
    .await;

    inputs.d_rules = sqlx::query_scalar::<_, String>(
        "SELECT DISTINCT rule_id FROM devtime_findings WHERE node_id = ? ORDER BY rule_id",
    )
    .bind(id)
    .fetch_all(pool)
    .await
    .unwrap_or_default();

    let attempts_sql = format!(
        "SELECT a.reads, a.edits FROM devtime_attempts a \
         JOIN devtime_sessions s ON s.session_id = a.session_id \
         WHERE s.run_id IN {NODE_RUNS} ORDER BY a.started_at, a.attempt_id"
    );
    let attempts: Vec<(String, String)> = sqlx::query_as(sqlx::AssertSqlSafe(attempts_sql))
        .bind(id)
        .fetch_all(pool)
        .await
        .unwrap_or_default();
    let detail = read_detail(&attempts, &node.owned_paths, &node.pointers, &inputs.layer);
    inputs.outside_reads_before_edit = detail.outside_count;
    inputs.pointers_read = detail.pointers_read;
    inputs.outside_paths = detail.outside;
    inputs.pointers_read_paths = detail.read;
    inputs.pointers_unread_paths = detail.unread;

    // Fix and rescue rounds and a conflict resolution are launches of the node, keyed by kind.
    let keys: Vec<String> = sqlx::query_scalar("SELECT key FROM tree_launches WHERE node_id = ?")
        .bind(id)
        .fetch_all(pool)
        .await
        .unwrap_or_default();
    let launches = |prefix: &str| keys.iter().filter(|k| k.starts_with(prefix)).count() as u32;
    inputs.fix_rounds = launches("fix-");
    inputs.rescues = launches("rescue-");
    inputs.sibling_merge_conflict = launches("resolve-") > 0;

    // Handoffs: this node and its predecessors under the same parent with the same title.
    inputs.handoffs = match node.parent_id.as_deref() {
        Some(parent) => sqlx::query_scalar::<_, i64>(
            "SELECT COUNT(*) FROM work_nodes WHERE parent_id = ? AND title = ? AND status = 'handoff'",
        )
        .bind(parent)
        .bind(&node.title)
        .fetch_one(pool)
        .await
        .map_or(0, |n| u32::try_from(n).unwrap_or(0)),
        None => u32::from(node.status == "handoff"),
    };

    // A contract request lives only in the handoff file's outcome line.
    inputs.contract_requests = node
        .handoff_path
        .as_deref()
        .and_then(|path| std::fs::read_to_string(path).ok())
        .map_or(0, |text| {
            u32::from(text.contains("Outcome: contract_request"))
        });
    if node.status == "blocked" {
        let text = format!(
            "{} {}",
            node.summary.as_deref().unwrap_or(""),
            node.decisions.join(" ")
        )
        .to_lowercase();
        inputs.blocked_asking_info = ASKING_WORDS.iter().any(|word| text.contains(word));
    }

    // The node's own tokens per changed line: the lines were measured and stored at close
    // (`record_changed_lines`); a node never measured, or with no change, abstains.
    inputs.tokens_per_line = match (inputs.tokens, stored_changed_lines(pool, id).await) {
        (Some(tokens), Some(lines)) if lines > 0 => Some(tokens as f64 / lines as f64),
        _ => None,
    };
    // The percentile of tokens per changed line over the cards of same-layer leaves.
    let since =
        (chrono::Utc::now() - chrono::Duration::days(i64::from(cfg.o3_window_days))).to_rfc3339();
    let mut samples: Vec<f64> = sqlx::query_scalar::<_, f64>(
        "SELECT CAST(json_extract(used, '$.tokens_per_line') AS REAL) FROM node_context_fit \
         WHERE layer = ? AND node_id != ? AND computed_at >= ? \
         AND json_extract(used, '$.tokens_per_line') IS NOT NULL \
         AND NOT EXISTS (SELECT 1 FROM work_nodes n \
                         WHERE n.id = node_context_fit.node_id AND n.kind != 'leaf')",
    )
    .bind(&inputs.layer)
    .bind(id)
    .bind(&since)
    .fetch_all(pool)
    .await
    .unwrap_or_default();
    inputs.layer_nodes = samples.len() as u32;
    inputs.layer_p90 = percentile(&mut samples, cfg.o3_pct);
    inputs
}

// ---------------------------------------------------------------------------------------------
// Storing
// ---------------------------------------------------------------------------------------------

/// Writes `card` as the node's row, replacing any earlier one.
pub async fn upsert(
    pool: &SqlitePool,
    node: &Node,
    layer: &str,
    card: &Card,
) -> Result<(), sqlx::Error> {
    let verdicts: Vec<&str> = card.verdicts.iter().map(|v| v.as_str()).collect();
    sqlx::query(
        "INSERT INTO node_context_fit \
         (node_id, tree_id, layer, verdicts, evidence, given, used, rules_version, computed_at) \
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?) \
         ON CONFLICT(node_id) DO UPDATE SET tree_id = excluded.tree_id, layer = excluded.layer, \
         verdicts = excluded.verdicts, evidence = excluded.evidence, given = excluded.given, \
         used = excluded.used, rules_version = excluded.rules_version, \
         computed_at = excluded.computed_at",
    )
    .bind(&node.id)
    .bind(&node.root_id)
    .bind(layer)
    .bind(serde_json::to_string(&verdicts).unwrap_or_else(|_| "[]".into()))
    .bind(serde_json::to_string(&card.evidence).unwrap_or_else(|_| "[]".into()))
    .bind(card.given.to_string())
    .bind(card.used.to_string())
    .bind(RULES_VERSION)
    .bind(chrono::Utc::now().to_rfc3339())
    .execute(pool)
    .await?;
    Ok(())
}

/// Computes and stores the card of `node`, returning it.
pub async fn compute(pool: &SqlitePool, node: &Node) -> Result<Card, sqlx::Error> {
    let cfg = thresholds();
    let inputs = gather(pool, node, &cfg).await;
    let card = assess(&inputs, &cfg);
    upsert(pool, node, &inputs.layer, &card).await?;
    Ok(card)
}

/// The summary of the feed line a card with a verdict earns.
pub fn feed_summary(node: &Node, card: &Card) -> String {
    let verdicts: Vec<&str> = card.verdicts.iter().map(|v| v.as_str()).collect();
    let signals: Vec<&str> = card.evidence.iter().map(|e| e.signal).collect();
    format!(
        "{}: {} ({})",
        node.title,
        verdicts.join(", "),
        signals.join(", ")
    )
}

/// The hook `work_nodes::close` calls: computes the card of the node that just closed, stores it
/// and, when it has a verdict, leaves one `work_tree_context_fit` feed line. Fail-open.
pub async fn record_close(pool: &SqlitePool, node: &Node) {
    // The lines first: the card's o3 reads them.
    record_changed_lines(pool, node).await;
    if let Err(error) = compute(pool, node).await {
        tracing::warn!(node = %node.id, %error, "could not store the context-fit card");
        return;
    }
    // Learning reads the stored cards and is fail-open: it never changes the close.
    super::learn::run(pool, node).await;
    // Cards of an older `rules_version` catch up a batch at a time, on the closes that happen.
    let batch = thresholds().recompute_batch;
    if batch > 0 {
        recompute_outdated(pool, i64::from(batch)).await;
    }
    // One line per tree, when the tree finishes: the root is the last node to close.
    if node.id == node.root_id {
        record_tree_finish(pool, node).await;
    }
}

/// The summary of the `work_tree_context_fit` line of a finished tree: the fit fraction and the
/// worst node.
pub fn tree_feed_summary(
    node: &Node,
    agg: &super::aggregate::TreeAggregate,
    worst_title: Option<&str>,
) -> String {
    let worst = match (&agg.worst_node, worst_title) {
        (Some(w), title) => format!(
            "; worst node {} ({})",
            title.unwrap_or(&w.node_id),
            w.verdicts.join(", ")
        ),
        (None, _) => String::new(),
    };
    format!(
        "{}: {:.0}% of {} nodes fit{}",
        node.title,
        agg.fit_fraction * 100.0,
        agg.nodes,
        worst
    )
}

/// Writes the one `work_tree_context_fit` feed line of the tree `root` closes. Fail-open.
async fn record_tree_finish(pool: &SqlitePool, root: &Node) {
    let agg = match super::aggregate::tree_aggregate(pool, &root.id).await {
        Ok(agg) => agg,
        Err(error) => {
            tracing::warn!(node = %root.id, %error, "could not read the context-fit aggregate");
            return;
        }
    };
    let worst_title = match &agg.worst_node {
        Some(w) => work_nodes::get(pool, &w.node_id)
            .await
            .ok()
            .map(|n| n.title),
        None => None,
    };
    let summary = tree_feed_summary(root, &agg, worst_title.as_deref());
    if let Err(error) = crate::feed::append(
        pool,
        root.project_id.as_deref(),
        FEED_KIND,
        &summary,
        None,
        None,
    )
    .await
    {
        tracing::warn!(node = %root.id, %error, "could not write the context-fit feed line");
    }
}

/// Recomputes up to `limit` closed nodes whose card is missing or older than [`RULES_VERSION`].
/// Returns how many were recomputed. The upsert is keyed by node, so a recompute replaces the
/// node's row: exactly one `node_context_fit` row per node, stamped with the current version.
/// [`record_close`] calls it with `recompute_batch`, so a bumped `RULES_VERSION` recomputes the
/// old cards a batch per close.
pub async fn recompute_outdated(pool: &SqlitePool, limit: i64) -> usize {
    let ids: Vec<String> = sqlx::query_scalar(
        "SELECT n.id FROM work_nodes n \
         LEFT JOIN node_context_fit f ON f.node_id = n.id \
         WHERE n.closed_at IS NOT NULL AND (f.node_id IS NULL OR f.rules_version != ?) \
         ORDER BY n.closed_at DESC LIMIT ?",
    )
    .bind(RULES_VERSION)
    .bind(limit)
    .fetch_all(pool)
    .await
    .unwrap_or_default();
    let mut done = 0;
    for id in ids {
        let Ok(node) = work_nodes::get(pool, &id).await else {
            continue;
        };
        match compute(pool, &node).await {
            Ok(_) => done += 1,
            Err(error) => tracing::warn!(node = %id, %error, "context fit recompute failed"),
        }
    }
    done
}

// ---------------------------------------------------------------------------------------------
// Changed lines (the source of o3's tokens per line)
// ---------------------------------------------------------------------------------------------

/// How long the git calls of one measurement may take together.
const GIT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

/// Added plus deleted lines of a `git diff --numstat` output. A binary file (`-\t-\tpath`) counts
/// nothing; a line that is not a numstat row is skipped.
pub fn parse_numstat(text: &str) -> i64 {
    text.lines()
        .filter_map(|line| {
            let mut cols = line.split('\t');
            let added = cols.next()?.trim().parse::<i64>().ok()?;
            let deleted = cols.next()?.trim().parse::<i64>().ok()?;
            Some(added + deleted)
        })
        .sum()
}

/// Trimmed stdout of a git call in `dir`; `None` when it fails.
async fn git_out(dir: &std::path::Path, args: &[&str]) -> Option<String> {
    let mut command = crate::execution::worktree::git();
    command
        .arg("-C")
        .arg(dir)
        .args(args)
        .stdin(std::process::Stdio::null())
        .kill_on_drop(true);
    for var in [
        "GIT_DIR",
        "GIT_WORK_TREE",
        "GIT_INDEX_FILE",
        "GIT_COMMON_DIR",
    ] {
        command.env_remove(var);
    }
    let output = command.output().await.ok()?;
    if !output.status.success() {
        return None;
    }
    Some(String::from_utf8_lossy(&output.stdout).trim().to_owned())
}

/// The worktree of the branch `node` owns and the git ref to diff it against, from its tree job's
/// manifest. The ref is `base` when that names a git ref, else the branch this one lands into.
async fn branch_of(pool: &SqlitePool, node: &Node) -> Option<(String, String)> {
    let job_id: String =
        sqlx::query_scalar::<_, Option<String>>("SELECT tree_job_id FROM work_nodes WHERE id = ?")
            .bind(&node.id)
            .fetch_optional(pool)
            .await
            .ok()
            .flatten()
            .flatten()?;
    let name = work_nodes::journal_branch(pool, &job_id, &node.id).await?;
    let job = crate::tree_job::store::load(pool, &job_id)
        .await
        .ok()
        .flatten()?;
    let branch = job.manifest.branches.get(&name)?;
    // Only the node that owns the branch is measured: an ancestor's number would be the sum of its
    // children's work.
    if branch.node_id.as_deref() != Some(node.id.as_str()) {
        return None;
    }
    let worktree = branch.worktree.clone()?;
    // A `base` that names another branch of the manifest only orders the two: it is not a git ref,
    // and the worktree does not fork from it.
    let explicit = branch
        .base
        .clone()
        .filter(|base| !job.manifest.branches.contains_key(base));
    let base = match explicit {
        Some(base) => base,
        None => match crate::tree_job::nesting::merge_target(&job.manifest, &name) {
            Ok(target) => target,
            Err(error) => {
                tracing::warn!(node = %node.id, %error, "changed lines: no branch to diff against");
                return None;
            }
        },
    };
    Some((worktree, base))
}

/// Changed lines of the node's branch against its base, or `None` when they cannot be measured.
pub async fn measure_changed_lines(pool: &SqlitePool, node: &Node) -> Option<i64> {
    let Some((worktree, base)) = branch_of(pool, node).await else {
        tracing::debug!(node = %node.id, "changed lines: no branch to measure for the node");
        return None;
    };
    let dir = std::path::Path::new(&worktree);
    if !dir.is_dir() {
        tracing::warn!(node = %node.id, %worktree, "changed lines: the worktree is gone");
        return None;
    }
    let run = async {
        let fork = git_out(dir, &["merge-base", &base, "HEAD"]).await?;
        let stat = git_out(dir, &["diff", "--numstat", &fork]).await?;
        Some(parse_numstat(&stat))
    };
    let lines = tokio::time::timeout(GIT_TIMEOUT, run).await.ok().flatten();
    if lines.is_none() {
        tracing::warn!(node = %node.id, %worktree, %base, "changed lines: git failed or timed out");
    }
    lines
}

/// Measures the node's changed lines at close and stores them in `work_nodes.changed_lines`.
/// Fail-open: no tree job, no worktree, a git failure or a timeout leave NULL and o3 abstains.
/// A recompute reads the stored number and never touches git.
pub async fn record_changed_lines(pool: &SqlitePool, node: &Node) {
    let Some(lines) = measure_changed_lines(pool, node).await else {
        return;
    };
    if let Err(error) = sqlx::query("UPDATE work_nodes SET changed_lines = ? WHERE id = ?")
        .bind(lines)
        .bind(&node.id)
        .execute(pool)
        .await
    {
        tracing::warn!(node = %node.id, %error, "could not store the changed lines");
    }
}

/// The stored changed lines of a node; `None` when never measured.
pub async fn stored_changed_lines(pool: &SqlitePool, node_id: &str) -> Option<i64> {
    sqlx::query_scalar::<_, Option<i64>>("SELECT changed_lines FROM work_nodes WHERE id = ?")
        .bind(node_id)
        .fetch_optional(pool)
        .await
        .ok()
        .flatten()
        .flatten()
}

// ---------------------------------------------------------------------------------------------
// Reading
// ---------------------------------------------------------------------------------------------

/// One stored card as the routes return it.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Row {
    pub node_id: String,
    pub tree_id: String,
    pub layer: String,
    pub verdicts: Vec<String>,
    pub evidence: Vec<Evidence>,
    pub given: Value,
    pub used: Value,
    pub rules_version: i64,
    pub computed_at: String,
}

type RawRow = (
    String,
    String,
    String,
    String,
    String,
    String,
    String,
    i64,
    String,
);

const ROW_COLUMNS: &str =
    "node_id, tree_id, layer, verdicts, evidence, given, used, rules_version, computed_at";

fn row_of(raw: RawRow) -> Row {
    let evidence: Vec<Value> = serde_json::from_str(&raw.4).unwrap_or_default();
    Row {
        node_id: raw.0,
        tree_id: raw.1,
        layer: raw.2,
        verdicts: serde_json::from_str(&raw.3).unwrap_or_default(),
        evidence: evidence
            .iter()
            .filter_map(|e| {
                let signal = e.get("signal")?.as_str()?;
                Some(Evidence {
                    signal: signal_name(signal)?,
                    value: e.get("value")?.as_f64()?,
                    threshold: e.get("threshold")?.as_f64()?,
                })
            })
            .collect(),
        given: serde_json::from_str(&raw.5).unwrap_or(Value::Null),
        used: serde_json::from_str(&raw.6).unwrap_or(Value::Null),
        rules_version: raw.7,
        computed_at: raw.8,
    }
}

/// The static name of a stored signal id, so a row read back is an [`Evidence`] again.
fn signal_name(id: &str) -> Option<&'static str> {
    const ALL: [&str; 15] = [
        "u1", "u2", "u3", "u4", "u5", "u6", "o1", "o2", "o3", "o4", "s1", "s2", "s3", "s4", "s5",
    ];
    ALL.into_iter().find(|name| *name == id)
}

/// Every card of one tree, oldest first.
pub async fn tree_rows(pool: &SqlitePool, tree_id: &str) -> Result<Vec<Row>, sqlx::Error> {
    let raw: Vec<RawRow> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT {ROW_COLUMNS} FROM node_context_fit WHERE tree_id = ? \
         ORDER BY computed_at, node_id"
    )))
    .bind(tree_id)
    .fetch_all(pool)
    .await?;
    Ok(raw.into_iter().map(row_of).collect())
}

/// Verdict counts; a node with two verdicts counts in both, a node with none is `fit`.
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct VerdictCounts {
    pub under: u32,
    pub over: u32,
    pub split: u32,
    pub fit: u32,
}

impl VerdictCounts {
    fn add(&mut self, verdicts: &[String]) {
        if verdicts.is_empty() {
            self.fit += 1;
        }
        for verdict in verdicts {
            match verdict.as_str() {
                v if v == Verdict::Under.as_str() => self.under += 1,
                v if v == Verdict::Over.as_str() => self.over += 1,
                v if v == Verdict::Split.as_str() => self.split += 1,
                _ => {}
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct LayerCounts {
    pub layer: String,
    #[serde(flatten)]
    pub counts: VerdictCounts,
}

/// The `/analytics/context-fit` answer.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Analytics {
    pub days: u32,
    pub nodes: u32,
    pub by_verdict: VerdictCounts,
    pub by_layer: Vec<LayerCounts>,
    /// Criteria 12 (initial context) and 31 (autonomy) of the tree-autonomy spec, over the window.
    pub criteria: super::aggregate::Criteria,
    pub recent: Vec<Row>,
}

/// How many recent cards the analytics answer lists.
const RECENT_LIMIT: i64 = 50;

/// The cards computed in the last `days` days, counted and listed.
pub async fn analytics(pool: &SqlitePool, days: u32) -> Result<Analytics, sqlx::Error> {
    let since = (chrono::Utc::now() - chrono::Duration::days(i64::from(days))).to_rfc3339();
    let all: Vec<(String, String)> =
        sqlx::query_as("SELECT layer, verdicts FROM node_context_fit WHERE computed_at >= ?")
            .bind(&since)
            .fetch_all(pool)
            .await?;
    let mut by_verdict = VerdictCounts::default();
    let mut layers: BTreeMap<String, VerdictCounts> = BTreeMap::new();
    for (layer, verdicts) in &all {
        let verdicts: Vec<String> = serde_json::from_str(verdicts).unwrap_or_default();
        by_verdict.add(&verdicts);
        layers.entry(layer.clone()).or_default().add(&verdicts);
    }
    let recent: Vec<RawRow> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT {ROW_COLUMNS} FROM node_context_fit WHERE computed_at >= ? \
         ORDER BY computed_at DESC, node_id LIMIT ?"
    )))
    .bind(&since)
    .bind(RECENT_LIMIT)
    .fetch_all(pool)
    .await?;
    Ok(Analytics {
        days,
        nodes: all.len() as u32,
        by_verdict,
        by_layer: layers
            .into_iter()
            .map(|(layer, counts)| LayerCounts { layer, counts })
            .collect(),
        criteria: super::aggregate::criteria(pool, &since).await?,
        recent: recent.into_iter().map(row_of).collect(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::work_nodes::{CloseArgs, NodeLimits, OpenArgs};

    fn owned(paths: &[&str]) -> Vec<String> {
        paths.iter().map(|p| (*p).to_owned()).collect()
    }

    #[test]
    fn the_layer_is_the_commonest_first_segment() {
        assert_eq!(
            layer_of(&owned(&["core/src/a.rs", "core/src/b.rs"])),
            "core"
        );
        assert_eq!(
            layer_of(&owned(&["core/src/a.rs", "shell/x.ts", "shell/y.ts"])),
            "shell"
        );
        assert_eq!(layer_of(&owned(&["shell/a", "core/b"])), "core");
        assert_eq!(layer_of(&owned(&["./sidecars\\echo/main.go"])), "sidecars");
        assert_eq!(layer_of(&owned(&["**/*.rs"])), "none");
        assert_eq!(layer_of(&[]), "none");
    }

    #[test]
    fn a_transcript_path_matches_the_given_by_a_trailing_run_of_segments() {
        let given = owned(&["core/src/a.rs", "shell/src/**"]);
        assert!(path_is_given("C:\\work\\tree\\core\\src\\a.rs", &given));
        assert!(path_is_given("/w/tree/shell/src/ui/x.ts", &given));
        assert!(!path_is_given("/w/tree/core/src/other.rs", &given));
    }

    fn attempt(reads: &[&str], edits: &[&str]) -> (String, String) {
        (
            serde_json::json!(reads).to_string(),
            serde_json::json!(edits).to_string(),
        )
    }

    #[test]
    fn reads_before_the_first_edit_count_outside_the_given_and_pointers_read_count_all() {
        let owned_paths = owned(&["core/src/a.rs"]);
        let pointers = owned(&["core/src/p.rs", "core/src/q.rs"]);
        let attempts = vec![
            attempt(
                &["/w/core/src/x.rs", "/w/core/src/x.rs", "/w/core/src/p.rs"],
                &[],
            ),
            attempt(&["/w/core/src/y.rs"], &["/w/core/src/a.rs"]),
            attempt(&["/w/core/src/z.rs"], &[]),
        ];
        let (outside, read) = read_signals(&attempts, &owned_paths, &pointers);
        assert_eq!(
            outside,
            Some(2),
            "x once and y; z comes after the first edit"
        );
        assert_eq!(read, Some(1));
        assert_eq!(read_signals(&[], &owned_paths, &pointers), (None, None));
        assert_eq!(read_signals(&attempts, &[], &[]), (None, None));
    }

    async fn pool_with_leaf(paths: &[&str], pointers: &[&str]) -> (SqlitePool, String, String) {
        let pool = crate::testdb::fresh_pool().await;
        let root = crate::work_nodes::open(
            &pool,
            None,
            &NodeLimits::default(),
            &OpenArgs {
                kind: "root".into(),
                title: "Root".into(),
                goal: "g".into(),
                session_id: Some("s-fit".into()),
                ..OpenArgs::default()
            },
        )
        .await
        .unwrap();
        let leaf = crate::work_nodes::open(
            &pool,
            None,
            &NodeLimits::default(),
            &OpenArgs {
                parent_id: Some(root.id.clone()),
                kind: "leaf".into(),
                title: "Leaf".into(),
                goal: "g".into(),
                owned_paths: owned(paths),
                pointers: owned(pointers),
                budget_tokens: Some(1000),
                ..OpenArgs::default()
            },
        )
        .await
        .unwrap();
        (pool, root.id, leaf.id)
    }

    async fn close_leaf(pool: &SqlitePool, id: &str, status: &str) {
        let file = tempfile::NamedTempFile::new().unwrap();
        crate::work_nodes::close(
            pool,
            id,
            &NodeLimits::default(),
            &CloseArgs {
                status: status.into(),
                summary: "done it".into(),
                handoff_path: file.path().to_str().unwrap().to_owned(),
            },
        )
        .await
        .unwrap();
    }

    async fn feed_lines(pool: &SqlitePool) -> Vec<String> {
        sqlx::query_scalar("SELECT summary FROM feed WHERE kind = 'work_tree_context_fit'")
            .fetch_all(pool)
            .await
            .unwrap()
    }

    async fn refuse_fence(pool: &SqlitePool, node: &str, run: i64) {
        sqlx::query("INSERT INTO work_node_runs (node_id, run_id) VALUES (?, ?)")
            .bind(node)
            .bind(run)
            .execute(pool)
            .await
            .unwrap();
        sqlx::query(
            "INSERT INTO shadow_decisions (run_id, tool_name, tool_input, decision, reason, \
             action_class, classifier_version, created_at) \
             VALUES (?, 'Edit', '{}', 'deny', 'node_scope', 'node-scope', 1, '2026-11-12T00:00:00+00:00')",
        )
        .bind(run)
        .execute(pool)
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn closing_a_clean_node_stores_a_fit_row_and_no_feed_line() {
        let (pool, root, leaf) = pool_with_leaf(&["core/src/a.rs"], &[]).await;

        close_leaf(&pool, &leaf, "done").await;

        let rows = tree_rows(&pool, &root).await.unwrap();
        assert_eq!(rows.len(), 1, "{rows:?}");
        assert_eq!(rows[0].node_id, leaf);
        assert_eq!(rows[0].layer, "core");
        assert!(rows[0].verdicts.is_empty(), "{rows:?}");
        assert_eq!(rows[0].rules_version, RULES_VERSION);
        assert!(feed_lines(&pool).await.is_empty());
    }

    #[tokio::test]
    async fn closing_a_node_with_a_fence_refusal_stores_under_and_no_line_until_the_tree_finishes()
    {
        let (pool, root, leaf) = pool_with_leaf(&["core/src/a.rs"], &[]).await;
        refuse_fence(&pool, &leaf, 42).await;

        close_leaf(&pool, &leaf, "done").await;
        assert!(
            feed_lines(&pool).await.is_empty(),
            "a node closing is not a tree finishing"
        );
        close_leaf(&pool, &root, "done").await;

        let rows = tree_rows(&pool, &root).await.unwrap();
        assert_eq!(rows[0].verdicts, vec!["under".to_owned()]);
        assert_eq!(rows[0].evidence.len(), 1);
        assert_eq!(rows[0].evidence[0].signal, "u2");
        assert_eq!(rows[0].evidence[0].value, 1.0);
        assert_eq!(rows[0].used["fence_refusals"], 1);
        assert_eq!(rows[0].given["owned_paths"], 1);
        // Criterion 14: one line for the tree, with the fit fraction and the worst node.
        assert_eq!(
            feed_lines(&pool).await,
            vec!["Root: 50% of 2 nodes fit; worst node Leaf (under)".to_owned()]
        );
    }

    #[tokio::test]
    async fn a_failed_root_also_finishes_the_tree_with_one_line_and_a_clean_tree_says_so() {
        let (pool, root, leaf) = pool_with_leaf(&["core/src/a.rs"], &[]).await;
        close_leaf(&pool, &leaf, "done").await;
        close_leaf(&pool, &root, "failed").await;

        assert_eq!(
            feed_lines(&pool).await,
            vec!["Root: 100% of 2 nodes fit".to_owned()]
        );
    }

    #[tokio::test]
    async fn a_second_computation_keeps_one_row_and_a_new_rules_version_recomputes() {
        let (pool, root, leaf) = pool_with_leaf(&["core/src/a.rs"], &[]).await;
        close_leaf(&pool, &leaf, "done").await;
        let node = crate::work_nodes::get(&pool, &leaf).await.unwrap();

        compute(&pool, &node).await.unwrap();
        compute(&pool, &node).await.unwrap();
        assert_eq!(tree_rows(&pool, &root).await.unwrap().len(), 1);

        // Only closed nodes are recomputed: the root is still open, the leaf is current.
        assert_eq!(recompute_outdated(&pool, 10).await, 0);
        sqlx::query("UPDATE node_context_fit SET rules_version = 0")
            .execute(&pool)
            .await
            .unwrap();
        assert_eq!(recompute_outdated(&pool, 10).await, 1);
        assert_eq!(recompute_outdated(&pool, 10).await, 0);
        let rows = tree_rows(&pool, &root).await.unwrap();
        assert_eq!(rows.len(), 1);
        assert!(
            rows.iter().all(|r| r.rules_version == RULES_VERSION),
            "{rows:?}"
        );
    }

    #[tokio::test]
    async fn a_node_with_no_source_rows_abstains_instead_of_failing() {
        let (pool, _root, leaf) = pool_with_leaf(&["core/src/a.rs"], &["core/src/p.rs"]).await;
        let node = crate::work_nodes::get(&pool, &leaf).await.unwrap();

        let inputs = gather(&pool, &node, &Thresholds::default()).await;

        assert_eq!(inputs.outside_reads_before_edit, None);
        assert_eq!(inputs.pointers_read, None);
        assert_eq!(inputs.tools_given, None);
        assert_eq!(inputs.layer_p90, None);
        assert!(assess(&inputs, &Thresholds::default()).is_fit());
    }

    #[tokio::test]
    async fn analytics_counts_verdicts_by_layer_and_lists_the_newest_first() {
        let (pool, root, leaf) = pool_with_leaf(&["core/src/a.rs"], &[]).await;
        refuse_fence(&pool, &leaf, 7).await;
        close_leaf(&pool, &leaf, "done").await;
        let node = crate::work_nodes::get(&pool, &root).await.unwrap();
        compute(&pool, &node).await.unwrap();

        let report = analytics(&pool, 7).await.unwrap();

        assert_eq!(report.days, 7);
        assert_eq!(report.nodes, 2);
        assert_eq!(
            report.by_verdict,
            VerdictCounts {
                under: 1,
                over: 0,
                split: 0,
                fit: 1
            }
        );
        let layers: Vec<_> = report.by_layer.iter().map(|l| l.layer.as_str()).collect();
        assert_eq!(layers, vec!["core", "none"]);
        assert_eq!(report.recent.len(), 2);
        assert_eq!(report.recent[0].node_id, root, "the root was computed last");
        // A window that excludes everything counts nothing.
        sqlx::query("UPDATE node_context_fit SET computed_at = '2000-01-01T00:00:00+00:00'")
            .execute(&pool)
            .await
            .unwrap();
        assert_eq!(analytics(&pool, 7).await.unwrap().nodes, 0);
    }

    #[tokio::test]
    async fn the_layer_percentile_comes_from_stored_cards_in_the_window() {
        let (pool, root, leaf) = pool_with_leaf(&["core/src/a.rs"], &[]).await;
        // Ten leaf cards, and the card of a node that is not a leaf, which does not count.
        let mut cards: Vec<(String, u32)> = (1..=10).map(|i| (format!("old-{i}"), i)).collect();
        cards.push((root, 1000));
        for (node_id, tokens) in cards {
            sqlx::query(
                "INSERT INTO node_context_fit (node_id, tree_id, layer, used, rules_version, computed_at) \
                 VALUES (?, 't', 'core', ?, 1, ?)",
            )
            .bind(node_id)
            .bind(format!("{{\"tokens_per_line\": {tokens}.0}}"))
            .bind(chrono::Utc::now().to_rfc3339())
            .execute(&pool)
            .await
            .unwrap();
        }
        let node = crate::work_nodes::get(&pool, &leaf).await.unwrap();

        let inputs = gather(&pool, &node, &Thresholds::default()).await;

        assert_eq!(inputs.layer_nodes, 10);
        assert_eq!(inputs.layer_p90, Some(9.0));
    }

    #[test]
    fn numstat_sums_added_and_deleted_and_skips_binary() {
        let text = "10\t2\tsrc/a.rs\n-\t-\tlogo.png\n0\t5\tsrc/b.rs\nnot a row\n";
        assert_eq!(parse_numstat(text), 17);
        assert_eq!(parse_numstat(""), 0);
    }

    /// A run of `tokens` output tokens attached to the node.
    async fn give_tokens(pool: &SqlitePool, node: &str, tokens: i64) {
        let run: i64 = sqlx::query_scalar(
            "INSERT INTO runs (prompt, status, created_at, output_tokens) \
             VALUES ('p', 'completed', '2026-11-20T00:00:00+00:00', ?) RETURNING id",
        )
        .bind(tokens)
        .fetch_one(pool)
        .await
        .unwrap();
        sqlx::query("INSERT INTO work_node_runs (node_id, run_id) VALUES (?, ?)")
            .bind(node)
            .bind(run)
            .execute(pool)
            .await
            .unwrap();
    }

    async fn layer_cards(pool: &SqlitePool, count: i64, tokens_per_line: f64) {
        for i in 0..count {
            sqlx::query(
                "INSERT INTO node_context_fit (node_id, tree_id, layer, used, rules_version, \
                 computed_at) VALUES (?, 't', 'core', ?, 2, ?)",
            )
            .bind(format!("peer-{i}"))
            .bind(format!("{{\"tokens_per_line\": {tokens_per_line}}}"))
            .bind(chrono::Utc::now().to_rfc3339())
            .execute(pool)
            .await
            .unwrap();
        }
    }

    #[tokio::test]
    async fn recorded_changed_lines_make_o3_fire_and_unmeasured_nodes_abstain() {
        let (pool, _root, leaf) = pool_with_leaf(&["core/src/a.rs"], &[]).await;
        give_tokens(&pool, &leaf, 10_000).await;
        let cfg = Thresholds::default();
        layer_cards(&pool, i64::from(cfg.o3_min_nodes), 5.0).await;
        let node = crate::work_nodes::get(&pool, &leaf).await.unwrap();

        let unmeasured = gather(&pool, &node, &cfg).await;
        assert_eq!(unmeasured.tokens_per_line, None);
        assert!(
            !assess(&unmeasured, &cfg)
                .evidence
                .iter()
                .any(|e| e.signal == "o3")
        );

        sqlx::query("UPDATE work_nodes SET changed_lines = 100 WHERE id = ?")
            .bind(&leaf)
            .execute(&pool)
            .await
            .unwrap();
        assert_eq!(stored_changed_lines(&pool, &leaf).await, Some(100));
        let measured = gather(&pool, &node, &cfg).await;
        assert_eq!(measured.tokens_per_line, Some(100.0));
        let card = assess(&measured, &cfg);
        assert!(
            card.evidence.iter().any(|e| e.signal == "o3"),
            "{:?}",
            card.evidence
        );
    }

    #[tokio::test]
    async fn closing_a_node_measures_its_branch_with_git_and_o3_fires_from_the_stored_lines() {
        close_measures_and_fires_o3(Some("master")).await;
    }

    /// The usual shape: `branch_start` got no `base`, so the diff is against the feature branch.
    #[tokio::test]
    async fn closing_a_node_without_a_base_measures_against_the_feature_branch() {
        close_measures_and_fires_o3(None).await;
    }

    /// A `base` naming a sibling branch of the manifest is an ordering dependency, not a git ref.
    #[tokio::test]
    async fn closing_a_node_with_a_dependency_base_measures_against_the_feature_branch() {
        close_measures_and_fires_o3(Some("dependency")).await;
    }

    /// Criterion 9 end to end: nothing is written by hand but the job's manifest (which the daemon
    /// writes when it opens the branch). Closing the node measures its branch with real git, stores
    /// the lines in `work_nodes.changed_lines`, and the card computed right after fires o3.
    async fn close_measures_and_fires_o3(base: Option<&str>) {
        use crate::execution::git_exec::testkit::{git_ok, repo_with_a_branch_to_merge};
        use crate::tree_job::model::{Branch, Manifest};
        use crate::tree_job::store::{TreeJob, save};
        use std::ffi::OsStr;

        let (_container, repo) = repo_with_a_branch_to_merge("cf-lines-");
        assert!(git_ok(
            &repo,
            &[OsStr::new("checkout"), OsStr::new("feat/x")]
        ));
        assert!(git_ok(
            &repo,
            &[
                OsStr::new("checkout"),
                OsStr::new("-b"),
                OsStr::new("tree/leaf")
            ]
        ));
        let body: String = (0..40).map(|i| format!("line {i}\n")).collect();
        std::fs::write(repo.join("added.txt"), body).unwrap();
        assert!(git_ok(&repo, &[OsStr::new("add"), OsStr::new("-A")]));
        assert!(git_ok(
            &repo,
            &[OsStr::new("commit"), OsStr::new("-m"), OsStr::new("forty")]
        ));

        let (pool, root, leaf) = pool_with_leaf(&["core/src/a.rs"], &[]).await;
        let worktree = repo.to_string_lossy().into_owned();
        let mut manifest = Manifest::new("job-lines", "feat/x", "g", &worktree, &[]);
        let dependency = Branch::new("dependency", &owned(&["core/src/b.rs"]), "core", None);
        manifest.branches.insert("dependency".into(), dependency);
        let mut branch = Branch::new("leaf-branch", &owned(&["core/src/a.rs"]), "core", base);
        branch.node_id = Some(leaf.clone());
        branch.worktree = Some(worktree.clone());
        manifest.branches.insert("leaf-branch".into(), branch);
        let now = chrono::Utc::now().to_rfc3339();
        save(
            &pool,
            &TreeJob {
                id: "job-lines".into(),
                root_node_id: root.clone(),
                project_id: None,
                feature_branch: Some("feat/x".into()),
                goal: "g".into(),
                state: "open".into(),
                manifest,
                contract: None,
                created_at: now.clone(),
                updated_at: now,
            },
        )
        .await
        .unwrap();
        sqlx::query("UPDATE work_nodes SET tree_job_id = 'job-lines' WHERE id = ?")
            .bind(&leaf)
            .execute(&pool)
            .await
            .unwrap();
        // Tokens far above what any plausible number of lines justifies, against peers at 5 per line.
        give_tokens(&pool, &leaf, 10_000_000).await;
        let cfg = Thresholds::default();
        layer_cards(&pool, i64::from(cfg.o3_min_nodes), 5.0).await;
        assert_eq!(stored_changed_lines(&pool, &leaf).await, None);

        close_leaf(&pool, &leaf, "done").await;

        let lines = stored_changed_lines(&pool, &leaf)
            .await
            .expect("close recorded the changed lines");
        assert!(lines >= 40, "the 40 added lines are counted, got {lines}");
        let row = tree_rows(&pool, &root)
            .await
            .unwrap()
            .into_iter()
            .find(|r| r.node_id == leaf)
            .expect("the leaf's card");
        assert!(
            row.evidence.iter().any(|e| e.signal == "o3"),
            "o3 fires from the stored rows: {:?}",
            row.evidence
        );
        assert!(
            row.verdicts.contains(&"over".to_owned()),
            "{:?}",
            row.verdicts
        );
        assert!(row.used["tokens_per_line"].as_f64().unwrap() > 5.0);
    }

    #[tokio::test]
    async fn a_card_is_one_row_per_node_and_stays_one_across_a_rules_version_change() {
        let (pool, root, leaf) = pool_with_leaf(&["core/src/a.rs"], &[]).await;
        close_leaf(&pool, &leaf, "done").await;
        async fn count(pool: &SqlitePool, node: &str) -> i64 {
            sqlx::query_scalar("SELECT COUNT(*) FROM node_context_fit WHERE node_id = ?")
                .bind(node)
                .fetch_one(pool)
                .await
                .unwrap()
        }
        assert_eq!(count(&pool, &leaf).await, 1, "the close wrote exactly one");
        sqlx::query("UPDATE node_context_fit SET rules_version = 1, verdicts = '[\"over\"]'")
            .execute(&pool)
            .await
            .unwrap();

        // The next close recomputes the older card in place: still one row, the current version,
        // and the card is the recomputed one (the stale verdict is gone).
        close_leaf(&pool, &root, "done").await;

        assert_eq!(count(&pool, &leaf).await, 1);
        let rows = tree_rows(&pool, &root).await.unwrap();
        assert!(
            rows.iter().all(|r| r.rules_version == RULES_VERSION),
            "{rows:?}"
        );
        let card = rows.iter().find(|r| r.node_id != root).unwrap();
        assert!(card.verdicts.is_empty(), "{card:?}");
    }

    #[tokio::test]
    async fn the_o3_threshold_comes_from_the_config() {
        let (pool, _root, leaf) = pool_with_leaf(&["core/src/a.rs"], &[]).await;
        give_tokens(&pool, &leaf, 10_000).await;
        sqlx::query("UPDATE work_nodes SET changed_lines = 100 WHERE id = ?")
            .bind(&leaf)
            .execute(&pool)
            .await
            .unwrap();
        layer_cards(&pool, 5, 5.0).await;
        let node = crate::work_nodes::get(&pool, &leaf).await.unwrap();

        let strict = Thresholds {
            o3_min_nodes: 5,
            ..Thresholds::default()
        };
        let mut lax = strict.clone();
        lax.o3_min_nodes = 6;

        let fires = assess(&gather(&pool, &node, &strict).await, &strict);
        let abstains = assess(&gather(&pool, &node, &lax).await, &lax);
        assert!(fires.evidence.iter().any(|e| e.signal == "o3"));
        assert!(!abstains.evidence.iter().any(|e| e.signal == "o3"));
    }

    #[tokio::test]
    async fn a_node_outside_a_tree_job_keeps_changed_lines_null() {
        let (pool, _root, leaf) = pool_with_leaf(&["core/src/a.rs"], &[]).await;
        close_leaf(&pool, &leaf, "done").await;
        assert_eq!(stored_changed_lines(&pool, &leaf).await, None);
    }

    #[tokio::test]
    async fn a_close_recomputes_cards_of_an_older_rules_version_one_row_per_node() {
        let (pool, root, leaf) = pool_with_leaf(&["core/src/a.rs"], &[]).await;
        close_leaf(&pool, &leaf, "done").await;
        sqlx::query("UPDATE node_context_fit SET rules_version = 1")
            .execute(&pool)
            .await
            .unwrap();
        let other = crate::work_nodes::open(
            &pool,
            None,
            &NodeLimits::default(),
            &OpenArgs {
                parent_id: Some(root.clone()),
                kind: "leaf".into(),
                title: "Other".into(),
                goal: "g".into(),
                owned_paths: owned(&["core/src/b.rs"]),
                ..OpenArgs::default()
            },
        )
        .await
        .unwrap();

        close_leaf(&pool, &other.id, "done").await;

        let rows = tree_rows(&pool, &root).await.unwrap();
        assert_eq!(rows.len(), 2, "{rows:?}");
        assert!(rows.iter().all(|r| r.rules_version == RULES_VERSION));
    }

    #[test]
    fn computing_a_card_over_rows_already_read_takes_under_50_ms() {
        let cfg = Thresholds::default();
        let mut inputs = Inputs {
            layer: "core".into(),
            owned_paths: owned(&["core/src/a.rs", "core/src/b.rs"]),
            pointers: owned(&["core/src/p.rs"]),
            context_ceiling: Some(60_000),
            context_peak: Some(40_000),
            tokens: Some(50_000),
            tokens_per_line: Some(12.0),
            layer_p90: Some(10.0),
            layer_nodes: 50,
            ..Inputs::default()
        };
        inputs.outside_paths = (0..200).map(|i| format!("core/src/x{i}.rs")).collect();
        inputs.pointers_unread_paths = (0..200).map(|i| format!("core/src/y{i}.rs")).collect();
        let started = std::time::Instant::now();
        let card = assess(&inputs, &cfg);
        let elapsed = started.elapsed();
        assert!(!card.evidence.is_empty());
        assert!(
            elapsed < std::time::Duration::from_millis(50),
            "assess took {elapsed:?}"
        );
    }
}
