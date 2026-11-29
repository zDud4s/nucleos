//! The tree journal: an append-only, timestamped log per tree and per branch (table `tree_journal`,
//! migration 0353). The daemon writes the factual spine (launch, runs, gates, parks, merges, ...);
//! agents add short `tentei` / `falhou` / `decidi` / `nota` entries through `node_update`.
//!
//! Small API for the other branches:
//! - [`append`] writes one entry and returns its per-tree `seq`; nothing is ever updated or deleted
//!   (rows go only with their `tree_jobs` row, by `ON DELETE CASCADE`).
//! - [`list`] reads a tree's entries in `seq` order, filtered by [`Filter`] (branch, since).
//! - [`gate_summary`] shortens a gate `failure_digest` for a gate entry.
//! - [`validate_agent_entry`] and [`node_cap_reached`] are the checks for agent-written entries.

pub mod http;

use serde::Serialize;
use serde_json::Value;
use sqlx::{Row, SqlitePool};

// ----- kinds -----

/// Agent-written kinds (spec 4.2): what was tried, what failed, what was decided alone, a note.
pub const TENTEI: &str = "tentei";
pub const FALHOU: &str = "falhou";
pub const DECIDI: &str = "decidi";
pub const NOTA: &str = "nota";
/// The kinds an agent may write through `node_update`.
pub const AGENT_KINDS: [&str; 4] = [TENTEI, FALHOU, DECIDI, NOTA];

/// Daemon-written kinds (spec 4.1).
pub const LAUNCH: &str = "launch";
pub const BRANCH_START: &str = "branch_start";
pub const RUN_OPEN: &str = "run_open";
pub const RUN_CLOSE: &str = "run_close";
pub const GATE: &str = "gate";
pub const PARK: &str = "park";
pub const DECISION_ASKED: &str = "decision_asked";
pub const DECISION_ANSWERED: &str = "decision_answered";
pub const WIDEN_PATHS: &str = "widen_paths";
pub const BRAKE: &str = "brake";
pub const MERGE: &str = "merge";
pub const ABANDON: &str = "abandon";
/// A node's closing summary (its three owner fields), or the daemon's "node ended without closing".
pub const FECHO: &str = "fecho";
/// The daemon-written kinds.
pub const DAEMON_KINDS: [&str; 13] = [
    LAUNCH,
    BRANCH_START,
    RUN_OPEN,
    RUN_CLOSE,
    GATE,
    PARK,
    DECISION_ASKED,
    DECISION_ANSWERED,
    WIDEN_PATHS,
    BRAKE,
    MERGE,
    ABANDON,
    FECHO,
];

/// Author of an entry the daemon wrote on its own account.
pub const AUTHOR_DAEMON: &str = "daemon";

// ----- limits -----

/// The longest text of an agent-written entry, in characters (spec 4.2).
pub const AGENT_TEXT_MAX: usize = 300;
/// How many agent-written entries one node may add; further ones are refused.
pub const NODE_ENTRY_CAP: usize = 50;
/// The longest gate summary, in characters.
pub const GATE_SUMMARY_MAX: usize = 200;

/// `true` for a kind an agent may write.
pub fn is_agent_kind(kind: &str) -> bool {
    AGENT_KINDS.contains(&kind)
}

/// Checks an agent-written entry: a fixed kind and a text of at most [`AGENT_TEXT_MAX`] characters.
/// Never truncates; the error names the limit so the agent can repeat the call.
pub fn validate_agent_entry(kind: &str, text: &str) -> Result<(), String> {
    if !is_agent_kind(kind) {
        return Err(format!(
            "log kind `{kind}` is not valid; use one of {}",
            AGENT_KINDS.join(", ")
        ));
    }
    let len = text.chars().count();
    if len > AGENT_TEXT_MAX {
        return Err(format!(
            "log text is {len} characters; the limit is {AGENT_TEXT_MAX}"
        ));
    }
    Ok(())
}

/// The first line of a gate `failure_digest`, cut to [`GATE_SUMMARY_MAX`] characters (an ellipsis
/// marks a cut). Empty when the digest is empty.
pub fn gate_summary(failure_digest: &str) -> String {
    let first = failure_digest
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or("");
    if first.chars().count() <= GATE_SUMMARY_MAX {
        return first.to_owned();
    }
    let mut cut: String = first.chars().take(GATE_SUMMARY_MAX - 1).collect();
    cut.push('…');
    cut
}

// ----- store -----

/// One journal row.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Entry {
    pub tree_job_id: String,
    pub seq: i64,
    /// `None` for an entry about the whole tree.
    pub branch: Option<String>,
    /// `None` for an entry the daemon wrote on no node's behalf.
    pub node_id: Option<String>,
    pub at: String,
    pub kind: String,
    pub author: String,
    pub text: String,
    pub payload: Option<Value>,
}

/// What to read. All fields narrow the result; the default reads the whole tree.
#[derive(Debug, Default, Clone)]
pub struct Filter<'a> {
    /// Only entries of this branch (tree-level entries, with no branch, are left out).
    pub branch: Option<&'a str>,
    /// Only entries with `seq` greater than this (a poll cursor).
    pub since_seq: Option<i64>,
    /// Only entries at or after this RFC 3339 time.
    pub since_at: Option<&'a str>,
    /// At most this many entries (the oldest first); `None` for all.
    pub limit: Option<i64>,
}

/// Appends one entry and returns its `seq`, which counts per tree from 1. The `seq` is picked inside
/// the insert, so concurrent appends to one tree never share one. Fails when the tree does not exist.
#[allow(clippy::too_many_arguments)]
pub async fn append(
    pool: &SqlitePool,
    tree_job_id: &str,
    branch: Option<&str>,
    node_id: Option<&str>,
    kind: &str,
    author: &str,
    text: &str,
    payload: Option<&Value>,
) -> Result<i64, sqlx::Error> {
    let at = chrono::Utc::now().to_rfc3339();
    let payload = payload.map(Value::to_string);
    sqlx::query_scalar(
        "INSERT INTO tree_journal (tree_job_id, seq, branch, node_id, at, kind, author, text, payload) \
         SELECT ?1, COALESCE(MAX(seq), 0) + 1, ?2, ?3, ?4, ?5, ?6, ?7, ?8 \
         FROM tree_journal WHERE tree_job_id = ?1 RETURNING seq",
    )
    .bind(tree_job_id)
    .bind(branch)
    .bind(node_id)
    .bind(at)
    .bind(kind)
    .bind(author)
    .bind(text)
    .bind(payload)
    .fetch_one(pool)
    .await
}

/// The entries of a tree in `seq` order, narrowed by `filter`.
pub async fn list(
    pool: &SqlitePool,
    tree_job_id: &str,
    filter: &Filter<'_>,
) -> Result<Vec<Entry>, sqlx::Error> {
    let rows = sqlx::query(
        "SELECT tree_job_id, seq, branch, node_id, at, kind, author, text, payload \
         FROM tree_journal \
         WHERE tree_job_id = ?1 \
           AND (?2 IS NULL OR branch = ?2) \
           AND seq > COALESCE(?3, 0) \
           AND (?4 IS NULL OR at >= ?4) \
         ORDER BY seq LIMIT COALESCE(?5, -1)",
    )
    .bind(tree_job_id)
    .bind(filter.branch)
    .bind(filter.since_seq)
    .bind(filter.since_at)
    .bind(filter.limit)
    .fetch_all(pool)
    .await?;
    Ok(rows
        .into_iter()
        .map(|row| {
            let payload: Option<String> = row.get("payload");
            Entry {
                tree_job_id: row.get("tree_job_id"),
                seq: row.get("seq"),
                branch: row.get("branch"),
                node_id: row.get("node_id"),
                at: row.get("at"),
                kind: row.get("kind"),
                author: row.get("author"),
                text: row.get("text"),
                payload: payload.and_then(|text| serde_json::from_str(&text).ok()),
            }
        })
        .collect())
}

/// Whether `node_id` has already written [`NODE_ENTRY_CAP`] agent entries in this tree.
pub async fn node_cap_reached(
    pool: &SqlitePool,
    tree_job_id: &str,
    node_id: &str,
) -> Result<bool, sqlx::Error> {
    let kinds = AGENT_KINDS.map(|kind| format!("'{kind}'")).join(",");
    let count: i64 = sqlx::query_scalar(&format!(
        "SELECT COUNT(*) FROM tree_journal \
         WHERE tree_job_id = ? AND node_id = ? AND kind IN ({kinds})"
    ))
    .bind(tree_job_id)
    .bind(node_id)
    .fetch_one(pool)
    .await?;
    Ok(count >= NODE_ENTRY_CAP as i64)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    async fn pool_with_tree(id: &str) -> SqlitePool {
        // One connection, so the in-memory database is shared by every query.
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(
                sqlx::sqlite::SqliteConnectOptions::new()
                    .filename(":memory:")
                    .create_if_missing(true),
            )
            .await
            .unwrap();
        crate::storage::MIGRATOR.run(&pool).await.unwrap();
        add_tree(&pool, id).await;
        pool
    }

    async fn add_tree(pool: &SqlitePool, id: &str) {
        sqlx::query(
            "INSERT INTO tree_jobs (id, root_node_id, goal, state, manifest, created_at, updated_at) \
             VALUES (?1, ?1 || '-root', 'g', 'open', '{}', 'now', 'now')",
        )
        .bind(id)
        .execute(pool)
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn seq_counts_per_tree_and_list_keeps_order() {
        let pool = pool_with_tree("t1").await;
        add_tree(&pool, "t2").await;
        let a = append(&pool, "t1", None, None, LAUNCH, AUTHOR_DAEMON, "go", None)
            .await
            .unwrap();
        let b = append(
            &pool,
            "t1",
            Some("api"),
            Some("n1"),
            TENTEI,
            "n1",
            "tried x",
            None,
        )
        .await
        .unwrap();
        let c = append(&pool, "t2", None, None, LAUNCH, AUTHOR_DAEMON, "go", None)
            .await
            .unwrap();
        let d = append(
            &pool,
            "t1",
            Some("ui"),
            None,
            NOTA,
            "n2",
            "hi",
            Some(&json!({"k": 1})),
        )
        .await
        .unwrap();
        assert_eq!((a, b, c, d), (1, 2, 1, 3));

        let all = list(&pool, "t1", &Filter::default()).await.unwrap();
        assert_eq!(all.iter().map(|e| e.seq).collect::<Vec<_>>(), [1, 2, 3]);
        assert_eq!(all[2].payload, Some(json!({"k": 1})));
        assert_eq!(all[0].branch, None);

        let api = list(
            &pool,
            "t1",
            &Filter {
                branch: Some("api"),
                ..Filter::default()
            },
        )
        .await
        .unwrap();
        assert_eq!(api.len(), 1);
        assert_eq!(api[0].text, "tried x");

        let since = list(
            &pool,
            "t1",
            &Filter {
                since_seq: Some(1),
                limit: Some(1),
                ..Filter::default()
            },
        )
        .await
        .unwrap();
        assert_eq!(since.iter().map(|e| e.seq).collect::<Vec<_>>(), [2]);

        let future = list(
            &pool,
            "t1",
            &Filter {
                since_at: Some("9999-01-01"),
                ..Filter::default()
            },
        )
        .await
        .unwrap();
        assert!(future.is_empty());
    }

    #[tokio::test]
    async fn append_to_a_missing_tree_fails() {
        let pool = pool_with_tree("t1").await;
        assert!(
            append(&pool, "nope", None, None, NOTA, "n", "x", None)
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn deleting_the_tree_cascades_to_its_journal() {
        let pool = pool_with_tree("t1").await;
        add_tree(&pool, "t2").await;
        append(&pool, "t1", None, None, LAUNCH, AUTHOR_DAEMON, "go", None)
            .await
            .unwrap();
        append(&pool, "t2", None, None, LAUNCH, AUTHOR_DAEMON, "go", None)
            .await
            .unwrap();
        sqlx::query("DELETE FROM tree_jobs WHERE id = 't1'")
            .execute(&pool)
            .await
            .unwrap();
        assert!(
            list(&pool, "t1", &Filter::default())
                .await
                .unwrap()
                .is_empty()
        );
        assert_eq!(
            list(&pool, "t2", &Filter::default()).await.unwrap().len(),
            1
        );
    }

    #[tokio::test]
    async fn node_cap_counts_only_that_nodes_agent_entries() {
        let pool = pool_with_tree("t1").await;
        for _ in 0..NODE_ENTRY_CAP - 1 {
            append(&pool, "t1", Some("b"), Some("n1"), NOTA, "n1", "x", None)
                .await
                .unwrap();
        }
        // Daemon entries and other nodes do not count.
        append(
            &pool,
            "t1",
            Some("b"),
            Some("n1"),
            GATE,
            AUTHOR_DAEMON,
            "x",
            None,
        )
        .await
        .unwrap();
        append(&pool, "t1", Some("b"), Some("n2"), NOTA, "n2", "x", None)
            .await
            .unwrap();
        assert!(!node_cap_reached(&pool, "t1", "n1").await.unwrap());
        append(&pool, "t1", Some("b"), Some("n1"), DECIDI, "n1", "x", None)
            .await
            .unwrap();
        assert!(node_cap_reached(&pool, "t1", "n1").await.unwrap());
        assert!(!node_cap_reached(&pool, "t1", "n2").await.unwrap());
    }

    #[test]
    fn agent_entries_are_refused_not_truncated() {
        assert!(validate_agent_entry("decidi", &"a".repeat(300)).is_ok());
        let long = validate_agent_entry("nota", &"a".repeat(301)).unwrap_err();
        assert!(long.contains("300"));
        let kind = validate_agent_entry("launch", "x").unwrap_err();
        assert!(kind.contains("tentei"));
    }

    #[test]
    fn gate_summary_keeps_the_first_line_and_caps_it() {
        assert_eq!(gate_summary(""), "");
        assert_eq!(
            gate_summary("error[E1]: boom\nerror[E2]: more"),
            "error[E1]: boom"
        );
        let cut = gate_summary(&"é".repeat(500));
        assert_eq!(cut.chars().count(), GATE_SUMMARY_MAX);
        assert!(cut.ends_with('…'));
    }
}
