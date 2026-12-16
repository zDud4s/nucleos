//! Delivery of a `conflict:<source>-><target>` ticket whose target is NOT the integration branch.
//! Its tree cannot land there: landing only knows the integration branch. So the launch cuts
//! `fix/ticket-N` from the target and runs the tree with `land: hold`, the finished tree makes the
//! daemon queue the merge `fix/ticket-N` -> target, and [`sweep`] reads how that merge ended: a
//! success closes the ticket.
//!
//! A conflict whose target is the integration branch, and every other ticket kind, is untouched.
//! What cannot be delivered (target gone, merge conflicting or refused) is a report on the ticket,
//! which stays open for the launch cap to bound.

use std::path::Path;
use std::process::Stdio;
use std::time::{Duration, Instant};

use chrono::Utc;
use serde_json::json;
use sqlx::SqlitePool;

use crate::execution::vcs::{self, Branch, Op, Origin};
use crate::task_claims::machine::{close_conflict, report_exists};
use crate::task_claims::{NewTask, Reporter, Status, TaskRow, store};

/// How long one git look at the repository may take.
const GIT_BUDGET: Duration = Duration::from_secs(20);

/// The words in a tree's goal that say the daemon delivers its branch. A tree without them (one
/// launched before delivery existed, say) is cut from the integration branch and is never merged
/// into a ticket's target.
pub const DELIVERY_MARK: &str = "The daemon delivers this branch";

/// Why a merge row of a delivery stops wanting a person: the S->T escalations once the delivery
/// lands, and a delivery that did not land (it starts no resolution and no conflict ticket).
const DELIVERED: &str = "ticket-delivery";

/// The branches of a conflict ticket that needs delivery.
struct Pair {
    source: String,
    target: String,
}

/// The newest merge of a ticket's `fix/ticket-N` into its target.
#[derive(sqlx::FromRow)]
struct Delivery {
    id: i64,
    status: String,
    failure_reason: Option<String>,
    /// No merge of source -> target was queued after it, so its success resolves the conflict.
    answers: bool,
}

impl Delivery {
    /// Still in the queue, or parked on someone: not ended.
    fn waiting(&self) -> bool {
        matches!(
            self.status.as_str(),
            "queued" | "running" | "awaiting_approval" | "awaiting_owner" | "awaiting_gate"
        )
    }
}

fn fix_branch(task_id: i64) -> String {
    format!("fix/ticket-{task_id}")
}

fn merge_args(source: &str, target: &str) -> Result<String, String> {
    Ok(Op::Merge {
        source: Branch::new(source)?,
        target: Branch::new(target)?,
    }
    .to_args())
}

/// The pair of `task` when it is a conflict ticket whose target is not the integration branch.
async fn pair_of(pool: &SqlitePool, task: &TaskRow, root: &str) -> Result<Option<Pair>, String> {
    let Some((source, target)) = task
        .key
        .as_str()
        .strip_prefix("conflict:")
        .and_then(|pair| pair.split_once("->"))
    else {
        return Ok(None);
    };
    let integration = crate::execution::land::integration_branch(
        pool,
        &task.project_id,
        Path::new(root),
        Instant::now() + GIT_BUDGET,
    )
    .await?;
    if target == integration.as_str() {
        return Ok(None);
    }
    Ok(Some(Pair {
        source: source.to_owned(),
        target: target.to_owned(),
    }))
}

async fn root_of(pool: &SqlitePool, project_id: &str) -> Result<Option<String>, String> {
    crate::governance::autopilot::root_of(pool, project_id)
        .await
        .map_err(|error| error.to_string())
}

async fn git(root: &str, args: &[&str]) -> Result<(), String> {
    let output = tokio::process::Command::new("git")
        .args(["-c", "core.fsmonitor="])
        .arg("-C")
        .arg(root)
        .args(args)
        .env("GIT_TERMINAL_PROMPT", "0")
        .stdin(Stdio::null())
        .kill_on_drop(true)
        .output()
        .await
        .map_err(|error| format!("git {}: {error}", args.join(" ")))?;
    if output.status.success() {
        Ok(())
    } else {
        Err(format!(
            "git {} failed: {}",
            args.join(" "),
            String::from_utf8_lossy(&output.stderr).trim()
        ))
    }
}

async fn exists(root: &str, branch: &str) -> Result<bool, String> {
    crate::execution::git_exec::branch_exists(Path::new(root), branch, Instant::now() + GIT_BUDGET)
        .await
}

/// A daemon report on the live ticket `task`: what the next session reads about the delivery.
async fn note(pool: &SqlitePool, task: &TaskRow, text: &str) {
    let new = NewTask {
        key: task.key.clone(),
        kind: task.kind,
        title: task.title.clone(),
        detail: json!({}),
        guard_paths: Vec::new(),
        hint_paths: Vec::new(),
    };
    let reported = store::report(
        pool,
        &task.project_id,
        new,
        &Reporter::Daemon("daemon"),
        text,
        &[],
        false,
        None,
        Utc::now(),
    )
    .await;
    if let Err(error) = reported {
        tracing::warn!(task_id = task.id, %error, "tasks: could not note a delivery on its ticket");
    }
}

/// The ticket `id` of `project_id` while it is still to be fixed.
async fn live_ticket(
    pool: &SqlitePool,
    project_id: &str,
    id: i64,
) -> Result<Option<TaskRow>, String> {
    let mut conn = pool.acquire().await.map_err(|error| error.to_string())?;
    let row = store::row_by_id(&mut conn, id)
        .await
        .map_err(|error| error.to_string())?;
    Ok(row.filter(|row| {
        row.project_id == project_id && matches!(row.status, Status::Open | Status::Claimed)
    }))
}

async fn latest_delivery(
    pool: &SqlitePool,
    project_id: &str,
    task_id: i64,
    pair: &Pair,
) -> Result<Option<Delivery>, String> {
    sqlx::query_as(
        "SELECT id, status, failure_reason,
                NOT EXISTS (SELECT 1 FROM vcs_requests AS later
                             WHERE later.project_id = delivery.project_id AND later.op = 'merge'
                               AND later.args = ?1 AND later.id > delivery.id) AS answers
           FROM vcs_requests AS delivery
          WHERE project_id = ?2 AND op = 'merge' AND args = ?3
          ORDER BY id DESC LIMIT 1",
    )
    .bind(merge_args(&pair.source, &pair.target)?)
    .bind(project_id)
    .bind(merge_args(&fix_branch(task_id), &pair.target)?)
    .fetch_optional(pool)
    .await
    .map_err(|error| error.to_string())
}

/// Cuts `fix/ticket-N` from the target before the tree opens (`tree_job::open` keeps an existing
/// feature branch) and returns what the goal must say. `None`: the tree lands as any other.
/// An `Err` launches nothing and is reported on the ticket.
pub(super) async fn prepare_launch(
    pool: &SqlitePool,
    task: &TaskRow,
    root: &str,
) -> Result<Option<String>, String> {
    let Some(Pair { source, target }) = pair_of(pool, task, root).await? else {
        return Ok(None);
    };
    let branch = fix_branch(task.id);
    if let Err(why) = cut_branch(pool, task.id, root, &branch, &target).await {
        let text = format!("no tree was launched to deliver into {target}: {why}");
        note(pool, task, &text).await;
        return Err(text);
    }
    Ok(Some(format!(
        "{DELIVERY_MARK}: your feature branch `{branch}` is cut from the conflict's target \
         `{target}`. Produce on it the changes of `{source}` with the conflicts resolved (if \
         `{target}` moved since, take its newer commits in too). Do NOT move `{target}` yourself: \
         no merge, push or ref update of it. When this tree finishes, the daemon merges `{branch}` \
         into `{target}` through its queue and closes the ticket. Nothing of this tree lands on \
         the integration branch."
    )))
}

async fn cut_branch(
    pool: &SqlitePool,
    task_id: i64,
    root: &str,
    branch: &str,
    target: &str,
) -> Result<(), String> {
    if !exists(root, target).await? {
        return Err(format!("the branch {target} no longer exists"));
    }
    let tip = format!("refs/heads/{target}");
    if !exists(root, branch).await? {
        return git(root, &["branch", "--no-track", branch, &tip]).await;
    }
    // Nothing of its own: moving it to the target loses no commit.
    let reference = format!("refs/heads/{branch}");
    if git(root, &["merge-base", "--is-ancestor", &reference, &tip])
        .await
        .is_ok()
    {
        return git(root, &["branch", "--no-track", "-f", branch, &tip]).await;
    }
    // Commits of an earlier delivery attempt are kept. Any other commits may carry the integration
    // branch, which must not travel into the target.
    let ours: i64 = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM tree_jobs WHERE id GLOB ? AND instr(manifest, ?) > 0)",
    )
    .bind(format!("ticket-{task_id}-[0-9]*"))
    .bind(DELIVERY_MARK)
    .fetch_one(pool)
    .await
    .map_err(|error| error.to_string())?;
    if ours != 0 {
        return Ok(());
    }
    Err(format!(
        "{branch} already holds commits that were not made on top of {target}; move or delete it"
    ))
}

/// Whether the ticket's delivery is still on its way: queued, or landed and not yet swept. No
/// second tree while it is.
pub(super) async fn in_flight(pool: &SqlitePool, task: &TaskRow) -> sqlx::Result<bool> {
    match try_in_flight(pool, task).await {
        Ok(found) => Ok(found),
        Err(error) => {
            tracing::warn!(task_id = task.id, %error, "tasks: could not look for a delivery");
            Ok(false)
        }
    }
}

async fn try_in_flight(pool: &SqlitePool, task: &TaskRow) -> Result<bool, String> {
    if !task.key.as_str().starts_with("conflict:") {
        return Ok(false);
    }
    let Some(root) = root_of(pool, &task.project_id).await? else {
        return Ok(false);
    };
    let Some(pair) = pair_of(pool, task, &root).await? else {
        return Ok(false);
    };
    let latest = latest_delivery(pool, &task.project_id, task.id, &pair).await?;
    Ok(latest.is_some_and(|row| row.waiting() || (row.status == "succeeded" && row.answers)))
}

/// The tree of ticket `ticket_id` finished its work on `feature_branch`: queue the merge into the
/// conflict's target. The caller says the tree completed and was launched for delivery.
pub async fn deliver(pool: &SqlitePool, project_id: &str, ticket_id: i64, feature_branch: &str) {
    if let Err(error) = try_deliver(pool, project_id, ticket_id, feature_branch).await {
        tracing::warn!(ticket_id, %error, "tasks: could not deliver a conflict tree");
    }
}

async fn try_deliver(
    pool: &SqlitePool,
    project_id: &str,
    ticket_id: i64,
    feature_branch: &str,
) -> Result<(), String> {
    if feature_branch != fix_branch(ticket_id) {
        return Ok(());
    }
    let Some(task) = live_ticket(pool, project_id, ticket_id).await? else {
        return Ok(());
    };
    let root = root_of(pool, project_id)
        .await?
        .ok_or_else(|| format!("project {project_id} has no registered root"))?;
    let Some(Pair { target, .. }) = pair_of(pool, &task, &root).await? else {
        return Ok(());
    };
    if try_in_flight(pool, &task).await? {
        return Ok(());
    }
    let submitted = async {
        if !exists(&root, &target).await? {
            return Err(format!("the branch {target} no longer exists"));
        }
        let op = Op::Merge {
            source: Branch::new(feature_branch)?,
            target: Branch::new(&target)?,
        };
        let repo = vcs::resolve_repo(pool, project_id)
            .await
            .map_err(|error| format!("{error:?}"))?;
        vcs::submit(pool, &repo, &op, Origin::Daemon)
            .await
            .map_err(|error| error.to_string())
    }
    .await;
    if let Err(why) = submitted {
        let text = format!("{feature_branch} was not delivered into {target}: {why}");
        note(pool, &task, &text).await;
    }
    Ok(())
}

/// The resolver loop's step: reads how each live conflict ticket's delivery ended. A success closes
/// the ticket; a conflict or refusal is noted on it once, and the row is settled so it starts no
/// resolution (and no `conflict:fix/ticket-N-><target>` ticket) of its own. Read from the queue's
/// rows, so a restart loses nothing.
pub async fn sweep(pool: &SqlitePool) {
    let tickets: Vec<(String, i64)> = match sqlx::query_as(
        "SELECT project_id, id FROM task_claims
          WHERE status IN ('open','claimed') AND task_key GLOB 'conflict:*'",
    )
    .fetch_all(pool)
    .await
    {
        Ok(rows) => rows,
        Err(error) => {
            tracing::warn!(%error, "tasks: could not list the conflict tickets to deliver");
            return;
        }
    };
    for (project_id, ticket_id) in tickets {
        if let Err(error) = sweep_one(pool, &project_id, ticket_id).await {
            tracing::warn!(ticket_id, %error, "tasks: could not record how a delivery ended");
        }
    }
}

async fn sweep_one(pool: &SqlitePool, project_id: &str, ticket_id: i64) -> Result<(), String> {
    let Some(task) = live_ticket(pool, project_id, ticket_id).await? else {
        return Ok(());
    };
    let Some(root) = root_of(pool, project_id).await? else {
        return Ok(());
    };
    // `None` for the integration target: a tree landing `fix/ticket-N` there is not a delivery.
    let Some(pair) = pair_of(pool, &task, &root).await? else {
        return Ok(());
    };
    let Some(row) = latest_delivery(pool, project_id, ticket_id, &pair).await? else {
        return Ok(());
    };
    if row.waiting() {
        return Ok(());
    }
    if row.status == "succeeded" {
        if row.answers {
            close_delivered(pool, project_id, &pair).await?;
        }
        return Ok(());
    }
    let why = row.failure_reason.as_deref().unwrap_or(&row.status);
    let text = format!(
        "merge of {} into {} (vcs request {}) did not land: {why}",
        fix_branch(ticket_id),
        pair.target,
        row.id
    );
    if !report_exists(pool, task.id, &text)
        .await
        .map_err(|error| error.to_string())?
    {
        note(pool, &task, &text).await;
    }
    vcs::settle(pool, row.id, DELIVERED)
        .await
        .map_err(|error| error.to_string())?;
    Ok(())
}

async fn close_delivered(pool: &SqlitePool, project_id: &str, pair: &Pair) -> Result<(), String> {
    let open: Vec<i64> = sqlx::query_scalar(
        "SELECT id FROM vcs_requests
          WHERE project_id = ? AND op = 'merge' AND args = ?
            AND status IN ('escalated','blocked') AND settled_at IS NULL",
    )
    .bind(project_id)
    .bind(merge_args(&pair.source, &pair.target)?)
    .fetch_all(pool)
    .await
    .map_err(|error| error.to_string())?;
    for id in open {
        vcs::settle(pool, id, DELIVERED)
            .await
            .map_err(|error| error.to_string())?;
    }
    close_conflict(pool, project_id, &pair.source, &pair.target, Utc::now())
        .await
        .map_err(|error| error.to_string())?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::execution::git_exec::testkit::repo_with_a_branch_to_merge;
    use crate::task_claims::keys;
    use crate::task_claims::machine::open_machine_ticket;

    const PROJECT: &str = "alpha";

    struct Fixture {
        _container: tempfile::TempDir,
        pool: SqlitePool,
        root: String,
    }

    /// A project whose integration branch is `master`, with `feat/x` and `tree/t` beside it.
    async fn fixture() -> Fixture {
        let (container, repo) = repo_with_a_branch_to_merge("nucleos-delivery-");
        let root = repo.to_string_lossy().into_owned();
        git(&root, &["branch", "tree/t", "master"]).await.unwrap();
        let pool = crate::testdb::fresh_pool().await;
        sqlx::query(
            "INSERT INTO autopilot_state (project_id, mode, project_root, integration_branch)
             VALUES (?, 'active', ?, 'master')",
        )
        .bind(PROJECT)
        .bind(&root)
        .execute(&pool)
        .await
        .unwrap();
        Fixture {
            _container: container,
            pool,
            root,
        }
    }

    async fn ticket(pool: &SqlitePool, target: &str) -> TaskRow {
        let key = keys::normalize(&format!("conflict:feat/x->{target}"), Path::new("")).unwrap();
        open_machine_ticket(
            pool,
            PROJECT,
            key,
            format!("feat/x does not merge into {target}"),
            json!({}),
            Vec::new(),
            Utc::now(),
        )
        .await
        .unwrap()
    }

    async fn merge_row(pool: &SqlitePool, source: &str, target: &str, status: &str) -> i64 {
        let repo = vcs::resolve_repo(pool, PROJECT).await.unwrap();
        let op = Op::Merge {
            source: Branch::new(source).unwrap(),
            target: Branch::new(target).unwrap(),
        };
        let id = vcs::submit(pool, &repo, &op, Origin::Daemon).await.unwrap();
        sqlx::query("UPDATE vcs_requests SET status = ? WHERE id = ?")
            .bind(status)
            .bind(id)
            .execute(pool)
            .await
            .unwrap();
        id
    }

    async fn settled_reason(pool: &SqlitePool, id: i64) -> Option<String> {
        sqlx::query_scalar("SELECT settled_reason FROM vcs_requests WHERE id = ?")
            .bind(id)
            .fetch_one(pool)
            .await
            .unwrap()
    }

    async fn reports_like(pool: &SqlitePool, task_id: i64, pattern: &str) -> i64 {
        sqlx::query_scalar(
            "SELECT COUNT(*) FROM task_claim_reports WHERE task_id = ? AND detail LIKE ?",
        )
        .bind(task_id)
        .bind(pattern)
        .fetch_one(pool)
        .await
        .unwrap()
    }

    #[tokio::test]
    async fn the_fix_branch_is_cut_from_a_target_that_is_not_the_integration_branch() {
        let f = fixture().await;
        let task = ticket(&f.pool, "tree/t").await;

        let brief = prepare_launch(&f.pool, &task, &f.root).await.unwrap();

        assert!(brief.unwrap().contains(DELIVERY_MARK));
        assert!(exists(&f.root, &fix_branch(task.id)).await.unwrap());
    }

    #[tokio::test]
    async fn a_conflict_into_the_integration_branch_is_not_delivered() {
        let f = fixture().await;
        let task = ticket(&f.pool, "master").await;

        let brief = prepare_launch(&f.pool, &task, &f.root).await.unwrap();

        assert!(brief.is_none());
        assert!(!exists(&f.root, &fix_branch(task.id)).await.unwrap());
    }

    #[tokio::test]
    async fn a_missing_target_launches_nothing_and_says_so_on_the_ticket() {
        let f = fixture().await;
        let task = ticket(&f.pool, "tree/gone").await;

        assert!(prepare_launch(&f.pool, &task, &f.root).await.is_err());

        assert_eq!(
            reports_like(&f.pool, task.id, "no tree was launched%").await,
            1
        );
    }

    #[tokio::test]
    async fn a_finished_tree_queues_one_merge_into_the_target() {
        let f = fixture().await;
        let task = ticket(&f.pool, "tree/t").await;
        prepare_launch(&f.pool, &task, &f.root).await.unwrap();

        deliver(&f.pool, PROJECT, task.id, &fix_branch(task.id)).await;
        deliver(&f.pool, PROJECT, task.id, &fix_branch(task.id)).await;

        let queued: Vec<String> =
            sqlx::query_scalar("SELECT args FROM vcs_requests WHERE project_id = ?")
                .bind(PROJECT)
                .fetch_all(&f.pool)
                .await
                .unwrap();
        assert_eq!(
            queued,
            vec![merge_args(&fix_branch(task.id), "tree/t").unwrap()]
        );
        assert!(in_flight(&f.pool, &task).await.unwrap());
    }

    #[tokio::test]
    async fn a_landed_delivery_settles_the_conflict_and_closes_the_ticket() {
        let f = fixture().await;
        let task = ticket(&f.pool, "tree/t").await;
        let escalated = merge_row(&f.pool, "feat/x", "tree/t", "escalated").await;
        merge_row(&f.pool, &fix_branch(task.id), "tree/t", "succeeded").await;

        sweep(&f.pool).await;

        assert_eq!(
            settled_reason(&f.pool, escalated).await.as_deref(),
            Some(DELIVERED)
        );
        assert!(
            live_ticket(&f.pool, PROJECT, task.id)
                .await
                .unwrap()
                .is_none()
        );
    }

    #[tokio::test]
    async fn a_delivery_that_conflicts_keeps_the_ticket_open_with_one_note() {
        let f = fixture().await;
        let task = ticket(&f.pool, "tree/t").await;
        let failed = merge_row(&f.pool, &fix_branch(task.id), "tree/t", "escalated").await;

        sweep(&f.pool).await;
        sweep(&f.pool).await;

        assert_eq!(
            settled_reason(&f.pool, failed).await.as_deref(),
            Some(DELIVERED)
        );
        assert_eq!(reports_like(&f.pool, task.id, "%did not land%").await, 1);
        assert!(
            live_ticket(&f.pool, PROJECT, task.id)
                .await
                .unwrap()
                .is_some()
        );
    }
}
