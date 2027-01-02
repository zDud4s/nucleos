//! Ending the queued units of gate tickets that are already red.
//!
//! A job, merge or run gate is decided by its first real red: the units still waiting in the queue
//! cannot change the verdict, and each holds the heavy broker and keeps its branch counted as live.
//! [`sweep`] ends them as `superseded` before the executor picks anything, which also covers a unit
//! the orphan reaper has just put back in the queue. `superseded` is neither a test failure nor an
//! infra error, and is never cached or reused as a prior result.

use std::collections::HashMap;

use sqlx::{SqliteConnection, SqlitePool};

use crate::verify::postgate;
use crate::verify::runs::{ORIGIN_VERIFY, STATUS_FAILED, STATUS_QUEUED, STATUS_SUPERSEDED};

/// What [`mark_run_gate`] writes in a request's note. A run's daemon gate shares the `run:{id}`
/// label with the run's own `verify` calls, which keep measuring everything.
const RUN_GATE_NOTE: &str = "daemon gate of the run";

/// How far below a unit's own request a request that joined it can sit: it may have been inserted
/// first and enqueued second. Bounds the scan of `verify_requests`.
const REQUEST_SLACK: i64 = 1000;

/// Records that `request` is the daemon's gate of a run, when `caller` names a run.
pub async fn mark_run_gate(pool: &SqlitePool, request: i64, caller: &str) -> sqlx::Result<()> {
    if !caller.starts_with("run:") {
        return Ok(());
    }
    sqlx::query(
        "UPDATE verify_requests SET note = CASE WHEN note IS NULL OR note = '' THEN ? \
         ELSE note || '; ' || ? END WHERE id = ?",
    )
    .bind(RUN_GATE_NOTE)
    .bind(RUN_GATE_NOTE)
    .bind(request)
    .execute(pool)
    .await?;
    Ok(())
}

fn is_gate(caller: &str, note: Option<&str>) -> bool {
    caller.starts_with("job:")
        || caller.starts_with("merge:")
        || (caller.starts_with("run:") && note.is_some_and(|note| note.contains(RUN_GATE_NOTE)))
}

#[derive(sqlx::FromRow)]
struct Queued {
    id: i64,
    project_id: Option<String>,
    worktree: String,
    origin_id: i64,
}

/// Ends every queued unit that only already-red gate tickets still reference. Returns their ids.
/// Running units are left alone.
pub async fn sweep(pool: &SqlitePool) -> sqlx::Result<Vec<i64>> {
    let queued: Vec<Queued> = sqlx::query_as(
        "SELECT id, project_id, worktree, origin_id FROM verify_runs \
         WHERE status = ? AND origin = ? AND origin_id IS NOT NULL \
         AND requested_by NOT IN ('postgate', 'flake-check', 'bisect', 'probe')",
    )
    .bind(STATUS_QUEUED)
    .bind(ORIGIN_VERIFY)
    .fetch_all(pool)
    .await?;
    let mut targets: HashMap<String, Option<postgate::State>> = HashMap::new();
    let mut ended = Vec::new();
    for unit in queued {
        let project = unit.project_id.clone().unwrap_or_default();
        if !targets.contains_key(&project) {
            // An unreadable state cancels nothing this pass.
            let state = match postgate::load(pool, &project).await {
                Ok(state) => state,
                Err(error) => {
                    tracing::warn!(%error, "verify: cannot read the post-merge state");
                    continue;
                }
            };
            targets.insert(project.clone(), state);
        }
        let target = targets.get(&project).and_then(Option::as_ref);
        if doomed_by(&mut *pool.acquire().await?, &unit, target)
            .await?
            .is_none()
        {
            continue;
        }
        // Read again under the write lock, so a request cannot join between the check and the end.
        let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
        let Some(reason) = doomed_by(&mut tx, &unit, target).await? else {
            continue;
        };
        let query = sqlx::query(
            "UPDATE verify_runs SET status = ?, finished_at = ?, output_tail = ? \
             WHERE id = ? AND status = ? \
             AND NOT EXISTS (SELECT 1 FROM verify_requests n WHERE n.id >= ? AND n.worktree = ? \
                             AND n.plan = '[]' \
                             AND julianday(n.created_at) > julianday('now', '-2 minutes'))",
        )
        .bind(STATUS_SUPERSEDED)
        .bind(chrono::Utc::now().to_rfc3339())
        .bind(&reason)
        .bind(unit.id)
        .bind(STATUS_QUEUED)
        // A request this young with no plan yet may have joined the unit: wait for its plan.
        .bind(unit.origin_id - REQUEST_SLACK)
        .bind(&unit.worktree);
        let watch = crate::execution::job::recorded::Watch::verify_run(unit.id);
        let rows = crate::execution::job::recorded::record_query(&mut tx, &watch, "doomed", query)
            .await?
            .rows_affected();
        tx.commit().await?;
        if rows > 0 {
            tracing::info!(unit = unit.id, %reason, "verify: ended a unit of a red gate");
            ended.push(unit.id);
        }
    }
    Ok(ended)
}

/// The reason to end `unit`, when every request referencing it is a gate with a final red of
/// another unit. A red whose group is already red on the target does not count: telling an
/// inherited or pre-existing red from the branch's own needs the other units measured.
async fn doomed_by(
    conn: &mut SqliteConnection,
    unit: &Queued,
    target: Option<&postgate::State>,
) -> sqlx::Result<Option<String>> {
    let requests: Vec<(i64, String, Option<String>)> = sqlx::query_as(
        "SELECT q.id, q.caller, q.note FROM verify_requests q \
         WHERE q.id >= ? AND (q.id = ? OR (q.worktree = ? AND EXISTS \
             (SELECT 1 FROM json_each(q.plan) j WHERE json_extract(j.value, '$.run_id') = ?)))",
    )
    .bind(unit.origin_id - REQUEST_SLACK)
    .bind(unit.origin_id)
    .bind(&unit.worktree)
    .bind(unit.id)
    .fetch_all(&mut *conn)
    .await?;
    let mut reason = None;
    for (request, caller, note) in requests {
        if !is_gate(&caller, note.as_deref()) {
            return Ok(None);
        }
        let reds: Vec<(i64, Option<String>)> = sqlx::query_as(
            "SELECT r.id, r.group_name FROM verify_requests q, json_each(q.plan) j \
             JOIN verify_runs r ON r.id = json_extract(j.value, '$.run_id') \
             WHERE q.id = ? AND r.status = ? AND r.id <> ? ORDER BY r.id",
        )
        .bind(request)
        .bind(STATUS_FAILED)
        .bind(unit.id)
        .fetch_all(&mut *conn)
        .await?;
        let own = reds.into_iter().find(|(_, group)| {
            let key = group
                .as_deref()
                .unwrap_or(crate::verify::postgate_worker::GATE_UNIT);
            target.is_none_or(|state| state.already_failing(key).is_none())
        });
        let Some((red, group)) = own else {
            return Ok(None);
        };
        reason.get_or_insert_with(|| {
            let group = group.unwrap_or_else(|| "gate".to_owned());
            format!("skipped: sibling unit #{red} ({group}) failed")
        });
    }
    Ok(reason)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::verify::runs::{self as runs, Request};
    use crate::verify::store::{self, PlannedUnit};

    /// Relative on every system: an absolute path that does not exist is swept as a vanished
    /// worktree before the red gate is looked at, and `/wt` is absolute everywhere but on Windows.
    const WORKTREE: &str = "wt";

    async fn request(pool: &SqlitePool, caller: &str) -> i64 {
        store::insert_request(
            pool,
            &store::NewRequest {
                project_id: "p",
                worktree: WORKTREE,
                kind: "test",
                scope: "scope",
                base: None,
                priority: 2,
                caller,
                note: None,
                unclaimed: &[],
            },
        )
        .await
        .unwrap()
    }

    async fn unit(pool: &SqlitePool, origin: i64, requested_by: &str, group: &str) -> i64 {
        runs::enqueue(
            pool,
            &Request {
                project_id: Some("p".to_owned()),
                worktree: WORKTREE.to_owned(),
                scope: "scope".to_owned(),
                origin: ORIGIN_VERIFY.to_owned(),
                origin_id: Some(origin),
                requested_by: requested_by.to_owned(),
                group_name: Some(group.to_owned()),
                kind: Some("test".to_owned()),
                argv: vec!["run".to_owned(), group.to_owned()],
                fingerprint: Some(format!("fp-{origin}")),
                priority: 2,
                weight: 1,
                timeout_ms: 600_000,
            },
            100,
        )
        .await
        .unwrap()
        .id
    }

    async fn plan(pool: &SqlitePool, request: i64, units: &[(&str, i64)]) {
        let units: Vec<PlannedUnit> = units
            .iter()
            .map(|(group, id)| PlannedUnit {
                group: Some((*group).to_owned()),
                argv: vec!["run".to_owned(), (*group).to_owned()],
                why: "paths: a".to_owned(),
                fingerprint: Some(format!("fp-{request}")),
                cacheable: true,
                run_id: Some(*id),
                cached_from: None,
                skipped: None,
            })
            .collect();
        store::set_plan(pool, request, &units).await.unwrap();
    }

    /// A ticket of `caller` with a failed `core` unit and a queued `shell` one.
    async fn red_ticket(pool: &SqlitePool, caller: &str, requested_by: &str) -> (i64, i64) {
        let ticket = request(pool, caller).await;
        let core = unit(pool, ticket, requested_by, "core").await;
        let shell = unit(pool, ticket, requested_by, "shell").await;
        plan(pool, ticket, &[("core", core), ("shell", shell)]).await;
        runs::claim(pool, core).await.unwrap().unwrap();
        runs::finish(pool, core, STATUS_FAILED, Some(1), 1, None)
            .await
            .unwrap();
        (ticket, shell)
    }

    async fn status(pool: &SqlitePool, id: i64) -> String {
        runs::get(pool, id).await.unwrap().unwrap().status
    }

    #[tokio::test]
    async fn the_queued_sibling_of_a_red_gate_unit_is_ended_and_the_ticket_stays_failed() {
        let pool = crate::testdb::fresh_pool().await;
        let (ticket, shell) = red_ticket(&pool, "job:1", "scope").await;
        assert_eq!(sweep(&pool).await.unwrap(), vec![shell]);
        assert_eq!(status(&pool, shell).await, STATUS_SUPERSEDED);
        let (ticket, _) = crate::verify::wait_ticket_with(
            &pool,
            None,
            ticket,
            std::time::Duration::from_secs(5),
            false,
        )
        .await
        .unwrap()
        .unwrap();
        assert!(ticket.done);
        assert_eq!(ticket.verdict.as_deref(), Some("failed"));
        let skipped = ticket.units[1].skipped_reason.as_deref().unwrap();
        assert!(skipped.contains("(core) failed"), "{skipped}");
    }

    #[tokio::test]
    async fn a_unit_another_ticket_still_needs_is_kept() {
        let pool = crate::testdb::fresh_pool().await;
        let (_, shell) = red_ticket(&pool, "job:1", "scope").await;
        let other = request(&pool, "job:2").await;
        plan(&pool, other, &[("shell", shell)]).await;
        assert!(sweep(&pool).await.unwrap().is_empty());
        assert_eq!(status(&pool, shell).await, STATUS_QUEUED);
    }

    #[tokio::test]
    async fn only_gate_tickets_end_their_siblings() {
        let pool = crate::testdb::fresh_pool().await;
        for (caller, requested_by) in [
            ("owner", "scope"),
            ("run:4", "scope"),
            ("postgate", "postgate"),
            ("postgate", "bisect"),
            ("probe", "probe"),
        ] {
            let (_, shell) = red_ticket(&pool, caller, requested_by).await;
            assert!(sweep(&pool).await.unwrap().is_empty(), "{caller}");
            assert_eq!(status(&pool, shell).await, STATUS_QUEUED);
        }
        let (ticket, shell) = red_ticket(&pool, "run:5", "scope").await;
        mark_run_gate(&pool, ticket, "run:5").await.unwrap();
        assert_eq!(sweep(&pool).await.unwrap(), vec![shell]);
    }

    #[tokio::test]
    async fn an_interrupted_unit_of_a_red_gate_is_not_run_again_after_a_restart() {
        let pool = crate::testdb::fresh_pool().await;
        let (_, shell) = red_ticket(&pool, "merge:1", "scope").await;
        // Claimed by a daemon that is gone: `running`, with no task behind it.
        runs::claim(&pool, shell).await.unwrap().unwrap();
        let root = tempfile::tempdir().unwrap();
        let executor = crate::verify::exec::Executor::new(
            pool.clone(),
            Default::default(),
            Some(root.path().to_path_buf()),
        );
        assert_eq!(executor.start_ready().await, 0);
        assert_eq!(status(&pool, shell).await, STATUS_SUPERSEDED);
    }
}
