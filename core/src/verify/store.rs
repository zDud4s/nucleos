//! Storage for the `verify` tool: the ticket (`verify_requests`) and the green-unit cache
//! (`verify_cache`).
//!
//! A request keeps what was asked and what the planner decided; the live state of each unit stays
//! in `verify_runs` and is read by `run_id`, so the ticket's status is derived and never stored.
//! The cache only ever holds green rows, which is what makes a hit safe to reuse.

use serde::{Deserialize, Serialize};
use sqlx::{Row as _, SqlitePool};

use crate::tree_job::is_infra_findings;
use crate::verify::runs as verify_runs;

/// Closes the tail of an `errored` row that measured nothing about the code (broker exit 75/76):
/// the unit's "not measured" state. The row stays `errored`, so every existing reader counts it as
/// neither a pass nor a red, and `prior_run` and the replay cache never reuse it.
pub const NOT_MEASURED_MARK: &str = "[not measured:";

/// `tail` with the not-measured mark and `reason` appended (at the end: a row keeps only the last
/// characters of its tail).
pub fn with_not_measured_mark(tail: &str, reason: &str) -> String {
    let mark = format!("{NOT_MEASURED_MARK} {reason}; retry later]");
    if tail.is_empty() {
        mark
    } else {
        format!("{tail}\n{mark}")
    }
}

/// True when a unit with this `status` and `output_tail` is "not measured": an infrastructure
/// result (broker exit 75/76), distinct from `passed` and `failed`. Never true for a pass or a red.
pub fn is_not_measured(status: &str, output_tail: Option<&str>) -> bool {
    status == verify_runs::STATUS_ERRORED
        && output_tail.is_some_and(|tail| tail.contains(NOT_MEASURED_MARK))
}

/// One unit of a plan, as the ticket keeps it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PlannedUnit {
    /// `None` is the project's `gate_command`.
    pub group: Option<String>,
    /// Empty when `skipped` is `Some`.
    pub argv: Vec<String>,
    /// "paths: a, b" | "full sweep: x" | "unclaimed paths" | "gate_command".
    pub why: String,
    pub fingerprint: Option<String>,
    pub cacheable: bool,
    /// The `verify_runs` row: queued or joined, or the `skipped_cached` record.
    pub run_id: Option<i64>,
    /// The `verify_runs` row whose green is reused.
    pub cached_from: Option<i64>,
    /// Why the unit will not run at all.
    pub skipped: Option<String>,
}

pub struct NewRequest<'a> {
    pub project_id: &'a str,
    pub worktree: &'a str,
    pub kind: &'a str,
    pub scope: &'a str,
    pub base: Option<&'a str>,
    pub priority: i64,
    pub caller: &'a str,
    pub note: Option<&'a str>,
    pub unclaimed: &'a [String],
}

#[derive(Debug, Clone, PartialEq)]
pub struct RequestRow {
    pub id: i64,
    pub project_id: String,
    pub worktree: String,
    pub kind: String,
    pub scope: String,
    pub base: Option<String>,
    pub priority: i64,
    pub caller: String,
    pub note: Option<String>,
    pub unclaimed: Vec<String>,
    pub plan: Vec<PlannedUnit>,
    pub created_at: String,
    /// The `task_claims.id` this ticket red units were classified as inheriting (final only).
    pub inherited_task_ids: Vec<i64>,
    /// The draft or final per-unit classification, as JSON; `None` until first computed.
    pub classification: Option<String>,
    /// How the master proof this ticket started ended, as JSON.
    pub probe_outcome: Option<String>,
}

pub struct CacheKey<'a> {
    pub project_id: &'a str,
    pub group: &'a str,
    pub kind: &'a str,
    pub argv: &'a [String],
    pub fingerprint: &'a str,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CacheHit {
    pub run_id: i64,
    pub duration_ms: Option<i64>,
}

pub const DAY_MS: i64 = 86_400_000;

/// The argv as `verify_runs.argv` stores it; the same encoding `verify_runs::enqueue` uses, so a
/// cache key and a queued row compare equal.
pub fn argv_json(argv: &[String]) -> String {
    serde_json::to_string(argv).unwrap_or_else(|_| "[]".into())
}

/// Oldest `created_ms` still fresh. Saturating so a huge `cache_days` cannot overflow.
fn cutoff_ms(now_ms: i64, max_age_days: u64) -> i64 {
    let age = i64::try_from(max_age_days)
        .unwrap_or(i64::MAX)
        .saturating_mul(DAY_MS);
    now_ms.saturating_sub(age)
}

pub async fn insert_request(pool: &SqlitePool, request: &NewRequest<'_>) -> sqlx::Result<i64> {
    let unclaimed = serde_json::to_string(request.unclaimed).unwrap_or_else(|_| "[]".into());
    let id = sqlx::query(
        "INSERT INTO verify_requests (project_id, worktree, kind, scope, base, priority, caller, \
         note, unclaimed, created_at, plan) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, '[]')",
    )
    .bind(request.project_id)
    .bind(request.worktree)
    .bind(request.kind)
    .bind(request.scope)
    .bind(request.base)
    .bind(request.priority)
    .bind(request.caller)
    .bind(request.note)
    .bind(unclaimed)
    .bind(chrono::Utc::now().to_rfc3339())
    .execute(pool)
    .await?
    .last_insert_rowid();
    Ok(id)
}

pub async fn set_plan(pool: &SqlitePool, id: i64, plan: &[PlannedUnit]) -> sqlx::Result<()> {
    let plan = serde_json::to_string(plan).unwrap_or_else(|_| "[]".into());
    sqlx::query("UPDATE verify_requests SET plan = ? WHERE id = ?")
        .bind(plan)
        .bind(id)
        .execute(pool)
        .await?;
    Ok(())
}

pub async fn get_request(pool: &SqlitePool, id: i64) -> sqlx::Result<Option<RequestRow>> {
    let Some(row) = sqlx::query(
        "SELECT id, project_id, worktree, kind, scope, base, priority, caller, note, unclaimed, \
         plan, created_at, inherited_task_ids, classification, probe_outcome \
         FROM verify_requests WHERE id = ?",
    )
    .bind(id)
    .fetch_optional(pool)
    .await?
    else {
        return Ok(None);
    };
    let id: i64 = row.try_get("id")?;
    let unclaimed: String = row.try_get("unclaimed")?;
    let plan: String = row.try_get("plan")?;
    let inherited: String = row.try_get("inherited_task_ids")?;
    Ok(Some(RequestRow {
        id,
        project_id: row.try_get("project_id")?,
        worktree: row.try_get("worktree")?,
        kind: row.try_get("kind")?,
        scope: row.try_get("scope")?,
        base: row.try_get("base")?,
        priority: row.try_get("priority")?,
        caller: row.try_get("caller")?,
        note: row.try_get("note")?,
        // A column that does not parse is an empty list rather than a ticket nobody can read.
        unclaimed: lenient_list(&unclaimed, id, "unclaimed"),
        plan: lenient_list(&plan, id, "plan"),
        created_at: row.try_get("created_at")?,
        inherited_task_ids: lenient_list(&inherited, id, "inherited_task_ids"),
        classification: row.try_get("classification")?,
        probe_outcome: row.try_get("probe_outcome")?,
    }))
}

/// A JSON column read as a list. One that does not parse is an empty list rather than a ticket
/// nobody can read, but the loss is logged so a corrupt column does not go unseen.
fn lenient_list<T: serde::de::DeserializeOwned + Default>(text: &str, id: i64, column: &str) -> T {
    serde_json::from_str(text).unwrap_or_else(|error| {
        tracing::warn!(request_id = id, column, %error, "a verify ticket column did not parse; read as empty");
        T::default()
    })
}

/// Stores the final classification and the incidents it inherited (the close notice joins on them).
pub async fn set_classification(
    pool: &SqlitePool,
    id: i64,
    json: &str,
    inherited: &[i64],
) -> sqlx::Result<()> {
    let inherited = serde_json::to_string(inherited).unwrap_or_else(|_| "[]".into());
    sqlx::query(
        "UPDATE verify_requests SET classification = ?, inherited_task_ids = ? WHERE id = ?",
    )
    .bind(json)
    .bind(inherited)
    .bind(id)
    .execute(pool)
    .await?;
    Ok(())
}

/// Stores a draft classification; it never claims an incident. Writers race (a poll and a reader),
/// so `reprobes` is merged with max inside the one UPDATE: a stale writer cannot reset it.
pub async fn set_classification_draft(pool: &SqlitePool, id: i64, json: &str) -> sqlx::Result<()> {
    sqlx::query(
        "UPDATE verify_requests SET classification = CASE \
           WHEN json_valid(?1) AND json_valid(classification) \
             AND json_type(classification, '$.reprobes') = 'integer' \
             AND json_extract(classification, '$.reprobes') > COALESCE(json_extract(?1, '$.reprobes'), 0) \
           THEN json_set(?1, '$.reprobes', json_extract(classification, '$.reprobes')) \
           ELSE ?1 END \
         WHERE id = ?2",
    )
    .bind(json)
        .bind(id)
        .execute(pool)
        .await?;
    Ok(())
}

/// Stores how the master proof this ticket started ended.
pub async fn set_probe_outcome(pool: &SqlitePool, id: i64, json: &str) -> sqlx::Result<()> {
    sqlx::query("UPDATE verify_requests SET probe_outcome = ? WHERE id = ?")
        .bind(json)
        .bind(id)
        .execute(pool)
        .await?;
    Ok(())
}

/// Records the tree a request measured. Write-once: a request that already holds one keeps it,
/// and the caller learns that by `false`.
pub async fn set_measured_tree(pool: &SqlitePool, id: i64, tree: &str) -> sqlx::Result<bool> {
    let result = sqlx::query(
        "UPDATE verify_requests SET measured_tree = ? WHERE id = ? AND measured_tree IS NULL",
    )
    .bind(tree)
    .bind(id)
    .execute(pool)
    .await?;
    Ok(result.rows_affected() > 0)
}

/// The tree request `id` recorded, or `None` when it never did (or the request does not exist).
/// Only tests read it back one request at a time; production asks `requests_measuring` by tree.
#[cfg(test)]
pub async fn measured_tree(pool: &SqlitePool, id: i64) -> sqlx::Result<Option<String>> {
    let tree: Option<Option<String>> =
        sqlx::query_scalar("SELECT measured_tree FROM verify_requests WHERE id = ?")
            .bind(id)
            .fetch_optional(pool)
            .await?;
    Ok(tree.flatten())
}

/// The `test`/`scope` requests of `project_id` that recorded exactly `tree`, newest first, with the
/// base each diffed from. Capped, because only the newest passed one is ever wanted.
pub async fn requests_measuring(
    pool: &SqlitePool,
    project_id: &str,
    tree: &str,
) -> sqlx::Result<Vec<(i64, String)>> {
    sqlx::query_as(
        "SELECT id, base FROM verify_requests WHERE project_id = ? AND measured_tree = ? \
         AND kind = 'test' AND scope = 'scope' AND base IS NOT NULL ORDER BY id DESC LIMIT 20",
    )
    .bind(project_id)
    .bind(tree)
    .fetch_all(pool)
    .await
}

pub async fn cache_lookup(
    pool: &SqlitePool,
    key: &CacheKey<'_>,
    now_ms: i64,
    max_age_days: u64,
) -> sqlx::Result<Option<CacheHit>> {
    let row = sqlx::query(
        "SELECT run_id, duration_ms FROM verify_cache WHERE project_id = ? AND group_name = ? \
         AND kind = ? AND argv = ? AND fingerprint = ? AND created_ms >= ?",
    )
    .bind(key.project_id)
    .bind(key.group)
    .bind(key.kind)
    .bind(argv_json(key.argv))
    .bind(key.fingerprint)
    .bind(cutoff_ms(now_ms, max_age_days))
    .fetch_optional(pool)
    .await?;
    row.map(|row| {
        Ok(CacheHit {
            run_id: row.try_get("run_id")?,
            duration_ms: row.try_get("duration_ms")?,
        })
    })
    .transpose()
}

pub async fn cache_store(
    pool: &SqlitePool,
    key: &CacheKey<'_>,
    run_id: i64,
    duration_ms: Option<i64>,
    now_ms: i64,
) -> sqlx::Result<()> {
    sqlx::query(
        "INSERT OR REPLACE INTO verify_cache (project_id, group_name, kind, argv, fingerprint, \
         run_id, duration_ms, created_ms) VALUES (?, ?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(key.project_id)
    .bind(key.group)
    .bind(key.kind)
    .bind(argv_json(key.argv))
    .bind(key.fingerprint)
    .bind(run_id)
    .bind(duration_ms)
    .bind(now_ms)
    .execute(pool)
    .await?;
    Ok(())
}

/// Drops entries older than the freshness window; returns how many went.
pub async fn cache_prune(pool: &SqlitePool, now_ms: i64, max_age_days: u64) -> sqlx::Result<u64> {
    let result = sqlx::query("DELETE FROM verify_cache WHERE created_ms < ?")
        .bind(cutoff_ms(now_ms, max_age_days))
        .execute(pool)
        .await?;
    Ok(result.rows_affected())
}

/// Writes the `skipped_cached` record a cache hit leaves in `verify_runs`, so the log shows the
/// unit was considered and why it did not run.
pub async fn record_cache_hit(
    pool: &SqlitePool,
    project_id: &str,
    worktree: &str,
    scope: &str,
    request_id: i64,
    key: &CacheKey<'_>,
) -> sqlx::Result<i64> {
    let argv = argv_json(key.argv);
    let now = chrono::Utc::now().to_rfc3339();
    verify_runs::record(
        pool,
        &verify_runs::Row {
            project_id: Some(project_id),
            worktree,
            sha: None,
            scope,
            origin: verify_runs::ORIGIN_VERIFY,
            origin_id: Some(request_id),
            ordinal: None,
            requested_by: scope,
            group_name: Some(key.group),
            kind: Some(key.kind),
            argv: &argv,
            fingerprint: Some(key.fingerprint),
            status: verify_runs::STATUS_SKIPPED_CACHED,
            exit_code: None,
            duration_ms: 0,
            started_at: &now,
            finished_at: &now,
            output_tail: None,
        },
    )
    .await
}

/// Marks the first line of a row recorded instead of running a unit again.
pub const NOT_RERUN_MARK: &str = "[not re-run:";

/// How long an empty "nothing changed" request keeps answering the same caller's repeats.
pub const NOTHING_CHANGED_WINDOW_SECS: i64 = 600;

/// The lines `scripts/gates.sh` writes under `gates FAILED:` when the checkout was not set up; the
/// last one comes from the copies of the script on older branches. `frontend build failed` is not
/// here: it can be a real error in the code.
const ENVIRONMENT_FAILURE_LINES: [&str; 3] = [
    "  shell: deps not installed",
    "  site: deps not installed",
    "  shell/src-tauri: frontend not built",
];

/// Whole lines only: test output may quote the words. `lines` also takes the CR of a CRLF.
fn environment_failure(tail: &str) -> bool {
    tail.lines()
        .any(|line| ENVIRONMENT_FAILURE_LINES.contains(&line))
}

/// A finished `verify_runs` row at the same worktree and fingerprint as a unit about to be queued.
#[derive(Debug, Clone, PartialEq)]
pub struct PriorRun {
    pub id: i64,
    pub status: String,
    pub exit_code: Option<i64>,
    pub output_tail: Option<String>,
}

/// The unit's newest conclusive finished row at this worktree and fingerprint: a pass, a real red
/// (`failed`), or a timeout. An `errored` row of any other cause (cancelled, orphaned, a spawn
/// failure) says nothing about the code, so it is never found: that unit runs again. The same goes
/// for an `infra` row (the broker's queue timeout or stall) and, for rows written before that status
/// existed, a `failed` row with the broker's exit 75/76 and its `heavy:` line: unmeasured, not red.
/// A `failed` row whose tail the tree driver would retry as infrastructure
/// (`tree_job::is_infra_findings`: a pool timeout, a broker that gave up or killed a stalled
/// command, a compiler dying without a diagnostic) is skipped too, as are the `[not re-run:` copies
/// of one: replaying it would keep the gate's back-off from ever measuring again. A tail that also
/// names a compiler error, a panic or a failed test is a real red. So is a `failed` row, and
/// its copies, skipped when its tail holds an environment-setup line of the gate's failure summary
/// ([`ENVIRONMENT_FAILURE_LINES`]): the fingerprint does not cover installed dependencies or built
/// frontends, so only running the unit again can tell whether they are there now.
pub async fn prior_run(
    pool: &SqlitePool,
    worktree: &str,
    group: Option<&str>,
    kind: &str,
    argv: &[String],
    fingerprint: &str,
) -> sqlx::Result<Option<PriorRun>> {
    let rows = sqlx::query(
        "SELECT id, status, exit_code, output_tail FROM verify_runs \
         WHERE worktree = ? AND fingerprint = ? AND argv = ? AND group_name IS ? AND kind IS ? \
           AND (status IN (?, ?) \
                OR (status = ? AND instr(COALESCE(output_tail, ''), '[timed out after') > 0)) \
           AND NOT (status = 'failed' AND exit_code IN (75, 76) \
                    AND instr(COALESCE(output_tail, ''), 'heavy:') > 0) \
           AND instr(COALESCE(output_tail, ''), '[not measured:') = 0 \
         ORDER BY id DESC",
    )
    .bind(worktree)
    .bind(fingerprint)
    .bind(argv_json(argv))
    .bind(group)
    .bind(kind)
    .bind(verify_runs::STATUS_PASSED)
    .bind(verify_runs::STATUS_FAILED)
    .bind(verify_runs::STATUS_ERRORED)
    .fetch_all(pool)
    .await?;
    for row in rows {
        let found = PriorRun {
            id: row.try_get("id")?,
            status: row.try_get("status")?,
            exit_code: row.try_get("exit_code")?,
            output_tail: row.try_get("output_tail")?,
        };
        let unmeasured = found.status == verify_runs::STATUS_FAILED
            && found
                .output_tail
                .as_deref()
                .is_some_and(|tail| is_infra_findings(tail) || environment_failure(tail));
        if !unmeasured {
            return Ok(Some(found));
        }
    }
    Ok(None)
}

/// Why a unit was answered from `prior` instead of running; the row's `output_tail` starts with it.
pub fn not_rerun_reason(prior: &PriorRun) -> String {
    format!(
        "{NOT_RERUN_MARK} run {} already ended {} at this fingerprint in this worktree; \
         change an input or pass force to run it again]",
        prior.id, prior.status
    )
}

/// Records the row a unit leaves when it is answered from `prior`: `skipped_cached` for a pass, and
/// for a red the same status and exit code with the reason (and the red's own tail) on the row.
#[allow(clippy::too_many_arguments)]
pub async fn record_prior_skip(
    pool: &SqlitePool,
    project_id: &str,
    worktree: &str,
    scope: &str,
    request_id: i64,
    group: Option<&str>,
    kind: &str,
    argv: &[String],
    fingerprint: &str,
    prior: &PriorRun,
) -> sqlx::Result<i64> {
    let argv = argv_json(argv);
    let now = chrono::Utc::now().to_rfc3339();
    let passed = prior.status == verify_runs::STATUS_PASSED;
    let tail = (!passed).then(|| {
        // A chain of skips keeps one reason line, not one per repeat.
        let earlier = prior.output_tail.as_deref().unwrap_or("");
        let earlier = if earlier.starts_with(NOT_RERUN_MARK) {
            earlier.split_once('\n').map_or("", |(_, rest)| rest)
        } else {
            earlier
        };
        format!("{}\n{earlier}", not_rerun_reason(prior))
    });
    verify_runs::record(
        pool,
        &verify_runs::Row {
            project_id: Some(project_id),
            worktree,
            sha: None,
            scope,
            origin: verify_runs::ORIGIN_VERIFY,
            origin_id: Some(request_id),
            ordinal: None,
            requested_by: scope,
            group_name: group,
            kind: Some(kind),
            argv: &argv,
            fingerprint: Some(fingerprint),
            status: if passed {
                verify_runs::STATUS_SKIPPED_CACHED
            } else {
                &prior.status
            },
            exit_code: if passed { None } else { prior.exit_code },
            duration_ms: 0,
            started_at: &now,
            finished_at: &now,
            output_tail: tail.as_deref(),
        },
    )
    .await
}

/// The id of the same caller's recent empty request ("nothing changed") over the same base and
/// tree, so a poller repeating it every minute reuses one ticket instead of writing one each time.
#[allow(clippy::too_many_arguments)]
pub async fn recent_empty_request(
    pool: &SqlitePool,
    project_id: &str,
    worktree: &str,
    kind: &str,
    scope: &str,
    caller: &str,
    base: Option<&str>,
    tree: Option<&str>,
    note: &str,
    window_secs: i64,
) -> sqlx::Result<Option<i64>> {
    sqlx::query_scalar(
        "SELECT id FROM verify_requests WHERE project_id = ? AND worktree = ? AND kind = ? \
         AND scope = ? AND caller = ? AND base IS ? AND measured_tree IS ? AND note = ? \
         AND plan = '[]' AND unixepoch(created_at) >= unixepoch('now') - ? \
         ORDER BY id DESC LIMIT 1",
    )
    .bind(project_id)
    .bind(worktree)
    .bind(kind)
    .bind(scope)
    .bind(caller)
    .bind(base)
    .bind(tree)
    .bind(note)
    .bind(window_secs)
    .fetch_optional(pool)
    .await
}

/// Where a request sits: the project, worktree, kind, scope and the caller's label.
pub struct Place<'a> {
    pub project_id: &'a str,
    pub worktree: &'a str,
    pub kind: &'a str,
    pub scope: &'a str,
    pub label: &'a str,
}

/// The empty "nothing changed" ticket this caller was just answered with over the same base and
/// tree, so a poll gets the same row back instead of opening one more per minute.
pub async fn recent_empty(
    pool: &SqlitePool,
    place: &Place<'_>,
    base: Option<&str>,
    tree: Option<&str>,
) -> Option<i64> {
    let found = recent_empty_request(
        pool,
        place.project_id,
        place.worktree,
        place.kind,
        place.scope,
        place.label,
        base,
        tree,
        crate::verify::plan::NOTHING_CHANGED_NOTE,
        NOTHING_CHANGED_WINDOW_SECS,
    )
    .await;
    found.unwrap_or_else(|error| {
        tracing::warn!(%error, "verify: cannot look for an equal empty request");
        None
    })
}

/// Records `unit` as not run again when this worktree already ended it at the same fingerprint.
/// `Ok(true)` when a skip row was written (the unit now carries its `run_id`, and `cached_from`
/// when the earlier run was a pass); a failed lookup reads as "no prior run".
pub async fn skip_if_prior(
    pool: &SqlitePool,
    place: &Place<'_>,
    request_id: i64,
    unit: &mut PlannedUnit,
) -> sqlx::Result<bool> {
    let Some(fingerprint) = unit.fingerprint.clone() else {
        return Ok(false);
    };
    let found = prior_run(
        pool,
        place.worktree,
        unit.group.as_deref(),
        place.kind,
        &unit.argv,
        &fingerprint,
    )
    .await;
    let prior = match found {
        // A group that opted out of the cache (`cache: false`) never reuses a pass.
        Ok(Some(prior)) if unit.cacheable || prior.status != verify_runs::STATUS_PASSED => prior,
        Ok(_) => return Ok(false),
        Err(error) => {
            tracing::warn!(%error, request = request_id, "verify: cannot read the prior runs");
            return Ok(false);
        }
    };
    let recorded = record_prior_skip(
        pool,
        place.project_id,
        place.worktree,
        place.scope,
        request_id,
        unit.group.as_deref(),
        place.kind,
        &unit.argv,
        &fingerprint,
        &prior,
    )
    .await?;
    unit.run_id = Some(recorded);
    // Only a pass reads as reused; a red keeps its own status and tail.
    if prior.status == verify_runs::STATUS_PASSED {
        unit.cached_from = Some(prior.id);
    }
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use sqlx::sqlite::{SqliteConnectOptions, SqlitePoolOptions};

    async fn test_pool() -> SqlitePool {
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(
                SqliteConnectOptions::new()
                    .filename(":memory:")
                    .create_if_missing(true),
            )
            .await
            .unwrap();
        sqlx::migrate!("./migrations").run(&pool).await.unwrap();
        pool
    }

    fn argv(parts: &[&str]) -> Vec<String> {
        parts.iter().map(|part| (*part).to_string()).collect()
    }

    fn key<'a>(argv: &'a [String], fingerprint: &'a str) -> CacheKey<'a> {
        CacheKey {
            project_id: "alpha",
            group: "core",
            kind: "test",
            argv,
            fingerprint,
        }
    }

    fn unit() -> PlannedUnit {
        PlannedUnit {
            group: Some("core".into()),
            argv: argv(&["run-tests", "core"]),
            why: "paths: core/a.rs".into(),
            fingerprint: Some("fp1:abc".into()),
            cacheable: true,
            run_id: Some(4),
            cached_from: None,
            skipped: None,
        }
    }

    #[tokio::test]
    async fn a_classification_a_probe_outcome_and_the_inherited_ids_round_trip() {
        let pool = test_pool().await;
        let id = insert_request(
            &pool,
            &NewRequest {
                project_id: "p",
                worktree: "/wt",
                kind: "test",
                scope: "own",
                base: None,
                priority: 0,
                caller: "owner",
                note: None,
                unclaimed: &[],
            },
        )
        .await
        .unwrap();
        let fresh = get_request(&pool, id).await.unwrap().unwrap();
        assert_eq!(
            (
                fresh.classification,
                fresh.probe_outcome,
                fresh.inherited_task_ids
            ),
            (None, None, vec![])
        );

        set_classification_draft(&pool, id, r#"{"done":false}"#)
            .await
            .unwrap();
        set_probe_outcome(&pool, id, r#"{"task_id":4,"result":"passed"}"#)
            .await
            .unwrap();
        let draft = get_request(&pool, id).await.unwrap().unwrap();
        assert_eq!(draft.classification.as_deref(), Some(r#"{"done":false}"#));
        assert!(
            draft.inherited_task_ids.is_empty(),
            "a draft never claims the incident"
        );

        set_classification(&pool, id, r#"{"done":true}"#, &[3, 5])
            .await
            .unwrap();
        let done = get_request(&pool, id).await.unwrap().unwrap();
        assert_eq!(done.inherited_task_ids, [3, 5]);
        assert_eq!(
            done.probe_outcome.as_deref(),
            Some(r#"{"task_id":4,"result":"passed"}"#)
        );
    }

    #[tokio::test]
    async fn two_draft_writers_never_lower_reprobes() {
        let pool = test_pool().await;
        let id = insert_request(
            &pool,
            &NewRequest {
                project_id: "alpha",
                worktree: "/wt",
                kind: "test",
                scope: "own",
                base: None,
                priority: 0,
                caller: "owner",
                note: None,
                unclaimed: &[],
            },
        )
        .await
        .unwrap();
        let reprobes = |row: Option<String>| -> i64 {
            let value: serde_json::Value = serde_json::from_str(&row.unwrap()).unwrap();
            value["reprobes"].as_i64().unwrap()
        };
        // Writer A started the re-proof; writer B read before that and writes a stale draft.
        set_classification_draft(&pool, id, r#"{"done":false,"reprobes":1}"#)
            .await
            .unwrap();
        set_classification_draft(
            &pool,
            id,
            r#"{"done":false,"reprobes":0,"contains":{"abc":true}}"#,
        )
        .await
        .unwrap();
        let row = get_request(&pool, id).await.unwrap().unwrap();
        assert_eq!(
            reprobes(row.classification.clone()),
            1,
            "the stale writer must not reset reprobes"
        );
        assert!(
            row.classification.unwrap().contains("\"abc\""),
            "the rest of the draft is last-writer"
        );
        // A higher count still goes through.
        set_classification_draft(&pool, id, r#"{"done":false,"reprobes":2}"#)
            .await
            .unwrap();
        let row = get_request(&pool, id).await.unwrap().unwrap();
        assert_eq!(reprobes(row.classification), 2);
    }

    #[tokio::test]
    async fn a_request_round_trips_with_its_plan() {
        let pool = test_pool().await;
        let unclaimed = vec!["docs/x.md".to_string(), "misc".to_string()];
        let id = insert_request(
            &pool,
            &NewRequest {
                project_id: "alpha",
                worktree: "/w/alpha",
                kind: "test",
                scope: "scope",
                base: Some("main"),
                priority: 5,
                caller: "run:9",
                note: Some("a note"),
                unclaimed: &unclaimed,
            },
        )
        .await
        .unwrap();
        let fresh = get_request(&pool, id).await.unwrap().unwrap();
        assert_eq!(fresh.plan, Vec::<PlannedUnit>::new());
        assert_eq!(fresh.unclaimed, unclaimed);

        let skipped = PlannedUnit {
            group: None,
            argv: Vec::new(),
            why: "gate_command".into(),
            fingerprint: None,
            cacheable: false,
            run_id: None,
            cached_from: Some(2),
            skipped: Some("no gate".into()),
        };
        let plan = vec![unit(), skipped];
        set_plan(&pool, id, &plan).await.unwrap();

        let row = get_request(&pool, id).await.unwrap().unwrap();
        assert_eq!(row.id, id);
        assert_eq!(row.project_id, "alpha");
        assert_eq!(row.worktree, "/w/alpha");
        assert_eq!(row.kind, "test");
        assert_eq!(row.scope, "scope");
        assert_eq!(row.base.as_deref(), Some("main"));
        assert_eq!(row.priority, 5);
        assert_eq!(row.caller, "run:9");
        assert_eq!(row.note.as_deref(), Some("a note"));
        assert_eq!(row.unclaimed, unclaimed);
        assert_eq!(row.plan, plan);
        assert!(!row.created_at.is_empty());
    }

    #[tokio::test]
    async fn an_unknown_request_reads_as_none() {
        let pool = test_pool().await;
        assert_eq!(get_request(&pool, 999).await.unwrap(), None);
    }

    #[tokio::test]
    async fn a_stored_green_is_found_by_its_whole_key() {
        let pool = test_pool().await;
        let args = argv(&["run-tests", "-p", "core"]);
        cache_store(&pool, &key(&args, "fp1:a"), 11, Some(1500), 1_000)
            .await
            .unwrap();
        let hit = cache_lookup(&pool, &key(&args, "fp1:a"), 2_000, 7)
            .await
            .unwrap();
        assert_eq!(
            hit,
            Some(CacheHit {
                run_id: 11,
                duration_ms: Some(1500)
            })
        );
    }

    #[tokio::test]
    async fn changing_any_part_of_the_key_misses() {
        let pool = test_pool().await;
        let args = argv(&["run-tests"]);
        cache_store(&pool, &key(&args, "fp1:a"), 11, None, 1_000)
            .await
            .unwrap();
        let other_argv = argv(&["run-tests", "--release"]);
        let variants = [
            CacheKey {
                project_id: "beta",
                ..key(&args, "fp1:a")
            },
            CacheKey {
                group: "shell",
                ..key(&args, "fp1:a")
            },
            CacheKey {
                kind: "check",
                ..key(&args, "fp1:a")
            },
            key(&other_argv, "fp1:a"),
            key(&args, "fp1:b"),
        ];
        for variant in &variants {
            assert_eq!(
                cache_lookup(&pool, variant, 2_000, 7).await.unwrap(),
                None,
                "{} {} {} {:?} {}",
                variant.project_id,
                variant.group,
                variant.kind,
                variant.argv,
                variant.fingerprint
            );
        }
        assert!(
            cache_lookup(&pool, &key(&args, "fp1:a"), 2_000, 7)
                .await
                .unwrap()
                .is_some()
        );
    }

    #[tokio::test]
    async fn an_expired_green_is_not_reused() {
        let pool = test_pool().await;
        let args = argv(&["run-tests"]);
        let k = key(&args, "fp1:a");
        cache_store(&pool, &k, 11, None, 0).await.unwrap();
        // Exactly at the edge of the window it is still fresh.
        assert!(
            cache_lookup(&pool, &k, 7 * DAY_MS, 7)
                .await
                .unwrap()
                .is_some()
        );
        assert_eq!(
            cache_lookup(&pool, &k, 7 * DAY_MS + 1, 7).await.unwrap(),
            None
        );
        assert!(
            cache_lookup(&pool, &k, 7 * DAY_MS + 1, 8)
                .await
                .unwrap()
                .is_some()
        );
    }

    #[tokio::test]
    async fn storing_twice_keeps_one_row_with_the_latest_run() {
        let pool = test_pool().await;
        let args = argv(&["run-tests"]);
        let k = key(&args, "fp1:a");
        cache_store(&pool, &k, 11, Some(10), 1_000).await.unwrap();
        cache_store(&pool, &k, 12, Some(20), 2_000).await.unwrap();
        let rows: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM verify_cache")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(rows, 1);
        assert_eq!(
            cache_lookup(&pool, &k, 3_000, 7).await.unwrap(),
            Some(CacheHit {
                run_id: 12,
                duration_ms: Some(20)
            })
        );
    }

    #[tokio::test]
    async fn prune_removes_only_expired_entries() {
        let pool = test_pool().await;
        let args = argv(&["run-tests"]);
        let old = key(&args, "fp1:old");
        let fresh = key(&args, "fp1:fresh");
        let now = 30 * DAY_MS;
        cache_store(&pool, &old, 1, None, now - 8 * DAY_MS)
            .await
            .unwrap();
        cache_store(&pool, &fresh, 2, None, now - DAY_MS)
            .await
            .unwrap();
        assert_eq!(cache_prune(&pool, now, 7).await.unwrap(), 1);
        let left: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM verify_cache")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(left, 1);
        assert!(cache_lookup(&pool, &fresh, now, 7).await.unwrap().is_some());
        assert_eq!(cache_prune(&pool, now, 7).await.unwrap(), 0);
    }

    #[tokio::test]
    async fn a_cache_hit_is_recorded_as_skipped_cached() {
        let pool = test_pool().await;
        let args = argv(&["run-tests", "-p", "core"]);
        let k = key(&args, "fp1:a");
        let id = record_cache_hit(&pool, "alpha", "/w/alpha", "own", 42, &k)
            .await
            .unwrap();
        #[allow(clippy::type_complexity)]
        let row: (
            Option<String>,
            String,
            String,
            Option<i64>,
            Option<String>,
            Option<String>,
            String,
            Option<String>,
            String,
            Option<i64>,
            i64,
        ) = sqlx::query_as(
            "SELECT project_id, worktree, origin, origin_id, group_name, kind, argv, fingerprint, \
             status, exit_code, duration_ms FROM verify_runs WHERE id = ?",
        )
        .bind(id)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(row.0.as_deref(), Some("alpha"));
        assert_eq!(row.1, "/w/alpha");
        assert_eq!(row.2, verify_runs::ORIGIN_VERIFY);
        assert_eq!(row.3, Some(42));
        assert_eq!(row.4.as_deref(), Some("core"));
        assert_eq!(row.5.as_deref(), Some("test"));
        assert_eq!(row.6, argv_json(&args));
        assert_eq!(row.7.as_deref(), Some("fp1:a"));
        assert_eq!(row.8, verify_runs::STATUS_SKIPPED_CACHED);
        assert_eq!(row.9, None);
        assert_eq!(row.10, 0);
    }

    async fn finished(
        pool: &SqlitePool,
        worktree: &str,
        group: Option<&str>,
        status: &str,
        tail: Option<&str>,
    ) -> i64 {
        let args = argv_json(&argv(&["run-tests", "core"]));
        verify_runs::record(
            pool,
            &verify_runs::Row {
                project_id: Some("alpha"),
                worktree,
                sha: None,
                scope: "own",
                origin: verify_runs::ORIGIN_VERIFY,
                origin_id: Some(1),
                ordinal: None,
                requested_by: "own",
                group_name: group,
                kind: Some("test"),
                argv: &args,
                fingerprint: Some("fp1:a"),
                status,
                exit_code: Some(1),
                duration_ms: 5,
                started_at: "2026-11-27T00:00:00Z",
                finished_at: "2026-11-27T00:00:05Z",
                output_tail: tail,
            },
        )
        .await
        .unwrap()
    }

    async fn prior(pool: &SqlitePool, worktree: &str, group: Option<&str>) -> Option<PriorRun> {
        prior_run(
            pool,
            worktree,
            group,
            "test",
            &argv(&["run-tests", "core"]),
            "fp1:a",
        )
        .await
        .unwrap()
    }

    #[tokio::test]
    async fn a_prior_result_is_found_only_in_the_same_worktree_and_group() {
        let pool = test_pool().await;
        let id = finished(
            &pool,
            "/w/a",
            Some("core"),
            verify_runs::STATUS_PASSED,
            None,
        )
        .await;
        assert_eq!(prior(&pool, "/w/a", Some("core")).await.unwrap().id, id);
        assert_eq!(prior(&pool, "/w/b", Some("core")).await, None);
        assert_eq!(prior(&pool, "/w/a", None).await, None);
    }

    #[tokio::test]
    async fn a_timeout_and_a_red_are_prior_results_but_a_cancelled_run_is_not() {
        let pool = test_pool().await;
        let cancelled = Some("cancelled by the daemon");
        finished(&pool, "/w/a", None, verify_runs::STATUS_ERRORED, cancelled).await;
        assert_eq!(prior(&pool, "/w/a", None).await, None);

        let timed = Some("out\n[timed out after 1800s]");
        let id = finished(&pool, "/w/a", None, verify_runs::STATUS_ERRORED, timed).await;
        assert_eq!(prior(&pool, "/w/a", None).await.unwrap().id, id);

        let red = finished(&pool, "/w/a", None, verify_runs::STATUS_FAILED, Some("x")).await;
        assert_eq!(prior(&pool, "/w/a", None).await.unwrap().id, red);
    }

    #[tokio::test]
    async fn an_infra_unit_is_never_a_prior_result_so_the_next_gate_reruns_it() {
        let pool = test_pool().await;
        finished(
            &pool,
            "/w/a",
            None,
            verify_runs::STATUS_INFRA,
            Some("infrastructure failure: broker exit 75"),
        )
        .await;
        assert_eq!(prior(&pool, "/w/a", None).await, None);
        // A real red under it is still found, and a newer infra row does not hide it.
        let red = finished(&pool, "/w/a", None, verify_runs::STATUS_FAILED, Some("x")).await;
        finished(
            &pool,
            "/w/a",
            None,
            verify_runs::STATUS_INFRA,
            Some("again"),
        )
        .await;
        assert_eq!(prior(&pool, "/w/a", None).await.unwrap().id, red);
    }

    #[tokio::test]
    async fn a_legacy_failed_row_the_broker_gave_up_on_is_not_replayed() {
        // Rows written before `infra` existed: a queue timeout recorded as `failed`, exit 75.
        let pool = test_pool().await;
        for code in [75_i64, 76] {
            let id = finished(
                &pool,
                "/w/a",
                None,
                verify_runs::STATUS_FAILED,
                Some("heavy: QUEUE TIMEOUT (exit 75, infra, retryable)"),
            )
            .await;
            sqlx::query("UPDATE verify_runs SET exit_code = ? WHERE id = ?")
                .bind(code)
                .bind(id)
                .execute(&pool)
                .await
                .unwrap();
            assert_eq!(prior(&pool, "/w/a", None).await, None, "exit {code}");
        }
        // A program's own exit 75 with no broker line is a red like any other.
        let own = finished(
            &pool,
            "/w/a",
            None,
            verify_runs::STATUS_FAILED,
            Some("boom"),
        )
        .await;
        sqlx::query("UPDATE verify_runs SET exit_code = 75 WHERE id = ?")
            .bind(own)
            .execute(&pool)
            .await
            .unwrap();
        assert_eq!(prior(&pool, "/w/a", None).await.unwrap().id, own);
    }

    #[tokio::test]
    async fn a_failed_infra_row_and_its_not_rerun_copy_are_never_replayed() {
        let pool = test_pool().await;
        let tail = "error: could not compile `tokio` (lib)\n\nCaused by:\n  \
                    process didn't exit successfully: `sccache rustc` (exit status: 2)";
        let id = finished(&pool, "/w/a", None, verify_runs::STATUS_FAILED, Some(tail)).await;
        assert_eq!(prior(&pool, "/w/a", None).await, None);

        // A copy already written by the dedup, as the livelocked rows are.
        let replayed = PriorRun {
            id,
            status: verify_runs::STATUS_FAILED.into(),
            exit_code: Some(1),
            output_tail: Some(tail.into()),
        };
        let args = argv(&["run-tests", "core"]);
        let copy = record_prior_skip(
            &pool, "alpha", "/w/a", "own", 9, None, "test", &args, "fp1:a", &replayed,
        )
        .await
        .unwrap();
        let copied: String = sqlx::query_scalar("SELECT output_tail FROM verify_runs WHERE id = ?")
            .bind(copy)
            .fetch_one(&pool)
            .await
            .unwrap();
        assert!(copied.starts_with(NOT_RERUN_MARK), "{copied}");
        assert_eq!(prior(&pool, "/w/a", None).await, None);
    }

    #[tokio::test]
    async fn a_pool_timeout_red_and_its_not_rerun_copy_are_never_replayed() {
        let pool = test_pool().await;
        let tail = "Error: pool timed out while waiting for an open connection";
        let id = finished(&pool, "/w/a", None, verify_runs::STATUS_FAILED, Some(tail)).await;
        assert_eq!(prior(&pool, "/w/a", None).await, None);

        let replayed = PriorRun {
            id,
            status: verify_runs::STATUS_FAILED.into(),
            exit_code: Some(1),
            output_tail: Some(tail.into()),
        };
        let args = argv(&["run-tests", "core"]);
        record_prior_skip(
            &pool, "alpha", "/w/a", "own", 9, None, "test", &args, "fp1:a", &replayed,
        )
        .await
        .unwrap();
        assert_eq!(prior(&pool, "/w/a", None).await, None);
    }

    #[tokio::test]
    async fn a_diagnosed_red_that_mentions_a_pool_timeout_is_still_replayed() {
        for tail in [
            "thread 'a' panicked at src/lib.rs:1:\npool timed out",
            "test a::b ... FAILED\npool timed out",
        ] {
            let pool = test_pool().await;
            let red = finished(&pool, "/w/a", None, verify_runs::STATUS_FAILED, Some(tail)).await;
            let found = prior(&pool, "/w/a", None).await.unwrap();
            assert_eq!(found.id, red, "{tail}");

            // The `[not re-run:` reason line does not turn the copy into infrastructure.
            let args = argv(&["run-tests", "core"]);
            let copy = record_prior_skip(
                &pool, "alpha", "/w/a", "own", 9, None, "test", &args, "fp1:a", &found,
            )
            .await
            .unwrap();
            assert_eq!(prior(&pool, "/w/a", None).await.unwrap().id, copy, "{tail}");
        }
    }

    #[tokio::test]
    async fn an_environment_setup_red_and_its_not_rerun_copy_are_never_replayed() {
        let tails = [
            "shell/node_modules missing\n\ngates FAILED:\n  shell: deps not installed\n",
            "gates FAILED:\n  site: deps not installed\n",
            "shell/dist missing\r\n\r\ngates FAILED:\r\n  shell/src-tauri: frontend not built\r\n",
        ];
        for tail in tails {
            let pool = test_pool().await;
            let id = finished(&pool, "/w/a", None, verify_runs::STATUS_FAILED, Some(tail)).await;
            assert_eq!(prior(&pool, "/w/a", None).await, None, "{tail}");

            let replayed = PriorRun {
                id,
                status: verify_runs::STATUS_FAILED.into(),
                exit_code: Some(1),
                output_tail: Some(tail.into()),
            };
            let args = argv(&["run-tests", "core"]);
            record_prior_skip(
                &pool, "alpha", "/w/a", "own", 9, None, "test", &args, "fp1:a", &replayed,
            )
            .await
            .unwrap();
            assert_eq!(prior(&pool, "/w/a", None).await, None, "copy of {tail}");
        }
    }

    #[tokio::test]
    async fn a_red_that_only_quotes_an_environment_line_is_still_replayed() {
        let pool = test_pool().await;
        let tail = "assertion failed: \"  shell: deps not installed\"\n\
                    note:   site: deps not installed\n\
                    shell/src-tauri: frontend not built\n\
                    gates FAILED:\n  shell/src-tauri: frontend build failed\n";
        let red = finished(&pool, "/w/a", None, verify_runs::STATUS_FAILED, Some(tail)).await;
        assert_eq!(prior(&pool, "/w/a", None).await.unwrap().id, red);
    }

    #[tokio::test]
    async fn a_compile_error_is_still_a_prior_result_and_replayed() {
        let pool = test_pool().await;
        let tail = "error[E0308]: mismatched types\nerror: could not compile `core`\n  \
                    process didn't exit successfully: `rustc` (exit status: 1)";
        let red = finished(&pool, "/w/a", None, verify_runs::STATUS_FAILED, Some(tail)).await;
        let found = prior(&pool, "/w/a", None).await.unwrap();
        assert_eq!(found.id, red);
        let args = argv(&["run-tests", "core"]);
        let copy = record_prior_skip(
            &pool, "alpha", "/w/a", "own", 9, None, "test", &args, "fp1:a", &found,
        )
        .await
        .unwrap();
        let again = prior(&pool, "/w/a", None).await.unwrap();
        assert_eq!(again.id, copy);
        assert_eq!(again.status, verify_runs::STATUS_FAILED);
    }

    #[tokio::test]
    async fn a_not_measured_unit_is_never_a_prior_result_and_a_red_stays_failed() {
        let pool = test_pool().await;
        let tail = with_not_measured_mark("heavy: QUEUE TIMEOUT", "exit 75");
        assert!(is_not_measured(verify_runs::STATUS_ERRORED, Some(&tail)));
        finished(
            &pool,
            "/w/a",
            None,
            verify_runs::STATUS_ERRORED,
            Some(&tail),
        )
        .await;
        assert_eq!(prior(&pool, "/w/a", None).await, None);

        // Not-measured never hides behind an older pass or red either: the red is still found.
        let red = finished(&pool, "/w/a", None, verify_runs::STATUS_FAILED, Some("x")).await;
        finished(
            &pool,
            "/w/a",
            None,
            verify_runs::STATUS_ERRORED,
            Some(&tail),
        )
        .await;
        let found = prior(&pool, "/w/a", None).await.unwrap();
        assert_eq!(found.id, red);
        assert_eq!(found.status, verify_runs::STATUS_FAILED);
    }

    #[test]
    fn only_an_errored_row_with_the_mark_is_not_measured() {
        let tail = with_not_measured_mark("", "exit 76");
        assert!(is_not_measured(verify_runs::STATUS_ERRORED, Some(&tail)));
        assert!(!is_not_measured(
            verify_runs::STATUS_ERRORED,
            Some("cancelled")
        ));
        assert!(!is_not_measured(verify_runs::STATUS_ERRORED, None));
        assert!(!is_not_measured(verify_runs::STATUS_FAILED, Some(&tail)));
        assert!(!is_not_measured(verify_runs::STATUS_PASSED, Some(&tail)));
    }

    #[tokio::test]
    async fn a_skip_over_a_red_keeps_the_status_and_one_reason_line() {
        let pool = test_pool().await;
        let red = finished(
            &pool,
            "/w/a",
            None,
            verify_runs::STATUS_FAILED,
            Some("boom"),
        )
        .await;
        let found = prior(&pool, "/w/a", None).await.unwrap();
        let args = argv(&["run-tests", "core"]);
        let first = record_prior_skip(
            &pool, "alpha", "/w/a", "own", 9, None, "test", &args, "fp1:a", &found,
        )
        .await
        .unwrap();
        let again = prior(&pool, "/w/a", None).await.unwrap();
        assert_eq!(again.id, first);
        let second = record_prior_skip(
            &pool, "alpha", "/w/a", "own", 10, None, "test", &args, "fp1:a", &again,
        )
        .await
        .unwrap();
        let (status, tail): (String, String) =
            sqlx::query_as("SELECT status, output_tail FROM verify_runs WHERE id = ?")
                .bind(second)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(status, verify_runs::STATUS_FAILED);
        assert!(
            tail.starts_with(&format!("{NOT_RERUN_MARK} run {first} ")),
            "{tail}"
        );
        assert!(tail.ends_with("\nboom"), "{tail}");
        assert_eq!(tail.matches(NOT_RERUN_MARK).count(), 1, "{tail}");
        assert_ne!(red, first);
    }

    #[tokio::test]
    async fn a_skip_over_a_pass_is_skipped_cached() {
        let pool = test_pool().await;
        finished(&pool, "/w/a", None, verify_runs::STATUS_PASSED, None).await;
        let found = prior(&pool, "/w/a", None).await.unwrap();
        let args = argv(&["run-tests", "core"]);
        let id = record_prior_skip(
            &pool, "alpha", "/w/a", "own", 9, None, "test", &args, "fp1:a", &found,
        )
        .await
        .unwrap();
        let status: String = sqlx::query_scalar("SELECT status FROM verify_runs WHERE id = ?")
            .bind(id)
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(status, verify_runs::STATUS_SKIPPED_CACHED);
    }

    async fn empty_request(pool: &SqlitePool, caller: &str, base: Option<&str>) -> i64 {
        insert_request(
            pool,
            &NewRequest {
                project_id: "alpha",
                worktree: "/w/a",
                kind: "test",
                scope: "scope",
                base,
                priority: 0,
                caller,
                note: Some("nothing changed"),
                unclaimed: &[],
            },
        )
        .await
        .unwrap()
    }

    async fn recent(pool: &SqlitePool, caller: &str, base: Option<&str>) -> Option<i64> {
        recent_empty_request(
            pool,
            "alpha",
            "/w/a",
            "test",
            "scope",
            caller,
            base,
            None,
            "nothing changed",
            NOTHING_CHANGED_WINDOW_SECS,
        )
        .await
        .unwrap()
    }

    #[tokio::test]
    async fn an_empty_request_is_reused_by_the_same_caller_and_base_only() {
        let pool = test_pool().await;
        let id = empty_request(&pool, "job:1", Some("abc")).await;
        assert_eq!(recent(&pool, "job:1", Some("abc")).await, Some(id));
        assert_eq!(recent(&pool, "job:2", Some("abc")).await, None);
        assert_eq!(recent(&pool, "job:1", Some("def")).await, None);
    }

    #[tokio::test]
    async fn an_empty_request_older_than_the_window_is_not_reused() {
        let pool = test_pool().await;
        let id = empty_request(&pool, "job:1", None).await;
        sqlx::query(
            "UPDATE verify_requests SET created_at = '2020-01-01T00:00:00+00:00' WHERE id = ?",
        )
        .bind(id)
        .execute(&pool)
        .await
        .unwrap();
        assert_eq!(recent(&pool, "job:1", None).await, None);
    }

    #[tokio::test]
    async fn argv_json_matches_what_the_queue_stores() {
        let pool = test_pool().await;
        let args = argv(&["sh", "-c", "echo \"hi\" && exit 0"]);
        let submitted = verify_runs::enqueue(
            &pool,
            &verify_runs::Request {
                project_id: Some("alpha".into()),
                worktree: "/w/alpha".into(),
                scope: "own".into(),
                origin: verify_runs::ORIGIN_VERIFY.into(),
                origin_id: Some(1),
                requested_by: "own".into(),
                group_name: Some("core".into()),
                kind: Some("test".into()),
                argv: args.clone(),
                fingerprint: Some("fp1:a".into()),
                priority: 0,
                weight: 1,
                timeout_ms: 1000,
            },
            0,
        )
        .await
        .unwrap();
        let stored: String = sqlx::query_scalar("SELECT argv FROM verify_runs WHERE id = ?")
            .bind(submitted.id)
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(stored, argv_json(&args));
        assert_eq!(argv_json(&[]), "[]");
    }
}
