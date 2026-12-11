//! What `land_finished` asks about one finished resolution (moved out of `resolver.rs`): whether its
//! request is moot or already queued, what head its worktree holds, and the once-only announcement
//! of a refusal. Each answers one question and writes nothing but the announcement.

use super::Finished;
use crate::execution::land::RESOLUTION_FAILED_KIND;

/// The first 8 characters of a commit id, enough to tell one head from the next in a sentence.
pub(super) fn short_head(head: &str) -> &str {
    head.get(..8).unwrap_or(head)
}

/// Announces `summary` as a failed resolution unless the very same line was announced before.
///
/// The feed row is written at once, whatever the calendar says: only mail waits for it (spec
/// 2026-08-01-calendario-local-design D14).
///
/// "Before" is read from the `feed` (never pruned) and `pending_notifications` (delivered or not;
/// rows queued before this notice became immediate must not be announced again), so it survives a
/// daemon restart, which empties the in-memory brake in `land_finished`. A failed lookup announces
/// anyway: a repeated line costs less than a silent one.
pub(super) async fn announce_once(pool: &sqlx::SqlitePool, summary: &str) {
    let already: Result<bool, sqlx::Error> = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM feed WHERE kind = ?1 AND summary = ?2)
             OR EXISTS (SELECT 1 FROM pending_notifications WHERE kind = ?1 AND summary = ?2)",
    )
    .bind(RESOLUTION_FAILED_KIND)
    .bind(summary)
    .fetch_one(pool)
    .await;
    match already {
        Ok(true) => return,
        Ok(false) => {}
        Err(error) => {
            tracing::warn!(%error, "resolver: could not check whether a resolution was announced");
        }
    }
    // Immediate: only mail waits for the calendar (spec 2026-08-01-calendario-local-design D14).
    if let Err(error) =
        crate::feed::append(pool, None, RESOLUTION_FAILED_KIND, summary, None, None).await
    {
        tracing::warn!(%error, "resolver: could not notify about a failed resolution");
    }
}

/// Whether an escalated merge has nothing left to resolve: its source branch no longer exists, or is
/// already an ancestor of its target. Any doubt answers `false`, so the request is announced.
pub(super) async fn request_is_moot(pool: &sqlx::SqlitePool, row: &Finished) -> bool {
    let Ok(crate::execution::vcs::Op::Merge { source, target }) =
        crate::execution::vcs::Op::from_stored(&row.op, &row.args)
    else {
        return false;
    };
    let Ok(repo) = crate::execution::vcs::resolve_repo(pool, &row.project_id).await else {
        return false;
    };
    let root = std::path::PathBuf::from(repo.root());
    // `branch_exists` answers `false` for a directory git cannot read, and "gone" must mean the
    // branch is gone, not that the repository moved.
    if !root.join(".git").exists() {
        return false;
    }
    let deadline = std::time::Instant::now() + crate::execution::git_exec::OPERATION_TIMEOUT;
    match crate::execution::git_exec::branch_exists(&root, source.as_str(), deadline).await {
        Ok(false) => return true,
        Ok(true) => {}
        Err(_) => return false,
    }
    match crate::execution::git_exec::branch_exists(&root, target.as_str(), deadline).await {
        Ok(true) => {}
        _ => return false,
    }
    crate::execution::git_exec::is_ancestor(&root, source.as_str(), target.as_str(), deadline)
        .await
        .unwrap_or(false)
}

/// Whether the project's queue already holds a merge whose source is `branch`, in any status.
///
/// `args` is JSON, so the substring filter only narrows the rows; the parse decides.
pub(super) async fn branch_already_queued(
    pool: &sqlx::SqlitePool,
    project_id: &str,
    branch: &str,
) -> sqlx::Result<bool> {
    let stored: Vec<String> = sqlx::query_scalar(
        "SELECT args FROM vcs_requests
          WHERE project_id = ? AND op = 'merge' AND instr(args, ?) > 0",
    )
    .bind(project_id)
    .bind(branch)
    .fetch_all(pool)
    .await?;
    Ok(stored.iter().any(|args| {
        matches!(
            crate::execution::vcs::Op::from_stored("merge", args),
            Ok(crate::execution::vcs::Op::Merge { source, .. }) if source.as_str() == branch
        )
    }))
}

/// The HEAD of a worktree that holds a finished merge: no `MERGE_HEAD`, a second parent, and not
/// the base the tree was opened on. `None` for anything else, including a git that would not run.
pub(super) async fn finished_merge_head(
    path: &std::path::Path,
    base_sha: Option<&str>,
) -> Option<String> {
    async fn rev_parse(path: &std::path::Path, revision: &str) -> Option<String> {
        let output = crate::execution::worktree::git()
            .arg("-C")
            .arg(path)
            .args(["rev-parse", "-q", "--verify", revision])
            .output()
            .await
            .ok()?;
        if !output.status.success() {
            return None;
        }
        Some(String::from_utf8_lossy(&output.stdout).trim().to_owned())
    }
    if rev_parse(path, "MERGE_HEAD").await.is_some() {
        return None;
    }
    rev_parse(path, "HEAD^2").await?;
    let head = rev_parse(path, "HEAD").await?;
    if base_sha == Some(head.as_str()) {
        return None;
    }
    Some(head)
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::{Duration, NaiveDateTime, Utc};

    async fn count(pool: &sqlx::SqlitePool, sql: &'static str) -> i64 {
        sqlx::query_scalar(sql).fetch_one(pool).await.unwrap()
    }

    async fn book_around_now(pool: &sqlx::SqlitePool) {
        let lisbon = chrono_tz::Europe::Lisbon;
        let local: NaiveDateTime = Utc::now()
            .with_timezone(&lisbon)
            .naive_local()
            .checked_sub_signed(Duration::minutes(30))
            .expect("half an hour ago");
        crate::integrations::calendar::insert_event(
            pool,
            "in a meeting",
            local,
            120,
            lisbon,
            "human",
            None,
            None,
        )
        .await
        .expect("the event to insert");
    }

    #[tokio::test]
    async fn a_busy_calendar_does_not_hold_the_announcement() {
        let pool = crate::testdb::fresh_pool().await;
        book_around_now(&pool).await;

        announce_once(&pool, "p's conflict resolution failed").await;

        assert_eq!(
            count(
                &pool,
                "SELECT COUNT(*) FROM feed WHERE kind = 'land_resolution_failed'"
            )
            .await,
            1
        );
        assert_eq!(
            count(&pool, "SELECT COUNT(*) FROM pending_notifications").await,
            0
        );
    }

    #[tokio::test]
    async fn a_line_queued_before_is_not_announced_again() {
        let pool = crate::testdb::fresh_pool().await;
        sqlx::query(
            "INSERT INTO pending_notifications (kind, summary, queued_at) VALUES (?, 'old', 'x')",
        )
        .bind(RESOLUTION_FAILED_KIND)
        .execute(&pool)
        .await
        .unwrap();

        announce_once(&pool, "old").await;

        assert_eq!(count(&pool, "SELECT COUNT(*) FROM feed").await, 0);
    }
}
