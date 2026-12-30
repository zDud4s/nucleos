//! Daemon-side openers and closers for machine tickets (`migration:`, `fmt:`, `conflict:`,
//! `direct-write:`). An agent
//! cannot declare these keys (`store::report` refuses them); the daemon opens them when a detector
//! sees the problem and closes them when the detector sees it gone.

use std::collections::BTreeMap;
use std::path::Path;

use chrono::{DateTime, Utc};
use serde_json::{Value, json};
use sqlx::SqlitePool;

use super::{Closer, NewTask, Reporter, TaskKey, TaskKind, TaskRow};
use super::{keys, offers, report_gate, store};
use crate::execution::vcs::Op;

/// Opens the ticket for `key`, or adds one more report to the live one: the same problem seen twice
/// is one ticket with two reports, never two tickets. The daemon is the reporter. The paths are
/// hints only: a machine ticket never guards a file.
pub async fn open_machine_ticket(
    pool: &SqlitePool,
    project_id: &str,
    key: TaskKey,
    title: String,
    detail: Value,
    hint_paths: Vec<String>,
    now: DateTime<Utc>,
) -> sqlx::Result<TaskRow> {
    let report_text = title.clone();
    open_machine_ticket_reporting(
        pool,
        project_id,
        key,
        title,
        report_text,
        detail,
        hint_paths,
        now,
    )
    .await
}

/// [`open_machine_ticket`] with its own report text, for a ticket whose launch goal needs more than
/// the title (the goal is built from the title and the stored reports only).
#[allow(clippy::too_many_arguments)]
async fn open_machine_ticket_reporting(
    pool: &SqlitePool,
    project_id: &str,
    key: TaskKey,
    title: String,
    report_text: String,
    detail: Value,
    hint_paths: Vec<String>,
    now: DateTime<Utc>,
) -> sqlx::Result<TaskRow> {
    // The daemon re-detects the same problem every tick: the gate holds back a repeat.
    if let Some(held) = report_gate::gate(pool, project_id, &key, &detail, now).await? {
        return Ok(held);
    }
    let new = NewTask {
        key,
        kind: TaskKind::Incident,
        title,
        detail,
        guard_paths: Vec::new(),
        hint_paths,
    };
    let outcome = store::report(
        pool,
        project_id,
        new,
        &Reporter::Daemon("daemon"),
        &report_text,
        &[],
        false,
        None,
        now,
    )
    .await?;
    // Only a new ticket is routed: one more report on a live ticket leaves its offer as it is.
    if outcome.created {
        offers::route_or_warn(pool, outcome.task.id, now).await;
    }
    Ok(outcome.task)
}

/// Opens (or reports again) the one ticket of run `origin`, a run a verify-wake continuation ended
/// on without finishing: the continuation was refused tool calls nobody could approve. The key is
/// `topic:verify-undone-run-<origin>`, so a second continuation of the same run adds a report to
/// the live ticket instead of opening another. `report_text` is what the launch goal carries.
pub async fn open_verify_undone_ticket(
    pool: &SqlitePool,
    project_id: &str,
    origin: i64,
    title: String,
    report_text: String,
    detail: Value,
    now: DateTime<Utc>,
) -> sqlx::Result<TaskRow> {
    let key = keys::normalize(&format!("topic:verify-undone-run-{origin}"), Path::new(""))
        .map_err(|error| sqlx::Error::Protocol(error.to_string()))?;
    open_machine_ticket_reporting(
        pool,
        project_id,
        key,
        title,
        report_text,
        detail,
        Vec::new(),
        now,
    )
    .await
}

/// Closes the live ticket for `key` by resolution (`Closer::Resolved`). `false` when there is none.
pub async fn close_machine_ticket(
    pool: &SqlitePool,
    project_id: &str,
    key: &TaskKey,
    note: &str,
    now: DateTime<Utc>,
) -> sqlx::Result<bool> {
    let Some(row) = store::live_by_key(pool, project_id, key, now).await? else {
        return Ok(false);
    };
    store::done(pool, row.id, Closer::Resolved, note, now).await
}

/// The key of the conflict between `source` and `target`, through the one normaliser every key
/// goes through. A `conflict:` key has no path in it, so the project root plays no part.
fn conflict_key(source: &str, target: &str) -> Option<TaskKey> {
    keys::normalize(&format!("conflict:{source}->{target}"), Path::new("")).ok()
}

/// One escalated merge as the conflict opener reads it.
#[derive(sqlx::FromRow)]
struct EscalatedMerge {
    id: i64,
    project_id: String,
    op: String,
    args: String,
    resolution_attempts: i64,
    live: bool,
    state: String,
}

/// The escalated merges of one `(project, source, target)`.
#[derive(Default)]
struct ConflictGroup {
    request_ids: Vec<i64>,
    attempts: i64,
    any_live: bool,
    /// `status/resolution_run_id` of each request: the resolver state the `sig` hashes.
    states: Vec<String>,
}

/// Opens (or reports again) `conflict:<source>-><target>` for every escalated merge the resolver
/// has given up on, one ticket per `(project, source, target)` per call. A conflict qualifies when
/// its attempts are spent (`resolution_attempts >= max_attempts`) and no resolution run of it is
/// live, or when the same request was escalated twice or more, whatever the count.
///
/// The rows are the ones `next_conflict` in `resolver.rs` would consider: `escalated`, `merge`,
/// not from a resolution, unsettled, and with no later success of the same request. A run is live
/// as `next_conflict` reads it: `running` or `awaiting_approval`. Returns how many tickets were
/// opened or reported.
pub async fn open_conflict_tickets(
    pool: &SqlitePool,
    max_attempts: i64,
    now: DateTime<Utc>,
) -> sqlx::Result<u64> {
    let rows: Vec<EscalatedMerge> = sqlx::query_as(
        "SELECT conflict.id, conflict.project_id, conflict.op, conflict.args,
                conflict.resolution_attempts,
                EXISTS (
                    SELECT 1 FROM runs
                     WHERE runs.id = conflict.resolution_run_id
                       AND runs.status IN ('running', 'awaiting_approval')
                ) AS live,
                conflict.status || '/' || COALESCE(conflict.resolution_run_id, 0) AS state
           FROM vcs_requests AS conflict
          WHERE conflict.status = 'escalated'
            AND conflict.op = 'merge'
            AND conflict.from_resolution = 0
            AND conflict.settled_at IS NULL
            AND NOT EXISTS (
                SELECT 1 FROM vcs_requests AS settled
                 WHERE settled.project_id = conflict.project_id
                   AND settled.args = conflict.args
                   AND settled.status = 'succeeded'
                   AND settled.id > conflict.id
            )
          ORDER BY conflict.id",
    )
    .fetch_all(pool)
    .await?;
    let mut groups: BTreeMap<(String, String, String), ConflictGroup> = BTreeMap::new();
    for row in rows {
        let Ok(Op::Merge { source, target }) = Op::from_stored(&row.op, &row.args) else {
            continue;
        };
        let group = groups
            .entry((
                row.project_id,
                source.as_str().to_owned(),
                target.as_str().to_owned(),
            ))
            .or_default();
        group.request_ids.push(row.id);
        group.attempts = group.attempts.max(row.resolution_attempts);
        group.any_live |= row.live;
        group.states.push(row.state);
    }
    let mut reported = 0;
    for ((project_id, source, target), group) in groups {
        let exhausted = group.attempts >= max_attempts && !group.any_live;
        let repeated = group.request_ids.len() >= 2;
        if !exhausted && !repeated {
            continue;
        }
        let Some(key) = conflict_key(&source, &target) else {
            tracing::warn!(%source, %target, "tasks: a conflict whose branches make no ticket key");
            continue;
        };
        // The branch shas are not known here (no repo access): the sig hashes the resolver state.
        let ids = format!("{:?}", group.request_ids);
        let attempts = group.attempts.to_string();
        let live = group.any_live.to_string();
        let mut parts = vec![
            project_id.as_str(),
            source.as_str(),
            target.as_str(),
            ids.as_str(),
            attempts.as_str(),
            live.as_str(),
        ];
        parts.extend(group.states.iter().map(String::as_str));
        let sig = report_gate::sig_of(&parts);
        let title = format!("merge {source} into {target} conflicts and the resolver gave up");
        // A merge into `fix/ticket-N` is the fix of ticket N failing to land. A ticket of its own
        // would launch a tree whose merge can conflict the same way: a cascade. It becomes one
        // report on ticket N instead, and with no live ticket N it opens nothing.
        if let Some(fixed) = fix_branch_ticket(&target) {
            let mut conn = pool.acquire().await?;
            let row = store::row_by_id(&mut conn, fixed).await?;
            drop(conn);
            let live = match row {
                Some(row) if row.project_id == project_id => {
                    store::live_by_key(pool, &project_id, &row.key, now).await?
                }
                _ => None,
            };
            let Some(parent) = live else {
                // Nothing here can act on it, and left open it would be read again every tick:
                // settle it once, with the reason on the row.
                let mut settled = 0;
                for id in &group.request_ids {
                    if crate::execution::vcs::settle(pool, *id, "no-live-ticket").await? {
                        settled += 1;
                    }
                }
                tracing::info!(%source, %target, settled, "tasks: a conflict into a fix branch with no live ticket, settled with none opened");
                continue;
            };
            if report_exists(pool, parent.id, &title).await? {
                continue;
            }
            open_machine_ticket_reporting(
                pool,
                &project_id,
                parent.key,
                parent.title,
                title,
                parent.detail,
                Vec::new(),
                now,
            )
            .await?;
            reported += 1;
            continue;
        }
        open_machine_ticket(
            pool,
            &project_id,
            key,
            title,
            json!({ "request_ids": group.request_ids, "attempts": group.attempts, "sig": sig }),
            Vec::new(),
            now,
        )
        .await?;
        reported += 1;
    }
    Ok(reported)
}

/// Opens `conflict:<source>-><target>` for a tree landing that conflicts and that no resolver took
/// within the grace. The detail carries the landing's `request_id`; the same request seen again
/// adds no new report (`sig`). Fail-soft on keys: branches that make no key open nothing.
pub async fn open_landing_conflict(
    pool: &SqlitePool,
    project_id: &str,
    source: &str,
    target: &str,
    request_id: i64,
    now: DateTime<Utc>,
) -> sqlx::Result<bool> {
    let Some(key) = conflict_key(source, target) else {
        return Ok(false);
    };
    // A branch that already has a live ticket (its own fix ticket, or an open conflict of the same
    // source) takes the new conflict as one more report: a ticket of its own would launch another
    // tree on `fix/ticket-<id>` whose landing can conflict again, a chain of tickets.
    if let Some(parent) = landing_parent(pool, project_id, source, target, now).await? {
        let text = format!(
            "landing {source} into {target} conflicts and no resolver took it (request {request_id})"
        );
        if !report_exists(pool, parent.id, &text).await? {
            let new = NewTask {
                key: parent.key,
                kind: TaskKind::Incident,
                title: parent.title,
                detail: json!({ "landing_conflict": {
                    "source": source, "target": target, "request_id": request_id,
                } }),
                guard_paths: Vec::new(),
                hint_paths: Vec::new(),
            };
            store::report(
                pool,
                project_id,
                new,
                &Reporter::Daemon("daemon"),
                &text,
                &[],
                false,
                None,
                now,
            )
            .await?;
        }
        return Ok(true);
    }
    let ids = format!("[{request_id}]");
    let sig = report_gate::sig_of(&[project_id, source, target, ids.as_str()]);
    let title = format!("landing {source} into {target} conflicts and no resolver took it");
    // A branch that is the fix of a live ticket (`fix/ticket-N`, the one its tree works on) already
    // has an owner: the conflict is one more report on that ticket, not a second ticket.
    if let Some(parent) = live_branch_owner(pool, project_id, source, target, now).await? {
        if !report_exists(pool, parent.id, &title).await? {
            open_machine_ticket_reporting(
                pool,
                project_id,
                parent.key,
                parent.title,
                title,
                parent.detail,
                Vec::new(),
                now,
            )
            .await?;
        }
        return Ok(true);
    }
    open_machine_ticket(
        pool,
        project_id,
        key,
        title,
        json!({ "request_ids": [request_id], "request_id": request_id, "sig": sig }),
        Vec::new(),
        now,
    )
    .await?;
    Ok(true)
}

/// The ticket that carries the owner's approval request for a conflict in governed files: the
/// ticket the conflict already has, else a new `conflict:` one. `describe` words the request for
/// that ticket's id. Never routed to a tree: the resolver takes the conflict once the paths are
/// approved. `None` when the branches make no key.
#[allow(clippy::too_many_arguments)]
pub async fn open_governed_ask(
    pool: &SqlitePool,
    project_id: &str,
    source: &str,
    target: &str,
    request_id: i64,
    paths: &[String],
    describe: impl FnOnce(i64) -> String + Send,
    now: DateTime<Utc>,
) -> sqlx::Result<Option<i64>> {
    let Some(key) = conflict_key(source, target) else {
        return Ok(None);
    };
    let detail = json!({ "governed_approval": { "request_id": request_id, "paths": paths } });
    let report = |key, title, detail, text: String| async move {
        let new = NewTask {
            key,
            kind: TaskKind::Incident,
            title,
            detail,
            guard_paths: Vec::new(),
            hint_paths: Vec::new(),
        };
        store::report(
            pool,
            project_id,
            new,
            &Reporter::Daemon("daemon"),
            &text,
            &[],
            false,
            None,
            now,
        )
        .await
    };
    let mut parent = landing_parent(pool, project_id, source, target, now).await?;
    if parent.is_none() {
        parent = live_branch_owner(pool, project_id, source, target, now).await?;
    }
    let ticket = match parent {
        Some(row) => row,
        None => {
            let title =
                format!("merge {source} into {target} conflicts in files that need approval");
            report(key, title.clone(), detail.clone(), title)
                .await?
                .task
        }
    };
    let id = ticket.id;
    let text = format!("{} (request {request_id})", describe(id));
    if !report_exists(pool, id, &text).await? {
        report(ticket.key, ticket.title, detail, text).await?;
    }
    Ok(Some(id))
}

/// The live ticket that owns `source` or `target` as its `fix/ticket-N` branch, if any.
async fn live_branch_owner(
    pool: &SqlitePool,
    project_id: &str,
    source: &str,
    target: &str,
    now: DateTime<Utc>,
) -> sqlx::Result<Option<TaskRow>> {
    for branch in [source, target] {
        let Some(id) = fix_branch_ticket(branch) else {
            continue;
        };
        let mut conn = pool.acquire().await?;
        let row = store::row_by_id(&mut conn, id).await?;
        drop(conn);
        if let Some(row) = row.filter(|row| row.project_id == project_id)
            && let Some(live) = store::live_by_key(pool, project_id, &row.key, now).await?
        {
            return Ok(Some(live));
        }
    }
    Ok(None)
}

/// The live ticket a landing conflict of `source` attaches to instead of opening a new one: the
/// ticket `source` carries the fix of (`branch_ticket`, into any target), else the live ticket of
/// this exact `source` into `target`. `None` when neither exists.
async fn landing_parent(
    pool: &SqlitePool,
    project_id: &str,
    source: &str,
    target: &str,
    now: DateTime<Utc>,
) -> sqlx::Result<Option<TaskRow>> {
    if let Some(fixed) = branch_ticket(source) {
        let mut conn = pool.acquire().await?;
        let row = store::row_by_id(&mut conn, fixed).await?;
        drop(conn);
        if let Some(row) = row
            && row.project_id == project_id
            && let Some(live) = store::live_by_key(pool, project_id, &row.key, now).await?
        {
            return Ok(Some(live));
        }
    }
    // A sibling is the very same merge: the exact `conflict:<source>-><target>` key. The same
    // source into another target is a different merge and opens its own ticket.
    let Some(key) = conflict_key(source, target) else {
        return Ok(None);
    };
    store::live_by_key(pool, project_id, &key, now).await
}

/// The ticket a branch carries the work of: `N` of `fix/ticket-N`, or of a tree's
/// `tree/ticket-N-<k>/...` branch.
pub(in crate::task_claims) fn branch_ticket(branch: &str) -> Option<i64> {
    if let Some(fixed) = fix_branch_ticket(branch) {
        return Some(fixed);
    }
    branch
        .strip_prefix("tree/ticket-")?
        .split('-')
        .next()?
        .parse()
        .ok()
}

/// The source branch of a `conflict:<source>-><target>` key.
pub(in crate::task_claims) fn conflict_source(key: &str) -> Option<&str> {
    key.strip_prefix("conflict:")?
        .split_once("->")
        .map(|(source, _)| source)
}

/// `N` of a `fix/ticket-N` branch: the ticket that branch carries the fix of.
fn fix_branch_ticket(target: &str) -> Option<i64> {
    target.strip_prefix("fix/ticket-")?.parse().ok()
}

/// Whether ticket `task_id` already carries a report with exactly this text.
pub(super) async fn report_exists(
    pool: &SqlitePool,
    task_id: i64,
    text: &str,
) -> sqlx::Result<bool> {
    sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM task_claim_reports WHERE task_id = ? AND detail = ?)",
    )
    .bind(task_id)
    .bind(text)
    .fetch_one(pool)
    .await
}

/// Closes `conflict:<source>-><target>` after a merge of exactly those branches succeeded.
/// `false` when there was no live ticket for it.
pub async fn close_conflict(
    pool: &SqlitePool,
    project_id: &str,
    source: &str,
    target: &str,
    now: DateTime<Utc>,
) -> sqlx::Result<bool> {
    let Some(key) = conflict_key(source, target) else {
        return Ok(false);
    };
    close_machine_ticket(pool, project_id, &key, "merge succeeded", now).await
}

/// The `(project, source, target)` of the merge request `request_id`, when it is a merge.
pub async fn merge_of_request(
    pool: &SqlitePool,
    request_id: i64,
) -> sqlx::Result<Option<(String, String, String)>> {
    let row: Option<(String, String, String)> =
        sqlx::query_as("SELECT project_id, op, args FROM vcs_requests WHERE id = ?")
            .bind(request_id)
            .fetch_optional(pool)
            .await?;
    Ok(
        row.and_then(|(project, op, args)| match Op::from_stored(&op, &args) {
            Ok(Op::Merge { source, target }) => Some((
                project,
                source.as_str().to_owned(),
                target.as_str().to_owned(),
            )),
            _ => None,
        }),
    )
}

/// Opens `conflict:<source>-><target>` for one landing the tree gave up waiting on a resolver for.
/// It runs before the row is settled (a settled row is no longer an escalated merge, so
/// [`open_conflict_tickets`] would never see it). `false` when the request is not a merge.
pub async fn open_land_conflict(
    pool: &SqlitePool,
    request_id: i64,
    now: DateTime<Utc>,
) -> sqlx::Result<bool> {
    let Some((project_id, source, target)) = merge_of_request(pool, request_id).await? else {
        return Ok(false);
    };
    let Some(key) = conflict_key(&source, &target) else {
        return Ok(false);
    };
    let sig = report_gate::sig_of(&[project_id.as_str(), source.as_str(), target.as_str()]);
    open_machine_ticket(
        pool,
        &project_id,
        key,
        format!("landing {source} into {target} conflicts and no resolver took it"),
        json!({ "request_ids": [request_id], "landing": true, "sig": sig }),
        Vec::new(),
        now,
    )
    .await?;
    Ok(true)
}

/// Closes the conflict ticket of the landing request `request_id` once it landed.
pub async fn close_land_conflict(
    pool: &SqlitePool,
    request_id: i64,
    now: DateTime<Utc>,
) -> sqlx::Result<bool> {
    let Some((project_id, source, target)) = merge_of_request(pool, request_id).await? else {
        return Ok(false);
    };
    close_conflict(pool, &project_id, &source, &target, now).await
}

/// `group` as the crate part of a `fmt:` key: lowercased, and every character outside
/// `[a-z0-9_-]` dropped, which is the alphabet `keys::normalize` accepts there.
fn fmt_slug(group: &str) -> Option<String> {
    let slug: String = group
        .trim()
        .to_ascii_lowercase()
        .chars()
        .filter(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || *c == '_' || *c == '-')
        .collect();
    (!slug.is_empty()).then_some(slug)
}

/// The program name of `argv[0]`: no directory, no `.exe`.
fn program_name(program: &str) -> String {
    let base = program.rsplit(['/', '\\']).next().unwrap_or(program);
    let lower = base.to_ascii_lowercase();
    lower.strip_suffix(".exe").unwrap_or(&lower).to_owned()
}

/// The crate slug of a `fmt:` ticket for a unit of `group` that ran `argv`, when that unit is a
/// format step: `cargo fmt ...` (`scripts/gates.sh` runs `cargo fmt --all -- --check`), any
/// `rustfmt ...`, or any `gofmt ...`. `None` for every other step and for an empty group.
pub fn fmt_unit_key(group: &str, argv: &[String]) -> Option<String> {
    let program = program_name(argv.first()?);
    let format_step = match program.as_str() {
        "cargo" => argv.get(1).map(String::as_str) == Some("fmt"),
        "rustfmt" | "gofmt" => true,
        _ => false,
    };
    if !format_step {
        return None;
    }
    fmt_slug(group)
}

/// The key `fmt:<target>:<group slug>`, through the one normaliser every key goes through. A
/// `fmt:` key has no path in it, so the project root plays no part.
fn fmt_key(target: &str, group: &str) -> Option<TaskKey> {
    let slug = fmt_slug(group)?;
    keys::normalize(&format!("fmt:{target}:{slug}"), Path::new("")).ok()
}

/// `sha` cut to the twelve characters a close note shows.
fn short_sha(sha: &str) -> &str {
    sha.get(..12).unwrap_or(sha)
}

/// Opens (or reports again) `fmt:<target>:<group slug>`: the format check of `group` failed on
/// `target` at `sha`. A group that makes no key (nothing of `[a-z0-9_-]` in it) is a protocol
/// error, since the caller is expected to have passed it through [`fmt_unit_key`] first.
pub async fn open_fmt_ticket(
    pool: &SqlitePool,
    project_id: &str,
    target: &str,
    group: &str,
    sha: &str,
    now: DateTime<Utc>,
) -> sqlx::Result<TaskRow> {
    let Some(key) = fmt_key(target, group) else {
        return Err(sqlx::Error::Protocol(format!(
            "no fmt ticket key for target '{target}' and group '{group}'"
        )));
    };
    open_machine_ticket(
        pool,
        project_id,
        key,
        format!("{target} fails the format check in {group}"),
        json!({ "target": target, "group": group, "sha": sha }),
        Vec::new(),
        now,
    )
    .await
}

/// Closes every live `fmt:<target>:*` ticket whose group is not in `still_red` (the groups whose
/// format check is still failing, slugged the way the key is), as green at `sha`. Closed by
/// `Closer::Resolved`, like every machine ticket, so `take_notices` reports a ticket closure rather
/// than a master-red incident; the short sha goes into the event note. Returns how many tickets
/// were closed.
pub async fn close_fmt_tickets(
    pool: &SqlitePool,
    project_id: &str,
    target: &str,
    still_red: &[String],
    sha: &str,
    now: DateTime<Utc>,
) -> sqlx::Result<u64> {
    // `keys::normalize` keeps the target trimmed and otherwise as given.
    let prefix = format!("fmt:{}:", target.trim());
    let red: Vec<String> = still_red
        .iter()
        .filter_map(|group| fmt_slug(group))
        .collect();
    let note = format!("format check green at {}", short_sha(sha));
    let mut closed = 0;
    for row in store::list_live(pool, project_id, now).await? {
        let Some(krate) = row.key.as_str().strip_prefix(&prefix) else {
            continue;
        };
        if red.iter().any(|group| group == krate) {
            continue;
        }
        if store::done(pool, row.id, Closer::Resolved, &note, now).await? {
            closed += 1;
        }
    }
    Ok(closed)
}

/// The key `release-diverged`: the release branch holds commits the integration branch lacks.
pub fn release_diverged_key() -> TaskKey {
    TaskKey::release_diverged()
}

/// Opens (or reports again) the project's one `release-diverged` ticket: a promote was refused
/// because the release branch is not an ancestor of the green sha. Never auto-launched; the owner
/// resolves it. A non-object `detail` is kept under `detail.detail`.
pub async fn open_release_diverged_ticket(
    pool: &SqlitePool,
    project_id: &str,
    detail: Value,
    now: DateTime<Utc>,
) -> sqlx::Result<TaskRow> {
    let fields = match detail {
        Value::Object(fields) => fields,
        Value::Null => serde_json::Map::new(),
        other => {
            let mut fields = serde_json::Map::new();
            fields.insert("detail".to_owned(), other);
            fields
        }
    };
    open_machine_ticket(
        pool,
        project_id,
        release_diverged_key(),
        "the release branch diverged from the integration branch".to_owned(),
        Value::Object(fields),
        Vec::new(),
        now,
    )
    .await
}

/// Closes the live `release-diverged` ticket by resolution. `false` when there is none.
pub async fn close_release_diverged(
    pool: &SqlitePool,
    project_id: &str,
    note: &str,
    now: DateTime<Utc>,
) -> sqlx::Result<bool> {
    close_machine_ticket(pool, project_id, &release_diverged_key(), note, now).await
}

/// The key `remote-diverged:<branch>`.
pub fn remote_diverged_key(branch: &str) -> TaskKey {
    TaskKey::remote_diverged(branch)
}

/// Opens (or reports again) the `remote-diverged:<branch>` ticket: an automation's push found the
/// remote branch on a history that neither contains nor is contained by the local green sha. Never
/// auto-launched and never forced over; the owner decides which history wins. `detail` carries
/// `branch`, `remote`, `local_sha` and `remote_sha`; a non-object is kept under `detail.detail`.
pub async fn open_remote_diverged_ticket(
    pool: &SqlitePool,
    project_id: &str,
    branch: &str,
    detail: Value,
    now: DateTime<Utc>,
) -> sqlx::Result<TaskRow> {
    let fields = match detail {
        Value::Object(fields) => fields,
        Value::Null => serde_json::Map::new(),
        other => {
            let mut fields = serde_json::Map::new();
            fields.insert("detail".to_owned(), other);
            fields
        }
    };
    open_machine_ticket(
        pool,
        project_id,
        remote_diverged_key(branch),
        format!("the remote branch {branch} diverged from the local green sha"),
        Value::Object(fields),
        Vec::new(),
        now,
    )
    .await
}

/// Closes the live `remote-diverged:<branch>` ticket by resolution. `false` when there is none.
pub async fn close_remote_diverged(
    pool: &SqlitePool,
    project_id: &str,
    branch: &str,
    note: &str,
    now: DateTime<Utc>,
) -> sqlx::Result<bool> {
    close_machine_ticket(pool, project_id, &remote_diverged_key(branch), note, now).await
}

/// The key `ci-red:<branch>`; `None` for an empty branch.
pub fn ci_red_key(branch: &str) -> Option<TaskKey> {
    TaskKey::ci_red(branch)
}

/// Opens (or reports again) the `ci-red:<branch>` ticket: the CI of a pushed sha finished red. One
/// live ticket per branch. The title is fixed and never carries log text; `detail` is kept as is
/// (a non-object is kept under `detail.detail`).
pub async fn open_ci_red_ticket(
    pool: &SqlitePool,
    project_id: &str,
    branch: &str,
    title: String,
    detail: Value,
    now: DateTime<Utc>,
) -> sqlx::Result<TaskRow> {
    let report_text = title.clone();
    open_ci_red_ticket_reporting(pool, project_id, branch, title, report_text, detail, now).await
}

/// [`open_ci_red_ticket`] with its own report text: the launch goal carries the title and the reports,
/// so the sha, run and failed jobs the agent needs go here (never the log: that stays in `detail`).
pub async fn open_ci_red_ticket_reporting(
    pool: &SqlitePool,
    project_id: &str,
    branch: &str,
    title: String,
    report_text: String,
    detail: Value,
    now: DateTime<Utc>,
) -> sqlx::Result<TaskRow> {
    let key = ci_red_key(branch).ok_or_else(|| {
        sqlx::Error::Protocol(format!("empty branch for a ci-red ticket: '{branch}'"))
    })?;
    let detail = match detail {
        Value::Null => Value::Object(serde_json::Map::new()),
        object @ Value::Object(_) => object,
        other => {
            let mut fields = serde_json::Map::new();
            fields.insert("detail".to_owned(), other);
            Value::Object(fields)
        }
    };
    open_machine_ticket_reporting(
        pool,
        project_id,
        key,
        title,
        report_text,
        detail,
        Vec::new(),
        now,
    )
    .await
}

/// Closes the live `ci-red:<branch>` ticket by resolution. `false` when there is none.
pub async fn close_ci_red_ticket(
    pool: &SqlitePool,
    project_id: &str,
    branch: &str,
    note: &str,
    now: DateTime<Utc>,
) -> sqlx::Result<bool> {
    let Some(key) = ci_red_key(branch) else {
        return Ok(false);
    };
    close_machine_ticket(pool, project_id, &key, note, now).await
}

/// Why the target moved without the queue: a write the hook did not see (`Violation`) or one it
/// let through because `NUCLEOS_ALLOW_DIRECT_GIT` was set (`Bypass`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DirectWriteKind {
    Violation,
    Bypass,
}

impl DirectWriteKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Violation => "violation",
            Self::Bypass => "bypass",
        }
    }
}

/// The key `direct-write:<target>`, through the one normaliser every key goes through. It has no
/// path in it, so the project root plays no part.
pub fn direct_write_key(target: &str) -> Option<TaskKey> {
    keys::normalize(&format!("direct-write:{target}"), Path::new("")).ok()
}

/// Opens (or reports again) `direct-write:<target>`: the target advanced outside the queue. The
/// title and `detail.kind` tell a violation from a bypass; `detail` also gets `target`. A non-object
/// `detail` is kept under `detail.detail`. The ticket is never auto-launched (`launch::due`): the
/// owner resolves it.
pub async fn open_direct_write_ticket(
    pool: &SqlitePool,
    project_id: &str,
    target: &str,
    kind: DirectWriteKind,
    detail: Value,
    now: DateTime<Utc>,
) -> sqlx::Result<TaskRow> {
    let Some(key) = direct_write_key(target) else {
        return Err(sqlx::Error::Protocol(format!(
            "no direct-write ticket key for target '{target}'"
        )));
    };
    let target = target.trim();
    let title = match kind {
        DirectWriteKind::Violation => format!("{target} advanced outside the queue"),
        DirectWriteKind::Bypass => {
            format!("{target} advanced outside the queue through NUCLEOS_ALLOW_DIRECT_GIT")
        }
    };
    let mut fields = match detail {
        Value::Object(fields) => fields,
        Value::Null => serde_json::Map::new(),
        other => {
            let mut fields = serde_json::Map::new();
            fields.insert("detail".to_owned(), other);
            fields
        }
    };
    fields.insert("kind".to_owned(), json!(kind.as_str()));
    fields.insert("target".to_owned(), json!(target));
    open_machine_ticket(
        pool,
        project_id,
        key,
        title,
        Value::Object(fields),
        Vec::new(),
        now,
    )
    .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::execution::vcs::{Branch, Origin, ResolvedRepo};
    use crate::execution::wave::stamp;
    use crate::task_claims::{HolderKind, Status};
    use chrono::{Duration, TimeZone};

    const MAX: i64 = 3;

    /// An escalated merge of `source` into `target`, admitted through the real INSERT so the stored
    /// operation is the one the opener has to parse back, with `attempts` attempts already spent.
    async fn escalated(pool: &SqlitePool, source: &str, target: &str, attempts: i64) -> i64 {
        let repo = ResolvedRepo::synthetic("proj", "C:/repo", "proj");
        let op = Op::Merge {
            source: Branch::new(source).expect("a branch"),
            target: Branch::new(target).expect("a branch"),
        };
        let id = crate::execution::vcs::submit(pool, &repo, &op, Origin::Shell)
            .await
            .expect("admit the merge");
        sqlx::query(
            "UPDATE vcs_requests SET status = 'escalated', resolution_attempts = ? WHERE id = ?",
        )
        .bind(attempts)
        .bind(id)
        .execute(pool)
        .await
        .expect("escalate it");
        id
    }

    /// Links `request` to a resolution run in `status`.
    async fn resolved_by(pool: &SqlitePool, request: i64, run: i64, status: &str) {
        sqlx::query(
            "INSERT INTO runs (id, project_id, prompt, status, mode, created_at)
             VALUES (?, 'proj', 'resolve it', ?, 'worktree', ?)",
        )
        .bind(run)
        .bind(status)
        .bind(Utc::now().to_rfc3339())
        .execute(pool)
        .await
        .expect("insert the resolution's run");
        sqlx::query("UPDATE vcs_requests SET resolution_run_id = ? WHERE id = ?")
            .bind(run)
            .bind(request)
            .execute(pool)
            .await
            .expect("link the conflict to its resolution");
    }

    async fn live_conflict(pool: &SqlitePool, source: &str, target: &str) -> Option<TaskRow> {
        let key = conflict_key(source, target).expect("a conflict key");
        store::live_by_key(pool, "proj", &key, Utc::now())
            .await
            .expect("read the ticket")
    }

    async fn ticket_count(pool: &SqlitePool) -> i64 {
        sqlx::query_scalar("SELECT COUNT(*) FROM task_claims")
            .fetch_one(pool)
            .await
            .expect("count the tickets")
    }

    #[tokio::test]
    async fn a_conflict_with_exhausted_attempts_and_no_live_run_opens_one_ticket() {
        let pool = crate::testdb::fresh_pool().await;
        let request = escalated(&pool, "feat/x", "master", MAX).await;
        resolved_by(&pool, request, 1, "cancelled").await;
        let opened = open_conflict_tickets(&pool, MAX, Utc::now()).await.unwrap();
        assert_eq!(opened, 1);
        let ticket = live_conflict(&pool, "feat/x", "master")
            .await
            .expect("a live conflict ticket");
        assert_eq!(ticket.key.as_str(), "conflict:feat/x->master");
        assert_eq!(ticket.detail["request_ids"], json!([request]));
        assert_eq!(ticket.detail["attempts"], json!(MAX));
        assert!(ticket.hint_paths.is_empty());
        assert_eq!(ticket_count(&pool).await, 1);
    }

    #[tokio::test]
    async fn a_conflict_still_being_attempted_opens_nothing() {
        let pool = crate::testdb::fresh_pool().await;
        escalated(&pool, "feat/below", "master", MAX - 1).await;
        let running = escalated(&pool, "feat/running", "master", MAX).await;
        resolved_by(&pool, running, 1, "running").await;
        let opened = open_conflict_tickets(&pool, MAX, Utc::now()).await.unwrap();
        assert_eq!(opened, 0);
        assert_eq!(ticket_count(&pool).await, 0);
    }

    #[tokio::test]
    async fn a_settled_conflict_opens_nothing() {
        let pool = crate::testdb::fresh_pool().await;
        let settled = escalated(&pool, "feat/x", "master", MAX).await;
        sqlx::query("UPDATE vcs_requests SET settled_at = ? WHERE id = ?")
            .bind(Utc::now().to_rfc3339())
            .bind(settled)
            .execute(&pool)
            .await
            .unwrap();
        let opened = open_conflict_tickets(&pool, MAX, Utc::now()).await.unwrap();
        assert_eq!(opened, 0);
        assert_eq!(ticket_count(&pool).await, 0);
    }

    #[tokio::test]
    async fn the_same_args_escalated_twice_opens_the_ticket_even_below_the_cap() {
        let pool = crate::testdb::fresh_pool().await;
        let first = escalated(&pool, "feat/x", "master", 1).await;
        let again = escalated(&pool, "feat/x", "master", 1).await;
        let opened = open_conflict_tickets(&pool, MAX, Utc::now()).await.unwrap();
        assert_eq!(opened, 1);
        let ticket = live_conflict(&pool, "feat/x", "master")
            .await
            .expect("a live conflict ticket");
        assert_eq!(ticket.detail["request_ids"], json!([first, again]));
        assert_eq!(ticket.detail["attempts"], json!(1));
    }

    #[tokio::test]
    async fn two_ticks_with_the_same_resolver_state_open_one_ticket_with_one_report() {
        let pool = crate::testdb::fresh_pool().await;
        escalated(&pool, "feat/x", "master", MAX).await;
        let now = Utc::now();
        open_conflict_tickets(&pool, MAX, now).await.unwrap();
        open_conflict_tickets(&pool, MAX, now + Duration::minutes(11))
            .await
            .unwrap();
        assert_eq!(ticket_count(&pool).await, 1);
        let ticket = live_conflict(&pool, "feat/x", "master")
            .await
            .expect("a live conflict ticket");
        assert_eq!(ticket.report_count, 1, "an unchanged sig is not a report");
        assert!(ticket.detail["sig"].is_string());
        assert!(ticket.detail["last_seen_at"].is_string());
        let reports: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM task_claim_reports WHERE task_id = ?")
                .bind(ticket.id)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(reports, 1);
    }

    #[tokio::test]
    async fn a_changed_resolver_state_reports_again_after_the_gap() {
        let pool = crate::testdb::fresh_pool().await;
        escalated(&pool, "feat/x", "master", MAX).await;
        let now = Utc::now();
        open_conflict_tickets(&pool, MAX, now).await.unwrap();
        escalated(&pool, "feat/x", "master", MAX).await;
        open_conflict_tickets(&pool, MAX, now + Duration::minutes(1))
            .await
            .unwrap();
        let soon = live_conflict(&pool, "feat/x", "master").await.unwrap();
        assert_eq!(soon.report_count, 1, "a new sig still waits for the gap");
        open_conflict_tickets(&pool, MAX, now + Duration::minutes(11))
            .await
            .unwrap();
        let later = live_conflict(&pool, "feat/x", "master").await.unwrap();
        assert_eq!(later.report_count, 2);
    }

    #[test]
    fn fix_branch_ticket_reads_the_ticket_number() {
        assert_eq!(fix_branch_ticket("fix/ticket-172"), Some(172));
        assert_eq!(fix_branch_ticket("fix/ticket-x"), None);
        assert_eq!(fix_branch_ticket("master"), None);
    }

    #[tokio::test]
    async fn a_conflict_into_a_fix_branch_reports_on_that_ticket_and_opens_none() {
        let pool = crate::testdb::fresh_pool().await;
        let parent = open_machine_ticket(
            &pool,
            "proj",
            conflict_key("feat/a", "master").unwrap(),
            "parent".to_owned(),
            json!({}),
            Vec::new(),
            Utc::now(),
        )
        .await
        .unwrap();
        let target = format!("fix/ticket-{}", parent.id);
        escalated(&pool, "tree/ticket-1-2/x", &target, MAX).await;
        // Past the report gate's gap after the parent's own daemon report.
        let later = Utc::now() + Duration::minutes(11);
        let first = open_conflict_tickets(&pool, MAX, later).await.unwrap();
        let second = open_conflict_tickets(&pool, MAX, later).await.unwrap();
        assert_eq!((first, second), (1, 0));
        assert_eq!(ticket_count(&pool).await, 1, "no fix-for-fix ticket");
        let reports: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM task_claim_reports WHERE task_id = ?")
                .bind(parent.id)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(
            reports, 2,
            "the parent's own report plus one conflict report"
        );
    }

    async fn parent_ticket(pool: &SqlitePool) -> TaskRow {
        open_machine_ticket(
            pool,
            "proj",
            conflict_key("feat/a", "master").unwrap(),
            "parent".to_owned(),
            json!({}),
            Vec::new(),
            Utc::now(),
        )
        .await
        .unwrap()
    }

    async fn report_count(pool: &SqlitePool, id: i64) -> i64 {
        sqlx::query_scalar("SELECT COUNT(*) FROM task_claim_reports WHERE task_id = ?")
            .bind(id)
            .fetch_one(pool)
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn a_landing_conflict_of_a_live_tickets_branch_appends_to_it() {
        let pool = crate::testdb::fresh_pool().await;
        let parent = parent_ticket(&pool).await;
        // A live tree for the ticket reserves it; the conflict still reaches the ticket.
        sqlx::query(
            "INSERT INTO tree_jobs (id, root_node_id, goal, state, manifest, created_at, updated_at)
             VALUES (?, 'r', 'g', 'running', '{}', 't', 't')",
        )
        .bind(format!("ticket-{}-1", parent.id))
        .execute(&pool)
        .await
        .unwrap();
        let source = format!("fix/ticket-{}", parent.id);
        let later = Utc::now() + Duration::minutes(11);
        for request in [5, 6] {
            assert!(
                open_landing_conflict(&pool, "proj", &source, "master", request, later)
                    .await
                    .unwrap()
            );
        }
        assert_eq!(ticket_count(&pool).await, 1, "no duplicate ticket");
        assert!(live_conflict(&pool, &source, "master").await.is_none());
        assert_eq!(
            report_count(&pool, parent.id).await,
            3,
            "own plus one report per distinct landing request"
        );
    }

    #[tokio::test]
    async fn a_landing_conflict_with_no_live_owner_still_opens_a_ticket() {
        let pool = crate::testdb::fresh_pool().await;
        assert!(
            open_landing_conflict(&pool, "proj", "feat/x", "master", 7, Utc::now())
                .await
                .unwrap()
        );
        assert_eq!(ticket_count(&pool).await, 1);
        assert!(live_conflict(&pool, "feat/x", "master").await.is_some());
        // A fix branch whose ticket does not exist is no owner either.
        open_landing_conflict(&pool, "proj", "fix/ticket-9999", "master", 8, Utc::now())
            .await
            .unwrap();
        assert_eq!(ticket_count(&pool).await, 2);
    }

    #[tokio::test]
    async fn a_conflict_into_a_fix_branch_with_no_live_ticket_opens_nothing() {
        let pool = crate::testdb::fresh_pool().await;
        let request = escalated(&pool, "tree/ticket-9-1/x", "fix/ticket-9999", MAX).await;
        let opened = open_conflict_tickets(&pool, MAX, Utc::now()).await.unwrap();
        assert_eq!(opened, 0);
        assert_eq!(ticket_count(&pool).await, 0);
        // It was settled with a reason, so no later tick reads it again.
        let (settled_at, reason): (Option<String>, Option<String>) =
            sqlx::query_as("SELECT settled_at, settled_reason FROM vcs_requests WHERE id = ?")
                .bind(request)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert!(settled_at.is_some());
        assert_eq!(reason.as_deref(), Some("no-live-ticket"));
        let open: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM vcs_requests WHERE status = 'escalated' AND settled_at IS NULL",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(open, 0, "a second tick has nothing left to see");
        assert_eq!(
            open_conflict_tickets(&pool, MAX, Utc::now()).await.unwrap(),
            0
        );
    }

    #[tokio::test]
    async fn a_second_landing_conflict_for_the_same_branch_opens_no_new_ticket() {
        let pool = crate::testdb::fresh_pool().await;
        let now = Utc::now();
        open_landing_conflict(&pool, "proj", "feat/a", "master", 1, now)
            .await
            .unwrap();
        // Another request for the same merge attaches to the live ticket.
        open_landing_conflict(&pool, "proj", "feat/a", "master", 2, now)
            .await
            .unwrap();
        assert_eq!(ticket_count(&pool).await, 1);
        let ticket = live_conflict(&pool, "feat/a", "master").await.unwrap();
        assert_eq!(report_count(&pool, ticket.id).await, 2);
    }

    #[tokio::test]
    async fn the_same_source_into_another_target_opens_its_own_ticket() {
        let pool = crate::testdb::fresh_pool().await;
        let now = Utc::now();
        open_landing_conflict(&pool, "proj", "feat/a", "master", 1, now)
            .await
            .unwrap();
        open_landing_conflict(&pool, "proj", "feat/a", "develop", 2, now)
            .await
            .unwrap();
        assert_eq!(ticket_count(&pool).await, 2);
        let master = live_conflict(&pool, "feat/a", "master").await.unwrap();
        let develop = live_conflict(&pool, "feat/a", "develop").await.unwrap();
        assert_ne!(master.id, develop.id);
        assert_eq!(report_count(&pool, master.id).await, 1);
    }

    #[tokio::test]
    async fn a_landing_conflict_on_a_fix_branch_routes_to_its_ticket() {
        let pool = crate::testdb::fresh_pool().await;
        let now = Utc::now();
        let parent = open_machine_ticket(
            &pool,
            "proj",
            conflict_key("feat/a", "master").unwrap(),
            "parent".to_owned(),
            json!({}),
            Vec::new(),
            now,
        )
        .await
        .unwrap();
        let source = format!("fix/ticket-{}", parent.id);
        open_landing_conflict(&pool, "proj", &source, "master", 7, now)
            .await
            .unwrap();
        assert_eq!(
            ticket_count(&pool).await,
            1,
            "no ticket for the fix's own conflict"
        );
        assert_eq!(report_count(&pool, parent.id).await, 2);
        assert_eq!(branch_ticket("tree/ticket-12-1/x"), Some(12));
    }

    #[tokio::test]
    async fn a_landing_conflict_on_an_unrelated_branch_still_opens_a_ticket() {
        let pool = crate::testdb::fresh_pool().await;
        let now = Utc::now();
        open_landing_conflict(&pool, "proj", "feat/a", "master", 1, now)
            .await
            .unwrap();
        open_landing_conflict(&pool, "proj", "feat/b", "master", 2, now)
            .await
            .unwrap();
        assert_eq!(ticket_count(&pool).await, 2);
    }

    #[tokio::test]
    async fn closing_a_conflict_ticket_needs_a_successful_merge_with_the_same_source_and_target() {
        let pool = crate::testdb::fresh_pool().await;
        escalated(&pool, "feat/x", "master", MAX).await;
        open_conflict_tickets(&pool, MAX, Utc::now()).await.unwrap();
        let other_source = close_conflict(&pool, "proj", "feat/y", "master", Utc::now()).await;
        assert!(!other_source.unwrap());
        let other_target = close_conflict(&pool, "proj", "feat/x", "develop", Utc::now()).await;
        assert!(!other_target.unwrap());
        assert!(live_conflict(&pool, "feat/x", "master").await.is_some());
        let matching = close_conflict(&pool, "proj", "feat/x", "master", Utc::now()).await;
        assert!(matching.unwrap());
        assert!(live_conflict(&pool, "feat/x", "master").await.is_none());
        let status: String = sqlx::query_scalar(
            "SELECT status FROM task_claims WHERE task_key = 'conflict:feat/x->master'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(status, Status::Done.as_str());
    }

    #[test]
    fn fmt_unit_key_needs_a_format_step_argv() {
        let argv = |parts: &[&str]| parts.iter().map(|p| (*p).to_owned()).collect::<Vec<_>>();
        let cargo_fmt = argv(&["cargo", "fmt", "--all", "--", "--check"]);
        assert_eq!(fmt_unit_key("core", &cargo_fmt).as_deref(), Some("core"));
        assert_eq!(
            fmt_unit_key("echo", &argv(&["gofmt", "-l", "."])).as_deref(),
            Some("echo")
        );
        assert_eq!(
            fmt_unit_key("Core", &argv(&["C:\\cargo\\bin\\cargo.exe", "fmt"])).as_deref(),
            Some("core"),
            "a full path and .exe still name cargo, and the group is slugged"
        );
        assert_eq!(
            fmt_unit_key("core", &argv(&["rustfmt", "--check", "src/lib.rs"])).as_deref(),
            Some("core")
        );
        assert_eq!(
            fmt_unit_key("core", &argv(&["cargo", "nextest", "run"])),
            None
        );
        assert_eq!(fmt_unit_key("", &cargo_fmt), None, "no group, no key");
        assert_eq!(fmt_unit_key("core", &[]), None, "no argv, no step");
    }

    #[tokio::test]
    async fn a_new_conflict_after_the_close_is_a_new_ticket() {
        let pool = crate::testdb::fresh_pool().await;
        escalated(&pool, "feat/x", "master", MAX).await;
        open_conflict_tickets(&pool, MAX, Utc::now()).await.unwrap();
        let first = live_conflict(&pool, "feat/x", "master").await.unwrap();
        let closed = close_conflict(&pool, "proj", "feat/x", "master", Utc::now()).await;
        assert!(closed.unwrap());
        // The old escalation is settled so only the fresh one below is the conflict seen again.
        sqlx::query("UPDATE vcs_requests SET settled_at = ?")
            .bind(Utc::now().to_rfc3339())
            .execute(&pool)
            .await
            .unwrap();
        escalated(&pool, "feat/x", "master", MAX).await;
        let opened = open_conflict_tickets(&pool, MAX, Utc::now()).await.unwrap();
        assert_eq!(opened, 1);
        let second = live_conflict(&pool, "feat/x", "master").await.unwrap();
        assert_ne!(first.id, second.id);
        assert_eq!(ticket_count(&pool).await, 2);
    }

    #[tokio::test]
    async fn a_newly_opened_machine_ticket_is_routed() {
        let pool = crate::testdb::fresh_pool().await;
        let now = Utc.with_ymd_and_hms(2026, 11, 7, 10, 0, 0).unwrap();
        // A live session owning the ticket's path through a running work node.
        sqlx::query(
            "INSERT INTO task_sessions (session_id, project_id, worktree, last_seen)
             VALUES ('s1', 'alpha', '/wt/s1', ?)",
        )
        .bind(stamp(now - Duration::seconds(60)))
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO work_nodes (id, project_id, root_id, depth, kind, title, goal, status,
                                     owned_paths, session_id, created_at, updated_at)
             VALUES ('n-s1', 'alpha', 'n-s1', 0, 'leaf', 'edit a', 'goal', 'running',
                     '[\"core/a.rs\"]', 's1', 't', ?)",
        )
        .bind(stamp(now - Duration::seconds(120)))
        .execute(&pool)
        .await
        .unwrap();

        let opened = open_machine_ticket(
            &pool,
            "alpha",
            TaskKey("fmt:core/a.rs".to_owned()),
            "core/a.rs is not formatted".to_owned(),
            serde_json::json!({}),
            vec!["core/a.rs".to_owned()],
            now,
        )
        .await
        .unwrap();

        let live = store::list_live(&pool, "alpha", now).await.unwrap();
        let ticket = live
            .iter()
            .find(|task| task.id == opened.id)
            .expect("the ticket is live");
        assert_eq!(
            ticket
                .offered_to
                .as_ref()
                .map(|to| (to.kind, to.id.as_str())),
            Some((HolderKind::Session, "s1")),
            "a new machine ticket is offered to its competent live holder"
        );
    }

    #[tokio::test]
    async fn a_direct_write_ticket_is_one_per_target_and_carries_its_kind() {
        let pool = crate::testdb::fresh_pool().await;
        let now = Utc.with_ymd_and_hms(2026, 11, 9, 10, 0, 0).unwrap();
        let first = open_direct_write_ticket(
            &pool,
            "proj",
            "master",
            DirectWriteKind::Violation,
            json!({ "old": "a1", "new": "b2" }),
            now,
        )
        .await
        .unwrap();
        assert_eq!(first.key.as_str(), "direct-write:master");
        assert!(first.key.is_machine());
        assert_eq!(first.title, "master advanced outside the queue");
        assert_eq!(first.detail["kind"], json!("violation"));
        assert_eq!(first.detail["target"], json!("master"));
        assert_eq!(first.detail["new"], json!("b2"));

        let again = open_direct_write_ticket(
            &pool,
            "proj",
            "master",
            DirectWriteKind::Violation,
            json!({ "old": "b2", "new": "c3" }),
            now + Duration::minutes(11),
        )
        .await
        .unwrap();
        assert_eq!(again.id, first.id, "the same target is one ticket");
        let key = direct_write_key("master").expect("a direct-write key");
        let live = store::live_by_key(&pool, "proj", &key, now)
            .await
            .unwrap()
            .expect("the ticket is live");
        assert_eq!(live.report_count, 2);

        let bypass = open_direct_write_ticket(
            &pool,
            "proj",
            "main",
            DirectWriteKind::Bypass,
            json!({ "new": "d4" }),
            now,
        )
        .await
        .unwrap();
        assert_ne!(bypass.id, first.id, "another target is another ticket");
        assert_eq!(bypass.key.as_str(), "direct-write:main");
        assert_eq!(
            bypass.title,
            "main advanced outside the queue through NUCLEOS_ALLOW_DIRECT_GIT"
        );
        assert_eq!(bypass.detail["kind"], json!("bypass"));
        assert_eq!(ticket_count(&pool).await, 2);
        assert!(direct_write_key("  ").is_none(), "no target, no key");
    }

    #[tokio::test]
    async fn release_diverged_ticket_opens_once_and_closes() {
        let pool = crate::testdb::fresh_pool().await;
        let now = Utc.with_ymd_and_hms(2026, 11, 11, 10, 0, 0).unwrap();
        let first = open_release_diverged_ticket(
            &pool,
            "proj",
            json!({ "release": "master", "green": "b2" }),
            now,
        )
        .await
        .unwrap();
        assert_eq!(first.key.as_str(), "release-diverged");
        assert!(first.key.is_machine());
        assert_eq!(first.detail["green"], json!("b2"));

        let again = open_release_diverged_ticket(
            &pool,
            "proj",
            json!({ "release": "master", "green": "c3" }),
            now + Duration::minutes(11),
        )
        .await
        .unwrap();
        assert_eq!(again.id, first.id, "one ticket per project");
        let key = release_diverged_key();
        assert_eq!(key.as_str(), "release-diverged");
        let live = store::live_by_key(&pool, "proj", &key, now)
            .await
            .unwrap()
            .expect("the ticket is live");
        assert_eq!(live.report_count, 2);
        assert_eq!(ticket_count(&pool).await, 1);

        assert!(
            close_release_diverged(&pool, "proj", "master is an ancestor of green again", now)
                .await
                .unwrap()
        );
        assert!(
            store::live_by_key(&pool, "proj", &key, now)
                .await
                .unwrap()
                .is_none(),
            "closed"
        );
        assert!(
            !close_release_diverged(&pool, "proj", "again", now)
                .await
                .unwrap(),
            "nothing left to close"
        );
    }

    #[tokio::test]
    async fn a_ci_red_ticket_is_one_per_branch_and_closes() {
        let pool = crate::testdb::fresh_pool().await;
        let now = Utc.with_ymd_and_hms(2026, 11, 15, 10, 0, 0).unwrap();
        let title = "CI is red on master".to_owned();
        let first = open_ci_red_ticket(
            &pool,
            "proj",
            "master",
            title.clone(),
            json!({ "auto_fix": true }),
            now,
        )
        .await
        .unwrap();
        assert_eq!(first.key.as_str(), "ci-red:master");
        assert!(first.key.is_machine());
        let again = open_ci_red_ticket(
            &pool,
            "proj",
            "master",
            title,
            json!({ "auto_fix": true }),
            now + Duration::minutes(11),
        )
        .await
        .unwrap();
        assert_eq!(again.id, first.id, "one ticket per branch");
        let live = store::live_by_key(&pool, "proj", &ci_red_key("master").unwrap(), now)
            .await
            .unwrap()
            .expect("the ticket is live");
        assert_eq!(live.report_count, 2);
        let other = open_ci_red_ticket(
            &pool,
            "proj",
            "fix/x",
            "CI is red on fix/x".to_owned(),
            json!({}),
            now,
        )
        .await
        .unwrap();
        assert_ne!(other.id, first.id, "another branch is another ticket");
        assert!(
            close_ci_red_ticket(&pool, "proj", "master", "green again", now)
                .await
                .unwrap()
        );
        assert!(
            !close_ci_red_ticket(&pool, "proj", "master", "again", now)
                .await
                .unwrap()
        );
    }

    #[tokio::test]
    async fn a_new_ci_red_after_the_close_is_a_new_ticket() {
        let pool = crate::testdb::fresh_pool().await;
        let now = Utc.with_ymd_and_hms(2026, 11, 15, 10, 0, 0).unwrap();
        let open = || {
            open_ci_red_ticket(
                &pool,
                "proj",
                "master",
                "CI is red on master".to_owned(),
                json!({ "auto_fix": true }),
                now,
            )
        };
        let first = open().await.unwrap();
        assert!(
            close_ci_red_ticket(&pool, "proj", "master", "green", now)
                .await
                .unwrap()
        );
        let second = open().await.unwrap();
        assert_ne!(second.id, first.id, "a closed ticket is never reopened");
        assert_eq!(
            second.key, first.key,
            "same key, so the history still counts"
        );
    }

    #[tokio::test]
    async fn opening_remote_diverged_twice_is_one_ticket_with_two_reports() {
        let pool = crate::testdb::fresh_pool().await;
        let now = Utc.with_ymd_and_hms(2026, 11, 15, 10, 0, 0).unwrap();
        let detail = |remote_sha: &str| json!({ "branch": "master", "remote": "origin", "local_sha": "a1", "remote_sha": remote_sha });
        let first = open_remote_diverged_ticket(&pool, "proj", "master", detail("r1"), now)
            .await
            .unwrap();
        assert_eq!(first.key.as_str(), "remote-diverged:master");
        assert!(first.key.is_machine());
        assert_eq!(first.detail["remote_sha"], json!("r1"));
        let again = open_remote_diverged_ticket(
            &pool,
            "proj",
            "master",
            detail("r2"),
            now + Duration::minutes(11),
        )
        .await
        .unwrap();
        assert_eq!(again.id, first.id, "one ticket per branch");
        let live = store::live_by_key(&pool, "proj", &remote_diverged_key("master"), now)
            .await
            .unwrap()
            .expect("the ticket is live");
        assert_eq!(live.report_count, 2);
        assert_eq!(ticket_count(&pool).await, 1);
        assert!(
            close_remote_diverged(&pool, "proj", "master", "pushed", now)
                .await
                .unwrap()
        );
        assert!(
            !close_remote_diverged(&pool, "proj", "master", "again", now)
                .await
                .unwrap()
        );
    }
}
