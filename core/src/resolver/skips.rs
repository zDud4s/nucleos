//! Rows the resolver loop passes over: for a while, or for one pass.
//!
//! `next_conflict_except` is `ORDER BY id LIMIT 1`, and `launch_once` starts at most one resolution a
//! pass. A head row that is refused WITHOUT spending an attempt therefore stays the head for ever
//! and, unless it is passed over, no younger escalated merge is ever looked at.
//!
//! Which refusals are the row's, and which are not:
//! - **The row's own** — its stored operation does not parse, or parses as something other than a
//!   merge. Nothing about the project, the disk or the plan will change that on the next tick, and
//!   the next row is unaffected, so the row is skipped here for `SKIP_FOR`.
//! - **The project's** — `Busy`: no run can be admitted for it now (normally its slots are taken),
//!   while another project may have room. The pass leaves out all of that project's rows
//!   (`pass_over_project`) and forgets that when it ends, because a slot may be free by the next
//!   one. `Busy` also answers for a full house or a draining daemon; then each project is asked once.
//! - **Global** — `NoRoomOnDisk`, `AccountLimit`. They describe the disk or the plan, so every other
//!   row would meet the same refusal: those end the pass and nothing is skipped.
//!
//! In memory on purpose: a restart re-examines the row once, which is cheap, and no migration is
//! needed. The owner hears of a skipped row once per skip, in the feed.

use std::collections::HashMap;
use std::time::{Duration, Instant};

/// How long a refused row stays out of `next_conflict_except`. Long enough that a permanent refusal
/// costs one log line and one feed entry an hour, short enough that a row somebody repaired is
/// picked up again without a restart.
const SKIP_FOR: Duration = Duration::from_secs(60 * 60);

#[cfg(not(test))]
static SKIPPED: std::sync::Mutex<Option<HashMap<i64, Instant>>> = std::sync::Mutex::new(None);

// The set is keyed by row id and every test database numbers its rows from 1, so under test each
// thread has its own (as `shutdown` does with draining): a row one test refuses is not another's.
#[cfg(test)]
thread_local! {
    static SKIPPED_IN_THIS_TEST: std::cell::RefCell<HashMap<i64, Instant>> = Default::default();
}

#[cfg(not(test))]
fn with_skipped<R>(f: impl FnOnce(&mut HashMap<i64, Instant>) -> R) -> R {
    let mut guard = SKIPPED.lock().unwrap_or_else(|e| e.into_inner());
    f(guard.get_or_insert_with(HashMap::new))
}

#[cfg(test)]
fn with_skipped<R>(f: impl FnOnce(&mut HashMap<i64, Instant>) -> R) -> R {
    SKIPPED_IN_THIS_TEST.with_borrow_mut(f)
}

/// The ids currently set aside; forgets the ones whose time is up.
pub(super) fn active() -> Vec<i64> {
    with_skipped(|map| {
        let now = Instant::now();
        map.retain(|_, until| *until > now);
        map.keys().copied().collect()
    })
}

/// Takes `id` back before its time is up, once what refused it is gone.
pub(super) fn clear(id: i64) {
    with_skipped(|skipped| {
        skipped.remove(&id);
    });
}

/// Sets `id` aside until `until`; true when it was not already set aside.
fn skip_until(id: i64, until: Instant) -> bool {
    with_skipped(|map| {
        let now = Instant::now();
        let fresh = map.get(&id).is_none_or(|old| *old <= now);
        map.insert(id, until);
        fresh
    })
}

/// `[1,2,3]` for `json_each`, which is how a list of ids is bound to one placeholder.
pub(super) fn as_json(ids: &[i64]) -> String {
    serde_json::to_string(ids).unwrap_or_else(|_| "[]".to_owned())
}

/// Adds every escalated row of `project_id` to `skipped`, the list of ONE pass of `launch_once`;
/// nothing here outlives it. `None` when the rows could not be read, so the pass ends rather than
/// asking the same project again.
pub(super) async fn pass_over_project(
    pool: &sqlx::SqlitePool,
    project_id: &str,
    skipped: &mut Vec<i64>,
) -> Option<()> {
    let rows: sqlx::Result<Vec<i64>> = sqlx::query_scalar(
        "SELECT id FROM vcs_requests WHERE project_id = ? AND status = 'escalated'",
    )
    .bind(project_id)
    .fetch_all(pool)
    .await;
    match rows {
        Ok(ids) => {
            skipped.extend(ids);
            Some(())
        }
        Err(error) => {
            tracing::warn!(%error, project_id, "resolver: could not pass over a full project");
            None
        }
    }
}

/// A refusal that is about the row itself: sets it aside, says why in the log, and — the first time
/// — tells the owner in the feed, because nothing else will ever start this conflict. Returns `None`
/// so `launch_once` can `return` it.
pub(super) async fn refuse_row(
    pool: &sqlx::SqlitePool,
    candidate: &super::Candidate,
    why: &str,
) -> Option<i64> {
    tracing::warn!(
        vcs_request_id = candidate.id,
        why,
        "resolver: an escalated merge cannot be started; setting it aside so the next one can be"
    );
    if skip_until(candidate.id, Instant::now() + SKIP_FOR) {
        let _ = crate::feed::append(
            pool,
            Some(candidate.project_id.as_str()),
            "vcs_resolution_skipped",
            &format!(
                "the resolver cannot start vcs request {} ({why}); it is set aside and needs a person",
                candidate.id
            ),
            None,
            Some(&crate::feed::Subject::Vcs(candidate.id)),
        )
        .await;
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_skipped_id_is_listed_until_its_time_is_up() {
        let (live, gone) = (9_000_001, 9_000_002);
        assert!(skip_until(live, Instant::now() + Duration::from_secs(60)));
        assert!(skip_until(gone, Instant::now() - Duration::from_secs(1)));
        let ids = active();
        assert!(ids.contains(&live));
        assert!(!ids.contains(&gone), "an expired skip is forgotten");
        // A second skip of a live id is not news; of an expired one it is.
        assert!(!skip_until(live, Instant::now() + Duration::from_secs(60)));
        assert!(skip_until(gone, Instant::now() + Duration::from_secs(60)));
    }

    #[test]
    fn ids_bind_as_a_json_array() {
        assert_eq!(as_json(&[]), "[]");
        assert_eq!(as_json(&[3, 5]), "[3,5]");
    }
}
