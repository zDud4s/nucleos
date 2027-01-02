//! Retiring units that a newer request of the same caller has made pointless before they ran.
//!
//! A job or a run that pushes a new HEAD asks again for the same groups. The units of its earlier
//! request that have not started would measure a tree nobody reads any more, and with a saturated
//! queue each of them delays everyone else. They are ended as `superseded`: a `queued` one where it
//! stands, a `running` one whose current command only waits in the heavy broker
//! (`broker_wait::is_queued`) by also killing its process tree. A unit that really executes is left
//! alone: it finishes and nobody is hurt.

use sqlx::SqlitePool;

use crate::verify::exec::Executor;
use crate::verify::runs::{ORIGIN_VERIFY, STATUS_QUEUED, STATUS_RUNNING, STATUS_SUPERSEDED};
use crate::verify::store::PlannedUnit;
use crate::verify::{broker_wait, cancel, gate_tier};

/// Whether `caller` (a `verify_requests.caller` label) names one job or one run, the only
/// identities that own their older tickets. The owner label is shared by every session, a merge
/// gate belongs to the queue, and the post-merge family and probes exist to measure again.
fn supersedes_own_tickets(caller: &str) -> bool {
    caller.starts_with("job:") || caller.starts_with("run:")
}

/// Whether a unit of `old_kind` keyed `old` measures something else than what the new request,
/// of `kind`, asks for at `new`. The same kind compares the keys whole. The other kind compares
/// the content only: the key of a group does not depend on the kind, but its tier mark may differ
/// between two requests over one HEAD.
fn is_stale(old_kind: &str, old: &str, kind: &str, new: &str) -> bool {
    if old_kind == kind {
        return old != new;
    }
    old != new && !gate_tier::same_content(old, new) && !gate_tier::same_content(new, old)
}

/// Ends the not-yet-executing units of `caller`'s older requests on `(project, worktree)`, of
/// either kind, whose group `request_id` now asks for at a different fingerprint. Returns how many
/// it ended.
///
/// A unit is never touched when
/// - it is executing: `running` and not waiting in the broker, or nothing here drives it;
/// - another request's plan also points at it (it was joined: that caller still needs it);
/// - its fingerprint equals the new unit's (the same content, nothing is stale);
/// - it was asked for by the post-merge family or a probe.
///
/// Call it after the new request's plan is stored, so a unit the new request itself joined is seen
/// as shared.
pub async fn supersede_older(
    pool: &SqlitePool,
    request_id: i64,
    project_id: &str,
    worktree: &str,
    kind: &str,
    caller: &str,
    units: &[PlannedUnit],
) -> sqlx::Result<u64> {
    let executor = crate::verify::installed();
    supersede_with(
        executor.as_deref(),
        pool,
        request_id,
        project_id,
        worktree,
        kind,
        caller,
        units,
    )
    .await
}

/// [`supersede_older`] with the executor that drives the `running` units; with none, only `queued`
/// units are ended, since nothing here could kill the others.
#[allow(clippy::too_many_arguments)]
async fn supersede_with(
    executor: Option<&Executor>,
    pool: &SqlitePool,
    request_id: i64,
    project_id: &str,
    worktree: &str,
    kind: &str,
    caller: &str,
    units: &[PlannedUnit],
) -> sqlx::Result<u64> {
    if !supersedes_own_tickets(caller) {
        return Ok(0);
    }
    let reason = format!("superseded by request #{request_id}");
    let mut ended = 0;
    for unit in units.iter().filter(|unit| unit.skipped.is_none()) {
        let (Some(group), Some(fingerprint)) = (&unit.group, &unit.fingerprint) else {
            continue;
        };
        let older: Vec<(i64, String, String, String)> = sqlx::query_as(
            "SELECT id, status, kind, fingerprint FROM verify_runs \
             WHERE status IN (?, ?) AND origin = ? AND project_id = ? AND worktree = ? \
             AND group_name = ? AND kind IS NOT NULL AND fingerprint IS NOT NULL \
             AND requested_by NOT IN ('postgate', 'flake-check', 'bisect', 'probe') \
             AND origin_id IN (SELECT q.id FROM verify_requests q WHERE q.id < ? AND q.caller = ?)",
        )
        .bind(STATUS_QUEUED)
        .bind(STATUS_RUNNING)
        .bind(ORIGIN_VERIFY)
        .bind(project_id)
        .bind(worktree)
        .bind(group)
        .bind(request_id)
        .bind(caller)
        .fetch_all(pool)
        .await?;
        for (id, status, old_kind, old) in older {
            if !is_stale(&old_kind, &old, kind, fingerprint) {
                continue;
            }
            // A `running` row is ended only when its tree can be killed and it executes nothing.
            let driver = if status == STATUS_RUNNING {
                let Some(driver) = executor.filter(|ex| ex.cancels.contains(id)) else {
                    continue;
                };
                if !broker_wait::is_queued(pool, id).await {
                    continue;
                }
                Some(driver)
            } else {
                None
            };
            // The status and the join are conditions of the write itself, so a claim, a finish or
            // a join that lands after the read above wins.
            let query = sqlx::query(
                "UPDATE verify_runs SET status = ?, finished_at = ?, output_tail = ? \
                 WHERE id = ? AND status = ? \
                 AND NOT EXISTS (SELECT 1 FROM verify_requests o, json_each(o.plan) j \
                                 WHERE o.id > verify_runs.origin_id \
                                 AND json_extract(j.value, '$.run_id') = verify_runs.id)",
            )
            .bind(STATUS_SUPERSEDED)
            .bind(chrono::Utc::now().to_rfc3339())
            .bind(&reason)
            .bind(id)
            .bind(&status);
            let written =
                crate::execution::job::recorded::record_unfinished(pool, "superseded", query)
                    .await?
                    .rows_affected();
            // The row is closed before the kill, so the unit's own finish cannot overwrite it.
            if written == 1
                && let Some(driver) = driver
            {
                cancel::signal_unit(driver, id);
            }
            ended += written;
        }
    }
    Ok(ended)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::verify::runs::{self as runs, Request, STATUS_PASSED, STATUS_RUNNING};
    use crate::verify::store;

    fn planned(group: &str, fingerprint: &str, run_id: Option<i64>) -> PlannedUnit {
        PlannedUnit {
            group: Some(group.to_owned()),
            argv: vec!["run".to_owned(), group.to_owned()],
            why: "paths: a".to_owned(),
            fingerprint: Some(fingerprint.to_owned()),
            cacheable: true,
            run_id,
            cached_from: None,
            skipped: None,
        }
    }

    async fn newer(pool: &SqlitePool, caller: &str) -> i64 {
        store::insert_request(
            pool,
            &store::NewRequest {
                project_id: "p",
                worktree: "/wt",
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

    /// A request row plus one queued unit of `group` at `fingerprint`, tied to it as its plan says.
    async fn seed(
        pool: &SqlitePool,
        caller: &str,
        requested_by: &str,
        group: &str,
        fingerprint: &str,
    ) -> (i64, i64) {
        let request = newer(pool, caller).await;
        let unit = runs::enqueue(
            pool,
            &Request {
                project_id: Some("p".to_owned()),
                worktree: "/wt".to_owned(),
                scope: "scope".to_owned(),
                origin: ORIGIN_VERIFY.to_owned(),
                origin_id: Some(request),
                requested_by: requested_by.to_owned(),
                group_name: Some(group.to_owned()),
                kind: Some("test".to_owned()),
                argv: vec!["run".to_owned(), group.to_owned()],
                fingerprint: Some(fingerprint.to_owned()),
                priority: 2,
                weight: 1,
                timeout_ms: 1000,
            },
            100,
        )
        .await
        .unwrap()
        .id;
        store::set_plan(pool, request, &[planned(group, fingerprint, Some(unit))])
            .await
            .unwrap();
        (request, unit)
    }

    async fn status(pool: &SqlitePool, unit: i64) -> String {
        runs::get(pool, unit).await.unwrap().unwrap().status
    }

    #[tokio::test]
    async fn a_newer_head_of_the_same_job_supersedes_its_queued_unit_with_a_reason() {
        let pool = crate::testdb::fresh_pool().await;
        let (_, old) = seed(&pool, "job:1", "scope", "core", "fp-old").await;
        let request = newer(&pool, "job:1").await;
        let units = [planned("core", "fp-new", Some(999))];
        let ended = supersede_older(&pool, request, "p", "/wt", "test", "job:1", &units)
            .await
            .unwrap();
        assert_eq!(ended, 1);
        let state = runs::get(&pool, old).await.unwrap().unwrap();
        assert_eq!(state.status, STATUS_SUPERSEDED);
        assert_eq!(
            state.output_tail.as_deref(),
            Some(format!("superseded by request #{request}").as_str())
        );
    }

    #[tokio::test]
    async fn a_running_unit_is_left_to_finish() {
        let pool = crate::testdb::fresh_pool().await;
        let (_, old) = seed(&pool, "run:4", "scope", "core", "fp-old").await;
        runs::claim(&pool, old).await.unwrap().unwrap();
        let request = newer(&pool, "run:4").await;
        let units = [planned("core", "fp-new", Some(999))];
        let ended = supersede_older(&pool, request, "p", "/wt", "test", "run:4", &units)
            .await
            .unwrap();
        assert_eq!(ended, 0);
        assert_eq!(status(&pool, old).await, STATUS_RUNNING);
        runs::finish(&pool, old, STATUS_PASSED, Some(0), 1, None)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn another_callers_ticket_the_owner_and_the_post_merge_family_are_never_cancelled() {
        let pool = crate::testdb::fresh_pool().await;
        let (_, other_job) = seed(&pool, "job:2", "scope", "core", "fp-old").await;
        let (_, owner) = seed(&pool, "owner", "scope", "hooks", "fp-old").await;
        let (_, postgate) = seed(&pool, "postgate", "postgate", "shell", "fp-old").await;
        let (_, probe) = seed(&pool, "probe", "probe", "tauri", "fp-old").await;
        let units = ["core", "hooks", "shell", "tauri"].map(|g| planned(g, "fp-new", Some(999)));
        let request = newer(&pool, "job:1").await;
        let ended = supersede_older(&pool, request, "p", "/wt", "test", "job:1", &units)
            .await
            .unwrap();
        assert_eq!(ended, 0);
        // The owner label is shared by every session: even an owner asking again keeps them.
        let owner_request = newer(&pool, "owner").await;
        let ended = supersede_older(&pool, owner_request, "p", "/wt", "test", "owner", &units)
            .await
            .unwrap();
        assert_eq!(ended, 0);
        for unit in [other_job, owner, postgate, probe] {
            assert_eq!(status(&pool, unit).await, STATUS_QUEUED);
        }
    }

    #[tokio::test]
    async fn the_same_fingerprint_and_a_unit_another_request_joined_are_kept() {
        let pool = crate::testdb::fresh_pool().await;
        let (_, same) = seed(&pool, "job:1", "scope", "core", "fp-same").await;
        let (_, joined) = seed(&pool, "job:1", "scope", "hooks", "fp-old").await;
        // Another request's plan points at the second unit: it joined it, and still needs it.
        let sharer = newer(&pool, "job:9").await;
        store::set_plan(&pool, sharer, &[planned("hooks", "fp-old", Some(joined))])
            .await
            .unwrap();
        let request = newer(&pool, "job:1").await;
        let units = [
            planned("core", "fp-same", Some(same)),
            planned("hooks", "fp-new", Some(999)),
        ];
        let ended = supersede_older(&pool, request, "p", "/wt", "test", "job:1", &units)
            .await
            .unwrap();
        assert_eq!(ended, 0);
        assert_eq!(status(&pool, same).await, STATUS_QUEUED);
        assert_eq!(status(&pool, joined).await, STATUS_QUEUED);
    }

    /// A claimed unit of `job:1` at `fp-old` that an executor drives, whose last output line is
    /// `line`: the unit, the executor, its cancel handle and the tracked command. The unit is
    /// moved to the worktree `root`, because the broker wait is kept process-wide by worktree and
    /// unit id, and the ids of parallel tests collide.
    async fn driven(
        pool: &SqlitePool,
        root: &std::path::Path,
        line: &str,
    ) -> (
        i64,
        std::sync::Arc<Executor>,
        std::sync::Arc<tokio::sync::Notify>,
        std::sync::Arc<broker_wait::Command>,
    ) {
        let (_, unit) = seed(pool, "job:1", "scope", "core", "fp-old").await;
        runs::claim(pool, unit).await.unwrap().unwrap();
        let worktree = root.to_string_lossy().into_owned();
        sqlx::query("UPDATE verify_runs SET worktree = ? WHERE id = ?")
            .bind(&worktree)
            .bind(unit)
            .execute(pool)
            .await
            .unwrap();
        let executor = Executor::new(
            pool.clone(),
            crate::config::VerifyConfig::default(),
            Some(root.to_path_buf()),
        );
        let cancel = executor.cancels.register(unit);
        let command = broker_wait::track(&worktree, unit);
        command.line(line);
        (unit, executor, cancel, command)
    }

    /// `job:1` asks for `core` again at a newer fingerprint, in the worktree `root`.
    async fn ask_again(executor: &Executor, pool: &SqlitePool, root: &std::path::Path) -> u64 {
        let request = newer(pool, "job:1").await;
        let units = [planned("core", "fp-new", Some(999))];
        let worktree = root.to_string_lossy().into_owned();
        supersede_with(
            Some(executor),
            pool,
            request,
            "p",
            &worktree,
            "test",
            "job:1",
            &units,
        )
        .await
        .unwrap()
    }

    /// Whether the unit's task was told to drop its runner, which kills the process tree.
    async fn signalled(cancel: &tokio::sync::Notify) -> bool {
        tokio::select! {
            biased;
            () = cancel.notified() => true,
            () = std::future::ready(()) => false,
        }
    }

    #[tokio::test]
    async fn a_running_unit_that_only_waits_in_the_broker_is_superseded_and_killed() {
        let pool = crate::testdb::fresh_pool().await;
        let root = tempfile::tempdir().unwrap();
        let line = "heavy: queued, position 2 in the queue";
        let (old, ex, cancel, _command) = driven(&pool, root.path(), line).await;
        assert_eq!(ask_again(&ex, &pool, root.path()).await, 1);
        assert_eq!(status(&pool, old).await, STATUS_SUPERSEDED);
        assert!(signalled(&cancel).await);
    }

    #[tokio::test]
    async fn a_unit_that_really_executes_survives_a_newer_head() {
        let pool = crate::testdb::fresh_pool().await;
        let root = tempfile::tempdir().unwrap();
        let line = "heavy: admitted after 4s in the queue";
        let (old, ex, cancel, _command) = driven(&pool, root.path(), line).await;
        assert_eq!(ask_again(&ex, &pool, root.path()).await, 0);
        assert_eq!(status(&pool, old).await, STATUS_RUNNING);
        assert!(!signalled(&cancel).await);
    }

    #[tokio::test]
    async fn a_broker_waiting_unit_another_request_joined_survives() {
        let pool = crate::testdb::fresh_pool().await;
        let root = tempfile::tempdir().unwrap();
        let line = "heavy: queued, position 2 in the queue";
        let (old, ex, cancel, _command) = driven(&pool, root.path(), line).await;
        let sharer = newer(&pool, "job:9").await;
        store::set_plan(&pool, sharer, &[planned("core", "fp-old", Some(old))])
            .await
            .unwrap();
        assert_eq!(ask_again(&ex, &pool, root.path()).await, 0);
        assert_eq!(status(&pool, old).await, STATUS_RUNNING);
        assert!(!signalled(&cancel).await);
    }

    #[tokio::test]
    async fn a_request_of_the_other_kind_at_a_newer_head_supersedes_the_older_unit() {
        let pool = crate::testdb::fresh_pool().await;
        let (_, old) = seed(&pool, "job:1", "scope", "core", "fp-old").await;
        let request = newer(&pool, "job:1").await;
        let units = [planned("core", "fp-new", Some(999))];
        let ended = supersede_older(&pool, request, "p", "/wt", "check", "job:1", &units)
            .await
            .unwrap();
        assert_eq!(ended, 1);
        assert_eq!(status(&pool, old).await, STATUS_SUPERSEDED);
    }

    #[tokio::test]
    async fn the_other_kind_over_the_same_content_keeps_the_unit_whatever_its_tier() {
        let pool = crate::testdb::fresh_pool().await;
        let fast = gate_tier::keyed(gate_tier::Tier::Fast, "fp".to_owned());
        let (_, all_unit) = seed(&pool, "job:1", "scope", "core", "fp").await;
        let (_, fast_unit) = seed(&pool, "job:1", "scope", "hooks", &fast).await;
        let (_, both_fast) = seed(&pool, "job:1", "scope", "shell", &fast).await;
        let request = newer(&pool, "job:1").await;
        let units = [
            planned("core", &fast, Some(999)),
            planned("hooks", "fp", Some(999)),
            planned("shell", &fast, Some(999)),
        ];
        let ended = supersede_older(&pool, request, "p", "/wt", "check", "job:1", &units)
            .await
            .unwrap();
        assert_eq!(ended, 0);
        for unit in [all_unit, fast_unit, both_fast] {
            assert_eq!(status(&pool, unit).await, STATUS_QUEUED);
        }
    }

    #[tokio::test]
    async fn the_ticket_of_a_superseded_unit_is_done_and_neither_passed_nor_failed() {
        let pool = crate::testdb::fresh_pool().await;
        let (old_request, _) = seed(&pool, "job:1", "scope", "core", "fp-old").await;
        let request = newer(&pool, "job:1").await;
        let units = [planned("core", "fp-new", Some(999))];
        supersede_older(&pool, request, "p", "/wt", "test", "job:1", &units)
            .await
            .unwrap();
        // A waiter on the old ticket gets an answer at once instead of waiting for a unit that
        // will never run.
        let (ticket, _) = crate::verify::wait_ticket_with(
            &pool,
            None,
            old_request,
            std::time::Duration::from_secs(5),
            false,
        )
        .await
        .unwrap()
        .unwrap();
        assert!(ticket.done);
        assert_eq!(ticket.verdict.as_deref(), Some("superseded"));
        assert_eq!(ticket.units[0].status, STATUS_SUPERSEDED);
        assert_eq!(
            ticket.units[0].skipped_reason.as_deref(),
            Some(format!("superseded by request #{request}").as_str())
        );
    }
}
