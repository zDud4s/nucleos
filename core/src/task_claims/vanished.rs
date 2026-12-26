//! Closes the tickets whose subject is gone: the file, the branch or the migration collision a
//! ticket is about.
//!
//! [`subject_vanished`] and [`close_if_vanished`] judge one ticket (a launcher can ask before it
//! launches); [`close_vanished_at`] sweeps every live one, run by `autoclose::close_stale`.
//!
//! Fail-open: any git or lookup error, and any key kind with no rule here, leaves the ticket open.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use chrono::{DateTime, Utc};
use sqlx::SqlitePool;

use super::{Closer, Status, TaskRow, store};
use crate::execution::git_exec;
use crate::execution::land::{self, IntegrationBranch};

/// The git time one ticket may take.
const GIT_BUDGET: Duration = Duration::from_secs(10);

/// Where the numbered migrations of a `migration:` ticket live.
const MIGRATIONS_DIR: &str = "core/migrations";

/// The reason the subject of `row` is gone, or `None` when it is still there or cannot be told.
pub(crate) async fn subject_vanished(pool: &SqlitePool, row: &TaskRow) -> Option<String> {
    let root = crate::inspect::project_root(pool, &row.project_id)
        .await
        .ok()
        .flatten()
        .map(PathBuf::from)?;
    // `branch_exists` answers `false` for a directory git cannot read, and "gone" must mean the
    // branch is gone, not that the repository moved: no `.git`, no verdict.
    if !root.join(".git").exists() {
        return None;
    }
    let deadline = Instant::now() + GIT_BUDGET;
    let (prefix, body) = row.key.as_str().split_once(':')?;
    match prefix {
        "file" | "test" => {
            path_vanished(pool, &row.project_id, &root, row.key.path()?, deadline).await
        }
        "conflict" => {
            let (source, target) = body.split_once("->")?;
            conflict_vanished(&root, source, target, deadline).await
        }
        "migration" => {
            let (target, number) = body.rsplit_once(':')?;
            let branch = row.detail.get("branch").and_then(|value| value.as_str());
            collision_vanished(&root, target, number, branch, deadline).await
        }
        _ => None,
    }
}

/// A path is gone when it is in the integration branch's history and absent from its tip. One the
/// branch never had may live on a branch that has not landed yet, so it is left.
async fn path_vanished(
    pool: &SqlitePool,
    project_id: &str,
    root: &Path,
    path: &str,
    deadline: Instant,
) -> Option<String> {
    let branch = match land::integration_branch_reading(pool, project_id, deadline).await {
        Ok(IntegrationBranch::Declared { branch } | IntegrationBranch::Derived { branch }) => {
            branch
        }
        _ => return None,
    };
    if git_exec::path_on_branch(root, &branch, path, deadline)
        .await
        .ok()?
        || !git_exec::path_in_branch_history(root, &branch, path, deadline)
            .await
            .ok()?
    {
        return None;
    }
    Some(format!("{path} no longer exists on {branch}"))
}

async fn conflict_vanished(
    root: &Path,
    source: &str,
    target: &str,
    deadline: Instant,
) -> Option<String> {
    if !git_exec::branch_exists(root, source, deadline).await.ok()? {
        return Some(format!("source branch {source} no longer exists"));
    }
    let landed = git_exec::is_landed(
        root,
        &format!("refs/heads/{source}"),
        &format!("refs/heads/{target}"),
        deadline,
    )
    .await
    .ok()?;
    landed.then(|| format!("{source} is already in {target}"))
}

/// The number still collides when the target holds it twice, or the branch that reported it still
/// exists with a different file under it.
async fn collision_vanished(
    root: &Path,
    target: &str,
    number: &str,
    branch: Option<&str>,
    deadline: Instant,
) -> Option<String> {
    let on_target = migration_names(root, target, deadline).await?;
    let prefix = format!("{number}_");
    if on_target
        .iter()
        .filter(|name| name.starts_with(&prefix))
        .count()
        > 1
    {
        return None;
    }
    let branch = branch?;
    if git_exec::branch_exists(root, branch, deadline).await.ok()? {
        let on_branch = migration_names(root, branch, deadline).await?;
        // A file under the number that only one side has, while the target holds the number too.
        if on_target.iter().any(|name| name.starts_with(&prefix))
            && on_branch
                .iter()
                .any(|name| name.starts_with(&prefix) && !on_target.contains(name))
        {
            return None;
        }
    }
    Some(format!("migration {number} no longer collides on {target}"))
}

async fn migration_names(root: &Path, branch: &str, deadline: Instant) -> Option<Vec<String>> {
    let rev = format!("refs/heads/{branch}");
    git_exec::list_dir_names(root, &rev, MIGRATIONS_DIR, deadline)
        .await
        .ok()
}

/// Whether a holder is working `row` right now.
async fn held(pool: &SqlitePool, row: &TaskRow, now: DateTime<Utc>) -> sqlx::Result<bool> {
    if row.status != Status::Claimed {
        return Ok(false);
    }
    let mut conn = pool.acquire().await?;
    store::is_live_on(&mut conn, row, now).await
}

/// Closes `row`, with a note naming the reason, when its subject is gone and no live holder works
/// it. Returns whether it was closed.
pub(crate) async fn close_if_vanished(
    pool: &SqlitePool,
    row: &TaskRow,
    now: DateTime<Utc>,
) -> sqlx::Result<bool> {
    if held(pool, row, now).await? {
        return Ok(false);
    }
    let Some(reason) = subject_vanished(pool, row).await else {
        return Ok(false);
    };
    // Git took a while: somebody may have claimed the ticket meanwhile.
    let mut conn = pool.acquire().await?;
    let Some(current) = store::row_by_id(&mut conn, row.id).await? else {
        return Ok(false);
    };
    drop(conn);
    if held(pool, &current, now).await? {
        return Ok(false);
    }
    let note = format!("vanished: {reason}");
    store::done(pool, row.id, Closer::Resolved, &note, now).await
}

/// [`close_if_vanished`] over every live ticket of a kind it judges. Returns how many were closed.
pub(crate) async fn close_vanished_at(pool: &SqlitePool, now: DateTime<Utc>) -> sqlx::Result<u64> {
    let ids: Vec<i64> = sqlx::query_scalar(
        "SELECT id FROM task_claims
          WHERE status IN ('open', 'claimed')
            AND (task_key LIKE 'file:%' OR task_key LIKE 'test:%'
                 OR task_key LIKE 'conflict:%' OR task_key LIKE 'migration:%')
          ORDER BY id",
    )
    .fetch_all(pool)
    .await?;
    let mut closed = 0;
    for id in ids {
        let mut conn = pool.acquire().await?;
        let Some(row) = store::row_by_id(&mut conn, id).await? else {
            continue;
        };
        drop(conn);
        if close_if_vanished(pool, &row, now).await? {
            closed += 1;
        }
    }
    Ok(closed)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::execution::git_exec::testkit::{initialize_repo, space_free_tempdir};
    use crate::execution::wave::stamp;

    fn git(repo: &Path, args: &[&str]) {
        let output = std::process::Command::new("git")
            .arg("-C")
            .arg(repo)
            .args(["-c", "user.name=t", "-c", "user.email=t@t"])
            .args(args)
            .output()
            .expect("run git");
        assert!(output.status.success(), "git {args:?}: {output:?}");
    }

    fn commit_file(repo: &Path, name: &str) {
        let path = repo.join(name);
        std::fs::create_dir_all(path.parent().expect("a parent")).expect("create the folder");
        std::fs::write(&path, name).expect("write the file");
        git(repo, &["add", "--", name]);
        git(repo, &["commit", "-q", "-m", name]);
    }

    /// A repository on `master`, registered as project `proj`.
    async fn project(pool: &SqlitePool) -> (tempfile::TempDir, PathBuf) {
        let container = space_free_tempdir("nucleos-vanished-");
        let repo = container.path().join("repo");
        std::fs::create_dir_all(&repo).expect("create the repo folder");
        initialize_repo(&repo);
        git(&repo, &["branch", "-M", "master"]);
        sqlx::query(
            "INSERT INTO autopilot_state (project_id, mode, project_root, integration_branch)
             VALUES ('proj', 'active', ?, 'master')",
        )
        .bind(repo.to_string_lossy().into_owned())
        .execute(pool)
        .await
        .expect("register the project");
        (container, repo)
    }

    async fn insert_ticket(pool: &SqlitePool, key: &str, detail: &str) -> i64 {
        sqlx::query_scalar(
            "INSERT INTO task_claims (project_id, task_key, kind, title, detail, status, created_at)
             VALUES ('proj', ?, 'incident', 't', ?, 'open', ?) RETURNING id",
        )
        .bind(key)
        .bind(detail)
        .bind(stamp(Utc::now()))
        .fetch_one(pool)
        .await
        .expect("insert the ticket")
    }

    async fn row(pool: &SqlitePool, id: i64) -> TaskRow {
        let mut conn = pool.acquire().await.expect("a connection");
        store::row_by_id(&mut conn, id)
            .await
            .expect("read the ticket")
            .expect("the ticket")
    }

    async fn sweep(pool: &SqlitePool) -> u64 {
        close_vanished_at(pool, Utc::now()).await.expect("sweep")
    }

    #[tokio::test]
    async fn a_file_key_closes_once_the_path_is_deleted() {
        let pool = crate::testdb::fresh_pool().await;
        let (_container, repo) = project(&pool).await;
        commit_file(&repo, "src/a.rs");
        let id = insert_ticket(&pool, "file:src/a.rs", "{}").await;
        let never = insert_ticket(&pool, "file:src/unlanded.rs", "{}").await;

        assert_eq!(sweep(&pool).await, 0, "the path still exists");
        assert_eq!(row(&pool, id).await.status, Status::Open);

        git(&repo, &["rm", "-q", "src/a.rs"]);
        git(&repo, &["commit", "-q", "-m", "drop"]);

        assert_eq!(sweep(&pool).await, 1);
        let closed = row(&pool, id).await;
        assert_eq!(closed.status, Status::Done);
        let note = closed.close_note.unwrap_or_default();
        assert!(
            note.contains("vanished: src/a.rs no longer exists on master"),
            "note was {note:?}"
        );
        assert_eq!(row(&pool, never).await.status, Status::Open);
    }

    #[tokio::test]
    async fn a_test_key_closes_once_its_file_is_deleted() {
        let pool = crate::testdb::fresh_pool().await;
        let (_container, repo) = project(&pool).await;
        commit_file(&repo, "src/gone.rs");
        commit_file(&repo, "src/kept.rs");
        let gone = insert_ticket(&pool, "test:src/gone.rs::it_works", "{}").await;
        let kept = insert_ticket(&pool, "test:src/kept.rs::it_works", "{}").await;
        git(&repo, &["rm", "-q", "src/gone.rs"]);
        git(&repo, &["commit", "-q", "-m", "drop"]);

        assert_eq!(sweep(&pool).await, 1);
        assert_eq!(row(&pool, gone).await.status, Status::Done);
        assert_eq!(row(&pool, kept).await.status, Status::Open);
    }

    #[tokio::test]
    async fn a_conflict_key_closes_when_the_source_is_gone_or_landed() {
        let pool = crate::testdb::fresh_pool().await;
        let (_container, repo) = project(&pool).await;
        commit_file(&repo, "base.txt");
        git(&repo, &["branch", "landed"]);
        git(&repo, &["checkout", "-q", "-b", "ahead"]);
        commit_file(&repo, "ahead.txt");
        git(&repo, &["checkout", "-q", "master"]);
        let gone = insert_ticket(&pool, "conflict:deleted->master", "{}").await;
        let landed = insert_ticket(&pool, "conflict:landed->master", "{}").await;
        let ahead = insert_ticket(&pool, "conflict:ahead->master", "{}").await;

        assert_eq!(sweep(&pool).await, 2);
        assert_eq!(row(&pool, gone).await.status, Status::Done);
        assert_eq!(row(&pool, landed).await.status, Status::Done);
        assert_eq!(row(&pool, ahead).await.status, Status::Open);
    }

    #[tokio::test]
    async fn a_migration_key_closes_once_the_number_no_longer_collides() {
        let pool = crate::testdb::fresh_pool().await;
        let (_container, repo) = project(&pool).await;
        commit_file(&repo, "core/migrations/0001_base.sql");
        git(&repo, &["checkout", "-q", "-b", "feat"]);
        commit_file(&repo, "core/migrations/0002_feat.sql");
        git(&repo, &["checkout", "-q", "master"]);
        commit_file(&repo, "core/migrations/0002_master.sql");
        let id = insert_ticket(&pool, "migration:master:0002", r#"{"branch":"feat"}"#).await;

        assert_eq!(sweep(&pool).await, 0, "still colliding");

        git(&repo, &["checkout", "-q", "feat"]);
        git(
            &repo,
            &[
                "mv",
                "core/migrations/0002_feat.sql",
                "core/migrations/0003_feat.sql",
            ],
        );
        git(&repo, &["commit", "-q", "-m", "renumber"]);

        assert_eq!(sweep(&pool).await, 1);
        assert_eq!(row(&pool, id).await.status, Status::Done);
    }

    #[tokio::test]
    async fn a_live_holder_keeps_its_ticket() {
        let pool = crate::testdb::fresh_pool().await;
        let (_container, repo) = project(&pool).await;
        commit_file(&repo, "base.txt");
        let id = insert_ticket(&pool, "conflict:deleted->master", "{}").await;
        sqlx::query(
            "UPDATE task_claims SET status = 'claimed', holder_kind = 'session', holder_id = 's1',
                    lease_until = ? WHERE id = ?",
        )
        .bind(stamp(Utc::now() + chrono::Duration::minutes(30)))
        .bind(id)
        .execute(&pool)
        .await
        .expect("claim the ticket");

        assert!(
            !close_if_vanished(&pool, &row(&pool, id).await, Utc::now())
                .await
                .expect("judge the ticket")
        );
        assert_eq!(row(&pool, id).await.status, Status::Claimed);
    }

    #[tokio::test]
    async fn a_folder_git_cannot_read_closes_nothing() {
        let pool = crate::testdb::fresh_pool().await;
        sqlx::query(
            "INSERT INTO autopilot_state (project_id, mode, project_root)
             VALUES ('proj', 'active', 'C:/nucleos-no-such-folder')",
        )
        .execute(&pool)
        .await
        .expect("register the project");
        insert_ticket(&pool, "conflict:deleted->master", "{}").await;

        assert_eq!(sweep(&pool).await, 0);
    }
}
