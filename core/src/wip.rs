//! §spec agenticos-foundation-and-autopilot
//!
//! The work-in-progress brake.
//!
//! The budget bounds what autonomy costs; this bounds what it costs *you*. An unbounded approval
//! queue turns autonomy into a second job — the system generates faster than the human reviews, and
//! the backlog becomes the very bottleneck the Autopilot existed to remove. So a project stops
//! starting new autonomous work once it already has enough unreviewed proposals waiting.
//!
//! Unlike the budget, this brake is self-clearing: it releases the moment the human reviews
//! something, because it throttles on the thing that is actually saturated.

use sqlx::SqlitePool;

/// Whether a project may start another autonomous run, judged by how much already waits for review.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WipDecision {
    Allow,
    Defer { reason: String },
}

/// The effective open-proposal ceiling for one project: its own override when set, otherwise the
/// global default. `None` means the brake is switched off (only expressible globally, by design).
pub async fn wip_limit(pool: &SqlitePool, project_id: &str) -> sqlx::Result<Option<i64>> {
    let project_override: Option<Option<i64>> =
        sqlx::query_scalar("SELECT wip_limit FROM autopilot_state WHERE project_id = ?")
            .bind(project_id)
            .fetch_optional(pool)
            .await?;
    if let Some(Some(limit)) = project_override {
        return Ok(Some(limit));
    }
    global_wip_limit(pool).await
}

/// The default ceiling every project inherits when it has no override of its own.
pub async fn global_wip_limit(pool: &SqlitePool) -> sqlx::Result<Option<i64>> {
    sqlx::query_scalar("SELECT wip_limit FROM autopilot_global LIMIT 1")
        .fetch_optional(pool)
        .await
        .map(Option::flatten)
}

/// The two terms, each as a scalar subquery, parameterized by the SQL expression naming the
/// project. `?1` for a bound read; `state.project_id` for a correlated one inside the roster.
///
/// **Macros and not `&str` constants, because the roster cannot bind a parameter.**
/// [`crate::governance::autopilot::project_roster`] reads every project in one pass, so its copy of this
/// arithmetic has to correlate against the outer row rather than bind `?1` — and that single
/// difference is the whole reason two hand-written copies existed at all. They drifted twice.
/// The first time, the shadow term lost its `runs.mode` scope in one copy; the second, the
/// proposals term kept every `kind` in one copy while the other had already excluded two, and the
/// roster showed 19 for a queue the daemon refused work at 13. Both were found in production, by
/// somebody reading two numbers that disagreed. A macro takes the one difference as an argument
/// and leaves nothing else to keep in sync: there is now one text, expanded twice.
///
/// **Excluding `skipped-item` is load-bearing and not tidying.** It and `action-approval` arrive
/// through the same function in `hooks.rs` and say opposite things about the scarce resource this
/// limit protects:
///
/// - *Work done, waiting for you to look at it.* That is what the limit is for — the
///   system generating faster than a person reviews — and it is what an action approval, a contact
///   merge and an unreviewed shadow decision all are.
/// - *Work NOT done, waiting for you to decide whether it should be.* A skipped item cost nobody
///   any attention and produced nothing to review. It is a note, not a queue.
///
/// Counting the second as the first would close autonomy at the third skipped item of a night with
/// the default limit of 3 — the job that skipped them would be the reason the next job is refused,
/// for work that was never done.
///
/// Spelled as an exclusion rather than as `kind = 'action-approval'`, deliberately, and the reason
/// is about the kinds that do not exist yet. `contact-merge` and `calendar-event` never reach this
/// count today for an unrelated reason — they are written with a NULL `project_id`, and the filter
/// above is per project — so either spelling would agree about them. Where the two forms differ is
/// on the NEXT kind somebody adds: an exclusion counts it by default and an inclusion drops it
/// silently, and for a brake, being counted is the direction to fail in.
///
/// **`fleet-exclusion` is the next kind, and it is the exception that paragraph was written to make
/// visible rather than to forbid.** It is the first kind that is inherently about one project's
/// jobs, so unlike the two above it does carry a `project_id` and does reach this count — the
/// default landed on it, exactly as designed, and the default is wrong here.
///
/// The direction is what settles it. Every other kind counted here is *the system produced
/// something and now needs you*; an exclusion is *you asked the system to do less*. Counting the
/// second as the first inverts the brake: at the default limit of 3, drawing three "these two must
/// not run together" edges would close the project's autonomy completely, and the person who asked
/// for restraint would be throttled by their own request — with a reason naming a review backlog
/// they do not have.
///
/// **`refused-action` is the third exclusion, and it is the accidental one the paragraph above
/// warns about, found the day the accident stopped holding.** A refused action is a record of
/// something the system was NOT allowed to do: the classifier or the injection barrier said no, the
/// turn carried on or ended, and nothing was produced for anyone to review. Nor can it be approved
/// into happening — `approve` answers 409 for it, which is why `get_refused_actions` in `http.rs`
/// gives it a door of its own. That makes it a note, the same species as `skipped-item`, and not
/// work waiting on a person.
///
/// For as long as it has existed it stayed out of this count only because `create_refused_action`
/// wrote it with a NULL `project_id` — the unrelated reason above, holding a kind out by accident.
/// On 2026-09-14 the row learned its run's project, so that a refusal could be attributed at all,
/// and without this line the skipped item's arithmetic comes back: job 26 on 2026-09-13 recorded six
/// refusals, and at the default limit of 3 one such night would close the project's autonomy for
/// work the system was stopped from doing.
///
/// **Read from `proposal_pending_counts`, not from the rows.** Pending `skipped-item` and
/// `refused-action` rows are never decided, so counting `proposals` walked a history that only grows.
/// The counters are kept per project and kind by triggers (migration 20261228052559), and the
/// exclusions are applied here, on the read, so this stays their one spelling. Until the seed has
/// written its marker the counters are partial and the second branch counts the rows; SQLite runs
/// only the branch the `CASE` takes.
macro_rules! open_proposals_term {
    ($project:literal) => {
        concat!(
            "(CASE WHEN EXISTS (SELECT 1 FROM proposal_pending_counts_seed)
     THEN (SELECT COALESCE(SUM(pending), 0) FROM proposal_pending_counts
     WHERE scope_project = ",
            $project,
            " AND kind <> 'skipped-item' AND kind <> 'fleet-exclusion'
       AND kind <> 'refused-action')
     ELSE (SELECT COUNT(*) FROM proposals
     WHERE project_id = ",
            $project,
            " AND status = 'pending'
       AND kind <> 'skipped-item' AND kind <> 'fleet-exclusion'
       AND kind <> 'refused-action') END)"
        )
    };
}

/// The unreviewed-shadow-decisions term, reported beside the proposals but NOT part of the brake:
/// shadow decisions are evidence for review, not WIP. It is scoped to `runs.mode = 'shadow'`
/// because a `worktree`-mode decision was already enforced and has no verdict left to give.
macro_rules! open_shadow_decisions_term {
    ($project:literal) => {
        concat!(
            "(SELECT COUNT(*) FROM shadow_decisions
     JOIN runs ON shadow_decisions.run_id = runs.id
     WHERE runs.project_id = ",
            $project,
            " AND shadow_decisions.human_verdict IS NULL
       AND runs.mode = 'shadow')"
        )
    };
}

pub(crate) use {open_proposals_term, open_shadow_decisions_term};

/// Name of the backfill that seeds `proposal_pending_counts` (see `backfill::register`).
pub const PENDING_COUNTS_SEED_BACKFILL: &str = "proposal_pending_counts_seed";

/// Registers the seed with the background backfill runner (call before `run_registered`).
pub fn register_backfill() {
    crate::backfill::register(PENDING_COUNTS_SEED_BACKFILL, |pool| async move {
        pending_counts_seed(&pool).await
    });
}

/// One backfill batch: rebuilds `proposal_pending_counts` from the pending rows and writes the seed
/// marker, in ONE transaction (the triggers keep it exact from then on). `Ok(1)` the batch that
/// seeded, `Ok(0)` once the marker exists. A crash rolls the whole transaction back.
pub async fn pending_counts_seed(pool: &SqlitePool) -> sqlx::Result<u64> {
    let mut tx = crate::storage::begin_write(pool).await?;
    let marked = sqlx::query(
        "INSERT OR IGNORE INTO proposal_pending_counts_seed (id, seeded_at) VALUES (1, ?)",
    )
    .bind(chrono::Utc::now().to_rfc3339())
    .execute(&mut *tx)
    .await?
    .rows_affected();
    if marked == 0 {
        return Ok(0);
    }
    sqlx::query("DELETE FROM proposal_pending_counts")
        .execute(&mut *tx)
        .await?;
    sqlx::query(
        "INSERT INTO proposal_pending_counts (scope_project, kind, pending)
         SELECT project_id, kind, COUNT(*) FROM proposals
         WHERE status = 'pending' AND project_id IS NOT NULL
         GROUP BY project_id, kind",
    )
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(1)
}

/// What a project has waiting on the human right now.
///
/// Only `proposals` is WIP. Unreviewed shadow decisions are evidence for review, not work in
/// progress, so they are reported beside the proposals but never brake new work.
///
/// Kept as one query so the roster's `queue_full` flag and this gate stay the same arithmetic --
/// literally the same text as the roster's own.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OpenReviewItems {
    /// Pending proposals, excluding the kinds that are notes rather than queue --
    /// see [`open_proposals_term`], which is where that exclusion is argued.
    pub proposals: i64,
    /// Unreviewed decisions from `shadow`-mode runs -- what `crate::governance::shadow::list_unreviewed`
    /// serves. Reported only; it does not count towards [`OpenReviewItems::total`].
    pub shadow_decisions: i64,
}

impl OpenReviewItems {
    /// What the brake compares against the ceiling: pending proposals only.
    pub fn total(self) -> i64 {
        self.proposals
    }
}

/// Both terms in one round trip, so a caller that reports the split reads it with the total.
pub async fn open_review_items(
    pool: &SqlitePool,
    project_id: &str,
) -> sqlx::Result<OpenReviewItems> {
    let (proposals, shadow_decisions): (i64, i64) = sqlx::query_as(concat!(
        "SELECT ",
        open_proposals_term!("?1"),
        ", ",
        open_shadow_decisions_term!("?1")
    ))
    .bind(project_id)
    .fetch_one(pool)
    .await?;
    Ok(OpenReviewItems {
        proposals,
        shadow_decisions,
    })
}

/// PURE: whether a queue at `open` is full against `limit`. Split out so the daemon's decision and
/// the roster flag the shell renders are the same comparison.
pub fn queue_full(open: i64, limit: Option<i64>) -> bool {
    limit.is_some_and(|limit| open >= limit)
}

/// Fails CLOSED — an unreadable queue defers rather than piling more onto a human who may already
/// be behind, the same posture the budget gate takes.
pub async fn wip_permits_new_run(pool: &SqlitePool, project_id: &str) -> WipDecision {
    let limit = match wip_limit(pool, project_id).await {
        Ok(None) => return WipDecision::Allow,
        Ok(Some(limit)) => limit,
        Err(error) => {
            return WipDecision::Defer {
                reason: format!("could not read the WIP limit: {error}"),
            };
        }
    };

    let items = match open_review_items(pool, project_id).await {
        Ok(items) => items,
        Err(error) => {
            return WipDecision::Defer {
                reason: format!("could not count open proposals: {error}"),
            };
        }
    };
    let open = items.total();

    if queue_full(open, Some(limit)) {
        // Only pending proposals fill the queue, so the reason names them.
        return WipDecision::Defer {
            reason: format!("{open} proposals already waiting for review (limit {limit})"),
        };
    }
    WipDecision::Allow
}

/// What the plan and step tests of the proposal counts share (here and in `proposals.rs`).
#[cfg(test)]
pub(crate) mod probe {
    use sqlx::{Row, SqlitePool};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicU64, Ordering};

    /// Fails when the plan walks anything but the seed marker, or builds an index on the spot.
    pub(crate) async fn assert_no_history_scan(pool: &SqlitePool, sql: &str) {
        let rows = sqlx::query(sqlx::AssertSqlSafe(format!("EXPLAIN QUERY PLAN {sql}")))
            .fetch_all(pool)
            .await
            .unwrap();
        assert!(!rows.is_empty(), "no plan for {sql}");
        let plan: Vec<String> = rows.iter().map(|row| row.get("detail")).collect();
        for step in &plan {
            // `state` is the roster's outer walk over the projects, not a history table.
            let allowed = [
                "SCAN CONSTANT ROW",
                "SCAN proposal_pending_counts_seed",
                "SCAN state",
            ];
            assert!(
                !step.starts_with("SCAN ") || allowed.iter().any(|ok| step.starts_with(ok)),
                "scan in {plan:?}"
            );
            assert!(!step.contains("AUTOMATIC"), "automatic index in {plan:?}");
        }
    }

    /// The virtual-machine instructions `run` costs on `pool`, which must hold one connection.
    pub(crate) async fn steps<T>(pool: &SqlitePool, run: impl Future<Output = T>) -> u64 {
        let count = Arc::new(AtomicU64::new(0));
        let seen = Arc::clone(&count);
        let mut connection = pool.acquire().await.unwrap();
        connection
            .lock_handle()
            .await
            .unwrap()
            .set_progress_handler(1, move || {
                seen.fetch_add(1, Ordering::Relaxed);
                true
            });
        drop(connection);
        run.await;
        let mut connection = pool.acquire().await.unwrap();
        connection
            .lock_handle()
            .await
            .unwrap()
            .remove_progress_handler();
        count.load(Ordering::Relaxed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Finished and never-decided rows: what piles up in `proposals` and must not be walked.
    async fn add_history(pool: &SqlitePool, project_id: &str, count: i64) {
        for (kind, status) in [
            ("skipped-item", "pending"),
            ("refused-action", "pending"),
            ("action-approval", "approved"),
        ] {
            sqlx::query(
                "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < ?)
                 INSERT INTO proposals (kind, status, project_id, reasoning, created_at)
                 SELECT ?, ?, ?, 'old', '2026-01-01T00:00:00Z' FROM n",
            )
            .bind(count)
            .bind(kind)
            .bind(status)
            .bind(project_id)
            .execute(pool)
            .await
            .unwrap();
        }
    }

    async fn term(pool: &SqlitePool, project_id: &str) -> i64 {
        sqlx::query_scalar(concat!("SELECT ", open_proposals_term!("?1")))
            .bind(project_id)
            .fetch_one(pool)
            .await
            .unwrap()
    }

    /// The answer the counters must reproduce, spelled independently of the macro's counter branch.
    async fn counted_from_rows(pool: &SqlitePool, project_id: &str) -> i64 {
        sqlx::query_scalar(
            "SELECT COUNT(*) FROM proposals
             WHERE project_id = ? AND status = 'pending'
               AND kind NOT IN ('skipped-item', 'fleet-exclusion', 'refused-action')",
        )
        .bind(project_id)
        .fetch_one(pool)
        .await
        .unwrap()
    }

    /// Every counter row equals a fresh count of the rows, and no other row exists.
    async fn assert_counters_exact(pool: &SqlitePool) {
        let counters: Vec<(String, String, i64)> = sqlx::query_as(
            "SELECT scope_project, kind, pending FROM proposal_pending_counts ORDER BY 1, 2",
        )
        .fetch_all(pool)
        .await
        .unwrap();
        let rows: Vec<(String, String, i64)> = sqlx::query_as(
            "SELECT project_id, kind, COUNT(*) FROM proposals
             WHERE status = 'pending' AND project_id IS NOT NULL GROUP BY 1, 2 ORDER BY 1, 2",
        )
        .fetch_all(pool)
        .await
        .unwrap();
        assert_eq!(counters, rows);
    }

    #[tokio::test]
    async fn the_seeded_counters_answer_what_the_rows_answer() {
        let pool = test_pool().await;
        add_pending_proposals(&pool, "project-a", 3).await;
        sqlx::query(
            "INSERT INTO proposals (kind, status, project_id, reasoning, created_at)
             VALUES ('calendar-event', 'pending', 'project-b', 'r', '2026-01-01T00:00:00Z')",
        )
        .execute(&pool)
        .await
        .unwrap();
        add_history(&pool, "project-a", 5).await;
        add_pending_exclusions(&pool, "project-a", 2).await;

        let mut unseeded = Vec::new();
        for project in ["project-a", "project-b", "project-none"] {
            unseeded.push(term(&pool, project).await);
        }
        assert_eq!(unseeded, [3, 1, 0]);

        assert_eq!(pending_counts_seed(&pool).await.unwrap(), 1);
        assert_eq!(pending_counts_seed(&pool).await.unwrap(), 0);

        let mut seeded = Vec::new();
        for project in ["project-a", "project-b", "project-none"] {
            seeded.push(term(&pool, project).await);
        }
        assert_eq!(seeded, unseeded);
        assert_counters_exact(&pool).await;
    }

    #[tokio::test]
    async fn the_triggers_keep_the_counters_exact() {
        let pool = test_pool().await;
        assert_eq!(pending_counts_seed(&pool).await.unwrap(), 1);
        add_pending_proposals(&pool, "project-a", 3).await;
        add_history(&pool, "project-a", 2).await;
        sqlx::query(
            "INSERT INTO proposals (kind, status, project_id, reasoning, created_at)
             VALUES ('contact-merge', 'pending', NULL, 'r', '2026-01-01T00:00:00Z')",
        )
        .execute(&pool)
        .await
        .unwrap();
        assert_counters_exact(&pool).await;

        for change in [
            "UPDATE proposals SET status = 'approved' WHERE id = 1",
            "UPDATE proposals SET status = 'pending' WHERE id = 1",
            "UPDATE proposals SET status = 'pending' WHERE kind = 'action-approval'",
            "UPDATE proposals SET kind = 'skipped-item' WHERE id = 2",
            "UPDATE proposals SET project_id = 'project-b' WHERE id = 3",
            "UPDATE proposals SET project_id = NULL WHERE id = 3",
            "UPDATE proposals SET project_id = 'project-b' WHERE project_id IS NULL",
            "DELETE FROM proposals WHERE id = 1",
            "DELETE FROM proposals WHERE status <> 'pending'",
        ] {
            sqlx::query(change).execute(&pool).await.unwrap();
            assert_counters_exact(&pool).await;
            for project in ["project-a", "project-b"] {
                assert_eq!(
                    term(&pool, project).await,
                    counted_from_rows(&pool, project).await,
                    "{change}"
                );
            }
        }

        sqlx::query("DELETE FROM proposals")
            .execute(&pool)
            .await
            .unwrap();
        let left: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM proposal_pending_counts")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(left, 0, "a project with nothing pending keeps no row");
    }

    #[tokio::test]
    async fn the_waiting_term_does_not_walk_the_history() {
        let pool = test_pool().await;
        add_project(&pool, "project-a").await;
        add_pending_proposals(&pool, "project-a", 3).await;
        add_history(&pool, "project-a", 10).await;

        probe::assert_no_history_scan(&pool, concat!("SELECT ", open_proposals_term!("?1"))).await;
        probe::assert_no_history_scan(
            &pool,
            concat!(
                "SELECT ",
                open_proposals_term!("state.project_id"),
                " FROM autopilot_state state"
            ),
        )
        .await;

        pending_counts_seed(&pool).await.unwrap();
        // The first run also pays for preparing the statement, which sqlx then caches.
        term(&pool, "project-a").await;
        let seeded_small = probe::steps(&pool, term(&pool, "project-a")).await;
        add_history(&pool, "project-a", 990).await;
        let seeded_large = probe::steps(&pool, term(&pool, "project-a")).await;
        assert!(seeded_small > 0);
        assert_eq!(seeded_large, seeded_small);
        assert_eq!(term(&pool, "project-a").await, 3);

        // Without the marker the rows are counted and the cost follows the history, which shows the
        // probe measures it.
        sqlx::query("DELETE FROM proposal_pending_counts_seed")
            .execute(&pool)
            .await
            .unwrap();
        let unseeded = probe::steps(&pool, term(&pool, "project-a")).await;
        assert!(unseeded > seeded_large * 10);
    }

    async fn test_pool() -> SqlitePool {
        crate::testdb::fresh_pool().await
    }

    async fn add_project(pool: &SqlitePool, project_id: &str) {
        sqlx::query("INSERT INTO autopilot_state (project_id, mode) VALUES (?, 'shadow')")
            .bind(project_id)
            .execute(pool)
            .await
            .unwrap();
    }

    /// Shadow work waiting for review: a run owned by the project, plus decisions recorded under it
    /// with no human verdict yet. This is what a shadow run actually produces — no proposal is ever
    /// minted — which is why the brake has to see it.
    async fn add_unreviewed_shadow_decisions(pool: &SqlitePool, project_id: &str, count: usize) {
        add_unreviewed_decisions_in_mode(pool, project_id, "shadow", count).await;
    }

    /// Same shape as `add_unreviewed_shadow_decisions`, but the owning run can be seeded under any
    /// mode — in particular `worktree`, to prove an already-enforced decision does not count here.
    async fn add_unreviewed_decisions_in_mode(
        pool: &SqlitePool,
        project_id: &str,
        mode: &str,
        count: usize,
    ) {
        let run_id = sqlx::query(
            "INSERT INTO runs (project_id, prompt, status, mode, created_at)
             VALUES (?, 'work', 'completed', ?, '2026-07-27T00:00:00Z')",
        )
        .bind(project_id)
        .bind(mode)
        .execute(pool)
        .await
        .unwrap()
        .last_insert_rowid();

        for index in 0..count {
            sqlx::query(
                "INSERT INTO shadow_decisions
                 (run_id, tool_name, decision, action_class, classifier_version, created_at)
                 VALUES (?, 'Bash', 'allow', 'read-local', 2, ?)",
            )
            .bind(run_id)
            .bind(format!("2026-07-27T00:0{index}:00Z"))
            .execute(pool)
            .await
            .unwrap();
        }
    }

    async fn add_pending_proposals(pool: &SqlitePool, project_id: &str, count: usize) {
        for index in 0..count {
            sqlx::query(
                "INSERT INTO proposals (kind, status, run_id, project_id, reasoning, created_at)
                 VALUES ('action-approval', 'pending', ?, ?, 'test', '2026-07-27T00:00:00Z')",
            )
            .bind(index as i64 + 1)
            .bind(project_id)
            .execute(pool)
            .await
            .unwrap();
        }
    }

    async fn add_skipped_items(pool: &SqlitePool, project_id: &str, count: usize) {
        for index in 0..count {
            sqlx::query(
                "INSERT INTO proposals (kind, status, run_id, project_id, reasoning, created_at)
                 VALUES ('skipped-item', 'pending', ?, ?, 'test', '2026-08-07T00:00:00Z')",
            )
            .bind(index as i64 + 100)
            .bind(project_id)
            .execute(pool)
            .await
            .unwrap();
        }
    }

    async fn add_pending_exclusions(pool: &SqlitePool, project_id: &str, count: usize) {
        for _ in 0..count {
            sqlx::query(
                "INSERT INTO proposals (kind, status, run_id, project_id, reasoning, created_at)
                 VALUES ('fleet-exclusion', 'pending', NULL, ?, 'test', '2026-08-15T00:00:00Z')",
            )
            .bind(project_id)
            .execute(pool)
            .await
            .unwrap();
        }
    }

    /// Refusals minted by the real constructor, each on a run of its own that belongs to the project
    /// — one open refusal per run is what `one_open_refused_action_per_run` allows, and job 26's six
    /// were six nodes. Through `create_refused_action` rather than a hand-written INSERT, so the
    /// `project_id` the brake sees is the one production writes and not one this fixture chose.
    async fn add_refused_actions(pool: &SqlitePool, project_id: &str, count: usize) {
        for _ in 0..count {
            let run_id = sqlx::query(
                "INSERT INTO runs (project_id, prompt, status, mode, created_at)
                 VALUES (?, 'node', 'completed', 'worktree', '2026-09-13T00:00:00Z')",
            )
            .bind(project_id)
            .execute(pool)
            .await
            .unwrap()
            .last_insert_rowid();
            crate::proposals::create_refused_action(
                pool,
                run_id,
                None,
                "Bash",
                "the classifier did not recognise this command",
                Some(r#"{"command":"cargo fmt --all"}"#),
                None,
            )
            .await
            .unwrap();
        }
    }

    /// A request from the person is not a queue for the person.
    ///
    /// The pair is the test, and neither half is enough on its own: the first would pass with the
    /// count broken to zero, the second passes with today's SQL. Together they pin the behaviour
    /// between the two.
    ///
    /// The arithmetic this prevents, at the default limit of 3: somebody who draws three exclusions
    /// — asking for LESS to happen at once — closes their project's autonomy entirely, and the
    /// brake's reason would tell them they have work waiting for review that they do not have.
    #[tokio::test]
    async fn a_pending_exclusion_does_not_fill_the_review_queue() {
        let pool = test_pool().await;
        add_project(&pool, "project-a").await;
        add_pending_exclusions(&pool, "project-a", 5).await;

        assert_eq!(
            open_review_items(&pool, "project-a").await.unwrap().total(),
            0,
            "five requests from the person are no backlog at all"
        );
        assert_eq!(
            wip_permits_new_run(&pool, "project-a").await,
            WipDecision::Allow
        );

        // And the count is not simply broken: an action approval beside them still counts.
        add_pending_proposals(&pool, "project-a", 1).await;
        assert_eq!(
            open_review_items(&pool, "project-a").await.unwrap().total(),
            1
        );
    }

    #[test]
    fn queue_full_only_when_a_limit_is_set_and_reached() {
        assert!(!queue_full(9, None));
        assert!(!queue_full(2, Some(3)));
        assert!(queue_full(3, Some(3)));
        // Over the line (a limit lowered under an existing queue) still counts as full.
        assert!(queue_full(5, Some(3)));
    }

    /// Shadow decisions are evidence for review, not WIP: however many are unreviewed, they are
    /// reported but never fill the queue or brake new work.
    #[tokio::test]
    async fn unreviewed_shadow_decisions_do_not_count_towards_the_queue() {
        let pool = test_pool().await;
        add_project(&pool, "project-a").await;
        add_unreviewed_shadow_decisions(&pool, "project-a", 5).await;

        let items = open_review_items(&pool, "project-a").await.unwrap();
        assert_eq!(items.total(), 0);
        assert_eq!(items.shadow_decisions, 5, "still reported on their own");
        assert_eq!(
            wip_permits_new_run(&pool, "project-a").await,
            WipDecision::Allow
        );
    }

    /// A `worktree`-mode decision was already ENFORCED — the command ran — so there is no verdict
    /// left for a human to give it, and it must not spend the review-backlog limit.
    ///
    /// Measured on the real database this task fixes: 1226 unreviewed `worktree`-mode `allow` rows,
    /// against a `wip_limit` of 3, with an empty review queue. Without this filter every one of
    /// those projects refuses to start new work forever, because nothing will ever present those
    /// rows for a human to clear.
    #[tokio::test]
    async fn an_enforced_worktree_decision_is_not_a_review_backlog() {
        let pool = test_pool().await;
        add_project(&pool, "project-a").await;
        add_unreviewed_decisions_in_mode(&pool, "project-a", "worktree", 50).await;

        assert_eq!(
            open_review_items(&pool, "project-a").await.unwrap().total(),
            0,
            "an enforced worktree decision is not a review backlog"
        );
        assert_eq!(
            wip_permits_new_run(&pool, "project-a").await,
            WipDecision::Allow
        );
    }

    /// Pending proposals count in full, and the `skipped-item` / `fleet-exclusion` exclusions
    /// argued above still hold; shadow and worktree decisions are not part of the total.
    #[tokio::test]
    async fn proposals_still_count_and_the_exclusions_stay_out() {
        let pool = test_pool().await;
        add_project(&pool, "project-a").await;
        add_pending_proposals(&pool, "project-a", 2).await;
        add_skipped_items(&pool, "project-a", 5).await;
        add_pending_exclusions(&pool, "project-a", 5).await;
        add_unreviewed_decisions_in_mode(&pool, "project-a", "shadow", 1).await;
        add_unreviewed_decisions_in_mode(&pool, "project-a", "worktree", 50).await;

        assert_eq!(
            open_review_items(&pool, "project-a").await.unwrap().total(),
            2,
            "2 pending proposals; the shadow decision, skipped items, exclusions and the \
             worktree decisions must not count"
        );
    }

    #[tokio::test]
    async fn shadow_decisions_are_reported_apart_from_proposals() {
        let pool = test_pool().await;
        add_project(&pool, "project-a").await;
        add_pending_proposals(&pool, "project-a", 2).await;
        add_unreviewed_shadow_decisions(&pool, "project-a", 1).await;

        let items = open_review_items(&pool, "project-a").await.unwrap();
        assert_eq!((items.proposals, items.shadow_decisions), (2, 1));
        assert_eq!(items.total(), 2);
    }

    /// A skipped item is not a review backlog, and counting it as one would close the autonomy this
    /// brake is supposed to pace.
    ///
    /// The two kinds share a table and arrive through the same function in `hooks.rs`, which is
    /// exactly why the distinction has to be pinned rather than trusted to a reader: one is work
    /// DONE waiting to be looked at — the scarce resource — and the other is work
    /// NOT done, waiting on a decision, which has consumed no attention and produced nothing to
    /// review.
    ///
    /// The arithmetic below is the failure this prevents, at the default limit of 3: a night that
    /// skips three items would refuse the next job, for work nobody did.
    #[tokio::test]
    async fn a_skipped_item_is_not_a_review_backlog() {
        let pool = test_pool().await;
        add_project(&pool, "project-a").await;
        add_pending_proposals(&pool, "project-a", 1).await;
        add_skipped_items(&pool, "project-a", 5).await;

        assert_eq!(
            open_review_items(&pool, "project-a").await.unwrap().total(),
            1,
            "only the action approval is a review item"
        );
        assert!(
            matches!(
                wip_permits_new_run(&pool, "project-a").await,
                WipDecision::Allow
            ),
            "five skipped items must not spend a limit of three"
        );
    }

    /// A refusal is a record of what the system was stopped from doing, not work waiting on a
    /// person, and since it carries its run's project it is in reach of this count.
    ///
    /// Six because job 26 on 2026-09-13 recorded six. At the default limit of 3, counting them would
    /// make the refusals of one night the reason the next job is refused. The first assertion is
    /// what keeps the rest honest: were the refusals written with no project, they would miss the
    /// per-project filter and pass for a reason that has nothing to do with the exclusion.
    #[tokio::test]
    async fn a_refused_action_is_not_a_review_backlog() {
        let pool = test_pool().await;
        add_project(&pool, "project-a").await;
        add_refused_actions(&pool, "project-a", 6).await;

        let attributed: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM proposals
             WHERE kind = 'refused-action' AND status = 'pending' AND project_id = 'project-a'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(attributed, 6, "the refusals must be the project's own");

        assert_eq!(
            open_review_items(&pool, "project-a").await.unwrap().total(),
            0,
            "six refusals are no backlog at all"
        );
        assert_eq!(
            wip_permits_new_run(&pool, "project-a").await,
            WipDecision::Allow,
            "six refusals must not spend a limit of three"
        );

        // And the count is not simply broken: an action approval beside them still counts.
        add_pending_proposals(&pool, "project-a", 1).await;
        assert_eq!(
            open_review_items(&pool, "project-a")
                .await
                .unwrap()
                .proposals,
            1
        );
    }

    #[tokio::test]
    async fn the_global_default_is_on_at_three() {
        let pool = test_pool().await;
        add_project(&pool, "project-a").await;

        // Migration 0017 ships the brake engaged, so a fresh install is protected by default.
        assert_eq!(global_wip_limit(&pool).await.unwrap(), Some(3));
        assert_eq!(wip_limit(&pool, "project-a").await.unwrap(), Some(3));
    }

    #[tokio::test]
    async fn a_project_override_wins_over_the_global_default() {
        let pool = test_pool().await;
        add_project(&pool, "project-a").await;
        add_project(&pool, "project-b").await;
        sqlx::query("UPDATE autopilot_state SET wip_limit = 1 WHERE project_id = 'project-a'")
            .execute(&pool)
            .await
            .unwrap();

        assert_eq!(wip_limit(&pool, "project-a").await.unwrap(), Some(1));
        // project-b left its override NULL, so it still inherits.
        assert_eq!(wip_limit(&pool, "project-b").await.unwrap(), Some(3));
    }

    #[tokio::test]
    async fn a_null_global_limit_switches_the_brake_off() {
        let pool = test_pool().await;
        add_project(&pool, "project-a").await;
        sqlx::query("UPDATE autopilot_global SET wip_limit = NULL")
            .execute(&pool)
            .await
            .unwrap();
        add_pending_proposals(&pool, "project-a", 50).await;

        assert_eq!(wip_limit(&pool, "project-a").await.unwrap(), None);
        assert_eq!(
            wip_permits_new_run(&pool, "project-a").await,
            WipDecision::Allow
        );
    }

    #[tokio::test]
    async fn a_full_queue_defers_and_an_empty_one_allows() {
        let pool = test_pool().await;
        add_project(&pool, "project-a").await;

        assert_eq!(
            wip_permits_new_run(&pool, "project-a").await,
            WipDecision::Allow
        );

        add_pending_proposals(&pool, "project-a", 3).await;

        let WipDecision::Defer { reason } = wip_permits_new_run(&pool, "project-a").await else {
            panic!("a full queue must defer");
        };
        assert!(reason.contains('3'), "got: {reason}");
    }

    #[tokio::test]
    async fn decided_proposals_release_the_brake() {
        let pool = test_pool().await;
        add_project(&pool, "project-a").await;
        add_pending_proposals(&pool, "project-a", 3).await;
        sqlx::query("UPDATE proposals SET status = 'approved' WHERE id = 1")
            .execute(&pool)
            .await
            .unwrap();

        // Self-clearing: reviewing ONE item is enough to let work start again.
        assert_eq!(
            open_review_items(&pool, "project-a").await.unwrap().total(),
            2
        );
        assert_eq!(
            wip_permits_new_run(&pool, "project-a").await,
            WipDecision::Allow
        );
    }

    #[tokio::test]
    async fn the_queue_is_counted_per_project() {
        let pool = test_pool().await;
        add_project(&pool, "project-a").await;
        add_project(&pool, "project-b").await;
        add_pending_proposals(&pool, "project-a", 3).await;

        assert_eq!(
            open_review_items(&pool, "project-b").await.unwrap().total(),
            0
        );
        assert_eq!(
            wip_permits_new_run(&pool, "project-b").await,
            WipDecision::Allow
        );
    }
}
