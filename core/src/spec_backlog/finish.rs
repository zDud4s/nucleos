//! Finishing the backlog: one tree per spec, in dependency order.
//!
//! The plan, in the order it runs: specs that are still `discovered` are extracted and audited
//! first (one may already be done); then each remaining spec gets a tree of its own, a dependency
//! before its dependents, up to `max_parallel` at once and never two together whose declared owned
//! paths overlap (an unknown scope may run beside anything: each tree has its own worktree and
//! branch, and a clash surfaces at landing); when a tree closes, the spec is audited, and a spec
//! that is still not done after `max_rounds` trees becomes `needs_owner`. A spec a restart finds
//! `in_progress` keeps its tree: the first round waits on it instead of starting another.
//!
//! In doubt, a spec is unfinished. A spec file is read, never written: this module has no code that
//! creates, changes or removes a file.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::{Mutex, PoisonError};
use std::task::Poll;
use std::time::Duration;

use rand::RngExt;
use sqlx::SqlitePool;

use super::audit::{AuditReport, SpecLineage};
pub use super::cancel::{CancelReport, CancelTarget, cancel_finish, lift_cancel};
use super::deps::{Cycle, topological_order};
use super::gate;
use super::model::{CriterionStatus, Spec, SpecKind, SpecStatus};
use super::scan::ScanRoots;
use super::store::{self, StoreError};
use super::verdict::{NotDoneReason, Verdict, VerifyState};
use crate::work_nodes::sets_overlap;

/// Which specs to finish.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FinishScope {
    /// Every spec of one registry namespace (`None` is the namespace without a project).
    All { project_id: Option<String> },
    /// One spec and whatever it depends on that is not done yet.
    One { spec_id: String },
}

#[derive(Debug, Clone)]
pub struct FinishConfig {
    /// Trees running at once.
    pub max_parallel: usize,
    /// Trees per spec before it becomes `needs_owner`.
    pub max_rounds: u32,
    /// The branch no tree may be built over.
    pub integration_branch: String,
    pub project_root: String,
    /// Paths each spec writes, by spec id. `Spec` carries no such field, so the caller supplies
    /// them; a spec without an entry has an unknown scope, which never holds another spec back.
    pub owned_paths: BTreeMap<String, Vec<String>>,
    /// Free disk the launcher must report before the next spec tree starts; 0 turns the check
    /// off. Below it the spec stays queued, never failed.
    pub min_free_disk_bytes: u64,
    /// The checkout an audit resolves evidence against.
    pub worktree: PathBuf,
    pub state_dir: Option<PathBuf>,
}

/// One tree to run for one spec.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TreeRequest {
    pub id: String,
    pub spec_id: String,
    pub goal: String,
    pub feature_branch: String,
    pub project_root: String,
    pub project_id: Option<String>,
    /// 1 for the first tree of the spec, 2 for the retry.
    pub round: u32,
}

/// What a tree leaves for the audit, unless it is still live: the runs it made and their lineage
/// roots.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TreeOutcome {
    pub run_ids: Vec<String>,
    pub lineage_roots: Vec<String>,
    /// True when the launcher reached its deadline while the tree was still live.
    pub still_running: bool,
}

/// Runs a tree to its end.
#[async_trait::async_trait]
pub trait TreeLauncher: Send + Sync {
    async fn run_tree(&self, request: &TreeRequest) -> Result<TreeOutcome, String>;

    /// Waits for a tree that already exists (one a restart found under way) and collects what it
    /// left. An error means the tree cannot be waited on, for instance that it does not exist.
    async fn wait_tree(&self, tree_id: &str) -> Result<TreeOutcome, String> {
        Err(format!("this launcher cannot wait on tree {tree_id}"))
    }

    /// Free bytes on the volume the next tree is built on.
    fn free_disk_bytes(&self) -> u64 {
        u64::MAX
    }

    /// True when the project already runs its global cap of live leaves (`max_live_branches_global`):
    /// no new tree starts, the specs are deferred with the intent kept.
    fn at_global_cap(&self) -> bool {
        false
    }

    /// True when the tree waits on somebody (an open decision, a land at its cap).
    async fn tree_stuck(&self, _tree_id: &str) -> bool {
        false
    }

    /// Closes a stuck tree as superseded: its spec is already satisfied on master.
    async fn supersede_tree(&self, tree_id: &str, _reason: &str) -> Result<(), String> {
        Err(format!("this launcher cannot supersede tree {tree_id}"))
    }
}

/// Extracts and audits a spec. Both write their result to the store.
#[async_trait::async_trait]
pub trait SpecPreparer: Send + Sync {
    async fn extract(&self, spec_id: &str) -> Result<(), String>;
    async fn audit(&self, spec_id: &str, lineage: &SpecLineage) -> Result<AuditReport, String>;

    /// `audit`, before any tree exists (and of a stuck one): it judges the integration branch, not
    /// the spec branch. A doubt here means the work was not started, so no owner question is
    /// raised.
    async fn audit_before_tree(
        &self,
        spec_id: &str,
        lineage: &SpecLineage,
    ) -> Result<AuditReport, String> {
        self.audit(spec_id, lineage).await
    }
}

pub struct FinishDeps<'a> {
    pub launcher: &'a dyn TreeLauncher,
    pub preparer: &'a dyn SpecPreparer,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FinishReport {
    /// Ids of the trees started, in the order they started.
    pub trees: Vec<String>,
    pub done: Vec<String>,
    pub needs_owner: Vec<String>,
    /// Already done when finish began; touched by nothing.
    pub skipped: Vec<String>,
    /// Not launched because their tree would have been over the integration branch.
    pub refused: Vec<String>,
    /// Not launched because a dependency ended `needs_owner`, refused or blocked.
    pub blocked: Vec<String>,
    /// Still queued because the disk was below the floor; the finish intent stays, and the sweeper
    /// runs another pass later.
    pub deferred: Vec<String>,
    /// Why `deferred` holds what it holds, when it is not the disk floor (the global live-branch cap).
    pub deferred_reason: Option<String>,
    /// Not launched because the owner cancelled their finish (`POST /backlog/finish/cancel`).
    pub cancelled: Vec<String>,
    /// Held for a later pass, intent kept: a launch the daemon refused, a tree still live at the
    /// ceiling, or a spec whose pass errored (and what waits on them).
    pub retry: Vec<String>,
    /// Held for a later pass because verify is still queued behind other work: a capacity wait, so
    /// the intent stays and the sweep polls again on its normal cadence, with no failure counted.
    pub waiting: Vec<String>,
    pub cycles: Vec<Cycle>,
}

#[derive(Debug)]
pub enum FinishError {
    Store(StoreError),
    /// Something finish needs to start is missing (a project, its root).
    Config(String),
    /// The scan that discovers the project's specs failed.
    Scan(String),
}

impl fmt::Display for FinishError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            FinishError::Store(error) => write!(f, "{error}"),
            FinishError::Config(what) => write!(f, "cannot finish the backlog: {what}"),
            FinishError::Scan(what) => write!(f, "cannot scan the specs: {what}"),
        }
    }
}

impl std::error::Error for FinishError {}

impl From<StoreError> for FinishError {
    fn from(error: StoreError) -> Self {
        FinishError::Store(error)
    }
}

/// The branch a spec's trees are built on: `spec/<file stem>`, so never an integration branch
/// unless the owner named one `spec/...` on purpose (which `finish_with` then refuses).
pub fn derived_branch(spec_path: &str) -> String {
    let file = spec_path.rsplit(['/', '\\']).next().unwrap_or(spec_path);
    let stem = file.strip_suffix(".md").unwrap_or(file);
    let clean: String = stem
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.') {
                c
            } else {
                '-'
            }
        })
        .collect();
    format!("spec/{clean}")
}

pub use super::daemon::{
    ProjectPaths, audit_one, extract_one, finish, no_tools_run_request, project_id_for_root,
    record_extraction_run, resolve_project, resume_finishes, reviewer_run_request, run_sweep_loop,
    settle_intent, sweep_finishes,
};

/// The runs that extracted the spec, oldest first.
pub async fn extraction_run_ids(
    pool: &SqlitePool,
    spec_id: &str,
) -> Result<Vec<String>, StoreError> {
    Ok(
        sqlx::query_scalar(
            "SELECT run_id FROM spec_extraction_runs WHERE spec_id = ? ORDER BY seq",
        )
        .bind(spec_id)
        .fetch_all(pool)
        .await?,
    )
}

/// Everything that took part in making the spec: its extraction runs and the given trees' runs.
/// An audit must come from none of them.
pub async fn lineage_for(
    pool: &SqlitePool,
    spec_id: &str,
    outcomes: &[TreeOutcome],
) -> Result<SpecLineage, StoreError> {
    let mut lineage = SpecLineage {
        run_ids: extraction_run_ids(pool, spec_id).await?,
        lineage_roots: Vec::new(),
    };
    for outcome in outcomes {
        lineage.run_ids.extend(outcome.run_ids.iter().cloned());
        lineage
            .lineage_roots
            .extend(outcome.lineage_roots.iter().cloned());
    }
    dedup_in_order(&mut lineage.run_ids);
    dedup_in_order(&mut lineage.lineage_roots);
    Ok(lineage)
}

fn dedup_in_order(items: &mut Vec<String>) {
    let mut seen = BTreeSet::new();
    items.retain(|item| seen.insert(item.clone()));
}

// ----- the plan -----

type Running<'a> =
    Vec<Pin<Box<dyn Future<Output = (String, Result<SpecRun, FinishError>)> + Send + 'a>>>;

/// How one spec's rounds ended.
struct SpecRun {
    trees: Vec<String>,
    finished: bool,
    /// Held for a later pass instead of ended: the spec keeps its status and tree id, so the next
    /// pass adopts what it has. Never `finished`.
    postponed: bool,
    /// The hold is a capacity wait (verify queued), not a failure to count.
    waiting: bool,
    /// Another pass settled the spec while this one waited for it: nothing to announce here.
    elsewhere: bool,
}

impl SpecRun {
    fn ended(trees: Vec<String>, finished: bool) -> Self {
        Self {
            trees,
            finished,
            postponed: false,
            waiting: false,
            elsewhere: false,
        }
    }

    fn elsewhere(finished: bool) -> Self {
        Self {
            elsewhere: true,
            ..Self::ended(Vec::new(), finished)
        }
    }

    fn held(trees: Vec<String>) -> Self {
        Self {
            postponed: true,
            ..Self::ended(trees, false)
        }
    }

    /// [`SpecRun::held`] for a capacity wait.
    fn waiting(trees: Vec<String>) -> Self {
        Self {
            waiting: true,
            ..Self::held(trees)
        }
    }
}

/// A spec waiting for its turn.
struct Waiting {
    spec: Spec,
    owned: Vec<String>,
    waits_on: Vec<String>,
}

/// Where a `discovered` spec stands after extraction and its first audit.
enum Prepared {
    Ready,
    Done,
    NeedsOwner,
    NotASpec,
    /// The audit could not measure (verify answered `Unknown`): tried again on a later pass,
    /// bounded with back-off, never handed to the owner for it.
    Retry,
    /// Verify is queued behind other work: tried again on a later pass, never counted.
    Waiting,
}

/// Resolves the first of the futures that is ready, removing it. `None` when nothing runs.
async fn next_finished(
    running: &mut Running<'_>,
) -> Option<(String, Result<SpecRun, FinishError>)> {
    if running.is_empty() {
        return None;
    }
    std::future::poll_fn(|cx| {
        for index in 0..running.len() {
            if let Poll::Ready(output) = running[index].as_mut().poll(cx) {
                drop(running.swap_remove(index));
                return Poll::Ready(Some(output));
            }
        }
        Poll::Pending
    })
    .await
}

/// A spec may start unless its declared paths overlap those of a running spec. An unknown scope
/// (no paths) is never a reason to wait: every tree works in its own worktree and merges into its
/// own spec branch, so a clash shows at landing, where the conflict resolver is.
fn compatible(owned: &[String], running: &[(String, Vec<String>)]) -> bool {
    owned.is_empty()
        || running
            .iter()
            .all(|(_, other)| other.is_empty() || sets_overlap(owned, other).is_none())
}

/// Whether an error text says the database pool timed out (`sqlx::Error::PoolTimedOut`): the daemon
/// was busy, nothing is wrong with the spec, and the same call succeeds a pass later.
fn is_transient_db_error(reason: &str) -> bool {
    let reason = reason.to_ascii_lowercase();
    reason.contains("pool timed out") || reason.contains("pooltimedout")
}

/// The tree an `in_progress` spec already has, which a restart adopts instead of replacing. One with
/// no tree id has none to adopt: `drive_spec` records the id before the launch creates the tree, so
/// a crash that left the id null left no tree behind, and round 1 runs as for any other spec.
pub(super) fn adoptable_tree(spec: &Spec) -> Option<String> {
    if spec.status == SpecStatus::InProgress {
        spec.tree_id.clone()
    } else {
        None
    }
}

async fn load_scope(pool: &SqlitePool, scope: &FinishScope) -> Result<Vec<Spec>, StoreError> {
    match scope {
        FinishScope::All { project_id } => {
            store::list_specs_by_project(pool, project_id.as_deref()).await
        }
        FinishScope::One { spec_id } => {
            let mut specs: Vec<Spec> = Vec::new();
            let mut pending = vec![spec_id.clone()];
            let mut seen = BTreeSet::new();
            while let Some(id) = pending.pop() {
                if !seen.insert(id.clone()) {
                    continue;
                }
                let Some(spec) = store::get_spec(pool, &id).await? else {
                    if id == *spec_id {
                        return Err(StoreError::NotFound(format!("spec {id}")));
                    }
                    continue;
                };
                if spec.status != SpecStatus::Done {
                    for dep in store::list_deps(pool, &id).await? {
                        pending.push(dep.depends_on);
                    }
                }
                specs.push(spec);
            }
            specs.sort_by(|a, b| a.path.cmp(&b.path));
            Ok(specs)
        }
    }
}

async fn mark_needs_owner(
    pool: &SqlitePool,
    spec_id: &str,
    reason: &str,
) -> Result<(), StoreError> {
    store::set_status(pool, spec_id, SpecStatus::NeedsOwner, Some(reason)).await
}

/// Extracts a `discovered` spec and audits it before any tree is started.
async fn prepare(
    pool: &SqlitePool,
    preparer: &dyn SpecPreparer,
    spec: &Spec,
) -> Result<Prepared, FinishError> {
    // A spec already `extracted` keeps its criteria (extraction only runs for a spec whose text
    // changed, which resets it to `discovered`), so a pass re-entering it for a capacity wait does
    // not pay for another extraction.
    let extraction = if spec.status == SpecStatus::Extracted {
        Ok(())
    } else {
        preparer.extract(&spec.id).await
    };
    if let Err(reason) = extraction {
        store::set_status(
            pool,
            &spec.id,
            SpecStatus::Discovered,
            Some(&format!("extraction failed: {reason}")),
        )
        .await?;
        return Ok(Prepared::NeedsOwner);
    }
    let Some(extracted) = store::get_spec(pool, &spec.id).await? else {
        return Err(StoreError::NotFound(format!("spec {}", spec.id)).into());
    };
    if matches!(extracted.kind, SpecKind::Review | SpecKind::Note) {
        return Ok(Prepared::NotASpec);
    }
    if extracted.status == SpecStatus::NeedsOwner {
        return Ok(Prepared::NeedsOwner);
    }
    // A spec unchanged since its last audit is not audited again before its tree: that verdict
    // was not Done (a Done spec never gets here), and the audit after the tree decides.
    if extracted.last_audited_sha.as_deref() == Some(extracted.content_sha.as_str()) {
        return Ok(Prepared::Ready);
    }
    let lineage = lineage_for(pool, &spec.id, &[]).await?;
    // An audit that cannot run is not a verdict: the spec still gets its tree, and the audit after
    // the tree decides.
    let audited = preparer.audit_before_tree(&spec.id, &lineage).await;
    if audited.is_ok() {
        gate::audited(pool, &spec.id).await;
    }
    Ok(match audited {
        Ok(report) if report.status == SpecStatus::Done && report.verdict == Verdict::Done => {
            Prepared::Done
        }
        // Verify measured nothing: not the spec's doing, so no tree and no owner; audited again
        // on a later pass, and only after the bounded retries the owner is asked.
        // Verify is still queued behind other work: a capacity wait, held without a count. The
        // spec stays `extracted` and keeps its stored scope ticket, which sends the next pass back
        // here to poll it instead of to the tree, with no new extraction.
        Ok(report) if report.verify == VerifyState::Queued => Prepared::Waiting,
        Ok(report) if unmeasured_inconclusive(&report) => {
            let why = format!(
                "the audit before the tree could not measure: verify {:?}",
                report.verify
            );
            if gate::give_up(pool, &spec.id, &why).await {
                Prepared::NeedsOwner
            } else {
                Prepared::Retry
            }
        }
        // Doubt alone: a tree cannot settle it, so the owner decides and no tree is opened.
        Ok(report) if matches!(report.verdict, Verdict::Inconclusive(_)) => {
            mark_needs_owner(pool, &spec.id, &inconclusive_reason(&report)).await?;
            Prepared::NeedsOwner
        }
        Ok(_) => Prepared::Ready,
        Err(reason) => {
            // Said once in the feed, so a spec that went to its tree unaudited is not silent.
            let summary = format!(
                "the audit before the tree could not run for {}: {reason}",
                extracted.path
            );
            tracing::warn!(spec = %spec.id, %reason, "audit before the tree could not run");
            let _ = crate::feed::append(pool, None, "spec_audit_unavailable", &summary, None, None)
                .await;
            Prepared::Ready
        }
    })
}

async fn goal_for(
    pool: &SqlitePool,
    spec: &Spec,
    round: u32,
    previous: Option<&str>,
) -> Result<String, StoreError> {
    let criteria = store::list_criteria(pool, &spec.id).await?;
    let mut goal = format!(
        "Finish the spec at {} ({}). Make every one of its acceptance criteria true in the code, \
         with tests, on this branch. The spec file itself is read-only: never edit, move or \
         delete it.\n\nCriteria:\n",
        spec.path, spec.title
    );
    for criterion in &criteria {
        goal.push_str(&format!(
            "- [{}] {}\n",
            criterion.status.as_str(),
            criterion.text
        ));
    }
    let gaps = super::audit::goal_lines(&criteria);
    if !gaps.is_empty() {
        goal.push_str("\nThe audit judges by evidence. Fix these:\n");
        for line in gaps {
            goal.push_str(&line);
            goal.push('\n');
        }
    }
    if let (true, Some(reason)) = (round > 1, previous) {
        goal.push_str(&format!(
            "\nRound {round}: the previous tree did not finish the spec ({reason}). Address what \
             it left open.\n"
        ));
    }
    Ok(goal)
}

/// An inconclusive audit whose verify measured nothing: a retry, not an owner matter.
fn unmeasured_inconclusive(report: &AuditReport) -> bool {
    report.verify == VerifyState::Unknown && matches!(report.verdict, Verdict::Inconclusive(_))
}

/// The `needs_owner` reason of a spec whose audit is inconclusive.
fn inconclusive_reason(report: &AuditReport) -> String {
    format!(
        "the audit is inconclusive ({:?}): every unsettled criterion is in doubt, so no tree is \
         opened; the owner decides whether the spec is done",
        report.verdict
    )
}

/// How many criteria are in doubt when doubt is all that keeps the spec from done.
///
/// Another tree cannot settle a doubt, so a round is only worth paying for when a criterion is
/// unmet (or still unreviewed) or verify is red. `None` means another round is warranted.
fn only_doubts_left(report: &AuditReport) -> Option<usize> {
    if report.verify == VerifyState::Red {
        return None;
    }
    let Verdict::NotDone(reasons) = &report.verdict else {
        return None;
    };
    let mut doubts = 0;
    for reason in reasons {
        match reason {
            NotDoneReason::VerifyNotGreen => {}
            NotDoneReason::Unresolved {
                status: CriterionStatus::Doubt,
                ..
            } => doubts += 1,
            _ => return None,
        }
    }
    (doubts > 0).then_some(doubts)
}

/// Waits on the tries of one tree wait that may hit infrastructure before the spec is parked (spec G2).
const INFRA_WAIT_ATTEMPTS: u32 = 4;
/// The first pause between those tries; each next one is three times longer (5 s, 15 s, 45 s).
#[cfg(not(test))]
const INFRA_WAIT_BASE: Duration = Duration::from_secs(5);
#[cfg(test)]
const INFRA_WAIT_BASE: Duration = Duration::from_millis(1);

/// Whether a wait's error says the machine failed (a DB pool timeout, a locked database), not that
/// the tree cannot be waited on.
fn is_infra_error(reason: &str) -> bool {
    let reason = reason.to_ascii_lowercase();
    [
        "pool timed out",
        "pooltimedout",
        "database is locked",
        "infrastructure failure",
    ]
    .iter()
    .any(|marker| reason.contains(marker))
}

/// `wait_tree`, repeated with a growing pause while it fails on infrastructure, up to
/// [`INFRA_WAIT_ATTEMPTS`] tries in all. Any other answer is returned at once.
async fn wait_tree_retrying(
    launcher: &dyn TreeLauncher,
    tree_id: &str,
) -> Result<TreeOutcome, String> {
    let mut pause = INFRA_WAIT_BASE;
    let mut attempt = 1;
    loop {
        match launcher.wait_tree(tree_id).await {
            Err(reason) if is_infra_error(&reason) && attempt < INFRA_WAIT_ATTEMPTS => {
                tokio::time::sleep(pause).await;
                pause *= 3;
                attempt += 1;
            }
            other => return other,
        }
    }
}

/// Holds the spec for a later pass, unless that has happened too often and the owner is asked.
async fn held_unless_spent(
    pool: &SqlitePool,
    spec_id: &str,
    trees: Vec<String>,
    reason: &str,
) -> SpecRun {
    if gate::give_up(pool, spec_id, reason).await {
        SpecRun::ended(trees, false)
    } else {
        SpecRun::held(trees)
    }
}

/// One spec, start to end: up to `max_rounds` trees, each followed by an audit.
async fn drive_spec(
    pool: &SqlitePool,
    launcher: &dyn TreeLauncher,
    preparer: &dyn SpecPreparer,
    config: &FinishConfig,
    spec: Spec,
    nonce: String,
) -> Result<SpecRun, FinishError> {
    // One driver per spec, from the launch decision to the closing audit; the row is read again
    // under it, as another pass may have moved the spec since this one planned it.
    let (_drive, waited_for_it) = gate::drive_lock(pool, &spec.id).await;
    let Some(mut spec) = store::get_spec(pool, &spec.id).await? else {
        return Ok(SpecRun::elsewhere(false));
    };
    if spec.status == SpecStatus::Done {
        return Ok(SpecRun::elsewhere(true));
    }
    if matches!(spec.status, SpecStatus::NeedsOwner | SpecStatus::Abandoned)
        || (waited_for_it
            && adoptable_tree(&spec).is_none()
            && store::finish_cancelled(pool, &spec.id).await?)
    {
        return Ok(SpecRun::elsewhere(false));
    }
    let branch = derived_branch(&spec.path);
    let short: String = spec.id.chars().take(12).collect();
    let mut outcomes: Vec<TreeOutcome> = Vec::new();
    let mut trees = Vec::new();
    let mut last: Option<String> = None;
    let mut adopted = adoptable_tree(&spec);
    for round in 1..=config.max_rounds {
        // The id recorded before a launch that was never accepted: it is launched as it is.
        let mut relaunch: Option<String> = None;
        // An unfinished tree on the spec's branch is waited on, never doubled.
        let open = super::open_tree::adopt(pool, &mut spec, &branch, &config.project_root).await?;
        adopted = open.or(adopted);
        let waited = if let Some(tree_id) = adopted.take() {
            // A tree the spec already has: never a replacement beside it, even if it is gone.
            use super::stuck_audit::{Reaudit, reaudit_if_stuck};
            if reaudit_if_stuck(pool, launcher, preparer, &spec, &tree_id).await
                == Reaudit::Superseded
            {
                return Ok(SpecRun::ended(trees, true));
            }
            match wait_tree_retrying(launcher, &tree_id).await {
                // No tree and no accepted launch: a crash fell between recording the id and
                // creating the tree. Nothing vanished, so the same id is launched again (the
                // launcher replays an id it already has instead of making a second tree).
                Err(_) if !spec.tree_launched => {
                    relaunch = Some(tree_id);
                    None
                }
                // The machine, not the tree, failed the wait (a DB pool timeout): the spec is not
                // handed to the owner for good. It stays `in_progress` with its tree id and an
                // explicit infrastructure reason, and the next pass adopts the tree again.
                // Bounded: one that lasts through every backoff goes to the owner below.
                Err(reason)
                    if is_infra_error(&reason) && !gate::resume_failed(pool, &spec.id).await =>
                {
                    tracing::warn!(spec = %spec.id, %tree_id, %reason, "waiting on the tree hit infrastructure");
                    store::set_status(
                        pool,
                        &spec.id,
                        SpecStatus::InProgress,
                        Some(&format!(
                            "infrastructure: waiting on tree {tree_id} failed \
                             {INFRA_WAIT_ATTEMPTS} times ({reason}); parked, retried next pass"
                        )),
                    )
                    .await?;
                    return Ok(SpecRun::held(trees));
                }
                Err(reason) => {
                    mark_needs_owner(
                        pool,
                        &spec.id,
                        &format!("tree {tree_id} cannot be resumed: {reason}"),
                    )
                    .await?;
                    return Ok(SpecRun::ended(trees, false));
                }
                waited => {
                    gate::resume_ok(pool, &spec.id).await;
                    Some((tree_id, waited))
                }
            }
        } else {
            None
        };
        let (tree_id, launched) = if let Some(waited) = waited {
            waited
        } else {
            let request = TreeRequest {
                // A new id per round, or the second launch would replay the first tree.
                id: relaunch.unwrap_or_else(|| format!("spec-{short}-r{round}-{nonce}")),
                spec_id: spec.id.clone(),
                goal: goal_for(pool, &spec, round, last.as_deref()).await?,
                feature_branch: branch.clone(),
                project_root: config.project_root.clone(),
                project_id: spec.project_id.clone(),
                round,
            };
            store::set_status(pool, &spec.id, SpecStatus::InProgress, None).await?;
            store::set_tree_id(pool, &spec.id, &request.id).await?;
            trees.push(request.id.clone());
            let launched = launcher.run_tree(&request).await;
            if launched.is_ok() {
                // The launcher took the tree: from here a missing tree really vanished.
                store::set_tree_launched(pool, &spec.id).await?;
                gate::recovered(pool, &spec.id).await;
            }
            (request.id, launched)
        };
        match launched {
            Ok(outcome) if outcome.still_running => {
                // A live tree at the ceiling is not a verdict: the spec stays `in_progress` with
                // its tree id, and the next pass adopts the tree.
                tracing::warn!(spec = %spec.id, %tree_id, "the tree is still live at the ceiling");
                return Ok(SpecRun::held(trees));
            }
            Ok(outcome) => outcomes.push(outcome),
            Err(reason) => {
                // A launch the daemon never accepted spent no round: the id is recorded, so the next
                // pass launches the same tree again.
                let accepted = store::get_spec(pool, &spec.id)
                    .await?
                    .is_some_and(|stored| stored.tree_launched);
                if !accepted {
                    tracing::warn!(spec = %spec.id, %reason, "the tree could not be launched");
                    trees.retain(|launched| *launched != tree_id);
                    let why = format!("the tree could not be launched: {reason}");
                    return Ok(held_unless_spent(pool, &spec.id, trees, &why).await);
                }
                last = Some(format!("round {round}: the tree failed: {reason}"));
                continue;
            }
        }
        let lineage = lineage_for(pool, &spec.id, &outcomes).await?;
        let audited = preparer.audit(&spec.id, &lineage).await;
        if audited.is_ok() {
            gate::audited(pool, &spec.id).await;
        }
        if audited.as_ref().is_ok_and(|report| {
            !unmeasured_inconclusive(report) && report.verify != VerifyState::Queued
        }) {
            gate::measured(pool, &spec.id).await;
        }
        match audited {
            Ok(report) if report.status == SpecStatus::Done && report.verdict == Verdict::Done => {
                return Ok(SpecRun::ended(trees, true));
            }
            // Verify is still queued behind other work: a capacity wait, held without a count and
            // never handed to the owner.
            Ok(report) if report.verify == VerifyState::Queued => {
                return Ok(SpecRun::waiting(trees));
            }
            // Verify measured nothing: held for a later pass instead of asking the owner about a
            // doubt the machine could not settle. Counted on its own streak, as each hold
            // launches another tree, which would end the `error:` streak; spent, the owner is asked.
            Ok(report) if unmeasured_inconclusive(&report) => {
                return Ok(if gate::give_up_unmeasured(pool, &spec.id).await {
                    SpecRun::ended(trees, false)
                } else {
                    SpecRun::held(trees)
                });
            }
            Ok(report) if matches!(report.verdict, Verdict::Inconclusive(_)) => {
                mark_needs_owner(pool, &spec.id, &inconclusive_reason(&report)).await?;
                return Ok(SpecRun::ended(trees, false));
            }
            Ok(report) => {
                if let Some(doubts) = only_doubts_left(&report) {
                    mark_needs_owner(
                        pool,
                        &spec.id,
                        &format!(
                            "{doubts} criteria are in doubt and the suite is not red; \
                             the owner has to settle them"
                        ),
                    )
                    .await?;
                    return Ok(SpecRun::ended(trees, false));
                }
                last = Some(format!(
                    "round {round}: the audit says {:?}",
                    report.verdict
                ))
            }
            // The audit could not read the database: not a verdict on the work, so no round and no
            // `needs_owner`; the spec keeps its tree and the next pass audits it again.
            Err(reason) if is_transient_db_error(&reason) => {
                tracing::warn!(spec = %spec.id, %reason, "the audit hit a busy database; retried on the next pass");
                let why = format!("the audit hit a busy database: {reason}");
                return Ok(if gate::give_up_busy_audit(pool, &spec.id, &why).await {
                    SpecRun::ended(trees, false)
                } else {
                    SpecRun::held(trees)
                });
            }
            Err(reason) => last = Some(format!("round {round}: the audit failed: {reason}")),
        }
    }
    let why = last.unwrap_or_else(|| "no round was allowed".to_owned());
    let reason = format!("not done after {} tree(s); {why}", trees.len());
    mark_needs_owner(pool, &spec.id, &reason).await?;
    store::add_question(
        pool,
        &spec.id,
        &format!(
            "{} is still not done after {} tree(s) ({why}). What should happen next?",
            spec.path,
            trees.len()
        ),
    )
    .await?;
    Ok(SpecRun::ended(trees, false))
}

fn fresh_nonce() -> String {
    rand::rng()
        .random::<[u8; 4]>()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// Finishes the backlog through `deps`. See the module doc for the order of things.
pub async fn finish_with<'a>(
    pool: &'a SqlitePool,
    deps: &FinishDeps<'a>,
    config: &'a FinishConfig,
    scope: FinishScope,
) -> Result<FinishReport, FinishError> {
    // A spec written since the last scan is part of "everything".
    let scanned_project = match &scope {
        FinishScope::All { project_id } => Some(project_id.clone()),
        FinishScope::One { spec_id } => store::get_spec(pool, spec_id)
            .await?
            .map(|spec| spec.project_id),
    };
    if let Some(project_id) = scanned_project {
        let roots = ScanRoots {
            project_root: Some(PathBuf::from(&config.project_root)),
            state_dir: config.state_dir.clone(),
        };
        super::scan::scan(pool, project_id.as_deref(), &roots)
            .await
            .map_err(|error| FinishError::Scan(format!("{error:?}")))?;
    }

    let mut report = FinishReport::default();
    let mut done_ids: BTreeSet<String> = BTreeSet::new();
    // Specs that will not finish in this run; whatever waits on one is blocked.
    let mut stopped: BTreeSet<String> = BTreeSet::new();

    // A project-wide sweep that could not launch a new tree (global cap, or the disk floor the
    // daemon makes unreachable when leaves are full) does not spend runs preparing specs either:
    // they stay queued and the sweeper retries. The owner's single-spec finish always prepares.
    let prep_at_cap = matches!(scope, FinishScope::All { .. }) && deps.launcher.at_global_cap();
    let prep_held = matches!(scope, FinishScope::All { .. })
        && (prep_at_cap
            || (config.min_free_disk_bytes > 0
                && deps.launcher.free_disk_bytes() < config.min_free_disk_bytes));
    let mut prep_deferred: Vec<String> = Vec::new();

    // 1. Sort what is in scope: done ones are left alone, the rest is prepared.
    let mut runnable: Vec<Spec> = Vec::new();
    for spec in load_scope(pool, &scope).await? {
        let spec = if let FinishScope::One { spec_id } = &scope
            && spec.id == *spec_id
            && spec.status == SpecStatus::NeedsOwner
        {
            store::set_status(pool, &spec.id, SpecStatus::Discovered, None).await?;
            store::get_spec(pool, &spec.id).await?.unwrap_or(spec)
        } else {
            spec
        };
        if spec.status == SpecStatus::Done {
            done_ids.insert(spec.id.clone());
            report.skipped.push(spec.id);
            continue;
        }
        if spec.status == SpecStatus::Abandoned
            || matches!(spec.kind, SpecKind::Review | SpecKind::Note)
        {
            continue;
        }
        // Cancelled by the owner: neither prepared nor launched, and what waits on it is blocked.
        // A tree a restart would adopt is already open, and a cancel never touches one.
        if adoptable_tree(&spec).is_none() && store::finish_cancelled(pool, &spec.id).await? {
            stopped.insert(spec.id.clone());
            report.cancelled.push(spec.id);
            continue;
        }
        // An extracted spec whose audit waits on a stored scope ticket is prepared again to poll it.
        let needs_prepare = match spec.status {
            SpecStatus::Discovered | SpecStatus::Extracting => true,
            SpecStatus::Extracted => super::daemon::has_scope_ticket(pool, &spec.id)
                .await
                .unwrap_or(false),
            _ => false,
        };
        match spec.status {
            // Already with the owner: it blocks its dependents, but is not announced again.
            SpecStatus::NeedsOwner => {
                stopped.insert(spec.id);
            }
            _ if needs_prepare && prep_held => {
                prep_deferred.push(spec.id);
            }
            _ if needs_prepare => {
                let prepared = prepare(pool, deps.preparer, &spec).await;
                if prepared.is_ok() {
                    gate::recovered(pool, &spec.id).await;
                }
                match prepared {
                    Ok(Prepared::Ready) => {
                        let fresh = store::get_spec(pool, &spec.id).await?.unwrap_or(spec);
                        runnable.push(fresh);
                    }
                    Ok(Prepared::Done) => {
                        done_ids.insert(spec.id.clone());
                        report.done.push(spec.id);
                    }
                    Ok(Prepared::NeedsOwner) => {
                        stopped.insert(spec.id.clone());
                        report.needs_owner.push(spec.id);
                    }
                    Ok(Prepared::NotASpec) => {}
                    Ok(Prepared::Retry) => report.retry.push(spec.id),
                    Ok(Prepared::Waiting) => report.waiting.push(spec.id),
                    // One spec's error stays in that spec, here as in its drive.
                    Err(error) => {
                        tracing::warn!(spec = %spec.id, %error, "preparing a spec errored");
                        if gate::give_up(pool, &spec.id, &error.to_string()).await {
                            stopped.insert(spec.id.clone());
                            report.needs_owner.push(spec.id);
                        } else {
                            report.retry.push(spec.id);
                        }
                    }
                }
            }
            _ => runnable.push(spec),
        }
    }

    // 2. Never a tree over the integration branch.
    let integration = config.integration_branch.trim();
    runnable.retain(|spec| {
        if derived_branch(&spec.path) == integration {
            stopped.insert(spec.id.clone());
            report.refused.push(spec.id.clone());
            false
        } else {
            true
        }
    });

    // 3. Order by dependency; a loop goes to the owner and takes its members out of the plan.
    let mut pairs: Vec<(String, String)> = Vec::new();
    for spec in &runnable {
        for dep in store::list_deps(pool, &spec.id).await? {
            pairs.push((dep.spec_id, dep.depends_on));
        }
    }
    let order = loop {
        let ids: Vec<String> = runnable.iter().map(|spec| spec.id.clone()).collect();
        match topological_order(&ids, &pairs) {
            Ok(order) => break order,
            Err(cycle) => {
                for member in &cycle.specs {
                    mark_needs_owner(pool, member, "part of a dependency loop").await?;
                    stopped.insert(member.clone());
                    report.needs_owner.push(member.clone());
                }
                if let Some(first) = cycle.specs.first() {
                    store::add_question(pool, first, &cycle.owner_question()).await?;
                }
                runnable.retain(|spec| !cycle.specs.contains(&spec.id));
                report.cycles.push(cycle);
            }
        }
    };

    // 4. A dependency outside the plan is satisfied when it is done, or a review or a note (which
    // are never built). One that is abandoned or does not exist sends the dependent to the owner.
    let planned: BTreeSet<String> = runnable.iter().map(|spec| spec.id.clone()).collect();
    for (from, target) in &pairs {
        if planned.contains(target)
            || done_ids.contains(target)
            || stopped.contains(target)
            || prep_deferred.contains(target)
            || report.retry.contains(target)
            || report.waiting.contains(target)
        {
            continue;
        }
        let invalid = match store::get_spec(pool, target).await? {
            Some(spec) if spec.status == SpecStatus::Done => None,
            Some(spec) if matches!(spec.kind, SpecKind::Review | SpecKind::Note) => None,
            Some(spec) if spec.status == SpecStatus::Abandoned => {
                Some(format!("dependency {target} is abandoned"))
            }
            Some(_) => {
                stopped.insert(target.clone());
                continue;
            }
            None => Some(format!("dependency {target} does not exist")),
        };
        let Some(reason) = invalid else {
            done_ids.insert(target.clone());
            continue;
        };
        // The target is not stopped, only the dependent: whatever waits on it is blocked below.
        if stopped.insert(from.clone()) {
            mark_needs_owner(pool, from, &reason).await?;
            report.needs_owner.push(from.clone());
            runnable.retain(|spec| spec.id != *from);
        }
    }

    // 5. Run them.
    let mut queue: Vec<Waiting> = Vec::new();
    for id in &order {
        let Some(position) = runnable.iter().position(|spec| spec.id == *id) else {
            continue;
        };
        let spec = runnable.swap_remove(position);
        let waits_on = pairs
            .iter()
            .filter(|(from, _)| *from == spec.id)
            .map(|(_, to)| to.clone())
            .collect();
        queue.push(Waiting {
            owned: config
                .owned_paths
                .get(&spec.id)
                .cloned()
                .unwrap_or_default(),
            spec,
            waits_on,
        });
    }
    let budget = config.max_parallel.max(1);
    let mut running: Running<'a> = Vec::new();
    let mut running_paths: Vec<(String, Vec<String>)> = Vec::new();
    let mut disk_short: bool;
    let mut cap_held: bool;
    loop {
        disk_short = false;
        cap_held = false;
        // What waits on something that will not finish is blocked, and so is what waits on that.
        while let Some(index) = queue
            .iter()
            .position(|waiting| waiting.waits_on.iter().any(|dep| stopped.contains(dep)))
        {
            let blocked = queue.remove(index);
            let dep = blocked
                .waits_on
                .iter()
                .find(|dep| stopped.contains(*dep))
                .cloned()
                .unwrap_or_default();
            // A spec another pass is driving is that pass's to write.
            if !gate::driven(pool, &blocked.spec.id) {
                store::set_status(
                    pool,
                    &blocked.spec.id,
                    SpecStatus::Blocked,
                    Some(&format!("waiting on {dep}, which did not finish")),
                )
                .await?;
            }
            stopped.insert(blocked.spec.id.clone());
            report.blocked.push(blocked.spec.id);
        }
        let mut index = 0;
        while running.len() < budget && index < queue.len() {
            let ready = queue[index]
                .waits_on
                .iter()
                .all(|dep| done_ids.contains(dep));
            if ready && compatible(&queue[index].owned, &running_paths) {
                // At the project-wide cap of live leaves no new tree starts; an adopted one is live already.
                if adoptable_tree(&queue[index].spec).is_none() && deps.launcher.at_global_cap() {
                    cap_held = true;
                    index += 1;
                    continue;
                }
                // A new tree needs room on the disk; one a restart adopted already has its own.
                if adoptable_tree(&queue[index].spec).is_none()
                    && config.min_free_disk_bytes > 0
                    && deps.launcher.free_disk_bytes() < config.min_free_disk_bytes
                {
                    disk_short = true;
                    index += 1;
                    continue;
                }
                // A cancel that arrived while this pass ran still holds the launch back. It is read
                // only while no tree runs: the running futures are not polled while this loop
                // awaits, so a read here could wait forever on a connection one of them holds (a
                // one-connection pool deadlocks outright). With trees running, the check waits for
                // the next launch made from an idle loop, or the next pass.
                if running.is_empty()
                    && adoptable_tree(&queue[index].spec).is_none()
                    && store::finish_cancelled(pool, &queue[index].spec.id).await?
                {
                    let cancelled = queue.remove(index);
                    stopped.insert(cancelled.spec.id.clone());
                    report.cancelled.push(cancelled.spec.id);
                    continue;
                }
                let Waiting { spec, owned, .. } = queue.remove(index);
                let id = spec.id.clone();
                running_paths.push((id.clone(), owned));
                let (launcher, preparer) = (deps.launcher, deps.preparer);
                let nonce = fresh_nonce();
                running.push(Box::pin(async move {
                    let mut outcome =
                        drive_spec(pool, launcher, preparer, config, spec, nonce).await;
                    // Counted here, not by the loop: it must not await the database while trees run.
                    match &outcome {
                        Err(error) => {
                            tracing::warn!(spec = %id, %error, "a spec's finish errored");
                            if gate::give_up(pool, &id, &error.to_string()).await {
                                outcome = Ok(SpecRun::ended(Vec::new(), false));
                            }
                        }
                        Ok(run) if !run.postponed => gate::recovered(pool, &id).await,
                        Ok(_) => {}
                    }
                    (id, outcome)
                }));
            } else {
                index += 1;
            }
        }
        if running.is_empty() {
            break;
        }
        // The claim is not held while waiting, so another request can be served meanwhile.
        let Some((id, outcome)) = gate::unclaimed(next_finished(&mut running)).await else {
            break;
        };
        running_paths.retain(|(running_id, _)| *running_id != id);
        // One spec's error stays in that spec: it is retried by a later pass while the independent
        // specs go on.
        let Ok(outcome) = outcome else {
            report.retry.push(id);
            continue;
        };
        report.trees.extend(outcome.trees);
        if outcome.elsewhere {
            if outcome.finished {
                done_ids.insert(id.clone());
                report.skipped.push(id);
            } else {
                stopped.insert(id);
            }
        } else if outcome.postponed {
            if outcome.waiting {
                report.waiting.push(id);
            } else {
                report.retry.push(id);
            }
        } else if outcome.finished {
            done_ids.insert(id.clone());
            report.done.push(id);
        } else {
            stopped.insert(id.clone());
            report.needs_owner.push(id);
        }
    }
    // Nothing runs. With the disk short, what is left waits for room (or for what waits for it):
    // still queued, not failed, and handed back for the caller to retry.
    if disk_short || cap_held || !prep_deferred.is_empty() {
        report.deferred = queue.drain(..).map(|left| left.spec.id).collect();
        if cap_held && !disk_short {
            report.deferred_reason = Some(
                "the project is at max_live_branches_global; no new tree starts until a branch lands"
                    .to_owned(),
            );
        }
    }
    // Specs left unprepared because no tree could start; what waits on them was drained above.
    if !prep_deferred.is_empty() {
        report.deferred.extend(prep_deferred);
        if prep_at_cap && !disk_short {
            report.deferred_reason = Some(
                "the project is at max_live_branches_global (at capacity; preparation deferred); \
                 no new tree starts until a branch lands"
                    .to_owned(),
            );
        }
    }
    // What waits on a spec held for a later pass waits with it: still queued, not blocked.
    // Only a spec that depends, directly or through another queued spec, on one held back goes
    // with it; a spec waiting on something stopped or unresolved keeps the Blocked handling below.
    while let Some(index) = queue.iter().position(|waiting| {
        waiting
            .waits_on
            .iter()
            .any(|dep| report.retry.contains(dep) || report.waiting.contains(dep))
    }) {
        let held = queue.remove(index);
        if held.waits_on.iter().any(|dep| report.retry.contains(dep)) {
            report.retry.push(held.spec.id);
        } else {
            report.waiting.push(held.spec.id);
        }
    }
    // The rest were never ready: they wait on something that is neither done nor stopped.
    // Unfinished, and said so.
    for left in queue {
        let moved = gate::driven(pool, &left.spec.id)
            || store::get_spec(pool, &left.spec.id)
                .await?
                .is_some_and(|spec| spec.status == SpecStatus::Done);
        if moved {
            continue;
        }
        store::set_status(
            pool,
            &left.spec.id,
            SpecStatus::Blocked,
            Some("a dependency was never resolved"),
        )
        .await?;
        report.blocked.push(left.spec.id);
    }

    for list in [
        &mut report.done,
        &mut report.needs_owner,
        &mut report.skipped,
        &mut report.refused,
        &mut report.blocked,
        &mut report.deferred,
        &mut report.cancelled,
        &mut report.retry,
        &mut report.waiting,
    ] {
        list.sort();
        list.dedup();
    }
    announce(pool, &report).await;
    Ok(report)
}

/// Says on the feed how each spec ended in this run; one line per spec, none for a spec that was
/// already done. A feed that cannot be written to only warns: the finish itself is not undone.
async fn announce(pool: &SqlitePool, report: &FinishReport) {
    let ended = report.done.iter().map(|id| (id, "spec_done")).chain(
        report
            .needs_owner
            .iter()
            .chain(&report.refused)
            .chain(&report.blocked)
            .map(|id| (id, "spec_blocked")),
    );
    for (id, kind) in ended {
        let spec = match store::get_spec(pool, id).await {
            Ok(spec) => spec,
            Err(error) => {
                tracing::warn!(%error, spec_id = %id, "could not read a spec to announce it");
                None
            }
        };
        let title = spec
            .as_ref()
            .map_or(id.as_str(), |spec| spec.title.as_str());
        let summary = if kind == "spec_done" {
            format!("Spec done: {title}")
        } else {
            let reason = if report.refused.contains(id) {
                "its branch is the integration branch, so no tree was started".to_owned()
            } else {
                spec.as_ref()
                    .and_then(|spec| spec.status_reason.clone())
                    .unwrap_or_else(|| "it did not finish".to_owned())
            };
            format!("Spec not finished: {title} ({reason})")
        };
        post_feed(pool, kind, &summary, id).await;
    }
}

/// One feed line; a failure only warns.
async fn post_feed(pool: &SqlitePool, kind: &str, summary: &str, subject: &str) {
    let result = sqlx::query(
        "INSERT INTO feed (kind, summary, run_id, subject, created_at) VALUES (?, ?, NULL, ?, ?)",
    )
    .bind(kind)
    .bind(summary)
    .bind(subject)
    .bind(chrono::Utc::now().to_rfc3339())
    .execute(pool)
    .await;
    if let Err(error) = result {
        tracing::warn!(%error, kind, "could not write a spec feed line");
    }
}

/// Writes the feed line the owner sees when a finish could not even run.
pub async fn announce_failure(pool: &SqlitePool, subject: &str, error: &str) {
    post_feed(pool, "spec_blocked", error, subject).await;
}

/// Projects with a finish deciding what to do in this process; a pass that only waits on its trees
/// holds no claim (`gate`).
static CLAIMS: Mutex<BTreeSet<String>> = Mutex::new(BTreeSet::new());

/// Held while a finish decides for a project; released on drop.
#[derive(Debug)]
pub struct FinishClaim {
    project_id: String,
}

impl FinishClaim {
    pub(super) fn project_id(&self) -> &str {
        &self.project_id
    }
}

impl Drop for FinishClaim {
    fn drop(&mut self) {
        // A poisoned lock still holds a valid set: take it and release the claim.
        CLAIMS
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&self.project_id);
    }
}

/// Claims a project for one finish; `None` when one is already running.
pub fn claim_project(project_id: &str) -> Option<FinishClaim> {
    let mut claims = CLAIMS.lock().unwrap_or_else(PoisonError::into_inner);
    claims.insert(project_id.to_owned()).then(|| FinishClaim {
        project_id: project_id.to_owned(),
    })
}

#[cfg(test)]
mod tests {
    use super::super::model::Criterion;
    use super::super::review::{
        REVIEW_FILE_CAP, ReviewFile, ReviewMaterial, gather_material, numbered_prefix,
        paths_named_by, review_prompt,
    };
    use super::*;
    use crate::execution::runner::ToolPolicy;
    use crate::spec_backlog::audit::{AuditReport, SpecLineage};
    use crate::spec_backlog::model::{
        CriterionKind, CriterionStatus, DepSource, NewCriterion, SpecKind, SpecStatus, spec_id,
    };
    use crate::spec_backlog::store;
    use crate::spec_backlog::verdict::{NotDoneReason, Verdict, VerifyState};
    use sqlx::SqlitePool;
    use std::collections::BTreeMap;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    const SHA: &str = "sha-1";

    fn path_of(name: &str) -> String {
        format!("<state_dir>/specs/2026-01-01-{name}.md")
    }

    /// Registers a spec in `status` and returns its id.
    async fn add_spec(pool: &SqlitePool, name: &str, status: SpecStatus) -> String {
        let path = path_of(name);
        let spec = store::upsert_by_path(pool, None, &path, name, SHA)
            .await
            .unwrap();
        if status == SpecStatus::Done {
            store::set_audit_result(pool, &spec.id, SpecStatus::Done, None, SHA)
                .await
                .unwrap();
        } else if status != SpecStatus::Discovered {
            store::set_extraction_result(pool, &spec.id, SpecKind::Spec, status, None)
                .await
                .unwrap();
        }
        spec.id
    }

    fn cfg() -> FinishConfig {
        FinishConfig {
            max_parallel: 2,
            max_rounds: 2,
            integration_branch: "master".to_owned(),
            project_root: "/repo".to_owned(),
            state_dir: None,
            owned_paths: BTreeMap::new(),
            min_free_disk_bytes: 0,
            worktree: std::env::temp_dir(),
        }
    }

    /// Gives every listed spec its own, disjoint owned path.
    fn disjoint(ids: &[&String]) -> BTreeMap<String, Vec<String>> {
        ids.iter()
            .enumerate()
            .map(|(n, id)| ((*id).clone(), vec![format!("core/src/area{n}/")]))
            .collect()
    }

    type Log = Arc<Mutex<Vec<String>>>;

    struct FakeLauncher {
        log: Log,
        requests: Mutex<Vec<TreeRequest>>,
        waited_tree_ids: Mutex<Vec<String>>,
        wait_outcomes: Mutex<BTreeMap<String, Result<TreeOutcome, String>>>,
        /// `tree_id -> (waits that still fail, their error)`, tried before `wait_outcomes`.
        wait_failures: Mutex<BTreeMap<String, (usize, String)>>,
        free_disk_bytes: AtomicUsize,
        at_cap: std::sync::atomic::AtomicBool,
        in_flight: AtomicUsize,
        max_in_flight: AtomicUsize,
        delay: Duration,
        /// When non-zero, the first `rendezvous` launches wait until that many have arrived,
        /// so overlap does not depend on scheduler timing. Gives up after a generous timeout.
        rendezvous: AtomicUsize,
        arrived: AtomicUsize,
    }

    impl FakeLauncher {
        fn new(log: &Log) -> Self {
            Self {
                log: log.clone(),
                requests: Mutex::new(Vec::new()),
                waited_tree_ids: Mutex::new(Vec::new()),
                wait_outcomes: Mutex::new(BTreeMap::new()),
                wait_failures: Mutex::new(BTreeMap::new()),
                free_disk_bytes: AtomicUsize::new(usize::MAX),
                at_cap: std::sync::atomic::AtomicBool::new(false),
                in_flight: AtomicUsize::new(0),
                max_in_flight: AtomicUsize::new(0),
                delay: Duration::from_millis(40),
                rendezvous: AtomicUsize::new(0),
                arrived: AtomicUsize::new(0),
            }
        }

        fn with_rendezvous(self, launches: usize) -> Self {
            self.rendezvous.store(launches, Ordering::SeqCst);
            self
        }

        fn requests(&self) -> Vec<TreeRequest> {
            self.requests.lock().unwrap().clone()
        }

        fn wait_result(&self, tree_id: &str, result: Result<TreeOutcome, String>) {
            self.wait_outcomes
                .lock()
                .unwrap()
                .insert(tree_id.to_owned(), result);
        }

        fn wait_fails_times(&self, tree_id: &str, times: usize, error: &str) {
            self.wait_failures
                .lock()
                .unwrap()
                .insert(tree_id.to_owned(), (times, error.to_owned()));
        }

        fn waited_tree_ids(&self) -> Vec<String> {
            self.waited_tree_ids.lock().unwrap().clone()
        }

        fn set_free_disk_bytes(&self, bytes: usize) {
            self.free_disk_bytes.store(bytes, Ordering::SeqCst);
        }
    }

    #[async_trait::async_trait]
    impl TreeLauncher for FakeLauncher {
        async fn run_tree(&self, request: &TreeRequest) -> Result<TreeOutcome, String> {
            self.requests.lock().unwrap().push(request.clone());
            self.log
                .lock()
                .unwrap()
                .push(format!("tree:{}", request.spec_id));
            let now = self.in_flight.fetch_add(1, Ordering::SeqCst) + 1;
            self.max_in_flight.fetch_max(now, Ordering::SeqCst);
            let target = self.rendezvous.load(Ordering::SeqCst);
            if target > 0 && self.arrived.fetch_add(1, Ordering::SeqCst) < target {
                let _ = tokio::time::timeout(Duration::from_secs(30), async {
                    while self.arrived.load(Ordering::SeqCst) < target {
                        tokio::time::sleep(Duration::from_millis(1)).await;
                    }
                })
                .await;
            }
            tokio::time::sleep(self.delay).await;
            self.in_flight.fetch_sub(1, Ordering::SeqCst);
            Ok(TreeOutcome {
                run_ids: vec![format!("run-{}-r{}", request.spec_id, request.round)],
                lineage_roots: vec![format!("root-{}", request.id)],
                ..Default::default()
            })
        }

        async fn wait_tree(&self, tree_id: &str) -> Result<TreeOutcome, String> {
            self.waited_tree_ids
                .lock()
                .unwrap()
                .push(tree_id.to_owned());
            if let Some((left, error)) = self.wait_failures.lock().unwrap().get_mut(tree_id)
                && *left > 0
            {
                *left -= 1;
                return Err(error.clone());
            }
            self.wait_outcomes
                .lock()
                .unwrap()
                .remove(tree_id)
                .unwrap_or_else(|| {
                    Ok(TreeOutcome {
                        run_ids: vec![format!("run-{tree_id}")],
                        lineage_roots: vec![format!("root-{tree_id}")],
                        ..Default::default()
                    })
                })
        }

        fn free_disk_bytes(&self) -> u64 {
            self.free_disk_bytes.load(Ordering::SeqCst) as u64
        }

        fn at_global_cap(&self) -> bool {
            self.at_cap.load(Ordering::SeqCst)
        }
    }

    /// Extract and audit stand-ins that write to the store like the real ones would.
    struct FakePreparer {
        pool: SqlitePool,
        log: Log,
        /// Specs whose audit ends Done; every other audit ends Audited.
        passes: Vec<String>,
        lineages: Mutex<Vec<(String, SpecLineage)>>,
        fail_first_extractions: AtomicUsize,
        extraction_attempts: AtomicUsize,
    }

    impl FakePreparer {
        fn new(pool: &SqlitePool, log: &Log, passes: &[&String]) -> Self {
            Self {
                pool: pool.clone(),
                log: log.clone(),
                passes: passes.iter().map(|id| (*id).clone()).collect(),
                lineages: Mutex::new(Vec::new()),
                fail_first_extractions: AtomicUsize::new(0),
                extraction_attempts: AtomicUsize::new(0),
            }
        }

        fn fail_first_extraction(&self) {
            self.fail_first_extractions.store(1, Ordering::SeqCst);
        }
    }

    #[async_trait::async_trait]
    impl SpecPreparer for FakePreparer {
        async fn extract(&self, spec_id: &str) -> Result<(), String> {
            self.log.lock().unwrap().push(format!("extract:{spec_id}"));
            let attempt = self.extraction_attempts.fetch_add(1, Ordering::SeqCst);
            if attempt < self.fail_first_extractions.load(Ordering::SeqCst) {
                return Err("temporary extraction error".to_owned());
            }
            let item = NewCriterion {
                text: "it works".to_owned(),
                kind: CriterionKind::Behavior,
                verify_hint: None,
                status: CriterionStatus::Open,
            };
            store::replace_criteria(&self.pool, spec_id, SHA, &[item])
                .await
                .unwrap();
            store::set_extraction_result(
                &self.pool,
                spec_id,
                SpecKind::Spec,
                SpecStatus::Extracted,
                None,
            )
            .await
            .unwrap();
            Ok(())
        }

        async fn audit(&self, spec_id: &str, lineage: &SpecLineage) -> Result<AuditReport, String> {
            self.log.lock().unwrap().push(format!("audit:{spec_id}"));
            self.lineages
                .lock()
                .unwrap()
                .push((spec_id.to_owned(), lineage.clone()));
            let done = self.passes.iter().any(|id| id == spec_id);
            let status = if done {
                SpecStatus::Done
            } else {
                SpecStatus::Audited
            };
            let sha = store::get_spec(&self.pool, spec_id)
                .await
                .unwrap()
                .unwrap()
                .content_sha;
            store::set_audit_result(&self.pool, spec_id, status, Some("fake audit"), &sha)
                .await
                .unwrap();
            Ok(AuditReport {
                reviewer_run_id: "reviewer-1".to_owned(),
                verify: if done {
                    VerifyState::Green
                } else {
                    VerifyState::Red
                },
                verdict: if done {
                    Verdict::Done
                } else {
                    Verdict::NotDone(vec![NotDoneReason::VerifyNotGreen])
                },
                status,
            })
        }
    }

    struct ScriptedAuditPreparer {
        verify: VerifyState,
        verdict: Verdict,
    }

    impl ScriptedAuditPreparer {
        fn not_done(verify: VerifyState, status: CriterionStatus) -> Self {
            Self {
                verify,
                verdict: Verdict::NotDone(vec![NotDoneReason::Unresolved { ordinal: 2, status }]),
            }
        }
    }

    #[async_trait::async_trait]
    impl SpecPreparer for ScriptedAuditPreparer {
        async fn extract(&self, _spec_id: &str) -> Result<(), String> {
            panic!("these tests start with an extracted spec")
        }

        async fn audit(
            &self,
            _spec_id: &str,
            _lineage: &SpecLineage,
        ) -> Result<AuditReport, String> {
            Ok(AuditReport {
                reviewer_run_id: "reviewer-1".to_owned(),
                verify: self.verify,
                verdict: self.verdict.clone(),
                status: SpecStatus::Audited,
            })
        }
    }

    struct AuditPathPreparer {
        pool: SqlitePool,
        calls: Mutex<Vec<&'static str>>,
    }

    #[async_trait::async_trait]
    impl SpecPreparer for AuditPathPreparer {
        async fn extract(&self, spec_id: &str) -> Result<(), String> {
            store::set_extraction_result(
                &self.pool,
                spec_id,
                SpecKind::Spec,
                SpecStatus::Extracted,
                None,
            )
            .await
            .map_err(|error| error.to_string())
        }

        async fn audit_before_tree(
            &self,
            _spec_id: &str,
            _lineage: &SpecLineage,
        ) -> Result<AuditReport, String> {
            self.calls.lock().unwrap().push("before");
            Ok(AuditReport {
                reviewer_run_id: "reviewer-before".to_owned(),
                verify: VerifyState::Red,
                verdict: Verdict::NotDone(vec![NotDoneReason::VerifyNotGreen]),
                status: SpecStatus::Audited,
            })
        }

        async fn audit(
            &self,
            _spec_id: &str,
            _lineage: &SpecLineage,
        ) -> Result<AuditReport, String> {
            self.calls.lock().unwrap().push("after");
            Ok(AuditReport {
                reviewer_run_id: "reviewer-after".to_owned(),
                verify: VerifyState::Green,
                verdict: Verdict::Done,
                status: SpecStatus::Done,
            })
        }
    }

    struct UnavailableAuditPreparer {
        pool: SqlitePool,
    }

    #[async_trait::async_trait]
    impl SpecPreparer for UnavailableAuditPreparer {
        async fn extract(&self, spec_id: &str) -> Result<(), String> {
            store::set_extraction_result(
                &self.pool,
                spec_id,
                SpecKind::Spec,
                SpecStatus::Extracted,
                None,
            )
            .await
            .map_err(|error| error.to_string())
        }

        async fn audit_before_tree(
            &self,
            _spec_id: &str,
            _lineage: &SpecLineage,
        ) -> Result<AuditReport, String> {
            Err("reviewer unavailable".to_owned())
        }

        async fn audit(
            &self,
            _spec_id: &str,
            _lineage: &SpecLineage,
        ) -> Result<AuditReport, String> {
            Ok(AuditReport {
                reviewer_run_id: "reviewer-after".to_owned(),
                verify: VerifyState::Green,
                verdict: Verdict::Done,
                status: SpecStatus::Done,
            })
        }
    }

    fn scope_all() -> FinishScope {
        FinishScope::All { project_id: None }
    }

    async fn status_of(pool: &SqlitePool, id: &str) -> SpecStatus {
        store::get_spec(pool, id).await.unwrap().unwrap().status
    }

    async fn seed_criteria(pool: &SqlitePool, id: &str, statuses: &[CriterionStatus]) {
        let items: Vec<NewCriterion> = statuses
            .iter()
            .enumerate()
            .map(|(index, status)| NewCriterion {
                text: format!("criterion {}", index + 1),
                kind: CriterionKind::Behavior,
                verify_hint: None,
                status: *status,
            })
            .collect();
        store::replace_criteria(pool, id, SHA, &items)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn a_doubt_with_green_verify_does_not_pay_for_another_tree() {
        let pool = crate::testdb::fresh_pool().await;
        let id = add_spec(&pool, "green-doubt", SpecStatus::Extracted).await;
        seed_criteria(&pool, &id, &[CriterionStatus::Met, CriterionStatus::Doubt]).await;
        let log = Log::default();
        let launcher = FakeLauncher::new(&log);
        let prep = ScriptedAuditPreparer::not_done(VerifyState::Green, CriterionStatus::Doubt);
        let mut config = cfg();
        config.max_rounds = 3;
        config.owned_paths = disjoint(&[&id]);

        finish_with(
            &pool,
            &FinishDeps {
                launcher: &launcher,
                preparer: &prep,
            },
            &config,
            scope_all(),
        )
        .await
        .unwrap();

        assert_eq!(launcher.requests().len(), 1);
        let spec = store::get_spec(&pool, &id).await.unwrap().unwrap();
        assert_eq!(spec.status, SpecStatus::NeedsOwner);
        assert!(spec.status_reason.unwrap_or_default().contains("doubt"));
    }

    #[tokio::test]
    async fn prepare_audits_with_no_owner_questions() {
        let pool = crate::testdb::fresh_pool().await;
        let id = add_spec(&pool, "pre-tree-audit", SpecStatus::Discovered).await;
        let log = Log::default();
        let launcher = FakeLauncher::new(&log);
        let preparer = AuditPathPreparer {
            pool: pool.clone(),
            calls: Mutex::new(Vec::new()),
        };

        finish_with(
            &pool,
            &FinishDeps {
                launcher: &launcher,
                preparer: &preparer,
            },
            &cfg(),
            scope_all(),
        )
        .await
        .unwrap();

        assert_eq!(launcher.requests().len(), 1);
        assert_eq!(*preparer.calls.lock().unwrap(), vec!["before", "after"]);
        assert_eq!(id, launcher.requests()[0].spec_id);
    }

    #[tokio::test]
    async fn a_spec_unchanged_since_its_last_audit_skips_the_audit_before_the_tree() {
        let pool = crate::testdb::fresh_pool().await;
        let id = add_spec(&pool, "pre-tree-audit-skipped", SpecStatus::Discovered).await;
        sqlx::query("UPDATE specs SET last_audited_sha = ? WHERE id = ?")
            .bind(SHA)
            .bind(&id)
            .execute(&pool)
            .await
            .unwrap();
        let log = Log::default();
        let launcher = FakeLauncher::new(&log);
        let preparer = AuditPathPreparer {
            pool: pool.clone(),
            calls: Mutex::new(Vec::new()),
        };

        finish_with(
            &pool,
            &FinishDeps {
                launcher: &launcher,
                preparer: &preparer,
            },
            &cfg(),
            scope_all(),
        )
        .await
        .unwrap();

        assert_eq!(launcher.requests().len(), 1);
        assert_eq!(*preparer.calls.lock().unwrap(), vec!["after"]);
    }

    #[tokio::test]
    async fn an_audit_that_cannot_run_leaves_a_feed_line() {
        let pool = crate::testdb::fresh_pool().await;
        let id = add_spec(&pool, "audit-unavailable", SpecStatus::Discovered).await;
        let log = Log::default();
        let launcher = FakeLauncher::new(&log);
        let preparer = UnavailableAuditPreparer { pool: pool.clone() };

        finish_with(
            &pool,
            &FinishDeps {
                launcher: &launcher,
                preparer: &preparer,
            },
            &cfg(),
            scope_all(),
        )
        .await
        .unwrap();

        assert_eq!(launcher.requests().len(), 1);
        let feed: Vec<String> = sqlx::query_scalar(
            "SELECT summary FROM feed WHERE kind = 'spec_audit_unavailable' ORDER BY rowid",
        )
        .fetch_all(&pool)
        .await
        .unwrap();
        assert_eq!(feed.len(), 1, "{feed:?}");
        assert!(feed[0].contains("reviewer unavailable"), "{feed:?}");
        assert!(feed[0].contains("2026-01-01-audit-unavailable"), "{feed:?}");
        assert_eq!(id, launcher.requests()[0].spec_id);
    }

    #[tokio::test]
    async fn a_doubt_with_unknown_verify_does_not_pay_for_another_tree() {
        let pool = crate::testdb::fresh_pool().await;
        let id = add_spec(&pool, "unknown-doubt", SpecStatus::Extracted).await;
        seed_criteria(&pool, &id, &[CriterionStatus::Met, CriterionStatus::Doubt]).await;
        let log = Log::default();
        let launcher = FakeLauncher::new(&log);
        let prep = ScriptedAuditPreparer::not_done(VerifyState::Unknown, CriterionStatus::Doubt);
        let mut config = cfg();
        config.max_rounds = 3;
        config.owned_paths = disjoint(&[&id]);

        finish_with(
            &pool,
            &FinishDeps {
                launcher: &launcher,
                preparer: &prep,
            },
            &config,
            scope_all(),
        )
        .await
        .unwrap();

        assert_eq!(launcher.requests().len(), 1);
        let spec = store::get_spec(&pool, &id).await.unwrap().unwrap();
        assert_eq!(spec.status, SpecStatus::NeedsOwner);
        assert!(spec.status_reason.unwrap_or_default().contains("doubt"));
    }

    #[tokio::test]
    async fn an_unmet_criterion_still_pays_for_another_tree() {
        let pool = crate::testdb::fresh_pool().await;
        let id = add_spec(&pool, "unmet", SpecStatus::Extracted).await;
        seed_criteria(&pool, &id, &[CriterionStatus::Met, CriterionStatus::Unmet]).await;
        let log = Log::default();
        let launcher = FakeLauncher::new(&log);
        let prep = ScriptedAuditPreparer::not_done(VerifyState::Green, CriterionStatus::Unmet);
        let mut config = cfg();
        config.max_rounds = 2;
        config.owned_paths = disjoint(&[&id]);

        finish_with(
            &pool,
            &FinishDeps {
                launcher: &launcher,
                preparer: &prep,
            },
            &config,
            scope_all(),
        )
        .await
        .unwrap();

        assert_eq!(launcher.requests().len(), 2);
    }

    #[tokio::test]
    async fn a_doubt_with_red_verify_still_pays_for_another_tree() {
        let pool = crate::testdb::fresh_pool().await;
        let id = add_spec(&pool, "red-doubt", SpecStatus::Extracted).await;
        seed_criteria(&pool, &id, &[CriterionStatus::Doubt]).await;
        let log = Log::default();
        let launcher = FakeLauncher::new(&log);
        let prep = ScriptedAuditPreparer::not_done(VerifyState::Red, CriterionStatus::Doubt);
        let mut config = cfg();
        config.max_rounds = 2;
        config.owned_paths = disjoint(&[&id]);

        finish_with(
            &pool,
            &FinishDeps {
                launcher: &launcher,
                preparer: &prep,
            },
            &config,
            scope_all(),
        )
        .await
        .unwrap();

        assert_eq!(launcher.requests().len(), 2);
    }

    /// Every unsettled criterion in doubt and verify not green: what `audit` turns into.
    fn inconclusive() -> Verdict {
        Verdict::Inconclusive(vec![
            NotDoneReason::VerifyNotGreen,
            NotDoneReason::Unresolved {
                ordinal: 2,
                status: CriterionStatus::Doubt,
            },
        ])
    }

    /// Extracts like the real one and audits every time as inconclusive.
    struct InconclusivePreparer {
        pool: SqlitePool,
        audits: AtomicUsize,
        extracts: AtomicUsize,
        verify: VerifyState,
    }

    #[async_trait::async_trait]
    impl SpecPreparer for InconclusivePreparer {
        async fn extract(&self, spec_id: &str) -> Result<(), String> {
            self.extracts.fetch_add(1, Ordering::SeqCst);
            store::set_extraction_result(
                &self.pool,
                spec_id,
                SpecKind::Spec,
                SpecStatus::Extracted,
                None,
            )
            .await
            .map_err(|error| error.to_string())
        }

        async fn audit(
            &self,
            spec_id: &str,
            _lineage: &SpecLineage,
        ) -> Result<AuditReport, String> {
            self.audits.fetch_add(1, Ordering::SeqCst);
            // A queued verify leaves its scope ticket stored, as the real audit does.
            if self.verify == VerifyState::Queued {
                sqlx::query(
                    "INSERT OR IGNORE INTO spec_scope_tickets (spec_id, pending) VALUES (?, '{}')",
                )
                .bind(spec_id)
                .execute(&self.pool)
                .await
                .map_err(|error| error.to_string())?;
            }
            Ok(AuditReport {
                reviewer_run_id: "reviewer-1".to_owned(),
                verify: self.verify,
                verdict: inconclusive(),
                status: SpecStatus::NeedsOwner,
            })
        }
    }

    #[tokio::test]
    async fn an_unmeasured_inconclusive_audit_before_the_tree_is_retried_not_owned() {
        let pool = crate::testdb::fresh_pool().await;
        let id = add_spec(&pool, "unknown-before", SpecStatus::Discovered).await;
        let log = Log::default();
        let launcher = FakeLauncher::new(&log);
        let prep = InconclusivePreparer {
            pool: pool.clone(),
            audits: AtomicUsize::new(0),
            extracts: AtomicUsize::new(0),
            verify: VerifyState::Unknown,
        };
        let mut config = cfg();
        config.owned_paths = disjoint(&[&id]);

        let report = finish_with(
            &pool,
            &FinishDeps {
                launcher: &launcher,
                preparer: &prep,
            },
            &config,
            scope_all(),
        )
        .await
        .unwrap();

        assert_eq!(launcher.requests().len(), 0);
        assert!(report.needs_owner.is_empty(), "{report:?}");
        assert_eq!(report.retry, vec![id.clone()], "{report:?}");
        let spec = store::get_spec(&pool, &id).await.unwrap().unwrap();
        assert_ne!(spec.status, SpecStatus::NeedsOwner);
    }

    #[tokio::test]
    async fn an_unmeasured_inconclusive_audit_after_a_tree_is_held_not_owned() {
        let pool = crate::testdb::fresh_pool().await;
        let id = add_spec(&pool, "unknown-after", SpecStatus::Extracted).await;
        seed_criteria(&pool, &id, &[CriterionStatus::Met, CriterionStatus::Doubt]).await;
        let log = Log::default();
        let launcher = FakeLauncher::new(&log);
        let prep = ScriptedAuditPreparer {
            verify: VerifyState::Unknown,
            verdict: inconclusive(),
        };
        let mut config = cfg();
        config.max_rounds = 3;
        config.owned_paths = disjoint(&[&id]);

        let report = finish_with(
            &pool,
            &FinishDeps {
                launcher: &launcher,
                preparer: &prep,
            },
            &config,
            scope_all(),
        )
        .await
        .unwrap();

        assert_eq!(launcher.requests().len(), 1, "no second tree for a doubt");
        assert!(report.needs_owner.is_empty(), "{report:?}");
        let spec = store::get_spec(&pool, &id).await.unwrap().unwrap();
        assert_ne!(spec.status, SpecStatus::NeedsOwner);
    }

    /// A queued verify is a capacity wait: however many passes it spans, the spec is retried and
    /// never counted toward, nor handed to, the owner.
    #[tokio::test]
    async fn a_queued_verify_before_the_tree_never_reaches_the_owner() {
        let pool = crate::testdb::fresh_pool().await;
        let id = add_spec(&pool, "queued-before", SpecStatus::Discovered).await;
        let log = Log::default();
        let launcher = FakeLauncher::new(&log);
        let prep = InconclusivePreparer {
            pool: pool.clone(),
            audits: AtomicUsize::new(0),
            extracts: AtomicUsize::new(0),
            verify: VerifyState::Queued,
        };
        let mut config = cfg();
        config.owned_paths = disjoint(&[&id]);

        for _ in 0..12 {
            let report = finish_with(
                &pool,
                &FinishDeps {
                    launcher: &launcher,
                    preparer: &prep,
                },
                &config,
                scope_all(),
            )
            .await
            .unwrap();
            assert!(report.needs_owner.is_empty(), "{report:?}");
            assert!(
                report.retry.is_empty(),
                "a wait is not a failure: {report:?}"
            );
            assert_eq!(report.waiting, vec![id.clone()], "{report:?}");
        }

        assert_eq!(launcher.requests().len(), 0);
        assert_eq!(
            prep.extracts.load(Ordering::SeqCst),
            1,
            "one extraction only"
        );
        let spec = store::get_spec(&pool, &id).await.unwrap().unwrap();
        assert_ne!(spec.status, SpecStatus::NeedsOwner);
    }

    #[tokio::test]
    async fn a_queued_verify_after_a_tree_is_held_not_owned() {
        let pool = crate::testdb::fresh_pool().await;
        let id = add_spec(&pool, "queued-after", SpecStatus::Extracted).await;
        seed_criteria(&pool, &id, &[CriterionStatus::Met, CriterionStatus::Doubt]).await;
        let log = Log::default();
        let launcher = FakeLauncher::new(&log);
        let prep = ScriptedAuditPreparer {
            verify: VerifyState::Queued,
            verdict: inconclusive(),
        };
        let mut config = cfg();
        config.max_rounds = 3;
        config.owned_paths = disjoint(&[&id]);

        let report = finish_with(
            &pool,
            &FinishDeps {
                launcher: &launcher,
                preparer: &prep,
            },
            &config,
            scope_all(),
        )
        .await
        .unwrap();

        assert_eq!(launcher.requests().len(), 1, "no second tree while waiting");
        assert!(report.needs_owner.is_empty(), "{report:?}");
        assert!(report.retry.is_empty(), "{report:?}");
        assert_eq!(report.waiting, vec![id.clone()], "{report:?}");
        let spec = store::get_spec(&pool, &id).await.unwrap().unwrap();
        assert_ne!(spec.status, SpecStatus::NeedsOwner);
    }

    #[tokio::test]
    async fn an_unmeasured_audit_after_each_tree_ends_with_the_owner_not_in_endless_trees() {
        let pool = crate::testdb::fresh_pool().await;
        let id = add_spec(&pool, "unknown-streak", SpecStatus::Extracted).await;
        seed_criteria(&pool, &id, &[CriterionStatus::Met, CriterionStatus::Doubt]).await;
        let log = Log::default();
        let launcher = FakeLauncher::new(&log);
        let prep = ScriptedAuditPreparer {
            verify: VerifyState::Unknown,
            verdict: inconclusive(),
        };
        let mut config = cfg();
        config.max_rounds = 3;
        config.owned_paths = disjoint(&[&id]);
        let mut passes = 0;
        loop {
            // The backoff window of the previous hold is over.
            let streak = gate::unmeasured_key(&id);
            if let Some(state) =
                crate::backoff_store::get(&pool, crate::backoff_store::KIND_SPEC_RESUME, &streak)
                    .await
                    .unwrap()
            {
                crate::backoff_store::record_failure(
                    &pool,
                    crate::backoff_store::KIND_SPEC_RESUME,
                    &streak,
                    state.attempts,
                    chrono::Utc::now() - chrono::Duration::minutes(1),
                )
                .await
                .unwrap();
            }
            finish_with(
                &pool,
                &FinishDeps {
                    launcher: &launcher,
                    preparer: &prep,
                },
                &config,
                scope_all(),
            )
            .await
            .unwrap();
            passes += 1;
            let spec = store::get_spec(&pool, &id).await.unwrap().unwrap();
            if spec.status == SpecStatus::NeedsOwner || passes > 2 * gate::RESUME_ATTEMPTS {
                break;
            }
            // The real audit leaves a held spec `Audited`, so the next pass launches a new tree.
            store::set_status(&pool, &id, SpecStatus::Audited, None)
                .await
                .unwrap();
        }

        let spec = store::get_spec(&pool, &id).await.unwrap().unwrap();
        assert_eq!(spec.status, SpecStatus::NeedsOwner);
        assert!(
            spec.status_reason
                .unwrap_or_default()
                .contains("could not measure verify"),
        );
        assert_eq!(launcher.requests().len(), gate::RESUME_ATTEMPTS as usize);
    }

    /// Every post-tree audit hits a busy database.
    struct BusyAuditPreparer;

    #[async_trait::async_trait]
    impl SpecPreparer for BusyAuditPreparer {
        async fn extract(&self, _spec_id: &str) -> Result<(), String> {
            panic!("this test starts with an extracted spec")
        }

        async fn audit(
            &self,
            _spec_id: &str,
            _lineage: &SpecLineage,
        ) -> Result<AuditReport, String> {
            Err("pool timed out while waiting for an open connection".to_owned())
        }
    }

    #[tokio::test]
    async fn an_audit_pool_timeout_after_each_launch_ends_with_the_owner() {
        let pool = crate::testdb::fresh_pool().await;
        let id = add_spec(&pool, "busy-streak", SpecStatus::Extracted).await;
        seed_criteria(&pool, &id, &[CriterionStatus::Open]).await;
        let log = Log::default();
        let launcher = FakeLauncher::new(&log);
        let mut config = cfg();
        config.owned_paths = disjoint(&[&id]);
        let mut passes = 0;
        loop {
            // The backoff window of the previous hold is over.
            let streak = gate::busy_audit_key(&id);
            if let Some(state) =
                crate::backoff_store::get(&pool, crate::backoff_store::KIND_SPEC_RESUME, &streak)
                    .await
                    .unwrap()
            {
                crate::backoff_store::record_failure(
                    &pool,
                    crate::backoff_store::KIND_SPEC_RESUME,
                    &streak,
                    state.attempts,
                    chrono::Utc::now() - chrono::Duration::minutes(1),
                )
                .await
                .unwrap();
            }
            finish_with(
                &pool,
                &FinishDeps {
                    launcher: &launcher,
                    preparer: &BusyAuditPreparer,
                },
                &config,
                scope_all(),
            )
            .await
            .unwrap();
            passes += 1;
            let spec = store::get_spec(&pool, &id).await.unwrap().unwrap();
            if spec.status == SpecStatus::NeedsOwner || passes > 2 * gate::RESUME_ATTEMPTS {
                break;
            }
            // A new tree is launched on the next pass, so a launch succeeds before each timeout.
            store::set_status(&pool, &id, SpecStatus::Audited, None)
                .await
                .unwrap();
        }

        let spec = store::get_spec(&pool, &id).await.unwrap().unwrap();
        assert_eq!(spec.status, SpecStatus::NeedsOwner);
        assert!(
            spec.status_reason
                .unwrap_or_default()
                .contains("busy database"),
        );
        assert_eq!(launcher.requests().len(), gate::RESUME_ATTEMPTS as usize);
    }

    #[tokio::test]
    async fn an_unmeasured_audit_that_persists_goes_to_the_owner_after_the_bounded_retries() {
        let pool = crate::testdb::fresh_pool().await;
        let id = add_spec(&pool, "unknown-spent", SpecStatus::Discovered).await;
        // The streak is one failure short of the bound and past its backoff window.
        crate::backoff_store::record_failure(
            &pool,
            crate::backoff_store::KIND_SPEC_RESUME,
            &gate::error_key(&id),
            gate::RESUME_ATTEMPTS - 1,
            chrono::Utc::now() - chrono::Duration::minutes(1),
        )
        .await
        .unwrap();
        let log = Log::default();
        let launcher = FakeLauncher::new(&log);
        let prep = InconclusivePreparer {
            pool: pool.clone(),
            audits: AtomicUsize::new(0),
            extracts: AtomicUsize::new(0),
            verify: VerifyState::Unknown,
        };
        let mut config = cfg();
        config.owned_paths = disjoint(&[&id]);

        let report = finish_with(
            &pool,
            &FinishDeps {
                launcher: &launcher,
                preparer: &prep,
            },
            &config,
            scope_all(),
        )
        .await
        .unwrap();

        assert_eq!(report.needs_owner, vec![id.clone()], "{report:?}");
        let spec = store::get_spec(&pool, &id).await.unwrap().unwrap();
        assert_eq!(spec.status, SpecStatus::NeedsOwner);
    }

    #[tokio::test]
    async fn an_inconclusive_audit_before_the_tree_opens_no_tree() {
        let pool = crate::testdb::fresh_pool().await;
        let id = add_spec(&pool, "inconclusive-before", SpecStatus::Discovered).await;
        let log = Log::default();
        let launcher = FakeLauncher::new(&log);
        let prep = InconclusivePreparer {
            pool: pool.clone(),
            audits: AtomicUsize::new(0),
            extracts: AtomicUsize::new(0),
            verify: VerifyState::Red,
        };
        let mut config = cfg();
        config.owned_paths = disjoint(&[&id]);

        let report = finish_with(
            &pool,
            &FinishDeps {
                launcher: &launcher,
                preparer: &prep,
            },
            &config,
            scope_all(),
        )
        .await
        .unwrap();

        assert_eq!(
            launcher.requests().len(),
            0,
            "a doubt is not paid with a tree"
        );
        assert_eq!(prep.audits.load(Ordering::SeqCst), 1);
        assert_eq!(report.needs_owner, vec![id.clone()]);
        let spec = store::get_spec(&pool, &id).await.unwrap().unwrap();
        assert_eq!(spec.status, SpecStatus::NeedsOwner);
        assert!(
            spec.status_reason
                .unwrap_or_default()
                .contains("inconclusive")
        );
    }

    #[tokio::test]
    async fn an_inconclusive_audit_after_a_tree_opens_no_second_tree() {
        let pool = crate::testdb::fresh_pool().await;
        let id = add_spec(&pool, "inconclusive-after", SpecStatus::Extracted).await;
        seed_criteria(&pool, &id, &[CriterionStatus::Met, CriterionStatus::Doubt]).await;
        let log = Log::default();
        let launcher = FakeLauncher::new(&log);
        let prep = ScriptedAuditPreparer {
            verify: VerifyState::Red,
            verdict: inconclusive(),
        };
        let mut config = cfg();
        config.max_rounds = 3;
        config.owned_paths = disjoint(&[&id]);

        finish_with(
            &pool,
            &FinishDeps {
                launcher: &launcher,
                preparer: &prep,
            },
            &config,
            scope_all(),
        )
        .await
        .unwrap();

        // Red verify alone would pay for another round; an inconclusive verdict does not.
        assert_eq!(launcher.requests().len(), 1);
        let spec = store::get_spec(&pool, &id).await.unwrap().unwrap();
        assert_eq!(spec.status, SpecStatus::NeedsOwner);
        assert!(
            spec.status_reason
                .unwrap_or_default()
                .contains("inconclusive")
        );
    }

    #[tokio::test]
    async fn a_cancelled_spec_is_not_launched_and_an_open_tree_is_left_alone() {
        let pool = crate::testdb::fresh_pool().await;
        let held = add_spec(&pool, "held", SpecStatus::Extracted).await;
        let free = add_spec(&pool, "free", SpecStatus::Extracted).await;
        let open = add_spec(&pool, "open", SpecStatus::Extracted).await;
        let open_tree = "tree-open";
        store::set_status(&pool, &open, SpecStatus::InProgress, None)
            .await
            .unwrap();
        store::set_tree_id(&pool, &open, open_tree).await.unwrap();
        store::cancel_finish(&pool, &[held.clone(), open.clone()])
            .await
            .unwrap();
        let log = Log::default();
        let launcher = FakeLauncher::new(&log);
        let prep = FakePreparer::new(&pool, &log, &[&free, &open]);
        let mut config = cfg();
        config.owned_paths = disjoint(&[&held, &free, &open]);

        let report = finish_with(
            &pool,
            &FinishDeps {
                launcher: &launcher,
                preparer: &prep,
            },
            &config,
            scope_all(),
        )
        .await
        .unwrap();

        let launched: Vec<String> = launcher
            .requests()
            .iter()
            .map(|request| request.spec_id.clone())
            .collect();
        assert_eq!(launched, vec![free.clone()]);
        assert_eq!(launcher.waited_tree_ids(), vec![open_tree]);
        assert_eq!(report.cancelled, vec![held.clone()]);
        assert_eq!(status_of(&pool, &held).await, SpecStatus::Extracted);
        assert_eq!(status_of(&pool, &open).await, SpecStatus::Done);
        assert!(
            store::finish_cancelled(&pool, &held).await.unwrap(),
            "only a new finish request lifts a cancel"
        );
    }

    /// Cancels every other spec the first time it runs a tree, like a cancel arriving mid-pass.
    struct CancellingLauncher {
        inner: FakeLauncher,
        pool: SqlitePool,
        specs: Vec<String>,
        cancelled: AtomicUsize,
    }

    #[async_trait::async_trait]
    impl TreeLauncher for CancellingLauncher {
        async fn run_tree(&self, request: &TreeRequest) -> Result<TreeOutcome, String> {
            if self.cancelled.fetch_add(1, Ordering::SeqCst) == 0 {
                let others: Vec<String> = self
                    .specs
                    .iter()
                    .filter(|id| **id != request.spec_id)
                    .cloned()
                    .collect();
                store::cancel_finish(&self.pool, &others).await.unwrap();
            }
            self.inner.run_tree(request).await
        }
    }

    #[tokio::test]
    async fn a_cancel_that_arrives_mid_pass_holds_back_the_next_launch() {
        let pool = crate::testdb::fresh_pool().await;
        let a = add_spec(&pool, "first", SpecStatus::Extracted).await;
        let b = add_spec(&pool, "second", SpecStatus::Extracted).await;
        let log = Log::default();
        let launcher = CancellingLauncher {
            inner: FakeLauncher::new(&log),
            pool: pool.clone(),
            specs: vec![a.clone(), b.clone()],
            cancelled: AtomicUsize::new(0),
        };
        let prep = FakePreparer::new(&pool, &log, &[&a, &b]);
        let mut config = cfg();
        config.max_parallel = 1;
        config.owned_paths = disjoint(&[&a, &b]);

        let report = finish_with(
            &pool,
            &FinishDeps {
                launcher: &launcher,
                preparer: &prep,
            },
            &config,
            scope_all(),
        )
        .await
        .unwrap();

        let requests = launcher.inner.requests();
        assert_eq!(requests.len(), 1, "the second spec is never launched");
        let launched = requests[0].spec_id.clone();
        let held = if launched == a { b } else { a };
        assert_eq!(report.cancelled, vec![held.clone()]);
        assert_eq!(report.done, vec![launched]);
        assert_eq!(status_of(&pool, &held).await, SpecStatus::Extracted);
    }

    #[tokio::test]
    async fn creates_one_tree_per_spec() {
        let pool = crate::testdb::fresh_pool().await;
        let a = add_spec(&pool, "alpha", SpecStatus::Extracted).await;
        let b = add_spec(&pool, "beta", SpecStatus::Extracted).await;
        let c = add_spec(&pool, "gamma", SpecStatus::Extracted).await;
        let log = Log::default();
        let launcher = FakeLauncher::new(&log);
        let prep = FakePreparer::new(&pool, &log, &[&a, &b, &c]);
        let mut config = cfg();
        config.owned_paths = disjoint(&[&a, &b, &c]);

        let report = finish_with(
            &pool,
            &FinishDeps {
                launcher: &launcher,
                preparer: &prep,
            },
            &config,
            scope_all(),
        )
        .await
        .unwrap();

        let requests = launcher.requests();
        assert_eq!(requests.len(), 3, "exactly one tree per spec");
        let mut specs: Vec<_> = requests.iter().map(|r| r.spec_id.clone()).collect();
        specs.sort();
        let mut expected = vec![a.clone(), b.clone(), c.clone()];
        expected.sort();
        assert_eq!(specs, expected);
        let mut ids: Vec<_> = requests.iter().map(|r| r.id.clone()).collect();
        ids.sort();
        ids.dedup();
        assert_eq!(ids.len(), 3, "every tree has its own id");
        let mut branches: Vec<_> = requests.iter().map(|r| r.feature_branch.clone()).collect();
        branches.sort();
        branches.dedup();
        assert_eq!(branches.len(), 3, "every tree has its own branch");
        for request in &requests {
            assert_ne!(request.feature_branch, "master", "never a tree over master");
            assert_eq!(request.project_root, "/repo");
            assert_eq!(request.round, 1);
            assert!(
                request.goal.contains("<state_dir>/specs/2026-01-01-"),
                "goal names the spec file"
            );
        }
        assert_eq!(report.trees.len(), 3);
        for id in [&a, &b, &c] {
            assert_eq!(status_of(&pool, id).await, SpecStatus::Done);
            let spec = store::get_spec(&pool, id).await.unwrap().unwrap();
            assert!(spec.tree_id.is_some(), "the spec records its tree");
        }
    }

    #[tokio::test]
    async fn respects_dependency_order() {
        let pool = crate::testdb::fresh_pool().await;
        // Inserted in the reverse of the order they must run in.
        let a = add_spec(&pool, "alpha", SpecStatus::Extracted).await;
        let b = add_spec(&pool, "beta", SpecStatus::Extracted).await;
        let c = add_spec(&pool, "gamma", SpecStatus::Extracted).await;
        store::add_dep(&pool, &a, &b, DepSource::Owner)
            .await
            .unwrap();
        store::add_dep(&pool, &b, &c, DepSource::Extracted)
            .await
            .unwrap();
        let log = Log::default();
        let launcher = FakeLauncher::new(&log);
        let prep = FakePreparer::new(&pool, &log, &[&a, &b, &c]);
        let mut config = cfg();
        config.max_parallel = 3;
        config.owned_paths = disjoint(&[&a, &b, &c]);

        finish_with(
            &pool,
            &FinishDeps {
                launcher: &launcher,
                preparer: &prep,
            },
            &config,
            scope_all(),
        )
        .await
        .unwrap();

        let order: Vec<_> = launcher
            .requests()
            .iter()
            .map(|r| r.spec_id.clone())
            .collect();
        assert_eq!(order, vec![c, b, a]);
        assert_eq!(
            launcher.max_in_flight.load(Ordering::SeqCst),
            1,
            "a chain never overlaps"
        );
    }

    #[tokio::test]
    async fn review_and_note_dependencies_are_satisfied() {
        let pool = crate::testdb::fresh_pool().await;
        let review = add_spec(&pool, "review-dependency", SpecStatus::Extracted).await;
        let note = add_spec(&pool, "note-dependency", SpecStatus::Extracted).await;
        let dependent = add_spec(&pool, "depends-on-non-specs", SpecStatus::Extracted).await;
        store::set_extraction_result(
            &pool,
            &review,
            SpecKind::Review,
            SpecStatus::Extracted,
            None,
        )
        .await
        .unwrap();
        store::set_extraction_result(&pool, &note, SpecKind::Note, SpecStatus::Extracted, None)
            .await
            .unwrap();
        store::add_dep(&pool, &dependent, &review, DepSource::Owner)
            .await
            .unwrap();
        store::add_dep(&pool, &dependent, &note, DepSource::Owner)
            .await
            .unwrap();
        let log = Log::default();
        let launcher = FakeLauncher::new(&log);
        let prep = FakePreparer::new(&pool, &log, &[&dependent]);

        let report = finish_with(
            &pool,
            &FinishDeps {
                launcher: &launcher,
                preparer: &prep,
            },
            &cfg(),
            scope_all(),
        )
        .await
        .unwrap();

        assert_eq!(launcher.requests().len(), 1);
        assert_eq!(
            report.needs_owner.len(),
            0,
            "satisfied non-spec dependencies need no owner"
        );
        assert_eq!(report.done, vec![dependent]);
    }

    #[tokio::test]
    async fn abandoned_dependency_marks_dependent_needs_owner_once() {
        let pool = crate::testdb::fresh_pool().await;
        let dependency = add_spec(&pool, "abandoned-dependency", SpecStatus::Abandoned).await;
        let dependent = add_spec(&pool, "abandoned-dependent", SpecStatus::Extracted).await;
        store::add_dep(&pool, &dependent, &dependency, DepSource::Owner)
            .await
            .unwrap();
        let log = Log::default();
        let launcher = FakeLauncher::new(&log);
        let prep = FakePreparer::new(&pool, &log, &[]);

        let report = finish_with(
            &pool,
            &FinishDeps {
                launcher: &launcher,
                preparer: &prep,
            },
            &cfg(),
            scope_all(),
        )
        .await
        .unwrap();

        assert_eq!(launcher.requests().len(), 0);
        assert_eq!(
            report.needs_owner,
            vec![dependent.clone()],
            "the owner is told once"
        );
        let reason = store::get_spec(&pool, &dependent)
            .await
            .unwrap()
            .unwrap()
            .status_reason
            .unwrap_or_default();
        assert!(
            reason.contains(&dependency),
            "the reason names the dependency"
        );
        assert!(
            reason.contains("abandoned"),
            "the reason states that it is abandoned"
        );
    }

    #[tokio::test]
    async fn missing_dependency_marks_dependent_needs_owner_once() {
        let pool = crate::testdb::fresh_pool().await;
        let dependent = add_spec(&pool, "missing-dependent", SpecStatus::Extracted).await;
        let missing = "missing-dependency";
        store::add_dep(&pool, &dependent, missing, DepSource::Owner)
            .await
            .unwrap();
        let log = Log::default();
        let launcher = FakeLauncher::new(&log);
        let prep = FakePreparer::new(&pool, &log, &[]);

        let report = finish_with(
            &pool,
            &FinishDeps {
                launcher: &launcher,
                preparer: &prep,
            },
            &cfg(),
            scope_all(),
        )
        .await
        .unwrap();

        assert_eq!(launcher.requests().len(), 0);
        assert_eq!(
            report.needs_owner,
            vec![dependent.clone()],
            "the owner is told once"
        );
        let reason = store::get_spec(&pool, &dependent)
            .await
            .unwrap()
            .unwrap()
            .status_reason
            .unwrap_or_default();
        assert!(reason.contains(missing), "the reason names the dependency");
        assert!(
            reason.contains("does not exist"),
            "the reason states that it is missing"
        );
    }

    #[tokio::test]
    async fn a_dependency_loop_becomes_one_owner_question_and_no_tree() {
        let pool = crate::testdb::fresh_pool().await;
        let a = add_spec(&pool, "loop-a", SpecStatus::Extracted).await;
        let b = add_spec(&pool, "loop-b", SpecStatus::Extracted).await;
        let free = add_spec(&pool, "loop-free", SpecStatus::Extracted).await;
        store::add_dep(&pool, &a, &b, DepSource::Owner)
            .await
            .unwrap();
        store::add_dep(&pool, &b, &a, DepSource::Owner)
            .await
            .unwrap();
        let log = Log::default();
        let launcher = FakeLauncher::new(&log);
        let prep = FakePreparer::new(&pool, &log, &[&free]);

        let report = finish_with(
            &pool,
            &FinishDeps {
                launcher: &launcher,
                preparer: &prep,
            },
            &cfg(),
            scope_all(),
        )
        .await
        .unwrap();

        let requested: Vec<_> = launcher
            .requests()
            .iter()
            .map(|r| r.spec_id.clone())
            .collect();
        assert_eq!(requested, vec![free], "only the spec outside the loop runs");
        assert_eq!(report.cycles.len(), 1);
        for id in [&a, &b] {
            assert_eq!(status_of(&pool, id).await, SpecStatus::NeedsOwner);
        }
        let mut asked = 0;
        for id in [&a, &b] {
            for q in store::list_questions(&pool, id).await.unwrap() {
                assert_eq!(q.status, "open");
                assert!(q.question.contains(&a) && q.question.contains(&b));
                asked += 1;
            }
        }
        assert_eq!(asked, 1, "one question for the whole loop");
    }

    #[tokio::test]
    async fn invalid_dependency_propagates_to_its_dependents() {
        let pool = crate::testdb::fresh_pool().await;
        let abandoned = add_spec(&pool, "invalid-root", SpecStatus::Abandoned).await;
        let dependent = add_spec(&pool, "invalid-dependent", SpecStatus::Extracted).await;
        let downstream = add_spec(&pool, "invalid-downstream", SpecStatus::Extracted).await;
        store::add_dep(&pool, &dependent, &abandoned, DepSource::Owner)
            .await
            .unwrap();
        store::add_dep(&pool, &downstream, &dependent, DepSource::Owner)
            .await
            .unwrap();
        let log = Log::default();
        let launcher = FakeLauncher::new(&log);
        let prep = FakePreparer::new(&pool, &log, &[]);

        let report = finish_with(
            &pool,
            &FinishDeps {
                launcher: &launcher,
                preparer: &prep,
            },
            &cfg(),
            scope_all(),
        )
        .await
        .unwrap();

        assert_eq!(launcher.requests().len(), 0);
        assert_eq!(
            report.needs_owner,
            vec![dependent.clone()],
            "only the invalid dependency is announced"
        );
        assert_eq!(status_of(&pool, &dependent).await, SpecStatus::NeedsOwner);
        assert_eq!(status_of(&pool, &downstream).await, SpecStatus::Blocked);
        assert!(report.blocked.contains(&downstream));
    }

    #[tokio::test]
    async fn done_dependency_behavior_is_unchanged() {
        let pool = crate::testdb::fresh_pool().await;
        let dependency = add_spec(&pool, "done-dependency", SpecStatus::Done).await;
        let dependent = add_spec(&pool, "done-dependent", SpecStatus::Extracted).await;
        store::add_dep(&pool, &dependent, &dependency, DepSource::Owner)
            .await
            .unwrap();
        let log = Log::default();
        let launcher = FakeLauncher::new(&log);
        let prep = FakePreparer::new(&pool, &log, &[&dependent]);

        let report = finish_with(
            &pool,
            &FinishDeps {
                launcher: &launcher,
                preparer: &prep,
            },
            &cfg(),
            scope_all(),
        )
        .await
        .unwrap();

        assert_eq!(launcher.requests().len(), 1);
        assert_eq!(report.needs_owner.len(), 0);
        assert_eq!(report.done, vec![dependent]);
    }

    #[tokio::test]
    async fn skips_specs_already_done() {
        let pool = crate::testdb::fresh_pool().await;
        let done = add_spec(&pool, "finished", SpecStatus::Done).await;
        let todo = add_spec(&pool, "todo", SpecStatus::Extracted).await;
        let log = Log::default();
        let launcher = FakeLauncher::new(&log);
        let prep = FakePreparer::new(&pool, &log, &[&done, &todo]);

        let report = finish_with(
            &pool,
            &FinishDeps {
                launcher: &launcher,
                preparer: &prep,
            },
            &cfg(),
            scope_all(),
        )
        .await
        .unwrap();

        let launched: Vec<_> = launcher
            .requests()
            .iter()
            .map(|r| r.spec_id.clone())
            .collect();
        assert_eq!(launched, vec![todo]);
        assert_eq!(report.skipped, vec![done.clone()]);
        assert!(
            !log.lock()
                .unwrap()
                .iter()
                .any(|entry| entry.ends_with(&done)),
            "a done spec is neither extracted, audited nor launched"
        );
    }

    #[tokio::test]
    async fn extracts_and_audits_discovered_specs_before_any_tree() {
        let pool = crate::testdb::fresh_pool().await;
        let ready = add_spec(&pool, "ready", SpecStatus::Extracted).await;
        let fresh_one = add_spec(&pool, "fresh-one", SpecStatus::Discovered).await;
        let fresh_two = add_spec(&pool, "fresh-two", SpecStatus::Discovered).await;
        let log = Log::default();
        let launcher = FakeLauncher::new(&log);
        // Nothing passes the pre-tree audit, so every spec needs a tree.
        let prep = FakePreparer::new(&pool, &log, &[]);
        let mut config = cfg();
        config.max_rounds = 1;
        config.owned_paths = disjoint(&[&ready, &fresh_one, &fresh_two]);

        finish_with(
            &pool,
            &FinishDeps {
                launcher: &launcher,
                preparer: &prep,
            },
            &config,
            scope_all(),
        )
        .await
        .unwrap();

        let log = log.lock().unwrap().clone();
        let first_tree = log
            .iter()
            .position(|e| e.starts_with("tree:"))
            .expect("trees ran");
        for fresh in [&fresh_one, &fresh_two] {
            let extract = log.iter().position(|e| *e == format!("extract:{fresh}"));
            let audit = log.iter().position(|e| *e == format!("audit:{fresh}"));
            let (extract, audit) = (extract.expect("extracted"), audit.expect("audited"));
            assert!(extract < audit, "extract before audit for {fresh}");
            assert!(audit < first_tree, "audit of {fresh} before any tree");
        }
        assert!(
            !log.iter().any(|e| *e == format!("extract:{ready}")),
            "an already extracted spec is not extracted again"
        );
    }

    #[tokio::test]
    async fn a_failed_extraction_is_tried_again_by_the_next_finish() {
        let pool = crate::testdb::fresh_pool().await;
        let dependency = add_spec(&pool, "dependency", SpecStatus::Discovered).await;
        let dependent = add_spec(&pool, "dependent", SpecStatus::Extracted).await;
        store::add_dep(&pool, &dependent, &dependency, DepSource::Owner)
            .await
            .unwrap();
        let log = Log::default();
        let launcher = FakeLauncher::new(&log);
        let prep = FakePreparer::new(&pool, &log, &[]);
        prep.fail_first_extraction();
        let mut config = cfg();
        config.owned_paths = disjoint(&[&dependency, &dependent]);

        let first = finish_with(
            &pool,
            &FinishDeps {
                launcher: &launcher,
                preparer: &prep,
            },
            &config,
            scope_all(),
        )
        .await
        .unwrap();

        assert!(first.trees.is_empty());
        assert!(first.needs_owner.contains(&dependency));
        let failed = store::get_spec(&pool, &dependency).await.unwrap().unwrap();
        assert_eq!(failed.status, SpecStatus::Discovered);
        assert!(
            failed
                .status_reason
                .as_deref()
                .unwrap_or_default()
                .contains("temporary extraction error")
        );
        assert!(
            launcher.requests().is_empty(),
            "a dependent does not start after its dependency extraction fails"
        );

        finish_with(
            &pool,
            &FinishDeps {
                launcher: &launcher,
                preparer: &prep,
            },
            &config,
            scope_all(),
        )
        .await
        .unwrap();

        assert_eq!(prep.extraction_attempts.load(Ordering::SeqCst), 2);
        assert!(
            launcher
                .requests()
                .iter()
                .any(|request| request.spec_id == dependency)
        );
    }

    #[tokio::test]
    async fn a_spec_named_by_the_owner_leaves_needs_owner() {
        let pool = crate::testdb::fresh_pool().await;
        let selected = add_spec(&pool, "selected", SpecStatus::NeedsOwner).await;
        let all_scope = add_spec(&pool, "all-scope", SpecStatus::NeedsOwner).await;
        let log = Log::default();
        let launcher = FakeLauncher::new(&log);
        let prep = FakePreparer::new(&pool, &log, &[]);
        let mut config = cfg();
        config.owned_paths = disjoint(&[&selected, &all_scope]);

        finish_with(
            &pool,
            &FinishDeps {
                launcher: &launcher,
                preparer: &prep,
            },
            &config,
            FinishScope::One {
                spec_id: selected.clone(),
            },
        )
        .await
        .unwrap();

        assert!(
            log.lock()
                .unwrap()
                .iter()
                .any(|entry| entry == &format!("extract:{selected}"))
        );
        assert!(
            launcher
                .requests()
                .iter()
                .any(|request| request.spec_id == selected)
        );

        finish_with(
            &pool,
            &FinishDeps {
                launcher: &launcher,
                preparer: &prep,
            },
            &config,
            scope_all(),
        )
        .await
        .unwrap();

        assert_eq!(status_of(&pool, &all_scope).await, SpecStatus::NeedsOwner);
        assert!(
            !log.lock()
                .unwrap()
                .iter()
                .any(|entry| entry == &format!("extract:{all_scope}"))
        );
    }

    struct StillRunningLauncher {
        calls: AtomicUsize,
    }

    #[async_trait::async_trait]
    impl TreeLauncher for StillRunningLauncher {
        async fn run_tree(&self, _request: &TreeRequest) -> Result<TreeOutcome, String> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            Ok(TreeOutcome {
                still_running: true,
                ..Default::default()
            })
        }
    }

    #[tokio::test]
    async fn a_tree_still_running_is_not_followed_by_another() {
        let pool = crate::testdb::fresh_pool().await;
        let id = add_spec(&pool, "running", SpecStatus::Extracted).await;
        let log = Log::default();
        let launcher = StillRunningLauncher {
            calls: AtomicUsize::new(0),
        };
        let prep = FakePreparer::new(&pool, &log, &[]);
        let mut config = cfg();
        config.max_rounds = 2;
        config.owned_paths = disjoint(&[&id]);

        let report = finish_with(
            &pool,
            &FinishDeps {
                launcher: &launcher,
                preparer: &prep,
            },
            &config,
            scope_all(),
        )
        .await
        .unwrap();

        assert_eq!(launcher.calls.load(Ordering::SeqCst), 1);
        assert!(
            !log.lock()
                .unwrap()
                .iter()
                .any(|entry| entry == &format!("audit:{id}")),
            "a still-running tree is not audited"
        );
        let spec = store::get_spec(&pool, &id).await.unwrap().unwrap();
        assert_eq!(
            spec.status,
            SpecStatus::InProgress,
            "a live tree at the ceiling is not a question for the owner"
        );
        assert_eq!(spec.tree_id.as_deref(), Some(report.trees[0].as_str()));
        assert_eq!(report.retry, vec![id.clone()]);
        assert!(report.needs_owner.is_empty());
    }

    /// AC14 / E1: an error in one spec's drive (here its tree id cannot be written) stays in that
    /// spec: it is handed back in `retry`, not to the owner, and the independent spec finishes.
    #[tokio::test]
    async fn an_error_in_one_spec_does_not_stop_the_independent_ones() {
        let pool = crate::testdb::fresh_pool().await;
        let broken = add_spec(&pool, "errs", SpecStatus::Extracted).await;
        let fine = add_spec(&pool, "independent", SpecStatus::Extracted).await;
        // Audited: `broken` is an id this test minted through `add_spec`; no outside input.
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "CREATE TRIGGER fail_one_tree_id BEFORE UPDATE OF tree_id ON specs \
             WHEN NEW.id = '{broken}' BEGIN SELECT RAISE(ABORT, 'injected fault'); END"
        )))
        .execute(&pool)
        .await
        .unwrap();
        let log = Log::default();
        let launcher = FakeLauncher::new(&log);
        let prep = FakePreparer::new(&pool, &log, &[&broken, &fine]);
        let mut config = cfg();
        config.owned_paths = disjoint(&[&broken, &fine]);
        let deps = FinishDeps {
            launcher: &launcher,
            preparer: &prep,
        };

        let first = finish_with(&pool, &deps, &config, scope_all())
            .await
            .expect("one spec's error does not fail the pass");

        assert_eq!(first.retry, vec![broken.clone()], "{first:?}");
        assert_eq!(first.done, vec![fine.clone()], "{first:?}");
        assert!(first.needs_owner.is_empty(), "{first:?}");
        assert_ne!(status_of(&pool, &broken).await, SpecStatus::NeedsOwner);

        // The fault gone, a later pass finishes the spec that errored.
        sqlx::query("DROP TRIGGER fail_one_tree_id")
            .execute(&pool)
            .await
            .unwrap();
        let second = finish_with(&pool, &deps, &config, scope_all())
            .await
            .unwrap();
        assert_eq!(second.done, vec![broken.clone()], "{second:?}");
        assert!(second.retry.is_empty(), "{second:?}");
    }

    /// AC14: an error while preparing one spec (its status cannot be written) does not fail the
    /// pass: it and what waits on it are retried, and the independent spec finishes.
    #[tokio::test]
    async fn an_error_preparing_one_spec_does_not_stop_the_independent_ones() {
        let pool = crate::testdb::fresh_pool().await;
        let broken = add_spec(&pool, "a-broken", SpecStatus::Discovered).await;
        let fine = add_spec(&pool, "b-fine", SpecStatus::Extracted).await;
        let after = add_spec(&pool, "c-after-broken", SpecStatus::Extracted).await;
        store::add_dep(&pool, &after, &broken, DepSource::Owner)
            .await
            .unwrap();
        // Audited: `broken` is an id this test minted through `add_spec`; no outside input.
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "CREATE TRIGGER fail_one_status BEFORE UPDATE OF status ON specs \
             WHEN NEW.id = '{broken}' BEGIN SELECT RAISE(ABORT, 'injected fault'); END"
        )))
        .execute(&pool)
        .await
        .unwrap();
        let log = Log::default();
        let launcher = FakeLauncher::new(&log);
        let prep = FakePreparer::new(&pool, &log, &[&fine]);
        prep.fail_first_extraction();
        let mut config = cfg();
        config.owned_paths = disjoint(&[&broken, &fine, &after]);
        let deps = FinishDeps {
            launcher: &launcher,
            preparer: &prep,
        };

        let report = finish_with(&pool, &deps, &config, scope_all())
            .await
            .expect("one spec's error does not fail the pass");

        let mut retry = vec![broken.clone(), after.clone()];
        retry.sort();
        assert_eq!(report.retry, retry, "{report:?}");
        assert_eq!(report.done, vec![fine], "{report:?}");
        assert!(report.blocked.is_empty(), "{report:?}");
    }

    /// Leaves one attempt of the spec's error streak, with its backoff window already over.
    async fn spend_all_but_one_attempt(pool: &SqlitePool, spec_id: &str) {
        let past = chrono::Utc::now() - chrono::Duration::minutes(1);
        crate::backoff_store::record_failure(
            pool,
            crate::backoff_store::KIND_SPEC_RESUME,
            &gate::error_key(spec_id),
            gate::RESUME_ATTEMPTS - 1,
            past,
        )
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn a_spec_that_keeps_erroring_goes_to_the_owner_at_the_cap() {
        let pool = crate::testdb::fresh_pool().await;
        let id = add_spec(&pool, "keeps-erring", SpecStatus::Extracted).await;
        // Audited: `id` is an id this test minted through `add_spec`; no outside input.
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "CREATE TRIGGER always_fail_tree_id BEFORE UPDATE OF tree_id ON specs \
             WHEN NEW.id = '{id}' BEGIN SELECT RAISE(ABORT, 'injected fault'); END"
        )))
        .execute(&pool)
        .await
        .unwrap();
        spend_all_but_one_attempt(&pool, &id).await;
        let log = Log::default();
        let launcher = FakeLauncher::new(&log);
        let prep = FakePreparer::new(&pool, &log, &[]);
        let mut config = cfg();
        config.owned_paths = disjoint(&[&id]);
        let deps = FinishDeps {
            launcher: &launcher,
            preparer: &prep,
        };

        let report = finish_with(&pool, &deps, &config, scope_all())
            .await
            .unwrap();

        assert_eq!(report.needs_owner, vec![id.clone()], "{report:?}");
        assert!(report.retry.is_empty(), "{report:?}");
        assert_eq!(status_of(&pool, &id).await, SpecStatus::NeedsOwner);
    }

    #[tokio::test]
    async fn a_launch_refused_at_the_cap_goes_to_the_owner() {
        let pool = crate::testdb::fresh_pool().await;
        let id = add_spec(&pool, "always-refused", SpecStatus::Extracted).await;
        spend_all_but_one_attempt(&pool, &id).await;
        let log = Log::default();
        let launcher = RefusingLauncher {
            ids: Mutex::new(Vec::new()),
            refuse: AtomicUsize::new(1),
        };
        let prep = FakePreparer::new(&pool, &log, &[]);
        let mut config = cfg();
        config.owned_paths = disjoint(&[&id]);
        let deps = FinishDeps {
            launcher: &launcher,
            preparer: &prep,
        };

        let report = finish_with(&pool, &deps, &config, scope_all())
            .await
            .unwrap();

        assert_eq!(report.needs_owner, vec![id.clone()], "{report:?}");
        assert!(report.trees.is_empty(), "{report:?}");
        assert!(report.retry.is_empty(), "{report:?}");
        assert_eq!(status_of(&pool, &id).await, SpecStatus::NeedsOwner);
    }

    struct RefusingLauncher {
        ids: Mutex<Vec<String>>,
        refuse: AtomicUsize,
    }

    #[async_trait::async_trait]
    impl TreeLauncher for RefusingLauncher {
        async fn run_tree(&self, request: &TreeRequest) -> Result<TreeOutcome, String> {
            self.ids.lock().unwrap().push(request.id.clone());
            if self.refuse.load(Ordering::SeqCst) > 0 {
                self.refuse.fetch_sub(1, Ordering::SeqCst);
                return Err("POST /trees answered 503".to_owned());
            }
            Ok(TreeOutcome::default())
        }
    }

    #[tokio::test]
    async fn a_refused_launch_postpones_the_spec_without_spending_a_round() {
        let pool = crate::testdb::fresh_pool().await;
        let id = add_spec(&pool, "refused", SpecStatus::Extracted).await;
        let log = Log::default();
        let launcher = RefusingLauncher {
            ids: Mutex::new(Vec::new()),
            refuse: AtomicUsize::new(1),
        };
        let prep = FakePreparer::new(&pool, &log, &[]);
        let mut config = cfg();
        config.max_rounds = 1;
        config.owned_paths = disjoint(&[&id]);
        let deps = FinishDeps {
            launcher: &launcher,
            preparer: &prep,
        };

        let first = finish_with(&pool, &deps, &config, scope_all())
            .await
            .unwrap();

        assert_eq!(first.retry, vec![id.clone()]);
        assert!(first.trees.is_empty() && first.needs_owner.is_empty());
        let spec = store::get_spec(&pool, &id).await.unwrap().unwrap();
        assert_eq!(spec.status, SpecStatus::InProgress);
        assert!(!spec.tree_launched);

        // The only round was not spent: the next pass launches the same tree.
        let second = finish_with(&pool, &deps, &config, scope_all())
            .await
            .unwrap();
        let ids = launcher.ids.lock().unwrap().clone();
        assert_eq!(ids.len(), 2);
        assert_eq!(ids[0], ids[1], "the same tree id is launched again");
        assert!(second.retry.is_empty());
    }

    #[tokio::test]
    async fn only_dependents_of_a_postponed_spec_are_retried() {
        let pool = crate::testdb::fresh_pool().await;
        let refused = add_spec(&pool, "postponed", SpecStatus::Extracted).await;
        let after_refused = add_spec(&pool, "after-postponed", SpecStatus::Extracted).await;
        let gone = add_spec(&pool, "gone", SpecStatus::Abandoned).await;
        let stopped = add_spec(&pool, "needs-owner", SpecStatus::Extracted).await;
        let after_stopped = add_spec(&pool, "after-needs-owner", SpecStatus::Extracted).await;
        store::add_dep(&pool, &after_refused, &refused, DepSource::Owner)
            .await
            .unwrap();
        // `stopped` waits on an abandoned spec, so it goes to the owner; `after_stopped` waits on it.
        store::add_dep(&pool, &stopped, &gone, DepSource::Owner)
            .await
            .unwrap();
        store::add_dep(&pool, &after_stopped, &stopped, DepSource::Owner)
            .await
            .unwrap();
        let log = Log::default();
        let launcher = RefusingLauncher {
            ids: Mutex::new(Vec::new()),
            refuse: AtomicUsize::new(1),
        };
        let prep = FakePreparer::new(&pool, &log, &[]);
        let mut config = cfg();
        config.max_rounds = 1;
        config.owned_paths = disjoint(&[&refused, &after_refused, &stopped, &after_stopped]);

        let report = finish_with(
            &pool,
            &FinishDeps {
                launcher: &launcher,
                preparer: &prep,
            },
            &config,
            scope_all(),
        )
        .await
        .unwrap();

        let mut retry = vec![refused.clone(), after_refused.clone()];
        retry.sort();
        assert_eq!(report.retry, retry);
        assert!(report.needs_owner.contains(&stopped), "{report:?}");
        assert_eq!(report.blocked, vec![after_stopped.clone()]);
        assert_eq!(status_of(&pool, &after_stopped).await, SpecStatus::Blocked);
    }

    #[tokio::test]
    async fn restart_adopts_a_live_tree_without_creating_a_second_tree() {
        let pool = crate::testdb::fresh_pool().await;
        let id = add_spec(&pool, "adopt-live", SpecStatus::Extracted).await;
        let adopted = "tree-adopt-live";
        store::set_status(&pool, &id, SpecStatus::InProgress, None)
            .await
            .unwrap();
        store::set_tree_id(&pool, &id, adopted).await.unwrap();
        let log = Log::default();
        let launcher = FakeLauncher::new(&log);
        let prep = FakePreparer::new(&pool, &log, &[&id]);

        let report = finish_with(
            &pool,
            &FinishDeps {
                launcher: &launcher,
                preparer: &prep,
            },
            &cfg(),
            scope_all(),
        )
        .await
        .unwrap();

        assert_eq!(
            launcher.requests().len(),
            0,
            "no replacement tree is created"
        );
        assert_eq!(launcher.waited_tree_ids(), vec![adopted]);
        assert_eq!(
            report.needs_owner.len(),
            0,
            "the owner is not told about a live tree"
        );
        assert_eq!(report.done, vec![id]);
    }

    #[tokio::test]
    async fn in_progress_with_no_tree_id_runs_the_round_after_a_restart() {
        // A crash between the status write and the tree id write left this half-recorded spec.
        let pool = crate::testdb::fresh_pool().await;
        let id = add_spec(&pool, "no-tree-id", SpecStatus::Extracted).await;
        store::set_status(&pool, &id, SpecStatus::InProgress, None)
            .await
            .unwrap();
        assert_eq!(
            store::get_spec(&pool, &id).await.unwrap().unwrap().tree_id,
            None
        );
        let log = Log::default();
        let launcher = FakeLauncher::new(&log);
        let prep = FakePreparer::new(&pool, &log, &[&id]);

        let report = finish_with(
            &pool,
            &FinishDeps {
                launcher: &launcher,
                preparer: &prep,
            },
            &cfg(),
            scope_all(),
        )
        .await
        .unwrap();

        let requests = launcher.requests();
        assert_eq!(requests.len(), 1, "the round runs, one tree");
        assert_eq!(requests[0].round, 1);
        assert!(
            launcher.waited_tree_ids().is_empty(),
            "there is no tree to wait on"
        );
        assert_eq!(report.needs_owner.len(), 0, "the owner is not told");
        assert_eq!(report.done, vec![id.clone()]);
        assert_eq!(report.trees, vec![requests[0].id.clone()]);
        let spec = store::get_spec(&pool, &id).await.unwrap().unwrap();
        assert_eq!(
            spec.tree_id.as_deref(),
            Some(requests[0].id.as_str()),
            "the tree id is recorded"
        );
    }

    #[tokio::test]
    async fn restart_audits_a_completed_adopted_tree() {
        let pool = crate::testdb::fresh_pool().await;
        let id = add_spec(&pool, "adopt-complete", SpecStatus::Extracted).await;
        let adopted = "tree-adopt-complete";
        store::set_status(&pool, &id, SpecStatus::InProgress, None)
            .await
            .unwrap();
        store::set_tree_id(&pool, &id, adopted).await.unwrap();
        let log = Log::default();
        let launcher = FakeLauncher::new(&log);
        launcher.wait_result(
            adopted,
            Ok(TreeOutcome {
                run_ids: vec!["adopted-run".to_owned()],
                lineage_roots: vec!["adopted-root".to_owned()],
                ..Default::default()
            }),
        );
        let prep = FakePreparer::new(&pool, &log, &[&id]);

        let report = finish_with(
            &pool,
            &FinishDeps {
                launcher: &launcher,
                preparer: &prep,
            },
            &cfg(),
            scope_all(),
        )
        .await
        .unwrap();

        assert_eq!(
            launcher.requests().len(),
            0,
            "the completed tree is adopted, not replaced"
        );
        assert_eq!(launcher.waited_tree_ids(), vec![adopted]);
        assert_eq!(report.needs_owner.len(), 0, "the owner is not told twice");
        let lineages = prep.lineages.lock().unwrap();
        assert!(lineages[0].1.run_ids.contains(&"adopted-run".to_owned()));
        assert!(
            lineages[0]
                .1
                .lineage_roots
                .contains(&"adopted-root".to_owned())
        );
    }

    #[tokio::test]
    async fn missing_adopted_tree_marks_spec_needs_owner() {
        let pool = crate::testdb::fresh_pool().await;
        let id = add_spec(&pool, "adopt-missing", SpecStatus::Extracted).await;
        let adopted = "tree-adopt-missing";
        store::set_status(&pool, &id, SpecStatus::InProgress, None)
            .await
            .unwrap();
        store::set_tree_id(&pool, &id, adopted).await.unwrap();
        // The tree really was launched: only then does a missing tree go to the owner.
        store::set_tree_launched(&pool, &id).await.unwrap();
        let log = Log::default();
        let launcher = FakeLauncher::new(&log);
        launcher.wait_result(adopted, Err("tree does not exist".to_owned()));
        let prep = FakePreparer::new(&pool, &log, &[]);

        let report = finish_with(
            &pool,
            &FinishDeps {
                launcher: &launcher,
                preparer: &prep,
            },
            &cfg(),
            scope_all(),
        )
        .await
        .unwrap();

        assert_eq!(
            launcher.requests().len(),
            0,
            "a missing adopted tree is never replaced"
        );
        assert_eq!(
            report.needs_owner,
            vec![id.clone()],
            "the owner is told once"
        );
        let spec = store::get_spec(&pool, &id).await.unwrap().unwrap();
        let reason = spec.status_reason.unwrap_or_default();
        assert!(
            reason.contains(adopted),
            "the reason names the missing tree"
        );
        assert!(
            reason.contains("does not exist"),
            "the reason states the missing-tree fact"
        );
    }

    async fn adopted_launched_spec(pool: &SqlitePool, name: &str, tree: &str) -> String {
        let id = add_spec(pool, name, SpecStatus::Extracted).await;
        store::set_status(pool, &id, SpecStatus::InProgress, None)
            .await
            .unwrap();
        store::set_tree_id(pool, &id, tree).await.unwrap();
        store::set_tree_launched(pool, &id).await.unwrap();
        id
    }

    #[tokio::test]
    async fn a_pool_timeout_on_the_wait_is_retried_and_does_not_need_the_owner() {
        let pool = crate::testdb::fresh_pool().await;
        let tree = "tree-pool-blip";
        let id = adopted_launched_spec(&pool, "pool-blip", tree).await;
        let log = Log::default();
        let launcher = FakeLauncher::new(&log);
        launcher.wait_fails_times(
            tree,
            INFRA_WAIT_ATTEMPTS as usize - 1,
            "pool timed out while waiting for an open connection",
        );
        let prep = FakePreparer::new(&pool, &log, &[&id]);

        let report = finish_with(
            &pool,
            &FinishDeps {
                launcher: &launcher,
                preparer: &prep,
            },
            &cfg(),
            scope_all(),
        )
        .await
        .unwrap();

        assert!(report.needs_owner.is_empty(), "{:?}", report.needs_owner);
        assert_eq!(
            launcher.waited_tree_ids().len(),
            INFRA_WAIT_ATTEMPTS as usize,
            "retried until the wait answered"
        );
        assert_eq!(
            launcher.requests().len(),
            0,
            "the tree is adopted, not replaced"
        );
    }

    #[tokio::test]
    async fn a_pool_timeout_that_persists_parks_with_an_infra_reason_not_needs_owner() {
        let pool = crate::testdb::fresh_pool().await;
        let tree = "tree-pool-down";
        let id = adopted_launched_spec(&pool, "pool-down", tree).await;
        let log = Log::default();
        let launcher = FakeLauncher::new(&log);
        launcher.wait_fails_times(
            tree,
            1000,
            "pool timed out while waiting for an open connection",
        );
        let prep = FakePreparer::new(&pool, &log, &[]);

        let report = finish_with(
            &pool,
            &FinishDeps {
                launcher: &launcher,
                preparer: &prep,
            },
            &cfg(),
            scope_all(),
        )
        .await
        .unwrap();

        assert!(report.needs_owner.is_empty(), "{:?}", report.needs_owner);
        assert_eq!(
            launcher.waited_tree_ids().len(),
            INFRA_WAIT_ATTEMPTS as usize,
            "the retry is capped"
        );
        let spec = store::get_spec(&pool, &id).await.unwrap().unwrap();
        assert_eq!(
            spec.status,
            SpecStatus::InProgress,
            "not a permanent needs_owner"
        );
        let reason = spec.status_reason.unwrap_or_default();
        assert!(reason.starts_with("infrastructure:"), "{reason}");
        assert!(reason.contains(tree), "{reason}");
        assert_eq!(launcher.requests().len(), 0);
    }

    #[tokio::test]
    async fn a_real_wait_error_is_not_retried_and_still_needs_the_owner() {
        let pool = crate::testdb::fresh_pool().await;
        let tree = "tree-real-gone";
        let id = adopted_launched_spec(&pool, "real-gone", tree).await;
        let log = Log::default();
        let launcher = FakeLauncher::new(&log);
        launcher.wait_result(tree, Err("tree does not exist".to_owned()));
        let prep = FakePreparer::new(&pool, &log, &[]);

        let report = finish_with(
            &pool,
            &FinishDeps {
                launcher: &launcher,
                preparer: &prep,
            },
            &cfg(),
            scope_all(),
        )
        .await
        .unwrap();

        assert_eq!(report.needs_owner, vec![id]);
        assert_eq!(launcher.waited_tree_ids().len(), 1);
    }

    #[test]
    fn only_a_pool_timeout_reads_as_transient() {
        assert!(is_transient_db_error(
            "pool timed out while waiting for an open connection"
        ));
        assert!(is_transient_db_error("error: PoolTimedOut"));
        assert!(!is_transient_db_error("tree does not exist"));
    }

    // ---- Fix I: "launched" is durable ---------------------------------------------------------------
    //
    // Assumed seams: `store::set_tree_launched(pool, spec_id)` sets the new `tree_launched` column to
    // 1 and `Spec.tree_launched: bool` reads it; `store::set_tree_id` resets it to 0 in the same
    // statement.

    /// An `in_progress` spec with a recorded tree id; `launched` is the durable flag.
    async fn spec_with_recorded_tree(
        pool: &SqlitePool,
        name: &str,
        tree_id: &str,
        launched: bool,
    ) -> String {
        let id = add_spec(pool, name, SpecStatus::Extracted).await;
        store::set_status(pool, &id, SpecStatus::InProgress, None)
            .await
            .unwrap();
        store::set_tree_id(pool, &id, tree_id).await.unwrap();
        if launched {
            store::set_tree_launched(pool, &id).await.unwrap();
        }
        id
    }

    #[tokio::test]
    async fn a_recorded_tree_id_never_launched_and_with_no_tree_is_launched_with_the_same_id() {
        let pool = crate::testdb::fresh_pool().await;
        let recorded = "tree-recorded-not-launched";
        let id = spec_with_recorded_tree(&pool, "never-launched", recorded, false).await;
        let log = Log::default();
        let launcher = FakeLauncher::new(&log);
        launcher.wait_result(recorded, Err("tree does not exist".to_owned()));
        let prep = FakePreparer::new(&pool, &log, &[&id]);

        let report = finish_with(
            &pool,
            &FinishDeps {
                launcher: &launcher,
                preparer: &prep,
            },
            &cfg(),
            scope_all(),
        )
        .await
        .unwrap();

        let requests = launcher.requests();
        assert_eq!(requests.len(), 1, "the tree is launched once");
        assert_eq!(requests[0].id, recorded, "with the id that was recorded");
        assert_eq!(requests[0].round, 1);
        assert!(
            report.needs_owner.is_empty(),
            "nothing vanished, so the owner is not asked"
        );
        assert_eq!(report.done, vec![id]);
    }

    #[tokio::test]
    async fn a_recorded_tree_id_already_launched_and_with_no_tree_goes_to_the_owner() {
        let pool = crate::testdb::fresh_pool().await;
        let recorded = "tree-recorded-launched";
        let id = spec_with_recorded_tree(&pool, "vanished", recorded, true).await;
        let log = Log::default();
        let launcher = FakeLauncher::new(&log);
        launcher.wait_result(recorded, Err("tree does not exist".to_owned()));
        let prep = FakePreparer::new(&pool, &log, &[]);

        let report = finish_with(
            &pool,
            &FinishDeps {
                launcher: &launcher,
                preparer: &prep,
            },
            &cfg(),
            scope_all(),
        )
        .await
        .unwrap();

        assert!(
            launcher.requests().is_empty(),
            "a tree that really vanished is never replaced"
        );
        assert_eq!(report.needs_owner, vec![id.clone()]);
        assert_eq!(status_of(&pool, &id).await, SpecStatus::NeedsOwner);
    }

    #[tokio::test]
    async fn a_recorded_tree_id_never_launched_but_with_a_live_tree_waits_on_it() {
        // A crash between the launch being accepted and the flag being written.
        let pool = crate::testdb::fresh_pool().await;
        let recorded = "tree-recorded-live";
        let id = spec_with_recorded_tree(&pool, "live-unflagged", recorded, false).await;
        let log = Log::default();
        let launcher = FakeLauncher::new(&log);
        let prep = FakePreparer::new(&pool, &log, &[&id]);

        let report = finish_with(
            &pool,
            &FinishDeps {
                launcher: &launcher,
                preparer: &prep,
            },
            &cfg(),
            scope_all(),
        )
        .await
        .unwrap();

        assert_eq!(launcher.waited_tree_ids(), vec![recorded]);
        assert!(
            launcher.requests().is_empty(),
            "no second tree beside the live one"
        );
        assert!(report.needs_owner.is_empty());
        assert_eq!(report.done, vec![id]);
    }

    #[tokio::test]
    async fn a_launch_the_launcher_accepted_leaves_the_tree_flagged_launched() {
        let pool = crate::testdb::fresh_pool().await;
        let id = add_spec(&pool, "flagged", SpecStatus::Extracted).await;
        let log = Log::default();
        let launcher = FakeLauncher::new(&log);
        let prep = FakePreparer::new(&pool, &log, &[&id]);

        finish_with(
            &pool,
            &FinishDeps {
                launcher: &launcher,
                preparer: &prep,
            },
            &cfg(),
            scope_all(),
        )
        .await
        .unwrap();

        assert_eq!(launcher.requests().len(), 1);
        let spec = store::get_spec(&pool, &id).await.unwrap().unwrap();
        assert!(spec.tree_launched, "the launch is durable once accepted");
    }

    #[tokio::test]
    async fn recording_a_new_tree_id_resets_the_launched_flag() {
        let pool = crate::testdb::fresh_pool().await;
        let id = spec_with_recorded_tree(&pool, "reset", "tree-first", true).await;
        assert!(
            store::get_spec(&pool, &id)
                .await
                .unwrap()
                .unwrap()
                .tree_launched
        );

        store::set_tree_id(&pool, &id, "tree-second").await.unwrap();

        assert!(
            !store::get_spec(&pool, &id)
                .await
                .unwrap()
                .unwrap()
                .tree_launched,
            "a new id is not launched until run_tree accepts it"
        );
    }

    #[tokio::test]
    async fn runs_independent_specs_in_parallel_up_to_the_budget() {
        let pool = crate::testdb::fresh_pool().await;
        let ids = [
            add_spec(&pool, "one", SpecStatus::Extracted).await,
            add_spec(&pool, "two", SpecStatus::Extracted).await,
            add_spec(&pool, "three", SpecStatus::Extracted).await,
            add_spec(&pool, "four", SpecStatus::Extracted).await,
        ];
        let refs: Vec<&String> = ids.iter().collect();
        let log = Log::default();
        let launcher = FakeLauncher::new(&log).with_rendezvous(2);
        let prep = FakePreparer::new(&pool, &log, &refs);
        let mut config = cfg();
        config.max_parallel = 2;
        config.owned_paths = disjoint(&refs);

        finish_with(
            &pool,
            &FinishDeps {
                launcher: &launcher,
                preparer: &prep,
            },
            &config,
            scope_all(),
        )
        .await
        .unwrap();

        assert_eq!(launcher.requests().len(), 4);
        assert_eq!(
            launcher.max_in_flight.load(Ordering::SeqCst),
            2,
            "independent specs overlap, but never beyond the budget"
        );
    }

    #[tokio::test]
    async fn unknown_scope_specs_run_in_parallel() {
        let pool = crate::testdb::fresh_pool().await;
        let a = add_spec(&pool, "alpha", SpecStatus::Extracted).await;
        let b = add_spec(&pool, "beta", SpecStatus::Extracted).await;
        let c = add_spec(&pool, "gamma", SpecStatus::Extracted).await;
        let log = Log::default();
        let launcher = FakeLauncher::new(&log);
        let prep = FakePreparer::new(&pool, &log, &[&a, &b, &c]);
        let mut config = cfg();
        config.max_parallel = 4;
        // a and b write under the same directory; c has an unknown scope (no entry).
        config
            .owned_paths
            .insert(a.clone(), vec!["core/src/shared/".to_owned()]);
        config
            .owned_paths
            .insert(b.clone(), vec!["core/src/shared/mod.rs".to_owned()]);

        finish_with(
            &pool,
            &FinishDeps {
                launcher: &launcher,
                preparer: &prep,
            },
            &config,
            scope_all(),
        )
        .await
        .unwrap();

        assert_eq!(launcher.requests().len(), 3);
        assert_eq!(
            launcher.max_in_flight.load(Ordering::SeqCst),
            2,
            "an unknown scope may run beside a declared scope; only declared overlap serialises"
        );
    }

    #[tokio::test]
    async fn declared_overlap_still_runs_one_after_another() {
        let pool = crate::testdb::fresh_pool().await;
        let a = add_spec(&pool, "declared-alpha", SpecStatus::Extracted).await;
        let b = add_spec(&pool, "declared-beta", SpecStatus::Extracted).await;
        let log = Log::default();
        let launcher = FakeLauncher::new(&log);
        let prep = FakePreparer::new(&pool, &log, &[&a, &b]);
        let mut config = cfg();
        config.max_parallel = 2;
        config
            .owned_paths
            .insert(a.clone(), vec!["core/src/shared/".to_owned()]);
        config
            .owned_paths
            .insert(b.clone(), vec!["core/src/shared/mod.rs".to_owned()]);

        let report = finish_with(
            &pool,
            &FinishDeps {
                launcher: &launcher,
                preparer: &prep,
            },
            &config,
            scope_all(),
        )
        .await
        .unwrap();

        assert_eq!(launcher.requests().len(), 2);
        assert_eq!(launcher.max_in_flight.load(Ordering::SeqCst), 1);
        assert_eq!(report.needs_owner.len(), 0);
    }

    #[tokio::test]
    async fn dependent_spec_starts_after_parallel_prerequisites_finish() {
        let pool = crate::testdb::fresh_pool().await;
        let first = add_spec(&pool, "parallel-first", SpecStatus::Extracted).await;
        let second = add_spec(&pool, "parallel-second", SpecStatus::Extracted).await;
        let dependent = add_spec(&pool, "parallel-dependent", SpecStatus::Extracted).await;
        store::add_dep(&pool, &dependent, &first, DepSource::Owner)
            .await
            .unwrap();
        store::add_dep(&pool, &dependent, &second, DepSource::Owner)
            .await
            .unwrap();
        let log = Log::default();
        let launcher = FakeLauncher::new(&log).with_rendezvous(2);
        let prep = FakePreparer::new(&pool, &log, &[&first, &second, &dependent]);
        let mut config = cfg();
        config.max_parallel = 2;

        let report = finish_with(
            &pool,
            &FinishDeps {
                launcher: &launcher,
                preparer: &prep,
            },
            &config,
            scope_all(),
        )
        .await
        .unwrap();

        let requests = launcher.requests();
        let dependent_position = requests
            .iter()
            .position(|request| request.spec_id == dependent)
            .expect("dependent tree");
        assert_eq!(requests.len(), 3);
        assert_eq!(launcher.max_in_flight.load(Ordering::SeqCst), 2);
        assert!(
            requests[..dependent_position]
                .iter()
                .any(|request| request.spec_id == first)
                && requests[..dependent_position]
                    .iter()
                    .any(|request| request.spec_id == second),
            "both prerequisites launch before their dependent"
        );
        assert_eq!(report.needs_owner.len(), 0);
    }

    #[tokio::test]
    async fn disk_below_floor_defers_the_next_spec_tree_without_failing_it() {
        let pool = crate::testdb::fresh_pool().await;
        let id = add_spec(&pool, "disk-deferred", SpecStatus::Extracted).await;
        let log = Log::default();
        let launcher = FakeLauncher::new(&log);
        launcher.set_free_disk_bytes(99);
        let prep = FakePreparer::new(&pool, &log, &[&id]);
        let mut config = cfg();
        config.min_free_disk_bytes = 100;

        let report = finish_with(
            &pool,
            &FinishDeps {
                launcher: &launcher,
                preparer: &prep,
            },
            &config,
            scope_all(),
        )
        .await
        .unwrap();

        assert_eq!(
            launcher.requests().len(),
            0,
            "the next tree waits for disk space"
        );
        assert_eq!(
            report.needs_owner.len(),
            0,
            "low disk is not an owner question"
        );
        assert_eq!(
            report.blocked.len(),
            0,
            "low disk does not fail the queued spec"
        );
        assert_eq!(status_of(&pool, &id).await, SpecStatus::Extracted);
    }

    #[tokio::test]
    async fn the_global_cap_defers_new_trees_with_its_own_reason() {
        let pool = crate::testdb::fresh_pool().await;
        let id = add_spec(&pool, "cap-deferred", SpecStatus::Extracted).await;
        let log = Log::default();
        let launcher = FakeLauncher::new(&log);
        launcher.at_cap.store(true, Ordering::SeqCst);
        let prep = FakePreparer::new(&pool, &log, &[&id]);

        let report = finish_with(
            &pool,
            &FinishDeps {
                launcher: &launcher,
                preparer: &prep,
            },
            &cfg(),
            scope_all(),
        )
        .await
        .unwrap();

        assert_eq!(launcher.requests().len(), 0, "no new tree at the cap");
        assert_eq!(report.deferred, vec![id.clone()]);
        assert!(
            report
                .deferred_reason
                .as_deref()
                .is_some_and(|reason| reason.contains("max_live_branches_global")),
            "the reason names the cap: {:?}",
            report.deferred_reason
        );
        assert_eq!(report.needs_owner.len(), 0);
        assert_eq!(report.blocked.len(), 0);
        assert_eq!(status_of(&pool, &id).await, SpecStatus::Extracted);
    }

    fn extracted(log: &Log, id: &str) -> bool {
        log.lock()
            .unwrap()
            .iter()
            .any(|entry| entry == &format!("extract:{id}"))
    }

    #[tokio::test]
    async fn the_global_cap_defers_preparation_of_a_discovered_spec() {
        let pool = crate::testdb::fresh_pool().await;
        let id = add_spec(&pool, "cap-unprepared", SpecStatus::Discovered).await;
        let log = Log::default();
        let launcher = FakeLauncher::new(&log);
        launcher.at_cap.store(true, Ordering::SeqCst);
        let prep = FakePreparer::new(&pool, &log, &[]);

        let report = finish_with(
            &pool,
            &FinishDeps {
                launcher: &launcher,
                preparer: &prep,
            },
            &cfg(),
            scope_all(),
        )
        .await
        .unwrap();

        assert!(
            !extracted(&log, &id),
            "no run is spent preparing at the cap"
        );
        assert_eq!(launcher.requests().len(), 0);
        assert_eq!(report.deferred, vec![id.clone()]);
        assert!(
            report
                .deferred_reason
                .as_deref()
                .is_some_and(|reason| reason.contains("preparation deferred")),
            "the reason says preparation waits: {:?}",
            report.deferred_reason
        );
        assert_eq!(report.blocked.len(), 0);
        assert_eq!(report.needs_owner.len(), 0);
        assert_eq!(status_of(&pool, &id).await, SpecStatus::Discovered);
    }

    #[tokio::test]
    async fn full_leaves_defer_preparation_of_a_discovered_spec() {
        let pool = crate::testdb::fresh_pool().await;
        let id = add_spec(&pool, "leaves-full-unprepared", SpecStatus::Discovered).await;
        let log = Log::default();
        let launcher = FakeLauncher::new(&log);
        // The daemon turns full leaves into an unreachable disk floor.
        launcher.free_disk_bytes.store(1_000, Ordering::SeqCst);
        let prep = FakePreparer::new(&pool, &log, &[]);
        let mut config = cfg();
        config.min_free_disk_bytes = u64::MAX;

        let report = finish_with(
            &pool,
            &FinishDeps {
                launcher: &launcher,
                preparer: &prep,
            },
            &config,
            scope_all(),
        )
        .await
        .unwrap();

        assert!(!extracted(&log, &id));
        assert_eq!(report.deferred, vec![id.clone()]);
        assert_eq!(status_of(&pool, &id).await, SpecStatus::Discovered);
    }

    #[tokio::test]
    async fn a_dependent_of_a_spec_deferred_before_preparation_is_deferred_not_blocked() {
        let pool = crate::testdb::fresh_pool().await;
        let base = add_spec(&pool, "cap-base", SpecStatus::Discovered).await;
        let child = add_spec(&pool, "cap-child", SpecStatus::Extracted).await;
        store::add_dep(&pool, &child, &base, DepSource::Owner)
            .await
            .unwrap();
        let log = Log::default();
        let launcher = FakeLauncher::new(&log);
        launcher.at_cap.store(true, Ordering::SeqCst);
        let prep = FakePreparer::new(&pool, &log, &[]);

        let report = finish_with(
            &pool,
            &FinishDeps {
                launcher: &launcher,
                preparer: &prep,
            },
            &cfg(),
            scope_all(),
        )
        .await
        .unwrap();

        assert_eq!(report.blocked.len(), 0, "{report:?}");
        assert!(report.deferred.contains(&base) && report.deferred.contains(&child));
        assert_eq!(status_of(&pool, &child).await, SpecStatus::Extracted);
    }

    #[tokio::test]
    async fn below_the_cap_a_discovered_spec_is_prepared() {
        let pool = crate::testdb::fresh_pool().await;
        let id = add_spec(&pool, "below-cap", SpecStatus::Discovered).await;
        let log = Log::default();
        let launcher = FakeLauncher::new(&log);
        let prep = FakePreparer::new(&pool, &log, &[]);

        let report = finish_with(
            &pool,
            &FinishDeps {
                launcher: &launcher,
                preparer: &prep,
            },
            &cfg(),
            scope_all(),
        )
        .await
        .unwrap();

        assert!(extracted(&log, &id));
        assert!(report.deferred.is_empty());
    }

    #[tokio::test]
    async fn an_owner_single_spec_finish_prepares_at_the_cap() {
        let pool = crate::testdb::fresh_pool().await;
        let id = add_spec(&pool, "one-at-cap", SpecStatus::Discovered).await;
        let log = Log::default();
        let launcher = FakeLauncher::new(&log);
        launcher.at_cap.store(true, Ordering::SeqCst);
        let prep = FakePreparer::new(&pool, &log, &[]);

        finish_with(
            &pool,
            &FinishDeps {
                launcher: &launcher,
                preparer: &prep,
            },
            &cfg(),
            FinishScope::One {
                spec_id: id.clone(),
            },
        )
        .await
        .unwrap();

        assert!(
            extracted(&log, &id),
            "the owner's explicit finish still prepares"
        );
    }

    #[tokio::test]
    async fn third_failed_round_becomes_needs_owner() {
        let pool = crate::testdb::fresh_pool().await;
        let stubborn = add_spec(&pool, "stubborn", SpecStatus::Extracted).await;
        let log = Log::default();
        let launcher = FakeLauncher::new(&log);
        // The audit never passes.
        let prep = FakePreparer::new(&pool, &log, &[]);

        let report = finish_with(
            &pool,
            &FinishDeps {
                launcher: &launcher,
                preparer: &prep,
            },
            &cfg(),
            scope_all(),
        )
        .await
        .unwrap();

        let rounds: Vec<u32> = launcher.requests().iter().map(|r| r.round).collect();
        assert_eq!(rounds, vec![1, 2], "at most two rounds, never a third tree");
        assert_eq!(status_of(&pool, &stubborn).await, SpecStatus::NeedsOwner);
        let spec = store::get_spec(&pool, &stubborn).await.unwrap().unwrap();
        assert!(
            spec.status_reason.is_some_and(|r| !r.is_empty()),
            "a reason is recorded"
        );
        assert_eq!(report.needs_owner, vec![stubborn.clone()]);
        assert!(report.done.is_empty());
        // The second round's audit sees the lineage of both trees.
        let lineages = prep.lineages.lock().unwrap();
        let (_, last) = lineages.last().unwrap();
        assert!(last.run_ids.iter().any(|r| r.ends_with("-r1")));
        assert!(last.run_ids.iter().any(|r| r.ends_with("-r2")));
    }

    #[tokio::test]
    async fn finish_all_with_nothing_to_do_is_a_noop() {
        let pool = crate::testdb::fresh_pool().await;
        let log = Log::default();
        let launcher = FakeLauncher::new(&log);
        let prep = FakePreparer::new(&pool, &log, &[]);

        let empty = finish_with(
            &pool,
            &FinishDeps {
                launcher: &launcher,
                preparer: &prep,
            },
            &cfg(),
            scope_all(),
        )
        .await
        .unwrap();
        assert_eq!(empty, FinishReport::default());

        let done = add_spec(&pool, "finished", SpecStatus::Done).await;
        let again = finish_with(
            &pool,
            &FinishDeps {
                launcher: &launcher,
                preparer: &prep,
            },
            &cfg(),
            scope_all(),
        )
        .await
        .unwrap();
        assert!(again.trees.is_empty());
        assert_eq!(again.skipped, vec![done.clone()]);
        assert!(log.lock().unwrap().is_empty(), "nothing was started");
        assert_eq!(status_of(&pool, &done).await, SpecStatus::Done);
    }

    #[tokio::test]
    async fn finish_discovers_a_spec_written_since_the_last_scan() {
        let pool = crate::testdb::fresh_pool().await;
        let project = tempfile::tempdir().unwrap();
        let state = tempfile::tempdir().unwrap();
        let specs = state.path().join("specs");
        std::fs::create_dir_all(&specs).unwrap();
        std::fs::write(specs.join("new.md"), "# New\n").unwrap();
        let expected = spec_id(Some("finish-scan-project"), "<state_dir>/specs/new.md");
        let log = Log::default();
        let launcher = FakeLauncher::new(&log);
        let prep = FakePreparer::new(&pool, &log, &[]);
        let mut config = cfg();
        config.project_root = project.path().to_string_lossy().to_string();
        config.state_dir = Some(state.path().to_path_buf());

        finish_with(
            &pool,
            &FinishDeps {
                launcher: &launcher,
                preparer: &prep,
            },
            &config,
            FinishScope::All {
                project_id: Some("finish-scan-project".to_owned()),
            },
        )
        .await
        .unwrap();

        assert!(
            log.lock()
                .unwrap()
                .iter()
                .any(|entry| entry == &format!("extract:{expected}"))
        );
    }

    #[tokio::test]
    async fn finish_says_on_the_feed_how_each_spec_ended() {
        let pool = crate::testdb::fresh_pool().await;
        let done = add_spec(&pool, "done", SpecStatus::Extracted).await;
        let blocked = add_spec(&pool, "blocked", SpecStatus::Extracted).await;
        let log = Log::default();
        let launcher = FakeLauncher::new(&log);
        let prep = FakePreparer::new(&pool, &log, &[&done]);
        let mut config = cfg();
        config.owned_paths = disjoint(&[&done, &blocked]);

        finish_with(
            &pool,
            &FinishDeps {
                launcher: &launcher,
                preparer: &prep,
            },
            &config,
            scope_all(),
        )
        .await
        .unwrap();

        for (id, kind, title) in [
            (&done, "spec_done", "done"),
            (&blocked, "spec_blocked", "blocked"),
        ] {
            let row: Option<(String, String, String)> = sqlx::query_as(
                "SELECT kind, summary, subject FROM feed WHERE subject = ? ORDER BY created_at DESC LIMIT 1",
            ).bind(id).fetch_optional(&pool).await.unwrap();
            let (actual_kind, summary, subject) = row.expect("feed row");
            assert_eq!(actual_kind, kind);
            assert_eq!(subject, *id);
            assert!(summary.contains(title));
        }
    }

    #[tokio::test]
    async fn never_a_tree_over_the_integration_branch() {
        let pool = crate::testdb::fresh_pool().await;
        let risky = add_spec(&pool, "risky", SpecStatus::Extracted).await;
        let log = Log::default();
        let launcher = FakeLauncher::new(&log);
        let prep = FakePreparer::new(&pool, &log, &[&risky]);
        let mut config = cfg();
        // The branch derived for the spec is exactly the integration branch.
        config.integration_branch = derived_branch(&path_of("risky"));

        let report = finish_with(
            &pool,
            &FinishDeps {
                launcher: &launcher,
                preparer: &prep,
            },
            &config,
            scope_all(),
        )
        .await
        .unwrap();

        assert!(
            launcher.requests().is_empty(),
            "no tree is created over the integration branch"
        );
        assert_eq!(report.refused, vec![risky.clone()]);
        assert_ne!(status_of(&pool, &risky).await, SpecStatus::Done);
        assert!(derived_branch(&path_of("risky")).starts_with("spec/"));
    }

    #[tokio::test]
    async fn spec_files_are_never_altered() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("2026-01-01-sealed.md");
        let bytes = b"# Sealed\n\n- [ ] it works\n".to_vec();
        std::fs::write(&file, &bytes).unwrap();
        let pool = crate::testdb::fresh_pool().await;
        let id = add_spec(&pool, "sealed", SpecStatus::Discovered).await;
        let log = Log::default();
        let launcher = FakeLauncher::new(&log);
        let prep = FakePreparer::new(&pool, &log, &[&id]);
        let mut config = cfg();
        config.worktree = dir.path().to_path_buf();
        let before = std::fs::metadata(&file).unwrap().modified().unwrap();

        finish_with(
            &pool,
            &FinishDeps {
                launcher: &launcher,
                preparer: &prep,
            },
            &config,
            scope_all(),
        )
        .await
        .unwrap();

        assert_eq!(
            std::fs::read(&file).unwrap(),
            bytes,
            "the spec file is byte-identical"
        );
        assert_eq!(
            std::fs::metadata(&file).unwrap().modified().unwrap(),
            before
        );
        let names: Vec<_> = std::fs::read_dir(dir.path()).unwrap().collect();
        assert_eq!(names.len(), 1, "finish creates nothing beside the spec");
        for source in [include_str!("finish.rs"), include_str!("daemon.rs")] {
            let production = source.split("#[cfg(test)]").next().unwrap();
            for needle in [
                "fs::write",
                "OpenOptions",
                "File::create",
                "remove_file",
                "rename(",
            ] {
                assert!(
                    !production.contains(needle),
                    "production code must not use {needle}"
                );
            }
        }
    }

    #[test]
    fn only_the_reviewer_run_goes_without_the_machine_briefing() {
        let reviewer = reviewer_run_request("review this", Some("proj"), Some("/repo"));
        let other = no_tools_run_request("review this", Some("proj"), Some("/repo"));

        assert!(!reviewer.briefing);
        assert!(other.briefing);
        assert_eq!(reviewer.tool_policy, ToolPolicy::None);
        assert!(reviewer.wait_for_final_text);
    }

    #[test]
    fn real_reviewer_adapter_requests_a_no_tools_run() {
        let request = no_tools_run_request("review this", Some("proj"), Some("/repo"));

        assert_eq!(request.prompt, "review this");
        assert_eq!(request.project_id.as_deref(), Some("proj"));
        assert_eq!(request.cwd.as_deref(), Some("/repo"));
        assert_eq!(
            request.tool_policy,
            ToolPolicy::None,
            "the reviewer has no tools at all"
        );
        assert!(
            request.wait_for_final_text,
            "the adapter waits for the final text"
        );
        assert!(
            !request.steerable,
            "nobody talks to a reviewer after it starts"
        );
    }

    #[tokio::test]
    async fn extraction_run_ids_are_persisted() {
        let pool = crate::testdb::fresh_pool().await;
        let id = add_spec(&pool, "alpha", SpecStatus::Extracted).await;
        let other = add_spec(&pool, "beta", SpecStatus::Extracted).await;

        record_extraction_run(&pool, &id, "ex-1").await.unwrap();
        record_extraction_run(&pool, &id, "ex-2").await.unwrap();
        record_extraction_run(&pool, &id, "ex-1").await.unwrap();
        record_extraction_run(&pool, &other, "ex-9").await.unwrap();

        assert_eq!(
            extraction_run_ids(&pool, &id).await.unwrap(),
            vec!["ex-1", "ex-2"]
        );
        assert_eq!(
            extraction_run_ids(&pool, &other).await.unwrap(),
            vec!["ex-9"]
        );
        assert!(
            extraction_run_ids(&pool, "unknown")
                .await
                .unwrap()
                .is_empty()
        );

        // A later audit counts them as part of the spec's own lineage.
        let outcome = TreeOutcome {
            run_ids: vec!["tree-run".to_owned()],
            lineage_roots: vec!["tree-root".to_owned()],
            ..Default::default()
        };
        let lineage = lineage_for(&pool, &id, &[outcome]).await.unwrap();
        for expected in ["ex-1", "ex-2", "tree-run"] {
            assert!(
                lineage.run_ids.iter().any(|r| r == expected),
                "missing {expected}"
            );
        }
        assert!(!lineage.run_ids.iter().any(|r| r == "ex-9"));
        assert!(lineage.lineage_roots.iter().any(|r| r == "tree-root"));
        let _ = spec_id(None, "unused");
    }

    fn crit(ordinal: i64, text: &str, hint: Option<&str>) -> Criterion {
        Criterion {
            id: ordinal,
            spec_id: "s".to_owned(),
            ordinal,
            text: text.to_owned(),
            kind: crate::spec_backlog::model::CriterionKind::Behavior,
            verify_hint: hint.map(str::to_owned),
            status: CriterionStatus::Doubt,
            evidence: None,
            reviewer_run_id: None,
            spec_sha: SHA.to_owned(),
            checked_at: None,
        }
    }

    fn sample_spec() -> Spec {
        Spec {
            id: "s".to_owned(),
            project_id: None,
            path: "<state_dir>/specs/a.md".to_owned(),
            title: "A".to_owned(),
            content_sha: SHA.to_owned(),
            kind: SpecKind::Spec,
            status: SpecStatus::Extracted,
            status_reason: None,
            tree_id: None,
            tree_launched: false,
            last_audited_sha: None,
            created_at: String::new(),
            updated_at: String::new(),
        }
    }

    #[test]
    fn criteria_name_files_through_text_and_hint() {
        let criteria = [
            crit(1, "`core/src/a.rs:12` rejects an empty id.", None),
            crit(
                2,
                "Docs updated.",
                Some("see ./docs/b.md and https://x.io/p.html"),
            ),
        ];
        assert_eq!(
            paths_named_by(&criteria),
            vec!["core/src/a.rs", "docs/b.md"]
        );
    }

    #[test]
    fn numbered_prefix_cuts_on_a_line_boundary_and_says_so() {
        assert_eq!(
            numbered_prefix(
                "a
b
", 100
            ),
            (
                "1: a
2: b
"
                .to_owned(),
                false
            )
        );
        assert_eq!(
            numbered_prefix(
                "a
b
", 7
            ),
            (
                "1: a
"
                .to_owned(),
                true
            )
        );
    }

    #[test]
    fn a_cut_prompt_tells_the_reviewer_to_doubt_what_it_cannot_see() {
        let criteria = [crit(1, "x", None)];
        let whole = ReviewMaterial {
            files: vec![ReviewFile {
                path: "a.rs".to_owned(),
                text: "1: fn a() {}
"
                .to_owned(),
            }],
            cut: false,
        };
        let cut = ReviewMaterial {
            cut: true,
            ..whole.clone()
        };
        let shown = review_prompt(&sample_spec(), &criteria, &whole, &[]);
        assert!(shown.contains("=== a.rs ===") && shown.contains("1: fn a() {}"));
        assert!(!shown.contains("NOT EVERYTHING IS SHOWN"));
        let hidden = review_prompt(&sample_spec(), &criteria, &cut, &[]);
        assert!(hidden.contains("NOT EVERYTHING IS SHOWN") && hidden.contains("doubt"));
    }

    #[test]
    fn the_prompt_says_the_suite_is_run_separately() {
        let criteria = [crit(1, "the test suite passes", None)];
        let prompt = review_prompt(&sample_spec(), &criteria, &ReviewMaterial::default(), &[]);

        assert!(prompt.contains("runs the project's test suite separately"));
        assert!(prompt.contains("doubt"));
    }

    #[tokio::test]
    async fn material_embeds_named_files_within_the_caps_and_flags_a_cut() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("src")).unwrap();
        std::fs::write(
            dir.path().join("src/a.rs"),
            "one
two
",
        )
        .unwrap();
        let big = "x".repeat(100);
        std::fs::write(
            dir.path().join("src/big.rs"),
            format!(
                "{big}
"
            )
            .repeat(REVIEW_FILE_CAP),
        )
        .unwrap();
        std::fs::write(dir.path().join("src/bin.dat"), [0u8, 1, 2]).unwrap();
        let criteria = [crit(
            1,
            "src/a.rs, src/big.rs, src/bin.dat and ../escape.rs and src/missing.rs",
            None,
        )];
        // Not a git checkout, so the changed-file list is unreadable and counts as a cut too.
        let material = gather_material(dir.path(), "master", &criteria).await;
        let paths: Vec<&str> = material.files.iter().map(|f| f.path.as_str()).collect();
        assert_eq!(paths, vec!["src/a.rs", "src/big.rs"]);
        assert!(material.files[0].text.starts_with(
            "1: one
2: two
"
        ));
        assert!(material.files[1].text.len() <= REVIEW_FILE_CAP);
        assert!(material.cut);
    }

    struct CountingReviewer(AtomicUsize);

    #[async_trait::async_trait]
    impl crate::spec_backlog::audit::ReviewerRunner for CountingReviewer {
        async fn review(
            &self,
            _spec: &Spec,
            _criteria: &[Criterion],
        ) -> Result<crate::spec_backlog::audit::ReviewerAnswer, String> {
            let call = self.0.fetch_add(1, Ordering::SeqCst) + 1;
            Ok(crate::spec_backlog::audit::ReviewerAnswer {
                run: crate::spec_backlog::verdict::ReviewerRun {
                    run_id: format!("review-{call}"),
                    lineage_root_id: None,
                },
                reviews: Vec::new(),
            })
        }
    }

    struct CountingVerify(Mutex<VerifyState>, AtomicUsize);

    #[async_trait::async_trait]
    impl crate::spec_backlog::audit::VerifyRunner for CountingVerify {
        async fn verify(&self, _spec: &Spec, _criteria: &[Criterion]) -> VerifyState {
            self.1.fetch_add(1, Ordering::SeqCst);
            *self.0.lock().unwrap()
        }
    }

    #[tokio::test]
    async fn the_next_tree_goal_carries_the_evidence_gaps() {
        let pool = crate::testdb::fresh_pool().await;
        let id = add_spec(&pool, "alpha", SpecStatus::Extracted).await;
        let item = NewCriterion {
            text: "the widget renders".to_owned(),
            kind: CriterionKind::Behavior,
            verify_hint: None,
            status: CriterionStatus::Open,
        };
        store::replace_criteria(&pool, &id, SHA, &[item])
            .await
            .unwrap();
        store::set_criterion_review(
            &pool,
            &id,
            1,
            CriterionStatus::Unmet,
            Some("evidence-gap: no evidence cited for this criterion"),
            "audit",
        )
        .await
        .unwrap();
        let spec = store::get_spec(&pool, &id).await.unwrap().unwrap();

        let goal = goal_for(&pool, &spec, 2, None).await.unwrap();

        assert!(goal.contains("falta evidência para o critério 1"), "{goal}");
        // A correction for the tree, not a question for the owner.
        assert!(store::list_questions(&pool, &id).await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn same_spec_and_branch_sha_audits_once() {
        use crate::spec_backlog::audit::{AuditError, AuditMode};
        use crate::spec_backlog::audit_memo::{AuditKey, audit_once};

        let pool = crate::testdb::fresh_pool().await;
        let id = add_spec(&pool, "alpha", SpecStatus::Extracted).await;
        let item = NewCriterion {
            text: "the widget renders".to_owned(),
            kind: CriterionKind::Behavior,
            verify_hint: None,
            status: CriterionStatus::Open,
        };
        store::replace_criteria(&pool, &id, SHA, &[item])
            .await
            .unwrap();
        let spec = store::get_spec(&pool, &id).await.unwrap().unwrap();
        let reviewer = CountingReviewer(AtomicUsize::new(0));
        let verify = CountingVerify(Mutex::new(VerifyState::Unknown), AtomicUsize::new(0));
        let lineage = SpecLineage::default();
        let worktree = tempfile::tempdir().unwrap();
        let run = async |branch_sha: Option<&str>| -> Result<AuditReport, AuditError> {
            let key = AuditKey {
                spec: &spec,
                branch_sha,
            };
            let mode = AuditMode {
                raise_questions: true,
                declared_implemented: false,
            };
            audit_once(
                &pool,
                key,
                worktree.path(),
                &lineage,
                &reviewer,
                &verify,
                mode,
            )
            .await
        };
        let calls = || {
            (
                reviewer.0.load(Ordering::SeqCst),
                verify.1.load(Ordering::SeqCst),
            )
        };
        let asked = async || -> Vec<(String, String)> {
            store::list_questions(&pool, &id)
                .await
                .unwrap()
                .into_iter()
                .map(|q| (q.question, q.status))
                .collect()
        };

        // A held audit is not a verdict: the same pair is audited again.
        run(Some("head-1")).await.unwrap();
        *verify.0.lock().unwrap() = VerifyState::Red;
        let first = run(Some("head-1")).await.unwrap();
        assert_eq!(calls(), (1, 2));

        // The same pair returns the same report, asks nothing new, and the spec goes back where
        // that audit left it.
        let questions = asked().await;
        assert!(!questions.is_empty());
        store::set_status(&pool, &id, SpecStatus::InProgress, None)
            .await
            .unwrap();
        let again = run(Some("head-1")).await.unwrap();
        assert_eq!(again, first);
        assert_eq!(calls(), (1, 2), "no verify and no reviewer");
        assert_eq!(asked().await, questions);
        let stored = store::get_spec(&pool, &id).await.unwrap().unwrap();
        assert_eq!(stored.status, first.status);

        // A moved branch is another pair, and with no branch sha there is no pair at all.
        run(Some("head-2")).await.unwrap();
        assert_eq!(calls(), (2, 3));
        run(None).await.unwrap();
        run(None).await.unwrap();
        assert_eq!(calls(), (4, 5));
    }
}
