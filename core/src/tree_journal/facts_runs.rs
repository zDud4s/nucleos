//! Daemon-written journal facts about runs, decisions, widened paths and brakes (no LLM).
//!
//! Each function resolves the tree job and the branch of a node, then appends one fact. They are
//! best effort: a journal write that fails is logged as a warning and never undoes or blocks the
//! thing it describes. All SQL here is literal text.
//!
//! - [`run_opened`] / [`sync_closed_runs`]: a run of a tree node starting, and (idempotently) ending
//!   with its tokens and cost.
//! - [`decision_asked`] / [`decision_answered`]: a decision parked, and who answered it.
//! - [`widen_paths`]: paths added to a node's `owned_paths`.
//! - [`brake`]: a launch the account limits refused (hourly/daily cap, failure breaker, plan pause).

use serde_json::{Value, json};
use sqlx::SqlitePool;

use super::{Fact, Kind, append, append_on};

/// The author of every fact written here that no person or agent answered for.
const DAEMON: &str = "daemon";

/// Most `run_closed` facts one [`sync_closed_runs`] pass writes; the next pass takes the rest.
const SYNC_BATCH: i64 = 200;

/// Maps the origin the decision store records to the journal author: `conductor` for the
/// conductor, `auto` for every automatic resolver, `owner` for the owner and any other hand.
pub fn author_for_origin(origin: &str) -> &'static str {
    match origin {
        "conductor" => "conductor",
        "auto" | "driver" | "auto_default" | "resolver" | "judge" => "auto",
        _ => "owner",
    }
}

/// The tree job and branch a node belongs to; `None` for a node outside a tree job or when the job
/// cannot be read.
async fn context(pool: &SqlitePool, node_id: &str) -> Option<(String, String)> {
    let job: Option<Option<String>> =
        sqlx::query_scalar("SELECT tree_job_id FROM work_nodes WHERE id = ?")
            .bind(node_id)
            .fetch_optional(pool)
            .await
            .ok()?;
    let job = job.flatten()?;
    let branch = crate::work_nodes::journal_branch(pool, &job, node_id).await?;
    Some((job, branch))
}

/// Appends one fact for a node, warning (and nothing more) when it cannot be written.
async fn record(
    pool: &SqlitePool,
    node_id: &str,
    kind: Kind,
    author: &str,
    text: &str,
    payload: Value,
) {
    let Some((job, branch)) = context(pool, node_id).await else {
        return;
    };
    let fact = Fact {
        tree_job_id: &job,
        branch: &branch,
        node_id: Some(node_id),
        kind,
        author,
        text,
        payload: Some(&payload),
    };
    if let Err(error) = append(pool, fact).await {
        tracing::warn!(node = %node_id, kind = kind.as_str(), %error, "could not write a journal fact");
    }
}

/// A run of a tree node started.
pub async fn run_opened(pool: &SqlitePool, node_id: &str, run_id: i64) {
    let text = format!("run {run_id} opened");
    record(
        pool,
        node_id,
        Kind::RunOpened,
        DAEMON,
        &text,
        json!({ "run_id": run_id }),
    )
    .await;
}

/// The unsettled `run_opened` rows whose run has ended or is missing (`r.id` NULL), newest
/// first. It reads the partial index of unsettled rows only, never the journal's or `runs`' history.
const ENDED_RUNS_SQL: &str = "SELECT o.id, o.tree_job_id, o.branch, o.node_id, r.id, r.status, \
            r.cost_usd, r.input_tokens, r.output_tokens, r.cache_read_tokens, \
            r.cache_creation_tokens \
     FROM tree_journal o INDEXED BY tree_journal_open_runs \
     LEFT JOIN runs r ON r.id = json_extract(o.payload, '$.run_id') \
     WHERE o.kind = 'run_opened' AND o.run_settled IS NULL \
       AND (r.id IS NULL OR r.status NOT IN ('running', 'awaiting_approval')) \
     ORDER BY o.id DESC LIMIT ?";

/// Claims one `run_opened` row; no row changes when another pass settled it first.
const SETTLE_SQL: &str =
    "UPDATE tree_journal SET run_settled = 1 WHERE id = ? AND run_settled IS NULL";

/// Whether the tree already holds the `run_closed` fact of a run.
const CLOSED_SQL: &str = "SELECT EXISTS (SELECT 1 FROM tree_journal \
     INDEXED BY tree_journal_closed_runs \
     WHERE tree_job_id = ? AND kind = 'run_closed' AND json_extract(payload, '$.run_id') = ?)";

type EndedRun = (
    i64,
    String,
    String,
    Option<String>,
    Option<i64>,
    Option<String>,
    Option<f64>,
    Option<i64>,
    Option<i64>,
    Option<i64>,
    Option<i64>,
);

/// Marks the `run_opened` row `opened` settled and appends `close` (a run id and its `run_closed`
/// fact) unless the tree already has it, in one transaction: a run is closed exactly once even when
/// two passes overlap or one is cut half way. Answers whether it appended.
async fn settle(
    pool: &SqlitePool,
    opened: i64,
    close: Option<(i64, Fact<'_>)>,
) -> sqlx::Result<bool> {
    let mut tx = crate::storage::begin_write(pool).await?;
    let claimed = sqlx::query(SETTLE_SQL)
        .bind(opened)
        .execute(&mut *tx)
        .await?
        .rows_affected();
    let mut appended = false;
    if claimed > 0
        && let Some((run_id, fact)) = close
    {
        let closed: bool = sqlx::query_scalar(CLOSED_SQL)
            .bind(fact.tree_job_id)
            .bind(run_id)
            .fetch_one(&mut *tx)
            .await?;
        if !closed {
            append_on(&mut tx, fact).await?;
            appended = true;
        }
    }
    tx.commit().await?;
    Ok(appended)
}

/// Writes a `run_closed` fact for every run the journal opened that has ended and has not
/// been closed in the journal yet. Idempotent: a run is closed once, and its `run_opened` row is
/// then settled, so later passes read only the open runs. Rows from before the mark existed are
/// settled here too, a batch per pass; the newest go first, so that backlog never delays a run that
/// just ended. Answers how many facts it wrote. A failure only warns.
pub async fn sync_closed_runs(pool: &SqlitePool) -> usize {
    let mut rows: Vec<EndedRun> = match sqlx::query_as(ENDED_RUNS_SQL)
        .bind(SYNC_BATCH)
        .fetch_all(pool)
        .await
    {
        Ok(rows) => rows,
        Err(error) => {
            tracing::warn!(%error, "could not look for runs to close in the journal");
            return 0;
        }
    };
    // Facts are written in the order the runs opened.
    rows.reverse();
    let mut written = 0;
    for (
        opened,
        job,
        branch,
        node,
        run_id,
        status,
        cost,
        input,
        output,
        cache_read,
        cache_creation,
    ) in rows
    {
        let (Some(run_id), Some(status)) = (run_id, status) else {
            // The run row is gone: there is nothing to report, now or later.
            if let Err(error) = settle(pool, opened, None).await {
                tracing::warn!(%error, "could not settle a journal row without a run");
            }
            continue;
        };
        let tokens = input.unwrap_or(0)
            + output.unwrap_or(0)
            + cache_read.unwrap_or(0)
            + cache_creation.unwrap_or(0);
        let cost_usd = cost.unwrap_or(0.0);
        let text = format!("run {run_id} {status}: {tokens} tokens, ${cost_usd:.4}");
        let payload = json!({
            "run_id": run_id,
            "status": status,
            "cost_usd": cost_usd,
            "tokens": tokens,
            "input_tokens": input,
            "output_tokens": output,
            "cache_read_tokens": cache_read,
            "cache_creation_tokens": cache_creation,
        });
        let fact = Fact {
            tree_job_id: &job,
            branch: &branch,
            node_id: node.as_deref(),
            kind: Kind::RunClosed,
            author: DAEMON,
            text: &text,
            payload: Some(&payload),
        };
        match settle(pool, opened, Some((run_id, fact))).await {
            Ok(appended) => written += usize::from(appended),
            Err(error) => {
                tracing::warn!(run_id, %error, "could not write the run_closed journal fact");
            }
        }
    }
    written
}

/// A decision of a node was parked for an answer.
pub async fn decision_asked(pool: &SqlitePool, node_id: &str, decision_id: &str, question: &str) {
    let short: String = question.chars().take(200).collect();
    let text = format!("decision asked: {short}");
    record(
        pool,
        node_id,
        Kind::DecisionAsked,
        DAEMON,
        &text,
        json!({ "decision_id": decision_id }),
    )
    .await;
}

/// A decision was answered by `origin` (as the store records it); the author is the journal's
/// owner/conductor/auto and the raw origin stays in the payload.
pub async fn decision_answered(
    pool: &SqlitePool,
    node_id: &str,
    decision_id: &str,
    origin: &str,
    answer: &str,
) {
    let author = author_for_origin(origin);
    let text = format!(
        "decision answered by {author}: {}",
        answer.chars().take(200).collect::<String>()
    );
    record(
        pool,
        node_id,
        Kind::DecisionAnswered,
        author,
        &text,
        json!({ "decision_id": decision_id, "origin": origin }),
    )
    .await;
}

/// Paths were added to a node's `owned_paths`.
pub async fn widen_paths(pool: &SqlitePool, node_id: &str, added: &[String], author: &str) {
    if added.is_empty() {
        return;
    }
    let text = format!("widened owned paths: {}", added.join(", "));
    record(
        pool,
        node_id,
        Kind::WidenPaths,
        author,
        &text,
        json!({ "paths": added }),
    )
    .await;
}

/// What stopped a launch, from the account-limit refusal message.
pub fn classify_brake(message: &str) -> &'static str {
    let lower = message.to_lowercase();
    if lower.contains("plan limit") {
        "plan_pause"
    } else if lower.contains("failure breaker") {
        "circuit_breaker"
    } else if lower.contains("hour") {
        "hourly_limit"
    } else {
        "daily_limit"
    }
}

/// A launch of a node's run was refused by the account limits.
pub async fn brake(pool: &SqlitePool, node_id: &str, message: &str) {
    let reason = classify_brake(message);
    let text = format!("run held back: {reason}");
    record(
        pool,
        node_id,
        Kind::Brake,
        DAEMON,
        &text,
        json!({ "reason": reason, "message": message }),
    )
    .await;
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicU64, Ordering};

    #[test]
    fn origins_map_to_the_three_journal_authors() {
        assert_eq!(author_for_origin("conductor"), "conductor");
        for auto in ["auto", "driver", "auto_default", "resolver", "judge"] {
            assert_eq!(author_for_origin(auto), "auto");
        }
        for owner in ["owner", "shell", "something-new"] {
            assert_eq!(author_for_origin(owner), "owner");
        }
    }

    #[test]
    fn brake_messages_are_told_apart() {
        assert_eq!(
            classify_brake("try later: claude runs are paused until 10:00 (plan limit)"),
            "plan_pause"
        );
        assert_eq!(
            classify_brake("try later: claude runs are paused until 10:00 (failure breaker)"),
            "circuit_breaker"
        );
        assert_eq!(
            classify_brake("claude runs reached the cap of 30 in the last hour"),
            "hourly_limit"
        );
        assert_eq!(
            classify_brake("claude runs reached the cap of 200 today"),
            "daily_limit"
        );
    }

    /// Run ids `from..=to`, each finished, each opened in the journal with `settled` as its mark.
    async fn opened_runs(pool: &SqlitePool, from: i64, to: i64, settled: Option<i64>) {
        const IDS: &str =
            "WITH RECURSIVE n(i) AS (SELECT ?1 UNION ALL SELECT i + 1 FROM n WHERE i < ?2) ";
        for sql in [
            "INSERT INTO runs (id, prompt, status, created_at) \
             SELECT i, 'p', 'completed', 'now' FROM n",
            "INSERT INTO tree_journal \
             (tree_job_id, branch, seq, at, kind, author, text, payload, run_settled) \
             SELECT 't1', 'b', i * 2, 'now', 'run_opened', 'daemon', 'x', \
                    json_object('run_id', i), ?3 FROM n",
        ] {
            sqlx::query(sqlx::AssertSqlSafe(format!("{IDS}{sql}")))
                .bind(from)
                .bind(to)
                .bind(settled)
                .execute(pool)
                .await
                .unwrap();
        }
    }

    /// The `run_closed` facts of runs `from..=to`, as a pass before the mark wrote them.
    async fn closed_facts(pool: &SqlitePool, from: i64, to: i64) {
        sqlx::query(
            "WITH RECURSIVE n(i) AS (SELECT ?1 UNION ALL SELECT i + 1 FROM n WHERE i < ?2) \
             INSERT INTO tree_journal (tree_job_id, branch, seq, at, kind, author, text, payload) \
             SELECT 't1', 'b', i * 2 + 1, 'now', 'run_closed', 'daemon', 'x', \
                    json_object('run_id', i) FROM n",
        )
        .bind(from)
        .bind(to)
        .execute(pool)
        .await
        .unwrap();
    }

    async fn count(pool: &SqlitePool, sql: &'static str) -> i64 {
        sqlx::query_scalar(sql).fetch_one(pool).await.unwrap()
    }

    const CLOSED_FACTS: &str = "SELECT COUNT(*) FROM tree_journal WHERE kind = 'run_closed'";
    const UNSETTLED: &str =
        "SELECT COUNT(*) FROM tree_journal WHERE kind = 'run_opened' AND run_settled IS NULL";

    #[tokio::test]
    async fn rows_from_before_the_mark_are_closed_exactly_once() {
        let pool = crate::testdb::fresh_pool().await;
        crate::tree_journal::tests::job(&pool, "t1").await;
        // 1 and 2 were closed already, 3 has not been, 4 still runs, 5 lost its run row.
        opened_runs(&pool, 1, 5, None).await;
        closed_facts(&pool, 1, 2).await;
        sqlx::query("UPDATE runs SET status = 'running' WHERE id = 4")
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query("DELETE FROM runs WHERE id = 5")
            .execute(&pool)
            .await
            .unwrap();

        assert_eq!(sync_closed_runs(&pool).await, 1);
        assert_eq!(sync_closed_runs(&pool).await, 0);
        assert_eq!(count(&pool, CLOSED_FACTS).await, 3);
        assert_eq!(count(&pool, UNSETTLED).await, 1);

        sqlx::query("UPDATE runs SET status = 'failed' WHERE id = 4")
            .execute(&pool)
            .await
            .unwrap();
        assert_eq!(sync_closed_runs(&pool).await, 1);
        assert_eq!(count(&pool, CLOSED_FACTS).await, 4);
        assert_eq!(count(&pool, UNSETTLED).await, 0);
    }

    #[tokio::test]
    async fn overlapping_passes_close_a_run_once() {
        let pool = crate::testdb::fresh_pool().await;
        crate::tree_journal::tests::job(&pool, "t1").await;
        opened_runs(&pool, 1, 3, None).await;

        let (a, b) = tokio::join!(sync_closed_runs(&pool), sync_closed_runs(&pool));

        assert_eq!(a + b, 3);
        assert_eq!(count(&pool, CLOSED_FACTS).await, 3);
    }

    #[tokio::test]
    async fn the_sync_statements_search_and_never_scan() {
        let pool = crate::testdb::fresh_pool().await;
        for (sql, index) in [
            (ENDED_RUNS_SQL, "tree_journal_open_runs"),
            (SETTLE_SQL, "INTEGER PRIMARY KEY"),
            (CLOSED_SQL, "tree_journal_closed_runs"),
        ] {
            let plan: Vec<(i64, i64, i64, String)> =
                sqlx::query_as(sqlx::AssertSqlSafe(format!("EXPLAIN QUERY PLAN {sql}")))
                    .bind(1_i64)
                    .bind(1_i64)
                    .fetch_all(&pool)
                    .await
                    .unwrap();
            let details: Vec<&str> = plan.iter().map(|step| step.3.as_str()).collect();
            assert!(
                details.iter().any(|step| step.contains(index)),
                "{details:?}"
            );
            // `SCAN CONSTANT ROW` is the EXISTS wrapper, not a table.
            assert!(
                details
                    .iter()
                    .all(|step| !step.starts_with("SCAN") || *step == "SCAN CONSTANT ROW"),
                "{details:?}"
            );
        }
    }

    /// Virtual machine steps of each statement of a pass, with one run still to close.
    async fn steps(pool: &SqlitePool) -> [u64; 3] {
        let counter = Arc::new(AtomicU64::new(0));
        let mut conn = pool.acquire().await.unwrap();
        // A connection that has not read the schema yet would count that as steps of the statement.
        sqlx::query("SELECT 1 FROM tree_journal WHERE id = -1")
            .fetch_optional(&mut *conn)
            .await
            .unwrap();
        let seen = counter.clone();
        conn.lock_handle()
            .await
            .unwrap()
            .set_progress_handler(1, move || {
                seen.fetch_add(1, Ordering::SeqCst);
                true
            });

        let rows: Vec<EndedRun> = sqlx::query_as(ENDED_RUNS_SQL)
            .bind(SYNC_BATCH)
            .fetch_all(&mut *conn)
            .await
            .unwrap();
        assert_eq!(rows.len(), 1);
        let ended = counter.swap(0, Ordering::SeqCst);
        // An id no row has, so both measurements see the same database state.
        sqlx::query(SETTLE_SQL)
            .bind(-1_i64)
            .execute(&mut *conn)
            .await
            .unwrap();
        let settle = counter.swap(0, Ordering::SeqCst);
        let _: bool = sqlx::query_scalar(CLOSED_SQL)
            .bind("t1")
            .bind(rows[0].4)
            .fetch_one(&mut *conn)
            .await
            .unwrap();
        let closed = counter.swap(0, Ordering::SeqCst);

        conn.lock_handle().await.unwrap().remove_progress_handler();
        [ended, settle, closed]
    }

    #[tokio::test]
    async fn the_sync_steps_stay_flat_as_finished_runs_grow() {
        let pool = crate::testdb::fresh_pool().await;
        crate::tree_journal::tests::job(&pool, "t1").await;
        // The one run left to close, then settled history around it.
        opened_runs(&pool, 1, 1, None).await;
        opened_runs(&pool, 2, 11, Some(1)).await;
        closed_facts(&pool, 2, 11).await;
        let small = steps(&pool).await;

        opened_runs(&pool, 12, 1_001, Some(1)).await;
        closed_facts(&pool, 12, 1_001).await;
        let large = steps(&pool).await;

        for (small, large) in small.into_iter().zip(large) {
            assert!(small > 0);
            assert!(large <= small + 5, "{small} steps grew to {large}");
        }
    }
}
