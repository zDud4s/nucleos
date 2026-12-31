//! One row per verification unit the daemon ran or skipped.
//!
//! Records the three gates the daemon already runs (a job item, a run, a gated merge) as a
//! baseline to measure against. Recording is best effort: a row that cannot be written is a
//! warning, never a different verdict.

use std::path::Path;
use std::time::{Duration, Instant};

use sqlx::SqlitePool;

use crate::execution::job::recorded::{Watch, record_on, record_unfinished};
use crate::gate::GateOutcome;

pub const ORIGIN_JOB_ITEM: &str = "job_item";
/// A command node of a workflow graph that is not a fan item's gate; `origin_id` is the job id.
pub const ORIGIN_JOB_NODE: &str = "job_node";
pub const ORIGIN_RUN: &str = "run";
pub const ORIGIN_MERGE: &str = "merge";
/// A unit asked for through `verify`; `origin_id` is the `verify_requests` id.
pub const ORIGIN_VERIFY: &str = "verify";

pub const SCOPE_FULL: &str = "full";
pub const REQUESTED_BY_GATE: &str = "gate";
/// The post-merge gate's units (`verify::Caller::Postgate`).
pub const REQUESTED_BY_POSTGATE: &str = "postgate";
/// The post-merge gate's recheck on the red sha (`verify::Caller::FlakeCheck`).
pub const REQUESTED_BY_FLAKE_CHECK: &str = "flake-check";
/// One probe of the post-merge gate's bisection (`verify::Caller::Bisect`).
pub const REQUESTED_BY_BISECT: &str = "bisect";
/// One unit of a master proof (`verify::Caller::Probe`).
pub const REQUESTED_BY_PROBE: &str = "probe";

/// Whether a unit's `requested_by` names the post-merge gate family (`Caller::is_postgate_family`).
pub fn is_postgate_family(requested_by: &str) -> bool {
    matches!(
        requested_by,
        REQUESTED_BY_POSTGATE | REQUESTED_BY_FLAKE_CHECK | REQUESTED_BY_BISECT
    )
}

pub const STATUS_PASSED: &str = "passed";
pub const STATUS_FAILED: &str = "failed";
pub const STATUS_ERRORED: &str = "errored";
/// A unit the heavy broker never measured (exit 75 queue timeout or 76 stall, once the requeues ran
/// out): the machine failed, not the code. Terminal, never `failed`, never reused by the replay
/// cache (`store::prior_run`), so the next gate runs the unit again. The ticket reads `errored`.
pub const STATUS_INFRA: &str = "infra";
/// The words an infra unit's tail and the gate's reason start with; `tree_job::retry::is_load_reason`
/// reads them as load, so the driver waits and re-submits instead of spending a fix.
pub const INFRA_MARKER: &str = "infrastructure failure";
/// A unit that did not run because a green with the same fingerprint is still fresh.
pub const STATUS_SKIPPED_CACHED: &str = "skipped_cached";
/// A queued unit that never ran because the same caller asked for the same group at a newer HEAD
/// (`verify::supersede`). Terminal and not a failure: the ticket reads `superseded`, which is
/// neither a pass nor a red.
pub const STATUS_SUPERSEDED: &str = "superseded";
pub const STATUS_QUEUED: &str = "queued";
pub const STATUS_RUNNING: &str = "running";

/// Lower is served first (`verify_sched::pick`). The order: a person
/// at the keyboard, then the re-gate of a fix (the branch is already late and a person's clock is
/// running on it), then the gate of a new branch, then the daemon's own background measurements.
pub const PRIORITY_INTERACTIVE: i64 = 0;
pub const PRIORITY_FIX_REGATE: i64 = 1;
pub const PRIORITY_AUTONOMOUS: i64 = 2;
pub const PRIORITY_POSTGATE: i64 = 3;

/// A row interrupted by this many daemon restarts is given up on, so a request that brings the
/// daemon down does not loop forever.
pub const MAX_INTERRUPTIONS: i64 = 3;

/// How many times a unit that ended on an infrastructure failure (unit timeout, process-creation
/// or DLL-init exit codes) goes back to the queue before it surfaces as an infra error. Counted on
/// `interruptions`, so it stays below `MAX_INTERRUPTIONS`.
pub const MAX_INFRA_RETRIES: i64 = 2;

/// The gate's output is already capped at 1 MiB (`gate::GATE_OUTPUT_CAP`); a row keeps only what a
/// person reads to see why it went red.
const OUTPUT_TAIL_CHARS: usize = 4000;

/// How long reading the worktree's HEAD may take before the row goes without it.
const SHA_TIMEOUT: Duration = Duration::from_secs(10);

/// Who asked for a gate, as the row records it.
pub struct GateContext<'a> {
    pub project_id: Option<&'a str>,
    pub origin: &'static str,
    /// The job, run or vcs request id.
    pub origin_id: Option<i64>,
    /// The item's position, for a job item gate.
    pub ordinal: Option<i64>,
}

pub struct Row<'a> {
    pub project_id: Option<&'a str>,
    pub worktree: &'a str,
    pub sha: Option<&'a str>,
    pub scope: &'a str,
    pub origin: &'a str,
    pub origin_id: Option<i64>,
    pub ordinal: Option<i64>,
    pub requested_by: &'a str,
    pub group_name: Option<&'a str>,
    pub kind: Option<&'a str>,
    pub argv: &'a str,
    pub fingerprint: Option<&'a str>,
    pub status: &'a str,
    pub exit_code: Option<i64>,
    pub duration_ms: i64,
    pub started_at: &'a str,
    pub finished_at: &'a str,
    pub output_tail: Option<&'a str>,
}

/// A `failed` row gets the unnamed marker in `failed_tests`: no red row leaves the column empty.
pub async fn record(pool: &SqlitePool, row: &Row<'_>) -> Result<i64, sqlx::Error> {
    let unnamed = (row.status == STATUS_FAILED)
        .then(|| crate::verify::failures::unnamed_json(row.group_name.unwrap_or(row.argv)));
    let id = sqlx::query(
        "INSERT INTO verify_runs (project_id, worktree, sha, scope, origin, origin_id, ordinal, \
         requested_by, group_name, kind, argv, fingerprint, status, exit_code, duration_ms, \
         started_at, finished_at, output_tail, failed_tests) \
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(row.project_id)
    .bind(row.worktree)
    .bind(row.sha)
    .bind(row.scope)
    .bind(row.origin)
    .bind(row.origin_id)
    .bind(row.ordinal)
    .bind(row.requested_by)
    .bind(row.group_name)
    .bind(row.kind)
    .bind(row.argv)
    .bind(row.fingerprint)
    .bind(row.status)
    .bind(row.exit_code)
    .bind(row.duration_ms)
    .bind(row.started_at)
    .bind(row.finished_at)
    .bind(row.output_tail)
    .bind(unnamed)
    .execute(pool)
    .await?
    .last_insert_rowid();
    Ok(id)
}

/// `gate::run_gate`, timed and recorded. The verdict returned is exactly the one `run_gate` gave.
///
/// `pool` is optional for the queue's sake: a `GitExecutor` built by a test has none, and must
/// measure merges exactly as before.
pub async fn timed_gate(
    pool: Option<&SqlitePool>,
    ctx: GateContext<'_>,
    worktree: &Path,
    project_root: &Path,
    command: &str,
    timeout: Duration,
) -> GateOutcome {
    // Read before the gate runs: it is the tree being measured, whatever the gate leaves behind.
    let sha = match pool {
        Some(_) => head_sha(worktree).await,
        None => None,
    };
    let started_at = chrono::Utc::now().to_rfc3339();
    let clock = Instant::now();
    let outcome = crate::sandbox::gate::run_gate(
        crate::sandbox::RunMode::QueueGate,
        worktree,
        project_root,
        command,
        timeout,
    )
    .await;
    let Some(pool) = pool else {
        return outcome;
    };
    let duration_ms = i64::try_from(clock.elapsed().as_millis()).unwrap_or(i64::MAX);
    let finished_at = chrono::Utc::now().to_rfc3339();
    let (status, exit_code, output_tail) = match &outcome {
        GateOutcome::Passed => (STATUS_PASSED, Some(0), None),
        GateOutcome::Failed { exit_code, output } => (
            STATUS_FAILED,
            Some(i64::from(*exit_code)),
            Some(tail(output)),
        ),
        GateOutcome::Errored { reason } => (STATUS_ERRORED, None, Some(tail(reason))),
    };
    let worktree_text = worktree.to_string_lossy();
    let row = Row {
        project_id: ctx.project_id,
        worktree: &worktree_text,
        sha: sha.as_deref(),
        scope: SCOPE_FULL,
        origin: ctx.origin,
        origin_id: ctx.origin_id,
        ordinal: ctx.ordinal,
        requested_by: REQUESTED_BY_GATE,
        group_name: None,
        kind: None,
        argv: command,
        fingerprint: None,
        status,
        exit_code,
        duration_ms,
        started_at: &started_at,
        finished_at: &finished_at,
        output_tail: output_tail.as_deref(),
    };
    match record(pool, &row).await {
        Ok(id) => {
            // `tail` above keeps only the end; the names are read from the whole output, replacing
            // the unnamed marker `record` stored for a red row.
            if let GateOutcome::Failed { output, .. } = &outcome
                && let Some(failures) = crate::verify::failures::extract(output)
                && let Err(error) = set_failed_tests(pool, id, &failures).await
            {
                tracing::warn!(%error, id, "could not record the gate's failed test ids");
            }
        }
        Err(error) => tracing::warn!(origin = ctx.origin, origin_id = ?ctx.origin_id, %error,
            "could not record the gate in verify_runs; the verdict stands"),
    }
    outcome
}

/// The worktree's HEAD, or `None` when it is not a repository or git did not answer in time.
async fn head_sha(worktree: &Path) -> Option<String> {
    rev_parse(worktree, "HEAD").await
}

/// The git tree id of the worktree's HEAD commit: equal for two checkouts holding equal content,
/// whatever their commit ids. `None` when it is not a repository, git did not answer in time, or
/// the checkout has uncommitted changes (the tree id would not describe what a unit measures).
async fn clean_tree_id(worktree: &Path) -> Option<String> {
    let mut status = crate::execution::worktree::git();
    status
        .arg("-C")
        .arg(worktree)
        .args(["status", "--porcelain"])
        .stdin(std::process::Stdio::null())
        .kill_on_drop(true);
    for var in [
        "GIT_DIR",
        "GIT_WORK_TREE",
        "GIT_INDEX_FILE",
        "GIT_COMMON_DIR",
    ] {
        status.env_remove(var);
    }
    let output = tokio::time::timeout(SHA_TIMEOUT, status.output())
        .await
        .ok()?
        .ok()?;
    if !output.status.success() || !output.stdout.is_empty() {
        return None;
    }
    rev_parse(worktree, "HEAD^{tree}").await
}

/// `git rev-parse <rev>` in `worktree`, or `None` on any failure.
async fn rev_parse(worktree: &Path, rev: &str) -> Option<String> {
    let mut command = crate::execution::worktree::git();
    command
        .arg("-C")
        .arg(worktree)
        .args(["rev-parse", rev])
        .stdin(std::process::Stdio::null())
        .kill_on_drop(true);
    // The unit measures the checkout at `worktree`: a GIT_DIR inherited from the environment the
    // daemon (or a gate) runs in must not point rev-parse at some other repository.
    for var in [
        "GIT_DIR",
        "GIT_WORK_TREE",
        "GIT_INDEX_FILE",
        "GIT_COMMON_DIR",
    ] {
        command.env_remove(var);
    }
    let output = tokio::time::timeout(SHA_TIMEOUT, command.output())
        .await
        .ok()?
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    let sha = stdout.trim();
    (!sha.is_empty()).then(|| sha.to_owned())
}

/// The last `OUTPUT_TAIL_CHARS` characters — never a cut through a UTF-8 sequence.
fn tail(text: &str) -> String {
    let count = text.chars().count();
    text.chars()
        .skip(count.saturating_sub(OUTPUT_TAIL_CHARS))
        .collect()
}

/// A unit of verification a caller asks the executor to run.
pub struct Request {
    pub project_id: Option<String>,
    pub worktree: String,
    pub scope: String,
    pub origin: String,
    pub origin_id: Option<i64>,
    pub requested_by: String,
    pub group_name: Option<String>,
    pub kind: Option<String>,
    pub argv: Vec<String>,
    pub fingerprint: Option<String>,
    pub priority: i64,
    pub weight: i64,
    pub timeout_ms: i64,
}

/// What `enqueue` answers: the row's id, and whether it joined one already in flight.
pub struct Submitted {
    pub id: i64,
    pub joined: bool,
}

/// A queued row as the scheduler needs it.
pub struct Queued {
    pub id: i64,
    pub project_id: Option<String>,
    pub priority: i64,
    pub weight: i64,
    pub enqueued_ms: i64,
    /// Read so the executor can tell, before it picks, whether the unit runs behind a broker.
    pub worktree: String,
    pub argv: Vec<String>,
}

/// A row the executor claimed and must now run.
pub struct Claimed {
    pub id: i64,
    pub project_id: Option<String>,
    pub worktree: String,
    pub requested_by: String,
    pub argv: Vec<String>,
    pub weight: i64,
    pub timeout_ms: i64,
}

/// What a reader sees of one row.
pub struct State {
    // Read by `verify`.
    pub id: i64,
    pub status: String,
    pub exit_code: Option<i64>,
    pub duration_ms: Option<i64>,
    pub output_tail: Option<String>,
    pub interruptions: i64,
    /// The test ids the runner printed for a failed unit (`verify::failures::extract`), if any.
    pub failed_tests: Option<crate::verify::failures::Failures>,
}

/// Queues a request, or joins an equal one that is still queued or running.
///
/// Joining needs a `fingerprint`: without one two requests are never known to be the same. A join
/// creates no row and raises the queued row's priority if the new request is more urgent. The
/// origin of the joined request is not recorded (v1 limitation).
pub async fn enqueue(pool: &SqlitePool, request: &Request, now_ms: i64) -> sqlx::Result<Submitted> {
    let argv = serde_json::to_string(&request.argv).unwrap_or_else(|_| "[]".to_owned());
    // IMMEDIATE takes the write lock up front: in a deferred transaction two equal submits could
    // both run the join SELECT, both miss, and both insert (or the second would get SQLITE_BUSY).
    // A post-gate request or a rerun never joins a unit of another worktree.
    let cross_worktree = request.requested_by != REQUESTED_BY_POSTGATE
        && !matches!(
            request.requested_by.as_str(),
            REQUESTED_BY_FLAKE_CHECK | REQUESTED_BY_BISECT | REQUESTED_BY_PROBE
        );
    // Read before the write lock is taken: git must not run inside the transaction for our own tree.
    let own_tree = match &request.fingerprint {
        Some(_) if cross_worktree => clean_tree_id(Path::new(&request.worktree)).await,
        _ => None,
    };
    // Cross-worktree join candidates are resolved here, before the write lock: `clean_tree_id`
    // shells out to git, and nothing inside the transaction may spawn a process.
    let mut verified_ids: Vec<i64> = Vec::new();
    if let (Some(own_tree), Some(fingerprint)) = (own_tree.as_deref(), request.fingerprint.as_ref())
    {
        let candidates: Vec<(i64, String)> = sqlx::query_as(
            "SELECT id, worktree FROM verify_runs WHERE status = 'running' \
             AND project_id IS ? AND worktree <> ? AND group_name IS ? AND kind IS ? \
             AND argv = ? AND fingerprint = ? ORDER BY id",
        )
        .bind(&request.project_id)
        .bind(&request.worktree)
        .bind(&request.group_name)
        .bind(&request.kind)
        .bind(&argv)
        .bind(fingerprint)
        .fetch_all(pool)
        .await?;
        // Sequential: `futures` is not a dependency of this crate, and candidates are few.
        for (id, worktree) in candidates {
            if clean_tree_id(Path::new(&worktree)).await.as_deref() == Some(own_tree) {
                verified_ids.push(id);
            }
        }
    }
    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
    // A recheck (`flake-check`) or a bisection probe exists to run again: it never joins a unit
    // that is already in flight, whatever the fingerprint says.
    let rerun = matches!(
        request.requested_by.as_str(),
        REQUESTED_BY_FLAKE_CHECK | REQUESTED_BY_BISECT | REQUESTED_BY_PROBE
    );
    if let Some(fingerprint) = request.fingerprint.as_ref().filter(|_| !rerun) {
        let existing: Option<i64> = sqlx::query_scalar(
            "SELECT id FROM verify_runs WHERE status IN ('queued', 'running') \
             AND project_id IS ? AND worktree = ? AND group_name IS ? AND kind IS ? \
             AND argv = ? AND fingerprint = ? ORDER BY id LIMIT 1",
        )
        .bind(&request.project_id)
        .bind(&request.worktree)
        .bind(&request.group_name)
        .bind(&request.kind)
        .bind(&argv)
        .bind(fingerprint)
        .fetch_optional(&mut *tx)
        .await?;
        if let Some(id) = existing {
            sqlx::query(
                "UPDATE verify_runs SET priority = MIN(priority, ?) \
                 WHERE id = ? AND status = 'queued'",
            )
            .bind(request.priority)
            .bind(id)
            .execute(&mut *tx)
            .await?;
            tx.commit().await?;
            return Ok(Submitted { id, joined: true });
        }
        // An equal unit already running in another worktree holding the same git tree measures
        // the same content: join it. Only a running unit, never a queued one. The candidates'
        // trees were verified above, outside the transaction; here is one cheap re-check that a
        // verified row is still running with the same identity.
        for id in &verified_ids {
            let still: Option<i64> = sqlx::query_scalar(
                "SELECT id FROM verify_runs WHERE id = ? AND status = 'running' \
                 AND project_id IS ? AND worktree <> ? AND group_name IS ? AND kind IS ? \
                 AND argv = ? AND fingerprint = ?",
            )
            .bind(id)
            .bind(&request.project_id)
            .bind(&request.worktree)
            .bind(&request.group_name)
            .bind(&request.kind)
            .bind(&argv)
            .bind(fingerprint)
            .fetch_optional(&mut *tx)
            .await?;
            if let Some(id) = still {
                tx.commit().await?;
                return Ok(Submitted { id, joined: true });
            }
        }
    }
    let id = sqlx::query(
        "INSERT INTO verify_runs (project_id, worktree, scope, origin, origin_id, requested_by, \
         group_name, kind, argv, fingerprint, status, priority, weight, timeout_ms, enqueued_ms) \
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, 'queued', ?, ?, ?, ?)",
    )
    .bind(&request.project_id)
    .bind(&request.worktree)
    .bind(&request.scope)
    .bind(&request.origin)
    .bind(request.origin_id)
    .bind(&request.requested_by)
    .bind(&request.group_name)
    .bind(&request.kind)
    .bind(&argv)
    .bind(&request.fingerprint)
    .bind(request.priority)
    .bind(request.weight)
    .bind(request.timeout_ms)
    .bind(now_ms)
    .execute(&mut *tx)
    .await?
    .last_insert_rowid();
    tx.commit().await?;
    Ok(Submitted { id, joined: false })
}

/// When a `verify` request's oldest unit was queued: the queue position a follow-up request can
/// inherit. Cache-hit rows carry no enqueue time, so a fully cached request yields `None`.
pub async fn ticket_queued_since(pool: &SqlitePool, request_id: i64) -> sqlx::Result<Option<i64>> {
    sqlx::query_scalar(
        "SELECT MIN(enqueued_ms) FROM verify_runs \
         WHERE origin = ? AND origin_id = ? AND enqueued_ms IS NOT NULL",
    )
    .bind(ORIGIN_VERIFY)
    .bind(request_id)
    .fetch_one(pool)
    .await
}

/// Records the workflow task on the unit rows one `verify` request created: the rows it queued and
/// the cache hits it recorded, all of which carry the request as their `origin_id`.
///
/// A unit the request JOINED is another request's row and keeps that request's task (or none) —
/// the same v1 limitation `enqueue` notes for the joined request's origin. A row already tagged is
/// left alone, so a retry cannot move a unit from one task to another.
pub async fn tag_task(pool: &SqlitePool, request_id: i64, task_id: &str) -> sqlx::Result<u64> {
    Ok(sqlx::query(
        "UPDATE verify_runs SET task_id = ? \
         WHERE origin = ? AND origin_id = ? AND task_id IS NULL",
    )
    .bind(task_id)
    .bind(ORIGIN_VERIFY)
    .bind(request_id)
    .execute(pool)
    .await?
    .rows_affected())
}

/// Stamps `sha` on the units a verify request queued: `enqueue` records none, and a caller that
/// reads its evidence back by commit (the merge-base proof) would otherwise never find them. Only
/// for a request whose tree is known to stand at `sha`.
pub async fn stamp_sha(pool: &SqlitePool, request_id: i64, sha: &str) -> sqlx::Result<u64> {
    Ok(sqlx::query(
        "UPDATE verify_runs SET sha = ? WHERE origin = ? AND origin_id = ? AND sha IS NULL",
    )
    .bind(sha)
    .bind(ORIGIN_VERIFY)
    .bind(request_id)
    .execute(pool)
    .await?
    .rows_affected())
}

/// Every queued row, oldest first, for the scheduler to choose from. A paused project's rows stay
/// queued and are left out.
pub async fn queued(pool: &SqlitePool) -> sqlx::Result<Vec<Queued>> {
    // The tuple is the `SELECT`'s own shape and lives only until the `map` below builds `Queued`;
    // a named struct would repeat the column order in two places.
    #[allow(clippy::type_complexity)]
    let rows: Vec<(i64, Option<String>, i64, i64, Option<i64>, String, String)> = sqlx::query_as(
        "SELECT id, project_id, priority, weight, enqueued_ms, worktree, argv FROM verify_runs \
         WHERE status = 'queued' \
         AND (project_id IS NULL OR project_id NOT IN (SELECT project_id FROM project_pauses)) \
         ORDER BY enqueued_ms, id",
    )
    .fetch_all(pool)
    .await?;
    Ok(rows
        .into_iter()
        .map(
            |(id, project_id, priority, weight, enqueued_ms, worktree, argv)| Queued {
                id,
                project_id,
                priority,
                weight,
                enqueued_ms: enqueued_ms.unwrap_or(0),
                worktree,
                argv: serde_json::from_str(&argv).unwrap_or_default(),
            },
        )
        .collect())
}

/// Takes a queued row for running. `None` when it is no longer queued.
pub async fn claim(pool: &SqlitePool, id: i64) -> sqlx::Result<Option<Claimed>> {
    let started_at = chrono::Utc::now().to_rfc3339();
    // The tuple is the `RETURNING` clause's own shape and lives only until the `map` below builds
    // `Claimed`; a named struct would repeat the column order in two places.
    let mut tx = crate::storage::begin_write(pool).await?;
    #[allow(clippy::type_complexity)]
    let row: Option<(
        i64,
        Option<String>,
        String,
        String,
        String,
        i64,
        Option<i64>,
    )> = sqlx::query_as(
        "UPDATE verify_runs SET status = 'running', started_at = ?, job = NULL \
         WHERE id = ? AND status = 'queued' \
         RETURNING id, project_id, worktree, requested_by, argv, weight, timeout_ms",
    )
    .bind(started_at)
    .bind(id)
    .fetch_optional(&mut *tx)
    .await?;
    if row.is_some() {
        let (from, to) = (Some(STATUS_QUEUED), STATUS_RUNNING);
        crate::transition::record(&mut *tx, "verify_run", id, from, to, "claimed", None).await?;
    }
    tx.commit().await?;
    Ok(row.map(
        |(id, project_id, worktree, requested_by, argv, weight, timeout_ms)| Claimed {
            id,
            project_id,
            worktree,
            requested_by,
            argv: serde_json::from_str(&argv).unwrap_or_default(),
            weight,
            timeout_ms: timeout_ms.unwrap_or(0),
        },
    ))
}

/// Records how a running row ended. A row that ends `failed` without ids from
/// [`set_failed_tests`] gets the unnamed marker, in the same statement.
pub async fn finish(
    pool: &SqlitePool,
    id: i64,
    status: &str,
    exit_code: Option<i64>,
    duration_ms: i64,
    output_tail: Option<&str>,
) -> sqlx::Result<()> {
    let finished_at = chrono::Utc::now().to_rfc3339();
    let output_tail = output_tail.map(tail);
    let query = sqlx::query(
        "UPDATE verify_runs SET status = ?1, exit_code = ?2, duration_ms = ?3, finished_at = ?4, \
         output_tail = ?5, failed_tests = CASE WHEN ?1 = 'failed' AND failed_tests IS NULL \
         THEN json_object('tests', json_array(?7 || COALESCE(group_name, argv)), \
         'files', json_array()) ELSE failed_tests END \
         WHERE id = ?6 AND status = 'running'",
    )
    .bind(status)
    .bind(exit_code)
    .bind(duration_ms)
    .bind(finished_at)
    .bind(output_tail)
    .bind(id)
    .bind(crate::verify::failures::UNNAMED_PREFIX);
    let watch = Watch::verify_run(id);
    record_on(pool, watch, "finished", query).await?;
    Ok(())
}

/// Ends every still-`queued` row of one origin as `errored`, with `reason` as its output tail, and
/// returns how many it ended. A `running` row is not touched: it finishes on its own and nobody
/// reads the result any more. Racing `claim` is safe because both are `UPDATE`s conditioned on
/// `status = 'queued'`, so a row is either claimed or cancelled, never both.
pub async fn cancel_queued(
    pool: &SqlitePool,
    origin: &str,
    origin_id: i64,
    reason: &str,
) -> sqlx::Result<u64> {
    let finished_at = chrono::Utc::now().to_rfc3339();
    let query = sqlx::query(
        "UPDATE verify_runs SET status = 'errored', finished_at = ?, output_tail = ? \
         WHERE origin = ? AND origin_id = ? AND status = 'queued'",
    )
    .bind(finished_at)
    .bind(tail(reason))
    .bind(origin)
    .bind(origin_id);
    let result = record_unfinished(pool, "cancelled", query).await?;
    Ok(result.rows_affected())
}

/// Ends every `queued` unit whose ticket was asked for by a run that no longer exists or that
/// stopped without finishing (`ENDED_RUN_STATUSES`), so it fails fast with a reason instead of
/// waiting for a reader that is gone. A ticket with a *live* `pending` wake is kept: that wake is
/// the path that delivers its verdict to the run (`ended_run` says what live means; a wake whose
/// run can no longer be resumed is resolved `refused`, and a completed run counts as ended then).
/// Tickets of other callers (owner, job, merge,
/// post-merge gate) are never touched. Returns `(unit id, ticket id)` of each unit ended, so the
/// caller can log it: nothing here ends silently.
///
/// An idle sweep takes no write lock: it first reads, with the same `WHERE` as the `UPDATE`, and
/// writes only if something matches. The executor calls this on every pass (every 500 ms and
/// after every submit), and even an `UPDATE` that changes nothing takes SQLite's single write
/// lock, so it would wait behind any long writer and fail with "database is locked".
///
/// Also ends every `queued` unit whose ticket's `worktree` is an absolute path that no longer
/// exists on disk (a removed run/tree worktree, whatever the caller): its units cannot run there
/// and nobody can act on the result. The filesystem is checked outside SQL, once per distinct
/// path, and the rows are then ended by id, still conditioned on `status = 'queued'`. A ticket
/// with a `pending` wake is kept here too. A relative or empty worktree is left alone.
pub async fn cancel_orphaned_queued(pool: &SqlitePool) -> sqlx::Result<Vec<(i64, i64)>> {
    let mut ended_rows = super::ended_run::cancel_ended_run_queued(pool).await?;
    ended_rows.extend(cancel_missing_worktree_queued(pool).await?);
    Ok(ended_rows)
}

/// Driven from the queued units: `CROSS JOIN` keeps the ticket history on the inner side.
const MISSING_WORKTREE_CANDIDATES_SQL: &str = "SELECT v.id, v.origin_id, q.worktree \
    FROM verify_runs v INDEXED BY verify_runs_queued \
    CROSS JOIN verify_requests q ON q.id = v.origin_id \
    WHERE v.status = 'queued' AND v.origin = ? \
    AND NOT EXISTS (SELECT 1 FROM verify_wakes w WHERE w.ticket_id = q.id \
                    AND w.state = 'pending')";

async fn cancel_missing_worktree_queued(pool: &SqlitePool) -> sqlx::Result<Vec<(i64, i64)>> {
    let candidates: Vec<(i64, i64, String)> = sqlx::query_as(MISSING_WORKTREE_CANDIDATES_SQL)
        .bind(ORIGIN_VERIFY)
        .fetch_all(pool)
        .await?;
    if candidates.is_empty() {
        return Ok(Vec::new());
    }
    let mut exists: std::collections::HashMap<String, bool> = std::collections::HashMap::new();
    let mut gone: Vec<(i64, i64, String)> = Vec::new();
    for (id, ticket, worktree) in candidates {
        let present = *exists.entry(worktree.clone()).or_insert_with(|| {
            let path = Path::new(&worktree);
            !path.is_absolute() || path.exists()
        });
        if !present {
            gone.push((id, ticket, worktree));
        }
    }
    if gone.is_empty() {
        return Ok(Vec::new());
    }
    let finished_at = chrono::Utc::now().to_rfc3339();
    let mut ended = Vec::new();
    for (id, ticket, worktree) in gone {
        let reason = tail(&format!(
            "orphaned: the worktree of this verification ({worktree}) no longer exists, so it \
             cannot run and nobody can read the result"
        ));
        let query = sqlx::query(
            "UPDATE verify_runs SET status = 'errored', finished_at = ?, output_tail = ? \
             WHERE id = ? AND status = 'queued'",
        )
        .bind(&finished_at)
        .bind(reason)
        .bind(id);
        let result = record_on(pool, Watch::verify_run(id), "worktree_gone", query).await?;
        if result.rows_affected() > 0 {
            ended.push((id, ticket));
        }
    }
    Ok(ended)
}

/// Depth of the verify queue, for `verify_status`.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct QueueDepth {
    /// `(priority, queued count)`, most urgent first.
    pub queued_by_priority: Vec<(i64, i64)>,
    pub queued: i64,
    /// Age in seconds of the oldest queued unit, `None` when nothing is queued.
    pub oldest_queued_age_secs: Option<i64>,
    pub running: i64,
    /// Rows the last worktree sweep expired.
    pub expired_last_sweep: u64,
}

/// Queued units by priority, the age of the oldest one and the running count (a read only).
pub async fn queue_depth(pool: &SqlitePool, now_ms: i64) -> sqlx::Result<QueueDepth> {
    let by_priority: Vec<(i64, i64)> = sqlx::query_as(
        "SELECT priority, COUNT(*) FROM verify_runs WHERE status = 'queued' \
         GROUP BY priority ORDER BY priority",
    )
    .fetch_all(pool)
    .await?;
    let oldest: Option<i64> =
        sqlx::query_scalar("SELECT MIN(enqueued_ms) FROM verify_runs WHERE status = 'queued'")
            .fetch_one(pool)
            .await?;
    let running: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM verify_runs WHERE status = 'running'")
            .fetch_one(pool)
            .await?;
    Ok(QueueDepth {
        queued: by_priority.iter().map(|(_, n)| n).sum(),
        queued_by_priority: by_priority,
        oldest_queued_age_secs: oldest.map(|ms| ((now_ms - ms) / 1000).max(0)),
        running,
        expired_last_sweep: LAST_SWEEP_EXPIRED.load(std::sync::atomic::Ordering::Relaxed),
    })
}

/// How many rows the last `expire_vanished_worktrees` pass ended, for `queue_depth`.
static LAST_SWEEP_EXPIRED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// The most rows one worktree sweep ends; the rest wait for the next pass, so a huge backlog never
/// holds the write lock for long.
const MAX_EXPIRED_PER_SWEEP: usize = 200;

/// Whether `worktree` is certainly gone. Only a definite `NotFound` on an absolute path says so: an
/// empty or relative path, a permission error or any other I/O error is "unknown", and unknown
/// never expires a row.
fn worktree_is_gone(worktree: &str) -> bool {
    let path = Path::new(worktree);
    if worktree.trim().is_empty() || !path.is_absolute() {
        return false;
    }
    matches!(
        std::fs::metadata(path),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound
    )
}

/// Ends every `queued` row whose worktree no longer exists on disk as `errored`, so rows left by
/// trees that were removed stop sorting ahead of live work. Returns the ids ended.
///
/// Idempotent (a second pass finds nothing), read-only when nothing matches (so the executor's
/// frequent pass takes no write lock), and fail-safe: a row whose path cannot be judged is kept,
/// and the `UPDATE` is conditioned on `status = 'queued'`, so a `running` row, or one claimed
/// between the read and the write, is never touched.
pub async fn expire_vanished_worktrees(pool: &SqlitePool) -> sqlx::Result<Vec<i64>> {
    let rows: Vec<(i64, String)> =
        sqlx::query_as("SELECT id, worktree FROM verify_runs WHERE status = 'queued'")
            .fetch_all(pool)
            .await?;
    // Checked once per distinct path: a worktree usually has many queued units.
    let mut gone: std::collections::HashMap<String, bool> = std::collections::HashMap::new();
    let doomed: Vec<i64> = rows
        .into_iter()
        .filter(|(_, worktree)| {
            *gone
                .entry(worktree.clone())
                .or_insert_with(|| worktree_is_gone(worktree))
        })
        .map(|(id, _)| id)
        .take(MAX_EXPIRED_PER_SWEEP)
        .collect();
    if doomed.is_empty() {
        LAST_SWEEP_EXPIRED.store(0, std::sync::atomic::Ordering::Relaxed);
        return Ok(doomed);
    }
    let finished_at = chrono::Utc::now().to_rfc3339();
    let mut ended = Vec::with_capacity(doomed.len());
    for id in doomed {
        let query = sqlx::query(
            "UPDATE verify_runs SET status = 'errored', finished_at = ?, output_tail = ? \
             WHERE id = ? AND status = 'queued'",
        )
        .bind(&finished_at)
        .bind("expired:orphan: the worktree this verification was queued for no longer exists")
        .bind(id);
        let result = record_on(pool, Watch::verify_run(id), "expired", query).await;
        match result {
            Ok(done) if done.rows_affected() > 0 => ended.push(id),
            Ok(_) => {}
            Err(error) => tracing::warn!(%error, id, "verify: cannot expire a queued unit"),
        }
    }
    LAST_SWEEP_EXPIRED.store(ended.len() as u64, std::sync::atomic::Ordering::Relaxed);
    Ok(ended)
}

/// Several rows as a reader sees them, in one query. Ids with no row are absent from the map.
pub async fn get_many(
    pool: &SqlitePool,
    ids: &[i64],
) -> sqlx::Result<std::collections::HashMap<i64, State>> {
    let mut out = std::collections::HashMap::with_capacity(ids.len());
    // SQLite caps bound variables; one query per chunk keeps a huge plan inside it.
    for chunk in ids.chunks(500) {
        let marks = vec!["?"; chunk.len()].join(",");
        let sql = format!(
            "SELECT id, status, exit_code, duration_ms, output_tail, interruptions, failed_tests \
             FROM verify_runs WHERE id IN ({marks})"
        );
        #[allow(clippy::type_complexity)]
        let mut query = sqlx::query_as::<
            _,
            (
                i64,
                String,
                Option<i64>,
                Option<i64>,
                Option<String>,
                i64,
                Option<String>,
            ),
        >(sqlx::AssertSqlSafe(sql));
        for id in chunk {
            query = query.bind(id);
        }
        for (id, status, exit_code, duration_ms, output_tail, interruptions, failed_tests) in
            query.fetch_all(pool).await?
        {
            out.insert(
                id,
                State {
                    id,
                    status,
                    exit_code,
                    duration_ms,
                    output_tail,
                    interruptions,
                    failed_tests: failed_tests
                        .and_then(|json| crate::verify::failures::named_from_json(&json)),
                },
            );
        }
    }
    Ok(out)
}

/// One row as a reader sees it.
pub async fn get(pool: &SqlitePool, id: i64) -> sqlx::Result<Option<State>> {
    // The tuple is the `SELECT`'s own shape and lives only until the `map` below builds `State`;
    // a named struct would repeat the column order in two places.
    #[allow(clippy::type_complexity)]
    let row: Option<(
        i64,
        String,
        Option<i64>,
        Option<i64>,
        Option<String>,
        i64,
        Option<String>,
    )> = sqlx::query_as(
        "SELECT id, status, exit_code, duration_ms, output_tail, interruptions, failed_tests              FROM verify_runs WHERE id = ?",
    )
    .bind(id)
    .fetch_optional(pool)
    .await?;
    Ok(row.map(
        |(id, status, exit_code, duration_ms, output_tail, interruptions, failed_tests)| State {
            id,
            status,
            exit_code,
            duration_ms,
            output_tail,
            interruptions,
            failed_tests: failed_tests
                .and_then(|json| crate::verify::failures::named_from_json(&json)),
        },
    ))
}

/// Records the test ids a failed unit printed. Called before `finish` makes the row terminal.
pub async fn set_failed_tests(
    pool: &SqlitePool,
    id: i64,
    failures: &crate::verify::failures::Failures,
) -> sqlx::Result<()> {
    let json = serde_json::to_string(failures).unwrap_or_else(|_| "{}".to_owned());
    sqlx::query("UPDATE verify_runs SET failed_tests = ? WHERE id = ?")
        .bind(json)
        .bind(id)
        .execute(pool)
        .await?;
    Ok(())
}

/// The durations, in ms, of the last 50 passed runs of the same command, group and project as `id`:
/// what the stall rule measures a unit against (`exec/stall.rs`).
pub async fn durations_like(pool: &SqlitePool, id: i64) -> sqlx::Result<Vec<i64>> {
    sqlx::query_scalar(
        "SELECT other.duration_ms FROM verify_runs AS this JOIN verify_runs AS other \
         ON other.project_id IS this.project_id AND other.group_name IS this.group_name \
         AND other.argv = this.argv \
         WHERE this.id = ? AND other.status = ? AND other.duration_ms IS NOT NULL \
         ORDER BY other.id DESC LIMIT 50",
    )
    .bind(id)
    .bind(STATUS_PASSED)
    .fetch_all(pool)
    .await
}

/// Records the identity of the detached job running unit `id` (`exec/job.rs`). Written before the
/// job starts, so no job runs that a restart cannot find.
pub(crate) async fn set_job(pool: &SqlitePool, id: i64, base: &str) -> sqlx::Result<()> {
    sqlx::query("UPDATE verify_runs SET job = ? WHERE id = ? AND status = 'running'")
        .bind(base)
        .bind(id)
        .execute(pool)
        .await?;
    Ok(())
}

/// The `running` rows that have a detached job, each with the job's identity.
pub(crate) async fn running_jobs(pool: &SqlitePool) -> sqlx::Result<Vec<(Claimed, String)>> {
    // The `SELECT`'s own shape, gone once the `map` below has built `Claimed`.
    #[allow(clippy::type_complexity)]
    let rows: Vec<(
        i64,
        Option<String>,
        String,
        String,
        String,
        i64,
        Option<i64>,
        String,
    )> = sqlx::query_as(
        "SELECT id, project_id, worktree, requested_by, argv, weight, timeout_ms, job \
         FROM verify_runs WHERE status = 'running' AND job IS NOT NULL ORDER BY id",
    )
    .fetch_all(pool)
    .await?;
    Ok(rows
        .into_iter()
        .map(
            |(id, project_id, worktree, requested_by, argv, weight, timeout_ms, job)| {
                let claimed = Claimed {
                    id,
                    project_id,
                    worktree,
                    requested_by,
                    argv: serde_json::from_str(&argv).unwrap_or_default(),
                    weight,
                    timeout_ms: timeout_ms.unwrap_or(0),
                };
                (claimed, job)
            },
        )
        .collect())
}

/// At daemon start, rows still `running` were cut off by the restart: they go back to the queue,
/// or are given up on once they have been interrupted `MAX_INTERRUPTIONS` times. A row whose job
/// is still running, or left its result, stays `running` for the executor to reattach. Returns
/// `(requeued, given_up)`.
pub async fn requeue_interrupted(pool: &SqlitePool) -> sqlx::Result<(u64, u64)> {
    use crate::verify::exec::job;
    let kept: Vec<i64> = running_jobs(pool)
        .await?
        .into_iter()
        .filter(|(_, base)| !matches!(job::state(std::path::Path::new(base)), job::State::Gone))
        .map(|(claimed, _)| claimed.id)
        .collect();
    interrupt(pool, &kept, false).await
}

/// Requeues (or gives up on) unit `id`, whose job is gone without a result, under the same bound
/// as a restart's interruption.
pub(crate) async fn requeue_lost(pool: &SqlitePool, id: i64) -> sqlx::Result<()> {
    interrupt(pool, &[id], true).await?;
    Ok(())
}

/// Counts one interruption against the `running` rows that are (`only`) or are not among `ids`.
async fn interrupt(pool: &SqlitePool, ids: &[i64], only: bool) -> sqlx::Result<(u64, u64)> {
    let ids = serde_json::to_string(ids).unwrap_or_else(|_| "[]".to_owned());
    let now = chrono::Utc::now().to_rfc3339();
    let give_up = sqlx::query(
        "UPDATE verify_runs SET status = 'errored', finished_at = ?, \
         output_tail = ?, interruptions = interruptions + 1 \
         WHERE status = 'running' AND interruptions + 1 >= ? \
         AND (id IN (SELECT value FROM json_each(?))) = ?",
    )
    .bind(now)
    .bind(format!(
        "interrupted by daemon restarts {MAX_INTERRUPTIONS} times"
    ))
    .bind(MAX_INTERRUPTIONS)
    .bind(ids.clone())
    .bind(only);
    let given_up = record_unfinished(pool, "interrupted_too_often", give_up)
        .await?
        .rows_affected();
    let requeue = sqlx::query(
        "UPDATE verify_runs SET status = 'queued', started_at = NULL, \
         interruptions = interruptions + 1 WHERE status = 'running' \
         AND (id IN (SELECT value FROM json_each(?))) = ?",
    )
    .bind(ids)
    .bind(only);
    let requeued = record_unfinished(pool, "interrupted", requeue)
        .await?
        .rows_affected();
    Ok((requeued, given_up))
}

/// Puts a `running` row whose process died of an infrastructure failure back in the queue, unless
/// it has already been retried `MAX_INFRA_RETRIES` times. `true` when it was requeued.
pub async fn requeue_infra(pool: &SqlitePool, id: i64) -> sqlx::Result<bool> {
    let query = sqlx::query(
        "UPDATE verify_runs SET status = 'queued', started_at = NULL, \
         interruptions = interruptions + 1 \
         WHERE id = ? AND status = 'running' AND interruptions < ?",
    )
    .bind(id)
    .bind(MAX_INFRA_RETRIES);
    let done = record_on(pool, Watch::verify_run(id), "infra", query)
        .await?
        .rows_affected();
    Ok(done > 0)
}

/// Puts a `running` row whose broker gave up its queue wait (exit 75) back in the queue. Unlike
/// [`requeue_infra`] it spends no interruption: the unit never started, and its `enqueued_ms` is
/// kept so it holds its place. It is not bounded here: the executor counts the consecutive
/// requeues of a row and stops calling this after `MAX_QUEUE_TIMEOUT_REQUEUES`. `true` when it
/// was requeued.
pub async fn requeue_queue_timeout(pool: &SqlitePool, id: i64) -> sqlx::Result<bool> {
    let query = sqlx::query(
        "UPDATE verify_runs SET status = 'queued', started_at = NULL \
         WHERE id = ? AND status = 'running'",
    )
    .bind(id);
    let done = record_on(pool, Watch::verify_run(id), "exit_75", query)
        .await?
        .rows_affected();
    Ok(done > 0)
}

/// Puts a `running` row back in the queue because its project was paused. Spends no interruption
/// and keeps `enqueued_ms`, so the unit resumes in its place once the pause is lifted. `true` when
/// it was requeued.
pub async fn requeue_paused(pool: &SqlitePool, id: i64) -> sqlx::Result<bool> {
    let query = sqlx::query(
        "UPDATE verify_runs SET status = 'queued', started_at = NULL \
         WHERE id = ? AND status = 'running'",
    )
    .bind(id);
    let done = record_on(pool, Watch::verify_run(id), "paused", query)
        .await?
        .rows_affected();
    Ok(done > 0)
}

/// Ends one row that is still in `from` (`queued` or `running`) as `errored`, with `reason` as its
/// output tail. `false` when the row is no longer in `from`: the conditioned `UPDATE` makes it
/// either ended here or ended by whoever got there first, never both.
pub async fn end_unit(pool: &SqlitePool, id: i64, from: &str, reason: &str) -> sqlx::Result<bool> {
    let finished_at = chrono::Utc::now().to_rfc3339();
    let query = sqlx::query(
        "UPDATE verify_runs SET status = 'errored', finished_at = ?, output_tail = ? \
         WHERE id = ? AND status = ?",
    )
    .bind(finished_at)
    .bind(tail(reason))
    .bind(id)
    .bind(from);
    let result = record_on(pool, Watch::verify_run(id), "ended", query).await?;
    Ok(result.rows_affected() > 0)
}

/// The `running` rows with the two columns that say when they are due: `(id, started_at,
/// timeout_ms)`. A read, so an idle stuck-unit sweep takes no write lock.
pub async fn running_rows(
    pool: &SqlitePool,
) -> sqlx::Result<Vec<(i64, Option<String>, Option<i64>)>> {
    sqlx::query_as("SELECT id, started_at, timeout_ms FROM verify_runs WHERE status = 'running'")
        .fetch_all(pool)
        .await
}

/// The ids of a ticket's units that are not terminal yet, oldest first. Only a `verify` ticket has
/// such units: another origin's `origin_id` belongs to another table.
pub async fn ticket_open_units(pool: &SqlitePool, ticket: i64) -> sqlx::Result<Vec<i64>> {
    sqlx::query_scalar(
        "SELECT id FROM verify_runs WHERE origin = ? AND origin_id = ? \
         AND status IN ('queued', 'running') ORDER BY id",
    )
    .bind(ORIGIN_VERIFY)
    .bind(ticket)
    .fetch_all(pool)
    .await
}

/// Whether a `running` row has outlived `started_at + timeout + grace` at `now_ms`. `timeout_ms`
/// at or below zero (or missing) means the executor's default, `default_timeout_ms`. An unreadable
/// or missing `started_at` is never overdue: there is nothing to measure from.
pub fn is_overdue(
    started_at: Option<&str>,
    timeout_ms: Option<i64>,
    default_timeout_ms: i64,
    grace_ms: i64,
    now_ms: i64,
) -> bool {
    let Some(started) = started_at
        .and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok())
        .map(|t| t.timestamp_millis())
    else {
        return false;
    };
    let timeout = timeout_ms.filter(|t| *t > 0).unwrap_or(default_timeout_ms);
    now_ms > started.saturating_add(timeout).saturating_add(grace_ms)
}

/// What the queue view selects and filters on. `status` wins over `include_finished`.
#[derive(Debug, Default, Clone)]
pub struct QueueFilter {
    pub project_id: Option<String>,
    pub worktree: Option<String>,
    pub status: Option<String>,
    /// Also list terminal units, the most recent first, after the live ones.
    pub include_finished: bool,
    pub limit: i64,
}

/// One unit as the queue view shows it.
#[derive(Debug, Clone)]
pub struct QueueRow {
    pub id: i64,
    pub origin: String,
    pub origin_id: Option<i64>,
    pub project_id: Option<String>,
    pub worktree: String,
    pub requested_by: String,
    pub group_name: Option<String>,
    pub kind: Option<String>,
    pub argv: String,
    pub status: String,
    pub started_at: Option<String>,
    pub finished_at: Option<String>,
    pub timeout_ms: Option<i64>,
    pub exit_code: Option<i64>,
    pub duration_ms: Option<i64>,
}

impl QueueRow {
    /// The id `verify_status` takes: only a `verify` unit belongs to a ticket.
    pub fn ticket(&self) -> Option<i64> {
        (self.origin == ORIGIN_VERIFY)
            .then_some(self.origin_id)
            .flatten()
    }
}

const QUEUE_COLUMNS: &str = "id, origin, origin_id, project_id, worktree, requested_by, \
    group_name, kind, argv, status, started_at, finished_at, timeout_ms, exit_code, duration_ms";

/// Matches, term for term, the `WHERE` of the `verify_runs_done_*` indexes.
const FINISHED: &str = "status NOT IN ('running', 'queued')";

/// The queue statement of one filter shape: one arm per set of rows listed, each pinned to the index
/// that keeps its cost flat as `verify_runs` grows. Which of `?1` project, `?2` worktree and `?3`
/// status appear depends on the shape; `?4` is the limit. Only constants are interpolated.
fn queue_sql(filter: &QueueFilter) -> String {
    let by_project = filter.project_id.is_some();
    let by_worktree = filter.worktree.is_some();
    let mut scope = String::new();
    if by_project {
        scope.push_str(" AND project_id = ?1");
    }
    if by_worktree {
        scope.push_str(" AND worktree = ?2");
    }
    let arm = |index: &str, condition: &str, order: &str| {
        format!(
            "SELECT * FROM (SELECT {QUEUE_COLUMNS} FROM verify_runs {index} \
             WHERE {condition}{scope} ORDER BY id {order} LIMIT ?4)"
        )
    };
    let running = || {
        arm(
            "INDEXED BY verify_runs_running",
            "status = 'running'",
            "ASC",
        )
    };
    let queued = || arm("INDEXED BY verify_runs_queued", "status = 'queued'", "ASC");
    let arms = match filter.status.as_deref() {
        Some(STATUS_RUNNING) => vec![running()],
        Some(STATUS_QUEUED) => vec![queued()],
        Some(_) => {
            let index = match (by_worktree, by_project) {
                (true, _) => "INDEXED BY verify_runs_done_worktree_status",
                (false, true) => "INDEXED BY verify_runs_done_project_status",
                (false, false) => "INDEXED BY verify_runs_done_status",
            };
            vec![arm(index, &format!("status = ?3 AND {FINISHED}"), "DESC")]
        }
        None if filter.include_finished => {
            // Unfiltered, the newest finished rows are the end of the table: a rowid range.
            let (index, range) = match (by_worktree, by_project) {
                (true, _) => ("INDEXED BY verify_runs_done_worktree", ""),
                (false, true) => ("INDEXED BY verify_runs_done_project", ""),
                (false, false) => ("NOT INDEXED", "id >= -9223372036854775808 AND "),
            };
            let finished = arm(index, &format!("{range}{FINISHED}"), "DESC");
            vec![running(), queued(), finished]
        }
        None => vec![running(), queued()],
    };
    format!(
        "SELECT * FROM ({}) \
         ORDER BY CASE status WHEN 'running' THEN 0 WHEN 'queued' THEN 1 ELSE 2 END, \
         CASE WHEN status IN ('running', 'queued') THEN id ELSE -id END LIMIT ?4",
        arms.join(" UNION ALL ")
    )
}

/// Units for the queue view: running first, then queued (both oldest first), then, if asked, the
/// finished ones newest first. Bounded by `filter.limit` (1..=200).
pub async fn queue(pool: &SqlitePool, filter: &QueueFilter) -> sqlx::Result<Vec<QueueRow>> {
    // Audited: `queue_sql` interpolates only constants; every value is bound.
    #[allow(clippy::type_complexity)]
    let rows: Vec<(
        i64,
        String,
        Option<i64>,
        Option<String>,
        String,
        String,
        Option<String>,
        Option<String>,
        String,
        String,
        Option<String>,
        Option<String>,
        Option<i64>,
        Option<i64>,
        Option<i64>,
    )> = sqlx::query_as(sqlx::AssertSqlSafe(queue_sql(filter)))
        .bind(&filter.project_id)
        .bind(&filter.worktree)
        .bind(&filter.status)
        .bind(filter.limit.clamp(1, 201))
        .fetch_all(pool)
        .await?;
    Ok(rows
        .into_iter()
        .map(|r| QueueRow {
            id: r.0,
            origin: r.1,
            origin_id: r.2,
            project_id: r.3,
            worktree: r.4,
            requested_by: r.5,
            group_name: r.6,
            kind: r.7,
            argv: r.8,
            status: r.9,
            started_at: r.10,
            finished_at: r.11,
            timeout_ms: r.12,
            exit_code: r.13,
            duration_ms: r.14,
        })
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn test_pool() -> SqlitePool {
        crate::testdb::fresh_pool().await
    }

    #[tokio::test]
    async fn the_running_reads_search_the_partial_running_index() {
        let pool = test_pool().await;
        for sql in [
            "SELECT id, started_at, timeout_ms FROM verify_runs WHERE status = 'running'",
            "SELECT COUNT(*) FROM verify_runs WHERE status = 'running'",
        ] {
            let plan: Vec<(i64, i64, i64, String)> =
                sqlx::query_as(sqlx::AssertSqlSafe(format!("EXPLAIN QUERY PLAN {sql}")))
                    .fetch_all(&pool)
                    .await
                    .unwrap();
            assert!(
                plan.iter().any(|step| step.3.starts_with("SEARCH")
                    && step.3.contains("INDEX verify_runs_running")),
                "{sql}: {plan:?}"
            );
        }
    }

    /// Every filter shape the queue view has, over values `seed_history` writes.
    fn queue_shapes(limit: i64) -> Vec<QueueFilter> {
        let statuses = [None, Some("queued"), Some("running"), Some("passed")];
        let mut shapes = Vec::new();
        for project_id in [None, Some("alpha")] {
            for worktree in [None, Some("/wt/a")] {
                for status in statuses {
                    for include_finished in [false, true] {
                        shapes.push(QueueFilter {
                            project_id: project_id.map(str::to_owned),
                            worktree: worktree.map(str::to_owned),
                            status: status.map(str::to_owned),
                            include_finished,
                            limit,
                        });
                    }
                }
            }
        }
        shapes
    }

    /// `count` finished units, spread over two projects and two statuses, and as many tickets
    /// asked for by a run.
    async fn seed_history(conn: &mut sqlx::SqliteConnection, count: i64) {
        sqlx::query(
            "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < ?) \
             INSERT INTO verify_runs (project_id, worktree, scope, origin, origin_id, \
             requested_by, argv, status) \
             SELECT CASE i % 2 WHEN 0 THEN 'alpha' ELSE 'beta' END, \
             CASE i % 2 WHEN 0 THEN '/wt/a' ELSE '/wt/b' END, 'full', 'verify', i, 'agent', \
             '[]', CASE (i / 2) % 2 WHEN 0 THEN 'passed' ELSE 'failed' END FROM n",
        )
        .bind(count)
        .execute(&mut *conn)
        .await
        .unwrap();
        sqlx::query(
            "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < ?) \
             INSERT INTO verify_requests (project_id, worktree, kind, scope, priority, caller, \
             created_at) SELECT 'alpha', '/wt/a', 'test', 'own', 0, 'run:' || i, \
             '2026-11-03T00:00:00Z' FROM n",
        )
        .bind(count)
        .execute(&mut *conn)
        .await
        .unwrap();
    }

    /// Queued and running units in both projects, none of which the ended-run sweep ends.
    async fn seed_live(pool: &SqlitePool) {
        for status in [STATUS_QUEUED, STATUS_RUNNING] {
            for (project, worktree) in [("alpha", "/wt/a"), ("beta", "/wt/b")] {
                let (_, unit) =
                    seed_ticket_unit(pool, "owner", &format!("{status}{project}")).await;
                sqlx::query(
                    "UPDATE verify_runs SET status = ?, project_id = ?, worktree = ? WHERE id = ?",
                )
                .bind(status)
                .bind(project)
                .bind(worktree)
                .bind(unit)
                .execute(pool)
                .await
                .unwrap();
            }
        }
    }

    /// No step of the plan of `sql` scans a table: only a compound's own result or a constant row.
    async fn assert_no_table_scan(pool: &SqlitePool, sql: &str) {
        let plan: Vec<(i64, i64, i64, String)> =
            sqlx::query_as(sqlx::AssertSqlSafe(format!("EXPLAIN QUERY PLAN {sql}")))
                .fetch_all(pool)
                .await
                .unwrap();
        assert!(
            plan.iter().all(|step| {
                !step.3.starts_with("SCAN ")
                    || step.3.starts_with("SCAN (")
                    || step.3.starts_with("SCAN CONSTANT ROW")
            }),
            "{sql}: {plan:?}"
        );
    }

    /// VM steps of each queue shape, then of the two ended-run statements and the missing-worktree
    /// candidates, as counted by the connection's progress handler.
    async fn hot_read_steps(
        conn: &mut sqlx::SqliteConnection,
        steps: &std::sync::atomic::AtomicU64,
    ) -> Vec<(String, u64)> {
        use std::sync::atomic::Ordering::Relaxed;
        let mut counted = Vec::new();
        for filter in queue_shapes(5) {
            steps.store(0, Relaxed);
            sqlx::query(sqlx::AssertSqlSafe(queue_sql(&filter)))
                .bind(&filter.project_id)
                .bind(&filter.worktree)
                .bind(&filter.status)
                .bind(filter.limit)
                .fetch_all(&mut *conn)
                .await
                .unwrap();
            counted.push((format!("{filter:?}"), steps.load(Relaxed)));
        }
        let ended = crate::execution::runs::ENDED_RUN_STATUSES;
        steps.store(0, Relaxed);
        let mut probe = sqlx::query(sqlx::AssertSqlSafe(crate::verify::ended_run::probe_sql()))
            .bind(ORIGIN_VERIFY);
        for status in ended {
            probe = probe.bind(*status);
        }
        probe.fetch_all(&mut *conn).await.unwrap();
        counted.push(("probe".to_owned(), steps.load(Relaxed)));

        steps.store(0, Relaxed);
        let mut update = sqlx::query(sqlx::AssertSqlSafe(crate::verify::ended_run::update_sql()))
            .bind("2026-11-03T00:00:00Z")
            .bind(ORIGIN_VERIFY);
        for status in ended {
            update = update.bind(*status);
        }
        assert!(update.fetch_all(&mut *conn).await.unwrap().is_empty());
        counted.push(("update".to_owned(), steps.load(Relaxed)));

        steps.store(0, Relaxed);
        sqlx::query(MISSING_WORKTREE_CANDIDATES_SQL)
            .bind(ORIGIN_VERIFY)
            .fetch_all(&mut *conn)
            .await
            .unwrap();
        counted.push(("worktree".to_owned(), steps.load(Relaxed)));
        counted
    }

    #[tokio::test]
    async fn the_hot_queue_reads_never_scan_a_table() {
        let pool = test_pool().await;
        for filter in queue_shapes(5) {
            assert_no_table_scan(&pool, &queue_sql(&filter)).await;
        }
        for sql in [
            crate::verify::ended_run::probe_sql(),
            crate::verify::ended_run::update_sql(),
            MISSING_WORKTREE_CANDIDATES_SQL.to_owned(),
        ] {
            assert_no_table_scan(&pool, &sql).await;
        }
    }

    #[tokio::test]
    async fn the_hot_queue_reads_cost_the_same_with_a_hundred_times_the_history() {
        let pool = test_pool().await;
        seed_live(&pool).await;
        let mut conn = pool.acquire().await.unwrap();
        seed_history(&mut conn, 40).await;
        let steps = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0));
        let counter = steps.clone();
        conn.lock_handle()
            .await
            .unwrap()
            .set_progress_handler(1, move || {
                counter.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                true
            });
        // Once unmeasured, so loading the schema is not counted as the first statement's work.
        hot_read_steps(&mut conn, &steps).await;
        let before = hot_read_steps(&mut conn, &steps).await;
        seed_history(&mut conn, 3_960).await;
        let after = hot_read_steps(&mut conn, &steps).await;
        for ((what, small), (_, large)) in before.iter().zip(&after) {
            assert!(*small > 0, "{what}: nothing was counted");
            assert!(*large <= small + 50, "{what}: {small} steps, then {large}");
        }
    }

    #[tokio::test]
    async fn every_queue_shape_lists_what_the_single_filtered_query_listed() {
        let pool = test_pool().await;
        let mut conn = pool.acquire().await.unwrap();
        seed_history(&mut conn, 12).await;
        drop(conn);
        seed_live(&pool).await;
        for limit in [1, 3, 200] {
            for filter in queue_shapes(limit) {
                let expected: Vec<i64> = sqlx::query_scalar(
                    "SELECT id FROM verify_runs \
                     WHERE (?1 IS NULL OR project_id = ?1) AND (?2 IS NULL OR worktree = ?2) \
                     AND (CASE WHEN ?3 IS NOT NULL THEN status = ?3 WHEN ?4 THEN 1 \
                          ELSE status IN ('queued', 'running') END) \
                     ORDER BY CASE status WHEN 'running' THEN 0 WHEN 'queued' THEN 1 ELSE 2 END, \
                     CASE WHEN status IN ('running', 'queued') THEN id ELSE -id END LIMIT ?5",
                )
                .bind(&filter.project_id)
                .bind(&filter.worktree)
                .bind(&filter.status)
                .bind(filter.include_finished)
                .bind(filter.limit)
                .fetch_all(&pool)
                .await
                .unwrap();
                let listed: Vec<i64> = queue(&pool, &filter)
                    .await
                    .unwrap()
                    .iter()
                    .map(|row| row.id)
                    .collect();
                assert_eq!(listed, expected, "{filter:?}");
            }
        }
    }

    #[tokio::test]
    async fn the_queue_listings_use_the_partial_indexes() {
        let pool = test_pool().await;
        for (status, indexes) in [
            (None, &["verify_runs_running", "verify_runs_queued"][..]),
            (Some("running"), &["verify_runs_running"][..]),
            (Some("queued"), &["verify_runs_queued"][..]),
        ] {
            let filter = QueueFilter {
                status: status.map(str::to_owned),
                limit: 10,
                ..QueueFilter::default()
            };
            let sql = queue_sql(&filter);
            let plan: Vec<(i64, i64, i64, String)> =
                sqlx::query_as(sqlx::AssertSqlSafe(format!("EXPLAIN QUERY PLAN {sql}")))
                    .bind(None::<String>)
                    .bind(None::<String>)
                    .bind(None::<String>)
                    .bind(10_i64)
                    .fetch_all(&pool)
                    .await
                    .unwrap();
            for index in indexes {
                assert!(
                    plan.iter()
                        .any(|step| step.3.contains(&format!("INDEX {index}"))),
                    "{status:?}: {plan:?}"
                );
            }
        }
    }

    #[tokio::test]
    async fn every_queue_filter_shape_keeps_its_rows_and_order() {
        let pool = test_pool().await;
        let mut ids = Vec::new();
        for (n, status) in ["passed", "queued", "running", "passed", "queued", "running"]
            .into_iter()
            .enumerate()
        {
            let request = queue_request(ORIGIN_VERIFY, n as i64, "/w", &["x"]);
            let id = enqueue(&pool, &request, 1_000).await.unwrap().id;
            sqlx::query("UPDATE verify_runs SET status = ? WHERE id = ?")
                .bind(status)
                .bind(id)
                .execute(&pool)
                .await
                .unwrap();
            ids.push(id);
        }
        let cases: [(Option<&str>, bool, i64, &[usize]); 7] = [
            (None, false, 10, &[2, 5, 1, 4]),
            (None, true, 10, &[2, 5, 1, 4, 3, 0]),
            (None, true, 5, &[2, 5, 1, 4, 3]),
            (Some("running"), false, 10, &[2, 5]),
            (Some("queued"), true, 10, &[1, 4]),
            (Some("passed"), false, 10, &[3, 0]),
            (Some("passed"), false, 1, &[3]),
        ];
        for (status, include_finished, limit, expected) in cases {
            let filter = QueueFilter {
                status: status.map(str::to_owned),
                include_finished,
                limit,
                ..QueueFilter::default()
            };
            let got: Vec<i64> = queue(&pool, &filter)
                .await
                .unwrap()
                .iter()
                .map(|row| row.id)
                .collect();
            let expected: Vec<i64> = expected.iter().map(|&n| ids[n]).collect();
            assert_eq!(got, expected, "{filter:?}");
        }
    }

    #[tokio::test]
    async fn get_many_reads_every_unit_in_one_call_and_skips_missing_ids() {
        let pool = test_pool().await;
        let mut ids = Vec::new();
        for n in 0..3 {
            let request = queue_request(ORIGIN_VERIFY, n, "/w", &["x"]);
            ids.push(enqueue(&pool, &request, 1_000).await.unwrap().id);
        }
        ids.push(9_999_999);
        let got = get_many(&pool, &ids).await.unwrap();
        assert_eq!(got.len(), 3);
        for id in &ids[..3] {
            let one = get(&pool, *id).await.unwrap().unwrap();
            assert_eq!(got[id].status, one.status);
        }
        assert!(get_many(&pool, &[]).await.unwrap().is_empty());
    }

    fn queue_request(origin: &str, origin_id: i64, worktree: &str, argv: &[&str]) -> Request {
        Request {
            project_id: Some("alpha".to_owned()),
            worktree: worktree.to_owned(),
            scope: SCOPE_FULL.to_owned(),
            origin: origin.to_owned(),
            origin_id: Some(origin_id),
            requested_by: "agent".to_owned(),
            group_name: Some("core".to_owned()),
            kind: Some("test".to_owned()),
            argv: argv.iter().map(|a| (*a).to_owned()).collect(),
            fingerprint: None,
            priority: PRIORITY_INTERACTIVE,
            weight: 1,
            timeout_ms: 60_000,
        }
    }

    fn live_filter() -> QueueFilter {
        QueueFilter {
            limit: 50,
            ..QueueFilter::default()
        }
    }

    #[test]
    fn a_unit_is_overdue_only_past_its_timeout_plus_the_grace() {
        let started = "2026-11-22T02:00:00+00:00";
        let t0 = chrono::DateTime::parse_from_rfc3339(started)
            .unwrap()
            .timestamp_millis();
        // Own timeout 60 s, grace 10 s: due at +70 s.
        assert!(!is_overdue(
            Some(started),
            Some(60_000),
            999,
            10_000,
            t0 + 70_000
        ));
        assert!(is_overdue(
            Some(started),
            Some(60_000),
            999,
            10_000,
            t0 + 70_001
        ));
        // No timeout of its own: the default stands in.
        assert!(is_overdue(Some(started), None, 5_000, 0, t0 + 5_001));
        assert!(is_overdue(Some(started), Some(0), 5_000, 0, t0 + 5_001));
        // Nothing to measure from.
        assert!(!is_overdue(None, Some(1), 1, 0, i64::MAX));
        assert!(!is_overdue(Some("not a date"), Some(1), 1, 0, i64::MAX));
    }

    #[tokio::test]
    async fn the_queue_lists_live_units_running_first_and_only_a_verify_unit_has_a_ticket() {
        let pool = test_pool().await;
        let queued = enqueue(&pool, &queue_request(ORIGIN_VERIFY, 41, "/wt/a", &["a"]), 1)
            .await
            .unwrap();
        let running = enqueue(&pool, &queue_request(ORIGIN_RUN, 4885, "/wt/b", &["b"]), 2)
            .await
            .unwrap();
        let done = enqueue(&pool, &queue_request(ORIGIN_VERIFY, 42, "/wt/c", &["c"]), 3)
            .await
            .unwrap();
        claim(&pool, running.id).await.unwrap().unwrap();
        claim(&pool, done.id).await.unwrap().unwrap();
        finish(&pool, done.id, STATUS_PASSED, Some(0), 5, None)
            .await
            .unwrap();

        let live = queue(&pool, &live_filter()).await.unwrap();
        let ids: Vec<i64> = live.iter().map(|r| r.id).collect();
        assert_eq!(
            ids,
            vec![running.id, queued.id],
            "running first, finished left out"
        );
        assert_eq!(live[0].ticket(), None, "a run's origin_id is not a ticket");
        assert_eq!(live[1].ticket(), Some(41));

        let all = queue(
            &pool,
            &QueueFilter {
                include_finished: true,
                ..live_filter()
            },
        )
        .await
        .unwrap();
        let ids: Vec<i64> = all.iter().map(|r| r.id).collect();
        assert_eq!(ids, vec![running.id, queued.id, done.id]);

        let only = queue(
            &pool,
            &QueueFilter {
                worktree: Some("/wt/a".to_owned()),
                status: Some(STATUS_QUEUED.to_owned()),
                ..live_filter()
            },
        )
        .await
        .unwrap();
        let ids: Vec<i64> = only.iter().map(|r| r.id).collect();
        assert_eq!(ids, vec![queued.id]);

        let bounded = queue(
            &pool,
            &QueueFilter {
                include_finished: true,
                limit: 1,
                ..live_filter()
            },
        )
        .await
        .unwrap();
        assert_eq!(bounded.len(), 1);
    }

    #[tokio::test]
    async fn end_unit_ends_only_a_row_still_in_the_given_status() {
        let pool = test_pool().await;
        let unit = enqueue(&pool, &queue_request(ORIGIN_VERIFY, 7, "/wt", &["x"]), 1)
            .await
            .unwrap();
        assert!(
            !end_unit(&pool, unit.id, STATUS_RUNNING, "r").await.unwrap(),
            "it is queued"
        );
        assert!(
            end_unit(&pool, unit.id, STATUS_QUEUED, "cancelled")
                .await
                .unwrap()
        );
        assert!(
            !end_unit(&pool, unit.id, STATUS_QUEUED, "again")
                .await
                .unwrap()
        );
        let state = get(&pool, unit.id).await.unwrap().unwrap();
        assert_eq!(state.status, STATUS_ERRORED);
        assert_eq!(state.output_tail.as_deref(), Some("cancelled"));
    }

    #[tokio::test]
    async fn a_ticket_lists_its_open_units_only() {
        let pool = test_pool().await;
        let a = enqueue(&pool, &queue_request(ORIGIN_VERIFY, 9, "/wt", &["a"]), 1)
            .await
            .unwrap();
        let b = enqueue(&pool, &queue_request(ORIGIN_VERIFY, 9, "/wt", &["b"]), 2)
            .await
            .unwrap();
        enqueue(&pool, &queue_request(ORIGIN_RUN, 9, "/wt", &["c"]), 3)
            .await
            .unwrap();
        end_unit(&pool, b.id, STATUS_QUEUED, "x").await.unwrap();
        assert_eq!(ticket_open_units(&pool, 9).await.unwrap(), vec![a.id]);
    }

    fn ctx() -> GateContext<'static> {
        GateContext {
            project_id: Some("alpha"),
            origin: ORIGIN_RUN,
            origin_id: Some(7),
            ordinal: None,
        }
    }

    async fn only_row(
        pool: &SqlitePool,
    ) -> (
        String,
        Option<i64>,
        i64,
        String,
        Option<String>,
        Option<String>,
    ) {
        sqlx::query_as(
            "SELECT status, exit_code, duration_ms, argv, output_tail, sha FROM verify_runs",
        )
        .fetch_one(pool)
        .await
        .unwrap()
    }

    #[tokio::test]
    async fn head_sha_reads_the_scratch_repository_whatever_git_dir_the_process_carries() {
        let dir = tempfile::tempdir().unwrap();
        let git = |args: &[&str]| {
            // The gate runs this suite from inside a git-driven environment: whatever GIT_* it
            // exports must not point these commands away from the scratch repository.
            let mut command = std::process::Command::new("git");
            command.args(args).current_dir(dir.path());
            for var in [
                "GIT_DIR",
                "GIT_WORK_TREE",
                "GIT_INDEX_FILE",
                "GIT_COMMON_DIR",
            ] {
                command.env_remove(var);
            }
            let output = command.output().unwrap();
            assert!(
                output.status.success(),
                "git {args:?}: {}",
                String::from_utf8_lossy(&output.stderr)
            );
        };
        git(&["init", "-q"]);
        git(&[
            "-c",
            "commit.gpgsign=false",
            "-c",
            "core.hooksPath=",
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@t",
            "commit",
            "-q",
            "--allow-empty",
            "-m",
            "x",
        ]);
        let sha = head_sha(dir.path()).await;
        assert_eq!(sha.map(|s| s.len()), Some(40));
    }

    #[tokio::test]
    async fn a_passing_gate_is_recorded_with_its_duration() {
        let pool = test_pool().await;
        let dir = tempfile::tempdir().unwrap();
        let outcome = timed_gate(
            Some(&pool),
            ctx(),
            dir.path(),
            dir.path(),
            r#"sh -c "exit 0""#,
            Duration::from_secs(30),
        )
        .await;
        assert!(matches!(outcome, GateOutcome::Passed));
        let (status, exit_code, duration_ms, argv, tail, _) = only_row(&pool).await;
        assert_eq!(status, STATUS_PASSED);
        assert_eq!(exit_code, Some(0));
        assert!(duration_ms >= 0);
        assert_eq!(argv, r#"sh -c "exit 0""#);
        assert_eq!(tail, None);
        let (origin, origin_id, scope, by): (String, Option<i64>, String, String) =
            sqlx::query_as("SELECT origin, origin_id, scope, requested_by FROM verify_runs")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!((origin.as_str(), origin_id), (ORIGIN_RUN, Some(7)));
        assert_eq!(
            (scope.as_str(), by.as_str()),
            (SCOPE_FULL, REQUESTED_BY_GATE)
        );
    }

    #[tokio::test]
    async fn a_failing_gate_records_its_exit_code_and_tail() {
        let pool = test_pool().await;
        let dir = tempfile::tempdir().unwrap();
        let outcome = timed_gate(
            Some(&pool),
            ctx(),
            dir.path(),
            dir.path(),
            r#"sh -c "echo boom; exit 3""#,
            Duration::from_secs(30),
        )
        .await;
        assert!(matches!(outcome, GateOutcome::Failed { exit_code: 3, .. }));
        let (status, exit_code, _, _, tail, _) = only_row(&pool).await;
        assert_eq!(status, STATUS_FAILED);
        assert_eq!(exit_code, Some(3));
        assert!(tail.unwrap().contains("boom"));
    }

    #[tokio::test]
    async fn an_errored_gate_is_recorded_as_errored() {
        let pool = test_pool().await;
        let dir = tempfile::tempdir().unwrap();
        let outcome = timed_gate(
            Some(&pool),
            ctx(),
            dir.path(),
            dir.path(),
            "nucleos-no-such-program-xyz",
            Duration::from_secs(5),
        )
        .await;
        assert!(matches!(outcome, GateOutcome::Errored { .. }));
        let (status, exit_code, _, _, tail, _) = only_row(&pool).await;
        assert_eq!(status, STATUS_ERRORED);
        assert_eq!(exit_code, None);
        assert!(
            tail.is_some(),
            "the reason is what makes an errored row readable"
        );
    }

    #[tokio::test]
    async fn without_a_pool_nothing_is_recorded_and_the_verdict_is_unchanged() {
        let dir = tempfile::tempdir().unwrap();
        let outcome = timed_gate(
            None,
            ctx(),
            dir.path(),
            dir.path(),
            r#"sh -c "exit 3""#,
            Duration::from_secs(30),
        )
        .await;
        assert!(matches!(outcome, GateOutcome::Failed { exit_code: 3, .. }));
    }

    #[tokio::test]
    async fn a_git_worktree_records_the_sha_it_measured() {
        let pool = test_pool().await;
        let dir = tempfile::tempdir().unwrap();
        let git = |args: &[&str]| {
            let ok = std::process::Command::new("git")
                .arg("-C")
                .arg(dir.path())
                .args(["-c", "user.name=t", "-c", "user.email=t@t"])
                .args(args)
                .status()
                .unwrap()
                .success();
            assert!(ok, "git {args:?}");
        };
        git(&["init", "-q"]);
        git(&["commit", "-q", "--allow-empty", "-m", "x"]);
        let head = String::from_utf8(
            std::process::Command::new("git")
                .arg("-C")
                .arg(dir.path())
                .args(["rev-parse", "HEAD"])
                .output()
                .unwrap()
                .stdout,
        )
        .unwrap();
        timed_gate(
            Some(&pool),
            ctx(),
            dir.path(),
            dir.path(),
            r#"sh -c "exit 0""#,
            Duration::from_secs(30),
        )
        .await;
        let (.., sha) = only_row(&pool).await;
        assert_eq!(sha.as_deref(), Some(head.trim()));
    }

    fn request(fingerprint: Option<&str>, priority: i64) -> Request {
        Request {
            project_id: Some("alpha".to_owned()),
            worktree: "/wt".to_owned(),
            scope: SCOPE_FULL.to_owned(),
            origin: ORIGIN_RUN.to_owned(),
            origin_id: Some(1),
            requested_by: "agent".to_owned(),
            group_name: Some("core".to_owned()),
            kind: Some("test".to_owned()),
            argv: vec!["cargo".to_owned(), "test".to_owned()],
            fingerprint: fingerprint.map(str::to_owned),
            priority,
            weight: 2,
            timeout_ms: 60_000,
        }
    }

    async fn row_count(pool: &SqlitePool) -> i64 {
        sqlx::query_scalar("SELECT COUNT(*) FROM verify_runs")
            .fetch_one(pool)
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn a_queued_request_is_claimed_once() {
        let pool = test_pool().await;
        let submitted = enqueue(&pool, &request(None, 1), 100).await.unwrap();
        assert!(!submitted.joined);
        let claimed = claim(&pool, submitted.id).await.unwrap().unwrap();
        assert_eq!(claimed.argv, vec!["cargo", "test"]);
        assert_eq!((claimed.weight, claimed.timeout_ms), (2, 60_000));
        assert!(claim(&pool, submitted.id).await.unwrap().is_none());
        let state = get(&pool, submitted.id).await.unwrap().unwrap();
        assert_eq!(state.status, STATUS_RUNNING);
    }

    #[tokio::test]
    async fn finishing_records_the_outcome() {
        let pool = test_pool().await;
        let id = enqueue(&pool, &request(None, 1), 100).await.unwrap().id;
        claim(&pool, id).await.unwrap().unwrap();
        finish(&pool, id, STATUS_PASSED, Some(0), 1234, Some("ok"))
            .await
            .unwrap();
        let state = get(&pool, id).await.unwrap().unwrap();
        assert_eq!(state.status, STATUS_PASSED);
        assert_eq!(state.exit_code, Some(0));
        assert_eq!(state.duration_ms, Some(1234));
        assert_eq!(state.output_tail.as_deref(), Some("ok"));
    }

    async fn stored_failed_tests(pool: &SqlitePool, id: i64) -> Option<serde_json::Value> {
        let stored: Option<String> =
            sqlx::query_scalar("SELECT failed_tests FROM verify_runs WHERE id = ?")
                .bind(id)
                .fetch_one(pool)
                .await
                .unwrap();
        stored.map(|json| serde_json::from_str(&json).unwrap())
    }

    #[tokio::test]
    async fn a_red_unit_that_named_no_test_stores_the_marker_and_reads_as_none() {
        let pool = test_pool().await;
        let id = enqueue(&pool, &queue_request(ORIGIN_VERIFY, 1, "/w", &["x"]), 100)
            .await
            .unwrap()
            .id;
        claim(&pool, id).await.unwrap().unwrap();
        finish(&pool, id, STATUS_FAILED, Some(1), 1, Some("error: clippy"))
            .await
            .unwrap();
        assert_eq!(
            stored_failed_tests(&pool, id).await,
            Some(serde_json::json!({ "tests": ["unnamed:core"], "files": [] }))
        );
        assert!(
            get(&pool, id)
                .await
                .unwrap()
                .unwrap()
                .failed_tests
                .is_none()
        );
        assert!(
            get_many(&pool, &[id]).await.unwrap()[&id]
                .failed_tests
                .is_none()
        );
    }

    #[tokio::test]
    async fn a_red_unit_keeps_the_ids_it_parsed() {
        let pool = test_pool().await;
        let id = enqueue(&pool, &request(None, 1), 100).await.unwrap().id;
        claim(&pool, id).await.unwrap().unwrap();
        let parsed = crate::verify::failures::Failures {
            tests: ["a::t".to_owned()].into(),
            files: Default::default(),
        };
        set_failed_tests(&pool, id, &parsed).await.unwrap();
        finish(&pool, id, STATUS_FAILED, Some(1), 1, None)
            .await
            .unwrap();
        let read = get(&pool, id).await.unwrap().unwrap().failed_tests;
        assert_eq!(read.unwrap().tests, parsed.tests);
    }

    #[tokio::test]
    async fn a_unit_that_is_not_red_stores_no_failed_tests() {
        let pool = test_pool().await;
        for (n, status) in [(1, STATUS_PASSED), (2, STATUS_ERRORED)] {
            let id = enqueue(&pool, &queue_request(ORIGIN_VERIFY, n, "/w", &["x"]), 100)
                .await
                .unwrap()
                .id;
            claim(&pool, id).await.unwrap().unwrap();
            finish(&pool, id, status, None, 1, None).await.unwrap();
            assert_eq!(stored_failed_tests(&pool, id).await, None, "{status}");
        }
    }

    #[tokio::test]
    async fn a_recorded_red_stores_the_marker() {
        let pool = test_pool().await;
        let mut row = Row {
            project_id: Some("alpha"),
            worktree: "/w",
            sha: None,
            scope: SCOPE_FULL,
            origin: ORIGIN_VERIFY,
            origin_id: Some(1),
            ordinal: None,
            requested_by: "agent",
            group_name: None,
            kind: Some("lint"),
            argv: "npm run lint",
            fingerprint: None,
            status: STATUS_FAILED,
            exit_code: Some(1),
            duration_ms: 1,
            started_at: "2026-11-22T02:00:00+00:00",
            finished_at: "2026-11-22T02:00:01+00:00",
            output_tail: None,
        };
        let red = record(&pool, &row).await.unwrap();
        assert_eq!(
            stored_failed_tests(&pool, red).await,
            Some(serde_json::json!({ "tests": ["unnamed:npm run lint"], "files": [] }))
        );
        row.status = STATUS_PASSED;
        let green = record(&pool, &row).await.unwrap();
        assert_eq!(stored_failed_tests(&pool, green).await, None);
    }

    #[tokio::test]
    async fn an_equal_request_joins_the_one_in_flight() {
        let pool = test_pool().await;
        let first = enqueue(&pool, &request(Some("fp"), 1), 100).await.unwrap();
        let second = enqueue(&pool, &request(Some("fp"), 1), 200).await.unwrap();
        assert!(!first.joined);
        assert!(second.joined);
        assert_eq!(first.id, second.id);
        assert_eq!(row_count(&pool).await, 1);
    }

    #[tokio::test]
    async fn a_recheck_never_joins_a_unit_in_flight() {
        let pool = test_pool().await;
        let first = enqueue(&pool, &request(Some("fp"), 1), 100).await.unwrap();
        let mut recheck = request(Some("fp"), 1);
        recheck.requested_by = REQUESTED_BY_FLAKE_CHECK.to_owned();
        let second = enqueue(&pool, &recheck, 101).await.unwrap();
        assert!(!second.joined);
        assert_ne!(first.id, second.id);
    }

    /// A committed git repository holding `core/a.rs` with `text`: two of them with the same text
    /// hold the same git tree, whatever their paths and commit ids.
    fn repo_holding(text: &str) -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        let git = |args: &[&str]| {
            let ok = std::process::Command::new("git")
                .arg("-C")
                .arg(dir.path())
                .args(["-c", "user.name=t", "-c", "user.email=t@t"])
                .args(args)
                .status()
                .unwrap()
                .success();
            assert!(ok, "git {args:?}");
        };
        git(&["init", "-q"]);
        std::fs::create_dir_all(dir.path().join("core")).unwrap();
        std::fs::write(dir.path().join("core/a.rs"), text).unwrap();
        git(&["add", "-A"]);
        git(&["commit", "-q", "-m", "init"]);
        dir
    }

    /// `request(Some("fp"), ..)` in `worktree`.
    fn request_in(worktree: &Path) -> Request {
        Request {
            worktree: worktree.to_string_lossy().into_owned(),
            ..request(Some("fp"), PRIORITY_INTERACTIVE)
        }
    }

    /// Enqueues an equal unit in `first` and starts it, so it is running, not queued.
    async fn running_in(pool: &SqlitePool, first: &Path) -> i64 {
        let id = enqueue(pool, &request_in(first), 100).await.unwrap().id;
        claim(pool, id).await.unwrap().unwrap();
        id
    }

    #[tokio::test]
    async fn an_equal_running_unit_of_another_worktree_is_joined() {
        let pool = test_pool().await;
        let one = repo_holding("fn a() {}\n");
        let two = repo_holding("fn a() {}\n");
        let running = running_in(&pool, one.path()).await;

        let second = enqueue(&pool, &request_in(two.path()), 200).await.unwrap();
        assert!(second.joined);
        assert_eq!(second.id, running);
        assert_eq!(row_count(&pool).await, 1);
    }

    #[tokio::test]
    async fn an_equal_unit_with_another_tree_id_is_not_joined() {
        let pool = test_pool().await;
        let one = repo_holding("fn a() {}\n");
        let two = repo_holding("fn a() { changed(); }\n");
        let running = running_in(&pool, one.path()).await;

        let second = enqueue(&pool, &request_in(two.path()), 200).await.unwrap();
        assert!(!second.joined);
        assert_ne!(second.id, running);
        assert_eq!(row_count(&pool).await, 2);
    }

    #[tokio::test]
    async fn a_postgate_request_never_joins_another_worktrees_unit() {
        let pool = test_pool().await;
        let one = repo_holding("fn a() {}\n");
        let two = repo_holding("fn a() {}\n");
        let running = running_in(&pool, one.path()).await;

        let mut postgate = request_in(two.path());
        postgate.requested_by = REQUESTED_BY_POSTGATE.to_owned();
        postgate.priority = PRIORITY_POSTGATE;
        let second = enqueue(&pool, &postgate, 200).await.unwrap();
        assert!(!second.joined);
        assert_ne!(second.id, running);
        assert_eq!(row_count(&pool).await, 2);
    }

    #[tokio::test]
    async fn a_probe_or_recheck_never_joins_another_worktree() {
        let pool = test_pool().await;
        let one = repo_holding("fn a() {}\n");
        let two = repo_holding("fn a() {}\n");
        let running = running_in(&pool, one.path()).await;

        for requested_by in [
            REQUESTED_BY_PROBE,
            REQUESTED_BY_FLAKE_CHECK,
            REQUESTED_BY_BISECT,
        ] {
            let mut rerun = request_in(two.path());
            rerun.requested_by = requested_by.to_owned();
            let second = enqueue(&pool, &rerun, 200).await.unwrap();
            assert!(!second.joined, "{requested_by} joined");
            assert_ne!(second.id, running, "{requested_by} joined");
        }
    }

    #[tokio::test]
    async fn joining_raises_the_priority_of_a_queued_row() {
        let pool = test_pool().await;
        let first = enqueue(&pool, &request(Some("fp"), 1), 100).await.unwrap();
        enqueue(&pool, &request(Some("fp"), PRIORITY_INTERACTIVE), 200)
            .await
            .unwrap();
        let priority: i64 = sqlx::query_scalar("SELECT priority FROM verify_runs WHERE id = ?")
            .bind(first.id)
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(priority, PRIORITY_INTERACTIVE);
    }

    #[tokio::test]
    async fn a_request_without_a_fingerprint_never_joins() {
        let pool = test_pool().await;
        let first = enqueue(&pool, &request(None, 1), 100).await.unwrap();
        let second = enqueue(&pool, &request(None, 1), 200).await.unwrap();
        assert!(!second.joined);
        assert_ne!(first.id, second.id);
        assert_eq!(row_count(&pool).await, 2);
    }

    #[tokio::test]
    async fn a_different_fingerprint_does_not_join() {
        let pool = test_pool().await;
        let first = enqueue(&pool, &request(Some("a"), 1), 100).await.unwrap();
        let second = enqueue(&pool, &request(Some("b"), 1), 200).await.unwrap();
        assert!(!second.joined);
        assert_ne!(first.id, second.id);
    }

    #[tokio::test]
    async fn a_finished_row_is_not_joined() {
        let pool = test_pool().await;
        let first = enqueue(&pool, &request(Some("fp"), 1), 100).await.unwrap();
        claim(&pool, first.id).await.unwrap().unwrap();
        finish(&pool, first.id, STATUS_PASSED, Some(0), 5, None)
            .await
            .unwrap();
        let second = enqueue(&pool, &request(Some("fp"), 1), 200).await.unwrap();
        assert!(!second.joined);
        assert_ne!(first.id, second.id);
    }

    #[tokio::test]
    async fn each_requeue_of_a_unit_leaves_one_transition_with_its_cause() {
        let pool = test_pool().await;
        let id = enqueue(&pool, &request(None, 1), 100).await.unwrap().id;
        claim(&pool, id).await.unwrap().unwrap();
        assert!(requeue_queue_timeout(&pool, id).await.unwrap());
        // No longer running: nothing moves, so nothing is recorded.
        assert!(!requeue_queue_timeout(&pool, id).await.unwrap());
        claim(&pool, id).await.unwrap().unwrap();
        assert!(requeue_infra(&pool, id).await.unwrap());
        claim(&pool, id).await.unwrap().unwrap();
        requeue_interrupted(&pool).await.unwrap();
        let causes: Vec<_> = crate::transition::list_since(&pool, 0, 20)
            .await
            .unwrap()
            .into_iter()
            .filter(|t| t.from_state.as_deref() == Some("running") && t.to_state == "queued")
            .map(|t| (t.entity_kind, t.entity_id, t.cause))
            .collect();
        let requeue = |cause: &str| ("verify_run".to_string(), id.to_string(), cause.to_string());
        assert_eq!(
            causes,
            [requeue("exit_75"), requeue("infra"), requeue("interrupted")]
        );
    }

    #[tokio::test]
    async fn queued_omits_paused_projects() {
        let pool = test_pool().await;
        let id = enqueue(&pool, &request(None, 1), 100).await.unwrap().id;
        let project = "alpha";
        assert_eq!(queued(&pool).await.unwrap().len(), 1);

        crate::governance::project_pause::set_paused(&pool, project, None)
            .await
            .unwrap();
        assert!(queued(&pool).await.unwrap().is_empty());
        assert_eq!(get(&pool, id).await.unwrap().unwrap().status, STATUS_QUEUED);

        crate::governance::project_pause::clear_paused(&pool, project)
            .await
            .unwrap();
        assert_eq!(queued(&pool).await.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn requeue_paused_spends_no_interruption() {
        let pool = test_pool().await;
        let id = enqueue(&pool, &request(None, 1), 100).await.unwrap().id;
        claim(&pool, id).await.unwrap().unwrap();
        assert!(requeue_paused(&pool, id).await.unwrap());
        let state = get(&pool, id).await.unwrap().unwrap();
        assert_eq!(state.status, STATUS_QUEUED);
        assert_eq!(state.interruptions, 0);
        // No longer running: nothing moves.
        assert!(!requeue_paused(&pool, id).await.unwrap());
    }

    #[tokio::test]
    async fn a_restart_requeues_running_rows() {
        let pool = test_pool().await;
        let id = enqueue(&pool, &request(None, 1), 100).await.unwrap().id;
        claim(&pool, id).await.unwrap().unwrap();
        assert_eq!(requeue_interrupted(&pool).await.unwrap(), (1, 0));
        let state = get(&pool, id).await.unwrap().unwrap();
        assert_eq!(state.status, STATUS_QUEUED);
        assert_eq!(state.interruptions, 1);
        let started: Option<String> =
            sqlx::query_scalar("SELECT started_at FROM verify_runs WHERE id = ?")
                .bind(id)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(started, None);
    }

    #[tokio::test]
    async fn a_row_interrupted_three_times_gives_up() {
        let pool = test_pool().await;
        let id = enqueue(&pool, &request(None, 1), 100).await.unwrap().id;
        for cycle in 1..=MAX_INTERRUPTIONS {
            claim(&pool, id).await.unwrap().unwrap();
            let counts = requeue_interrupted(&pool).await.unwrap();
            if cycle < MAX_INTERRUPTIONS {
                assert_eq!(counts, (1, 0));
            } else {
                assert_eq!(counts, (0, 1));
            }
        }
        let state = get(&pool, id).await.unwrap().unwrap();
        assert_eq!(state.status, STATUS_ERRORED);
        assert_eq!(
            state.output_tail.as_deref(),
            Some("interrupted by daemon restarts 3 times")
        );
    }

    #[tokio::test]
    async fn the_gate_log_is_not_in_the_queue() {
        let pool = test_pool().await;
        let row = Row {
            project_id: Some("alpha"),
            worktree: "/wt",
            sha: None,
            scope: SCOPE_FULL,
            origin: ORIGIN_RUN,
            origin_id: Some(1),
            ordinal: None,
            requested_by: REQUESTED_BY_GATE,
            group_name: None,
            kind: None,
            argv: "x",
            fingerprint: None,
            status: STATUS_PASSED,
            exit_code: Some(0),
            duration_ms: 1,
            started_at: "2026-01-01T00:00:00Z",
            finished_at: "2026-01-01T00:00:01Z",
            output_tail: None,
        };
        record(&pool, &row).await.unwrap();
        assert!(queued(&pool).await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn the_rebuild_keeps_existing_rows() {
        let pool = crate::testdb::pool_migrated_through(166).await;
        sqlx::query(
            "INSERT INTO verify_runs (id, project_id, worktree, sha, scope, origin, origin_id, \
             ordinal, requested_by, argv, status, exit_code, duration_ms, started_at, finished_at, \
             output_tail) VALUES (7, 'alpha', '/wt', 'abc', 'full', 'run', 3, 2, 'gate', 'make', \
             'failed', 1, 99, '2026-01-01T00:00:00Z', '2026-01-01T00:00:01Z', 'boom')",
        )
        .execute(&pool)
        .await
        .unwrap();
        crate::testdb::apply_migrations_after(&pool, 166).await;
        let row: (
            String,
            String,
            Option<i64>,
            Option<i64>,
            String,
            String,
            i64,
            String,
        ) = sqlx::query_as(
            "SELECT status, argv, exit_code, duration_ms, started_at, finished_at, \
                 interruptions, output_tail FROM verify_runs WHERE id = 7",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(
            row,
            (
                "failed".to_owned(),
                "make".to_owned(),
                Some(1),
                Some(99),
                "2026-01-01T00:00:00Z".to_owned(),
                "2026-01-01T00:00:01Z".to_owned(),
                0,
                "boom".to_owned()
            )
        );
    }

    #[tokio::test]
    async fn cancel_queued_errors_only_this_origins_queued_rows() {
        let pool = test_pool().await;
        let mine = |origin_id: i64, argv: &str| {
            let mut r = request(None, 1);
            r.origin = ORIGIN_VERIFY.to_owned();
            r.origin_id = Some(origin_id);
            r.argv = vec![argv.to_owned()];
            r
        };
        let queued_a = enqueue(&pool, &mine(5, "a"), 100).await.unwrap().id;
        let queued_b = enqueue(&pool, &mine(5, "b"), 100).await.unwrap().id;
        let running = enqueue(&pool, &mine(5, "c"), 100).await.unwrap().id;
        claim(&pool, running).await.unwrap().unwrap();
        let finished = enqueue(&pool, &mine(5, "d"), 100).await.unwrap().id;
        claim(&pool, finished).await.unwrap().unwrap();
        finish(&pool, finished, STATUS_PASSED, Some(0), 1, Some("ok"))
            .await
            .unwrap();
        let other_ticket = enqueue(&pool, &mine(6, "e"), 100).await.unwrap().id;
        let mut a_run = request(None, 1);
        a_run.argv = vec!["f".to_owned()];
        a_run.origin_id = Some(5);
        let other_origin = enqueue(&pool, &a_run, 100).await.unwrap().id;

        let cancelled = cancel_queued(
            &pool,
            ORIGIN_VERIFY,
            5,
            "cancelled: the full gate took over",
        )
        .await
        .unwrap();

        assert_eq!(cancelled, 2);
        for id in [queued_a, queued_b] {
            let state = get(&pool, id).await.unwrap().unwrap();
            assert_eq!(state.status, STATUS_ERRORED);
            assert_eq!(
                state.output_tail.as_deref(),
                Some("cancelled: the full gate took over")
            );
            let finished_at: Option<String> =
                sqlx::query_scalar("SELECT finished_at FROM verify_runs WHERE id = ?")
                    .bind(id)
                    .fetch_one(&pool)
                    .await
                    .unwrap();
            assert!(finished_at.is_some(), "a cancelled row is terminal");
        }
        let status_of = |id: i64| {
            let pool = pool.clone();
            async move { get(&pool, id).await.unwrap().unwrap().status }
        };
        assert_eq!(status_of(running).await, STATUS_RUNNING);
        assert_eq!(status_of(finished).await, STATUS_PASSED);
        assert_eq!(status_of(other_ticket).await, STATUS_QUEUED);
        assert_eq!(status_of(other_origin).await, STATUS_QUEUED);
    }

    async fn seed_owner_run(pool: &SqlitePool, status: &str) -> i64 {
        sqlx::query(
            "INSERT INTO runs (project_id, cwd, prompt, status, mode, created_at) \
             VALUES ('proj', '/wt', 'p', ?, 'worktree', '2026-11-03T00:00:00Z')",
        )
        .bind(status)
        .execute(pool)
        .await
        .unwrap()
        .last_insert_rowid()
    }

    async fn seed_ticket_unit(pool: &SqlitePool, caller: &str, argv: &str) -> (i64, i64) {
        let ticket = sqlx::query(
            "INSERT INTO verify_requests (project_id, worktree, kind, scope, priority, caller, \
             created_at) VALUES ('proj', 'w', 'test', 'own', 0, ?, '2026-11-03T00:00:00Z')",
        )
        .bind(caller)
        .execute(pool)
        .await
        .unwrap()
        .last_insert_rowid();
        let mut r = request(None, 1);
        r.origin = ORIGIN_VERIFY.to_owned();
        r.origin_id = Some(ticket);
        r.argv = vec![argv.to_owned()];
        let unit = enqueue(pool, &r, 100).await.unwrap().id;
        (ticket, unit)
    }

    #[tokio::test]
    async fn a_ticket_queued_since_is_its_oldest_unit_enqueue_time() {
        let pool = test_pool().await;
        for (origin_id, at) in [(7, 150), (7, 100), (8, 50)] {
            let mut r = request(None, 1);
            r.origin = ORIGIN_VERIFY.to_owned();
            r.origin_id = Some(origin_id);
            enqueue(&pool, &r, at).await.unwrap();
        }
        assert_eq!(ticket_queued_since(&pool, 7).await.unwrap(), Some(100));
        assert_eq!(ticket_queued_since(&pool, 8).await.unwrap(), Some(50));
        assert_eq!(ticket_queued_since(&pool, 99).await.unwrap(), None);
    }

    #[tokio::test]
    async fn a_queued_unit_of_an_ended_or_missing_run_fails_fast_with_a_reason() {
        let pool = test_pool().await;
        let ended = seed_owner_run(&pool, "failed").await;
        let live = seed_owner_run(&pool, "running").await;
        let woken = seed_owner_run(&pool, "completed").await;
        sqlx::query("UPDATE runs SET session_id = 's' WHERE id = ?")
            .bind(woken)
            .execute(&pool)
            .await
            .unwrap();
        let (t_ended, u_ended) = seed_ticket_unit(&pool, &format!("run:{ended}"), "a").await;
        let (_, u_live) = seed_ticket_unit(&pool, &format!("run:{live}"), "b").await;
        let (_, u_gone) = seed_ticket_unit(&pool, "run:99999", "c").await;
        let (_, u_owner) = seed_ticket_unit(&pool, "owner", "d").await;
        let (t_woken, u_woken) = seed_ticket_unit(&pool, &format!("run:{woken}"), "e").await;
        sqlx::query(
            "INSERT INTO verify_wakes (ticket_id, run_id, root_run_id, state, created_at) \
             VALUES (?, ?, ?, 'pending', '2026-11-03T00:00:00Z')",
        )
        .bind(t_woken)
        .bind(woken)
        .bind(woken)
        .execute(&pool)
        .await
        .unwrap();

        let orphaned = cancel_orphaned_queued(&pool).await.unwrap();

        let mut got: Vec<(i64, i64)> = orphaned.clone();
        got.sort_unstable();
        assert_eq!(
            got.len(),
            2,
            "only the ended and the missing run: {orphaned:?}"
        );
        // (seeded worktree 'w' is relative, so the worktree sweep leaves it alone)
        assert!(got.contains(&(u_ended, t_ended)));
        let state = get(&pool, u_ended).await.unwrap().unwrap();
        assert_eq!(state.status, STATUS_ERRORED);
        let tail = state.output_tail.unwrap();
        assert!(
            tail.contains("orphaned") && tail.contains(&format!("run {ended}")),
            "{tail}"
        );
        assert_eq!(
            get(&pool, u_gone).await.unwrap().unwrap().status,
            STATUS_ERRORED
        );
        for id in [u_live, u_owner, u_woken] {
            assert_eq!(get(&pool, id).await.unwrap().unwrap().status, STATUS_QUEUED);
        }
    }

    async fn seed_wake(pool: &SqlitePool, ticket: i64, run: i64, state: &str) {
        sqlx::query(
            "INSERT INTO verify_wakes (ticket_id, run_id, root_run_id, state, created_at) \
             VALUES (?, ?, ?, ?, '2026-11-03T00:00:00Z')",
        )
        .bind(ticket)
        .bind(run)
        .bind(run)
        .bind(state)
        .execute(pool)
        .await
        .unwrap();
    }

    async fn wake_state(pool: &SqlitePool, ticket: i64) -> String {
        sqlx::query_scalar("SELECT state FROM verify_wakes WHERE ticket_id = ?")
            .bind(ticket)
            .fetch_one(pool)
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn a_completed_run_that_can_no_longer_be_woken_loses_its_units_and_its_wake() {
        let pool = test_pool().await;
        let capped = seed_owner_run(&pool, "completed").await;
        let no_session = seed_owner_run(&pool, "completed").await;
        let ended = seed_owner_run(&pool, "cancelled").await;
        sqlx::query("UPDATE runs SET session_id = 's' WHERE id IN (?, ?)")
            .bind(capped)
            .bind(ended)
            .execute(&pool)
            .await
            .unwrap();
        let mut cases = Vec::new();
        for run in [capped, no_session, ended] {
            let (ticket, unit) = seed_ticket_unit(&pool, &format!("run:{run}"), "x").await;
            seed_wake(&pool, ticket, run, "pending").await;
            cases.push((ticket, unit));
        }
        // The lineage of `capped` already spent its wakes.
        for n in 0..crate::execution::runs::verify_wake::WAKES_PER_LINEAGE {
            seed_wake(&pool, 9000 + n, capped, "delivered").await;
        }

        let orphaned = cancel_orphaned_queued(&pool).await.unwrap();

        assert_eq!(orphaned.len(), 3, "{orphaned:?}");
        for (ticket, unit) in cases {
            assert_eq!(
                get(&pool, unit).await.unwrap().unwrap().status,
                STATUS_ERRORED
            );
            assert_eq!(wake_state(&pool, ticket).await, "refused");
        }
    }

    #[tokio::test]
    async fn a_completed_run_with_a_live_wake_keeps_its_units_and_its_wake() {
        let pool = test_pool().await;
        let run = seed_owner_run(&pool, "completed").await;
        sqlx::query("UPDATE runs SET session_id = 's' WHERE id = ?")
            .bind(run)
            .execute(&pool)
            .await
            .unwrap();
        let (ticket, unit) = seed_ticket_unit(&pool, &format!("run:{run}"), "x").await;
        seed_wake(&pool, ticket, run, "pending").await;
        // A completed run with no wake row at all is left to its reader.
        let bare = seed_owner_run(&pool, "completed").await;
        let (_, bare_unit) = seed_ticket_unit(&pool, &format!("run:{bare}"), "y").await;

        let orphaned = cancel_orphaned_queued(&pool).await.unwrap();

        assert!(orphaned.is_empty(), "{orphaned:?}");
        for id in [unit, bare_unit] {
            assert_eq!(get(&pool, id).await.unwrap().unwrap().status, STATUS_QUEUED);
        }
        assert_eq!(wake_state(&pool, ticket).await, "pending");
    }

    async fn seed_ticket_unit_in(pool: &SqlitePool, worktree: &str, argv: &str) -> (i64, i64) {
        let (ticket, unit) = seed_ticket_unit(pool, "tree-x", argv).await;
        sqlx::query("UPDATE verify_requests SET worktree = ? WHERE id = ?")
            .bind(worktree)
            .bind(ticket)
            .execute(pool)
            .await
            .unwrap();
        (ticket, unit)
    }

    #[tokio::test]
    async fn a_queued_unit_whose_worktree_is_gone_is_ended_unless_woken_or_still_there() {
        let pool = test_pool().await;
        let here = std::env::temp_dir();
        let gone = here.join("nucleos-orphan-worktree-that-does-not-exist");
        let (t_gone, u_gone) = seed_ticket_unit_in(&pool, gone.to_str().unwrap(), "a").await;
        let (_, u_here) = seed_ticket_unit_in(&pool, here.to_str().unwrap(), "b").await;
        let (_, u_rel) = seed_ticket_unit_in(&pool, "relative/path", "c").await;
        let (t_woken, u_woken) = seed_ticket_unit_in(&pool, gone.to_str().unwrap(), "d").await;
        sqlx::query(
            "INSERT INTO verify_wakes (ticket_id, run_id, root_run_id, state, created_at) \
             VALUES (?, 1, 1, 'pending', '2026-11-03T00:00:00Z')",
        )
        .bind(t_woken)
        .execute(&pool)
        .await
        .unwrap();

        let ended = cancel_orphaned_queued(&pool).await.unwrap();

        assert_eq!(ended, vec![(u_gone, t_gone)]);
        let state = get(&pool, u_gone).await.unwrap().unwrap();
        assert_eq!(state.status, STATUS_ERRORED);
        assert!(state.output_tail.unwrap().contains("no longer exists"));
        for id in [u_here, u_rel, u_woken] {
            assert_eq!(get(&pool, id).await.unwrap().unwrap().status, STATUS_QUEUED);
        }
    }

    #[tokio::test]
    async fn queue_depth_counts_queued_by_priority_oldest_age_and_running() {
        let pool = test_pool().await;
        let mut a = request(None, 2);
        a.argv = vec!["a".into()];
        let mut b = request(None, 0);
        b.argv = vec!["b".into()];
        let mut c = request(None, 0);
        c.argv = vec!["c".into()];
        enqueue(&pool, &a, 1_000).await.unwrap();
        enqueue(&pool, &b, 5_000).await.unwrap();
        let running = enqueue(&pool, &c, 6_000).await.unwrap().id;
        sqlx::query("UPDATE verify_runs SET status = 'running' WHERE id = ?")
            .bind(running)
            .execute(&pool)
            .await
            .unwrap();

        let depth = queue_depth(&pool, 11_000).await.unwrap();

        assert_eq!(depth.queued_by_priority, vec![(0, 1), (2, 1)]);
        assert_eq!(depth.queued, 2);
        assert_eq!(depth.oldest_queued_age_secs, Some(10));
        assert_eq!(depth.running, 1);
        let empty = queue_depth(&test_pool().await, 1).await.unwrap();
        assert_eq!(empty.oldest_queued_age_secs, None);
    }

    /// The executor sweeps every 500 ms and after every submit; with nothing to end it must stay
    /// a read, or each pass queues for the single write lock behind any long writer.
    #[tokio::test]
    async fn an_idle_orphan_sweep_takes_no_write_lock() {
        use sqlx::Executor;
        let pool = crate::testdb::fresh_shared_pool().await;
        let mut holder = pool.acquire().await.unwrap();
        holder.execute("BEGIN IMMEDIATE").await.unwrap();
        holder
            .execute(
                "INSERT INTO runs (project_id, cwd, prompt, status, mode, created_at) \
                 VALUES ('proj', '/wt', 'p', 'running', 'worktree', '2026-11-03T00:00:00Z')",
            )
            .await
            .unwrap();

        let started = std::time::Instant::now();
        let swept = tokio::time::timeout(
            std::time::Duration::from_secs(30),
            cancel_orphaned_queued(&pool),
        )
        .await
        .expect("the idle sweep waited for the write lock");

        assert!(swept.unwrap().is_empty());
        // Half the deadline: a write would sit on the lock until the deadline (or fail), a read would not.
        assert!(started.elapsed() < std::time::Duration::from_secs(15));
        holder.execute("ROLLBACK").await.unwrap();
    }

    async fn queue_in(pool: &SqlitePool, worktree: &str, priority: i64, at_ms: i64) -> i64 {
        let mut r = request(None, priority);
        r.worktree = worktree.to_owned();
        enqueue(pool, &r, at_ms).await.unwrap().id
    }

    #[tokio::test]
    async fn expire_vanished_worktrees_ends_only_queued_rows_of_missing_paths() {
        let pool = test_pool().await;
        let live = std::env::temp_dir();
        let live = live.to_str().unwrap();
        let gone_dir = std::env::temp_dir().join("nucleos-verify-queue-gone-4801");
        let _ = std::fs::remove_dir_all(&gone_dir);
        let gone = gone_dir.to_str().unwrap();

        let q_live = queue_in(&pool, live, 2, 100).await;
        let q_gone = queue_in(&pool, gone, 2, 100).await;
        let q_relative = queue_in(&pool, "relative/wt", 2, 100).await;
        let running = queue_in(&pool, gone, 2, 100).await;
        claim(&pool, running).await.unwrap().unwrap();

        let ended = expire_vanished_worktrees(&pool).await.unwrap();

        assert_eq!(ended, vec![q_gone]);
        let state = get(&pool, q_gone).await.unwrap().unwrap();
        assert_eq!(state.status, STATUS_ERRORED);
        assert!(state.output_tail.unwrap().contains("expired"));
        for id in [q_live, q_relative] {
            assert_eq!(get(&pool, id).await.unwrap().unwrap().status, STATUS_QUEUED);
        }
        assert_eq!(
            get(&pool, running).await.unwrap().unwrap().status,
            STATUS_RUNNING,
            "a running row is never touched"
        );
    }

    #[tokio::test]
    async fn expire_vanished_worktrees_is_idempotent() {
        let pool = test_pool().await;
        let gone = std::env::temp_dir().join("nucleos-verify-queue-gone-4802");
        let _ = std::fs::remove_dir_all(&gone);
        queue_in(&pool, gone.to_str().unwrap(), 2, 100).await;

        assert_eq!(expire_vanished_worktrees(&pool).await.unwrap().len(), 1);
        assert!(expire_vanished_worktrees(&pool).await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn queue_depth_counts_by_priority_and_reports_the_oldest_age() {
        let pool = test_pool().await;
        assert_eq!(
            queue_depth(&pool, 5_000)
                .await
                .unwrap()
                .oldest_queued_age_secs,
            None
        );
        queue_in(&pool, "/a", 0, 1_000).await;
        queue_in(&pool, "/b", 2, 2_000).await;
        queue_in(&pool, "/c", 2, 3_000).await;

        let depth = queue_depth(&pool, 5_000).await.unwrap();

        assert_eq!(depth.queued, 3);
        assert_eq!(depth.queued_by_priority, vec![(0, 1), (2, 2)]);
        assert_eq!(depth.oldest_queued_age_secs, Some(4));
    }

    #[test]
    fn tail_keeps_the_end_and_respects_char_boundaries() {
        let long = format!("{}fim", "é".repeat(OUTPUT_TAIL_CHARS));
        let t = tail(&long);
        assert_eq!(t.chars().count(), OUTPUT_TAIL_CHARS);
        assert!(t.ends_with("fim"));
        assert_eq!(tail("curto"), "curto");
    }
}
