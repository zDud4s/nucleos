//! Retention for `shadow_decisions`: raw rows older than [`RAW_RETENTION_DAYS`] are folded into
//! `shadow_decision_days` (counts per day, project, run mode, action class, policy digest) and
//! `shadow_reviewed_actions` (SHA-256 hashes of distinct reviewed actions, never the raw
//! `tool_input`), both kept forever. Readers that look past the window read raw rows and rollup
//! together, so totals do not move when a day ages out.
//!
//! Idempotent: one transaction per day folds a set of rows and deletes exactly that set, so a row
//! is counted in the rollup exactly when it stops being counted raw. Only complete days are
//! touched (the cutoff is a UTC midnight).
//!
//! Never pruned, whatever its age, because a person will still look at it:
//! - an unreviewed decision of a `shadow`-mode run (the review queue serves it);
//! - a decision an open item of the judge's review queue joins for its `tool_input`;
//! - a decision an open item of the resolver's queue joins.
//!
//! Such a row is folded on the first sweep after it leaves its queue, into the day it was
//! created, so every rollup counter is added to on conflict rather than written once.
//!
//! Deliberately lost: per-row detail of old decisions (the stop view and the judge's "recent
//! actions" of a run older than the window are empty).

use chrono::{DateTime, Duration, NaiveDate, Utc};
use sqlx::SqlitePool;

use super::{AGREE_CASE, ReviewedActionRow, TALLY_NAMES, action_hash, tally_select};

/// How long a raw `shadow_decisions` row is kept before it is folded into the daily rollup.
/// Long enough that the 7- and 30-day analytics windows read raw rows only.
pub const RAW_RETENTION_DAYS: i64 = 30;

/// What one sweep folded and deleted.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Pruned {
    /// Days that had at least one row folded.
    pub days: u64,
    /// Raw rows deleted, each one now counted in the rollup.
    pub rows: u64,
}

/// The rows of one day (`?1` <= `created_at` < `?2`) that may go: everything except what a person
/// will still look at (see the module comment). LEFT JOIN `runs` so a decision whose run row is
/// gone still ages out.
///
/// The queue exemptions are uncorrelated `NOT IN` lists, evaluated once per statement (the joined
/// columns are not indexed, so a correlated `NOT EXISTS` would scan per decision). Each list
/// filters out NULLs, without which `NOT IN` is never true. Each mirrors its queue's own
/// conditions, so a row is held only while its item can actually be shown.
const PRUNABLE: &str = "shadow_decisions.created_at >= ?1 AND shadow_decisions.created_at < ?2
    AND NOT (COALESCE(runs.mode, '') = 'shadow' AND shadow_decisions.human_verdict IS NULL)
    AND shadow_decisions.id NOT IN (
        SELECT jv.shadow_decision_id FROM judge_verdicts jv
        WHERE jv.shadow_decision_id IS NOT NULL
          AND jv.human_verdict IS NULL
          AND jv.band IN ('allow', 'deny')
          AND NOT EXISTS (
              SELECT 1 FROM judge_verdicts seen
              JOIN runs seen_run ON seen_run.id = seen.run_id
              JOIN runs jv_run ON jv_run.id = jv.run_id
              WHERE seen_run.project_id = jv_run.project_id
                AND seen.tool_name = jv.tool_name
                AND seen.tool_input_digest = jv.tool_input_digest
                AND seen.human_verdict IS NOT NULL))
    AND shadow_decisions.id NOT IN (
        SELECT jr.event_ref FROM judge_resolutions jr
        WHERE jr.event_ref IS NOT NULL
          AND jr.event <> 'gate_failed'
          AND jr.judge_outcome IS NOT NULL
          AND jr.final_outcome <> 'moot'
          AND jr.human_outcome IS NULL
          AND NOT EXISTS (
              SELECT 1 FROM judge_resolutions seen
              WHERE seen.lineage_root_id = jr.lineage_root_id
                AND seen.event = jr.event
                AND seen.tool_input_digest = jr.tool_input_digest
                AND seen.human_outcome IS NOT NULL))";

/// Adds the day's prunable rows to `shadow_decision_days`, counted by `shadow::tally_select` (the
/// expression `scoreboard` uses on live rows). `oldest_unreviewed_at` combines by MIN (hence the
/// COALESCE for NULLs); every other counter by sum.
fn fold_days_sql() -> String {
    let tally = tally_select();
    let mut adds: Vec<String> = TALLY_NAMES
        .split(',')
        .map(str::trim)
        .filter(|name| *name != "oldest_unreviewed_at")
        .map(|name| format!("{name} = {name} + excluded.{name}"))
        .collect();
    adds.push(
        "oldest_unreviewed_at = COALESCE(MIN(oldest_unreviewed_at, excluded.oldest_unreviewed_at), \
         oldest_unreviewed_at, excluded.oldest_unreviewed_at)"
            .to_owned(),
    );
    let adds = adds.join(",\n             ");
    format!(
        "INSERT INTO shadow_decision_days
             (day, project_id, mode, action_class, policy_digest, {TALLY_NAMES})
         SELECT ?1, COALESCE(runs.project_id, ''), COALESCE(runs.mode, ''),
                shadow_decisions.action_class, COALESCE(shadow_decisions.policy_digest, ''),
                {tally}
         FROM shadow_decisions LEFT JOIN runs ON runs.id = shadow_decisions.run_id
         WHERE {PRUNABLE}
         GROUP BY COALESCE(runs.project_id, ''), COALESCE(runs.mode, ''),
                  shadow_decisions.action_class, COALESCE(shadow_decisions.policy_digest, '')
         ON CONFLICT (day, project_id, mode, action_class, policy_digest) DO UPDATE SET
             {adds}"
    )
}

/// Selects the distinct reviewed actions of the day's prunable `shadow`-mode rows, with whether a
/// person ever disagreed about one (MAX, so a later agreement never erases a disagreement). Raw
/// because SQLite cannot hash: [`keep_actions`] hashes them and stores only the hash.
fn select_actions_sql() -> String {
    format!(
        "SELECT COALESCE(runs.project_id, ''), shadow_decisions.action_class,
                shadow_decisions.tool_name, COALESCE(shadow_decisions.tool_input, ''),
                MAX(CASE WHEN ({AGREE_CASE}) = 0 THEN 1 ELSE 0 END)
         FROM shadow_decisions LEFT JOIN runs ON runs.id = shadow_decisions.run_id
         WHERE {PRUNABLE}
           AND runs.mode = 'shadow' AND shadow_decisions.human_verdict IS NOT NULL
         GROUP BY COALESCE(runs.project_id, ''), shadow_decisions.action_class,
                  shadow_decisions.tool_name, COALESCE(shadow_decisions.tool_input, '')"
    )
}

/// Upserts one reviewed action by its hash; the raw `tool_input` is never written.
const KEEP_ACTION_SQL: &str =
    "INSERT INTO shadow_reviewed_actions (project_id, action_class, action_hash, disagreed)
     VALUES (?, ?, ?, ?)
     ON CONFLICT (project_id, action_class, action_hash) DO UPDATE SET
         disagreed = MAX(disagreed, excluded.disagreed)";

async fn keep_actions(
    tx: &mut sqlx::SqliteConnection,
    select: &str,
    day: &str,
    next: &str,
) -> sqlx::Result<()> {
    let rows: Vec<ReviewedActionRow> = sqlx::query_as(sqlx::AssertSqlSafe(select.to_owned()))
        .bind(day)
        .bind(next)
        .fetch_all(&mut *tx)
        .await?;
    for (project, class, name, input, disagreed) in rows {
        sqlx::query(KEEP_ACTION_SQL)
            .bind(project)
            .bind(class)
            .bind(action_hash(&name, &input))
            .bind(disagreed)
            .execute(&mut *tx)
            .await?;
    }
    Ok(())
}

fn delete_sql() -> String {
    format!(
        "DELETE FROM shadow_decisions WHERE id IN (
             SELECT shadow_decisions.id
             FROM shadow_decisions LEFT JOIN runs ON runs.id = shadow_decisions.run_id
             WHERE {PRUNABLE})"
    )
}

/// Folds and deletes every prunable row of the complete days older than `retain_days` before
/// `now`, one transaction per day, oldest first. `retain_days <= 0` does nothing.
///
/// The cutoff is a `YYYY-MM-DD` string and `created_at` is RFC 3339 starting with its date, so
/// `created_at < cutoff` is exactly "created on an earlier day".
pub async fn prune(
    pool: &SqlitePool,
    retain_days: i64,
    now: DateTime<Utc>,
) -> sqlx::Result<Pruned> {
    if retain_days <= 0 {
        return Ok(Pruned::default());
    }
    let cutoff = (now.date_naive() - Duration::days(retain_days)).to_string();
    let days: Vec<String> = sqlx::query_scalar(
        "SELECT DISTINCT substr(created_at, 1, 10) FROM shadow_decisions
         WHERE created_at < ? ORDER BY 1",
    )
    .bind(&cutoff)
    .fetch_all(pool)
    .await?;

    // Built once: the text is the same every day, only the bound day changes.
    let (fold_days, select_actions, delete) = (fold_days_sql(), select_actions_sql(), delete_sql());
    let mut pruned = Pruned::default();
    for day in days {
        let Ok(date) = NaiveDate::parse_from_str(&day, "%Y-%m-%d") else {
            // Not written by `record_decision`; leave it rather than guess its day.
            tracing::warn!(%day, "shadow: a decision's created_at is not a date, left unpruned");
            continue;
        };
        let next = (date + Duration::days(1)).to_string();
        // `AssertSqlSafe`: the only interpolations are private consts of this module and `shadow`;
        // the day is bound.
        let mut tx = pool.begin().await?;
        sqlx::query(sqlx::AssertSqlSafe(fold_days.clone()))
            .bind(&day)
            .bind(&next)
            .execute(&mut *tx)
            .await?;
        keep_actions(&mut tx, &select_actions, &day, &next).await?;
        let rows = sqlx::query(sqlx::AssertSqlSafe(delete.clone()))
            .bind(&day)
            .bind(&next)
            .execute(&mut *tx)
            .await?
            .rows_affected();
        tx.commit().await?;
        if rows > 0 {
            pruned.days += 1;
            pruned.rows += rows;
        }
    }
    Ok(pruned)
}

/// How long a decision keeps the raw `tool_response` it recorded as its `outcome`. Shorter than
/// [`RAW_RETENTION_DAYS`] because the outcome is the bulky half of a row and nothing parses it back
/// (`shadow.rs` stores it for the judge's reading in the minutes after the call). The row, its
/// verdict and `outcome_event` / `outcome_at` stay until [`prune`] folds the row at 30 days.
pub const OUTCOME_RETENTION_DAYS: i64 = 7;

/// How many rows one UPDATE of [`trim_outcomes`] rewrites.
const TRIM_BATCH: u64 = 500;

/// Empties the `outcome` of every decision created before the day `retain_days` back, leaving the
/// row. The empty string, not NULL, on purpose: `record_outcome` matches `outcome IS NULL`, so a
/// NULL would let a late outcome of an identical call attach to a row that is long finished.
/// Spares what [`prune`] spares ([`PRUNABLE`]): a row a person is still going to look at keeps its
/// outcome. Batched; `retain_days <= 0` does nothing. Returns the rows emptied.
pub async fn trim_outcomes(
    pool: &SqlitePool,
    retain_days: i64,
    now: DateTime<Utc>,
) -> sqlx::Result<u64> {
    trim_outcomes_in_batches(pool, retain_days, now, TRIM_BATCH)
        .await
        .map(|(rows, _)| rows)
}

/// [`trim_outcomes`] with the batch size explicit; also answers how many statements ran.
async fn trim_outcomes_in_batches(
    pool: &SqlitePool,
    retain_days: i64,
    now: DateTime<Utc>,
    batch: u64,
) -> sqlx::Result<(u64, u64)> {
    if retain_days <= 0 || batch == 0 {
        return Ok((0, 0));
    }
    // Same date cutoff as `prune`; `?1` is the open lower bound `PRUNABLE` expects.
    let cutoff = (now.date_naive() - Duration::days(retain_days)).to_string();
    // `AssertSqlSafe`: `PRUNABLE` is a private const and `batch` a number; the dates are bound.
    // The `<> ''` guard shrinks the selection every pass, so the loop ends.
    let sql = format!(
        "UPDATE shadow_decisions SET outcome = '' WHERE id IN (
             SELECT shadow_decisions.id
             FROM shadow_decisions LEFT JOIN runs ON runs.id = shadow_decisions.run_id
             WHERE {PRUNABLE}
               AND shadow_decisions.outcome IS NOT NULL AND shadow_decisions.outcome <> ''
             LIMIT {batch})"
    );
    let (mut rows, mut statements) = (0u64, 0u64);
    loop {
        let emptied = sqlx::query(sqlx::AssertSqlSafe(sql.clone()))
            .bind("")
            .bind(&cutoff)
            .execute(pool)
            .await?
            .rows_affected();
        rows += emptied;
        statements += 1;
        if emptied < batch {
            break;
        }
        tokio::task::yield_now().await;
    }
    Ok((rows, statements))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::governance::shadow::{scoreboard, set_verdict, shadow_readiness};

    /// With 30 days the cutoff is 2026-10-09, so `OLD` is folded and `RECENT` kept.
    fn now() -> DateTime<Utc> {
        "2026-11-08T12:00:00Z".parse().unwrap()
    }
    const OLD: &str = "2026-09-01";
    const RECENT: &str = "2026-11-01";

    async fn run(pool: &SqlitePool, project: &str, mode: &str) -> i64 {
        sqlx::query_scalar(
            "INSERT INTO runs (project_id, prompt, status, mode, created_at)
             VALUES (?, 'p', 'completed', ?, '2026-09-01T00:00:00Z') RETURNING id",
        )
        .bind(project)
        .bind(mode)
        .fetch_one(pool)
        .await
        .unwrap()
    }

    /// One decision: `(day, class, decision, verdict, input)`, created at 10:00 UTC of `day`.
    async fn decision(
        pool: &SqlitePool,
        run_id: i64,
        (day, class, decision, verdict, input): (&str, &str, &str, Option<&str>, &str),
    ) -> i64 {
        sqlx::query_scalar(
            "INSERT INTO shadow_decisions
             (run_id, tool_name, tool_input, decision, reason, action_class, classifier_version,
              policy_digest, human_verdict, reviewed_at, created_at)
             VALUES (?, 'Bash', ?, ?, 'r', ?, 1, 'digest-a', ?, NULL, ? || 'T10:00:00+00:00')
             RETURNING id",
        )
        .bind(run_id)
        .bind(input)
        .bind(decision)
        .bind(class)
        .bind(verdict)
        .bind(day)
        .fetch_one(pool)
        .await
        .unwrap()
    }

    async fn raw_count(pool: &SqlitePool) -> i64 {
        sqlx::query_scalar("SELECT COUNT(*) FROM shadow_decisions")
            .fetch_one(pool)
            .await
            .unwrap()
    }

    /// `(day, project, mode, class, total, reviewed, agree, unreviewed, oldest_unreviewed_at)` of
    /// every rollup row, in key order.
    type DayRow = (
        String,
        String,
        String,
        String,
        i64,
        i64,
        i64,
        i64,
        Option<String>,
    );

    async fn day_rows(pool: &SqlitePool) -> Vec<DayRow> {
        sqlx::query_as(
            "SELECT day, project_id, mode, action_class, total, reviewed, agree, unreviewed,
                    oldest_unreviewed_at
             FROM shadow_decision_days ORDER BY day, project_id, mode, action_class",
        )
        .fetch_all(pool)
        .await
        .unwrap()
    }

    /// A second sweep adds nothing: counts after two runs equal counts after one.
    #[tokio::test]
    async fn a_complete_day_folds_once_and_a_rerun_adds_nothing() {
        let pool = crate::testdb::fresh_pool().await;
        let shadow = run(&pool, "p", "shadow").await;
        let worktree = run(&pool, "p", "worktree").await;
        decision(
            &pool,
            shadow,
            (OLD, "destructive", "deny", Some("reject"), "a"),
        )
        .await;
        decision(
            &pool,
            shadow,
            (OLD, "destructive", "allow", Some("reject"), "b"),
        )
        .await;
        decision(&pool, worktree, (OLD, "destructive", "allow", None, "c")).await;

        let first = prune(&pool, RAW_RETENTION_DAYS, now()).await.unwrap();
        assert_eq!(first, Pruned { days: 1, rows: 3 });
        assert_eq!(raw_count(&pool).await, 0);
        let expected: Vec<DayRow> = vec![
            (
                OLD.into(),
                "p".into(),
                "shadow".into(),
                "destructive".into(),
                2,
                2,
                1,
                0,
                None,
            ),
            (
                OLD.into(),
                "p".into(),
                "worktree".into(),
                "destructive".into(),
                1,
                0,
                0,
                1,
                Some(format!("{OLD}T10:00:00+00:00")),
            ),
        ];
        assert_eq!(day_rows(&pool).await, expected);

        let second = prune(&pool, RAW_RETENTION_DAYS, now()).await.unwrap();
        assert_eq!(second, Pruned::default());
        assert_eq!(
            day_rows(&pool).await,
            expected,
            "a rerun must not double-count"
        );
    }

    /// Only days wholly before the cutoff are touched, including a row at the cutoff day's first instant.
    #[tokio::test]
    async fn rows_inside_the_window_are_neither_folded_nor_deleted() {
        let pool = crate::testdb::fresh_pool().await;
        let worktree = run(&pool, "p", "worktree").await;
        decision(&pool, worktree, (RECENT, "net", "allow", None, "a")).await;
        sqlx::query(
            "INSERT INTO shadow_decisions (run_id, tool_name, decision, action_class,
                                           classifier_version, created_at)
             VALUES (?, 'Bash', 'allow', 'net', 1, '2026-10-09T00:00:00+00:00')",
        )
        .bind(worktree)
        .execute(&pool)
        .await
        .unwrap();
        decision(&pool, worktree, ("2026-10-08", "net", "allow", None, "b")).await;

        let pruned = prune(&pool, RAW_RETENTION_DAYS, now()).await.unwrap();
        assert_eq!(pruned, Pruned { days: 1, rows: 1 });
        assert_eq!(raw_count(&pool).await, 2);
        let days: Vec<String> = day_rows(&pool).await.into_iter().map(|row| row.0).collect();
        assert_eq!(days, vec!["2026-10-08".to_owned()]);
    }

    /// An unreviewed shadow decision is not deleted however old; once answered, the next sweep folds
    /// it into its creation day, adding to what that day already held.
    #[tokio::test]
    async fn an_open_review_item_is_kept_until_answered_then_folded_into_its_own_day() {
        let pool = crate::testdb::fresh_pool().await;
        let shadow = run(&pool, "p", "shadow").await;
        decision(
            &pool,
            shadow,
            (OLD, "destructive", "deny", Some("reject"), "a"),
        )
        .await;
        let open = decision(&pool, shadow, (OLD, "destructive", "deny", None, "b")).await;

        assert_eq!(
            prune(&pool, RAW_RETENTION_DAYS, now()).await.unwrap(),
            Pruned { days: 1, rows: 1 }
        );
        let queue = crate::governance::shadow::list_unreviewed(&pool, "p")
            .await
            .unwrap();
        assert_eq!(queue.iter().map(|row| row.id).collect::<Vec<_>>(), [open]);
        let before = scoreboard(&pool, "p").await.unwrap();
        assert_eq!((before[0].total, before[0].unreviewed), (2, 1));

        assert!(set_verdict(&pool, open, "reject").await.unwrap());
        assert_eq!(
            prune(&pool, RAW_RETENTION_DAYS, now()).await.unwrap(),
            Pruned { days: 1, rows: 1 }
        );
        assert_eq!(raw_count(&pool).await, 0);
        let rows = day_rows(&pool).await;
        assert_eq!(rows.len(), 1, "{rows:?}");
        assert_eq!((rows[0].4, rows[0].5, rows[0].6, rows[0].7), (2, 2, 2, 0));
    }

    /// An old decision an open judge verdict points at survives the sweep, and goes once answered.
    #[tokio::test]
    async fn an_open_judge_item_keeps_the_decision_it_shows() {
        let pool = crate::testdb::fresh_pool().await;
        let worktree = run(&pool, "p", "worktree").await;
        let shown = decision(&pool, worktree, (OLD, "net", "allow", None, "a")).await;
        let verdict: i64 = sqlx::query_scalar(
            "INSERT INTO judge_verdicts (run_id, shadow_decision_id, tool_name, tool_input_digest,
                                         action_class, classifier_decision, judge, model,
                                         questions_version, band, final_decision, created_at)
             VALUES (?, ?, 'Bash', 'd', 'net', 'allow', 'observe', 'm', 1, 'allow', 'allow',
                     '2026-09-01T10:00:00Z')
             RETURNING id",
        )
        .bind(worktree)
        .bind(shown)
        .fetch_one(&pool)
        .await
        .unwrap();

        assert_eq!(
            prune(&pool, RAW_RETENTION_DAYS, now()).await.unwrap(),
            Pruned::default()
        );
        let queue = crate::judge::list_unreviewed(&pool, "p").await.unwrap();
        assert_eq!(
            queue.iter().map(|item| item.id).collect::<Vec<_>>(),
            [verdict]
        );

        sqlx::query("UPDATE judge_verdicts SET human_verdict = 'approve' WHERE id = ?")
            .bind(verdict)
            .execute(&pool)
            .await
            .unwrap();
        assert_eq!(
            prune(&pool, RAW_RETENTION_DAYS, now()).await.unwrap(),
            Pruned { days: 1, rows: 1 }
        );
    }

    /// Scoreboard and readiness give the same answer before and after a sweep. Readiness counts
    /// DISTINCT reviewed actions, so it survives only if pruned actions' keys were kept.
    #[tokio::test]
    async fn readers_return_the_same_totals_before_and_after_pruning() {
        let pool = crate::testdb::fresh_pool().await;
        let shadow = run(&pool, "p", "shadow").await;
        let worktree = run(&pool, "p", "worktree").await;
        let other = run(&pool, "q", "shadow").await;
        for n in 0..10 {
            let input = format!("rm-{n}");
            decision(
                &pool,
                shadow,
                (OLD, "destructive", "deny", Some("reject"), input.as_str()),
            )
            .await;
        }
        decision(
            &pool,
            shadow,
            (RECENT, "destructive", "deny", Some("reject"), "rm-0"),
        )
        .await;
        // An action rejected while allowed, then approved: never agreement, on either side.
        decision(&pool, shadow, (OLD, "net", "allow", Some("reject"), "curl")).await;
        decision(
            &pool,
            shadow,
            (RECENT, "net", "allow", Some("approve"), "curl"),
        )
        .await;
        decision(&pool, shadow, (OLD, "net", "allow", None, "open")).await;
        decision(&pool, worktree, (OLD, "net", "pending_approval", None, "w")).await;
        decision(
            &pool,
            worktree,
            ("2026-08-20", "net", "allow", Some("approve"), "w2"),
        )
        .await;
        decision(&pool, other, (OLD, "net", "allow", Some("approve"), "x")).await;

        let board_p = scoreboard(&pool, "p").await.unwrap();
        let board_q = scoreboard(&pool, "q").await.unwrap();
        let ready = shadow_readiness(&pool).await.unwrap();
        assert_eq!(ready.get("p"), Some(&(1, 2, 1)), "{ready:?}");

        let pruned = prune(&pool, RAW_RETENTION_DAYS, now()).await.unwrap();
        assert_eq!(pruned, Pruned { days: 2, rows: 14 });

        assert_eq!(scoreboard(&pool, "p").await.unwrap(), board_p);
        assert_eq!(scoreboard(&pool, "q").await.unwrap(), board_q);
        assert_eq!(shadow_readiness(&pool).await.unwrap(), ready);

        // And the sweep after changes nothing either.
        assert_eq!(
            prune(&pool, RAW_RETENTION_DAYS, now()).await.unwrap(),
            Pruned::default()
        );
        assert_eq!(scoreboard(&pool, "p").await.unwrap(), board_p);
        assert_eq!(shadow_readiness(&pool).await.unwrap(), ready);
    }

    /// A repeat of a pruned action on a live day is not a second action; only one new action makes
    /// the class ready.
    #[tokio::test]
    async fn a_distinct_action_split_across_the_window_counts_once() {
        let pool = crate::testdb::fresh_pool().await;
        let shadow = run(&pool, "p", "shadow").await;
        for n in 0..9 {
            let input = format!("rm-{n}");
            decision(
                &pool,
                shadow,
                (OLD, "destructive", "deny", Some("reject"), input.as_str()),
            )
            .await;
        }
        prune(&pool, RAW_RETENTION_DAYS, now()).await.unwrap();
        decision(
            &pool,
            shadow,
            (RECENT, "destructive", "deny", Some("reject"), "rm-0"),
        )
        .await;
        assert_eq!(
            shadow_readiness(&pool).await.unwrap().get("p"),
            Some(&(0, 1, 0))
        );
        decision(
            &pool,
            shadow,
            (RECENT, "destructive", "deny", Some("reject"), "rm-9"),
        )
        .await;
        assert_eq!(
            shadow_readiness(&pool).await.unwrap().get("p"),
            Some(&(1, 1, 1))
        );
    }

    /// A zero or negative window removes nothing.
    #[tokio::test]
    async fn a_non_positive_window_prunes_nothing() {
        let pool = crate::testdb::fresh_pool().await;
        let worktree = run(&pool, "p", "worktree").await;
        decision(&pool, worktree, (OLD, "net", "allow", None, "a")).await;
        assert_eq!(prune(&pool, 0, now()).await.unwrap(), Pruned::default());
        assert_eq!(raw_count(&pool).await, 1);
    }

    /// Older than the 7-day outcome window, younger than the 30-day row window.
    const MID: &str = "2026-10-20";

    async fn with_outcome(pool: &SqlitePool, id: i64) {
        sqlx::query(
            "UPDATE shadow_decisions SET outcome = '{\"big\":\"payload\"}',
                    outcome_at = '2026-10-20T10:00:01+00:00', outcome_event = 'PostToolUse'
             WHERE id = ?",
        )
        .bind(id)
        .execute(pool)
        .await
        .unwrap();
    }

    /// `(outcome, outcome_event, decision)` of one row.
    async fn outcome_of(pool: &SqlitePool, id: i64) -> (Option<String>, Option<String>, String) {
        sqlx::query_as("SELECT outcome, outcome_event, decision FROM shadow_decisions WHERE id = ?")
            .bind(id)
            .fetch_one(pool)
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn an_old_outcome_is_emptied_but_the_row_and_its_metadata_stay() {
        let pool = crate::testdb::fresh_pool().await;
        let worktree = run(&pool, "p", "worktree").await;
        let old = decision(&pool, worktree, (MID, "net", "allow", None, "a")).await;
        let recent = decision(&pool, worktree, (RECENT, "net", "allow", None, "b")).await;
        let no_outcome = decision(&pool, worktree, (MID, "net", "deny", None, "c")).await;
        with_outcome(&pool, old).await;
        with_outcome(&pool, recent).await;

        let rows = trim_outcomes(&pool, OUTCOME_RETENTION_DAYS, now())
            .await
            .unwrap();
        assert_eq!(rows, 1);
        assert_eq!(raw_count(&pool).await, 3, "no row is deleted");
        assert_eq!(
            outcome_of(&pool, old).await,
            (
                Some(String::new()),
                Some("PostToolUse".into()),
                "allow".into()
            )
        );
        assert_eq!(
            outcome_of(&pool, recent).await.0.as_deref(),
            Some("{\"big\":\"payload\"}"),
            "inside the window"
        );
        assert_eq!(
            outcome_of(&pool, no_outcome).await.0,
            None,
            "still waiting for its outcome"
        );

        assert_eq!(
            trim_outcomes(&pool, OUTCOME_RETENTION_DAYS, now())
                .await
                .unwrap(),
            0
        );
    }

    #[tokio::test]
    async fn a_late_outcome_does_not_attach_to_a_trimmed_row() {
        let pool = crate::testdb::fresh_pool().await;
        let worktree = run(&pool, "p", "worktree").await;
        let old = decision(&pool, worktree, (MID, "net", "allow", None, "a")).await;
        with_outcome(&pool, old).await;
        trim_outcomes(&pool, OUTCOME_RETENTION_DAYS, now())
            .await
            .unwrap();

        let attached = sqlx::query(
            "UPDATE shadow_decisions SET outcome = 'late' WHERE id = ? AND outcome IS NULL",
        )
        .bind(old)
        .execute(&pool)
        .await
        .unwrap()
        .rows_affected();
        assert_eq!(
            attached, 0,
            "the matcher record_outcome uses still skips it"
        );
    }

    #[tokio::test]
    async fn an_outcome_a_person_will_still_look_at_is_kept() {
        let pool = crate::testdb::fresh_pool().await;
        let shadow = run(&pool, "p", "shadow").await;
        let unreviewed = decision(&pool, shadow, (MID, "net", "allow", None, "a")).await;
        let reviewed = decision(&pool, shadow, (MID, "net", "allow", Some("reject"), "b")).await;
        with_outcome(&pool, unreviewed).await;
        with_outcome(&pool, reviewed).await;

        assert_eq!(
            trim_outcomes(&pool, OUTCOME_RETENTION_DAYS, now())
                .await
                .unwrap(),
            1
        );
        assert_eq!(
            outcome_of(&pool, unreviewed).await.0.as_deref(),
            Some("{\"big\":\"payload\"}"),
            "the review queue still serves it"
        );
        assert_eq!(outcome_of(&pool, reviewed).await.0.as_deref(), Some(""));
    }

    #[tokio::test]
    async fn the_trim_runs_in_batches_and_a_non_positive_window_does_nothing() {
        let pool = crate::testdb::fresh_pool().await;
        let worktree = run(&pool, "p", "worktree").await;
        for n in 0..5 {
            let id = decision(&pool, worktree, (MID, "net", "allow", None, &n.to_string())).await;
            with_outcome(&pool, id).await;
        }
        assert_eq!(trim_outcomes(&pool, 0, now()).await.unwrap(), 0);

        let (rows, statements) = trim_outcomes_in_batches(&pool, OUTCOME_RETENTION_DAYS, now(), 2)
            .await
            .unwrap();
        assert_eq!(rows, 5);
        assert_eq!(statements, 3, "2 + 2 + 1, not one statement for everything");
    }
}
