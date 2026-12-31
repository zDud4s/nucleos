//! Durable storage of tree jobs: one `tree_jobs` row per job, with its manifest as JSON text.

use std::fmt;

use sqlx::SqlitePool;

use super::model::{JOB_TERMINAL_STATE, Manifest, TERMINAL_STATES};

/// One tree job. `state`, `goal` and `feature_branch` repeat fields of `manifest`; the caller keeps
/// them in step, because this module stores what it is given.
#[derive(Debug, Clone, PartialEq)]
pub struct TreeJob {
    pub id: String,
    pub root_node_id: String,
    pub project_id: Option<String>,
    pub feature_branch: Option<String>,
    pub goal: String,
    pub state: String,
    pub manifest: Manifest,
    pub contract: Option<String>,
    /// RFC 3339 text.
    pub created_at: String,
    /// RFC 3339 text, set by the caller.
    pub updated_at: String,
}

#[derive(Debug)]
pub enum StoreError {
    /// No row has this job id.
    NotFound(String),
    /// A manifest could not be written as JSON, or a stored one could not be read back.
    Manifest(serde_json::Error),
    Db(sqlx::Error),
}

impl fmt::Display for StoreError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            StoreError::NotFound(id) => write!(f, "tree job {id} not found"),
            StoreError::Manifest(error) => write!(f, "tree job manifest: {error}"),
            StoreError::Db(error) => write!(f, "database error: {error}"),
        }
    }
}

impl std::error::Error for StoreError {}

impl From<sqlx::Error> for StoreError {
    fn from(error: sqlx::Error) -> Self {
        StoreError::Db(error)
    }
}

impl From<serde_json::Error> for StoreError {
    fn from(error: serde_json::Error) -> Self {
        StoreError::Manifest(error)
    }
}

#[derive(sqlx::FromRow)]
pub(super) struct JobRow {
    id: String,
    root_node_id: String,
    project_id: Option<String>,
    feature_branch: Option<String>,
    goal: String,
    state: String,
    manifest: String,
    contract: Option<String>,
    created_at: String,
    updated_at: String,
}

impl JobRow {
    pub(super) fn into_job(self) -> Result<TreeJob, StoreError> {
        Ok(TreeJob {
            manifest: serde_json::from_str(&self.manifest)?,
            id: self.id,
            root_node_id: self.root_node_id,
            project_id: self.project_id,
            feature_branch: self.feature_branch,
            goal: self.goal,
            state: self.state,
            contract: self.contract,
            created_at: self.created_at,
            updated_at: self.updated_at,
        })
    }
}

macro_rules! select_jobs {
    ($tail:literal) => {
        concat!(
            "SELECT id, root_node_id, project_id, feature_branch, goal, state, manifest, contract, \
             created_at, updated_at FROM tree_jobs ",
            $tail
        )
    };
}

/// Inserts a new job. A second job on the same id or root node is an error, not an overwrite.
pub async fn save(pool: &SqlitePool, job: &TreeJob) -> Result<(), StoreError> {
    let manifest = serde_json::to_string(&job.manifest)?;
    let mut tx = crate::storage::begin_write(pool).await?;
    sqlx::query(
        "INSERT INTO tree_jobs (id, root_node_id, project_id, feature_branch, goal, state, \
         manifest, contract, created_at, updated_at) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(&job.id)
    .bind(&job.root_node_id)
    .bind(&job.project_id)
    .bind(&job.feature_branch)
    .bind(&job.goal)
    .bind(&job.state)
    .bind(manifest)
    .bind(&job.contract)
    .bind(&job.created_at)
    .bind(&job.updated_at)
    .execute(&mut *tx)
    .await?;
    for (name, branch) in &job.manifest.branches {
        let id = format!("{}/{name}", job.id);
        crate::transition::record(
            &mut *tx,
            "tree_branch",
            id,
            None,
            &branch.state,
            "tree_save",
            None,
        )
        .await?;
    }
    tx.commit().await?;
    Ok(())
}

/// The `to_state` of a branch dropped from the manifest.
const REMOVED_STATE: &str = "removed";

/// Loads a job. The parsed copy is cached per job and revalidated on every call by the revision
/// the database keeps (see [`super::manifest_cache`]), so a write by any path shows at the next load.
pub async fn load(pool: &SqlitePool, id: &str) -> Result<Option<TreeJob>, StoreError> {
    super::manifest_cache::load(pool, id).await
}

/// Longest tree name a one-line message carries, in characters.
const SHORT_NAME_MAX: usize = 60;

/// The tree's name for a one-line message: the `title` the conductor gave it, or else the first
/// line of its goal, cut short. Never the goal body, which can be a whole ticket.
pub fn short_name_of(title: Option<&str>, goal: &str) -> String {
    let line = title
        .map(str::trim)
        .filter(|title| !title.is_empty())
        .or_else(|| goal.lines().map(str::trim).find(|line| !line.is_empty()))
        .unwrap_or("tree");
    let flat = line.split_whitespace().collect::<Vec<_>>().join(" ");
    if flat.chars().count() <= SHORT_NAME_MAX {
        return flat;
    }
    let cut: String = flat.chars().take(SHORT_NAME_MAX - 1).collect();
    format!("{}…", cut.trim_end())
}

/// [`short_name_of`] for `job`, reading its `title` column. A failed read falls back to the goal.
pub async fn short_name(pool: &SqlitePool, job: &TreeJob) -> String {
    let title: Option<String> =
        sqlx::query_scalar::<_, Option<String>>("SELECT title FROM tree_jobs WHERE id = ?")
            .bind(&job.id)
            .fetch_optional(pool)
            .await
            .ok()
            .flatten()
            .flatten();
    short_name_of(title.as_deref(), &job.goal)
}

#[derive(sqlx::FromRow)]
struct JobRowWithRev {
    #[sqlx(flatten)]
    row: JobRow,
    rev: Option<i64>,
}

/// The row and its revision from one statement, so both describe the same version of the row.
pub(super) async fn read_row_with_rev(
    pool: &SqlitePool,
    id: &str,
) -> Result<Option<(JobRow, Option<i64>)>, StoreError> {
    let found: Option<JobRowWithRev> = sqlx::query_as(
        "SELECT id, root_node_id, project_id, feature_branch, goal, state, manifest, contract,          created_at, updated_at, (SELECT rev FROM tree_job_rev WHERE id = tree_jobs.id) AS rev          FROM tree_jobs WHERE id = ?",
    )
    .bind(id)
    .fetch_optional(pool)
    .await?;
    Ok(found.map(|found| (found.row, found.rev)))
}

/// Times `update` reads the stored manifest outside the write transaction before it falls back to
/// reading it inside.
const UPDATE_OPTIMISTIC_ATTEMPTS: usize = 3;

/// Writes `state`, `manifest` and `updated_at` exactly as the job holds them. Updating a job that
/// does not exist is an error, since otherwise the caller's state would be lost without a word.
///
/// The stored manifest is read, and the branch moves worked out, before the write lock is taken, so
/// the transaction only inserts and updates. The `UPDATE` carries the revision that was read; a
/// write that got in between leaves it unmatched and the read is repeated. After
/// [`UPDATE_OPTIMISTIC_ATTEMPTS`] lost races the read is done inside the transaction instead.
pub async fn update(pool: &SqlitePool, job: &TreeJob) -> Result<(), StoreError> {
    // What the row held, to tell whether this write ends the tree or frees room. Unreadable: the
    // sweep covers the room, and the tree goes without an end time.
    let before = load(pool, &job.id).await.ok().flatten();
    let stamped = before
        .as_ref()
        .and_then(|before| super::timing::stamped(before, job));
    let manifest = serde_json::to_string(stamped.as_ref().unwrap_or(&job.manifest))?;
    let mut written = false;
    for _ in 0..UPDATE_OPTIMISTIC_ATTEMPTS {
        let stored: Option<(String, Option<i64>)> = sqlx::query_as(
            "SELECT manifest, (SELECT rev FROM tree_job_rev WHERE id = tree_jobs.id) \
             FROM tree_jobs WHERE id = ?",
        )
        .bind(&job.id)
        .fetch_optional(pool)
        .await?;
        let Some((stored, rev)) = stored else {
            return Err(StoreError::NotFound(job.id.clone()));
        };
        let moves = branch_moves(&job.id, &stored, &manifest)?;
        let mut tx = crate::storage::begin_write(pool).await?;
        let updated = sqlx::query(
            "UPDATE tree_jobs SET state = ?, manifest = ?, updated_at = ? WHERE id = ? \
             AND (SELECT rev FROM tree_job_rev WHERE id = tree_jobs.id) IS ?",
        )
        .bind(&job.state)
        .bind(&manifest)
        .bind(&job.updated_at)
        .bind(&job.id)
        .bind(rev)
        .execute(&mut *tx)
        .await?;
        if updated.rows_affected() == 0 {
            tx.rollback().await?;
            continue;
        }
        record_moves(&mut tx, &moves, "tree_update").await?;
        tx.commit().await?;
        written = true;
        break;
    }
    if !written {
        let mut tx = crate::storage::begin_write(pool).await?;
        record_branches(&mut tx, &job.id, &manifest, "tree_update").await?;
        let updated = sqlx::query(
            "UPDATE tree_jobs SET state = ?, manifest = ?, updated_at = ? WHERE id = ?",
        )
        .bind(&job.state)
        .bind(&manifest)
        .bind(&job.updated_at)
        .bind(&job.id)
        .execute(&mut *tx)
        .await?;
        if updated.rows_affected() == 0 {
            return Err(StoreError::NotFound(job.id.clone()));
        }
        tx.commit().await?;
    }
    JOB_CHANGED.notify_waiters();
    let finished = |state: &str| state == JOB_TERMINAL_STATE;
    if before.is_some_and(|before| {
        (finished(&job.state) && !finished(&before.state))
            || releases_room(&before.manifest, &job.manifest)
    }) {
        // A queued start can take the room at once instead of on the next periodic sweep.
        crate::conductor::sweep::wake();
    }
    Ok(())
}

/// One branch move to log: the entity id, its previous state (`None` for a new branch) and its new one.
type BranchMove = (String, Option<String>, String);

/// The moves between the manifest text `stored` and `after`: one per branch whose state `after`
/// changes, or that `after` drops. A `stored` text that does not parse yields none.
fn branch_moves(tree_id: &str, stored: &str, after: &str) -> Result<Vec<BranchMove>, StoreError> {
    let Ok(before) = serde_json::from_str::<Manifest>(stored) else {
        return Ok(Vec::new());
    };
    let after: Manifest = serde_json::from_str(after)?;
    let mut moves = Vec::new();
    for (name, branch) in &after.branches {
        let from = before.branches.get(name).map(|old| old.state.as_str());
        if from != Some(branch.state.as_str()) {
            moves.push((
                format!("{tree_id}/{name}"),
                from.map(str::to_owned),
                branch.state.clone(),
            ));
        }
    }
    for (name, old) in &before.branches {
        if !after.branches.contains_key(name) {
            moves.push((
                format!("{tree_id}/{name}"),
                Some(old.state.clone()),
                REMOVED_STATE.to_owned(),
            ));
        }
    }
    Ok(moves)
}

/// Writes one `state_transitions` row per move, on the caller's transaction.
async fn record_moves(
    conn: &mut sqlx::SqliteConnection,
    moves: &[BranchMove],
    cause: &str,
) -> Result<(), StoreError> {
    for (id, from, to) in moves {
        crate::transition::record(
            &mut *conn,
            "tree_branch",
            id,
            from.as_deref(),
            to,
            cause,
            None,
        )
        .await?;
    }
    Ok(())
}

/// One `state_transitions` row per branch whose state `after` changes, or that `after`
/// drops. Call it before the write, on the same transaction. A stored manifest that is missing or unreadable records nothing.
pub(super) async fn record_branches(
    conn: &mut sqlx::SqliteConnection,
    tree_id: &str,
    after: &str,
    cause: &str,
) -> Result<(), StoreError> {
    let stored: Option<String> = sqlx::query_scalar("SELECT manifest FROM tree_jobs WHERE id = ?")
        .bind(tree_id)
        .fetch_optional(&mut *conn)
        .await?;
    let Some(stored) = stored else {
        return Ok(());
    };
    let moves = branch_moves(tree_id, &stored, after)?;
    record_moves(conn, &moves, cause).await
}

/// PURE: whether going from `before` to `after` frees room a queued start may take: a branch
/// reached a terminal or parked state, or fewer branches hold a leaf slot.
fn releases_room(before: &Manifest, after: &Manifest) -> bool {
    let ended = after.branches.iter().any(|(name, branch)| {
        TERMINAL_STATES.contains(&branch.state.as_str())
            && before
                .branches
                .get(name)
                .is_some_and(|old| old.state != branch.state)
    });
    ended
        || super::slots::slot_holding_branches(after) < super::slots::slot_holding_branches(before)
}

/// Woken, process-wide, each time a job's state is written. A waiter takes `notified()` before it
/// reads the job, so a write between the read and the wait is not lost; the waiter keeps a slow
/// poll as a fallback for a state written some other way.
pub static JOB_CHANGED: tokio::sync::Notify = tokio::sync::Notify::const_new();

/// The feed kind of the line that names a job whose manifest cannot be read.
pub(super) const CORRUPT_FEED_KIND: &str = "work_tree_corrupt";

/// Says in the feed that job `id` is skipped for an unreadable manifest. A failed write is ignored:
/// the skip is the point, and the line only tells the owner.
pub(super) async fn note_corrupt(pool: &SqlitePool, id: &str, error: &StoreError) {
    let summary = format!("tree job {id} is skipped: its stored manifest cannot be read ({error})");
    tracing::warn!(job = id, %error, "tree job manifest is corrupt");
    let _ = crate::feed::append(pool, None, CORRUPT_FEED_KIND, &summary, None, None).await;
}

/// Every job that is not over, oldest first. Parked jobs are included, so that boot can resume
/// them; the branch list `TERMINAL_STATES` does not apply to a job.
///
/// A job whose manifest cannot be read is left out and named in the feed: one bad row must not stop
/// a list, and so a boot, for every other job. `load` of that very job still answers the error.
pub async fn list_non_terminal(pool: &SqlitePool) -> Result<Vec<TreeJob>, StoreError> {
    let rows: Vec<JobRow> =
        sqlx::query_as(select_jobs!("WHERE state != ? ORDER BY created_at, id"))
            .bind(JOB_TERMINAL_STATE)
            .fetch_all(pool)
            .await?;
    let mut jobs = Vec::with_capacity(rows.len());
    for row in rows {
        let id = row.id.clone();
        match row.into_job() {
            Ok(job) => jobs.push(job),
            Err(error @ StoreError::Manifest(_)) => note_corrupt(pool, &id, &error).await,
            Err(error) => return Err(error),
        }
    }
    Ok(jobs)
}

/// What a boot pass found and repaired. It relaunches nothing itself: `open::relaunch_resumed`
/// takes this and starts again the agents whose runs were lost.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Resumed {
    /// Ids of the jobs that are not finished, oldest first (parked ones included).
    pub jobs: Vec<String>,
    /// Running nodes marked `failed` because their run is no longer live.
    pub failed_nodes: Vec<String>,
    /// `(node_id, key)` of every empty launch reservation deleted for a node of an unfinished job.
    pub cleared_launches: Vec<(String, String)>,
}

/// Boot recovery. Call it once, after the runs were reconciled and before anything can call
/// `launch`: it deletes every empty launch reservation of an unfinished job, which is only safe
/// while no call can still be creating a run. Job rows are never written.
///
/// A job with a corrupt manifest is skipped by `list_non_terminal` and `reconcile_running` alike
/// (each names it in the feed), so one bad row does not stop the pass for every other job.
pub async fn resume_all(pool: &SqlitePool) -> Result<Resumed, StoreError> {
    let jobs: Vec<String> = list_non_terminal(pool)
        .await?
        .into_iter()
        .map(|job| job.id)
        .collect();
    let failed_nodes =
        super::node_run::reconcile_running(pool)
            .await
            .map_err(|error| match error {
                super::node_run::NodeRunError::Store(error) => error,
                super::node_run::NodeRunError::Db(error) => StoreError::Db(error),
                other => StoreError::Db(sqlx::Error::Protocol(other.to_string())),
            })?;

    let spent: Vec<(String, String)> = sqlx::query_as(
        "SELECT t.node_id, t.key FROM tree_transitions t
         JOIN work_nodes n ON n.id = t.node_id
         JOIN tree_jobs j ON j.id = n.tree_job_id
         WHERE t.transition = ? AND (t.result IS NULL OR t.result = '') AND j.state != ?
         ORDER BY t.node_id, t.key",
    )
    .bind(super::node_run::LAUNCH)
    .bind(JOB_TERMINAL_STATE)
    .fetch_all(pool)
    .await?;
    let mut cleared_launches = Vec::with_capacity(spent.len());
    for (node_id, key) in spent {
        if clear_spent_launch(pool, &node_id, &key).await? {
            cleared_launches.push((node_id, key));
        }
    }
    Ok(Resumed {
        jobs,
        failed_nodes,
        cleared_launches,
    })
}

/// Deletes the launch reservation `(node_id, key)` when it still holds no run id, and answers
/// whether it did. A row holding a run id is never touched: it is what makes a launch replay-safe.
pub async fn clear_spent_launch(
    pool: &SqlitePool,
    node_id: &str,
    key: &str,
) -> Result<bool, StoreError> {
    let deleted = sqlx::query(
        "DELETE FROM tree_transitions
         WHERE node_id = ? AND transition = ? AND key = ? AND (result IS NULL OR result = '')",
    )
    .bind(node_id)
    .bind(super::node_run::LAUNCH)
    .bind(key)
    .execute(pool)
    .await?
    .rows_affected();
    Ok(deleted == 1)
}

/// `node_run::launch`, but a call whose own launch failed before any run existed gives its key
/// back (see [`gives_the_key_back`]), so the same key can start the run later. Those errors can only
/// come from the call that made the reservation (a replay returns before the create), so they are
/// the cases a live daemon may clear at once; an `Unresolved` reservation may belong to a call
/// still creating its run, and is cleared only once stale (or by boot).
pub async fn launch_recovering(
    state: &crate::state::AppState,
    node_id: &str,
    key: &str,
    prompt: String,
    project_id: Option<String>,
    cwd: Option<String>,
    mode: &str,
) -> Result<i64, super::node_run::NodeRunError> {
    launch_recovering_resuming(state, node_id, key, prompt, project_id, cwd, mode, None).await
}

/// How old an empty launch reservation must be before a live daemon treats it as spent.
const STALE_RESERVATION_SECS: i64 = 120;

/// Whether the launch reservation `(node_id, key)` is empty and older than
/// [`STALE_RESERVATION_SECS`]. Any read failure or unparsable stamp answers `false` (keep it).
async fn reservation_is_stale(pool: &SqlitePool, node_id: &str, key: &str) -> bool {
    let stamp: Option<String> = sqlx::query_scalar(
        "SELECT created_at FROM tree_transitions
         WHERE node_id = ? AND transition = ? AND key = ? AND (result IS NULL OR result = '')",
    )
    .bind(node_id)
    .bind(super::node_run::LAUNCH)
    .bind(key)
    .fetch_optional(pool)
    .await
    .ok()
    .flatten();
    stamp
        .and_then(|stamp| chrono::DateTime::parse_from_rfc3339(&stamp).ok())
        .is_some_and(|created| {
            chrono::Utc::now()
                .signed_duration_since(created)
                .num_seconds()
                > STALE_RESERVATION_SECS
        })
}

/// [`launch_recovering`] that continues a session when `resume` is given. The stored launch keeps
/// the FULL `prompt`, so a later cold relaunch of the node still has the whole packet.
#[allow(clippy::too_many_arguments)]
pub async fn launch_recovering_resuming(
    state: &crate::state::AppState,
    node_id: &str,
    key: &str,
    prompt: String,
    project_id: Option<String>,
    cwd: Option<String>,
    mode: &str,
    resume: Option<super::node_run::ResumeFrom>,
) -> Result<i64, super::node_run::NodeRunError> {
    // Stored before the run is created: a crash between the two would otherwise leave a key with
    // nothing to start it again from. The first write per key stays, as the launch itself does.
    super::open::save_launch(
        &state.pool,
        &super::open::StoredLaunch {
            node_id: node_id.to_owned(),
            key: key.to_owned(),
            prompt: prompt.clone(),
            project_id: project_id.clone(),
            cwd: cwd.clone(),
            mode: mode.to_owned(),
        },
    )
    .await?;
    let mut outcome = super::node_run::launch_resuming(
        state,
        node_id,
        key,
        prompt.clone(),
        project_id.clone(),
        cwd.clone(),
        mode,
        resume.clone(),
    )
    .await;
    // An empty reservation older than any creator could still be running is spent: clear it and
    // retry once, or every retry answers `Unresolved` until the watchdog parks the node. A fresher
    // one may be a live creator's and stays.
    if matches!(
        &outcome,
        Err(super::node_run::NodeRunError::Unresolved { .. })
    ) && reservation_is_stale(&state.pool, node_id, key).await
        && clear_spent_launch(&state.pool, node_id, key)
            .await
            .unwrap_or(false)
    {
        outcome = super::node_run::launch_resuming(
            state, node_id, key, prompt, project_id, cwd, mode, resume,
        )
        .await;
    }
    if let Err(error) = &outcome
        && gives_the_key_back(error)
    {
        // Best effort: the error is the answer; a failed clear leaves the key spent until it is stale.
        let _ = clear_spent_launch(&state.pool, node_id, key).await;
    }
    outcome
}

/// PURE: whether a failed launch was refused by this very call after it reserved the key and
/// before any run existed, so the key is its own to give back. `Create` (the run was refused),
/// `Engine` and `Worktree` (the launch could not be routed) only arise between the reservation
/// and the create. `Unresolved` is someone else's reservation, `NodeNotFound` comes before the
/// reservation, and `Db`/`Store` may come after the run was created (its id not yet stored), so
/// those keep the key until it is stale.
fn gives_the_key_back(error: &super::node_run::NodeRunError) -> bool {
    use super::node_run::NodeRunError;
    matches!(
        error,
        NodeRunError::Create(_) | NodeRunError::Engine(_) | NodeRunError::Worktree(_)
    )
}

/// One finding a reviewer node returned, stored as data (R12).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NodeFinding {
    pub node_id: String,
    pub run_id: String,
    pub idx: i64,
    pub text: String,
}

/// Records a node's findings under its run, replacing any it recorded earlier for that run: the
/// same report twice leaves the same rows, and a corrected report leaves only its own. An empty
/// list clears them. Returns how many rows the node now has for the run.
pub async fn record_findings(
    pool: &SqlitePool,
    job_id: &str,
    node_id: &str,
    run_id: &str,
    findings: &[String],
) -> Result<usize, StoreError> {
    let mut tx = pool.begin().await?;
    sqlx::query("DELETE FROM tree_node_findings WHERE node_id = ? AND run_id = ?")
        .bind(node_id)
        .bind(run_id)
        .execute(&mut *tx)
        .await?;
    for (idx, text) in findings.iter().enumerate() {
        sqlx::query(
            "INSERT INTO tree_node_findings (node_id, run_id, idx, job_id, text)
             VALUES (?, ?, ?, ?, ?)",
        )
        .bind(node_id)
        .bind(run_id)
        .bind(idx as i64)
        .bind(job_id)
        .bind(text)
        .execute(&mut *tx)
        .await?;
    }
    tx.commit().await?;
    Ok(findings.len())
}

/// Every finding recorded for a tree job, by node and then in report order.
pub async fn findings_of_job(
    pool: &SqlitePool,
    job_id: &str,
) -> Result<Vec<NodeFinding>, StoreError> {
    let rows: Vec<(String, String, i64, String)> = sqlx::query_as(
        "SELECT node_id, run_id, idx, text FROM tree_node_findings
         WHERE job_id = ? ORDER BY node_id, run_id, idx",
    )
    .bind(job_id)
    .fetch_all(pool)
    .await?;
    Ok(rows
        .into_iter()
        .map(|(node_id, run_id, idx, text)| NodeFinding {
            node_id,
            run_id,
            idx,
            text,
        })
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tree_job::model::{Branch, Manifest};

    use std::time::Duration;

    use crate::execution::runs::CreateRunError;
    use crate::state::AppState;
    use crate::tree_job::node_run::{self, NodeRunError};

    const CREATED: &str = "2026-10-30T10:00:00+00:00";
    const LATER: &str = "2026-10-30T12:00:00+00:00";

    fn sample_job(id: &str, root_node_id: &str, state: &str) -> TreeJob {
        let mut manifest = Manifest::new(id, "feat/tree", "Ship it", "C:/Projects/nucleos", &[]);
        manifest.state = state.to_owned();
        TreeJob {
            id: id.to_owned(),
            root_node_id: root_node_id.to_owned(),
            project_id: Some("project-1".to_owned()),
            feature_branch: Some("feat/tree".to_owned()),
            goal: "Ship it".to_owned(),
            state: state.to_owned(),
            manifest,
            contract: Some("the contract".to_owned()),
            created_at: CREATED.to_owned(),
            updated_at: CREATED.to_owned(),
        }
    }

    #[tokio::test]
    async fn save_then_load_returns_the_same_job() {
        let pool = crate::testdb::fresh_pool().await;
        let job = sample_job("job-1", "root-1", "open");

        save(&pool, &job).await.unwrap();

        assert_eq!(load(&pool, "job-1").await.unwrap(), Some(job));
    }

    #[test]
    fn short_name_prefers_the_title_then_the_first_goal_line() {
        assert_eq!(short_name_of(Some(" Topics "), "Ship it"), "Topics");
        assert_eq!(
            short_name_of(None, "\n  Fix ticket #9\n\nThe whole ticket body"),
            "Fix ticket #9"
        );
        let long = short_name_of(Some(""), &"word ".repeat(40));
        assert_eq!(long.chars().count(), SHORT_NAME_MAX);
        assert!(long.ends_with('…'));
    }

    #[tokio::test]
    async fn short_name_reads_the_stored_title() {
        let pool = crate::testdb::fresh_pool().await;
        let job = sample_job("job-1", "root-1", "open");
        save(&pool, &job).await.unwrap();
        assert_eq!(short_name(&pool, &job).await, "Ship it");

        sqlx::query("UPDATE tree_jobs SET title = 'telegram-topicos' WHERE id = 'job-1'")
            .execute(&pool)
            .await
            .unwrap();
        assert_eq!(short_name(&pool, &job).await, "telegram-topicos");
    }

    #[tokio::test]
    async fn load_of_an_unknown_id_returns_none() {
        let pool = crate::testdb::fresh_pool().await;
        save(&pool, &sample_job("job-1", "root-1", "open"))
            .await
            .unwrap();

        assert_eq!(load(&pool, "job-2").await.unwrap(), None);
    }

    #[tokio::test]
    async fn a_job_without_its_optional_columns_round_trips_as_none() {
        let pool = crate::testdb::fresh_pool().await;
        let mut job = sample_job("job-1", "root-1", "open");
        job.project_id = None;
        job.feature_branch = None;
        job.contract = None;

        save(&pool, &job).await.unwrap();

        assert_eq!(load(&pool, "job-1").await.unwrap(), Some(job));
    }

    #[tokio::test]
    async fn the_manifest_column_holds_the_manifest_as_json_text() {
        let pool = crate::testdb::fresh_pool().await;
        save(&pool, &sample_job("job-1", "root-1", "open"))
            .await
            .unwrap();

        let text: String = sqlx::query_scalar("SELECT manifest FROM tree_jobs WHERE id = ?")
            .bind("job-1")
            .fetch_one(&pool)
            .await
            .unwrap();
        let manifest: serde_json::Value = serde_json::from_str(&text).unwrap();

        assert_eq!(manifest["tree_id"], "job-1");
        assert_eq!(manifest["state"], "open");
        assert_eq!(manifest["version"], 1);
    }

    #[tokio::test]
    async fn update_keeps_the_row_and_changes_state_and_manifest() {
        let pool = crate::testdb::fresh_pool().await;
        let job = sample_job("job-1", "root-1", "open");
        save(&pool, &job).await.unwrap();

        let mut changed = job.clone();
        changed.state = "parked".to_owned();
        changed.manifest.state = "parked".to_owned();
        changed
            .manifest
            .branches
            .insert("api".to_owned(), Branch::new("api", &[], "backend", None));
        changed.updated_at = LATER.to_owned();
        update(&pool, &changed).await.unwrap();

        let rows: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM tree_jobs")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(rows, 1, "an update must not add a row");

        let loaded = load(&pool, "job-1").await.unwrap().unwrap();
        assert_eq!(loaded.root_node_id, job.root_node_id);
        assert_eq!(loaded.created_at, job.created_at);
        assert_eq!(loaded, changed);
        assert_ne!(loaded.manifest, job.manifest);
    }

    fn with_branch(state: &str) -> TreeJob {
        let mut job = sample_job("job-room", "root-room", "open");
        let mut branch = Branch::new("work", &[], "code", None);
        branch.state = state.to_owned();
        job.manifest.branches.insert("work".to_owned(), branch);
        job
    }

    #[test]
    fn a_write_releases_room_when_a_branch_ends_parks_or_stops_building() {
        let releases = |before, after| {
            releases_room(&with_branch(before).manifest, &with_branch(after).manifest)
        };
        for (before, after) in [
            ("building", "merged"),
            ("building", "parked"),
            ("queued", "dropped"),
            ("gating", "green"),
        ] {
            assert!(releases(before, after), "{before} {after}");
        }
        for (before, after) in [
            ("queued", "open"),
            ("building", "gating"),
            ("merged", "merged"),
            ("parked", "parked"),
        ] {
            assert!(!releases(before, after), "{before} {after}");
        }
    }

    #[tokio::test]
    async fn update_records_each_branch_move_once() {
        let pool = crate::testdb::fresh_pool().await;
        let mut job = with_branch("queued");
        save(&pool, &job).await.unwrap();
        job.manifest.branches.get_mut("work").unwrap().state = "open".to_owned();
        update(&pool, &job).await.unwrap();
        update(&pool, &job).await.unwrap(); // nothing moved

        let moves: Vec<_> = crate::transition::list_since(&pool, 0, 10)
            .await
            .unwrap()
            .into_iter()
            .map(|row| (row.entity_id, row.from_state, row.to_state))
            .collect();
        assert_eq!(
            moves,
            [
                ("job-room/work".to_owned(), None, "queued".to_owned()),
                (
                    "job-room/work".to_owned(),
                    Some("queued".to_owned()),
                    "open".to_owned()
                ),
            ]
        );
    }

    #[tokio::test]
    async fn concurrent_updates_of_one_job_both_land_and_chain_their_moves() {
        let pool = crate::testdb::fresh_pool().await;
        let job = with_branch("queued");
        save(&pool, &job).await.unwrap();
        let mut first = job.clone();
        first.manifest.branches.get_mut("work").unwrap().state = "open".to_owned();
        let mut second = job.clone();
        second.manifest.branches.get_mut("work").unwrap().state = "merged".to_owned();

        let (a, b) = tokio::join!(update(&pool, &first), update(&pool, &second));
        a.unwrap();
        b.unwrap();

        let moves: Vec<_> = crate::transition::list_since(&pool, 0, 10)
            .await
            .unwrap()
            .into_iter()
            .map(|row| (row.from_state, row.to_state))
            .collect();
        assert_eq!(moves.len(), 3, "{moves:?}");
        assert_eq!(moves[0], (None, "queued".to_owned()));
        assert_eq!(
            moves[2].0.as_deref(),
            Some(moves[1].1.as_str()),
            "the second move starts where the first ended: {moves:?}"
        );
        let stored = load(&pool, "job-room").await.unwrap().unwrap();
        assert_eq!(stored.manifest.branches["work"].state, moves[2].1);
    }

    #[tokio::test]
    async fn update_records_a_branch_that_left_the_manifest() {
        let pool = crate::testdb::fresh_pool().await;
        let mut job = with_branch("open");
        save(&pool, &job).await.unwrap();
        job.manifest.branches.remove("work");
        update(&pool, &job).await.unwrap();
        update(&pool, &job).await.unwrap(); // already gone

        let rows = crate::transition::list_since(&pool, 0, 10).await.unwrap();
        let moves: Vec<_> = rows
            .iter()
            .map(|row| {
                (
                    row.from_state.as_deref(),
                    row.to_state.as_str(),
                    row.cause.as_str(),
                )
            })
            .collect();
        assert_eq!(
            moves,
            [
                (None, "open", "tree_save"),
                (Some("open"), "removed", "tree_update"),
            ]
        );
    }

    #[tokio::test]
    async fn update_that_parks_a_branch_wakes_the_sweep() {
        let pool = crate::testdb::fresh_pool().await;
        let mut job = with_branch("building");
        save(&pool, &job).await.unwrap();
        job.manifest.branches.get_mut("work").unwrap().state = "parked".to_owned();

        update(&pool, &job).await.unwrap();

        tokio::time::timeout(Duration::from_secs(5), crate::conductor::sweep::woken())
            .await
            .expect("the release woke the sweep");
    }

    #[tokio::test]
    async fn update_wakes_a_waiter_that_took_notified_before_it() {
        let pool = crate::testdb::fresh_pool().await;
        let job = sample_job("job-wake", "root-wake", "open");
        save(&pool, &job).await.unwrap();
        let woken = JOB_CHANGED.notified();

        let mut changed = job.clone();
        changed.state = JOB_TERMINAL_STATE.to_owned();
        update(&pool, &changed).await.unwrap();

        tokio::time::timeout(std::time::Duration::from_secs(5), woken)
            .await
            .expect("a job write wakes the waiter");
    }

    /// A job's terminal state is `finished`, not `TERMINAL_STATES`: a parked tree is resumable, so it
    /// is listed for the daemon to pick up after a restart.
    #[tokio::test]
    async fn listing_returns_only_jobs_that_have_not_finished() {
        let pool = crate::testdb::fresh_pool().await;
        let open = sample_job("job-open", "root-open", "open");
        save(&pool, &open).await.unwrap();
        save(&pool, &sample_job("job-parked", "root-parked", "parked"))
            .await
            .unwrap();
        save(&pool, &sample_job("job-done", "root-done", "finished"))
            .await
            .unwrap();

        let mut listed: Vec<String> = list_non_terminal(&pool)
            .await
            .unwrap()
            .into_iter()
            .map(|job| job.id)
            .collect();
        listed.sort();
        assert_eq!(listed, ["job-open", "job-parked"]);

        let mut finished = open;
        finished.state = "finished".to_owned();
        finished.manifest.state = "finished".to_owned();
        update(&pool, &finished).await.unwrap();

        let listed: Vec<String> = list_non_terminal(&pool)
            .await
            .unwrap()
            .into_iter()
            .map(|job| job.id)
            .collect();
        assert_eq!(listed, ["job-parked"]);
    }

    #[tokio::test]
    async fn a_second_job_on_the_same_root_node_is_refused() {
        let pool = crate::testdb::fresh_pool().await;
        let first = sample_job("job-1", "root-1", "open");
        save(&pool, &first).await.unwrap();

        let clash = sample_job("job-2", "root-1", "open");
        assert!(save(&pool, &clash).await.is_err());

        assert_eq!(load(&pool, "job-2").await.unwrap(), None);
        assert_eq!(load(&pool, "job-1").await.unwrap(), Some(first));
    }

    /// `fresh_shared_pool` rather than `fresh_pool`: an in-memory database dies with its pool, so
    /// only a file-backed one can show that a job outlives the pool that saved it.
    #[tokio::test]
    async fn a_job_survives_closing_and_reopening_the_pool() {
        let pool = crate::testdb::fresh_shared_pool().await;
        let job = sample_job("job-1", "root-1", "open");
        save(&pool, &job).await.unwrap();

        let options = (*pool.connect_options()).clone();
        pool.close().await;
        let reopened = sqlx::SqlitePool::connect_with(options).await.unwrap();

        assert_eq!(load(&reopened, "job-1").await.unwrap(), Some(job));
        let listed = list_non_terminal(&reopened).await.unwrap();
        assert_eq!(listed.len(), 1);
        reopened.close().await;
    }

    // ----- boot: resume_all, clear_spent_launch, launch_recovering -----

    /// A mode `create_run_inner` refuses when it has no project and no cwd, before any run row
    /// exists: the deterministic way to make a create fail.
    const REFUSED_WITHOUT_A_PROJECT: &str = "worktree";
    /// High enough not to collide with an id the fake agent's runs get.
    const DEAD_RUN: i64 = 4711;
    const LIVE_RUN: i64 = 4712;

    /// Stores job `id` with the given `created_at`, and returns it as stored.
    async fn store_job(pool: &SqlitePool, id: &str, state: &str, created_at: &str) -> TreeJob {
        let mut job = sample_job(id, &format!("{id}-root"), state);
        job.created_at = created_at.to_owned();
        save(pool, &job).await.unwrap();
        job
    }

    async fn seed_node(
        pool: &SqlitePool,
        id: &str,
        status: &str,
        tree_job_id: Option<&str>,
        run_id: Option<i64>,
    ) {
        sqlx::query(
            "INSERT INTO work_nodes (id, root_id, depth, kind, title, goal, status, run_id,
                                     tree_job_id, created_at, updated_at)
             VALUES (?, ?, 0, 'leaf', 'title', 'goal', ?, ?, ?, ?, ?)",
        )
        .bind(id)
        .bind(id)
        .bind(status)
        .bind(run_id.map(|run_id| run_id.to_string()))
        .bind(tree_job_id)
        .bind(CREATED)
        .bind(CREATED)
        .execute(pool)
        .await
        .unwrap();
    }

    async fn seed_run(pool: &SqlitePool, id: i64, status: &str) {
        sqlx::query("INSERT INTO runs (id, prompt, status, created_at) VALUES (?, 'node', ?, ?)")
            .bind(id)
            .bind(status)
            .bind(CREATED)
            .execute(pool)
            .await
            .unwrap();
    }

    /// What a `launch` leaves behind when it dies, or is still working, after reserving its key.
    async fn reserve(pool: &SqlitePool, node_id: &str, key: &str) {
        node_run::apply(pool, node_id, "launch", key, "")
            .await
            .unwrap();
    }

    /// The stored result of a transition, or `None` when it has no row.
    async fn stored_result(
        pool: &SqlitePool,
        node_id: &str,
        transition: &str,
        key: &str,
    ) -> Option<String> {
        let stored: Option<Option<String>> = sqlx::query_scalar(
            "SELECT result FROM tree_transitions WHERE node_id = ? AND transition = ? AND key = ?",
        )
        .bind(node_id)
        .bind(transition)
        .bind(key)
        .fetch_optional(pool)
        .await
        .unwrap();
        stored.flatten()
    }

    async fn transition_rows(pool: &SqlitePool) -> i64 {
        sqlx::query_scalar("SELECT COUNT(*) FROM tree_transitions")
            .fetch_one(pool)
            .await
            .unwrap()
    }

    async fn run_rows(pool: &SqlitePool) -> i64 {
        sqlx::query_scalar("SELECT COUNT(*) FROM runs")
            .fetch_one(pool)
            .await
            .unwrap()
    }

    async fn node_status(pool: &SqlitePool, id: &str) -> String {
        sqlx::query_scalar("SELECT status FROM work_nodes WHERE id = ?")
            .bind(id)
            .fetch_one(pool)
            .await
            .unwrap()
    }

    async fn node_run_id(pool: &SqlitePool, id: &str) -> Option<String> {
        sqlx::query_scalar("SELECT run_id FROM work_nodes WHERE id = ?")
            .bind(id)
            .fetch_one(pool)
            .await
            .unwrap()
    }

    /// A state whose fake agent stays alive for the test's length, with one open job `job-1`
    /// holding the running node `node-1`, which has no run yet.
    async fn state_with_node() -> AppState {
        let (state, runner) = crate::execution::runs::testkit::test_state_with_runner(
            Some(Duration::from_secs(5)),
            Duration::from_secs(600),
        )
        .await;
        runner.canned.lock().unwrap().as_mut().unwrap().session_id = None;
        store_job(&state.pool, "job-1", "open", CREATED).await;
        seed_node(&state.pool, "node-1", "running", Some("job-1"), None).await;
        state
    }

    async fn recover_in_mode(state: &AppState, key: &str, mode: &str) -> Result<i64, NodeRunError> {
        launch_recovering(state, "node-1", key, "do it".to_owned(), None, None, mode).await
    }

    async fn recover(state: &AppState, key: &str) -> Result<i64, NodeRunError> {
        recover_in_mode(state, key, "shadow").await
    }

    // ----- resume_all -----

    /// Only `finished` is terminal, so a parked job resumes at boot like an open one.
    #[tokio::test]
    async fn resume_all_lists_unfinished_jobs_oldest_first_and_never_a_finished_one() {
        let pool = crate::testdb::fresh_pool().await;
        // Inserted out of age order, so that insertion order cannot pass for "oldest first".
        store_job(
            &pool,
            "job-building",
            "building",
            "2026-10-30T10:00:03+00:00",
        )
        .await;
        store_job(&pool, "job-open", "open", "2026-10-30T10:00:02+00:00").await;
        store_job(&pool, "job-parked", "parked", "2026-10-30T10:00:01+00:00").await;
        store_job(&pool, "job-done", "finished", "2026-10-30T10:00:00+00:00").await;

        let resumed: Resumed = resume_all(&pool).await.unwrap();

        assert_eq!(resumed.jobs, ["job-parked", "job-open", "job-building"]);
    }

    /// Resuming is not a transition of the job: even when the pass fails a node of the job and
    /// clears one of its launches, the job's own row keeps its state, `updated_at` and park record.
    #[tokio::test]
    async fn resume_all_leaves_every_job_row_as_it_was() {
        let pool = crate::testdb::fresh_pool().await;
        let mut parked = sample_job("job-parked", "job-parked-root", "parked");
        parked.manifest.park = Some(serde_json::json!({"needs": "a decision"}));
        save(&pool, &parked).await.unwrap();
        let open = store_job(&pool, "job-open", "open", CREATED).await;
        seed_run(&pool, DEAD_RUN, "failed").await;
        seed_node(
            &pool,
            "node-dead",
            "running",
            Some("job-parked"),
            Some(DEAD_RUN),
        )
        .await;
        seed_node(&pool, "node-waiting", "running", Some("job-parked"), None).await;
        reserve(&pool, "node-waiting", "key-1").await;

        let resumed = resume_all(&pool).await.unwrap();

        assert_eq!(resumed.failed_nodes, ["node-dead"]);
        assert_eq!(
            resumed.cleared_launches,
            [("node-waiting".to_owned(), "key-1".to_owned())]
        );
        let reloaded = load(&pool, "job-parked").await.unwrap().unwrap();
        assert_eq!(reloaded.state, "parked");
        assert_eq!(reloaded.updated_at, parked.updated_at);
        assert_eq!(
            reloaded.manifest.park,
            Some(serde_json::json!({"needs": "a decision"}))
        );
        assert_eq!(reloaded, parked);
        assert_eq!(load(&pool, "job-open").await.unwrap(), Some(open));
    }

    #[tokio::test]
    async fn resume_all_fails_a_running_node_whose_run_failed_and_spares_a_live_one() {
        let pool = crate::testdb::fresh_pool().await;
        store_job(&pool, "job-1", "open", CREATED).await;
        seed_run(&pool, DEAD_RUN, "failed").await;
        seed_run(&pool, LIVE_RUN, "running").await;
        seed_node(&pool, "node-dead", "running", Some("job-1"), Some(DEAD_RUN)).await;
        seed_node(&pool, "node-live", "running", Some("job-1"), Some(LIVE_RUN)).await;

        let resumed = resume_all(&pool).await.unwrap();

        assert_eq!(resumed.failed_nodes, ["node-dead"]);
        assert_eq!(node_status(&pool, "node-dead").await, "failed");
        assert_eq!(node_status(&pool, "node-live").await, "running");
    }

    #[tokio::test]
    async fn a_second_resume_all_reports_the_same_jobs_and_nothing_else() {
        let pool = crate::testdb::fresh_pool().await;
        store_job(&pool, "job-1", "open", CREATED).await;
        store_job(&pool, "job-2", "parked", LATER).await;
        seed_run(&pool, DEAD_RUN, "failed").await;
        seed_node(&pool, "node-dead", "running", Some("job-1"), Some(DEAD_RUN)).await;
        seed_node(&pool, "node-waiting", "running", Some("job-1"), None).await;
        reserve(&pool, "node-waiting", "key-1").await;

        let first = resume_all(&pool).await.unwrap();
        assert_eq!(first.jobs, ["job-1", "job-2"]);
        assert_eq!(first.failed_nodes, ["node-dead"]);
        assert_eq!(first.cleared_launches.len(), 1);

        let second = resume_all(&pool).await.unwrap();

        assert_eq!(
            second,
            Resumed {
                jobs: first.jobs,
                failed_nodes: Vec::new(),
                cleared_launches: Vec::new(),
            }
        );
    }

    /// After a restart nothing can still be creating the run of an empty reservation, so boot frees
    /// the key of every job that is not over, a parked one included.
    #[tokio::test]
    async fn resume_all_clears_the_empty_launches_of_nodes_in_unfinished_jobs() {
        let pool = crate::testdb::fresh_pool().await;
        store_job(&pool, "job-open", "open", CREATED).await;
        store_job(&pool, "job-parked", "parked", CREATED).await;
        seed_node(&pool, "node-open", "running", Some("job-open"), None).await;
        seed_node(&pool, "node-parked", "running", Some("job-parked"), None).await;
        reserve(&pool, "node-open", "key-1").await;
        reserve(&pool, "node-open", "key-2").await;
        reserve(&pool, "node-parked", "key-1").await;

        let mut cleared = resume_all(&pool).await.unwrap().cleared_launches;
        cleared.sort();

        assert_eq!(
            cleared,
            [
                ("node-open".to_owned(), "key-1".to_owned()),
                ("node-open".to_owned(), "key-2".to_owned()),
                ("node-parked".to_owned(), "key-1".to_owned()),
            ]
        );
        assert_eq!(transition_rows(&pool).await, 0);
    }

    #[tokio::test]
    async fn resume_all_keeps_every_row_that_is_not_a_spent_launch_of_an_unfinished_job() {
        let pool = crate::testdb::fresh_pool().await;
        store_job(&pool, "job-open", "open", CREATED).await;
        store_job(&pool, "job-done", "finished", CREATED).await;
        seed_node(&pool, "node-open", "running", Some("job-open"), None).await;
        seed_node(&pool, "node-done", "running", Some("job-done"), None).await;
        seed_node(&pool, "node-alone", "running", None, None).await;
        node_run::apply(&pool, "node-open", "launch", "key-holding", "42")
            .await
            .unwrap();
        node_run::apply(&pool, "node-open", "close", "key-other", "")
            .await
            .unwrap();
        reserve(&pool, "node-done", "key-finished").await;
        reserve(&pool, "node-alone", "key-alone").await;

        let resumed = resume_all(&pool).await.unwrap();

        assert!(
            resumed.cleared_launches.is_empty(),
            "{:?}",
            resumed.cleared_launches
        );
        assert_eq!(transition_rows(&pool).await, 4);
        assert_eq!(
            stored_result(&pool, "node-open", "launch", "key-holding")
                .await
                .as_deref(),
            Some("42")
        );
    }

    // ----- clear_spent_launch -----

    #[tokio::test]
    async fn clear_spent_launch_deletes_only_the_empty_row_it_names() {
        let pool = crate::testdb::fresh_pool().await;
        reserve(&pool, "node-1", "key-1").await;
        reserve(&pool, "node-1", "key-2").await;
        reserve(&pool, "node-2", "key-1").await;

        let cleared: bool = clear_spent_launch(&pool, "node-1", "key-1").await.unwrap();

        assert!(cleared);
        assert_eq!(
            stored_result(&pool, "node-1", "launch", "key-1").await,
            None
        );
        assert_eq!(transition_rows(&pool).await, 2);
    }

    /// The row is what makes a launch replay-safe: losing a run id would start a second run.
    #[tokio::test]
    async fn clear_spent_launch_refuses_a_row_holding_a_run_id() {
        let pool = crate::testdb::fresh_pool().await;
        node_run::apply(&pool, "node-1", "launch", "key-1", "42")
            .await
            .unwrap();

        let cleared = clear_spent_launch(&pool, "node-1", "key-1").await.unwrap();

        assert!(!cleared);
        assert_eq!(
            stored_result(&pool, "node-1", "launch", "key-1")
                .await
                .as_deref(),
            Some("42")
        );
    }

    #[tokio::test]
    async fn clear_spent_launch_refuses_an_empty_row_of_another_transition() {
        let pool = crate::testdb::fresh_pool().await;
        node_run::apply(&pool, "node-1", "close", "key-1", "")
            .await
            .unwrap();

        let cleared = clear_spent_launch(&pool, "node-1", "key-1").await.unwrap();

        assert!(!cleared);
        assert_eq!(transition_rows(&pool).await, 1);
    }

    #[tokio::test]
    async fn clear_spent_launch_of_an_absent_row_answers_false_and_changes_nothing() {
        let pool = crate::testdb::fresh_pool().await;
        reserve(&pool, "node-1", "key-other").await;
        reserve(&pool, "node-other", "key-1").await;

        let cleared = clear_spent_launch(&pool, "node-1", "key-1").await.unwrap();

        assert!(!cleared);
        assert_eq!(transition_rows(&pool).await, 2);
    }

    // ----- launch_recovering -----

    /// The whole recovery with the real `launch`: a key that answers `Unresolved` for ever until a
    /// boot frees it, and then starts exactly one run.
    #[tokio::test]
    async fn a_boot_turns_an_unresolved_launch_key_into_one_run() {
        let state = state_with_node().await;
        let pool = &state.pool;
        reserve(pool, "node-1", "key-1").await;

        let before_boot = node_run::launch(
            &state,
            "node-1",
            "key-1",
            "do it".to_owned(),
            None,
            None,
            "shadow",
        )
        .await;
        assert!(
            matches!(before_boot, Err(NodeRunError::Unresolved { .. })),
            "{before_boot:?}"
        );
        assert_eq!(run_rows(pool).await, 0);

        let resumed = resume_all(pool).await.unwrap();
        assert_eq!(
            resumed.cleared_launches,
            [("node-1".to_owned(), "key-1".to_owned())]
        );

        let run_id = recover(&state, "key-1").await.unwrap();

        assert_eq!(run_rows(pool).await, 1);
        assert_eq!(node_run_id(pool, "node-1").await, Some(run_id.to_string()));
        assert_eq!(
            stored_result(pool, "node-1", "launch", "key-1").await,
            Some(run_id.to_string())
        );
    }

    /// The call that made the reservation knows its own create failed, so it gives the key back.
    #[tokio::test]
    async fn a_failing_create_gives_the_key_back_and_the_same_key_then_makes_one_run() {
        let state = state_with_node().await;
        let pool = &state.pool;

        let failed = recover_in_mode(&state, "key-1", REFUSED_WITHOUT_A_PROJECT).await;

        assert!(
            matches!(
                failed,
                Err(NodeRunError::Create(CreateRunError::Invalid(_)))
            ),
            "{failed:?}"
        );
        assert_eq!(transition_rows(pool).await, 0, "the reservation is gone");
        assert_eq!(run_rows(pool).await, 0);
        assert_eq!(node_run_id(pool, "node-1").await, None);

        let run_id = recover(&state, "key-1").await.unwrap();

        assert_eq!(run_rows(pool).await, 1);
        assert_eq!(node_run_id(pool, "node-1").await, Some(run_id.to_string()));
    }

    /// A replay never reaches the create, so input that would fail it cannot cost the stored id.
    #[tokio::test]
    async fn launch_recovering_replay_returns_the_same_run_with_no_second_row() {
        let state = state_with_node().await;
        let pool = &state.pool;
        let first = recover(&state, "key-1").await.unwrap();

        let replay = recover(&state, "key-1").await.unwrap();
        let replay_with_bad_input = recover_in_mode(&state, "key-1", REFUSED_WITHOUT_A_PROJECT)
            .await
            .unwrap();

        assert_eq!(replay, first);
        assert_eq!(replay_with_bad_input, first);
        assert_eq!(run_rows(pool).await, 1);
        assert_eq!(
            stored_result(pool, "node-1", "launch", "key-1").await,
            Some(first.to_string())
        );
    }

    /// In flight is not spent: an empty reservation may belong to a call creating its run right
    /// now, and clearing it would start a second run, so only the failing call itself and boot may.
    #[tokio::test]
    async fn launch_recovering_does_not_clear_a_reservation_it_did_not_make() {
        let state = state_with_node().await;
        let pool = &state.pool;
        reserve(pool, "node-1", "key-1").await;

        let recovered = recover(&state, "key-1").await;
        // Nor with input that would fail: this call never reaches a create, so nothing failed.
        let with_bad_input = recover_in_mode(&state, "key-1", REFUSED_WITHOUT_A_PROJECT).await;

        for answer in [recovered, with_bad_input] {
            match answer {
                Err(NodeRunError::Unresolved { node_id, key }) => {
                    assert_eq!(node_id, "node-1");
                    assert_eq!(key, "key-1");
                }
                other => panic!("expected Unresolved, got {other:?}"),
            }
        }
        assert_eq!(
            stored_result(pool, "node-1", "launch", "key-1")
                .await
                .as_deref(),
            Some("")
        );
        assert_eq!(run_rows(pool).await, 0);
        assert_eq!(node_run_id(pool, "node-1").await, None);
    }

    /// Backdates the reservation, as one left by a run that was cancelled or failed long ago.
    async fn age_reservation(pool: &SqlitePool, node_id: &str, key: &str, secs: i64) {
        let then = (chrono::Utc::now() - chrono::Duration::seconds(secs)).to_rfc3339();
        sqlx::query(
            "UPDATE tree_transitions SET created_at = ?
             WHERE node_id = ? AND transition = 'launch' AND key = ?",
        )
        .bind(then)
        .bind(node_id)
        .bind(key)
        .execute(pool)
        .await
        .unwrap();
    }

    /// A stale empty reservation of a relaunch key (`died-<run>`) is cleared by the retry, which
    /// then starts the run, instead of failing with `Unresolved` until the watchdog parks the node.
    #[tokio::test]
    async fn a_stale_empty_reservation_of_a_died_key_is_cleared_and_makes_one_run() {
        let state = state_with_node().await;
        let pool = &state.pool;
        reserve(pool, "node-1", "died-41").await;
        age_reservation(pool, "node-1", "died-41", 3600).await;

        let run_id = recover(&state, "died-41").await.unwrap();

        assert_eq!(run_rows(pool).await, 1);
        assert_eq!(node_run_id(pool, "node-1").await, Some(run_id.to_string()));
        assert_eq!(
            stored_result(pool, "node-1", "launch", "died-41").await,
            Some(run_id.to_string())
        );
    }

    /// Ticket #780: a launch refused after its own reservation and before any run (the run, the
    /// engine or the worktree) gives the key back; one that may belong to another call, or may
    /// already hold a created run, does not.
    #[test]
    fn only_a_failure_before_the_run_exists_gives_the_key_back() {
        assert!(gives_the_key_back(&NodeRunError::Create(
            CreateRunError::Busy
        )));
        assert!(gives_the_key_back(&NodeRunError::Engine("pin".to_owned())));
        assert!(gives_the_key_back(&NodeRunError::Worktree(
            "gone".to_owned()
        )));
        assert!(!gives_the_key_back(&NodeRunError::Unresolved {
            node_id: "node-1".to_owned(),
            key: "key-1".to_owned(),
        }));
        assert!(!gives_the_key_back(&NodeRunError::NodeNotFound(
            "node-1".to_owned()
        )));
        assert!(!gives_the_key_back(&NodeRunError::Db(
            sqlx::Error::RowNotFound
        )));
    }

    /// Ticket #780: the `branch-<name>` key of a pending start, left reserved with no run long ago,
    /// is cleared on the replay and starts exactly one run instead of answering `Unresolved`.
    #[tokio::test]
    async fn a_stale_empty_reservation_of_a_branch_key_is_recovered_on_replay() {
        let state = state_with_node().await;
        let pool = &state.pool;
        reserve(pool, "node-1", "branch-leaf-self-check-agent").await;
        age_reservation(pool, "node-1", "branch-leaf-self-check-agent", 600).await;

        let run_id = recover(&state, "branch-leaf-self-check-agent")
            .await
            .unwrap();
        let replay = recover(&state, "branch-leaf-self-check-agent")
            .await
            .unwrap();

        assert_eq!(replay, run_id);
        assert_eq!(run_rows(pool).await, 1);
        assert_eq!(
            stored_result(pool, "node-1", "launch", "branch-leaf-self-check-agent").await,
            Some(run_id.to_string())
        );
    }
}
