//! The job rows: loading a view, status writes guarded by compare-and-set, inserting, cancelling, and recovering orphans at startup.

use super::*;

/// A job whose node stopped to ask permission for one action.
pub const STATUS_AWAITING_APPROVAL: &str = "awaiting_approval";

/// Assembles what `next_step` needs from the two tables.
///
/// `items` is the queue of ONE fan: `implement` rows with a non-NULL `ordinal`, in ordinal order.
/// Singleton rows (`plan`, `review`, ...) have a NULL ordinal and never enter the queue.
pub async fn load_view(pool: &SqlitePool, job_id: i64) -> sqlx::Result<JobView> {
    let (review_wanted, gate_retries, team_id): (i64, i64, Option<String>) =
        sqlx::query_as("SELECT review, gate_retries, team_id FROM jobs WHERE id = ?")
            .bind(job_id)
            .fetch_one(pool)
            .await?;

    let (round, dry_rounds, max_rounds, replan_done, opened_by, rule_name, budget_usd): RoundColumns =
        sqlx::query_as(
            "SELECT round, dry_rounds, max_rounds, replan_done, replan_run_id, rule_name, budget_usd
             FROM jobs WHERE id = ?",
        )
        .bind(job_id)
        .fetch_one(pool)
        .await?;

    // Deliberately NOT filtered by round: earlier rounds' items are all terminal, which `next_step`
    // already walks past. Unfiltered keeps a vector position equal to the ordinal (`advance` looks
    // items up by it) and keeps `ending()` right across rounds. `gate_attempts` travels with the
    // status because `gate_failed` is retriable or over only against the job's budget.
    let items: Vec<(String, i64, Option<String>, Option<String>)> = sqlx::query_as(
        "SELECT status, gate_attempts, depends_on, files FROM job_nodes
         WHERE job_id = ? AND node_id = 'implement' AND ordinal IS NOT NULL ORDER BY ordinal",
    )
    .bind(job_id)
    .fetch_all(pool)
    .await?;

    // The team's ceiling, read here rather than carried on `jobs`, because it is the team's number
    // and an owner who raises it means it to apply to the job running right now. One without a
    // team, and never zero: a 0 would build an empty batch forever over a queue that still owes work.
    let max_parallel: i64 = match team_id.as_deref() {
        Some(team) => sqlx::query_scalar("SELECT max_parallel FROM teams WHERE id = ?")
            .bind(team)
            .fetch_optional(pool)
            .await?
            .unwrap_or(1),
        None => 1,
    };

    // Both node states are read by stage, not from the job's status: the job can be sitting in
    // `waiting` for budget while a node is the thing that has yet to run.
    let latest_node = |stage: &'static str| async move {
        sqlx::query_scalar::<_, String>(
            "SELECT status FROM runs WHERE job_id = ? AND stage = ? ORDER BY id DESC LIMIT 1",
        )
        .bind(job_id)
        .bind(stage)
        .fetch_optional(pool)
        .await
    };
    // The one question the unfiltered queue above cannot answer: did THIS round put anything in it.
    let queued_this_round: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM job_nodes
             WHERE job_id = ? AND round = ? AND node_id = 'implement' AND ordinal IS NOT NULL",
    )
    .bind(job_id)
    .bind(round)
    .fetch_one(pool)
    .await?;
    // And the one after it: did anything this round queued PASS. Asked of the rows for the same
    // reason, and asked on every read rather than written down, so a round spared its review is
    // spared it again after a restart — see `ReviewState::Skipped`.
    let passed_this_round: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM job_nodes
         WHERE job_id = ? AND round = ? AND status = 'passed'
           AND node_id = 'implement' AND ordinal IS NOT NULL",
    )
    .bind(job_id)
    .bind(round)
    .fetch_one(pool)
    .await?;

    let planned = plan_is_recorded(pool, job_id).await?;
    let plan_run = latest_node("plan").await?;
    let spec_run = latest_node("spec").await?;

    // The replan node is what OPENS a round, so its id is the line between one round and the last —
    // which is how the review below is scoped without a `runs.round` column. Without the scoping the
    // second round would read the first round's finished review as its own and skip reviewing itself.
    let latest_replan: Option<(i64, String)> = sqlx::query_as(
        "SELECT id, status FROM runs WHERE job_id = ? AND stage = 'replan' ORDER BY id DESC LIMIT 1",
    )
    .bind(job_id)
    .fetch_optional(pool)
    .await?;
    // `jobs.replan_run_id` and NOT the latest replan run: that one may still be deciding whether there
    // is another round, and using its id would drop this round's finished review from view. The column
    // is written only once a replan's answer has been acted on.
    let round_opened_at = opened_by.unwrap_or(0);
    // The round's latest review, how many reviews the round has had, and — for a review that
    // FAILED, and only then — what it printed. The `CASE` is the point of the second column: a
    // review that completed can carry a long stream, and nothing here reads it, so it is never loaded.
    let latest_review: Option<(i64, String, i64)> = sqlx::query_as(
        "SELECT id, status,
                (SELECT COUNT(*) FROM runs WHERE job_id = ? AND stage = 'review' AND id > ?)
         FROM runs WHERE job_id = ? AND stage = 'review' AND id > ?
         ORDER BY id DESC LIMIT 1",
    )
    .bind(job_id)
    .bind(round_opened_at)
    .bind(job_id)
    .bind(round_opened_at)
    .fetch_optional(pool)
    .await?;
    let review_run: Option<(String, Option<String>, i64)> = match latest_review {
        Some((id, status, count)) => {
            let stdout = if status == "failed" {
                crate::execution::runs::run_output::stdout(pool, id).await?
            } else {
                None
            };
            Some((status, stdout, count))
        }
        None => None,
    };

    let review = match (review_wanted != 0, review_run) {
        (false, _) => ReviewState::NotWanted,
        // Only while the round has no review of its own. One already running, or landed, is read
        // for what it is.
        (true, None) if passed_this_round == 0 => ReviewState::Skipped,
        (true, None) => ReviewState::Pending,
        (true, Some((status, _, _))) if node_in_flight(&status) => ReviewState::Running,
        // The one exception to the arm below, and narrow on purpose: the round's FIRST review,
        // ended `failed` (the stream is only loaded for that status), on an API error the CLI
        // itself says a second attempt can get past. A node that never reached the model judged
        // nothing; every other failure and every second review stays `Done`. See `ReviewState::Retry`.
        (true, Some((_, Some(stdout), 1))) if failed_on_a_retryable_error(&stdout) => {
            ReviewState::Retry
        }
        // A review that failed is still a review that happened. Its verdict is advisory — the gate
        // gives ship/no-ship — so a job does not fail for want of one, and
        // re-running it would spend a whole node to re-derive an opinion nobody is blocked on.
        (true, Some(_)) => ReviewState::Done,
    };

    Ok(JobView {
        // `planned` is `plan_is_recorded`: a `plan` node that finished, including a planner that
        // honestly found nothing to do, or a queue that exists. The queue reading is what stops a
        // lost row from spawning a second planner on top of a queue that already exists.
        // `specced` has three arms: a spec run that has ended, any plan node at all (a running or
        // paused planner must not send the job back to write a brief), or a recorded plan.
        specced: spec_run
            .as_deref()
            .is_some_and(|status| !node_in_flight(status))
            || plan_run.is_some()
            || planned,
        speccing: spec_run.as_deref().is_some_and(node_in_flight),
        planned,
        planning: plan_run.as_deref().is_some_and(node_in_flight),
        items: items
            .iter()
            .map(|(status, attempts, depends_on, files)| ItemView {
                state: item_state_from(status, *attempts, gate_retries),
                // A list that will not parse is read as no list at all, and that is the safe
                // direction: an item believed to depend on nothing is started early, where an item
                // believed to depend on something that is not there would never start. The column is
                // written from a checked plan, so a failure here means the row was edited by hand.
                depends_on: depends_on
                    .as_deref()
                    .and_then(|json| serde_json::from_str::<Vec<i64>>(json).ok())
                    .unwrap_or_default(),
                // And here the same unreadable list errs the OTHER way, because the direction that
                // is safe is the other one. An item believed to declare nothing clashes with
                // nobody and is started beside anything, so two of them could write one file at
                // once. An empty list is also what a job without a team has, hence `parse_plan`
                // refuses an empty `files` from a director before the row is written.
                files: files
                    .as_deref()
                    .and_then(|json| serde_json::from_str::<Vec<String>>(json).ok())
                    .unwrap_or_default(),
            })
            .collect(),
        review,
        rounds: RoundState {
            round,
            // NULL means "nobody asked for rounds", which is one round and the behaviour of every
            // job written before this column existed. Resolving it to the daemon ceiling instead
            // would switch rounds on for every `graph:` rule already scheduled, silently.
            max_rounds: max_rounds.unwrap_or(1).max(1),
            dry_rounds,
            replanning: latest_replan
                .as_ref()
                .is_some_and(|(_, status)| node_in_flight(status)),
            round_added_nothing: queued_this_round == 0,
            replanned: if replan_done != 0 {
                Replan::Done
            } else {
                Replan::NotYet
            },
            a_broken_item_may_go_round_again: commissioned_with_an_allowance(
                rule_name.as_deref(),
                budget_usd,
            ),
        },
        has_team: team_id.is_some(),
        max_parallel: max_parallel.max(1) as usize,
    })
}

/// A job that hit the four-hour ceiling; the rest of its queue is still worth doing.
pub const STATUS_EXPIRED: &str = "expired";
/// A job whose budget window is spent; starting it again tonight would stop in the same place.
pub const STATUS_STOPPED: &str = "stopped";
/// A job whose daemon died under it, and whose repository has moved on since.
pub const STATUS_INTERRUPTED: &str = "interrupted";
/// A job somebody stopped, at either level: one node, or the whole chain.
pub const STATUS_CANCELLED: &str = "cancelled";
/// An ITEM the job put down because it asked for a decision. Deliberately not in
/// [`TERMINAL_STATUSES`] below: that list is job endings, and a skipped item ends nothing — the job
/// carries on to the next one, which is the whole point of it.
pub const STATUS_SKIPPED: &str = "skipped";

/// An unfinished item a later round's replan took over. Terminal and not a failure: its replacement
/// is judged in its place, so a job that went round again after a failure can end other than `failed`.
pub const STATUS_SUPERSEDED: &str = "superseded";

/// Every ending this module can write. `gc_candidates` collects a job's worktree only for a status
/// listed there, so an ending missing from it leaks a directory; a test holds the two lists together.
pub const TERMINAL_STATUSES: [&str; 8] = [
    "completed",
    "failed",
    "gate_failed",
    "gate_errored",
    STATUS_EXPIRED,
    STATUS_STOPPED,
    STATUS_INTERRUPTED,
    STATUS_CANCELLED,
];

/// Writes a job's terminal status and stamps it done.
///
/// Compare-and-set: only a live job is retired, and the answer says whether this call did it, so a
/// cancel landing while a pass was in a gate is never overwritten. The first ending stands. Also
/// clears `wait_reason`, closes the job's working findings and releases its concurrency slot; every
/// ending funnels here so a new one cannot forget.
pub async fn retire(pool: &SqlitePool, job_id: i64, status: &str) -> sqlx::Result<bool> {
    if !TERMINAL_STATUSES.contains(&status) {
        // Written anyway. A job left live would hold the project's exclusivity slot forever and
        // take the whole project's autonomy down with it, which is worse than a worktree directory
        // the GC declines to collect. The warning is what makes the leak findable at all.
        tracing::warn!(
            job_id,
            status,
            "retiring a job into a status the worktree GC does not collect"
        );
    }
    let mut tx = pool.begin().await?;
    let retired = sqlx::query(concat!(
        "UPDATE jobs SET status = ?, completed_at = ?, wait_reason = NULL, resume_status = NULL
         WHERE id = ? AND status IN ",
        live_statuses_sql!()
    ))
    .bind(status)
    .bind(chrono::Utc::now().to_rfc3339())
    .bind(job_id)
    .execute(&mut *tx)
    .await?;
    // Queued in the retirement's own transaction, but best effort: a queueing failure is logged
    // and never fails or rolls back the retirement.
    if retired.rows_affected() > 0
        && status != "completed"
        && let Err(error) = crate::distill::enqueue_job_ending_in(&mut tx, job_id).await
    {
        tracing::warn!(job_id, %error, "distill: could not queue a job ending");
    }
    tx.commit().await?;
    // Closed and released whichever way the write went. A job that was already over has no live
    // findings and holds no slot, so both are no-ops for it — and a backstop if something left one
    // behind.
    if let Err(error) = crate::knowledge::close_working_for_job(pool, job_id).await {
        // A job left live holds the project's exclusivity slot forever, which is worse than a
        // finding the hourly retention net will close later. Retirement therefore continues.
        tracing::warn!(job_id, %error, "job: failed to close working findings");
    }
    // Handed back whichever way the write went, like the findings above. Best effort: `is_live`
    // already counts a retired job's claim as free, and a row that does not go back to `open` must
    // never stop the retirement (a job left live holds the project's exclusivity slot forever).
    if let Err(error) = crate::task_claims::store::release_for_owner(
        pool,
        crate::task_claims::HolderKind::Job,
        &job_id.to_string(),
        chrono::Utc::now(),
    )
    .await
    {
        tracing::warn!(job_id, %error, "job: failed to hand back the task claims");
    }
    crate::execution::concurrency::release(pool, crate::execution::worktree::Owner::Job(job_id))
        .await?;
    Ok(retired.rows_affected() > 0)
}

/// Records how a job ended.
pub async fn finish(pool: &SqlitePool, job_id: i64, outcome: Outcome) -> sqlx::Result<()> {
    retire(pool, job_id, outcome.as_status()).await.map(drop)
}

/// Whether the job is still live: `running`, `awaiting_approval` or `waiting`. The cancel-race guard:
/// a pass that read a job and then spent minutes in a node or gate asks this before it acts, and
/// `false` means the job ended in between and the caller must stop.
pub async fn job_is_live(ex: impl sqlx::SqliteExecutor<'_>, job_id: i64) -> sqlx::Result<bool> {
    let live: i64 = sqlx::query_scalar(concat!(
        "SELECT COUNT(*) FROM jobs WHERE id = ? AND status IN ",
        live_statuses_sql!()
    ))
    .bind(job_id)
    .fetch_one(ex)
    .await?;
    Ok(live > 0)
}

/// Moves a job to another live status, but only while it is still live.
///
/// `false` means the job ended — cancelled, expired, retired by another path — between the read
/// that led here and this write. The caller must stop. Phase words are gone from `jobs.status`, so
/// callers that only want the liveness check use [`job_is_live`].
#[allow(dead_code)]
pub(super) async fn set_live_status(
    pool: impl sqlx::SqliteExecutor<'_>,
    job_id: i64,
    status: &str,
) -> sqlx::Result<bool> {
    let moved = sqlx::query(concat!(
        "UPDATE jobs SET status = ? WHERE id = ? AND status IN ",
        live_statuses_sql!()
    ))
    .bind(status)
    .bind(job_id)
    .execute(pool)
    .await?;
    Ok(moved.rows_affected() > 0)
}

/// Parks a job that could not start its next node, so it is retried rather than abandoned.
/// `reason` is stored because `waiting` covers a budget window that will reopen and a slot another
/// run holds, which call for opposite responses. The slot belongs to a run, so a job between two
/// nodes can lose it; the job waits (its worktree is untouched) until room frees; capacity waits do not count toward the life ceiling.
pub async fn wait(pool: &SqlitePool, job_id: i64, reason: &str) -> sqlx::Result<()> {
    pause(pool, job_id, "waiting", reason).await
}

/// Puts a pause in front of a job's stage, keeping the stage to come back to. The CASE makes it safe
/// on an already-paused job: every pass re-applies the pause, and without it the second call would
/// record `waiting` as the stage to return to.
pub async fn pause(pool: &SqlitePool, job_id: i64, status: &str, reason: &str) -> sqlx::Result<()> {
    // Live jobs only, for `retire`'s reason: parking a job that was cancelled meanwhile would make
    // it live again, with `cancelled` filed as the stage to return to.
    //
    // A capacity park opens `capacity_wait_since` (kept if already open); any other reason folds an
    // open interval into `waited_secs` first, so only capacity time is ever excluded from the life
    // ceiling. SQLite reads the old column values on the right of every `SET`.
    sqlx::query(concat!(
        "UPDATE jobs
         SET resume_status = CASE WHEN status NOT IN ('waiting','awaiting_approval')
                                  THEN status ELSE resume_status END,
             status = ?1,
             wait_reason = ?2,
             waited_secs = waited_secs + CASE WHEN ?4 = 0 AND capacity_wait_since IS NOT NULL
                 THEN MAX(0, CAST(strftime('%s','now') AS INTEGER)
                             - CAST(strftime('%s', capacity_wait_since) AS INTEGER))
                 ELSE 0 END,
             capacity_wait_since = CASE WHEN ?4 = 1
                 THEN COALESCE(capacity_wait_since, strftime('%Y-%m-%dT%H:%M:%SZ','now'))
                 ELSE NULL END
         WHERE id = ?3 AND status IN ",
        live_statuses_sql!()
    ))
    .bind(status)
    .bind(reason)
    .bind(job_id)
    .bind(is_capacity_wait(reason) as i64)
    .execute(pool)
    .await?;
    Ok(())
}

/// Unparks a job, returning it to the stage it was at (`running` if that was lost).
/// Called before the brakes are re-read, not by whichever brake lifted: a brake still on parks the
/// job again on the same pass, so `wait_reason` is a note for the reader, never a latch. Clears it
/// with the status, or a running job would keep naming a brake that lifted hours ago.
pub async fn resume(pool: &SqlitePool, job_id: i64) -> sqlx::Result<()> {
    sqlx::query(
        "UPDATE jobs
         SET status = COALESCE(resume_status, 'running'), resume_status = NULL,
             wait_reason = NULL,
             waited_secs = waited_secs + CASE WHEN capacity_wait_since IS NOT NULL
                 THEN MAX(0, CAST(strftime('%s','now') AS INTEGER)
                             - CAST(strftime('%s', capacity_wait_since) AS INTEGER))
                 ELSE 0 END,
             capacity_wait_since = NULL
         WHERE id = ? AND status IN ('waiting','awaiting_approval')",
    )
    .bind(job_id)
    .execute(pool)
    .await?;
    Ok(())
}

/// Park reasons that are a pure capacity wait: no free slot, no room on disk, an excluded partner
/// running. Time parked on these does not count toward the life ceiling, since the job did nothing
/// wrong and must wait for room rather than expire.
pub(super) const CAPACITY_WAITS: &[&str] = &["slot", WAIT_DISK, "excluded"];

/// PURE: whether a park reason is one of `CAPACITY_WAITS`.
pub(super) fn is_capacity_wait(reason: &str) -> bool {
    CAPACITY_WAITS.contains(&reason)
}

/// Seconds of capacity wait behind a job: the closed total plus the open park, when its reason is
/// still a capacity one. Unreadable rows answer zero (the ceiling then counts everything, as before).
pub(super) async fn capacity_waited(
    pool: &SqlitePool,
    job_id: i64,
    now: DateTime<Utc>,
) -> chrono::Duration {
    let row: Option<(i64, Option<String>)> =
        sqlx::query_as("SELECT waited_secs, capacity_wait_since FROM jobs WHERE id = ?")
            .bind(job_id)
            .fetch_optional(pool)
            .await
            .ok()
            .flatten();
    let Some((closed, since)) = row else {
        return chrono::Duration::zero();
    };
    let open = since
        .and_then(|s| DateTime::parse_from_rfc3339(&s).ok())
        .map(|s| {
            now.signed_duration_since(s.with_timezone(&Utc))
                .max(chrono::Duration::zero())
        })
        .unwrap_or_else(chrono::Duration::zero);
    chrono::Duration::seconds(closed) + open
}

/// What a caller asks for when it starts a job. The shape (`max_items`, `gate_each`, `review`) is
/// copied onto the row, because `autopilot.yaml` can change mid-flight and a job must not change
/// shape between its own nodes.
pub struct NewJob<'a> {
    pub project_id: &'a str,
    pub project_root: &'a str,
    /// `None` when no rule asked for this job — a person did, through the shell or through the
    /// Telegram assistant. The column has been nullable since migration 0042, so this is the type
    /// catching up with the schema rather than a widening: a sentinel name would invent a rule that
    /// does not exist and that nothing could ever look up.
    pub rule_name: Option<&'a str>,
    pub prompt: &'a str,
    pub max_items: i64,
    pub gate_each: bool,
    pub review: bool,
    /// How many EXTRA implement runs each item may buy with a red gate. Arrives already cut by
    /// `GraphConfig::gate_retries()`; the raw config field must never reach here, or the ceiling is
    /// decorative.
    pub gate_retries: i64,
    /// The repository HEAD the job starts from. `None` when git would not answer, which crash
    /// recovery reads as "cannot prove the tree stayed put" and therefore as not resumable.
    pub head_sha: Option<&'a str>,
    /// How many rounds the caller asked for, uncut — `insert_job` applies `rounds_allowed`. `None`
    /// is one round, which is every job a `graph:` rule starts.
    pub max_rounds: Option<i64>,
    /// What the job may spend on itself. `None` leaves only the house limit.
    pub budget_usd: Option<f64>,
    /// The team directing it, already checked to exist. `None` is the sequential job.
    pub team_id: Option<&'a str>,
    /// The resolved workflow graph the job runs, frozen at start. `None` for a job that predates
    /// the engine or a project with no pinned bundle; the three columns stay NULL.
    pub graph: Option<GraphSnapshot>,
}

/// Starts a job and returns its id. Always `running`: planning is the first node, not a status, and
/// a caller choosing the status could start a job mid-queue with no queue. Refuses nothing; the
/// one-live-job lock is now the `project_slots` INSERT in `start`.
pub async fn insert_job(pool: &SqlitePool, job: &NewJob<'_>) -> sqlx::Result<i64> {
    let result = sqlx::query(
        "INSERT INTO jobs
           (project_id, project_root, rule_name, prompt, status, max_items, gate_each, review,
            gate_retries, head_sha, max_rounds, budget_usd, created_at, team_id,
            graph_snapshot, graph_bundle_ref, graph_bundle_hash)
         VALUES (?, ?, ?, ?, 'running', ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(job.project_id)
    .bind(job.project_root)
    .bind(job.rule_name)
    .bind(job.prompt)
    .bind(job.max_items)
    .bind(i64::from(job.gate_each))
    .bind(i64::from(job.review))
    .bind(job.gate_retries)
    .bind(job.head_sha)
    // Cut HERE, at the write, and not where it is read. A ceiling applied at read time is one a
    // forgetful caller walks past; stored already cut, the row itself is the promise.
    .bind(crate::config::rounds_allowed(job.max_rounds))
    .bind(job.budget_usd)
    .bind(chrono::Utc::now().to_rfc3339())
    // Checked by `start` before this is called, because `foreign_keys` is on and an id that names
    // nothing arrives here as a raw constraint failure.
    .bind(job.team_id)
    // Written here and nowhere else: the snapshot is never refreshed from the bundle.
    .bind(job.graph.as_ref().map(|g| g.graph_json.as_str()))
    .bind(job.graph.as_ref().and_then(|g| g.bundle_ref.as_deref()))
    .bind(job.graph.as_ref().and_then(|g| g.bundle_hash.as_deref()))
    .execute(pool)
    .await?;
    Ok(result.last_insert_rowid())
}

/// The statuses that mean a job is live, and therefore the ones a tick has to drive. A status
/// missing here stops being ticked while still holding a slot; tests here and in `concurrency.rs`
/// pin it against the SQL copies.
pub const LIVE_STATUSES: [&str; 3] = [STATUS_RUNNING, "awaiting_approval", "waiting"];

/// The one active status of a live job. What it is doing is a node, read from `job_nodes` and `runs`
/// (see [`current_node`]), never a status word.
pub const STATUS_RUNNING: &str = "running";

/// The `job_nodes.status` values that mean an item may still run, and therefore that anything it
/// holds — a worktree, a concurrency slot — has to be left alone. The sweep in `concurrency.rs`
/// reads these from a SQL literal (sqlx refuses runtime SQL), so this test-only list checks it.
/// `gate_failed` is listed although it is sometimes over: sparing it only holds a slot until the job
/// ends, while wrongly releasing it deletes a tree under work that would continue.
#[cfg(any(test, feature = "testkit"))]
pub const LIVE_ITEM_STATUSES: [&str; 7] = [
    "pending",
    "running",
    "implemented",
    "merging",
    "conflicted",
    "reverted",
    "gate_failed",
];

/// A job's own row, as the executor needs it.
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct JobRow {
    pub id: i64,
    pub project_id: String,
    pub project_root: String,
    pub prompt: Option<String>,
    pub status: String,
    pub resume_status: Option<String>,
    pub wait_reason: Option<String>,
    pub max_items: i64,
    pub gate_each: i64,
    // `review` is deliberately absent: `load_view` reads it in the same query as the review node's
    // status, because the two are only ever meaningful together.
    pub head_sha: Option<String>,
    /// Which round this job is on. Here as well as in `JobView` because the two answer different
    /// questions: the view's copy drives the pure decision, this one is what a node's prompt and the
    /// feed lines say out loud, and neither should have to load the other.
    pub round: i64,
    /// This job's own allowance. `None` means only the house limit governs, which is what every
    /// `graph:` rule has always meant and keeps meaning.
    pub budget_usd: Option<f64>,
    /// The schedule that started this job, and `None` when a person asked for it directly. Read only
    /// through `commissioned_with_an_allowance`, which owns the rule it feeds.
    pub rule_name: Option<String>,
    pub created_at: String,
}

impl JobRow {
    /// Delegates, so `load_view` and this share one rule rather than two copies.
    pub(super) fn commissioned_with_an_allowance(&self) -> bool {
        commissioned_with_an_allowance(self.rule_name.as_deref(), self.budget_usd)
    }
}

/// The `jobs` row `load_view` reads about rounds and about who asked, in `SELECT` order. Named
/// because it is positional with three `Option<i64>` members: keep it in step with the query.
pub(super) type RoundColumns = (
    i64,
    i64,
    Option<i64>,
    i64,
    Option<i64>,
    Option<String>,
    Option<f64>,
);

/// PURE: whether the owner asked for this job **and** named what it may spend.
/// One predicate for the house budget, the life ceiling and a red gate's retry, so they cannot answer
/// differently. Both halves are required: `rule_name.is_none()` alone would exempt a job a person
/// asked for with no limit, and `budget_usd.is_some()` alone would exempt a scheduled job that merely
/// carries an allowance.
pub fn commissioned_with_an_allowance(rule_name: Option<&str>, budget_usd: Option<f64>) -> bool {
    rule_name.is_none() && budget_usd.is_some()
}

/// Spelled out rather than built from `LIVE_STATUSES`, because sqlx refuses SQL assembled at
/// runtime. A test compares this text against the constant and the migration's index.
pub(super) const LIVE_JOBS_SQL: &str =
    "SELECT id, project_id, project_root, prompt, status, resume_status,
                                    wait_reason, max_items, gate_each, head_sha, round, budget_usd,
                                    rule_name, created_at
                             FROM jobs
                             WHERE status IN ('running','awaiting_approval','waiting')
                             ORDER BY id";

pub(super) const ONE_JOB_SQL: &str =
    "SELECT id, project_id, project_root, prompt, status, resume_status,
                                  wait_reason, max_items, gate_each, head_sha, round, budget_usd,
                                  rule_name, created_at
                           FROM jobs WHERE id = ?";

pub async fn live_jobs(pool: &SqlitePool) -> sqlx::Result<Vec<JobRow>> {
    sqlx::query_as(LIVE_JOBS_SQL).fetch_all(pool).await
}

pub(super) async fn load_job(pool: &SqlitePool, job_id: i64) -> sqlx::Result<JobRow> {
    sqlx::query_as(ONE_JOB_SQL)
        .bind(job_id)
        .fetch_one(pool)
        .await
}

/// What cancelling a job did.
#[derive(Debug, PartialEq, Eq)]
pub enum CancelOutcome {
    Cancelled,
    /// Already over. Reported rather than treated as success, because "I stopped it" and "it had
    /// already finished" are different answers to the question the user just asked.
    NotLive,
    NotFound,
}

/// Ends a node that is parked on an approval, which `finalize_termination` cannot: that needs a live
/// handle and a `running` row, and a parked node has neither. Left alone, the run would hold the
/// project's exclusivity and block later worktree runs.
pub(super) async fn cancel_parked_node(pool: &SqlitePool, run_id: i64) -> sqlx::Result<()> {
    // Expired, not rejected: cancelling the JOB says nothing about the action the node was asking
    // about. Closed FIRST: while the proposal is pending, `/approve` is a working door into a node
    // whose job is over. Best effort, since `release` below also ends the run.
    if let Err(error) = crate::proposals::expire_for_run(
        pool,
        run_id,
        "the job was cancelled before anybody answered",
    )
    .await
    {
        tracing::warn!(
            run_id,
            ?error,
            "could not expire the parked node's proposal"
        );
    }
    crate::execution::worktree::release(pool, run_id).await?;
    Ok(())
}

/// Stops every node of a job still in flight, and the items they held. Every ending that retires a
/// live job calls this BEFORE retiring: a retired job is never driven again, so a node left running
/// would edit a tree nobody drives.
pub(super) async fn stop_nodes_in_flight(state: &AppState, job_id: i64) -> sqlx::Result<()> {
    let pool = &state.pool;
    let in_flight: Vec<(i64, String)> = sqlx::query_as(
        "SELECT id, status FROM runs WHERE job_id = ? AND status IN ('running','awaiting_approval')",
    )
    .bind(job_id)
    .fetch_all(pool)
    .await?;
    for (run_id, status) in in_flight {
        // Branched on the run's own status rather than on what `finalize_termination` returns,
        // because the two ends need different tools and the return value does not tell them apart.
        if status == "awaiting_approval" {
            cancel_parked_node(pool, run_id).await?;
        } else {
            crate::execution::runs::finalize_termination(state, run_id, STATUS_CANCELLED).await;
        }
    }

    // Only the item that was in someone's hands. The ones still `pending` were never started, and
    // marking them cancelled would claim the job got to them and turned back.
    super::recorded::record_on(
        pool,
        super::recorded::Watch::job_nodes(job_id),
        "job_cancelled",
        sqlx::query("UPDATE job_nodes SET status = ? WHERE job_id = ? AND status = 'running'")
            .bind(STATUS_CANCELLED)
            .bind(job_id),
    )
    .await?;
    Ok(())
}

/// Stops a whole job: the node in flight, and the sequence behind it. This is the job-level
/// cancellation, for a job with no node in flight (parked for budget, for a slot, or between nodes).
/// The node is cancelled BEFORE the job is retired, so a daemon dying in between heals: the next
/// pass sees a cancelled node and reaches the same ending.
pub async fn cancel(state: &AppState, job_id: i64) -> sqlx::Result<CancelOutcome> {
    let pool = &state.pool;
    let Some(job): Option<JobSummary> = sqlx::query_as(summary_query("WHERE jobs.id = ?"))
        .bind(job_id)
        .fetch_optional(pool)
        .await?
    else {
        return Ok(CancelOutcome::NotFound);
    };
    if !LIVE_STATUSES.contains(&job.status.as_str()) {
        return Ok(CancelOutcome::NotLive);
    }

    stop_nodes_in_flight(state, job_id).await?;
    if !retire(pool, job_id, STATUS_CANCELLED).await? {
        // Another ending got there first, between the liveness read above and this write. That
        // ending stands, and the caller is told the job was already over rather than cancelled.
        return Ok(CancelOutcome::NotLive);
    }

    let _ = crate::feed::append(
        pool,
        Some(&job.project_id),
        "job_cancelled",
        &format!("job {job_id} was cancelled; what it finished is on its branch"),
        None,
        Some(&crate::feed::Subject::Job(job_id)),
    )
    .await;
    Ok(CancelOutcome::Cancelled)
}

/// Retires jobs a crash left behind, unless the repository is provably where they left it.
/// The discriminator is HEAD, not liveness: `reconcile_orphaned_runs` has already marked every run
/// `interrupted`, so "has no live run" is true of every job. An unreadable or unrecorded HEAD retires
/// the job, since resuming a plan against a tree that moved is the riskiest execution there is; what
/// it finished is on its branch. Runs AFTER the run reconciliations.
pub async fn reconcile_orphaned_jobs(pool: &SqlitePool) -> sqlx::Result<u64> {
    let mut retired = 0;
    for job in live_jobs(pool).await? {
        let head =
            crate::repo_trigger::current_branch_sha(Path::new(&job.project_root), "HEAD", false)
                .await;
        if let (Some(recorded), Some(current)) = (job.head_sha.as_deref(), head.as_deref())
            && recorded == current
        {
            continue;
        }
        retire(pool, job.id, STATUS_INTERRUPTED).await?;
        let _ = crate::feed::append(
            pool,
            Some(&job.project_id),
            "job_interrupted",
            &format!(
                "job {} did not survive a restart, and the repository has moved since it started",
                job.id
            ),
            None,
            Some(&crate::feed::Subject::Job(job.id)),
        )
        .await;
        retired += 1;
    }
    Ok(retired)
}

// ---------------------------------------------------------------------------------------------
// `job_nodes`: the typed API over the one table that says what a job is doing and has done.
// ---------------------------------------------------------------------------------------------

/// One row of `job_nodes`, every column.
#[derive(Debug, Clone, PartialEq, sqlx::FromRow)]
pub struct NodeRow {
    pub id: i64,
    pub job_id: i64,
    pub node_id: String,
    /// `None` for a node outside a fan-out; else the index of the item in that fan.
    pub ordinal: Option<i64>,
    pub round: i64,
    pub description: String,
    pub status: String,
    pub run_id: Option<i64>,
    pub gate_status: Option<String>,
    pub gate_attempts: i64,
    pub gate_output: Option<String>,
    pub checkpoint_sha: Option<String>,
    pub merge_base_sha: Option<String>,
    pub depends_on: Option<String>,
    pub files: Option<String>,
    pub agent_id: Option<String>,
}

/// Every row of the job, in creation order.
pub async fn nodes_of(pool: &SqlitePool, job_id: i64) -> sqlx::Result<Vec<NodeRow>> {
    sqlx::query_as(
        "SELECT id, job_id, node_id, ordinal, round, description, status, run_id, gate_status,
                gate_attempts, gate_output, checkpoint_sha, merge_base_sha, depends_on, files,
                agent_id
         FROM job_nodes WHERE job_id = ? ORDER BY id",
    )
    .bind(job_id)
    .fetch_all(pool)
    .await
}

/// Enters a singleton node (ordinal NULL) for a round. Idempotent on `(job_id, node_id, round)`: a
/// second call returns the existing row's id and leaves its status alone.
pub async fn insert_singleton_node(
    ex: impl sqlx::SqliteExecutor<'_>,
    job_id: i64,
    node_id: &str,
    round: i64,
    status: &str,
) -> sqlx::Result<i64> {
    // `DO UPDATE SET id = id` is a no-op write whose only job is to make `RETURNING` yield the
    // existing row, which `DO NOTHING` would not.
    sqlx::query_scalar(
        "INSERT INTO job_nodes (job_id, node_id, ordinal, description, status, round)
         VALUES (?, ?, NULL, ?, ?, ?)
         ON CONFLICT (job_id, node_id, round) WHERE ordinal IS NULL DO UPDATE SET id = id
         RETURNING id",
    )
    .bind(job_id)
    .bind(node_id)
    .bind(node_id)
    .bind(status)
    .bind(round)
    .fetch_one(ex)
    .await
}

/// Compare-and-set on a singleton row. `true` means it moved. An empty `from` accepts any status.
pub async fn set_singleton_status(
    pool: &SqlitePool,
    job_id: i64,
    node_id: &str,
    round: i64,
    from: &[&str],
    to: &str,
) -> sqlx::Result<bool> {
    let guard = if from.is_empty() {
        String::new()
    } else {
        format!(" AND status IN ({})", vec!["?"; from.len()].join(","))
    };
    // Only `?` placeholders are interpolated; every value is bound.
    let sql = sqlx::AssertSqlSafe(format!(
        "UPDATE job_nodes SET status = ?
         WHERE job_id = ? AND node_id = ? AND round = ? AND ordinal IS NULL{guard}"
    ));
    let mut query = sqlx::query(sql)
        .bind(to)
        .bind(job_id)
        .bind(node_id)
        .bind(round);
    for status in from {
        query = query.bind(*status);
    }
    let watch = super::recorded::Watch::job_nodes(job_id);
    let done = super::recorded::record_on(pool, watch, "singleton", query).await?;
    Ok(done.rows_affected() > 0)
}

/// Status of the singleton instance for `(node, round)`, `None` if it was never entered.
pub async fn singleton_status(
    ex: impl sqlx::SqliteExecutor<'_>,
    job_id: i64,
    node_id: &str,
    round: i64,
) -> sqlx::Result<Option<String>> {
    sqlx::query_scalar(
        "SELECT status FROM job_nodes
         WHERE job_id = ? AND node_id = ? AND round = ? AND ordinal IS NULL",
    )
    .bind(job_id)
    .bind(node_id)
    .bind(round)
    .fetch_optional(ex)
    .await
}

/// A fan item to queue.
pub struct NewFanItem<'a> {
    pub job_id: i64,
    pub node_id: &'a str,
    pub ordinal: i64,
    pub round: i64,
    pub description: &'a str,
    pub files: Option<&'a str>,
    pub depends_on: Option<&'a str>,
    pub agent_id: Option<&'a str>,
}

/// Queues one fan item as `pending` and returns its row id.
pub async fn insert_fan_item(
    ex: impl sqlx::SqliteExecutor<'_>,
    item: &NewFanItem<'_>,
) -> sqlx::Result<i64> {
    sqlx::query_scalar(
        "INSERT INTO job_nodes
           (job_id, node_id, ordinal, round, description, status, files, depends_on, agent_id)
         VALUES (?, ?, ?, ?, ?, 'pending', ?, ?, ?)
         RETURNING id",
    )
    .bind(item.job_id)
    .bind(item.node_id)
    .bind(item.ordinal)
    .bind(item.round)
    .bind(item.description)
    .bind(item.files)
    .bind(item.depends_on)
    .bind(item.agent_id)
    .fetch_one(ex)
    .await
}

/// The next free ordinal of ONE fan: `MAX(ordinal) + 1` over `(job_id, node_id)`, 0 for an empty fan.
pub async fn next_ordinal(
    ex: impl sqlx::SqliteExecutor<'_>,
    job_id: i64,
    node_id: &str,
) -> sqlx::Result<i64> {
    sqlx::query_scalar(
        "SELECT COALESCE(MAX(ordinal) + 1, 0) FROM job_nodes WHERE job_id = ? AND node_id = ?",
    )
    .bind(job_id)
    .bind(node_id)
    .fetch_one(ex)
    .await
}

/// Whether the plan node has finished: a `plan` singleton that passed, or any fan item (a job with a
/// queue has plainly planned). The one definition shared by `load_view` and ingest.
pub async fn plan_is_recorded(
    ex: impl sqlx::SqliteExecutor<'_>,
    job_id: i64,
) -> sqlx::Result<bool> {
    let found: i64 = sqlx::query_scalar(
        "SELECT EXISTS(
             SELECT 1 FROM job_nodes
             WHERE job_id = ?
               AND ((node_id = 'plan' AND ordinal IS NULL AND status = 'passed')
                    OR ordinal IS NOT NULL))",
    )
    .bind(job_id)
    .fetch_one(ex)
    .await?;
    Ok(found != 0)
}

/// What the job is doing right now, for the feed and the shell. Derived on every read, never stored:
/// a column would be a third truth beside `runs` and `job_nodes`.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct CurrentNode {
    pub node_id: String,
    pub ordinal: Option<i64>,
    /// How many items the fan has in the round of `ordinal`.
    pub of: Option<i64>,
}

/// The node a live job is in. First hit wins:
/// 1. a run of the job in flight names its stage (and, for an item's run, its position);
/// 2. an item that is `implemented` or `merging` is in the gate, a subprocess with no run;
/// 3. otherwise `None`, as for a terminal job or one between nodes.
pub async fn current_node(pool: &SqlitePool, job_id: i64) -> sqlx::Result<Option<CurrentNode>> {
    if !job_is_live(pool, job_id).await? {
        return Ok(None);
    }
    let run: Option<(String, Option<i64>)> = sqlx::query_as(
        "SELECT stage, item_id FROM runs
         WHERE job_id = ? AND status IN ('running','awaiting_approval')
         ORDER BY id LIMIT 1",
    )
    .bind(job_id)
    .fetch_optional(pool)
    .await?;
    if let Some((stage, item_id)) = run {
        let position = match item_id {
            Some(item_id) => position_of(pool, item_id).await?,
            None => None,
        };
        return Ok(Some(CurrentNode {
            node_id: stage,
            ordinal: position.map(|(ordinal, _)| ordinal),
            of: position.map(|(_, of)| of),
        }));
    }
    let gated: Option<i64> = sqlx::query_scalar(
        "SELECT id FROM job_nodes
         WHERE job_id = ? AND ordinal IS NOT NULL AND status IN ('implemented','merging')
         ORDER BY ordinal LIMIT 1",
    )
    .bind(job_id)
    .fetch_optional(pool)
    .await?;
    if let Some(item_id) = gated {
        let position = position_of(pool, item_id).await?;
        return Ok(Some(CurrentNode {
            node_id: "gate".to_string(),
            ordinal: position.map(|(ordinal, _)| ordinal),
            of: position.map(|(_, of)| of),
        }));
    }
    Ok(None)
}

/// `(ordinal, items in the same node and round)` of a fan item row, `None` for a singleton or a
/// missing row.
async fn position_of(pool: &SqlitePool, item_id: i64) -> sqlx::Result<Option<(i64, i64)>> {
    sqlx::query_as(
        "SELECT n.ordinal,
                (SELECT COUNT(*) FROM job_nodes o
                  WHERE o.job_id = n.job_id AND o.node_id = n.node_id AND o.round = n.round
                    AND o.ordinal IS NOT NULL)
         FROM job_nodes n WHERE n.id = ? AND n.ordinal IS NOT NULL",
    )
    .bind(item_id)
    .fetch_optional(pool)
    .await
}

/// A job's frozen workflow graph: the resolved `Graph` as JSON, and which bundle it came from.
#[derive(Debug, Clone, PartialEq)]
pub struct GraphSnapshot {
    pub graph_json: String,
    pub bundle_ref: Option<String>,
    pub bundle_hash: Option<String>,
}

/// Freezes a resolved graph for [`NewJob::graph`].
pub fn snapshot_of(
    graph: &crate::workflows::graph::Graph,
    bundle_ref: Option<&str>,
    bundle_hash: Option<&str>,
) -> Result<GraphSnapshot, serde_json::Error> {
    Ok(GraphSnapshot {
        graph_json: serde_json::to_string(graph)?,
        bundle_ref: bundle_ref.map(str::to_string),
        bundle_hash: bundle_hash.map(str::to_string),
    })
}

/// The graph inside a snapshot.
pub fn graph_from_snapshot(
    snapshot: &GraphSnapshot,
) -> Result<crate::workflows::graph::Graph, serde_json::Error> {
    serde_json::from_str(&snapshot.graph_json)
}

/// Freezes an [`EffectiveGraph`] (origin graph + painted overlay + disabled set) for
/// [`NewJob::graph`]. The snapshot a job runs from carries the overlay, so a pins edit
/// mid-job cannot change it.
pub fn snapshot_of_effective(
    effective: &crate::workflows::effective::EffectiveGraph,
    bundle_ref: Option<&str>,
    bundle_hash: Option<&str>,
) -> Result<GraphSnapshot, serde_json::Error> {
    Ok(GraphSnapshot {
        graph_json: serde_json::to_string(effective)?,
        bundle_ref: bundle_ref.map(str::to_string),
        bundle_hash: bundle_hash.map(str::to_string),
    })
}

/// The effective graph inside a snapshot. A snapshot written by [`snapshot_of`] (a bare `Graph`,
/// no overlay) reads as an effective graph with nothing disabled.
pub fn effective_from_snapshot(
    snapshot: &GraphSnapshot,
) -> Result<crate::workflows::effective::EffectiveGraph, serde_json::Error> {
    match serde_json::from_str::<crate::workflows::effective::EffectiveGraph>(&snapshot.graph_json)
    {
        Ok(effective) => Ok(effective),
        Err(first) => {
            match serde_json::from_str::<crate::workflows::graph::Graph>(&snapshot.graph_json) {
                Ok(graph) => Ok(crate::workflows::effective::EffectiveGraph {
                    graph,
                    ..Default::default()
                }),
                Err(_) => Err(first),
            }
        }
    }
}

/// Reads the snapshot columns. `Ok(None)` is a NULL snapshot: a job that predates the engine.
/// There is deliberately no update function; the snapshot is written once, by `insert_job`.
pub async fn load_graph_snapshot(
    pool: &SqlitePool,
    job_id: i64,
) -> sqlx::Result<Option<GraphSnapshot>> {
    let row: Option<(Option<String>, Option<String>, Option<String>)> = sqlx::query_as(
        "SELECT graph_snapshot, graph_bundle_ref, graph_bundle_hash FROM jobs WHERE id = ?",
    )
    .bind(job_id)
    .fetch_optional(pool)
    .await?;
    Ok(row.and_then(|(graph_json, bundle_ref, bundle_hash)| {
        graph_json.map(|graph_json| GraphSnapshot {
            graph_json,
            bundle_ref,
            bundle_hash,
        })
    }))
}

/// Live jobs of a project whose snapshot hash differs from the installed bundle's. Jobs with a NULL
/// hash are not compared.
pub async fn jobs_on_a_different_bundle(
    pool: &SqlitePool,
    project_id: &str,
    installed_hash: &str,
) -> sqlx::Result<Vec<i64>> {
    sqlx::query_scalar(concat!(
        "SELECT id FROM jobs
         WHERE project_id = ? AND graph_bundle_hash IS NOT NULL AND graph_bundle_hash <> ?
           AND status IN ",
        live_statuses_sql!(),
        " ORDER BY id"
    ))
    .bind(project_id)
    .bind(installed_hash)
    .fetch_all(pool)
    .await
}

// Declared here, not in `job.rs`, so the store owns its migration test; `#[path]` is relative to
// this file's directory (`job/`).
#[cfg(test)]
#[path = "tests_store_migration.rs"]
mod tests_store_migration;

#[cfg(test)]
mod tests {
    use super::*;

    async fn pool() -> SqlitePool {
        crate::testdb::fresh_pool().await
    }

    async fn job_with(pool: &SqlitePool, graph: Option<GraphSnapshot>) -> i64 {
        insert_job(
            pool,
            &NewJob {
                project_id: "p",
                project_root: "/project/a",
                rule_name: None,
                prompt: "x",
                max_items: 5,
                gate_each: true,
                review: true,
                gate_retries: 0,
                head_sha: None,
                max_rounds: None,
                budget_usd: None,
                team_id: None,
                graph,
            },
        )
        .await
        .unwrap()
    }

    fn item<'a>(job_id: i64, node_id: &'a str, ordinal: i64, round: i64) -> NewFanItem<'a> {
        NewFanItem {
            job_id,
            node_id,
            ordinal,
            round,
            description: "d",
            files: None,
            depends_on: None,
            agent_id: None,
        }
    }

    async fn run_of(pool: &SqlitePool, job_id: i64, stage: &str, item_id: Option<i64>) {
        sqlx::query(
            "INSERT INTO runs (project_id, prompt, status, mode, created_at, job_id, stage, item_id)
             VALUES ('p', 'x', 'running', 'worktree', '2026-10-21T00:00:00Z', ?, ?, ?)",
        )
        .bind(job_id)
        .bind(stage)
        .bind(item_id)
        .execute(pool)
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn a_new_job_is_running() {
        let pool = pool().await;
        let id = job_with(&pool, None).await;
        let status: String = sqlx::query_scalar("SELECT status FROM jobs WHERE id = ?")
            .bind(id)
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(status, STATUS_RUNNING);
        assert!(job_is_live(&pool, id).await.unwrap());
        assert!(!job_is_live(&pool, id + 99).await.unwrap());
    }

    #[tokio::test]
    async fn insert_singleton_node_is_idempotent_per_round() {
        let pool = pool().await;
        let job = job_with(&pool, None).await;
        let first = insert_singleton_node(&pool, job, "plan", 0, "running")
            .await
            .unwrap();
        let second = insert_singleton_node(&pool, job, "plan", 0, "passed")
            .await
            .unwrap();
        assert_eq!(first, second);
        assert_eq!(
            singleton_status(&pool, job, "plan", 0)
                .await
                .unwrap()
                .as_deref(),
            Some("running"),
            "the second call must not rewrite the status"
        );
    }

    #[tokio::test]
    async fn a_node_revisited_in_a_new_round_gets_a_new_row() {
        let pool = pool().await;
        let job = job_with(&pool, None).await;
        let r0 = insert_singleton_node(&pool, job, "plan", 0, "passed")
            .await
            .unwrap();
        let r1 = insert_singleton_node(&pool, job, "plan", 1, "running")
            .await
            .unwrap();
        assert_ne!(r0, r1);
        assert_eq!(singleton_status(&pool, job, "plan", 2).await.unwrap(), None);
    }

    #[tokio::test]
    async fn set_singleton_status_is_a_compare_and_set() {
        let pool = pool().await;
        let job = job_with(&pool, None).await;
        insert_singleton_node(&pool, job, "review", 0, "running")
            .await
            .unwrap();
        assert!(
            !set_singleton_status(&pool, job, "review", 0, &["pending"], "passed")
                .await
                .unwrap()
        );
        assert!(
            set_singleton_status(&pool, job, "review", 0, &["pending", "running"], "passed")
                .await
                .unwrap()
        );
        assert!(
            !set_singleton_status(&pool, job, "review", 0, &["running"], "failed")
                .await
                .unwrap()
        );
        assert!(
            set_singleton_status(&pool, job, "review", 0, &[], "failed")
                .await
                .unwrap()
        );
        assert!(
            !set_singleton_status(&pool, job, "review", 1, &[], "failed")
                .await
                .unwrap()
        );
        let moves: Vec<_> = crate::transition::list_since(&pool, 0, 10)
            .await
            .unwrap()
            .into_iter()
            .map(|t| (t.entity_kind, t.from_state, t.to_state))
            .collect();
        let moved = |from: &str, to: &str| {
            (
                "job_node".to_string(),
                Some(from.to_string()),
                to.to_string(),
            )
        };
        assert_eq!(
            moves,
            [moved("running", "passed"), moved("passed", "failed")]
        );
    }

    #[tokio::test]
    async fn next_ordinal_counts_one_fan_not_the_job() {
        let pool = pool().await;
        let job = job_with(&pool, None).await;
        assert_eq!(next_ordinal(&pool, job, "implement").await.unwrap(), 0);
        insert_fan_item(&pool, &item(job, "implement", 0, 0))
            .await
            .unwrap();
        insert_fan_item(&pool, &item(job, "implement", 1, 0))
            .await
            .unwrap();
        assert_eq!(next_ordinal(&pool, job, "implement").await.unwrap(), 2);
        assert_eq!(next_ordinal(&pool, job, "other").await.unwrap(), 0);
        insert_fan_item(&pool, &item(job, "other", 0, 0))
            .await
            .unwrap();
        assert_eq!(next_ordinal(&pool, job, "other").await.unwrap(), 1);
        // A singleton row has a NULL ordinal and counts for nothing.
        insert_singleton_node(&pool, job, "plan", 0, "passed")
            .await
            .unwrap();
        assert_eq!(next_ordinal(&pool, job, "plan").await.unwrap(), 0);
    }

    #[tokio::test]
    async fn plan_is_recorded_reads_the_plan_row_or_a_queue() {
        let pool = pool().await;
        let by_row = job_with(&pool, None).await;
        let by_queue = job_with(&pool, None).await;
        assert!(!plan_is_recorded(&pool, by_row).await.unwrap());
        insert_singleton_node(&pool, by_row, "plan", 0, "running")
            .await
            .unwrap();
        assert!(
            !plan_is_recorded(&pool, by_row).await.unwrap(),
            "a running plan is not recorded"
        );
        set_singleton_status(&pool, by_row, "plan", 0, &["running"], "passed")
            .await
            .unwrap();
        assert!(plan_is_recorded(&pool, by_row).await.unwrap());
        insert_fan_item(&pool, &item(by_queue, "implement", 0, 0))
            .await
            .unwrap();
        assert!(plan_is_recorded(&pool, by_queue).await.unwrap());
    }

    #[tokio::test]
    async fn the_queue_view_ignores_singleton_rows() {
        let pool = pool().await;
        let job = job_with(&pool, None).await;
        insert_fan_item(&pool, &item(job, "implement", 0, 0))
            .await
            .unwrap();
        let before = load_view(&pool, job).await.unwrap();
        insert_singleton_node(&pool, job, "plan", 0, "passed")
            .await
            .unwrap();
        insert_singleton_node(&pool, job, "review", 0, "passed")
            .await
            .unwrap();
        let after = load_view(&pool, job).await.unwrap();
        assert_eq!(after.items.len(), 1);
        assert_eq!(after.items.len(), before.items.len());
        assert_eq!(
            after.rounds.round_added_nothing,
            before.rounds.round_added_nothing
        );
        assert!(!after.rounds.round_added_nothing);
    }

    #[tokio::test]
    async fn a_job_parked_while_planning_does_not_come_back_planned() {
        let pool = pool().await;
        let job = job_with(&pool, None).await;
        pause(&pool, job, "waiting", "budget").await.unwrap();
        resume(&pool, job).await.unwrap();
        let status: String = sqlx::query_scalar("SELECT status FROM jobs WHERE id = ?")
            .bind(job)
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(status, STATUS_RUNNING);
        assert!(!load_view(&pool, job).await.unwrap().planned);
        insert_singleton_node(&pool, job, "plan", 0, "passed")
            .await
            .unwrap();
        assert!(
            load_view(&pool, job).await.unwrap().planned,
            "a passed plan row with no items"
        );
    }

    #[tokio::test]
    async fn current_node_names_the_running_stage_and_item() {
        let pool = pool().await;
        let job = job_with(&pool, None).await;
        assert_eq!(current_node(&pool, job).await.unwrap(), None);
        run_of(&pool, job, "plan", None).await;
        assert_eq!(
            current_node(&pool, job).await.unwrap(),
            Some(CurrentNode {
                node_id: "plan".into(),
                ordinal: None,
                of: None
            })
        );
        sqlx::query("DELETE FROM runs WHERE job_id = ?")
            .bind(job)
            .execute(&pool)
            .await
            .unwrap();
        insert_fan_item(&pool, &item(job, "implement", 0, 0))
            .await
            .unwrap();
        let second = insert_fan_item(&pool, &item(job, "implement", 1, 0))
            .await
            .unwrap();
        insert_fan_item(&pool, &item(job, "implement", 2, 0))
            .await
            .unwrap();
        run_of(&pool, job, "implement", Some(second)).await;
        assert_eq!(
            current_node(&pool, job).await.unwrap(),
            Some(CurrentNode {
                node_id: "implement".into(),
                ordinal: Some(1),
                of: Some(3)
            })
        );
    }

    #[tokio::test]
    async fn current_node_says_gate_for_an_implemented_item() {
        let pool = pool().await;
        let job = job_with(&pool, None).await;
        let id = insert_fan_item(&pool, &item(job, "implement", 0, 0))
            .await
            .unwrap();
        insert_fan_item(&pool, &item(job, "implement", 1, 0))
            .await
            .unwrap();
        sqlx::query("UPDATE job_nodes SET status = 'implemented' WHERE id = ?")
            .bind(id)
            .execute(&pool)
            .await
            .unwrap();
        assert_eq!(
            current_node(&pool, job).await.unwrap(),
            Some(CurrentNode {
                node_id: "gate".into(),
                ordinal: Some(0),
                of: Some(2)
            })
        );
    }

    #[tokio::test]
    async fn retiring_a_job_hands_its_claims_back() {
        let pool = pool().await;
        let job = job_with(&pool, None).await;
        let holder = crate::task_claims::Holder {
            kind: crate::task_claims::HolderKind::Job,
            id: job.to_string(),
            worktree: "/w".into(),
        };
        let task = crate::task_claims::testing::claimed_by(&pool, &holder, "file:core/a.rs").await;

        retire(&pool, job, STATUS_CANCELLED).await.unwrap();

        assert_eq!(
            crate::task_claims::testing::state_of(&pool, task).await,
            ("open".to_owned(), None)
        );
    }

    #[tokio::test]
    async fn current_node_is_none_for_a_terminal_job() {
        let pool = pool().await;
        let job = job_with(&pool, None).await;
        run_of(&pool, job, "plan", None).await;
        retire(&pool, job, STATUS_CANCELLED).await.unwrap();
        assert_eq!(current_node(&pool, job).await.unwrap(), None);
    }

    #[tokio::test]
    async fn nodes_of_returns_every_row_in_creation_order() {
        let pool = pool().await;
        let job = job_with(&pool, None).await;
        insert_singleton_node(&pool, job, "plan", 0, "passed")
            .await
            .unwrap();
        insert_fan_item(&pool, &item(job, "implement", 0, 0))
            .await
            .unwrap();
        let rows = nodes_of(&pool, job).await.unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!((rows[0].node_id.as_str(), rows[0].ordinal), ("plan", None));
        assert_eq!(
            (rows[1].node_id.as_str(), rows[1].ordinal),
            ("implement", Some(0))
        );
        assert_eq!(rows[1].status, "pending");
    }

    #[tokio::test]
    async fn a_graph_snapshot_round_trips_and_is_written_once() {
        let pool = pool().await;
        let graph = crate::workflows::graph::Graph::default();
        let snapshot = snapshot_of(&graph, Some("autopilot/1.0.0"), Some("sha256:aa")).unwrap();
        let job = job_with(&pool, Some(snapshot.clone())).await;
        let loaded = load_graph_snapshot(&pool, job).await.unwrap().unwrap();
        assert_eq!(loaded, snapshot);
        assert_eq!(graph_from_snapshot(&loaded).unwrap(), graph);
        let summary = list(&pool, Some("p"), 10).await.unwrap();
        assert_eq!(summary[0].bundle.as_deref(), Some("autopilot/1.0.0"));
    }

    #[tokio::test]
    async fn an_effective_graph_snapshot_round_trips_and_a_bare_graph_still_reads() {
        let pool = pool().await;
        let mut effective = crate::workflows::effective::EffectiveGraph::default();
        effective.disabled.insert("review".to_string());
        effective.orphaned_overlay.push("ghost".to_string());
        let snapshot = snapshot_of_effective(&effective, Some("a/1"), Some("sha256:aa")).unwrap();
        let job = job_with(&pool, Some(snapshot)).await;
        let loaded = load_graph_snapshot(&pool, job).await.unwrap().unwrap();
        assert_eq!(effective_from_snapshot(&loaded).unwrap(), effective);

        let bare = snapshot_of(&crate::workflows::graph::Graph::default(), None, None).unwrap();
        assert_eq!(
            effective_from_snapshot(&bare).unwrap(),
            crate::workflows::effective::EffectiveGraph::default()
        );
    }

    #[tokio::test]
    async fn a_job_with_a_null_snapshot_still_loads() {
        let pool = pool().await;
        let job = job_with(&pool, None).await;
        assert_eq!(load_graph_snapshot(&pool, job).await.unwrap(), None);
        load_view(&pool, job).await.unwrap();
    }

    #[tokio::test]
    async fn jobs_on_a_different_bundle_compares_only_live_hashed_jobs() {
        let pool = pool().await;
        let graph = crate::workflows::graph::Graph::default();
        let old = job_with(
            &pool,
            Some(snapshot_of(&graph, Some("a/1"), Some("sha256:old")).unwrap()),
        )
        .await;
        let same = job_with(
            &pool,
            Some(snapshot_of(&graph, Some("a/1"), Some("sha256:new")).unwrap()),
        )
        .await;
        let _null = job_with(&pool, None).await;
        assert_eq!(
            jobs_on_a_different_bundle(&pool, "p", "sha256:new")
                .await
                .unwrap(),
            vec![old]
        );
        assert_eq!(
            jobs_on_a_different_bundle(&pool, "other", "sha256:new")
                .await
                .unwrap(),
            Vec::<i64>::new()
        );
        retire(&pool, old, STATUS_CANCELLED).await.unwrap();
        assert!(
            jobs_on_a_different_bundle(&pool, "p", "sha256:new")
                .await
                .unwrap()
                .is_empty()
        );
        let _ = same;
    }

    /// Tripwire against a future "refresh" of the snapshot: no `UPDATE jobs` statement in this file
    /// may touch a graph column.
    #[test]
    fn no_store_fn_updates_the_snapshot() {
        let source = include_str!("store.rs");
        let needle = concat!("\"UPDATE", " jobs");
        for statement in source.split(needle).skip(1) {
            let literal = statement.split('"').next().unwrap_or("");
            assert!(
                !literal.contains("graph_"),
                "an UPDATE touches the snapshot: {literal}"
            );
        }
    }

    #[tokio::test]
    async fn detail_lists_only_fan_items_and_current_node() {
        let pool = pool().await;
        let job = job_with(&pool, None).await;
        insert_singleton_node(&pool, job, "plan", 0, "passed")
            .await
            .unwrap();
        let first = insert_fan_item(&pool, &item(job, "implement", 0, 0))
            .await
            .unwrap();
        insert_fan_item(&pool, &item(job, "implement", 1, 0))
            .await
            .unwrap();
        run_of(&pool, job, "implement", Some(first)).await;
        let detail = detail(&pool, job).await.unwrap().unwrap();
        assert_eq!(detail.items.len(), 2);
        assert_eq!(
            detail.job.node,
            Some(CurrentNode {
                node_id: "implement".into(),
                ordinal: Some(0),
                of: Some(2)
            })
        );
        let live = list_live(&pool, Some("p"), 10).await.unwrap();
        assert_eq!(live[0].node, detail.job.node);
    }
}

/// The scope ticket a job's item gate is waiting on, with the item it belongs to.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(super) struct StoredScope {
    pub ordinal: usize,
    pub pending: crate::verify::PendingScope,
    /// The ticket was submitted with the groups' `filters` applied, so it cannot answer for a
    /// last item.
    #[serde(default)]
    pub narrowed: bool,
}

/// The stored scope ticket of `job_id`, `None` when there is none or it cannot be read.
pub(super) async fn load_scope_gate(pool: &SqlitePool, job_id: i64) -> Option<StoredScope> {
    let text: Option<String> = sqlx::query_scalar("SELECT scope_gate FROM jobs WHERE id = ?")
        .bind(job_id)
        .fetch_one(pool)
        .await
        .ok()
        .flatten();
    serde_json::from_str(&text?).ok()
}

/// Stores (`Some`) or clears (`None`) the scope ticket of `job_id`.
///
/// A ticket with no unit started yet is a capacity wait, so it opens `capacity_wait_since` (kept if
/// already open) and the life ceiling does not count that time. Once a unit starts, or the ticket
/// is cleared, the open window folds into `waited_secs`, exactly as `resume` does.
pub(super) async fn save_scope_gate(
    pool: &SqlitePool,
    job_id: i64,
    stored: Option<&StoredScope>,
) -> sqlx::Result<()> {
    let text = stored.and_then(|stored| serde_json::to_string(stored).ok());
    let queued = stored.is_some_and(|stored| stored.pending.started_ms.is_none());
    sqlx::query(
        "UPDATE jobs
         SET scope_gate = ?1,
             waited_secs = waited_secs + CASE WHEN ?3 = 0 AND capacity_wait_since IS NOT NULL
                 THEN MAX(0, CAST(strftime('%s','now') AS INTEGER)
                             - CAST(strftime('%s', capacity_wait_since) AS INTEGER))
                 ELSE 0 END,
             capacity_wait_since = CASE WHEN ?3 = 1
                 THEN COALESCE(capacity_wait_since, strftime('%Y-%m-%dT%H:%M:%SZ','now'))
                 ELSE NULL END
         WHERE id = ?2",
    )
    .bind(text)
    .bind(job_id)
    .bind(queued as i64)
    .execute(pool)
    .await?;
    Ok(())
}

#[cfg(test)]
mod scope_wait_tests {
    use super::*;

    fn ticket(started_ms: Option<i64>) -> StoredScope {
        StoredScope {
            ordinal: 0,
            pending: crate::verify::PendingScope {
                ticket: 1,
                tree: None,
                trusted: true,
                started_ms,
            },
            narrowed: false,
        }
    }

    async fn since_and_waited(pool: &SqlitePool, id: i64) -> (Option<String>, i64) {
        sqlx::query_as("SELECT capacity_wait_since, waited_secs FROM jobs WHERE id = ?")
            .bind(id)
            .fetch_one(pool)
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn a_fully_queued_scope_ticket_is_a_capacity_wait_that_folds_on_start() {
        let pool = crate::testdb::fresh_pool().await;
        let id = insert_job(
            &pool,
            &NewJob {
                project_id: "p",
                project_root: "/project/a",
                rule_name: None,
                prompt: "x",
                max_items: 5,
                gate_each: true,
                review: true,
                gate_retries: 0,
                head_sha: None,
                max_rounds: None,
                budget_usd: None,
                team_id: None,
                graph: None,
            },
        )
        .await
        .unwrap();

        save_scope_gate(&pool, id, Some(&ticket(None)))
            .await
            .unwrap();
        let (since, _) = since_and_waited(&pool, id).await;
        assert!(since.is_some(), "a queued ticket opens the window");

        // Age the window by ten hours: a second queued save keeps it, and the ceiling check
        // (`age - capacity_waited`) sees the wait as excluded.
        sqlx::query(
            "UPDATE jobs SET capacity_wait_since = strftime('%Y-%m-%dT%H:%M:%SZ','now','-10 hours')
             WHERE id = ?",
        )
        .bind(id)
        .execute(&pool)
        .await
        .unwrap();
        save_scope_gate(&pool, id, Some(&ticket(None)))
            .await
            .unwrap();
        let waited = capacity_waited(&pool, id, Utc::now()).await;
        assert!(
            waited >= chrono::Duration::hours(10),
            "queued time is excluded: {waited}"
        );

        save_scope_gate(&pool, id, Some(&ticket(Some(1))))
            .await
            .unwrap();
        let (since, folded) = since_and_waited(&pool, id).await;
        assert!(since.is_none(), "a started unit closes the window");
        assert!(
            folded >= 10 * 3600,
            "the window folds into waited_secs: {folded}"
        );
        assert!(capacity_waited(&pool, id, Utc::now()).await >= chrono::Duration::hours(10));

        // Clearing with no window open leaves the total alone.
        save_scope_gate(&pool, id, None).await.unwrap();
        assert_eq!(since_and_waited(&pool, id).await.1, folded);
    }
}
