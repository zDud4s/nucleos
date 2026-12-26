//! Whether a running unit's current command is waiting in the heavy broker or is really executing.
//!
//! A row turns `running` when the executor claims it, but `gates.sh` then queues each cargo step in
//! the broker on its own, so a `running` unit may be executing nothing. The broker says so in the
//! unit's output: each `heavy.py` process prints `heavy: queued ...` (or `heavy: waiting ...`) while
//! it waits and `heavy: admitted ...` once it starts, so the last line tells, command by command.
//! The lines are used rather than new markers because `gates.sh` runs the main checkout's
//! `heavy.py`, and the `.seen`/`.started` markers stay what the warm-dir sweep reads.
//!
//! Any other line, or no information at all (a daemon restart, a unit that printed nothing), means
//! executing. The state is in memory: the executor and its readers share the daemon process.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LazyLock, Mutex, PoisonError, Weak};

use sqlx::SqlitePool;

use crate::verify::cancel;
use crate::verify::exec::Executor;
use crate::verify::plan::Ticket;
use crate::verify::runs::{STATUS_QUEUED, STATUS_RUNNING};

const QUEUE_LINES: [&str; 2] = ["heavy: queued", "heavy: waiting"];

/// The current command of one unit run. The unit's output watch owns it, so it is gone with the run.
#[derive(Default)]
pub(crate) struct Command(AtomicBool);

impl Command {
    /// Reads one non-empty, trimmed line of the unit's output.
    pub(crate) fn line(&self, text: &str) {
        let queued = QUEUE_LINES.iter().any(|prefix| text.starts_with(prefix));
        self.0.store(queued, Ordering::Relaxed);
    }

    fn queued(&self) -> bool {
        self.0.load(Ordering::Relaxed)
    }
}

/// Keyed by worktree as well as unit id: ids are only unique within one database.
type Units = HashMap<(String, i64), Weak<Command>>;

static UNITS: LazyLock<Mutex<Units>> = LazyLock::new(Mutex::default);

/// Starts tracking a run of `unit`, replacing what an earlier run of it left.
pub(crate) fn track(worktree: &str, unit: i64) -> Arc<Command> {
    let command = Arc::new(Command::default());
    let mut units = UNITS.lock().unwrap_or_else(PoisonError::into_inner);
    units.retain(|_, held| held.strong_count() > 0);
    units.insert((worktree.to_owned(), unit), Arc::downgrade(&command));
    command
}

/// Whether `unit` is running and its current command waits in the broker queue. A storage error
/// reads as `false`: with no information a unit is taken to execute.
pub async fn is_queued(pool: &SqlitePool, unit: i64) -> bool {
    let worktree: Option<String> =
        sqlx::query_scalar("SELECT worktree FROM verify_runs WHERE id = ? AND status = ?")
            .bind(unit)
            .bind(STATUS_RUNNING)
            .fetch_optional(pool)
            .await
            .ok()
            .flatten();
    let Some(worktree) = worktree else {
        return false;
    };
    let units = UNITS.lock().unwrap_or_else(PoisonError::into_inner);
    units
        .get(&(worktree, unit))
        .and_then(Weak::upgrade)
        .is_some_and(|command| command.queued())
}

/// Whether any unit of `ticket` is really executing: `running` and not waiting in the broker.
pub async fn holds_slot(pool: &SqlitePool, ticket: &Ticket) -> bool {
    for unit in &ticket.units {
        if unit.status != STATUS_RUNNING {
            continue;
        }
        match unit.run_id {
            Some(id) if is_queued(pool, id).await => {}
            _ => return true,
        }
    }
    false
}

/// Cancels the units of ticket `ticket_id` that only wait, in the executor queue or in the broker,
/// killing the process tree of the latter. Executing units are left alone, and so is a unit that a
/// request of another worktree shares. Returns the ids ended.
///
/// With no executor installed nothing is driven, and nothing is done.
pub async fn withdraw_queued(pool: &SqlitePool, ticket_id: i64) -> sqlx::Result<Vec<i64>> {
    match crate::verify::installed() {
        Some(executor) => withdraw_with(&executor, pool, ticket_id).await,
        None => Ok(Vec::new()),
    }
}

async fn withdraw_with(
    executor: &Executor,
    pool: &SqlitePool,
    ticket_id: i64,
) -> sqlx::Result<Vec<i64>> {
    let Some(request) = crate::verify::store::get_request(pool, ticket_id).await? else {
        return Ok(Vec::new());
    };
    let mut ended = Vec::new();
    let planned: Vec<i64> = request
        .plan
        .iter()
        .filter(|unit| unit.skipped.is_none() && unit.cached_from.is_none())
        .filter_map(|unit| unit.run_id)
        .collect();
    for id in planned {
        let row: Option<(String, String)> =
            sqlx::query_as("SELECT status, worktree FROM verify_runs WHERE id = ?")
                .bind(id)
                .fetch_optional(pool)
                .await?;
        let Some((status, worktree)) = row else {
            continue;
        };
        let waits = status == STATUS_QUEUED || is_queued(pool, id).await;
        if !waits || worktree != request.worktree {
            continue;
        }
        let shared: bool = sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM verify_requests o, json_each(o.plan) j \
             WHERE o.worktree <> ? AND json_extract(j.value, '$.run_id') = ?)",
        )
        .bind(&request.worktree)
        .bind(id)
        .fetch_one(pool)
        .await?;
        if shared {
            continue;
        }
        if matches!(
            cancel::cancel(executor, id).await?,
            cancel::Outcome::Queued | cancel::Outcome::Running | cancel::Outcome::Ghost
        ) {
            ended.push(id);
        }
    }
    Ok(ended)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::VerifyConfig;
    use crate::verify::runs::{self as verify_runs, Request, STATUS_ERRORED};

    async fn executor(root: &std::path::Path) -> Arc<Executor> {
        Executor::new(
            crate::testdb::fresh_pool().await,
            VerifyConfig::default(),
            Some(root.to_path_buf()),
        )
    }

    async fn unit(ex: &Executor, worktree: &str, group: &str, claimed: bool) -> i64 {
        let request = Request {
            project_id: Some("proj".to_owned()),
            worktree: worktree.to_owned(),
            scope: verify_runs::SCOPE_FULL.to_owned(),
            origin: verify_runs::ORIGIN_RUN.to_owned(),
            origin_id: Some(1),
            requested_by: "agent".to_owned(),
            group_name: Some(group.to_owned()),
            kind: Some("test".to_owned()),
            argv: vec!["git".to_owned(), group.to_owned()],
            fingerprint: None,
            priority: verify_runs::PRIORITY_INTERACTIVE,
            weight: 0,
            timeout_ms: 0,
        };
        let id = ex.submit(request).await.unwrap().id;
        if claimed {
            verify_runs::claim(&ex.pool, id).await.unwrap().unwrap();
        }
        id
    }

    async fn ticket(pool: &SqlitePool, worktree: &str, units: &[i64]) -> i64 {
        let plan: Vec<_> = units
            .iter()
            .map(|id| {
                serde_json::json!({
                    "group": null, "argv": ["git"], "why": "", "fingerprint": null,
                    "cacheable": false, "run_id": id, "cached_from": null, "skipped": null,
                })
            })
            .collect();
        sqlx::query_scalar(
            "INSERT INTO verify_requests (project_id, worktree, kind, scope, priority, caller, \
             created_at, plan) VALUES ('proj', ?, 'test', 'full', 0, 'agent', '', ?) RETURNING id",
        )
        .bind(worktree)
        .bind(serde_json::Value::Array(plan).to_string())
        .fetch_one(pool)
        .await
        .unwrap()
    }

    async fn holds(pool: &SqlitePool, ticket: i64) -> bool {
        let (ticket, _) = crate::verify::read_ticket_with(pool, None, ticket, false)
            .await
            .unwrap()
            .unwrap();
        holds_slot(pool, &ticket).await
    }

    #[tokio::test]
    async fn a_unit_holds_a_slot_only_while_its_command_is_not_queued() {
        let root = tempfile::tempdir().unwrap();
        let wt = root.path().to_string_lossy().into_owned();
        let ex = executor(root.path()).await;
        let id = unit(&ex, &wt, "core", true).await;
        let ticket = ticket(&ex.pool, &wt, &[id]).await;
        // No information: counted.
        assert!(holds(&ex.pool, ticket).await);
        let command = track(&wt, id);
        for (line, executing) in [
            ("heavy: queued, position 3 in the queue", false),
            ("heavy: admitted after 40s in the queue", true),
            ("    Checking nucleos-core", true),
            // The next step queues again.
            ("heavy: queued, waiting for a free cargo target slot", false),
            ("heavy: waiting for the result of queued run 7", false),
        ] {
            command.line(line);
            assert_eq!(holds(&ex.pool, ticket).await, executing, "{line}");
        }
        // The run ended (a requeue): what it said is gone with it.
        drop(command);
        assert!(!is_queued(&ex.pool, id).await);
    }

    #[tokio::test]
    async fn one_executing_unit_is_enough() {
        let root = tempfile::tempdir().unwrap();
        let wt = root.path().to_string_lossy().into_owned();
        let ex = executor(root.path()).await;
        let queued = unit(&ex, &wt, "core", true).await;
        let hooks = unit(&ex, &wt, "hooks", true).await;
        let ticket = ticket(&ex.pool, &wt, &[queued, hooks]).await;
        let command = track(&wt, queued);
        command.line("heavy: queued, position 1 in the queue");
        assert!(holds(&ex.pool, ticket).await);
    }

    #[tokio::test]
    async fn withdrawing_ends_only_the_units_that_wait_and_are_not_shared() {
        let root = tempfile::tempdir().unwrap();
        let wt = root.path().to_string_lossy().into_owned();
        let ex = executor(root.path()).await;
        let waiting = unit(&ex, &wt, "a", false).await;
        let brokered = unit(&ex, &wt, "b", true).await;
        let executing = unit(&ex, &wt, "c", true).await;
        let shared = unit(&ex, &wt, "d", false).await;
        let mine = ticket(&ex.pool, &wt, &[waiting, brokered, executing, shared]).await;
        ticket(&ex.pool, "another-worktree", &[shared]).await;
        let command = track(&wt, brokered);
        command.line("heavy: queued, position 1 in the queue");

        let ended = withdraw_with(&ex, &ex.pool, mine).await.unwrap();

        assert_eq!(ended, vec![waiting, brokered]);
        for (id, status) in [
            (waiting, STATUS_ERRORED),
            (brokered, STATUS_ERRORED),
            (executing, STATUS_RUNNING),
            (shared, STATUS_QUEUED),
        ] {
            assert_eq!(ex.get(id).await.unwrap().unwrap().status, status, "{id}");
        }
    }
}
