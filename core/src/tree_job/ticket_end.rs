//! What a tree's end does to tickets.
//!
//! A LANDING on the project's integration branch closes, with `fixed by <tree id>`, every ticket it
//! names:
//!
//! - the ticket in the tree id `ticket-<n>-<anything>`: the launcher (`task_claims::launch`) starts
//!   `ticket-<n>-<attempt>` on `fix/ticket-<n>`, and retries by hand take suffixes such as `r1`;
//! - every `Fix ticket #<n>` in the tree's goal (hand-launched trees);
//! - every `Fix ticket #<n>` or `Ticket: #<n>` trailer in the subjects or bodies of the commits it
//!   landed.
//!
//! Only live tickets of the tree's own project close.
//!
//! A tree that is ABANDONED, or whose landing is `held`, gives the ticket in its id back to `open`,
//! so the launcher can try again (or park it once its cap is spent).
//!
//! A reopen never touches `launch_attempts`: the launch already counted the attempt, and counting
//! it again here would burn the cap twice for one try. Every hook is fail-open: a ticket that does
//! not close is a ticket the sweeps close later, never a reason to fail the landing or the abandon.

use std::collections::BTreeSet;
use std::path::Path;
use std::time::{Duration, Instant};

use chrono::{DateTime, Utc};
use serde_json::Value;
use sqlx::SqlitePool;

use super::driver::git;
use super::store::TreeJob;
use crate::task_claims::{Closer, Status, store};

/// How long resolving the integration branch may take before the ticket is left for a later sweep.
const INTEGRATION_LOOKUP: Duration = Duration::from_secs(20);

/// The ticket in a tree id of the shape `ticket-<n>-<anything>`; any other id (a feature tree,
/// `ticket-<n>` the decision id) is not a ticket's tree.
fn ticket_id_of(tree_id: &str) -> Option<i64> {
    let rest = tree_id.strip_prefix("ticket-")?;
    let (id, suffix) = rest.split_once('-')?;
    if suffix.is_empty() || !id.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    id.parse().ok()
}

/// Every `<n>` that `text` names as `Fix ticket #<n>` or as a `Ticket: #<n>` trailer, in any
/// letter case.
pub fn tickets_named(text: &str) -> BTreeSet<i64> {
    const PHRASES: [&str; 2] = ["fix ticket #", "ticket: #"];
    let text = text.to_ascii_lowercase();
    let in_word = |c: Option<char>| c.is_some_and(char::is_alphanumeric);
    PHRASES
        .iter()
        .flat_map(|phrase| text.match_indices(phrase).map(|(at, _)| (at, phrase.len())))
        .filter_map(|(at, len)| {
            let rest = &text[at + len..];
            let end = rest
                .find(|c: char| !c.is_ascii_digit())
                .unwrap_or(rest.len());
            if in_word(text[..at].chars().next_back()) || in_word(rest[end..].chars().next()) {
                return None;
            }
            rest[..end].parse().ok()
        })
        .collect()
}

/// Closes ticket `ticket_id` as fixed when the tree landed on `integration`. A landing on any other
/// target fixes nothing the ticket is about. `true` when the ticket closed.
async fn close_on_landing(
    pool: &SqlitePool,
    ticket_id: i64,
    tree_id: &str,
    landed_target: &str,
    integration: &str,
    now: DateTime<Utc>,
) -> sqlx::Result<bool> {
    if landed_target != integration {
        return Ok(false);
    }
    // `Closer::Resolved` stores the note as `resolved: fixed by <tree id>`.
    store::done(
        pool,
        ticket_id,
        Closer::Resolved,
        &format!("fixed by {tree_id}"),
        now,
    )
    .await
}

/// Gives a `claimed` ticket back (`open`) after its tree ended without landing. An `open` ticket
/// stays as it is, and a closed one is not in `list_live`, so it is never reopened. `launch_attempts`
/// is not touched. `true` when a claim was released.
async fn reopen_after_end(
    pool: &SqlitePool,
    project_id: &str,
    ticket_id: i64,
    why: &str,
    now: DateTime<Utc>,
) -> sqlx::Result<bool> {
    let live = store::list_live(pool, project_id, now).await?;
    let Some(row) = live.into_iter().find(|row| row.id == ticket_id) else {
        return Ok(false);
    };
    if row.status != Status::Claimed {
        return Ok(false);
    }
    let Some(holder) = row.holder() else {
        return Ok(false);
    };
    store::release(pool, ticket_id, &holder, why, now).await
}

/// The target of the merge queued as `land_id`, read off the request. `None` when the row is
/// missing or is not a merge: the ticket then stays as it is.
pub(super) async fn landed_target(pool: &SqlitePool, land_id: i64) -> Option<String> {
    let stored: sqlx::Result<(String, String)> =
        sqlx::query_as("SELECT op, args FROM vcs_requests WHERE id = ?")
            .bind(land_id)
            .fetch_one(pool)
            .await;
    match stored {
        Ok((op, args)) => match crate::execution::vcs::Op::from_stored(&op, &args) {
            Ok(crate::execution::vcs::Op::Merge { target, .. }) => Some(target.as_str().to_owned()),
            _ => None,
        },
        Err(error) => {
            tracing::warn!(land_id, %error, "could not read the landing a ticket tree queued");
            None
        }
    }
}

/// The git range of what the landing `sha` brought in: the single squash commit itself, or the
/// commits an older `--no-ff` merge took in.
fn merged_range(sha: &str) -> String {
    format!("{sha}^1..{sha}")
}

/// Closes every ticket a landing names: in the tree id, the goal, and the commits in `ranges`. Does
/// nothing unless the landing went into `integration`. Fail-open, one ticket at a time.
async fn close_named(
    pool: &SqlitePool,
    job: &TreeJob,
    ranges: &[String],
    landed_target: &str,
    integration: &str,
    now: DateTime<Utc>,
) {
    let Some(project_id) = job.project_id.as_deref() else {
        return;
    };
    if landed_target != integration {
        return;
    }
    let mut named = tickets_named(&job.goal);
    named.extend(ticket_id_of(&job.id));
    for range in ranges {
        // The whole message: a squash landing lists the work subjects in its body.
        let args = ["log", "--format=%B", range.as_str()];
        match git(&job.manifest.project_root, &args).await {
            Ok(messages) => named.extend(tickets_named(&messages)),
            Err(error) => {
                tracing::warn!(tree = %job.id, %range, %error, "could not read the landed commits for the tickets they name");
            }
        }
    }
    if named.is_empty() {
        return;
    }
    // Only the project's own live rows: another project's ticket number closes nothing here.
    let live = match store::list_live(pool, project_id, now).await {
        Ok(rows) => rows,
        Err(error) => {
            tracing::warn!(tree = %job.id, %error, "could not list the tickets a landing may close");
            return;
        }
    };
    for row in live.iter().filter(|row| named.contains(&row.id)) {
        let closed = close_on_landing(pool, row.id, &job.id, landed_target, integration, now).await;
        if let Err(error) = closed {
            tracing::warn!(tree = %job.id, ticket_id = row.id, %error, "could not close the ticket a tree fixed");
        }
    }
}

/// `settle_land` hook: the tree landed. Closes the tickets it names when the landing went into the
/// project's integration branch. Fail-open.
pub async fn on_tree_landed(pool: &SqlitePool, job: &TreeJob) {
    let (Some(project_id), Some(land_id)) = (
        job.project_id.as_deref(),
        job.manifest.extra.get("land_id").and_then(Value::as_i64),
    ) else {
        return;
    };
    let Some(target) = landed_target(pool, land_id).await else {
        return;
    };
    let integration = match crate::execution::land::integration_branch(
        pool,
        project_id,
        Path::new(&job.manifest.project_root),
        Instant::now() + INTEGRATION_LOOKUP,
    )
    .await
    {
        Ok(branch) => branch,
        Err(error) => {
            tracing::warn!(tree = %job.id, %error, "could not tell the integration branch; tickets left open");
            return;
        }
    };
    let land_sha = job.manifest.extra.get("land_sha").and_then(Value::as_str);
    let ranges: Vec<String> = land_sha.map(merged_range).into_iter().collect();
    close_named(
        pool,
        job,
        &ranges,
        &target,
        integration.as_str(),
        Utc::now(),
    )
    .await;
}

/// `finish_if_already_landed` hook: the tree's work was already on the integration branch (the
/// caller checked), so the tickets it names are fixed. Fail-open.
pub async fn on_tree_landed_elsewhere(pool: &SqlitePool, job: &TreeJob) {
    // `land_sha` is only the integration tip here, so the tree's commits are read off the merges
    // that brought its branches in.
    let ranges: Vec<String> = job
        .manifest
        .branches
        .values()
        .filter(|branch| branch.state == "merged")
        .filter_map(|branch| branch.extra.get("merge_sha").and_then(Value::as_str))
        .map(merged_range)
        .collect();
    close_named(pool, job, &ranges, "", "", Utc::now()).await;
}

/// `post_abandon` hook: the tree was abandoned. Fail-open.
pub async fn on_tree_abandoned(pool: &SqlitePool, job: &TreeJob) {
    reopen_logged(pool, job, "its tree was abandoned").await;
}

/// `finish_held` hook: the tree's landing is held. Fail-open.
pub async fn on_tree_held(pool: &SqlitePool, job: &TreeJob) {
    // Before the reopen: the queued merge is what keeps the launcher off the reopened ticket.
    deliver_conflict(pool, job).await;
    reopen_logged(pool, job, "its tree's landing is held").await;
}

/// A conflict tree launched for delivery finishes held by design: once its work is complete, its
/// branch goes to the conflict's target (`task_claims::launch::delivery`). An empty tree, a dropped
/// root or unfinished branches deliver nothing.
async fn deliver_conflict(pool: &SqlitePool, job: &TreeJob) {
    use crate::task_claims::launch::delivery;
    let (Some(ticket_id), Some(project_id), Some(branch)) = (
        ticket_id_of(&job.id),
        job.project_id.as_deref(),
        job.feature_branch.as_deref(),
    ) else {
        return;
    };
    if !job.manifest.goal.contains(delivery::DELIVERY_MARK)
        || super::landing::check_may_land(&job.manifest).is_err()
        || super::retry::root_branch_dropped(job)
    {
        return;
    }
    delivery::deliver(pool, project_id, ticket_id, branch).await;
}

async fn reopen_logged(pool: &SqlitePool, job: &TreeJob, why: &str) {
    let (Some(ticket_id), Some(project_id)) = (ticket_id_of(&job.id), job.project_id.as_deref())
    else {
        return;
    };
    let note = format!("{}: {why}", job.id);
    if let Err(error) = reopen_after_end(pool, project_id, ticket_id, &note, Utc::now()).await {
        tracing::warn!(tree = %job.id, ticket_id, %error, "could not reopen the ticket of an ended tree");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::task_claims::{Holder, HolderKind, TaskKind, testing};
    use crate::tree_job::model::Manifest;

    fn node() -> Holder {
        Holder {
            kind: HolderKind::Job,
            id: "ticket-1-1".to_owned(),
            worktree: "/wt".to_owned(),
        }
    }

    async fn open_ticket(pool: &SqlitePool, key: &str) -> i64 {
        store::create_or_adopt_open(
            pool,
            "alpha",
            testing::new_task(key, TaskKind::Declared),
            Utc::now(),
        )
        .await
        .unwrap()
        .id
    }

    async fn row(pool: &SqlitePool, id: i64) -> (String, Option<String>, i64) {
        sqlx::query_as("SELECT status, close_note, launch_attempts FROM task_claims WHERE id = ?")
            .bind(id)
            .fetch_one(pool)
            .await
            .unwrap()
    }

    async fn launched_once(pool: &SqlitePool, id: i64) {
        sqlx::query("UPDATE task_claims SET launch_attempts = 1 WHERE id = ?")
            .bind(id)
            .execute(pool)
            .await
            .unwrap();
    }

    fn job(id: &str, goal: &str, root: &str) -> TreeJob {
        TreeJob {
            id: id.to_owned(),
            root_node_id: format!("{id}-root"),
            project_id: Some("alpha".to_owned()),
            feature_branch: Some("feat/x".to_owned()),
            manifest: Manifest::new(id, "feat/x", goal, root, &[]),
            goal: goal.to_owned(),
            state: "open".to_owned(),
            contract: None,
            created_at: String::new(),
            updated_at: String::new(),
        }
    }

    fn run_git(root: &Path, args: &[&str]) {
        let status = std::process::Command::new("git")
            .arg("-C")
            .arg(root)
            .args(["-c", "user.name=t", "-c", "user.email=t@example.invalid"])
            .args([
                "-c",
                "commit.gpgsign=false",
                "-c",
                "core.hooksPath=no-hooks",
            ])
            .args(args)
            .status()
            .unwrap();
        assert!(status.success(), "git {args:?}");
    }

    /// A repository whose HEAD is a `--no-ff` merge of one commit carrying `message`.
    fn merged_repo(message: &str) -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        run_git(root, &["init", "-q"]);
        run_git(root, &["commit", "-q", "--allow-empty", "-m", "base"]);
        run_git(root, &["checkout", "-q", "-b", "work"]);
        run_git(root, &["commit", "-q", "--allow-empty", "-m", message]);
        run_git(root, &["checkout", "-q", "-"]);
        run_git(
            root,
            &["merge", "-q", "--no-ff", "-m", "merge work", "work"],
        );
        dir
    }

    #[test]
    fn a_tree_id_with_a_number_and_a_suffix_names_a_ticket() {
        assert_eq!(ticket_id_of("ticket-7-1"), Some(7));
        assert_eq!(ticket_id_of("ticket-12-3"), Some(12));
        assert_eq!(ticket_id_of("ticket-232-r1"), Some(232));
        assert_eq!(ticket_id_of("ticket-245-r1"), Some(245));
        assert_eq!(ticket_id_of("ticket-7"), None);
        assert_eq!(ticket_id_of("ticket-x-1"), None);
        assert_eq!(ticket_id_of("ticket--1"), None);
        assert_eq!(ticket_id_of("ticket-7-"), None);
        assert_eq!(ticket_id_of("feat-x"), None);
    }

    #[test]
    fn only_the_fix_ticket_phrase_names_a_ticket() {
        let named = tickets_named("Fix ticket #7: x\nRefs: fix ticket #8, FIX TICKET #9.");
        assert_eq!(named, BTreeSet::from([7, 8, 9]));
        let other = "prefix ticket #7, Fix ticket #8a, see #9, Fix ticket #";
        assert!(tickets_named(other).is_empty());
    }

    #[test]
    fn a_ticket_trailer_names_a_ticket() {
        let body = "fix(core): stop the hang\n\nTicket: #12\nticket: #13, TICKET: #14.";
        assert_eq!(tickets_named(body), BTreeSet::from([12, 13, 14]));
        let other = "subticket: #7, Ticket: #8a, Ticket: 9, Ticket: #";
        assert!(tickets_named(other).is_empty());
    }

    #[tokio::test]
    async fn a_landed_ticket_trailer_closes_the_ticket() {
        let pool = crate::testdb::fresh_pool().await;
        let id = open_ticket(&pool, "file:core/a.rs").await;
        let repo = merged_repo(&format!("fix(core): stop the hang\n\nTicket: #{id}"));
        let job = job("hand-tree", "goal", repo.path().to_str().unwrap());
        let ranges = [merged_range("HEAD")];
        close_named(&pool, &job, &ranges, "master", "master", Utc::now()).await;
        assert_eq!(row(&pool, id).await.0, "done");
    }

    #[tokio::test]
    async fn a_suffixed_tree_id_closes_its_ticket() {
        let pool = crate::testdb::fresh_pool().await;
        let id = open_ticket(&pool, "file:core/a.rs").await;
        let tree = format!("ticket-{id}-r1");
        on_tree_landed_elsewhere(&pool, &job(&tree, "goal", "/repo")).await;
        assert_eq!(row(&pool, id).await.0, "done");
    }

    #[tokio::test]
    async fn a_goal_naming_the_ticket_closes_it() {
        let pool = crate::testdb::fresh_pool().await;
        let id = open_ticket(&pool, "file:core/a.rs").await;
        let goal = format!("Fix ticket #{id}: the thing");
        on_tree_landed_elsewhere(&pool, &job("hand-tree", &goal, "/repo")).await;
        let (status, note, _) = row(&pool, id).await;
        assert_eq!(status, "done");
        assert!(note.unwrap().contains("fixed by hand-tree"));
    }

    #[tokio::test]
    async fn a_landed_subject_or_trailer_naming_the_ticket_closes_it() {
        let pool = crate::testdb::fresh_pool().await;
        let subject = open_ticket(&pool, "file:core/a.rs").await;
        let trailer = open_ticket(&pool, "file:core/b.rs").await;
        let repo = merged_repo(&format!(
            "Fix ticket #{subject}\n\nCloses: Fix ticket #{trailer}"
        ));
        let job = job("hand-tree", "goal", repo.path().to_str().unwrap());
        let ranges = [merged_range("HEAD")];
        close_named(&pool, &job, &ranges, "master", "master", Utc::now()).await;
        assert_eq!(row(&pool, subject).await.0, "done");
        assert_eq!(row(&pool, trailer).await.0, "done");
    }

    #[tokio::test]
    async fn a_work_subject_in_a_squash_landing_body_closes_its_ticket() {
        let pool = crate::testdb::fresh_pool().await;
        let id = open_ticket(&pool, "file:core/a.rs").await;
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        run_git(root, &["init", "-q"]);
        run_git(root, &["commit", "-q", "--allow-empty", "-m", "base"]);
        let message = crate::execution::git_exec::landing_message(
            "land work",
            &[format!("Fix ticket #{id}")],
            "work",
            "0123456789012345678901234567890123456789",
        );
        run_git(root, &["commit", "-q", "--allow-empty", "-m", &message]);
        let job = job("hand-tree", "goal", root.to_str().unwrap());
        let ranges = [merged_range("HEAD")];
        close_named(&pool, &job, &ranges, "master", "master", Utc::now()).await;
        assert_eq!(row(&pool, id).await.0, "done");
    }

    #[tokio::test]
    async fn a_named_ticket_stays_on_a_landing_outside_the_integration_branch() {
        let pool = crate::testdb::fresh_pool().await;
        let id = open_ticket(&pool, "file:core/a.rs").await;
        let job = job("hand-tree", &format!("Fix ticket #{id}"), "/repo");
        close_named(&pool, &job, &[], "release", "master", Utc::now()).await;
        assert_eq!(row(&pool, id).await.0, "open");
    }

    #[tokio::test]
    async fn another_projects_ticket_stays_open() {
        let pool = crate::testdb::fresh_pool().await;
        let id = open_ticket(&pool, "file:core/a.rs").await;
        let mut job = job(
            &format!("ticket-{id}-1"),
            &format!("Fix ticket #{id}"),
            "/repo",
        );
        job.project_id = Some("beta".to_owned());
        close_named(&pool, &job, &[], "master", "master", Utc::now()).await;
        assert_eq!(row(&pool, id).await.0, "open");
    }

    #[tokio::test]
    async fn a_landing_on_the_integration_branch_closes_the_ticket() {
        let pool = crate::testdb::fresh_pool().await;
        let id = open_ticket(&pool, "file:core/a.rs").await;
        let closed = close_on_landing(&pool, id, "ticket-1-1", "master", "master", Utc::now())
            .await
            .unwrap();
        assert!(closed);
        let (status, note, _) = row(&pool, id).await;
        assert_eq!(status, "done");
        assert!(note.unwrap().contains("fixed by ticket-1-1"));
    }

    #[tokio::test]
    async fn a_landing_on_another_target_leaves_the_ticket() {
        let pool = crate::testdb::fresh_pool().await;
        let id = open_ticket(&pool, "file:core/a.rs").await;
        let closed = close_on_landing(&pool, id, "ticket-1-1", "release", "master", Utc::now())
            .await
            .unwrap();
        assert!(!closed);
        assert_eq!(row(&pool, id).await.0, "open");
    }

    #[tokio::test]
    async fn an_ended_tree_reopens_a_claimed_ticket_without_counting_a_launch() {
        let pool = crate::testdb::fresh_pool().await;
        let id = testing::claimed_by(&pool, &node(), "file:core/a.rs").await;
        launched_once(&pool, id).await;
        let released = reopen_after_end(&pool, "alpha", id, "ticket-1-1: abandoned", Utc::now())
            .await
            .unwrap();
        assert!(released);
        let (status, _, attempts) = row(&pool, id).await;
        assert_eq!((status.as_str(), attempts), ("open", 1));
    }

    #[tokio::test]
    async fn an_ended_tree_leaves_an_open_or_a_done_ticket_alone() {
        let pool = crate::testdb::fresh_pool().await;
        let open = open_ticket(&pool, "file:core/a.rs").await;
        let done = open_ticket(&pool, "file:core/b.rs").await;
        store::done(&pool, done, Closer::Resolved, "x", Utc::now())
            .await
            .unwrap();
        for id in [open, done] {
            assert!(
                !reopen_after_end(&pool, "alpha", id, "n", Utc::now())
                    .await
                    .unwrap()
            );
        }
        assert_eq!(row(&pool, open).await.0, "open");
        assert_eq!(row(&pool, done).await.0, "done");
    }
}
