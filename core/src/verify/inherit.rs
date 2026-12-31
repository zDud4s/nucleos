//! Telling an inherited red from the session's own.
//!
//! The pure half (`decide`) is below; the half that reads git and the claims store (`apply`,
//! `ensure_fresh`, `refresh_master_red`) follows it.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sqlx::SqlitePool;

use crate::task_claims::{ProbeStart, Status, TaskKey, TaskRow, store};
use crate::test_select;
use crate::tests_map::{self, MapState};
use crate::verify::exec::Executor;
use crate::verify::failures::Failures;
use crate::verify::merge_base_proof::{self, BaseProof};
use crate::verify::plan::{Ticket, UnitReport};
use crate::verify::postgate_worker::GATE_UNIT;
use crate::verify::runs as verify_runs;
use crate::verify::store as verify_store;
use crate::verify::store::RequestRow;
use crate::verify::{probe, resolve};

mod split;
use split::{add_note, failed_unit_ids, gate_view, split_units, stale_note};

/// The live `master-red` row, as the decision needs it.
#[derive(Debug, Clone, PartialEq)]
pub struct Incident {
    pub task_id: i64,
    pub status: Status,
    /// "claimed by session abc" / "open, nobody has claimed it".
    pub holder: String,
    pub red_tests: BTreeSet<String>,
    pub red_groups: Vec<String>,
    pub red_since_sha: Option<String>,
    /// `checked_sha` is today's master head (or the incident was just proved at it).
    pub fresh: bool,
}

impl Incident {
    pub fn from_row(row: &TaskRow, fresh: bool) -> Incident {
        Incident {
            task_id: row.id,
            status: row.status,
            holder: describe_holder(row),
            red_tests: detail_strings(&row.detail, "red_tests")
                .into_iter()
                .collect(),
            red_groups: detail_strings(&row.detail, "red_groups"),
            red_since_sha: row
                .detail
                .get("red_since_sha")
                .and_then(Value::as_str)
                .map(str::to_owned),
            fresh,
        }
    }
}

/// The strings of `detail[key]` (an array of strings), empty when absent or of another shape.
pub(super) fn detail_strings(detail: &Value, key: &str) -> Vec<String> {
    detail
        .get(key)
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default()
}

fn describe_holder(row: &TaskRow) -> String {
    match row.holder() {
        Some(holder) => format!("claimed by {} {}", holder.kind.as_str(), holder.id),
        None => "open, nobody has claimed it".to_owned(),
    }
}

/// What is known about one failed unit. `group` is the gate name (`gate_command`) for a unit with none.
pub struct Facts<'a> {
    pub group: &'a str,
    /// `None`: the runner gave no ids (`failures::extract`). An empty set counts as none.
    pub failed: Option<&'a Failures>,
    /// The group's mapped paths do not intersect the session's changes (`select` did not pick it).
    pub suspect: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum Class {
    /// The session's own failure; `note` says why when that is not obvious.
    Task {
        note: Option<String>,
    },
    Inherited {
        task_id: i64,
        note: String,
    },
    /// Waiting for the (re-)proof of task `task_id` to settle.
    Pending {
        task_id: i64,
        reprobe: bool,
    },
    /// No incident and the group is suspect: someone has to prove it on master.
    NeedsProbe,
}

fn short(sha: &str) -> String {
    sha.chars().take(10).collect()
}

/// A placeholder a capped or truncated red set carries instead of a test name.
pub(super) fn is_capped(id: &str) -> bool {
    crate::verify::failures::is_unnamed(id)
        || id == "unnamed failed tests"
        || id.starts_with("... and ")
        || id.starts_with('\u{2026}')
}

/// `(inherited, own)`: the ids of one failed unit that `incident` does and does not already hold.
/// Both are empty when nothing can be compared id by id: no live incident, a branch without the
/// break, no ids, or a capped set on either side (which only ever blocks).
pub fn split_ids(
    failed: Option<&Failures>,
    incident: Option<&Incident>,
    branch_has_red_since: Option<bool>,
) -> (BTreeSet<String>, BTreeSet<String>) {
    let none = (BTreeSet::new(), BTreeSet::new());
    let (Some(failed), Some(incident)) = (failed, incident) else {
        return none;
    };
    if !matches!(incident.status, Status::Open | Status::Claimed)
        || branch_has_red_since == Some(false)
        || failed.tests.is_empty()
        || failed.tests.iter().any(|id| is_capped(id))
        || incident.red_tests.iter().any(|id| is_capped(id))
    {
        return none;
    }
    failed
        .tests
        .iter()
        .cloned()
        .partition(|id| incident.red_tests.contains(id))
}

/// `branch_has_red_since`: `Some(bool)` is the ancestry test ("the verified HEAD contains the
/// incident's `red_since_sha`"); `None` when it was not made (the incident has no such key) and
/// counts as satisfied.
pub fn decide(
    facts: &Facts<'_>,
    incident: Option<&Incident>,
    branch_has_red_since: Option<bool>,
) -> Class {
    let own = |note: Option<String>| Class::Task { note };
    let Some(incident) = incident else {
        return if facts.suspect {
            Class::NeedsProbe
        } else {
            own(None)
        };
    };
    if incident.status == Status::Probing {
        return if facts.suspect {
            Class::Pending {
                task_id: incident.task_id,
                reprobe: false,
            }
        } else {
            own(None)
        };
    }
    // `open` or `claimed` from here.
    let ids = facts
        .failed
        .map(|failed| &failed.tests)
        .filter(|tests| !tests.is_empty());
    let by_group = ids.is_none();
    let matches = match ids {
        Some(ids) => {
            !incident.red_tests.is_empty()
                && ids.is_subset(&incident.red_tests)
                && !ids
                    .iter()
                    .chain(&incident.red_tests)
                    .any(|id| is_capped(id))
        }
        None => facts.suspect && incident.red_groups.iter().any(|group| group == facts.group),
    };
    if !matches {
        // The same group failing other tests is the session's own break and must not be masked.
        return own(None);
    }
    if by_group && !incident.fresh {
        return own(Some(format!(
            "incident #{} was not re-checked at the current master head, so it cannot vouch for a group \
             that reported no test ids",
            incident.task_id
        )));
    }
    if branch_has_red_since == Some(false) {
        let since = incident
            .red_since_sha
            .as_deref()
            .map(short)
            .unwrap_or_default();
        return own(Some(format!(
            "your branch predates the break: it branched before the red was proven at {since}, so it \
             does not contain that commit; rebase to check whether this red is yours"
        )));
    }
    let id = incident.task_id;
    let mut note = format!(
        "incident #{id} ({}): do not fix it, keep working on your task, and re-verify when #{id} closes",
        incident.holder
    );
    if by_group {
        note.push_str(" [matched by group and untouched paths: the runner gave no test ids]");
    }
    Class::Inherited { task_id: id, note }
}

/// A done ticket whose failed units are all inherited has the verdict `inherited`.
pub fn only_inherited(classes: &[Class]) -> bool {
    !classes.is_empty()
        && classes
            .iter()
            .all(|class| matches!(class, Class::Inherited { .. }))
}

// ---- the half that reads git and the claims store ------------------------------------------------

/// Every git read of one classification (master head, diff, ancestry) shares this budget.
const GIT_BUDGET: Duration = Duration::from_secs(20);

/// One failed unit and what it was decided to be.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct UnitClass {
    /// Index in `ticket.units`.
    pub index: usize,
    pub class: Class,
    /// The unit's ids the live master incident already holds.
    #[serde(default)]
    pub inherited_ids: BTreeSet<String>,
    /// The unit's ids it does not: they stay the branch's own and keep the ticket blocking.
    #[serde(default)]
    pub own_ids: BTreeSet<String>,
}

/// The per-unit split recorded for ticket `ticket_id`, read from
/// `verify_requests.classification`; only units that were compared id by id are listed.
pub async fn unit_split(pool: &SqlitePool, ticket_id: i64) -> sqlx::Result<Vec<UnitClass>> {
    let stored: Classification = verify_store::get_request(pool, ticket_id)
        .await?
        .and_then(|request| request.classification)
        .and_then(|raw| serde_json::from_str(&raw).ok())
        .unwrap_or_default();
    Ok(stored
        .classes
        .into_iter()
        .filter(|entry| !entry.inherited_ids.is_empty() || !entry.own_ids.is_empty())
        .collect())
}

/// Stored in `verify_requests.classification`. A draft (`done == false`) caches what git said so a
/// poll never reruns it; a final one (`done == true`) is read back as stored.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Classification {
    pub done: bool,
    /// Failed unit index -> its group is suspect. `None` until the diff was read.
    pub suspects: Option<BTreeMap<usize, bool>>,
    /// `red_since_sha` -> the verified worktree's HEAD contains it.
    pub contains: BTreeMap<String, bool>,
    /// Re-proofs this ticket started. It starts at most one: after a lapsed flight it gives up and
    /// reads the incident as it stands (`Freshness::GaveUp`).
    pub reprobes: u8,
    /// Final per-unit classes (empty until `done`; the draft carries the pending ones too).
    pub classes: Vec<UnitClass>,
    /// The merge-base proof of a tree gate's own reds (`merge_base_proof`).
    #[serde(default)]
    pub base_proof: Option<BaseProof>,
}

impl Classification {
    /// Writes what was decided onto the ticket the reader is about to return.
    fn apply_to(&self, ticket: &mut Ticket) {
        let mut inherited = BTreeSet::new();
        let mut waiting: Vec<String> = Vec::new();
        for entry in &self.classes {
            let Some(unit) = ticket.units.get_mut(entry.index) else {
                continue;
            };
            match &entry.class {
                Class::Inherited { task_id, note } => {
                    unit.inherited = Some(note.clone());
                    inherited.insert(*task_id);
                }
                Class::Pending { task_id, reprobe } => {
                    let what = if *reprobe { "reprobe" } else { "probe" };
                    unit.pending = Some(format!("{what} #{task_id}"));
                    waiting.push(format!("{what} #{task_id}"));
                }
                Class::Task { note } => {
                    unit.not_inherited = note.clone();
                    // The stale base is said on the ticket too: it is what the asker reads first.
                    if let Some(text) = note.as_ref().filter(|n| n.starts_with("fixed on ")) {
                        add_note(ticket, text);
                    }
                }
                Class::NeedsProbe => {}
            }
        }
        ticket.inherited_task_ids = inherited.iter().copied().collect();
        let note = |ticket: &mut Ticket, text: String| {
            ticket.note = Some(match ticket.note.take() {
                Some(old) if !old.is_empty() => format!("{old}; {text}"),
                _ => text,
            });
        };
        if !waiting.is_empty() {
            // Not finished: `wait_ticket` keeps waiting and the asker keeps polling.
            ticket.done = false;
            ticket.verdict = None;
            waiting.dedup();
            note(ticket, format!("waiting for {}", waiting.join(", ")));
            return;
        }
        let classes: Vec<Class> = self
            .classes
            .iter()
            .map(|entry| entry.class.clone())
            .collect();
        let clean = ticket.units.iter().all(|unit| {
            !matches!(
                unit.status.as_str(),
                "errored" | "infra" | "unknown" | "superseded"
            )
        });
        if clean && only_inherited(&classes) {
            ticket.verdict = Some("inherited".to_owned());
            let ids: Vec<String> = inherited.iter().map(|id| format!("#{id}")).collect();
            note(
                ticket,
                format!(
                    "every failed unit is inherited from the master incident {}: do not fix it, keep \
                     working on your task, and re-verify when it closes",
                    ids.join(", ")
                ),
            );
        }
    }
}

/// Only tickets a person or an autonomous run is waiting on are classified.
fn classified(caller: &str) -> bool {
    caller == "owner" || caller.starts_with("run:")
}

/// Case 1, and the entry to cases 2 and 3. **Fail-open in everything**: any error logs a warning and
/// leaves the ticket exactly as `assemble` made it.
pub async fn apply(
    pool: &SqlitePool,
    executor: Option<&Arc<Executor>>,
    request: &RequestRow,
    ticket: &mut Ticket,
    now: DateTime<Utc>,
) {
    // The tree's leaf gate is a job's scope ticket with an explicit base. The landing gate submits
    // without one and is left alone.
    let result = if request.caller.starts_with("job:") && request.base.is_some() {
        gate_view(pool, executor, request, ticket, now).await
    } else {
        try_apply(pool, executor, request, ticket, now).await
    };
    if let Err(error) = result {
        tracing::warn!(%error, ticket = ticket.ticket, "verify: cannot classify the red units; they stay failed");
    }
}

async fn try_apply(
    pool: &SqlitePool,
    executor: Option<&Arc<Executor>>,
    request: &RequestRow,
    ticket: &mut Ticket,
    now: DateTime<Utc>,
) -> Result<(), String> {
    if !ticket.done || ticket.verdict.as_deref() != Some("failed") || !classified(&request.caller) {
        return Ok(());
    }
    let mut stored: Classification = request
        .classification
        .as_deref()
        .and_then(|raw| serde_json::from_str(raw).ok())
        .unwrap_or_default();
    if stored.done {
        stored.apply_to(ticket);
        return Ok(());
    }

    let failed: Vec<usize> = ticket
        .units
        .iter()
        .enumerate()
        .filter(|(_, unit)| unit.status == verify_runs::STATUS_FAILED)
        .map(|(index, _)| index)
        .collect();
    let project_id = request.project_id.as_str();
    let project_root = crate::inspect::project_root(pool, project_id)
        .await
        .map_err(|error| error.to_string())?
        .map(PathBuf::from)
        .ok_or_else(|| format!("project {project_id} has no root recorded"))?;
    let worktree = Path::new(&request.worktree);
    let deadline = Instant::now() + GIT_BUDGET;

    let head = probe::master_head(pool, project_id, &project_root, deadline)
        .await
        .ok();
    let incident = store::live_by_key(pool, project_id, &TaskKey::master_red(), now)
        .await
        .map_err(|error| error.to_string())?;

    // Case 3 first: an incident not re-checked at today's master head is re-proved before anything
    // is decided against it, and the units wait while that runs.
    let mut freshness = Freshness::Fresh;
    if let Some(row) = incident
        .as_ref()
        .filter(|row| matches!(row.status, Status::Open | Status::Claimed))
    {
        freshness = match head.as_deref() {
            Some(head) => {
                ensure_fresh(
                    pool,
                    executor,
                    project_id,
                    &project_root,
                    row,
                    head,
                    stored.reprobes > 0,
                    now,
                )
                .await?
            }
            None => Freshness::GaveUp,
        };
    }
    if let (Some(row), Freshness::InFlight { started }) = (incident.as_ref(), freshness) {
        if started {
            stored.reprobes += 1;
        }
        let class = Class::Pending {
            task_id: row.id,
            reprobe: true,
        };
        stored.classes = failed
            .iter()
            .map(|&index| UnitClass {
                index,
                class: class.clone(),
                inherited_ids: BTreeSet::new(),
                own_ids: BTreeSet::new(),
            })
            .collect();
        persist(pool, request.id, &stored).await;
        stored.apply_to(ticket);
        return Ok(());
    }
    let fresh = freshness == Freshness::Fresh;

    let mut suspects_read = true;
    let suspects = match stored.suspects.clone() {
        Some(known) => known,
        None => match suspects_of(pool, request, &project_root, ticket, &failed, deadline).await {
            Some(found) => {
                stored.suspects = Some(found.clone());
                found
            }
            // Could not read: nobody is suspect for this call, and nothing is cached.
            None => {
                suspects_read = false;
                failed.iter().map(|&index| (index, false)).collect()
            }
        },
    };

    // A git read that failed (as opposed to one that found nothing) must not be remembered nor
    // finalised: the draft stays open so a later read retries it.
    let mut unread = !suspects_read;
    let mut classes = decide_units(
        &mut stored,
        ticket,
        &failed,
        &suspects,
        incident.as_ref(),
        fresh,
        worktree,
        deadline,
        &mut unread,
    )
    .await;

    // Units that need a master proof share ONE proof of all their groups.
    let needing: Vec<usize> = (0..classes.len())
        .filter(|&i| classes[i] == Class::NeedsProbe)
        .collect();
    if !needing.is_empty() {
        let mut groups: Vec<String> = Vec::new();
        for &i in &needing {
            if let Some(group) = ticket.units[failed[i]].group.clone()
                && !groups.contains(&group)
            {
                groups.push(group);
            }
        }
        match probe_step(
            pool,
            executor,
            request,
            &project_root,
            &groups,
            head.as_deref(),
            now,
        )
        .await?
        {
            ProbeStep::Task(note) => {
                for &i in &needing {
                    classes[i] = Class::Task {
                        note: Some(note.clone()),
                    };
                }
            }
            ProbeStep::Pending(task_id) => {
                for &i in &needing {
                    classes[i] = Class::Pending {
                        task_id,
                        reprobe: false,
                    };
                }
            }
            ProbeStep::Incident(row) => {
                // A proof (ours or someone's) opened the incident meanwhile: decide against it. It was
                // proved at the master head by definition, so it is fresh when `checked_sha` says so.
                let proved_fresh = head
                    .as_deref()
                    .is_some_and(|h| row.checked_sha.as_deref() == Some(h));
                let subset: Vec<usize> = needing.iter().map(|&i| failed[i]).collect();
                let redone = decide_units(
                    &mut stored,
                    ticket,
                    &subset,
                    &suspects,
                    Some(&*row),
                    proved_fresh,
                    worktree,
                    deadline,
                    &mut unread,
                )
                .await;
                for (&i, class) in needing.iter().zip(redone) {
                    classes[i] = class;
                }
            }
        }
    }

    stored.done = !unread
        && !classes
            .iter()
            .any(|class| matches!(class, Class::Pending { .. }));
    // Read again: a proof above may have opened the incident.
    let live = store::live_by_key(pool, project_id, &TaskKey::master_red(), now)
        .await
        .map_err(|error| error.to_string())?;
    let mut entries = split_units(&mut stored, ticket, &failed, live.as_ref(), worktree).await;
    for (entry, class) in entries.iter_mut().zip(classes) {
        entry.class = class;
        if matches!(entry.class, Class::Task { .. }) {
            let ids = failed_unit_ids(ticket, entry);
            if let Some(note) =
                stale_note(pool, &mut stored, project_id, &project_root, worktree, ids).await
            {
                entry.class = Class::Task { note: Some(note) };
            }
        }
    }
    stored.classes = entries;
    persist(pool, request.id, &stored).await;
    stored.apply_to(ticket);
    Ok(())
}

/// Final classifications also store the incident ids the close notice joins on.
async fn persist(pool: &SqlitePool, id: i64, stored: &Classification) {
    let Ok(json) = serde_json::to_string(stored) else {
        return;
    };
    let written = if stored.done {
        let ids: BTreeSet<i64> = stored
            .classes
            .iter()
            .filter_map(|entry| match entry.class {
                Class::Inherited { task_id, .. } => Some(task_id),
                _ => None,
            })
            .collect();
        let ids: Vec<i64> = ids.into_iter().collect();
        verify_store::set_classification(pool, id, &json, &ids).await
    } else {
        verify_store::set_classification_draft(pool, id, &json).await
    };
    if let Err(error) = written {
        tracing::warn!(%error, ticket = id, "verify: cannot store the classification");
    }
}

/// `decide` for each unit in `indexes` (indexes into `ticket.units`) against one incident. The
/// ancestry test is made once per `red_since_sha` and remembered in `stored.contains`.
#[allow(clippy::too_many_arguments)]
async fn decide_units(
    stored: &mut Classification,
    ticket: &Ticket,
    indexes: &[usize],
    suspects: &BTreeMap<usize, bool>,
    row: Option<&TaskRow>,
    fresh: bool,
    worktree: &Path,
    deadline: Instant,
    unread: &mut bool,
) -> Vec<Class> {
    let incident = row.map(|row| Incident::from_row(row, fresh));
    let branch_has = match incident
        .as_ref()
        .and_then(|inc| inc.red_since_sha.as_deref())
    {
        Some(since)
            if incident
                .as_ref()
                .is_some_and(|inc| inc.status != Status::Probing) =>
        {
            match contains(stored, worktree, since, deadline).await {
                Some(found) => Some(found),
                // Unreadable: the side that never masks a failure, but not remembered.
                None => {
                    *unread = true;
                    Some(false)
                }
            }
        }
        _ => None,
    };
    indexes
        .iter()
        .map(|&index| {
            let unit: &UnitReport = &ticket.units[index];
            // The runner's ids live on the unit, not in `Failures`: rebuild them for `decide`.
            let failures = unit.failed_tests.as_ref().map(|ids| Failures {
                tests: ids.iter().cloned().collect(),
                files: BTreeSet::new(),
            });
            let facts = Facts {
                group: unit.group.as_deref().unwrap_or(GATE_UNIT),
                failed: failures.as_ref(),
                suspect: suspects.get(&index).copied().unwrap_or(false),
            };
            decide(&facts, incident.as_ref(), branch_has)
        })
        .collect()
}

/// Does the verified worktree's HEAD contain `sha`? Memoised. A sha that is not hex is a settled
/// "no"; a git error is `None` (could not read) and is neither remembered nor taken as an answer.
async fn contains(
    stored: &mut Classification,
    worktree: &Path,
    sha: &str,
    deadline: Instant,
) -> Option<bool> {
    if let Some(known) = stored.contains.get(sha) {
        return Some(*known);
    }
    let hex = (7..=40).contains(&sha.len()) && sha.chars().all(|c| c.is_ascii_hexdigit());
    let found = if hex {
        ancestry(worktree, sha, deadline).await?
    } else {
        false
    };
    stored.contains.insert(sha.to_owned(), found);
    Some(found)
}

/// The least time one ancestry probe gets, whatever is left of the shared deadline: under load the
/// earlier git reads of the same classification can eat the whole budget, and an unreadable answer
/// is taken as "the branch predates the break", which blames the branch for master's red.
const ANCESTRY_FLOOR: Duration = Duration::from_secs(15);

/// `is_ancestor(sha, HEAD)` with its own time floor and one retry after a failed attempt (a git
/// timeout on a loaded machine is transient). `None` only when both attempts failed.
async fn ancestry(worktree: &Path, sha: &str, deadline: Instant) -> Option<bool> {
    for _ in 0..2 {
        let own = deadline.max(Instant::now() + ANCESTRY_FLOOR);
        if let Ok(found) = resolve::is_ancestor(worktree, sha, "HEAD", own).await {
            return Some(found);
        }
    }
    None
}

/// A tree branch's gate (`tree_job::gate`): the note naming the live `master-red` incident when
/// every failed unit of the done, failed `ticket` printed test ids that incident already holds and
/// the verified HEAD contains the commit the red was proven since (`decide`, matched by ids only).
/// Such a red is the base's, not the branch's. No proof is started and nothing is stored: a unit
/// without ids, an errored unit, no incident (or one being proved) and an unreadable ancestry all
/// answer `None`, so the red stays the branch's own.
///
/// A red the master incident does not hold may still not be the branch's: every failed test also
/// failed in two or more other worktrees whose diffs do not touch it (`flake::quarantine_note`),
/// which quarantines it for this gate and opens a global ticket.
pub async fn inherited_red(
    pool: &SqlitePool,
    ticket: &Ticket,
    now: DateTime<Utc>,
) -> Option<String> {
    if let Some(note) = master_red_note(pool, ticket, now).await {
        return Some(note);
    }
    quarantined_red(pool, ticket, now).await
}

/// The flake half of [`inherited_red`]: a red that is quarantined rather than the base's.
pub async fn quarantined_red(
    pool: &SqlitePool,
    ticket: &Ticket,
    now: DateTime<Utc>,
) -> Option<String> {
    let failed = failed_test_ids(ticket)?;
    super::flake::quarantine_note(pool, ticket, &failed, now).await
}

/// Every test id of a done, failed `ticket` whose failed units all printed ids; `None` when a unit
/// errored, a failed unit has no ids, or nothing failed.
pub(super) fn failed_test_ids(ticket: &Ticket) -> Option<BTreeSet<String>> {
    if !ticket.done
        || ticket.verdict.as_deref() != Some("failed")
        || ticket.units.iter().any(|unit| {
            matches!(
                unit.status.as_str(),
                "errored" | "infra" | "unknown" | "superseded"
            )
        })
    {
        return None;
    }
    let mut ids = BTreeSet::new();
    for unit in ticket
        .units
        .iter()
        .filter(|unit| unit.status == verify_runs::STATUS_FAILED)
    {
        let unit_ids = unit.failed_tests.as_ref().filter(|ids| !ids.is_empty())?;
        ids.extend(unit_ids.iter().cloned());
    }
    (!ids.is_empty()).then_some(ids)
}

pub async fn master_red_note(
    pool: &SqlitePool,
    ticket: &Ticket,
    now: DateTime<Utc>,
) -> Option<String> {
    let units = &ticket.units;
    if !ticket.done
        || ticket.verdict.as_deref() != Some("failed")
        || units.iter().any(|unit| {
            matches!(
                unit.status.as_str(),
                "errored" | "infra" | "unknown" | "superseded"
            )
        })
    {
        return None;
    }
    if let Some(sha) = merge_base_proof::excused_at(pool, ticket.ticket).await {
        return Some(format!(
            "every failed test is also red at the branch's merge-base {}",
            short(&sha)
        ));
    }
    let failed: Vec<&UnitReport> = units
        .iter()
        .filter(|unit| unit.status == verify_runs::STATUS_FAILED)
        .collect();
    let row = store::live_by_key(pool, &ticket.project_id, &TaskKey::master_red(), now)
        .await
        .inspect_err(|error| tracing::warn!(%error, "verify: cannot read the master incident"))
        .ok()??;
    if !matches!(row.status, Status::Open | Status::Claimed) {
        return None;
    }
    let incident = Incident::from_row(&row, true);
    let branch_has = match incident.red_since_sha.as_deref() {
        Some(since) => {
            let deadline = Instant::now() + GIT_BUDGET;
            let mut memo = Classification::default();
            Some(contains(&mut memo, Path::new(&ticket.worktree), since, deadline).await?)
        }
        None => None,
    };
    let mut classes = Vec::with_capacity(failed.len());
    for unit in failed {
        let ids = unit.failed_tests.as_ref().filter(|ids| !ids.is_empty())?;
        let failures = Failures {
            tests: ids.iter().cloned().collect(),
            files: BTreeSet::new(),
        };
        let facts = Facts {
            group: unit.group.as_deref().unwrap_or(GATE_UNIT),
            failed: Some(&failures),
            suspect: false,
        };
        classes.push(decide(&facts, Some(&incident), branch_has));
    }
    if !only_inherited(&classes) {
        return None;
    }
    Some(format!(
        "every failed test is already red on master: incident #{} ({})",
        incident.task_id, incident.holder
    ))
}

/// Which failed units are in a group the session's diff did not select (case 2's "suspect").
/// No usable map makes nobody suspect (a settled answer). `None` means a read failed (budget,
/// missing worktree, base or diff error): the caller must neither cache nor finalise on it.
async fn suspects_of(
    pool: &SqlitePool,
    request: &RequestRow,
    project_root: &Path,
    ticket: &Ticket,
    failed: &[usize],
    deadline: Instant,
) -> Option<BTreeMap<usize, bool>> {
    let none = || {
        failed
            .iter()
            .map(|&index| (index, false))
            .collect::<BTreeMap<_, _>>()
    };
    let worktree = PathBuf::from(&request.worktree);
    let map = {
        let worktree = worktree.clone();
        match tokio::task::spawn_blocking(move || tests_map::load(&worktree)).await {
            Ok(MapState::Valid(map)) => map,
            Ok(_) => return Some(none()),
            Err(_) => return None,
        }
    };
    let base = match ticket.base.clone() {
        Some(base) => base,
        None => match resolve::resolve_base(
            pool,
            &request.project_id,
            project_root,
            &worktree,
            None,
            deadline,
        )
        .await
        {
            Ok(base) => base,
            Err(_) => return None,
        },
    };
    let Ok(changed) = resolve::changed_paths(&worktree, &base, deadline).await else {
        return None;
    };
    let fillable = {
        let (worktree, changed) = (worktree.clone(), changed.clone());
        tokio::task::spawn_blocking(move || test_select::vet(&worktree, &changed))
            .await
            .unwrap_or_default()
    };
    // An empty diff selects nothing, so every group is "untouched by the session": suspect.
    let picked: BTreeSet<String> = test_select::select(&map, &changed, &fillable, false)
        .units
        .into_iter()
        .map(|unit| unit.group)
        .collect();
    Some(
        failed
            .iter()
            .map(|&index| {
                let suspect = ticket.units[index]
                    .group
                    .as_deref()
                    .is_some_and(|group| !picked.contains(group));
                (index, suspect)
            })
            .collect(),
    )
}

/// Whether an open/claimed incident was checked against today's master head.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Freshness {
    Fresh,
    /// A re-proof is running (`started`: this call launched it).
    InFlight {
        started: bool,
    },
    /// It is stale, no flight is running, and this ticket already tried once (or nobody can run
    /// one): read the incident as it stands.
    GaveUp,
}

enum ProbeStep {
    Task(String),
    Pending(i64),
    Incident(Box<TaskRow>),
}

/// `Fresh`: `checked_sha` is today's master `head`. Otherwise a re-proof is the single flight of
/// `probe_lease_until`: if one is running the caller waits for it; if none is, the caller starts it
/// unless it already tried once (`already_tried`) -- then it gives up and reads the incident as it
/// stands, so a re-proof that keeps failing to run can never pin a ticket as `pending` for good.
#[allow(clippy::too_many_arguments)]
pub(super) async fn ensure_fresh(
    pool: &SqlitePool,
    executor: Option<&Arc<Executor>>,
    project_id: &str,
    project_root: &Path,
    incident: &TaskRow,
    head: &str,
    already_tried: bool,
    now: DateTime<Utc>,
) -> Result<Freshness, String> {
    if incident.checked_sha.as_deref() == Some(head) {
        return Ok(Freshness::Fresh);
    }
    let flying = incident
        .probe_lease_until
        .as_deref()
        .is_some_and(|until| until > crate::execution::wave::stamp(now).as_str());
    if flying {
        return Ok(Freshness::InFlight { started: false });
    }
    // An incident whose only handle is the whole gate is closed by the next post-merge gate on the
    // new head (postgate `finish_green`), never by a probe: no lease, no request.
    if probe::needs_whole_gate(
        &incident.guard_paths,
        &detail_strings(&incident.detail, "red_groups"),
    ) {
        return Ok(Freshness::GaveUp);
    }
    let Some(executor) = executor.filter(|_| !already_tried) else {
        return Ok(Freshness::GaveUp);
    };
    if !store::begin_reprobe(pool, incident.id, now)
        .await
        .map_err(|error| error.to_string())?
    {
        return Ok(Freshness::InFlight { started: false }); // somebody else got the flight
    }
    // `false`: an earlier proof of this task still runs, so this read did not start one.
    let started = probe::spawn_proof(
        executor.clone(),
        probe::ProofJob::Reprobe {
            project_id: project_id.to_owned(),
            project_root: project_root.to_path_buf(),
            task: Box::new(incident.clone()),
        },
    );
    Ok(Freshness::InFlight { started })
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Refresh {
    /// No live open/claimed `master-red` (a `probing` row is not an incident yet).
    NoIncident,
    /// `checked_sha` already was today's master head.
    Fresh,
    /// The re-proof passed: the incident is closed.
    Closed {
        sha: String,
    },
    /// The re-proof ran and the incident is still red (`checked_sha` moved to the head).
    StillRed,
    /// A re-proof is running and `wait` ran out; list the incident as it stands.
    InFlight,
    Unavailable(String),
}

/// SessionStart: make sure the live `master-red` of `project_id` was checked against today's master
/// head before a session is told about it. Waits at most `wait` for a re-proof it started or found
/// running.
pub async fn refresh_master_red(
    pool: &SqlitePool,
    executor: &Arc<Executor>,
    project_id: &str,
    wait: Duration,
    now: DateTime<Utc>,
) -> Refresh {
    match refresh(pool, executor, project_id, wait, now, None).await {
        Ok(refresh) => refresh,
        Err(error) => Refresh::Unavailable(error),
    }
}

/// `joined` is told once this look has found the re-proof in flight and is about to wait for it (a
/// test seam: a test releases its proof only then).
pub(super) async fn refresh(
    pool: &SqlitePool,
    executor: &Arc<Executor>,
    project_id: &str,
    wait: Duration,
    now: DateTime<Utc>,
    joined: Option<&tokio::sync::Notify>,
) -> Result<Refresh, String> {
    let key = TaskKey::master_red();
    let open = |row: &TaskRow| matches!(row.status, Status::Open | Status::Claimed);
    let live = store::live_by_key(pool, project_id, &key, now)
        .await
        .map_err(|error| error.to_string())?;
    let Some(row) = live.filter(open) else {
        return Ok(Refresh::NoIncident);
    };
    let project_root = crate::inspect::project_root(pool, project_id)
        .await
        .map_err(|error| error.to_string())?
        .map(PathBuf::from)
        .ok_or_else(|| format!("project {project_id} has no root recorded"))?;
    let head =
        probe::master_head(pool, project_id, &project_root, Instant::now() + GIT_BUDGET).await?;
    match ensure_fresh(
        pool,
        Some(executor),
        project_id,
        &project_root,
        &row,
        &head,
        false,
        now,
    )
    .await?
    {
        Freshness::Fresh => Ok(Refresh::Fresh),
        Freshness::GaveUp => Ok(Refresh::Unavailable(
            "the incident could not be re-proved".to_owned(),
        )),
        Freshness::InFlight { .. } => {
            if let Some(joined) = joined {
                joined.notify_one();
            }
            let started = Instant::now();
            loop {
                let now = Utc::now();
                match store::live_by_key(pool, project_id, &key, now)
                    .await
                    .map_err(|error| error.to_string())?
                {
                    Some(row) if open(&row) => {
                        if row.checked_sha.as_deref() == Some(head.as_str()) {
                            return Ok(Refresh::StillRed);
                        }
                    }
                    // Gone from the live set: the re-proof closed it by green at `head`.
                    _ => return Ok(Refresh::Closed { sha: head }),
                }
                if started.elapsed() >= wait {
                    return Ok(Refresh::InFlight);
                }
                tokio::time::sleep(Duration::from_millis(250)).await;
            }
        }
    }
}

/// Case 2: the suspect groups need a proof on the master head. One proof per project serves every
/// ticket waiting on it.
async fn probe_step(
    pool: &SqlitePool,
    executor: Option<&Arc<Executor>>,
    request: &RequestRow,
    project_root: &Path,
    groups: &[String],
    head: Option<&str>,
    now: DateTime<Utc>,
) -> Result<ProbeStep, String> {
    // This ticket already has its answer: never repeat a proof for it.
    if let Some(outcome) = probe::ProbeOutcome::of(request) {
        return Ok(ProbeStep::Task(outcome.note(head)));
    }
    // Its answer could not be written: it ends on that failure rather than prove again.
    if let Some(task_id) = executor.and_then(|executor| executor.lost_probe(request.id)) {
        let outcome = probe::ProbeOutcome {
            task_id,
            result: probe::ProbeResult::Aborted,
        };
        return Ok(ProbeStep::Task(outcome.note(head)));
    }
    // Somebody proved these groups green on this very head a moment ago.
    if let Some(head) = head
        && probe::passed_recently(&request.project_id, head, groups, Instant::now())
    {
        return Ok(ProbeStep::Task(format!(
            "passes on master at {}: the failure is yours",
            short(head)
        )));
    }
    // A proof of these groups on this very head did not finish a moment ago: a second one would
    // stop the same way.
    if let Some(head) = head
        && probe::aborted_recently(&request.project_id, head, groups, Instant::now())
    {
        return Ok(ProbeStep::Task(probe::ABORTED_NOTE.to_owned()));
    }
    let Some(executor) = executor else {
        return Ok(ProbeStep::Task(
            "no verify executor to prove it on master; treated as your failure".to_owned(),
        ));
    };
    let started = store::begin_probe(
        pool,
        &request.project_id,
        &request.id.to_string(),
        &request.worktree,
        now,
    )
    .await
    .map_err(|error| error.to_string())?;
    match started {
        ProbeStart::Started(row) => {
            probe::spawn_proof(
                executor.clone(),
                probe::ProofJob::Probe {
                    project_id: request.project_id.clone(),
                    project_root: project_root.to_path_buf(),
                    task_id: row.id,
                    ticket_id: request.id,
                    groups: groups.to_vec(),
                    head: head.map(str::to_owned),
                },
            );
            Ok(ProbeStep::Pending(row.id))
        }
        ProbeStart::InFlight(row) => Ok(ProbeStep::Pending(row.id)),
        ProbeStart::Exists(row) => Ok(ProbeStep::Incident(Box::new(row))),
    }
}

#[cfg(test)]
mod lost_probe_tests {
    use super::*;
    use crate::config::VerifyConfig;

    #[tokio::test]
    async fn a_failed_probe_write_ends_the_ticket_as_aborted() {
        let pool = crate::testdb::fresh_pool().await;
        let executor = Executor::new(pool.clone(), VerifyConfig::default(), None);
        let id = verify_store::insert_request(
            &pool,
            &verify_store::NewRequest {
                project_id: "proj-lost-probe",
                worktree: "/work/tree",
                kind: "test",
                scope: "scope",
                base: None,
                priority: 0,
                caller: "agent",
                note: None,
                unclaimed: &[],
            },
        )
        .await
        .unwrap();
        let request = verify_store::get_request(&pool, id).await.unwrap().unwrap();
        let started = store::begin_probe(
            &pool,
            &request.project_id,
            &id.to_string(),
            &request.worktree,
            Utc::now(),
        )
        .await
        .unwrap();
        let ProbeStart::Started(row) = started else {
            panic!("the first probe of a project starts");
        };
        let groups = vec!["core".to_owned()];

        // Every write from here on fails.
        pool.close().await;
        let proved = probe::Proved {
            result: probe::ProbeResult::Passed,
            failed: None,
            passed_head: None,
        };
        probe::settle_probe(
            &executor,
            &request.project_id,
            row.id,
            id,
            &groups,
            None,
            proved,
        )
        .await;

        let step = probe_step(
            &pool,
            Some(&executor),
            &request,
            Path::new("/work/tree"),
            &groups,
            None,
            Utc::now(),
        )
        .await
        .unwrap();
        let aborted = probe::ProbeOutcome {
            task_id: row.id,
            result: probe::ProbeResult::Aborted,
        };
        assert!(matches!(step, ProbeStep::Task(note) if note == aborted.note(None)));
    }
}

#[cfg(test)]
mod pure_tests {
    use super::*;
    use std::collections::BTreeSet;

    fn failed(ids: &[&str]) -> Option<Failures> {
        Some(Failures {
            tests: ids.iter().map(|s| (*s).to_owned()).collect(),
            files: BTreeSet::new(),
        })
    }

    fn incident(status: Status, red: &[&str], groups: &[&str], since: Option<&str>) -> Incident {
        Incident {
            task_id: 7,
            status,
            holder: "claimed by session abc".to_owned(),
            red_tests: red.iter().map(|s| (*s).to_owned()).collect(),
            red_groups: groups.iter().map(|s| (*s).to_owned()).collect(),
            red_since_sha: since.map(str::to_owned),
            fresh: true,
        }
    }

    fn facts<'a>(group: &'a str, ids: &'a Option<Failures>, suspect: bool) -> Facts<'a> {
        Facts {
            group,
            failed: ids.as_ref(),
            suspect,
        }
    }

    fn task_note(class: Class) -> String {
        match class {
            Class::Task { note: Some(note) } => note,
            other => panic!("expected a Task with a note, got {other:?}"),
        }
    }

    #[test]
    fn ids_contained_in_red_tests_on_a_branch_with_the_break_are_inherited() {
        let ids = failed(&["a::boom"]);
        let inc = incident(
            Status::Claimed,
            &["a::boom", "a::bang"],
            &["gate_command"],
            Some("s0"),
        );
        match decide(&facts("core", &ids, false), Some(&inc), Some(true)) {
            Class::Inherited { task_id, note } => {
                assert_eq!(task_id, 7);
                assert!(
                    note.contains("#7") && note.contains("session abc"),
                    "{note}"
                );
                assert!(note.contains("do not fix"), "{note}");
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn the_same_group_failing_other_tests_is_the_tasks_failure() {
        let ids = failed(&["a::boom", "a::mine"]);
        let inc = incident(Status::Claimed, &["a::boom"], &["core"], Some("s0"));
        assert_eq!(
            decide(&facts("core", &ids, true), Some(&inc), Some(true)),
            Class::Task { note: None }
        );
    }

    #[test]
    fn known_ids_against_an_incident_with_no_red_tests_are_the_tasks_failure() {
        let ids = failed(&["a::boom"]);
        let inc = incident(Status::Open, &[], &["core"], Some("s0"));
        assert_eq!(
            decide(&facts("core", &ids, true), Some(&inc), Some(true)),
            Class::Task { note: None }
        );
    }

    #[test]
    fn a_branch_that_predates_the_break_is_not_inherited_even_with_the_same_ids() {
        let ids = failed(&["a::boom"]);
        let inc = incident(Status::Open, &["a::boom"], &["core"], Some("s0"));
        let note = task_note(decide(&facts("core", &ids, true), Some(&inc), Some(false)));
        assert!(note.contains("rebase") && note.contains("s0"), "{note}");
    }

    #[test]
    fn a_branch_from_before_the_red_was_proven_is_not_inherited_and_says_so() {
        // `red_since_sha` is the head the red was first proven at: a session branched earlier does
        // not contain it: its failure, with a rebase note.
        let ids = failed(&["a::boom"]);
        let inc = incident(
            Status::Claimed,
            &["a::boom"],
            &["core"],
            Some("abcdef0123456789"),
        );
        let note = task_note(decide(&facts("core", &ids, false), Some(&inc), Some(false)));
        assert!(
            note.contains("before the red was proven") && note.contains("abcdef0123"),
            "{note}"
        );
        assert!(note.contains("rebase"), "{note}");
    }

    #[test]
    fn an_incident_with_no_red_since_sha_key_skips_the_ancestry_test() {
        let ids = failed(&["a::boom"]);
        let inc = incident(Status::Open, &["a::boom"], &["core"], None);
        assert!(matches!(
            decide(&facts("core", &ids, true), Some(&inc), None),
            Class::Inherited { .. }
        ));
    }

    #[test]
    fn a_group_without_ids_needs_suspect_listed_fresh_and_a_branch_with_the_break() {
        let none = None;
        let inc = incident(Status::Open, &[], &["core"], Some("s0"));
        match decide(&facts("core", &none, true), Some(&inc), Some(true)) {
            Class::Inherited { note, .. } => assert!(note.contains("no test ids"), "{note}"),
            other => panic!("{other:?}"),
        }
        // Not suspect: the session touched the group.
        assert_eq!(
            decide(&facts("core", &none, false), Some(&inc), Some(true)),
            Class::Task { note: None }
        );
        // Not one of the incident's red groups.
        assert_eq!(
            decide(&facts("py", &none, true), Some(&inc), Some(true)),
            Class::Task { note: None }
        );
        // The incident was last checked at an older master head.
        let mut old = inc.clone();
        old.fresh = false;
        let note = task_note(decide(&facts("core", &none, true), Some(&old), Some(true)));
        assert!(note.contains("re-checked"), "{note}");
        // The branch predates the break.
        let note = task_note(decide(&facts("core", &none, true), Some(&inc), Some(false)));
        assert!(note.contains("rebase"), "{note}");
    }

    #[tokio::test]
    async fn an_exhausted_shared_deadline_still_gets_an_ancestry_answer() {
        // The deadline is already spent (earlier git reads ate it): the probe still gets its floor.
        let here = Path::new(env!("CARGO_MANIFEST_DIR"));
        assert_eq!(ancestry(here, "HEAD", Instant::now()).await, Some(true));
    }

    #[test]
    fn an_empty_id_set_counts_as_no_ids() {
        let empty = failed(&[]);
        let inc = incident(Status::Open, &["a::boom"], &["core"], Some("s0"));
        assert!(matches!(
            decide(&facts("core", &empty, true), Some(&inc), Some(true)),
            Class::Inherited { .. }
        ));
    }

    #[test]
    fn the_split_separates_inherited_ids_from_own_ids_and_any_own_id_blocks() {
        let row = incident(Status::Open, &["a::boom"], &["core"], None);
        let ids = failed(&["a::boom", "a::mine"]);

        let (inherited, own) = split_ids(ids.as_ref(), Some(&row), None);

        assert!(inherited.iter().eq(["a::boom"]));
        assert!(own.iter().eq(["a::mine"]));
        let class = decide(&facts("core", &ids, true), Some(&row), None);
        assert!(matches!(class, Class::Task { .. }), "{class:?}");
    }

    #[test]
    fn a_capped_or_truncated_set_is_never_a_match() {
        for cap in ["unnamed failed tests", "... and 3 more"] {
            let whole = incident(Status::Open, &["a::boom"], &["core"], None);
            let cut = incident(Status::Open, &["a::boom", cap], &["core"], None);
            let named = failed(&["a::boom"]);
            let short = failed(&["a::boom", cap]);
            for (row, ids) in [(&cut, &named), (&whole, &short), (&cut, &short)] {
                let split = split_ids(ids.as_ref(), Some(row), None);
                assert!(split.0.is_empty() && split.1.is_empty(), "{split:?}");
                let class = decide(&facts("core", ids, true), Some(row), None);
                assert!(matches!(class, Class::Task { .. }), "{class:?}");
            }
        }
    }

    #[test]
    fn without_an_incident_only_a_suspect_group_is_probed() {
        let ids = failed(&["a::boom"]);
        assert_eq!(
            decide(&facts("core", &ids, true), None, None),
            Class::NeedsProbe
        );
        assert_eq!(
            decide(&facts("core", &ids, false), None, None),
            Class::Task { note: None }
        );
    }

    #[test]
    fn a_probe_in_flight_makes_a_suspect_group_pending_and_leaves_the_rest() {
        let ids = failed(&["a::boom"]);
        let probing = incident(Status::Probing, &[], &[], None);
        assert_eq!(
            decide(&facts("core", &ids, true), Some(&probing), None),
            Class::Pending {
                task_id: 7,
                reprobe: false
            }
        );
        assert_eq!(
            decide(&facts("core", &ids, false), Some(&probing), None),
            Class::Task { note: None }
        );
    }

    #[test]
    fn a_ticket_is_inherited_only_when_every_failed_unit_is() {
        let inh = Class::Inherited {
            task_id: 7,
            note: String::new(),
        };
        let task = Class::Task { note: None };
        assert!(only_inherited(&[inh.clone(), inh.clone()]));
        assert!(!only_inherited(&[inh, task]));
        assert!(!only_inherited(&[]));
    }
}
