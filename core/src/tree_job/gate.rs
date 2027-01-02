//! The production gate of a tree branch: at most one verify ticket per branch and HEAD.
//!
//! `gate_job_scope` submits a fresh ticket on every call and waits for it a bounded time. So the
//! ticket is remembered on the branch (`extra["gate_ticket"]` = `{ticket, head}`): the next gate of
//! the same HEAD reads or awaits that ticket instead of submitting, records its verdict when it
//! finished meanwhile (also across a daemon restart), and submits afresh only when the ticket ended
//! without measuring anything or the branch moved to another HEAD.
//!
//! The ticket is narrowed by the test map's filters (`verify::submit_narrowed`): the tree's land
//! measures every group whole, so a branch's gate only has to tell its own break. A red whose every
//! failed test the base already has, on files outside the branch's diff, holds the branch for the base
//! (`GateVerdict::BaseRed`, `inherited_wait`). A quarantined flake, and a red on exactly the tests the
//! branch's node declared `red_expected`, pass with a note (`GateVerdict::Inherited`).

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use serde_json::json;

use super::driver::{GateVerdict, NotMeasured, verdict_of};
use super::gate_role::{GateRole, gate_role};
use super::http::job_lock;
use super::landing::scope_caller_id;
use super::report::parse_report;
use super::retry::branch_ceiling_secs;
use super::store;
use crate::verify::exec::Executor;
use crate::verify::plan::{Kind, ScopeArg, Ticket};
use crate::verify::{Caller, GateTerms, VerifyArgs, scope_outcome};

/// The key of `Branch.extra` that holds the ticket of the branch's gate.
const KEY: &str = "gate_ticket";

/// The key of `Branch.extra` that holds the ticket of the branch's build check, same shape.
const CHECK_KEY: &str = "gate_check_ticket";

/// The key of `Branch.extra` that holds the HEAD whose test step already inherited the check's queue
/// time; a later gate of that HEAD queues as new.
const INHERITED_KEY: &str = "gate_inherited_head";

/// The key of `Branch.extra` that holds the ticket of a fix's recheck of the failed tests.
const RECHECK_KEY: &str = "gate_recheck_ticket";

/// The key of `Branch.extra` that holds `{group: [test ids]}` the branch's last red gate failed.
pub(super) const FAILED_KEY: &str = "gate_red_tests";

/// The key of `Branch.extra` that holds the HEAD the step under `key` must measure afresh.
fn afresh_key(key: &str) -> String {
    format!("{key}_afresh_head")
}

/// The ticket a branch's gate submitted, and the HEAD it measures.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Stored {
    pub ticket: i64,
    pub head: String,
}

/// What the gate needs from the outside; a fake in the tests, the verify queue in production.
pub(super) trait GateIo {
    async fn stored(&self) -> Result<Option<Stored>, String>;
    async fn remember(&self, stored: Option<Stored>) -> Result<(), String>;
    /// The ticket as it is now, `None` when it vanished.
    async fn read(&self, id: i64) -> Result<Option<Ticket>, String>;
    /// The ticket after waiting up to `wait` for it to finish.
    async fn wait(&self, id: i64, wait: Duration) -> Result<Option<Ticket>, String>;
    /// The note of a red whose every test the merge-base proof found red at the base, which passes:
    /// such a branch may land on the integration branch.
    async fn proven_at_base(&self, _ticket: &Ticket) -> Option<String> {
        None
    }
    /// The base's incident, when every failure of the red `ticket` is already red there.
    async fn inherited(&self, ticket: &Ticket) -> Option<String>;
    /// The note of a red on quarantined flakes, which passes.
    async fn quarantined(&self, _ticket: &Ticket) -> Option<String> {
        None
    }
    /// The base's tip, recorded on a held branch.
    async fn base_sha(&self) -> Option<String> {
        None
    }
    /// Submits a new scope ticket and answers its id. `force` runs units this worktree already ended
    /// at the same fingerprint.
    async fn submit(&self, force: bool) -> Result<i64, String>;
    /// The HEAD whose next submission of this step must be forced.
    async fn afresh_head(&self) -> Result<Option<String>, String>;
    async fn remember_afresh(&self, head: Option<String>) -> Result<(), String>;
    /// Remembers which tests the finished `ticket` failed (`red`) or forgets them (a green): a fix's
    /// re-gate measures those first. Nothing by default; only the production queue keeps them.
    async fn record_failures(&self, _ticket: &Ticket, _red: bool) {}
    /// The tests the branch's node declared in its report as red on purpose (`red_expected`).
    async fn red_expected(&self) -> Vec<String> {
        Vec::new()
    }
}

/// The note of the RED half of RED/GREEN: the red `ticket` failed exactly the `declared` tests, each
/// name matching a test id whole or as its `::` suffix. `None` on any other red: a declared test
/// that did not fail, a failure nobody declared, or a unit that names no failed test (a compile red).
fn red_proof(ticket: &Ticket, declared: &[String]) -> Option<String> {
    if declared.is_empty() || ticket.verdict.as_deref() != Some("failed") {
        return None;
    }
    let mut failed: Vec<&str> = Vec::new();
    for unit in &ticket.units {
        match unit.status.as_str() {
            "failed" => {
                let ids = unit.failed_tests.as_deref().filter(|ids| !ids.is_empty())?;
                failed.extend(ids.iter().map(String::as_str));
            }
            "passed" => {}
            status if status.starts_with("skipped") => {}
            _ => return None,
        }
    }
    let names = |name: &str, id: &str| {
        id.strip_suffix(name)
            .is_some_and(|head| head.is_empty() || head.ends_with("::"))
    };
    let exact = !failed.is_empty()
        && declared
            .iter()
            .all(|name| failed.iter().any(|id| names(name, id)))
        && failed
            .iter()
            .all(|id| declared.iter().any(|name| names(name, id)));
    exact.then(|| {
        format!(
            "RED proof: the gate is red on exactly the declared tests: {}",
            declared.join(", ")
        )
    })
}

/// `red_expected` of the report the node of `branch` closed with; empty when it cannot be read.
async fn declared_red(pool: &sqlx::SqlitePool, job_id: &str, branch: &str) -> Vec<String> {
    let Ok(Some(job)) = store::load(pool, job_id).await else {
        return Vec::new();
    };
    let Some(node_id) = job
        .manifest
        .branches
        .get(branch)
        .and_then(|held| held.node_id.as_deref())
    else {
        return Vec::new();
    };
    let path: Option<Option<String>> =
        sqlx::query_scalar("SELECT handoff_path FROM work_nodes WHERE id = ?")
            .bind(node_id)
            .fetch_optional(pool)
            .await
            .unwrap_or(None);
    let Some(path) = path.flatten() else {
        return Vec::new();
    };
    match tokio::fs::read_to_string(&path).await {
        Ok(text) => parse_report(&text).red_expected(),
        Err(_) => Vec::new(),
    }
}

/// The note of the RED half of RED/GREEN for a merge: the merge of branch `source` into the feature
/// branch `target` of a tree job is red (`ticket`) on exactly the tests the node holding `source`
/// declared `red_expected`. `None` for any other merge: a target that is no job's feature branch (the
/// final land into the integration branch counts the declared tests as failures), a source no job
/// holds, or a red that is not exactly the declared tests.
pub(crate) async fn merge_red_proof(
    pool: &sqlx::SqlitePool,
    source: &str,
    target: &str,
    ticket: i64,
) -> Option<String> {
    let ids: Vec<String> = sqlx::query_scalar("SELECT id FROM tree_jobs WHERE feature_branch = ?")
        .bind(target)
        .fetch_all(pool)
        .await
        .ok()?;
    for id in ids {
        let Ok(Some(job)) = store::load(pool, &id).await else {
            continue;
        };
        if !job.manifest.branches.contains_key(source) {
            continue;
        }
        let declared = declared_red(pool, &id, source).await;
        let (ticket, _) = crate::verify::read_ticket_with(pool, None, ticket, false)
            .await
            .ok()??;
        return red_proof(&ticket, &declared);
    }
    None
}

/// Whether `branch` is provably a live tree job's feature branch, which a whole gate measures
/// later, and so not the project's recorded integration branch. Any doubt or read error is `false`.
pub(crate) async fn is_intermediate_branch(
    pool: &sqlx::SqlitePool,
    project_id: &str,
    branch: &str,
) -> bool {
    let recorded: Option<String> = sqlx::query_scalar::<_, Option<String>>(
        "SELECT integration_branch FROM autopilot_state WHERE project_id = ?",
    )
    .bind(project_id)
    .fetch_optional(pool)
    .await
    .ok()
    .flatten()
    .flatten();
    if !recorded.is_some_and(|name| !name.is_empty() && name != branch) {
        return false;
    }
    sqlx::query_scalar::<_, i64>(
        "SELECT COUNT(*) FROM tree_jobs
         WHERE project_id = ? AND state != ? AND feature_branch = ?",
    )
    .bind(project_id)
    .bind(super::model::JOB_TERMINAL_STATE)
    .bind(branch)
    .fetch_one(pool)
    .await
    .is_ok_and(|live| live > 0)
}

/// The verdict of a finished ticket; a red is asked whether it is the one the branch declared, then
/// whether the base already has it.
async fn verdict_from(io: &impl GateIo, ticket: &Ticket) -> Result<GateVerdict, NotMeasured> {
    // The caller's own newer ticket replaced this one before it ran: that gate answers, so this is
    // waiting, never a counted failed attempt.
    if ticket.verdict.as_deref() == Some("superseded") {
        return Err(NotMeasured::Running(format!(
            "scope verification ticket {} was superseded by a newer request; the newer gate answers",
            ticket.ticket
        )));
    }
    let mut verdict = verdict_of(scope_outcome(ticket));
    if let Ok(GateVerdict::Red { summary }) = &mut verdict {
        // A success with a note: no fix is spent on tests that are meant to fail.
        if let Some(note) = red_proof(ticket, &io.red_expected().await) {
            io.record_failures(ticket, false).await;
            return Ok(GateVerdict::Inherited { note });
        }
        if let Some(note) = io.proven_at_base(ticket).await {
            io.record_failures(ticket, false).await;
            return Ok(GateVerdict::Inherited { note });
        }
        if let Some(note) = io.inherited(ticket).await {
            let base_sha = io.base_sha().await;
            return Ok(GateVerdict::BaseRed { note, base_sha });
        }
        if let Some(note) = io.quarantined(ticket).await {
            return Ok(GateVerdict::Inherited { note });
        }
        io.record_failures(ticket, true).await;
        // The fix run gets every failing name, also those the kept output lost.
        if let Some(list) = super::failed_list::unprinted(ticket) {
            summary.push_str(&list);
        }
    } else if let Ok(GateVerdict::Green) = verdict {
        io.record_failures(ticket, false).await;
    }
    verdict
}

/// Marks `head` to be measured afresh when its finished `ticket` left something the verify queue
/// would replay to an unforced request: a red, or a unit cut off at its time ceiling. A green clears
/// the mark; any other unmeasured end leaves it, since an earlier red would still be replayed.
async fn note_afresh(
    io: &impl GateIo,
    head: &str,
    ticket: &Ticket,
    verdict: &Result<GateVerdict, NotMeasured>,
) -> Result<(), String> {
    match verdict {
        Ok(GateVerdict::Red { .. } | GateVerdict::BaseRed { .. }) => {
            io.remember_afresh(Some(head.to_owned())).await
        }
        Ok(GateVerdict::Green | GateVerdict::NothingRan) => {
            if io.afresh_head().await?.as_deref() == Some(head) {
                io.remember_afresh(None).await?;
            }
            Ok(())
        }
        Err(NotMeasured::Failed(_)) if cut_at_ceiling(ticket) => {
            io.remember_afresh(Some(head.to_owned())).await
        }
        _ => Ok(()),
    }
}

/// Whether a unit of `ticket` ended at its time ceiling, an `errored` end the queue replays.
fn cut_at_ceiling(ticket: &Ticket) -> bool {
    ticket.units.iter().any(|unit| {
        unit.status == "errored"
            && unit
                .output_tail
                .as_deref()
                .is_some_and(|tail| tail.contains("[timed out after"))
    })
}

/// Gates one branch at `head`. `Err(Running)` means the ticket has not finished yet: it stays
/// remembered, so the next call picks it up rather than submitting another. `Err(Failed)` means a
/// ticket ended without measuring anything, and each such ticket is answered as `Failed` exactly
/// once: when the wait sees it end it is forgotten, and when a later call finds it ended it is
/// reported even though the fresh unit that replaces it is still running.
pub(super) async fn gate_at_head(
    io: &impl GateIo,
    head: &str,
    wait: Duration,
) -> Result<GateVerdict, NotMeasured> {
    let mut id = None;
    // Why a remembered ticket ended without measuring after the last wait gave up.
    let mut ended = None;
    if let Some(stored) = io.stored().await?
        && stored.head == head
    {
        match io.read(stored.ticket).await? {
            Some(ticket) if !ticket.done => id = Some(stored.ticket),
            Some(ticket) => {
                let verdict = verdict_from(io, &ticket).await;
                note_afresh(io, head, &ticket, &verdict).await?;
                match verdict {
                    Ok(verdict) => {
                        if matches!(
                            verdict,
                            GateVerdict::Red { .. } | GateVerdict::BaseRed { .. }
                        ) {
                            io.remember(None).await?;
                        }
                        return Ok(verdict);
                    }
                    // It ended without measuring: only now is a fresh unit allowed.
                    Err(not_measured) => ended = Some(not_measured),
                }
            }
            // Vanished (the queue lost it): it too measured nothing, so it counts once.
            None => {
                ended = Some(NotMeasured::Failed(format!(
                    "scope verification ticket {} vanished",
                    stored.ticket
                )));
            }
        }
    }
    let id = match id {
        Some(id) => id,
        None => {
            let force = io.afresh_head().await?.as_deref() == Some(head);
            let id = io.submit(force).await?;
            io.remember(Some(Stored {
                ticket: id,
                head: head.to_owned(),
            }))
            .await?;
            id
        }
    };
    let Some(ticket) = io.wait(id, wait).await? else {
        io.remember(None).await?;
        return Err(NotMeasured::Failed(format!(
            "scope verification ticket {id} vanished"
        )));
    };
    if !ticket.done {
        if let Some(reason) = ended {
            let fresh = |reason: String| format!("{reason}; a fresh unit (ticket {id}) is running");
            // A superseded ticket was waiting, not failing: it spends no attempt.
            return Err(match reason {
                NotMeasured::Failed(reason) => NotMeasured::Failed(fresh(reason)),
                NotMeasured::Running(reason) => NotMeasured::Running(fresh(reason)),
            });
        }
        return Err(NotMeasured::Running(format!(
            "scope verification ticket {id} is still running ({} of {} units queued); a later tick reads it",
            ticket.progress.queued, ticket.progress.total
        )));
    }
    let verdict = verdict_from(io, &ticket).await;
    // Before the ticket is forgotten: a stop in between must not lose the mark.
    note_afresh(io, head, &ticket, &verdict).await?;
    if matches!(
        verdict,
        Err(_) | Ok(GateVerdict::Red { .. } | GateVerdict::BaseRed { .. })
    ) {
        // Answered now, so a later call must not find it and report it again. A red is forgotten
        // too: a re-gate of the same HEAD (after a decision answer, a rescue or a load backoff)
        // measures afresh instead of re-reading a verdict that may have been the machine's.
        io.remember(None).await?;
    }
    verdict
}

/// A fix's re-gate in three steps: the build, then only the tests that failed in the
/// previous gate (`recheck`), then the scope's tests (`test`) once those pass. A recheck that ran
/// nothing (no recorded failure it can name) goes straight on to the scope's tests.
pub(super) async fn gate_rechecked_then_tested(
    check: &impl GateIo,
    recheck: &impl GateIo,
    test: &impl GateIo,
    head: &str,
    wait: Duration,
) -> Result<GateVerdict, NotMeasured> {
    match gate_unless_stale(check, head, wait).await? {
        GateVerdict::Green | GateVerdict::NothingRan => {}
        red => return Ok(red),
    }
    match gate_unless_stale(recheck, head, wait).await? {
        GateVerdict::Green | GateVerdict::NothingRan => gate_unless_stale(test, head, wait).await,
        red => Ok(red),
    }
}

/// Gates a branch's HEAD in two steps: its build (`check`, the groups' clippy over all targets)
/// first, its tests only once that is not red. Leaves may not run cargo, so a build break is
/// caught here as a red carrying the compiler's output, before any test unit is spent.
/// A `NothingRan` check (no group selected) goes on to the tests.
pub(super) async fn gate_compiled_then_tested(
    check: &impl GateIo,
    test: &impl GateIo,
    head: &str,
    wait: Duration,
) -> Result<GateVerdict, NotMeasured> {
    match gate_unless_stale(check, head, wait).await? {
        GateVerdict::Green | GateVerdict::NothingRan => gate_unless_stale(test, head, wait).await,
        red => Ok(red),
    }
}

/// Gates a branch's HEAD in its one step: the build check would run the very command of the tests.
pub(super) async fn gate_tested(
    test: &impl GateIo,
    head: &str,
    wait: Duration,
) -> Result<GateVerdict, NotMeasured> {
    gate_unless_stale(test, head, wait).await
}

/// Whether the check step of `worktree` would repeat the test step. Without a test map both run the
/// project's `gate_command` whole (`verify::plan`), so a green check only doubles the wait: the
/// tests run the same command, and a red there says what a red check would have said. The test step
/// is the one kept because it is the one that counts as evidence. A map that cannot be used is not
/// an absent one: its error still comes from the check.
pub(super) async fn check_repeats_tests(worktree: &str) -> bool {
    let worktree = std::path::PathBuf::from(worktree);
    tokio::task::spawn_blocking(move || {
        matches!(
            crate::tests_map::load(&worktree),
            crate::tests_map::MapState::Absent
        )
    })
    .await
    .unwrap_or(false)
}

/// `gate_at_head`, but a verdict whose step has since moved to another HEAD is discarded. A later
/// gate may have moved the branch while this one waited; its ticket is then the one remembered, and
/// this verdict describes a tree that is gone. Discarded as "still running" (logged by the caller,
/// no state change, nothing counted): the newer gate answers.
async fn gate_unless_stale(
    io: &impl GateIo,
    head: &str,
    wait: Duration,
) -> Result<GateVerdict, NotMeasured> {
    let verdict = gate_at_head(io, head, wait).await?;
    // A red or failed verdict forgets its ticket, so an absent one is not "another HEAD".
    let stored = io.stored().await?;
    if is_stale(stored.as_ref(), head) {
        return Err(NotMeasured::Running(format!(
            "the verdict measured HEAD {head}, but the branch's gate has since moved to {}; discarded",
            stored.map(|s| s.head).unwrap_or_default()
        )));
    }
    Ok(verdict)
}

/// Whether a verdict measured at `head` is stale against the remembered ticket: one is remembered,
/// and for another HEAD. No ticket remembered (forgotten after a red or a failure) means nothing
/// newer is known.
fn is_stale(stored: Option<&Stored>, head: &str) -> bool {
    stored.is_some_and(|stored| stored.head != head)
}

struct VerifyIo<'a> {
    /// The key of `Branch.extra` that holds this step's ticket.
    key: &'static str,
    /// `Kind::Check` for the build step, `Kind::Test` for the tests.
    kind: Kind,
    /// The test step of a fix's re-gate that runs only the tests that failed before.
    recheck: bool,
    executor: &'a Arc<Executor>,
    pool: &'a sqlx::SqlitePool,
    job_id: &'a str,
    branch: &'a str,
    worktree: &'a str,
    /// The HEAD this gate measures.
    head: &'a str,
    /// An area's gate: every selected group runs whole, no `filters`.
    whole: bool,
}

/// Whether a role's tickets measure every selected group whole. Only the area's gate does: it runs
/// once over the merged leaves, which were gated lightly.
fn runs_whole(role: GateRole) -> bool {
    role == GateRole::AreaFull
}

/// The queue time the test step inherits from the build check: the check's oldest unit, only when
/// the check measured the same `head` and that head has not inherited it already (`inherited`).
pub(super) fn inherit_since(
    stored: Option<&Stored>,
    inherited: Option<&str>,
    head: &str,
    oldest: Option<i64>,
) -> Option<i64> {
    if inherited == Some(head) {
        return None;
    }
    stored.filter(|stored| stored.head == head).and(oldest)
}

impl VerifyIo<'_> {
    /// Record that this head's test step inherited the check's queue time, so a later gate of the
    /// same head queues as new.
    async fn mark_inherited(&self) {
        let lock = job_lock(self.job_id);
        let _guard = lock.lock().await;
        let result = match store::load(self.pool, self.job_id).await {
            Ok(Some(mut job)) => match job.manifest.branches.get_mut(self.branch) {
                Some(held) => {
                    held.extra
                        .insert(INHERITED_KEY.to_owned(), json!(self.head));
                    store::update(self.pool, &job)
                        .await
                        .map_err(|e| e.to_string())
                }
                None => return,
            },
            Ok(None) => return,
            Err(error) => Err(error.to_string()),
        };
        if let Err(error) = result {
            tracing::warn!(%error, job = self.job_id, branch = self.branch, "gate: cannot record the inherited head");
        }
    }

    /// The queue terms of this branch's next ticket: a branch in `fixing` re-gates a fix,
    /// which the queue serves before a new branch's gate; one whose last gate hit the unit time
    /// ceiling is measured again with a ceiling sized to its scope. A branch that cannot be read
    /// gets the defaults.
    async fn terms(&self) -> GateTerms {
        let Ok(Some(job)) = store::load(self.pool, self.job_id).await else {
            return GateTerms::default();
        };
        let Some(held) = job.manifest.branches.get(self.branch) else {
            return GateTerms::default();
        };
        let queued_since_ms = if self.kind == Kind::Test && !self.recheck {
            let check = held.extra.get(CHECK_KEY).and_then(|value| {
                Some(Stored {
                    ticket: value.get("ticket")?.as_i64()?,
                    head: value.get("head")?.as_str()?.to_owned(),
                })
            });
            let oldest = match &check {
                Some(check) => crate::verify::runs::ticket_queued_since(self.pool, check.ticket)
                    .await
                    .unwrap_or_else(|error| {
                        tracing::warn!(%error, job = self.job_id, branch = self.branch, "gate: cannot read the check ticket's queue time");
                        None
                    }),
                None => None,
            };
            let inherited = held.extra.get(INHERITED_KEY).and_then(|v| v.as_str());
            let since = inherit_since(check.as_ref(), inherited, self.head, oldest);
            if since.is_some() {
                self.mark_inherited().await;
            }
            since
        } else {
            None
        };
        GateTerms {
            queued_since_ms,
            fix: held.state == "fixing",
            unit_timeout_secs: branch_ceiling_secs(
                &held.extra,
                self.executor.unit_timeout_seconds(),
            ),
            recheck: self
                .recheck
                .then(|| held.extra.get(FAILED_KEY).map(failures_from_extra))
                .flatten(),
        }
    }
}

/// The base a leaf's gate diffs from, given the fork point of `HEAD` on the feature branch and the
/// leaf's `HEAD`: the fork point when it is a commit id and differs from `HEAD`. One equal to
/// `HEAD` means the leaf has no work of its own over the feature branch (or stands on it), and an
/// empty diff would run nothing, so that case keeps the default resolution.
pub(super) fn leaf_base(merge_base: &str, head: &str) -> Option<String> {
    well_formed_base(merge_base).filter(|base| base != head.trim())
}

/// The commit `worktree`'s `HEAD` diffs from against `feature`: the newest commit of its history a
/// squash landing already covers, otherwise the merge base. `None` on any doubt.
async fn fork_point(worktree: &str, feature: &str) -> Option<String> {
    // The name reaches git's argv: never let it read as an option.
    if feature.starts_with('-') {
        return None;
    }
    let deadline = std::time::Instant::now() + crate::execution::git_exec::OPERATION_TIMEOUT;
    crate::execution::git_exec::landed_base(Path::new(worktree), "HEAD", feature, deadline)
        .await
        .ok()
}

impl VerifyIo<'_> {
    /// The fork point of this leaf from its tree's feature branch, for `base`; `None` on any doubt.
    async fn parent_base(&self) -> Option<String> {
        let job = store::load(self.pool, self.job_id).await.ok()??;
        let found = fork_point(self.worktree, &job.manifest.feature_branch).await?;
        leaf_base(&found, self.head)
    }

    /// The files the branch changed against its tree's feature branch (repo-relative, `/`-separated);
    /// `None` when git cannot say, so the red stays the branch's own.
    async fn branch_diff(&self) -> Option<std::collections::BTreeSet<String>> {
        let job = store::load(self.pool, self.job_id).await.ok()??;
        let base = fork_point(self.worktree, &job.manifest.feature_branch).await?;
        let names = super::driver::git(self.worktree, &["diff", "--name-only", &base, "HEAD"])
            .await
            .ok()?;
        Some(
            names
                .lines()
                .map(|line| line.trim().replace('\\', "/"))
                .filter(|line| !line.is_empty())
                .collect(),
        )
    }
}

/// `sha` trimmed, when it is a commit id the verify queue accepts as an explicit base.
fn well_formed_base(sha: &str) -> Option<String> {
    let sha = sha.trim();
    ((7..=40).contains(&sha.len()) && sha.chars().all(|c| c.is_ascii_hexdigit()))
        .then(|| sha.to_owned())
}

/// The request of a leaf's gate: a scope run against `base` (its parent), narrowed by the groups'
/// `filters` through `submit_narrowed_with`. Only the leaf gate is built here; the root's final
/// gate and the land to the master keep measuring every group whole.
fn leaf_gate_args(kind: Kind, worktree: &str, base: Option<String>, force: bool) -> VerifyArgs {
    VerifyArgs {
        kind,
        scope: ScopeArg::Scope,
        worktree: Some(worktree.to_owned()),
        files: None,
        base,
        wait: false,
        cover: false,
        task_id: None,
        groups: None,
        force,
    }
}

impl GateIo for VerifyIo<'_> {
    async fn red_expected(&self) -> Vec<String> {
        // Only the whole test step proves it: passing a build check or a fix's recheck of a few
        // tests would skip the step that measures the rest.
        if self.kind != Kind::Test || self.recheck {
            return Vec::new();
        }
        declared_red(self.pool, self.job_id, self.branch).await
    }

    async fn record_failures(&self, ticket: &Ticket, red: bool) {
        if self.kind != Kind::Test {
            return;
        }
        let failed = if red {
            failed_tests_of(ticket)
        } else if self.recheck {
            // A green recheck says the fixed tests pass, not that the branch is green: the record
            // stays for the scope gate that follows, which replaces or clears it.
            return;
        } else {
            Vec::new()
        };
        let lock = job_lock(self.job_id);
        let _guard = lock.lock().await;
        let Ok(Some(mut job)) = store::load(self.pool, self.job_id).await else {
            return;
        };
        let Some(held) = job.manifest.branches.get_mut(self.branch) else {
            return;
        };
        if failed.is_empty() {
            if held.extra.remove(FAILED_KEY).is_none() {
                return;
            }
        } else {
            let map: serde_json::Map<String, serde_json::Value> = failed
                .into_iter()
                .map(|(group, ids)| (group, json!(ids)))
                .collect();
            held.extra
                .insert(FAILED_KEY.to_owned(), serde_json::Value::Object(map));
        }
        if let Err(error) = store::update(self.pool, &job).await {
            tracing::warn!(%error, job = self.job_id, branch = self.branch, "gate: cannot record the failed tests");
        }
    }

    async fn stored(&self) -> Result<Option<Stored>, String> {
        let job = store::load(self.pool, self.job_id)
            .await
            .map_err(|e| e.to_string())?;
        Ok(job
            .and_then(|job| {
                job.manifest
                    .branches
                    .get(self.branch)?
                    .extra
                    .get(self.key)
                    .cloned()
            })
            .and_then(|value| {
                Some(Stored {
                    ticket: value.get("ticket")?.as_i64()?,
                    head: value.get("head")?.as_str()?.to_owned(),
                })
            }))
    }

    async fn remember(&self, stored: Option<Stored>) -> Result<(), String> {
        let lock = job_lock(self.job_id);
        let _guard = lock.lock().await;
        let Some(mut job) = store::load(self.pool, self.job_id)
            .await
            .map_err(|e| e.to_string())?
        else {
            return Ok(());
        };
        let Some(held) = job.manifest.branches.get_mut(self.branch) else {
            return Ok(());
        };
        match stored {
            Some(stored) => {
                held.extra.insert(
                    self.key.to_owned(),
                    json!({ "ticket": stored.ticket, "head": stored.head }),
                );
            }
            None => {
                held.extra.remove(self.key);
            }
        }
        store::update(self.pool, &job)
            .await
            .map_err(|e| e.to_string())
    }

    async fn read(&self, id: i64) -> Result<Option<Ticket>, String> {
        crate::verify::read_ticket(self.pool, id)
            .await
            .map(|read| read.map(|(ticket, _)| ticket))
            .map_err(|e| e.to_string())
    }

    async fn wait(&self, id: i64, wait: Duration) -> Result<Option<Ticket>, String> {
        // Waiting on the ticket needs no gate turn: other branches submit meanwhile.
        super::gate_queue::off_turn(crate::verify::wait_ticket(self.pool, id, wait))
            .await
            .map(|read| read.map(|(ticket, _)| ticket))
            .map_err(|e| e.to_string())
    }

    async fn proven_at_base(&self, ticket: &Ticket) -> Option<String> {
        crate::verify::merge_base_proof::all_red_proven_inherited(self.pool, ticket.ticket)
            .await
            .inspect_err(
                |error| tracing::warn!(%error, "tree gate: cannot read the merge-base proof"),
            )
            .unwrap_or(false)
            .then(|| "every red is inherited, proven at the merge-base".to_owned())
    }

    async fn inherited(&self, ticket: &Ticket) -> Option<String> {
        let diff = self.branch_diff().await;
        if super::inherited_wait::own_red(ticket, diff.as_ref()) {
            return None;
        }
        if let Some(note) =
            crate::verify::inherit::master_red_note(self.pool, ticket, chrono::Utc::now()).await
        {
            return Some(note);
        }
        super::gate_preexisting::preexisting_note(ticket, &diff?)
    }

    async fn quarantined(&self, ticket: &Ticket) -> Option<String> {
        crate::verify::inherit::quarantined_red(self.pool, ticket, chrono::Utc::now()).await
    }

    async fn base_sha(&self) -> Option<String> {
        let job = store::load(self.pool, self.job_id).await.ok()??;
        super::driver::git(self.worktree, &["rev-parse", &job.manifest.feature_branch])
            .await
            .ok()
            .map(|sha| sha.trim().to_owned())
    }

    async fn afresh_head(&self) -> Result<Option<String>, String> {
        let job = store::load(self.pool, self.job_id)
            .await
            .map_err(|e| e.to_string())?;
        Ok(job.and_then(|job| {
            let held = job.manifest.branches.get(self.branch)?;
            let head = held.extra.get(&afresh_key(self.key))?;
            head.as_str().map(str::to_owned)
        }))
    }

    async fn remember_afresh(&self, head: Option<String>) -> Result<(), String> {
        let lock = job_lock(self.job_id);
        let _guard = lock.lock().await;
        let Some(mut job) = store::load(self.pool, self.job_id)
            .await
            .map_err(|e| e.to_string())?
        else {
            return Ok(());
        };
        let Some(held) = job.manifest.branches.get_mut(self.branch) else {
            return Ok(());
        };
        match head {
            Some(head) => {
                held.extra.insert(afresh_key(self.key), json!(head));
            }
            None => {
                held.extra.remove(&afresh_key(self.key));
            }
        }
        store::update(self.pool, &job)
            .await
            .map_err(|e| e.to_string())
    }

    async fn submit(&self, force: bool) -> Result<i64, String> {
        super::gate_queue::retake_turn().await;
        // The leaf's own diff: against the fork point from its tree's feature branch, not against
        // master, so sibling leaves already merged do not widen the selection. `None` when git
        // cannot say.
        let base = self.parent_base().await;
        let args = leaf_gate_args(self.kind, self.worktree, base, force);
        let caller = Caller::Job(scope_caller_id(self.job_id));
        let submitted = if self.whole {
            // `submit` applies no `filters`; it takes the default queue terms.
            crate::verify::submit(self.executor, caller, &args).await
        } else {
            let terms = self.terms().await;
            crate::verify::submit_narrowed_with(self.executor, caller, &args, terms).await
        };
        submitted.map_err(|e| e.message().to_owned())
    }
}

/// The HEAD of the worktree, after its uncommitted work is checkpointed (a node leaves it so).
async fn head_of(
    worktree: &str,
    ctx: &crate::execution::worktree::CheckpointContext,
) -> Result<String, String> {
    crate::execution::worktree::checkpoint_for(Path::new(worktree), ctx)
        .await
        .map_err(|e| e.to_string())?;
    let output = tokio::process::Command::new("git")
        // A repo-local `core.fsmonitor` would run a command on any call that reads the index.
        .args(["-c", "core.fsmonitor="])
        .arg("-C")
        .arg(worktree)
        .args(["rev-parse", "HEAD"])
        .stdin(std::process::Stdio::null())
        .kill_on_drop(true)
        .output()
        .await
        .map_err(|e| format!("git rev-parse HEAD: {e}"))?;
    if !output.status.success() {
        return Err(format!(
            "git rev-parse HEAD failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_owned())
}

/// Gates `branch` of `job_id` over `worktree` through the verify queue, deduplicated per HEAD.
pub(super) async fn gate_branch(
    executor: &Arc<Executor>,
    pool: &sqlx::SqlitePool,
    job_id: &str,
    branch: &str,
    worktree: &str,
    wait: Duration,
    ctx: &crate::execution::worktree::CheckpointContext,
) -> Result<GateVerdict, NotMeasured> {
    // A re-gate launches no node, so a link the worktree lacks is restored here.
    let mut role = GateRole::Default;
    if let Ok(Some(job)) = store::load(pool, job_id).await {
        super::worktree_heal::restore_links(&job.manifest.project_root, Path::new(worktree)).await;
        role = gate_role(&job.manifest, branch);
    }
    super::planned_routes::write(pool, job_id, branch, worktree).await;
    let head = head_of(worktree, ctx).await?;
    // A unique key the integration branch already uses cannot pass: answer it as a red the branch's
    // fix run renames, instead of queueing a test run that fails on every DB test.
    if let Some(summary) = super::key_precheck::refusal(pool, job_id, worktree).await {
        return Ok(GateVerdict::Red { summary });
    }
    let io = |key, kind, recheck| VerifyIo {
        key,
        kind,
        recheck,
        executor,
        pool,
        job_id,
        branch,
        worktree,
        head: &head,
        whole: runs_whole(role),
    };
    // Nothing to recheck either: with no map a failed test has no group to be narrowed to.
    if check_repeats_tests(worktree).await {
        return gate_tested(&io(KEY, Kind::Test, false), &head, wait).await;
    }
    let refix = recorded_failures(pool, job_id, branch, true)
        .await
        .is_some();
    gate_steps(
        role,
        refix,
        &io(CHECK_KEY, Kind::Check, false),
        &io(RECHECK_KEY, Kind::Test, true),
        &io(KEY, Kind::Test, false),
        &head,
        wait,
    )
    .await
}

/// The steps a role's gate takes. A light leaf submits the test unit alone, on a first gate and on
/// a fix's re-gate alike: that unit compiles what the diff touches before it tests, so a build break
/// still comes back as a red with the compiler's output.
async fn gate_steps(
    role: GateRole,
    refix: bool,
    check: &impl GateIo,
    recheck: &impl GateIo,
    test: &impl GateIo,
    head: &str,
    wait: Duration,
) -> Result<GateVerdict, NotMeasured> {
    if role == GateRole::LightLeaf {
        return gate_unless_stale(test, head, wait).await;
    }
    // An area skips the recheck of the failed tests: its one test ticket is the whole suite.
    if refix && !runs_whole(role) {
        return gate_rechecked_then_tested(check, recheck, test, head, wait).await;
    }
    gate_compiled_then_tested(check, test, head, wait).await
}

/// The tests that failed in the branch's last red gate, per group, when the branch is in `fixing`
/// (`only_fixing`) or whatever its state; `None` when none were recorded or the branch is gone.
async fn recorded_failures(
    pool: &sqlx::SqlitePool,
    job_id: &str,
    branch: &str,
    only_fixing: bool,
) -> Option<Vec<(String, Vec<String>)>> {
    let job = store::load(pool, job_id).await.ok()??;
    let held = job.manifest.branches.get(branch)?;
    if only_fixing && held.state != "fixing" {
        return None;
    }
    let failures = failures_from_extra(held.extra.get(FAILED_KEY)?);
    (!failures.is_empty()).then_some(failures)
}

/// `{group: [test ids]}` back into pairs; anything malformed is dropped.
pub(super) fn failures_from_extra(value: &serde_json::Value) -> Vec<(String, Vec<String>)> {
    let Some(map) = value.as_object() else {
        return Vec::new();
    };
    map.iter()
        .filter_map(|(group, ids)| {
            let ids: Vec<String> = ids
                .as_array()?
                .iter()
                .filter_map(|id| id.as_str().map(str::to_owned))
                .collect();
            (!ids.is_empty()).then(|| (group.clone(), ids))
        })
        .collect()
}

/// The failed tests of a finished red ticket, per group: its own failed units that carry test ids
/// and do not belong to an incident (an inherited red is not the branch's to re-measure).
pub(super) fn failed_tests_of(ticket: &Ticket) -> Vec<(String, Vec<String>)> {
    let mut out: Vec<(String, Vec<String>)> = Vec::new();
    for unit in &ticket.units {
        if unit.status != "failed" || unit.inherited.is_some() {
            continue;
        }
        let (Some(group), Some(ids)) = (&unit.group, &unit.failed_tests) else {
            continue;
        };
        if ids.is_empty() {
            continue;
        }
        match out.iter_mut().find(|(name, _)| name == group) {
            Some((_, held)) => held.extend(ids.iter().cloned()),
            None => out.push((group.clone(), ids.clone())),
        }
    }
    for (_, ids) in &mut out {
        ids.sort();
        ids.dedup();
    }
    out
}

/// How much of a failing unit's `output_tail` the status view carries.
const FAIL_TAIL_CHARS: usize = 400;

/// The `Branch.extra` keys that hold a verify ticket a branch's gate waits on.
pub(super) const TICKET_KEYS: [&str; 3] = [KEY, CHECK_KEY, RECHECK_KEY];

/// One gate ticket as `tree_status` shows it: its id, whether it is done, each unit's status, how
/// many units still queue (the queue position is not stored, this is the cheap stand-in) and the
/// head of the last failing unit's output.
pub(super) fn describe_ticket(key: &str, ticket: &Ticket) -> serde_json::Value {
    let failing = ticket
        .units
        .iter()
        .rev()
        .find(|unit| matches!(unit.status.as_str(), "failed" | "errored" | "infra"));
    let tail = failing
        .and_then(|unit| unit.output_tail.as_deref())
        .map(|text| {
            let text = text.trim();
            let start = text
                .char_indices()
                .rev()
                .nth(FAIL_TAIL_CHARS)
                .map_or(0, |(at, _)| at);
            text[start..].to_owned()
        });
    json!({
        "key": key,
        "ticket": ticket.ticket,
        "done": ticket.done,
        "verdict": ticket.verdict,
        "units": ticket.units.iter().map(|unit| json!({
            "group": unit.group,
            "status": unit.status,
            "exit_code": unit.exit_code,
        })).collect::<Vec<_>>(),
        "units_queued": ticket.progress.queued,
        "units_running": ticket.progress.running,
        "last_failing_output_tail": tail,
        "waiting_on_verify": !ticket.done,
    })
}

/// A string that changes exactly when a ticket moves: a unit starts, passes or fails, or it ends.
pub(super) fn progress_signature(view: &serde_json::Value) -> String {
    format!("{}:{}:{}", view["ticket"], view["done"], view["units"])
}

/// When `ticket` last moved: the latest of its submission and its units' starts and ends. All are
/// UTC RFC 3339 text, which sorts by time.
async fn last_progress_at(
    pool: &sqlx::SqlitePool,
    ticket: &Ticket,
) -> sqlx::Result<Option<String>> {
    let runs: Vec<i64> = ticket.units.iter().filter_map(|unit| unit.run_id).collect();
    sqlx::query_scalar(
        "SELECT MAX(at) FROM ( \
           SELECT created_at AS at FROM verify_requests WHERE id = ?1 \
           UNION ALL SELECT started_at FROM verify_runs \
             WHERE id IN (SELECT value FROM json_each(?2)) \
           UNION ALL SELECT finished_at FROM verify_runs \
             WHERE id IN (SELECT value FROM json_each(?2)))",
    )
    .bind(ticket.ticket)
    .bind(json!(runs).to_string())
    .fetch_one(pool)
    .await
}

/// The gate tickets a branch in play holds, read-only (`classify: false`), as [`describe_ticket`]
/// plus `last_progress_at`. Unfinished tickets come first, so a size-bounded view cuts them last.
pub(super) async fn branch_progress(
    pool: &sqlx::SqlitePool,
    branch: &super::model::Branch,
) -> Result<Vec<serde_json::Value>, String> {
    let mut out = Vec::new();
    for key in TICKET_KEYS {
        let Some(id) = branch
            .extra
            .get(key)
            .and_then(|held| held.get("ticket"))
            .and_then(serde_json::Value::as_i64)
        else {
            continue;
        };
        let read = crate::verify::read_ticket_with(pool, None, id, false)
            .await
            .map_err(|e| e.to_string())?;
        if let Some((ticket, _)) = read {
            let mut view = describe_ticket(key, &ticket);
            view["last_progress_at"] = json!(
                last_progress_at(pool, &ticket)
                    .await
                    .map_err(|e| e.to_string())?
            );
            out.push(view);
        }
    }
    out.sort_by_key(|view| view["done"] == json!(true));
    Ok(out)
}

/// The ticket keys of `branch` whose ticket the verify queue no longer knows (`no ticket N`). Such a
/// ticket can never finish, so the branch waits on nothing; [`forget_tickets`] frees its gate.
pub(super) async fn orphaned_keys(
    pool: &sqlx::SqlitePool,
    branch: &super::model::Branch,
) -> Result<Vec<&'static str>, String> {
    let mut out = Vec::new();
    for key in TICKET_KEYS {
        let Some(id) = branch
            .extra
            .get(key)
            .and_then(|held| held.get("ticket"))
            .and_then(serde_json::Value::as_i64)
        else {
            continue;
        };
        let read = crate::verify::read_ticket_with(pool, None, id, false)
            .await
            .map_err(|e| e.to_string())?;
        if read.is_none() {
            out.push(key);
        }
    }
    Ok(out)
}

/// Forgets the remembered tickets under `keys` (and the stale progress view), so the branch's next
/// gate submits afresh. Answers whether anything was removed.
pub(super) fn forget_tickets(branch: &mut super::model::Branch, keys: &[&str]) -> bool {
    let mut removed = false;
    for key in keys {
        removed |= branch.extra.remove(*key).is_some();
    }
    if removed {
        branch.extra.remove(super::stalled::GATE_VIEW_KEY);
    }
    removed
}

#[cfg(test)]
mod orphan_tests {
    use super::*;
    use crate::tree_job::model::Branch;

    #[test]
    fn forgetting_an_orphaned_ticket_clears_it_and_its_waiting_view() {
        let mut branch = Branch::new("b", &[], "l", None);
        branch
            .extra
            .insert(CHECK_KEY.to_owned(), json!({ "ticket": 683, "head": "h1" }));
        branch.extra.insert(
            super::super::stalled::GATE_VIEW_KEY.to_owned(),
            json!([{ "waiting_on_verify": true }]),
        );
        assert!(forget_tickets(&mut branch, &[CHECK_KEY]));
        assert!(!branch.extra.contains_key(CHECK_KEY));
        assert!(
            !branch
                .extra
                .contains_key(super::super::stalled::GATE_VIEW_KEY)
        );
        assert!(!forget_tickets(&mut branch, &[CHECK_KEY]));
    }
}

#[cfg(test)]
mod red_proof_tests {
    use super::*;
    use crate::verify::plan::{Progress, UnitReport};

    /// A finished red ticket whose one unit failed `ids` (`None`: a compile red names none).
    fn red(ids: Option<&[&str]>) -> Ticket {
        Ticket {
            ticket: 9,
            done: true,
            verdict: Some("failed".into()),
            project_id: "p".into(),
            worktree: "w".into(),
            kind: "test".into(),
            scope: "scope".into(),
            base: None,
            note: None,
            unclaimed: vec![],
            progress: Progress {
                total: 1,
                finished: 1,
                queued: 0,
                running: vec![],
            },
            units: vec![UnitReport {
                group: Some("core".into()),
                argv: vec![],
                why: String::new(),
                status: "failed".into(),
                duration_ms: None,
                exit_code: Some(101),
                output_tail: Some("test a::tests::one ... FAILED".into()),
                skipped_reason: None,
                run_id: None,
                cached_from: None,
                already_failing: None,
                failed_tests: ids.map(|ids| ids.iter().map(|id| (*id).to_owned()).collect()),
                failed_files: vec![],
                inherited: None,
                pending: None,
                not_inherited: None,
            }],
            inherited_task_ids: vec![],
        }
    }

    struct Declares(Vec<String>);

    impl GateIo for Declares {
        async fn stored(&self) -> Result<Option<Stored>, String> {
            Ok(None)
        }
        async fn remember(&self, _stored: Option<Stored>) -> Result<(), String> {
            Ok(())
        }
        async fn read(&self, _id: i64) -> Result<Option<Ticket>, String> {
            Ok(None)
        }
        async fn wait(&self, _id: i64, _wait: Duration) -> Result<Option<Ticket>, String> {
            Ok(None)
        }
        async fn inherited(&self, _ticket: &Ticket) -> Option<String> {
            None
        }
        async fn submit(&self, _force: bool) -> Result<i64, String> {
            Ok(1)
        }
        async fn afresh_head(&self) -> Result<Option<String>, String> {
            Ok(None)
        }
        async fn remember_afresh(&self, _head: Option<String>) -> Result<(), String> {
            Ok(())
        }
        async fn red_expected(&self) -> Vec<String> {
            self.0.clone()
        }
        /// The name `proven-at-base` stands for a finished merge-base proof of every red.
        async fn proven_at_base(&self, _ticket: &Ticket) -> Option<String> {
            let proven = self.0.iter().any(|name| name == "proven-at-base");
            proven.then(|| "proven".to_owned())
        }
    }

    async fn verdict(declared: &[&str], ticket: &Ticket) -> Result<GateVerdict, NotMeasured> {
        let io = Declares(declared.iter().map(|name| (*name).to_owned()).collect());
        verdict_from(&io, ticket).await
    }

    /// A step that records that it was submitted and ends with no ticket to read.
    struct Step<'a>(&'static str, &'a std::sync::Mutex<Vec<&'static str>>);

    impl GateIo for Step<'_> {
        async fn stored(&self) -> Result<Option<Stored>, String> {
            Ok(None)
        }
        async fn remember(&self, _stored: Option<Stored>) -> Result<(), String> {
            Ok(())
        }
        async fn read(&self, _id: i64) -> Result<Option<Ticket>, String> {
            Ok(None)
        }
        async fn wait(&self, _id: i64, _wait: Duration) -> Result<Option<Ticket>, String> {
            Ok(None)
        }
        async fn inherited(&self, _ticket: &Ticket) -> Option<String> {
            None
        }
        async fn submit(&self, _force: bool) -> Result<i64, String> {
            self.1.lock().expect("log").push(self.0);
            Err("stop here".to_owned())
        }
        async fn afresh_head(&self) -> Result<Option<String>, String> {
            Ok(None)
        }
        async fn remember_afresh(&self, _head: Option<String>) -> Result<(), String> {
            Ok(())
        }
        async fn red_expected(&self) -> Vec<String> {
            Vec::new()
        }
        async fn proven_at_base(&self, _ticket: &Ticket) -> Option<String> {
            None
        }
    }

    /// A step whose ticket ends green at once; it logs `(kind, whole)` of every submission.
    struct Queue<'a> {
        kind: &'static str,
        whole: bool,
        log: &'a std::sync::Mutex<Vec<(&'static str, bool)>>,
        stored: std::sync::Mutex<Option<Stored>>,
    }

    impl GateIo for Queue<'_> {
        async fn stored(&self) -> Result<Option<Stored>, String> {
            Ok(self.stored.lock().expect("stored").clone())
        }
        async fn remember(&self, stored: Option<Stored>) -> Result<(), String> {
            *self.stored.lock().expect("stored") = stored;
            Ok(())
        }
        async fn read(&self, _id: i64) -> Result<Option<Ticket>, String> {
            Ok(Some(green()))
        }
        async fn wait(&self, _id: i64, _wait: Duration) -> Result<Option<Ticket>, String> {
            Ok(Some(green()))
        }
        async fn inherited(&self, _ticket: &Ticket) -> Option<String> {
            None
        }
        async fn submit(&self, _force: bool) -> Result<i64, String> {
            self.log.lock().expect("log").push((self.kind, self.whole));
            Ok(9)
        }
        async fn afresh_head(&self) -> Result<Option<String>, String> {
            Ok(None)
        }
        async fn remember_afresh(&self, _head: Option<String>) -> Result<(), String> {
            Ok(())
        }
    }

    fn green() -> Ticket {
        let mut ticket = red(None);
        ticket.verdict = Some("passed".into());
        ticket.units[0].status = "passed".into();
        ticket.units[0].exit_code = Some(0);
        ticket
    }

    #[tokio::test]
    async fn a_four_leaf_area_submits_the_full_suite_exactly_once() {
        let log = std::sync::Mutex::new(Vec::new());
        let step = |kind, role| Queue {
            kind,
            whole: runs_whole(role),
            log: &log,
            stored: std::sync::Mutex::new(None),
        };
        let mut roles = vec![GateRole::LightLeaf; 4];
        roles.push(GateRole::AreaFull);
        for role in roles {
            let (check, recheck, test) = (
                step("check", role),
                step("recheck", role),
                step("test", role),
            );
            // Gated twice at one head: the second pass reads the remembered tickets.
            for _ in 0..2 {
                let found =
                    gate_steps(role, false, &check, &recheck, &test, "head", Duration::ZERO).await;
                assert!(matches!(found, Ok(GateVerdict::Green)), "{found:?}");
            }
        }
        let log = log.lock().expect("log");
        let full = log.iter().filter(|(kind, whole)| *kind == "test" && *whole);
        assert_eq!(full.count(), 1, "{log:?}");
        assert_eq!(
            log.len(),
            6,
            "4 light tests, the area's check and test: {log:?}"
        );
    }

    #[tokio::test]
    async fn a_light_leaf_submits_the_test_unit_and_no_check() {
        for (role, refix, first) in [
            (GateRole::LightLeaf, false, "test"),
            (GateRole::LightLeaf, true, "test"),
            (GateRole::Default, false, "check"),
            (GateRole::AreaFull, true, "check"),
        ] {
            let log = std::sync::Mutex::new(Vec::new());
            let found = gate_steps(
                role,
                refix,
                &Step("check", &log),
                &Step("recheck", &log),
                &Step("test", &log),
                "head",
                Duration::ZERO,
            )
            .await;
            assert!(found.is_err(), "{found:?}");
            assert_eq!(*log.lock().expect("log"), [first], "{role:?} {refix}");
        }
    }

    #[tokio::test]
    async fn a_red_on_exactly_the_declared_tests_is_the_red_proof() {
        let ticket = red(Some(&["a::tests::one", "a::tests::two"]));
        match verdict(&["a::tests::one", "two"], &ticket).await {
            Ok(GateVerdict::Inherited { note }) => {
                assert!(note.starts_with("RED proof:"), "{note}")
            }
            other => panic!("expected the RED proof, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn a_merge_into_a_branch_no_tree_job_owns_has_no_red_proof() {
        // The final land counts the declared tests as failures: its target is no job's feature branch.
        let pool = crate::testdb::fresh_pool().await;
        let proof = merge_red_proof(&pool, "leaf", "master", 9).await;
        assert_eq!(proof, None);
    }

    #[tokio::test]
    async fn a_missing_extra_or_unnamed_failure_stays_red() {
        let two = red(Some(&["a::tests::one", "a::tests::two"]));
        for (declared, ticket) in [
            (&["one", "two", "three"][..], &two),
            (&["one"][..], &two),
            // A suffix counts only from a `::` boundary.
            (&["ne", "two"][..], &two),
            (&["one"][..], &red(None)),
        ] {
            let found = verdict(declared, ticket).await;
            assert!(
                matches!(found, Ok(GateVerdict::Red { .. })),
                "{declared:?}: {found:?}"
            );
        }
    }

    #[tokio::test]
    async fn a_red_proven_at_the_base_does_not_hold_the_branch() {
        let found = verdict(&["proven-at-base"], &red(Some(&["a::tests::one"]))).await;
        assert!(
            matches!(found, Ok(GateVerdict::Inherited { .. })),
            "{found:?}"
        );
    }

    #[tokio::test]
    async fn a_red_without_a_declaration_is_unchanged() {
        let found = verdict(&[], &red(Some(&["a::tests::one"]))).await;
        assert!(matches!(found, Ok(GateVerdict::Red { .. })), "{found:?}");
    }

    #[tokio::test]
    async fn a_red_names_the_failed_tests_the_kept_output_lost() {
        let ticket = red(Some(&["a::tests::one", "b::tests::two"]));
        match verdict(&[], &ticket).await {
            Ok(GateVerdict::Red { summary }) => assert!(
                summary.ends_with("\n      failed tests: 2\n      in a: one\n      in b: two"),
                "{summary}"
            ),
            other => panic!("expected red, got {other:?}"),
        }
    }
}

#[cfg(test)]
mod progress_tests {
    use super::*;
    use crate::verify::plan::{Progress, UnitReport};

    fn unit(status: &str, tail: Option<&str>) -> UnitReport {
        UnitReport {
            group: Some("fmt".into()),
            argv: vec![],
            why: String::new(),
            status: status.into(),
            duration_ms: None,
            exit_code: None,
            output_tail: tail.map(str::to_owned),
            skipped_reason: None,
            run_id: None,
            cached_from: None,
            already_failing: None,
            failed_tests: None,
            failed_files: vec![],
            inherited: None,
            pending: None,
            not_inherited: None,
        }
    }

    fn ticket(done: bool, units: Vec<UnitReport>) -> Ticket {
        Ticket {
            ticket: 9,
            done,
            verdict: None,
            project_id: "p".into(),
            worktree: "w".into(),
            kind: "scope".into(),
            scope: "s".into(),
            base: None,
            note: None,
            unclaimed: vec![],
            progress: Progress {
                total: units.len(),
                finished: 0,
                queued: 1,
                running: vec![],
            },
            units,
            inherited_task_ids: vec![],
        }
    }

    #[test]
    fn a_failing_unit_shows_its_output_head_and_a_pending_ticket_waits_on_verify() {
        let view = describe_ticket(
            "gate_check_ticket",
            &ticket(
                false,
                vec![unit("failed", Some("Diff in a.rs")), unit("queued", None)],
            ),
        );
        assert_eq!(view["ticket"], 9);
        assert_eq!(view["last_failing_output_tail"], "Diff in a.rs");
        assert_eq!(view["units"][1]["status"], "queued");
        assert_eq!(view["waiting_on_verify"], true);
    }

    #[test]
    fn the_signature_changes_when_a_unit_changes_state() {
        let a = describe_ticket("k", &ticket(false, vec![unit("queued", None)]));
        let b = describe_ticket("k", &ticket(false, vec![unit("running", None)]));
        assert_ne!(progress_signature(&a), progress_signature(&b));
        assert_eq!(progress_signature(&a), progress_signature(&a));
    }
}

#[cfg(test)]
mod proportional_tests {
    use super::*;
    use crate::tests_map::MapState;
    use crate::verify::plan::{PlanError, plan};
    use std::collections::BTreeSet;

    const MAP: &str = "version: 1
tests:
  full_sweep: [scripts/gates.sh]
  groups:
    core:
      paths: [core/]
      command: cargo nextest run
      select: cargo nextest run -E {filter}
      filters:
        - paths: [core/a.rs]
          expr: 'test(/^a::/)'
    py:
      paths: ['**/*.py']
      command: pytest
";

    fn map() -> MapState {
        MapState::Valid(crate::tests_map::parse(MAP).unwrap())
    }

    /// What the leaf gate plans for `changed`: filters on, as `submit_narrowed_with` asks.
    fn leaf_plan(changed: &[&str]) -> Result<crate::verify::plan::Plan, PlanError> {
        let changed: Vec<String> = changed.iter().map(|p| (*p).to_owned()).collect();
        let fillable: BTreeSet<String> = changed.iter().cloned().collect();
        plan(
            &map(),
            Kind::Test,
            ScopeArg::Scope,
            &changed,
            &fillable,
            Some("cargo nextest run"),
            true,
            true,
        )
    }

    #[test]
    fn a_leaf_gate_passes_its_parent_as_the_base_and_keeps_the_scope_shape() {
        let args = leaf_gate_args(Kind::Test, "w", Some("abc1234".to_owned()), false);
        assert_eq!(args.base.as_deref(), Some("abc1234"));
        assert_eq!(args.scope, ScopeArg::Scope);
        assert!(args.files.is_none() && !args.cover && !args.force && args.groups.is_none());
        assert_eq!(leaf_gate_args(Kind::Check, "w", None, false).base, None);
        assert!(leaf_gate_args(Kind::Test, "w", None, true).force);
    }

    #[test]
    fn only_a_commit_id_is_taken_as_the_base() {
        let sha = "0123456789abcdef0123456789abcdef01234567";
        assert_eq!(well_formed_base(&format!("{sha}\n")).as_deref(), Some(sha));
        assert_eq!(well_formed_base("--output=x"), None);
        assert_eq!(well_formed_base("abc"), None);
        assert_eq!(well_formed_base(""), None);
    }

    #[test]
    fn a_leaf_gate_with_filters_on_runs_only_the_filtered_tests() {
        let plan = leaf_plan(&["core/a.rs"]).unwrap();
        assert_eq!(plan.units.len(), 1, "{:?}", plan.units);
        assert_eq!(
            plan.units[0].argv,
            ["cargo", "nextest", "run", "-E", "test(/^a::/)"]
        );
    }

    #[test]
    fn a_full_sweep_or_unclaimed_path_widens_the_leaf_gate_to_every_group() {
        for path in ["scripts/gates.sh", "README.md"] {
            let plan = leaf_plan(&["core/a.rs", path]).unwrap();
            let groups: Vec<_> = plan.units.iter().filter_map(|u| u.group.clone()).collect();
            assert_eq!(groups, ["core", "py"], "{path}: {:?}", plan.units);
            assert_eq!(plan.units[0].argv, ["cargo", "nextest", "run"], "{path}");
        }
    }

    #[test]
    fn the_roots_final_gate_stays_the_whole_gate_command() {
        // The root's final gate and the land are `scope full`: one unit, the project's gate command,
        // whatever the filters say.
        let plan = plan(
            &map(),
            Kind::Test,
            ScopeArg::Full,
            &[],
            &BTreeSet::new(),
            Some("cargo nextest run"),
            true,
            false,
        )
        .unwrap();
        assert_eq!(plan.units.len(), 1);
        assert_eq!(plan.units[0].group, None);
        assert_eq!(plan.units[0].argv, ["cargo", "nextest", "run"]);
    }
}

#[cfg(test)]
mod stale_tests {
    use super::*;

    #[test]
    fn a_verdict_for_another_head_than_the_remembered_ticket_is_stale() {
        let stored = Stored {
            ticket: 7,
            head: "bbb".to_owned(),
        };
        assert!(is_stale(Some(&stored), "aaa"));
        assert!(!is_stale(Some(&stored), "bbb"));
    }

    #[test]
    fn a_forgotten_ticket_is_not_stale() {
        // A red verdict forgets its ticket (`remember(None)`); it must still be applied.
        assert!(!is_stale(None, "aaa"));
    }
}

#[cfg(test)]
mod leaf_base_tests {
    use super::{fork_point, leaf_base};
    use crate::execution::git_exec::landing_message;
    use crate::tree_job::driver::git;
    use crate::tree_job::driver::tests::{commit_file, git_in};

    #[tokio::test]
    async fn after_a_squash_landing_the_diff_starts_at_the_landed_tip() {
        let dir = tempfile::tempdir().expect("tempdir");
        let repo = dir.path();
        let root = repo.to_str().expect("utf8");
        assert!(git_in(repo, &["init", "-q", "-b", "feature"]));
        assert!(git_in(repo, &["config", "user.email", "t@t"]));
        assert!(git_in(repo, &["config", "user.name", "t"]));
        commit_file(repo, "base.txt", "base\n", "base");
        assert!(git_in(repo, &["checkout", "-q", "-b", "leaf"]));
        commit_file(repo, "landed.txt", "x\n", "landed work");
        let tip = git(root, &["rev-parse", "HEAD"]).await.expect("tip");
        assert!(git_in(repo, &["checkout", "-q", "feature"]));
        assert!(git_in(repo, &["merge", "-q", "--squash", "leaf"]));
        let message = landing_message("land", &[], "leaf", tip.trim());
        assert!(git_in(repo, &["commit", "-q", "-m", &message]));
        assert!(git_in(repo, &["checkout", "-q", "leaf"]));
        commit_file(repo, "next.txt", "y\n", "later work");

        let base = fork_point(root, "feature").await.expect("base");
        assert_eq!(base, tip.trim());
    }

    const FORK: &str = "0123456789abcdef0123456789abcdef01234567";
    const HEAD: &str = "89abcdef0123456789abcdef0123456789abcdef";

    #[test]
    fn a_leaf_with_work_of_its_own_diffs_from_its_fork_point() {
        assert_eq!(leaf_base(&format!("{FORK}\n"), HEAD).as_deref(), Some(FORK));
    }

    #[test]
    fn a_merge_base_equal_to_head_keeps_the_default_resolution() {
        assert_eq!(leaf_base(HEAD, HEAD), None);
    }

    #[test]
    fn anything_that_is_not_a_commit_id_keeps_the_default_resolution() {
        for bad in ["", "   ", "main", "--upload-pack=x", "abc", "zzzzzzzz"] {
            assert_eq!(leaf_base(bad, HEAD), None, "{bad:?}");
        }
    }
}
