//! The id-by-id split of a red against the master incident: what is stored per unit, what the tree
//! gate's ticket shows of it, and the "fixed on the integration branch" note for a stale base.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Instant;

use chrono::{DateTime, Utc};
use serde_json::Value;
use sqlx::SqlitePool;

use super::{
    Class, Classification, GIT_BUDGET, Incident, UnitClass, contains, detail_strings, is_capped,
    persist, short, split_ids,
};
use crate::task_claims::{TaskKey, TaskRow, store};
use crate::verify::exec::Executor;
use crate::verify::failures::Failures;
use crate::verify::merge_base_proof::{self, BaseProof, OwnReds, Step, Target};
use crate::verify::plan::Ticket;
use crate::verify::runs as verify_runs;
use crate::verify::store::RequestRow;

/// The ids of `entry`'s unit that no live incident holds.
pub(super) fn failed_unit_ids(ticket: &Ticket, entry: &UnitClass) -> BTreeSet<String> {
    ticket
        .units
        .get(entry.index)
        .and_then(|unit| unit.failed_tests.as_ref())
        .into_iter()
        .flatten()
        .filter(|id| !entry.inherited_ids.contains(*id))
        .cloned()
        .collect()
}

/// One entry per unit in `indexes`, carrying its split against `row`; the class is the caller's.
pub(super) async fn split_units(
    stored: &mut Classification,
    ticket: &Ticket,
    indexes: &[usize],
    row: Option<&TaskRow>,
    worktree: &Path,
) -> Vec<UnitClass> {
    let incident = row.map(|row| Incident::from_row(row, true));
    let since = incident.as_ref().and_then(|i| i.red_since_sha.clone());
    let branch_has = match since {
        // Unreadable ancestry splits nothing.
        Some(since) => Some(
            contains(stored, worktree, &since, Instant::now() + GIT_BUDGET)
                .await
                .unwrap_or(false),
        ),
        None => None,
    };
    indexes
        .iter()
        .map(|&index| {
            let failures = ticket.units[index]
                .failed_tests
                .as_ref()
                .map(|ids| Failures {
                    tests: ids.iter().cloned().collect(),
                    files: BTreeSet::new(),
                });
            let (inherited_ids, own_ids) =
                split_ids(failures.as_ref(), incident.as_ref(), branch_has);
            UnitClass {
                index,
                class: Class::Task { note: None },
                inherited_ids,
                own_ids,
            }
        })
        .collect()
}

async fn integration_name(pool: &SqlitePool, project_id: &str, project_root: &Path) -> String {
    let deadline = Instant::now() + GIT_BUDGET;
    crate::execution::land::integration_branch(pool, project_id, project_root, deadline)
        .await
        .map(|branch| branch.as_str().to_owned())
        .unwrap_or_else(|_| "the integration branch".to_owned())
}

/// `(detail, green sha)` of the last master-red incident a green gate closed.
async fn last_green_incident(pool: &SqlitePool, project_id: &str) -> Option<(Value, String)> {
    let (detail, note): (String, String) = sqlx::query_as(
        "SELECT detail, close_note FROM task_claims WHERE project_id = ? AND task_key = ? \
         AND status = 'done' AND close_note LIKE 'green %' ORDER BY closed_at DESC, id DESC LIMIT 1",
    )
    .bind(project_id)
    .bind(TaskKey::master_red().to_string())
    .fetch_optional(pool)
    .await
    .inspect_err(|error| tracing::warn!(%error, "verify: cannot read the closed incident"))
    .ok()??;
    Some((
        serde_json::from_str(&detail).ok()?,
        store::green_sha(&note)?,
    ))
}

/// The stale base: every one of `ids` was red under the last incident a green gate closed, and the
/// verified HEAD does not contain that fix. It only explains the red, which stays blocking.
pub(super) async fn stale_note(
    pool: &SqlitePool,
    stored: &mut Classification,
    project_id: &str,
    project_root: &Path,
    worktree: &Path,
    ids: BTreeSet<String>,
) -> Option<String> {
    if ids.is_empty() || ids.iter().any(|id| is_capped(id)) {
        return None;
    }
    let (detail, fix) = last_green_incident(pool, project_id).await?;
    let red: BTreeSet<String> = detail_strings(&detail, "red_tests").into_iter().collect();
    if red.iter().any(|id| is_capped(id)) || !ids.is_subset(&red) {
        return None;
    }
    if contains(stored, worktree, &fix, Instant::now() + GIT_BUDGET).await? {
        return None;
    }
    let name = integration_name(pool, project_id, project_root).await;
    Some(format!("fixed on {name} at {}, merge it", short(&fix)))
}

pub(super) fn add_note(ticket: &mut Ticket, text: &str) {
    ticket.note = Some(match ticket.note.take() {
        Some(old) if old.contains(text) => old,
        Some(old) if !old.is_empty() => format!("{old}; {text}"),
        _ => text.to_owned(),
    });
}

/// Whether `line` names `id` as a whole token.
fn names_id(line: &str, id: &str) -> bool {
    let word = |c: char| c.is_alphanumeric() || c == '_';
    line.match_indices(id).any(|(at, _)| {
        let before = line[..at].chars().next_back();
        let after = &line[at + id.len()..];
        !before.is_some_and(|c| word(c) || c == ':')
            && !after.starts_with("::")
            && !after.chars().next().is_some_and(word)
    })
}

/// `tail` without its `failed tests: N` lists (the gate reprints them from `failed_tests`) and
/// without any line naming an inherited id.
fn without_inherited(tail: &str, inherited: &BTreeSet<String>) -> String {
    let mut inside = false;
    tail.split_inclusive('\n')
        .filter(|line| {
            let text = line.trim();
            let header = text
                .strip_prefix("failed tests: ")
                .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()));
            inside = header
                || (inside
                    && ((text.starts_with("in ") && text.contains(": "))
                        || text.starts_with("... and ")));
            !inside && !inherited.iter().any(|id| names_id(text, id))
        })
        .collect()
}

/// Moves the ids the merge-base proof proves from own to inherited. `false` while the proof runs,
/// which leaves the ticket undecided.
async fn merge_base_step(
    pool: &SqlitePool,
    executor: Option<&Arc<Executor>>,
    target: &Target<'_>,
    ticket: &Ticket,
    failed: &[usize],
    stored: &mut Classification,
) -> bool {
    let units: Vec<OwnReds> = stored
        .classes
        .iter()
        .filter_map(|entry| {
            let unit = ticket.units.get(entry.index)?;
            Some(OwnReds {
                index: entry.index,
                group: unit.group.clone()?,
                ids: failed_unit_ids(ticket, entry),
                output_tail: unit.output_tail.clone().unwrap_or_default(),
                failed_files: unit.failed_files.clone(),
            })
        })
        .filter(|unit| !unit.ids.is_empty())
        .collect();
    if units.is_empty() {
        return true;
    }
    let state = stored.base_proof.clone();
    match merge_base_proof::step(pool, executor, target, units, state.as_ref()).await {
        Step::Idle => true,
        Step::Pending => false,
        Step::Launch(launch) => {
            // Recorded before it starts, so that no read takes it for never asked.
            stored.base_proof = Some(BaseProof {
                sha: launch.sha.clone(),
                ..BaseProof::default()
            });
            persist(pool, target.ticket, stored).await;
            launch.spawn();
            false
        }
        Step::Done { sha, proven } => {
            let ids_of = |index: usize| {
                ticket.units[index]
                    .failed_tests
                    .iter()
                    .flatten()
                    .cloned()
                    .collect::<BTreeSet<String>>()
            };
            let measured = !ticket.units.iter().any(|unit| {
                matches!(
                    unit.status.as_str(),
                    "errored" | "infra" | "unknown" | "superseded"
                )
            });
            let all_proven = measured
                && failed.iter().all(|&index| {
                    let ids = ids_of(index);
                    !ids.is_empty() && proven.get(&index).is_some_and(|got| ids.is_subset(got))
                });
            for entry in &mut stored.classes {
                let Some(got) = proven.get(&entry.index) else {
                    continue;
                };
                entry.inherited_ids.extend(got.iter().cloned());
                entry.own_ids.retain(|id| !got.contains(id));
                // Wholly the base's: a "merge the fix" note does not describe it.
                if ids_of(entry.index).is_subset(&entry.inherited_ids) {
                    entry.class = Class::Task { note: None };
                }
            }
            let excused = measured
                && !proven.is_empty()
                && failed.iter().all(|&index| {
                    let ids = ids_of(index);
                    !ids.is_empty()
                        && stored
                            .classes
                            .iter()
                            .any(|e| e.index == index && ids.is_subset(&e.inherited_ids))
                });
            stored.base_proof = Some(BaseProof {
                sha,
                finished: true,
                proved: !proven.is_empty(),
                all_proven,
                excused,
            });
            persist(pool, target.ticket, stored).await;
            true
        }
    }
}

/// The tree gate's ticket. Its units are not classified; a red split between the branch and master
/// keeps only the own ids, and gains a failed unit with no test ids that says what was left out.
/// That unit is also what keeps every excuse off the ticket (RED proof, master-red, quarantine,
/// pre-existing): each of them needs all failed units to vouch for themselves.
pub(super) async fn gate_view(
    pool: &SqlitePool,
    executor: Option<&Arc<Executor>>,
    request: &RequestRow,
    ticket: &mut Ticket,
    now: DateTime<Utc>,
) -> Result<(), String> {
    if !ticket.done || ticket.verdict.as_deref() != Some("failed") {
        return Ok(());
    }
    let failed: Vec<usize> = (0..ticket.units.len())
        .filter(|&i| ticket.units[i].status == verify_runs::STATUS_FAILED)
        .collect();
    let Some(&first) = failed.first() else {
        return Ok(());
    };
    let project_id = request.project_id.as_str();
    let project_root = crate::inspect::project_root(pool, project_id)
        .await
        .map_err(|error| error.to_string())?
        .map(PathBuf::from)
        .ok_or_else(|| format!("project {project_id} has no root recorded"))?;
    let worktree = Path::new(&request.worktree);
    let mut stored: Classification = request
        .classification
        .as_deref()
        .and_then(|raw| serde_json::from_str(raw).ok())
        .unwrap_or_default();
    // A stored split that excuses or explains nothing is computed again: an incident may open, or
    // gain ids, before the next read.
    let settled = stored.classes.iter().any(|entry| {
        !entry.inherited_ids.is_empty() || matches!(entry.class, Class::Task { note: Some(_) })
    });
    if !settled {
        let row = store::live_by_key(pool, project_id, &TaskKey::master_red(), now)
            .await
            .map_err(|error| error.to_string())?;
        let mut entries = split_units(&mut stored, ticket, &failed, row.as_ref(), worktree).await;
        for entry in &mut entries {
            let ids = failed_unit_ids(ticket, entry);
            let note =
                stale_note(pool, &mut stored, project_id, &project_root, worktree, ids).await;
            entry.class = Class::Task { note };
        }
        // Own ids alone are a split too: `unit_split` reads it.
        let found = entries.iter().any(|entry| {
            !entry.inherited_ids.is_empty()
                || !entry.own_ids.is_empty()
                || entry.class != Class::Task { note: None }
        });
        stored.classes = entries;
        if found {
            persist(pool, request.id, &stored).await;
        }
    }
    let target = request.base.as_deref().map(|base| Target {
        ticket: request.id,
        project_id,
        project_root: &project_root,
        worktree,
        base,
    });
    if let Some(target) = target
        && !merge_base_step(pool, executor, &target, ticket, &failed, &mut stored).await
    {
        ticket.done = false;
        ticket.verdict = None;
        add_note(ticket, "waiting for the merge-base proof");
        return Ok(());
    }
    // Every failed unit wholly inherited is left as it is, for `master_red_note` to judge.
    let mixed = stored.classes.iter().any(|e| !e.inherited_ids.is_empty())
        && stored
            .classes
            .iter()
            .any(|e| e.inherited_ids.is_empty() || !e.own_ids.is_empty());
    let mut lines: Vec<String> = Vec::new();
    let mut left_out = 0;
    for entry in &stored.classes {
        let Some(unit) = ticket.units.get_mut(entry.index) else {
            continue;
        };
        if let Class::Task { note: Some(note) } = &entry.class {
            unit.not_inherited = Some(note.clone());
            if !lines.contains(note) {
                lines.push(note.clone());
            }
        }
        if mixed && !entry.inherited_ids.is_empty() {
            left_out += entry.inherited_ids.len();
            unit.failed_tests = Some(entry.own_ids.iter().cloned().collect());
            unit.output_tail = unit
                .output_tail
                .as_deref()
                .map(|tail| without_inherited(tail, &entry.inherited_ids));
        }
    }
    for note in &lines {
        add_note(ticket, note);
    }
    if left_out > 0 {
        let name = integration_name(pool, project_id, &project_root).await;
        let or_base = match &stored.base_proof {
            Some(proof) if proof.proved => " or at your merge-base",
            _ => "",
        };
        lines.push(format!(
            "{left_out} inherited failed test(s) left out: already red on {name}{or_base}, do not fix them"
        ));
    }
    if lines.is_empty() {
        return Ok(());
    }
    let mut notice = ticket.units[first].clone();
    notice.output_tail = Some(lines.join("\n"));
    notice.failed_tests = None;
    notice.failed_files.clear();
    notice.already_failing = None;
    notice.inherited = None;
    notice.not_inherited = None;
    ticket.units.push(notice);
    Ok(())
}
